//! Enum labels, attributes and columns of row types that one of two open transactions renamed, for what the
//! other one defined with them. PostgreSQL's expressions hold the OID of a label and the number of an attribute;
//! pgmem's hold names, so before the merge each side gets the names the other gave
//! (`Database::set_type_names`), as it does those of schemas and functions.

use crate::enum_labels::{knows_constants_of, renamed_in_expressions};
use crate::fielddeps::FieldRename;
use pgmem_catalog::{Catalog, Oid, QualName, TypeDef, TypeDefKind};
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

/// What one side renamed since the base.
struct Names {
    /// Labels: the enum, the label's OID and its new name.
    labels: Vec<(Oid, Oid, String)>,
    fields: Vec<FieldRename>,
}

impl Names {
    fn between(base: &Catalog, side: &Catalog) -> Names {
        let mut labels = Vec::new();
        for b in base.types_unlike(side) {
            let (TypeDefKind::Enum { labels: had }, Some(TypeDefKind::Enum { labels: has })) =
                (&b.kind, side.type_by_oid(b.oid).map(|t| &t.kind))
            else {
                continue;
            };
            let renamed = has.iter().filter(|l| had.iter().any(|h| h.oid == l.oid && h.label != l.label));
            labels.extend(renamed.map(|l| (b.oid, l.oid, l.label.clone())));
        }
        Names { labels, fields: crate::fielddeps::fields_renamed(base, side) }
    }

    fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.fields.is_empty()
    }

    /// `to`, which is `base` or was changed since, with these names in its types and in what uses them. None if one
    /// is taken there, or if a definition that `base` does not have would mean something else.
    fn applied(&self, base: &Catalog, to: &Catalog) -> Option<Catalog> {
        let mut named = to.clone();
        self.rename_labels(base, &mut named)?;
        if self.fields.is_empty() {
            return Some(named);
        }
        let mut out = named.clone();
        crate::fielddeps::rename_fields(&mut out, &self.fields)?;
        // With renamed labels, some definitions of `base` differ from `named` too: they are checked as well.
        crate::rebind::means_the_same(base, &named, &out).then_some(out)
    }

    fn rename_labels(&self, base: &Catalog, catalog: &mut Catalog) -> Option<()> {
        let mut after = catalog.clone();
        let mut from: Vec<String> = Vec::new();
        for ty in self.labels.iter().map(|(ty, ..)| *ty).collect::<BTreeSet<Oid>>() {
            let Some(def) = catalog.type_by_oid(ty) else { continue };
            let mut def = TypeDef::clone(def);
            let TypeDefKind::Enum { labels } = &mut def.kind else { continue };
            for (_, oid, to) in self.labels.iter().filter(|(t, ..)| *t == ty) {
                if let Some(l) = labels.iter_mut().find(|l| l.oid == *oid && l.label != *to) {
                    from.push(std::mem::replace(&mut l.label, to.clone()));
                }
            }
            let mut seen = HashSet::new();
            if !labels.iter().all(|l| seen.insert(&l.label)) {
                return None;
            }
            after.replace_type(&QualName::new(&def.schema, &def.name), def);
        }
        if from.is_empty() {
            return Some(());
        }
        let _guard = crate::rebind::enter_types_of(catalog);
        let types = crate::usertypes::registry(&after, &HashSet::new());
        if !knows_constants_of(&catalog.definitions_since(base), catalog, &from, Arc::clone(&types)) {
            return None;
        }
        let changes = renamed_in_expressions(catalog, &from, types);
        // No expression is in the definition of an enum.
        crate::stored_exprs::store_in(&mut after, changes);
        *catalog = after;
        Some(())
    }
}

/// `base`, `ours` and `theirs`, both changed since `base`, each with the labels, attributes and columns the other
/// side renamed under their new names. None if there are none, or if a name is taken: the merge then
/// refuses what does not hold.
pub(crate) fn follow_type_names(base: &Catalog, ours: &Catalog, theirs: &Catalog) -> Option<[Catalog; 3]> {
    let (our_names, their_names) = (Names::between(base, ours), Names::between(base, theirs));
    if our_names.is_empty() && their_names.is_empty() {
        return None;
    }
    let base_of_ours = their_names.applied(base, base)?;
    let new_base = our_names.applied(&base_of_ours, &base_of_ours)?;
    Some([new_base, their_names.applied(base, ours)?, our_names.applied(base, theirs)?])
}
