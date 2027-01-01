//! Roles (`pg_authid`), memberships (`pg_auth_members`), privileges (the `*acl` columns) and
//! object owners. A login name without a role row is the bootstrap superuser. Every created
//! object has its owner recorded; the ones without are builtin.

use crate::{Catalog, Oid};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct RoleDef {
    pub oid: Oid,
    pub name: String,
    pub superuser: bool,
    pub inherit: bool,
    pub createrole: bool,
    pub createdb: bool,
    pub login: bool,
    pub replication: bool,
    pub bypassrls: bool,
    pub connlimit: i32,
    pub password: Option<String>,
    pub valid_until: Option<String>,
}

impl RoleDef {
    pub fn new(oid: Oid, name: &str) -> RoleDef {
        RoleDef {
            oid,
            name: name.to_owned(),
            superuser: false,
            inherit: true,
            createrole: false,
            createdb: false,
            login: false,
            replication: false,
            bypassrls: false,
            connlimit: -1,
            password: None,
            valid_until: None,
        }
    }
}

/// What a privilege is granted on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantObject {
    /// A table, view, materialized view or sequence, by OID.
    Relation(Oid),
    Schema(String),
    Function(Oid),
    Database,
    Type(Oid),
    /// A configuration parameter, by lower-case name (`pg_parameter_acl`).
    Parameter(String),
    /// A column of a table or view (`pg_attribute.attacl`): relation OID and attnum.
    Column(Oid, i16),
}

impl GrantObject {
    /// The relation a relation or column privilege is on.
    pub fn relation_oid(&self) -> Option<Oid> {
        match self {
            GrantObject::Relation(o) | GrantObject::Column(o, _) => Some(*o),
            _ => None,
        }
    }
}

/// One grantee's privileges on one object. `grantee` "" is PUBLIC. An object with no entry has
/// a NULL ACL (its hard-wired default privileges); GRANT and REVOKE first write those defaults
/// out. An entry for PUBLIC with no privileges is all that is left of an ACL that REVOKE
/// emptied (`{}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub object: GrantObject,
    pub grantee: String,
    pub grantor: String,
    /// Privilege letters (`aclitem` codes): a r w d D x t X U C T c m.
    pub privileges: Vec<char>,
    /// Privileges held WITH GRANT OPTION.
    pub grantable: Vec<char>,
}

/// One grantee's entry in a default ACL. `grantee` "" is PUBLIC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultItem {
    pub grantee: String,
    pub privileges: Vec<char>,
    pub grantable: Vec<char>,
}

/// One `pg_default_acl` entry: what `ALTER DEFAULT PRIVILEGES FOR ROLE role [IN SCHEMA s]`
/// grants on new objects of `kind` (`r` tables, `S` sequences, `f` functions, `T` types,
/// `n` schemas, `d` the database). A global entry (no schema) starts from the hard-wired defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultPrivilege {
    pub role: String,
    pub schema: Option<String>,
    pub kind: char,
    pub items: Vec<DefaultItem>,
}

impl DefaultPrivilege {
    /// The hard-wired default ACL of a new object of `kind` owned by `owner` (`acldefault`).
    pub fn hardwired(owner: &str, kind: char) -> Vec<DefaultItem> {
        let (own, public) = match kind {
            'S' => ("rwU", ""),
            'f' => ("X", "X"),
            'T' => ("U", "U"),
            'n' => ("UC", ""),
            'd' => ("CTc", "Tc"),
            'p' => ("sA", ""),
            _ => ("arwdDxtm", ""),
        };
        let item =
            |grantee: &str, p: &str| DefaultItem { grantee: grantee.to_owned(), privileges: p.chars().collect(), grantable: Vec::new() };
        let mut items = Vec::new();
        if !public.is_empty() {
            items.push(item("", public));
        }
        items.push(item(owner, own));
        items
    }

    /// A new entry: global ones start from the hard-wired defaults, schema ones empty.
    pub fn new(role: &str, schema: Option<&str>, kind: char) -> DefaultPrivilege {
        let items = if schema.is_none() { Self::hardwired(role, kind) } else { Vec::new() };
        DefaultPrivilege { role: role.to_owned(), schema: schema.map(str::to_owned), kind, items }
    }

    pub fn grant(&mut self, grantee: &str, privileges: &[char], grantable: bool) {
        let i = match self.items.iter().position(|x| x.grantee == grantee) {
            Some(i) => i,
            None => {
                self.items.push(DefaultItem { grantee: grantee.to_owned(), privileges: Vec::new(), grantable: Vec::new() });
                self.items.len() - 1
            }
        };
        let item = &mut self.items[i];
        for p in privileges {
            if !item.privileges.contains(p) {
                item.privileges.push(*p);
            }
            if grantable && !item.grantable.contains(p) {
                item.grantable.push(*p);
            }
        }
    }

    pub fn revoke(&mut self, grantee: &str, privileges: &[char], grant_option_only: bool) {
        for x in self.items.iter_mut().filter(|x| x.grantee == grantee) {
            x.grantable.retain(|p| !privileges.contains(p));
            if !grant_option_only {
                x.privileges.retain(|p| !privileges.contains(p));
            }
        }
        self.items.retain(|x| !x.privileges.is_empty());
    }

    /// Whether the entry adds nothing (so Postgres deletes it): a global one equal to the
    /// hard-wired defaults, a schema one with no items.
    pub fn is_default(&self) -> bool {
        if self.schema.is_some() {
            return self.items.is_empty();
        }
        let sorted = |items: &[DefaultItem]| {
            let mut v: Vec<(String, Vec<char>, Vec<char>)> = items
                .iter()
                .map(|x| {
                    let (mut p, mut g) = (x.privileges.clone(), x.grantable.clone());
                    p.sort_unstable();
                    g.sort_unstable();
                    (x.grantee.clone(), p, g)
                })
                .collect();
            v.sort();
            v
        };
        sorted(&self.items) == sorted(&Self::hardwired(&self.role, self.kind))
    }
}

/// An installed extension (`pg_extension`).
#[derive(Clone, Debug, PartialEq)]
pub struct ExtensionDef {
    pub oid: Oid,
    pub name: String,
    pub schema: String,
    pub version: String,
    /// The extensions it requires.
    pub requires: Vec<Oid>,
}

impl Catalog {
    pub fn extensions(&self) -> impl Iterator<Item = &ExtensionDef> {
        self.extensions.values()
    }

    pub fn extension(&self, name: &str) -> Option<&ExtensionDef> {
        self.extensions.get(name)
    }

    pub fn put_extension(&mut self, def: ExtensionDef) {
        self.extensions.insert(def.name.clone(), def);
    }

    pub fn drop_extension(&mut self, name: &str) -> Option<ExtensionDef> {
        let def = self.extensions.remove(name)?;
        self.set_owner(def.oid, None);
        Some(def)
    }

    pub fn roles(&self) -> impl Iterator<Item = &Arc<RoleDef>> {
        self.roles.values()
    }

    pub fn role(&self, name: &str) -> Option<&Arc<RoleDef>> {
        self.roles.get(name)
    }

    pub fn put_role(&mut self, def: RoleDef) {
        self.roles.insert(def.name.clone(), Arc::new(def));
    }

    pub fn drop_role(&mut self, name: &str) -> Option<Arc<RoleDef>> {
        self.members.retain(|(r, m, _)| r != name && m != name);
        self.drop_default_privileges_of(name);
        // What it still owns are databases dropped from a session of another database.
        self.database_owners.retain(|_, owner| owner != name);
        let dropped = self.roles.remove(name);
        if let Some(r) = &dropped {
            self.db_role_settings.retain(|(_, role), _| *role != r.oid);
        }
        dropped
    }

    /// The `pg_db_role_setting` entries: (database name or "", role OID or 0) to `name=value`s.
    pub fn db_role_settings(&self) -> impl Iterator<Item = (&(String, Oid), &Vec<String>)> {
        self.db_role_settings.iter()
    }

    /// The `name=value` entries of one (database, role) pair.
    pub fn db_role_setting(&self, database: &str, role: Oid) -> &[String] {
        self.db_role_settings.get(&(database.to_owned(), role)).map_or(&[], Vec::as_slice)
    }

    /// Replaces one (database, role) pair's entries (an empty list removes the row).
    pub fn set_db_role_setting(&mut self, database: &str, role: Oid, config: Vec<String>) {
        if config.is_empty() {
            self.db_role_settings.remove(&(database.to_owned(), role));
        } else {
            self.db_role_settings.insert((database.to_owned(), role), config);
        }
    }

    /// Renames a role everywhere it is referenced.
    pub fn rename_role(&mut self, old: &str, new: &str) {
        if let Some(r) = self.roles.remove(old) {
            let mut r = (*r).clone();
            new.clone_into(&mut r.name);
            self.roles.insert(new.to_owned(), Arc::new(r));
        }
        for m in self.members.iter_mut() {
            if m.0 == old {
                new.clone_into(&mut m.0);
            }
            if m.1 == old {
                new.clone_into(&mut m.1);
            }
        }
        for d in self.default_privileges.iter_mut() {
            if d.role == old {
                new.clone_into(&mut d.role);
            }
            for x in &mut d.items {
                if x.grantee == old {
                    new.clone_into(&mut x.grantee);
                }
            }
        }
        for g in self.grants.iter_mut() {
            if g.grantee == old {
                new.clone_into(&mut g.grantee);
            }
            if g.grantor == old {
                new.clone_into(&mut g.grantor);
            }
        }
        for o in self.owners.values_mut().chain(self.database_owners.values_mut()).chain(self.schemas.values_mut().map(|s| &mut s.owner)) {
            if o == old {
                new.clone_into(o);
            }
        }
        self.rename_policy_role(old, new);
    }

    /// (role, member, admin option): `member` is a member of `role`.
    pub fn memberships(&self) -> &[(String, String, bool)] {
        &self.members
    }

    pub fn add_member(&mut self, role: &str, member: &str, admin: bool) {
        match self.members.iter_mut().find(|(r, m, _)| r == role && m == member) {
            Some(e) => e.2 |= admin,
            None => self.members.push((role.to_owned(), member.to_owned(), admin)),
        }
    }

    pub fn remove_member(&mut self, role: &str, member: &str) -> bool {
        let before = self.members.len();
        self.members.retain(|(r, m, _)| !(r == role && m == member));
        self.members.len() != before
    }

    /// The roles `name` is a member of, directly or indirectly (itself included).
    pub fn roles_of(&self, name: &str) -> Vec<String> {
        let mut out = vec![name.to_owned()];
        let mut i = 0;
        while i < out.len() {
            let cur = out[i].clone();
            for (r, m, _) in self.members.iter() {
                if *m == cur && !out.contains(r) {
                    out.push(r.clone());
                }
            }
            i += 1;
        }
        out
    }

    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }

    /// Whether `object` has an ACL of its own (a non-NULL `relacl`, `proacl`, ...).
    pub fn has_acl(&self, object: &GrantObject) -> bool {
        self.grants.iter().any(|g| g.object == *object)
    }

    /// The entries of `object`'s ACL, in order: none for a NULL ACL and for an emptied one.
    pub fn acl(&self, object: &GrantObject) -> impl Iterator<Item = &Grant> {
        self.grants.iter().filter(move |g| g.object == *object && !g.privileges.is_empty())
    }

    /// Replaces `object`'s ACL with `items`, granted by `grantor` (no items: an empty ACL).
    pub fn set_acl(&mut self, object: &GrantObject, grantor: &str, items: Vec<DefaultItem>) {
        self.grants.retain(|g| g.object != *object);
        self.grants.extend(items.into_iter().map(|x| Grant {
            object: object.clone(),
            grantee: x.grantee,
            grantor: grantor.to_owned(),
            privileges: x.privileges,
            grantable: x.grantable,
        }));
        self.keep_empty_acl(object, grantor);
    }

    /// Records that an ACL left without entries is empty, not NULL.
    fn keep_empty_acl(&mut self, object: &GrantObject, grantor: &str) {
        if !self.has_acl(object) {
            self.grants.push(Grant {
                object: object.clone(),
                grantee: String::new(),
                grantor: grantor.to_owned(),
                privileges: Vec::new(),
                grantable: Vec::new(),
            });
        }
    }

    /// Adds privileges for a grantee on an object (merging with what the grantor gave it).
    pub fn grant(&mut self, object: GrantObject, grantee: &str, grantor: &str, privileges: &[char], grantable: bool) {
        self.grants.retain(|g| g.object != object || !g.privileges.is_empty());
        let entry = match self.grants.iter_mut().find(|g| g.object == object && g.grantee == grantee && g.grantor == grantor) {
            Some(g) => g,
            None => {
                self.grants.push(Grant {
                    object,
                    grantee: grantee.to_owned(),
                    grantor: grantor.to_owned(),
                    privileges: Vec::new(),
                    grantable: Vec::new(),
                });
                self.grants.last_mut().unwrap_or_else(|| unreachable!())
            }
        };
        for p in privileges {
            if !entry.privileges.contains(p) {
                entry.privileges.push(*p);
            }
            if grantable && !entry.grantable.contains(p) {
                entry.grantable.push(*p);
            }
        }
    }

    /// Removes privileges (or just their grant option) that a grantor `by` accepts gave. A column's ACL
    /// left without entries is NULL again; any other object's is empty.
    pub fn revoke(&mut self, object: &GrantObject, grantee: &str, by: impl Fn(&str) -> bool, privileges: &[char], grant_option_only: bool) {
        let Some(grantor) = self.grants.iter().find(|g| g.object == *object).map(|g| g.grantor.clone()) else { return };
        for g in self.grants.iter_mut().filter(|g| g.object == *object && g.grantee == grantee && by(&g.grantor)) {
            g.grantable.retain(|p| !privileges.contains(p));
            if !grant_option_only {
                g.privileges.retain(|p| !privileges.contains(p));
            }
        }
        self.grants.retain(|g| g.object != *object || !g.privileges.is_empty());
        if !matches!(object, GrantObject::Column(..)) {
            self.keep_empty_acl(object, &grantor);
        }
    }

    /// Revokes everything granted to `role` (`DROP OWNED`).
    pub fn revoke_all_from(&mut self, role: &str) {
        let held: Vec<(GrantObject, Vec<char>)> =
            self.grants.iter().filter(|g| g.grantee == role).map(|g| (g.object.clone(), g.privileges.clone())).collect();
        for (object, privileges) in held {
            self.revoke(&object, role, |_| true, &privileges, false);
        }
    }

    /// Rewrites the ACLs of the objects `on` accepts for a change of owner (`aclnewowner`): the
    /// new owner takes the old one's place as grantor and grantee, and entries that become the
    /// same grantee's from the same grantor merge.
    pub fn change_acl_owner(&mut self, on: impl Fn(&GrantObject) -> bool, old: &str, new: &str) {
        let mut out: Vec<Grant> = Vec::with_capacity(self.grants.len());
        for mut g in std::mem::take(&mut *self.grants) {
            if on(&g.object) {
                for name in [&mut g.grantee, &mut g.grantor] {
                    if name == old {
                        new.clone_into(name);
                    }
                }
                if let Some(same) = out.iter_mut().find(|x| x.object == g.object && x.grantee == g.grantee && x.grantor == g.grantor) {
                    for (to, from) in [(&mut same.privileges, &g.privileges), (&mut same.grantable, &g.grantable)] {
                        for p in from {
                            if !to.contains(p) {
                                to.push(*p);
                            }
                        }
                    }
                    continue;
                }
            }
            out.push(g);
        }
        self.grants = out.into();
    }

    /// Drops every grant on an object (when the object is dropped).
    pub fn drop_grants(&mut self, f: impl Fn(&Grant) -> bool) {
        self.grants.retain(|g| !f(g));
    }

    pub fn default_privileges(&self) -> &[DefaultPrivilege] {
        &self.default_privileges
    }

    pub fn default_privilege(&self, role: &str, schema: Option<&str>, kind: char) -> Option<&DefaultPrivilege> {
        self.default_privileges.iter().find(|d| d.role == role && d.schema.as_deref() == schema && d.kind == kind)
    }

    /// Stores an entry (replacing its predecessor); an entry that adds nothing is removed.
    pub fn put_default_privilege(&mut self, d: DefaultPrivilege) {
        self.default_privileges.retain(|x| !(x.role == d.role && x.schema == d.schema && x.kind == d.kind));
        if !d.is_default() {
            self.default_privileges.push(d);
        }
    }

    /// Removes a role's default-ACL entries and its grantee items (`DROP OWNED`).
    pub fn drop_default_privileges_of(&mut self, role: &str) {
        self.default_privileges.retain(|d| d.role != role);
        let entries = std::mem::take(&mut *self.default_privileges);
        for mut d in entries {
            d.items.retain(|x| x.grantee != role);
            self.put_default_privilege(d);
        }
    }

    /// The recorded owner of an object (None: a builtin one, the bootstrap superuser's).
    pub fn owner(&self, oid: Oid) -> Option<&str> {
        self.owners.get(&oid).map(String::as_str)
    }

    /// Sets an object's owner; a multirange type has its range type's.
    pub fn set_owner(&mut self, oid: Oid, owner: Option<&str>) {
        if let Some(crate::TypeDefKind::Range { multirange, .. }) = self.type_by_oid(oid).map(|t| &t.kind) {
            let multirange = *multirange;
            self.set_owner(multirange, owner);
        }
        match owner {
            Some(o) => {
                self.owners.insert(oid, o.to_owned());
            }
            None => {
                self.owners.remove(&oid);
            }
        }
    }

    /// The recorded owner of a database (None: the bootstrap superuser).
    pub fn database_owner(&self, database: &str) -> Option<&str> {
        self.database_owners.get(database).map(String::as_str)
    }

    /// The databases `role` owns.
    pub fn databases_owned_by(&self, role: &str) -> Vec<String> {
        self.database_owners.iter().filter(|(_, o)| *o == role).map(|(d, _)| d.clone()).collect()
    }

    /// Records a database's owner (None: the bootstrap superuser, or the database is gone).
    pub fn set_database_owner(&mut self, database: &str, owner: Option<&str>) {
        match owner {
            Some(o) => self.database_owners.insert(database.to_owned(), o.to_owned()),
            None => self.database_owners.remove(database),
        };
    }

    /// Changes a schema's owner (`pg_namespace.nspowner`); its ACL is the caller's to change.
    pub fn set_schema_owner(&mut self, schema: &str, owner: &str) {
        if let Some(s) = self.schemas.get_mut(schema) {
            owner.clone_into(&mut s.owner);
        }
    }

    /// Objects other than schemas owned by `role`, by OID. A multirange type is not one of its
    /// own: it goes with its range type.
    pub fn owned_by(&self, role: &str) -> Vec<Oid> {
        let multirange = |oid: Oid| matches!(self.type_by_oid(oid).map(|t| &t.kind), Some(crate::TypeDefKind::Multirange { .. }));
        self.owners.iter().filter(|(k, o)| *o == role && !multirange(**k)).map(|(k, _)| *k).collect()
    }
}
