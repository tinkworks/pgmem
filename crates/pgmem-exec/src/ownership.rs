//! Ownership checks for DDL (`pg_*_ownercheck` / `aclcheck_error(ACLCHECK_NOT_OWNER)`):
//! ALTER, DROP, COMMENT ON and CREATE OR REPLACE of an object need the current role to be its
//! owner or a member of the owning role; superusers skip the checks. Also the privilege
//! checks DDL makes on other objects (TRIGGER and EXECUTE for CREATE TRIGGER, MAINTAIN for
//! REFRESH MATERIALIZED VIEW, CREATE on the schema and membership in the new owner for
//! OWNER TO) and USAGE on the schema a qualified name names.

use crate::roles::{current_role, has_privilege, is_superuser, owner_of};
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, ConstraintKind, GrantObject, Oid, Relation, TableDef};
use pgmem_ir::{self as ir, Statement};
use pgmem_types::{SqlError, SqlResult, code};

fn not_owner(kind: &str, name: &str) -> SqlError {
    SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("must be owner of {kind} {name}"))
}

fn denied(kind: &str, name: &str) -> SqlError {
    SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied for {kind} {name}"))
}

/// A name list as `NameListToString` prints it, without quotes.
fn name_text(name: &ir::ObjectName) -> String {
    name.0.join(".")
}

/// How an ownership error names a relation: its own kind, or `relation` (COMMENT ON
/// COLUMN / CONSTRAINT / TRIGGER, DROP TRIGGER).
#[derive(Clone, Copy, PartialEq)]
enum Label {
    Kind,
    Relation,
}

/// `table`, `view`, `materialized view`, `sequence` or `index`.
fn relation_kind(rel: &Relation) -> &'static str {
    match rel {
        Relation::Table(t) if t.matview.is_some() => "materialized view",
        other => other.kind_name(),
    }
}

/// The checks for one statement, run as `role`.
struct Checker<'a> {
    catalog: &'a Catalog,
    env: &'a SessionEnv,
    role: String,
}

impl Checker<'_> {
    fn owns(&self, owner: &str) -> bool {
        self.catalog.roles_of(&self.role).iter().any(|r| r == owner)
    }

    fn owner(&self, oid: Oid) -> String {
        owner_of(self.catalog, self.env, oid)
    }

    fn schema_owner(&self, schema: &str) -> Option<String> {
        self.catalog.schema(schema).map(|s| s.owner.clone())
    }

    /// A type as `format_type_be` prints it under the current search path.
    fn type_display(&self, ty: &pgmem_types::Type) -> String {
        crate::catalog_views::type_name_text(self.catalog, ty, false)
    }

    fn require_statistics(&self, st: &pgmem_catalog::StatisticsDef, name: &str) -> SqlResult<()> {
        if self.owns(&self.owner(st.oid)) {
            return Ok(());
        }
        Err(not_owner("statistics object", name))
    }

    /// Ownership of a collation, shown as `shown`; false when there is none of the name.
    fn require_collation(&self, name: &ir::ObjectName, shown: &str) -> SqlResult<bool> {
        self.usage(name)?;
        let Ok(Some(oid)) = crate::collation::find(self.catalog, name) else { return Ok(false) };
        if self.owns(&self.owner(oid)) { Ok(true) } else { Err(not_owner("collation", shown)) }
    }

    /// Ownership of an event trigger; false when there is none of the name.
    fn require_event_trigger(&self, name: &str) -> SqlResult<bool> {
        let Some(t) = self.catalog.find_event_trigger(name) else { return Ok(false) };
        if self.owns(&self.owner(t.oid)) { Ok(true) } else { Err(not_owner("event trigger", name)) }
    }

    fn cast_exists(&self, s: &pgmem_types::Type, t: &pgmem_types::Type) -> bool {
        self.catalog.find_cast(s, t).is_some() || crate::catalog_views::provided_cast_oid(s.oid(), t.oid()).is_some()
    }

    /// COMMENT ON / DROP / CREATE CAST: the owner of the source or target type. Builtin types
    /// have no recorded owner; only a superuser owns them (and superusers bypass these checks).
    fn owns_cast_type(&self, ty: &pgmem_types::Type) -> bool {
        self.catalog.owner(ty.oid()).is_some_and(|owner| self.owns(owner))
    }

    fn require_cast_owner(&self, s: &pgmem_types::Type, t: &pgmem_types::Type) -> SqlResult<()> {
        if self.owns_cast_type(s) || self.owns_cast_type(t) {
            return Ok(());
        }
        let (s, t) = (self.type_display(s), self.type_display(t));
        Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("must be owner of type {s} or type {t}")))
    }

    /// USAGE on the schema a qualified name names (`LookupExplicitNamespace`).
    fn usage(&self, name: &ir::ObjectName) -> SqlResult<()> {
        if let Some(s) = name.schema() {
            self.schema_usage(s)?;
        }
        Ok(())
    }

    fn schema_usage(&self, schema: &str) -> SqlResult<()> {
        if self.catalog.schema(schema).is_some()
            && !has_privilege(self.catalog, self.env, &self.role, &GrantObject::Schema(schema.to_owned()), 'U')
        {
            return Err(denied("schema", schema));
        }
        Ok(())
    }

    /// USAGE on the schema of an explicitly schema-qualified type name.
    fn type_usage(&self, t: &ir::TypeName) -> SqlResult<()> {
        if let Some(s) = &t.schema {
            self.schema_usage(s)?;
        }
        Ok(())
    }

    /// USAGE on a type a new object uses (an array's element type). A name that resolves to no
    /// type passes: the statement reports it.
    fn type_privilege(&self, t: &ir::TypeName) -> SqlResult<()> {
        crate::bind::resolve_type_name(self.catalog, t).map_or(Ok(()), |(ty, _)| self.resolved_type_privilege(&ty))
    }

    /// The same for the type of a typed table. One that cannot be is refused as such first.
    fn of_type_privilege(&self, t: &ir::TypeName) -> SqlResult<()> {
        crate::typed_tables::of_type(self.catalog, t).map_or(Ok(()), |_| self.type_privilege(t))
    }

    fn resolved_type_privilege(&self, ty: &pgmem_types::Type) -> SqlResult<()> {
        let elem = match ty {
            pgmem_types::Type::Array(e) => e,
            other => other,
        };
        if has_privilege(self.catalog, self.env, &self.role, &GrantObject::Type(elem.oid()), 'U') {
            return Ok(());
        }
        Err(denied("type", &self.type_display(elem)))
    }

    /// CREATE on `schema` (`pg_namespace_aclcheck(ACL_CREATE)`); temporary schemas need none.
    fn schema_create(&self, schema: &str) -> SqlResult<()> {
        if self.catalog.schema(schema).is_some()
            && !schema.starts_with("pg_temp")
            && !has_privilege(self.catalog, self.env, &self.role, &GrantObject::Schema(schema.to_owned()), 'C')
        {
            return Err(denied("schema", schema));
        }
        Ok(())
    }

    /// Creating an object named `name`: USAGE on a qualified schema, then CREATE on the
    /// schema it lands in (`RangeVarGetAndCheckCreationNamespace`). A name that resolves to
    /// no schema passes: the statement reports it.
    fn create_in(&self, name: &ir::ObjectName) -> SqlResult<()> {
        self.usage(name)?;
        match self.catalog.creation_schema(name) {
            Ok(schema) => self.schema_create(&schema),
            Err(_) => Ok(()),
        }
    }

    /// CREATE on the database (creating or renaming a schema).
    fn database_create(&self) -> SqlResult<()> {
        if has_privilege(self.catalog, self.env, &self.role, &GrantObject::Database, 'C') {
            return Ok(());
        }
        Err(denied("database", &self.env.database))
    }

    /// The relation `name` names, if it exists (a missing one is reported by the statement).
    fn relation(&self, name: &ir::ObjectName) -> SqlResult<Option<Relation>> {
        self.usage(name)?;
        Ok(self.catalog.find_relation(name).ok().flatten())
    }

    /// The owner of a relation: an index's is its table's.
    fn relation_owner(&self, rel: &Relation) -> String {
        match rel {
            Relation::Index { table, .. } => self.catalog.table_q(table).map_or_else(|| self.env.user.clone(), |t| self.owner(t.oid)),
            other => self.owner(other.oid()),
        }
    }

    fn require_relation(&self, rel: &Relation, label: Label) -> SqlResult<()> {
        if self.owns(&self.relation_owner(rel)) {
            return Ok(());
        }
        Err(not_owner(if label == Label::Relation { "relation" } else { relation_kind(rel) }, rel.name()))
    }

    /// Ownership of the relation `name` names, when it exists and `matches` its kind.
    fn relation_named(&self, name: &ir::ObjectName, label: Label, matches: impl Fn(&Relation) -> bool) -> SqlResult<Option<Relation>> {
        let Some(rel) = self.relation(name)? else { return Ok(None) };
        if matches(&rel) {
            self.require_relation(&rel, label)?;
        }
        Ok(Some(rel))
    }

    fn require_type(&self, name: &ir::ObjectName) -> SqlResult<Option<Oid>> {
        self.usage(name)?;
        let Ok(Some(t)) = self.catalog.lookup_type(name) else { return Ok(None) };
        if !self.owns(&self.owner(t.oid)) {
            return Err(not_owner("type", &self.type_display(&t.as_type())));
        }
        Ok(Some(t.oid))
    }

    /// Ownership of the composite type `name` names, for what alters it as a relation: Postgres
    /// calls it a table then.
    fn require_composite(&self, name: &ir::ObjectName) -> SqlResult<()> {
        match self.catalog.find_composite_relation(name) {
            Ok(Some(t)) if !self.owns(&self.owner(t.oid)) => Err(not_owner("table", &t.name)),
            _ => Ok(()),
        }
    }

    fn require_schema(&self, schema: &str) -> SqlResult<()> {
        match self.schema_owner(schema) {
            Some(o) if !self.owns(&o) => Err(not_owner("schema", schema)),
            _ => Ok(()),
        }
    }

    fn require_function(&self, f: &pgmem_catalog::FunctionDef, word: &str) -> SqlResult<()> {
        self.require_function_named(f, word, &f.name)
    }

    fn require_function_named(&self, f: &pgmem_catalog::FunctionDef, word: &str, name: &str) -> SqlResult<()> {
        if self.owns(&self.owner(f.oid)) {
            return Ok(());
        }
        Err(not_owner(word, name))
    }

    /// The routine `name [(types)]` names, if exactly one does.
    fn routine(
        &self,
        name: &ir::ObjectName,
        types: Option<&[ir::TypeName]>,
    ) -> SqlResult<Option<std::sync::Arc<pgmem_catalog::FunctionDef>>> {
        self.usage(name)?;
        Ok(crate::functions::find_routine(self.catalog, name, types).ok())
    }

    /// Membership in `role`, which is to own something (`check_can_set_role`).
    fn set_role_to(&self, role: &str) -> SqlResult<()> {
        if self.owns(role) {
            return Ok(());
        }
        Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("must be able to SET ROLE \"{role}\"")))
    }

    /// OWNER TO `new` of an object owned by `owner` in `schema` (`AlterObjectOwner`): nothing
    /// to check when the owner does not change; else ownership, membership in the new owner
    /// and CREATE on the schema.
    fn owner_to(&self, owner: &str, new: &str, schema: Option<&str>, not_owned: SqlError) -> SqlResult<()> {
        let new = match new {
            "current_user" | "current_role" => self.role.clone(),
            "session_user" => self.env.user.clone(),
            other => other.to_owned(),
        };
        if !crate::roles::role_exists(self.catalog, self.env, &new) || new == owner {
            return Ok(());
        }
        if !self.owns(owner) {
            return Err(not_owned);
        }
        self.set_role_to(&new)?;
        // The new owner needs CREATE on the object's schema.
        if let Some(s) = schema
            && !has_privilege(self.catalog, self.env, &new, &GrantObject::Schema(s.to_owned()), 'C')
        {
            return Err(denied("schema", s));
        }
        Ok(())
    }
}

/// USAGE on the types of the columns a view or CREATE TABLE AS gets from its query.
pub(crate) fn check_column_types(catalog: &Catalog, env: &SessionEnv, columns: &[crate::plan::OutCol]) -> SqlResult<()> {
    let role = current_role(env);
    if is_superuser(catalog, env, &role) {
        return Ok(());
    }
    let ck = Checker { catalog, env, role };
    columns.iter().try_for_each(|c| ck.resolved_type_privilege(&c.ty))
}

/// Checks the current role may run DDL statement `stmt` (a no-op for other statements and
/// for superusers). Objects that do not exist pass: the statement reports them. Only the role of
/// `CREATE SCHEMA ... AUTHORIZATION` has to exist first, for superusers too.
pub(crate) fn check_ddl(stmt: &Statement, catalog: &Catalog, env: &SessionEnv) -> SqlResult<()> {
    let schema_owner = match stmt {
        Statement::CreateSchema(cs) => cs.authorization.as_deref().map(|a| crate::roles::resolve_role(catalog, env, a)).transpose()?,
        _ => None,
    };
    let role = current_role(env);
    if is_superuser(catalog, env, &role) {
        return Ok(());
    }
    let ck = Checker { catalog, env, role };
    match stmt {
        Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Truncate(_) => {
            check_read_usage(&ck, stmt)
        }
        Statement::Drop(d) => check_drop(&ck, d),
        Statement::DropFunction { items, if_exists, kind, .. } => {
            for (name, types) in items {
                let Some(f) = ck.routine(name, types.as_deref())? else {
                    // A missing routine without IF EXISTS fails the statement before later names.
                    if *if_exists {
                        continue;
                    }
                    return Ok(());
                };
                let word = crate::functions::routine_word(*kind);
                if crate::functions::check_kind(&f, *kind, name).is_ok() {
                    ck.require_function_named(&f, word, &name_text(name))?;
                }
            }
            Ok(())
        }
        Statement::AlterFunction { name, types, kind, actions } => check_alter_function(&ck, name, types.as_deref(), *kind, actions),
        Statement::CreateAggregate(ca) => {
            ck.create_in(&ca.name)?;
            let args = ca.args.iter().flat_map(|a| &a.args).map(|a| &a.ty);
            let states = ca.options.iter().filter_map(|(_, v)| match v {
                Some(ir::AggregateOption::Type(t)) if !t.name.eq_ignore_ascii_case("any") => Some(t),
                _ => None,
            });
            args.chain(states).try_for_each(|t| ck.type_privilege(t))
        }
        Statement::CreateFunction(cf) => {
            ck.create_in(&cf.name)?;
            let returned: Vec<&ir::TypeName> = match &cf.returns {
                None => Vec::new(),
                Some(ir::FunctionReturns::Type(t) | ir::FunctionReturns::SetOf(t)) => vec![t],
                Some(ir::FunctionReturns::Table(columns)) => columns.iter().map(|(_, t)| t).collect(),
            };
            cf.args.iter().map(|a| &a.ty).chain(returned).try_for_each(|t| ck.type_privilege(t))
        }
        Statement::CreateSequence(cs) => ck.create_in(&cs.name),
        Statement::CreateType(ct) => {
            ck.create_in(&ct.name)?;
            match &ct.kind {
                ir::CreateTypeKind::Enum(_) => Ok(()),
                ir::CreateTypeKind::Composite(fields) => fields.iter().try_for_each(|(_, t, _)| ck.type_privilege(t)),
                ir::CreateTypeKind::Range(attributes) => attributes.iter().try_for_each(|(name, a)| match a {
                    ir::RangeAttribute::Type(t) if name == "subtype" => ck.type_privilege(t),
                    _ => Ok(()),
                }),
            }
        }
        Statement::CreateDomain(cd) => {
            ck.create_in(&cd.name)?;
            ck.type_privilege(&cd.ty)
        }
        Statement::CreateSchema(_) => {
            ck.database_create()?;
            schema_owner.map_or(Ok(()), |owner| ck.set_role_to(&owner))
        }
        Statement::CreateView(cv) => {
            ck.create_in(&cv.name)?;
            if cv.or_replace {
                ck.relation_named(&cv.name, Label::Kind, |r| matches!(r, Relation::View(_)))?;
            }
            Ok(())
        }
        Statement::CreateIndex(ci) => {
            if let Some(rel) = ck.relation_named(&ci.table, Label::Kind, |_| true)? {
                ck.schema_create(rel.schema())?;
            }
            Ok(())
        }
        Statement::CreateTable(ct) => {
            if !ct.temporary {
                ck.create_in(&ct.name)?;
            }
            if let Some((parent, _)) = &ct.options.partition_of {
                ck.relation_named(parent, Label::Kind, |_| true)?;
            }
            ct.options.of_type.iter().try_for_each(|ty| ck.of_type_privilege(ty))?;
            ct.columns.iter().try_for_each(|c| ck.type_privilege(&c.ty))
        }
        Statement::AlterTable(at) => check_alter_table(&ck, at),
        // CREATE CAST checks ownership after resolving types and rejecting pseudo-types, in
        // usercast::create_cast.
        Statement::CreateCast(_) => Ok(()),
        Statement::DropCast { source, target, if_exists, .. } => {
            ck.type_usage(source)?;
            let source = crate::bind::resolve_type_name(catalog, source);
            if *if_exists {
                // Lenient type resolution still checks the target schema's USAGE before a
                // missing type is skipped.
                ck.type_usage(target)?;
                let target = crate::bind::resolve_type_name(catalog, target);
                if let (Ok((s, _)), Ok((t, _))) = (source, target)
                    && ck.cast_exists(&s, &t)
                {
                    ck.require_cast_owner(&s, &t)?;
                }
                return Ok(());
            }
            let Ok((s, _)) = source else { return Ok(()) };
            ck.type_usage(target)?;
            let Ok((t, _)) = crate::bind::resolve_type_name(catalog, target) else { return Ok(()) };
            if ck.cast_exists(&s, &t) {
                ck.require_cast_owner(&s, &t)?;
            }
            Ok(())
        }
        Statement::AlterStatistics { name, action, .. } => {
            ck.usage(name)?;
            check_alter_statistics(&ck, name, action)
        }
        Statement::DropStatistics { names, if_exists, .. } => {
            for name in names {
                ck.usage(name)?;
                match crate::statistics::lookup(catalog, name) {
                    Ok(Some(st)) => ck.require_statistics(&st, &name_text(name))?,
                    _ if *if_exists => continue,
                    _ => return Ok(()),
                }
            }
            Ok(())
        }
        Statement::CreateCollation(cc) => ck.create_in(&cc.name),
        Statement::AlterCollation { name, action } => check_alter_collation(&ck, name, action),
        Statement::DropCollation { names, if_exists, .. } => {
            for name in names {
                if !ck.require_collation(name, &name_text(name))? && !*if_exists {
                    return Ok(());
                }
            }
            Ok(())
        }
        Statement::CreateRule(cr) => ck.relation_named(&cr.table, Label::Kind, |_| true).map(drop),
        Statement::RenameRule { table, .. } => ck.relation_named(table, Label::Kind, |_| true).map(drop),
        // A rule that does not exist is reported first.
        Statement::DropRule { name, table, .. } if crate::rules::lookup(catalog, name, table).is_ok() => {
            ck.relation_named(table, Label::Relation, |_| true).map(drop)
        }
        Statement::CreateEventTrigger(ct) => Err(crate::event_triggers::create_denied(&ct.name)),
        Statement::AlterEventTrigger { name, .. } => ck.require_event_trigger(name).map(drop),
        Statement::DropEventTrigger { names, if_exists } => {
            for name in names {
                if !ck.require_event_trigger(name)? && !*if_exists {
                    return Ok(());
                }
            }
            Ok(())
        }
        Statement::AlterSequence { name, rename_to, .. } => {
            let rel = ck.relation_named(name, Label::Kind, |r| matches!(r, Relation::Sequence(_)))?;
            rename_create(&ck, rel.as_ref(), rename_to.is_some())
        }
        Statement::RenameView { name, .. } => {
            let rel = ck.relation_named(name, Label::Kind, |r| !matches!(r, Relation::Index { .. }))?;
            rename_create(&ck, rel.as_ref(), true)
        }
        Statement::RenameIndex { name, .. } => {
            let rel = ck.relation_named(name, Label::Kind, |r| matches!(r, Relation::Index { .. }))?;
            rename_create(&ck, rel.as_ref(), true)
        }
        Statement::RefreshMatview { name, .. } => {
            if let Some(rel) = ck.relation(name)?
                && !has_privilege(catalog, env, &ck.role, &GrantObject::Relation(rel.oid()), 'm')
            {
                return Err(denied(relation_kind(&rel), rel.name()));
            }
            Ok(())
        }
        Statement::Cluster { table, .. } => {
            let Some(rel) = ck.relation(table)? else { return Ok(()) };
            if !matches!(rel, Relation::Table(_)) {
                return Err(crate::cluster::not_a_table(&rel));
            }
            if !has_privilege(catalog, env, &ck.role, &GrantObject::Relation(rel.oid()), 'm') {
                return Err(denied(relation_kind(&rel), rel.name()));
            }
            Ok(())
        }
        Statement::AlterType(at) => {
            if let ir::AlterTypeAction::RenameAttribute { .. } | ir::AlterTypeAction::Attributes(_) = &at.action {
                // `RENAME ATTRIBUTE` renames the column of a table too.
                if let (ir::AlterTypeAction::RenameAttribute { .. }, Some(rel)) = (&at.action, ck.relation(&at.name)?) {
                    return ck.require_relation(&rel, Label::Kind);
                }
                ck.usage(&at.name)?;
                ck.require_composite(&at.name)?;
            }
            ck.require_type(&at.name).map(drop)
        }
        Statement::AlterDomain(ad) => ck.require_type(&ad.name).map(drop),
        Statement::AlterSchema { name, rename_to, .. } => {
            ck.require_schema(name)?;
            if rename_to.is_some() && catalog.schema(name).is_some() {
                ck.database_create()?;
            }
            Ok(())
        }
        Statement::SetSchema { object_type, name, schema, .. } => check_set_schema(&ck, *object_type, name, schema),
        Statement::Comment { target, name, .. } => check_comment(&ck, target, name),
        Statement::AlterOwner { object, name, owner } => check_alter_owner(&ck, *object, name, owner),
        Statement::DropTrigger { table, .. } => {
            ck.relation_named(table, Label::Relation, |_| true)?;
            Ok(())
        }
        Statement::RenameTrigger { table, .. } => {
            ck.relation_named(table, Label::Kind, |_| true)?;
            Ok(())
        }
        Statement::CreateTrigger(ct) => check_create_trigger(&ck, ct),
        Statement::DropExtension { names, .. } => {
            for n in names {
                if let Some(e) = catalog.extension(n)
                    && !ck.owns(&ck.owner(e.oid))
                {
                    return Err(not_owner("extension", n));
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// RENAME of a relation needs CREATE on its schema, after ownership.
fn rename_create(ck: &Checker, rel: Option<&Relation>, renames: bool) -> SqlResult<()> {
    match rel {
        Some(rel) if renames => ck.schema_create(rel.schema()),
        _ => Ok(()),
    }
}

/// USAGE on the schemas of the qualified relation names a query or DML statement reads or
/// writes (checked at parse analysis, before any table privilege).
fn check_read_usage(ck: &Checker, stmt: &Statement) -> SqlResult<()> {
    let mut names: Vec<ir::ObjectName> = Vec::new();
    match stmt {
        Statement::Query(q) => names = crate::views::referenced_relations(q),
        Statement::Insert(i) => {
            names.push(i.table.clone());
            if let ir::InsertSource::Query(q) = &i.source {
                names.extend(crate::views::referenced_relations(q));
            }
        }
        Statement::Update(u) => names.push(u.table.clone()),
        Statement::Delete(d) => names.push(d.table.clone()),
        Statement::Truncate(t) => names.extend(t.tables.iter().cloned()),
        _ => {}
    }
    names.iter().try_for_each(|n| ck.usage(n))
}

fn check_drop(ck: &Checker, d: &ir::Drop) -> SqlResult<()> {
    use ir::ObjectType as O;
    for name in &d.names {
        let found = match d.object_type {
            O::Table | O::View | O::MaterializedView | O::Index | O::Sequence => {
                let want = d.object_type;
                ck.relation_named(name, Label::Kind, |r| match r {
                    Relation::Table(t) => (want == O::Table) == t.matview.is_none() && matches!(want, O::Table | O::MaterializedView),
                    Relation::View(_) => want == O::View,
                    Relation::Sequence(_) => want == O::Sequence,
                    Relation::Index { .. } => want == O::Index,
                })?
                .is_some()
            }
            O::Type | O::Domain => ck.require_type(name)?.is_some(),
            O::Schema => {
                ck.require_schema(name.base())?;
                ck.catalog.schema(name.base()).is_some()
            }
            O::Extension => {
                if let Some(e) = ck.catalog.extension(name.base())
                    && !ck.owns(&ck.owner(e.oid))
                {
                    return Err(not_owner("extension", name.base()));
                }
                true
            }
            O::Function => {
                let text = name_text(name);
                ck.routine(name, None)?.map(|f| ck.require_function_named(&f, "function", &text)).transpose()?.is_some()
            }
        };
        // A missing object without IF EXISTS fails the statement before later names.
        if !found && !d.if_exists {
            return Ok(());
        }
    }
    Ok(())
}

fn check_alter_function(
    ck: &Checker,
    name: &ir::ObjectName,
    types: Option<&[ir::TypeName]>,
    kind: ir::RoutineKind,
    actions: &[ir::AlterFunctionAction],
) -> SqlResult<()> {
    use ir::AlterFunctionAction as A;
    let Some(f) = ck.routine(name, types)? else { return Ok(()) };
    // RENAME / SET SCHEMA / OWNER TO go through the generic object paths, which always say
    // `function` with the bare routine name; DEPENDS ON EXTENSION keeps the statement's
    // qualification; the other attributes use the search-path-aware procedure name.
    for a in actions {
        if let A::OwnerTo(new) = a {
            return ck.owner_to(&ck.owner(f.oid), new, Some(&f.schema), not_owner("function", &f.name));
        }
    }
    for a in actions {
        match a {
            // RENAME / SET SCHEMA go through the generic object paths: `function` and the
            // bare routine name.
            A::RenameTo(_) | A::SetSchema(_) => ck.require_function_named(&f, "function", &f.name)?,
            // DEPENDS ON EXTENSION and the attribute actions keep the statement's name list.
            A::DependsOnExtension { .. } => ck.require_function_named(&f, "function", &name_text(name))?,
            A::OwnerTo(_) => {}
            _ => ck.require_function_named(&f, crate::functions::routine_word(kind), &name_text(name))?,
        }
    }
    for a in actions {
        match a {
            A::RenameTo(_) => ck.schema_create(&f.schema)?,
            A::SetSchema(target) => ck.schema_create(target)?,
            _ => {}
        }
    }
    Ok(())
}

/// CREATE OR REPLACE of an existing function (called by CREATE FUNCTION once it has found
/// the function it replaces): its owner only, `must be owner of function f`.
pub(crate) fn check_replace_function(catalog: &Catalog, env: &SessionEnv, old: &pgmem_catalog::FunctionDef) -> SqlResult<()> {
    let role = current_role(env);
    if is_superuser(catalog, env, &role) {
        return Ok(());
    }
    Checker { catalog, env, role }.require_function(old, "function")
}

fn check_alter_table(ck: &Checker, at: &ir::AlterTable) -> SqlResult<()> {
    let Some(rel) = ck.relation(&at.name)? else { return ck.require_composite(&at.name) };
    for a in &at.actions {
        if let ir::AlterTableAction::OwnerTo(new) = a {
            return ck.owner_to(&ck.relation_owner(&rel), new, Some(rel.schema()), not_owner(relation_kind(&rel), rel.name()));
        }
    }
    ck.require_relation(&rel, Label::Kind)?;
    if at.actions.iter().any(|a| matches!(a, ir::AlterTableAction::RenameTable { .. })) {
        ck.schema_create(rel.schema())?;
    }
    if let Some(table) = ck.catalog.table_by_oid(rel.oid()) {
        for action in &at.actions {
            match action {
                ir::AlterTableAction::AddColumn { column, .. } => ck.type_privilege(&column.ty)?,
                ir::AlterTableAction::AlterType { ty, .. } => ck.type_privilege(ty)?,
                ir::AlterTableAction::OfType(Some(ty)) => ck.of_type_privilege(ty)?,
                ir::AlterTableAction::Inherit(name) => {
                    if ck.catalog.partition_of(table.oid).is_some() {
                        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot change inheritance of a partition"));
                    }
                    if ck.catalog.is_partitioned(table.oid) {
                        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot change inheritance of partitioned table"));
                    }
                    check_named_action_target(ck, "INHERIT", name)?;
                }
                ir::AlterTableAction::AttachPartition { partition: name, .. } => {
                    if !ck.catalog.is_partitioned(table.oid) {
                        return Err(SqlError::new(
                            code::WRONG_OBJECT_TYPE,
                            format!("ALTER action ATTACH PARTITION cannot be performed on relation \"{}\"", table.name),
                        )
                        .with_detail("This operation is not supported for tables."));
                    }
                    check_named_action_target(ck, "ATTACH PARTITION", name)?;
                }
                _ => {}
            }
            if !at.only && alter_reaches_children(ck.catalog, table, action) {
                if let ir::AlterTableAction::AddConstraint(c) = action
                    && matches!(c.kind, ir::TableConstraintKind::Check(_) | ir::TableConstraintKind::NotNull(_))
                {
                    // Postgres binds and checks CHECK expressions and NOT NULL names/conflicts
                    // on the parent before checking ownership of the children it recurses into.
                    let b = crate::bind::Binder::new(ck.catalog, &[]);
                    // The constraint is checked again when it is added, after the columns.
                    b.relations_to_come.set(at.actions.iter().any(|a| matches!(a, ir::AlterTableAction::AddColumn { .. })));
                    let state = crate::eval::StatementState::default();
                    crate::bind::bind_alter_table(&b, table, action, &state)?;
                }
                check_owned_children(ck, table.oid, action)?;
            }
        }
    }
    Ok(())
}

/// Whether `action` recurses from `table` to its inheritance/partition children (and so needs
/// ownership of them), following PostgreSQL's per-action recursion decisions.
fn alter_reaches_children(catalog: &Catalog, table: &TableDef, action: &ir::AlterTableAction) -> bool {
    use ir::AlterTableAction as A;
    match action {
        A::AddColumn { if_not_exists, column } => !(*if_not_exists && table.column(&column.name).is_some()),
        A::DropColumn { name, .. } => table.column(name).is_some(),
        A::AlterType { column, .. } => table.column(column).is_some(),
        A::RenameColumn { .. } => true,
        A::SetNotNull { column } => table.column(column).is_some_and(|c| !c.not_null),
        A::DropNotNull { column } => table.column(column).is_some_and(|c| c.not_null && !c.not_null_no_inherit),
        A::SetDefault { .. } | A::DropDefault { .. } => true,
        A::SetStatistics { .. } | A::SetStorage { .. } => true,
        A::SetCompression { .. } => false,
        A::SetExpression { .. } | A::DropExpression { .. } => true,
        A::AddConstraint(c) => match &c.kind {
            ir::TableConstraintKind::Check(_) => !c.timing.no_inherit,
            ir::TableConstraintKind::NotNull(column) => !c.timing.no_inherit && table.column(column).is_some_and(|col| !col.not_null),
            kind => !crate::alter_table::nullable_key_columns(table, kind).is_empty(),
        },
        A::DropConstraint { name, .. } => {
            if let Some(con) = table.constraints.iter().find(|c| c.name == *name) {
                matches!(con.kind, ConstraintKind::Check { .. }) && !catalog.is_no_inherit(con.oid)
            } else {
                table.live_columns().any(|(_, c)| c.not_null && !c.not_null_no_inherit && crate::inherit::not_null_name(table, c) == *name)
            }
        }
        A::RenameConstraint { old, .. } => {
            if let Some(con) = table.constraints.iter().find(|c| c.name == *old) {
                matches!(con.kind, ConstraintKind::Check { .. }) && !catalog.is_no_inherit(con.oid)
            } else {
                table.live_columns().any(|(_, c)| c.not_null && !c.not_null_no_inherit && crate::inherit::not_null_name(table, c) == *old)
            }
        }
        _ => false,
    }
}

/// Checks an INHERIT / ATTACH PARTITION target: non-table relation kinds report the action's
/// applicability error before ownership, tables then need their owner.
fn check_named_action_target(ck: &Checker, action: &str, name: &ir::ObjectName) -> SqlResult<()> {
    let Some(rel) = ck.relation(name)? else { return Ok(()) };
    if matches!(&rel, Relation::Table(t) if t.matview.is_none()) {
        return ck.require_relation(&rel, Label::Kind);
    }
    if matches!(&rel, Relation::Index { .. }) {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("cannot open relation \"{}\"", rel.name()))
            .with_detail("This operation is not supported for indexes."));
    }
    let detail = match &rel {
        Relation::Table(t) if t.matview.is_some() => "materialized views",
        Relation::View(_) => "views",
        Relation::Sequence(_) => "sequences",
        _ => "tables",
    };
    Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action {action} cannot be performed on relation \"{}\"", rel.name()))
        .with_detail(format!("This operation is not supported for {detail}.")))
}

/// Checks ownership of every inheritance/partition descendant an ALTER TABLE action reaches,
/// in PostgreSQL's order (children by OID, depth first).
fn check_owned_children(ck: &Checker, parent: Oid, action: &ir::AlterTableAction) -> SqlResult<()> {
    let mut children: Vec<Oid> =
        ck.catalog.inherit_children(parent).into_iter().filter(|oid| ck.catalog.table_by_oid(*oid).is_some()).collect();
    children.extend(ck.catalog.partitions(parent).into_iter().map(|(t, _)| t.oid));
    children.sort_unstable();
    children.dedup();
    for oid in children {
        let Some(child) = ck.catalog.table_by_oid(oid) else { continue };
        if let ir::AlterTableAction::DropNotNull { column } = action {
            let Some(slot) = child.column_index(column) else { continue };
            if !child.columns[slot].not_null || ck.catalog.not_null_inheritance(child.oid, slot).local {
                continue;
            }
        }
        ck.require_relation(&Relation::Table(std::sync::Arc::clone(child)), Label::Kind)?;
        check_owned_children(ck, oid, action)?;
    }
    Ok(())
}

/// `ALTER TYPE ... CASCADE` does `action` to `tables`, the typed tables of the type: each has to be
/// the current role's, with the children the action reaches (`ATTypedTableRecursion`).
pub(crate) fn check_typed_tables(
    catalog: &Catalog,
    env: &SessionEnv,
    tables: &[std::sync::Arc<TableDef>],
    action: &ir::AlterTableAction,
) -> SqlResult<()> {
    let role = current_role(env);
    if is_superuser(catalog, env, &role) {
        return Ok(());
    }
    let ck = Checker { catalog, env, role };
    for t in tables {
        ck.require_relation(&Relation::Table(std::sync::Arc::clone(t)), Label::Kind)?;
        if alter_reaches_children(catalog, t, action) {
            check_owned_children(&ck, t.oid, action)?;
        }
    }
    Ok(())
}

/// Explicit schema USAGE check for a type name (`LookupExplicitNamespace`), usable where
/// the session's search-path context alone would not enforce it (direct non-superuser sessions).
pub(crate) fn check_type_usage(catalog: &Catalog, env: &SessionEnv, t: &ir::TypeName) -> SqlResult<()> {
    let role = current_role(env);
    if is_superuser(catalog, env, &role) {
        return Ok(());
    }
    Checker { catalog, env, role }.type_usage(t)
}

/// CREATE CAST ownership check, called by the executor after type resolution and pseudo-type
/// validation (which Postgres reports first).
pub(crate) fn check_cast_owner(
    catalog: &Catalog,
    env: &SessionEnv,
    source: &pgmem_types::Type,
    target: &pgmem_types::Type,
) -> SqlResult<()> {
    let role = current_role(env);
    if is_superuser(catalog, env, &role) {
        return Ok(());
    }
    Checker { catalog, env, role }.require_cast_owner(source, target)
}

fn check_alter_statistics(ck: &Checker, name: &ir::ObjectName, action: &ir::AlterStatisticsAction) -> SqlResult<()> {
    use ir::AlterStatisticsAction as A;
    let Ok(Some(st)) = crate::statistics::lookup(ck.catalog, name) else { return Ok(()) };
    match action {
        A::OwnerTo(new) => ck.owner_to(&ck.owner(st.oid), new, Some(&st.schema), not_owner("statistics object", &st.name)),
        A::SetSchema(schema) => {
            // The target schema's CREATE privilege is checked before ownership.
            ck.schema_create(schema)?;
            ck.require_statistics(&st, &st.name)
        }
        A::RenameTo(_) => ck.require_statistics(&st, &st.name),
        A::SetStatistics(_) => ck.require_statistics(&st, &name_text(name)),
    }
}

fn check_alter_collation(ck: &Checker, name: &ir::ObjectName, action: &ir::AlterCollationAction) -> SqlResult<()> {
    use ir::AlterCollationAction as A;
    ck.usage(name)?;
    let found = crate::collation::find(ck.catalog, name).ok().flatten();
    let Some((oid, (schema, base))) = found.and_then(|oid| Some((oid, crate::collation::names(ck.catalog, oid)?))) else {
        return Ok(());
    };
    match action {
        A::OwnerTo(new) => ck.owner_to(&ck.owner(oid), new, Some(&schema), not_owner("collation", &base)),
        A::RefreshVersion => ck.require_collation(name, &name_text(name)).map(drop),
        A::RenameTo(_) => {
            ck.require_collation(name, &base)?;
            ck.schema_create(&schema)
        }
        A::SetSchema(target) => {
            ck.schema_create(target)?;
            ck.require_collation(name, &base).map(drop)
        }
    }
}

/// ALTER ... SET SCHEMA: ownership, then CREATE on the target schema.
fn check_set_schema(ck: &Checker, object_type: ir::ObjectType, name: &ir::ObjectName, target: &str) -> SqlResult<()> {
    use ir::ObjectType as O;
    let found = match object_type {
        O::Type | O::Domain => ck.require_type(name)?.is_some(),
        O::Function => match ck.routine(name, None)? {
            Some(f) => ck.require_function(&f, "function").map(|()| true)?,
            None => false,
        },
        O::Schema | O::Extension => false,
        O::Table | O::View | O::MaterializedView | O::Index | O::Sequence => ck.relation_named(name, Label::Kind, |_| true)?.is_some(),
    };
    if found { ck.schema_create(target) } else { Ok(()) }
}

fn check_comment(ck: &Checker, target: &ir::CommentTarget, name: &ir::ObjectName) -> SqlResult<()> {
    use ir::CommentTarget as T;
    match target {
        T::Table | T::View | T::MaterializedView | T::Sequence | T::Index => ck.relation_named(name, Label::Kind, |_| true).map(drop),
        T::Column => {
            let table = ir::ObjectName(name.0[..name.0.len().saturating_sub(1)].to_vec());
            ck.relation_named(&table, Label::Relation, |_| true).map(drop)
        }
        T::Constraint(table) | T::Trigger(table) | T::Policy(table) | T::Rule(table) => {
            ck.relation_named(table, Label::Relation, |_| true).map(drop)
        }
        T::Schema => ck.require_schema(name.base()),
        T::Type | T::Domain => ck.require_type(name).map(drop),
        T::DomainConstraint(domain) => ck.require_type(domain).map(drop),
        T::Aggregate(types) => match ck.routine(name, Some(types))? {
            Some(f) if f.aggregate.is_some() => ck.require_function_named(&f, "aggregate", &name_text(name)),
            _ => Ok(()),
        },
        T::Function(types) => {
            let text = name_text(name);
            match ck.routine(name, types.as_deref())? {
                Some(f) => ck.require_function_named(&f, if f.procedure { "procedure" } else { "function" }, &text),
                None => Ok(()),
            }
        }
        T::Statistics => {
            ck.usage(name)?;
            let Ok(Some(st)) = crate::statistics::lookup(ck.catalog, name) else { return Ok(()) };
            ck.require_statistics(&st, &name_text(name))
        }
        T::Collation => ck.require_collation(name, &name_text(name)).map(drop),
        T::EventTrigger => ck.require_event_trigger(name.base()).map(drop),
        T::Cast(source, target) => {
            ck.type_usage(source)?;
            let Ok((s, _)) = crate::bind::resolve_type_name(ck.catalog, source) else { return Ok(()) };
            ck.type_usage(target)?;
            let Ok((t, _)) = crate::bind::resolve_type_name(ck.catalog, target) else { return Ok(()) };
            if ck.cast_exists(&s, &t) {
                ck.require_cast_owner(&s, &t)?;
            }
            Ok(())
        }
        T::Other => Ok(()),
    }
}

fn check_alter_owner(ck: &Checker, object: ir::OwnedObject, name: &ir::ObjectName, new: &str) -> SqlResult<()> {
    use ir::OwnedObject as O;
    match object {
        O::Schema => match ck.schema_owner(name.base()) {
            Some(owner) => ck.owner_to(&owner, new, None, not_owner("schema", name.base())),
            None => Ok(()),
        },
        O::Sequence | O::View | O::MaterializedView => match ck.relation(name)? {
            Some(rel) => ck.owner_to(&ck.relation_owner(&rel), new, Some(rel.schema()), not_owner(relation_kind(&rel), rel.name())),
            None => Ok(()),
        },
        O::Function | O::Procedure => match ck.routine(name, None)? {
            Some(f) => ck.owner_to(&ck.owner(f.oid), new, Some(&f.schema), not_owner("function", &f.name)),
            None => Ok(()),
        },
        O::Type | O::Domain => {
            ck.usage(name)?;
            match ck.catalog.lookup_type(name).ok().flatten() {
                Some(t) => ck.owner_to(&ck.owner(t.oid), new, Some(&t.schema), not_owner("type", &ck.type_display(&t.as_type()))),
                None => Ok(()),
            }
        }
        // Checked where it is changed: only there are the server's databases known.
        O::Database => Ok(()),
    }
}

/// CREATE TRIGGER: TRIGGER on the table, then EXECUTE on the trigger function.
fn check_create_trigger(ck: &Checker, ct: &ir::CreateTrigger) -> SqlResult<()> {
    let Some(rel) = ck.relation(&ct.table)? else { return Ok(()) };
    if !has_privilege(ck.catalog, ck.env, &ck.role, &GrantObject::Relation(rel.oid()), 't') {
        return Err(denied(relation_kind(&rel), rel.name()));
    }
    ck.usage(&ct.function)?;
    let func = ck.catalog.find_functions(&ct.function).into_iter().find(|f| f.input_types().is_empty());
    if let Some(f) = func {
        crate::roles::check_execute(ck.catalog, ck.env, &f)?;
    }
    Ok(())
}
