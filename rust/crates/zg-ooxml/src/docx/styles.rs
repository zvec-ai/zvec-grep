//! `WordprocessingML` `styles.xml` parsing and OOXML-compliant style inheritance.
//!
//! Rules enforced per v2.2 §3.2–§3.3 and ECMA-376 Part 1 §17.7:
//! - Explicit `<w:outlineLvl w:val="9"/>` immediately terminates heading inheritance and name fallback.
//! - Styles without `<w:basedOn>` are inheritance roots (they NEVER implicitly chain to default style).
//! - Only paragraphs missing `<w:pStyle>` inherit from the default paragraph style (`w:default="1"`).
//! - Built-in heading name fallback (`Heading1..9` / `heading 1..9`) applies per-paragraph ONLY when
//!   effective `outlineLvl` is `None` (not `Some(9)`).
//! - Toggle properties (`w:vanish`) follow OOXML toggle resolution: docDefaults baseline, style-chain
//!   toggle, and direct run override (`val="0"` explicitly turns off inherited vanish).

use std::collections::{HashMap, HashSet};

use quick_xml::events::Event;

use crate::error::Result;
use crate::xml::{
    McAction, OoxmlNs, XmlBudget, XmlContext, attr_val, new_ns_reader, next_resolved_event,
    parse_on_off_attr, read_attrs,
};

/// Paragraph numbering reference (`<w:numPr>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumPr {
    pub num_id: Option<i64>,
    pub ilvl: Option<u8>,
}

/// Raw style definition extracted from `styles.xml`.
#[derive(Debug, Clone, Default)]
pub struct StyleDef {
    pub style_id: String,
    pub style_type: StyleKind,
    pub name: Option<String>,
    pub is_default: bool,
    pub based_on: Option<String>,
    /// Raw `<w:outlineLvl w:val="N"/>` (`0..=8` = heading level 1..=9, `9` = explicit body text).
    pub outline_lvl: Option<u8>,
    /// Style-level `<w:numPr>`.
    pub num_pr: Option<NumPr>,
    /// Style-level `<w:rPr>/<w:vanish>` (`Some(true)` = toggle/on, `Some(false)` = explicit off).
    pub vanish: Option<bool>,
}

/// OOXML style type (`w:type`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StyleKind {
    #[default]
    Paragraph,
    Character,
    Table,
    Numbering,
    Other,
}

/// Resolved effective paragraph style attributes after walking `<w:basedOn>`.
#[derive(Debug, Clone, Default)]
pub struct EffectiveParagraphStyle {
    /// Effective `outlineLvl` (`0..=8` heading, `9` explicit body text, `None` unset).
    pub outline_lvl: Option<u8>,
    /// Effective `numPr` inherited through the style chain.
    pub num_pr: Option<NumPr>,
    /// Effective `vanish` inherited from docDefaults + paragraph style chain.
    pub vanish: bool,
    /// True if any style in this chain is a TOC style (`TOC1..9` / `toc 1..9`).
    pub is_toc: bool,
    /// Built-in heading level (1..=9) inferred from style ID / name (used ONLY if `outline_lvl.is_none()`).
    pub builtin_heading_level: Option<u8>,
}

/// Parsed `word/styles.xml` stylesheet with bounded, cycle-safe inheritance resolution.
#[derive(Debug, Clone, Default)]
pub struct StyleSheet {
    pub doc_default_outline_lvl: Option<u8>,
    pub doc_default_vanish: bool,
    pub default_paragraph_style_id: Option<String>,
    pub styles: HashMap<String, StyleDef>,
    max_depth: usize,
}

/// Endomorphism over `bool` representing OOXML ECMA-376 §17.7.3 toggle-property composition
/// across a character-style inheritance chain before applying to a base paragraph visibility state.
///
/// Crucially distinguishes:
/// - `Identity`: zero or even number of toggles with no explicit `false` override (`x -> x`)
/// - `Toggle`: odd number of toggles with no explicit `false` override (`x -> !x`)
/// - `ForceFalse`: explicitly cleared to `false` (`x -> false`)
/// - `ForceTrue`: cleared to `false` then toggled odd number of times (`x -> true`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToggleTransform {
    #[default]
    Identity,
    Toggle,
    ForceFalse,
    ForceTrue,
}

impl ToggleTransform {
    /// Compose this transform with the next style layer's toggle setting (`Some(true)` = toggle,
    /// `Some(false)` = explicit off, `None` = unchanged).
    #[must_use]
    pub const fn compose(self, incoming: Option<bool>) -> Self {
        match incoming {
            None => self,
            Some(false) => Self::ForceFalse,
            Some(true) => match self {
                Self::Identity => Self::Toggle,
                Self::Toggle => Self::Identity,
                Self::ForceFalse => Self::ForceTrue,
                Self::ForceTrue => Self::ForceFalse,
            },
        }
    }

    /// Apply this character-style transform to the resolved base paragraph `vanish` state.
    #[must_use]
    pub const fn apply(self, base: bool) -> bool {
        match self {
            Self::Identity => base,
            Self::Toggle => !base,
            Self::ForceFalse => false,
            Self::ForceTrue => true,
        }
    }
}

impl StyleSheet {
    /// Parse `word/styles.xml`.
    #[allow(clippy::too_many_lines)]
    pub fn parse(
        xml: &str,
        part: &str,
        budget: &mut XmlBudget,
        max_style_depth: usize,
    ) -> Result<Self> {
        let mut sheet = Self {
            max_depth: max_style_depth.max(1),
            ..Self::default()
        };
        let mut reader = new_ns_reader(xml);
        let mut ctx = XmlContext::default();

        // Parse states inside `styles.xml`.
        let mut in_doc_defaults = false;
        let mut in_default_para_pr = false;
        let mut in_default_run_pr = false;
        let mut cur_style: Option<StyleDef> = None;
        let mut in_style_para_pr = false;
        let mut in_style_run_pr = false;
        let mut in_style_num_pr = false;
        let mut cur_num_pr = NumPr {
            num_id: None,
            ilvl: None,
        };
        let mut ignore_change_depth: Option<usize> = None;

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
                    if action != McAction::Process {
                        continue;
                    }
                    if ignore_change_depth.is_some() {
                        continue;
                    }

                    if ns != OoxmlNs::Word {
                        continue;
                    }
                    let local_name = e.local_name();
                    let local = local_name.as_ref();
                    if matches!(
                        local,
                        "pPrChange" | "rPrChange" | "tblPrChange" | "trPrChange" | "tcPrChange"
                    ) {
                        if !is_empty {
                            ignore_change_depth = Some(cur_depth);
                        }
                        continue;
                    }

                    let attrs = read_attrs(&reader, e, part, budget)?;
                    match local {
                        "docDefaults" if !is_empty => in_doc_defaults = true,
                        "pPrDefault" if in_doc_defaults && !is_empty => in_default_para_pr = true,
                        "rPrDefault" if in_doc_defaults && !is_empty => in_default_run_pr = true,
                        "style" => {
                            let style_id = attr_val(&attrs, OoxmlNs::Word, "styleId", true)
                                .unwrap_or_default()
                                .to_owned();
                            let style_type = match attr_val(&attrs, OoxmlNs::Word, "type", true) {
                                Some("paragraph") | None => StyleKind::Paragraph,
                                Some("character") => StyleKind::Character,
                                Some("table") => StyleKind::Table,
                                Some("numbering") => StyleKind::Numbering,
                                Some(_) => StyleKind::Other,
                            };
                            let is_default = attr_val(&attrs, OoxmlNs::Word, "default", true)
                                .and_then(crate::xml::parse_on_off_str)
                                .unwrap_or(false);
                            let def = StyleDef {
                                style_id,
                                style_type,
                                is_default,
                                ..StyleDef::default()
                            };
                            if is_empty {
                                sheet.insert_style(def);
                            } else {
                                cur_style = Some(def);
                            }
                        }
                        "name" if cur_style.is_some() => {
                            if let (Some(st), Some(val)) = (
                                cur_style.as_mut(),
                                attr_val(&attrs, OoxmlNs::Word, "val", true),
                            ) {
                                st.name = Some(val.to_owned());
                            }
                        }
                        "basedOn" if cur_style.is_some() => {
                            if let (Some(st), Some(val)) = (
                                cur_style.as_mut(),
                                attr_val(&attrs, OoxmlNs::Word, "val", true),
                            ) {
                                st.based_on = Some(val.to_owned());
                            }
                        }
                        "pPr" if cur_style.is_some() && !is_empty => in_style_para_pr = true,
                        "rPr" if cur_style.is_some() && !in_style_para_pr && !is_empty => {
                            in_style_run_pr = true;
                        }
                        "numPr" if in_style_para_pr => {
                            if !is_empty {
                                in_style_num_pr = true;
                                cur_num_pr = NumPr {
                                    num_id: None,
                                    ilvl: None,
                                };
                            }
                        }
                        "numId" if in_style_num_pr => {
                            if let Some(val) = attr_val(&attrs, OoxmlNs::Word, "val", true) {
                                cur_num_pr.num_id = val.trim().parse::<i64>().ok();
                            }
                        }
                        "ilvl" if in_style_num_pr => {
                            if let Some(val) = attr_val(&attrs, OoxmlNs::Word, "val", true) {
                                cur_num_pr.ilvl = val.trim().parse::<u8>().ok();
                            }
                        }
                        "outlineLvl" => {
                            if let Some(val) = attr_val(&attrs, OoxmlNs::Word, "val", true)
                                && let Ok(lvl) = val.trim().parse::<u8>()
                            {
                                let clamped = lvl.min(9);
                                if in_style_para_pr {
                                    if let Some(st) = cur_style.as_mut() {
                                        st.outline_lvl = Some(clamped);
                                    }
                                } else if in_default_para_pr {
                                    sheet.doc_default_outline_lvl = Some(clamped);
                                }
                            }
                        }
                        "vanish" => {
                            let val = parse_on_off_attr(&attrs, OoxmlNs::Word, "val");
                            if in_style_run_pr {
                                if let Some(st) = cur_style.as_mut() {
                                    st.vanish = Some(val);
                                }
                            } else if in_default_run_pr {
                                sheet.doc_default_vanish = val;
                            }
                        }
                        _ => {}
                    }
                }
                Event::End(ref e) => {
                    let ending_depth = ctx.depth();
                    let active = ctx.on_end();
                    if let Some(ign) = ignore_change_depth {
                        if ending_depth <= ign {
                            ignore_change_depth = None;
                        }
                        continue;
                    }
                    if !active {
                        continue;
                    }
                    if ns != OoxmlNs::Word {
                        continue;
                    }
                    let local_name = e.local_name();
                    let local = local_name.as_ref();
                    match local {
                        "docDefaults" => {
                            in_doc_defaults = false;
                            in_default_para_pr = false;
                            in_default_run_pr = false;
                        }
                        "pPrDefault" => in_default_para_pr = false,
                        "rPrDefault" => in_default_run_pr = false,
                        "numPr" if in_style_num_pr => {
                            in_style_num_pr = false;
                            if let Some(st) = cur_style.as_mut() {
                                st.num_pr = Some(cur_num_pr);
                            }
                        }
                        "pPr" if in_style_para_pr => {
                            in_style_para_pr = false;
                            in_style_num_pr = false;
                        }
                        "rPr" if in_style_run_pr => in_style_run_pr = false,
                        "style" => {
                            if let Some(st) = cur_style.take() {
                                sheet.insert_style(st);
                            }
                            in_style_para_pr = false;
                            in_style_run_pr = false;
                            in_style_num_pr = false;
                        }
                        _ => {}
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
        Ok(sheet)
    }

    fn insert_style(&mut self, style: StyleDef) {
        if style.style_id.is_empty() {
            return;
        }
        if style.style_type == StyleKind::Paragraph
            && style.is_default
            && self.default_paragraph_style_id.is_none()
        {
            self.default_paragraph_style_id = Some(style.style_id.clone());
        }
        self.styles.insert(style.style_id.clone(), style);
    }

    /// Resolve effective paragraph style attributes for an optional `<w:pStyle w:val="..."/>`.
    ///
    /// - If `p_style_id` is `Some(id)`: walks ONLY `basedOn` chain starting at `id` (never falls back to default style!).
    /// - If `p_style_id` is `None`: walks from `default_paragraph_style_id` (if defined).
    #[must_use]
    pub fn resolve_paragraph_style(&self, p_style_id: Option<&str>) -> EffectiveParagraphStyle {
        let start_id = match p_style_id {
            Some(id) => Some(id),
            None => self.default_paragraph_style_id.as_deref(),
        };

        let mut chain: Vec<&StyleDef> = Vec::new();
        if let Some(mut cur_id) = start_id {
            let mut visited: HashSet<&str> = HashSet::new();
            for _ in 0..self.max_depth {
                if !visited.insert(cur_id) {
                    break; // Cycle detected safely.
                }
                let Some(def) = self.styles.get(cur_id) else {
                    break;
                };
                if def.style_type != StyleKind::Paragraph {
                    break;
                }
                chain.push(def);
                match def.based_on.as_deref() {
                    Some(parent) => cur_id = parent,
                    None => break, // No `basedOn` = inheritance tree root!
                }
            }
        }

        // Apply from base (docDefaults -> ancestor -> child) so child overrides ancestor.
        let mut eff = EffectiveParagraphStyle {
            outline_lvl: self.doc_default_outline_lvl,
            num_pr: None,
            vanish: self.doc_default_vanish,
            is_toc: false,
            builtin_heading_level: None,
        };

        for st in chain.iter().rev() {
            if let Some(lvl) = st.outline_lvl {
                eff.outline_lvl = Some(lvl);
            }
            if let Some(np) = st.num_pr {
                let merged = eff.num_pr.get_or_insert(NumPr {
                    num_id: None,
                    ilvl: None,
                });
                if np.num_id.is_some() {
                    merged.num_id = np.num_id;
                }
                if np.ilvl.is_some() {
                    merged.ilvl = np.ilvl;
                }
            }
            if let Some(v) = st.vanish {
                eff.vanish = apply_toggle(eff.vanish, v);
            }
            if is_toc_style(st) {
                eff.is_toc = true;
            }
            if let Some(h) = builtin_heading_level(st) {
                eff.builtin_heading_level = Some(h);
            }
        }

        // Also detect raw style ID fallback when `styles.xml` omits the built-in style definition.
        if chain.is_empty()
            && let Some(raw_id) = start_id
        {
            if is_toc_name(raw_id) {
                eff.is_toc = true;
            }
            eff.builtin_heading_level = parse_builtin_heading_name(raw_id);
        }

        eff
    }

    /// Resolve effective character-style `vanish` toggle transform (`ToggleTransform`),
    /// preserving exact identity vs toggle vs force-off vs force-on semantics across arbitrary
    /// `basedOn` chains (ECMA-376 §17.7.3 / D05 / T29).
    #[must_use]
    pub fn resolve_character_vanish(&self, r_style_id: Option<&str>) -> ToggleTransform {
        let Some(mut cur_id) = r_style_id else {
            return ToggleTransform::Identity;
        };
        let mut chain: Vec<&StyleDef> = Vec::new();
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..self.max_depth {
            if !visited.insert(cur_id) {
                break;
            }
            let Some(def) = self.styles.get(cur_id) else {
                break;
            };
            if def.style_type != StyleKind::Character {
                break;
            }
            chain.push(def);
            match def.based_on.as_deref() {
                Some(parent) => cur_id = parent,
                None => break,
            }
        }
        let mut transform = ToggleTransform::Identity;
        for st in chain.iter().rev() {
            transform = transform.compose(st.vanish);
        }
        transform
    }

    /// Resolve final effective heading level (1..=9) for a paragraph given its resolved style
    /// and optional direct paragraph `<w:outlineLvl w:val="N"/>`.
    #[must_use]
    pub fn resolve_heading_level(
        eff_style: &EffectiveParagraphStyle,
        direct_outline_lvl: Option<u8>,
    ) -> Option<u8> {
        if eff_style.is_toc {
            return None;
        }
        // Direct paragraph outlineLvl always wins; 9 explicitly forces body text!
        if let Some(direct) = direct_outline_lvl {
            return if direct <= 8 { Some(direct + 1) } else { None };
        }
        if let Some(style_lvl) = eff_style.outline_lvl {
            return if style_lvl <= 8 {
                Some(style_lvl + 1)
            } else {
                None
            };
        }
        // Per-paragraph fallback ONLY when effective outlineLvl is completely unset (not 9).
        eff_style.builtin_heading_level
    }

    /// Resolve final effective `vanish` visibility for a run per OOXML toggle-property semantics:
    /// 1. Base from `docDefaults` + paragraph style chain (`para_vanish`)
    /// 2. Character style toggle transform (`char_style_vanish`)
    /// 3. Direct run `<w:vanish>` (`Some(false)` explicitly forces visible; `Some(true)` forces hidden).
    #[must_use]
    pub const fn resolve_run_vanish(
        para_vanish: bool,
        char_style_vanish: ToggleTransform,
        direct_run_vanish: Option<bool>,
    ) -> bool {
        let after_char = char_style_vanish.apply(para_vanish);
        match direct_run_vanish {
            None => after_char,
            // Direct run `<w:vanish w:val="0"/>` explicitly overrides to false; `<w:vanish/>` forces true.
            Some(v) => v,
        }
    }
}

/// ECMA-376 §17.7.3 toggle-property combination across style hierarchy layers:
/// - `incoming == false` explicitly clears to `false`.
/// - `incoming == true` toggles (`!current`) when combining style layers per OOXML toggle rules.
const fn apply_toggle(current: bool, incoming: bool) -> bool {
    if incoming { !current } else { false }
}

fn is_toc_style(st: &StyleDef) -> bool {
    is_toc_name(&st.style_id) || st.name.as_deref().is_some_and(is_toc_name)
}

fn is_toc_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("toc") {
        let rest = rest.trim();
        return rest.is_empty()
            || matches!(
                rest,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "heading"
            );
    }
    false
}

fn builtin_heading_level(st: &StyleDef) -> Option<u8> {
    parse_builtin_heading_name(&st.style_id)
        .or_else(|| st.name.as_deref().and_then(parse_builtin_heading_name))
}

fn parse_builtin_heading_name(name: &str) -> Option<u8> {
    let lower = name.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("heading")?.trim();
    let lvl = rest.parse::<u8>().ok()?;
    (1..=9).contains(&lvl).then_some(lvl)
}
