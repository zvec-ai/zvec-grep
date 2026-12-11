//! Type of a local initialized by an unqualified, zero-argument method call.
//! Follow only a single declaration on the current class or its direct base.
use super::{
    IndexStore, NameIndexEntry, Resolution, ResolutionSnapshot, RuleCaches, StoredPendingRef,
    SymbolType, canonical_path, compatible_candidates, containing_entity, enclosing_function_ids,
    enclosing_type_ids, entry_by_id, file_using_aliases, project_is_visible,
    resolve_value_member_call, same_type_entity_ids, select_callable,
};
use std::collections::{HashSet, hash_map::Entry};

pub(super) fn resolve(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    name: &str,
    hits: &[&NameIndexEntry],
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<Resolution>> {
    let Some(methods) = compatible_candidates(snapshot, name, "csharp") else {
        return Ok(None);
    };
    if !matches!(
        super::super::declared_receiver_type(store, snapshot, stored, name, caches)?,
        super::super::ReceiverBinding::Absent
    ) {
        return Ok(None);
    }
    let Some(owner) = enclosing_type_ids(store, snapshot, &stored.reference.owner_id, caches)?
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    let Some(entry) = entry_by_id(snapshot, &owner) else {
        return Ok(None);
    };
    let own = same_type_entity_ids(store, snapshot, stored, entry, caches)?;
    // An outer method's local function can shadow a factory inside a nested
    // function. Check the declaration's lexical owners, excluding sibling scopes.
    let functions = enclosing_function_ids(store, snapshot, stored, caches)?;
    let mut members = Vec::new();
    for method in methods {
        if let Some(id) = containing_entity(store, &method.entity_id, caches)? {
            if functions.contains(&id) {
                return Ok(None);
            }
            members.push((id, method));
        }
    }
    let mut found: Vec<_> = members
        .iter()
        .filter(|(id, _)| own.contains(id))
        .map(|(_, m)| *m)
        .collect();
    if found.is_empty() {
        let Some(base) = direct_base(store, snapshot, &own, caches)? else {
            return Ok(None);
        };
        found.extend(
            members
                .iter()
                .filter(|(id, _)| *id == base)
                .map(|(_, m)| *m),
        );
    }
    let Some(method) = select_callable(Some(0), None, found) else {
        return Ok(None);
    };
    if method.symbol_type != Some(SymbolType::Function) || method.is_constructor {
        return Ok(None);
    }
    resolve_value_member_call(store, snapshot, stored, method, hits, caches)
}

pub(super) fn direct_base(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    own: &HashSet<String>,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<String>> {
    // The base list may live in a different partial declaration. Check
    // imports at that declaration, never the file containing the call.
    let mut bases = HashSet::new();
    for id in own {
        let Some(part) = entry_by_id(snapshot, id) else {
            continue;
        };
        let bindings = match caches.declared_bindings.entry(id.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(store.declared_bindings(id)?),
        };
        let Some(base) = bindings
            .iter()
            .find(|b| b.name == "$base_types")
            .and_then(|b| b.bound_type.split('|').next())
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(tail) = base.rsplit('.').next() else {
            continue;
        };
        let Some(candidates) = compatible_candidates(snapshot, tail, "csharp") else {
            continue;
        };
        let imports = file_using_aliases(store, part.file_id, caches)?;
        if imports
            .iter()
            .any(|import| import.alias == base || import.target == "?")
        {
            return Ok(None);
        }
        let scope = canonical_path(&part.qualified_name);
        let ns = scope.rsplit_once("::").map_or("", |(ns, _)| ns);
        for class in candidates {
            if class.symbol_type != Some(SymbolType::Class)
                || !class.declares_type
                || snapshot.is_conditional(&class.entity_id)
                || (class.has_internal_linkage && part.file_id != class.file_id)
                || !project_is_visible(snapshot, part.file_id, class.file_id, caches)
            {
                continue;
            }
            let qualified = canonical_path(&class.qualified_name);
            let base = canonical_path(&base);
            if qualified == base
                || *qualified == format!("{ns}::{base}")
                || imports.iter().any(|import| {
                    import.alias == "*"
                        && import.scope.is_none()
                        && *qualified == format!("{}::{base}", canonical_path(&import.target))
                })
            {
                bases.insert(class.entity_id.clone());
            }
        }
    }

    Ok(if bases.len() == 1 {
        bases.into_iter().next()
    } else {
        None
    })
}
