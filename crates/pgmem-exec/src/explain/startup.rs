//! The partitions left when the plan starts (`ExecDoInitialPruning`): PostgreSQL's planner does not
//! know the value of a stable expression (`now()`, `CURRENT_DATE - 7`) nor the outcome of a
//! comparison that depends on the time zone (a timestamptz key with a date), and prunes by them
//! once it runs the plan.

use super::{Context, Target};
use crate::deparse::plan_filter::{Params, Quals};
use crate::partition_prune::{self, PruneHint};
use pgmem_catalog::{Catalog, PartitionKeyPart, PartitionStrategy, TableDef};
use pgmem_ir::{self as ir, Expr};
use pgmem_types::{SqlResult, Type, Value, code};
use std::sync::Arc;

/// The values the conditions compare columns with, as parameters after the statement's own.
struct Values<'a> {
    catalog: &'a Catalog,
    target: &'a Target,
    /// The date and time columns that are keys of a hash level.
    hashed: Vec<String>,
    cx: &'a Context<'a>,
    types: Vec<Type>,
    values: Vec<Value>,
    /// Whether all of them are known.
    known: bool,
}

impl Target {
    /// The partitions that conditions which are not immutable leave; `None` when that is not known.
    pub(super) fn started(&self, catalog: &Catalog, selection: Option<&Expr>, cx: &Context) -> SqlResult<Option<Vec<Arc<TableDef>>>> {
        let Some(mut selection) = selection.cloned() else { return Ok(None) };
        let known = cx.types.len() == cx.values.len() && !cx.values.iter().any(Value::is_null);
        let mut with =
            Values { catalog, target: self, hashed: self.hashed(catalog), cx, types: cx.types.to_vec(), values: cx.values.to_vec(), known };
        partition_prune::split_rows(&mut selection);
        with.conditions(&mut selection)?;
        if !with.known {
            return Ok(None);
        }
        let alias = ir::TableAlias { name: self.alias.clone(), columns: Vec::new(), column_types: Vec::new() };
        let from = ir::TableRef::Table { name: self.name.clone(), alias: Some(alias), only: false, sample: None };
        let hint =
            PruneHint::for_from(catalog, &[from], Some(&selection), &with.values, &with.types).into_iter().find(|h| h.is_for(&self.alias));
        hint.map(|h| partition_prune::reachable(catalog, &self.table, &h, &with.values, &with.types)).transpose()
    }

    fn hashed(&self, catalog: &Catalog) -> Vec<String> {
        let mut names = Vec::new();
        let below = catalog.partition_descendants(self.table.oid);
        for t in std::iter::once(&self.table).chain(&below) {
            let Some(key) = catalog.partition_key(t.oid).filter(|k| k.strategy == PartitionStrategy::Hash) else { continue };
            names.extend(key.parts.iter().filter_map(|p| match p {
                PartitionKeyPart::Column(slot) => t.columns.get(*slot).map(|c| c.name.clone()),
                PartitionKeyPart::Expr(_) => None,
            }));
        }
        names
    }
}

impl Values<'_> {
    fn conditions(&mut self, e: &mut Expr) -> SqlResult<()> {
        match e {
            Expr::And(a, b) | Expr::Or(a, b) => {
                self.conditions(a)?;
                self.conditions(b)
            }
            Expr::Not(x) => self.conditions(x),
            Expr::Binary { op, left, right } if matches!(op.as_str(), "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=") => {
                match (self.column(left), self.column(right)) {
                    (Some(c), None) => self.operand(&c, right),
                    (None, Some(c)) => self.operand(&c, left),
                    _ => self.other(e),
                }
            }
            // `x IN (y)` is `x = y` (`transformAExprIn`).
            Expr::InList { expr, list, negated } if list.len() == 1 => {
                let op = if *negated { "<>" } else { "=" };
                *e = Expr::Binary { op: op.into(), left: expr.clone(), right: Box::new(list.remove(0)) };
                self.conditions(e)
            }
            Expr::Between { expr, low, high, .. } => {
                let Some(c) = self.column(expr) else { return self.other(e) };
                self.operand(&c, low)?;
                self.operand(&c, high)
            }
            _ => self.other(e),
        }
    }

    /// A condition no value is put in (a row, `now() BETWEEN a AND b`): what PostgreSQL prunes by
    /// it when the plan starts is not known.
    fn other(&mut self, e: &Expr) -> SqlResult<()> {
        let params = Params { types: self.cx.types, values: (!self.cx.generic).then_some(self.cx.values) };
        let quals = Quals::new(self.catalog, &self.target.table, &self.target.alias, Some(e), params);
        self.known &= quals.is_some_and(|q| !q.prunes_at_start());
        Ok(())
    }

    /// The name and type of the date or time column `e` is.
    fn column(&self, e: &Expr) -> Option<(String, Type)> {
        if let Expr::Cast { expr, ty } = e {
            // A cast to the type it has is none.
            let to = crate::bind::resolve_type_name(self.catalog, ty).ok()?;
            return self.column(expr).filter(|(_, ty)| to == (ty.clone(), -1));
        }
        let Expr::Column(parts) = e else { return None };
        let column = self.target.table.columns.get(self.target.column(parts)?)?;
        matches!(column.ty, Type::Date | Type::Timestamp | Type::Timestamptz).then(|| (column.name.clone(), column.ty.clone()))
    }

    /// Puts a parameter in the place of `e`, which is compared with a column of type `key`.
    fn operand(&mut self, (name, key): &(String, Type), e: &mut Expr) -> SqlResult<()> {
        let mut columns = false;
        e.walk(&mut |x| columns |= matches!(x, Expr::Column(_)));
        if columns || matches!(e, Expr::Literal(_)) {
            return Ok(());
        }
        let Some((mut value, mut ty)) = self.run(e)? else { return Ok(()) };
        if (ty == Type::Timestamptz) != (*key == Type::Timestamptz) {
            // No hash operator family has an `=` of the two.
            if self.hashed.contains(name) {
                return Ok(());
            }
            let to = if *key == Type::Timestamptz { Type::Timestamptz } else { Type::Timestamp };
            let cast = |e: Expr, ty: &Type| Expr::Cast { expr: Box::new(e), ty: ir::TypeName::simple(ty.typname()) };
            let converted = cast(e.clone(), &to);
            let Some((v, _)) = self.run(&converted)? else { return Ok(()) };
            // A local time that stands for two (the clocks go back) does not tell which it was.
            if to == Type::Timestamp && self.run(&cast(converted, &Type::Timestamptz))?.is_none_or(|(back, _)| back != value) {
                self.known = false;
                return Ok(());
            }
            (value, ty) = (v, to);
        }
        self.types.push(ty);
        self.values.push(value);
        *e = Expr::Param(self.values.len());
        Ok(())
    }

    /// The value of `e`, which is no NULL (what that prunes is not known here).
    fn run(&mut self, e: &Expr) -> SqlResult<Option<(Value, Type)>> {
        let found = match (self.cx.run)(e) {
            Ok((value, ty)) if !value.is_null() && matches!(ty, Type::Date | Type::Timestamp | Type::Timestamptz) => Some((value, ty)),
            Ok(_) => None,
            Err(e) if e.code == code::FEATURE_NOT_SUPPORTED => None,
            Err(e) => return Err(e),
        };
        self.known &= found.is_some();
        Ok(found)
    }
}
