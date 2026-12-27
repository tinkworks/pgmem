//! Rewrite rules made by `CREATE RULE` (`pg_rewrite`). pgmem stores them; it does not apply them.
//! The `_RETURN` rules of views are the views' own queries and are not listed here.

use crate::{Catalog, Oid};
use pgmem_ir::{Expr, RuleEvent, Statement};
use pgmem_types::context::{Pins, with_pins};
use std::sync::Arc;

/// A rule. Its names are resolved when it is created, as a policy's are ([`crate::PolicyExpr`]).
#[derive(Clone, Debug, PartialEq)]
pub struct RuleDef {
    pub oid: Oid,
    pub name: String,
    /// The table or view the rule is on (`ev_class`).
    pub table: Oid,
    pub event: RuleEvent,
    /// `is_instead`.
    pub instead: bool,
    /// `ev_enabled`: `O`, `D`, `R` or `A`, as `pg_trigger.tgenabled`.
    pub enabled: char,
    /// `ev_qual`, over the columns of `old` and `new`.
    pub condition: Option<Expr>,
    /// `ev_action`: queries, INSERT, UPDATE, DELETE and NOTIFY; empty for `NOTHING`. Their `reg*`
    /// constants are OIDs.
    pub actions: Vec<Statement>,
    /// The search_path the rule was analyzed with.
    pub search_path: Vec<String>,
    /// The relations and functions it uses.
    pub pins: Arc<Pins>,
    /// The user objects its `reg*` constants name.
    pub constants: Vec<Oid>,
}

impl RuleDef {
    /// Runs `f`, which analyzes the rule, with its names resolved as when it was stored.
    pub fn in_context<R>(&self, f: impl FnOnce() -> R) -> R {
        with_pins(&self.search_path, &self.pins, f)
    }

    /// Whether the condition or an action uses relation `oid` (beyond being on it).
    pub fn reads(&self, oid: Oid) -> bool {
        self.pins.relations.iter().any(|(_, r)| *r == oid) || self.constants.contains(&oid)
    }

    /// Whether the condition or an action calls function `oid`.
    pub fn calls(&self, oid: Oid) -> bool {
        self.pins.functions.iter().any(|(_, f)| *f == oid) || self.constants.contains(&oid)
    }
}

impl Catalog {
    /// Rules, by OID.
    pub fn rules(&self) -> impl Iterator<Item = &Arc<RuleDef>> {
        self.rules.values()
    }

    pub fn rule_by_oid(&self, oid: Oid) -> Option<&Arc<RuleDef>> {
        self.rules.get(&oid)
    }

    /// The rules on table or view `table`, by name (the order they are applied in).
    pub fn table_rules(&self, table: Oid) -> Vec<Arc<RuleDef>> {
        let mut out: Vec<Arc<RuleDef>> = self.rules.values().filter(|r| r.table == table).cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Adds or replaces (same OID) a rule.
    pub fn put_rule(&mut self, def: RuleDef) {
        self.rules.insert(def.oid, Arc::new(def));
    }

    /// Removes a rule with its comment.
    pub fn drop_rule(&mut self, oid: Oid) -> Option<Arc<RuleDef>> {
        self.drop_comments(oid);
        self.rules.remove(&oid)
    }

    /// The rules on other relations that use relation `oid`, by OID.
    pub fn rules_reading(&self, oid: Oid) -> Vec<Arc<RuleDef>> {
        self.rules.values().filter(|r| r.table != oid && r.reads(oid)).cloned().collect()
    }

    /// The rules that call function `oid`, by OID.
    pub fn rules_calling(&self, oid: Oid) -> Vec<Arc<RuleDef>> {
        self.rules.values().filter(|r| r.calls(oid)).cloned().collect()
    }

    /// Removes the rules on a dropped table or view.
    pub(crate) fn drop_table_rules(&mut self, table: Oid) {
        let gone: Vec<Oid> = self.rules.values().filter(|r| r.table == table).map(|r| r.oid).collect();
        for oid in gone {
            self.drop_rule(oid);
        }
    }
}
