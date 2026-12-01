//! Bounded support from independent definitions within a file.
use std::collections::{HashMap, HashSet};

use super::{QueryFeatures, Scored};
use crate::domain::{Content, EntityMetadata, FileId, Language, Range, SymbolType};

pub(super) fn apply(scored: &mut [Scored], weight: f64) {
    let mut files = HashMap::<FileId, Vec<usize>>::new();
    for (index, item) in scored.iter().enumerate() {
        let Some(EntityMetadata::Code(code)) = item.hit.entity.metadata() else {
            continue;
        };
        if code
            .symbol_type
            .is_none_or(|kind| kind == SymbolType::Value)
            || code.symbol_name.is_none()
            || (item.symbol_bonus == 0.0 && item.path_bonus == 0.0)
            || interval(&item.hit.entity.source_range()).is_none()
        {
            continue;
        }
        files.entry(item.hit.file.id()).or_default().push(index);
    }
    for mut indices in files.into_values() {
        indices.sort_by(|&a, &b| {
            scored[b]
                .static_score
                .total_cmp(&scored[a].static_score)
                .then_with(|| scored[a].hit.rank.cmp(&scored[b].hit.rank))
                .then_with(|| {
                    scored[a]
                        .hit
                        .entity
                        .id()
                        .as_str()
                        .cmp(scored[b].hit.entity.id().as_str())
                })
        });
        let mut selected = Vec::<usize>::new();
        let mut names = HashSet::new();
        for index in indices {
            let Some(EntityMetadata::Code(code)) = scored[index].hit.entity.metadata() else {
                continue;
            };
            let name = (code.scope.as_deref(), code.symbol_name.as_deref());
            if names.contains(&name)
                || selected.iter().any(|&other| {
                    overlaps(
                        &scored[index].hit.entity.source_range(),
                        &scored[other].hit.entity.source_range(),
                    )
                })
            {
                continue;
            }
            names.insert(name);
            selected.push(index);
            if selected.len() == 3 {
                break;
            }
        }
        if selected.len() < 2 {
            continue;
        }
        let best = selected[0];
        let support = selected
            .iter()
            .skip(1)
            .map(|&i| scored[i].base.min(1.0))
            .sum::<f64>()
            / 2.0;
        let bonus = weight * support * scored[best].roles.factor(scored[best].overrides);
        scored[best].static_score += bonus;
        scored[best].support_bonus = bonus;
        scored[best].support_count = u32::try_from(selected.len() - 1).unwrap_or(2);
    }
}

fn interval(range: &Range) -> Option<(u64, u64)> {
    range.byte_offsets().filter(|(start, end)| start < end)
}

/// Corroborate a projected owner using two independently recalled members.
/// Only the weaker member supplies a bonus. Multiple chunks or overlapping
/// definitions therefore cannot turn a single implementation into two votes.
pub(super) fn apply_member_support(scored: &mut [Scored], query: &QueryFeatures) {
    struct Member {
        start: u64,
        end: u64,
        base: f64,
        explicit_reference: bool,
    }
    let mut scopes = HashMap::<(FileId, String), Vec<Member>>::new();
    for item in scored.iter() {
        let Some(EntityMetadata::Code(code)) = item.hit.entity.metadata() else {
            continue;
        };
        let (Some(scope), Some(_), Some((start, end))) = (
            &code.scope,
            &code.symbol_name,
            interval(&item.hit.entity.source_range()),
        ) else {
            continue;
        };
        scopes
            .entry((item.hit.file.id(), scope.clone()))
            .or_default()
            .push(Member {
                start,
                end,
                base: item.base,
                explicit_reference: matches!(
                    item.symbol_match,
                    "exact" | "qualified_exact" | "case_folded"
                ) || matches!(item.hit.entity.content(), Content::Code(text) if query.references_member_text(text)),
            });
    }
    for members in scopes.values_mut() {
        members.sort_by(|a, b| b.base.total_cmp(&a.base));
    }
    for item in scored {
        if !item
            .hit
            .entity
            .fragments()
            .iter()
            .any(|f| f.projection.is_some())
        {
            continue;
        }
        let Some(EntityMetadata::Code(code)) = item.hit.entity.metadata() else {
            continue;
        };
        let (Some(name), Some((start, end))) =
            (&code.symbol_name, interval(&item.hit.entity.source_range()))
        else {
            continue;
        };
        let separator = if code.language == Some(Language::Java) {
            "."
        } else {
            "::"
        };
        let qualified = code
            .scope
            .as_ref()
            .map_or_else(|| name.clone(), |s| format!("{s}{separator}{name}"));
        let Some(members) = scopes.get(&(item.hit.file.id(), qualified)) else {
            continue;
        };
        let mut contained = members
            .iter()
            .filter(|m| start <= m.start && m.end <= end && (m.start, m.end) != (start, end));
        if contained.clone().any(|m| m.explicit_reference) {
            continue;
        }
        let Some(first) = contained.next() else {
            continue;
        };
        if let Some(second) = contained.find(|m| m.end <= first.start || first.end <= m.start) {
            item.member_bonus = 0.5 * second.base.min(1.0) * item.roles.factor(item.overrides);
            item.static_score += item.member_bonus;
        }
    }
}

fn overlaps(a: &Range, b: &Range) -> bool {
    match (interval(a), interval(b)) {
        (Some((a0, a1)), Some((b0, b1))) => a0 < b1 && b0 < a1,
        _ => true,
    }
}
