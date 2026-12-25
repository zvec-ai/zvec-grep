//! Bounded support from independent definitions within a file.
use std::collections::{HashMap, HashSet};

use super::Scored;
use crate::domain::{EntityMetadata, FileId, Range, SymbolType};

const MAX_COMPACT_CONTAINER_BYTES: u64 = 16 * 1024;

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
            || (item.symbol_bonus == 0.0 && item.path_bonus == 0.0 && item.lexical_bonus < 0.08)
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
        for &index in &indices {
            let Some(EntityMetadata::Code(code)) = scored[index].hit.entity.metadata() else {
                continue;
            };
            let name = (code.declaring_scope(), code.symbol_name.as_deref());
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
        let bases = selected
            .iter()
            .map(|&i| scored[i].base.min(1.0))
            .collect::<Vec<_>>();
        let peer_count = u32::try_from(selected.len() - 1).unwrap_or(2);
        for (pos, &target) in selected.iter().enumerate() {
            let support = bases
                .iter()
                .enumerate()
                .filter(|&(other, _)| other != pos)
                .map(|(_, &base)| base)
                .sum::<f64>()
                / 2.0;
            let bonus = weight * support * scored[target].roles.factor(scored[target].overrides);
            scored[target].static_score += bonus;
            scored[target].support_bonus = bonus;
            scored[target].support_count = peer_count;
        }
    }
}

/// Reward compact enclosing containers whose multiple distinct child methods matched.
pub(super) fn apply_enclosing_child_support(scored: &mut [Scored], weight: f64) {
    let mut containers = HashMap::<FileId, Vec<(usize, u64, u64)>>::new();
    let mut children = HashMap::<FileId, Vec<(usize, u64, u64)>>::new();
    for (index, item) in scored.iter().enumerate() {
        let Some(EntityMetadata::Code(code)) = item.hit.entity.metadata() else {
            continue;
        };
        let Some((start, end)) = interval(&item.hit.entity.source_range()) else {
            continue;
        };
        match code.symbol_type {
            Some(
                SymbolType::Class | SymbolType::Interface | SymbolType::Enum | SymbolType::Module,
            ) if end - start <= MAX_COMPACT_CONTAINER_BYTES => {
                containers
                    .entry(item.hit.file.id())
                    .or_default()
                    .push((index, start, end));
            }
            Some(SymbolType::Function)
                if item.symbol_bonus > 0.0
                    || item.path_bonus > 0.0
                    || item.lexical_bonus >= 0.08 =>
            {
                children
                    .entry(item.hit.file.id())
                    .or_default()
                    .push((index, start, end));
            }
            _ => {}
        }
    }
    for (file_id, file_containers) in containers {
        let Some(mut file_children) = children.remove(&file_id) else {
            continue;
        };
        if file_children.len() < 2 {
            continue;
        }
        file_children.sort_by(|&(a, _, _), &(b, _, _)| {
            scored[b]
                .static_score
                .total_cmp(&scored[a].static_score)
                .then_with(|| scored[a].hit.rank.cmp(&scored[b].hit.rank))
        });
        for (container_idx, c_start, c_end) in file_containers {
            let mut matched = Vec::<(usize, u64, u64)>::new();
            for &(child_idx, start, end) in &file_children {
                if start >= c_start
                    && end <= c_end
                    && (end - start) < (c_end - c_start)
                    && !matched
                        .iter()
                        .any(|&(_, m_start, m_end)| start < m_end && m_start < end)
                {
                    matched.push((child_idx, start, end));
                    if matched.len() == 2 {
                        break;
                    }
                }
            }
            if matched.len() < 2 {
                continue;
            }
            let support = matched
                .iter()
                .map(|&(idx, _, _)| scored[idx].base.min(1.0))
                .sum::<f64>()
                / 2.0;
            let factor = scored[container_idx]
                .roles
                .factor(scored[container_idx].overrides);
            let target_bonus = weight * support * factor;
            if target_bonus > scored[container_idx].support_bonus {
                let delta = target_bonus - scored[container_idx].support_bonus;
                scored[container_idx].static_score += delta;
                scored[container_idx].support_bonus = target_bonus;
                scored[container_idx].support_count = scored[container_idx].support_count.max(2);
            }
        }
    }
}

pub(super) fn interval(range: &Range) -> Option<(u64, u64)> {
    range.byte_offsets().filter(|(start, end)| start < end)
}

pub(super) fn overlaps(a: &Range, b: &Range) -> bool {
    match (interval(a), interval(b)) {
        (Some((a0, a1)), Some((b0, b1))) => a0 < b1 && b0 < a1,
        _ => true,
    }
}

pub(super) fn strictly_encloses(outer: &Range, inner: &Range) -> bool {
    match (interval(outer), interval(inner)) {
        (Some((o0, o1)), Some((i0, i1))) => o0 <= i0 && i1 <= o1 && (o1 - o0) > (i1 - i0),
        _ => false,
    }
}
