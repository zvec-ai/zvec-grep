//! OMML (`<m:oMathPara>` and `<m:oMath>`) standalone XML normalization,
//! readable native linearization (non-OCR), and LaTeX conversion with quality gating.

use std::collections::HashMap;
use std::hash::BuildHasher;

use quick_xml::events::Event;

use crate::error::Result;
use crate::xml::{
    OoxmlNs, XmlBudget, attr_val, decode_text_event, new_ns_reader, next_resolved_event, read_attrs,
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

    // Sort prefixes deterministically for reproducible XML/fingerprints.
    let mut keys: Vec<&String> = active_xmlns.keys().collect();
    keys.sort();

    let mut injected = String::new();
    for prefix in keys {
        let Some(uri) = active_xmlns.get(prefix) else {
            continue;
        };
        let decl_pat = if prefix.is_empty() {
            "xmlns=".to_owned()
        } else {
            format!("xmlns:{prefix}=")
        };
        if !head_base.contains(&decl_pat) {
            injected.push(' ');
            injected.push_str(&decl_pat);
            injected.push('"');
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

/// Recursive OMML AST node for clean linearization & LaTeX generation.
#[derive(Debug, Clone)]
enum MathNode {
    Text(String),
    Frac {
        num: Vec<MathNode>,
        den: Vec<MathNode>,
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

fn convert_omml_children(frames: &[OmmlFrame], unsupported: &mut Option<String>) -> Vec<MathNode> {
    let mut out = Vec::new();
    for f in frames {
        convert_omml_frame(f, &mut out, unsupported);
    }
    out
}

#[allow(clippy::too_many_lines)]
fn convert_omml_frame(f: &OmmlFrame, out: &mut Vec<MathNode>, unsupported: &mut Option<String>) {
    match f.tag.as_str() {
        "t" => {
            if !f.text.is_empty() {
                out.push(MathNode::Text(f.text.clone()));
            }
        }
        "r" | "e" | "num" | "den" | "sup" | "sub" | "deg" | "fName" | "lim" | "box"
        | "borderBox" | "groupChr" | "phant" => {
            out.extend(convert_omml_children(&f.children, unsupported));
        }
        "f" => {
            let num = omml_child(f, "num")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let den = omml_child(f, "den")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            out.push(MathNode::Frac { num, den });
        }
        "sSup" => {
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let sup = omml_child(f, "sup")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            out.push(MathNode::Sup { base, sup });
        }
        "sSub" => {
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let sub = omml_child(f, "sub")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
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
            out.push(MathNode::SubSup { base, sub, sup });
        }
        "rad" => {
            let deg = omml_child(f, "deg")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            out.push(MathNode::Rad { deg, base });
        }
        "d" => {
            let beg = omml_prop_val(f, "dPr", "begChr").unwrap_or("(").to_owned();
            let end = omml_prop_val(f, "dPr", "endChr").unwrap_or(")").to_owned();
            let sep = omml_prop_val(f, "dPr", "sepChr").unwrap_or("|").to_owned();
            let items = f
                .children
                .iter()
                .filter(|c| c.tag == "e")
                .map(|e| convert_omml_children(&e.children, unsupported))
                .collect();
            out.push(MathNode::Delim {
                beg,
                end,
                sep,
                items,
            });
        }
        "nary" => {
            let chr = omml_prop_val(f, "naryPr", "chr").unwrap_or("∫").to_owned();
            let sub = omml_child(f, "sub")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let sup = omml_child(f, "sup")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            out.push(MathNode::Nary {
                chr,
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
            out.push(MathNode::Func { name, base });
        }
        "acc" => {
            let chr = omml_prop_val(f, "accPr", "chr")
                .unwrap_or("\u{0302}")
                .to_owned();
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
            out.push(MathNode::Acc { chr, base });
        }
        "bar" => {
            let pos_top = omml_prop_val(f, "barPr", "pos").is_none_or(|p| p != "bot");
            let base = omml_child(f, "e")
                .map(|c| convert_omml_children(&c.children, unsupported))
                .unwrap_or_default();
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
            out.push(MathNode::Lim { is_upp, base, lim });
        }
        "m" => {
            let rows = f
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
            out.push(MathNode::Matrix { rows });
        }
        "eqArr" => {
            let rows = f
                .children
                .iter()
                .filter(|c| c.tag == "e")
                .map(|row| convert_omml_children(&row.children, unsupported))
                .collect();
            out.push(MathNode::EqArr { rows });
        }
        "rPr" | "fPr" | "sSupPr" | "sSubPr" | "sSubSupPr" | "sPrePr" | "radPr" | "dPr"
        | "naryPr" | "funcPr" | "accPr" | "barPr" | "limLowPr" | "limUppPr" | "mPr"
        | "eqArrPr" | "oMathParaPr" | "ctrlPr" | "argPr" | "boxPr" | "borderBoxPr"
        | "groupChrPr" | "phantPr" => {}
        other => {
            if unsupported.is_none() {
                *unsupported = Some(format!("unsupported OMML element <{other}>"));
            }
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
            out.push(convert_omml_children(&f.children, unsupported));
        } else {
            collect_omml_equations(&f.children, out, unsupported);
        }
    }
}

/// Parse a standalone OMML XML fragment (`<m:oMathPara>` or `<m:oMath>`).
pub fn parse_omml_fragment(
    standalone_xml: &str,
    part: &str,
    budget: &mut XmlBudget,
) -> Result<ParsedOmml> {
    let mut reader = new_ns_reader(standalone_xml);
    let mut equations: Vec<Vec<MathNode>> = Vec::new();
    let mut unsupported: Option<String> = None;

    let mut stack: Vec<OmmlFrame> = Vec::new();
    let mut root_frames: Vec<OmmlFrame> = Vec::new();

    loop {
        let (ns, ev) = next_resolved_event(&mut reader, part, budget)?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(ev, Event::Empty(_));
                budget.check_depth(stack.len() + 1)?;
                let local = e.local_name().as_ref().to_owned();
                let xml_attrs = read_attrs(&reader, e, part, budget)?;
                let mut attrs = HashMap::new();
                if let Some(v) = attr_val(&xml_attrs, OoxmlNs::Math, "val", true) {
                    attrs.insert("val".to_owned(), v.to_owned());
                }
                if let Some(v) = attr_val(&xml_attrs, OoxmlNs::Word, "val", true) {
                    attrs.entry("val".to_owned()).or_insert_with(|| v.to_owned());
                }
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
                };
                if is_empty {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(frame);
                    } else {
                        root_frames.push(frame);
                    }
                } else {
                    stack.push(frame);
                }
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => {
                if let Some(s) = decode_text_event(&ev, part)?
                    && let Some(top) = stack.last_mut()
                    && top.tag == "t"
                {
                    top.text.push_str(&s);
                }
            }
            Event::End(_) => {
                if let Some(done) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(done);
                    } else {
                        root_frames.push(done);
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
            MathNode::Frac { num, den } => {
                out.push('(');
                render_linear_seq(num, out);
                out.push_str(")/(");
                render_linear_seq(den, out);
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
            MathNode::Frac { num, den } => {
                out.push_str("\\frac{");
                render_latex_seq(num, out);
                out.push_str("}{");
                render_latex_seq(den, out);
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
                out.push_str(latex_delim(beg));
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(latex_delim(sep));
                    }
                    render_latex_seq(item, out);
                }
                out.push_str("\\right");
                out.push_str(latex_delim(end));
            }
            MathNode::Nary {
                chr,
                sub,
                sup,
                base,
            } => {
                out.push_str(latex_nary(chr));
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
                    "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "log" | "ln" | "exp" | "lim"
                        | "max" | "min" | "arg" | "det" | "dim" | "gcd" | "sup" | "inf"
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
                let cmd = match chr.as_str() {
                    "\u{0303}" | "~" => "\\tilde",
                    "\u{0304}" | "¯" => "\\bar",
                    "\u{20D7}" | "→" => "\\vec",
                    "\u{0307}" => "\\dot",
                    "\u{0308}" => "\\ddot",
                    _ => "\\hat",
                };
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

fn latex_delim(d: &str) -> &str {
    match d {
        "" => ".",
        "{" => "\\{",
        "}" => "\\}",
        "‖" => "\\|",
        "⟨" => "\\langle",
        "⟩" => "\\rangle",
        "⌈" => "\\lceil",
        "⌉" => "\\rceil",
        "⌊" => "\\lfloor",
        "⌋" => "\\rfloor",
        other => other,
    }
}

fn latex_nary(c: &str) -> &str {
    match c {
        "∑" => "\\sum",
        "∏" => "\\prod",
        "∐" => "\\coprod",
        "∬" => "\\iint",
        "∭" => "\\iiint",
        "∮" => "\\oint",
        "⋃" => "\\bigcup",
        "⋂" => "\\bigcap",
        _ => "\\int",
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
            '%' => out.push_str("\\%"),
            '#' => out.push_str("\\#"),
            '$' => out.push_str("\\$"),
            '&' => out.push_str("\\&"),
            _ => out.push(ch),
        }
    }
}
