//! Schema metadata. A [`Catalog`] is an immutable-by-convention value: transactions clone it
//! (cheaply — table definitions are behind `Arc`s), modify their copy, and the storage layer
//! swaps the committed version in at COMMIT. That makes DDL transactional, as in Postgres.
//!
//! Default, CHECK and generated-column expressions are kept as unbound IR and bound by the
//! executor when used, so they always see the current schema.

use pgmem_ir::Expr;
pub use pgmem_ir::GeneratedKind;
pub use pgmem_types::usertype::CastDef;
use pgmem_types::usertype::{EnumLabel, Field, UserKind, UserType};
use pgmem_types::{SqlError, SqlResult, Type, Value, code};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

mod aggregates;
mod arraynames;
mod collations;
mod event_triggers;
mod extmembers;
mod inherit;
mod map;
mod merge;
pub use merge::{
    EXTENSION_OPCLASS_OID_BASE, EXTENSION_OPCLASSES, EXTENSION_OPERATOR_OID_BASE, EXTENSION_OPERATORS, EXTENSION_OPFAMILY_OID_BASE,
    EXTENSION_PROC_OID_BASE, EXTENSION_PROCS, EXTENSION_TYPE_NAMES,
};
mod named;
mod names;
mod partitions;
mod policies;
mod query_context;
mod rewrite;
mod roles;
mod rules;
mod shared;
pub use aggregates::{AggregateDef, AggregateSteps, MovingAggregate};
pub use arraynames::default_array_name;
pub use collations::CollationDef;
pub use event_triggers::EventTriggerDef;
pub use extmembers::{ExtMember, ExtMemberClass};
pub use inherit::Inherited;
use map::Map;
pub use merge::{FunctionRename, SchemaRename};
use named::{ArrayNames, By, Named, Object};
pub use names::{CLASS_NAME_INDEX, CatalogName, CatalogRow};
pub use partitions::{PartitionBound, PartitionKey, PartitionKeyPart, PartitionOf, PartitionStrategy, RangeDatum};
pub use policies::{PolicyDef, PolicyExpr};
pub use query_context::QueryContext;
pub use roles::{DefaultItem, DefaultPrivilege, ExtensionDef, Grant, GrantObject, RoleDef};
pub use rules::RuleDef;
use shared::Shared;

pub type Oid = u32;

/// Where the OIDs of row types start.
pub const ROWTYPE_OID_BASE: Oid = 0x6000_0000;

/// The OID of a relation's composite row type.
pub fn rowtype_oid(relation: Oid) -> Oid {
    ROWTYPE_OID_BASE.wrapping_add(relation)
}

/// The schema every database starts with, first on the default `search_path` after `$user`.
pub const PUBLIC_SCHEMA: &str = "public";
pub const PUBLIC_NAMESPACE_OID: Oid = 2200;
pub const PG_CATALOG: &str = "pg_catalog";
pub const PG_CATALOG_NAMESPACE_OID: Oid = 11;
pub const INFORMATION_SCHEMA: &str = "information_schema";
/// `pg_namespace.oid` of information_schema in a fresh PostgreSQL 18 cluster.
pub const INFORMATION_SCHEMA_NAMESPACE_OID: Oid = 13_273;
pub const PG_TOAST_NAMESPACE_OID: Oid = 99;
/// First OID handed to user objects (Postgres' `FirstNormalObjectId`).
pub const FIRST_USER_OID: Oid = 16384;

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub ty: Type,
    /// Declared type modifier (`varchar(20)` → 20); -1 when absent.
    pub typmod: i32,
    /// `typmod` is -1, but PostgreSQL may have stored one: `CREATE TABLE AS` takes the modifiers its planner
    /// finds, and pgmem can't always tell which (that of a subquery the planner may not pull up).
    pub typmod_unknown: bool,
    pub not_null: bool,
    /// The name given to the NOT NULL constraint (`CONSTRAINT a_required NOT NULL`); None
    /// for the default `<table>_<column>_not_null`.
    pub not_null_name: Option<String>,
    /// `NOT NULL ... NO INHERIT` (`pg_constraint.connoinherit` of the NOT NULL constraint).
    pub not_null_no_inherit: bool,
    /// False for a NOT NULL constraint added `NOT VALID` and not validated since.
    pub not_null_validated: bool,
    /// For an identity column, `nextval` of its sequence.
    pub default: Option<Expr>,
    /// The default a partition's column had before it took the identity of the partitioned table's.
    /// Postgres keeps it (`pg_attrdef`), unused until the identity goes.
    pub own_default: Option<Expr>,
    /// `GENERATED ALWAYS AS (expr) { VIRTUAL | STORED }`.
    pub generated: Option<Expr>,
    /// Whether a generated column is stored or virtual (`pg_attribute.attgenerated`).
    pub generated_kind: GeneratedKind,
    pub identity: Option<Identity>,
    /// Dropped columns keep their physical slot (Postgres' `attisdropped`), so existing rows
    /// never need rewriting.
    pub dropped: bool,
    /// Value rows created before this column was added read back as (Postgres'
    /// `attmissingval`): NULL, or the ADD COLUMN ... DEFAULT constant.
    pub missing: Value,
    /// The table was stored anew since (`VACUUM FULL`, a changed column type), so Postgres has the value in
    /// every row and none missing. Here rows can still be shorter, also those of older snapshots, and read
    /// `missing`.
    pub missing_stored: bool,
    /// The collation's OID when `COLLATE` names another than the type's default.
    pub collation: Option<Oid>,
    /// `SET STATISTICS n` (`attstattarget`); None is the default (NULL in Postgres 17+).
    pub stattarget: Option<i16>,
    /// `SET STORAGE` (`attstorage`); None is the type's default.
    pub storage: Option<char>,
    /// `SET COMPRESSION` (`attcompression`: `p`glz or `l`z4); None is the default (empty).
    pub compression: Option<char>,
    /// The array dimensions the column was declared with (`attndims`): 2 for `int[][]`, 0 for
    /// `_int4` and for a column that got its type from elsewhere (a parent, a query, LIKE).
    pub ndims: i16,
}

impl ColumnDef {
    /// Whether rows may lack the column and read another value than NULL (`atthasmissing`).
    pub fn has_missing(&self) -> bool {
        !self.missing.is_null() && !self.missing_stored
    }

    /// For a copy of the column in a new table, which has no rows from before it.
    pub fn forget_missing(&mut self) {
        self.missing = Value::Null;
        self.missing_stored = false;
    }

    /// The default `pg_attrdef` holds: not the sequence of an identity column.
    pub fn written_default(&self) -> Option<&Expr> {
        if self.identity.is_some() { self.own_default.as_ref() } else { self.default.as_ref() }
    }

    /// Drops [`ColumnDef::written_default`].
    pub fn drop_written_default(&mut self) {
        if self.identity.is_some() { self.own_default = None } else { self.default = None }
    }

    pub fn new(name: impl Into<String>, ty: Type) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            ty,
            typmod: -1,
            typmod_unknown: false,
            not_null: false,
            not_null_name: None,
            not_null_no_inherit: false,
            not_null_validated: true,
            default: None,
            own_default: None,
            generated: None,
            generated_kind: GeneratedKind::Stored,
            identity: None,
            dropped: false,
            missing: Value::Null,
            missing_stored: false,
            collation: None,
            stattarget: None,
            storage: None,
            compression: None,
            ndims: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    Always,
    ByDefault,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FkAction {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl FkAction {
    pub fn code(self) -> char {
        match self {
            FkAction::NoAction => 'a',
            FkAction::Restrict => 'r',
            FkAction::Cascade => 'c',
            FkAction::SetNull => 'n',
            FkAction::SetDefault => 'd',
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConstraintKind {
    PrimaryKey {
        columns: Vec<usize>,
    },
    Unique {
        columns: Vec<usize>,
        nulls_not_distinct: bool,
    },
    Check {
        expr: Expr,
    },
    ForeignKey {
        columns: Vec<usize>,
        ref_table: QualName,
        ref_columns: Vec<usize>,
        on_delete: FkAction,
        on_update: FkAction,
        /// `MATCH FULL`: either every key column is NULL or none is.
        match_full: bool,
        /// `ON DELETE SET NULL / SET DEFAULT (cols)`: the referencing columns set (empty = all).
        delete_set_columns: Vec<usize>,
        /// The unique index of the referenced key (`pg_constraint.conindid`), chosen when the
        /// foreign key is created. 0 until a new table's own index has its OID.
        ref_index: Oid,
    },
    /// An exclusion constraint: no two rows (where `predicate` holds) for which every
    /// `key op key` is true. Temporal keys (`WITHOUT OVERLAPS`) are exclusions too, reported
    /// as primary key / unique constraints.
    Exclude {
        method: String,
        /// Key expressions (over column names) with their operators.
        elements: Vec<(Expr, String)>,
        predicate: Option<Expr>,
        /// `Some(true)` for `PRIMARY KEY (... WITHOUT OVERLAPS)`, `Some(false)` for UNIQUE.
        temporal: Option<bool>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Constraint {
    pub oid: Oid,
    pub name: String,
    pub kind: ConstraintKind,
    /// `DEFERRABLE` (`pg_constraint.condeferrable`).
    pub deferrable: bool,
    /// `INITIALLY DEFERRED` (`condeferred`).
    pub initially_deferred: bool,
    /// False for a constraint added `NOT VALID` and not validated since (`convalidated`).
    pub validated: bool,
}

impl Constraint {
    /// `pg_constraint.contype`.
    pub fn contype(&self) -> char {
        match self.kind {
            ConstraintKind::PrimaryKey { .. } => 'p',
            ConstraintKind::Unique { .. } => 'u',
            ConstraintKind::Check { .. } => 'c',
            ConstraintKind::ForeignKey { .. } => 'f',
            ConstraintKind::Exclude { temporal: Some(true), .. } => 'p',
            ConstraintKind::Exclude { temporal: Some(false), .. } => 'u',
            ConstraintKind::Exclude { temporal: None, .. } => 'x',
        }
    }

    /// Whether an index of the same name backs the constraint. A `CHECK` or foreign key can share its
    /// name with an index that has nothing to do with it.
    pub fn is_index_backed(&self) -> bool {
        matches!(self.kind, ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. } | ConstraintKind::Exclude { .. })
    }
}

/// The operator class of one index key.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexOpclass {
    /// `pg_opclass.oid` (0 when pgmem knows no class for the type).
    pub oid: u32,
    /// The name `pg_get_indexdef` prints: set only when the class is not the type's default.
    pub shown: Option<String>,
}

/// The sort order and collation of one index key (`pg_index.indoption` / `indcollation`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexKeyOptions {
    /// `DESC` (`INDOPTION_DESC`).
    pub desc: bool,
    /// `NULLS FIRST` (`INDOPTION_NULLS_FIRST`): true by default for a `DESC` key, false for `ASC`.
    pub nulls_first: bool,
    /// `pg_index.indcollation`: the collation the index sorts with (0 for a type without one).
    pub collation: u32,
    /// The name `pg_get_indexdef` prints: set only when the key's `COLLATE` differs from the
    /// collation of the column or expression it applies to.
    pub shown_collation: bool,
}

impl IndexKeyOptions {
    /// `pg_index.indoption`.
    pub fn indoption(&self) -> i16 {
        i16::from(self.desc) | (i16::from(self.nulls_first) << 1)
    }
}

/// An index. Unique indexes (including the ones backing PRIMARY KEY and UNIQUE constraints;
/// unique is btree-only) are enforced; the rest exist for catalog fidelity only.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexDef {
    /// Access method name (`btree`, `hash`, `gist`, `gin`, `spgist`, `brin`).
    pub method: String,
    /// Operator class per key (columns, then expressions); empty means every key's default.
    pub opclasses: Vec<IndexOpclass>,
    /// Sort order and collation per key, parallel to `opclasses`; empty means every key ascending
    /// with its column's own collation.
    pub key_options: Vec<IndexKeyOptions>,
    pub oid: Oid,
    pub name: String,
    /// Physical column positions. Empty when the index is on expressions only.
    pub columns: Vec<usize>,
    /// Expression keys (`lower(email)`), kept unbound; enforced for unique indexes.
    pub exprs: Vec<Expr>,
    /// `INCLUDE` (covering) column positions: stored in the index but not part of its key.
    pub include: Vec<usize>,
    pub unique: bool,
    pub primary: bool,
    pub nulls_not_distinct: bool,
    /// Partial index predicate.
    pub predicate: Option<Expr>,
    /// `CLUSTER ON` (`indisclustered`).
    pub clustered: bool,
    /// `REPLICA IDENTITY USING INDEX` (`indisreplident`).
    pub replica: bool,
    /// `ALTER INDEX ... ALTER COLUMN n SET STATISTICS` per index column (`attstattarget`);
    /// None, and every column past the end, is the default.
    pub stattargets: Vec<Option<i16>>,
    /// `pg_class.reloptions` (`name=value`, in Postgres' order); empty means NULL.
    pub reloptions: Vec<String>,
    /// `pg_index.indisvalid`: false for a failed `CREATE INDEX CONCURRENTLY` (until REINDEX or
    /// DROP) and for a partitioned index not yet attached to every partition. Queries and
    /// foreign keys do not use an invalid index.
    pub valid: bool,
    /// `pg_index.indisready`: whether inserts maintain (and so enforce) the index. A build that
    /// failed before finishing leaves it false.
    pub ready: bool,
}

impl IndexDef {
    /// The number of key columns and expressions (`pg_index.indnkeyatts`), not counting `INCLUDE`.
    pub fn key_count(&self) -> usize {
        if self.exprs.is_empty() { self.columns.len() } else { self.exprs.len() }
    }

    /// `pg_index.indkey`: per key, the attnum of a plain column and 0 for an expression.
    /// A mixed index stores every key in `exprs`; its bare-column keys are plain columns.
    pub fn key_attnums(&self, table: &TableDef) -> Vec<usize> {
        if self.exprs.is_empty() {
            return self.columns.iter().map(|c| c + 1).collect();
        }
        self.exprs.iter().map(|e| Self::plain_column(table, e).map_or(0, |c| c + 1)).collect()
    }

    /// The keys that are real expressions (`pg_index.indexprs`), leaving out bare columns.
    pub fn true_exprs<'a>(&'a self, table: &'a TableDef) -> impl Iterator<Item = &'a Expr> {
        self.exprs.iter().filter(move |e| Self::plain_column(table, e).is_none())
    }

    fn plain_column(table: &TableDef, e: &Expr) -> Option<usize> {
        match e {
            Expr::Column(parts) if parts.len() == 1 => table.column_index(&parts[0]),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableDef {
    pub oid: Oid,
    /// The schema (namespace) the table lives in.
    pub schema: String,
    pub name: String,
    /// Physical column slots in attnum order (attnum = index + 1), including dropped ones.
    pub columns: Vec<ColumnDef>,
    pub constraints: Vec<Constraint>,
    pub indexes: Vec<IndexDef>,
    /// Set for a materialized view (stored like a table, refreshed from its query).
    pub matview: Option<Box<MatView>>,
    /// The composite type of a typed table (`reloftype`).
    pub of_type: Option<Oid>,
    /// `CREATE UNLOGGED TABLE` (`relpersistence = 'u'`).
    pub unlogged: bool,
    /// `REPLICA IDENTITY` (`relreplident`): `d`efault, `n`othing, `f`ull or `i` (an index,
    /// the one flagged `IndexDef::replica`).
    pub replident: char,
    /// `pg_class.reloptions` (`name=value`, in Postgres' order); empty means NULL.
    pub reloptions: Vec<String>,
    /// The `reloptions` of the table's TOAST relation (the `toast.*` options); empty means
    /// NULL.
    pub toast_reloptions: Vec<String>,
    /// Whether the table has a TOAST relation in Postgres.
    pub has_toast_relation: bool,
}

impl TableDef {
    /// The name of a column's NOT NULL constraint.
    pub fn not_null_name(&self, c: &ColumnDef) -> String {
        c.not_null_name.clone().unwrap_or_else(|| default_constraint_name(&self.name, &[&c.name], "not_null"))
    }

    /// A table without columns, not in the catalog yet (OID 0).
    pub fn empty(schema: &str, name: &str) -> TableDef {
        TableDef {
            oid: 0,
            schema: schema.to_owned(),
            name: name.to_owned(),
            columns: Vec::new(),
            constraints: Vec::new(),
            indexes: Vec::new(),
            matview: None,
            of_type: None,
            unlogged: false,
            replident: 'd',
            reloptions: Vec::new(),
            toast_reloptions: Vec::new(),
            has_toast_relation: false,
        }
    }

    /// Live (not dropped) columns as (physical index, def), in attnum order.
    pub fn live_columns(&self) -> impl Iterator<Item = (usize, &ColumnDef)> {
        self.columns.iter().enumerate().filter(|(_, c)| !c.dropped)
    }

    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| !c.dropped && c.name == name)
    }

    pub fn column(&self, name: &str) -> Option<&ColumnDef> {
        self.column_index(name).map(|i| &self.columns[i])
    }

    pub fn primary_key(&self) -> Option<&[usize]> {
        self.constraints.iter().find_map(|c| match &c.kind {
            ConstraintKind::PrimaryKey { columns } => Some(columns.as_slice()),
            _ => None,
        })
    }

    pub fn has_constraint(&self, name: &str) -> bool {
        self.constraints.iter().any(|c| c.name == name)
    }

    /// Whether a constraint of the table has this name, NOT NULL included. Those of its constraint
    /// triggers are the catalog's ([`Catalog::ensure_constraint_name_free`]).
    pub fn constraint_name_is_used(&self, name: &str) -> bool {
        self.has_constraint(name) || self.live_columns().any(|(_, c)| c.not_null && self.not_null_name(c) == name)
    }

    /// The constraint that the index named `index` backs, if any.
    pub fn index_constraint(&self, index: &str) -> Option<&Constraint> {
        self.constraints.iter().find(|c| c.name == index && c.is_index_backed())
    }

    /// The unique index a new foreign key referencing `ref_columns` of this table uses: the primary
    /// key's when the REFERENCES names no columns (`primary`), else the oldest plain, non-partial
    /// unique index on that set of columns whose constraint is not deferrable.
    pub fn fk_index(&self, ref_columns: &[usize], primary: bool) -> Option<&IndexDef> {
        self.fk_candidates(ref_columns, primary)
            .filter(|i| !self.is_deferrable(i))
            .min_by_key(|i| if i.oid == 0 { Oid::MAX } else { i.oid })
    }

    /// Whether only deferrable constraints cover `ref_columns`, which no foreign key can use.
    pub fn fk_key_deferrable(&self, ref_columns: &[usize], primary: bool) -> bool {
        self.fk_index(ref_columns, primary).is_none() && self.fk_candidates(ref_columns, primary).next().is_some()
    }

    fn fk_candidates(&self, ref_columns: &[usize], primary: bool) -> impl Iterator<Item = &IndexDef> {
        self.indexes.iter().filter(move |i| {
            i.valid
                && i.unique
                && (i.primary || !primary)
                && i.exprs.is_empty()
                && i.predicate.is_none()
                && i.columns.len() == ref_columns.len()
                && ref_columns.iter().all(|c| i.columns.contains(c))
        })
    }

    /// The unique indexes that prove two rows differ in their columns: valid, checked at once, on
    /// columns only and of every row.
    pub fn usable_unique_indexes(&self) -> impl Iterator<Item = &IndexDef> {
        self.indexes.iter().filter(|i| {
            i.valid && i.unique && i.exprs.is_empty() && i.predicate.is_none() && !i.columns.is_empty() && !self.is_deferrable(i)
        })
    }

    fn is_deferrable(&self, index: &IndexDef) -> bool {
        self.index_constraint(&index.name).is_some_and(|c| c.deferrable)
    }

    pub fn qualified(&self) -> QualName {
        QualName::new(&self.schema, &self.name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ViewDef {
    pub oid: Oid,
    pub schema: String,
    pub name: String,
    /// Output column names (from the column list or the query's select list).
    pub columns: Vec<String>,
    /// The type and typmod of each output column, fixed when the view is created (they are
    /// the fields of its row type).
    pub column_types: Vec<(Type, i32)>,
    /// Its `reg*` constants are OIDs (`'16384'::regclass`), as Postgres stores them, and so are the relations it
    /// reads ([`stored_relation`](pgmem_ir::ObjectName::stored_relation)).
    pub query: pgmem_ir::Query,
    /// The user objects those constants name: the view depends on them.
    pub constants: Vec<Oid>,
    /// What its query was analyzed with.
    pub context: QueryContext,
    /// `WITH CHECK OPTION`: rows written through the view must stay visible in it.
    pub check_option: bool,
    /// `pg_class.reloptions` (`name=value`, in Postgres' order); empty means NULL.
    pub reloptions: Vec<String>,
}

/// What makes a table a materialized view: its defining query and whether it holds data.
#[derive(Clone, Debug, PartialEq)]
pub struct MatView {
    pub query: pgmem_ir::Query,
    /// As [`ViewDef::constants`].
    pub constants: Vec<Oid>,
    /// As [`ViewDef::context`].
    pub context: QueryContext,
    pub populated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SequenceDef {
    pub oid: Oid,
    pub schema: String,
    pub name: String,
    pub start: i64,
    pub increment: i64,
    pub min: i64,
    pub max: i64,
    /// The table (in the sequence's schema) and column this sequence is OWNED BY (serial /
    /// identity columns).
    pub owned_by: Option<(String, String)>,
    /// Made by the identity of the column in `owned_by` (`pg_depend.deptype` `i`), not tied to it
    /// by serial or OWNED BY (`a`).
    pub identity: bool,
    pub cycle: bool,
    /// `AS smallint | integer | bigint`.
    pub data_type: Type,
    pub cache: i64,
}

impl SequenceDef {
    /// A sequence with Postgres' defaults for `data_type` (ascending from 1).
    pub fn new(schema: impl Into<String>, name: impl Into<String>, data_type: Type) -> SequenceDef {
        let max = match data_type {
            Type::Int2 => i64::from(i16::MAX),
            Type::Int4 => i64::from(i32::MAX),
            _ => i64::MAX,
        };
        SequenceDef {
            oid: 0,
            schema: schema.into(),
            name: name.into(),
            start: 1,
            increment: 1,
            min: 1,
            max,
            owned_by: None,
            identity: false,
            cycle: false,
            data_type,
            cache: 1,
        }
    }
}

/// A function argument (`pg_proc.proargnames` / `proargmodes` / `proargtypes`).
#[derive(Clone, Debug, PartialEq)]
pub struct FuncArg {
    pub name: Option<String>,
    pub ty: Type,
    pub mode: ArgMode,
    pub default: Option<Expr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgMode {
    In,
    Out,
    InOut,
    Variadic,
}

impl ArgMode {
    /// `pg_proc.proargmodes` letter.
    pub fn code(self) -> char {
        match self {
            ArgMode::In => 'i',
            ArgMode::Out => 'o',
            ArgMode::InOut => 'b',
            ArgMode::Variadic => 'v',
        }
    }

    /// Whether callers pass this argument.
    pub fn is_input(self) -> bool {
        !matches!(self, ArgMode::Out)
    }
}

/// What a function returns.
#[derive(Clone, Debug, PartialEq)]
pub enum FuncReturn {
    Scalar(Type),
    /// `RETURNS SETOF type`.
    SetOf(Type),
    /// `RETURNS TABLE (...)`, or OUT parameters of a set-returning function.
    Table(Vec<(String, Type)>),
    /// `RETURNS event_trigger`.
    EventTrigger,
    /// A procedure.
    None,
}

/// The language of the constructor functions of range types (users cannot create functions in it).
pub const INTERNAL_LANGUAGE: &str = "internal";

/// A SQL-standard function body: parsed when the function is created, unlike a body in a string.
#[derive(Clone, Debug, PartialEq)]
pub struct SqlBody {
    /// The name of the function when it was created, which can qualify its arguments.
    pub function: String,
    /// The statements of `BEGIN ATOMIC ... END`, or the one `SELECT expr` of `RETURN expr`, their
    /// user functions schema-qualified and their relations stored as OIDs
    /// ([`stored_relation`](pgmem_ir::ObjectName::stored_relation)).
    pub statements: Vec<pgmem_ir::Statement>,
    /// Whether it was written `RETURN expr`.
    pub is_return: bool,
    /// The effective search path when the function was created. The body prints from it and does
    /// not run under it.
    pub search_path: Vec<String>,
}

/// A user function or procedure (`pg_proc`).
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionDef {
    pub oid: Oid,
    pub schema: String,
    pub name: String,
    pub procedure: bool,
    pub args: Vec<FuncArg>,
    pub ret: FuncReturn,
    /// `sql` or `plpgsql`, or `internal` for the constructors of a range type.
    pub language: String,
    /// The function body as written (`prosrc`); empty with a SQL-standard body.
    pub body: String,
    /// The SQL-standard body (`prosqlbody`).
    pub sql_body: Option<Arc<SqlBody>>,
    /// `i`, `s` or `v`.
    pub volatility: char,
    pub strict: bool,
    pub security_definer: bool,
    pub leakproof: bool,
    /// `s` (safe), `r` (restricted) or `u` (unsafe, the default).
    pub parallel: char,
    pub cost: f64,
    /// Estimated result rows (`prorows`): 0 for a function that returns no set.
    pub rows: f64,
    /// `proconfig`: `name=value` entries of the function's `SET` options.
    pub config: Vec<String>,
    /// Extensions the function depends on (`ALTER FUNCTION ... DEPENDS ON EXTENSION`):
    /// dropping one drops the function.
    pub extensions: Vec<String>,
    /// What makes it an aggregate, if it is one.
    pub aggregate: Option<Arc<AggregateDef>>,
}

impl FunctionDef {
    /// `pg_proc.prokind`: `f` (function), `p` (procedure) or `a` (aggregate).
    pub fn kind(&self) -> char {
        match (&self.aggregate, self.procedure) {
            (Some(_), _) => 'a',
            (None, true) => 'p',
            (None, false) => 'f',
        }
    }

    /// The input argument types (what overload resolution matches).
    pub fn input_types(&self) -> Vec<Type> {
        self.args.iter().filter(|a| a.mode.is_input()).map(|a| a.ty.clone()).collect()
    }

    pub fn returns_set(&self) -> bool {
        matches!(self.ret, FuncReturn::SetOf(_) | FuncReturn::Table(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TriggerTiming {
    Before,
    After,
    InsteadOf,
}

/// A trigger (`pg_trigger`).
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerDef {
    pub oid: Oid,
    pub name: String,
    /// The table or view the trigger is on.
    pub table: Oid,
    pub timing: TriggerTiming,
    pub insert: bool,
    pub delete: bool,
    pub truncate: bool,
    /// `UPDATE [OF columns]`: Some(columns) when the trigger fires on update.
    pub update: Option<Vec<String>>,
    pub for_each_row: bool,
    /// The WHEN condition (`NEW` / `OLD` over the table's columns).
    pub when: Option<Expr>,
    /// The user functions the WHEN condition called when the trigger was created: overloads made
    /// later do not change them. None when pgmem could not bind the condition.
    pub when_functions: Option<Vec<Oid>>,
    pub function: Oid,
    pub args: Vec<String>,
    /// `pg_trigger.tgenabled`: 'O' fires in origin / local role, 'D' disabled, 'R' fires in
    /// replica role, 'A' always.
    pub enabled: char,
    /// `pg_trigger.tgparentid`: the partitioned table's trigger this one was cloned from (0:
    /// none).
    pub parent: Oid,
    /// `pg_trigger.tgconstraint`: the `pg_constraint` row (`contype` `t`, named like the
    /// trigger when it was created) of a constraint trigger; 0 for an ordinary trigger.
    pub constraint: Oid,
    /// `pg_trigger.tgconstrrelid`: the `FROM` table of a constraint trigger (0: none).
    pub constr_rel: Oid,
    /// `tgdeferrable` / `tginitdeferred` of a constraint trigger.
    pub deferrable: bool,
    pub initially_deferred: bool,
    /// The names `REFERENCING OLD TABLE AS` / `NEW TABLE AS` gave the transition tables
    /// (`tgoldtable`, `tgnewtable`).
    pub old_table: Option<String>,
    pub new_table: Option<String>,
    /// `pg_constraint.conname` of a constraint trigger.
    pub constraint_name: String,
}

/// An extended statistics object (`pg_statistic_ext`).
#[derive(Clone, Debug, PartialEq)]
pub struct StatisticsDef {
    pub oid: Oid,
    pub name: String,
    pub schema: String,
    /// The table the statistics are on.
    pub table: Oid,
    /// Plain column keys (physical positions, in the order Postgres stores them: columns
    /// first, ascending), `stxkeys`.
    pub columns: Vec<usize>,
    /// Expression keys, unbound, in key order after the columns (`stxexprs`).
    pub exprs: Vec<Expr>,
    /// `stxkind`: `d` (ndistinct), `f` (dependencies), `m` (mcv), `e` (expressions).
    pub kinds: Vec<char>,
    /// `stxstattarget`; None is the default (NULL).
    pub target: Option<i16>,
}

/// A named CHECK constraint of a domain; `expr` refers to the value as `VALUE`.
#[derive(Clone, Debug, PartialEq)]
pub struct DomainCheck {
    pub oid: Oid,
    pub name: String,
    pub expr: Expr,
    /// False after `ADD ... NOT VALID` until `VALIDATE CONSTRAINT` (`convalidated`).
    pub validated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TypeDefKind {
    /// Labels in sort order.
    Enum { labels: Vec<EnumLabel> },
    /// `relid` is the composite type's own `pg_class` entry (relkind `c`), which clients read
    /// the fields from through `typrelid`. `dropped` are the attributes dropped since, each with
    /// its `attnum`, in that order; the fields have the other numbers.
    Composite { fields: Vec<Field>, relid: Oid, dropped: Vec<(i32, Field)> },
    Domain {
        base: Type,
        typmod: i32,
        /// The name of its NOT NULL constraint, if it has one.
        not_null: Option<String>,
        default: Option<Expr>,
        /// `typdefault`: the default's text as written by the statement that set it (under
        /// that statement's search_path); renames and later search_path changes do not alter
        /// it, but `typdefaultbin` deparses `default` under the reading session's path.
        typdefault: Option<String>,
        checks: Vec<DomainCheck>,
        /// `typcollation`: the `COLLATE` given, else the base type's (0 for a base type
        /// without collations).
        collation: u32,
        /// `typndims`: the `[]` dimensions declared on the base type (0 for a non-array).
        ndims: i32,
    },
    /// `AS RANGE`. Its constructor functions and the cast to its multirange type are ordinary
    /// [`FunctionDef`]s (language `internal`) and a [`CastDef`], created and dropped with it.
    Range {
        subtype: Type,
        /// The btree operator class of the subtype (`rngsubopc`).
        opclass: Oid,
        /// `rngcollation` (0 for a subtype without collations).
        collation: u32,
        subdiff: Option<SubtypeDiff>,
        /// The multirange type's OID.
        multirange: Oid,
    },
    /// The multirange type created with range type `range`.
    Multirange { subtype: Type, range: Oid },
}

/// A range type's `subtype_diff` function (`rngsubdiff`).
#[derive(Clone, Debug, PartialEq)]
pub enum SubtypeDiff {
    /// A builtin function, by name.
    Builtin(String),
    User(Oid),
}

/// A user-defined type (`CREATE TYPE`, `CREATE DOMAIN`).
#[derive(Clone, Debug, PartialEq)]
pub struct TypeDef {
    pub oid: Oid,
    pub array_oid: Oid,
    pub schema: String,
    pub name: String,
    pub kind: TypeDefKind,
}

impl TypeDef {
    /// The I/O-level description installed in the session context.
    pub fn user_type(&self) -> UserType {
        let kind = match &self.kind {
            TypeDefKind::Enum { labels } => UserKind::Enum { labels: labels.clone() },
            TypeDefKind::Composite { fields, relid, .. } => UserKind::Composite { fields: fields.clone(), relid: *relid },
            TypeDefKind::Domain { base, typmod, not_null, collation, .. } => {
                UserKind::Domain { base: base.clone(), typmod: *typmod, not_null: not_null.is_some(), collation: *collation }
            }
            TypeDefKind::Range { subtype, multirange, .. } => UserKind::Range { subtype: subtype.clone(), multirange: *multirange },
            TypeDefKind::Multirange { subtype, range } => UserKind::Multirange { subtype: subtype.clone(), range: *range },
        };
        UserType { oid: self.oid, array_oid: self.array_oid, name: self.name.clone(), schema: self.schema.clone(), kind }
    }

    pub fn as_type(&self) -> Type {
        match self.kind {
            TypeDefKind::Enum { .. } => Type::Enum(self.oid),
            TypeDefKind::Composite { .. } => Type::Composite(self.oid),
            TypeDefKind::Domain { .. } => Type::Domain(self.oid),
            TypeDefKind::Range { .. } => Type::Range(self.oid),
            TypeDefKind::Multirange { .. } => Type::Multirange(self.oid),
        }
    }

    /// `typtype`: e(num), c(omposite), d(omain), r(ange), m(ultirange).
    pub fn typtype(&self) -> char {
        match self.kind {
            TypeDefKind::Enum { .. } => 'e',
            TypeDefKind::Composite { .. } => 'c',
            TypeDefKind::Domain { .. } => 'd',
            TypeDefKind::Range { .. } => 'r',
            TypeDefKind::Multirange { .. } => 'm',
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            TypeDefKind::Domain { .. } => "domain",
            _ => "type",
        }
    }
}

impl TypeDefKind {
    /// The attributes of a composite type by `attnum`, from 1: each with whether it is dropped.
    pub fn attributes(&self) -> Vec<(&Field, bool)> {
        let TypeDefKind::Composite { fields, dropped, .. } = self else { return Vec::new() };
        let (mut live, mut gone) = (fields.iter(), dropped.iter().peekable());
        let mut out = Vec::with_capacity(fields.len() + dropped.len());
        for attnum in 1.. {
            let next = match gone.next_if(|(n, _)| *n == attnum) {
                Some((_, f)) => Some((f, true)),
                None => live.next().map(|f| (f, false)),
            };
            let Some(next) = next else { break };
            out.push(next);
        }
        out
    }

    /// The `attnum` of field `name` of a composite type.
    pub fn attnum(&self, name: &str) -> Option<i32> {
        let i = self.attributes().iter().position(|(f, dropped)| !dropped && f.name == name)?;
        i32::try_from(i + 1).ok()
    }

    /// Drops field `name` of a composite type, whose number stays taken. Returns its position
    /// among the fields and its `attnum`.
    pub fn drop_field(&mut self, name: &str) -> Option<(usize, i32)> {
        let attnum = self.attnum(name)?;
        let TypeDefKind::Composite { fields, dropped, .. } = self else { return None };
        let i = fields.iter().position(|f| f.name == name)?;
        let mut field = fields.remove(i);
        field.name = format!("........pg.dropped.{attnum}........");
        let at = dropped.partition_point(|(n, _)| *n < attnum);
        dropped.insert(at, (attnum, field));
        Some((i, attnum))
    }
}

/// True if `ty` is, or is an array of, the user type `oid`.
pub fn type_mentions(ty: &Type, oid: Oid) -> bool {
    match ty {
        Type::Enum(o) | Type::Domain(o) | Type::Composite(o) | Type::Range(o) | Type::Multirange(o) => *o == oid,
        Type::Array(e) => type_mentions(e, oid),
        Type::CiText | Type::HStore => ty.oid() == oid,
        _ => false,
    }
}

/// What a relation name refers to.
#[derive(Clone, Debug, PartialEq)]
pub enum Relation {
    Table(Arc<TableDef>),
    View(Arc<ViewDef>),
    Sequence(Arc<SequenceDef>),
    Index { table: QualName, index: Box<IndexDef> },
}

impl Relation {
    pub fn oid(&self) -> Oid {
        match self {
            Relation::Table(t) => t.oid,
            Relation::View(v) => v.oid,
            Relation::Sequence(s) => s.oid,
            Relation::Index { index, .. } => index.oid,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Relation::Table(t) => &t.name,
            Relation::View(v) => &v.name,
            Relation::Sequence(s) => &s.name,
            Relation::Index { index, .. } => &index.name,
        }
    }

    pub fn schema(&self) -> &str {
        match self {
            Relation::Table(t) => &t.schema,
            Relation::View(v) => &v.schema,
            Relation::Sequence(s) => &s.schema,
            Relation::Index { table, .. } => &table.schema,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Relation::Table(_) => "table",
            Relation::View(_) => "view",
            Relation::Sequence(_) => "sequence",
            Relation::Index { .. } => "index",
        }
    }
}

/// A schema-qualified object name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QualName {
    pub schema: String,
    pub name: String,
}

impl QualName {
    pub fn new(schema: &str, name: &str) -> QualName {
        QualName { schema: schema.to_owned(), name: name.to_owned() }
    }
}

impl std::fmt::Display for QualName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.schema, self.name)
    }
}

/// A schema (`pg_namespace` row).
#[derive(Clone, Debug, PartialEq)]
pub struct SchemaDef {
    pub oid: Oid,
    pub name: String,
    pub owner: String,
}

/// Where an unqualified name resolves: user schemas from the catalog, or the virtual
/// `pg_catalog` / `information_schema` relations the executor provides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathEntry {
    /// pg_catalog: system relations, types and functions.
    System,
    Schema(String),
}

/// The set of user objects visible to a transaction. Copies share what neither has changed
/// ([`Map`], [`Shared`]).
#[derive(Clone, Debug)]
pub struct Catalog {
    schemas: Map<String, SchemaDef>,
    tables: Named<TableDef>,
    views: Named<ViewDef>,
    sequences: Named<SequenceDef>,
    types: Named<TypeDef>,
    /// User functions and procedures by OID (names are overloaded).
    functions: Map<Oid, Arc<FunctionDef>>,
    /// Triggers by OID.
    triggers: Map<Oid, Arc<TriggerDef>>,
    /// Extended statistics objects by OID.
    statistics: Map<Oid, Arc<StatisticsDef>>,
    /// User-defined casts by OID.
    casts: Map<Oid, Arc<CastDef>>,
    /// Collations made by CREATE COLLATION, by OID.
    collations: Map<Oid, Arc<CollationDef>>,
    /// Event triggers by OID.
    event_triggers: Map<Oid, Arc<EventTriggerDef>>,
    /// Rules made by CREATE RULE, by OID.
    rules: Map<Oid, Arc<RuleDef>>,
    /// Roles created with CREATE ROLE (the session user and predefined roles are implicit).
    roles: Map<String, Arc<RoleDef>>,
    /// (role, member, admin option).
    members: Shared<Vec<(String, String, bool)>>,
    grants: Shared<Vec<Grant>>,
    default_privileges: Shared<Vec<DefaultPrivilege>>,
    /// `pg_db_role_setting`: `name=value` entries of ALTER ROLE / ALTER DATABASE ... SET, by
    /// (database name, "" for all; role OID, 0 for all).
    db_role_settings: Map<(String, Oid), Vec<String>>,
    /// The owners of databases (`pg_database.datdba`), by database name; the bootstrap superuser's
    /// are left out.
    database_owners: Map<String, String>,
    /// The owners of created objects, by OID.
    owners: Map<Oid, String>,
    /// Installed extensions (plpgsql is implicit).
    extensions: Map<String, ExtensionDef>,
    /// Objects attached to an extension (`ALTER EXTENSION ... ADD`), by object OID.
    ext_members: Map<Oid, ExtMember>,
    /// `COMMENT ON` text by (classoid, objoid, objsubid), as in `pg_description`.
    comments: Map<(Oid, Oid, i32), String>,
    /// Partition keys of partitioned tables, by table OID.
    partition_keys: Map<Oid, PartitionKey>,
    /// Partitions' parents and bounds, by partition OID.
    partition_bounds: Map<Oid, PartitionOf>,
    /// Regular table inheritance (`INHERITS`).
    inheritance: Shared<inherit::Inheritance>,
    /// Row-level security policies by OID.
    policies: Map<Oid, Arc<PolicyDef>>,
    /// (`relrowsecurity`, `relforcerowsecurity`) of tables with either set, by OID.
    row_security: Map<Oid, (bool, bool)>,
    /// Partition indexes' parent indexes (`pg_inherits` of indexes), by child index OID.
    index_parents: Map<Oid, Oid>,
    /// Partitions' foreign keys: the parent's foreign key each was cloned from or attached to
    /// (`pg_constraint.conparentid`), by constraint OID.
    constraint_parents: Map<Oid, Oid>,
    /// Array type names of tables, views and user types, by owner OID (see `arraynames`).
    array_names: ArrayNames,
    /// Relation names other open transactions are creating, which a generated name avoids
    /// ([`Catalog::set_names_in_flight`]). Never part of a committed catalog.
    names_in_flight: Arc<BTreeSet<QualName>>,
    /// The next OID to hand out, shared by every copy of the catalog (transactions' working
    /// copies included) so two open transactions never give different objects the same OID.
    /// A rollback does not give its OIDs back, as in Postgres.
    next_oid: Arc<AtomicU32>,
}

impl Default for Catalog {
    fn default() -> Catalog {
        Catalog::new()
    }
}

/// `pg_class.oid` of `pg_namespace` (`pg_description.classoid` of schema comments).
const NAMESPACE_CLASS_OID: Oid = 2615;

/// The predefined role that owns the public schema.
const PUBLIC_SCHEMA_OWNER: &str = "pg_database_owner";

/// Schemas the catalog knows without them being created: their objects are virtual.
pub fn is_system_schema(name: &str) -> bool {
    name == PG_CATALOG || name == INFORMATION_SCHEMA
}

impl Catalog {
    /// Whether `other` has the same types, relations with a row type and parents of these, as far as copies
    /// that nothing changed tell. It compares no definitions.
    pub fn has_types_of(&self, other: &Catalog) -> bool {
        self.tables.shares_all(&other.tables)
            && self.views.shares_all(&other.views)
            && self.types.shares_all(&other.types)
            && self.extensions.shares_all(&other.extensions)
            && self.partition_bounds.shares_all(&other.partition_bounds)
            && self.inheritance.shares_all(&other.inheritance)
    }

    pub fn new() -> Catalog {
        let mut schemas = Map::default();
        schemas.insert(
            PUBLIC_SCHEMA.to_owned(),
            SchemaDef { oid: PUBLIC_NAMESPACE_OID, name: PUBLIC_SCHEMA.to_owned(), owner: PUBLIC_SCHEMA_OWNER.to_owned() },
        );
        // initdb comments its schemas (pg_description, classoid pg_namespace).
        let comments = [
            (PG_CATALOG_NAMESPACE_OID, "system catalog schema"),
            (PG_TOAST_NAMESPACE_OID, "reserved schema for TOAST tables"),
            (PUBLIC_NAMESPACE_OID, "standard public schema"),
        ];
        let comments: Map<_, _> = comments.into_iter().map(|(schema, text)| ((NAMESPACE_CLASS_OID, schema, 0), text.to_owned())).collect();
        let mut catalog = Catalog {
            schemas,
            tables: Named::default(),
            views: Named::default(),
            sequences: Named::default(),
            types: Named::default(),
            functions: Map::default(),
            triggers: Map::default(),
            statistics: Map::default(),
            casts: Map::default(),
            collations: Map::default(),
            event_triggers: Map::default(),
            rules: Map::default(),
            roles: Map::default(),
            members: Shared::default(),
            grants: Shared::default(),
            default_privileges: Shared::default(),
            db_role_settings: Map::default(),
            database_owners: Map::default(),
            owners: Map::default(),
            extensions: Map::default(),
            ext_members: Map::default(),
            comments,
            partition_keys: Map::default(),
            partition_bounds: Map::default(),
            inheritance: Shared::default(),
            policies: Map::default(),
            row_security: Map::default(),
            index_parents: Map::default(),
            constraint_parents: Map::default(),
            array_names: ArrayNames::default(),
            names_in_flight: Arc::default(),
            next_oid: Arc::new(AtomicU32::new(FIRST_USER_OID)),
        };
        // initdb lets everyone use the public schema.
        let entry =
            |grantee: &str, p: &str| DefaultItem { grantee: grantee.to_owned(), privileges: p.chars().collect(), grantable: vec![] };
        let public = vec![entry(PUBLIC_SCHEMA_OWNER, "UC"), entry("", "U")];
        catalog.set_acl(&GrantObject::Schema(PUBLIC_SCHEMA.to_owned()), PUBLIC_SCHEMA_OWNER, public);
        catalog
    }

    pub fn alloc_oid(&self) -> Oid {
        self.next_oid.fetch_add(1, Ordering::Relaxed)
    }

    /// A copy whose OID counter is independent of the original's (a forked database).
    pub fn with_own_oid_counter(&self) -> Catalog {
        let mut copy = self.clone();
        copy.next_oid = Arc::new(AtomicU32::new(self.next_oid.load(Ordering::Relaxed)));
        copy
    }

    // -----------------------------------------------------------------------------------------
    // Schemas and name resolution
    // -----------------------------------------------------------------------------------------

    /// User schemas (public and created ones), by name.
    pub fn schemas(&self) -> impl Iterator<Item = &SchemaDef> {
        self.schemas.values()
    }

    pub fn schema(&self, name: &str) -> Option<&SchemaDef> {
        self.schemas.get(name)
    }

    pub fn schema_by_oid(&self, oid: Oid) -> Option<&SchemaDef> {
        self.schemas.values().find(|s| s.oid == oid)
    }

    /// The namespace OID of a schema name (system schemas included).
    pub fn namespace_oid(&self, name: &str) -> Option<Oid> {
        match name {
            PG_CATALOG => Some(PG_CATALOG_NAMESPACE_OID),
            INFORMATION_SCHEMA => Some(INFORMATION_SCHEMA_NAMESPACE_OID),
            "pg_toast" => Some(PG_TOAST_NAMESPACE_OID),
            _ => self.schemas.get(name).map(|s| s.oid),
        }
    }

    /// True if `name` is a schema: a user schema or a system one.
    pub fn schema_exists(&self, name: &str) -> bool {
        self.namespace_oid(name).is_some()
    }

    pub fn create_schema(&mut self, def: SchemaDef) -> SqlResult<()> {
        if self.schema_exists(&def.name) {
            return Err(SqlError::new(code::DUPLICATE_SCHEMA, format!("schema \"{}\" already exists", def.name)));
        }
        self.schemas.insert(def.name.clone(), def);
        Ok(())
    }

    /// Removes a schema (its objects must already be gone).
    pub fn drop_schema(&mut self, name: &str) -> Option<SchemaDef> {
        self.grants.retain(|g| !matches!(&g.object, GrantObject::Schema(s) if s == name));
        self.default_privileges.retain(|d| d.schema.as_deref() != Some(name));
        self.schemas.remove(name)
    }

    /// Renames a schema and moves every object in it.
    pub fn rename_schema(&mut self, old: &str, new: &str) -> SqlResult<()> {
        if self.schema_exists(new) {
            return Err(SqlError::new(code::DUPLICATE_SCHEMA, format!("schema \"{new}\" already exists")));
        }
        let mut def = self.schemas.remove(old).ok_or_else(|| undefined_schema(old))?;
        def.name = new.to_owned();
        self.schemas.insert(new.to_owned(), def);
        for g in self.grants.iter_mut() {
            if matches!(&g.object, GrantObject::Schema(s) if s == old) {
                g.object = GrantObject::Schema(new.to_owned());
            }
        }
        for d in self.default_privileges.iter_mut() {
            if d.schema.as_deref() == Some(old) {
                d.schema = Some(new.to_owned());
            }
        }
        fn moved<T: Object>(objects: &mut Named<T>, old: &str, new: &str, set: impl Fn(&mut T)) {
            let keys: Vec<QualName> = objects.keys().filter(|k| k.schema == old).cloned().collect();
            for k in keys {
                if let Some(v) = objects.remove(&k) {
                    let mut v = (*v).clone();
                    set(&mut v);
                    objects.insert(QualName::new(new, &k.name), Arc::new(v));
                }
            }
        }
        // An extension installed in the schema follows it.
        for e in self.extensions.values_mut() {
            if e.schema == old {
                e.schema = new.to_owned();
            }
        }
        moved(&mut self.tables, old, new, |t: &mut TableDef| t.schema = new.to_owned());
        moved(&mut self.views, old, new, |t: &mut ViewDef| t.schema = new.to_owned());
        moved(&mut self.sequences, old, new, |t: &mut SequenceDef| t.schema = new.to_owned());
        moved(&mut self.types, old, new, |t: &mut TypeDef| t.schema = new.to_owned());
        for f in self.functions.values_mut() {
            if f.schema == old {
                Arc::make_mut(f).schema = new.to_owned();
            }
        }
        for s in self.statistics.values_mut() {
            if s.schema == old {
                Arc::make_mut(s).schema = new.to_owned();
            }
        }
        for c in self.collations.values_mut() {
            if c.schema == old {
                Arc::make_mut(c).schema = new.to_owned();
            }
        }
        // Foreign keys name their referenced table by schema.
        let refers = |c: &Constraint| matches!(&c.kind, ConstraintKind::ForeignKey { ref_table, .. } if ref_table.schema == old);
        let referring: Vec<_> = self.tables.values().filter(|t| t.constraints.iter().any(refers)).cloned().collect();
        for t in referring {
            let mut def = (*t).clone();
            for c in &mut def.constraints {
                if let ConstraintKind::ForeignKey { ref_table, .. } = &mut c.kind
                    && ref_table.schema == old
                {
                    ref_table.schema = new.to_owned();
                }
            }
            self.tables.insert(def.qualified(), Arc::new(def));
        }
        Ok(())
    }

    /// True if anything lives in the schema.
    pub fn schema_is_empty(&self, name: &str) -> bool {
        !self.tables.keys().chain(self.views.keys()).chain(self.sequences.keys()).chain(self.types.keys()).any(|k| k.schema == name)
    }

    /// The effective search path (`recomputeNamespacePath`): the session's temporary schema
    /// first (for relations and types), pg_catalog first unless listed, `$user` and
    /// `pg_temp` substituted, schemas that don't exist skipped.
    pub fn search_path(&self) -> Vec<PathEntry> {
        let ctx = pgmem_types::context::search_path();
        let mut out = Vec::new();
        for entry in &ctx.entries {
            let name = match entry.as_str() {
                "$user" => ctx.user.clone(),
                "pg_temp" => match &ctx.temp_schema {
                    Some(t) => t.clone(),
                    None => continue,
                },
                other => other.to_owned(),
            };
            let e = if name == PG_CATALOG {
                PathEntry::System
            } else if self.schemas.contains_key(&name) {
                PathEntry::Schema(name)
            } else {
                continue;
            };
            if !out.contains(&e) {
                out.push(e);
            }
        }
        if !out.contains(&PathEntry::System) {
            out.insert(0, PathEntry::System);
        }
        if let Some(t) = &ctx.temp_schema
            && self.schemas.contains_key(t)
        {
            let e = PathEntry::Schema(t.clone());
            out.retain(|x| *x != e);
            out.insert(0, e);
        }
        out
    }

    /// The effective search path as schema names (pg_catalog included), to resolve names
    /// later exactly as now ([`ViewDef::search_path`]).
    pub fn resolved_search_path(&self) -> Vec<String> {
        self.search_path()
            .into_iter()
            .map(|e| match e {
                PathEntry::System => PG_CATALOG.to_owned(),
                PathEntry::Schema(s) => s,
            })
            .collect()
    }

    /// The explicit path entries that exist (`current_schemas(false)`): no implicit
    /// pg_catalog or temporary schema.
    pub fn explicit_search_path(&self) -> Vec<String> {
        let ctx = pgmem_types::context::search_path();
        let mut out: Vec<String> = Vec::new();
        for entry in &ctx.entries {
            let name = match entry.as_str() {
                "$user" => ctx.user.clone(),
                "pg_temp" => continue,
                other => other.to_owned(),
            };
            if self.schema_exists(&name) && !out.contains(&name) {
                out.push(name);
            }
        }
        out
    }

    /// The schema a new object named `name` is created in: its qualifier (which must
    /// exist), else the first existing schema on the search path (3F000 if there is none).
    pub fn creation_schema(&self, name: &pgmem_ir::ObjectName) -> SqlResult<String> {
        match name.0.as_slice() {
            [_] => {
                let ctx = pgmem_types::context::search_path();
                for entry in &ctx.entries {
                    let n = match entry.as_str() {
                        "$user" => ctx.user.clone(),
                        "pg_temp" => match &ctx.temp_schema {
                            Some(t) => t.clone(),
                            None => continue,
                        },
                        other => other.to_owned(),
                    };
                    if n == PG_CATALOG {
                        return Err(system_catalog_denied(name.base()));
                    }
                    if self.schemas.contains_key(&n) {
                        return Ok(n);
                    }
                }
                Err(SqlError::new(code::INVALID_SCHEMA_NAME, "no schema has been selected to create in"))
            }
            [schema, _] | [_, schema, _] => self.target_schema(schema, name.base()),
            _ => Err(SqlError::syntax(format!("improper qualified name (too many dotted names): {name}"))),
        }
    }

    /// The schema named by an explicit qualifier for a new object (`pg_temp` is the session's
    /// temporary schema).
    pub fn target_schema(&self, schema: &str, object: &str) -> SqlResult<String> {
        let schema = self.resolve_schema_name(schema);
        if is_system_schema(&schema) {
            return Err(system_catalog_denied(object));
        }
        if !self.schemas.contains_key(&schema) {
            return Err(undefined_schema(&schema));
        }
        Ok(schema)
    }

    /// `pg_temp` stands for the session's temporary schema.
    pub fn resolve_schema_name(&self, schema: &str) -> String {
        if schema == "pg_temp" {
            pgmem_types::context::search_path().temp_schema.clone().unwrap_or_else(|| "pg_temp".to_owned())
        } else {
            schema.to_owned()
        }
    }

    /// Resolves a possibly qualified name with `find` (which looks in one schema), the way
    /// Postgres' `RangeVarGetRelid` does: a qualified name looks only in its schema (3F000 if
    /// it doesn't exist), an unqualified one walks the search path. `System` entries are
    /// passed to `find` as `pg_catalog`.
    pub fn resolve<T>(&self, name: &pgmem_ir::ObjectName, find: impl Fn(&str, &str) -> Option<T>) -> SqlResult<Option<T>> {
        match name.0.as_slice() {
            [n] => {
                for e in self.search_path() {
                    let schema = match &e {
                        PathEntry::System => PG_CATALOG,
                        PathEntry::Schema(s) => s.as_str(),
                    };
                    if let Some(found) = find(schema, n) {
                        return Ok(Some(found));
                    }
                }
                Ok(None)
            }
            [schema, n] | [_, schema, n] => {
                let schema = self.resolve_schema_name(schema);
                if !self.schema_exists(&schema) {
                    return Err(undefined_schema(&schema));
                }
                Ok(find(&schema, n))
            }
            _ => Err(SqlError::syntax(format!("improper qualified name (too many dotted names): {name}"))),
        }
    }

    /// The relation a name in a stored query or expression stands for: the one whose OID it has, or the
    /// one it is pinned to in the expression being analyzed.
    pub fn pinned_relation(&self, name: &pgmem_ir::ObjectName) -> Option<Relation> {
        self.relation_by_oid(name.relation_oid().or_else(|| pgmem_types::context::pinned_relation(&name.0))?)
    }

    /// Looks up a relation by possibly qualified name through the search path.
    pub fn lookup_relation(&self, name: &pgmem_ir::ObjectName) -> SqlResult<Option<Relation>> {
        if let Some(rel) = self.pinned_relation(name) {
            return Ok(Some(rel));
        }
        self.resolve(name, |schema, n| self.relation(schema, n))
    }

    /// [`Catalog::lookup_relation`] as queries resolve names: a qualifier naming no schema
    /// just finds nothing (Postgres reports the relation, not the schema, as missing).
    pub fn find_relation(&self, name: &pgmem_ir::ObjectName) -> SqlResult<Option<Relation>> {
        match self.lookup_relation(name) {
            Err(e) if e.code == code::INVALID_SCHEMA_NAME => Ok(None),
            other => other,
        }
    }

    /// Like [`Catalog::lookup_relation`] for a table, with Postgres' errors.
    pub fn lookup_table(&self, name: &pgmem_ir::ObjectName) -> SqlResult<Arc<TableDef>> {
        match self.lookup_relation(name)? {
            Some(Relation::Table(t)) => Ok(t),
            Some(other) => Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", other.name()))),
            None => Err(self.missing_relation(name)),
        }
    }

    /// The error for `name`, which is to be opened as a table and names no relation this catalog
    /// has as one: a composite type's relation cannot be opened (`relation_open`).
    pub fn missing_relation(&self, name: &pgmem_ir::ObjectName) -> SqlError {
        match self.find_composite_relation(name) {
            Ok(Some(t)) => SqlError::new(code::WRONG_OBJECT_TYPE, format!("cannot open relation \"{}\"", t.name))
                .with_detail("This operation is not supported for composite types."),
            _ => SqlError::undefined_table(&name.to_string()),
        }
    }

    pub fn lookup_type(&self, name: &pgmem_ir::ObjectName) -> SqlResult<Option<Arc<TypeDef>>> {
        self.resolve(name, |schema, n| self.types.get(&QualName::new(schema, n)).cloned())
    }

    /// True if an unqualified reference to `name` in `schema` would find it (Postgres'
    /// `RelationIsVisible`): object names print qualified otherwise. The relation is visible
    /// when the first schema on the search path holding a relation of that name is `schema`;
    /// `system(schema, name)` says whether the executor provides a `pg_catalog` /
    /// `information_schema` relation of that name, which this catalog does not hold.
    pub fn relation_visible(&self, schema: &str, name: &str, system: impl Fn(&str, &str) -> bool) -> bool {
        for e in self.search_path() {
            let s = match &e {
                PathEntry::System => PG_CATALOG,
                PathEntry::Schema(s) => s.as_str(),
            };
            if system(s, name) || self.relation(s, name).is_some() || self.composite_relation(s, name).is_some() {
                return s == schema;
            }
        }
        false
    }

    /// ruleutils' `FunctionIsVisible` for a function `f`: the first schema on the search path
    /// with a function of that name and argument types holds `f`. Functions are never looked up
    /// in the temporary schema, and pg_catalog (searched in its path position) holds the builtins:
    /// `builtin(name, input_types)` says whether one with that signature exists.
    pub fn function_visible(&self, f: &FunctionDef, builtin: &dyn Fn(&str, &[Type]) -> bool) -> bool {
        let types = f.input_types();
        let temp = pgmem_types::context::search_path().temp_schema;
        for e in self.search_path() {
            match e {
                PathEntry::System => {
                    if builtin(&f.name, &types) {
                        return false;
                    }
                }
                PathEntry::Schema(s) if temp.as_deref() == Some(s.as_str()) => {}
                PathEntry::Schema(s) => {
                    if self.functions.values().any(|g| g.schema == s && g.name == f.name && g.input_types() == types) {
                        return s == f.schema;
                    }
                }
            }
        }
        false
    }

    /// Like [`Catalog::relation_visible`] for types.
    pub fn type_visible(&self, schema: &str, name: &str) -> bool {
        for e in self.search_path() {
            if let PathEntry::Schema(s) = e
                && self.types.contains_key(&QualName::new(&s, name))
            {
                return s == schema;
            }
        }
        false
    }

    // -----------------------------------------------------------------------------------------
    // Relations
    // -----------------------------------------------------------------------------------------

    pub fn table(&self, schema: &str, name: &str) -> Option<&Arc<TableDef>> {
        self.tables.get(&QualName::new(schema, name))
    }

    pub fn table_q(&self, q: &QualName) -> Option<&Arc<TableDef>> {
        self.tables.get(q)
    }

    pub fn table_by_oid(&self, oid: Oid) -> Option<&Arc<TableDef>> {
        self.tables.by_oid(oid)
    }

    pub fn view(&self, schema: &str, name: &str) -> Option<&Arc<ViewDef>> {
        self.views.get(&QualName::new(schema, name))
    }

    pub fn sequence(&self, schema: &str, name: &str) -> Option<&Arc<SequenceDef>> {
        self.sequences.get(&QualName::new(schema, name))
    }

    pub fn tables(&self) -> impl Iterator<Item = &Arc<TableDef>> {
        self.tables.values()
    }

    pub fn views(&self) -> impl Iterator<Item = &Arc<ViewDef>> {
        self.views.values()
    }

    pub fn sequences(&self) -> impl Iterator<Item = &Arc<SequenceDef>> {
        self.sequences.values()
    }

    /// Sequences OWNED BY a column of `table`.
    pub fn owned_sequences<'a>(&'a self, table: &'a TableDef) -> impl Iterator<Item = &'a Arc<SequenceDef>> {
        self.sequences.in_schema(By::Owner(table.name.clone()), &table.schema)
    }

    /// The sequence that the identity of `column` of `table` made. Others can be OWNED BY the
    /// same column.
    pub fn identity_sequence<'a>(&'a self, table: &'a TableDef, column: &str) -> Option<&'a Arc<SequenceDef>> {
        self.owned_sequences(table).find(|s| s.identity && s.owned_by.as_ref().is_some_and(|(_, c)| c == column))
    }

    /// Looks up any relation (table, view, sequence or index) in a schema; they share one
    /// namespace in Postgres (`pg_class`).
    pub fn relation(&self, schema: &str, name: &str) -> Option<Relation> {
        let key = QualName::new(schema, name);
        if let Some(t) = self.tables.get(&key) {
            return Some(Relation::Table(Arc::clone(t)));
        }
        if let Some(v) = self.views.get(&key) {
            return Some(Relation::View(Arc::clone(v)));
        }
        if let Some(s) = self.sequences.get(&key) {
            return Some(Relation::Sequence(Arc::clone(s)));
        }
        self.tables.in_schema(By::Index(name.to_owned()), schema).find_map(|t| {
            t.indexes.iter().find(|i| i.name == name).map(|i| Relation::Index { table: t.qualified(), index: Box::new(i.clone()) })
        })
    }

    /// Whether a table or domain in `schema` has a constraint of this name, NOT NULL included.
    pub fn has_constraint_named(&self, schema: &str, name: &str) -> bool {
        let by = By::Constraint(name.to_owned());
        self.tables.in_schema(by.clone(), schema).next().is_some()
            || self.types.in_schema(by, schema).next().is_some()
            || self.triggers().any(|t| {
                t.constraint != 0 && t.constraint_name == name && self.tables.by_oid(t.table).is_some_and(|table| table.schema == schema)
            })
    }

    /// The tables with a foreign key to the table `name`.
    pub fn tables_referring_to(&self, name: &QualName) -> impl Iterator<Item = &Arc<TableDef>> {
        self.tables.referring_to(name)
    }

    /// Sets (or with `None` removes) the comment on an object.
    pub fn set_comment(&mut self, classoid: Oid, objoid: Oid, subid: i32, text: Option<String>) {
        match text {
            Some(t) => {
                self.comments.insert((classoid, objoid, subid), t);
            }
            None => {
                self.comments.remove(&(classoid, objoid, subid));
            }
        }
    }

    /// Comments on objects that still exist: `(classoid, objoid, objsubid) → text`.
    pub fn comments(&self) -> impl Iterator<Item = (&(Oid, Oid, i32), &String)> {
        self.comments.iter()
    }

    pub fn comment(&self, classoid: Oid, objoid: Oid, subid: i32) -> Option<&str> {
        self.comments.get(&(classoid, objoid, subid)).map(String::as_str)
    }

    /// Drops the comment on attribute `attnum` of relation `relid`.
    pub fn drop_attribute_comment(&mut self, relid: Oid, attnum: i32) {
        self.comments.retain(|(_, o, n), _| *o != relid || *n != attnum);
    }

    /// Drops the comments on an object and its columns (when the object is dropped).
    pub fn drop_comments(&mut self, objoid: Oid) {
        self.comments.retain(|(_, o, _), _| *o != objoid);
    }

    /// The relation (table, view, sequence or index) with this OID.
    pub fn relation_by_oid(&self, oid: Oid) -> Option<Relation> {
        let t = self.tables.by_oid(oid).map(|t| Relation::Table(Arc::clone(t)));
        t.or_else(|| self.views.by_oid(oid).map(|v| Relation::View(Arc::clone(v))))
            .or_else(|| self.sequences.by_oid(oid).map(|s| Relation::Sequence(Arc::clone(s))))
            .or_else(|| self.index_by_oid(oid).map(|(t, i)| Relation::Index { table: t.qualified(), index: Box::new(i) }))
    }

    /// Whether `schema` has a `pg_class` entry of this name: a relation's or a composite type's.
    pub fn relation_name_is_used(&self, schema: &str, name: &str) -> bool {
        self.relation(schema, name).is_some() || self.composite_relation(schema, name).is_some()
    }

    /// Fails with `42P07` when a relation in `schema` has this name.
    pub fn ensure_relation_name_free(&self, schema: &str, name: &str) -> SqlResult<()> {
        if self.relation_name_is_used(schema, name) {
            return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{name}\" already exists")));
        }
        Ok(())
    }

    /// The composite type whose own relation (its `pg_class` entry, relkind `c`) is
    /// `schema.name`.
    pub fn composite_relation(&self, schema: &str, name: &str) -> Option<&Arc<TypeDef>> {
        self.types.get(&QualName::new(schema, name)).filter(|t| matches!(t.kind, TypeDefKind::Composite { .. }))
    }

    /// The composite type owning `pg_class` entry `relid` (`typrelid`).
    pub fn composite_by_relid(&self, relid: Oid) -> Option<&Arc<TypeDef>> {
        self.types.by_part_oid(relid)
    }

    /// [`Catalog::lookup_relation`] for composite types' relations; like
    /// [`Catalog::find_relation`], a qualifier naming no schema just finds nothing.
    pub fn find_composite_relation(&self, name: &pgmem_ir::ObjectName) -> SqlResult<Option<Arc<TypeDef>>> {
        match self.resolve(name, |schema, n| self.composite_relation(schema, n).cloned()) {
            Err(e) if e.code == code::INVALID_SCHEMA_NAME => Ok(None),
            other => other,
        }
    }

    pub fn type_by_name(&self, schema: &str, name: &str) -> Option<&Arc<TypeDef>> {
        self.types.get(&QualName::new(schema, name))
    }

    pub fn type_by_oid(&self, oid: Oid) -> Option<&Arc<TypeDef>> {
        self.types.by_oid(oid)
    }

    pub fn types(&self) -> impl Iterator<Item = &Arc<TypeDef>> {
        self.types.values()
    }

    pub fn functions(&self) -> impl Iterator<Item = &Arc<FunctionDef>> {
        self.functions.values()
    }

    pub fn function_by_oid(&self, oid: Oid) -> Option<&Arc<FunctionDef>> {
        self.functions.get(&oid)
    }

    /// Functions named `name` (schema-qualified, or the first schema on the search path that
    /// has any).
    pub fn find_functions(&self, name: &pgmem_ir::ObjectName) -> Vec<Arc<FunctionDef>> {
        let pinned = pgmem_types::context::pinned_functions(&name.0);
        if !pinned.is_empty() {
            return pinned.iter().filter_map(|oid| self.functions.get(oid).cloned()).collect();
        }
        let base = name.base();
        let in_schema =
            |s: &str| -> Vec<Arc<FunctionDef>> { self.functions.values().filter(|f| f.schema == s && f.name == base).cloned().collect() };
        if name.0.len() > 1 {
            return in_schema(&self.resolve_schema_name(&name.0[name.0.len() - 2]));
        }
        let temp = pgmem_types::context::search_path().temp_schema;
        for e in self.search_path() {
            // Functions are never resolved through pg_temp implicitly.
            if let PathEntry::Schema(s) = e
                && temp.as_deref() != Some(s.as_str())
            {
                let found = in_schema(&s);
                if !found.is_empty() {
                    return found;
                }
            }
        }
        Vec::new()
    }

    /// Adds or replaces (same OID) a function.
    pub fn put_function(&mut self, def: FunctionDef) {
        self.functions.insert(def.oid, Arc::new(def));
    }

    pub fn drop_function(&mut self, oid: Oid) -> Option<Arc<FunctionDef>> {
        self.drop_triggers_where(|t| t.function == oid);
        self.drop_event_triggers_of(oid);
        self.casts.retain(|_, c| c.function != Some(oid));
        self.grants.retain(|g| g.object != GrantObject::Function(oid));
        self.owners.remove(&oid);
        let dropped = self.functions.remove(&oid);
        // So do the aggregates that call it.
        let calls = |f: &FunctionDef| f.aggregate.as_ref().is_some_and(|a| a.functions().contains(&oid));
        let aggregates: Vec<Oid> = self.functions.values().filter(|f| calls(f)).map(|f| f.oid).collect();
        for aggregate in aggregates {
            self.drop_comments(aggregate);
            self.drop_function(aggregate);
        }
        dropped
    }

    pub fn triggers(&self) -> impl Iterator<Item = &Arc<TriggerDef>> {
        self.triggers.values()
    }

    /// The constraint triggers of table `oid`: each has a constraint, whose name can differ from its own.
    pub fn constraint_triggers(&self, oid: Oid) -> impl Iterator<Item = &Arc<TriggerDef>> {
        self.triggers().filter(move |t| t.table == oid && t.constraint != 0)
    }

    /// Fails with `42710` when a constraint of `table` has this name, be it a constraint trigger's
    /// (`ConstraintNameIsUsed`).
    pub fn ensure_constraint_name_free(&self, table: &TableDef, name: &str) -> SqlResult<()> {
        let of_trigger = || self.constraint_triggers(table.oid).any(|t| t.constraint_name == name);
        if table.constraint_name_is_used(name) || of_trigger() {
            return Err(SqlError::new(
                code::DUPLICATE_OBJECT,
                format!("constraint \"{name}\" for relation \"{}\" already exists", table.name),
            ));
        }
        Ok(())
    }

    /// Triggers of table `oid`, in firing order (by name, as Postgres fires them).
    pub fn table_triggers(&self, oid: Oid) -> Vec<Arc<TriggerDef>> {
        let mut out: Vec<Arc<TriggerDef>> = self.triggers.values().filter(|t| t.table == oid).cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn put_trigger(&mut self, def: TriggerDef) {
        self.triggers.insert(def.oid, Arc::new(def));
    }

    pub fn drop_trigger(&mut self, oid: Oid) -> Option<Arc<TriggerDef>> {
        let dropped = self.triggers.remove(&oid)?;
        self.drop_comments(oid);
        if dropped.constraint != 0 {
            self.drop_comments(dropped.constraint);
        }
        Some(dropped)
    }

    fn drop_triggers_where(&mut self, gone: impl Fn(&TriggerDef) -> bool) {
        let oids: Vec<Oid> = self.triggers.values().filter(|t| gone(t)).map(|t| t.oid).collect();
        for oid in oids {
            self.drop_trigger(oid);
        }
    }

    /// Extended statistics objects, by OID.
    pub fn statistics(&self) -> impl Iterator<Item = &Arc<StatisticsDef>> {
        self.statistics.values()
    }

    pub fn statistics_by_oid(&self, oid: Oid) -> Option<&Arc<StatisticsDef>> {
        self.statistics.get(&oid)
    }

    pub fn find_statistics(&self, schema: &str, name: &str) -> Option<&Arc<StatisticsDef>> {
        self.statistics.values().find(|s| s.schema == schema && s.name == name)
    }

    /// Adds or replaces (same OID) a statistics object.
    pub fn put_statistics(&mut self, def: StatisticsDef) {
        self.statistics.insert(def.oid, Arc::new(def));
    }

    pub fn drop_statistics(&mut self, oid: Oid) -> Option<Arc<StatisticsDef>> {
        self.comments.retain(|(_, o, _), _| *o != oid);
        self.owners.remove(&oid);
        self.statistics.remove(&oid)
    }

    /// User-defined casts, by OID.
    pub fn casts(&self) -> impl Iterator<Item = &Arc<CastDef>> {
        self.casts.values()
    }

    pub fn find_cast(&self, source: &Type, target: &Type) -> Option<&Arc<CastDef>> {
        self.casts.values().find(|c| c.source == *source && c.target == *target)
    }

    /// The user-defined cast that converts `source` to `target` where an expression is analyzed: in a stored
    /// query one there was when it was stored, whatever was created or dropped since.
    pub fn cast_in_effect(&self, source: &Type, target: &Type) -> Option<Arc<CastDef>> {
        pgmem_types::context::pinned_cast(source, target).unwrap_or_else(|| self.find_cast(source, target).cloned())
    }

    pub fn put_cast(&mut self, def: CastDef) {
        self.casts.insert(def.oid, Arc::new(def));
    }

    pub fn drop_cast(&mut self, oid: Oid) -> Option<Arc<CastDef>> {
        self.comments.retain(|(_, o, _), _| *o != oid);
        self.casts.remove(&oid)
    }

    /// The constructor functions of range type `range` and of its multirange type.
    pub fn range_functions(&self, range: Oid) -> impl Iterator<Item = &Arc<FunctionDef>> {
        let multirange = match self.type_by_oid(range).map(|t| &t.kind) {
            Some(TypeDefKind::Range { multirange, .. }) => *multirange,
            _ => 0,
        };
        self.functions.values().filter(move |f| {
            f.language == INTERNAL_LANGUAGE
                && matches!(&f.ret, FuncReturn::Scalar(Type::Range(o)) if *o == range)
                    | matches!(&f.ret, FuncReturn::Scalar(Type::Multirange(o)) if *o == multirange)
        })
    }

    /// The range or multirange type that function `function` is a constructor of.
    pub fn range_constructor(&self, function: Oid) -> Option<Type> {
        let f = self.functions.get(&function).filter(|f| f.language == INTERNAL_LANGUAGE)?;
        match &f.ret {
            FuncReturn::Scalar(t @ (Type::Range(_) | Type::Multirange(_))) => Some(t.clone()),
            _ => None,
        }
    }

    /// Whether a type of that name exists, one that `create_type` would not move out of the way
    /// (an array type). Types share `pg_type`'s namespace with the row types of tables and views.
    pub fn type_exists(&self, schema: &str, name: &str) -> bool {
        let key = QualName::new(schema, name);
        self.types.contains_key(&key)
            || self.tables.contains_key(&key)
            || self.views.contains_key(&key)
            || self.extension_has_type(schema, name)
    }

    /// 42710 when a type cannot be created as, or renamed to, `schema.name`.
    pub fn ensure_type_name_free(&self, schema: &str, name: &str) -> SqlResult<()> {
        if self.type_exists(schema, name) {
            return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("type \"{name}\" already exists")));
        }
        Ok(())
    }

    pub fn create_type(&mut self, def: TypeDef) -> SqlResult<()> {
        self.ensure_type_name_free(&def.schema, &def.name)?;
        self.move_array_type_name(&def.schema, &def.name);
        self.name_array_type(def.oid, &def.schema, &def.name);
        self.types.insert(QualName::new(&def.schema, &def.name), Arc::new(def));
        Ok(())
    }

    /// Replaces a type definition (ALTER TYPE / ALTER DOMAIN); the name may change.
    pub fn replace_type(&mut self, old: &QualName, def: TypeDef) {
        if old.schema == def.schema && old.name != def.name {
            self.rename_array_type(def.oid, &def.schema, &def.name);
        }
        self.types.replace(old, QualName::new(&def.schema, &def.name), def);
    }

    /// Drops a type. A range type and its multirange type go together, with their constructor
    /// functions.
    pub fn drop_type(&mut self, name: &QualName) -> Option<Arc<TypeDef>> {
        let key_of = |t: &Arc<TypeDef>| QualName::new(&t.schema, &t.name);
        let partner = match &self.types.get(name)?.kind {
            TypeDefKind::Range { multirange: other, .. } | TypeDefKind::Multirange { range: other, .. } => {
                self.type_by_oid(*other).map(|t| (key_of(t), t.oid))
            }
            _ => None,
        };
        if let Some((key, other)) = partner {
            let range = self.types.get(name).filter(|t| matches!(t.kind, TypeDefKind::Range { .. })).map_or(other, |t| t.oid);
            let functions: Vec<Oid> = self.range_functions(range).map(|f| f.oid).collect();
            for f in functions {
                self.drop_function(f);
            }
            self.forget_type(&key);
        }
        self.forget_type(name)
    }

    fn forget_type(&mut self, name: &QualName) -> Option<Arc<TypeDef>> {
        let dropped = self.types.remove(name)?;
        self.array_names.remove(&dropped.oid);
        self.grants.retain(|g| g.object != GrantObject::Type(dropped.oid));
        self.owners.remove(&dropped.oid);
        self.casts.retain(|_, c| !type_mentions(&c.source, dropped.oid) && !type_mentions(&c.target, dropped.oid));
        Some(dropped)
    }

    /// Fails like Postgres when a new relation's row type would collide with a type.
    fn ensure_rowtype_free(&self, schema: &str, name: &str) -> SqlResult<()> {
        if self.types.contains_key(&QualName::new(schema, name)) || self.extension_has_type(schema, name) {
            return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("type \"{name}\" already exists")).with_hint(
                "A relation has an associated type of the same name, so you must use a name that doesn't conflict with any existing type.",
            ));
        }
        Ok(())
    }

    pub fn create_table(&mut self, def: TableDef) -> SqlResult<()> {
        self.ensure_relation_name_free(&def.schema, &def.name)?;
        self.ensure_rowtype_free(&def.schema, &def.name)?;
        for idx in &def.indexes {
            self.ensure_relation_name_free(&def.schema, &idx.name)?;
        }
        self.move_array_type_name(&def.schema, &def.name);
        self.name_array_type(def.oid, &def.schema, &def.name);
        self.tables.insert(def.qualified(), Arc::new(def));
        Ok(())
    }

    /// Replaces an existing table definition (ALTER TABLE). The name may change (RENAME).
    pub fn replace_table(&mut self, old: &QualName, def: TableDef) {
        if old.schema == def.schema && old.name != def.name {
            self.rename_array_type(def.oid, &def.schema, &def.name);
        }
        if let Some(before) = self.tables.get(old) {
            for c in before.constraints.iter().filter(|c| def.constraints.iter().all(|n| n.oid != c.oid)) {
                self.constraint_parents.remove(&c.oid);
            }
        }
        self.tables.replace(old, def.qualified(), def);
    }

    pub fn drop_table(&mut self, name: &QualName) -> Option<Arc<TableDef>> {
        let dropped = self.tables.remove(name)?;
        self.array_names.remove(&dropped.oid);
        self.partition_keys.remove(&dropped.oid);
        self.partition_bounds.remove(&dropped.oid);
        self.drop_inheritance(&dropped);
        for idx in &dropped.indexes {
            self.forget_index(idx.oid);
        }
        for c in &dropped.constraints {
            self.constraint_parents.remove(&c.oid);
        }
        // A constraint trigger depends (auto) on its FROM table too.
        self.drop_triggers_where(|t| t.table == dropped.oid || t.constr_rel == dropped.oid);
        self.drop_table_policies(dropped.oid);
        self.drop_table_rules(dropped.oid);
        let gone: Vec<Oid> = self.statistics.values().filter(|s| s.table == dropped.oid).map(|s| s.oid).collect();
        for oid in gone {
            self.drop_statistics(oid);
        }
        self.grants.retain(|g| g.object.relation_oid() != Some(dropped.oid));
        self.owners.remove(&dropped.oid);
        // Sequences owned by the table's columns go with it.
        let owned: Vec<QualName> = self.owned_sequences(&dropped).map(|s| QualName::new(&s.schema, &s.name)).collect();
        for s in owned {
            self.sequences.remove(&s);
        }
        Some(dropped)
    }

    pub fn create_view(&mut self, def: ViewDef, or_replace: bool) -> SqlResult<()> {
        let key = QualName::new(&def.schema, &def.name);
        if or_replace && self.views.contains_key(&key) {
            self.views.insert(key, Arc::new(def));
            return Ok(());
        }
        self.ensure_relation_name_free(&def.schema, &def.name)?;
        self.ensure_rowtype_free(&def.schema, &def.name)?;
        self.move_array_type_name(&def.schema, &def.name);
        self.name_array_type(def.oid, &def.schema, &def.name);
        self.views.insert(key, Arc::new(def));
        Ok(())
    }

    /// Replaces a view definition keeping its OID, grants and triggers (ALTER VIEW RENAME,
    /// SET SCHEMA); the name and schema may change.
    pub fn replace_view(&mut self, old: &QualName, def: ViewDef) {
        if old.schema == def.schema && old.name != def.name {
            self.rename_array_type(def.oid, &def.schema, &def.name);
        }
        self.views.replace(old, QualName::new(&def.schema, &def.name), def);
    }

    pub fn drop_view(&mut self, name: &QualName) -> Option<Arc<ViewDef>> {
        let dropped = self.views.remove(name)?;
        self.array_names.remove(&dropped.oid);
        // A constraint trigger depends (auto) on its FROM table too.
        self.drop_triggers_where(|t| t.table == dropped.oid || t.constr_rel == dropped.oid);
        self.drop_table_rules(dropped.oid);
        self.grants.retain(|g| g.object.relation_oid() != Some(dropped.oid));
        self.owners.remove(&dropped.oid);
        Some(dropped)
    }

    pub fn create_sequence(&mut self, def: SequenceDef) -> SqlResult<()> {
        self.ensure_relation_name_free(&def.schema, &def.name)?;
        self.sequences.insert(QualName::new(&def.schema, &def.name), Arc::new(def));
        Ok(())
    }

    /// Replaces a sequence definition (ALTER SEQUENCE, OWNED BY); the name may change.
    pub fn replace_sequence(&mut self, old: &QualName, def: SequenceDef) {
        self.sequences.replace(old, QualName::new(&def.schema, &def.name), def);
    }

    pub fn drop_sequence(&mut self, name: &QualName) -> Option<Arc<SequenceDef>> {
        self.sequences.remove(name)
    }

    /// Picks an unused relation name in `schema` the way Postgres' `ChooseRelationName` does:
    /// `makeObjectName(name1, columns, label)`, then with `label1`, `label2`, ... (the number
    /// joins the label, so long names are truncated further to fit it). `taken` holds names
    /// already claimed by the statement being analyzed.
    pub fn choose_relation_name(&self, schema: &str, name1: &str, columns: &[&str], label: &str, taken: &[String]) -> String {
        choose_object_name(name1, columns, label, |n| {
            !self.relation_name_is_used(schema, n)
                && !taken.iter().any(|t| t == n)
                && (self.names_in_flight.is_empty() || !self.names_in_flight.contains(&QualName::new(schema, n)))
        })
    }

    /// Makes [`Catalog::choose_relation_name`] on this copy avoid `names`: Postgres'
    /// `ChooseRelationName` looks for a name with a dirty snapshot, which shows what other
    /// transactions have not committed yet.
    pub fn set_names_in_flight(&mut self, names: BTreeSet<QualName>) {
        self.names_in_flight = Arc::new(names);
    }
}

pub fn undefined_schema(name: &str) -> SqlError {
    SqlError::new(code::INVALID_SCHEMA_NAME, format!("schema \"{name}\" does not exist"))
}

fn system_catalog_denied(object: &str) -> SqlError {
    SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to create \"pg_catalog.{object}\""))
        .with_detail("System catalog modifications are currently disallowed.")
}

/// NAMEDATALEN - 1: the longest identifier, in bytes.
pub const MAX_IDENTIFIER_LEN: usize = 63;

/// Postgres' default constraint/index name, `table_col1_col2_suffix`, shortened to 63 bytes the
/// way `makeObjectName` does (see [`make_object_name`]).
pub fn default_constraint_name(table: &str, columns: &[&str], suffix: &str) -> String {
    let addition = name_addition(columns);
    make_object_name(table, (!columns.is_empty()).then_some(addition.as_str()), suffix)
}

/// Postgres' `ChooseIndexNameAddition` (also `ChooseForeignKeyConstraintNameAddition` and
/// `ChooseExtendedStatisticNameAddition`): the names joined by `_`, stopping once the result
/// reaches NAMEDATALEN bytes.
pub fn name_addition(names: &[&str]) -> String {
    let mut buf = String::new();
    for n in names {
        if !buf.is_empty() {
            buf.push('_');
        }
        buf.push_str(&truncate_identifier((*n).to_owned()));
        if buf.len() > MAX_IDENTIFIER_LEN {
            break;
        }
    }
    buf
}

/// Postgres' `makeObjectName`: `name1[_name2]_label` in at most 63 bytes. The label is kept
/// whole; bytes are taken from the longer of `name1` and `name2` until the rest fits, and each
/// part is then cut back to a character boundary.
pub fn make_object_name(name1: &str, name2: Option<&str>, label: &str) -> String {
    let overhead = usize::from(name2.is_some()) + label.len() + 1;
    let avail = MAX_IDENTIFIER_LEN.saturating_sub(overhead);
    let (mut n1, mut n2) = (name1.len(), name2.map_or(0, str::len));
    while n1 + n2 > avail {
        if n1 > n2 {
            n1 -= 1;
        } else {
            n2 -= 1;
        }
    }
    let mut out = String::from(clip(name1, n1));
    if let Some(n) = name2 {
        out.push('_');
        out.push_str(clip(n, n2));
    }
    out.push('_');
    out.push_str(label);
    out
}

/// `ChooseRelationName` / `ChooseConstraintName`: the first name `free` accepts among
/// `makeObjectName(name1, columns, label)`, then with `label1`, `label2`, ...
pub fn choose_object_name(name1: &str, columns: &[&str], label: &str, mut free: impl FnMut(&str) -> bool) -> String {
    let addition = name_addition(columns);
    let name2 = (!columns.is_empty()).then_some(addition.as_str());
    let mut name = make_object_name(name1, name2, label);
    let mut pass = 0;
    while !free(&name) {
        pass += 1;
        name = make_object_name(name1, name2, &format!("{label}{pass}"));
    }
    name
}

/// `ChooseIndexColumnNames`: each repeat of a name gets the first free number (`a`, `a1`), the
/// name clipped so that both fit an identifier.
pub fn choose_index_column_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for original in names {
        let mut name = original.clone();
        let mut n = 0;
        while out.contains(&name) {
            n += 1;
            let number = n.to_string();
            name = format!("{}{number}", clip(&original, MAX_IDENTIFIER_LEN - number.len()));
        }
        out.push(name);
    }
    out
}

/// The longest prefix of `s` of at most `len` bytes that ends on a character boundary
/// (`pg_mbcliplen`).
pub(crate) fn clip(s: &str, len: usize) -> &str {
    let mut end = len.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Identifiers longer than NAMEDATALEN-1 (63) bytes are truncated, on a char boundary.
pub fn truncate_identifier(mut s: String) -> String {
    let end = clip(&s, MAX_IDENTIFIER_LEN).len();
    s.truncate(end);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str) -> TableDef {
        TableDef {
            oid: 0,
            schema: PUBLIC_SCHEMA.into(),
            name: name.into(),
            columns: vec![ColumnDef::new("id", Type::Int4)],
            constraints: vec![],
            indexes: vec![],
            matview: None,
            of_type: None,
            unlogged: false,
            replident: 'd',
            reloptions: Vec::new(),
            toast_reloptions: Vec::new(),
            has_toast_relation: false,
        }
    }

    /// Every statement copies the catalog: that must not copy what is in it (#435).
    #[test]
    fn a_copy_shares_what_it_does_not_change() {
        let mut c = Catalog::new();
        c.create_table(table("a")).expect("a");
        let mut copy = c.clone();
        assert!(c.tables.shares_all(&copy.tables) && c.array_names.shares_all(&copy.array_names));
        copy.create_sequence(SequenceDef::new("public", "s", Type::Int8)).expect("s");
        assert!(c.tables.shares_all(&copy.tables) && !c.sequences.shares_all(&copy.sequences));
        copy.create_table(table("b")).expect("b");
        assert_eq!((c.tables().count(), copy.tables().count()), (1, 2));
        assert_eq!((c.sequences().count(), copy.sequences().count()), (0, 1));
    }

    /// What the catalog looks up by OID or by name is what a search of every object finds, after
    /// any changes, also in a copy made before them (#435).
    #[test]
    fn lookups_find_what_a_search_finds() {
        let mut seed = 7_u64;
        let mut random = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut c = Catalog::new();
        let mut copies = Vec::new();
        for (i, schema) in ["s0", "s1"].into_iter().enumerate() {
            c.create_schema(SchemaDef { oid: 10 + i as Oid, name: schema.into(), owner: "o".into() }).expect(schema);
        }
        for step in 0..3_000 {
            let schema = format!("s{}", random(3));
            let (name, other) = (format!("t{}", random(8)), format!("t{}", random(8)));
            let q = QualName::new(&schema, &name);
            let mut def = c.table_q(&q).map_or_else(|| table(&name), |t| (**t).clone());
            match random(9) {
                0 | 1 => {
                    (def.oid, def.schema) = (c.alloc_oid(), schema);
                    let _ = c.create_table(def);
                }
                2 => {
                    c.drop_table(&q);
                }
                3 if c.relation(&schema, &other).is_none() => {
                    def.name = other;
                    if def.schema == schema && c.table_q(&q).is_some() {
                        c.replace_table(&q, def);
                    }
                }
                4 | 5 if c.table_q(&q).is_some() => {
                    let kind = if random(2) == 0 {
                        ConstraintKind::ForeignKey {
                            columns: vec![0],
                            ref_table: QualName::new(&format!("s{}", random(3)), &other),
                            ref_columns: vec![0],
                            on_delete: FkAction::NoAction,
                            on_update: FkAction::NoAction,
                            match_full: false,
                            delete_set_columns: vec![],
                            ref_index: 0,
                        }
                    } else {
                        ConstraintKind::Check { expr: Expr::Default }
                    };
                    let constraint = Constraint {
                        oid: c.alloc_oid(),
                        name: format!("c{}", random(6)),
                        kind,
                        deferrable: false,
                        initially_deferred: false,
                        validated: true,
                    };
                    def.constraints.truncate(random(3) as usize);
                    def.constraints.push(constraint);
                    def.columns[0].not_null = random(2) == 0;
                    c.replace_table(&q, def);
                }
                6 => {
                    let mut s = SequenceDef::new(&schema, format!("q{}", random(6)), Type::Int8);
                    (s.oid, s.owned_by) = (c.alloc_oid(), Some((name, "id".into())));
                    let _ = c.create_sequence(s);
                }
                7 if step % 5 == 0 => {
                    let _ = c.rename_schema(&schema, &format!("s{}", random(3)));
                }
                _ if step % 50 == 0 => copies.push(c.clone()),
                _ => {}
            }
        }
        copies.push(c);
        assert!(copies.iter().any(|c| c.sequences().count() > 3 && c.tables().count() > 6), "the changes left something");
        for c in &copies {
            for oid in FIRST_USER_OID..c.alloc_oid() {
                assert_eq!(c.table_by_oid(oid), c.tables().find(|t| t.oid == oid));
                let sequence = c.sequences().find(|s| s.oid == oid).map(|s| Relation::Sequence(Arc::clone(s)));
                assert_eq!(c.relation_by_oid(oid), c.table_by_oid(oid).map(|t| Relation::Table(Arc::clone(t))).or(sequence));
            }
            for schema in ["s0", "s1", "s2"] {
                for i in 0..8 {
                    let q = QualName::new(schema, &format!("t{i}"));
                    let refers = |t: &&Arc<TableDef>| {
                        t.constraints.iter().any(|c| matches!(&c.kind, ConstraintKind::ForeignKey { ref_table, .. } if *ref_table == q))
                    };
                    assert!(c.tables_referring_to(&q).eq(c.tables().filter(refers)));
                    let array = format!("_t{i}");
                    let owner = c.tables().find(|t| t.schema == schema && c.array_type_name(t.oid, &t.name) == array);
                    assert_eq!(c.array_type_owner(schema, &array), owner.map(|t| t.oid));
                    for name in [format!("c{i}"), format!("t{i}_id_not_null")] {
                        let has = |t: &Arc<TableDef>| {
                            t.has_constraint(&name) || t.live_columns().any(|(_, c)| c.not_null && t.not_null_name(c) == name)
                        };
                        assert_eq!(c.has_constraint_named(schema, &name), c.tables().any(|t| t.schema == schema && has(t)));
                    }
                }
            }
            for t in c.tables() {
                let owned = |s: &&Arc<SequenceDef>| s.schema == t.schema && s.owned_by.as_ref().is_some_and(|(o, _)| *o == t.name);
                assert!(c.owned_sequences(t).eq(c.sequences().filter(owned)));
            }
        }
    }

    #[test]
    fn relations_share_a_namespace() {
        let mut cat = Catalog::new();
        cat.create_table(table("users")).expect("create");
        let err = cat.create_table(table("users")).expect_err("dup");
        assert_eq!(err.code, "42P07");
        assert_eq!(err.message, "relation \"users\" already exists");
        assert!(matches!(cat.relation("public", "users"), Some(Relation::Table(_))));
    }

    #[test]
    fn default_names() {
        assert_eq!(default_constraint_name("users", &["email"], "key"), "users_email_key");
        assert_eq!(default_constraint_name("t", &[], "pkey"), "t_pkey");
        assert_eq!(truncate_identifier("x".repeat(70)).len(), 63);
    }

    #[test]
    fn repeated_index_columns_are_numbered_within_an_identifier() {
        let names = |s: &str, n: usize| choose_index_column_names(std::iter::repeat_n(s.to_owned(), n));
        assert_eq!(names("a", 3), ["a", "a1", "a2"]);
        let long = names(&"c".repeat(63), 11);
        assert_eq!(long[1], format!("{}1", "c".repeat(62)));
        assert_eq!(long[10], format!("{}10", "c".repeat(61)));
        // Never inside a character: 59 + 2 + 2 bytes leave room for 62.
        assert_eq!(names(&format!("{}éé", "e".repeat(59)), 2)[1], format!("{}é1", "e".repeat(59)));
    }

    #[test]
    fn choose_name_avoids_collisions() {
        let mut cat = Catalog::new();
        cat.create_table(table("t_pkey")).expect("create");
        assert_eq!(cat.choose_relation_name("public", "t", &[], "pkey", &[]), "t_pkey1");
    }

    #[test]
    fn make_object_name_truncates_like_postgres() {
        let t60 = "abcdefghij".repeat(6);
        assert_eq!(make_object_name(&t60, Some("id"), "seq"), format!("{}_id_seq", &t60[..56]));
        assert_eq!(make_object_name(&t60, Some("id"), "seq1"), format!("{}_id_seq1", &t60[..55]));
        assert_eq!(make_object_name(&t60, None, "pkey"), format!("{}_pkey", &t60[..58]));
        // The longer part gives way first.
        let (t, c) = ("t".repeat(40), "c".repeat(40));
        assert_eq!(make_object_name(&t, Some(&c), "seq"), format!("{}_{}_seq", &t[..29], &c[..29]));
        // Multibyte characters are never split: 'x' + 30 two-byte characters.
        let mb = format!("x{}", "\u{e9}".repeat(30));
        assert_eq!(make_object_name(&mb, Some("id"), "seq"), format!("x{}_id_seq", "\u{e9}".repeat(27)));
    }
}
