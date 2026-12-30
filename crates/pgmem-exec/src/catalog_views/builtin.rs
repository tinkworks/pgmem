//! The builtin rows of `pg_proc` and `pg_attribute`: what `initdb` puts there, recorded from
//! Postgres 18 by `scripts/record-catalog.sh`. A field that is empty or missing at the end of a
//! line has its usual value.

use super::pg_catalog::{PG_ATTRIBUTE, PG_PROC, builtin_type, regproc, system_att_rows};
use super::{Spec, boolean, ch, int2, name, oid, txt, unescape};
use crate::plan::Row;
use pgmem_catalog::{INFORMATION_SCHEMA, INTERNAL_LANGUAGE};
use pgmem_types::Value;
use std::collections::HashMap;
use std::sync::OnceLock;

/// `oid`, `proname`, `proargtypes`, `prorettype`, flags (`prokind`, `provolatile`, `proparallel`,
/// then `s`trict, `r`eturns a set, `l`eakproof), `procost` (1), `prorows`, `provariadic`,
/// `prosupport`, `pronargdefaults`, `proallargtypes`, `proargmodes`, `proargnames`, language
/// (internal), `prosrc` (the name, or nothing for a SQL function), `probin`, the roles `proacl`
/// lets execute it (no ACL), `proargdefaults`, `prosqlbody`, schema (`pg_catalog`).
const PG_PROC_DATA: &str = include_str!("pg_proc.tsv");

/// `attrelid`, `attname`, `atttypid`, flags (`t` for a table's column, `n` for NOT NULL), `attndims`, `attcollation`; a relation's
/// columns are in `attnum` order.
const PG_ATTRIBUTE_DATA: &str = include_str!("pg_attribute.tsv");

/// A function `initdb` creates.
pub struct BuiltinProc {
    pub oid: u32,
    pub name: &'static str,
    /// The types of its input arguments.
    pub args: Vec<u32>,
    fields: Vec<&'static str>,
}

impl BuiltinProc {
    fn parse(line: &'static str) -> Option<BuiltinProc> {
        let fields: Vec<&str> = line.split('\t').collect();
        Some(BuiltinProc { oid: fields.first()?.parse().ok()?, name: fields.get(1)?, args: oids(fields.get(2)?), fields })
    }

    fn field(&self, i: usize) -> &'static str {
        self.fields.get(i).copied().unwrap_or("")
    }

    fn flag(&self, i: usize) -> char {
        self.field(4).chars().nth(i).unwrap_or('\0')
    }

    fn has(&self, attribute: char) -> bool {
        self.field(4).chars().skip(3).any(|c| c == attribute)
    }

    pub fn ret(&self) -> u32 {
        self.field(3).parse().unwrap_or(0)
    }

    pub fn volatility(&self) -> char {
        self.flag(1)
    }

    pub fn returns_set(&self) -> bool {
        self.has('r')
    }

    /// The argument types of a call with `n` arguments, the VARIADIC one written out.
    pub fn args_for(&self, n: usize) -> Vec<u32> {
        let mut args = self.args.clone();
        if self.field(11).ends_with('v')
            && let Some(last) = args.pop()
        {
            // `VARIADIC "any"` is not an array.
            let element = pgmem_types::Type::from_oid(last).and_then(|t| t.element().map(pgmem_types::Type::oid)).unwrap_or(last);
            args.resize(n.max(self.args.len()), element);
        }
        args
    }

    pub fn is_strict(&self) -> bool {
        self.has('s')
    }

    pub fn is_aggregate(&self) -> bool {
        self.flag(0) == 'a'
    }

    fn language(&self) -> &'static str {
        match self.field(13) {
            "" => INTERNAL_LANGUAGE,
            l => l,
        }
    }

    /// `prosqlbody`, as `pg_get_function_sqlbody` prints it.
    pub fn sql_body(&self) -> Option<String> {
        Some(self.field(18)).filter(|f| !f.is_empty()).map(unescape)
    }

    /// The roles `proacl` lists, all with EXECUTE granted by the owner; empty without an ACL.
    fn grantees(&self) -> impl Iterator<Item = &'static str> {
        self.field(16).split(' ').filter(|r| !r.is_empty())
    }

    pub fn schema(&self) -> &'static str {
        match self.field(19) {
            "" => "pg_catalog",
            s => s,
        }
    }

    /// Every argument as (`proargmodes` letter, type, name): the inputs alone when there are no
    /// others.
    pub fn all_args(&self) -> Vec<(char, u32, &'static str)> {
        let all = oids(self.field(10));
        let types = if all.is_empty() { &self.args } else { &all };
        let mut modes = self.field(11).chars();
        let mut names = self.field(12).split(' ');
        types.iter().map(|t| (modes.next().unwrap_or('i'), *t, names.next().unwrap_or(""))).collect()
    }

    /// The defaults of the last input arguments, as `pg_get_function_arguments` prints them.
    pub fn defaults(&self) -> Vec<&'static str> {
        // No recorded default has a comma of its own.
        self.field(17).split(", ").filter(|d| !d.is_empty()).collect()
    }

    fn row(&self, s: &Spec) -> Row {
        let number = |i: usize, usual: f32| Value::Float4(self.field(i).parse().unwrap_or(usual));
        let or_null = |i: usize, value: fn(&str) -> Value| match self.field(i) {
            "" => Value::Null,
            f => value(f),
        };
        let language = self.language();
        let source = match self.field(14) {
            "" if language != "sql" => self.name.to_owned(),
            f => unescape(f),
        };
        s.row(vec![
            ("oid", oid(self.oid)),
            ("proname", name(self.name)),
            ("pronamespace", oid(namespace(self.schema()))),
            ("proowner", oid(super::SUPERUSER_OID)),
            ("prolang", oid(super::routines::language_oid(language))),
            ("procost", number(5, 1.0)),
            ("prorows", number(6, 0.0)),
            ("provariadic", oid(self.field(7).parse().unwrap_or(0))),
            ("prosupport", regproc(if self.field(8).is_empty() { "-" } else { self.field(8) })),
            ("prokind", ch(self.flag(0))),
            ("prosecdef", boolean(false)),
            ("proleakproof", boolean(self.has('l'))),
            ("proisstrict", boolean(self.has('s'))),
            ("proretset", boolean(self.returns_set())),
            ("provolatile", ch(self.volatility())),
            ("proparallel", ch(self.flag(2))),
            ("pronargs", int2(self.args.len())),
            ("pronargdefaults", int2(self.field(9).parse().unwrap_or(0))),
            ("prorettype", oid(self.ret())),
            ("proargtypes", oid_array(&self.args)),
            ("proallargtypes", or_null(10, |f| oid_array(&oids(f)))),
            ("proargmodes", or_null(11, |f| Value::Array(f.chars().map(ch).collect()))),
            ("proargnames", or_null(12, |f| Value::Array(f.split(' ').map(txt).collect()))),
            ("proargdefaults", or_null(17, |f| txt(f))),
            ("prosrc", txt(source)),
            ("probin", or_null(15, |f| txt(f))),
            ("prosqlbody", or_null(18, |f| txt(unescape(f)))),
        ])
    }

    /// `proacl` in a cluster whose bootstrap superuser is `superuser` (recorded as `postgres`).
    fn acl(&self, superuser: &str) -> Value {
        let item = |role: &str| {
            Value::Text(
                pgmem_types::acl::AclItem {
                    grantee: if role == "postgres" { superuser } else { role }.to_owned(),
                    grantor: Some(superuser.to_owned()),
                    privileges: vec!['X'],
                    grantable: Vec::new(),
                }
                .to_string(),
            )
        };
        let items: Vec<Value> = self.grantees().map(item).collect();
        if items.is_empty() { Value::Null } else { Value::Array(items) }
    }
}

fn oids(list: &str) -> Vec<u32> {
    list.split(' ').filter_map(|o| o.parse().ok()).collect()
}

fn oid_array(oids: &[u32]) -> Value {
    Value::Array(oids.iter().copied().map(Value::Oid).collect())
}

/// The OID of a system schema.
pub(super) fn namespace(schema: &str) -> u32 {
    if schema == INFORMATION_SCHEMA { super::INFORMATION_SCHEMA_NAMESPACE_OID } else { pgmem_catalog::PG_CATALOG_NAMESPACE_OID }
}

fn procs() -> &'static (Vec<BuiltinProc>, HashMap<u32, usize>) {
    static PROCS: OnceLock<(Vec<BuiltinProc>, HashMap<u32, usize>)> = OnceLock::new();
    PROCS.get_or_init(|| {
        // `pg_catalog`'s first: `builtin_procs` is a prefix.
        let (mut all, others): (Vec<_>, Vec<_>) =
            PG_PROC_DATA.lines().filter_map(BuiltinProc::parse).partition(|p| p.schema() == "pg_catalog");
        all.extend(others);
        let by_oid = all.iter().enumerate().map(|(i, p)| (p.oid, i)).collect();
        (all, by_oid)
    })
}

/// The functions of `pg_catalog`.
pub fn builtin_procs() -> &'static [BuiltinProc] {
    static LEN: OnceLock<usize> = OnceLock::new();
    let all = &procs().0;
    &all[..*LEN.get_or_init(|| all.iter().take_while(|p| p.schema() == "pg_catalog").count())]
}

/// The function of `pg_catalog` or `information_schema` with this OID.
pub fn builtin_proc(oid: u32) -> Option<&'static BuiltinProc> {
    let (all, by_oid) = procs();
    by_oid.get(&oid).map(|i| &all[*i])
}

/// The `pg_proc` rows of the builtin functions whose OID `want` accepts, their ACLs those of a
/// cluster `superuser` made.
pub(super) fn proc_rows(superuser: &str, want: impl Fn(u32) -> bool) -> Vec<Row> {
    static ROWS: OnceLock<Vec<Row>> = OnceLock::new();
    static ACL: OnceLock<Option<usize>> = OnceLock::new();
    let all = &procs().0;
    let rows = ROWS.get_or_init(|| {
        let s = Spec::parse(PG_PROC);
        all.iter().map(|p| p.row(&s)).collect()
    });
    let acl = *ACL.get_or_init(|| Spec::parse(PG_PROC).position("proacl"));
    all.iter()
        .zip(rows)
        .filter(|(p, _)| want(p.oid))
        .map(|(p, row)| {
            let mut row = row.clone();
            if let Some(i) = acl {
                row[i] = p.acl(superuser);
            }
            row
        })
        .collect()
}

/// A column of a system table or view, whether pgmem has the relation or not.
pub(super) struct SystemColumn {
    pub name: &'static str,
    pub type_oid: u32,
    pub not_null: bool,
    /// Of a table, not a view.
    pub stored: bool,
    pub collation: u32,
}

/// The columns of the system relation with OID `relid`, in order.
pub(super) fn system_columns(relid: u32) -> &'static [SystemColumn] {
    static COLUMNS: OnceLock<HashMap<u32, Vec<SystemColumn>>> = OnceLock::new();
    let columns = COLUMNS.get_or_init(|| {
        let mut relations: HashMap<u32, Vec<SystemColumn>> = HashMap::new();
        for line in PG_ATTRIBUTE_DATA.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let field = |i: usize| fields.get(i).copied().unwrap_or("");
            relations.entry(field(0).parse().unwrap_or(0)).or_default().push(SystemColumn {
                name: field(1),
                type_oid: field(2).parse().unwrap_or(0),
                not_null: field(3).contains('n'),
                stored: field(3).contains('t'),
                collation: field(5).parse().unwrap_or(0),
            });
        }
        relations
    });
    columns.get(&relid).map_or(&[], Vec::as_slice)
}

/// The `pg_attribute` rows of the system relations whose OID `want` accepts.
pub(super) fn attribute_rows(want: impl Fn(u32) -> bool) -> Vec<Row> {
    static ROWS: OnceLock<Vec<(u32, Vec<Row>)>> = OnceLock::new();
    let relations = ROWS.get_or_init(|| {
        let s = Spec::parse(PG_ATTRIBUTE);
        let mut relations: Vec<(u32, Vec<Row>)> = Vec::new();
        let mut attnum = 0;
        for line in PG_ATTRIBUTE_DATA.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let field = |i: usize| fields.get(i).copied().unwrap_or("");
            let relid = field(0).parse().unwrap_or(0);
            if relations.last().is_none_or(|(o, _)| *o != relid) {
                // A view has no system columns.
                relations.push((relid, if field(3).contains('t') { system_att_rows(&s, relid) } else { Vec::new() }));
                attnum = 0;
            }
            let Some((_, rows)) = relations.last_mut() else { continue };
            attnum += 1;
            rows.push(attribute_row(&s, relid, attnum, field));
        }
        relations
    });
    relations.iter().filter(|(o, _)| want(*o)).flat_map(|(_, rows)| rows.iter().cloned()).collect()
}

fn attribute_row<'a>(s: &Spec, relid: u32, attnum: usize, field: impl Fn(usize) -> &'a str) -> Row {
    let type_oid = field(2).parse().unwrap_or(0);
    // The array of a row type is the only type `builtin_type` does not know.
    let ty = builtin_type(type_oid);
    s.row(vec![
        ("attrelid", oid(relid)),
        ("attname", name(field(1))),
        ("atttypid", oid(type_oid)),
        ("attlen", Value::Int2(ty.map_or(-1, |t| t.len()))),
        ("attnum", int2(attnum)),
        ("attndims", Value::Int2(field(4).parse().unwrap_or(0))),
        ("attbyval", boolean(ty.is_some_and(|t| t.byval()))),
        ("attalign", ch(ty.map_or('d', |t| t.align()))),
        ("attstorage", ch(ty.map_or('x', |t| t.storage()))),
        ("attnotnull", boolean(field(3).contains('n'))),
        ("attcollation", oid(field(5).parse().unwrap_or(0))),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_is_read() {
        assert_eq!(procs().0.len(), PG_PROC_DATA.lines().count());
        assert_eq!(builtin_procs().len(), 3403);
        assert!(builtin_procs().iter().all(|p| p.schema() == "pg_catalog" && builtin_proc(p.oid).is_some_and(|q| q.name == p.name)));
        for p in &procs().0 {
            assert_eq!(p.defaults().len(), p.field(9).parse().unwrap_or(0), "{}", p.name);
            assert_eq!(p.all_args().iter().filter(|(mode, ..)| "ibv".contains(*mode)).count(), p.args.len(), "{}", p.name);
        }
    }

    #[test]
    fn a_relation_pgmem_has_lists_the_recorded_columns() {
        for d in super::super::defs() {
            let recorded: Vec<&str> = PG_ATTRIBUTE_DATA
                .lines()
                .map(|l| l.split('\t').collect::<Vec<_>>())
                .filter(|f| f[0] == d.oid.to_string())
                .map(|f| f[1])
                .collect();
            let columns = Spec::parse(d.spec).columns();
            assert_eq!(columns.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), recorded, "{}.{}", d.schema, d.name);
        }
    }
}
