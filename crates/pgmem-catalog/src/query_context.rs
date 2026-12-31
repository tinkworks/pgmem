//! What a stored query (a view's, a materialized view's) was analyzed with.

use crate::Catalog;
use pgmem_types::context::{Pins, with_casts, with_pins};
use std::sync::Arc;

/// PostgreSQL stores a query analyzed: its names stand for objects and its casts for conversions. pgmem analyzes
/// it again wherever it is used, with what there was when it was stored.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryContext {
    /// The effective search path: the names of the query's functions resolve against it.
    pub search_path: Vec<String>,
    /// The user-defined casts ([`Pins::casts`]).
    pins: Arc<Pins>,
}

impl QueryContext {
    /// That of a query stored now.
    pub fn new(catalog: &Catalog) -> QueryContext {
        let pins = Pins { casts: Some(catalog.casts().cloned().collect()), ..Pins::default() };
        QueryContext { search_path: catalog.resolved_search_path(), pins: Arc::new(pins) }
    }

    /// Runs `f`, which analyzes the query.
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        with_pins(&self.search_path, &self.pins, f)
    }

    /// Runs `f`, which prints the analyzed query under the session's own search path.
    pub fn printing<R>(&self, f: impl FnOnce() -> R) -> R {
        with_casts(&self.pins, f)
    }
}
