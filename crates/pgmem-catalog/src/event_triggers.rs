//! Event triggers (`pg_event_trigger`). pgmem stores them; it does not fire them.

use crate::{Catalog, Oid};
use std::sync::Arc;

/// An event trigger (`pg_event_trigger` row).
#[derive(Clone, Debug, PartialEq)]
pub struct EventTriggerDef {
    pub oid: Oid,
    pub name: String,
    /// `evtevent`: `ddl_command_start`, `ddl_command_end`, `sql_drop`, `table_rewrite` or `login`.
    pub event: String,
    pub function: Oid,
    /// `evtenabled`: `O`, `D`, `R` or `A`, as `pg_trigger.tgenabled`.
    pub enabled: char,
    /// `evttags`: the upper-cased command tags of `WHEN TAG IN (...)`; empty without one.
    pub tags: Vec<String>,
}

impl Catalog {
    /// Event triggers, by OID.
    pub fn event_triggers(&self) -> impl Iterator<Item = &Arc<EventTriggerDef>> {
        self.event_triggers.values()
    }

    pub fn event_trigger_by_oid(&self, oid: Oid) -> Option<&Arc<EventTriggerDef>> {
        self.event_triggers.get(&oid)
    }

    pub fn find_event_trigger(&self, name: &str) -> Option<&Arc<EventTriggerDef>> {
        self.event_triggers.values().find(|t| t.name == name)
    }

    /// Adds or replaces (same OID) an event trigger.
    pub fn put_event_trigger(&mut self, def: EventTriggerDef) {
        self.event_triggers.insert(def.oid, Arc::new(def));
    }

    /// Removes an event trigger with its comment and owner.
    pub fn drop_event_trigger(&mut self, oid: Oid) -> Option<Arc<EventTriggerDef>> {
        self.drop_comments(oid);
        self.owners.remove(&oid);
        self.event_triggers.remove(&oid)
    }

    /// Removes the event triggers that run function `function`, which is being dropped.
    pub(crate) fn drop_event_triggers_of(&mut self, function: Oid) {
        let gone: Vec<Oid> = self.event_triggers.values().filter(|t| t.function == function).map(|t| t.oid).collect();
        for oid in gone {
            self.drop_event_trigger(oid);
        }
    }
}
