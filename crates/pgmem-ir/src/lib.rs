//! The dialect-neutral statement tree. Parsers (today `sqlparser`; an opt-in `pg_query`
//! front end later) lower their own ASTs into these types, and the binder in `pgmem-exec`
//! resolves names and types against the catalog. Nothing here knows about the catalog.
//!
//! Identifiers are already case-normalized: unquoted names are lower-cased, quoted names keep
//! their case, exactly as Postgres folds them.
//!
//! Postgres' grammar rewrites several special forms into plain function calls, and so do the
//! lowerings: `EXTRACT(f FROM x)` is `extract('f', x)`, `POSITION(a IN b)` is `position(a, b)`,
//! `SUBSTRING(x FROM a FOR b)` is `substring(x, a, b)`, `TRIM(BOTH c FROM x)` is `btrim(x, c)`.

use std::borrow::Cow;

/// The builtin aggregate functions, by name (the binder's `aggregate_kind` is checked against
/// this list in `pgmem-exec`): what a lowering needs to tell a column inside an aggregate call
/// from one outside it.
pub const AGGREGATE_FUNCTIONS: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "bool_and",
    "every",
    "bool_or",
    "string_agg",
    "array_agg",
    "range_agg",
    "range_intersect_agg",
    "jsonb_agg",
    "json_agg",
    "__pgmem_json_arrayagg",
    "jsonb_agg_strict",
    "json_agg_strict",
    "__pgmem_json_arrayagg_strict",
    "jsonb_object_agg",
    "json_object_agg",
    "__pgmem_json_objectagg",
    "jsonb_object_agg_strict",
    "json_object_agg_strict",
    "__pgmem_json_objectagg_strict",
    "stddev",
    "stddev_samp",
    "stddev_pop",
    "variance",
    "var_samp",
    "var_pop",
    "bit_and",
    "bit_or",
    "bit_xor",
    "corr",
    "covar_pop",
    "covar_samp",
    "regr_count",
    "regr_sxx",
    "regr_syy",
    "regr_sxy",
    "regr_avgx",
    "regr_avgy",
    "regr_r2",
    "regr_slope",
    "regr_intercept",
    "percentile_cont",
    "percentile_disc",
    "mode",
];

/// Whether `name` (unqualified, folded) is a builtin aggregate function.
pub fn is_aggregate_function(name: &str) -> bool {
    AGGREGATE_FUNCTIONS.contains(&name)
}

/// Whether pgmem added the schema to a name written without one, so that the stored expression keeps
/// its meaning. Errors show the name as written, and `Debug`, which error positions are found by,
/// is that of the written node. Two nodes are equal however their names were written.
#[derive(Clone, Copy, Debug, Default)]
pub struct SchemaAdded(pub bool);

impl PartialEq for SchemaAdded {
    fn eq(&self, _: &SchemaAdded) -> bool {
        true
    }
}

impl Eq for SchemaAdded {}

/// The OID of the user function a stored call means, once an overload added later could take the call
/// over. It says nothing new about the call: calls that differ only here are equal.
#[derive(Clone, Copy, Debug, Default)]
pub struct FunctionPin(pub Option<u32>);

impl PartialEq for FunctionPin {
    fn eq(&self, _: &FunctionPin) -> bool {
        true
    }
}

/// A possibly schema-qualified name (`public.users` → `["public", "users"]`).
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub struct ObjectName(pub Vec<String>);

impl ObjectName {
    pub fn simple(name: impl Into<String>) -> ObjectName {
        ObjectName(vec![name.into()])
    }

    /// The unqualified (last) part.
    pub fn base(&self) -> &str {
        self.0.last().map_or("", String::as_str)
    }

    /// The schema part, when qualified.
    pub fn schema(&self) -> Option<&str> {
        if self.0.len() >= 2 { Some(self.0[self.0.len() - 2].as_str()) } else { None }
    }

    /// The relation `oid` in a stored query, written `name` there. PostgreSQL stores the OID: the name in
    /// the query stays what it was, and is what columns are qualified with, whatever the relation is called
    /// or in which schema it is later. So it is with its columns: `columns` has what the query calls each of
    /// them, by attribute number, and an empty string for one it cannot name (a dropped one).
    pub fn stored_relation(oid: u32, name: &str, columns: Vec<String>) -> ObjectName {
        let mut parts = columns;
        parts.extend([format!("{STORED_RELATION}{oid}"), name.to_owned()]);
        ObjectName(parts)
    }

    /// This [`stored_relation`](ObjectName::stored_relation) as the target of a statement whose column lists
    /// (`INSERT INTO t (a)`, `SET a = 1`) have the names the columns have now. Its expressions still have those
    /// it was stored with.
    #[must_use]
    pub fn with_current_lists(mut self) -> ObjectName {
        if let Some(oid) = self.relation_oid() {
            let at = self.0.len() - 2;
            self.0[at] = format!("{CURRENT_LISTS}{oid}");
        }
        self
    }

    /// The relation this is the [`stored_relation`](ObjectName::stored_relation) name of.
    pub fn relation_oid(&self) -> Option<u32> {
        self.schema()?.strip_prefix([STORED_RELATION, CURRENT_LISTS])?.parse().ok()
    }

    /// What the expressions of the query this [`stored_relation`](ObjectName::stored_relation) is in call its
    /// columns.
    pub fn stored_columns(&self) -> Option<&[String]> {
        self.relation_oid()?;
        self.0.split_last_chunk::<2>().map(|(columns, _)| columns).filter(|c| !c.is_empty())
    }

    /// What the column lists of a statement with this target call its columns, if not what they are called now.
    pub fn listed_columns(&self) -> Option<&[String]> {
        self.stored_columns().filter(|_| self.schema().is_some_and(|s| s.starts_with(STORED_RELATION)))
    }
}

/// What the OID in a [`ObjectName::stored_relation`] follows. Only a quoted name with this control character
/// could be taken for one, and privileges are checked on the relation either way.
const STORED_RELATION: char = '\u{1}';

/// The same for [`ObjectName::with_current_lists`].
const CURRENT_LISTS: char = '\u{2}';

/// Without the columns of a stored relation: they are not names that what holds it uses.
impl std::fmt::Debug for ObjectName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let columns = self.stored_columns().map_or(0, <[String]>::len);
        f.debug_tuple("ObjectName").field(&&self.0[columns..]).finish()
    }
}

impl std::fmt::Display for ObjectName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.relation_oid().is_some() {
            return f.write_str(self.base());
        }
        f.write_str(&self.0.join("."))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    Query(Box<Query>),
    Insert(Box<Insert>),
    Update(Box<Update>),
    Delete(Box<Delete>),
    Merge(Box<Merge>),
    CreateTable(Box<CreateTable>),
    CreateView(Box<CreateView>),
    CreateIndex(Box<CreateIndex>),
    CreateSequence(Box<CreateSequence>),
    AlterTable(Box<AlterTable>),
    CreateType(Box<CreateType>),
    CreateDomain(Box<CreateDomain>),
    AlterType(Box<AlterType>),
    AlterDomain(Box<AlterDomain>),
    Drop(Box<Drop>),
    Truncate(Box<Truncate>),
    CreateSchema(Box<CreateSchema>),
    CreateDatabase {
        name: String,
        template: Option<String>,
    },
    DropDatabase {
        names: Vec<String>,
        if_exists: bool,
        force: bool,
    },
    /// `ALTER {TABLE|VIEW|SEQUENCE|TYPE|DOMAIN} name SET SCHEMA schema`.
    SetSchema {
        object_type: ObjectType,
        name: ObjectName,
        if_exists: bool,
        schema: String,
    },
    /// `ALTER SCHEMA name RENAME TO new` (`OWNER TO` is accepted as a no-op).
    AlterSchema {
        name: String,
        rename_to: Option<String>,
    },
    Transaction(TransactionStmt),
    /// `SET [SESSION|LOCAL] name = value` / `SET name TO value` / `SET TIME ZONE ...`.
    Set {
        name: String,
        value: Vec<String>,
        local: bool,
    },
    /// `RESET name` / `RESET ALL` (`name = None`).
    Reset {
        name: Option<String>,
    },
    /// `SHOW name`.
    Show {
        name: String,
    },
    /// `COMMENT ON object name IS 'text' | NULL`.
    Comment {
        target: CommentTarget,
        /// The object's name; for a column, the table name followed by the column name.
        name: ObjectName,
        text: Option<String>,
    },
    /// Statements accepted for client and migration-tool compatibility that have no effect in
    /// pgmem (`COMMENT ON`, `CREATE EXTENSION`, `ANALYZE`, `VACUUM`, `DISCARD ALL`, ...).
    /// `tag` is the CommandComplete tag Postgres sends.
    NoOp {
        tag: String,
    },
    /// Statements with no SQL content (`;` alone): Postgres answers EmptyQueryResponse.
    Empty,
    /// `PREPARE name [(type, ...)] AS statement`. `text` is the query string it came from
    /// (`pg_prepared_statements.statement`).
    Prepare(Box<Prepare>),
    /// `EXECUTE name [(arg, ...)]`.
    Execute {
        name: String,
        args: Vec<Expr>,
    },
    /// `DEALLOCATE [PREPARE] name | ALL` (`None` = ALL).
    Deallocate {
        name: Option<String>,
    },
    /// `DECLARE name [BINARY] [NO] [SCROLL] CURSOR [WITH[OUT] HOLD] FOR query`.
    DeclareCursor(Box<DeclareCursor>),
    /// `FETCH` / `MOVE` (`is_move`).
    Fetch {
        name: String,
        direction: FetchDirection,
        is_move: bool,
    },
    /// `CLOSE name | ALL` (`None` = ALL).
    CloseCursor {
        name: Option<String>,
    },
    /// `LISTEN channel`.
    Listen {
        channel: String,
    },
    /// `UNLISTEN channel | *` (`None` = *).
    Unlisten {
        channel: Option<String>,
    },
    /// `NOTIFY channel [, 'payload']`.
    Notify {
        channel: String,
        payload: Option<String>,
    },
    /// `DISCARD ALL | PLANS | SEQUENCES | TEMP`.
    Discard(DiscardKind),
    /// `EXPLAIN [ANALYZE] [(options)] statement`.
    Explain(Box<Explain>),
    /// `REINDEX [(options)] {INDEX | TABLE | SCHEMA | DATABASE | SYSTEM} [CONCURRENTLY] [name]`.
    Reindex(Box<Reindex>),
    /// `CLUSTER table [USING index]`.
    Cluster {
        table: ObjectName,
        /// None: the index the table was last clustered on.
        index: Option<String>,
    },
    /// `VACUUM` / `ANALYZE` naming tables (checked to exist), and `CLUSTER` without one.
    /// `in_block_ok` is false for the commands that refuse to run inside a transaction block.
    Maintenance {
        tag: String,
        tables: Vec<ObjectName>,
        in_block_ok: bool,
        /// `VACUUM (FULL)`, and `ANALYZE` alone or as an option of `VACUUM`.
        full: bool,
        analyze: bool,
        /// `VACUUM (SKIP_LOCKED)`: only `FULL` takes locks here.
        skip_locked: bool,
    },
    /// `COPY table [(columns)] | (query) {FROM | TO} {STDIN | STDOUT | 'file' | PROGRAM 'cmd'}
    /// [WITH] (options) [WHERE condition]`.
    Copy(Box<Copy>),
    /// `REFRESH MATERIALIZED VIEW [CONCURRENTLY] name [WITH [NO] DATA]`.
    RefreshMatview {
        name: ObjectName,
        concurrently: bool,
        with_data: bool,
    },
    /// `ALTER [MATERIALIZED] VIEW name RENAME TO new`.
    RenameView {
        name: ObjectName,
        new_name: String,
        materialized: bool,
        if_exists: bool,
    },
    CreateRole {
        name: String,
        options: Box<RoleOptions>,
        if_not_exists: bool,
    },
    AlterRole {
        name: String,
        action: AlterRoleAction,
    },
    /// `ALTER ROLE {name | ALL} [IN DATABASE db] {SET ... | RESET ...}` and
    /// `ALTER DATABASE db {SET ... | RESET ...}` (`pg_db_role_setting`): `role` None is ALL,
    /// `database` None is every database. `is_database` picks the command tag.
    AlterRoleConfig {
        role: Option<String>,
        database: Option<String>,
        action: ConfigAction,
        is_database: bool,
    },
    DropRole {
        names: Vec<String>,
        if_exists: bool,
    },
    /// GRANT / REVOKE of privileges on objects.
    Grant(Box<GrantStmt>),
    /// `GRANT role TO member` / `REVOKE role FROM member`.
    GrantRole {
        roles: Vec<String>,
        members: Vec<String>,
        admin: bool,
        revoke: bool,
    },
    /// `ALTER DEFAULT PRIVILEGES [IN SCHEMA s] {GRANT | REVOKE} ... ON {TABLES | ...}`.
    AlterDefaultPrivileges {
        /// `FOR ROLE` (empty: the current role).
        roles: Vec<String>,
        schemas: Vec<String>,
        kind: char,
        grant: Box<GrantStmt>,
    },
    DropOwned {
        roles: Vec<String>,
        cascade: bool,
    },
    ReassignOwned {
        roles: Vec<String>,
        to: String,
    },
    /// `ALTER {SCHEMA | SEQUENCE | VIEW | FUNCTION | TYPE | ...} name OWNER TO role`.
    AlterOwner {
        object: OwnedObject,
        name: ObjectName,
        owner: String,
    },
    CreateExtension {
        name: String,
        if_not_exists: bool,
        schema: Option<String>,
        version: Option<String>,
        /// Installs the extensions it requires too.
        cascade: bool,
    },
    DropExtension {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// `ALTER EXTENSION name {UPDATE [TO version] | SET SCHEMA s | ADD member | DROP member}`.
    AlterExtension {
        name: String,
        action: AlterExtensionAction,
    },
    CreateFunction(Box<CreateFunction>),
    CreateAggregate(Box<CreateAggregate>),
    /// `ALTER {FUNCTION | PROCEDURE | ROUTINE | AGGREGATE} name [(types)] action ...` (not `OWNER TO`).
    AlterFunction {
        name: ObjectName,
        types: Option<Vec<TypeName>>,
        kind: RoutineKind,
        actions: Vec<AlterFunctionAction>,
    },
    /// `DROP {FUNCTION | PROCEDURE | ROUTINE | AGGREGATE} [IF EXISTS] name [(types)], ... [CASCADE]`.
    DropFunction {
        items: Vec<(ObjectName, Option<Vec<TypeName>>)>,
        if_exists: bool,
        cascade: bool,
        kind: RoutineKind,
    },
    /// `CALL name(args)`.
    Call {
        name: ObjectName,
        args: Vec<Expr>,
    },
    /// `DO [LANGUAGE lang] body`.
    Do {
        language: String,
        body: String,
    },
    CreateTrigger(Box<CreateTrigger>),
    /// `CREATE STATISTICS [IF NOT EXISTS] [name] [(kinds)] ON items FROM table`.
    CreateStatistics(Box<CreateStatistics>),
    /// `ALTER STATISTICS name RENAME TO | SET SCHEMA | SET STATISTICS | OWNER TO`.
    AlterStatistics {
        name: ObjectName,
        if_exists: bool,
        action: AlterStatisticsAction,
    },
    /// `DROP STATISTICS [IF EXISTS] name, ... [CASCADE | RESTRICT]`.
    DropStatistics {
        names: Vec<ObjectName>,
        if_exists: bool,
        cascade: bool,
    },
    /// `CREATE CAST (source AS target) WITH FUNCTION | WITHOUT FUNCTION | WITH INOUT`.
    CreateCast(Box<CreateCast>),
    /// `DROP CAST [IF EXISTS] (source AS target) [CASCADE | RESTRICT]`.
    DropCast {
        source: TypeName,
        target: TypeName,
        if_exists: bool,
        cascade: bool,
    },
    /// `CREATE COLLATION [IF NOT EXISTS] name (options)` or `FROM existing`.
    CreateCollation(Box<CreateCollation>),
    /// `ALTER COLLATION name REFRESH VERSION | RENAME TO | SET SCHEMA | OWNER TO`.
    AlterCollation {
        name: ObjectName,
        action: AlterCollationAction,
    },
    /// `DROP COLLATION [IF EXISTS] name, ... [CASCADE | RESTRICT]`.
    DropCollation {
        names: Vec<ObjectName>,
        if_exists: bool,
        cascade: bool,
    },
    /// `CREATE EVENT TRIGGER name ON event [WHEN ...] EXECUTE FUNCTION function()`.
    CreateEventTrigger(Box<CreateEventTrigger>),
    /// `ALTER EVENT TRIGGER name DISABLE | ENABLE [REPLICA | ALWAYS] | RENAME TO | OWNER TO`.
    AlterEventTrigger {
        name: String,
        action: AlterEventTriggerAction,
    },
    /// `DROP EVENT TRIGGER [IF EXISTS] name, ... [CASCADE | RESTRICT]`.
    DropEventTrigger {
        names: Vec<String>,
        if_exists: bool,
    },
    DropTrigger {
        name: String,
        table: ObjectName,
        if_exists: bool,
        cascade: bool,
    },
    /// `CREATE [OR REPLACE] RULE name AS ON event TO table ...`.
    CreateRule(Box<CreateRule>),
    /// `ALTER RULE name ON table RENAME TO new_name`.
    RenameRule {
        name: String,
        table: ObjectName,
        new_name: String,
    },
    /// `DROP RULE [IF EXISTS] name ON table [CASCADE | RESTRICT]`.
    DropRule {
        name: String,
        table: ObjectName,
        if_exists: bool,
    },
    /// `CREATE POLICY name ON table ...`.
    CreatePolicy(Box<CreatePolicy>),
    /// `ALTER POLICY name ON table {RENAME TO new | [TO roles] [USING (...)] [WITH CHECK (...)]}`.
    AlterPolicy(Box<AlterPolicy>),
    /// `DROP POLICY [IF EXISTS] name ON table [CASCADE | RESTRICT]`.
    DropPolicy {
        name: String,
        table: ObjectName,
        if_exists: bool,
    },
    /// `ALTER TRIGGER name ON table RENAME TO new_name`.
    RenameTrigger {
        name: String,
        table: ObjectName,
        new_name: String,
    },
    /// `ALTER SEQUENCE [IF EXISTS] name options | RENAME TO new_name`.
    AlterSequence {
        name: ObjectName,
        if_exists: bool,
        options: Box<SequenceOptions>,
        rename_to: Option<String>,
    },
    /// `ALTER INDEX name ATTACH PARTITION partition_index`.
    AttachIndexPartition {
        index: ObjectName,
        partition: ObjectName,
    },
    /// `ALTER {TABLE | INDEX | VIEW | MATERIALIZED VIEW} [IF EXISTS] name {SET | RESET} (options)`:
    /// `object` is the keyword used.
    AlterRelOptions {
        object: ObjectType,
        name: ObjectName,
        if_exists: bool,
        reset: bool,
        options: Vec<RelOption>,
    },
    /// `ALTER INDEX [IF EXISTS] name RENAME TO new_name`.
    RenameIndex {
        name: ObjectName,
        new_name: String,
        if_exists: bool,
    },
    /// `SET CONSTRAINTS {ALL | name, ...} {DEFERRED | IMMEDIATE}` (`names` empty = ALL).
    SetConstraints {
        names: Vec<ObjectName>,
        deferred: bool,
    },
    /// `LOCK [TABLE] [ONLY] name, ... [IN mode MODE] [NOWAIT]`: `mode` from 1 (ACCESS SHARE)
    /// to 8 (ACCESS EXCLUSIVE, the default); each table with whether ONLY was given.
    Lock {
        tables: Vec<(ObjectName, bool)>,
        mode: u8,
        nowait: bool,
    },
}

/// Expanded GROUPING SETS: each set lists indexes into `Select::group_by`.
pub type GroupingSets = Vec<Vec<usize>>;

/// An item of a GROUP BY list with grouping sets, as it was written. The keys are indexes into
/// `Select::group_by`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupItem {
    /// An expression, a parenthesized list of them, or `()`.
    Keys(Vec<usize>),
    Rollup(Vec<GroupItem>),
    Cube(Vec<GroupItem>),
    Sets(Vec<GroupItem>),
}

/// `PREPARE`.
#[derive(Clone, Debug, PartialEq)]
pub struct Prepare {
    pub name: String,
    pub param_types: Vec<TypeName>,
    pub statement: Statement,
    pub text: String,
}

/// `DECLARE ... CURSOR`.
#[derive(Clone, Debug, PartialEq)]
pub struct DeclareCursor {
    pub name: String,
    pub query: Query,
    pub binary: bool,
    /// `SCROLL` (true), `NO SCROLL` (false), or neither.
    pub scroll: Option<bool>,
    pub hold: bool,
    pub text: String,
}

/// A FETCH / MOVE direction, normalized the way Postgres' grammar does: `NEXT` is
/// `Forward(Some(1))`, `PRIOR` is `Backward(Some(1))`, `FIRST` / `LAST` are `Absolute(1)` /
/// `Absolute(-1)`; `None` counts are `ALL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchDirection {
    Forward(Option<i64>),
    Backward(Option<i64>),
    Absolute(i64),
    Relative(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscardKind {
    All,
    Plans,
    Sequences,
    Temp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainFormat {
    Text,
    Json,
    Yaml,
    Xml,
}

/// `EXPLAIN`.
#[derive(Clone, Debug, PartialEq)]
pub struct Explain {
    pub statement: Statement,
    pub analyze: bool,
    pub verbose: bool,
    /// `COSTS`, on by default.
    pub costs: bool,
    /// `TIMING` and `SUMMARY`, by default on with ANALYZE.
    pub timing: Option<bool>,
    pub summary: Option<bool>,
    pub format: ExplainFormat,
}

/// `CREATE SCHEMA [IF NOT EXISTS] [name] [AUTHORIZATION role] [element ...]`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateSchema {
    /// None for `CREATE SCHEMA AUTHORIZATION role` (the schema is named after the role).
    pub name: Option<String>,
    pub if_not_exists: bool,
    pub authorization: Option<String>,
    /// Embedded `CREATE TABLE` / `CREATE VIEW` / ... statements, created in the new schema.
    pub elements: Vec<Statement>,
}

/// What a `COMMENT ON` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommentTarget {
    Table,
    View,
    MaterializedView,
    Sequence,
    Index,
    Column,
    Schema,
    Type,
    Domain,
    /// A function or procedure, with its argument types when given.
    Function(Option<Vec<TypeName>>),
    /// An aggregate, with its argument types.
    Aggregate(Vec<TypeName>),
    /// `CONSTRAINT name ON table`.
    Constraint(ObjectName),
    /// `CONSTRAINT name ON DOMAIN domain`.
    DomainConstraint(ObjectName),
    /// `TRIGGER name ON table`.
    Trigger(ObjectName),
    /// `POLICY name ON table`.
    Policy(ObjectName),
    /// `RULE name ON table`.
    Rule(ObjectName),
    /// `STATISTICS name`.
    Statistics,
    /// `CAST (source AS target)`; the comment's name is empty.
    Cast(TypeName, TypeName),
    /// `COLLATION name`.
    Collation,
    /// `EVENT TRIGGER name`.
    EventTrigger,
    /// Object kinds pgmem has no catalog entry for (extensions, roles, databases, ...):
    /// accepted without effect.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransactionStmt {
    Begin(TransactionModes),
    Commit {
        chain: bool,
    },
    Rollback {
        chain: bool,
    },
    Savepoint(String),
    Release(String),
    RollbackTo(String),
    SetTransaction(TransactionModes),
    /// `SET SESSION CHARACTERISTICS AS TRANSACTION`: the defaults of later transactions.
    SetSessionCharacteristics(TransactionModes),
}

/// The transaction modes a statement names; the last one of a kind counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransactionModes {
    pub isolation: Option<IsolationLevel>,
    pub read_only: Option<bool>,
    pub deferrable: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolationLevel {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl IsolationLevel {
    /// As `SHOW transaction_isolation` prints it.
    pub fn name(self) -> &'static str {
        match self {
            IsolationLevel::ReadUncommitted => "read uncommitted",
            IsolationLevel::ReadCommitted => "read committed",
            IsolationLevel::RepeatableRead => "repeatable read",
            IsolationLevel::Serializable => "serializable",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub with: Option<With>,
    pub body: SetExpr,
    pub order_by: Vec<OrderByExpr>,
    /// `None` = no LIMIT (or `LIMIT ALL`).
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    /// `FETCH FIRST n ROWS WITH TIES`: rows tied with the last one by ORDER BY are kept.
    pub with_ties: bool,
    /// `FOR UPDATE` / `FOR SHARE` ... (accepted; pgmem's snapshot model makes them no-ops).
    pub locking: Vec<LockClause>,
}

impl Query {
    pub fn from_body(body: SetExpr) -> Query {
        Query { with: None, body, order_by: Vec::new(), limit: None, offset: None, with_ties: false, locking: Vec::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockClause {
    pub strength: LockStrength,
    pub of: Vec<ObjectName>,
    pub nowait: bool,
    pub skip_locked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockStrength {
    Update,
    NoKeyUpdate,
    Share,
    KeyShare,
}

#[derive(Clone, Debug, PartialEq)]
pub struct With {
    pub recursive: bool,
    pub ctes: Vec<Cte>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cte {
    pub name: String,
    pub columns: Vec<String>,
    pub query: Box<Query>,
    pub materialized: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SetExpr {
    Select(Box<Select>),
    Values(Vec<Vec<Expr>>),
    /// A data-modifying statement (INSERT / UPDATE / DELETE / MERGE) as a WITH query.
    Dml(Box<Statement>),
    SetOp {
        op: SetOperator,
        all: bool,
        left: Box<SetExpr>,
        right: Box<SetExpr>,
    },
    /// A parenthesized query used as a set operand (may carry its own ORDER BY / LIMIT).
    Query(Box<Query>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOperator {
    Union,
    Intersect,
    Except,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Select {
    pub distinct: Distinct,
    pub projection: Vec<SelectItem>,
    pub from: Vec<TableRef>,
    pub selection: Option<Expr>,
    pub group_by: Vec<Expr>,
    /// `GROUPING SETS` / `ROLLUP` / `CUBE`, expanded: each set lists the `group_by`
    /// expressions it groups by (None for a plain GROUP BY).
    pub grouping_sets: Option<GroupingSets>,
    /// The GROUP BY list `grouping_sets` was expanded from (empty for a plain GROUP BY).
    pub group_items: Vec<GroupItem>,
    pub having: Option<Expr>,
    pub windows: Vec<NamedWindow>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum Distinct {
    #[default]
    All,
    Distinct,
    On(Vec<Expr>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SelectItem {
    Expr {
        expr: Expr,
        alias: Option<String>,
    },
    /// `*`
    Wildcard,
    /// `t.*`
    QualifiedWildcard(ObjectName),
    /// `(composite_expr).*`: one output column per field.
    FieldStar(Expr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableAlias {
    pub name: String,
    pub columns: Vec<String>,
    /// A column definition list (`AS t(a int, b text)`, for functions returning `record`):
    /// one type per column, or empty.
    pub column_types: Vec<TypeName>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TableRef {
    Table {
        name: ObjectName,
        alias: Option<TableAlias>,
        /// `ONLY name`: the table without its inheritance children.
        only: bool,
        /// `TABLESAMPLE` (kept for view definitions: every row is read).
        sample: Option<Box<TableSample>>,
    },
    Subquery {
        query: Box<Query>,
        alias: Option<TableAlias>,
        lateral: bool,
    },
    /// A set-returning function in FROM (`generate_series(1, 3) AS g(n)`, `unnest($1)`).
    Function {
        call: FunctionCall,
        alias: Option<TableAlias>,
        lateral: bool,
        with_ordinality: bool,
        /// In a stored query, what it calls the columns of a function with a composite result.
        columns: Option<ItemColumns>,
    },
    Join {
        left: Box<TableRef>,
        right: Box<TableRef>,
        kind: JoinKind,
        constraint: JoinConstraint,
        /// `JOIN ... USING (k) AS j`: names the merged USING columns.
        using_alias: Option<String>,
        /// `(a JOIN b) AS j(x, y)`: hides the inner table names behind one alias.
        alias: Option<TableAlias>,
    },
}

/// What a stored query calls the columns of a function in FROM with a composite result. PostgreSQL stores the numbers
/// of the attributes: one that is renamed is still found, and one added later is not taken for another of its name.
#[derive(Clone, PartialEq)]
pub struct ItemColumns {
    /// The OID of the composite or row type.
    pub ty: u32,
    /// The attributes, by the number that tells each from every other one its type has or had.
    pub attributes: Vec<(u32, String)>,
    /// The column that `WITH ORDINALITY` adds.
    pub ordinality: Option<String>,
}

/// Without the names: what holds it does not use them, as in [`ObjectName::stored_relation`].
impl std::fmt::Debug for ItemColumns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ItemColumns").field("ty", &self.ty).finish_non_exhaustive()
    }
}

/// `TABLESAMPLE method (percent) [REPEATABLE (seed)]`.
#[derive(Clone, Debug, PartialEq)]
pub struct TableSample {
    pub method: String,
    pub percent: Expr,
    pub repeatable: Option<Expr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JoinConstraint {
    On(Expr),
    Using(Vec<String>),
    Natural,
    None,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OrderByExpr {
    pub expr: Expr,
    pub desc: bool,
    /// `USING operator`, when it is not the `<` or `>` that `desc` stands for (`~<~`).
    pub using: Option<String>,
    /// `None` = default (NULLS LAST for ASC, NULLS FIRST for DESC).
    pub nulls_first: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NamedWindow {
    pub name: String,
    pub spec: WindowSpec,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct WindowSpec {
    /// `OVER (w ...)` refers to a named window it extends.
    pub base: Option<String>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<WindowFrame>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowFrame {
    pub units: FrameUnits,
    pub start: FrameBound,
    pub end: FrameBound,
    pub exclude: FrameExclude,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameUnits {
    Rows,
    Range,
    Groups,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(Box<Expr>),
    CurrentRow,
    Following(Box<Expr>),
    UnboundedFollowing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FrameExclude {
    #[default]
    NoOthers,
    CurrentRow,
    Group,
    Ties,
}

// ---------------------------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    /// An integer literal's text (typed int4 / int8 / numeric by magnitude in the binder).
    Integer(String),
    /// A decimal or exponent literal's text (Postgres types these as numeric).
    Decimal(String),
    /// A string constant: type `unknown` until context resolves it.
    String(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct TypeName {
    /// Lower-cased base type name as written (`int4`, `varchar`, `double precision`, ...).
    pub name: String,
    /// Type modifiers (`varchar(20)` → `[20]`, `numeric(10, 2)` → `[10, 2]`).
    pub modifiers: Vec<i64>,
    /// Number of `[]` array dimensions.
    pub array_dims: usize,
    /// The schema of a qualified type name (`app.mood`, `pg_catalog.int4`).
    pub schema: Option<String>,
    pub schema_added: SchemaAdded,
    /// Set for the cast that a field of a row has in a stored query because the row was cast to a composite
    /// type: the type modifier of that type's field (-1: none). PostgreSQL adds the cast itself
    /// (`COERCE_IMPLICIT_CAST`), so it prints only where such casts do.
    pub of_field: Option<i32>,
}

impl std::fmt::Debug for TypeName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let TypeName { name, modifiers, array_dims, schema, schema_added, of_field } = self;
        let mut shown = f.debug_struct("TypeName");
        shown
            .field("name", name)
            .field("modifiers", modifiers)
            .field("array_dims", array_dims)
            .field("schema", if schema_added.0 { &None::<String> } else { schema });
        if let Some(typmod) = of_field {
            shown.field("of_field", typmod);
        }
        shown.finish()
    }
}

impl TypeName {
    pub fn simple(name: impl Into<String>) -> TypeName {
        TypeName { name: name.into(), modifiers: Vec::new(), array_dims: 0, schema: None, schema_added: SchemaAdded(false), of_field: None }
    }

    /// `pg_attribute.attndims` of a column declared with this type.
    pub fn attndims(&self) -> i16 {
        i16::try_from(self.array_dims).unwrap_or(i16::MAX)
    }
}

/// The collation of an [`Expr::Collate`]. Reads as its name; `Debug`, which error positions are found by,
/// is that of the name as written.
#[derive(Clone, PartialEq, Eq)]
pub struct CollationName {
    pub name: ObjectName,
    pub schema_added: SchemaAdded,
}

impl From<ObjectName> for CollationName {
    fn from(name: ObjectName) -> CollationName {
        CollationName { name, schema_added: SchemaAdded(false) }
    }
}

impl std::fmt::Debug for CollationName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.schema_added.0 { ObjectName::simple(self.name.base()).fmt(f) } else { self.name.fmt(f) }
    }
}

impl std::ops::Deref for CollationName {
    type Target = ObjectName;

    fn deref(&self) -> &ObjectName {
        &self.name
    }
}

/// An operator by its Postgres name, with the schema it was written with: `OPERATOR(pg_catalog.+)`.
/// Reads as the bare name; `Debug`, which error positions are found by, has the schema. Two are equal
/// however they were written, as `a OPERATOR(pg_catalog.+) 1` is the expression `a + 1`.
#[derive(Clone)]
pub struct OperatorName {
    /// The parts before the name: none, a schema, or more than PostgreSQL takes.
    pub qualifier: Vec<String>,
    /// In a stored expression that names an extension's schema: the extensions that had the operator there.
    /// It is one of theirs, wherever they are moved.
    pub extensions: Vec<String>,
    name: String,
}

impl OperatorName {
    /// `parts` with the operator last.
    pub fn qualified(mut parts: Vec<String>) -> OperatorName {
        let name = parts.pop().unwrap_or_default();
        OperatorName { qualifier: parts, extensions: Vec::new(), name }
    }

    /// The operator `name` of the same schema or extensions.
    #[must_use]
    pub fn sibling(&self, name: &str) -> OperatorName {
        OperatorName { name: name.to_owned(), ..self.clone() }
    }

    /// The name without a schema.
    pub fn as_str(&self) -> &str {
        &self.name
    }

    /// The name as errors show it: `+`, `pg_catalog.+`.
    pub fn written(&self) -> String {
        self.qualifier.iter().chain([&self.name]).map(String::as_str).collect::<Vec<_>>().join(".")
    }
}

impl std::fmt::Debug for OperatorName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.qualifier.is_empty() { self.name.fmt(f) } else { self.written().fmt(f) }
    }
}

impl std::ops::Deref for OperatorName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.name
    }
}

impl PartialEq for OperatorName {
    fn eq(&self, other: &OperatorName) -> bool {
        self.name == other.name
    }
}

impl Eq for OperatorName {}

impl PartialEq<str> for OperatorName {
    fn eq(&self, other: &str) -> bool {
        self.name == other
    }
}

impl PartialEq<&str> for OperatorName {
    fn eq(&self, other: &&str) -> bool {
        self.name == *other
    }
}

impl From<&str> for OperatorName {
    fn from(name: &str) -> OperatorName {
        OperatorName { qualifier: Vec::new(), extensions: Vec::new(), name: name.to_owned() }
    }
}

/// What `walk_leaves_mut` visits.
pub enum Leaf<'a> {
    Type(&'a mut TypeName),
    /// A string constant's text (of a [`Literal::String`] or an [`Expr::TypedString`]).
    String(&'a mut String),
    /// The field name of an [`Expr::FieldAccess`], before the leaves of the expression it is of.
    Field(&'a mut String),
    /// The last part of a qualified column reference: `p.a` may be field `a` of a function's parameter `p`.
    ColumnName(&'a mut String),
    /// The items of a `ROW(...)` cast to a type, before their leaves.
    Row(&'a mut TypeName, &'a mut Vec<Expr>),
    /// What is compared with the columns of a subquery (`row` in `row IN (SELECT ...)`), before its leaves.
    Compared(&'a mut Expr),
    /// A SET target below a column (`c.x` in `SET c.x = 1`), before the leaves of its value. The
    /// fields after a subscript are strings among those ([`STORE_FUNCTION`]).
    SetTarget(&'a mut Vec<String>),
    /// The select list of a [`Select`] or a RETURNING list, before the leaves of its items.
    Projection(&'a mut Vec<SelectItem>),
    /// The collation of an [`Expr::Collate`], and whether its schema was added to the name.
    Collation(&'a mut ObjectName, &'a mut SchemaAdded),
    /// An operator that `OPERATOR(...)` can name.
    Operator(&'a mut OperatorName),
    /// A relation in FROM: a WITH query when it is a bare name one in scope has (see [`Leaf::Cte`]).
    Relation(&'a mut ObjectName),
    /// The table a data-modifying statement writes, never a WITH query.
    Target(&'a mut ObjectName),
    /// The function a call names, and whether its schema was added to the name.
    Function(&'a mut ObjectName, &'a mut SchemaAdded, &'a mut FunctionPin),
    /// A function in FROM, its alias and what a stored query calls its columns, before the leaves of the call.
    FromFunction(&'a FunctionCall, &'a mut Option<TableAlias>, &'a mut Option<ItemColumns>),
    /// The schema and table a column reference (`s.t.c`) or `s.t.*` is qualified with.
    ColumnTable(&'a mut [String]),
    /// From here on this WITH query is in scope.
    Cte(&'a str),
    /// The last so many WITH queries go out of scope.
    EndCtes(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Literal(Literal),
    /// A column reference, possibly qualified (`id`, `u.id`, `public.users.id`).
    Column(Vec<String>),
    /// `$n` (1-based, as written).
    Param(usize),
    /// A typed constant: `interval '1 day'`, `timestamptz '...'`, `'...'::type` folded early
    /// is NOT done here — those stay `Cast`. This is only the `type 'literal'` syntax.
    TypedString {
        ty: TypeName,
        value: String,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    /// A binary operator by its Postgres name (`=`, `<>`, `+`, `||`, `->>`, `@>`, `~~`, ...).
    Binary {
        op: OperatorName,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    /// `IS [NOT] TRUE / FALSE / UNKNOWN` (`value = None` is UNKNOWN).
    IsBool {
        expr: Box<Expr>,
        value: Option<bool>,
        negated: bool,
    },
    IsDistinctFrom {
        left: Box<Expr>,
        right: Box<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
        symmetric: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        query: Box<Query>,
        negated: bool,
    },
    Exists {
        query: Box<Query>,
        negated: bool,
    },
    /// A scalar subquery `(SELECT ...)`.
    Subquery(Box<Query>),
    /// `left op ANY|SOME|ALL (array_expr)` or `(subquery)`.
    AnyAll {
        left: Box<Expr>,
        op: OperatorName,
        right: AnyAllRight,
        all: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
        negated: bool,
        case_insensitive: bool,
    },
    SimilarTo {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_result: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        ty: TypeName,
    },
    Function(Box<FunctionCall>),
    /// `ARRAY[a, b, c]`.
    Array(Vec<Expr>),
    /// `ARRAY(SELECT ...)`.
    ArraySubquery(Box<Query>),
    /// `expr[index]` (1-based) or `expr[lower:upper]`. `x[1][2]` nests, as one subscripting of `x`.
    Subscript {
        expr: Box<Expr>,
        index: Subscript,
        /// `expr` is subscripted itself, in parentheses: `(x[1:2])[1]` reads the slice's first
        /// element, `x[1:2][1]` slices two dimensions.
        nested: bool,
    },
    /// `ROW(a, b)` / `(a, b)`.
    Row(Vec<Expr>),
    /// `expr COLLATE "C"` (collations are accepted and ignored: pgmem compares bytewise).
    Collate {
        expr: Box<Expr>,
        /// In a stored expression, qualified when it is a user collation.
        collation: CollationName,
    },
    /// `expr AT TIME ZONE zone`.
    AtTimeZone {
        expr: Box<Expr>,
        zone: Box<Expr>,
    },
    /// `(composite_expr).field`.
    FieldAccess {
        expr: Box<Expr>,
        field: String,
    },
    /// The bare `DEFAULT` keyword in an INSERT VALUES row or an UPDATE SET.
    Default,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AnyAllRight {
    Array(Box<Expr>),
    Subquery(Box<Query>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Subscript {
    Index(Box<Expr>),
    Slice { lower: Option<Box<Expr>>, upper: Option<Box<Expr>> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Minus,
    Plus,
    /// `~` bitwise not.
    BitNot,
    /// `|/` square root, `||/` cube root, `@` absolute value.
    SquareRoot,
    CubeRoot,
    /// `!!`: the negation of a `tsquery`.
    QueryNot,
    Abs,
    /// `OPERATOR(schema.op)`: any name.
    Named(OperatorName),
}

impl UnaryOp {
    /// The operator by its Postgres name.
    pub fn name(&self) -> &str {
        match self {
            UnaryOp::Minus => "-",
            UnaryOp::Plus => "+",
            UnaryOp::BitNot => "~",
            UnaryOp::SquareRoot => "|/",
            UnaryOp::CubeRoot => "||/",
            UnaryOp::QueryNot => "!!",
            UnaryOp::Abs => "@",
            UnaryOp::Named(op) => op,
        }
    }

    /// The name as errors show it, with the schema it was written with.
    pub fn written(&self) -> String {
        match self {
            UnaryOp::Named(op) => op.written(),
            _ => self.name().to_owned(),
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct FunctionCall {
    pub name: ObjectName,
    pub schema_added: SchemaAdded,
    pub pin: FunctionPin,
    pub args: Vec<Expr>,
    /// `count(*)`.
    pub star: bool,
    pub distinct: bool,
    /// `agg(x ORDER BY y)`.
    pub order_by: Vec<OrderByExpr>,
    pub filter: Option<Box<Expr>>,
    pub over: Option<WindowSpec>,
    /// `percentile_cont(0.5) WITHIN GROUP (ORDER BY x)`.
    pub within_group: Vec<OrderByExpr>,
    /// `VARIADIC` on the last argument.
    pub variadic: bool,
    pub form: CallForm,
}

/// How a call was written, for printing it back.
#[derive(Clone, Debug, Default)]
pub enum CallForm {
    /// `name(args)`.
    #[default]
    Call,
    /// The syntax SQL has for the function: `TRIM(LEADING 'x' FROM s)`, `SUBSTRING(s FROM 2)`.
    SqlSyntax,
    /// `name(1, days => 2)`: the arguments as written, each by its index in
    /// [`FunctionCall::args`], which has the defaults of the others too.
    Named(std::sync::Arc<[(usize, Option<String>)]>),
}

/// Two calls are the same however they are written (PostgreSQL's `equal` skips `CoercionForm`):
/// `GROUP BY substring(s, 1, 2)` covers `SUBSTRING(s FROM 1 FOR 2)`.
impl PartialEq for CallForm {
    fn eq(&self, _: &CallForm) -> bool {
        true
    }
}

impl std::fmt::Debug for FunctionCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let FunctionCall { name: _, schema_added: _, pin: _, args, star, distinct, order_by, filter, over, within_group, variadic, form } =
            self;
        f.debug_struct("FunctionCall")
            .field("name", &self.written_name())
            .field("args", args)
            .field("star", star)
            .field("distinct", distinct)
            .field("order_by", order_by)
            .field("filter", filter)
            .field("over", over)
            .field("within_group", within_group)
            .field("variadic", variadic)
            .field("form", form)
            .finish()
    }
}

impl FunctionCall {
    /// The name as the statement has it, for messages.
    pub fn written_name(&self) -> Cow<'_, ObjectName> {
        if self.schema_added.0 { Cow::Owned(ObjectName::simple(self.name.base())) } else { Cow::Borrowed(&self.name) }
    }

    pub fn new(name: &str, args: Vec<Expr>) -> FunctionCall {
        FunctionCall {
            name: ObjectName::simple(name),
            schema_added: SchemaAdded(false),
            pin: FunctionPin(None),
            args,
            star: false,
            distinct: false,
            order_by: Vec::new(),
            filter: None,
            over: None,
            within_group: Vec::new(),
            variadic: false,
            form: CallForm::Call,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// DML
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Copy {
    /// The table (with an optional column list), or None for `COPY (query) TO`.
    pub table: Option<ObjectName>,
    pub columns: Vec<String>,
    /// `COPY (SELECT ... | INSERT/UPDATE/DELETE ... RETURNING ...) TO`.
    pub query: Option<Box<Statement>>,
    /// COPY FROM (true) or COPY TO.
    pub from: bool,
    pub target: CopyTarget,
    /// Options in the order written (legacy options are mapped to their generic names).
    pub options: Vec<CopyOption>,
    pub where_clause: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyTarget {
    /// STDIN / STDOUT (the CopyIn / CopyOut sub-protocol).
    Stdio,
    File(String),
    Program(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOption {
    pub name: String,
    pub value: CopyOptionValue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyOptionValue {
    None,
    /// A string, number or word argument.
    Str(String),
    /// `*` (FORCE_QUOTE * / FORCE_NOT_NULL * / FORCE_NULL *).
    Star,
    /// A parenthesized column list.
    List(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Insert {
    pub with: Option<With>,
    pub table: ObjectName,
    pub alias: Option<String>,
    pub columns: Vec<String>,
    pub source: InsertSource,
    /// `OVERRIDING SYSTEM VALUE` lets explicit values into `GENERATED ALWAYS AS IDENTITY`.
    pub overriding_system_value: bool,
    /// `OVERRIDING USER VALUE`: explicit values for identity columns are ignored.
    pub overriding_user_value: bool,
    pub on_conflict: Option<OnConflict>,
    pub returning: Vec<SelectItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InsertSource {
    /// `VALUES (...), (...)` — rows may contain `Expr::Default`.
    Values(Vec<Vec<Expr>>),
    Query(Box<Query>),
    DefaultValues,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OnConflict {
    pub target: ConflictTarget,
    pub action: ConflictAction,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConflictTarget {
    None,
    /// `(col, ..., (expr), ...) [WHERE predicate]`: plain columns and expression elements.
    Columns {
        columns: Vec<String>,
        exprs: Vec<Expr>,
        selection: Option<Expr>,
    },
    Constraint(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConflictAction {
    Nothing,
    Update { assignments: Vec<Assignment>, selection: Option<Expr> },
}

/// The function call standing for the value of a subscripted SET target: `SET c.f[i].g = v` is
/// parsed as `SET c.f = store('i', i, '.', 'g', v)`. After an `i` comes a subscript, after an
/// `r` the bounds of a slice (NULL when omitted), after a `.` a field name.
pub const STORE_FUNCTION: &str = "__pgmem_store";

#[derive(Clone, Debug, PartialEq)]
pub struct Assignment {
    /// One target, or several for `SET (a, b) = (x, y)`. A target is a column name followed
    /// by composite field names (`SET addr.zip = ...` is `["addr", "zip"]`).
    pub columns: Vec<Vec<String>>,
    pub value: Expr,
    /// `SET (a) = value`: one target in parentheses, whose value must be a sub-SELECT or a row of one
    /// (the parser makes `SET a = x` of `SET (a) = ROW(x)`). Never set for several targets.
    pub parenthesized: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub with: Option<With>,
    pub table: ObjectName,
    pub alias: Option<String>,
    /// `UPDATE ONLY t`: not its inheritance children.
    pub only: bool,
    pub assignments: Vec<Assignment>,
    pub from: Vec<TableRef>,
    pub selection: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Delete {
    pub with: Option<With>,
    pub table: ObjectName,
    pub alias: Option<String>,
    /// `DELETE FROM ONLY t`: not its inheritance children.
    pub only: bool,
    pub using: Vec<TableRef>,
    pub selection: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

/// `MERGE INTO target [alias] USING source ON condition WHEN ... [RETURNING ...]`.
#[derive(Clone, Debug, PartialEq)]
pub struct Merge {
    pub with: Option<With>,
    pub table: ObjectName,
    pub alias: Option<String>,
    /// `MERGE INTO ONLY t`: not its inheritance children.
    pub only: bool,
    pub source: TableRef,
    pub on: Expr,
    pub clauses: Vec<MergeWhen>,
    pub returning: Vec<SelectItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMatch {
    Matched,
    /// `NOT MATCHED [BY TARGET]`: a source row without a target row.
    NotMatchedByTarget,
    /// `NOT MATCHED BY SOURCE`: a target row without a source row.
    NotMatchedBySource,
}

/// One `WHEN [NOT] MATCHED [BY ...] [AND condition] THEN action`.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeWhen {
    pub kind: MergeMatch,
    pub condition: Option<Expr>,
    pub action: MergeAction,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MergeAction {
    Update(Vec<Assignment>),
    Delete,
    DoNothing,
    /// `INSERT [(columns)] [OVERRIDING SYSTEM VALUE] VALUES (...)`; `values: None` is
    /// `DEFAULT VALUES`.
    Insert {
        columns: Vec<String>,
        values: Option<Vec<Expr>>,
        overriding_system_value: bool,
    },
}

// ---------------------------------------------------------------------------------------------
// DDL
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct CreateTable {
    pub name: ObjectName,
    pub if_not_exists: bool,
    pub temporary: bool,
    pub columns: Vec<ColumnDef>,
    pub constraints: Vec<TableConstraint>,
    /// `CREATE TABLE t AS SELECT ...`.
    pub as_query: Option<Box<Query>>,
    pub options: CreateTableOptions,
}

/// The less common parts of CREATE TABLE.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateTableOptions {
    /// `AS ... WITH [NO] DATA`.
    pub with_data: bool,
    pub on_commit: OnCommit,
    pub unlogged: bool,
    /// `LIKE source [INCLUDING ...]` elements, each before the column at `position`.
    pub likes: Vec<LikeClause>,
    /// `CREATE TABLE t (a, b) AS ...`: names for the query's columns.
    pub column_names: Vec<String>,
    /// `PARTITION BY strategy (key, ...)`.
    pub partition_by: Option<PartitionSpec>,
    /// `PARTITION OF parent FOR VALUES ... | DEFAULT`.
    pub partition_of: Option<(ObjectName, PartitionBoundSpec)>,
    /// `OF composite_type`: a typed table, whose `columns` are only options of the type's.
    pub of_type: Option<TypeName>,
    /// `WITH (storage_parameter [= value], ...)`.
    pub reloptions: Vec<RelOption>,
    /// `INHERITS (parent, ...)`.
    pub inherits: Vec<ObjectName>,
}

/// One storage parameter of a `WITH (...)` / `SET (...)` / `RESET (...)` list: `[namespace.]name
/// [= value]`, the name folded like an identifier and the value as written (text).
#[derive(Clone, Debug, PartialEq)]
pub struct RelOption {
    pub namespace: Option<String>,
    pub name: String,
    pub value: Option<String>,
}

/// `PARTITION BY RANGE | LIST | HASH (key, ...)`: each key a column or an expression.
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionSpec {
    /// `range`, `list` or `hash` (lower case).
    pub strategy: String,
    pub keys: Vec<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PartitionBoundSpec {
    Default,
    In(Vec<Expr>),
    Range { from: Vec<RangeBoundSpec>, to: Vec<RangeBoundSpec> },
    Hash { modulus: u64, remainder: u64 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum RangeBoundSpec {
    MinValue,
    MaxValue,
    Expr(Expr),
}

impl Default for CreateTableOptions {
    fn default() -> Self {
        CreateTableOptions {
            with_data: true,
            on_commit: OnCommit::PreserveRows,
            unlogged: false,
            likes: Vec::new(),
            column_names: Vec::new(),
            partition_by: None,
            partition_of: None,
            of_type: None,
            reloptions: Vec::new(),
            inherits: Vec::new(),
        }
    }
}

/// A temporary table's `ON COMMIT` action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnCommit {
    PreserveRows,
    DeleteRows,
    Drop,
}

/// `LIKE source [INCLUDING | EXCLUDING {DEFAULTS | CONSTRAINTS | INDEXES | IDENTITY |
/// GENERATED | COMMENTS | STORAGE | STATISTICS | COMPRESSION | ALL}] ...`.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct LikeClause {
    pub position: usize,
    pub table: ObjectName,
    pub defaults: bool,
    pub constraints: bool,
    pub indexes: bool,
    pub identity: bool,
    pub generated: bool,
    pub comments: bool,
    pub storage: bool,
    pub compression: bool,
    pub statistics: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub ty: TypeName,
    pub constraints: Vec<ColumnConstraint>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnConstraint {
    pub name: Option<String>,
    pub kind: ColumnConstraintKind,
    pub timing: ConstraintTiming,
    /// `WITH (storage_parameter, ...)` of a PRIMARY KEY / UNIQUE constraint's index.
    pub reloptions: Vec<RelOption>,
}

/// `[NOT] DEFERRABLE [INITIALLY DEFERRED | IMMEDIATE]` and `NOT VALID`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ConstraintTiming {
    pub deferrable: bool,
    pub initially_deferred: bool,
    pub not_valid: bool,
    /// `NO INHERIT` (`connoinherit`) of a CHECK or NOT NULL constraint.
    pub no_inherit: bool,
}

/// How a generated column is stored: `GENERATED ALWAYS AS (expr) STORED` or Postgres 18's
/// `VIRTUAL` (also the default when neither word is written).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GeneratedKind {
    #[default]
    Stored,
    Virtual,
}

impl GeneratedKind {
    /// `pg_attribute.attgenerated`.
    pub fn attgenerated(self) -> char {
        match self {
            GeneratedKind::Stored => 's',
            GeneratedKind::Virtual => 'v',
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ColumnConstraintKind {
    NotNull,
    Null,
    PrimaryKey,
    Unique {
        nulls_not_distinct: bool,
    },
    Check(Expr),
    References(ForeignKeyRef),
    Default(Expr),
    /// `GENERATED ALWAYS AS (expr) { VIRTUAL | STORED }`.
    Generated {
        expr: Expr,
        kind: GeneratedKind,
    },
    /// Inline `STORAGE { PLAIN | EXTERNAL | EXTENDED | MAIN | DEFAULT }`.
    Storage(String),
    /// Inline `COMPRESSION { pglz | lz4 | DEFAULT }`.
    Compression(String),
    /// `COLLATE name`.
    Collate(ObjectName),
    /// `GENERATED {ALWAYS | BY DEFAULT} AS IDENTITY`.
    Identity {
        always: bool,
        options: SequenceOptions,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ForeignKeyRef {
    pub table: ObjectName,
    /// Empty = the referenced table's primary key.
    pub columns: Vec<String>,
    pub on_delete: ReferentialAction,
    pub on_update: ReferentialAction,
    /// `MATCH FULL` (else MATCH SIMPLE).
    pub match_full: bool,
    /// `ON DELETE SET NULL (cols)` / `SET DEFAULT (cols)`: the columns set (empty = all).
    pub delete_set_columns: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ReferentialAction {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableConstraint {
    pub name: Option<String>,
    pub kind: TableConstraintKind,
    pub timing: ConstraintTiming,
    /// `WITH (storage_parameter, ...)` of the constraint's index (PRIMARY KEY, UNIQUE, EXCLUDE).
    pub reloptions: Vec<RelOption>,
    /// `INCLUDE (column, ...)` of the constraint's index (PRIMARY KEY, UNIQUE, EXCLUDE).
    pub include: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TableConstraintKind {
    PrimaryKey(Vec<String>),
    Unique {
        columns: Vec<String>,
        nulls_not_distinct: bool,
    },
    Check(Expr),
    ForeignKey {
        columns: Vec<String>,
        references: ForeignKeyRef,
    },
    /// `{PRIMARY KEY | UNIQUE} USING INDEX index`: adopts an existing unique index.
    UsingIndex {
        primary: bool,
        index: String,
    },
    /// `EXCLUDE [USING method] (element WITH operator, ...) [WHERE (predicate)]`.
    Exclude {
        method: Option<String>,
        elements: Vec<(Expr, String)>,
        /// The operator class written on each element.
        opclasses: Vec<Option<ObjectName>>,
        predicate: Option<Expr>,
    },
    /// `[CONSTRAINT name] NOT NULL column [NO INHERIT]` (Postgres 18 table constraint).
    NotNull(String),
    /// `{PRIMARY KEY | UNIQUE} (a, ..., b WITHOUT OVERLAPS)`: equal on the leading columns,
    /// overlapping on the last.
    Temporal {
        primary: bool,
        columns: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateView {
    pub name: ObjectName,
    pub temporary: bool,
    pub or_replace: bool,
    pub columns: Vec<String>,
    pub query: Box<Query>,
    pub materialized: bool,
    /// `WITH [CASCADED | LOCAL] CHECK OPTION`.
    pub check_option: bool,
    /// The check option was written `WITH LOCAL CHECK OPTION`.
    pub check_local: bool,
    /// `WITH (security_barrier, ...)`.
    pub reloptions: Vec<RelOption>,
    /// A materialized view's `WITH [NO] DATA` (default WITH DATA).
    pub with_data: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateIndex {
    pub name: Option<String>,
    pub table: ObjectName,
    pub columns: Vec<OrderByExpr>,
    /// `INCLUDE (...)` column names.
    pub include: Vec<String>,
    pub unique: bool,
    pub if_not_exists: bool,
    pub concurrently: bool,
    pub predicate: Option<Expr>,
    pub nulls_not_distinct: bool,
    /// `USING method` (lowercase), if given.
    pub method: Option<String>,
    /// The explicit operator class of each key (parallel to `columns`).
    pub opclasses: Vec<Option<ObjectName>>,
    /// `ON ONLY table`: a partitioned table's index without its partitions' indexes.
    pub only: bool,
    /// `WITH (fillfactor = 70, ...)`.
    pub reloptions: Vec<RelOption>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateSequence {
    pub name: ObjectName,
    pub temporary: bool,
    pub if_not_exists: bool,
    pub options: SequenceOptions,
}

/// CREATE / ALTER ROLE options; None where not given.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct RoleOptions {
    pub superuser: Option<bool>,
    pub createdb: Option<bool>,
    pub createrole: Option<bool>,
    pub inherit: Option<bool>,
    pub login: Option<bool>,
    pub replication: Option<bool>,
    pub bypassrls: Option<bool>,
    pub connlimit: Option<i32>,
    /// `PASSWORD 'x'` (Some(Some)) / `PASSWORD NULL` (Some(None)).
    pub password: Option<Option<String>>,
    pub valid_until: Option<String>,
    /// `IN ROLE a, b`: roles the new role joins.
    pub in_roles: Vec<String>,
    /// `ROLE a, b` / `USER a, b`: members of the new role.
    pub members: Vec<String>,
    pub admins: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterRoleAction {
    Options(RoleOptions),
    Rename(String),
}

/// A `SET` / `RESET` clause of ALTER ROLE / ALTER DATABASE.
#[derive(Clone, Debug, PartialEq)]
pub enum ConfigAction {
    /// `SET name {TO | =} value [, ...]`, the values as a SET statement holds them
    /// (`["default"]` for `TO DEFAULT`).
    Set { name: String, value: Vec<String> },
    /// `SET name FROM CURRENT`.
    FromCurrent(String),
    /// `RESET name` / `RESET ALL` (None).
    Reset(Option<String>),
}

/// What GRANT / REVOKE names.
#[derive(Clone, Debug, PartialEq)]
pub enum GrantTarget {
    Tables(Vec<ObjectName>),
    AllTablesInSchema(Vec<String>),
    Sequences(Vec<ObjectName>),
    AllSequencesInSchema(Vec<String>),
    Schemas(Vec<String>),
    Databases(Vec<String>),
    Functions(Vec<(ObjectName, Option<Vec<TypeName>>)>),
    AllFunctionsInSchema(Vec<String>),
    Types(Vec<ObjectName>),
    Domains(Vec<ObjectName>),
    /// `ON PARAMETER name, ...` (`pg_parameter_acl`).
    Parameters(Vec<String>),
    /// Object kinds pgmem keeps no privileges for (languages, foreign servers, ...).
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GrantStmt {
    /// Privilege keywords (lowercase); None for ALL [PRIVILEGES].
    pub privileges: Option<Vec<String>>,
    /// Column lists, one per entry of `privileges` (one for ALL [PRIVILEGES]); an empty list
    /// is a privilege on the whole object. Empty when no privilege has a column list.
    pub columns: Vec<Vec<String>>,
    pub target: GrantTarget,
    /// Role names; "public" for PUBLIC.
    pub grantees: Vec<String>,
    /// GRANT ... WITH GRANT OPTION / REVOKE GRANT OPTION FOR.
    pub grant_option: bool,
    pub revoke: bool,
    pub cascade: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnedObject {
    Schema,
    Sequence,
    View,
    MaterializedView,
    Function,
    Procedure,
    Type,
    Domain,
    Database,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineKind {
    Function,
    Procedure,
    Routine,
    Aggregate,
}

/// `[IN | OUT | INOUT | VARIADIC] [name] type [DEFAULT expr]`.
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionArg {
    pub mode: FunctionArgMode,
    pub name: Option<String>,
    pub ty: TypeName,
    pub default: Option<Expr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FunctionArgMode {
    In,
    Out,
    InOut,
    Variadic,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FunctionReturns {
    Type(TypeName),
    SetOf(TypeName),
    Table(Vec<(String, TypeName)>),
}

/// `CREATE [OR REPLACE] {FUNCTION | PROCEDURE} ...`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateFunction {
    pub name: ObjectName,
    pub or_replace: bool,
    pub procedure: bool,
    pub args: Vec<FunctionArg>,
    pub returns: Option<FunctionReturns>,
    pub language: Option<String>,
    /// The body text: `AS '...'` / `AS $$...$$`.
    pub body: Option<String>,
    /// The SQL-standard body (`RETURN expr` / `BEGIN ATOMIC ... END`).
    pub standard_body: Option<StandardBody>,
    pub volatility: Option<char>,
    pub strict: bool,
    pub security_definer: bool,
    pub leakproof: bool,
    /// `PARALLEL {UNSAFE | RESTRICTED | SAFE}` as `u` / `r` / `s`.
    pub parallel: Option<char>,
    pub cost: Option<f64>,
    pub rows: Option<f64>,
    /// `SET` / `RESET` options in the order written.
    pub config: Vec<FunctionConfig>,
}

/// The text of a SQL-standard function body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StandardBody {
    /// `RETURN expr`, as `SELECT expr`.
    Return(String),
    /// The statements between `BEGIN ATOMIC` and `END`.
    Atomic(String),
}

impl StandardBody {
    pub fn text(&self) -> &str {
        match self {
            StandardBody::Return(text) | StandardBody::Atomic(text) => text,
        }
    }
}

/// A `SET name {TO | =} value | FROM CURRENT | DEFAULT` / `RESET name | ALL` function option.
#[derive(Clone, Debug, PartialEq)]
pub enum FunctionConfig {
    /// `SET name TO v1, v2`: the values as written (strings, identifiers, numbers).
    Set(String, Vec<String>),
    /// `SET name FROM CURRENT`.
    FromCurrent(String),
    /// `SET name TO DEFAULT` / `RESET name`.
    Reset(String),
    /// `RESET ALL`.
    ResetAll,
}

/// One action of `ALTER {FUNCTION | PROCEDURE | ROUTINE} name [(types)] action ...`.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterFunctionAction {
    Volatility(char),
    Strict(bool),
    SecurityDefiner(bool),
    Leakproof(bool),
    Parallel(char),
    Cost(f64),
    Rows(f64),
    Config(FunctionConfig),
    RenameTo(String),
    SetSchema(String),
    /// `OWNER TO role` (CURRENT_USER / SESSION_USER / CURRENT_ROLE resolved when run).
    OwnerTo(String),
    /// `[NO] DEPENDS ON EXTENSION name`.
    DependsOnExtension {
        extension: String,
        remove: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerTiming {
    Before,
    After,
    InsteadOf,
}

/// `CREATE [OR REPLACE] TRIGGER name {BEFORE | AFTER | INSTEAD OF} events ON table ...`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateTrigger {
    pub name: String,
    pub or_replace: bool,
    pub timing: TriggerTiming,
    pub insert: bool,
    pub delete: bool,
    pub truncate: bool,
    /// `UPDATE [OF cols]`.
    pub update: Option<Vec<String>>,
    pub table: ObjectName,
    pub for_each_row: bool,
    /// The WHEN condition's SQL text (it reads `NEW` / `OLD`).
    pub when: Option<String>,
    pub function: ObjectName,
    pub args: Vec<String>,
    /// `CREATE CONSTRAINT TRIGGER`.
    pub constraint: bool,
    /// `FROM table` of a constraint trigger.
    pub constraint_from: Option<ObjectName>,
    /// A constraint trigger's `DEFERRABLE` (implied by `INITIALLY DEFERRED`).
    pub deferrable: bool,
    pub initially_deferred: bool,
    /// The `REFERENCING` clause's entries, in order.
    pub transitions: Vec<TriggerTransition>,
}

/// One `{OLD | NEW} {TABLE | ROW} [AS] name` entry of a trigger's `REFERENCING` clause.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerTransition {
    pub is_new: bool,
    /// False for the unsupported `ROW` form.
    pub is_table: bool,
    pub name: String,
}

/// A role a policy applies to: `PUBLIC`, `CURRENT_USER` / `CURRENT_ROLE`, `SESSION_USER` or a
/// role name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyRole {
    Public,
    CurrentUser,
    SessionUser,
    Name(String),
}

/// `CREATE POLICY name ON table [AS {PERMISSIVE | RESTRICTIVE}] [FOR command] [TO roles]
/// [USING (qual)] [WITH CHECK (check)]`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreatePolicy {
    pub name: String,
    pub table: ObjectName,
    pub permissive: bool,
    /// `pg_policy.polcmd`: `*` ALL, `r` SELECT, `a` INSERT, `w` UPDATE, `d` DELETE.
    pub command: char,
    /// Empty: `TO PUBLIC` (the default).
    pub roles: Vec<PolicyRole>,
    pub using: Option<Expr>,
    pub with_check: Option<Expr>,
}

/// `ALTER POLICY name ON table ...`: a rename, or new roles / expressions (None: unchanged).
#[derive(Clone, Debug, PartialEq)]
pub struct AlterPolicy {
    pub name: String,
    pub table: ObjectName,
    pub rename_to: Option<String>,
    pub roles: Option<Vec<PolicyRole>>,
    pub using: Option<Expr>,
    pub with_check: Option<Expr>,
}

/// One key of `CREATE STATISTICS`: a column or an expression.
#[derive(Clone, Debug, PartialEq)]
pub enum StatisticsKey {
    Column(String),
    Expr(Expr),
}

/// `CREATE STATISTICS [IF NOT EXISTS] [name] [(kinds)] ON keys FROM tables`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateStatistics {
    pub name: Option<ObjectName>,
    pub if_not_exists: bool,
    /// The statistics kinds as written (`ndistinct`, `dependencies`, `mcv`); empty = all.
    pub kinds: Vec<String>,
    pub keys: Vec<StatisticsKey>,
    /// The FROM list (Postgres accepts exactly one relation).
    pub tables: Vec<ObjectName>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterStatisticsAction {
    RenameTo(String),
    SetSchema(String),
    /// `SET STATISTICS n`.
    SetStatistics(i64),
    OwnerTo(String),
}

/// `CREATE COLLATION`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateCollation {
    pub name: ObjectName,
    pub if_not_exists: bool,
    /// The options as written, names lower-cased; `FROM existing` is the option `from`.
    pub options: Vec<(String, Option<CollationValue>)>,
}

/// The value of a `CREATE COLLATION` option.
#[derive(Clone, Debug, PartialEq)]
pub enum CollationValue {
    /// A string or number.
    Text(String),
    /// A bare or qualified name.
    Name(ObjectName),
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterCollationAction {
    RefreshVersion,
    RenameTo(String),
    SetSchema(String),
    OwnerTo(String),
}

/// `CREATE [OR REPLACE] AGGREGATE name (arguments) (options)`, or the old syntax
/// `CREATE AGGREGATE name (options)`, whose `basetype` is the argument.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateAggregate {
    pub name: ObjectName,
    pub or_replace: bool,
    /// None in the old syntax.
    pub args: Option<AggregateArgs>,
    /// In the order given, the names lowercase unless quoted.
    pub options: Vec<(String, Option<AggregateOption>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AggregateArgs {
    pub args: Vec<FunctionArg>,
    /// With `ORDER BY`: how many of `args` are before it.
    pub direct: Option<usize>,
}

/// The value of an option of `CREATE AGGREGATE`.
#[derive(Clone, Debug, PartialEq)]
pub enum AggregateOption {
    /// A string or number.
    Text(String),
    /// A bare or qualified name, of a function or an operator, or a keyword.
    Name(ObjectName),
    /// The type `stype`, `mstype` or `basetype` names.
    Type(TypeName),
}

/// The command a rule is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleEvent {
    Select,
    Update,
    Insert,
    Delete,
}

/// `CREATE [OR REPLACE] RULE name AS ON event TO table [WHERE condition] DO [ALSO | INSTEAD] ...`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateRule {
    pub name: String,
    pub or_replace: bool,
    pub event: RuleEvent,
    pub table: ObjectName,
    pub condition: Option<Expr>,
    pub instead: bool,
    /// Queries, INSERT, UPDATE, DELETE and NOTIFY; empty for `NOTHING`.
    pub actions: Vec<Statement>,
}

/// `CREATE EVENT TRIGGER`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateEventTrigger {
    pub name: String,
    pub event: String,
    /// `WHEN variable IN (values) AND ...`.
    pub filters: Vec<(String, Vec<String>)>,
    pub function: ObjectName,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterEventTriggerAction {
    /// The new `evtenabled`: `O`, `D`, `R` or `A`.
    SetEnabled(char),
    RenameTo(String),
    OwnerTo(String),
}

/// `CREATE CAST (source AS target) ...`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateCast {
    pub source: TypeName,
    pub target: TypeName,
    /// `WITH FUNCTION name(args)`; None for `WITHOUT FUNCTION` / `WITH INOUT`.
    pub function: Option<(ObjectName, Vec<TypeName>)>,
    pub inout: bool,
    /// `pg_cast.castcontext`: `e` (default), `a` (AS ASSIGNMENT) or `i` (AS IMPLICIT).
    pub context: char,
}

/// CREATE / ALTER SEQUENCE and identity column options; None where not given.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct SequenceOptions {
    pub data_type: Option<TypeName>,
    pub increment: Option<i64>,
    /// `MINVALUE n` / `NO MINVALUE` (Some(None)).
    pub min: Option<Option<i64>>,
    pub max: Option<Option<i64>>,
    pub start: Option<i64>,
    /// `RESTART [WITH n]` (ALTER only).
    pub restart: Option<Option<i64>>,
    pub cache: Option<i64>,
    pub cycle: Option<bool>,
    /// `OWNED BY table.column` / `OWNED BY NONE` (Some(None)).
    pub owned_by: Option<Option<ObjectName>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AlterTable {
    /// The kind of relation the statement names: `ALTER {TABLE | INDEX | VIEW |
    /// MATERIALIZED VIEW}` share these actions.
    pub object: ObjectType,
    pub name: ObjectName,
    pub if_exists: bool,
    /// `ALTER TABLE ONLY t`: the actions do not recurse to inheritance children.
    pub only: bool,
    pub actions: Vec<AlterTableAction>,
}

/// The column of `ALTER COLUMN ... SET STATISTICS`: only an index's may be given by number.
#[derive(Clone, Debug, PartialEq)]
pub enum StatisticsColumn {
    Name(String),
    /// 1 to 32767.
    Number(i16),
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterTableAction {
    /// `INHERIT parent`.
    Inherit(ObjectName),
    /// `NO INHERIT parent`.
    NoInherit(ObjectName),
    /// `OF composite_type`, or `NOT OF`.
    OfType(Option<TypeName>),
    /// `SET (storage_parameter, ...)` / `RESET (storage_parameter, ...)` among other actions.
    RelOptions {
        reset: bool,
        options: Vec<RelOption>,
    },
    /// `ATTACH PARTITION name FOR VALUES ... | DEFAULT`.
    AttachPartition {
        partition: ObjectName,
        bound: PartitionBoundSpec,
    },
    /// `DETACH PARTITION name [CONCURRENTLY | FINALIZE]`.
    DetachPartition {
        partition: ObjectName,
    },
    AddColumn {
        if_not_exists: bool,
        column: ColumnDef,
    },
    DropColumn {
        name: String,
        if_exists: bool,
        cascade: bool,
    },
    RenameColumn {
        old: String,
        new: String,
    },
    RenameTable {
        new: String,
    },
    RenameConstraint {
        old: String,
        new: String,
    },
    /// `ALTER COLUMN c ADD GENERATED {ALWAYS | BY DEFAULT} AS IDENTITY [(options)]`.
    AddIdentity {
        column: String,
        always: bool,
        options: SequenceOptions,
    },
    /// `ALTER COLUMN c {SET GENERATED ... | SET option | RESTART ...} ...`.
    SetIdentity {
        column: String,
        always: Option<bool>,
        options: SequenceOptions,
    },
    DropIdentity {
        column: String,
        if_exists: bool,
    },
    /// `ALTER COLUMN c SET EXPRESSION AS (expr)`.
    SetExpression {
        column: String,
        expr: Expr,
    },
    DropExpression {
        column: String,
        if_exists: bool,
    },
    /// `OWNER TO role`.
    OwnerTo(String),
    /// `{ENABLE | DISABLE} ROW LEVEL SECURITY` (`pg_class.relrowsecurity`).
    RowSecurity(bool),
    /// `[NO] FORCE ROW LEVEL SECURITY` (`pg_class.relforcerowsecurity`).
    ForceRowSecurity(bool),
    /// `{ENABLE [REPLICA | ALWAYS] | DISABLE} TRIGGER {name | ALL | USER}` (None: all);
    /// `mode` is the `pg_trigger.tgenabled` letter: 'O' origin, 'D' disabled, 'R' replica,
    /// 'A' always. `internal`: `ALL`, which includes the triggers constraints have.
    EnableTrigger {
        name: Option<String>,
        internal: bool,
        mode: char,
    },
    /// `{ENABLE [REPLICA | ALWAYS] | DISABLE} RULE name`; `mode` as in `EnableTrigger`
    /// (`pg_rewrite.ev_enabled`).
    EnableRule {
        name: String,
        mode: char,
    },
    SetNotNull {
        column: String,
    },
    DropNotNull {
        column: String,
    },
    SetDefault {
        column: String,
        expr: Expr,
    },
    DropDefault {
        column: String,
    },
    AlterType {
        column: String,
        ty: TypeName,
        /// `COLLATE name` given after the new type (None resets to the type's default).
        collation: Option<ObjectName>,
        using: Option<Expr>,
    },
    AddConstraint(TableConstraint),
    DropConstraint {
        name: String,
        if_exists: bool,
        cascade: bool,
    },
    /// `VALIDATE CONSTRAINT name`.
    ValidateConstraint {
        name: String,
    },
    /// `ALTER CONSTRAINT name [NOT] DEFERRABLE [INITIALLY ...]`.
    AlterConstraint {
        name: String,
        timing: ConstraintTiming,
    },
    /// `ALTER COLUMN {c | number} SET STATISTICS {n | DEFAULT}` (-1 is the default).
    SetStatistics {
        column: StatisticsColumn,
        target: i64,
    },
    /// `ALTER COLUMN c SET STORAGE {PLAIN | EXTERNAL | EXTENDED | MAIN | DEFAULT}` (the name
    /// as written, lower case).
    SetStorage {
        column: String,
        storage: String,
    },
    /// `ALTER COLUMN c SET COMPRESSION {method | DEFAULT}`.
    SetCompression {
        column: String,
        method: String,
    },
    /// `REPLICA IDENTITY {DEFAULT | FULL | NOTHING | USING INDEX i}`: `kind` is the
    /// `relreplident` letter (`i` with `index`).
    ReplicaIdentity {
        kind: char,
        index: Option<String>,
    },
    /// `CLUSTER ON index` / `SET WITHOUT CLUSTER` (None).
    ClusterOn(Option<String>),
    /// `SET LOGGED` (false) / `SET UNLOGGED` (true).
    SetUnlogged(bool),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateType {
    pub name: ObjectName,
    pub kind: CreateTypeKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CreateTypeKind {
    /// `AS ENUM ('a', 'b')`.
    Enum(Vec<String>),
    /// `AS (field type [COLLATE collation], ...)`.
    Composite(Vec<(String, TypeName, Option<ObjectName>)>),
    /// `AS RANGE (name = value, ...)`: the attributes as written, in order.
    Range(Vec<(String, RangeAttribute)>),
}

/// The value of an attribute of `CREATE TYPE ... AS RANGE`.
#[derive(Clone, Debug, PartialEq)]
pub enum RangeAttribute {
    /// `subtype = type`.
    Type(TypeName),
    /// An operator class, collation, function or type name.
    Name(ObjectName),
    /// A number, which names nothing.
    Number,
    /// The attribute has no value.
    Missing,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateDomain {
    pub name: ObjectName,
    pub ty: TypeName,
    pub default: Option<Expr>,
    /// `COLLATE name`.
    pub collation: Option<ObjectName>,
    pub not_null: Option<DomainNotNull>,
    /// CHECK constraints (optional name, expression over `VALUE`), in declaration order.
    pub checks: Vec<(Option<String>, Expr)>,
}

/// The NOT NULL constraint of a `CREATE DOMAIN`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomainNotNull {
    pub name: Option<String>,
    /// How many of the CHECK constraints are written before it.
    pub after_checks: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AlterType {
    pub name: ObjectName,
    pub action: AlterTypeAction,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterTypeAction {
    /// `ADD VALUE [IF NOT EXISTS] 'v' [BEFORE | AFTER 'x']` (`before` is true for BEFORE).
    AddValue {
        value: String,
        if_not_exists: bool,
        neighbor: Option<(bool, String)>,
    },
    RenameValue {
        from: String,
        to: String,
    },
    Rename(String),
    /// The comma-separated `ADD | DROP | ALTER ATTRIBUTE` actions of one statement.
    Attributes(Vec<TypeAttributeAction>),
    RenameAttribute {
        from: String,
        to: String,
        cascade: bool,
    },
    /// `OWNER TO`, `SET SCHEMA public`: accepted without effect.
    NoOp,
}

/// One `ALTER TYPE ... {ADD | DROP | ALTER} ATTRIBUTE` action of a composite type. A trailing
/// `CASCADE` changes the typed tables of the type too, and lets `DROP` take the objects using the
/// attribute along.
#[derive(Clone, Debug, PartialEq)]
pub enum TypeAttributeAction {
    /// `ADD ATTRIBUTE name type [COLLATE collation]`.
    Add { name: String, ty: TypeName, collation: Option<ObjectName>, cascade: bool },
    /// `DROP ATTRIBUTE [IF EXISTS] name [CASCADE]`.
    Drop { name: String, if_exists: bool, cascade: bool },
    /// `ALTER ATTRIBUTE name [SET DATA] TYPE type [COLLATE collation]`.
    AlterType { name: String, ty: TypeName, collation: Option<ObjectName>, cascade: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub struct AlterDomain {
    pub name: ObjectName,
    pub action: AlterDomainAction,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterDomainAction {
    SetDefault(Expr),
    DropDefault,
    /// `SET NOT NULL` or `ADD [CONSTRAINT name] NOT NULL`.
    SetNotNull {
        name: Option<String>,
    },
    DropNotNull,
    AddCheck {
        name: Option<String>,
        expr: Expr,
        not_valid: bool,
    },
    DropConstraint {
        name: String,
        if_exists: bool,
    },
    RenameConstraint {
        from: String,
        to: String,
    },
    ValidateConstraint(String),
    Rename(String),
    NoOp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectType {
    Table,
    View,
    MaterializedView,
    Index,
    Sequence,
    Schema,
    Extension,
    Type,
    Domain,
    Function,
}

/// What `ALTER EXTENSION` does.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterExtensionAction {
    Update {
        version: Option<String>,
    },
    SetSchema(String),
    /// `ADD member` (`add`) or `DROP member`.
    Member {
        add: bool,
        member: ExtensionMember,
    },
}

/// An object `ALTER EXTENSION ADD / DROP` names.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtensionMember {
    Table(ObjectName),
    View(ObjectName),
    MaterializedView(ObjectName),
    Sequence(ObjectName),
    Function { name: ObjectName, args: Option<Vec<TypeName>>, kind: RoutineKind },
    Type(ObjectName),
    Domain(ObjectName),
    Schema(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Drop {
    pub object_type: ObjectType,
    pub names: Vec<ObjectName>,
    pub if_exists: bool,
    pub cascade: bool,
    /// `DROP INDEX CONCURRENTLY`.
    pub concurrently: bool,
    /// `DROP TYPE name[]`: which of `names` are written as array types; empty when none is.
    pub arrays: Vec<bool>,
}

/// What a `REINDEX` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReindexKind {
    Index,
    Table,
    Schema,
    Database,
    System,
}

/// `REINDEX [(options)] {INDEX | TABLE | SCHEMA | DATABASE | SYSTEM} [CONCURRENTLY] [name]`.
#[derive(Clone, Debug, PartialEq)]
pub struct Reindex {
    pub kind: ReindexKind,
    /// `CONCURRENTLY`, or the `(CONCURRENTLY)` option.
    pub concurrently: bool,
    pub name: Option<ObjectName>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Truncate {
    pub tables: Vec<ObjectName>,
    /// Tables named with `ONLY` (their inheritance children are not truncated).
    pub only: Vec<bool>,
    pub restart_identity: bool,
    pub cascade: bool,
}

impl Expr {
    /// Whether this node itself holds a subquery, in any of the forms an expression can have.
    pub fn is_sublink(&self) -> bool {
        matches!(
            self,
            Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::InSubquery { .. }
                | Expr::ArraySubquery(_)
                | Expr::AnyAll { right: AnyAllRight::Subquery(_), .. }
        )
    }

    /// Pre-order traversal of this expression and its sub-expressions (not into subqueries).
    pub fn walk(&self, f: &mut dyn FnMut(&Expr)) {
        f(self);
        let each = |items: &[Expr], f: &mut dyn FnMut(&Expr)| items.iter().for_each(|e| e.walk(f));
        match self {
            Expr::Literal(_) | Expr::Column(_) | Expr::Param(_) | Expr::TypedString { .. } | Expr::Default => {}
            Expr::Exists { .. } | Expr::Subquery(_) | Expr::ArraySubquery(_) => {}
            Expr::Unary { expr, .. }
            | Expr::Not(expr)
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::InSubquery { expr, .. } => expr.walk(f),
            Expr::Binary { left, right, .. }
            | Expr::And(left, right)
            | Expr::Or(left, right)
            | Expr::IsDistinctFrom { left, right, .. } => {
                left.walk(f);
                right.walk(f);
            }
            Expr::AtTimeZone { expr, zone } => {
                expr.walk(f);
                zone.walk(f);
            }
            Expr::FieldAccess { expr, .. } => expr.walk(f),
            Expr::Between { expr, low, high, .. } => {
                expr.walk(f);
                low.walk(f);
                high.walk(f);
            }
            Expr::InList { expr, list, .. } => {
                expr.walk(f);
                each(list, f);
            }
            Expr::AnyAll { left, right, .. } => {
                left.walk(f);
                if let AnyAllRight::Array(a) = right {
                    a.walk(f);
                }
            }
            Expr::Like { expr, pattern, escape, .. } | Expr::SimilarTo { expr, pattern, escape, .. } => {
                expr.walk(f);
                pattern.walk(f);
                if let Some(e) = escape {
                    e.walk(f);
                }
            }
            Expr::Case { operand, whens, else_result } => {
                if let Some(o) = operand {
                    o.walk(f);
                }
                for (w, t) in whens {
                    w.walk(f);
                    t.walk(f);
                }
                if let Some(e) = else_result {
                    e.walk(f);
                }
            }
            Expr::Function(call) => {
                each(&call.args, f);
                if let Some(fl) = &call.filter {
                    fl.walk(f);
                }
            }
            Expr::Array(items) | Expr::Row(items) => each(items, f),
            Expr::Subscript { expr, index, .. } => {
                expr.walk(f);
                match index {
                    Subscript::Index(i) => i.walk(f),
                    Subscript::Slice { lower, upper } => {
                        if let Some(l) = lower {
                            l.walk(f);
                        }
                        if let Some(u) = upper {
                            u.walk(f);
                        }
                    }
                }
            }
        }
    }

    /// [`Expr::walk`] with mutable access (pre-order: `f` may replace a node before its
    /// children are visited).
    pub fn walk_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        f(self);
        let each = |items: &mut [Expr], f: &mut dyn FnMut(&mut Expr)| items.iter_mut().for_each(|e| e.walk_mut(f));
        match self {
            Expr::Literal(_) | Expr::Column(_) | Expr::Param(_) | Expr::TypedString { .. } | Expr::Default => {}
            Expr::Exists { .. } | Expr::Subquery(_) | Expr::ArraySubquery(_) => {}
            Expr::Unary { expr, .. }
            | Expr::Not(expr)
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::InSubquery { expr, .. } => expr.walk_mut(f),
            Expr::Binary { left, right, .. }
            | Expr::And(left, right)
            | Expr::Or(left, right)
            | Expr::IsDistinctFrom { left, right, .. } => {
                left.walk_mut(f);
                right.walk_mut(f);
            }
            Expr::AtTimeZone { expr, zone } => {
                expr.walk_mut(f);
                zone.walk_mut(f);
            }
            Expr::FieldAccess { expr, .. } => expr.walk_mut(f),
            Expr::Between { expr, low, high, .. } => {
                expr.walk_mut(f);
                low.walk_mut(f);
                high.walk_mut(f);
            }
            Expr::InList { expr, list, .. } => {
                expr.walk_mut(f);
                each(list, f);
            }
            Expr::AnyAll { left, right, .. } => {
                left.walk_mut(f);
                if let AnyAllRight::Array(a) = right {
                    a.walk_mut(f);
                }
            }
            Expr::Like { expr, pattern, escape, .. } | Expr::SimilarTo { expr, pattern, escape, .. } => {
                expr.walk_mut(f);
                pattern.walk_mut(f);
                if let Some(e) = escape {
                    e.walk_mut(f);
                }
            }
            Expr::Case { operand, whens, else_result } => {
                if let Some(o) = operand {
                    o.walk_mut(f);
                }
                for (w, t) in whens {
                    w.walk_mut(f);
                    t.walk_mut(f);
                }
                if let Some(e) = else_result {
                    e.walk_mut(f);
                }
            }
            Expr::Function(call) => {
                each(&mut call.args, f);
                if let Some(fl) = &mut call.filter {
                    fl.walk_mut(f);
                }
            }
            Expr::Array(items) | Expr::Row(items) => each(items, f),
            Expr::Subscript { expr, index, .. } => {
                expr.walk_mut(f);
                match index {
                    Subscript::Index(i) => i.walk_mut(f),
                    Subscript::Slice { lower, upper } => {
                        if let Some(l) = lower {
                            l.walk_mut(f);
                        }
                        if let Some(u) = upper {
                            u.walk_mut(f);
                        }
                    }
                }
            }
        }
    }

    /// Distinct column names referenced (last name part), in order of first appearance.
    pub fn referenced_columns(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        self.walk(&mut |e| {
            if let Expr::Column(parts) = e
                && let Some(last) = parts.last()
                && !out.contains(last)
            {
                out.push(last.clone());
            }
        });
        out
    }

    /// Visits every type name in this expression, including nested subqueries.
    pub fn walk_types_mut(&mut self, f: &mut dyn FnMut(&mut TypeName)) {
        self.walk_leaves_mut(&mut |leaf| {
            if let Leaf::Type(ty) = leaf {
                f(ty);
            }
        });
    }

    /// Visits every type name and string constant in this expression, including nested
    /// subqueries.
    pub fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        match self {
            Expr::Literal(Literal::String(s)) => f(Leaf::String(s)),
            Expr::Column(parts) => {
                if let [table @ .., name] = parts.as_mut_slice()
                    && !table.is_empty()
                {
                    if table.len() == 2 {
                        f(Leaf::ColumnTable(table));
                    }
                    f(Leaf::ColumnName(name));
                }
            }
            Expr::Literal(_) | Expr::Param(_) | Expr::Default => {}
            Expr::TypedString { ty, value } => {
                f(Leaf::Type(ty));
                f(Leaf::String(value));
            }
            Expr::Cast { expr, ty } => {
                f(Leaf::Type(ty));
                if let Expr::Row(items) = &mut **expr {
                    f(Leaf::Row(ty, items));
                }
                expr.walk_leaves_mut(f);
            }
            Expr::Collate { expr, collation } => {
                f(Leaf::Collation(&mut collation.name, &mut collation.schema_added));
                expr.walk_leaves_mut(f);
            }
            Expr::Unary { op, expr } => {
                if let UnaryOp::Named(op) = op {
                    f(Leaf::Operator(op));
                }
                expr.walk_leaves_mut(f);
            }
            Expr::Not(expr) | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => expr.walk_leaves_mut(f),
            Expr::FieldAccess { expr, field } => {
                f(Leaf::Field(field));
                expr.walk_leaves_mut(f);
            }
            Expr::Binary { op, left, right } => {
                f(Leaf::Operator(op));
                left.walk_leaves_mut(f);
                right.walk_leaves_mut(f);
            }
            Expr::And(left, right) | Expr::Or(left, right) | Expr::IsDistinctFrom { left, right, .. } => {
                left.walk_leaves_mut(f);
                right.walk_leaves_mut(f);
            }
            Expr::AtTimeZone { expr, zone } => {
                expr.walk_leaves_mut(f);
                zone.walk_leaves_mut(f);
            }
            Expr::Between { expr, low, high, .. } => {
                expr.walk_leaves_mut(f);
                low.walk_leaves_mut(f);
                high.walk_leaves_mut(f);
            }
            Expr::InList { expr, list, .. } => {
                expr.walk_leaves_mut(f);
                list.iter_mut().for_each(|e| e.walk_leaves_mut(f));
            }
            Expr::InSubquery { expr, query, .. } => {
                f(Leaf::Compared(expr));
                expr.walk_leaves_mut(f);
                query.walk_leaves_mut(f);
            }
            Expr::Exists { query, .. } | Expr::Subquery(query) | Expr::ArraySubquery(query) => query.walk_leaves_mut(f),
            Expr::AnyAll { left, op, right, .. } => {
                f(Leaf::Operator(op));
                if let AnyAllRight::Subquery(_) = right {
                    f(Leaf::Compared(left));
                }
                left.walk_leaves_mut(f);
                match right {
                    AnyAllRight::Array(a) => a.walk_leaves_mut(f),
                    AnyAllRight::Subquery(q) => q.walk_leaves_mut(f),
                }
            }
            Expr::Like { expr, pattern, escape, .. } | Expr::SimilarTo { expr, pattern, escape, .. } => {
                expr.walk_leaves_mut(f);
                pattern.walk_leaves_mut(f);
                if let Some(e) = escape {
                    e.walk_leaves_mut(f);
                }
            }
            Expr::Case { operand, whens, else_result } => {
                if let Some(o) = operand {
                    o.walk_leaves_mut(f);
                }
                for (w, t) in whens {
                    w.walk_leaves_mut(f);
                    t.walk_leaves_mut(f);
                }
                if let Some(e) = else_result {
                    e.walk_leaves_mut(f);
                }
            }
            Expr::Function(call) => call.walk_leaves_mut(f),
            Expr::Array(items) | Expr::Row(items) => items.iter_mut().for_each(|e| e.walk_leaves_mut(f)),
            Expr::Subscript { expr, index, .. } => {
                expr.walk_leaves_mut(f);
                match index {
                    Subscript::Index(i) => i.walk_leaves_mut(f),
                    Subscript::Slice { lower, upper } => {
                        if let Some(l) = lower {
                            l.walk_leaves_mut(f);
                        }
                        if let Some(u) = upper {
                            u.walk_leaves_mut(f);
                        }
                    }
                }
            }
        }
    }
}

impl FunctionCall {
    fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        f(Leaf::Function(&mut self.name, &mut self.schema_added, &mut self.pin));
        self.args.iter_mut().for_each(|e| e.walk_leaves_mut(f));
        self.order_by.iter_mut().for_each(|o| o.expr.walk_leaves_mut(f));
        if let Some(filter) = &mut self.filter {
            filter.walk_leaves_mut(f);
        }
        if let Some(over) = &mut self.over {
            over.walk_leaves_mut(f);
        }
        self.within_group.iter_mut().for_each(|o| o.expr.walk_leaves_mut(f));
    }
}

impl WindowSpec {
    fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        self.partition_by.iter_mut().for_each(|e| e.walk_leaves_mut(f));
        self.order_by.iter_mut().for_each(|o| o.expr.walk_leaves_mut(f));
        if let Some(frame) = &mut self.frame {
            frame.start.walk_leaves_mut(f);
            frame.end.walk_leaves_mut(f);
        }
    }
}

impl FrameBound {
    fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        match self {
            FrameBound::Preceding(e) | FrameBound::Following(e) => e.walk_leaves_mut(f),
            FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => {}
        }
    }
}

impl TableAlias {
    fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        self.column_types.iter_mut().for_each(|ty| f(Leaf::Type(ty)));
    }
}

impl TableRef {
    fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        match self {
            TableRef::Table { name, alias, sample, .. } => {
                f(Leaf::Relation(name));
                if let Some(a) = alias {
                    a.walk_leaves_mut(f);
                }
                if let Some(s) = sample {
                    s.percent.walk_leaves_mut(f);
                    s.repeatable.iter_mut().for_each(|e| e.walk_leaves_mut(f));
                }
            }
            TableRef::Subquery { query, alias, .. } => {
                query.walk_leaves_mut(f);
                if let Some(a) = alias {
                    a.walk_leaves_mut(f);
                }
            }
            TableRef::Function { call, alias, columns, .. } => {
                f(Leaf::FromFunction(call, alias, columns));
                call.walk_leaves_mut(f);
                if let Some(a) = alias {
                    a.walk_leaves_mut(f);
                }
            }
            TableRef::Join { left, right, constraint, alias, .. } => {
                left.walk_leaves_mut(f);
                right.walk_leaves_mut(f);
                if let JoinConstraint::On(e) = constraint {
                    e.walk_leaves_mut(f);
                }
                if let Some(a) = alias {
                    a.walk_leaves_mut(f);
                }
            }
        }
    }
}

impl SelectItem {
    fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        match self {
            SelectItem::Expr { expr, .. } | SelectItem::FieldStar(expr) => expr.walk_leaves_mut(f),
            SelectItem::QualifiedWildcard(table) if table.0.len() == 2 => f(Leaf::ColumnTable(&mut table.0)),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {}
        }
    }
}

impl With {
    fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        // Under RECURSIVE every one of the queries sees all of them.
        if self.recursive {
            self.ctes.iter().for_each(|cte| f(Leaf::Cte(&cte.name)));
        }
        for cte in &mut self.ctes {
            cte.query.walk_leaves_mut(f);
            if !self.recursive {
                f(Leaf::Cte(&cte.name));
            }
        }
    }
}

impl Select {
    /// Whether there is a GROUP BY clause. `GROUP BY ()` has no keys, only a set.
    pub fn has_group_by(&self) -> bool {
        !self.group_by.is_empty() || self.grouping_sets.is_some()
    }

    fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        if let Distinct::On(exprs) = &mut self.distinct {
            exprs.iter_mut().for_each(|e| e.walk_leaves_mut(f));
        }
        f(Leaf::Projection(&mut self.projection));
        self.projection.iter_mut().for_each(|item| item.walk_leaves_mut(f));
        self.from.iter_mut().for_each(|r| r.walk_leaves_mut(f));
        if let Some(e) = &mut self.selection {
            e.walk_leaves_mut(f);
        }
        self.group_by.iter_mut().for_each(|e| e.walk_leaves_mut(f));
        if let Some(e) = &mut self.having {
            e.walk_leaves_mut(f);
        }
        self.windows.iter_mut().for_each(|w| w.spec.walk_leaves_mut(f));
    }
}

impl Query {
    /// Visits every type name in this query, including nested subqueries.
    pub fn walk_types_mut(&mut self, f: &mut dyn FnMut(&mut TypeName)) {
        self.walk_leaves_mut(&mut |leaf| {
            if let Leaf::Type(ty) = leaf {
                f(ty);
            }
        });
    }

    /// Visits every type name and string constant in this query and any nested queries.
    pub fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        if let Some(with) = &mut self.with {
            with.walk_leaves_mut(f);
        }
        self.body.walk_leaves_mut(f);
        self.order_by.iter_mut().for_each(|o| o.expr.walk_leaves_mut(f));
        if let Some(e) = &mut self.limit {
            e.walk_leaves_mut(f);
        }
        if let Some(e) = &mut self.offset {
            e.walk_leaves_mut(f);
        }
        end_with(self.with.as_ref(), f);
    }
}

fn end_with(with: Option<&With>, f: &mut dyn FnMut(Leaf)) {
    if let Some(with) = with {
        f(Leaf::EndCtes(with.ctes.len()));
    }
}

impl SetExpr {
    fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        match self {
            SetExpr::Select(s) => s.walk_leaves_mut(f),
            SetExpr::Values(rows) => rows.iter_mut().for_each(|r| r.iter_mut().for_each(|e| e.walk_leaves_mut(f))),
            SetExpr::Dml(stmt) => stmt.walk_leaves_mut(f),
            SetExpr::SetOp { left, right, .. } => {
                left.walk_leaves_mut(f);
                right.walk_leaves_mut(f);
            }
            SetExpr::Query(q) => q.walk_leaves_mut(f),
        }
    }
}

fn assignments_walk_leaves_mut(sets: &mut [Assignment], f: &mut dyn FnMut(Leaf)) {
    for a in sets {
        a.columns.iter_mut().filter(|path| path.len() > 1).for_each(|path| f(Leaf::SetTarget(path)));
        a.value.walk_leaves_mut(f);
    }
}

fn returning_walk_leaves_mut(items: &mut Vec<SelectItem>, f: &mut dyn FnMut(Leaf)) {
    f(Leaf::Projection(items));
    items.iter_mut().for_each(|i| i.walk_leaves_mut(f));
}

fn sequence_options_walk_leaves_mut(options: &mut SequenceOptions, f: &mut dyn FnMut(Leaf)) {
    if let Some(ty) = &mut options.data_type {
        f(Leaf::Type(ty));
    }
}

fn column_def_walk_leaves_mut(col: &mut ColumnDef, f: &mut dyn FnMut(Leaf)) {
    f(Leaf::Type(&mut col.ty));
    for con in &mut col.constraints {
        match &mut con.kind {
            ColumnConstraintKind::Check(expr) | ColumnConstraintKind::Default(expr) | ColumnConstraintKind::Generated { expr, .. } => {
                expr.walk_leaves_mut(f);
            }
            ColumnConstraintKind::Identity { options, .. } => sequence_options_walk_leaves_mut(options, f),
            _ => {}
        }
    }
}

fn table_constraint_walk_leaves_mut(con: &mut TableConstraint, f: &mut dyn FnMut(Leaf)) {
    match &mut con.kind {
        TableConstraintKind::Check(expr) => expr.walk_leaves_mut(f),
        TableConstraintKind::Exclude { elements, predicate, .. } => {
            for (expr, _) in elements {
                expr.walk_leaves_mut(f);
            }
            if let Some(pred) = predicate {
                pred.walk_leaves_mut(f);
            }
        }
        _ => {}
    }
}

fn partition_bound_walk_leaves_mut(bound: &mut PartitionBoundSpec, f: &mut dyn FnMut(Leaf)) {
    match bound {
        PartitionBoundSpec::Default | PartitionBoundSpec::Hash { .. } => {}
        PartitionBoundSpec::In(exprs) => exprs.iter_mut().for_each(|e| e.walk_leaves_mut(f)),
        PartitionBoundSpec::Range { from, to } => {
            for bound in from.iter_mut().chain(to.iter_mut()) {
                if let RangeBoundSpec::Expr(expr) = bound {
                    expr.walk_leaves_mut(f);
                }
            }
        }
    }
}

fn insert_walk_leaves_mut(ins: &mut Insert, f: &mut dyn FnMut(Leaf)) {
    if let Some(with) = &mut ins.with {
        with.walk_leaves_mut(f);
    }
    f(Leaf::Target(&mut ins.table));
    match &mut ins.source {
        InsertSource::Values(rows) => rows.iter_mut().for_each(|r| r.iter_mut().for_each(|e| e.walk_leaves_mut(f))),
        InsertSource::Query(q) => q.walk_leaves_mut(f),
        InsertSource::DefaultValues => {}
    }
    if let Some(oc) = &mut ins.on_conflict {
        on_conflict_walk_leaves_mut(oc, f);
    }
    returning_walk_leaves_mut(&mut ins.returning, f);
    end_with(ins.with.as_ref(), f);
}

fn on_conflict_walk_leaves_mut(oc: &mut OnConflict, f: &mut dyn FnMut(Leaf)) {
    if let ConflictTarget::Columns { exprs, selection, .. } = &mut oc.target {
        exprs.iter_mut().for_each(|e| e.walk_leaves_mut(f));
        if let Some(e) = selection {
            e.walk_leaves_mut(f);
        }
    }
    if let ConflictAction::Update { assignments, selection } = &mut oc.action {
        assignments_walk_leaves_mut(assignments, f);
        if let Some(e) = selection {
            e.walk_leaves_mut(f);
        }
    }
}

fn update_walk_leaves_mut(upd: &mut Update, f: &mut dyn FnMut(Leaf)) {
    if let Some(with) = &mut upd.with {
        with.walk_leaves_mut(f);
    }
    f(Leaf::Target(&mut upd.table));
    assignments_walk_leaves_mut(&mut upd.assignments, f);
    upd.from.iter_mut().for_each(|r| r.walk_leaves_mut(f));
    if let Some(e) = &mut upd.selection {
        e.walk_leaves_mut(f);
    }
    returning_walk_leaves_mut(&mut upd.returning, f);
    end_with(upd.with.as_ref(), f);
}

fn delete_walk_leaves_mut(del: &mut Delete, f: &mut dyn FnMut(Leaf)) {
    if let Some(with) = &mut del.with {
        with.walk_leaves_mut(f);
    }
    f(Leaf::Target(&mut del.table));
    del.using.iter_mut().for_each(|r| r.walk_leaves_mut(f));
    if let Some(e) = &mut del.selection {
        e.walk_leaves_mut(f);
    }
    returning_walk_leaves_mut(&mut del.returning, f);
    end_with(del.with.as_ref(), f);
}

fn merge_walk_leaves_mut(m: &mut Merge, f: &mut dyn FnMut(Leaf)) {
    if let Some(with) = &mut m.with {
        with.walk_leaves_mut(f);
    }
    f(Leaf::Target(&mut m.table));
    m.source.walk_leaves_mut(f);
    m.on.walk_leaves_mut(f);
    for when in &mut m.clauses {
        if let Some(e) = &mut when.condition {
            e.walk_leaves_mut(f);
        }
        match &mut when.action {
            MergeAction::Update(sets) => assignments_walk_leaves_mut(sets, f),
            MergeAction::Insert { values: Some(vals), .. } => vals.iter_mut().for_each(|e| e.walk_leaves_mut(f)),
            MergeAction::Insert { values: None, .. } | MergeAction::Delete | MergeAction::DoNothing => {}
        }
    }
    returning_walk_leaves_mut(&mut m.returning, f);
    end_with(m.with.as_ref(), f);
}

fn create_table_walk_leaves_mut(ct: &mut CreateTable, f: &mut dyn FnMut(Leaf)) {
    ct.columns.iter_mut().for_each(|c| column_def_walk_leaves_mut(c, f));
    ct.constraints.iter_mut().for_each(|c| table_constraint_walk_leaves_mut(c, f));
    if let Some(q) = &mut ct.as_query {
        q.walk_leaves_mut(f);
    }
    if let Some(part) = &mut ct.options.partition_by {
        part.keys.iter_mut().for_each(|e| e.walk_leaves_mut(f));
    }
    if let Some(ty) = &mut ct.options.of_type {
        f(Leaf::Type(ty));
    }
    if let Some((_, bound)) = &mut ct.options.partition_of {
        partition_bound_walk_leaves_mut(bound, f);
    }
}

fn create_index_walk_leaves_mut(ci: &mut CreateIndex, f: &mut dyn FnMut(Leaf)) {
    ci.columns.iter_mut().for_each(|c| c.expr.walk_leaves_mut(f));
    if let Some(pred) = &mut ci.predicate {
        pred.walk_leaves_mut(f);
    }
}

fn alter_table_walk_leaves_mut(at: &mut AlterTable, f: &mut dyn FnMut(Leaf)) {
    for action in &mut at.actions {
        match action {
            AlterTableAction::AttachPartition { bound, .. } => partition_bound_walk_leaves_mut(bound, f),
            AlterTableAction::AddColumn { column, .. } => column_def_walk_leaves_mut(column, f),
            AlterTableAction::AddIdentity { options, .. } | AlterTableAction::SetIdentity { options, .. } => {
                sequence_options_walk_leaves_mut(options, f)
            }
            AlterTableAction::SetExpression { expr, .. } | AlterTableAction::SetDefault { expr, .. } => expr.walk_leaves_mut(f),
            AlterTableAction::AlterType { ty, using, .. } => {
                f(Leaf::Type(ty));
                if let Some(expr) = using {
                    expr.walk_leaves_mut(f);
                }
            }
            AlterTableAction::AddConstraint(con) => table_constraint_walk_leaves_mut(con, f),
            _ => {}
        }
    }
}

fn create_type_walk_leaves_mut(ct: &mut CreateType, f: &mut dyn FnMut(Leaf)) {
    if let CreateTypeKind::Composite(fields) = &mut ct.kind {
        for (_, ty, _) in fields {
            f(Leaf::Type(ty));
        }
    }
    if let CreateTypeKind::Range(attributes) = &mut ct.kind {
        for (_, a) in attributes {
            if let RangeAttribute::Type(ty) = a {
                f(Leaf::Type(ty));
            }
        }
    }
}

fn create_domain_walk_leaves_mut(cd: &mut CreateDomain, f: &mut dyn FnMut(Leaf)) {
    f(Leaf::Type(&mut cd.ty));
    if let Some(default) = &mut cd.default {
        default.walk_leaves_mut(f);
    }
    for (_, expr) in &mut cd.checks {
        expr.walk_leaves_mut(f);
    }
}

fn alter_type_walk_leaves_mut(at: &mut AlterType, f: &mut dyn FnMut(Leaf)) {
    if let AlterTypeAction::Attributes(actions) = &mut at.action {
        for action in actions {
            match action {
                TypeAttributeAction::Add { ty, .. } | TypeAttributeAction::AlterType { ty, .. } => f(Leaf::Type(ty)),
                TypeAttributeAction::Drop { .. } => {}
            }
        }
    }
}

fn alter_domain_walk_leaves_mut(ad: &mut AlterDomain, f: &mut dyn FnMut(Leaf)) {
    match &mut ad.action {
        AlterDomainAction::SetDefault(expr) | AlterDomainAction::AddCheck { expr, .. } => expr.walk_leaves_mut(f),
        _ => {}
    }
}

fn create_function_walk_leaves_mut(cf: &mut CreateFunction, f: &mut dyn FnMut(Leaf)) {
    for arg in &mut cf.args {
        f(Leaf::Type(&mut arg.ty));
        if let Some(default) = &mut arg.default {
            default.walk_leaves_mut(f);
        }
    }
    if let Some(ret) = &mut cf.returns {
        match ret {
            FunctionReturns::Type(ty) | FunctionReturns::SetOf(ty) => f(Leaf::Type(ty)),
            FunctionReturns::Table(cols) => cols.iter_mut().for_each(|(_, ty)| f(Leaf::Type(ty))),
        }
    }
}

fn policy_exprs_walk_leaves_mut(using: &mut Option<Expr>, with_check: &mut Option<Expr>, f: &mut dyn FnMut(Leaf)) {
    if let Some(expr) = using {
        expr.walk_leaves_mut(f);
    }
    if let Some(expr) = with_check {
        expr.walk_leaves_mut(f);
    }
}

fn create_statistics_walk_leaves_mut(cs: &mut CreateStatistics, f: &mut dyn FnMut(Leaf)) {
    for key in &mut cs.keys {
        if let StatisticsKey::Expr(expr) = key {
            expr.walk_leaves_mut(f);
        }
    }
}

fn create_cast_walk_leaves_mut(cc: &mut CreateCast, f: &mut dyn FnMut(Leaf)) {
    f(Leaf::Type(&mut cc.source));
    f(Leaf::Type(&mut cc.target));
    if let Some((_, args)) = &mut cc.function {
        for ty in args {
            f(Leaf::Type(ty));
        }
    }
}

fn prepare_walk_leaves_mut(p: &mut Prepare, f: &mut dyn FnMut(Leaf)) {
    for ty in &mut p.param_types {
        f(Leaf::Type(ty));
    }
    p.statement.walk_leaves_mut(f);
}

impl Statement {
    /// Visits every type name in this statement and its nested queries/statements.
    pub fn walk_leaves_mut(&mut self, f: &mut dyn FnMut(Leaf)) {
        match self {
            Statement::Query(q) => q.walk_leaves_mut(f),
            Statement::Insert(ins) => insert_walk_leaves_mut(ins, f),
            Statement::Update(upd) => update_walk_leaves_mut(upd, f),
            Statement::Delete(del) => delete_walk_leaves_mut(del, f),
            Statement::Merge(m) => merge_walk_leaves_mut(m, f),
            Statement::CreateTable(ct) => create_table_walk_leaves_mut(ct, f),
            Statement::CreateView(cv) => cv.query.walk_leaves_mut(f),
            Statement::CreateIndex(ci) => create_index_walk_leaves_mut(ci, f),
            Statement::CreateSequence(cs) => sequence_options_walk_leaves_mut(&mut cs.options, f),
            Statement::AlterTable(at) => alter_table_walk_leaves_mut(at, f),
            Statement::CreateType(ct) => create_type_walk_leaves_mut(ct, f),
            Statement::CreateDomain(cd) => create_domain_walk_leaves_mut(cd, f),
            Statement::AlterType(at) => alter_type_walk_leaves_mut(at, f),
            Statement::AlterDomain(ad) => alter_domain_walk_leaves_mut(ad, f),
            Statement::CreateFunction(cf) => create_function_walk_leaves_mut(cf, f),
            Statement::CreateRule(cr) => {
                cr.condition.iter_mut().for_each(|e| e.walk_leaves_mut(f));
                cr.actions.iter_mut().for_each(|a| a.walk_leaves_mut(f));
            }
            Statement::CreatePolicy(cp) => policy_exprs_walk_leaves_mut(&mut cp.using, &mut cp.with_check, f),
            Statement::AlterPolicy(ap) => policy_exprs_walk_leaves_mut(&mut ap.using, &mut ap.with_check, f),
            Statement::CreateStatistics(cs) => create_statistics_walk_leaves_mut(cs, f),
            Statement::CreateCast(cc) => create_cast_walk_leaves_mut(cc, f),
            Statement::DropCast { source, target, .. } => {
                f(Leaf::Type(source));
                f(Leaf::Type(target));
            }
            Statement::CreateSchema(cs) => cs.elements.iter_mut().for_each(|s| s.walk_leaves_mut(f)),
            Statement::Prepare(p) => prepare_walk_leaves_mut(p, f),
            Statement::Explain(e) => e.statement.walk_leaves_mut(f),
            Statement::DeclareCursor(d) => d.query.walk_leaves_mut(f),
            _ => {}
        }
    }
}
