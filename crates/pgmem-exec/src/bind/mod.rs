//! The binder: resolves names against the catalog and scopes, infers parameter and literal
//! types, resolves operators and functions, and produces executable plans. It follows the
//! structure of Postgres' parse analysis (`parser/analyze.c`, `parse_expr.c`, `parse_agg.c`).

pub(crate) mod collate;
pub mod ddl;
pub mod dml;
pub(crate) mod expr;
pub(crate) mod keys;
pub(crate) mod like;

pub(crate) fn like_key_name(e: &pgmem_ir::Expr) -> String {
    like::index_key_name(e)
}
pub mod merge;
pub mod merge_view;
pub(crate) mod own_type;
mod rls;
mod select;
mod sublink;
mod written_view;

pub use ddl::{bind_alter_table, bind_create_index, bind_create_sequence, bind_create_table, bind_create_view};
pub use dml::{DeletePlan, InsertPlan, InsertRows, OnConflictPlan, UpdatePlan, bind_delete, bind_insert, bind_update};
pub(crate) use dml::{TargetStep, target_steps};
pub use select::BoundQuery;
pub(crate) use select::{dml_not_top_level, rename_columns};

use crate::plan::{Expr, WinCall};
use pgmem_catalog::{Catalog, Oid};
use pgmem_types::{SqlError, SqlResult, Type, code};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// One column visible in a FROM scope. Its position in the scope is its position in the row.
#[derive(Clone, Debug)]
pub struct ScopeCol {
    pub qualifier: Option<String>,
    pub name: String,
    pub ty: Type,
    pub typmod: i32,
    /// Its collation, when known not to be its type's default one (0: none, see
    /// [`collate::Collation::of_output`]).
    pub collation: Option<Oid>,
    pub table_oid: Oid,
    pub attnum: i16,
    /// Not addressable by unqualified name (the right copy of a JOIN ... USING column, or a
    /// dropped table column).
    pub hidden_unqualified: bool,
    /// Not addressable at all (dropped columns keep their slot).
    pub dropped: bool,
    /// A system column (`ctid`, `xmin`, ...): addressable by name, not part of `*` or the
    /// row type.
    pub system: bool,
    /// The table or view column (relation OID, attnum) a reference reads, for column
    /// privilege checks: set by table and view scans, kept by join aliases, not by
    /// subqueries (whose own references were already noted).
    pub perm: Option<(Oid, i16)>,
    /// For a virtual generated table column: its unbound generation expression, evaluated
    /// where the column is read.
    pub generated: Option<pgmem_ir::Expr>,
    /// For a column of the view a statement writes through: what it is on the base table's row.
    /// Such columns come after those of the row and have no position in it.
    pub view_column: Option<written_view::ViewColumn>,
    /// On the side of an outer join that may have no row: every column is NULL then.
    pub nullable: bool,
    /// The column holds the value of its whole FROM item, a function: its only column, or for
    /// a composite result an extra `dropped` one next to the fields.
    pub whole_item: bool,
    /// A system relation's column to which pgmem gives a simpler type than Postgres does.
    pub simplified: bool,
}

impl ScopeCol {
    /// The unaddressable column with the composite result of the function item `qualifier`.
    pub fn whole_item(qualifier: String, ty: Type) -> ScopeCol {
        ScopeCol { dropped: true, whole_item: true, ..ScopeCol::new(Some(qualifier), "", ty) }
    }

    pub fn new(qualifier: Option<String>, name: impl Into<String>, ty: Type) -> ScopeCol {
        ScopeCol {
            qualifier,
            name: name.into(),
            ty,
            typmod: -1,
            collation: None,
            table_oid: 0,
            attnum: 0,
            hidden_unqualified: false,
            dropped: false,
            system: false,
            perm: None,
            generated: None,
            view_column: None,
            nullable: false,
            whole_item: false,
            simplified: false,
        }
    }
}

/// A FROM-clause namespace.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    pub cols: Vec<ScopeCol>,
    /// Column positions produced by `*`, in order (USING columns first, then the rest).
    pub star: Vec<usize>,
}

/// A table's system columns, in `pg_attribute` order (attnum -1 to -6), as table scans and
/// UPDATE / DELETE targets append them after the user columns.
pub const SYSTEM_COLUMNS: [(&str, Type); 6] =
    [("ctid", Type::Tid), ("xmin", Type::Xid), ("cmin", Type::Cid), ("xmax", Type::Xid), ("cmax", Type::Cid), ("tableoid", Type::Oid)];

/// [`SYSTEM_COLUMNS`] as scope columns of `qualifier`.
pub fn system_scope_cols(qualifier: &str) -> Vec<ScopeCol> {
    SYSTEM_COLUMNS
        .iter()
        .enumerate()
        .map(|(i, (name, ty))| {
            let mut c = ScopeCol::new(Some(qualifier.to_owned()), *name, ty.clone());
            c.system = true;
            c.attnum = -i16::try_from(i + 1).unwrap_or(0);
            c
        })
        .collect()
}

impl Scope {
    pub fn from_cols(cols: Vec<ScopeCol>) -> Scope {
        let star = cols.iter().enumerate().filter(|(_, c)| !c.dropped && !c.system).map(|(i, _)| i).collect();
        Scope { cols, star }
    }

    pub fn width(&self) -> usize {
        self.cols.len()
    }

    /// Positions of `qualifier.*`.
    pub fn qualified_star(&self, qualifier: &str) -> Vec<usize> {
        self.cols
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.dropped && !c.system && c.qualifier.as_deref() == Some(qualifier))
            .map(|(i, _)| i)
            .collect()
    }

    pub fn has_qualifier(&self, qualifier: &str) -> bool {
        self.cols.iter().any(|c| c.qualifier.as_deref() == Some(qualifier))
    }
}

/// A CTE visible by name while binding.
#[derive(Clone, Debug)]
pub struct CteBinding {
    pub name: String,
    pub id: crate::plan::BindId,
    pub columns: Vec<(String, Type)>,
    /// The columns' collations (see [`ScopeCol::collation`]).
    pub collations: Vec<Option<Oid>>,
    /// A data-modifying WITH query without RETURNING (it cannot be read).
    pub no_returning: bool,
}

/// Which clause is being bound; decides whether aggregates and window functions are allowed
/// and how the error is worded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clause {
    SelectList,
    Where,
    Having,
    GroupBy,
    OrderBy,
    JoinOn,
    Values,
    FromFunction,
    Returning,
    Check,
    Default,
    /// A row-level security policy's USING / WITH CHECK expression.
    Policy,
    /// An argument of EXECUTE.
    ExecuteParam,
    /// An argument of CALL.
    CallArg,
    /// Binding an operand of UNION/INTERSECT/EXCEPT: untyped select-list literals stay unknown
    /// until the set operation resolves the column type.
    SetOperand,
    /// The SELECT an INSERT takes its rows from: likewise until the target column gives the type.
    InsertSource,
    /// An aggregate's FILTER (WHERE ...).
    Filter,
    /// A window function's arguments, PARTITION BY and ORDER BY (aggregates of the query
    /// level are allowed, other window calls are not).
    WindowArg,
    /// An aggregate's arguments.
    AggArg,
    /// A value UPDATE (or MERGE, or ON CONFLICT DO UPDATE) sets.
    UpdateSet,
    /// The condition of a MERGE's WHEN clause.
    MergeWhen,
    Limit,
    Offset,
    /// An index key.
    IndexKey,
    /// A partial index's WHERE.
    IndexPredicate,
    Other,
}

impl Clause {
    fn agg_allowed(self) -> bool {
        matches!(self, Clause::SelectList | Clause::Having | Clause::OrderBy | Clause::WindowArg)
    }

    fn window_allowed(self) -> bool {
        matches!(self, Clause::SelectList | Clause::OrderBy)
    }

    fn name(self) -> &'static str {
        match self {
            Clause::SelectList => "SELECT",
            Clause::Where => "WHERE",
            Clause::Having => "HAVING",
            Clause::GroupBy => "GROUP BY",
            Clause::OrderBy => "ORDER BY",
            Clause::JoinOn => "JOIN conditions",
            Clause::Values => "VALUES",
            Clause::FromFunction => "functions in FROM",
            Clause::Returning => "RETURNING",
            Clause::Check => "check constraints",
            Clause::Default => "DEFAULT expressions",
            Clause::Policy => "policy expressions",
            Clause::ExecuteParam => "EXECUTE parameters",
            Clause::CallArg => "CALL arguments",
            Clause::Filter => "FILTER",
            Clause::UpdateSet => "UPDATE",
            Clause::MergeWhen => "MERGE WHEN conditions",
            Clause::Limit => "LIMIT",
            Clause::Offset => "OFFSET",
            Clause::IndexKey => "index expressions",
            Clause::IndexPredicate => "index predicates",
            Clause::SetOperand | Clause::InsertSource | Clause::WindowArg | Clause::AggArg | Clause::Other => "this context",
        }
    }
}

/// Per-query-level binding state (one per SELECT nesting level).
pub struct Level {
    pub scope: Scope,
    /// Set when an expression at this level (or deeper) referenced an enclosing level.
    /// Shared between a query's placeholder level and its real FROM-scope level.
    pub correlated: Rc<Cell<bool>>,
    /// Set when a subquery of this level holds one of its aggregates (`(SELECT sum(t.x))`), or
    /// the level has a GROUPING(), which makes it a grouped query.
    pub sublink_aggs: Cell<bool>,
    /// The clause of this level the subquery being bound sits in (set by [`Ctx::nested`]): it
    /// decides whether an aggregate of this level is allowed there. None for a level that
    /// stands for a FROM item's left side.
    pub sublink_clause: Cell<Option<Clause>>,
    pub windows: RefCell<Vec<WinCall>>,
}

impl Level {
    pub fn new(scope: Scope) -> Level {
        Level {
            scope,
            correlated: Rc::new(Cell::new(false)),
            sublink_aggs: Cell::new(false),
            sublink_clause: Cell::new(None),
            windows: RefCell::new(Vec::new()),
        }
    }

    /// A level for the same query as `other` (sharing its correlation flag).
    pub fn sharing(scope: Scope, other: &Level) -> Level {
        Level {
            scope,
            correlated: Rc::clone(&other.correlated),
            sublink_aggs: Cell::new(false),
            sublink_clause: Cell::new(None),
            windows: RefCell::new(Vec::new()),
        }
    }
}

/// Binding context: the scope stack (innermost last) and visible CTEs.
pub struct Ctx<'l> {
    pub levels: Vec<&'l Level>,
    pub ctes: Vec<CteBinding>,
    pub clause: Clause,
    /// Named windows of the current SELECT.
    pub windows: Vec<pgmem_ir::NamedWindow>,
    /// Query levels dropped from `levels` while binding one of their FROM items, with the
    /// position they held: a reference from inside the item to a level below that position
    /// leaves the query, which makes it correlated too.
    pub hidden: Vec<(usize, &'l Level)>,
}

impl<'l> Ctx<'l> {
    pub fn new(level: &'l Level) -> Ctx<'l> {
        Ctx { levels: vec![level], ctes: Vec::new(), clause: Clause::Other, windows: Vec::new(), hidden: Vec::new() }
    }

    pub fn current(&self) -> &'l Level {
        self.levels[self.levels.len() - 1]
    }

    pub fn with_clause(&self, clause: Clause) -> Ctx<'l> {
        Ctx { levels: self.levels.clone(), ctes: self.ctes.clone(), clause, windows: self.windows.clone(), hidden: self.hidden.clone() }
    }

    /// The same levels and CTEs for a new query body: no named windows.
    pub fn fresh(&self, clause: Clause) -> Ctx<'l> {
        Ctx { windows: Vec::new(), ..self.with_clause(clause) }
    }

    /// Records a reference `depth` levels out from the current one: every query level it
    /// crosses (including those hidden while binding a FROM item) is correlated.
    pub fn note_outer_reference(&self, depth: usize) {
        if depth == 0 {
            return;
        }
        let n = self.levels.len();
        for l in &self.levels[n - depth..] {
            l.correlated.set(true);
        }
        let target = n - 1 - depth;
        for (pos, l) in &self.hidden {
            if target < *pos {
                l.correlated.set(true);
            }
        }
    }

    /// A context for a nested query level (a subquery evaluated per row of this level).
    pub fn nested<'m>(&self, level: &'m Level) -> Ctx<'m>
    where
        'l: 'm,
    {
        if let Some(parent) = self.levels.last() {
            parent.sublink_clause.set(Some(self.clause));
        }
        let mut levels: Vec<&'m Level> = self.levels.clone();
        levels.push(level);
        Ctx { levels, ctes: self.ctes.clone(), clause: Clause::Other, windows: Vec::new(), hidden: self.hidden.clone() }
    }

    /// A context for an item of this level's FROM clause: the current (not yet populated)
    /// level is dropped, because FROM items are evaluated without a current row.
    pub fn from_item<'m>(&self, extra: &[&'m Level]) -> Ctx<'m>
    where
        'l: 'm,
    {
        let mut levels: Vec<&'m Level> = self.levels.clone();
        let mut hidden: Vec<(usize, &'m Level)> = self.hidden.clone();
        if let Some(current) = levels.pop() {
            hidden.push((levels.len(), current));
        }
        levels.extend_from_slice(extra);
        Ctx { levels, ctes: self.ctes.clone(), clause: Clause::Other, windows: Vec::new(), hidden }
    }

    /// The same query level with its FROM scope filled in.
    pub fn nested_same_level<'m>(&self, level: &'m Level) -> Ctx<'m>
    where
        'l: 'm,
    {
        let mut levels: Vec<&'m Level> = self.levels.clone();
        levels.pop();
        levels.push(level);
        Ctx { levels, ctes: self.ctes.clone(), clause: Clause::Other, windows: self.windows.clone(), hidden: self.hidden.clone() }
    }
}

/// The scope columns of the function items of a query, by the address of their call in it, and the
/// fields each `(expr).*` stands for, by the address of the expression.
pub type FunctionItems = std::collections::HashMap<usize, Vec<ScopeCol>>;

/// The key of `call` in [`FunctionItems`].
pub fn function_item_key(call: &pgmem_ir::FunctionCall) -> usize {
    std::ptr::from_ref(call) as usize
}

/// The key of the `expr` of `(expr).*` in [`FunctionItems`].
pub fn expr_key(expr: &pgmem_ir::Expr) -> usize {
    std::ptr::from_ref(expr) as usize
}

/// Statement-wide binder state.
pub struct Binder<'a> {
    /// The scope columns of each function item bound, when they are asked for.
    function_items: RefCell<Option<FunctionItems>>,
    pub catalog: &'a Catalog,
    /// Parameter types: declared by the client or inferred; `Unknown` until resolved.
    pub params: RefCell<Vec<Type>>,
    /// The highest number of a parameter bound so far (0: none).
    highest_param: Cell<usize>,
    next_id: Cell<usize>,
    /// The names used by the subquery being bound, and those nested in it (see
    /// [`Binder::hashing_names`]).
    names: RefCell<std::hash::DefaultHasher>,
    /// Takes the relation locks parse analysis takes in Postgres (set for executed statements).
    locker: Option<pgmem_storage::Locker>,
    /// While a FROM clause under FOR UPDATE / SHARE binds: the tables it locks (empty: all),
    /// which take ROW SHARE instead of ACCESS SHARE.
    row_share: RefCell<Option<Vec<String>>>,
    /// While a FROM clause binds: the conditions that restrict each of its tables, for their
    /// partition locks (each taken by the relation bound under that name).
    prune: RefCell<Vec<crate::partition_prune::PruneHint>>,
    /// The values bound to the statement's parameters, for partition pruning (empty when they
    /// are not known before the statement runs, as for a generic plan).
    bound: Vec<pgmem_types::Value>,
    /// `enable_partition_pruning`: off, every partition is locked and an UPDATE or DELETE runs
    /// on every one.
    pruning: bool,
    /// When recording: the columns the statement uses, as (relation, attnum, privilege
    /// letter): `r` read, `a` inserted, `w` updated (Postgres' selectedCols / insertedCols /
    /// updatedCols).
    column_use: RefCell<Option<Vec<(Oid, i16, char)>>>,
    /// Nonzero while binding what runs with other privileges (a view's query) or reads no
    /// user data (defaults, CHECK constraints, generated columns).
    quiet: Cell<u32>,
    /// While binding DML through an automatically updatable view. Uses of the target's columns are
    /// noted on the view, whose privileges Postgres checks for the target.
    written_view: RefCell<Option<Rc<written_view::WrittenView>>>,
    /// Row-level security: the role whose policies apply (None: policies are not applied)
    /// and the tables whose policies are being expanded (to detect recursion).
    rls: RefCell<Option<crate::rls::RlsUser>>,
    rls_expanding: RefCell<Vec<Oid>>,
    /// While a statement on a partitioned table runs on its partitions: the partitioned
    /// table, whose policies apply to the partitions as DML targets.
    rls_root: RefCell<Option<std::sync::Arc<pgmem_catalog::TableDef>>>,
    /// While a partition stores the rows an UPDATE moved there: whether that UPDATE reads its
    /// target (see [`Binder::storing_moved_rows`]).
    rls_moved: Cell<Option<bool>>,
    /// While binding the FROM of a SELECT with FOR UPDATE / SHARE: the relations it locks
    /// (empty: all), whose UPDATE policies filter their scans too.
    rls_lock: RefCell<Option<Vec<String>>>,
    /// Set just before binding a FROM subquery or view the locking clause reaches: every
    /// relation in that query's FROM is locked.
    rls_lock_next: Cell<bool>,
    /// Whether the statement being bound marks the rows of the tables it reads
    /// ([`Binder::marking_rows`]).
    row_marks: Cell<bool>,
    /// The user functions the bound statements call (their EXECUTE privilege is checked
    /// before the statement runs).
    function_use: RefCell<Vec<Oid>>,
    /// The user functions called outside views, with the names they are called by.
    function_names: RefCell<Vec<(Vec<String>, Oid)>>,
    /// The policy expressions the bound statements apply, while column uses are recorded.
    policy_uses: RefCell<Vec<crate::rls::PolicyUse>>,
    /// While binding a column's default or generation expression, which may never run: a
    /// constant its conversion rejects stays unconverted, so the error comes with the row
    /// that needs the value (see [`Binder::deferring_conversions`]).
    defer_conversions: Cell<bool>,
    /// While an expression binds: the collation its children bound so far merge to.
    collation: Cell<collate::Collation>,
    /// The collation of the expression bound last.
    last_collation: Cell<collate::Collation>,
    /// The SQL function whose body is bound: its name and its arguments' names (`None`: unnamed).
    /// A name that is no column can be one of them.
    arguments: Option<Rc<BodyArguments>>,
    /// Whether a [`ScopeCol::simplified`] column was read: the types of what was bound may not be
    /// the ones Postgres gives it.
    pub(crate) read_simplified: Cell<bool>,
    pub(crate) purpose: Cell<Purpose>,
    /// Set to learn which types an expression's string constants are read as.
    pub(crate) constant_types: Option<crate::enum_labels::ConstantTypes>,
}

/// What a statement is bound for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Run,
    /// To create a function with it in its body, or to learn its columns. PostgreSQL analyzes and
    /// rewrites it then: the checks of its planner and executor wait until it runs.
    Create,
    /// To look into the body of a function that exists: every view is a target like a table, even
    /// when the trigger that made it one is gone.
    Read,
}

/// The SQL function a statement is in the body of.
pub(crate) struct BodyArguments {
    pub function: String,
    /// The names of its arguments, which are the statement's first parameters in order (`None`:
    /// unnamed). More follow when a partition stores rows: their values.
    pub names: Vec<Option<String>>,
}

impl BodyArguments {
    /// The parameter `parts` names (`arg` or `function.arg`, or either with `.*` for the whole of it),
    /// and the field of it, if any.
    pub fn find<'p>(&self, parts: &'p [String]) -> Option<(usize, Option<&'p str>)> {
        let parts = parts.strip_suffix(&["*".to_owned()]).unwrap_or(parts);
        let index = |name: &String| self.names.iter().position(|n| n.as_ref() == Some(name));
        match parts {
            [name] => Some((index(name)?, None)),
            [f, name] if *f == self.function && index(name).is_some() => Some((index(name)?, None)),
            [name, field] => Some((index(name)?, Some(field))),
            [f, name, field] if *f == self.function => Some((index(name)?, Some(field))),
            _ => None,
        }
    }
}

thread_local! {
    /// The function whose body statement is being bound or run, for every binder made for it.
    static BODY_ARGUMENTS: RefCell<Option<Rc<BodyArguments>>> = const { RefCell::new(None) };
}

/// Runs `f`, which binds a statement of a function body, with that function's `arguments`
/// (`None` for one that does not refer to them by name).
pub(crate) fn in_body<T>(arguments: Option<Rc<BodyArguments>>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Rc<BodyArguments>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BODY_ARGUMENTS.set(self.0.take());
        }
    }
    let _restore = Restore(BODY_ARGUMENTS.replace(arguments));
    f()
}

impl<'a> Binder<'a> {
    pub fn new(catalog: &'a Catalog, declared: &[Type]) -> Binder<'a> {
        Binder {
            function_items: RefCell::new(None),
            catalog,
            params: RefCell::new(declared.to_vec()),
            highest_param: Cell::new(0),
            next_id: Cell::new(1),
            names: RefCell::default(),
            column_use: RefCell::new(None),
            quiet: Cell::new(0),
            written_view: RefCell::new(None),
            rls: RefCell::new(None),
            rls_expanding: RefCell::new(Vec::new()),
            rls_root: RefCell::new(None),
            rls_moved: Cell::new(None),
            rls_lock: RefCell::new(None),
            rls_lock_next: Cell::new(false),
            row_marks: Cell::new(false),
            function_use: RefCell::new(Vec::new()),
            function_names: RefCell::new(Vec::new()),
            policy_uses: RefCell::new(Vec::new()),
            defer_conversions: Cell::new(false),
            arguments: BODY_ARGUMENTS.with_borrow(Clone::clone).filter(|a| a.names.len() <= declared.len()),
            collation: Cell::new(collate::Collation::None),
            last_collation: Cell::new(collate::Collation::None),
            read_simplified: Cell::new(false),
            constant_types: None,
            purpose: Cell::new(Purpose::Run),
            locker: None,
            row_share: RefCell::new(None),
            prune: RefCell::new(Vec::new()),
            bound: Vec::new(),
            pruning: true,
        }
    }

    /// Runs `f`, which binds a statement that is not run from it, only analyzed.
    pub(crate) fn analyzing<T>(&self, f: impl FnOnce() -> T) -> T {
        let before = self.purpose.get();
        if before == Purpose::Run {
            self.purpose.set(Purpose::Create);
        }
        let out = f();
        self.purpose.set(before);
        out
    }

    /// The user functions bound so far, each once.
    pub fn function_use(&self) -> Vec<Oid> {
        self.function_use.borrow().clone()
    }

    /// The user functions called outside views, with the names they are called by.
    pub(crate) fn function_names(&self) -> Vec<(Vec<String>, Oid)> {
        self.function_names.borrow().clone()
    }

    pub(crate) fn note_function(&self, name: &pgmem_ir::ObjectName, oid: Oid) {
        let mut names = self.function_names.borrow_mut();
        if self.quiet.get() == 0 && !names.iter().any(|(n, o)| *n == name.0 && *o == oid) {
            names.push((name.0.clone(), oid));
        }
        let mut used = self.function_use.borrow_mut();
        if !used.contains(&oid) {
            used.push(oid);
        }
    }

    /// A binder that takes the statement's relation locks for a transaction.
    pub fn with_locker(mut self, locker: pgmem_storage::Locker) -> Binder<'a> {
        self.locker = Some(locker);
        self
    }

    /// A binder that prunes partition locks with the values bound to the parameters.
    pub fn with_bound_params(mut self, values: &[pgmem_types::Value]) -> Binder<'a> {
        self.bound = values.to_vec();
        self
    }

    /// The values bound to the statement's parameters (empty: not known).
    pub(crate) fn bound_params(&self) -> &[pgmem_types::Value] {
        &self.bound
    }

    /// With `enable_partition_pruning` off: no partition is pruned.
    pub fn with_pruning(mut self, on: bool) -> Binder<'a> {
        self.pruning = on;
        self
    }

    /// Whether partitions are pruned (`enable_partition_pruning`; off, the constants are still
    /// folded, with their errors, as `eval_const_expressions` folds them).
    pub(crate) fn prunes(&self) -> bool {
        self.pruning
    }

    /// Locks one relation (no-op without a locker), waiting for a conflicting lock.
    pub fn lock(&self, oid: pgmem_catalog::Oid, mode: pgmem_storage::locks::TableLockMode) -> SqlResult<()> {
        match &self.locker {
            Some(l) => l.lock(oid, mode),
            None => Ok(()),
        }
    }

    /// Locks a table with its indexes and partitions, as the planner opens them.
    pub fn lock_table_and_indexes(&self, table: &pgmem_catalog::TableDef, mode: pgmem_storage::locks::TableLockMode) -> SqlResult<()> {
        self.lock_table_pruned(table, mode, None)
    }

    /// As [`Binder::lock_table_and_indexes`], leaving out the partitions the `hint` rules out.
    pub(crate) fn lock_table_pruned(
        &self,
        table: &pgmem_catalog::TableDef,
        mode: pgmem_storage::locks::TableLockMode,
        hint: Option<&crate::partition_prune::PruneHint>,
    ) -> SqlResult<()> {
        if self.locker.is_some() {
            let mut locks = Vec::new();
            let reachable =
                hint.map(|h| crate::partition_prune::reachable(self.catalog, table, h, &self.bound, &self.params.borrow())).transpose()?;
            // Off, the constants are folded as before (with their errors) and nothing is pruned.
            let reachable = reachable.filter(|_| self.pruning || hint.is_some_and(crate::partition_prune::PruneHint::is_removed));
            crate::lock_levels::table_with_indexes(self.catalog, table, mode, reachable.as_deref(), &mut locks);
            for (oid, m) in locks {
                self.lock(oid, m)?;
            }
        }
        Ok(())
    }

    /// Locks `table`'s inheritance descendants (and their indexes) in `mode`: a statement on
    /// a parent without ONLY reads or writes its children too.
    pub fn lock_inherit_children(&self, table: &pgmem_catalog::TableDef, mode: pgmem_storage::locks::TableLockMode) -> SqlResult<()> {
        if self.locker.is_some() {
            let mut locks = Vec::new();
            crate::lock_levels::inherit_children(self.catalog, table.oid, mode, &mut locks);
            for (oid, m) in locks {
                self.lock(oid, m)?;
            }
        }
        Ok(())
    }

    /// The lock a query takes on a relation it reads as `qualifier`: ROW SHARE when a
    /// FOR UPDATE / SHARE clause applies to it, ACCESS SHARE otherwise.
    pub(crate) fn read_lock_mode(&self, qualifier: &str) -> pgmem_storage::locks::TableLockMode {
        match &*self.row_share.borrow() {
            Some(names) if names.is_empty() || names.iter().any(|n| n == qualifier) => crate::lock_levels::ROW_SHARE,
            _ => crate::lock_levels::ACCESS_SHARE,
        }
    }

    /// Runs `f` (which binds a FROM clause) with the conditions that restrict its tables.
    pub(crate) fn with_prune<T>(&self, hints: Vec<crate::partition_prune::PruneHint>, f: impl FnOnce() -> T) -> T {
        let saved = self.prune.replace(hints);
        let out = f();
        *self.prune.borrow_mut() = saved;
        out
    }

    /// With `on`, what is bound while the result lives is part of an UPDATE, DELETE, MERGE or a query with
    /// FOR UPDATE / SHARE. The planner needs the row identity of every table such a statement reads
    /// (`preprocess_rowmarks`), so it removes no join.
    pub(crate) fn marking_rows(&self, on: bool) -> impl Drop + '_ {
        struct Restore<'a>(&'a Cell<bool>, bool);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        Restore(&self.row_marks, self.row_marks.replace(on || self.row_marks.get()))
    }

    /// Whether what is being bound marks rows ([`Binder::marking_rows`]).
    pub(crate) fn marks_rows(&self) -> bool {
        self.row_marks.get()
    }

    /// The hint for the relation the FROM clause binds as `qualifier`, taken once.
    pub(crate) fn take_prune(&self, qualifier: &str) -> Option<crate::partition_prune::PruneHint> {
        let mut hints = self.prune.borrow_mut();
        let i = hints.iter().position(|h| h.is_for(qualifier))?;
        Some(hints.remove(i))
    }

    /// Runs `f` with the FOR UPDATE / SHARE targets of the FROM clause it binds.
    pub(crate) fn with_row_share<T>(&self, targets: Option<Vec<String>>, f: impl FnOnce() -> T) -> T {
        let saved = self.row_share.replace(targets);
        let out = f();
        *self.row_share.borrow_mut() = saved;
        out
    }

    /// Runs `f`, which binds a statement on the base table of the view it names.
    pub(crate) fn with_written_view<T>(&self, view: Rc<written_view::WrittenView>, f: impl FnOnce() -> T) -> T {
        let previous = self.written_view.replace(Some(view));
        let r = f();
        *self.written_view.borrow_mut() = previous;
        r
    }

    /// The relation column a use of DML target column (`rel`, `attnum`) is checked on.
    fn target_perm(&self, rel: Oid, attnum: i16) -> (Oid, i16) {
        match &*self.written_view.borrow() {
            Some(w) if w.written == rel => {
                let mapped = usize::try_from(attnum - 1).ok().and_then(|i| w.attnums.get(i).copied());
                // System columns and base columns the view does not show: no column grant.
                (w.chain[0].oid, if attnum < 0 { attnum } else { mapped.unwrap_or(0) })
            }
            _ => (rel, attnum),
        }
    }

    /// Notes a use of DML target column `attnum` of `rel` for privilege `p`.
    pub(crate) fn note_target_use(&self, rel: Oid, attnum: i16, p: char) {
        let (rel, attnum) = self.target_perm(rel, attnum);
        self.note_use(rel, attnum, p);
    }

    /// A scope over the DML target, its reads noted as [`Binder::note_target_use`] does.
    pub(crate) fn target_cols(&self, mut scope: Scope) -> Scope {
        for c in &mut scope.cols {
            if let Some((rel, attnum)) = c.perm {
                c.perm = Some(self.target_perm(rel, attnum));
            }
        }
        scope
    }

    /// Starts recording the columns bound statements use.
    pub fn record_column_use(&self) {
        *self.column_use.borrow_mut() = Some(Vec::new());
    }

    /// The columns recorded since [`Binder::record_column_use`].
    pub fn column_use(&self) -> Vec<(Oid, i16, char)> {
        self.column_use.borrow().clone().unwrap_or_default()
    }

    /// Notes a use of table column `attnum` of `rel` for privilege `p`.
    pub(crate) fn note_use(&self, rel: Oid, attnum: i16, p: char) {
        if self.quiet.get() == 0
            && let Some(used) = self.column_use.borrow_mut().as_mut()
        {
            used.push((rel, attnum, p));
        }
    }

    /// Notes that a scope column is read.
    pub(crate) fn note_read(&self, c: &ScopeCol) {
        if let Some((rel, attnum)) = c.perm {
            self.note_use(rel, attnum, 'r');
        }
    }

    /// Runs `f` without noting column uses.
    pub(crate) fn quietly<T>(&self, f: impl FnOnce() -> T) -> T {
        self.quiet.set(self.quiet.get() + 1);
        let r = f();
        self.quiet.set(self.quiet.get() - 1);
        r
    }

    /// Runs `f` with a constant's failing conversion (`100000` to `smallint`, a string longer
    /// than `varchar(20)`) left in the expression, to fail when it is evaluated. Postgres
    /// converts a column's default when a row takes it, not when a statement names the table.
    pub(crate) fn deferring_conversions<T>(&self, f: impl FnOnce() -> T) -> T {
        let before = self.defer_conversions.replace(true);
        let r = f();
        self.defer_conversions.set(before);
        r
    }

    /// The text of a string constant that is read as `ty`.
    fn constant_text<'t>(&'t self, s: &'t str, ty: &Type) -> &'t str {
        self.constant_types.as_ref().map_or(s, |c| c.read(s, ty))
    }

    /// Notes a use of parameter `i` (from 0).
    pub(crate) fn note_param(&self, i: usize) {
        self.highest_param.set(self.highest_param.get().max(i + 1));
    }

    /// How many of the first parameters what was bound needs: those it uses, and all arguments
    /// of the function whose body it is in.
    pub(crate) fn params_needed(&self) -> usize {
        self.highest_param.get().max(self.arguments.as_ref().map_or(0, |a| a.names.len()))
    }

    pub fn fresh_id(&self) -> crate::plan::BindId {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        crate::plan::BindId(id)
    }

    /// Notes a name the query being bound uses.
    pub(crate) fn hash_name(&self, name: &(impl std::hash::Hash + ?Sized)) {
        name.hash(&mut *self.names.borrow_mut());
    }

    /// Runs `f`, which binds a subquery, and returns a hash of the names the subquery uses.
    pub(crate) fn hashing_names<T>(&self, f: impl FnOnce() -> SqlResult<T>) -> SqlResult<(T, u64)> {
        let outer = self.names.take();
        let bound = f();
        let names = std::hash::Hasher::finish(&self.names.replace(outer));
        self.hash_name(&names);
        Ok((bound?, names))
    }

    /// Final parameter types. Parameters whose type could not be inferred are an error, as
    /// in Postgres (42P18), except where they only flowed into an untyped output column
    /// (which Postgres resolves to text): callers mark those via [`Binder::default_unknown_params`].
    pub fn finish_params(&self) -> SqlResult<Vec<Type>> {
        let params = self.params.borrow();
        for (i, t) in params.iter().enumerate() {
            if *t == Type::Unknown {
                return Err(SqlError::new(code::INDETERMINATE_DATATYPE, format!("could not determine data type of parameter ${}", i + 1)));
            }
        }
        Ok(params.clone())
    }

    /// Resolves still-unknown parameter `i` to `ty`.
    pub fn set_param_type(&self, i: usize, ty: &Type) {
        let mut params = self.params.borrow_mut();
        if params.len() <= i {
            params.resize(i + 1, Type::Unknown);
        }
        if params[i] == Type::Unknown {
            params[i] = ty.clone();
        }
    }

    pub fn param_type(&self, i: usize) -> Type {
        let mut params = self.params.borrow_mut();
        if params.len() <= i {
            params.resize(i + 1, Type::Unknown);
        }
        params[i].clone()
    }
}

/// Postgres' reserved keywords (those that can't be column names without quoting).
pub fn is_reserved_keyword(s: &str) -> bool {
    matches!(
        s,
        "all"
            | "analyse"
            | "analyze"
            | "and"
            | "any"
            | "array"
            | "as"
            | "asc"
            | "asymmetric"
            | "both"
            | "case"
            | "cast"
            | "check"
            | "collate"
            | "column"
            | "constraint"
            | "create"
            | "current_catalog"
            | "current_date"
            | "current_role"
            | "current_time"
            | "current_timestamp"
            | "current_user"
            | "default"
            | "deferrable"
            | "desc"
            | "distinct"
            | "do"
            | "else"
            | "end"
            | "except"
            | "false"
            | "fetch"
            | "for"
            | "foreign"
            | "from"
            | "grant"
            | "group"
            | "having"
            | "in"
            | "initially"
            | "intersect"
            | "into"
            | "lateral"
            | "leading"
            | "limit"
            | "localtime"
            | "localtimestamp"
            | "not"
            | "null"
            | "offset"
            | "on"
            | "only"
            | "or"
            | "order"
            | "placing"
            | "primary"
            | "references"
            | "returning"
            | "select"
            | "session_user"
            | "some"
            | "symmetric"
            | "system_user"
            | "table"
            | "then"
            | "to"
            | "trailing"
            | "true"
            | "union"
            | "unique"
            | "user"
            | "using"
            | "variadic"
            | "when"
            | "where"
            | "window"
            | "with"
    )
}

/// Resolves a declared type name (`int4`, `varchar(20)`, `text[]`, a user type) to a type
/// and typmod. `serial` family names are handled by CREATE TABLE before this is called.
pub fn resolve_type_name(catalog: &Catalog, t: &pgmem_ir::TypeName) -> SqlResult<(Type, i32)> {
    resolve_type_name_inner(catalog, t).map_err(|e| {
        if !t.modifiers.is_empty() && matches!(e.code, code::INVALID_PARAMETER_VALUE | code::SYNTAX_ERROR) {
            return e.about(pgmem_types::ErrorRef::TypeModifiers(t.name.clone(), t.modifiers.clone()));
        }
        about(e, &[code::UNDEFINED_OBJECT, code::INVALID_SCHEMA_NAME], || {
            pgmem_types::ErrorRef::Type(t.schema.iter().chain([&t.name]).cloned().collect::<Vec<_>>().join("."))
        })
    })
}

/// [`resolve_type_name`] for the target of a cast, which can also be `record` (view definitions
/// print `s.*::record`). A column cannot have that type, so the other callers do not know it.
pub fn resolve_cast_type(catalog: &Catalog, t: &pgmem_ir::TypeName) -> SqlResult<(Type, i32)> {
    let builtin = matches!(t.schema.as_deref(), None | Some("pg_catalog")) && t.name == "record" && t.modifiers.is_empty();
    if !builtin {
        return resolve_type_name(catalog, t);
    }
    Ok((if t.array_dims > 0 { Type::array_of(Type::Record) } else { Type::Record }, -1))
}

fn resolve_type_name_inner(catalog: &Catalog, t: &pgmem_ir::TypeName) -> SqlResult<(Type, i32)> {
    let builtin = match t.schema.as_deref() {
        None | Some("pg_catalog") => Type::from_sql_name(&t.name),
        Some(_) => None,
    };
    let base = match builtin {
        Some(b) => b,
        None => {
            if let Some(s) = &t.schema
                && pgmem_types::context::search_path().no_usage.contains(s)
            {
                return Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied for schema {s}")));
            }
            let mut parts: Vec<String> = t.schema.iter().cloned().collect();
            parts.push(t.name.clone());
            let qualified = format!("{}{}", parts.join("."), "[]".repeat(t.array_dims));
            let user = crate::usertypes::lookup_type(catalog, &pgmem_ir::ObjectName(parts))?
                .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{qualified}\" does not exist")))?;
            if !t.modifiers.is_empty() {
                return Err(SqlError::syntax(format!("type modifier is not allowed for type \"{}\"", t.name)));
            }
            user
        }
    };
    let length = |shown: &str, n: i64, max: i64| {
        let e = |what: String| Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("length for type {shown} {what}")));
        match n {
            ..1 => e("must be at least 1".into()),
            _ if n > max => e(format!("cannot exceed {max}")),
            _ => Ok(()),
        }
    };
    let typmod = match (t.name.as_str(), t.modifiers.as_slice()) {
        (name @ ("varchar" | "character varying" | "bpchar" | "char" | "character"), [n]) => {
            length(if matches!(name, "bpchar" | "character") { "char" } else { name }, *n, 10_485_760)?;
            crate::cast::varchar_typmod(*n)
        }
        ("bit" | "varbit", [-1]) => -1,
        (name @ ("bit" | "varbit"), [n]) => {
            length(name, *n, 83_886_080)?;
            i32::try_from(*n).unwrap_or(i32::MAX)
        }
        // Fractional-second precision: timestamp(3), time(0), ...
        ("timestamp" | "timestamptz" | "time" | "timetz" | "interval", [p]) => i32::try_from(*p).unwrap_or(-1),
        ("numeric" | "decimal", [p] | [p, _]) => {
            let s = t.modifiers.get(1).copied().unwrap_or(0);
            if *p < 1 || *p > 1000 {
                return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("NUMERIC precision {p} must be between 1 and 1000")));
            }
            if !(-1000..=1000).contains(&s) {
                return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("NUMERIC scale {s} must be between -1000 and 1000")));
            }
            crate::cast::numeric_typmod(*p, s)
        }
        (
            "int2" | "int4" | "int8" | "float4" | "float8" | "text" | "bool" | "uuid" | "json" | "jsonb" | "bytea" | "date" | "oid"
            | "name",
            [_, ..],
        ) => return Err(SqlError::syntax(format!("type modifier is not allowed for type \"{}\"", t.name))),
        _ => -1,
    };
    // `int[]`, `int[][]` and `int[3]` are all the one array type (dimensions are per value).
    let ty = if t.array_dims > 0 && !matches!(base, Type::Array(_)) { Type::array_of(base) } else { base };
    // An array type's typmod is that of its elements.
    Ok((ty, typmod))
}

/// `e` about the reference `subject` when its SQLSTATE is one of `codes` (see
/// [`SqlError::about`]): the classes Postgres reports at that reference's position.
pub(crate) fn about(e: SqlError, codes: &[&str], subject: impl FnOnce() -> pgmem_types::ErrorRef) -> SqlError {
    if codes.contains(&e.code) { e.about(subject()) } else { e }
}

/// `e` about the expression `node` (Postgres points at where it starts).
pub(crate) fn at_expr(e: SqlError, node: &pgmem_ir::Expr) -> SqlError {
    match pgmem_types::node_key(node) {
        Some(key) => e.about(pgmem_types::ErrorRef::Expr(key)),
        None => at_subquery(e, node),
    }
}

/// `e` about `node`, too long for a [`pgmem_types::node_key`], when it is a subquery.
fn at_subquery(e: SqlError, node: &pgmem_ir::Expr) -> SqlError {
    use pgmem_ir::Expr as E;
    if matches!(node, E::Subquery(_) | E::Exists { .. } | E::ArraySubquery(_)) {
        return e.about(pgmem_types::ErrorRef::Subquery(format!("{node:?}")));
    }
    e
}

/// `e` about the expression `node` as the clause `clause` of the statement holds it.
pub(crate) fn at_expr_in_clause(e: SqlError, clause: &'static str, node: &pgmem_ir::Expr) -> SqlError {
    match pgmem_types::node_key(node) {
        Some(key) => e.about(pgmem_types::ErrorRef::InClause(clause, Box::new(pgmem_types::ErrorRef::Expr(key)))),
        None => at_subquery(e, node),
    }
}

/// `e` about the expression `child` of the expression `parent` (Postgres points at it where
/// it is not the first look-alike in the statement).
pub(crate) fn at_expr_within(e: SqlError, parent: Option<pgmem_types::ErrorRef>, child: &pgmem_ir::Expr) -> SqlError {
    let Some(parent) = parent else { return at_expr(e, child) };
    match pgmem_types::node_key(child) {
        Some(key) => e.about(pgmem_types::ErrorRef::Within(Box::new(parent), Box::new(pgmem_types::ErrorRef::Expr(key)))),
        None => e,
    }
}

/// `e` about the piece `part` of `node` (see [`pgmem_types::ErrorRef::Part`]).
pub(crate) fn at_part(e: SqlError, part: &'static str, node: &dyn std::fmt::Debug) -> SqlError {
    e.about(pgmem_types::ErrorRef::Part(part, pgmem_types::node_hash(node)))
}

/// The select-list item computing output column `column` of the query `body`, in its leftmost
/// SELECT: the SELECT and the item's index. `None` when a `*` before it hides which one that
/// is, and for VALUES.
fn output_item(body: &pgmem_ir::SetExpr, column: usize) -> Option<(&pgmem_ir::Select, usize)> {
    use pgmem_ir::{SelectItem, SetExpr};
    let mut body = body;
    let select = loop {
        match body {
            SetExpr::Select(s) => break s.as_ref(),
            SetExpr::Query(q) => body = &q.body,
            SetExpr::SetOp { left, .. } => body = left,
            SetExpr::Values(_) | SetExpr::Dml(_) => return None,
        }
    };
    let star = select.projection.iter().position(|i| !matches!(i, SelectItem::Expr { .. }));
    match star {
        // Every column of the last item, a `*`, sits at it.
        Some(star) if star <= column => (star == column || star + 1 == select.projection.len()).then_some((select, star)),
        _ => Some((select, column)),
    }
}

/// `e` about output column `column` of the query `body`: Postgres locates it at the
/// expression that computes it.
pub(crate) fn at_output(e: SqlError, body: &pgmem_ir::SetExpr, column: usize) -> SqlError {
    match output_item(body, column) {
        Some((select, item)) => at_part(e, "output", &(pgmem_types::node_hash(select), item)),
        None => e,
    }
}

/// The expression output column `column` of the query `body` is, when that is a SELECT.
pub(crate) fn output_expr(body: &pgmem_ir::SetExpr, column: usize) -> Option<&pgmem_ir::Expr> {
    let (select, item) = output_item(body, column)?;
    match select.projection.get(item)? {
        pgmem_ir::SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    }
}

/// `e` about expression `column` of row `row` of the VALUES list `rows`.
pub(crate) fn at_value(e: SqlError, rows: &[Vec<pgmem_ir::Expr>], row: usize, column: usize) -> SqlError {
    at_part(e, "value", &(pgmem_types::node_hash(&rows), row, column))
}

/// The reference to a whole expression, to name as the parent of its parts.
pub(crate) fn expr_ref(node: &pgmem_ir::Expr) -> Option<pgmem_types::ErrorRef> {
    pgmem_types::node_key(node).map(pgmem_types::ErrorRef::Expr)
}

/// The reference to a function call, to name as the parent of its arguments.
pub(crate) fn call_ref(call: &pgmem_ir::FunctionCall) -> Option<pgmem_types::ErrorRef> {
    let key = pgmem_types::node_key(call)?;
    Some(pgmem_types::ErrorRef::Keyed(Box::new(pgmem_types::ErrorRef::Function(call.name.0.join("."))), key))
}

/// `e` about the node `node`, one of possibly several in the statement that look alike as
/// `subject` (see [`pgmem_types::ErrorRef::Keyed`]).
pub(crate) fn keyed_about(e: SqlError, subject: pgmem_types::ErrorRef, node: &dyn std::fmt::Debug) -> SqlError {
    match pgmem_types::node_key(node) {
        Some(key) => e.about(pgmem_types::ErrorRef::Keyed(Box::new(subject), key)),
        None => e.about(subject),
    }
}

pub(crate) fn feature(what: &str) -> SqlError {
    SqlError::feature_not_supported(format!("{what} is not supported by pgmem"))
}

pub(crate) fn agg_misuse(clause: Clause, what: &str) -> SqlError {
    SqlError::new(code::GROUPING_ERROR, format!("{what} are not allowed in {}", clause.name()))
}

pub(crate) fn window_misuse(clause: Clause) -> SqlError {
    if clause == Clause::WindowArg {
        return SqlError::new(code::WINDOWING_ERROR, "window function calls cannot be nested");
    }
    if clause == Clause::AggArg {
        return SqlError::new(code::GROUPING_ERROR, "aggregate function calls cannot contain window function calls");
    }
    SqlError::new(code::WINDOWING_ERROR, format!("window functions are not allowed in {}", clause.name()))
}

pub use expr::{coerce, coerce_assignment, output_name};

#[allow(dead_code)]
fn unused(_: &Expr) {}
