//! Aggregates (`pg_aggregate`): the part of a [`crate::FunctionDef`] that makes it one.

use crate::Oid;
use pgmem_types::Type;

/// What `CREATE AGGREGATE` defines. Functions are OIDs, of user functions or of builtin ones; 0 is
/// none.
#[derive(Clone, Debug, PartialEq)]
pub struct AggregateDef {
    /// `aggkind`: `n` (normal), `o` (ordered-set) or `h` (hypothetical-set).
    pub kind: char,
    /// `aggnumdirectargs`: the arguments before `ORDER BY`; 0 for a normal aggregate.
    pub direct_args: usize,
    /// `aggcombinefn`.
    pub combine: Oid,
    /// `aggsortop`.
    pub sort_operator: Oid,
    /// How a plain call runs.
    pub plain: AggregateSteps,
    /// The moving-aggregate implementation (`mstype` and the options that go with it).
    pub moving: Option<MovingAggregate>,
}

/// One implementation of an aggregate: a state, and the functions that make the result of it.
#[derive(Clone, Debug, PartialEq)]
pub struct AggregateSteps {
    /// `aggtransfn`, `aggmtransfn`.
    pub transition: Oid,
    /// `aggfinalfn`, `aggmfinalfn`.
    pub finish: Oid,
    /// `aggfinalextra`, `aggmfinalextra`: the final function also gets a NULL per argument.
    pub finish_extra: bool,
    /// `aggfinalmodify`, `aggmfinalmodify`: `r`, `s` or `w`.
    pub finish_modify: char,
    /// `aggtranstype`, `aggmtranstype`.
    pub state: Type,
    /// `aggtransspace`, `aggmtransspace`.
    pub space: i32,
    /// `agginitval`, `aggminitval`: the first state, as text.
    pub initial: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MovingAggregate {
    pub steps: AggregateSteps,
    /// `aggminvtransfn`.
    pub inverse: Oid,
}

impl AggregateDef {
    /// The functions it calls, without 0 and duplicates.
    pub fn functions(&self) -> Vec<Oid> {
        let moving = self.moving.iter().flat_map(|m| [m.steps.transition, m.inverse, m.steps.finish]);
        let mut out = Vec::new();
        for f in [self.plain.transition, self.plain.finish, self.combine].into_iter().chain(moving) {
            if f != 0 && !out.contains(&f) {
                out.push(f);
            }
        }
        out
    }
}
