//! Kotlin has package-level functions as well as implicit receivers. Resolve
//! the receiver or import first: an unrelated workspace namesake is never a
//! fallback for an unknown type, missing import or shadowed local.

use super::{
    EdgeProvenance, GraphEdgeKind, HashSet, ImportReference, IndexStore, NameIndexEntry, Outcome,
    ResolutionSnapshot, Rule, RuleCaches, StoredPendingRef, SymbolType, bindings,
    compatible_candidates, containing_entity, entry_by_id, member_resolution, specifier_package,
};
use crate::EngineResult;

type Hit<'s> = &'s NameIndexEntry;

#[derive(Clone, Copy)]
enum MemberLookup {
    Call,
    SuperCall,
    InheritedProperty,
}

fn only<'s>(hits: &[Hit<'s>]) -> Option<Hit<'s>> {
    match hits {
        [hit] => Some(*hit),
        _ => None,
    }
}

fn import_parts(import: &str) -> (&str, &str) {
    import
        .split_once('=')
        .unwrap_or_else(|| (import.rsplit('.').next().unwrap_or(import), import))
}

fn candidates<'s>(snapshot: &'s ResolutionSnapshot, file: u32, name: &str) -> Vec<Hit<'s>> {
    compatible_candidates(snapshot, name, "kotlin")
        .unwrap_or_default()
        .into_iter()
        .filter(|hit| {
            hit.file_id == file
                || (hit.is_exported
                    && !snapshot
                        .file_path(hit.file_id)
                        .and_then(|path| std::path::Path::new(path).extension())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("kts")))
        })
        .collect()
}

fn exact<'s>(snapshot: &'s ResolutionSnapshot, file: u32, path: &str) -> Vec<Hit<'s>> {
    let tail = path.rsplit('.').next().unwrap_or(path);
    candidates(snapshot, file, tail)
        .into_iter()
        .filter(|hit| {
            specifier_package(path, &hit.qualified_name)
                .is_some_and(|pkg| hit.package.as_deref() == Some(pkg))
        })
        .collect()
}

fn qualified(package: &str, name: &str) -> String {
    if package.is_empty() {
        name.to_owned()
    } else {
        format!("{package}.{name}")
    }
}

/// An explicit import binds its local name even when the target is external.
/// Star imports are consulted only after the declaring package.
fn visible<'s>(
    snapshot: &'s ResolutionSnapshot,
    file: u32,
    package: &str,
    imports: &[ImportReference],
    name: &str,
) -> Vec<Hit<'s>> {
    let (head, suffix) = name.split_once('.').unwrap_or((name, ""));
    let mut explicit = imports
        .iter()
        .map(|i| import_parts(&i.specifier))
        .filter(|(alias, _)| *alias == head);
    if let Some((_, path)) = explicit.next() {
        if explicit.next().is_some() {
            return Vec::new();
        }
        return exact(
            snapshot,
            file,
            &if suffix.is_empty() {
                path.to_owned()
            } else {
                qualified(path, suffix)
            },
        );
    }
    let local = exact(snapshot, file, &qualified(package, name));
    if !local.is_empty() {
        return local;
    }
    if !suffix.is_empty() {
        let absolute = exact(snapshot, file, name);
        if !absolute.is_empty() {
            return absolute;
        }
    }
    imports
        .iter()
        .filter_map(|import| import.specifier.strip_suffix(".*"))
        .flat_map(|package| exact(snapshot, file, &qualified(package, name)))
        .collect()
}

struct Lookup<'a, 's> {
    store: &'a IndexStore,
    snapshot: &'s ResolutionSnapshot,
    caches: &'a mut RuleCaches,
    site: &'a StoredPendingRef,
    owners: Vec<Hit<'s>>,
}

pub(super) fn resolve(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    site: &StoredPendingRef,
    caches: &mut RuleCaches,
) -> EngineResult<Outcome> {
    let reference = &site.reference;
    if reference.ref_kind == GraphEdgeKind::Imports {
        let (_, path) = import_parts(&reference.ref_name);
        let Some(hit) = only(&exact(snapshot, site.file_id, path)) else {
            return Ok(Outcome::Deferred);
        };
        let mut resolution = member_resolution(site, hit);
        resolution.provenance = EdgeProvenance::ImportBound;
        return Ok(Outcome::Resolved {
            resolution,
            rule: Rule::ImportBound,
        });
    }
    let mut owners = Vec::new();
    let mut current = reference.owner_id.clone();
    for _ in 0..32 {
        let Some(owner) = entry_by_id(snapshot, &current) else {
            return Ok(Outcome::Deferred);
        };
        owners.push(owner);
        let Some(parent) = containing_entity(store, &current, caches)? else {
            break;
        };
        current = parent;
    }
    let mut lookup = Lookup {
        store,
        snapshot,
        caches,
        site,
        owners,
    };
    let target = match reference.ref_kind {
        GraphEdgeKind::Calls => lookup.call()?,
        GraphEdgeKind::Extends | GraphEdgeKind::Implements => {
            lookup.ty(lookup.owners[0], &reference.ref_name)?
        }
        _ => None,
    };
    Ok(match target {
        Some(hit) => Outcome::Resolved {
            resolution: member_resolution(site, hit),
            rule: Rule::Receiver,
        },
        None => Outcome::Deferred,
    })
}

impl<'s> Lookup<'_, 's> {
    fn binding(&mut self, owner: Hit<'_>, name: &str) -> EngineResult<Option<String>> {
        let site = &self.site.reference;
        let position = if name.starts_with('<') {
            (usize::MAX, usize::MAX)
        } else {
            (site.line, site.column)
        };
        bindings::declared(self.store, self.caches, &owner.entity_id, name, position)
    }

    fn named(&mut self, owner: Hit<'_>, name: &str) -> EngineResult<Vec<Hit<'s>>> {
        let imports = self.caches.imports(self.store, owner.file_id)?;
        Ok(visible(
            self.snapshot,
            owner.file_id,
            owner.package.as_deref().unwrap_or_default(),
            &imports,
            name,
        ))
    }

    fn ty(&mut self, owner: Hit<'_>, name: &str) -> EngineResult<Option<Hit<'s>>> {
        let hits = self.named(owner, name)?;
        Ok(only(&hits).filter(|hit| hit.declares_type))
    }

    fn member_candidates(&mut self, owner: Hit<'_>, name: &str) -> EngineResult<Vec<Hit<'s>>> {
        self.accessible_members(owner, name, false)
    }

    fn accessible_members(
        &mut self,
        owner: Hit<'_>,
        name: &str,
        inherited: bool,
    ) -> EngineResult<Vec<Hit<'s>>> {
        let mut result = Vec::new();
        let scope = owner.qualified_name.replace("::", ".");
        // The owning type is already pinned. A protected member is visible
        // through the subclass's implicit receiver across file boundaries.
        let inside = self.owners.iter().any(|o| o.entity_id == owner.entity_id);
        for hit in compatible_candidates(self.snapshot, name, "kotlin").unwrap_or_default() {
            if hit.file_id == owner.file_id
                && hit
                    .qualified_name
                    .rsplit_once("::")
                    .is_some_and(|(s, _)| s == scope)
                && containing_entity(self.store, &hit.entity_id, self.caches)?.as_deref()
                    == Some(&owner.entity_id)
            {
                if !inside && !hit.is_exported {
                    match self.binding(hit, "<visibility>")?.as_deref() {
                        Some("private") => continue,
                        Some("protected") if !inherited => continue,
                        _ => {}
                    }
                }
                result.push(hit);
            }
        }
        Ok(result)
    }

    fn companion(&mut self, owner: Hit<'s>) -> EngineResult<Option<Hit<'s>>> {
        let Some(name) = self.binding(owner, "<companion>")? else {
            return Ok(None);
        };
        Ok(only(&self.member_candidates(owner, &name)?))
    }

    // Read pending and resolved bases alike: the sweep writes resolutions
    // back in pages, so a parent's edge may still be pending at this call.
    fn members(
        &mut self,
        owner: Hit<'s>,
        name: &str,
        lookup: MemberLookup,
    ) -> EngineResult<Vec<Hit<'s>>> {
        let mut level = vec![owner];
        let mut seen = HashSet::new();
        for depth in 0..32 {
            let mut found = Vec::new();
            let mut next = Vec::new();
            for ty in level {
                if !seen.insert(&ty.entity_id) {
                    continue;
                }
                if depth != 0 || matches!(lookup, MemberLookup::Call) {
                    let inherited = depth > 0
                        && self
                            .owners
                            .iter()
                            .any(|scope| scope.entity_id == owner.entity_id);
                    let hits = self.accessible_members(ty, name, inherited)?;
                    // An inapplicable overload does not hide the next level.
                    // Keep all applicable hits so ambiguity still stops lookup.
                    match lookup {
                        MemberLookup::InheritedProperty => found.extend(
                            hits.into_iter()
                                .filter(|hit| hit.symbol_type == Some(SymbolType::Value)),
                        ),
                        MemberLookup::Call | MemberLookup::SuperCall => {
                            found.extend(self.applicable(&hits, None)?);
                        }
                    }
                }
                if !found.is_empty() {
                    continue;
                }
                let (resolved, pending) = self.store.inheritance_bases(&ty.entity_id)?;
                for id in resolved {
                    if let Some(base) = entry_by_id(self.snapshot, &id) {
                        next.push(base);
                    }
                }
                for base in pending {
                    if let Some(base) = self.ty(ty, &base)? {
                        next.push(base);
                    }
                }
            }
            if !found.is_empty() || next.is_empty() {
                return Ok(found);
            }
            level = next;
        }
        Ok(Vec::new())
    }

    fn matches_arity(&mut self, hit: Hit<'_>) -> EngineResult<bool> {
        let Some(count) = self.site.reference.arity else {
            return Ok(true);
        };
        let Some(total) = hit.arity.map(|arity| arity as usize) else {
            return Ok(true);
        };
        if count == total {
            return Ok(true);
        }
        let variadic = self.binding(hit, "<vararg>")?;
        let defaults = if let Some(optional) = &variadic {
            optional.parse::<usize>().unwrap_or(0) + 1
        } else {
            self.binding(hit, "<defaults>")?
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        };
        Ok(count >= total.saturating_sub(defaults) && (count <= total || variadic.is_some()))
    }

    fn applicable(
        &mut self,
        hits: &[Hit<'s>],
        extension: Option<Hit<'s>>,
    ) -> EngineResult<Vec<Hit<'s>>> {
        let mut matched = Vec::new();
        for &hit in hits {
            match hit.symbol_type {
                Some(SymbolType::Function) => {
                    let receiver = self.binding(hit, "<extension>")?;
                    match (receiver, extension) {
                        (None, None) => (),
                        (Some(receiver), Some(ty)) if self.ty(hit, &receiver)? == Some(ty) => (),
                        _ => continue,
                    }
                }
                Some(SymbolType::Class)
                    if extension.is_none() && self.binding(hit, "<object>")?.is_none() =>
                {
                    let constructors = self.member_candidates(hit, "constructor")?;
                    for constructor in &constructors {
                        if self.matches_arity(constructor)? {
                            matched.push(*constructor);
                        }
                    }
                    if hit.arity.is_none() && !constructors.is_empty() {
                        continue;
                    }
                }
                _ => continue,
            }
            if self.matches_arity(hit)? {
                matched.push(hit);
            }
        }
        Ok(matched)
    }

    fn instance_candidates(&mut self, ty: Hit<'s>, name: &str) -> EngineResult<Vec<Hit<'s>>> {
        let members = self.members(ty, name, MemberLookup::Call)?;
        if !members.is_empty() {
            return Ok(members);
        }
        let extensions = self.named(self.owners[0], name)?;
        self.applicable(&extensions, Some(ty))
    }

    fn instance(&mut self, ty: Hit<'s>, name: &str) -> EngineResult<Option<Hit<'s>>> {
        Ok(only(&self.instance_candidates(ty, name)?))
    }

    fn property_call(&mut self, property: Hit<'s>, name: &str) -> EngineResult<Option<Hit<'s>>> {
        if self.binding(property, "<object>")?.is_some() {
            return self.instance(property, name);
        }
        // Top-level, script and inherited properties use the imports at
        // their declaration, not the caller's imports.
        if let Some(bound) = self.binding(property, "<value>")?
            && let Some(ty) = self.ty(property, bound.trim_end_matches("()"))?
        {
            return self.instance(ty, name);
        }
        Ok(None)
    }

    fn qualified_call(&mut self, receiver: &str, name: &str) -> EngineResult<Option<Hit<'s>>> {
        let candidates = self.named(self.owners[0], receiver.trim_end_matches("()"))?;
        if let Some(target) = only(&candidates) {
            if target.symbol_type == Some(SymbolType::Value) && !receiver.ends_with("()") {
                return self.property_call(target, name);
            }
            if !target.declares_type {
                return Ok(None);
            }
            if receiver.ends_with("()") || self.binding(target, "<object>")?.is_some() {
                return self.instance(target, name);
            }
            if let Some(companion) = self.companion(target)? {
                return self.instance(companion, name);
            }
            let nested = self
                .member_candidates(target, name)?
                .into_iter()
                .filter(|hit| hit.declares_type)
                .collect::<Vec<_>>();
            return Ok(only(&self.applicable(&nested, None)?));
        }
        if !candidates.is_empty() {
            return Ok(None);
        }
        // A fully qualified top-level call must match a package, not an
        // arbitrary instance member with the same dotted spelling.
        let mut hits = exact(self.snapshot, self.site.file_id, &qualified(receiver, name));
        hits.retain(|hit| hit.package.as_deref() == Some(receiver));
        Ok(only(&self.applicable(&hits, None)?))
    }

    // An anonymous object is indexed under the property holding it. Its
    // methods see that receiver before the surrounding class or package.
    fn receiver_scope(&mut self, owner: Hit<'s>) -> EngineResult<bool> {
        Ok(owner.declares_type
            || (owner.symbol_type == Some(SymbolType::Value)
                && self.binding(owner, "<object>")?.is_some()))
    }

    fn call(&mut self) -> EngineResult<Option<Hit<'s>>> {
        let site = &self.site.reference;
        let name = &site.ref_name;
        let receiver = site.receiver_name.as_deref();
        let current = self.owners[0];
        if receiver == Some("this")
            && let Some(ext) = self.binding(current, "<extension>")?
        {
            let Some(ty) = self.ty(current, &ext)? else {
                return Ok(None);
            };
            return self.instance(ty, name);
        }
        // A call result such as Worker() must still respect a local Worker.
        // Likewise, a local api shadows the package in api.client. Its type
        // alone does not establish the type of the call result or property.
        let field = receiver.and_then(|r| r.strip_prefix("this."));
        let path = field.or(receiver).unwrap_or(name);
        let root = path.split_once('.').map_or(path, |(head, _)| head);
        let binding_name = root.trim_end_matches("()");
        let indirect = binding_name != path;
        for i in 0..self.owners.len() {
            let owner = self.owners[i];
            let scope = self.receiver_scope(owner)?;
            if matches!(receiver, Some("this" | "super")) {
                if scope {
                    if receiver == Some("this") {
                        return self.instance(owner, name);
                    }
                    return Ok(only(&self.members(owner, name, MemberLookup::SuperCall)?));
                }
                continue;
            }
            if field.is_some() && !scope {
                continue;
            }
            if let Some(bound) = self.binding(owner, binding_name)? {
                if receiver.is_none() && bound == "<local>" {
                    let local = self.member_candidates(owner, name)?;
                    return Ok(only(&self.applicable(&local, None)?));
                }
                if receiver.is_none() || indirect || bound == "?" {
                    return Ok(None);
                }
                if bound == "<object>" {
                    let Some(property) = only(&self.member_candidates(owner, binding_name)?) else {
                        return Ok(None);
                    };
                    return self.instance(property, name);
                }
                let Some(ty) = self.ty(current, bound.trim_end_matches("()"))? else {
                    return Ok(None);
                };
                return self.instance(ty, name);
            }
            if scope && receiver.is_some() {
                let properties =
                    self.members(owner, binding_name, MemberLookup::InheritedProperty)?;
                if !properties.is_empty() {
                    return match (only(&properties), indirect) {
                        (Some(property), false) => self.property_call(property, name),
                        _ => Ok(None),
                    };
                }
            }
            if receiver.is_none()
                && owner.symbol_type == Some(SymbolType::Function)
                && let Some(ext) = self.binding(owner, "<extension>")?
                && let Some(ty) = self.ty(owner, &ext)?
            {
                let members = self.instance_candidates(ty, name)?;
                if !members.is_empty() {
                    return Ok(only(&members));
                }
            }
            if scope && receiver.is_none() {
                let members = self.instance_candidates(owner, name)?;
                if !members.is_empty() {
                    return Ok(only(&members));
                }
                if let Some(companion) = self.companion(owner)? {
                    let members = self.member_candidates(companion, name)?;
                    if !members.is_empty() {
                        return Ok(only(&self.applicable(&members, None)?));
                    }
                }
            }
            if owner.declares_type || (scope && field.is_some()) {
                break;
            }
        }
        if let Some(receiver) = receiver {
            if field.is_some() || matches!(receiver, "this" | "super") {
                return Ok(None);
            }
            return self.qualified_call(receiver, name);
        }
        let hits = self.named(current, name)?;
        Ok(only(&self.applicable(&hits, None)?))
    }
}
