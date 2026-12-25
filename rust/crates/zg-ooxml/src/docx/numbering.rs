//! `WordprocessingML` `numbering.xml` parsing and stateful multi-level list counter.
//!
//! Supports:
//! - `<w:abstractNum>` + `<w:num>` mapping
//! - `<w:lvlOverride>` + `<w:startOverride>` + `<w:lvl>` overrides
//! - `<w:lvlRestart>` (default previous level `ilvl - 1`, or explicit level, or `0` = never restart)
//! - `<w:numId w:val="0"/>` explicit numbering cancellation
//! - Multi-level `%1.%2` substitution and common `numFmt` (`decimal`, `lowerLetter`, `upperLetter`,
//!   `lowerRoman`, `upperRoman`, `bullet`, `chineseCounting`/`chineseCountingThousand`, `none`)

use std::collections::HashMap;

use quick_xml::events::Event;

use crate::error::Result;
use crate::xml::{
    McAction, OoxmlNs, XmlBudget, XmlContext, attr_val, new_ns_reader, next_resolved_event,
    read_attrs,
};

/// Single level definition (`<w:lvl>`).
#[derive(Debug, Clone)]
pub struct LevelDef {
    pub ilvl: u8,
    pub start: i64,
    pub num_fmt: String,
    pub lvl_text: String,
    /// `None` = default restart whenever `ilvl - 1` increments; `Some(0)` = never restart;
    /// `Some(k)` (1-based) = restart when level `k - 1` increments.
    pub lvl_restart: Option<u8>,
}

impl Default for LevelDef {
    fn default() -> Self {
        Self {
            ilvl: 0,
            start: 1,
            num_fmt: "decimal".to_owned(),
            lvl_text: "%1.".to_owned(),
            lvl_restart: None,
        }
    }
}

/// Abstract numbering definition (`<w:abstractNum>`).
#[derive(Debug, Clone, Default)]
pub struct AbstractNum {
    pub levels: HashMap<u8, LevelDef>,
}

/// Level override inside `<w:num>/<w:lvlOverride>`.
#[derive(Debug, Clone, Default)]
pub struct LevelOverride {
    pub start_override: Option<i64>,
    pub lvl: Option<LevelDef>,
}

/// Concrete numbering instance (`<w:num>`).
#[derive(Debug, Clone, Default)]
pub struct NumInstance {
    pub abstract_num_id: i64,
    pub overrides: HashMap<u8, LevelOverride>,
}

/// Parsed `word/numbering.xml`.
#[derive(Debug, Clone, Default)]
pub struct NumberingDefs {
    pub abstract_nums: HashMap<i64, AbstractNum>,
    pub nums: HashMap<i64, NumInstance>,
}

impl NumberingDefs {
    /// Parse `word/numbering.xml`.
    #[allow(clippy::too_many_lines)]
    pub fn parse(xml: &str, part: &str, budget: &mut XmlBudget) -> Result<Self> {
        let mut defs = Self::default();
        let mut reader = new_ns_reader(xml);
        let mut ctx = XmlContext::default();

        let mut cur_abs_id: Option<i64> = None;
        let mut cur_abs: Option<AbstractNum> = None;
        let mut cur_num_id: Option<i64> = None;
        let mut cur_num: Option<NumInstance> = None;
        let mut cur_ov_ilvl: Option<u8> = None;
        let mut cur_ov: Option<LevelOverride> = None;
        let mut cur_lvl: Option<LevelDef> = None;

        loop {
            let (ns, ev) = next_resolved_event(&mut reader, part, budget)?;
            match ev {
                Event::Start(ref e) | Event::Empty(ref e) => {
                    let is_empty = matches!(ev, Event::Empty(_));
                    let action = ctx.on_element(&reader, e, is_empty, part, budget)?;
                    if action != McAction::Process {
                        continue;
                    }
                    if ns != OoxmlNs::Word {
                        continue;
                    }
                    let local_name = e.local_name();
                    let local = local_name.as_ref();
                    let attrs = read_attrs(&reader, e, part, budget)?;

                    match local {
                        "abstractNum" if !is_empty => {
                            cur_abs_id = attr_val(&attrs, OoxmlNs::Word, "abstractNumId", true)
                                .and_then(|v| v.trim().parse::<i64>().ok());
                            cur_abs = Some(AbstractNum::default());
                        }
                        "num" if !is_empty => {
                            cur_num_id = attr_val(&attrs, OoxmlNs::Word, "numId", true)
                                .and_then(|v| v.trim().parse::<i64>().ok());
                            cur_num = Some(NumInstance::default());
                        }
                        "abstractNumId" if cur_num.is_some() => {
                            if let (Some(n), Some(v)) = (
                                cur_num.as_mut(),
                                attr_val(&attrs, OoxmlNs::Word, "val", true)
                                    .and_then(|s| s.trim().parse::<i64>().ok()),
                            ) {
                                n.abstract_num_id = v;
                            }
                        }
                        "lvlOverride" if cur_num.is_some() && !is_empty => {
                            cur_ov_ilvl = attr_val(&attrs, OoxmlNs::Word, "ilvl", true)
                                .and_then(|v| v.trim().parse::<u8>().ok());
                            cur_ov = Some(LevelOverride::default());
                        }
                        "startOverride" if cur_ov.is_some() => {
                            if let (Some(ov), Some(v)) = (
                                cur_ov.as_mut(),
                                attr_val(&attrs, OoxmlNs::Word, "val", true)
                                    .and_then(|s| s.trim().parse::<i64>().ok()),
                            ) {
                                ov.start_override = Some(v);
                            }
                        }
                        "lvl" if (cur_abs.is_some() || cur_ov.is_some()) && !is_empty => {
                            let ilvl = attr_val(&attrs, OoxmlNs::Word, "ilvl", true)
                                .and_then(|v| v.trim().parse::<u8>().ok())
                                .unwrap_or(0);
                            cur_lvl = Some(LevelDef {
                                ilvl,
                                ..LevelDef::default()
                            });
                        }
                        "start" if cur_lvl.is_some() => {
                            if let (Some(lvl), Some(v)) = (
                                cur_lvl.as_mut(),
                                attr_val(&attrs, OoxmlNs::Word, "val", true)
                                    .and_then(|s| s.trim().parse::<i64>().ok()),
                            ) {
                                lvl.start = v;
                            }
                        }
                        "numFmt" if cur_lvl.is_some() => {
                            if let (Some(lvl), Some(v)) = (
                                cur_lvl.as_mut(),
                                attr_val(&attrs, OoxmlNs::Word, "val", true),
                            ) {
                                v.clone_into(&mut lvl.num_fmt);
                            }
                        }
                        "lvlText" if cur_lvl.is_some() => {
                            if let (Some(lvl), Some(v)) = (
                                cur_lvl.as_mut(),
                                attr_val(&attrs, OoxmlNs::Word, "val", true),
                            ) {
                                v.clone_into(&mut lvl.lvl_text);
                            }
                        }
                        "lvlRestart" if cur_lvl.is_some() => {
                            if let (Some(lvl), Some(v)) = (
                                cur_lvl.as_mut(),
                                attr_val(&attrs, OoxmlNs::Word, "val", true)
                                    .and_then(|s| s.trim().parse::<u8>().ok()),
                            ) {
                                lvl.lvl_restart = Some(v);
                            }
                        }
                        _ => {}
                    }
                }
                Event::End(ref e) => {
                    let active = ctx.on_end();
                    if !active || ns != OoxmlNs::Word {
                        continue;
                    }
                    let local_name = e.local_name();
                    let local = local_name.as_ref();
                    match local {
                        "lvl" => {
                            if let Some(lvl) = cur_lvl.take() {
                                if let Some(ov) = cur_ov.as_mut() {
                                    ov.lvl = Some(lvl);
                                } else if let Some(abs) = cur_abs.as_mut() {
                                    abs.levels.insert(lvl.ilvl, lvl);
                                }
                            }
                        }
                        "lvlOverride" => {
                            if let (Some(ilvl), Some(ov), Some(num)) =
                                (cur_ov_ilvl.take(), cur_ov.take(), cur_num.as_mut())
                            {
                                num.overrides.insert(ilvl, ov);
                            }
                        }
                        "abstractNum" => {
                            if let (Some(id), Some(abs)) = (cur_abs_id.take(), cur_abs.take()) {
                                defs.abstract_nums.insert(id, abs);
                            }
                        }
                        "num" => {
                            if let (Some(id), Some(num)) = (cur_num_id.take(), cur_num.take()) {
                                defs.nums.insert(id, num);
                            }
                        }
                        _ => {}
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
        Ok(defs)
    }

    /// Resolve effective [`LevelDef`] for `(num_id, ilvl)` applying any `<w:lvlOverride>`.
    #[must_use]
    pub fn resolve_level(&self, num_id: i64, ilvl: u8) -> Option<LevelDef> {
        let num = self.nums.get(&num_id)?;
        let abs = self.abstract_nums.get(&num.abstract_num_id)?;
        let mut resolved = abs.levels.get(&ilvl).cloned().unwrap_or(LevelDef {
            ilvl,
            ..LevelDef::default()
        });
        if let Some(ov) = num.overrides.get(&ilvl) {
            if let Some(ref ov_lvl) = ov.lvl {
                resolved = ov_lvl.clone();
            }
            if let Some(start_ov) = ov.start_override {
                resolved.start = start_ov;
            }
        }
        Some(resolved)
    }
}

/// Stateful per-document list counter honoring per-`numId` isolation, `startOverride`, and `lvlRestart`.
///
/// Supports O(mutations) delta-undo checkpoints for deleted table rows (`<w:trPr>/<w:del/>`)
/// instead of cloning the full counter `HashMap` on every row (D12 / D26).
#[derive(Debug, Default, Clone)]
pub struct NumberingTracker {
    /// Keyed strictly by `num_id` so independent `<w:num>` instances sharing one `abstractNumId`
    /// never bleed counters into each other (D12).
    counters: HashMap<i64, [Option<i64>; 9]>,
    /// Undo log recording previous counter state for mutated `num_id`s while inside active checkpoints.
    undo_log: Vec<(i64, Option<[Option<i64>; 9]>)>,
    /// Nesting depth of active checkpoints (0 = no active checkpoint, zero undo-log overhead).
    checkpoint_depth: usize,
}

impl NumberingTracker {
    /// Begin an O(1) rollback checkpoint for speculative content (e.g. a table row that may be marked `<w:trPr>/<w:del/>`).
    #[must_use]
    pub fn begin_checkpoint(&mut self) -> usize {
        self.checkpoint_depth = self.checkpoint_depth.saturating_add(1);
        self.undo_log.len()
    }

    /// Commit an active checkpoint; drops accumulated undo history once outermost checkpoint closes.
    pub fn commit_checkpoint(&mut self, _mark: usize) {
        self.checkpoint_depth = self.checkpoint_depth.saturating_sub(1);
        if self.checkpoint_depth == 0 {
            self.undo_log.clear();
        }
    }

    /// Roll back all counter mutations recorded since `mark` in reverse order.
    pub fn rollback_checkpoint(&mut self, mark: usize) {
        while self.undo_log.len() > mark {
            if let Some((num_id, prev)) = self.undo_log.pop() {
                match prev {
                    Some(arr) => {
                        self.counters.insert(num_id, arr);
                    }
                    None => {
                        self.counters.remove(&num_id);
                    }
                }
            }
        }
        self.checkpoint_depth = self.checkpoint_depth.saturating_sub(1);
        if self.checkpoint_depth == 0 {
            self.undo_log.clear();
        }
    }

    /// Advance counter for `(num_id, ilvl)` and render the list marker (e.g. `"1."`, `"1.1"`, `"5."`, `"•"`).
    /// Returns `None` if `num_id <= 0` (explicit cancel) or `num_id` is undefined.
    pub fn next_marker(&mut self, defs: &NumberingDefs, num_id: i64, ilvl: u8) -> Option<String> {
        if num_id <= 0 || ilvl >= 9 {
            return None;
        }
        let _num = defs.nums.get(&num_id)?;
        let level_def = defs.resolve_level(num_id, ilvl)?;

        if self.checkpoint_depth > 0 {
            let prev = self.counters.get(&num_id).copied();
            self.undo_log.push((num_id, prev));
        }
        let arr = self.counters.entry(num_id).or_insert([None; 9]);

        // Advance current level.
        let next_val = match arr[usize::from(ilvl)] {
            None => level_def.start,
            Some(prev) => prev.saturating_add(1),
        };
        arr[usize::from(ilvl)] = Some(next_val);

        // Reset deeper levels according to each deeper level's `lvlRestart` rule.
        for deeper in (ilvl + 1)..9 {
            let deeper_def = defs.resolve_level(num_id, deeper);
            let should_restart = match deeper_def.as_ref().and_then(|d| d.lvl_restart) {
                Some(0) => false, // Explicitly never restart.
                Some(restart_1based) => ilvl < restart_1based,
                None => true, // Default: restart whenever any higher level increments.
            };
            if should_restart {
                arr[usize::from(deeper)] = None;
            }
        }

        // Format `lvlText` by substituting `%1`..`%9`.
        if level_def.num_fmt.eq_ignore_ascii_case("none") {
            return Some(String::new());
        }
        if level_def.num_fmt.eq_ignore_ascii_case("bullet") {
            let bullet = normalize_bullet(&level_def.lvl_text);
            return Some(bullet.to_owned());
        }

        let mut rendered = level_def.lvl_text.clone();
        for level_idx in 0u8..9u8 {
            let placeholder = format!("%{}", level_idx + 1);
            if !rendered.contains(&placeholder) {
                continue;
            }
            let target_def = defs.resolve_level(num_id, level_idx);
            let val = arr[usize::from(level_idx)]
                .unwrap_or_else(|| target_def.as_ref().map_or(1, |d| d.start));
            let fmt = target_def
                .as_ref()
                .map_or("decimal", |d| d.num_fmt.as_str());
            let formatted = format_counter(val, fmt);
            rendered = rendered.replace(&placeholder, &formatted);
        }
        Some(rendered)
    }
}

fn normalize_bullet(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .all(|c| ('\u{F000}'..='\u{F0FF}').contains(&c))
    {
        "•"
    } else {
        trimmed
    }
}

fn format_counter(val: i64, num_fmt: &str) -> String {
    match num_fmt {
        "lowerLetter" => format_alpha(val, false),
        "upperLetter" => format_alpha(val, true),
        "lowerRoman" => format_roman(val).to_ascii_lowercase(),
        "upperRoman" => format_roman(val),
        "decimalZero" => format!("{val:02}"),
        "chineseCounting" | "chineseCountingThousand" | "chineseLegalSimplified" => {
            format_chinese(val)
        }
        "none" => String::new(),
        _ => val.to_string(),
    }
}

fn format_alpha(val: i64, upper: bool) -> String {
    if val <= 0 {
        return val.to_string();
    }
    let idx = usize::try_from(val - 1).unwrap_or(0);
    let letter = char::from(if upper { b'A' } else { b'a' } + u8::try_from(idx % 26).unwrap_or(0));
    let repeat = (idx / 26) + 1;
    std::iter::repeat_n(letter, repeat.min(8)).collect()
}

fn format_roman(val: i64) -> String {
    if !(1..=3999).contains(&val) {
        return val.to_string();
    }
    let mut n = val;
    let table = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut out = String::new();
    for (unit, sym) in table {
        while n >= unit {
            out.push_str(sym);
            n -= unit;
        }
    }
    out
}

fn format_chinese(val: i64) -> String {
    const DIGITS: [char; 10] = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    if !(1..=99).contains(&val) {
        return val.to_string();
    }
    let u = usize::try_from(val).unwrap_or(0);
    if u < 10 {
        DIGITS[u].to_string()
    } else if u == 10 {
        "十".to_owned()
    } else if u < 20 {
        format!("十{}", DIGITS[u % 10])
    } else if u.is_multiple_of(10) {
        format!("{}十", DIGITS[u / 10])
    } else {
        format!("{}十{}", DIGITS[u / 10], DIGITS[u % 10])
    }
}
