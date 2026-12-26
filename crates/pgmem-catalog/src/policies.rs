//! Row-level security: the policies of tables (`pg_policy`) and their
//! `relrowsecurity` / `relforcerowsecurity` flags, by table OID.

use crate::{Catalog, Oid};
use pgmem_ir::Expr;
use pgmem_types::context::{Pins, with_pins};
use std::sync::Arc;

/// A policy's expression. Postgres stores it analyzed; pgmem stores the text's tree with what
/// its names resolved to, so it keeps meaning the same whatever the querying session's
/// search_path and whatever the objects are called later.
#[derive(Clone, Debug, PartialEq)]
pub struct PolicyExpr {
    pub expr: Expr,
    /// The search_path it was analyzed with.
    pub search_path: Vec<String>,
    /// The relations and functions it uses, which cannot be dropped without the policy.
    pub pins: Arc<Pins>,
}

impl PolicyExpr {
    /// Runs `f`, which analyzes the expression, with its names resolved as when it was stored.
    pub fn in_context<R>(&self, f: impl FnOnce() -> R) -> R {
        with_pins(&self.search_path, &self.pins, f)
    }
}

/// A row-level security policy (`pg_policy`).
#[derive(Clone, Debug, PartialEq)]
pub struct PolicyDef {
    pub oid: Oid,
    pub name: String,
    /// The table the policy is on.
    pub table: Oid,
    /// `polcmd`: `*` ALL, `r` SELECT, `a` INSERT, `w` UPDATE, `d` DELETE.
    pub command: char,
    pub permissive: bool,
    /// The roles the policy applies to; empty for PUBLIC.
    pub roles: Vec<String>,
    /// `USING`: which existing rows are visible (`polqual`).
    pub using: Option<PolicyExpr>,
    /// `WITH CHECK`: which new rows may be written (`polwithcheck`).
    pub with_check: Option<PolicyExpr>,
}

impl PolicyDef {
    /// Whether the policy applies to statements of command `cmd` (`r`, `a`, `w`, `d`).
    pub fn applies_to(&self, cmd: char) -> bool {
        self.command == '*' || self.command == cmd
    }

    pub fn exprs(&self) -> impl Iterator<Item = &PolicyExpr> {
        self.using.iter().chain(&self.with_check)
    }

    pub fn exprs_mut(&mut self) -> impl Iterator<Item = &mut PolicyExpr> {
        self.using.iter_mut().chain(&mut self.with_check)
    }

    /// Whether an expression reads relation `oid`.
    pub fn reads(&self, oid: Oid) -> bool {
        self.exprs().any(|e| e.pins.relations.iter().any(|(_, r)| *r == oid))
    }

    /// Whether an expression calls function `oid`.
    pub fn calls(&self, oid: Oid) -> bool {
        self.exprs().any(|e| e.pins.functions.iter().any(|(_, f)| *f == oid))
    }
}

impl Catalog {
    pub fn policies(&self) -> impl Iterator<Item = &Arc<PolicyDef>> {
        self.policies.values()
    }

    /// Policies of table `oid`, by name (the order Postgres applies them in).
    pub fn table_policies(&self, oid: Oid) -> Vec<Arc<PolicyDef>> {
        let mut out: Vec<Arc<PolicyDef>> = self.policies.values().filter(|p| p.table == oid).cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn policy_by_oid(&self, oid: Oid) -> Option<&Arc<PolicyDef>> {
        self.policies.get(&oid)
    }

    pub fn put_policy(&mut self, def: PolicyDef) {
        self.policies.insert(def.oid, Arc::new(def));
    }

    pub fn drop_policy(&mut self, oid: Oid) -> Option<Arc<PolicyDef>> {
        self.comments.retain(|(_, o, _), _| *o != oid);
        self.policies.remove(&oid)
    }

    /// (`relrowsecurity`, `relforcerowsecurity`) of table `oid`.
    pub fn row_security(&self, oid: Oid) -> (bool, bool) {
        self.row_security.get(&oid).copied().unwrap_or_default()
    }

    pub fn set_row_security(&mut self, oid: Oid, enabled: Option<bool>, forced: Option<bool>) {
        let (mut e, mut f) = self.row_security(oid);
        e = enabled.unwrap_or(e);
        f = forced.unwrap_or(f);
        if e || f {
            self.row_security.insert(oid, (e, f));
        } else {
            self.row_security.remove(&oid);
        }
    }

    /// Forgets the policies and flags of a dropped table.
    pub(crate) fn drop_table_policies(&mut self, oid: Oid) {
        let dropped: Vec<Oid> = self.policies.values().filter(|p| p.table == oid).map(|p| p.oid).collect();
        for p in dropped {
            self.drop_policy(p);
        }
        self.row_security.remove(&oid);
    }

    /// The policies on other tables whose expressions read relation `oid`, by OID.
    pub fn policies_reading(&self, oid: Oid) -> Vec<Arc<PolicyDef>> {
        let mut out: Vec<Arc<PolicyDef>> = self.policies.values().filter(|p| p.table != oid && p.reads(oid)).cloned().collect();
        out.sort_by_key(|p| p.oid);
        out
    }

    /// The policies whose expressions call function `oid`, by OID.
    pub fn policies_calling(&self, oid: Oid) -> Vec<Arc<PolicyDef>> {
        self.policies.values().filter(|p| p.calls(oid)).cloned().collect()
    }

    /// Keeps policy role lists pointing at a renamed role.
    pub(crate) fn rename_policy_role(&mut self, old: &str, new: &str) {
        for p in self.policies.values_mut() {
            if p.roles.iter().any(|r| r == old) {
                let mut def = (**p).clone();
                for r in &mut def.roles {
                    if r == old {
                        new.clone_into(r);
                    }
                }
                *p = Arc::new(def);
            }
        }
    }
}
