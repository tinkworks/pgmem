//! DDL lowering: CREATE TABLE / VIEW / INDEX / SEQUENCE, ALTER TABLE.

use crate::expr::{lower_expr, lower_type};
use crate::query::{lower_order_by_expr, lower_query};
use crate::{ident, object_name, unsupported};
use pgmem_ir::{
    AlterTable, AlterTableAction, ColumnConstraint, ColumnConstraintKind, ColumnDef, ConstraintTiming, CreateIndex, CreateSequence,
    CreateTable, CreateView, ForeignKeyRef, ReferentialAction, TableConstraint, TableConstraintKind,
};
use pgmem_types::{SqlError, SqlResult, code};
use sqlparser::ast as sq;
use sqlparser::ast::Spanned;

fn referential(a: Option<sq::ReferentialAction>) -> ReferentialAction {
    match a {
        None | Some(sq::ReferentialAction::NoAction) => ReferentialAction::NoAction,
        Some(sq::ReferentialAction::Restrict) => ReferentialAction::Restrict,
        Some(sq::ReferentialAction::Cascade) => ReferentialAction::Cascade,
        Some(sq::ReferentialAction::SetNull) => ReferentialAction::SetNull,
        Some(sq::ReferentialAction::SetDefault) => ReferentialAction::SetDefault,
    }
}

/// The column list of an `ON DELETE SET NULL / SET DEFAULT (cols)` the rewrite recorded (in
/// statement order).
fn delete_set_columns(action: ReferentialAction) -> Vec<String> {
    if matches!(action, ReferentialAction::SetNull | ReferentialAction::SetDefault) { crate::take_fk_set_columns() } else { Vec::new() }
}

fn index_column_names(cols: &[sq::IndexColumn]) -> SqlResult<Vec<String>> {
    // Postgres points at the constraint (not the column) when a key names an unknown column.
    let element = cols.first().and_then(|c| crate::element_start(c.span().start, 1));
    cols.iter()
        .map(|c| match &c.column.expr {
            sq::Expr::Identifier(i) => {
                if let Some(at) = element {
                    crate::note_ref(pgmem_types::ErrorRef::Target(ident(i)), at);
                }
                Ok(ident(i))
            }
            other => Err(crate::key_columns_error(other.span().start).unwrap_or_else(|| unsupported("an expression in a key constraint"))),
        })
        .collect()
}

/// `[NOT] DEFERRABLE [INITIALLY DEFERRED | IMMEDIATE]`, with Postgres' grammar checks.
fn timing(c: Option<&sq::ConstraintCharacteristics>, what: &str) -> SqlResult<ConstraintTiming> {
    let Some(c) = c else { return Ok(ConstraintTiming::default()) };
    let initially_deferred = matches!(c.initially, Some(sq::DeferrableInitial::Deferred));
    let deferrable = c.deferrable.unwrap_or(initially_deferred);
    if initially_deferred && !deferrable {
        return Err(SqlError::syntax("constraint declared INITIALLY DEFERRED must be DEFERRABLE"));
    }
    if deferrable && what == "CHECK" {
        return Err(SqlError::feature_not_supported("CHECK constraints cannot be marked DEFERRABLE"));
    }
    Ok(ConstraintTiming { deferrable, initially_deferred, not_valid: false, no_inherit: false })
}

/// `untyped`: the column has no type (a column option of `PARTITION OF`), lowered to an empty type name.
fn lower_column_def(c: sq::ColumnDef, untyped: bool) -> SqlResult<ColumnDef> {
    let mut constraints = Vec::new();
    for opt in c.options {
        let name = opt.name.as_ref().map(ident);
        let kind = match opt.option {
            sq::ColumnOption::Null => ColumnConstraintKind::Null,
            sq::ColumnOption::NotNull => ColumnConstraintKind::NotNull,
            sq::ColumnOption::Default(e) => ColumnConstraintKind::Default(crate::in_clause("DEFAULT expressions", || lower_expr(e))?),
            sq::ColumnOption::PrimaryKey(pk) => {
                let name = name.clone().or_else(|| pk.name.as_ref().map(ident));
                let timing = timing(pk.characteristics.as_ref(), "PRIMARY KEY")?;
                let reloptions = crate::relopts::take('p', &[ident(&c.name)]);
                constraints.push(ColumnConstraint { name, kind: ColumnConstraintKind::PrimaryKey, timing, reloptions });
                continue;
            }
            sq::ColumnOption::Unique(u) => {
                let name = name.clone().or_else(|| u.name.as_ref().map(ident));
                let nulls_not_distinct = matches!(u.nulls_distinct, sq::NullsDistinctOption::NotDistinct);
                let timing = timing(u.characteristics.as_ref(), "UNIQUE")?;
                let reloptions = crate::relopts::take('u', &[ident(&c.name)]);
                constraints.push(ColumnConstraint { name, kind: ColumnConstraintKind::Unique { nulls_not_distinct }, timing, reloptions });
                continue;
            }
            sq::ColumnOption::ForeignKey(fk) => {
                let name = name.clone().or_else(|| fk.name.as_ref().map(ident));
                let on_delete = referential(fk.on_delete);
                let r = ForeignKeyRef {
                    table: object_name(&fk.foreign_table)?,
                    columns: fk.referred_columns.iter().map(ident).collect(),
                    on_delete,
                    on_update: referential(fk.on_update),
                    match_full: matches!(fk.match_kind, Some(sq::ConstraintReferenceMatchKind::Full)),
                    delete_set_columns: delete_set_columns(on_delete),
                };
                let timing = timing(fk.characteristics.as_ref(), "FOREIGN KEY")?;
                constraints.push(ColumnConstraint { name, kind: ColumnConstraintKind::References(r), timing, reloptions: Vec::new() });
                continue;
            }
            sq::ColumnOption::Check(chk) => {
                let name = name.clone().or_else(|| chk.name.as_ref().map(ident));
                constraints.push(ColumnConstraint {
                    name,
                    kind: ColumnConstraintKind::Check(crate::in_clause("check constraints", || lower_expr(*chk.expr))?),
                    timing: ConstraintTiming { no_inherit: chk.no_inherit, ..ConstraintTiming::default() },
                    reloptions: Vec::new(),
                });
                continue;
            }
            sq::ColumnOption::Generated { generated_as, generation_expr, sequence_options, .. } => match generation_expr {
                Some(e) => {
                    let e = lower_expr(e)?;
                    let (expr, kind) = match e {
                        pgmem_ir::Expr::Function(f)
                            if f.name.0.len() == 1
                                && f.name.base() == "__pgmem_virtual"
                                && f.args.len() == 1
                                && !f.star
                                && !f.distinct
                                && f.filter.is_none()
                                && f.over.is_none() =>
                        {
                            let mut f = *f;
                            (f.args.remove(0), pgmem_ir::GeneratedKind::Virtual)
                        }
                        other => (other, pgmem_ir::GeneratedKind::Stored),
                    };
                    ColumnConstraintKind::Generated { expr, kind }
                }
                None => ColumnConstraintKind::Identity {
                    always: matches!(generated_as, sq::GeneratedAs::Always),
                    options: lower_sequence_options(sequence_options.as_deref().unwrap_or_default())?,
                },
            },
            sq::ColumnOption::Identity(_) => ColumnConstraintKind::Identity { always: false, options: Default::default() },
            sq::ColumnOption::Collation(n) => {
                let collation = object_name(&n)?;
                let at = crate::name_start(&n).and_then(crate::token_before);
                crate::note_part("collate", &(&ident(&c.name), &collation), at);
                ColumnConstraintKind::Collate(collation)
            }
            sq::ColumnOption::Comment(text) => {
                if text == "__pgmem_not_null_no_inherit" {
                    if let Some(c) = constraints.iter_mut().rev().find(|c| matches!(c.kind, ColumnConstraintKind::NotNull)) {
                        c.timing.no_inherit = true;
                    }
                    continue;
                }
                if let Some(v) = text.strip_prefix("__pgmem_storage:") {
                    ColumnConstraintKind::Storage(v.to_owned())
                } else if let Some(v) = text.strip_prefix("__pgmem_compression:") {
                    ColumnConstraintKind::Compression(v.to_owned())
                } else {
                    continue;
                }
            }
            other => return Err(unsupported(&format!("column option {other}"))),
        };
        constraints.push(ColumnConstraint { name, kind, timing: ConstraintTiming::default(), reloptions: Vec::new() });
    }
    let ty = if untyped && matches!(c.data_type, sq::DataType::Unspecified) {
        pgmem_ir::TypeName::simple("")
    } else {
        lower_type(&c.data_type)?
    };
    Ok(ColumnDef { name: ident(&c.name), ty, constraints })
}

/// The column of a rewritten table-level `NOT NULL column` constraint:
/// `CHECK (__pgmem_not_null(column))`.
fn not_null_marker(e: &sq::Expr) -> Option<String> {
    let sq::Expr::Function(f) = e else { return None };
    let name = f.name.0.last()?.as_ident()?;
    if name.quote_style.is_some() || ident(name) != "__pgmem_not_null" {
        return None;
    }
    let sq::FunctionArguments::List(list) = &f.args else { return None };
    let [sq::FunctionArg::Unnamed(sq::FunctionArgExpr::Expr(sq::Expr::Identifier(col)))] = list.args.as_slice() else { return None };
    Some(ident(col))
}

fn lower_table_constraint(c: sq::TableConstraint) -> SqlResult<TableConstraint> {
    Ok(match c {
        sq::TableConstraint::PrimaryKey(pk) => {
            let columns = index_column_names(&pk.columns)?;
            let reloptions = crate::relopts::take('p', &columns);
            TableConstraint {
                name: pk.name.as_ref().map(ident),
                reloptions,
                include: pk.include.iter().map(ident).collect(),
                kind: {
                    if crate::take_temporal_key(&columns) {
                        TableConstraintKind::Temporal { primary: true, columns }
                    } else {
                        TableConstraintKind::PrimaryKey(columns)
                    }
                },
                timing: timing(pk.characteristics.as_ref(), "PRIMARY KEY")?,
            }
        }
        sq::TableConstraint::Unique(u) => {
            let columns = index_column_names(&u.columns)?;
            let reloptions = crate::relopts::take('u', &columns);
            TableConstraint {
                name: u.name.as_ref().map(ident),
                reloptions,
                include: u.include.iter().map(ident).collect(),
                kind: {
                    if crate::take_temporal_key(&columns) {
                        TableConstraintKind::Temporal { primary: false, columns }
                    } else {
                        TableConstraintKind::Unique {
                            columns,
                            nulls_not_distinct: matches!(u.nulls_distinct, sq::NullsDistinctOption::NotDistinct),
                        }
                    }
                },
                timing: timing(u.characteristics.as_ref(), "UNIQUE")?,
            }
        }
        sq::TableConstraint::PrimaryKeyUsingIndex(u) => TableConstraint {
            name: u.name.as_ref().map(ident),
            kind: TableConstraintKind::UsingIndex { primary: true, index: ident(&u.index_name) },
            timing: timing(u.characteristics.as_ref(), "PRIMARY KEY")?,
            reloptions: Vec::new(),
            include: Vec::new(),
        },
        sq::TableConstraint::UniqueUsingIndex(u) => TableConstraint {
            name: u.name.as_ref().map(ident),
            kind: TableConstraintKind::UsingIndex { primary: false, index: ident(&u.index_name) },
            timing: timing(u.characteristics.as_ref(), "UNIQUE")?,
            reloptions: Vec::new(),
            include: Vec::new(),
        },
        sq::TableConstraint::Exclude(x) => TableConstraint {
            name: x.name.as_ref().map(ident),
            kind: TableConstraintKind::Exclude {
                method: x.index_method.as_ref().map(ident),
                opclasses: x
                    .elements
                    .iter()
                    .map(|e| e.column.operator_class.as_ref().map(object_name).transpose())
                    .collect::<SqlResult<Vec<_>>>()?,
                elements: x
                    .elements
                    .into_iter()
                    .map(|e| Ok((lower_expr(e.column.column.expr)?, e.operator.to_string())))
                    .collect::<SqlResult<Vec<_>>>()?,
                predicate: x.where_clause.map(|w| lower_expr(*w)).transpose()?,
            },
            timing: timing(x.characteristics.as_ref(), "EXCLUDE")?,
            reloptions: crate::relopts::take('x', &[]),
            include: x.include.iter().map(ident).collect(),
        },
        sq::TableConstraint::Check(chk) => {
            if let Some(column) = not_null_marker(&chk.expr) {
                TableConstraint {
                    name: chk.name.as_ref().map(ident),
                    kind: TableConstraintKind::NotNull(column),
                    timing: ConstraintTiming { no_inherit: chk.no_inherit, ..ConstraintTiming::default() },
                    reloptions: Vec::new(),
                    include: Vec::new(),
                }
            } else {
                TableConstraint {
                    name: chk.name.as_ref().map(ident),
                    kind: TableConstraintKind::Check(crate::in_clause("check constraints", || lower_expr(*chk.expr))?),
                    timing: ConstraintTiming { no_inherit: chk.no_inherit, ..ConstraintTiming::default() },
                    reloptions: Vec::new(),
                    include: Vec::new(),
                }
            }
        }
        sq::TableConstraint::ForeignKey(fk) => TableConstraint {
            name: fk.name.as_ref().map(ident),
            kind: TableConstraintKind::ForeignKey {
                columns: fk.columns.iter().map(ident).collect(),
                references: ForeignKeyRef {
                    table: object_name(&fk.foreign_table)?,
                    columns: fk.referred_columns.iter().map(ident).collect(),
                    on_delete: referential(fk.on_delete),
                    on_update: referential(fk.on_update),
                    match_full: matches!(fk.match_kind, Some(sq::ConstraintReferenceMatchKind::Full)),
                    delete_set_columns: delete_set_columns(referential(fk.on_delete)),
                },
            },
            timing: timing(fk.characteristics.as_ref(), "FOREIGN KEY")?,
            reloptions: Vec::new(),
            include: Vec::new(),
        },
        _ => return Err(unsupported("this table constraint")),
    })
}

pub(crate) fn lower_create_table(ct: sq::CreateTable) -> SqlResult<CreateTable> {
    if ct.clone.is_some() {
        return Err(unsupported("CREATE TABLE ... CLONE"));
    }
    if ct.inherits.is_some() && (ct.partition_of.is_some() || ct.query.is_some()) {
        return Err(SqlError::syntax("syntax error at or near \"INHERITS\""));
    }
    let name = object_name(&ct.name)?;
    if ct.temporary
        && ct.query.is_none()
        && let Some(at) = crate::name_start(&ct.name)
    {
        crate::note_ref(pgmem_types::ErrorRef::TemporaryTable, at);
    }
    // `OF type` arrives as a partition of a marked parent (see `rewrite_typed_table`).
    let typed = match &ct.partition_of {
        Some(sq::ObjectName(parts)) => match parts.split_first() {
            Some((sq::ObjectNamePart::Identifier(first), rest)) if first.value == crate::OF_TYPE_MARKER => {
                Some(of_type(&sq::ObjectName(rest.to_vec()))?)
            }
            _ => None,
        },
        None => None,
    };
    let untyped_columns = ct.partition_of.is_some();
    let mut options = pgmem_ir::CreateTableOptions {
        with_data: ct.with_data.is_none_or(|w| w.data),
        unlogged: ct.unlogged,
        on_commit: match ct.on_commit {
            Some(sq::OnCommit::DeleteRows) => pgmem_ir::OnCommit::DeleteRows,
            Some(sq::OnCommit::Drop) => pgmem_ir::OnCommit::Drop,
            _ => pgmem_ir::OnCommit::PreserveRows,
        },
        likes: Vec::new(),
        column_names: crate::take_ctas_columns(name.base()),
        partition_by: ct.partition_by.map(|e| partition_spec(*e)).transpose()?,
        reloptions: with_options(&ct.table_options)?,
        partition_of: match (&ct.partition_of, ct.for_values) {
            _ if typed.is_some() => None,
            (Some(parent), Some(bound)) => Some((object_name(parent)?, partition_bound(bound)?)),
            (Some(_), None) => return Err(SqlError::syntax("syntax error at end of input")),
            _ => None,
        },
        of_type: typed,
        inherits: ct.inherits.iter().flatten().map(object_name).collect::<SqlResult<Vec<_>>>()?,
    };
    if let Some(sq::CreateTableLikeKind::Parenthesized(l) | sq::CreateTableLikeKind::Plain(l)) = &ct.like {
        let defaults = matches!(l.defaults, Some(sq::CreateTableLikeDefaults::Including));
        options.likes.push(pgmem_ir::LikeClause { position: 0, table: object_name(&l.name)?, defaults, ..Default::default() });
    }
    // `LIKE` elements among columns arrive as marker columns (see `rewrite_like`).
    let mut columns = Vec::new();
    for c in ct.columns {
        if let Some(spec) = c.name.value.strip_prefix(crate::LIKE_MARKER) {
            options.likes.push(like_clause(spec, columns.len())?);
        } else {
            columns.push(lower_column_def(c, untyped_columns)?);
        }
    }
    if ct.on_commit.is_some() && !ct.temporary {
        return Err(SqlError::new(code::INVALID_TABLE_DEFINITION, "ON COMMIT can only be used on temporary tables"));
    }
    Ok(CreateTable {
        name,
        if_not_exists: ct.if_not_exists,
        temporary: ct.temporary,
        columns,
        constraints: ct.constraints.into_iter().map(lower_table_constraint).collect::<SqlResult<Vec<_>>>()?,
        as_query: ct.query.map(|q| lower_query(*q).map(Box::new)).transpose()?,
        options,
    })
}

/// The type `[NOT] OF` names.
pub(crate) fn of_type(name: &sq::ObjectName) -> SqlResult<pgmem_ir::TypeName> {
    let lowered = object_name(name)?;
    crate::note_name(pgmem_types::ErrorRef::Type, name, &lowered);
    Ok(pgmem_ir::TypeName { schema: lowered.schema().map(str::to_owned), ..pgmem_ir::TypeName::simple(lowered.base()) })
}

/// A `LIKE` element: "source [INCLUDING | EXCLUDING option] ..." as the rewrite recorded it.
fn like_clause(spec: &str, position: usize) -> SqlResult<pgmem_ir::LikeClause> {
    let mut words = spec.split_whitespace();
    let table = words.next().unwrap_or_default();
    let name = pgmem_ir::ObjectName(table.split('.').map(str::to_owned).collect());
    let mut like = pgmem_ir::LikeClause { position, table: name, ..Default::default() };
    let words: Vec<String> = words.map(str::to_ascii_uppercase).collect();
    for pair in words.chunks(2) {
        let [mode, what] = pair else { return Err(SqlError::syntax("syntax error at end of input")) };
        let on = mode == "INCLUDING";
        match what.as_str() {
            "DEFAULTS" => like.defaults = on,
            "CONSTRAINTS" => like.constraints = on,
            "INDEXES" => like.indexes = on,
            "IDENTITY" => like.identity = on,
            "GENERATED" => like.generated = on,
            "COMMENTS" => like.comments = on,
            "ALL" => {
                like.defaults = on;
                like.constraints = on;
                like.indexes = on;
                like.identity = on;
                like.generated = on;
                like.comments = on;
                like.storage = on;
                like.compression = on;
                like.statistics = on;
            }
            "STORAGE" => like.storage = on,
            "COMPRESSION" => like.compression = on,
            "STATISTICS" => like.statistics = on,
            other => return Err(SqlError::syntax(format!("syntax error at or near \"{other}\""))),
        }
    }
    Ok(like)
}

pub(crate) fn lower_create_view(cv: sq::CreateView) -> SqlResult<CreateView> {
    if cv.temporary && cv.materialized {
        return Err(SqlError::syntax("syntax error at or near \"MATERIALIZED\""));
    }
    let name = object_name(&cv.name)?;
    let (check_option, check_local, with_data) = crate::take_view_options(name.base());
    Ok(CreateView {
        check_option,
        check_local,
        reloptions: with_options(&cv.options)?,
        with_data,
        name,
        temporary: cv.temporary,
        or_replace: cv.or_replace,
        columns: cv.columns.iter().map(|c| ident(&c.name)).collect(),
        query: Box::new(lower_query(*cv.query)?),
        materialized: cv.materialized,
    })
}

pub(crate) fn lower_create_index(ci: sq::CreateIndex) -> SqlResult<CreateIndex> {
    let opclasses = ci.columns.iter().map(|c| c.operator_class.as_ref().map(object_name).transpose()).collect::<SqlResult<Vec<_>>>()?;
    let include = ci.include.iter().map(ident).collect();
    Ok(CreateIndex {
        opclasses,
        include,
        name: ci.name.as_ref().map(|n| object_name(n).map(|o| o.base().to_owned())).transpose()?,
        table: object_name(&ci.table_name)?,
        columns: ci.columns.into_iter().map(|c| lower_order_by_expr(c.column)).collect::<SqlResult<Vec<_>>>()?,
        unique: ci.unique,
        if_not_exists: ci.if_not_exists,
        concurrently: ci.concurrently,
        predicate: ci.predicate.map(lower_expr).transpose()?,
        nulls_not_distinct: ci.nulls_distinct == Some(false),
        reloptions: ci.with.iter().map(index_rel_option).collect::<SqlResult<Vec<_>>>()?,
        method: ci.using.map(|u| match u {
            sq::IndexType::Custom(i) => ident(&i),
            other => other.to_string().to_lowercase(),
        }),
        only: crate::take_index_only(),
    })
}

fn const_i64(e: &sq::Expr) -> SqlResult<i64> {
    match e {
        sq::Expr::Value(v) => match &v.value {
            sq::Value::Number(n, _) => n.parse().map_err(|_| SqlError::syntax(format!("invalid sequence option {n}"))),
            _ => Err(SqlError::syntax("sequence options must be integers")),
        },
        sq::Expr::UnaryOp { op: sq::UnaryOperator::Minus, expr } => const_i64(expr).map(|n| -n),
        _ => Err(SqlError::syntax("sequence options must be integers")),
    }
}

pub(crate) fn lower_create_sequence(
    name: &sq::ObjectName,
    temporary: bool,
    if_not_exists: bool,
    opts: &[sq::SequenceOptions],
) -> SqlResult<CreateSequence> {
    Ok(CreateSequence { name: object_name(name)?, temporary, if_not_exists, options: lower_sequence_options(opts)? })
}

pub(crate) fn lower_sequence_options(opts: &[sq::SequenceOptions]) -> SqlResult<pgmem_ir::SequenceOptions> {
    let mut out = pgmem_ir::SequenceOptions::default();
    for o in opts {
        match o {
            sq::SequenceOptions::DataType(t) => out.data_type = Some(lower_type(t)?),
            sq::SequenceOptions::StartWith(e, _) => out.start = Some(const_i64(e)?),
            sq::SequenceOptions::IncrementBy(e, _) => out.increment = Some(const_i64(e)?),
            sq::SequenceOptions::MinValue(e) => out.min = Some(e.as_ref().map(const_i64).transpose()?),
            sq::SequenceOptions::MaxValue(e) => out.max = Some(e.as_ref().map(const_i64).transpose()?),
            sq::SequenceOptions::Cache(e) => out.cache = Some(const_i64(e)?),
            sq::SequenceOptions::Cycle(no) => out.cycle = Some(!no),
            sq::SequenceOptions::OwnedBy(name) => out.owned_by = Some(name.as_ref().map(object_name).transpose()?),
        }
    }
    Ok(out)
}

/// `ENABLE / DISABLE TRIGGER {name | ALL | USER}`; `ENABLE REPLICA / ALWAYS` takes a name only.
fn trigger_toggle(name: &sq::Ident, mode: char) -> SqlResult<AlterTableAction> {
    let n = ident(name);
    let all = name.quote_style.is_none() && (n == "all" || n == "user");
    if all && matches!(mode, 'R' | 'A') {
        return Err(SqlError::syntax(format!("syntax error at or near \"{}\"", name.value)));
    }
    Ok(AlterTableAction::EnableTrigger { internal: all && n == "all", name: (!all).then_some(n), mode })
}

/// `ENABLE / DISABLE RULE name`: a rule name is a `ColId`, so not a bare `ALL` or `USER`.
fn rule_toggle(name: &sq::Ident, mode: char) -> SqlResult<AlterTableAction> {
    let n = ident(name);
    if name.quote_style.is_none() && (n == "all" || n == "user") {
        return Err(SqlError::syntax(format!("syntax error at or near \"{}\"", name.value)));
    }
    Ok(AlterTableAction::EnableRule { name: n, mode })
}

/// `PARTITION BY RANGE (a, (expr))` arrives as the function call `RANGE(a, (expr))`.
fn partition_spec(e: sq::Expr) -> SqlResult<pgmem_ir::PartitionSpec> {
    let bad = || SqlError::syntax("syntax error at or near \"PARTITION\"");
    let sq::Expr::Function(f) = e else { return Err(bad()) };
    let strategy = object_name(&f.name)?.base().to_ascii_lowercase();
    if !matches!(strategy.as_str(), "range" | "list" | "hash") {
        return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized partitioning strategy \"{strategy}\"")));
    }
    let sq::FunctionArguments::List(list) = f.args else { return Err(bad()) };
    let mut keys = Vec::new();
    for a in list.args {
        match a {
            sq::FunctionArg::Unnamed(sq::FunctionArgExpr::Expr(e)) => keys.push(lower_expr(e)?),
            _ => return Err(bad()),
        }
    }
    Ok(pgmem_ir::PartitionSpec { strategy, keys })
}

fn range_datum(v: sq::PartitionBoundValue) -> SqlResult<pgmem_ir::RangeBoundSpec> {
    Ok(match v {
        sq::PartitionBoundValue::MinValue => pgmem_ir::RangeBoundSpec::MinValue,
        sq::PartitionBoundValue::MaxValue => pgmem_ir::RangeBoundSpec::MaxValue,
        sq::PartitionBoundValue::Expr(e) => pgmem_ir::RangeBoundSpec::Expr(lower_expr(e)?),
    })
}

fn partition_bound(b: sq::ForValues) -> SqlResult<pgmem_ir::PartitionBoundSpec> {
    use pgmem_ir::PartitionBoundSpec as B;
    let starts: Vec<_> = match &b {
        sq::ForValues::In(values) if crate::collecting() => values.iter().map(|e| Some(crate::expr::expr_start(e))).collect(),
        sq::ForValues::From { from, to } if crate::collecting() => {
            let start = |v: &sq::PartitionBoundValue| match v {
                sq::PartitionBoundValue::Expr(e) => Some(crate::expr::expr_start(e)),
                sq::PartitionBoundValue::MinValue | sq::PartitionBoundValue::MaxValue => None,
            };
            from.iter().chain(to).map(start).collect()
        }
        _ => Vec::new(),
    };
    let bound = match b {
        sq::ForValues::Default => B::Default,
        sq::ForValues::In(values) => B::In(values.into_iter().map(lower_expr).collect::<SqlResult<Vec<_>>>()?),
        sq::ForValues::From { from, to } => B::Range {
            from: from.into_iter().map(range_datum).collect::<SqlResult<Vec<_>>>()?,
            to: to.into_iter().map(range_datum).collect::<SqlResult<Vec<_>>>()?,
        },
        sq::ForValues::With { modulus, remainder } => B::Hash { modulus, remainder },
    };
    if !starts.is_empty() {
        let hash = pgmem_types::node_hash(&bound);
        for (n, at) in starts.into_iter().enumerate() {
            crate::note_part("bound value", &(hash, n), at);
        }
    }
    Ok(bound)
}

pub(crate) fn lower_alter_table(at: sq::AlterTable) -> SqlResult<AlterTable> {
    let mut actions = Vec::new();
    for op in at.operations {
        lower_alter_operation(op, &mut actions)?;
    }
    Ok(AlterTable { object: pgmem_ir::ObjectType::Table, name: object_name(&at.name)?, if_exists: at.if_exists, only: at.only, actions })
}

/// Appends the action(s) of one ALTER TABLE operation (`DROP COLUMN a, b` is several).
pub(crate) fn lower_alter_operation(op: sq::AlterTableOperation, actions: &mut Vec<AlterTableAction>) -> SqlResult<()> {
    use sq::AlterTableOperation as O;
    match op {
        O::Inherit { parent } => actions.push(AlterTableAction::Inherit(object_name(&parent)?)),
        O::NoInherit { parent } => actions.push(AlterTableAction::NoInherit(object_name(&parent)?)),
        O::AttachPartitionOf { partition, for_values } => {
            actions.push(AlterTableAction::AttachPartition { partition: object_name(&partition)?, bound: partition_bound(for_values)? });
        }
        O::DetachPartitionOf { partition, .. } => {
            actions.push(AlterTableAction::DetachPartition { partition: object_name(&partition)? });
        }
        O::AddColumn { if_not_exists, column_def, .. } => {
            actions.push(AlterTableAction::AddColumn {
                if_not_exists,
                column: crate::quietly(crate::QUIET_EXPRS, || lower_column_def(column_def, false))?,
            });
        }
        O::DropColumn { column_names, if_exists, drop_behavior, .. } => {
            for name in column_names {
                actions.push(AlterTableAction::DropColumn {
                    name: ident(&name),
                    if_exists,
                    cascade: matches!(drop_behavior, Some(sq::DropBehavior::Cascade)),
                });
            }
        }
        O::RenameColumn { old_column_name, new_column_name } => {
            actions.push(AlterTableAction::RenameColumn { old: ident(&old_column_name), new: ident(&new_column_name) });
        }
        O::RenameConstraint { old_name, new_name } => {
            actions.push(AlterTableAction::RenameConstraint { old: ident(&old_name), new: ident(&new_name) });
        }
        O::RenameTable { table_name } => {
            let n = match table_name {
                sq::RenameTableNameKind::As(n) | sq::RenameTableNameKind::To(n) => object_name(&n)?,
            };
            actions.push(AlterTableAction::RenameTable { new: n.base().to_owned() });
        }
        O::AlterColumn { column_name, op } => {
            let column_at = column_name.span.start;
            let column = ident(&column_name);
            actions.push(match op {
                sq::AlterColumnOperation::SetNotNull => AlterTableAction::SetNotNull { column },
                sq::AlterColumnOperation::DropNotNull => AlterTableAction::DropNotNull { column },
                sq::AlterColumnOperation::SetDefault { value } => {
                    AlterTableAction::SetDefault { column, expr: crate::quietly(crate::QUIET_EXPRS, || lower_expr(value))? }
                }
                sq::AlterColumnOperation::DropDefault => AlterTableAction::DropDefault { column },
                sq::AlterColumnOperation::SetDataType { data_type, using, .. } => {
                    crate::note_ref(pgmem_types::ErrorRef::Target(column.clone()), column_at);
                    let collation = crate::take_alter_type_collation();
                    AlterTableAction::AlterType {
                        column,
                        ty: lower_type(&data_type)?,
                        collation,
                        using: using.map(lower_expr).transpose()?,
                    }
                }
                sq::AlterColumnOperation::AddGenerated { generated_as, sequence_options } => AlterTableAction::AddIdentity {
                    column,
                    always: !matches!(generated_as, Some(sq::GeneratedAs::ByDefault)),
                    options: lower_sequence_options(sequence_options.as_deref().unwrap_or_default())?,
                },
                _ => return Err(unsupported("this ALTER COLUMN action")),
            });
        }
        O::AddConstraint { constraint, not_valid } => {
            let mut c = crate::quietly(crate::QUIET_EXPRS, || lower_table_constraint(constraint))?;
            c.timing.not_valid = not_valid;
            actions.push(AlterTableAction::AddConstraint(c));
        }
        O::ValidateConstraint { name } => actions.push(AlterTableAction::ValidateConstraint { name: ident(&name) }),
        O::DropConstraint { if_exists, name, drop_behavior } => actions.push(AlterTableAction::DropConstraint {
            name: ident(&name),
            if_exists,
            cascade: matches!(drop_behavior, Some(sq::DropBehavior::Cascade)),
        }),
        O::SetOptionsParens { options } => {
            actions.push(AlterTableAction::RelOptions {
                reset: false,
                options: options.iter().map(rel_option).collect::<SqlResult<Vec<_>>>()?,
            });
        }
        O::ResetOptions { options } => {
            actions.push(AlterTableAction::RelOptions {
                reset: true,
                options: options.iter().map(|n| rel_option(&sq::SqlOption::Ident(n.clone()))).collect::<SqlResult<Vec<_>>>()?,
            });
        }
        O::EnableTrigger { name } => actions.push(trigger_toggle(&name, 'O')?),
        O::EnableReplicaTrigger { name } => actions.push(trigger_toggle(&name, 'R')?),
        O::EnableAlwaysTrigger { name } => actions.push(trigger_toggle(&name, 'A')?),
        O::DisableTrigger { name } => actions.push(trigger_toggle(&name, 'D')?),
        O::EnableRule { name } => actions.push(rule_toggle(&name, 'O')?),
        O::EnableReplicaRule { name } => actions.push(rule_toggle(&name, 'R')?),
        O::EnableAlwaysRule { name } => actions.push(rule_toggle(&name, 'A')?),
        O::DisableRule { name } => actions.push(rule_toggle(&name, 'D')?),
        O::OwnerTo { new_owner } => actions.push(AlterTableAction::OwnerTo(match new_owner {
            sq::Owner::Ident(i) => ident(&i),
            sq::Owner::CurrentRole => "current_role".to_owned(),
            sq::Owner::CurrentUser => "current_user".to_owned(),
            sq::Owner::SessionUser => "session_user".to_owned(),
        })),
        O::EnableRowLevelSecurity => actions.push(AlterTableAction::RowSecurity(true)),
        O::DisableRowLevelSecurity => actions.push(AlterTableAction::RowSecurity(false)),
        O::ForceRowLevelSecurity => actions.push(AlterTableAction::ForceRowSecurity(true)),
        O::NoForceRowLevelSecurity => actions.push(AlterTableAction::ForceRowSecurity(false)),
        O::SetLogged => actions.push(AlterTableAction::SetUnlogged(false)),
        O::SetUnlogged => actions.push(AlterTableAction::SetUnlogged(true)),
        other => return Err(unsupported(&format!("ALTER TABLE {other}"))),
    }
    Ok(())
}

/// The `WITH (...)` storage parameters of a CREATE TABLE / VIEW.
fn with_options(o: &sq::CreateTableOptions) -> SqlResult<Vec<pgmem_ir::RelOption>> {
    match o {
        sq::CreateTableOptions::With(v) => v.iter().map(rel_option).collect(),
        _ => Ok(Vec::new()),
    }
}

/// A storage parameter name: `name` or `namespace.name`, folded like identifiers.
fn rel_option_name(name: &sq::ObjectName) -> SqlResult<(Option<String>, String)> {
    let parts =
        name.0.iter().map(|p| p.as_ident().map(ident).ok_or_else(|| SqlError::syntax("syntax error"))).collect::<SqlResult<Vec<_>>>()?;
    match <[String; 1]>::try_from(parts) {
        Ok([n]) => Ok((None, n)),
        Err(parts) => match <[String; 2]>::try_from(parts) {
            Ok([ns, n]) => Ok((Some(ns), n)),
            Err(_) => Err(SqlError::syntax("syntax error")),
        },
    }
}

/// A storage parameter's value as written: numbers and strings as their text, a bare word as
/// itself, `true` / `false` as such.
fn rel_option_value(e: &sq::Expr) -> SqlResult<String> {
    match e {
        sq::Expr::Value(v) => match &v.value {
            sq::Value::Number(n, _) => Ok(crate::relopts::int_literal(n)),
            sq::Value::SingleQuotedString(s) => Ok(s.clone()),
            sq::Value::Boolean(b) => Ok(b.to_string()),
            _ => Err(SqlError::syntax("syntax error")),
        },
        sq::Expr::Identifier(i) => Ok(ident(i)),
        sq::Expr::UnaryOp { op: sq::UnaryOperator::Minus, expr } => Ok(format!("-{}", rel_option_value(expr)?)),
        sq::Expr::UnaryOp { op: sq::UnaryOperator::Plus, expr } => rel_option_value(expr),
        _ => Err(SqlError::syntax("syntax error")),
    }
}

/// One `name [= value]` element of a table / view / ALTER option list.
pub(crate) fn rel_option(o: &sq::SqlOption) -> SqlResult<pgmem_ir::RelOption> {
    match o {
        sq::SqlOption::KeyValue { key, value } => {
            let (namespace, name) = rel_option_name(key)?;
            Ok(pgmem_ir::RelOption { namespace, name, value: Some(rel_option_value(value)?) })
        }
        sq::SqlOption::Ident(key) => {
            let (namespace, name) = rel_option_name(key)?;
            Ok(pgmem_ir::RelOption { namespace, name, value: None })
        }
        _ => Err(SqlError::syntax("syntax error")),
    }
}

/// An element of CREATE INDEX's `WITH (...)` list, which sqlparser reads as expressions.
fn index_rel_option(e: &sq::Expr) -> SqlResult<pgmem_ir::RelOption> {
    match e {
        sq::Expr::BinaryOp { left, op: sq::BinaryOperator::Eq, right } => {
            let (namespace, name) = expr_option_name(left)?;
            Ok(pgmem_ir::RelOption { namespace, name, value: Some(rel_option_value(right)?) })
        }
        other => {
            let (namespace, name) = expr_option_name(other)?;
            Ok(pgmem_ir::RelOption { namespace, name, value: None })
        }
    }
}

fn expr_option_name(e: &sq::Expr) -> SqlResult<(Option<String>, String)> {
    match e {
        sq::Expr::Identifier(i) => Ok((None, ident(i))),
        sq::Expr::CompoundIdentifier(p) if p.len() == 2 => Ok((Some(ident(&p[0])), ident(&p[1]))),
        _ => Err(SqlError::syntax("syntax error")),
    }
}
