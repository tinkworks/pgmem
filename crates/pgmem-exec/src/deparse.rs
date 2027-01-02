//! The deparser: turns stored expressions and view queries back into SQL text exactly as
//! PostgreSQL 18's `ruleutils.c` prints them, for `pg_get_expr`, `pg_get_constraintdef`,
//! `pg_get_indexdef`, `pg_get_viewdef` and the `information_schema` columns built on them.
//!
//! pgmem keeps defaults, CHECK constraints, index expressions and view queries as unbound IR.
//! Postgres stores them after parse analysis, and ruleutils prints the casts that analysis
//! inserted (`price >= 0` on a numeric column reads back as `(price >= (0)::numeric)`). So the
//! deparser first re-runs a model of parse analysis over the IR (`node`: operator and
//! function resolution following Postgres' catalog, implicit coercions, `IN` lists folded into
//! `= ANY (ARRAY[...])`, BETWEEN expanded, ...) and then prints the result with a transcription
//! of ruleutils (`print`) in its `PRETTYFLAG_INDENT` mode, which every one of those
//! functions uses: full parenthesization, line breaks and indentation for CASE and queries.

pub use facts::{calls_mutable_builtin, columns_read, reread};
use std::cell::OnceCell;

mod dml;
mod facts;
mod node;
pub(crate) mod pg;
pub(crate) mod plan_filter;
pub(crate) mod plan_output;
mod print;
mod query;
mod refute;
mod rule;
#[cfg(test)]
mod tests;

use crate::transition::TransitionTable;
use node::{Analyzer, CteScope, Level, Node, Rte, ScopeCol, coerce};
use pgmem_catalog::{
    Catalog, ColumnDef, Constraint, ConstraintKind, FkAction, FuncReturn, FunctionDef, IndexDef, QueryContext, SqlBody, TableDef, ViewDef,
};
use pgmem_ir as ir;
use pgmem_types::{SqlResult, Type};
pub(crate) use print::cast_method;
pub use print::with_pretty;
use print::{FunctionNames, Printer, expr_text, looks_like_function};
use query::Query;

pub use pg::{format_type, quote_ident};
pub use rule::{deparse_rule, deparse_rule_parts};

thread_local! {
    /// Whether the deparse running on this thread stopped short for lack of stack.
    static TOO_DEEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the stack is too deep to go on (`check_stack_depth` in ruleutils): notes it, so
/// that the entry point fails with 54001 whatever the caller returns in its place.
fn out_of_stack() -> bool {
    let out = pgmem_types::stack::exceeded();
    if out {
        TOO_DEEP.with(|t| t.set(true));
    }
    out
}

/// Runs `f`, which deparses through entry points that may swallow their errors (catalog rows
/// print an empty text): 54001 if any of them ran out of stack.
pub fn checked<T>(f: impl FnOnce() -> T) -> SqlResult<T> {
    guarded(|| Ok(f()))
}

/// Runs a deparse entry point, or code that calls entry points and may swallow their errors:
/// 54001 if any of it ran out of stack (see [`out_of_stack`]). Nested entry points pass the
/// condition up.
pub(crate) fn guarded<T>(f: impl FnOnce() -> SqlResult<T>) -> SqlResult<T> {
    let outer = TOO_DEEP.with(|t| t.replace(false));
    let r = f();
    let deep = TOO_DEEP.with(|t| t.replace(outer || t.get()));
    if deep { Err(pgmem_types::stack::depth_error()) } else { r }
}

fn table_row_type(table: &TableDef) -> Type {
    Type::Composite(crate::catalog_views::rowtype_oid_of(table.oid))
}

/// [`Analyzer::function_path`] for an expression of an object in `schema`; none for an
/// expression that belongs to no schema.
fn function_path(schema: &str) -> Option<Vec<String>> {
    (!schema.is_empty()).then(|| vec![schema.to_owned(), "public".to_owned()])
}

/// An analyzer whose only scope is `table` (unqualified column references, like
/// `deparse_context_for(relname, relid)`).
fn table_analyzer<'a>(catalog: &'a Catalog, table: &TableDef) -> Analyzer<'a> {
    let cols = table.live_columns().map(|(_, c)| ScopeCol::new(&c.name, c.ty.clone(), c.typmod)).collect();
    let rte = Rte { qualifier: table.name.clone(), refname: table.name.clone(), cols, row_type: table_row_type(table), is_value: false };
    Analyzer {
        catalog,
        levels: vec![Level { rtes: vec![rte], names: vec![table.name.clone()], ..Level::default() }],
        display_path: None,
        function_path: function_path(&table.schema),
        root: None,
        function_items: OnceCell::new(),
        param_types: Vec::new(),
        arguments: None,
        keep_unknown: None,
    }
}

/// An expression stored on `table` (an index expression or predicate, a CHECK expression),
/// printed as `pg_get_expr(expr, table)` does: `(price >= (0)::numeric)`.
pub fn deparse_expr(catalog: &Catalog, table: &TableDef, e: &ir::Expr) -> SqlResult<String> {
    guarded(|| {
        let mut a = table_analyzer(catalog, table);
        let n = a.expr(e);
        Ok(expr_text(catalog, &n))
    })
}

/// The same text without line breaks, never in pretty mode (`deparse_expression`, for an error's message).
pub(crate) fn deparse_expr_on_one_line(catalog: &Catalog, table: &TableDef, e: &ir::Expr) -> SqlResult<String> {
    guarded(|| {
        let n = table_analyzer(catalog, table).expr(e);
        Ok(with_pretty(false, || {
            let mut p = Printer::new(false, catalog, None).on_one_line();
            p.expr(&n, false);
            p.buf
        }))
    })
}

/// The type and type modifier (`exprTypmod`) of an expression stored on `table`.
pub(crate) fn expr_type(catalog: &Catalog, table: &TableDef, e: &ir::Expr) -> SqlResult<(Type, i32)> {
    guarded(|| {
        let n = table_analyzer(catalog, table).expr(e);
        Ok((n.ty(), n.typmod()))
    })
}

/// The constant `text` of type `ty` without a type label (`get_const_expr` with `showtype` -1).
pub(crate) fn unlabeled_const(ty: &Type, text: &str) -> String {
    print::const_text(ty, -1, Some(text), -1)
}

/// A boolean expression stored on `table` (CHECK constraints, partial-index predicates):
/// like [`deparse_expr`], with untyped literals resolved as boolean. This is
/// `information_schema.check_constraints.check_clause`.
pub fn deparse_predicate(catalog: &Catalog, table: &TableDef, e: &ir::Expr) -> SqlResult<String> {
    guarded(|| {
        let mut a = table_analyzer(catalog, table);
        let n = a.boolean(e);
        Ok(expr_text(catalog, &n))
    })
}

/// `pg_get_expr(expr, relid, true)`: `text`, an expression this module printed under the current
/// search path (or a list of them, `pg_index.indexprs`), printed again with only the parentheses
/// pretty mode keeps. `None` for a text that is no expression (a partition bound).
pub fn pretty_expr(catalog: &Catalog, table: &TableDef, text: &str) -> SqlResult<Option<String>> {
    let Ok(stmts) = pgmem_parse::parse(&format!("SELECT {text}")) else { return Ok(None) };
    let [ir::Statement::Query(q)] = stmts.as_slice() else { return Ok(None) };
    let ir::SetExpr::Select(s) = &q.body else { return Ok(None) };
    guarded(|| {
        let mut a = table_analyzer(catalog, table);
        // The text names functions as the current path finds them.
        a.function_path = None;
        let mut print = |item: &ir::SelectItem| match item {
            ir::SelectItem::Expr { expr, alias: None } => {
                let n = a.expr(expr);
                Some(with_pretty(true, || expr_text(catalog, &n)))
            }
            _ => None,
        };
        Ok(s.projection.iter().map(&mut print).collect::<Option<Vec<_>>>().map(|items| items.join(", ")))
    })
}

/// A policy's expression on `table`, as `pg_get_expr(polqual, polrelid)` prints it: with the
/// names its relations and functions have now.
pub fn deparse_policy_expr(catalog: &Catalog, table: &TableDef, e: &pgmem_catalog::PolicyExpr) -> SqlResult<String> {
    guarded(|| {
        let mut a = table_analyzer(catalog, table);
        a.display_path = Some(pgmem_types::context::search_path().entries);
        // The expression's own path and pins find its functions.
        a.function_path = None;
        let n = e.in_context(|| a.boolean(&e.expr));
        Ok(expr_text(catalog, &n))
    })
}

/// The range-table name standing for a domain constraint's `VALUE`.
const DOMAIN_VALUE_REF: &str = "\0domain value";

/// The column name of a whole-row reference (`t.*` as a value).
const WHOLE_ROW: &str = "\0*";

/// A domain CHECK expression as `pg_get_constraintdef` prints it inside `CHECK (...)`:
/// `(VALUE > 0)`.
pub fn deparse_domain_check(catalog: &Catalog, schema: &str, base: &pgmem_types::Type, typmod: i32, e: &ir::Expr) -> SqlResult<String> {
    guarded(|| {
        let cols = vec![ScopeCol::new("value", base.clone(), typmod)];
        let rte = Rte { qualifier: String::new(), refname: DOMAIN_VALUE_REF.into(), cols, row_type: Type::Record, is_value: false };
        let mut a = Analyzer {
            catalog,
            levels: vec![Level { rtes: vec![rte], names: vec![], ..Level::default() }],
            display_path: None,
            function_path: function_path(schema),
            root: None,
            function_items: OnceCell::new(),
            param_types: Vec::new(),
            arguments: None,
            keep_unknown: None,
        };
        let n = a.boolean(e);
        Ok(expr_text(catalog, &n))
    })
}

/// The expression coerced to the column's type, as `cookDefault` stores it.
fn column_expr(catalog: &Catalog, table: &TableDef, column: &ColumnDef, e: &ir::Expr) -> Node {
    let n = table_analyzer(catalog, table).expr(e);
    coerce(n, &column.ty, column.typmod, false)
}

/// What the text of a `pg_attrdef.adbin` starts with. No expression starts with a brace.
const COLUMN_EXPR: &str = "{COLUMNEXPR ";

/// `pg_attrdef.adbin` of column `attnum`, whose expression prints as `text`. It names the column
/// because the text alone doesn't show the conversion to the column's type, which decides the
/// parentheses of pretty mode: `1 + 2` for an `int` column, `(1 + 2)` for a `bigint` one.
pub fn column_expr_tree(attnum: usize, text: &str) -> String {
    format!("{COLUMN_EXPR}{attnum} {text}}}")
}

/// The column number and the text of a [`column_expr_tree`].
pub fn parse_column_expr_tree(tree: &str) -> Option<(usize, &str)> {
    let (attnum, text) = tree.strip_prefix(COLUMN_EXPR)?.strip_suffix('}')?.split_once(' ')?;
    Some((attnum.parse().ok()?, text))
}

/// The default or generation expression of column `attnum` of `table`, as
/// `pg_get_expr(adbin, adrelid, true)` prints it. `None` if there is none.
pub fn pretty_column_expr(catalog: &Catalog, table: &TableDef, attnum: usize) -> SqlResult<Option<String>> {
    let Some((_, column)) = table.live_columns().find(|(i, _)| i + 1 == attnum) else { return Ok(None) };
    with_pretty(true, || deparse_column_expr(catalog, table, column))
}

/// The expression `pg_attrdef` lists for a column: its default or its generation expression.
pub fn deparse_column_expr(catalog: &Catalog, table: &TableDef, column: &ColumnDef) -> SqlResult<Option<String>> {
    if column.generated.is_some() { deparse_generated(catalog, table, column) } else { deparse_default(catalog, table, column) }
}

/// A column default as `pg_get_expr(adbin, adrelid)` / `information_schema.columns
/// .column_default` print it (`nextval('users_id_seq'::regclass)`, `'member'::character
/// varying`, `CURRENT_TIMESTAMP`). `None` when Postgres stores no default: no DEFAULT clause,
/// a NULL default (Postgres drops those), or an identity column (its sequence is not a default).
pub fn deparse_default(catalog: &Catalog, table: &TableDef, column: &ColumnDef) -> SqlResult<Option<String>> {
    guarded(|| {
        let Some(e) = column.written_default() else { return Ok(None) };
        let n = column_expr(catalog, table, column, e);
        if matches!(n, Node::Const { value: None, .. }) {
            return Ok(None);
        }
        Ok(Some(expr_text(catalog, &n)))
    })
}

/// What the text of a `pg_proc.proargdefaults` of a user function starts with.
const ARGUMENT_DEFAULTS: &str = "{ARGDEFAULTS ";

/// `pg_proc.proargdefaults` of function `oid`, whose defaults print as `text`. It names the
/// function so that pretty mode can print the defaults again (see [`column_expr_tree`]).
pub fn argument_defaults_tree(oid: u32, text: &str) -> String {
    format!("{ARGUMENT_DEFAULTS}{oid} {text}}}")
}

/// The function's OID and the text of an [`argument_defaults_tree`].
pub fn parse_argument_defaults_tree(tree: &str) -> Option<(u32, &str)> {
    let (oid, text) = tree.strip_prefix(ARGUMENT_DEFAULTS)?.strip_suffix('}')?.split_once(' ')?;
    Some((oid.parse().ok()?, text))
}

/// The default of a parameter of `f` coerced to the parameter's type, as `interpret_function_parameter_list`
/// stores it.
fn argument_default(catalog: &Catalog, f: &FunctionDef, ty: &Type, default: &ir::Expr) -> Node {
    column_expr(catalog, &TableDef::empty(&f.schema, ""), &ColumnDef::new("", ty.clone()), default)
}

/// The default of a parameter of type `ty` of `f`, as `pg_get_function_arguments` prints it: on
/// one line, and never in pretty mode.
pub fn deparse_argument_default(catalog: &Catalog, f: &FunctionDef, ty: &Type, default: &ir::Expr) -> SqlResult<String> {
    guarded(|| {
        let n = argument_default(catalog, f, ty, default);
        Ok(with_pretty(false, || {
            let mut p = Printer::new(false, catalog, None).on_one_line();
            p.expr(&n, false);
            p.buf
        }))
    })
}

/// The defaults of `f`'s parameters, as `pg_get_expr(proargdefaults, 0)` prints them. `None` if
/// it has none.
pub fn deparse_argument_defaults(catalog: &Catalog, f: &FunctionDef) -> SqlResult<Option<String>> {
    guarded(|| {
        let mut p = Printer::new(false, catalog, None);
        let mut any = false;
        for (ty, default) in f.args.iter().filter_map(|a| Some((&a.ty, a.default.as_ref()?))) {
            if any {
                p.buf.push_str(", ");
            }
            p.expr(&argument_default(catalog, f, ty, default), false);
            any = true;
        }
        Ok(any.then_some(p.buf))
    })
}

/// A domain default as `pg_type.typdefault` and `information_schema.domains.domain_default`
/// print it: the expression coerced to the domain's ultimate base type, deparsed under the
/// current search path.
pub fn deparse_domain_default(
    catalog: &Catalog,
    schema: &str,
    base: &pgmem_types::Type,
    typmod: i32,
    default: &ir::Expr,
) -> SqlResult<Option<String>> {
    let empty = TableDef::empty(schema, "");
    let mut col = ColumnDef::new("value", base.base());
    col.typmod = typmod;
    col.default = Some(default.clone());
    deparse_default(catalog, &empty, &col)
}

/// Whether the default of a domain over `base` is a NULL constant, which Postgres stores as no default.
/// A conversion that stays in the expression makes it no constant: one to a length, or to a base that
/// is a domain.
pub fn is_null_domain_default(catalog: &Catalog, base: &pgmem_types::Type, typmod: i32, default: &ir::Expr) -> SqlResult<bool> {
    if matches!(base, pgmem_types::Type::Domain(_)) {
        return Ok(false);
    }
    guarded(|| {
        let mut col = ColumnDef::new("value", base.clone());
        col.typmod = typmod;
        Ok(matches!(column_expr(catalog, &TableDef::empty("", ""), &col, default), Node::Const { value: None, .. }))
    })
}

/// The generation expression of a `GENERATED ALWAYS AS (...) STORED` column, as
/// `pg_get_expr(adbin, adrelid)` and `information_schema.columns.generation_expression` print it.
pub fn deparse_generated(catalog: &Catalog, table: &TableDef, column: &ColumnDef) -> SqlResult<Option<String>> {
    guarded(|| {
        let Some(e) = &column.generated else { return Ok(None) };
        Ok(Some(expr_text(catalog, &column_expr(catalog, table, column, e))))
    })
}

/// A trigger's `WHEN` condition with `NEW` / `OLD` bound to the table's columns, printed
/// with qualified column references as ruleutils does.
pub fn deparse_trigger_when(catalog: &Catalog, table: &TableDef, e: &ir::Expr) -> SqlResult<String> {
    guarded(|| {
        let cols: Vec<ScopeCol> = table.live_columns().map(|(_, c)| ScopeCol::new(&c.name, c.ty.clone(), c.typmod)).collect();
        let rte = |name: &str| Rte {
            qualifier: name.to_owned(),
            refname: name.to_owned(),
            cols: cols.clone(),
            row_type: table_row_type(table),
            is_value: false,
        };
        let mut a = Analyzer {
            catalog,
            levels: vec![Level { rtes: vec![rte("new"), rte("old")], names: vec!["new".to_owned(), "old".to_owned()], ..Level::default() }],
            display_path: None,
            function_path: function_path(&table.schema),
            root: None,
            function_items: OnceCell::new(),
            param_types: Vec::new(),
            arguments: None,
            keep_unknown: None,
        };
        let n = a.boolean(e);
        let mut p = Printer::new(true, catalog, None);
        p.expr(&n, false);
        Ok(p.buf)
    })
}

fn column_list(table: &TableDef, columns: &[usize]) -> String {
    columns.iter().map(|&i| table.columns.get(i).map_or_else(String::new, |c| quote_ident(&c.name))).collect::<Vec<_>>().join(", ")
}

/// ` INCLUDE (b, c)` for the constraint named `name`: the covering columns of the index behind it.
pub fn include_clause(table: &TableDef, name: &str) -> String {
    match table.indexes.iter().find(|i| i.name == name) {
        Some(i) if !i.include.is_empty() => format!(" INCLUDE ({})", column_list(table, &i.include)),
        _ => String::new(),
    }
}

fn fk_action(a: FkAction) -> &'static str {
    match a {
        FkAction::NoAction => "NO ACTION",
        FkAction::Restrict => "RESTRICT",
        FkAction::Cascade => "CASCADE",
        FkAction::SetNull => "SET NULL",
        FkAction::SetDefault => "SET DEFAULT",
    }
}

/// A constraint as `pg_get_constraintdef(oid)` prints it: `CHECK ((price > (0)::numeric))`,
/// `PRIMARY KEY (id)`, `UNIQUE (org_id, name)`, `FOREIGN KEY (user_id) REFERENCES users(id)
/// ON DELETE CASCADE`.
pub fn deparse_constraint(catalog: &Catalog, table: &TableDef, constraint: &Constraint) -> SqlResult<String> {
    guarded(|| {
        Ok(match &constraint.kind {
            ConstraintKind::Check { expr } => format!("CHECK ({})", deparse_predicate(catalog, table, expr)?),
            ConstraintKind::PrimaryKey { columns } => {
                format!("PRIMARY KEY ({}){}", column_list(table, columns), include_clause(table, &constraint.name))
            }
            ConstraintKind::Unique { columns, nulls_not_distinct } => format!(
                "UNIQUE {}({}){}",
                if *nulls_not_distinct { "NULLS NOT DISTINCT " } else { "" },
                column_list(table, columns),
                include_clause(table, &constraint.name)
            ),
            ConstraintKind::Exclude { method, elements, predicate, temporal } => {
                let key = |e: &ir::Expr| -> SqlResult<String> {
                    let mut a = table_analyzer(catalog, table);
                    let n = a.expr(e);
                    let text = expr_text(catalog, &n);
                    Ok(if looks_like_function(&n) || matches!(n, Node::Var { .. }) { text } else { format!("({text})") })
                };
                if let Some(primary) = temporal {
                    let cols = elements.iter().map(|(e, _)| key(e)).collect::<SqlResult<Vec<_>>>()?;
                    let n = cols.len();
                    let list: Vec<String> =
                        cols.into_iter().enumerate().map(|(i, c)| if i + 1 == n { format!("{c} WITHOUT OVERLAPS") } else { c }).collect();
                    let include = include_clause(table, &constraint.name);
                    return Ok(format!("{} ({}){include}", if *primary { "PRIMARY KEY" } else { "UNIQUE" }, list.join(", ")));
                }
                let index = table.indexes.iter().find(|i| i.name == constraint.name);
                let item = |(k, (e, op)): (usize, &(ir::Expr, String))| {
                    let class = index.and_then(|i| shown_class(catalog, i, k)).map(|c| format!(" {c}")).unwrap_or_default();
                    Ok(format!("{}{class} WITH {op}", key(e)?))
                };
                let items = elements.iter().enumerate().map(item).collect::<SqlResult<Vec<_>>>()?;
                let mut s = format!("EXCLUDE USING {method} ({}){}", items.join(", "), include_clause(table, &constraint.name));
                if let Some(i) = index
                    && !i.reloptions.is_empty()
                {
                    s.push_str(&format!(" WITH ({})", crate::reloptions::flatten(&i.reloptions)));
                }
                if let Some(p) = predicate {
                    s.push_str(&format!(" WHERE ({})", deparse_predicate(catalog, table, p)?));
                }
                s
            }
            ConstraintKind::ForeignKey {
                columns, ref_table, ref_columns, on_delete, on_update, match_full, delete_set_columns, ..
            } => {
                let ref_cols = match catalog.table_q(ref_table) {
                    Some(t) if *ref_table != table.qualified() => column_list(t, ref_columns),
                    _ => column_list(table, ref_columns),
                };
                let target = relation_name(catalog, &ref_table.schema, &ref_table.name);
                let mut s = format!("FOREIGN KEY ({}) REFERENCES {target}({ref_cols})", column_list(table, columns));
                if *match_full {
                    s.push_str(" MATCH FULL");
                }
                if *on_update != FkAction::NoAction {
                    s.push_str(&format!(" ON UPDATE {}", fk_action(*on_update)));
                }
                if *on_delete != FkAction::NoAction {
                    s.push_str(&format!(" ON DELETE {}", fk_action(*on_delete)));
                    if !delete_set_columns.is_empty() {
                        s.push_str(&format!(" ({})", column_list(table, delete_set_columns)));
                    }
                }
                s
            }
        })
    })
}

/// The operator class of key `k` of `index`, when it is not the default one.
fn shown_class(catalog: &Catalog, index: &IndexDef, k: usize) -> Option<String> {
    let class = index.opclasses.get(k).filter(|o| o.shown.is_some())?;
    Some(crate::opclass::class_named(catalog, class.oid)?.shown())
}

/// One index key as `pg_get_indexdef` prints it: a column by name, a function call as is, any
/// other expression in parentheses.
fn index_key_text(catalog: &Catalog, table: &TableDef, index: &IndexDef, k: usize) -> SqlResult<Option<String>> {
    if index.exprs.is_empty() {
        return Ok(index.columns.get(k).map(|&c| column_list(table, &[c])));
    }
    let Some(e) = index.exprs.get(k) else { return Ok(None) };
    let mut a = table_analyzer(catalog, table);
    let n = a.expr(e);
    let text = expr_text(catalog, &n);
    Ok(Some(if looks_like_function(&n) || matches!(n, Node::Var { .. }) { text } else { format!("({text})") }))
}

/// `pg_get_indexdef(oid, column, pretty)` for `column > 0`: just that key (or `INCLUDE` column),
/// without its collation, operator class or order; empty when the index has no such column.
pub fn deparse_index_column(catalog: &Catalog, table: &TableDef, index: &IndexDef, column: usize) -> SqlResult<String> {
    guarded(|| {
        let k = column - 1;
        let key = match index_key_text(catalog, table, index, k)? {
            Some(key) => key,
            None => index.include.get(k - index.key_count()).map(|&c| column_list(table, &[c])).unwrap_or_default(),
        };
        Ok(key)
    })
}

/// An index as `pg_get_indexdef(oid)` prints it:
/// `CREATE UNIQUE INDEX users_email_key ON public.users USING btree (lower((email)::text)) WHERE (deleted_at IS NULL)`.
pub fn deparse_index(catalog: &Catalog, table: &TableDef, index: &IndexDef) -> SqlResult<String> {
    guarded(|| {
        let mut keys = Vec::new();
        for k in 0..index.key_count() {
            let mut key = index_key_text(catalog, table, index, k)?.unwrap_or_default();
            let options = index.key_options.get(k);
            if let Some(name) = options.filter(|o| o.shown_collation).and_then(|o| crate::collation::display(catalog, o.collation)) {
                key.push_str(&format!(" COLLATE {name}"));
            }
            if let Some(class) = shown_class(catalog, index, k) {
                key.push(' ');
                key.push_str(&class);
            }
            // Only a non-default NULLS order is printed: FIRST for an ascending key, LAST for a
            // descending one.
            if let Some(o) = options {
                if o.desc {
                    key.push_str(" DESC");
                }
                if o.nulls_first != o.desc {
                    key.push_str(if o.nulls_first { " NULLS FIRST" } else { " NULLS LAST" });
                }
            }
            keys.push(key);
        }
        let mut s = format!(
            "CREATE {}INDEX {} ON {}{}.{} USING {} ({})",
            if index.unique { "UNIQUE " } else { "" },
            quote_ident(&index.name),
            if catalog.is_partitioned(table.oid) { "ONLY " } else { "" },
            quote_ident(&table.schema),
            quote_ident(&table.name),
            index.method,
            keys.join(", ")
        );
        if !index.include.is_empty() {
            s.push_str(&format!(" INCLUDE ({})", index.include.iter().map(|&i| column_list(table, &[i])).collect::<Vec<_>>().join(", ")));
        }
        if index.nulls_not_distinct {
            s.push_str(" NULLS NOT DISTINCT");
        }
        if !index.reloptions.is_empty() {
            s.push_str(&format!(" WITH ({})", crate::reloptions::flatten(&index.reloptions)));
        }
        if let Some(p) = &index.predicate {
            s.push_str(&format!(" WHERE {}", deparse_predicate(catalog, table, p)?));
        }
        Ok(s)
    })
}

/// A view's query as `pg_get_viewdef(oid)` / `pg_views.definition` /
/// `information_schema.views.view_definition` print it: pretty format, with the leading
/// space and the trailing semicolon (`" SELECT id,\n    title\n   FROM books;"`).
/// ruleutils' `generate_relation_name`: the name alone when the search path finds this
/// relation by it, else schema-qualified.
pub fn relation_name(catalog: &Catalog, schema: &str, name: &str) -> String {
    if crate::reg::relation_visible(catalog, schema, name) {
        quote_ident(name)
    } else {
        format!("{}.{}", quote_ident(schema), quote_ident(name))
    }
}

pub fn deparse_view(catalog: &Catalog, view: &ViewDef) -> SqlResult<String> {
    deparse_view_query(catalog, &view.query, &view.columns, &view.context)
}

/// A materialized view's query as `pg_get_viewdef` prints it; `None` for other tables.
pub fn deparse_matview(catalog: &Catalog, table: &TableDef) -> Option<SqlResult<String>> {
    let mv = table.matview.as_ref()?;
    let columns: Vec<String> = table.live_columns().map(|(_, c)| c.name.clone()).collect();
    Some(deparse_view_query(catalog, &mv.query, &columns, &mv.context))
}

fn deparse_view_query<'a>(catalog: &'a Catalog, query: &'a ir::Query, columns: &[String], context: &QueryContext) -> SqlResult<String> {
    guarded(|| {
        let q = analyze_view_query(catalog, query, context, &[]);
        let mut p = Printer::new(q.varprefix, catalog, Some(&context.search_path));
        context.printing(|| p.query_def(&q, Some(columns), true, 0));
        p.buf.push(';');
        Ok(p.buf)
    })
}

/// `transitions`, the transition tables that `query` may read, are names around it, as its WITH queries are in it.
fn analyze_view_query<'a>(
    catalog: &'a Catalog,
    query: &'a ir::Query,
    context: &QueryContext,
    transitions: &[TransitionTable],
) -> query::Query {
    let scope = |t: &TransitionTable| CteScope {
        name: t.name().to_owned(),
        cols: t.columns().map(|(name, ty, typmod)| ScopeCol::new(name, ty.clone(), typmod)).collect(),
    };
    // A view's query has no level around it.
    let levels = match transitions {
        [] => Vec::new(),
        some => vec![Level { ctes: some.iter().map(scope).collect(), ..Level::default() }],
    };
    let mut a = Analyzer {
        catalog,
        levels,
        display_path: Some(pgmem_types::context::search_path().entries),
        function_path: None,
        root: Some(query),
        function_items: OnceCell::new(),
        param_types: Vec::new(),
        arguments: None,
        keep_unknown: None,
    };
    context.enter(|| a.query(query, false))
}

/// The types and type modifiers of the columns of a view's query, by PostgreSQL's `exprTypmod`: the
/// binder forgets the modifiers of casts, subqueries and set operations. Empty if it nests too deep.
pub(crate) fn view_column_types(
    catalog: &Catalog,
    query: &ir::Query,
    context: &QueryContext,
    transitions: &[TransitionTable],
) -> Vec<(Type, i32)> {
    let q = guarded(|| Ok(analyze_view_query(catalog, query, context, transitions)));
    q.map(|q| q.columns.into_iter().map(|c| (c.ty, c.typmod)).collect()).unwrap_or_default()
}

/// The SQL-standard body of `function` as `pg_get_function_sqlbody` prints it:
/// `RETURN (a + 1)`, or `BEGIN ATOMIC`, a statement a line and `END`.
pub fn deparse_sql_body(catalog: &Catalog, function: &FunctionDef, body: &SqlBody) -> SqlResult<String> {
    guarded(|| {
        let (arguments, param_types) = crate::functions::standard_arguments(function);
        let named = function.args.iter().any(|a| a.name.is_some()) || matches!(function.ret, FuncReturn::Table(_));
        // Once any argument has a name, PostgreSQL prints an unnamed one as an empty one.
        let names = function.args.iter().filter(|_| named).map(|a| a.name.as_deref().unwrap_or_default()).collect();
        let mut a = Analyzer {
            catalog,
            levels: Vec::new(),
            display_path: Some(pgmem_types::context::search_path().entries),
            function_path: None,
            root: None,
            function_items: OnceCell::new(),
            param_types,
            arguments: Some(std::rc::Rc::clone(&arguments)),
            keep_unknown: None,
        };
        let names = FunctionNames { name: &function.name, arguments: names };
        let mut p = Printer::for_body(catalog, &body.search_path, names, !body.is_return);
        let analyzed = |f: &mut dyn FnMut() -> Query| {
            crate::bind::in_body(Some(std::rc::Rc::clone(&arguments)), || pgmem_types::context::with_search_path(&body.search_path, f))
        };
        if let (true, [ir::Statement::Query(q)]) = (body.is_return, body.statements.as_slice()) {
            if let query::Body::Select(s) = analyzed(&mut || a.query(q, true)).body
                && let [target] = s.targets.as_slice()
            {
                p.buf.push_str("RETURN ");
                p.expr(&target.expr, true);
            }
            return Ok(p.buf);
        }
        p.buf.push_str("BEGIN ATOMIC\n");
        for s in &body.statements {
            let q = analyzed(&mut || match s {
                ir::Statement::Query(q) => a.query(q, true),
                other => a.dml(other),
            });
            p.query_def(&q, None, false, 1);
            p.buf.push_str(";\n");
        }
        p.buf.push_str("END");
        Ok(p.buf)
    })
}
