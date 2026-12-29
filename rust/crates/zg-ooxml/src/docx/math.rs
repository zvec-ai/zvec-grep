//! OMML (`<m:oMathPara>` and `<m:oMath>`) standalone XML normalization,
//! readable native linearization (non-OCR), and LaTeX conversion with quality gating.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;

use quick_xml::events::Event;

use crate::docx::styles::StyleSheet;
use crate::error::Result;
use crate::xml::{
    McAction, McSnapshot, OoxmlNs, XmlBudget, XmlContext, attr_val, decode_text_event,
    new_ns_reader, next_resolved_event, parse_on_off_attr, parse_on_off_str, read_attrs,
};

/// Result of parsing a standalone OMML fragment (`<m:oMathPara>` or `<m:oMath>`).
#[derive(Debug, Clone)]
pub struct ParsedOmml {
    /// Standalone-parseable OMML XML with all inherited in-scope `xmlns` bindings injected.
    pub standalone_xml: String,
    /// Number of `<m:oMath>` equations contained in this block (1 for single/inline, ≥1 for `oMathPara`).
    pub equation_count: usize,
    /// Human- and FTS-readable native linearization derived strictly from OMML XML (never OCR).
    pub linear_text: String,
    /// LaTeX expression per `<m:oMath>` suitable for offline PNG rendering.
    pub latex_equations: Vec<String>,
    /// True if an unsupported OMML structural construct was encountered (gates offline PNG rendering per v2.2 §5.5).
    pub has_unsupported_construct: bool,
    /// Diagnostic reason if `has_unsupported_construct` is set.
    pub unsupported_reason: Option<String>,
}

/// Inject active ancestor `xmlns` bindings onto the root element of an OMML XML slice
/// so it can be parsed independently without pinning the parent document XML.
///
/// Parses the opening tag's actual XML attributes via `quick-xml` (instead of substring matching)
/// so whitespace around `=` and local rebindings are handled accurately (D24).
#[must_use]
pub fn make_standalone_omml<S: BuildHasher>(
    raw_slice: &str,
    active_xmlns: &HashMap<String, String, S>,
) -> String {
    let trimmed = raw_slice.trim();
    let Some(gt_idx) = find_opening_tag_end(trimmed) else {
        return trimmed.to_owned();
    };
    let (head, tail) = trimmed.split_at(gt_idx);
    let self_closing = head.ends_with('/');
    let head_base = if self_closing {
        &head[..head.len() - 1]
    } else {
        head
    };

    // Inspect already-declared xmlns prefixes on the root opening tag using quick-xml.
    let declared_prefixes = extract_root_xmlns_prefixes(&trimmed[..=gt_idx]);

    // Sort prefixes deterministically for reproducible XML/fingerprints.
    let mut keys: Vec<&String> = active_xmlns.keys().collect();
    keys.sort();

    let mut injected = String::new();
    for prefix in keys {
        let Some(uri) = active_xmlns.get(prefix) else {
            continue;
        };
        if !declared_prefixes.contains(prefix.as_str()) {
            injected.push(' ');
            if prefix.is_empty() {
                injected.push_str("xmlns=\"");
            } else {
                injected.push_str("xmlns:");
                injected.push_str(prefix);
                injected.push_str("=\"");
            }
            injected.push_str(&escape_attr(uri));
            injected.push('"');
        }
    }

    let mut out = String::with_capacity(trimmed.len() + injected.len());
    out.push_str(head_base);
    out.push_str(&injected);
    if self_closing {
        out.push('/');
    }
    out.push_str(tail);
    out
}

fn extract_root_xmlns_prefixes(open_tag: &str) -> HashSet<String> {
    let mut declared = HashSet::new();
    let mut reader = quick_xml::Reader::from_str(open_tag);
    reader.config_mut().check_end_names = false;
    if let Ok(Event::Start(e) | Event::Empty(e)) = reader.read_event() {
        for attr in e.attributes().flatten() {
            let key = attr.key.as_ref();
            if key == "xmlns" {
                declared.insert(String::new());
            } else if let Some(prefix) = key.strip_prefix("xmlns:") {
                declared.insert(prefix.to_owned());
            }
        }
    }
    declared
}

fn find_opening_tag_end(s: &str) -> Option<usize> {
    let mut in_quote: Option<u8> = None;
    for (i, b) in s.bytes().enumerate() {
        match in_quote {
            Some(q) if b == q => in_quote = None,
            None if b == b'"' || b == b'\'' => in_quote = Some(b),
            None if b == b'>' => return Some(i),
            _ => {}
        }
    }
    None
}

fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// OOXML fraction presentation type (`<m:fPr><m:type m:val="..."/>`, ECMA-376 §22.1.2.115).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FracKind {
    /// Stacked horizontal bar (`bar`, default).
    Bar,
    /// Inline linear division (`lin`).
    Linear,
    /// Skewed diagonal fraction (`skw`, unsupported for high-fidelity PNG rendering).
    Skewed,
}

/// OOXML n-ary operator limit placement (`<m:naryPr><m:limLoc m:val="..."/>`, ECMA-376 §22.1.2.59).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NaryLimLoc {
    /// No explicit `<m:limLoc>` specified (renderer default).
    Default,
    /// Limits placed directly under/over operator (`undOvr` -> `\limits`).
    UndOvr,
    /// Limits placed as sub/superscripts beside operator (`subSup` -> `\nolimits`).
    SubSup,
}

/// Recursive OMML AST node for clean linearization & LaTeX generation.
#[derive(Debug, Clone)]
enum MathNode {
    Text(String),
    Frac {
        kind: FracKind,
        num: Vec<MathNode>,
        den: Vec<MathNode>,
    },
    /// Stacked pair without a fraction bar (`<m:fPr><m:type m:val="noBar"/>`, e.g. binomial coefficients).
    /// Kept strictly distinct from division so linearization/LaTeX never turn it into `(n)/(k)` or `\frac{n}{k}` (D06).
    StackedNoBar {
        top: Vec<MathNode>,
        bottom: Vec<MathNode>,
    },
    Sup {
        base: Vec<MathNode>,
        sup: Vec<MathNode>,
    },
    Sub {
        base: Vec<MathNode>,
        sub: Vec<MathNode>,
    },
    SubSup {
        base: Vec<MathNode>,
        sub: Vec<MathNode>,
        sup: Vec<MathNode>,
    },
    /// Pre-scripts (`<m:sPre>`, e.g. nuclide notation `{}_{92}^{235}U`) kept distinct from post-scripts (D06).
    PreSubSup {
        sub: Vec<MathNode>,
        sup: Vec<MathNode>,
        base: Vec<MathNode>,
    },
    Rad {
        deg: Vec<MathNode>,
        base: Vec<MathNode>,
    },
    Delim {
        beg: String,
        end: String,
        sep: String,
        items: Vec<Vec<MathNode>>,
    },
    Nary {
        chr: String,
        lim_loc: NaryLimLoc,
        sub: Vec<MathNode>,
        sup: Vec<MathNode>,
        base: Vec<MathNode>,
    },
    Func {
        name: Vec<MathNode>,
        base: Vec<MathNode>,
    },
    Acc {
        chr: String,
        base: Vec<MathNode>,
    },
    Bar {
        pos_top: bool,
        base: Vec<MathNode>,
    },
    Lim {
        is_upp: bool,
        base: Vec<MathNode>,
        lim: Vec<MathNode>,
    },
    Matrix {
        rows: Vec<Vec<Vec<MathNode>>>,
    },
    EqArr {
        rows: Vec<Vec<MathNode>>,
    },
}

#[derive(Debug)]
struct OmmlFrame {
    tag: String,
    attrs: HashMap<String, String>,
    children: Vec<OmmlFrame>,
    text: String,
    /// True if any descendant run or revision subtree inside this frame was filtered out by
    /// effective-view visibility (`w:vanish`, `w:del`, `w:moveFrom`) (D10).
    had_hidden_content: bool,
}

fn omml_child<'a>(frame: &'a OmmlFrame, tag: &str) -> Option<&'a OmmlFrame> {
    frame.children.iter().find(|c| c.tag == tag)
}

fn omml_prop_val<'a>(frame: &'a OmmlFrame, pr_tag: &str, child_tag: &str) -> Option<&'a str> {
    omml_child(frame, pr_tag)
        .and_then(|pr| omml_child(pr, child_tag))
        .and_then(|c| c.attrs.get("val"))
        .map(String::as_str)
}

/// Read an OOXML `ST_OnOff` property child inside `<m:*Pr>`.
///
/// Per ECMA-376 §22.9.2.13, presence of the element with an omitted `m:val` attribute means `true`;
/// an unrecognized attribute value marks `unsupported` so semantics are never guessed (D06).
fn omml_prop_on_off(
    frame: &OmmlFrame,
    pr_tag: &str,
    child_tag: &str,
    unsupported: &mut Option<String>,
) -> Option<bool> {
    let pr = omml_child(frame, pr_tag)?;
    let child = omml_child(pr, child_tag)?;
    match child.attrs.get("val").map(String::as_str) {
        None => Some(true),
        Some(raw) => {
            if let Some(v) = parse_on_off_str(raw) {
                Some(v)
            } else {
                set_unsupported(
                    unsupported,
                    format!("unrecognized OMML on/off value '{raw}' on <{pr_tag}><{child_tag}>"),
                );
                None
            }
        }
    }
}

/// Reject unrecognized semantic property children inside `<m:*Pr>` elements (D06).
fn check_allowed_pr_children(
    frame: &OmmlFrame,
    pr_tag: &str,
    allowed: &[&str],
    unsupported: &mut Option<String>,
) {
    let Some(pr) = omml_child(frame, pr_tag) else {
        return;
    };
    for child in &pr.children {
        if !allowed.contains(&child.tag.as_str()) {
            set_unsupported(
                unsupported,
                format!("unsupported OMML property <{pr_tag}><{}>", child.tag),
            );
        }
    }
}

fn frame_has_visible_text(frame: &OmmlFrame) -> bool {
    if frame.tag == "t" && !frame.text.trim().is_empty() {
        return true;
    }
    frame.children.iter().any(frame_has_visible_text)
}

fn convert_omml_children(frames: &[OmmlFrame], unsupported: &mut Option<String>) -> Vec<MathNode> {
    let mut out = Vec::new();
    for f in frames {
        convert_omml_frame(f, &mut out, unsupported);
    }
    out
}

fn set_unsupported(slot: &mut Option<String>, reason: impl Into<String>) {
    if slot.is_none() {
        *slot = Some(reason.into());
    }
}

#[allow(clippy::too_many_lines)]
fn convert_omml_frame(f: &OmmlFrame, out: &mut Vec<MathNode>, unsupported: &mut Option<String>) {
    // D10: If a structured math container has NO remaining visible text strictly because all its
    // descendant runs/revisions were removed by effective-view visibility (`w:vanish` / `w:del`),
    // drop it cleanly instead of synthesizing phantom operator stubs like `sqrt()` or flagging a
    // spurious broken-structure unsupported error.
    if f.had_hidden_content
        && !frame_has_visible_text(f)
        && matches!(
            f.tag.as_str(),
            "f" | "sSup"
                | "sSub"
                | "sSubSup"
                | "sPre"
                | "rad"
                | "d"
                | "nary"
                | "func"
                | "acc"
                | "bar"
                | "limLow"
                | "limUpp"
                | "m"
                | "eqArr"
        )
    {
        return;
    }

    match f.tag.as_str() {
        "t" => {
            if !f.text.is_empty() {
                out.push(MathNode::Text(f.text.clone()));
            }
        }
        "r" | "e" | "num" | "den" | "sup" | "sub" | "deg" | "fName" | "lim" | "box" => {
            out.extend(convert_omml_children(&f.children, unsupported));
        }
        "f" => {
            check_allowed_pr_children(f, "fPr", &["type", "ctrlPr"], unsupported);
            let frac_type = omml_prop_val(f, "fPr", "type");
            let num = omml_child(f, "num")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let den = omml_child(f, "den")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if num.is_empty() || den.is_empty() {
                set_unsupported(
                    unsupported,
                    "OMML fraction <m:f> missing numerator or denominator",
                );
            }
            match frac_type {
                None | Some("bar") => out.push(MathNode::Frac {
                    kind: FracKind::Bar,
                    num,
                    den,
                }),
                Some("lin") => out.push(MathNode::Frac {
                    kind: FracKind::Linear,
                    num,
                    den,
                }),
                Some("skw") => {
                    set_unsupported(
                        unsupported,
                        "OMML skewed fraction (<m:fPr><m:type m:val=\"skw\"/>) is unsupported for PNG rendering",
                    );
                    out.push(MathNode::Frac {
                        kind: FracKind::Skewed,
                        num,
                        den,
                    });
                }
                Some("noBar") => {
                    set_unsupported(
                        unsupported,
                        "OMML barless fraction (<m:fPr><m:type m:val=\"noBar\"/>) is unsupported for PNG rendering",
                    );
                    out.push(MathNode::StackedNoBar {
                        top: num,
                        bottom: den,
                    });
                }
                Some(other) => {
                    set_unsupported(
                        unsupported,
                        format!("unsupported OMML fraction type '{other}'"),
                    );
                    out.push(MathNode::StackedNoBar {
                        top: num,
                        bottom: den,
                    });
                }
            }
        }
        "sSup" => {
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let sup = omml_child(f, "sup")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if base.is_empty() || sup.is_empty() {
                set_unsupported(
                    unsupported,
                    "OMML superscript <m:sSup> missing base or exponent",
                );
            }
            out.push(MathNode::Sup { base, sup });
        }
        "sSub" => {
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let sub = omml_child(f, "sub")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if base.is_empty() || sub.is_empty() {
                set_unsupported(
                    unsupported,
                    "OMML subscript <m:sSub> missing base or subscript",
                );
            }
            out.push(MathNode::Sub { base, sub });
        }
        "sSubSup" => {
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let sub = omml_child(f, "sub")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let sup = omml_child(f, "sup")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if base.is_empty() || (sub.is_empty() && sup.is_empty()) {
                set_unsupported(unsupported, "OMML <m:sSubSup> missing base or scripts");
            }
            out.push(MathNode::SubSup { base, sub, sup });
        }
        "sPre" => {
            let sub = omml_child(f, "sub")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let sup = omml_child(f, "sup")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if base.is_empty() || (sub.is_empty() && sup.is_empty()) {
                set_unsupported(
                    unsupported,
                    "OMML pre-script <m:sPre> missing base or scripts",
                );
            }
            out.push(MathNode::PreSubSup { sub, sup, base });
        }
        "rad" => {
            check_allowed_pr_children(f, "radPr", &["degHide", "ctrlPr"], unsupported);
            let deg_hide = omml_prop_on_off(f, "radPr", "degHide", unsupported).unwrap_or(false);
            let deg = if deg_hide {
                Vec::new()
            } else {
                omml_child(f, "deg")
                    .map(|c| convert_omml_children(&c.children, unsupported))
                    .unwrap_or_default()
            };
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if base.is_empty() {
                set_unsupported(unsupported, "OMML radical <m:rad> missing radicand");
            }
            out.push(MathNode::Rad { deg, base });
        }
        "d" => {
            check_allowed_pr_children(
                f,
                "dPr",
                &["begChr", "endChr", "sepChr", "grow", "shp", "ctrlPr"],
                unsupported,
            );
            let beg = omml_prop_val(f, "dPr", "begChr").unwrap_or("(").to_owned();
            let end = omml_prop_val(f, "dPr", "endChr").unwrap_or(")").to_owned();
            let sep = omml_prop_val(f, "dPr", "sepChr").unwrap_or("|").to_owned();
            if latex_delim(&beg).is_none() {
                set_unsupported(
                    unsupported,
                    format!("unsupported OMML opening delimiter '{beg}'"),
                );
            }
            if latex_delim(&end).is_none() {
                set_unsupported(
                    unsupported,
                    format!("unsupported OMML closing delimiter '{end}'"),
                );
            }
            let items: Vec<Vec<MathNode>> = f
                .children
                .iter()
                .filter(|c| c.tag == "e")
                .map(|e| convert_omml_children(&e.children, unsupported))
                .collect();
            if items.len() > 1 && latex_delim(&sep).is_none() {
                set_unsupported(
                    unsupported,
                    format!("unsupported OMML separator delimiter '{sep}'"),
                );
            }
            if items.is_empty() {
                set_unsupported(unsupported, "OMML delimiter <m:d> has no operand");
            }
            out.push(MathNode::Delim {
                beg,
                end,
                sep,
                items,
            });
        }
        "nary" => {
            check_allowed_pr_children(
                f,
                "naryPr",
                &["chr", "limLoc", "grow", "subHide", "supHide", "ctrlPr"],
                unsupported,
            );
            let chr = omml_prop_val(f, "naryPr", "chr").unwrap_or("∫").to_owned();
            if latex_nary(&chr).is_none() {
                set_unsupported(
                    unsupported,
                    format!("unsupported OMML n-ary operator '{chr}'"),
                );
            }
            let lim_loc = match omml_prop_val(f, "naryPr", "limLoc") {
                None => NaryLimLoc::Default,
                Some("undOvr") => NaryLimLoc::UndOvr,
                Some("subSup") => NaryLimLoc::SubSup,
                Some(other) => {
                    set_unsupported(
                        unsupported,
                        format!("unsupported OMML n-ary limit location '{other}'"),
                    );
                    NaryLimLoc::Default
                }
            };
            let hide_lower = omml_prop_on_off(f, "naryPr", "subHide", unsupported).unwrap_or(false);
            let hide_upper = omml_prop_on_off(f, "naryPr", "supHide", unsupported).unwrap_or(false);
            let sub = if hide_lower {
                Vec::new()
            } else {
                omml_child(f, "sub")
                    .map(|c| convert_omml_children(&c.children, unsupported))
                    .unwrap_or_default()
            };
            let sup = if hide_upper {
                Vec::new()
            } else {
                omml_child(f, "sup")
                    .map(|c| convert_omml_children(&c.children, unsupported))
                    .unwrap_or_default()
            };
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if base.is_empty() {
                set_unsupported(unsupported, "OMML n-ary <m:nary> missing operand");
            }
            out.push(MathNode::Nary {
                chr,
                lim_loc,
                sub,
                sup,
                base,
            });
        }
        "func" => {
            let name = omml_child(f, "fName")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if name.is_empty() || base.is_empty() {
                set_unsupported(
                    unsupported,
                    "OMML function <m:func> missing name or argument",
                );
            }
            out.push(MathNode::Func { name, base });
        }
        "acc" => {
            check_allowed_pr_children(f, "accPr", &["chr", "ctrlPr"], unsupported);
            let chr = omml_prop_val(f, "accPr", "chr")
                .unwrap_or("\u{0302}")
                .to_owned();
            if latex_acc(&chr).is_none() {
                set_unsupported(unsupported, format!("unsupported OMML accent '{chr}'"));
            }
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if base.is_empty() {
                set_unsupported(unsupported, "OMML accent <m:acc> missing base");
            }
            out.push(MathNode::Acc { chr, base });
        }
        "bar" => {
            check_allowed_pr_children(f, "barPr", &["pos", "ctrlPr"], unsupported);
            let pos_top = match omml_prop_val(f, "barPr", "pos") {
                None | Some("top") => true,
                Some("bot") => false,
                Some(other) => {
                    set_unsupported(unsupported, format!("unsupported OMML bar pos '{other}'"));
                    true
                }
            };
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if base.is_empty() {
                set_unsupported(unsupported, "OMML bar <m:bar> missing base");
            }
            out.push(MathNode::Bar { pos_top, base });
        }
        "limLow" | "limUpp" => {
            let is_upp = f.tag == "limUpp";
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let lim = omml_child(f, "lim")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            if base.is_empty() || lim.is_empty() {
                set_unsupported(
                    unsupported,
                    format!("OMML <m:{}> missing base or limit", f.tag),
                );
            }
            out.push(MathNode::Lim { is_upp, base, lim });
        }
        "m" => {
            let rows: Vec<Vec<Vec<MathNode>>> = f
                .children
                .iter()
                .filter(|c| c.tag == "mr")
                .map(|mr| {
                    mr.children
                        .iter()
                        .filter(|c| c.tag == "e")
                        .map(|cell| convert_omml_children(&cell.children, unsupported))
                        .collect()
                })
                .collect();
            if rows.is_empty() || rows.iter().all(Vec::is_empty) {
                set_unsupported(unsupported, "OMML matrix <m:m> has no rows or cells");
            }
            out.push(MathNode::Matrix { rows });
        }
        "eqArr" => {
            let rows: Vec<Vec<MathNode>> = f
                .children
                .iter()
                .filter(|c| c.tag == "e")
                .map(|row| convert_omml_children(&row.children, unsupported))
                .collect();
            if rows.is_empty() {
                set_unsupported(unsupported, "OMML equation array <m:eqArr> has no rows");
            }
            out.push(MathNode::EqArr { rows });
        }
        "phant" => {
            // Per ECMA-376 §22.1.2.81, `<m:phant>` hides its contents by default (`m:show` defaults to false).
            let show = omml_prop_on_off(f, "phantPr", "show", unsupported).unwrap_or(false);
            set_unsupported(unsupported, "unsupported OMML element <phant>");
            if show {
                out.extend(convert_omml_children(&f.children, unsupported));
            }
        }
        "rPr" | "fPr" | "sSupPr" | "sSubPr" | "sSubSupPr" | "sPrePr" | "radPr" | "dPr"
        | "naryPr" | "funcPr" | "accPr" | "barPr" | "limLowPr" | "limUppPr" | "mPr" | "eqArrPr"
        | "oMathParaPr" | "ctrlPr" | "argPr" | "boxPr" | "phantPr" => {}
        other => {
            set_unsupported(unsupported, format!("unsupported OMML element <{other}>"));
            out.extend(convert_omml_children(&f.children, unsupported));
        }
    }
}

fn collect_omml_equations(
    frames: &[OmmlFrame],
    out: &mut Vec<Vec<MathNode>>,
    unsupported: &mut Option<String>,
) {
    for f in frames {
        if f.tag == "oMath" {
            // D10: When EVERY run in `<m:oMath>` was hidden/deleted by effective-view filtering,
            // omit the equation entirely rather than emitting phantom stubs (`sqrt()`, etc.).
            if f.had_hidden_content && !frame_has_visible_text(f) {
                continue;
            }
            out.push(convert_omml_children(&f.children, unsupported));
        } else {
            collect_omml_equations(&f.children, out, unsupported);
        }
    }
}

/// Per-run effective visibility state tracked on `<m:r>` / `<w:r>` frames inside OMML (D10).
#[derive(Debug, Default)]
struct MathRunVis {
    word_rpr_depth: Option<usize>,
    char_style_id: Option<String>,
    direct_vanish: Option<bool>,
}

/// Active OMML element frame on the parser stack.
#[derive(Debug)]
struct MathStackFrame {
    xml_depth: usize,
    frame: OmmlFrame,
    run_vis: Option<MathRunVis>,
}

/// Parse a standalone OMML XML fragment (`<m:oMathPara>` or `<m:oMath>`) using default MC & style context.
pub fn parse_omml_fragment(
    standalone_xml: &str,
    part: &str,
    budget: &mut XmlBudget,
) -> Result<ParsedOmml> {
    parse_omml_fragment_with_context(
        standalone_xml,
        part,
        budget,
        McSnapshot::default(),
        &StyleSheet::default(),
        false,
    )
}

/// Parse a standalone OMML XML fragment enforcing ISO/IEC 29500-3 Markup Compatibility and revision filtering
/// using an empty stylesheet and visible paragraph baseline.
pub fn parse_omml_fragment_with_mc(
    standalone_xml: &str,
    part: &str,
    budget: &mut XmlBudget,
    mc_snapshot: McSnapshot,
) -> Result<ParsedOmml> {
    parse_omml_fragment_with_context(
        standalone_xml,
        part,
        budget,
        mc_snapshot,
        &StyleSheet::default(),
        false,
    )
}

/// Parse a standalone OMML XML fragment enforcing ISO/IEC 29500-3 Markup Compatibility,
/// content revision filtering (`w:del`/`w:moveFrom`/`*PrChange` skipped; `w:ins`/`w:moveTo`
/// unwrapped), and full OOXML effective run visibility (`docDefaults` + paragraph style `para_vanish`
/// + character style `<w:rStyle>` toggle chains + direct `<w:vanish>` override) (D10).
#[allow(clippy::too_many_lines)]
pub fn parse_omml_fragment_with_context(
    standalone_xml: &str,
    part: &str,
    budget: &mut XmlBudget,
    mc_snapshot: McSnapshot,
    styles: &StyleSheet,
    para_vanish: bool,
) -> Result<ParsedOmml> {
    let mut reader = new_ns_reader(standalone_xml);
    let mut ctx = XmlContext::with_mc_snapshot(mc_snapshot);
    let mut equations: Vec<Vec<MathNode>> = Vec::new();
    let mut unsupported: Option<String> = None;

    // Each pushed frame tracks its XML depth in `ctx` so transparent wrappers (`w:ins`, `mc:Choice`, etc.)
    // do not misalign frame popping.
    let mut stack: Vec<MathStackFrame> = Vec::new();
    let mut root_frames: Vec<OmmlFrame> = Vec::new();
    let mut skip_subtree_depth: Option<usize> = None;

    loop {
        let (ns, ev) = next_resolved_event(&mut reader, part, budget)?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(ev, Event::Empty(_));
                let action = ctx.on_element(&reader, e, is_empty, part, budget)?;
                let cur_depth = if is_empty {
                    ctx.depth() + 1
                } else {
                    ctx.depth()
                };
                if action != McAction::Process || skip_subtree_depth.is_some() {
                    continue;
                }
                let local = e.local_name().as_ref().to_owned();
                // Enforce effective-view revision & visibility inside OMML (D10):
                if ns == OoxmlNs::Word {
                    if matches!(
                        local.as_str(),
                        "del"
                            | "moveFrom"
                            | "delText"
                            | "rPrChange"
                            | "pPrChange"
                            | "tblPrChange"
                            | "trPrChange"
                            | "tcPrChange"
                            | "sectPrChange"
                            | "object"
                    ) {
                        if matches!(local.as_str(), "del" | "moveFrom" | "delText")
                            && let Some(parent) = stack.last_mut()
                        {
                            parent.frame.had_hidden_content = true;
                        }
                        if !is_empty {
                            skip_subtree_depth = Some(cur_depth);
                        }
                        continue;
                    }
                    // Transparent revision insertion wrappers: keep children without creating bogus OMML nodes.
                    if matches!(local.as_str(), "ins" | "moveTo") {
                        continue;
                    }
                    // Direct `<w:rPr>` child on an enclosing `<m:r>` / `<w:r>` run (never `<m:ctrlPr>/<w:rPr>`).
                    if local == "rPr"
                        && let Some(top) = stack.last_mut()
                        && let Some(vis) = top.run_vis.as_mut()
                        && vis.word_rpr_depth.is_none()
                    {
                        if !is_empty {
                            vis.word_rpr_depth = Some(cur_depth);
                        }
                        continue;
                    }
                    // Process `<w:rStyle>` and `<w:vanish>` inside `<w:rPr>` on `<m:r>` / `<w:r>`.
                    if let Some(top) = stack.last_mut()
                        && let Some(vis) = top.run_vis.as_mut()
                        && vis.word_rpr_depth.is_some()
                    {
                        if local == "rStyle" {
                            let xml_attrs = read_attrs(&reader, e, part, budget)?;
                            if let Some(style_id) = attr_val(&xml_attrs, OoxmlNs::Word, "val", true)
                            {
                                vis.char_style_id = Some(style_id.to_owned());
                            }
                        } else if local == "vanish" {
                            let xml_attrs = read_attrs(&reader, e, part, budget)?;
                            vis.direct_vanish =
                                Some(parse_on_off_attr(&xml_attrs, OoxmlNs::Word, "val"));
                        }
                        continue;
                    }
                } else if stack
                    .last()
                    .and_then(|top| top.run_vis.as_ref())
                    .is_some_and(|vis| vis.word_rpr_depth.is_some())
                {
                    // Ignore non-Word extension metadata nested inside `<w:rPr>`.
                    continue;
                }

                let xml_attrs = read_attrs(&reader, e, part, budget)?;
                let mut attrs = HashMap::new();
                if let Some(v) = attr_val(&xml_attrs, OoxmlNs::Math, "val", true) {
                    attrs.insert("val".to_owned(), v.to_owned());
                }
                if let Some(v) = attr_val(&xml_attrs, OoxmlNs::Word, "val", true) {
                    attrs
                        .entry("val".to_owned())
                        .or_insert_with(|| v.to_owned());
                }
                let is_run = (ns == OoxmlNs::Math || ns == OoxmlNs::Word) && local == "r";
                let tag = if ns == OoxmlNs::Math || ns == OoxmlNs::Word {
                    local
                } else {
                    format!("other:{local}")
                };
                let frame = OmmlFrame {
                    tag,
                    attrs,
                    children: Vec::new(),
                    text: String::new(),
                    had_hidden_content: false,
                };
                if is_empty {
                    if let Some(parent) = stack.last_mut() {
                        parent.frame.children.push(frame);
                    } else {
                        root_frames.push(frame);
                    }
                } else {
                    stack.push(MathStackFrame {
                        xml_depth: cur_depth,
                        frame,
                        run_vis: is_run.then(MathRunVis::default),
                    });
                }
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => {
                if ctx.is_skipping() || skip_subtree_depth.is_some() {
                    continue;
                }
                if stack
                    .last()
                    .and_then(|top| top.run_vis.as_ref())
                    .is_some_and(|vis| vis.word_rpr_depth.is_some())
                {
                    continue;
                }
                if let Some(s) = decode_text_event(&ev, part)?
                    && let Some(top) = stack.last_mut()
                    && top.frame.tag == "t"
                {
                    top.frame.text.push_str(&s);
                }
            }
            Event::End(_) => {
                let ending_depth = ctx.depth();
                let active = ctx.on_end();
                if let Some(skip_d) = skip_subtree_depth {
                    if ending_depth <= skip_d {
                        skip_subtree_depth = None;
                    }
                    continue;
                }
                if !active {
                    continue;
                }
                if let Some(top) = stack.last_mut()
                    && let Some(vis) = top.run_vis.as_mut()
                    && vis.word_rpr_depth == Some(ending_depth)
                {
                    vis.word_rpr_depth = None;
                    continue;
                }
                if stack
                    .last()
                    .is_some_and(|top| top.xml_depth == ending_depth)
                    && let Some(done) = stack.pop()
                {
                    if let Some(vis) = done.run_vis {
                        let char_vanish =
                            styles.resolve_character_vanish(vis.char_style_id.as_deref());
                        if StyleSheet::resolve_run_vanish(
                            para_vanish,
                            char_vanish,
                            vis.direct_vanish,
                        ) {
                            if let Some(parent) = stack.last_mut() {
                                parent.frame.had_hidden_content = true;
                            }
                            continue;
                        }
                    }
                    if let Some(parent) = stack.last_mut() {
                        if done.frame.had_hidden_content {
                            parent.frame.had_hidden_content = true;
                        }
                        parent.frame.children.push(done.frame);
                    } else {
                        root_frames.push(done.frame);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    collect_omml_equations(&root_frames, &mut equations, &mut unsupported);

    let mut linear_parts = Vec::with_capacity(equations.len());
    let mut latex_equations = Vec::with_capacity(equations.len());
    for eq in &equations {
        let mut lin = String::new();
        render_linear_seq(eq, &mut lin);
        if !lin.trim().is_empty() {
            linear_parts.push(lin.trim().to_owned());
        }
        let mut tex = String::new();
        render_latex_seq(eq, &mut tex);
        if !tex.trim().is_empty() {
            latex_equations.push(tex.trim().to_owned());
        }
    }

    Ok(ParsedOmml {
        standalone_xml: standalone_xml.to_owned(),
        equation_count: equations.len(),
        linear_text: linear_parts.join(" ; "),
        latex_equations,
        has_unsupported_construct: unsupported.is_some(),
        unsupported_reason: unsupported,
    })
}

#[allow(clippy::too_many_lines)]
fn render_linear_seq(nodes: &[MathNode], out: &mut String) {
    for node in nodes {
        match node {
            MathNode::Text(s) => out.push_str(s),
            MathNode::Frac { num, den, .. } => {
                out.push('(');
                render_linear_seq(num, out);
                out.push_str(")/(");
                render_linear_seq(den, out);
                out.push(')');
            }
            MathNode::StackedNoBar { top, bottom } => {
                // Barless stacked structure (e.g. binomial coefficient) — NEVER emit division `/` (D06).
                out.push_str("stack(");
                render_linear_seq(top, out);
                out.push_str(", ");
                render_linear_seq(bottom, out);
                out.push(')');
            }
            MathNode::Sup { base, sup } => {
                render_linear_seq(base, out);
                out.push_str("^(");
                render_linear_seq(sup, out);
                out.push(')');
            }
            MathNode::Sub { base, sub } => {
                render_linear_seq(base, out);
                out.push_str("_(");
                render_linear_seq(sub, out);
                out.push(')');
            }
            MathNode::SubSup { base, sub, sup } => {
                render_linear_seq(base, out);
                if !sub.is_empty() {
                    out.push_str("_(");
                    render_linear_seq(sub, out);
                    out.push(')');
                }
                if !sup.is_empty() {
                    out.push_str("^(");
                    render_linear_seq(sup, out);
                    out.push(')');
                }
            }
            MathNode::PreSubSup { sub, sup, base } => {
                if !sub.is_empty() {
                    out.push_str("_(");
                    render_linear_seq(sub, out);
                    out.push(')');
                }
                if !sup.is_empty() {
                    out.push_str("^(");
                    render_linear_seq(sup, out);
                    out.push(')');
                }
                render_linear_seq(base, out);
            }
            MathNode::Rad { deg, base } => {
                if deg.is_empty() {
                    out.push_str("sqrt(");
                } else {
                    out.push_str("root[");
                    render_linear_seq(deg, out);
                    out.push_str("](");
                }
                render_linear_seq(base, out);
                out.push(')');
            }
            MathNode::Delim {
                beg,
                end,
                sep,
                items,
            } => {
                out.push_str(beg);
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(sep);
                    }
                    render_linear_seq(item, out);
                }
                out.push_str(end);
            }
            MathNode::Nary {
                chr,
                sub,
                sup,
                base,
                ..
            } => {
                out.push_str(chr);
                if !sub.is_empty() {
                    out.push_str("_(");
                    render_linear_seq(sub, out);
                    out.push(')');
                }
                if !sup.is_empty() {
                    out.push_str("^(");
                    render_linear_seq(sup, out);
                    out.push(')');
                }
                out.push(' ');
                render_linear_seq(base, out);
            }
            MathNode::Func { name, base } => {
                render_linear_seq(name, out);
                out.push('(');
                render_linear_seq(base, out);
                out.push(')');
            }
            MathNode::Acc { base, .. } | MathNode::Bar { base, .. } => {
                render_linear_seq(base, out);
            }
            MathNode::Lim { is_upp, base, lim } => {
                render_linear_seq(base, out);
                out.push_str(if *is_upp { "^(" } else { "_(" });
                render_linear_seq(lim, out);
                out.push(')');
            }
            MathNode::Matrix { rows } => {
                out.push('[');
                for (ri, row) in rows.iter().enumerate() {
                    if ri > 0 {
                        out.push_str("; ");
                    }
                    for (ci, cell) in row.iter().enumerate() {
                        if ci > 0 {
                            out.push_str(", ");
                        }
                        render_linear_seq(cell, out);
                    }
                }
                out.push(']');
            }
            MathNode::EqArr { rows } => {
                for (i, row) in rows.iter().enumerate() {
                    if i > 0 {
                        out.push_str(" ; ");
                    }
                    render_linear_seq(row, out);
                }
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn render_latex_seq(nodes: &[MathNode], out: &mut String) {
    for node in nodes {
        match node {
            MathNode::Text(s) => escape_latex_text(s, out),
            MathNode::Frac { kind, num, den } => match kind {
                FracKind::Bar => {
                    out.push_str("\\frac{");
                    render_latex_seq(num, out);
                    out.push_str("}{");
                    render_latex_seq(den, out);
                    out.push('}');
                }
                FracKind::Linear | FracKind::Skewed => {
                    out.push('{');
                    render_latex_seq(num, out);
                    out.push_str("}/{");
                    render_latex_seq(den, out);
                    out.push('}');
                }
            },
            MathNode::StackedNoBar { top, bottom } => {
                // Barless stacked expression — NEVER emit `\frac` (D06).
                out.push('{');
                render_latex_seq(top, out);
                out.push_str(" \\atop ");
                render_latex_seq(bottom, out);
                out.push('}');
            }
            MathNode::Sup { base, sup } => {
                out.push('{');
                render_latex_seq(base, out);
                out.push_str("}^{");
                render_latex_seq(sup, out);
                out.push('}');
            }
            MathNode::Sub { base, sub } => {
                out.push('{');
                render_latex_seq(base, out);
                out.push_str("}_{");
                render_latex_seq(sub, out);
                out.push('}');
            }
            MathNode::SubSup { base, sub, sup } => {
                out.push('{');
                render_latex_seq(base, out);
                out.push('}');
                if !sub.is_empty() {
                    out.push_str("_{");
                    render_latex_seq(sub, out);
                    out.push('}');
                }
                if !sup.is_empty() {
                    out.push_str("^{");
                    render_latex_seq(sup, out);
                    out.push('}');
                }
            }
            MathNode::PreSubSup { sub, sup, base } => {
                out.push_str("{}");
                if !sub.is_empty() {
                    out.push_str("_{");
                    render_latex_seq(sub, out);
                    out.push('}');
                }
                if !sup.is_empty() {
                    out.push_str("^{");
                    render_latex_seq(sup, out);
                    out.push('}');
                }
                out.push('{');
                render_latex_seq(base, out);
                out.push('}');
            }
            MathNode::Rad { deg, base } => {
                out.push_str("\\sqrt");
                if !deg.is_empty() {
                    out.push('[');
                    render_latex_seq(deg, out);
                    out.push(']');
                }
                out.push('{');
                render_latex_seq(base, out);
                out.push('}');
            }
            MathNode::Delim {
                beg,
                end,
                sep,
                items,
            } => {
                out.push_str("\\left");
                out.push_str(latex_delim(beg).unwrap_or("."));
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(latex_delim(sep).unwrap_or("|"));
                    }
                    render_latex_seq(item, out);
                }
                out.push_str("\\right");
                out.push_str(latex_delim(end).unwrap_or("."));
            }
            MathNode::Nary {
                chr,
                lim_loc,
                sub,
                sup,
                base,
            } => {
                out.push_str(latex_nary(chr).unwrap_or("\\int"));
                if !sub.is_empty() || !sup.is_empty() {
                    match lim_loc {
                        NaryLimLoc::Default => {}
                        NaryLimLoc::UndOvr => out.push_str("\\limits"),
                        NaryLimLoc::SubSup => out.push_str("\\nolimits"),
                    }
                }
                if !sub.is_empty() {
                    out.push_str("_{");
                    render_latex_seq(sub, out);
                    out.push('}');
                }
                if !sup.is_empty() {
                    out.push_str("^{");
                    render_latex_seq(sup, out);
                    out.push('}');
                }
                out.push(' ');
                render_latex_seq(base, out);
            }
            MathNode::Func { name, base } => {
                let mut fn_name = String::new();
                render_linear_seq(name, &mut fn_name);
                let trimmed = fn_name.trim();
                if matches!(
                    trimmed,
                    "sin"
                        | "cos"
                        | "tan"
                        | "cot"
                        | "sec"
                        | "csc"
                        | "log"
                        | "ln"
                        | "exp"
                        | "lim"
                        | "max"
                        | "min"
                        | "arg"
                        | "det"
                        | "dim"
                        | "gcd"
                        | "sup"
                        | "inf"
                ) {
                    out.push('\\');
                    out.push_str(trimmed);
                    out.push(' ');
                } else {
                    out.push_str("\\operatorname{");
                    escape_latex_text(trimmed, out);
                    out.push_str("} ");
                }
                render_latex_seq(base, out);
            }
            MathNode::Acc { chr, base } => {
                let cmd = latex_acc(chr).unwrap_or("\\hat");
                out.push_str(cmd);
                out.push('{');
                render_latex_seq(base, out);
                out.push('}');
            }
            MathNode::Bar { pos_top, base } => {
                out.push_str(if *pos_top {
                    "\\overline{"
                } else {
                    "\\underline{"
                });
                render_latex_seq(base, out);
                out.push('}');
            }
            MathNode::Lim { is_upp, base, lim } => {
                render_latex_seq(base, out);
                out.push_str(if *is_upp { "^{" } else { "_{" });
                render_latex_seq(lim, out);
                out.push('}');
            }
            MathNode::Matrix { rows } => {
                out.push_str("\\begin{matrix}");
                for (ri, row) in rows.iter().enumerate() {
                    if ri > 0 {
                        out.push_str(" \\\\ ");
                    }
                    for (ci, cell) in row.iter().enumerate() {
                        if ci > 0 {
                            out.push_str(" & ");
                        }
                        render_latex_seq(cell, out);
                    }
                }
                out.push_str("\\end{matrix}");
            }
            MathNode::EqArr { rows } => {
                out.push_str("\\begin{aligned}");
                for (ri, row) in rows.iter().enumerate() {
                    if ri > 0 {
                        out.push_str(" \\\\ ");
                    }
                    render_latex_seq(row, out);
                }
                out.push_str("\\end{aligned}");
            }
        }
    }
}

fn latex_delim(d: &str) -> Option<&'static str> {
    match d {
        "" => Some("."),
        "(" => Some("("),
        ")" => Some(")"),
        "[" => Some("["),
        "]" => Some("]"),
        "{" => Some("\\{"),
        "}" => Some("\\}"),
        "|" => Some("|"),
        "‖" => Some("\\|"),
        "⟨" => Some("\\langle"),
        "⟩" => Some("\\rangle"),
        "⌈" => Some("\\lceil"),
        "⌉" => Some("\\rceil"),
        "⌊" => Some("\\lfloor"),
        "⌋" => Some("\\rfloor"),
        "/" => Some("/"),
        "\\" => Some("\\backslash"),
        _ => None,
    }
}

fn latex_nary(c: &str) -> Option<&'static str> {
    match c {
        "∫" => Some("\\int"),
        "∬" => Some("\\iint"),
        "∭" => Some("\\iiint"),
        "∮" => Some("\\oint"),
        "∑" => Some("\\sum"),
        "∏" => Some("\\prod"),
        "∐" => Some("\\coprod"),
        "⋃" => Some("\\bigcup"),
        "⋂" => Some("\\bigcap"),
        "⋁" => Some("\\bigvee"),
        "⋀" => Some("\\bigwedge"),
        "⨁" => Some("\\bigoplus"),
        "⨂" => Some("\\bigotimes"),
        "⨀" => Some("\\bigodot"),
        _ => None,
    }
}

fn latex_acc(c: &str) -> Option<&'static str> {
    match c {
        "\u{0302}" | "^" | "ˆ" => Some("\\hat"),
        "\u{0303}" | "~" | "˜" => Some("\\tilde"),
        "\u{0304}" | "¯" => Some("\\bar"),
        "\u{20D7}" | "→" => Some("\\vec"),
        "\u{0307}" | "˙" => Some("\\dot"),
        "\u{0308}" | "¨" => Some("\\ddot"),
        "\u{030C}" | "ˇ" => Some("\\check"),
        "\u{0306}" | "˘" => Some("\\breve"),
        "\u{0301}" | "´" => Some("\\acute"),
        "\u{0300}" | "`" => Some("\\grave"),
        _ => None,
    }
}

fn escape_latex_text(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            'α' => out.push_str("\\alpha "),
            'β' => out.push_str("\\beta "),
            'γ' => out.push_str("\\gamma "),
            'δ' => out.push_str("\\delta "),
            'ε' | 'ϵ' => out.push_str("\\epsilon "),
            'ζ' => out.push_str("\\zeta "),
            'η' => out.push_str("\\eta "),
            'θ' => out.push_str("\\theta "),
            'ι' => out.push_str("\\iota "),
            'κ' => out.push_str("\\kappa "),
            'λ' => out.push_str("\\lambda "),
            'μ' => out.push_str("\\mu "),
            'ν' => out.push_str("\\nu "),
            'ξ' => out.push_str("\\xi "),
            'π' => out.push_str("\\pi "),
            'ρ' => out.push_str("\\rho "),
            'σ' => out.push_str("\\sigma "),
            'τ' => out.push_str("\\tau "),
            'υ' => out.push_str("\\upsilon "),
            'φ' | 'ϕ' => out.push_str("\\phi "),
            'χ' => out.push_str("\\chi "),
            'ψ' => out.push_str("\\psi "),
            'ω' => out.push_str("\\omega "),
            'Γ' => out.push_str("\\Gamma "),
            'Δ' => out.push_str("\\Delta "),
            'Θ' => out.push_str("\\Theta "),
            'Λ' => out.push_str("\\Lambda "),
            'Ξ' => out.push_str("\\Xi "),
            'Π' => out.push_str("\\Pi "),
            'Σ' => out.push_str("\\Sigma "),
            'Φ' => out.push_str("\\Phi "),
            'Ψ' => out.push_str("\\Psi "),
            'Ω' => out.push_str("\\Omega "),
            '∞' => out.push_str("\\infty "),
            '±' => out.push_str("\\pm "),
            '×' => out.push_str("\\times "),
            '÷' => out.push_str("\\div "),
            '·' | '⋅' => out.push_str("\\cdot "),
            '≤' => out.push_str("\\le "),
            '≥' => out.push_str("\\ge "),
            '≠' => out.push_str("\\ne "),
            '≈' => out.push_str("\\approx "),
            '∈' => out.push_str("\\in "),
            '∉' => out.push_str("\\notin "),
            '⊂' => out.push_str("\\subset "),
            '⊆' => out.push_str("\\subseteq "),
            '∪' => out.push_str("\\cup "),
            '∩' => out.push_str("\\cap "),
            '∀' => out.push_str("\\forall "),
            '∃' => out.push_str("\\exists "),
            '∂' => out.push_str("\\partial "),
            '∇' => out.push_str("\\nabla "),
            '→' => out.push_str("\\to "),
            '⇒' => out.push_str("\\Rightarrow "),
            '⇔' => out.push_str("\\Leftrightarrow "),
            '−' => out.push('-'),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '\\' => out.push_str("\\backslash "),
            '_' => out.push_str("\\_"),
            '^' => out.push_str("\\textasciicircum "),
            '~' => out.push_str("\\textasciitilde "),
            '%' => out.push_str("\\%"),
            '#' => out.push_str("\\#"),
            '$' => out.push_str("\\$"),
            '&' => out.push_str("\\&"),
            _ => out.push(ch),
        }
    }
}
