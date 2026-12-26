//! `pg_aggregate`: the aggregates of PostgreSQL, recorded by `scripts/record-catalog.sh`, and those
//! of `CREATE AGGREGATE`.

use super::{Spec, boolean, ch, oid, snapshot, txt};
use crate::eval::EvalCtx;
use crate::plan::Row;
use pgmem_catalog::{AggregateDef, AggregateSteps};
use pgmem_types::{RegKind, SqlResult, Value};

pub(super) const PG_AGGREGATE: &str = "aggfnoid:regproc, aggkind:\"char\", aggnumdirectargs:int2, aggtransfn:regproc, \
    aggfinalfn:regproc, aggcombinefn:regproc, aggserialfn:regproc, aggdeserialfn:regproc, aggmtransfn:regproc, \
    aggminvtransfn:regproc, aggmfinalfn:regproc, aggfinalextra:bool, aggmfinalextra:bool, aggfinalmodify:\"char\", \
    aggmfinalmodify:\"char\", aggsortop:oid, aggtranstype:oid, aggtransspace:int4, aggmtranstype:oid, aggmtransspace:int4, \
    agginitval:text, aggminitval:text";

/// `aggfnoid`, flags (`aggkind`, `aggfinalmodify`, `aggmfinalmodify`, then `x` for `aggfinalextra` and
/// `m` for `aggmfinalextra`), `aggnumdirectargs`, the functions from `aggtransfn` to `aggmfinalfn`,
/// `aggsortop`, `aggtranstype`, `aggtransspace`, `aggmtranstype`, `aggmtransspace`, `agginitval`,
/// `aggminitval`. An empty or missing field is 0 or NULL.
const PG_AGGREGATE_DATA: &str = include_str!("pg_aggregate.tsv");

/// `aggnumdirectargs` of an ordered-set aggregate of PostgreSQL; None for other functions.
pub(super) fn builtin_direct_arguments(proc_oid: u32) -> Option<usize> {
    let number = proc_oid.to_string();
    let line = PG_AGGREGATE_DATA.lines().find(|l| l.split('\t').next() == Some(&number))?;
    let mut fields = line.split('\t').skip(1);
    let ordered = !fields.next()?.starts_with('n');
    ordered.then(|| fields.next().and_then(|n| n.parse().ok()).unwrap_or(0))
}

pub(super) fn pg_aggregate(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_AGGREGATE);
    let function = |o: u32| Value::Reg(RegKind::Proc, o, crate::reg::reg_name(RegKind::Proc, o, m.catalog, &ctx.env.user));
    let mut rows: Vec<Row> = PG_AGGREGATE_DATA.lines().map(|l| builtin_row(&s, l, &function)).collect();
    rows.extend(m.catalog.functions().filter_map(|f| Some(user_row(&s, f.oid, f.aggregate.as_ref()?, &function))));
    Ok(rows)
}

fn builtin_row(s: &Spec, line: &str, function: &dyn Fn(u32) -> Value) -> Row {
    let fields: Vec<&str> = line.split('\t').collect();
    let field = |i: usize| fields.get(i).copied().unwrap_or("");
    let number = |i: usize| field(i).parse().unwrap_or(0);
    let int4 = |i: usize| Value::Int4(field(i).parse().unwrap_or(0));
    let text = |i: usize| if field(i).is_empty() { Value::Null } else { txt(field(i)) };
    let flag = |i: usize| ch(field(1).chars().nth(i).unwrap_or('\0'));
    let has = |c: char| boolean(field(1).chars().skip(3).any(|f| f == c));
    s.row(vec![
        ("aggfnoid", function(number(0))),
        ("aggkind", flag(0)),
        ("aggnumdirectargs", Value::Int2(field(2).parse().unwrap_or(0))),
        ("aggtransfn", function(number(3))),
        ("aggfinalfn", function(number(4))),
        ("aggcombinefn", function(number(5))),
        ("aggserialfn", function(number(6))),
        ("aggdeserialfn", function(number(7))),
        ("aggmtransfn", function(number(8))),
        ("aggminvtransfn", function(number(9))),
        ("aggmfinalfn", function(number(10))),
        ("aggfinalextra", has('x')),
        ("aggmfinalextra", has('m')),
        ("aggfinalmodify", flag(1)),
        ("aggmfinalmodify", flag(2)),
        ("aggsortop", oid(number(11))),
        ("aggtranstype", oid(number(12))),
        ("aggtransspace", int4(13)),
        ("aggmtranstype", oid(number(14))),
        ("aggmtransspace", int4(15)),
        ("agginitval", text(16)),
        ("aggminitval", text(17)),
    ])
}

fn user_row(s: &Spec, aggregate: u32, a: &AggregateDef, function: &dyn Fn(u32) -> Value) -> Row {
    let moving = a.moving.as_ref();
    let steps = moving.map(|m| &m.steps);
    let of_moving = |f: fn(&AggregateSteps) -> u32| steps.map_or(0, f);
    // PostgreSQL stores the default of an implementation that is not there.
    let default_modify = if a.kind == 'n' { 'r' } else { 'w' };
    let initial = |steps: Option<&AggregateSteps>| steps.and_then(|s| s.initial.clone()).map_or(Value::Null, Value::Text);
    s.row(vec![
        ("aggfnoid", function(aggregate)),
        ("aggkind", ch(a.kind)),
        ("aggnumdirectargs", super::int2(a.direct_args)),
        ("aggtransfn", function(a.plain.transition)),
        ("aggfinalfn", function(a.plain.finish)),
        ("aggcombinefn", function(a.combine)),
        ("aggserialfn", function(0)),
        ("aggdeserialfn", function(0)),
        ("aggmtransfn", function(of_moving(|m| m.transition))),
        ("aggminvtransfn", function(moving.map_or(0, |m| m.inverse))),
        ("aggmfinalfn", function(of_moving(|m| m.finish))),
        ("aggfinalextra", boolean(a.plain.finish_extra)),
        ("aggmfinalextra", boolean(steps.is_some_and(|m| m.finish_extra))),
        ("aggfinalmodify", ch(a.plain.finish_modify)),
        ("aggmfinalmodify", ch(steps.map_or(default_modify, |m| m.finish_modify))),
        ("aggsortop", oid(a.sort_operator)),
        ("aggtranstype", oid(a.plain.state.oid())),
        ("aggtransspace", Value::Int4(a.plain.space)),
        ("aggmtranstype", oid(of_moving(|m| m.state.oid()))),
        ("aggmtransspace", Value::Int4(steps.map_or(0, |m| m.space))),
        ("agginitval", initial(Some(&a.plain))),
        ("aggminitval", initial(steps)),
    ])
}
