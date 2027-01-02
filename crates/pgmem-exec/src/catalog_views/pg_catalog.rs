//! `pg_catalog` relations.

use super::model::{
    self, Att, C_COLLATION_OID, CLASS_CLASS_OID, CONSTRAINT_CLASS_OID, DEFAULT_COLLATION_OID, INFORMATION_SCHEMA_NAMESPACE_OID, Model,
    SUPERUSER_OID, attrdef_oid, rowtype_oid,
};
use super::{Def, Spec, boolean, ch, int2, int4, name, oid, rows_of, snapshot, txt};
use crate::eval::EvalCtx;
use crate::plan::Row;
use pgmem_catalog::{GrantObject, Oid, PG_CATALOG_NAMESPACE_OID, PG_TOAST_NAMESPACE_OID, PUBLIC_NAMESPACE_OID};
use pgmem_storage::locks::RelationLock;
use pgmem_types::{RegKind, SqlResult, Type, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const PG_TYPE_DATA: &str = include_str!("pg_type.tsv");
const PG_ROLES_DATA: &str = include_str!("pg_roles.tsv");
const PG_EXTENSIONS_DATA: &str = include_str!("pg_available_extensions.tsv");

const PG_NAMESPACE: &str = "oid:oid, nspname:name, nspowner:oid, nspacl:aclitem[]";
const PG_CLASS: &str = "oid:oid, relname:name, relnamespace:oid, reltype:oid=0, reloftype:oid=0, relowner:oid=10, relam:oid=0, \
    relfilenode:oid=0, reltablespace:oid=0, relpages:int4=0, reltuples:float4=-1, relallvisible:int4=0, relallfrozen:int4=0, \
    reltoastrelid:oid=0, relhasindex:bool=f, relisshared:bool=f, relpersistence:\"char\"=p, relkind:\"char\", relnatts:int2=0, \
    relchecks:int2=0, relhasrules:bool=f, relhastriggers:bool=f, relhassubclass:bool=f, relrowsecurity:bool=f, \
    relforcerowsecurity:bool=f, relispopulated:bool=t, relreplident:\"char\"=n, relispartition:bool=f, relrewrite:oid=0, \
    relfrozenxid:xid=0, relminmxid:xid=0, relacl:aclitem[], reloptions:text[], relpartbound:pg_node_tree";
pub(super) const PG_ATTRIBUTE: &str = "attrelid:oid, attname:name, atttypid:oid, attlen:int2, attnum:int2, atttypmod:int4=-1, attndims:int2=0, \
    attbyval:bool, attalign:\"char\", attstorage:\"char\", attcompression:\"char\"=~, attnotnull:bool=f, atthasdef:bool=f, \
    atthasmissing:bool=f, attidentity:\"char\"=~, attgenerated:\"char\"=~, attisdropped:bool=f, attislocal:bool=t, \
    attinhcount:int2=0, attcollation:oid=0, attstattarget:int2, attacl:aclitem[], attoptions:text[], attfdwoptions:text[], \
    attmissingval:anyarray";
const PG_TYPE: &str = "oid:oid, typname:name, typnamespace:oid=11, typowner:oid=10, typlen:int2, typbyval:bool, typtype:\"char\"=b, \
    typcategory:\"char\", typispreferred:bool=f, typisdefined:bool=t, typdelim:\"char\", typrelid:oid=0, typsubscript:regproc, \
    typelem:oid=0, typarray:oid=0, typinput:regproc, typoutput:regproc, typreceive:regproc, typsend:regproc, typmodin:regproc, \
    typmodout:regproc, typanalyze:regproc, typalign:\"char\", typstorage:\"char\", typnotnull:bool=f, typbasetype:oid=0, \
    typtypmod:int4=-1, typndims:int4=0, typcollation:oid=0, typdefaultbin:pg_node_tree, typdefault:text, typacl:aclitem[]";
const PG_INDEX: &str = "indexrelid:oid, indrelid:oid, indnatts:int2, indnkeyatts:int2, indisunique:bool, indnullsnotdistinct:bool=f, \
    indisprimary:bool, indisexclusion:bool=f, indimmediate:bool=t, indisclustered:bool=f, indisvalid:bool=t, indcheckxmin:bool=f, \
    indisready:bool=t, indislive:bool=t, indisreplident:bool=f, indkey:int2vector, indcollation:oidvector, indclass:oidvector, \
    indoption:int2vector, indexprs:pg_node_tree, indpred:pg_node_tree";
const PG_CONSTRAINT: &str = "oid:oid, conname:name, connamespace:oid=2200, contype:\"char\", condeferrable:bool=f, condeferred:bool=f, \
    conenforced:bool=t, convalidated:bool=t, conrelid:oid, contypid:oid=0, conindid:oid=0, conparentid:oid=0, confrelid:oid=0, \
    confupdtype:\"char\"= , confdeltype:\"char\"= , confmatchtype:\"char\"= , conislocal:bool=t, coninhcount:int2=0, \
    connoinherit:bool=f, conperiod:bool=f, conkey:int2[], confkey:int2[], conpfeqop:oid[], conppeqop:oid[], conffeqop:oid[], \
    confdelsetcols:int2[], conexclop:oid[], conbin:pg_node_tree";
const PG_ATTRDEF: &str = "oid:oid, adrelid:oid, adnum:int2, adbin:pg_node_tree";
const PG_DESCRIPTION: &str = "objoid:oid, classoid:oid, objsubid:int4, description:text";
const PG_AM: &str = "oid:oid, amname:name, amhandler:regproc, amtype:\"char\"";
const PG_COLLATION: &str = "oid:oid, collname:name, collnamespace:oid=11, collowner:oid=10, collprovider:\"char\", \
    collisdeterministic:bool=t, collencoding:int4, collcollate:text, collctype:text, colllocale:text, collicurules:text, collversion:text";
const PG_DATABASE: &str = "oid:oid, datname:name, datdba:oid=10, encoding:int4=6, datlocprovider:\"char\"=b, datistemplate:bool=f, \
    datallowconn:bool=t, dathasloginevt:bool=f, datconnlimit:int4=-1, datfrozenxid:xid=0, datminmxid:xid=0, dattablespace:oid=1663, \
    datcollate:text, datctype:text, datlocale:text, daticurules:text, datcollversion:text, datacl:aclitem[]";
const PG_ROLES: &str = "rolname:name, rolsuper:bool, rolinherit:bool, rolcreaterole:bool, rolcreatedb:bool, rolcanlogin:bool, \
    rolreplication:bool, rolconnlimit:int4=-1, rolpassword:text, rolvaliduntil:timestamptz, rolbypassrls:bool, rolconfig:text[], oid:oid";
const PG_AUTHID: &str = "oid:oid, rolname:name, rolsuper:bool, rolinherit:bool, rolcreaterole:bool, rolcreatedb:bool, \
    rolcanlogin:bool, rolreplication:bool, rolbypassrls:bool, rolconnlimit:int4=-1, rolpassword:text, rolvaliduntil:timestamptz";
const PG_USER: &str = "usename:name, usesysid:oid, usecreatedb:bool, usesuper:bool, userepl:bool, usebypassrls:bool, passwd:text, \
    valuntil:timestamptz, useconfig:text[]";
const PG_TABLESPACE: &str = "oid:oid, spcname:name, spcowner:oid=10, spcacl:aclitem[], spcoptions:text[]";
const PG_LANGUAGE: &str = "oid:oid, lanname:name, lanowner:oid=10, lanispl:bool, lanpltrusted:bool, lanplcallfoid:oid=0, \
    laninline:oid=0, lanvalidator:oid=0, lanacl:aclitem[]";
const PG_EXTENSION: &str = "oid:oid, extname:name, extowner:oid=10, extnamespace:oid=11, extrelocatable:bool=f, extversion:text, \
    extconfig:oid[], extcondition:text[]";
const PG_AVAILABLE_EXTENSIONS: &str = "name:name, default_version:text, installed_version:text, comment:text";
const PG_AVAILABLE_EXTENSION_VERSIONS: &str = "name:name, version:text, installed:bool, superuser:bool, trusted:bool, \
    relocatable:bool, schema:name, requires:name[], comment:text";
const PG_OPCLASS: &str = "oid:oid, opcmethod:oid, opcname:name, opcnamespace:oid, opcowner:oid=10, opcfamily:oid, opcintype:oid, \
    opcdefault:bool, opckeytype:oid";
const PG_OPFAMILY: &str = "oid:oid, opfmethod:oid, opfname:name, opfnamespace:oid, opfowner:oid=10";
const PG_OPERATOR: &str = "oid:oid, oprname:name, oprnamespace:oid, oprowner:oid=10, oprkind:\"char\", oprcanmerge:bool, oprcanhash:bool, \
    oprleft:oid, oprright:oid, oprresult:oid, oprcom:oid, oprnegate:oid, oprcode:regproc, oprrest:regproc, oprjoin:regproc";
const PG_TABLES: &str = "schemaname:name, tablename:name, tableowner:name, tablespace:name, hasindexes:bool, hasrules:bool=f, \
    hastriggers:bool, rowsecurity:bool=f";
const PG_VIEWS: &str = "schemaname:name, viewname:name, viewowner:name, definition:text";
const PG_MATVIEWS: &str = "schemaname:name, matviewname:name, matviewowner:name, tablespace:name, hasindexes:bool, ispopulated:bool, \
    definition:text";
const PG_INDEXES: &str = "schemaname:name, tablename:name, indexname:name, tablespace:name, indexdef:text";
const PG_SEQUENCES: &str = "schemaname:name, sequencename:name, sequenceowner:name, data_type:regtype, start_value:int8, \
    min_value:int8, max_value:int8, increment_by:int8, cycle:bool=f, cache_size:int8=1, last_value:int8";
const PG_SEQUENCE: &str = "seqrelid:oid, seqtypid:oid, seqstart:int8, seqincrement:int8, seqmax:int8, seqmin:int8, seqcache:int8=1, \
    seqcycle:bool=f";
const PG_SETTINGS: &str = "name:text, setting:text, unit:text, category:text, short_desc:text, extra_desc:text, context:text, \
    vartype:text, source:text, min_val:text, max_val:text, enumvals:text[], boot_val:text, reset_val:text, sourcefile:text, \
    sourceline:int4, pending_restart:bool=f";
pub(super) const PG_PROC: &str = "oid:oid, proname:name, pronamespace:oid, proowner:oid, prolang:oid, procost:float4, prorows:float4, \
    provariadic:oid, prosupport:regproc, prokind:\"char\", prosecdef:bool, proleakproof:bool, proisstrict:bool, proretset:bool, \
    provolatile:\"char\", proparallel:\"char\", pronargs:int2, pronargdefaults:int2, prorettype:oid, proargtypes:oidvector, \
    proallargtypes:oid[], proargmodes:\"char\"[], proargnames:text[], proargdefaults:pg_node_tree, protrftypes:oid[], prosrc:text, \
    probin:text, prosqlbody:pg_node_tree, proconfig:text[], proacl:aclitem[]";
const PG_ENUM: &str = "oid:oid, enumtypid:oid, enumsortorder:float4, enumlabel:name";
pub(super) const PG_DEPEND: &str =
    "classid:oid, objid:oid, objsubid:int4, refclassid:oid, refobjid:oid, refobjsubid:int4, deptype:\"char\"";
const PG_PARAMETER_ACL: &str = "oid:oid, parname:text, paracl:aclitem[]";
const PG_DB_ROLE_SETTING: &str = "setdatabase:oid, setrole:oid, setconfig:text[]";
const PG_DEFAULT_ACL: &str = "oid:oid, defaclrole:oid, defaclnamespace:oid, defaclobjtype:\"char\", defaclacl:aclitem[]";
const PG_PARTITIONED_TABLE: &str = "partrelid:oid, partstrat:\"char\", partnatts:int2, partdefid:oid, partattrs:int2vector, \
    partclass:oidvector, partcollation:oidvector, partexprs:pg_node_tree";
const PG_STATISTIC_EXT: &str = "oid:oid, stxrelid:oid, stxname:name, stxnamespace:oid, stxowner:oid, stxkeys:int2vector, \
    stxstattarget:int2, stxkind:\"char\"[], stxexprs:pg_node_tree";
const PG_CAST: &str = "oid:oid, castsource:oid, casttarget:oid, castfunc:oid, castcontext:\"char\", castmethod:\"char\"";
const PG_CAST_DATA: &str = include_str!("pg_cast.tsv");
const PG_EVENT_TRIGGER: &str = "oid:oid, evtname:name, evtevent:name, evtowner:oid, evtfoid:oid, evtenabled:\"char\", evttags:text[]";
const PG_PUBLICATION: &str = "oid:oid, pubname:name, pubowner:oid, puballtables:bool, pubinsert:bool, pubupdate:bool, pubdelete:bool, \
    pubtruncate:bool, pubviaroot:bool, pubgencols:\"char\"";
const PG_PUBLICATION_NAMESPACE: &str = "oid:oid, pnpubid:oid, pnnspid:oid";
const PG_PUBLICATION_REL: &str = "oid:oid, prpubid:oid, prrelid:oid, prqual:pg_node_tree, prattrs:int2vector";
const PG_INHERITS: &str = "inhrelid:oid, inhparent:oid, inhseqno:int4, inhdetachpending:bool";
pub(super) const PG_TRIGGER: &str = "oid:oid, tgrelid:oid, tgparentid:oid, tgname:name, tgfoid:oid, tgtype:int2, tgenabled:\"char\", \
    tgisinternal:bool, tgconstrrelid:oid, tgconstrindid:oid, tgconstraint:oid, tgdeferrable:bool, tginitdeferred:bool, tgnargs:int2, \
    tgattr:int2vector, tgargs:bytea, tgqual:pg_node_tree, tgoldtable:name, tgnewtable:name";
const PG_RANGE: &str = "rngtypid:oid, rngsubtype:oid, rngmultitypid:oid, rngcollation:oid, rngsubopc:oid, rngcanonical:regproc, \
    rngsubdiff:regproc";
const PG_PREPARED_STATEMENTS: &str = "name:text, statement:text, prepare_time:timestamptz, parameter_types:regtype[], \
    result_types:regtype[], from_sql:bool, generic_plans:int8, custom_plans:int8";
const PG_CURSORS: &str = "name:text, statement:text, is_holdable:bool, is_binary:bool, is_scrollable:bool, creation_time:timestamptz";
const PG_LOCKS: &str = "locktype:text, database:oid, relation:oid, page:int4, tuple:int2, virtualxid:text, transactionid:xid, \
    classid:oid, objid:oid, objsubid:int2, virtualtransaction:text, pid:int4, mode:text, granted:bool, fastpath:bool, \
    waitstart:timestamptz";
const PG_STAT_ACTIVITY: &str = "datid:oid, datname:name, pid:int4, leader_pid:int4, usesysid:oid, usename:name, application_name:text, \
    client_addr:inet, client_hostname:text, client_port:int4, backend_start:timestamptz, xact_start:timestamptz, \
    query_start:timestamptz, state_change:timestamptz, wait_event_type:text, wait_event:text, state:text, backend_xid:xid, \
    backend_xmin:xid, query_id:int8, query:text, backend_type:text";
const PG_STAT_SSL: &str =
    "pid:int4, ssl:bool=f, version:text, cipher:text, bits:int4, client_dn:text, client_serial:numeric, issuer_dn:text";

macro_rules! def {
    ($name:literal, $oid:expr, $kind:literal, $spec:expr, $rows:expr) => {
        Def { schema: "pg_catalog", name: $name, oid: $oid, kind: $kind, spec: $spec, rows: $rows, fixed: true, keyed: None }
    };
    ($name:literal, $oid:expr, $kind:literal, $spec:expr, $rows:expr, keyed: $keyed:expr) => {
        Def { schema: "pg_catalog", name: $name, oid: $oid, kind: $kind, spec: $spec, rows: $rows, fixed: true, keyed: Some($keyed) }
    };
}

/// A relation whose rows may change while a query runs ([`Def::fixed`]).
macro_rules! live {
    ($name:literal, $oid:expr, $kind:literal, $spec:expr, $rows:expr) => {
        Def { schema: "pg_catalog", name: $name, oid: $oid, kind: $kind, spec: $spec, rows: $rows, fixed: false, keyed: None }
    };
}

/// The `pg_catalog` relations, with Postgres' OIDs for the catalog tables (views get stable
/// made-up ones; theirs vary between builds).
pub static DEFS: &[Def] = &[
    def!("pg_namespace", 2615, 'r', PG_NAMESPACE, pg_namespace),
    def!("pg_class", 1259, 'r', PG_CLASS, pg_class, keyed: pg_class_keyed),
    def!("pg_attribute", 1249, 'r', PG_ATTRIBUTE, pg_attribute, keyed: pg_attribute_keyed),
    def!("pg_type", 1247, 'r', PG_TYPE, pg_type),
    def!("pg_index", 2610, 'r', PG_INDEX, pg_index),
    def!("pg_constraint", 2606, 'r', PG_CONSTRAINT, pg_constraint),
    def!("pg_attrdef", 2604, 'r', PG_ATTRDEF, pg_attrdef),
    def!("pg_description", 2609, 'r', PG_DESCRIPTION, pg_description),
    def!("pg_am", 2601, 'r', PG_AM, pg_am),
    def!("pg_operator", 2617, 'r', PG_OPERATOR, pg_operator),
    def!("pg_opclass", 2616, 'r', PG_OPCLASS, pg_opclass),
    def!("pg_opfamily", 2753, 'r', PG_OPFAMILY, pg_opfamily),
    def!("pg_collation", 3456, 'r', PG_COLLATION, pg_collation),
    live!("pg_database", 1262, 'r', PG_DATABASE, pg_database),
    def!("pg_authid", 1260, 'r', PG_AUTHID, pg_authid),
    def!("pg_tablespace", 1213, 'r', PG_TABLESPACE, pg_tablespace),
    def!("pg_language", 2612, 'r', PG_LANGUAGE, pg_language),
    def!("pg_extension", 3079, 'r', PG_EXTENSION, pg_extension),
    def!("pg_proc", 1255, 'r', PG_PROC, super::routines::pg_proc, keyed: super::routines::pg_proc_keyed),
    def!("pg_enum", 3501, 'r', PG_ENUM, pg_enum),
    def!("pg_depend", 2608, 'r', PG_DEPEND, super::depend::pg_depend),
    def!("pg_rewrite", 2618, 'r', super::depend::PG_REWRITE, super::depend::pg_rewrite),
    def!("pg_inherits", 2611, 'r', PG_INHERITS, pg_inherits),
    def!("pg_default_acl", 826, 'r', PG_DEFAULT_ACL, pg_default_acl),
    live!("pg_db_role_setting", 2964, 'r', PG_DB_ROLE_SETTING, pg_db_role_setting),
    def!("pg_parameter_acl", 6243, 'r', PG_PARAMETER_ACL, pg_parameter_acl),
    def!("pg_policy", 3256, 'r', super::policies::PG_POLICY, super::policies::pg_policy),
    def!("pg_statistic_ext", 3381, 'r', PG_STATISTIC_EXT, pg_statistic_ext),
    def!("pg_cast", 2605, 'r', PG_CAST, pg_cast),
    def!("pg_aggregate", 2600, 'r', super::aggregates::PG_AGGREGATE, super::aggregates::pg_aggregate),
    def!("pg_event_trigger", 3466, 'r', PG_EVENT_TRIGGER, pg_event_trigger),
    def!("pg_publication", 6104, 'r', PG_PUBLICATION, empty),
    def!("pg_publication_namespace", 6237, 'r', PG_PUBLICATION_NAMESPACE, empty),
    def!("pg_publication_rel", 6106, 'r', PG_PUBLICATION_REL, empty),
    def!("pg_partitioned_table", 3350, 'r', PG_PARTITIONED_TABLE, pg_partitioned_table),
    def!("pg_trigger", 2620, 'r', PG_TRIGGER, super::routines::pg_trigger),
    def!("pg_range", 3541, 'r', PG_RANGE, pg_range),
    def!("pg_sequence", 2224, 'r', PG_SEQUENCE, pg_sequence),
    def!("pg_roles", 12_000, 'v', PG_ROLES, pg_roles),
    def!("pg_user", 12_014, 'v', PG_USER, pg_user),
    def!("pg_tables", 12_033, 'v', PG_TABLES, pg_tables),
    def!("pg_views", 12_028, 'v', PG_VIEWS, pg_views),
    def!("pg_matviews", 12_038, 'v', PG_MATVIEWS, pg_matviews),
    def!("pg_indexes", 12_043, 'v', PG_INDEXES, pg_indexes),
    live!("pg_sequences", 12_048, 'v', PG_SEQUENCES, pg_sequences),
    live!("pg_settings", 12_104, 'v', PG_SETTINGS, pg_settings),
    def!("pg_available_extensions", 12_081, 'v', PG_AVAILABLE_EXTENSIONS, pg_available_extensions),
    def!("pg_available_extension_versions", 12_085, 'v', PG_AVAILABLE_EXTENSION_VERSIONS, pg_available_extension_versions),
    live!("pg_prepared_statements", 12_095, 'v', PG_PREPARED_STATEMENTS, pg_prepared_statements),
    live!("pg_cursors", 12_077, 'v', PG_CURSORS, pg_cursors),
    live!("pg_locks", 12_073, 'v', PG_LOCKS, pg_locks),
    live!("pg_stat_activity", 12_226, 'v', PG_STAT_ACTIVITY, pg_stat_activity),
    live!("pg_stat_ssl", 12_253, 'v', PG_STAT_SSL, pg_stat_ssl),
    def!("pg_rules", 12_023, 'v', super::depend::PG_RULES, super::depend::pg_rules),
    def!("pg_policies", 12_018, 'v', super::policies::PG_POLICIES, super::policies::pg_policies),
];

fn pg_inherits(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    Ok(rows_of(PG_INHERITS, |s| {
        let indexes = m.indexes().into_iter().filter_map(|(_, i)| m.catalog.index_parent(i.oid).map(|p| (i.oid, p, 1)));
        m.tables()
            .into_iter()
            .filter_map(|t| m.catalog.partition_of(t.oid).map(|of| (t.oid, of.parent, 1)))
            .chain(indexes)
            .chain(m.catalog.inherit_links())
            .map(|(child, parent, seqno)| {
                s.row(vec![
                    ("inhrelid", oid(child)),
                    ("inhparent", oid(parent)),
                    ("inhseqno", Value::Int4(seqno)),
                    ("inhdetachpending", boolean(false)),
                ])
            })
            .collect()
    }))
}

/// Where an operator, operator class or family is and who owns it: with the extension that provides it, if one does.
fn provided_by(ctx: &EvalCtx, m: &Model, extension: Option<&str>) -> (Value, Value) {
    let Some(e) = extension.and_then(|e| m.catalog.extension(e)) else { return (oid(PG_CATALOG_NAMESPACE_OID), oid(SUPERUSER_OID)) };
    (oid(m.namespace(&e.schema)), oid(super::routines::owner_oid(ctx, m.catalog, e.oid)))
}

fn pg_operator(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    // Many operators have the same functions.
    let names = std::cell::RefCell::new(HashMap::new());
    let function = |o: u32| {
        let mut names = names.borrow_mut();
        let shown = || crate::reg::reg_name(RegKind::Proc, o, m.catalog, &ctx.env.user);
        Value::Reg(RegKind::Proc, o, names.entry(o).or_insert_with(shown).clone())
    };
    Ok(rows_of(PG_OPERATOR, |s| {
        let row = |o: &crate::operators::Operator| {
            let (namespace, owner) = provided_by(ctx, &m, o.extension);
            s.row(vec![
                ("oid", oid(o.oid)),
                ("oprname", name(o.name)),
                ("oprnamespace", namespace),
                ("oprowner", owner),
                ("oprkind", ch(if o.left == 0 { 'l' } else { 'b' })),
                ("oprcanmerge", boolean(o.merges)),
                ("oprcanhash", boolean(o.hashes)),
                ("oprleft", oid(o.left)),
                ("oprright", oid(o.right)),
                ("oprresult", oid(o.result)),
                ("oprcom", oid(o.commutator)),
                ("oprnegate", oid(o.negator)),
                ("oprcode", function(o.code)),
                ("oprrest", function(crate::operators::estimator(o, o.restriction))),
                ("oprjoin", function(crate::operators::estimator(o, o.join))),
            ])
        };
        crate::operators::operators(m.catalog).map(row).collect()
    }))
}

fn pg_opclass(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    Ok(rows_of(PG_OPCLASS, |s| {
        let row = |c: &crate::opclass::Opclass| {
            let (namespace, owner) = provided_by(ctx, &m, c.extension);
            s.row(vec![
                ("oid", oid(c.oid)),
                ("opcmethod", oid(c.method)),
                ("opcname", name(c.name)),
                ("opcnamespace", namespace),
                ("opcowner", owner),
                ("opcfamily", oid(c.family)),
                ("opcintype", oid(c.intype)),
                ("opcdefault", boolean(c.default)),
                ("opckeytype", oid(c.key_type)),
            ])
        };
        crate::opclass::classes(m.catalog).map(row).collect()
    }))
}

fn pg_opfamily(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    Ok(rows_of(PG_OPFAMILY, |s| {
        let row = |f: crate::opclass::Opfamily| {
            let (namespace, owner) = provided_by(ctx, &m, f.extension);
            s.row(vec![
                ("oid", oid(f.oid)),
                ("opfmethod", oid(f.method)),
                ("opfname", name(f.name)),
                ("opfnamespace", namespace),
                ("opfowner", owner),
            ])
        };
        crate::opclass::families(m.catalog).map(row).collect()
    }))
}

/// `pg_index.indclass`: the operator class of each key.
pub(crate) fn index_opclasses(catalog: &pgmem_catalog::Catalog, t: &pgmem_catalog::TableDef, idx: &pgmem_catalog::IndexDef) -> Vec<Oid> {
    if idx.opclasses.len() == idx.key_count() {
        return idx.opclasses.iter().map(|o| o.oid).collect();
    }
    let method = crate::opclass::method_oid(&idx.method).unwrap_or(403);
    let col = |c: &usize| t.columns.get(*c).map_or(0, |col| default_opclass(catalog, method, &col.ty));
    idx.columns.iter().map(col).chain(idx.exprs.iter().map(|_| 0)).collect()
}

/// `pg_index.indcollation`: per key the stored collation, or that of the column when none was
/// recorded.
pub(crate) fn index_collations(t: &pgmem_catalog::TableDef, idx: &pgmem_catalog::IndexDef) -> Vec<Oid> {
    let column = |attnum: &usize| {
        let col = attnum.checked_sub(1).and_then(|c| t.columns.get(c));
        col.map_or(0, |col| crate::bind::ddl::column_collation_oid(&col.ty, col.collation))
    };
    idx.key_attnums(t).iter().enumerate().map(|(k, a)| idx.key_options.get(k).map_or_else(|| column(a), |o| o.collation)).collect()
}

fn default_opclass(catalog: &pgmem_catalog::Catalog, method: u32, ty: &Type) -> u32 {
    crate::opclass::default_for(catalog, method, ty).map_or(0, |o| o.oid)
}

fn pg_partitioned_table(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    Ok(rows_of(PG_PARTITIONED_TABLE, |s| {
        let mut rows = Vec::new();
        for t in m.tables() {
            let Some(key) = m.catalog.partition_key(t.oid) else { continue };
            let default = m.catalog.partitions(t.oid).into_iter().find(|(_, of)| of.bound == pgmem_catalog::PartitionBound::Default);
            let attrs: Vec<Value> = key
                .parts
                .iter()
                .map(|p| match p {
                    pgmem_catalog::PartitionKeyPart::Column(slot) => Value::Int2(i16::try_from(slot + 1).unwrap_or(0)),
                    pgmem_catalog::PartitionKeyPart::Expr(_) => Value::Int2(0),
                })
                .collect();
            let exprs: Vec<String> = key
                .parts
                .iter()
                .filter_map(|p| match p {
                    pgmem_catalog::PartitionKeyPart::Expr(e) => crate::deparse::deparse_expr(m.catalog, t, e).ok(),
                    pgmem_catalog::PartitionKeyPart::Column(_) => None,
                })
                .collect();
            let n = key.parts.len();
            let binder = crate::bind::Binder::new(m.catalog, &[]);
            let method = if key.strategy == pgmem_catalog::PartitionStrategy::Hash { 405 } else { 403 };
            let classes: Vec<Value> = crate::partition::key_types(&binder, t, key)
                .unwrap_or_default()
                .iter()
                .map(|ty| Value::Oid(default_opclass(m.catalog, method, ty)))
                .collect();
            let collations: Vec<Value> =
                key.parts.iter().map(|p| oid(crate::partition::part_collation(&binder, t, p).unwrap_or_default())).collect();
            rows.push(s.row(vec![
                ("partrelid", oid(t.oid)),
                ("partstrat", ch(key.strategy.code())),
                ("partnatts", int2(n)),
                ("partdefid", oid(default.map_or(0, |(d, _)| d.oid))),
                ("partattrs", Value::Array(attrs)),
                ("partclass", Value::Array(classes)),
                ("partcollation", Value::Array(collations)),
                ("partexprs", if exprs.is_empty() { Value::Null } else { txt(exprs.join(", ")) }),
            ]));
        }
        rows
    }))
}

/// The `pg_database.oid` of a database name: the current database is 5, the templates 1
/// and 4; None for a name that is not a database here (other connections' names).
fn database_oid(ctx: &EvalCtx, name: &str) -> Option<u32> {
    match name {
        "" => Some(0),
        _ => ctx.txn.database().database_by_name(name).map(|(oid, _)| oid),
    }
}

/// `ALTER ROLE / DATABASE ... SET` entries.
fn pg_db_role_setting(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    Ok(rows_of(PG_DB_ROLE_SETTING, |s| {
        m.catalog
            .db_role_settings()
            .filter_map(|((db, role), config)| {
                Some(s.row(vec![
                    ("setdatabase", oid(database_oid(ctx, db)?)),
                    ("setrole", oid(*role)),
                    ("setconfig", Value::Array(config.iter().cloned().map(Value::Text).collect())),
                ]))
            })
            .collect()
    }))
}

/// The parameters `GRANT ... ON PARAMETER` gave privileges on.
fn pg_parameter_acl(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let mut names: Vec<&str> = Vec::new();
    for g in m.catalog.grants() {
        if let GrantObject::Parameter(p) = &g.object
            && !names.contains(&p.as_str())
        {
            names.push(p);
        }
    }
    Ok(rows_of(PG_PARAMETER_ACL, |s| {
        let row = |(i, p): (usize, &&str)| {
            s.row(vec![
                ("oid", oid(u32::try_from(75_000 + i).unwrap_or(75_000))),
                ("parname", txt(*p)),
                ("paracl", crate::roles::acl_value(m.catalog, ctx.env, &GrantObject::Parameter((*p).to_owned()))),
            ])
        };
        names.iter().enumerate().map(row).collect()
    }))
}

/// A role's `ALTER ROLE ... SET` entries (`rolconfig`, `useconfig`): NULL when none.
fn role_config(ctx: &EvalCtx, role: u32) -> Value {
    let config = ctx.txn.catalog_rows().db_role_setting("", role);
    if config.is_empty() { Value::Null } else { Value::Array(config.iter().cloned().map(Value::Text).collect()) }
}

/// `ALTER DEFAULT PRIVILEGES` entries; each ACL lists PUBLIC first, then grantees by role OID.
fn pg_default_acl(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let role_oid = |name: &str| if name.is_empty() { 0 } else { crate::reg::role_oid(m.catalog, &ctx.env.user, name).unwrap_or(0) };
    let mut entries: Vec<_> = m.catalog.default_privileges().iter().collect();
    entries.sort_by(|a, b| (role_oid(&a.role), &a.schema, a.kind).cmp(&(role_oid(&b.role), &b.schema, b.kind)));
    Ok(rows_of(PG_DEFAULT_ACL, |s| {
        entries
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let mut items: Vec<_> = d.items.iter().collect();
                items.sort_by_key(|x| role_oid(&x.grantee));
                let acl = items
                    .into_iter()
                    .map(|x| pgmem_types::acl::AclItem {
                        grantee: x.grantee.clone(),
                        grantor: Some(d.role.clone()),
                        privileges: x.privileges.clone(),
                        grantable: x.grantable.clone(),
                    })
                    .map(|item| Value::Text(item.to_string()))
                    .collect();
                s.row(vec![
                    ("oid", oid(u32::try_from(70_000 + i).unwrap_or(70_000))),
                    ("defaclrole", oid(role_oid(&d.role))),
                    ("defaclnamespace", oid(d.schema.as_deref().map_or(0, |sc| m.namespace(sc)))),
                    ("defaclobjtype", ch(d.kind)),
                    ("defaclacl", Value::Array(acl)),
                ])
            })
            .collect()
    }))
}

fn empty(_: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(Vec::new())
}

/// Builtin type facts recorded from Postgres 18 (`pg_type.tsv`, by `scripts/record-catalog.sh`):
/// `pg_catalog`'s types and the domains of `information_schema`, without the row types.
pub struct BuiltinType<'a> {
    pub fields: Vec<&'a str>,
}

impl BuiltinType<'_> {
    pub fn oid(&self) -> u32 {
        self.fields[0].parse().unwrap_or(0)
    }
    fn field(&self, i: usize) -> &str {
        self.fields.get(i).copied().unwrap_or("")
    }
    pub fn len(&self) -> i16 {
        self.field(2).parse().unwrap_or(-1)
    }
    pub fn byval(&self) -> bool {
        self.field(3) == "t"
    }
    pub fn align(&self) -> char {
        self.field(15).chars().next().unwrap_or('i')
    }
    pub fn storage(&self) -> char {
        self.field(16).chars().next().unwrap_or('x')
    }
    pub fn category(&self) -> char {
        self.field(5).chars().next().unwrap_or('U')
    }
    pub fn is_preferred(&self) -> bool {
        self.field(6) == "t"
    }
    pub fn input_function(&self) -> &str {
        self.field(9)
    }
    pub fn output_function(&self) -> &str {
        self.field(10)
    }
    pub fn collation(&self) -> u32 {
        self.field(17).parse().unwrap_or(0)
    }
    /// Whether it is an array type (`typelem <> 0 AND typlen = -1`).
    pub fn is_array(&self) -> bool {
        self.len() == -1 && !matches!(self.field(7), "" | "0")
    }
    pub fn name(&self) -> &str {
        self.field(1)
    }
    pub fn array_oid(&self) -> u32 {
        self.field(8).parse().unwrap_or(0)
    }
    /// `typdefault`.
    pub fn default(&self) -> Option<&str> {
        Some(self.field(24)).filter(|d| !d.is_empty())
    }
    /// The type a domain is over, and the type modifier it gives it.
    pub fn domain_base(&self) -> Option<(&'static BuiltinType<'static>, i32)> {
        Some((builtin_type(self.field(22).parse().ok()?)?, self.field(23).parse().unwrap_or(-1)))
    }
}

pub fn builtin_types() -> &'static [BuiltinType<'static>] {
    static TYPES: OnceLock<Vec<BuiltinType<'static>>> = OnceLock::new();
    TYPES.get_or_init(|| PG_TYPE_DATA.lines().filter(|l| !l.is_empty()).map(|l| BuiltinType { fields: l.split('\t').collect() }).collect())
}

pub fn builtin_type(type_oid: u32) -> Option<&'static BuiltinType<'static>> {
    static BY_OID: OnceLock<HashMap<u32, &'static BuiltinType<'static>>> = OnceLock::new();
    BY_OID.get_or_init(|| builtin_types().iter().rev().map(|t| (t.oid(), t)).collect()).get(&type_oid).copied()
}

/// Storage facts of a type: (typlen, typbyval, typalign, typstorage, typcollation).
pub fn type_storage(t: &Type) -> (i16, bool, char, char, u32) {
    match t {
        Type::Enum(_) => return (4, true, 'i', 'p', 0),
        Type::Domain(o) => {
            let (len, byval, align, storage, collation) = type_storage(&t.base());
            return (len, byval, align, storage, pgmem_types::usertype::domain_collation(*o).unwrap_or(collation));
        }
        Type::Composite(_) | Type::Record => return (-1, false, 'd', 'x', 0),
        Type::Range(o) | Type::Multirange(o) if pgmem_types::range::entry(*o).is_none() => {
            let align = if type_storage(&pgmem_types::range::subtype(*o)).2 == 'd' { 'd' } else { 'i' };
            return (-1, false, align, 'x', 0);
        }
        Type::Array(e) if builtin_type(e.oid()).is_none() => {
            let align = if type_storage(e).2 == 'd' { 'd' } else { 'i' };
            return (-1, false, align, 'x', type_storage(e).4);
        }
        Type::CiText => return (-1, false, 'i', 'x', DEFAULT_COLLATION_OID),
        _ => {}
    }
    match builtin_type(t.oid()) {
        Some(b) => (b.len(), b.byval(), b.align(), b.storage(), b.collation()),
        None => (-1, false, 'i', 'x', 0),
    }
}

pub(super) fn regproc(name: &str) -> Value {
    Value::Reg(RegKind::Proc, super::builtin_proc_oid(name).unwrap_or(0), name.to_owned())
}

fn pg_namespace(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let mut all: Vec<(String, u32, String)> = [
        ("pg_toast", PG_TOAST_NAMESPACE_OID),
        ("pg_catalog", PG_CATALOG_NAMESPACE_OID),
        ("information_schema", INFORMATION_SCHEMA_NAMESPACE_OID),
    ]
    .into_iter()
    .map(|(n, o)| (n.to_owned(), o, ctx.env.user.clone()))
    .collect();
    all.extend(m.catalog.schemas().map(|sc| (sc.name.clone(), sc.oid, sc.owner.clone())));
    all.sort_by_key(|(_, o, _)| *o);
    Ok(rows_of(PG_NAMESPACE, |s| {
        all.iter()
            .map(|(n, o, owner)| {
                s.row(vec![
                    ("oid", oid(*o)),
                    ("nspname", name(n)),
                    ("nspowner", owner_oid(ctx, &m, owner)),
                    ("nspacl", crate::roles::acl_value(m.catalog, ctx.env, &GrantObject::Schema(n.clone()))),
                ])
            })
            .collect()
    }))
}

/// The OID of the role that owns an object (the bootstrap superuser's once it is gone).
pub(super) fn owner_oid(ctx: &EvalCtx, m: &Model, owner: &str) -> Value {
    oid(crate::reg::role_oid(m.catalog, &ctx.env.user, owner).unwrap_or(SUPERUSER_OID))
}

/// A relation's `relacl` (NULL while it has its default privileges).
fn acl(ctx: &EvalCtx, m: &Model, rel: u32) -> Value {
    crate::roles::acl_value(m.catalog, ctx.env, &GrantObject::Relation(rel))
}

/// The OID of a table's synthesized TOAST relation (derived from the table's OID, like the
/// other catalog objects pgmem does not store separately).
const TOAST_OID_BASE: Oid = 0x3000_0000;

pub(crate) fn toast_oid(table: Oid) -> Oid {
    TOAST_OID_BASE.wrapping_add(table)
}

fn class_row(s: &Spec, o: u32, relname: &str, ns: u32, kind: char, natts: usize, extra: Vec<(&'static str, Value)>) -> Row {
    let mut vals =
        vec![("oid", oid(o)), ("relname", name(relname)), ("relnamespace", oid(ns)), ("relkind", ch(kind)), ("relnatts", int2(natts))];
    vals.extend(extra);
    s.row(vals)
}

fn pg_class(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(class_rows(ctx, |_| true))
}

/// The `pg_class` rows of `oids` (#427): a schema tool resolves each column default's sequence
/// with `WHERE c.oid = to_regclass(...)`, one query per column, and making every row of
/// `pg_class` for each made those queries grow with the square of the schema.
fn pg_class_keyed(ctx: &EvalCtx, oids: &[u32]) -> SqlResult<Vec<Row>> {
    Ok(class_rows(ctx, |o| oids.contains(&o)))
}

/// The rows of `pg_class` whose OID `want` accepts, in the order of the whole relation.
fn class_rows(ctx: &EvalCtx, want: impl Fn(u32) -> bool) -> Vec<Row> {
    let m = snapshot(ctx);
    let triggers = std::cell::OnceCell::new();
    let s = Spec::parse(PG_CLASS);
    let mut rows = Vec::new();
    for t in m.tables() {
        let toast = if t.has_toast_relation { toast_oid(t.oid) } else { 0 };
        if !want(t.oid) && !(t.has_toast_relation && want(toast)) {
            continue;
        }
        let checks = t.constraints.iter().filter(|c| c.contype() == 'c').count();
        let partitioned = m.catalog.is_partitioned(t.oid);
        let bound = crate::partition::partition_bound_text(m.catalog, t);
        let persistence = if t.schema.starts_with("pg_temp_") {
            't'
        } else if t.unlogged {
            'u'
        } else {
            'p'
        };
        if want(t.oid) {
            let triggers = triggers.get_or_init(|| fk_tables(&m));
            rows.push(class_row(
                &s,
                t.oid,
                &t.name,
                m.namespace(&t.schema),
                if t.matview.is_some() {
                    'm'
                } else if partitioned {
                    'p'
                } else {
                    'r'
                },
                t.columns.len(),
                vec![
                    ("reltype", oid(rowtype_oid(t.oid))),
                    ("reloftype", oid(t.of_type.unwrap_or(0))),
                    ("relam", oid(if partitioned { 0 } else { 2 })),
                    ("relfilenode", oid(if partitioned { 0 } else { ctx.txn.filenode(t.oid) })),
                    ("reltoastrelid", oid(toast)),
                    ("relacl", acl(ctx, &m, t.oid)),
                    ("reloptions", crate::reloptions::as_value(&t.reloptions)),
                    ("relispartition", boolean(bound.is_some())),
                    ("relpartbound", bound.map_or(Value::Null, txt)),
                    ("relhasindex", boolean(!t.indexes.is_empty())),
                    ("relhasrules", boolean(t.matview.is_some() || m.catalog.rules().any(|r| r.table == t.oid))),
                    ("relispopulated", boolean(t.matview.as_ref().is_none_or(|mv| mv.populated))),
                    ("relchecks", int2(checks)),
                    ("relhassubclass", boolean(m.catalog.had_inherit_children(t.oid))),
                    ("relhastriggers", boolean(triggers.contains(&t.oid) || !m.catalog.table_triggers(t.oid).is_empty())),
                    ("relrowsecurity", boolean(m.catalog.row_security(t.oid).0)),
                    ("relforcerowsecurity", boolean(m.catalog.row_security(t.oid).1)),
                    ("relreplident", ch(t.replident)),
                    ("relpersistence", ch(persistence)),
                ],
            ));
        }
        if t.has_toast_relation && want(toast) {
            rows.push(class_row(
                &s,
                toast,
                &format!("pg_toast_{}", t.oid),
                PG_TOAST_NAMESPACE_OID,
                't',
                3,
                vec![
                    ("relam", oid(2)),
                    ("relfilenode", oid(ctx.txn.filenode(toast))),
                    ("relhasindex", boolean(true)),
                    ("relpersistence", ch(persistence)),
                    ("reloptions", crate::reloptions::as_value(&t.toast_reloptions)),
                ],
            ));
        }
    }
    for v in m.views().into_iter().filter(|v| want(v.oid)) {
        rows.push(class_row(
            &s,
            v.oid,
            &v.name,
            m.namespace(&v.schema),
            'v',
            v.columns.len(),
            vec![
                ("reltype", oid(rowtype_oid(v.oid))),
                ("relacl", acl(ctx, &m, v.oid)),
                temp_persistence(&v.schema),
                ("relhasrules", boolean(true)),
                ("reloptions", crate::reloptions::as_value(&v.reloptions)),
            ],
        ));
    }
    for seq in m.sequences().into_iter().filter(|seq| want(seq.oid)) {
        rows.push(class_row(
            &s,
            seq.oid,
            &seq.name,
            m.namespace(&seq.schema),
            'S',
            3,
            vec![("relfilenode", oid(ctx.txn.filenode(seq.oid))), ("relacl", acl(ctx, &m, seq.oid)), temp_persistence(&seq.schema)],
        ));
    }
    for t in m.catalog.types() {
        if let pgmem_catalog::TypeDefKind::Composite { relid, .. } = &t.kind
            && want(*relid)
        {
            let natts = t.kind.attributes().len();
            let extra = vec![("reltype", oid(t.oid)), temp_persistence(&t.schema)];
            rows.push(class_row(&s, *relid, &t.name, m.namespace(&t.schema), 'c', natts, extra));
        }
    }
    for (t, idx) in m.indexes().into_iter().filter(|(_, idx)| want(idx.oid)) {
        let natts = idx.columns.len() + idx.exprs.len() + idx.include.len();
        let partitioned = m.catalog.is_partitioned(t.oid);
        rows.push(class_row(
            &s,
            idx.oid,
            &idx.name,
            m.namespace(&t.schema),
            if partitioned { 'I' } else { 'i' },
            natts,
            vec![
                ("relam", oid(crate::opclass::method_oid(&idx.method).unwrap_or(403))),
                ("relfilenode", oid(if partitioned { 0 } else { ctx.txn.filenode(idx.oid) })),
                ("relispartition", boolean(m.catalog.index_parent(idx.oid).is_some())),
                ("relhassubclass", boolean(m.catalog.had_inherit_children(idx.oid))),
                temp_persistence(&t.schema),
                ("reloptions", crate::reloptions::as_value(&idx.reloptions)),
            ],
        ));
    }
    for d in super::defs().filter(|d| want(d.oid)) {
        let ns = if d.schema == "pg_catalog" { PG_CATALOG_NAMESPACE_OID } else { INFORMATION_SCHEMA_NAMESPACE_OID };
        let natts = Spec::parse(d.spec).columns().len();
        let mut extra = vec![("reltype", oid(super::rowtypes::row_type_of(d)))];
        if d.kind == 'r' {
            extra.extend([("relam", oid(2)), ("relfilenode", oid(d.oid))]);
        }
        rows.push(class_row(&s, d.oid, d.name, ns, d.kind, natts, extra));
    }
    // Owners other than the session user.
    let cols = s.columns();
    if let (Some(oid_col), Some(owner_col)) = (cols.iter().position(|(n, _)| n == "oid"), cols.iter().position(|(n, _)| n == "relowner")) {
        for row in &mut rows {
            let owner = match &row[oid_col] {
                Value::Oid(o) => m.catalog.owner(*o).and_then(|n| crate::reg::role_oid(m.catalog, &ctx.env.user, n)),
                _ => None,
            };
            if let Some(o) = owner {
                row[owner_col] = oid(o);
            }
        }
    }
    rows
}

/// `relpersistence` of a relation in `schema`: `t` in a session's temporary schema.
fn temp_persistence(schema: &str) -> (&'static str, Value) {
    ("relpersistence", ch(if schema.starts_with("pg_temp_") { 't' } else { 'p' }))
}

/// Tables with foreign keys in either direction (Postgres implements them with triggers).
fn fk_tables(m: &Model) -> std::collections::HashSet<u32> {
    let mut out = std::collections::HashSet::new();
    for c in m.constraints().iter().filter(|c| c.contype == 'f') {
        out.insert(c.table.oid);
        out.insert(c.confrelid);
    }
    out
}

fn att_row(s: &Spec, relid: u32, a: &Att) -> Row {
    att_row_collated(s, relid, a, a.column.and_then(|c| c.collation))
}

/// [`att_row`] with the attribute's own `COLLATE` (None: its type's collation).
fn att_row_collated(s: &Spec, relid: u32, a: &Att, own_collation: Option<u32>) -> Row {
    let (len, byval, align, storage, _) = type_storage(&a.ty);
    let column = a.column;
    let collation = crate::bind::ddl::column_collation_oid(&a.ty, own_collation);
    let mut vals = vec![
        ("attrelid", oid(relid)),
        ("attname", name(&a.name)),
        ("atttypid", oid(if a.dropped { 0 } else { a.ty.oid() })),
        ("attlen", Value::Int2(len)),
        ("attnum", int2(a.attnum)),
        ("atttypmod", Value::Int4(a.typmod)),
        ("attndims", Value::Int2(a.ndims)),
        ("attbyval", boolean(byval)),
        ("attalign", ch(align)),
        ("attstorage", ch(column.and_then(|c| c.storage).unwrap_or(storage))),
        ("attcompression", ch(column.and_then(|c| c.compression).unwrap_or('\0'))),
        ("attnotnull", boolean(a.not_null)),
        ("attisdropped", boolean(a.dropped)),
        ("attcollation", oid(collation)),
    ];
    if let Some(c) = column {
        vals.push(("attstattarget", c.stattarget.map_or(Value::Null, Value::Int2)));
        vals.push(("atthasdef", boolean(!c.dropped && (c.written_default().is_some() || c.generated.is_some()))));
        vals.push(("atthasmissing", boolean(!c.dropped && c.has_missing())));
        vals.push(("attidentity", ch(model::identity_char(Some(c)))));
        vals.push(("attgenerated", ch(if c.generated.is_some() { c.generated_kind.attgenerated() } else { '\0' })));
    }
    s.row(vals)
}

/// The system columns every table has (`ctid`, `xmin`, ...), with Postgres' attributes.
pub(super) fn system_att_rows(s: &Spec, relid: u32) -> Vec<Row> {
    [("tableoid", -6, 26, 4, true, 'i'), ("cmax", -5, 29, 4, true, 'i'), ("xmax", -4, 28, 4, true, 'i')]
        .into_iter()
        .chain([("cmin", -3, 29, 4, true, 'i'), ("xmin", -2, 28, 4, true, 'i'), ("ctid", -1, 27, 6, false, 's')])
        .map(|(n, num, typ, len, byval, align)| {
            s.row(vec![
                ("attrelid", oid(relid)),
                ("attname", name(n)),
                ("atttypid", oid(typ)),
                ("attlen", Value::Int2(len)),
                ("attnum", Value::Int2(num)),
                ("attbyval", boolean(byval)),
                ("attalign", ch(align)),
                ("attstorage", ch('p')),
                ("attnotnull", boolean(true)),
            ])
        })
        .collect()
}

fn pg_attribute(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(attribute_rows(ctx, |_| true))
}

/// The columns of the relations `oids`: a schema tool reads them one relation at a time, and the
/// system relations alone have thousands.
fn pg_attribute_keyed(ctx: &EvalCtx, oids: &[u32]) -> SqlResult<Vec<Row>> {
    Ok(attribute_rows(ctx, |o| oids.contains(&o)))
}

/// The rows of `pg_attribute` whose relation `want` accepts, in the order of the whole relation.
fn attribute_rows(ctx: &EvalCtx, want: impl Fn(u32) -> bool) -> Vec<Row> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_ATTRIBUTE);
    let mut rows = super::builtin::attribute_rows(&want);
    // Column privileges (`attacl`) of table and view columns.
    let attacl = s.columns().iter().position(|(n, _)| n == "attacl");
    let with_acl = |relid: u32, a: &Att| {
        let mut row = att_row(&s, relid, a);
        if let (Some(i), Ok(attnum)) = (attacl, i16::try_from(a.attnum))
            && !a.dropped
        {
            row[i] = crate::roles::column_acl(m.catalog, relid, attnum);
        }
        row
    };
    let stattarget = s.columns().iter().position(|(n, _)| n == "attstattarget");
    let local = s.columns().iter().position(|(n, _)| n == "attislocal");
    let inhcount = s.columns().iter().position(|(n, _)| n == "attinhcount");
    for t in m.tables().into_iter().filter(|t| want(t.oid)) {
        rows.extend(system_att_rows(&s, t.oid));
        rows.extend(Model::table_atts(t).iter().map(|a| {
            let mut row = with_acl(t.oid, a);
            let inh = m.catalog.column_inheritance(t.oid, a.attnum - 1);
            if let (Some(l), Some(c)) = (local, inhcount) {
                row[l] = boolean(inh.local);
                row[c] = Value::Int2(inh.count);
            }
            row
        }));
    }
    for v in m.views().into_iter().filter(|v| want(v.oid)) {
        rows.extend(m.view_atts(v).iter().map(|a| with_acl(v.oid, a)));
    }
    for seq in m.sequences().into_iter().filter(|seq| want(seq.oid)) {
        rows.extend(Model::sequence_atts(seq).iter().map(|a| att_row(&s, seq.oid, a)));
    }
    for t in m.catalog.types() {
        if let pgmem_catalog::TypeDefKind::Composite { relid, .. } = &t.kind
            && want(*relid)
        {
            for (i, (f, dropped)) in t.kind.attributes().into_iter().enumerate() {
                let a = Att {
                    attnum: i + 1,
                    name: f.name.clone(),
                    ty: f.ty.clone(),
                    typmod: f.typmod,
                    ndims: f.ndims,
                    not_null: false,
                    dropped,
                    column: None,
                };
                rows.push(att_row_collated(&s, *relid, &a, f.collation));
            }
        }
    }
    for (t, idx) in m.indexes().into_iter().filter(|(_, idx)| want(idx.oid)) {
        rows.extend(Model::index_atts(t, idx).iter().map(|a| {
            let mut row = att_row(&s, idx.oid, a);
            if let (Some(i), Some(Some(target))) = (stattarget, idx.stattargets.get(a.attnum - 1)) {
                row[i] = Value::Int2(*target);
            }
            row
        }));
    }
    rows
}

fn pg_type(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_TYPE);
    let default = |b: &BuiltinType| b.default().map_or(Value::Null, txt);
    let mut rows: Vec<Row> = builtin_types()
        .iter()
        .map(|b| {
            let f = |i: usize| b.field(i).to_owned();
            let o = |i: usize| oid(b.field(i).parse().unwrap_or(0));
            s.row(vec![
                ("oid", oid(b.oid())),
                ("typname", name(b.field(1))),
                ("typlen", Value::Int2(b.len())),
                ("typbyval", boolean(b.byval())),
                ("typtype", ch(b.field(4).chars().next().unwrap_or('b'))),
                ("typcategory", ch(b.field(5).chars().next().unwrap_or('U'))),
                ("typispreferred", boolean(b.field(6) == "t")),
                ("typdelim", ch(b.field(20).chars().next().unwrap_or(','))),
                ("typnamespace", oid(super::builtin::namespace(b.field(21)))),
                ("typbasetype", o(22)),
                ("typtypmod", Value::Int4(b.field(23).parse().unwrap_or(-1))),
                ("typdefaultbin", default(b)),
                ("typdefault", default(b)),
                ("typelem", o(7)),
                ("typarray", o(8)),
                ("typinput", regproc(&f(9))),
                ("typoutput", regproc(&f(10))),
                ("typreceive", regproc(&f(11))),
                ("typsend", regproc(&f(12))),
                ("typmodin", regproc(&f(13))),
                ("typmodout", regproc(&f(14))),
                ("typalign", ch(b.align())),
                ("typstorage", ch(b.storage())),
                ("typcollation", oid(b.collation())),
                ("typsubscript", regproc(&f(18))),
                ("typanalyze", regproc(&f(19))),
            ])
        })
        .collect();
    // Every table and view has a composite row type of the same name.
    let user = m
        .tables()
        .into_iter()
        .map(|t| (t.oid, t.name.as_str(), t.schema.as_str()))
        .chain(m.views().into_iter().map(|v| (v.oid, v.name.as_str(), v.schema.as_str())))
        .map(|(o, name, schema)| (o, name, schema, rowtype_oid(o), super::model::rowtype_array_oid(o), m.catalog.array_type_name(o, name)));
    let system = super::system_row_types().iter().map(|t| {
        let relid = if let pgmem_types::usertype::UserKind::Composite { relid, .. } = &t.kind { *relid } else { 0 };
        (relid, t.name.as_str(), t.schema.as_str(), t.oid, t.array_oid, pgmem_catalog::default_array_name(&t.name))
    });
    for (relid, relname, schema, row_type, array_type, array_name) in system.chain(user) {
        rows.push(s.row(vec![
            ("oid", oid(row_type)),
            ("typname", name(relname)),
            ("typnamespace", oid(m.namespace(schema))),
            ("typlen", Value::Int2(-1)),
            ("typbyval", boolean(false)),
            ("typtype", ch('c')),
            ("typcategory", ch('C')),
            ("typdelim", ch(',')),
            ("typrelid", oid(relid)),
            ("typarray", oid(array_type)),
            ("typinput", regproc("record_in")),
            ("typoutput", regproc("record_out")),
            ("typreceive", regproc("record_recv")),
            ("typsend", regproc("record_send")),
            ("typmodin", regproc("-")),
            ("typmodout", regproc("-")),
            ("typsubscript", regproc("-")),
            ("typanalyze", regproc("-")),
            ("typalign", ch('d')),
            ("typstorage", ch('x')),
        ]));
        // ... and its array type.
        rows.push(s.row(vec![
            ("oid", oid(array_type)),
            ("typname", name(&array_name)),
            ("typnamespace", oid(m.namespace(schema))),
            ("typlen", Value::Int2(-1)),
            ("typbyval", boolean(false)),
            ("typcategory", ch('A')),
            ("typdelim", ch(',')),
            ("typelem", oid(row_type)),
            ("typinput", regproc("array_in")),
            ("typoutput", regproc("array_out")),
            ("typreceive", regproc("array_recv")),
            ("typsend", regproc("array_send")),
            ("typmodin", regproc("-")),
            ("typmodout", regproc("-")),
            ("typsubscript", regproc("array_subscript_handler")),
            ("typanalyze", regproc("array_typanalyze")),
            ("typalign", ch('d')),
            ("typstorage", ch('x')),
        ]));
    }
    for t in m.catalog.types() {
        rows.extend(user_type_rows(&s, ctx, m.catalog, t));
    }
    rows.extend(extension_type_rows(&s, &m));
    set_type_owners(ctx, &m, &s, &mut rows);
    Ok(rows)
}

/// Fills `typowner` and `typacl` of the types another role than the session user owns, or that
/// have an ACL.
fn set_type_owners(ctx: &EvalCtx, m: &Model, s: &Spec, rows: &mut [Row]) {
    let columns = s.columns();
    let at = |name: &str| columns.iter().position(|(n, _)| n == name);
    let (Some(oid_col), Some(owner_col), Some(acl_col)) = (at("oid"), at("typowner"), at("typacl")) else { return };
    for row in rows {
        let Value::Oid(o) = row[oid_col] else { continue };
        row[owner_col] = owner_oid(ctx, m, &crate::roles::type_owner(m.catalog, ctx.env, o));
        row[acl_col] = crate::roles::acl_value(m.catalog, ctx.env, &GrantObject::Type(o));
    }
}

/// A varlena base or array type row (ranges, multiranges, extension types).
#[allow(clippy::too_many_arguments)]
fn varlena_type_row(
    s: &Spec,
    o: u32,
    typname: &str,
    namespace: u32,
    typtype: char,
    category: char,
    elem: u32,
    array: u32,
    io: &str,
    align: char,
) -> Row {
    let analyze = match io {
        "array" => "array_typanalyze",
        "range" => "range_typanalyze",
        "multirange" => "multirange_typanalyze",
        _ => "-",
    };
    s.row(vec![
        ("oid", oid(o)),
        ("typname", name(typname)),
        ("typnamespace", oid(namespace)),
        ("typlen", Value::Int2(-1)),
        ("typbyval", boolean(false)),
        ("typtype", ch(typtype)),
        ("typcategory", ch(category)),
        ("typdelim", ch(',')),
        ("typelem", oid(elem)),
        ("typarray", oid(array)),
        ("typinput", regproc(&format!("{io}_in"))),
        ("typoutput", regproc(&format!("{io}_out"))),
        ("typreceive", regproc(&format!("{io}_recv"))),
        ("typsend", regproc(&format!("{io}_send"))),
        ("typmodin", regproc("-")),
        ("typmodout", regproc("-")),
        ("typsubscript", regproc(if category == 'A' { "array_subscript_handler" } else { "-" })),
        ("typanalyze", regproc(analyze)),
        ("typalign", ch(align)),
        ("typstorage", ch('x')),
    ])
}

/// citext / hstore, once their extension is installed (in its schema).
fn extension_type_rows(s: &Spec, m: &Model) -> Vec<Row> {
    let mut rows = Vec::new();
    for (ext, o, typname, category) in
        [("citext", pgmem_types::CITEXT_OID, "citext", 'S'), ("hstore", pgmem_types::HSTORE_OID, "hstore", 'U')]
    {
        let Some(e) = m.catalog.extension(ext) else { continue };
        let ns = m.namespace(&e.schema);
        rows.push(varlena_type_row(s, o, typname, ns, 'b', category, 0, o + 1, typname, 'i'));
        rows.push(varlena_type_row(s, o + 1, &format!("_{typname}"), ns, 'b', 'A', o, 0, "array", 'i'));
    }
    rows
}

/// The `pg_range` row of a user-defined range type.
fn user_range_row(s: &Spec, catalog: &pgmem_catalog::Catalog, t: &pgmem_catalog::TypeDef) -> Option<Row> {
    let pgmem_catalog::TypeDefKind::Range { subtype, opclass, collation, subdiff, multirange } = &t.kind else { return None };
    let subdiff = match subdiff {
        None => regproc("-"),
        Some(pgmem_catalog::SubtypeDiff::Builtin(f)) => regproc(f),
        Some(pgmem_catalog::SubtypeDiff::User(f)) => {
            let shown = catalog.function_by_oid(*f).map_or_else(|| f.to_string(), |f| crate::functions::visible_name(catalog, f));
            Value::Reg(RegKind::Proc, *f, shown)
        }
    };
    Some(s.row(vec![
        ("rngtypid", oid(t.oid)),
        ("rngsubtype", oid(subtype.oid())),
        ("rngmultitypid", oid(*multirange)),
        ("rngcollation", oid(*collation)),
        ("rngsubopc", oid(*opclass)),
        ("rngcanonical", regproc("-")),
        ("rngsubdiff", subdiff),
    ]))
}

fn pg_range(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    Ok(rows_of(PG_RANGE, |s| {
        pgmem_types::range::RANGES
            .iter()
            .map(|(sub, r, multirange, _, _, rname, _)| {
                let discrete = matches!(sub, Type::Int4 | Type::Int8 | Type::Date);
                let canonical = if discrete { format!("{rname}_canonical") } else { "-".to_owned() };
                s.row(vec![
                    ("rngtypid", oid(*r)),
                    ("rngsubtype", oid(sub.oid())),
                    ("rngmultitypid", oid(*multirange)),
                    ("rngcollation", oid(0)),
                    ("rngsubopc", oid(default_opclass(m.catalog, 403, sub))),
                    ("rngcanonical", regproc(&canonical)),
                    ("rngsubdiff", regproc(&format!("{rname}_subdiff"))),
                ])
            })
            .chain(m.catalog.types().filter_map(|t| user_range_row(s, m.catalog, t)))
            .collect()
    }))
}

/// The `pg_type` rows of a user type and of its array type, as `TypeCreate` fills them.
fn user_type_rows(s: &Spec, ctx: &EvalCtx, catalog: &pgmem_catalog::Catalog, t: &pgmem_catalog::TypeDef) -> Vec<Row> {
    use pgmem_catalog::TypeDefKind;
    let common = |vals: &mut Vec<(&'static str, Value)>| {
        vals.extend([
            ("typnamespace", oid(catalog.namespace_oid(&t.schema).unwrap_or(PUBLIC_NAMESPACE_OID))),
            ("typowner", oid(super::routines::owner_oid(ctx, catalog, t.oid))),
            ("typdelim", ch(',')),
            ("typmodin", regproc("-")),
            ("typmodout", regproc("-")),
        ]);
    };
    let mut vals: Vec<(&'static str, Value)> =
        vec![("oid", oid(t.oid)), ("typname", name(&t.name)), ("typtype", ch(t.typtype())), ("typarray", oid(t.array_oid))];
    common(&mut vals);
    let collation = match &t.kind {
        TypeDefKind::Domain { collation, .. } => *collation,
        _ => 0,
    };
    let align = match &t.kind {
        TypeDefKind::Enum { .. } => {
            vals.extend([
                ("typlen", Value::Int2(4)),
                ("typbyval", boolean(true)),
                ("typcategory", ch('E')),
                ("typinput", regproc("enum_in")),
                ("typoutput", regproc("enum_out")),
                ("typreceive", regproc("enum_recv")),
                ("typsend", regproc("enum_send")),
                ("typsubscript", regproc("-")),
                ("typanalyze", regproc("-")),
                ("typalign", ch('i')),
                ("typstorage", ch('p')),
            ]);
            'i'
        }
        TypeDefKind::Composite { relid, .. } => {
            vals.extend([
                ("typlen", Value::Int2(-1)),
                ("typbyval", boolean(false)),
                ("typcategory", ch('C')),
                ("typrelid", oid(*relid)),
                ("typinput", regproc("record_in")),
                ("typoutput", regproc("record_out")),
                ("typreceive", regproc("record_recv")),
                ("typsend", regproc("record_send")),
                ("typsubscript", regproc("-")),
                ("typanalyze", regproc("-")),
                ("typalign", ch('d')),
                ("typstorage", ch('x')),
            ]);
            'd'
        }
        TypeDefKind::Range { subtype, .. } | TypeDefKind::Multirange { subtype, .. } => {
            let io = if t.typtype() == 'r' { "range" } else { "multirange" };
            // Aligned like the subtype, at least int.
            let align = if type_storage(subtype).2 == 'd' { 'd' } else { 'i' };
            vals.extend([
                ("typlen", Value::Int2(-1)),
                ("typbyval", boolean(false)),
                ("typcategory", ch('R')),
                ("typinput", regproc(&format!("{io}_in"))),
                ("typoutput", regproc(&format!("{io}_out"))),
                ("typreceive", regproc(&format!("{io}_recv"))),
                ("typsend", regproc(&format!("{io}_send"))),
                ("typsubscript", regproc("-")),
                ("typanalyze", regproc(&format!("{io}_typanalyze"))),
                ("typalign", ch(align)),
                ("typstorage", ch('x')),
            ]);
            align
        }
        TypeDefKind::Domain { base, typmod, not_null, default, typdefault, ndims, .. } => {
            let (len, byval, align, storage, _) = type_storage(base);
            // A domain over a domain inherits/copies its default expression cooked to the
            // ultimate base type (Postgres' CoerceToDomain is transparent in ruleutils), so
            // `'sad'` on `b_mood AS a_mood AS app.mood` prints `'sad'::app.mood`, not
            // `'sad'::public.a_mood`.
            // I/O functions come from the ultimate (non-domain) base type.
            let b = builtin_type(base.base().oid());
            let fname = |i: usize, fallback: &str| b.as_ref().map_or_else(|| fallback.to_owned(), |b| b.field(i).to_owned());
            let default_text =
                default.as_ref().and_then(|d| crate::deparse::deparse_domain_default(catalog, &t.schema, base, *typmod, d).ok().flatten());
            vals.extend([
                ("typlen", Value::Int2(len)),
                ("typbyval", boolean(byval)),
                ("typcategory", ch(base.category())),
                ("typinput", regproc("domain_in")),
                ("typoutput", regproc(&fname(10, "record_out"))),
                ("typreceive", regproc("domain_recv")),
                ("typsend", regproc(&fname(12, "record_send"))),
                ("typsubscript", regproc(&fname(18, "-"))),
                ("typanalyze", regproc(&fname(19, "-"))),
                ("typalign", ch(align)),
                ("typstorage", ch(storage)),
                ("typnotnull", boolean(not_null.is_some())),
                ("typbasetype", oid(base.oid())),
                ("typtypmod", Value::Int4(*typmod)),
                ("typndims", Value::Int4(*ndims)),
                ("typcollation", oid(collation)),
                // `pg_get_expr(typdefaultbin, 0)` deparses under the reading search_path
                // (pgmem's node trees are their deparsed text);
                // `typdefault` is the text stored when the default was set.
                ("typdefaultbin", default_text.map_or(Value::Null, Value::Text)),
                ("typdefault", typdefault.clone().map_or(Value::Null, Value::Text)),
            ]);
            align
        }
    };
    let mut arr: Vec<(&'static str, Value)> = vec![
        ("oid", oid(t.array_oid)),
        ("typname", name(&catalog.array_type_name(t.oid, &t.name))),
        ("typlen", Value::Int2(-1)),
        ("typbyval", boolean(false)),
        ("typtype", ch('b')),
        ("typcategory", ch('A')),
        ("typelem", oid(t.oid)),
        ("typinput", regproc("array_in")),
        ("typoutput", regproc("array_out")),
        ("typreceive", regproc("array_recv")),
        ("typsend", regproc("array_send")),
        ("typsubscript", regproc("array_subscript_handler")),
        ("typanalyze", regproc("array_typanalyze")),
        ("typalign", ch(if align == 'd' { 'd' } else { 'i' })),
        ("typstorage", ch('x')),
        ("typcollation", oid(collation)),
    ];
    common(&mut arr);
    vec![s.row(vals), s.row(arr)]
}

fn pg_enum(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_ENUM);
    let mut rows = Vec::new();
    for t in m.catalog.types() {
        if let pgmem_catalog::TypeDefKind::Enum { labels } = &t.kind {
            for l in labels {
                rows.push(s.row(vec![
                    ("oid", oid(l.oid)),
                    ("enumtypid", oid(t.oid)),
                    ("enumsortorder", Value::Float4(l.sort)),
                    ("enumlabel", name(&l.label)),
                ]));
            }
        }
    }
    Ok(rows)
}

fn pg_index(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_INDEX);
    Ok(m.indexes()
        .into_iter()
        .map(|(t, idx)| {
            let attnums = idx.key_attnums(t);
            let mut keys: Vec<Value> = attnums.iter().map(|a| int2(*a)).collect();
            let nkey = keys.len();
            let collations: Vec<Value> = index_collations(t, idx).into_iter().map(oid).collect();
            let options: Vec<Value> = (0..nkey).map(|k| Value::Int2(idx.key_options.get(k).map_or(0, |o| o.indoption()))).collect();
            keys.extend(idx.include.iter().map(|c| int2(c + 1)));
            let n = keys.len();
            let classes: Vec<Value> = index_opclasses(m.catalog, t, idx).into_iter().map(oid).collect();
            let exprs = (!idx.exprs.is_empty()).then(|| {
                idx.true_exprs(t).map(|e| crate::deparse::deparse_expr(m.catalog, t, e).unwrap_or_default()).collect::<Vec<_>>().join(", ")
            });
            let pred = idx.predicate.as_ref().map(|p| crate::deparse::deparse_predicate(m.catalog, t, p).unwrap_or_default());
            s.row(vec![
                ("indexrelid", oid(idx.oid)),
                ("indrelid", oid(t.oid)),
                ("indnatts", int2(n)),
                ("indnkeyatts", int2(nkey)),
                ("indisunique", boolean(idx.unique)),
                ("indnullsnotdistinct", boolean(idx.nulls_not_distinct)),
                ("indisprimary", boolean(idx.primary)),
                ("indisvalid", boolean(idx.valid)),
                ("indisready", boolean(idx.ready)),
                ("indisclustered", boolean(idx.clustered)),
                ("indisreplident", boolean(idx.replica)),
                ("indkey", Value::Array(keys)),
                ("indcollation", Value::Array(collations)),
                ("indclass", Value::Array(classes)),
                ("indoption", Value::Array(options)),
                ("indexprs", exprs.map_or(Value::Null, txt)),
                ("indpred", pred.map_or(Value::Null, txt)),
            ])
        })
        .collect())
}

/// `pg_statistic_ext`: the extended statistics objects.
fn pg_statistic_ext(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let cat = ctx.txn.catalog_rows();
    let s = Spec::parse(PG_STATISTIC_EXT);
    let all = roles(ctx);
    Ok(cat
        .statistics()
        .map(|st| {
            let owner = crate::roles::owner_of(cat, ctx.env, st.oid);
            let owner_oid = all.iter().find(|(_, n, _, _)| *n == owner).map_or(SUPERUSER_OID, |(o, _, _, _)| *o);
            let exprs = crate::statistics::expressions(cat, st.oid).map(|e| e.join(", "));
            s.row(vec![
                ("oid", oid(st.oid)),
                ("stxrelid", oid(st.table)),
                ("stxname", name(&st.name)),
                ("stxnamespace", oid(cat.namespace_oid(&st.schema).unwrap_or(0))),
                ("stxowner", oid(owner_oid)),
                ("stxkeys", int2_array(&st.columns.iter().map(|c| c + 1).collect::<Vec<_>>())),
                ("stxstattarget", st.target.map_or(Value::Null, Value::Int2)),
                ("stxkind", Value::Array(st.kinds.iter().map(|k| Value::Text(k.to_string())).collect())),
                ("stxexprs", exprs.map_or(Value::Null, txt)),
            ])
        })
        .collect())
}

/// `pg_cast`: the builtin casts recorded from Postgres 18, those of the installed extensions and the
/// ones `CREATE CAST` made.
fn pg_cast(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let s = Spec::parse(PG_CAST);
    let mut rows: Vec<Row> = PG_CAST_DATA
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let n = |i: usize| f.get(i).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            let c = |i: usize| f.get(i).and_then(|v| v.chars().next()).unwrap_or('e');
            s.row(vec![
                ("oid", oid(n(0))),
                ("castsource", oid(n(1))),
                ("casttarget", oid(n(2))),
                ("castfunc", oid(n(3))),
                ("castcontext", ch(c(4))),
                ("castmethod", ch(c(5))),
            ])
        })
        .collect();
    let catalog = ctx.txn.catalog_rows();
    for c in crate::extensions::extension_casts().iter().filter(|c| catalog.extension(c.extension).is_some()) {
        rows.push(s.row(vec![
            ("oid", oid(c.oid)),
            ("castsource", oid(c.source)),
            ("casttarget", oid(c.target)),
            ("castfunc", oid(c.function)),
            ("castcontext", ch(c.context)),
            ("castmethod", ch(c.method())),
        ]));
    }
    for c in catalog.casts() {
        rows.push(s.row(vec![
            ("oid", oid(c.oid)),
            ("castsource", oid(c.source.oid())),
            ("casttarget", oid(c.target.oid())),
            ("castfunc", oid(c.function.unwrap_or(0))),
            ("castcontext", ch(c.context)),
            ("castmethod", ch(c.method)),
        ]));
    }
    Ok(rows)
}

fn int2_array(attnums: &[usize]) -> Value {
    Value::Array(attnums.iter().map(|a| int2(*a)).collect())
}

/// A constraint of a domain, as `pg_constraint` records it.
pub struct DomainCon {
    pub oid: Oid,
    pub name: String,
    pub contype: char,
    pub validated: bool,
    /// The CHECK expression as ruleutils prints it (`(VALUE > 0)`); None for NOT NULL.
    pub check: Option<String>,
}

impl DomainCon {
    /// `pg_get_constraintdef`: a CHECK added `NOT VALID` and not yet validated says so.
    pub fn def(&self) -> String {
        let mut def = match &self.check {
            Some(e) => format!("CHECK ({e})"),
            None => "NOT NULL".to_owned(),
        };
        if !self.validated {
            def.push_str(" NOT VALID");
        }
        def
    }
}

/// The constraints of a domain: its NOT NULL (recorded since Postgres 17), then its CHECKs.
pub fn domain_constraints(catalog: &pgmem_catalog::Catalog, t: &pgmem_catalog::TypeDef) -> Vec<DomainCon> {
    let pgmem_catalog::TypeDefKind::Domain { base, typmod, not_null, checks, .. } = &t.kind else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(name) = not_null {
        out.push(DomainCon { oid: domain_not_null_oid(t.oid), name: name.clone(), contype: 'n', validated: true, check: None });
    }
    for c in checks {
        let check = crate::deparse::deparse_domain_check(catalog, &t.schema, base, *typmod, &c.expr).unwrap_or_default();
        out.push(DomainCon { oid: c.oid, name: c.name.clone(), contype: 'c', validated: c.validated, check: Some(check) });
    }
    out
}

/// The OID of a domain's NOT NULL constraint (pgmem stores its name, not a constraint).
pub fn domain_not_null_oid(domain: Oid) -> Oid {
    0x7000_0000_u32.wrapping_add(domain)
}

fn pg_constraint(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_CONSTRAINT);
    let mut domain_rows = Vec::new();
    for t in m.catalog.types() {
        for c in domain_constraints(m.catalog, t) {
            let mut vals = vec![
                ("oid", oid(c.oid)),
                ("conname", name(&c.name)),
                ("connamespace", oid(m.namespace(&t.schema))),
                ("contype", ch(c.contype)),
                ("conrelid", oid(0)),
                ("contypid", oid(t.oid)),
                ("convalidated", boolean(c.validated)),
            ];
            if let Some(e) = c.check {
                vals.push(("conbin", txt(e)));
            }
            domain_rows.push(s.row(vals));
        }
    }
    let mut rows: Vec<Row> = m
        .constraints()
        .iter()
        .map(|c| {
            let mut vals = vec![
                ("oid", oid(c.oid)),
                ("conname", name(&c.name)),
                ("connamespace", oid(m.namespace(&c.table.schema))),
                ("contype", ch(c.contype)),
                ("conrelid", oid(c.table.oid)),
                ("conindid", oid(c.conindid)),
                ("conparentid", oid(c.parent)),
                // A CHECK may use no column.
                ("conkey", if c.conkey.is_empty() { Value::Null } else { int2_array(&c.conkey) }),
            ];
            let (islocal, inhcount, noinherit) = crate::inherit::constraint_flags(m.catalog, c.table.oid, c.oid, c.contype, &c.conkey);
            vals.extend([("conislocal", boolean(islocal)), ("coninhcount", Value::Int2(inhcount)), ("connoinherit", boolean(noinherit))]);
            let (deferrable, deferred, validated) = c.flags();
            vals.extend([("condeferrable", boolean(deferrable)), ("condeferred", boolean(deferred)), ("convalidated", boolean(validated))]);
            if c.contype == 'f' {
                vals.extend([
                    ("confrelid", oid(c.confrelid)),
                    ("confupdtype", ch(c.on_update)),
                    ("confdeltype", ch(c.on_delete)),
                    (
                        "confmatchtype",
                        ch(if matches!(c.kind, Some(pgmem_catalog::ConstraintKind::ForeignKey { match_full: true, .. })) {
                            'f'
                        } else {
                            's'
                        }),
                    ),
                    ("confkey", int2_array(&c.confkey)),
                ]);
            }
            if let Some(pgmem_catalog::ConstraintKind::Check { expr }) = c.kind {
                vals.push(("conbin", txt(crate::deparse::deparse_predicate(m.catalog, c.table, expr).unwrap_or_default())));
            }
            s.row(vals)
        })
        .collect();
    rows.extend(domain_rows);
    // A constraint trigger is a constraint of its table, named as the trigger was when created.
    for t in m.catalog.triggers().filter(|t| t.constraint != 0) {
        let Some(table) = m.catalog.table_by_oid(t.table) else { continue };
        rows.push(s.row(vec![
            ("oid", oid(t.constraint)),
            ("conname", name(&t.constraint_name)),
            ("connamespace", oid(m.namespace(&table.schema))),
            ("contype", ch('t')),
            ("conrelid", oid(table.oid)),
            ("conindid", oid(0)),
            ("conislocal", boolean(true)),
            ("coninhcount", Value::Int2(0)),
            ("connoinherit", boolean(true)),
            ("condeferrable", boolean(t.deferrable)),
            ("condeferred", boolean(t.initially_deferred)),
            ("convalidated", boolean(true)),
        ]));
    }
    Ok(rows)
}

fn pg_attrdef(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_ATTRDEF);
    let mut rows = Vec::new();
    for t in m.tables() {
        for (i, c) in t.live_columns() {
            let Some(text) = crate::deparse::deparse_column_expr(m.catalog, t, c).ok().flatten() else { continue };
            rows.push(s.row(vec![
                ("oid", oid(attrdef_oid(t.oid, i + 1))),
                ("adrelid", oid(t.oid)),
                ("adnum", int2(i + 1)),
                // pgmem keeps the deparsed text here, with the column's number; pg_get_expr returns it.
                ("adbin", txt(crate::deparse::column_expr_tree(i + 1, &text))),
            ]));
        }
    }
    Ok(rows)
}

fn object_exists(m: &Model, classoid: u32, objoid: u32) -> bool {
    match classoid {
        CLASS_CLASS_OID => m.catalog.relation_by_oid(objoid).is_some() || m.catalog.composite_by_relid(objoid).is_some(),
        CONSTRAINT_CLASS_OID => {
            m.constraint_by_oid(objoid).is_some()
                || m.catalog.triggers().any(|t| t.constraint == objoid)
                || m.catalog.types().any(|t| domain_constraints(m.catalog, t).iter().any(|c| c.oid == objoid))
        }
        _ => true,
    }
}

fn pg_description(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_DESCRIPTION);
    Ok(m.catalog
        .comments()
        .filter(|((class, obj, _), _)| object_exists(&m, *class, *obj))
        .map(|((class, obj, sub), text)| {
            s.row(vec![
                ("objoid", oid(*obj)),
                ("classoid", oid(*class)),
                ("objsubid", Value::Int4(*sub)),
                ("description", txt(text.clone())),
            ])
        })
        .collect())
}

fn pg_am(_: &EvalCtx) -> SqlResult<Vec<Row>> {
    let rows = [(2, "heap", "heap_tableam_handler", 't'), (403, "btree", "bthandler", 'i'), (405, "hash", "hashhandler", 'i')]
        .into_iter()
        .chain([(783, "gist", "gisthandler", 'i'), (2742, "gin", "ginhandler", 'i'), (3580, "brin", "brinhandler", 'i')])
        .chain([(4000, "spgist", "spghandler", 'i')]);
    Ok(rows_of(PG_AM, |s| {
        rows.map(|(o, n, h, t)| s.row(vec![("oid", oid(o)), ("amname", name(n)), ("amhandler", regproc(h)), ("amtype", ch(t))])).collect()
    }))
}

fn pg_collation(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let builtin = [
        (DEFAULT_COLLATION_OID, "default", 'd', -1, None, None),
        (811, "pg_c_utf8", 'b', 6, None, Some("C.UTF-8")),
        (C_COLLATION_OID, "C", 'c', -1, Some("C"), None),
        (951, "POSIX", 'c', -1, Some("POSIX"), None),
        (962, "ucs_basic", 'b', 6, None, Some("C")),
        (963, "unicode", 'i', -1, None, Some("und")),
        (6411, "pg_unicode_fast", 'b', 6, None, Some("PG_UNICODE_FAST")),
    ];
    let opt = |v: Option<&str>| v.map_or(Value::Null, txt);
    let mut rows = Vec::new();
    let s = Spec::parse(PG_COLLATION);
    for (o, n, provider, encoding, libc, locale) in builtin {
        rows.push(s.row(vec![
            ("oid", oid(o)),
            ("collname", name(n)),
            ("collprovider", ch(provider)),
            ("collencoding", Value::Int4(encoding)),
            ("collcollate", opt(libc)),
            ("collctype", opt(libc)),
            ("colllocale", opt(locale)),
            ("collversion", opt(crate::collation::actual_version_by_oid(m.catalog, o)?.as_deref())),
        ]));
    }
    rows.extend(crate::collation::imported::all().iter().map(|c| {
        s.row(vec![
            ("oid", oid(c.oid)),
            ("collname", name(c.name)),
            ("collprovider", ch(if c.libc.is_some() { 'c' } else { 'i' })),
            ("collencoding", Value::Int4(if c.libc.is_some() { 6 } else { -1 })),
            ("collcollate", opt(c.libc)),
            ("collctype", opt(c.libc)),
            ("colllocale", opt(c.icu())),
            ("collversion", opt(c.version)),
        ])
    }));
    rows.extend(m.catalog.collations().map(|c| {
        s.row(vec![
            ("oid", oid(c.oid)),
            ("collname", name(&c.name)),
            ("collnamespace", oid(m.namespace(&c.schema))),
            ("collowner", oid(super::routines::owner_oid(ctx, m.catalog, c.oid))),
            ("collprovider", ch(c.provider)),
            ("collisdeterministic", boolean(c.deterministic)),
            ("collencoding", Value::Int4(c.encoding)),
            ("collcollate", opt(c.collate.as_deref())),
            ("collctype", opt(c.ctype.as_deref())),
            ("colllocale", opt(c.locale.as_deref())),
            ("collicurules", opt(c.rules.as_deref())),
            ("collversion", opt(c.version.as_deref())),
        ])
    }));
    Ok(rows)
}

fn pg_event_trigger(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    Ok(rows_of(PG_EVENT_TRIGGER, |s| {
        m.catalog
            .event_triggers()
            .map(|t| {
                let tags = if t.tags.is_empty() { Value::Null } else { Value::Array(t.tags.iter().cloned().map(Value::Text).collect()) };
                s.row(vec![
                    ("oid", oid(t.oid)),
                    ("evtname", name(&t.name)),
                    ("evtevent", name(&t.event)),
                    ("evtowner", oid(super::routines::owner_oid(ctx, m.catalog, t.oid))),
                    ("evtfoid", oid(t.function)),
                    ("evtenabled", ch(t.enabled)),
                    ("evttags", tags),
                ])
            })
            .collect()
    }))
}

fn pg_database(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let dbs = ctx.txn.database().database_names();
    let catalog = ctx.txn.catalog_rows();
    let owner =
        |db: &str| catalog.database_owner(db).and_then(|o| crate::reg::role_oid(catalog, &ctx.env.user, o)).unwrap_or(SUPERUSER_OID);
    Ok(rows_of(PG_DATABASE, |s| {
        dbs.into_iter()
            .map(|(o, n, template)| {
                s.row(vec![
                    ("oid", oid(o)),
                    ("datname", name(&n)),
                    ("datdba", oid(owner(&n))),
                    ("datistemplate", boolean(template)),
                    ("datallowconn", boolean(o != 4)),
                    ("datcollate", txt("C.UTF-8")),
                    ("datctype", txt("C.UTF-8")),
                    ("datlocale", txt("C.UTF-8")),
                ])
            })
            .collect()
    }))
}

/// A predefined role (`pg_read_all_data`, ...): its OID.
pub fn predefined_role(name: &str) -> Option<u32> {
    PG_ROLES_DATA.lines().filter(|l| !l.is_empty()).find_map(|l| {
        let f: Vec<&str> = l.split('\t').collect();
        (f.get(1) == Some(&name)).then(|| f[0].parse().unwrap_or(0))
    })
}

/// A predefined role's name by OID.
pub fn predefined_role_name(oid: u32) -> Option<&'static str> {
    PG_ROLES_DATA.lines().filter(|l| !l.is_empty()).find_map(|l| {
        let mut f = l.split('\t');
        let o = f.next()?;
        (o.parse() == Ok(oid)).then(|| f.next()).flatten()
    })
}

/// (oid, name, super, inherit, createrole, createdb, canlogin, replication, bypassrls,
/// connection limit): the session user, the predefined roles, then created roles.
fn roles(ctx: &EvalCtx) -> Vec<(u32, String, [bool; 7], i32)> {
    let mut out = vec![(SUPERUSER_OID, ctx.env.user.clone(), [true; 7], -1)];
    for l in PG_ROLES_DATA.lines().filter(|l| !l.is_empty()) {
        let f: Vec<&str> = l.split('\t').collect();
        let b = |i: usize| f.get(i).is_some_and(|v| *v == "t");
        out.push((f[0].parse().unwrap_or(0), f[1].to_owned(), [b(2), b(3), b(4), b(5), b(6), b(7), b(8)], -1));
    }
    for r in ctx.txn.catalog_rows().roles() {
        out.push((
            r.oid,
            r.name.clone(),
            [r.superuser, r.inherit, r.createrole, r.createdb, r.login, r.replication, r.bypassrls],
            r.connlimit,
        ));
    }
    out
}

fn pg_roles(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let all = roles(ctx);
    Ok(rows_of(PG_ROLES, |s| {
        all.iter()
            .map(|(o, n, f, limit)| {
                s.row(vec![
                    ("rolname", name(n)),
                    ("rolconnlimit", int4(i64::from(*limit))),
                    ("rolsuper", boolean(f[0])),
                    ("rolinherit", boolean(f[1])),
                    ("rolcreaterole", boolean(f[2])),
                    ("rolcreatedb", boolean(f[3])),
                    ("rolcanlogin", boolean(f[4])),
                    ("rolreplication", boolean(f[5])),
                    ("rolbypassrls", boolean(f[6])),
                    ("rolpassword", txt("********")),
                    ("rolconfig", role_config(ctx, *o)),
                    ("oid", oid(*o)),
                ])
            })
            .collect()
    }))
}

fn pg_authid(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let all = roles(ctx);
    Ok(rows_of(PG_AUTHID, |s| {
        all.iter()
            .map(|(o, n, f, limit)| {
                s.row(vec![
                    ("oid", oid(*o)),
                    ("rolconnlimit", int4(i64::from(*limit))),
                    ("rolname", name(n)),
                    ("rolsuper", boolean(f[0])),
                    ("rolinherit", boolean(f[1])),
                    ("rolcreaterole", boolean(f[2])),
                    ("rolcreatedb", boolean(f[3])),
                    ("rolcanlogin", boolean(f[4])),
                    ("rolreplication", boolean(f[5])),
                    ("rolbypassrls", boolean(f[6])),
                ])
            })
            .collect()
    }))
}

fn pg_user(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(rows_of(PG_USER, |s| {
        vec![s.row(vec![
            ("usename", name(&ctx.env.user)),
            ("usesysid", oid(SUPERUSER_OID)),
            ("usecreatedb", boolean(true)),
            ("usesuper", boolean(true)),
            ("userepl", boolean(true)),
            ("usebypassrls", boolean(true)),
            ("passwd", txt("********")),
            ("useconfig", role_config(ctx, SUPERUSER_OID)),
        ])]
    }))
}

fn pg_tablespace(_: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(rows_of(PG_TABLESPACE, |s| {
        vec![
            s.row(vec![("oid", oid(1663)), ("spcname", name("pg_default"))]),
            s.row(vec![("oid", oid(1664)), ("spcname", name("pg_global"))]),
        ]
    }))
}

fn pg_language(_: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(rows_of(PG_LANGUAGE, |s| {
        [
            (12, "internal", false, false),
            (13, "c", false, false),
            (14, "sql", false, true),
            (super::depend::PLPGSQL_LANGUAGE_OID, "plpgsql", true, true),
        ]
        .into_iter()
        .map(|(o, n, pl, trusted)| {
            s.row(vec![("oid", oid(o)), ("lanname", name(n)), ("lanispl", boolean(pl)), ("lanpltrusted", boolean(trusted))])
        })
        .collect()
    }))
}

/// An extension Postgres 18 ships: (name, default version).
pub fn available_extension(ext: &str) -> Option<(&'static str, &'static str)> {
    extension_row(ext).map(|[n, v, _]| (n, v))
}

/// An extension's name, default version and comment.
fn extension_row(ext: &str) -> Option<[&'static str; 3]> {
    PG_EXTENSIONS_DATA.lines().find_map(|l| {
        let mut f = l.splitn(3, '\t');
        let n = f.next()?;
        (n == ext).then_some([n, f.next()?, f.next()?])
    })
}

fn pg_extension(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    Ok(rows_of(PG_EXTENSION, |s| {
        let mut rows =
            vec![s.row(vec![("oid", oid(super::depend::PLPGSQL_EXTENSION_OID)), ("extname", name("plpgsql")), ("extversion", txt("1.0"))])];
        for e in m.catalog.extensions() {
            rows.push(s.row(vec![
                ("oid", oid(e.oid)),
                ("extname", name(&e.name)),
                ("extowner", oid(super::routines::owner_oid(ctx, m.catalog, e.oid))),
                ("extnamespace", oid(m.namespace(&e.schema))),
                ("extversion", txt(e.version.clone())),
                ("extrelocatable", boolean(crate::ext_alter::relocatable(&e.name))),
            ]));
        }
        rows
    }))
}

fn pg_available_extensions(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let catalog = ctx.txn.catalog_rows();
    Ok(rows_of(PG_AVAILABLE_EXTENSIONS, |s| {
        PG_EXTENSIONS_DATA
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                let f: Vec<&str> = l.splitn(3, '\t').collect();
                let get = |i: usize| f.get(i).copied().unwrap_or("");
                let installed = match catalog.extension(get(0)) {
                    Some(e) => txt(e.version.clone()),
                    None if get(0) == "plpgsql" => txt(get(1)),
                    None => Value::Null,
                };
                s.row(vec![
                    ("name", name(get(0))),
                    ("default_version", txt(get(1))),
                    ("installed_version", installed),
                    ("comment", txt(get(2))),
                ])
            })
            .collect()
    }))
}

fn pg_available_extension_versions(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let catalog = ctx.txn.catalog();
    Ok(rows_of(PG_AVAILABLE_EXTENSION_VERSIONS, |s| {
        crate::ext_alter::all_versions()
            .map(|v| {
                let installed = catalog.extension(v.name).map_or(v.name == "plpgsql", |e| e.version == v.version);
                let requires = |r: &str| Value::Array(r.split(',').map(name).collect());
                let mut cols = vec![
                    ("name", name(v.name)),
                    ("version", txt(v.version)),
                    ("installed", boolean(installed)),
                    ("superuser", boolean(v.superuser)),
                    ("trusted", boolean(v.trusted)),
                    ("relocatable", boolean(v.relocatable)),
                    ("comment", extension_row(v.name).map_or(Value::Null, |[_, _, comment]| txt(comment))),
                ];
                cols.extend(v.schema.map(|n| ("schema", name(n))));
                cols.extend(v.requires.map(|r| ("requires", requires(r))));
                s.row(cols)
            })
            .collect()
    }))
}

fn pg_sequence(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_SEQUENCE);
    Ok(m.sequences()
        .into_iter()
        .map(|seq| {
            s.row(vec![
                ("seqrelid", oid(seq.oid)),
                ("seqtypid", oid(model::sequence_type(seq).oid())),
                ("seqstart", Value::Int8(seq.start)),
                ("seqincrement", Value::Int8(seq.increment)),
                ("seqmax", Value::Int8(seq.max)),
                ("seqmin", Value::Int8(seq.min)),
                ("seqcache", Value::Int8(seq.cache)),
                ("seqcycle", Value::Bool(seq.cycle)),
            ])
        })
        .collect())
}

fn pg_tables(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let triggers = fk_tables(&m);
    let s = Spec::parse(PG_TABLES);
    Ok(m.tables()
        .into_iter()
        .filter(|t| t.matview.is_none())
        .map(|t| {
            s.row(vec![
                ("schemaname", name(&t.schema)),
                ("tablename", name(&t.name)),
                ("tableowner", name(&crate::roles::owner_of(m.catalog, ctx.env, t.oid))),
                ("hasindexes", boolean(!t.indexes.is_empty())),
                ("hastriggers", boolean(triggers.contains(&t.oid))),
                ("rowsecurity", boolean(m.catalog.row_security(t.oid).0)),
            ])
        })
        .collect())
}

fn pg_views(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_VIEWS);
    Ok(m.views()
        .into_iter()
        .map(|v| {
            s.row(vec![
                ("schemaname", name(&v.schema)),
                ("viewname", name(&v.name)),
                ("viewowner", name(&ctx.env.user)),
                ("definition", txt(crate::deparse::deparse_view(m.catalog, v).unwrap_or_default())),
            ])
        })
        .collect())
}

fn pg_matviews(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_MATVIEWS);
    Ok(m.tables()
        .into_iter()
        .filter_map(|t| t.matview.as_ref().map(|mv| (t, mv)))
        .map(|(t, mv)| {
            let definition = crate::deparse::deparse_matview(m.catalog, t).and_then(Result::ok).unwrap_or_default();
            s.row(vec![
                ("schemaname", name(&t.schema)),
                ("matviewname", name(&t.name)),
                ("matviewowner", name(&ctx.env.user)),
                ("hasindexes", boolean(!t.indexes.is_empty())),
                ("ispopulated", boolean(mv.populated)),
                ("definition", txt(definition)),
            ])
        })
        .collect())
}

fn pg_indexes(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_INDEXES);
    Ok(m.indexes()
        .into_iter()
        .map(|(t, idx)| {
            s.row(vec![
                ("schemaname", name(&t.schema)),
                ("tablename", name(&t.name)),
                ("indexname", name(&idx.name)),
                ("indexdef", txt(model::index_def(&m, t, idx))),
            ])
        })
        .collect())
}

fn pg_sequences(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_SEQUENCES);
    Ok(m.sequences()
        .into_iter()
        .map(|seq| {
            let ty = model::sequence_type(seq);
            let last = ctx.txn.database().sequence_last_value(seq).map_or(Value::Null, Value::Int8);
            s.row(vec![
                ("schemaname", name(&seq.schema)),
                ("sequencename", name(&seq.name)),
                ("sequenceowner", name(&ctx.env.user)),
                ("data_type", Value::Reg(RegKind::Type, ty.oid(), ty.name())),
                ("start_value", Value::Int8(seq.start)),
                ("min_value", Value::Int8(seq.min)),
                ("max_value", Value::Int8(seq.max)),
                ("increment_by", Value::Int8(seq.increment)),
                ("cycle", Value::Bool(seq.cycle)),
                ("cache_size", Value::Int8(seq.cache)),
                ("last_value", last),
            ])
        })
        .collect())
}

fn pg_settings(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let s = Spec::parse(PG_SETTINGS);
    let opt = |v: Option<&str>| v.map_or(Value::Null, txt);
    let mut rows = Vec::new();
    for d in crate::settings::defs() {
        let key = d.name.to_ascii_lowercase();
        let reset = ctx.env.reset_value(&key);
        let value = ctx.state.setting(ctx.env, &key).or_else(|| reset.clone());
        let source = if ctx.env.settings.get(&key).is_some_and(|v| reset.as_ref() != Some(v)) {
            "session"
        } else {
            ctx.env.session_defaults.get(&key).map_or("default", |(_, source)| source)
        };
        let enumvals = if d.enumvals.is_empty() {
            Value::Null
        } else {
            Value::Array(d.enumvals.iter().map(|e| Value::Text((*e).to_owned())).collect())
        };
        rows.push(s.row(vec![
            ("name", txt(d.name)),
            ("setting", opt(value.as_deref())),
            ("unit", opt(d.unit)),
            ("category", txt(d.category)),
            ("short_desc", opt(d.short_desc)),
            ("extra_desc", opt(d.extra_desc)),
            ("context", txt(d.context)),
            ("vartype", txt(d.vartype)),
            ("source", txt(source)),
            ("min_val", opt(d.min)),
            ("max_val", opt(d.max)),
            ("enumvals", enumvals),
            ("boot_val", opt(d.boot)),
            ("reset_val", opt(reset.as_deref())),
        ]));
    }
    Ok(rows)
}

fn regtypes(types: &[Type]) -> Value {
    Value::Array(types.iter().map(|t| Value::Reg(RegKind::Type, t.oid(), t.name())).collect())
}

fn pg_prepared_statements(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(rows_of(PG_PREPARED_STATEMENTS, |s| {
        ctx.env
            .objects
            .prepared
            .iter()
            .map(|(n, p)| {
                let result_types =
                    p.columns.as_ref().map_or(Value::Null, |cols| regtypes(&cols.iter().map(|c| c.ty.clone()).collect::<Vec<_>>()));
                s.row(vec![
                    ("name", txt(n)),
                    ("statement", txt(&p.text)),
                    ("prepare_time", Value::Timestamptz(p.prepare_time)),
                    ("parameter_types", regtypes(&p.param_types)),
                    ("result_types", result_types),
                    ("from_sql", boolean(p.from_sql)),
                    ("generic_plans", Value::Int8(0)),
                    ("custom_plans", Value::Int8(0)),
                ])
            })
            .collect()
    }))
}

fn pg_cursors(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(rows_of(PG_CURSORS, |s| {
        ctx.env
            .objects
            .cursors
            .iter()
            .map(|c| {
                s.row(vec![
                    ("name", txt(&c.name)),
                    ("statement", txt(&c.text)),
                    ("is_holdable", boolean(c.hold)),
                    ("is_binary", boolean(c.binary)),
                    ("is_scrollable", boolean(c.scroll)),
                    ("creation_time", Value::Timestamptz(c.creation_time)),
                ])
            })
            .collect()
    }))
}

/// Relation and held advisory locks, plus waiter rows for relation, row, unique-key, and advisory waits.
fn pg_locks(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let catalog = ctx.txn.committed_catalog();
    let relations = ctx.txn.database().relation_locks();
    let held = ctx.txn.database().advisory().held();
    let (waits, advisory_waits) = ctx.txn.database().lock_waits();
    Ok(rows_of(PG_LOCKS, |s| {
        let relation_rows = relations.iter().map(|l| {
            if let Some((class, mode)) = crate::object_locks::shown(&catalog, l) {
                return s.row(vec![
                    ("locktype", txt("object")),
                    ("database", oid(5)),
                    ("classid", oid(class)),
                    ("objid", oid(l.relation)),
                    ("objsubid", int2(0)),
                    ("pid", Value::Int4(l.pid)),
                    ("mode", txt(pgmem_storage::locks::table_mode_name(mode))),
                    ("granted", boolean(true)),
                    ("fastpath", boolean(false)),
                ]);
            }
            s.row(vec![
                ("locktype", txt("relation")),
                ("database", oid(5)),
                ("relation", oid(l.relation)),
                ("pid", Value::Int4(l.pid)),
                ("mode", txt(pgmem_storage::locks::table_mode_name(l.mode))),
                ("granted", boolean(true)),
                // Postgres takes the weak modes through the backend's fast-path slots.
                ("fastpath", boolean(l.mode <= crate::lock_levels::ROW_EXCLUSIVE)),
            ])
        });
        let advisory_rows: Vec<Row> = held
            .iter()
            .map(|l| {
                s.row(vec![
                    ("locktype", txt("advisory")),
                    ("database", oid(5)),
                    ("classid", oid(l.key.0)),
                    ("objid", oid(l.key.1)),
                    ("objsubid", int2(usize::from(l.key.2))),
                    ("pid", Value::Int4(l.pid)),
                    ("mode", txt(if l.shared { "ShareLock" } else { "ExclusiveLock" })),
                    ("granted", boolean(true)),
                    ("fastpath", boolean(false)),
                ])
            })
            .collect();
        let mut waiting_rows: Vec<Row> = waits
            .iter()
            .flat_map(|want| match want {
                pgmem_storage::locks::LockWant::Row { pid, table, id, mode, owner } => {
                    let tuple = s.row(vec![
                        ("locktype", txt("tuple")),
                        ("database", oid(5)),
                        ("relation", oid(*table)),
                        ("page", oid((*id >> 16) as u32)),
                        ("tuple", int2((*id & 0xffff) as usize)),
                        ("pid", Value::Int4(*pid)),
                        ("mode", txt(pgmem_storage::locks::row_mode_name(*mode))),
                        ("granted", boolean(false)),
                        ("fastpath", boolean(false)),
                    ]);
                    let xid = waiting_xid(s, *pid, *owner);
                    vec![tuple, xid]
                }
                pgmem_storage::locks::LockWant::Key { pid, owner } => vec![waiting_xid(s, *pid, *owner)],
                pgmem_storage::locks::LockWant::Relation { pid, table, mode }
                    if let Some((class, mode)) =
                        crate::object_locks::shown(&catalog, &RelationLock { relation: *table, pid: *pid, mode: *mode }) =>
                {
                    vec![s.row(vec![
                        ("locktype", txt("object")),
                        ("database", oid(5)),
                        ("classid", oid(class)),
                        ("objid", oid(*table)),
                        ("objsubid", int2(0)),
                        ("pid", Value::Int4(*pid)),
                        ("mode", txt(pgmem_storage::locks::table_mode_name(mode))),
                        ("granted", boolean(false)),
                        ("fastpath", boolean(false)),
                    ])]
                }
                pgmem_storage::locks::LockWant::Relation { pid, table, mode } => vec![s.row(vec![
                    ("locktype", txt("relation")),
                    ("database", oid(5)),
                    ("relation", oid(*table)),
                    ("pid", Value::Int4(*pid)),
                    ("mode", txt(pgmem_storage::locks::table_mode_name(*mode))),
                    ("granted", boolean(false)),
                    ("fastpath", boolean(false)),
                ])],
            })
            .collect();
        waiting_rows.extend(advisory_waits.iter().map(|l| {
            s.row(vec![
                ("locktype", txt("advisory")),
                ("database", oid(5)),
                ("classid", oid(l.key.0)),
                ("objid", oid(l.key.1)),
                ("objsubid", int2(usize::from(l.key.2))),
                ("pid", Value::Int4(l.pid)),
                ("mode", txt(if l.shared { "ShareLock" } else { "ExclusiveLock" })),
                ("granted", boolean(false)),
                ("fastpath", boolean(false)),
            ])
        }));
        relation_rows.chain(advisory_rows).chain(waiting_rows).collect()
    }))
}

fn waiting_xid(s: &super::Spec, pid: i32, owner: u64) -> Row {
    s.row(vec![
        ("locktype", txt("transactionid")),
        ("transactionid", oid(owner as u32)),
        ("pid", Value::Int4(pid)),
        ("mode", txt("ShareLock")),
        ("granted", boolean(false)),
        ("fastpath", boolean(false)),
    ])
}

/// Every session of the database: its state and latest query, and for one waiting for a
/// lock the wait event Postgres reports (`Lock` / `relation`, `transactionid`, `advisory`).
fn pg_stat_activity(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let database = ctx.txn.database();
    let (row_waits, advisory_waits) = database.lock_waits();
    let mut waits: std::collections::HashMap<i32, &'static str> = std::collections::HashMap::new();
    for w in &row_waits {
        match w {
            pgmem_storage::locks::LockWant::Row { pid, .. } | pgmem_storage::locks::LockWant::Key { pid, .. } => {
                waits.insert(*pid, "transactionid");
            }
            pgmem_storage::locks::LockWant::Relation { pid, .. } => {
                waits.insert(*pid, "relation");
            }
        }
    }
    waits.extend(advisory_waits.iter().map(|w| (w.pid, "advisory")));
    let catalog = ctx.txn.catalog_rows();
    let datid = database.database_names().into_iter().find(|(_, n, _)| *n == ctx.env.database).map_or(5, |(oid, _, _)| oid);
    Ok(rows_of(PG_STAT_ACTIVITY, |s| {
        database
            .activity()
            .snapshot()
            .into_iter()
            .map(|a| {
                let (wait_type, wait_event) = match (waits.get(&a.pid), a.state) {
                    (Some(event), _) => (txt("Lock"), txt(*event)),
                    (None, pgmem_storage::activity::BackendState::Active) => (Value::Null, Value::Null),
                    (None, _) => (txt("Client"), txt("ClientRead")),
                };
                let (addr, port) = match a.client_addr {
                    Some(sa) => (Value::Inet(sa.ip(), if sa.is_ipv4() { 32 } else { 128 }), Value::Int4(i32::from(sa.port()))),
                    None => (Value::Null, Value::Null),
                };
                let time = |t: Option<i64>| t.map_or(Value::Null, Value::Timestamptz);
                s.row(vec![
                    ("datid", oid(datid)),
                    ("datname", name(&a.database)),
                    ("pid", Value::Int4(a.pid)),
                    ("usesysid", oid(crate::roles::setting_role_oid(catalog, &a.user))),
                    ("usename", name(&a.user)),
                    ("application_name", txt(&a.application_name)),
                    ("client_addr", addr),
                    ("client_port", port),
                    ("backend_start", Value::Timestamptz(a.backend_start)),
                    ("xact_start", time(a.xact_start)),
                    ("query_start", time(a.query_start)),
                    ("state_change", Value::Timestamptz(a.state_change)),
                    ("wait_event_type", wait_type),
                    ("wait_event", wait_event),
                    ("state", txt(a.state.name())),
                    ("query", txt(&a.query)),
                    ("backend_type", txt("client backend")),
                ])
            })
            .collect()
    }))
}

/// Every session, none of which uses TLS: pgmem has none. As in `pg_stat_get_activity`, a role sees
/// the connections of the roles it is a member of, and all with `pg_read_all_stats`.
fn pg_stat_ssl(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let catalog = ctx.txn.catalog_rows();
    let me = crate::roles::current_role(ctx.env);
    let mine = catalog.roles_of(&me);
    let all = crate::roles::is_superuser(catalog, ctx.env, &me) || mine.iter().any(|r| r == "pg_read_all_stats");
    let mut sessions = ctx.txn.database().activity().snapshot();
    sessions.retain(|a| all || mine.contains(&a.user));
    Ok(rows_of(PG_STAT_SSL, |s| sessions.iter().map(|a| s.row(vec![("pid", Value::Int4(a.pid))])).collect()))
}

/// The (source, target) type OIDs of the builtin `pg_cast` row with OID `o`.
pub fn builtin_cast_by_oid(o: u32) -> Option<(u32, u32)> {
    PG_CAST_DATA.lines().find_map(|l| {
        let mut f = l.split('\t').map(|v| v.parse::<u32>().ok());
        (f.next()?? == o).then_some(())?;
        Some((f.next()??, f.next()??))
    })
}

/// OID and `castmethod` of the builtin casts by (source, target) type OID. The deparser looks one
/// up for every cast it prints, so scanning the text each time is too slow.
fn builtin_casts() -> &'static HashMap<(u32, u32), (u32, char)> {
    static CASTS: OnceLock<HashMap<(u32, u32), (u32, char)>> = OnceLock::new();
    CASTS.get_or_init(|| {
        PG_CAST_DATA
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                let [oid, source, target, _, _, method] = f[..] else { return None };
                Some(((source.parse().ok()?, target.parse().ok()?), (oid.parse().ok()?, method.chars().next()?)))
            })
            .collect()
    })
}

/// The `castfunc` of the builtin `pg_cast` row from type OID `source` to `target`: 0 for types that
/// are stored alike. None without a row, or for one that goes through text (`castmethod = 'i'`).
pub fn builtin_cast_function(source: u32, target: u32) -> Option<u32> {
    static FUNCTIONS: OnceLock<HashMap<(u32, u32), u32>> = OnceLock::new();
    let functions = FUNCTIONS.get_or_init(|| {
        let row = |l: &str| {
            let f: Vec<&str> = l.split('\t').collect();
            let [_, source, target, function, _, "f" | "b"] = f[..] else { return None };
            Some(((source.parse().ok()?, target.parse().ok()?), function.parse().ok()?))
        };
        PG_CAST_DATA.lines().filter_map(row).collect()
    });
    functions.get(&(source, target)).copied()
}

/// Whether pg_catalog casts type OID `source` to `target` implicitly (`castcontext = 'i'`).
pub fn builtin_implicit_cast(source: u32, target: u32) -> bool {
    static IMPLICIT: OnceLock<HashSet<(u32, u32)>> = OnceLock::new();
    let implicit = IMPLICIT.get_or_init(|| {
        let row = |l: &str| {
            let f: Vec<&str> = l.split('\t').collect();
            let [_, source, target, _, "i", _] = f[..] else { return None };
            Some((source.parse().ok()?, target.parse().ok()?))
        };
        PG_CAST_DATA.lines().filter_map(row).collect()
    });
    implicit.contains(&(source, target))
}

/// The builtin `pg_cast` row OID from type OID `source` to `target`.
pub fn builtin_cast_oid(source: u32, target: u32) -> Option<u32> {
    builtin_casts().get(&(source, target)).map(|(oid, _)| *oid)
}

/// The OID of the cast from type OID `source` to `target` that Postgres or an extension provides.
pub fn provided_cast_oid(source: u32, target: u32) -> Option<u32> {
    builtin_cast_oid(source, target).or_else(|| Some(crate::extensions::provided_cast(source, target)?.oid))
}

/// `castmethod` of the builtin cast from type OID `source` to `target`.
pub fn builtin_cast_method(source: u32, target: u32) -> Option<char> {
    builtin_casts().get(&(source, target)).map(|(_, method)| *method)
}

/// Whether Postgres has a builtin `pg_cast` row from type OID `source` to `target`.
pub fn builtin_cast_exists(source: u32, target: u32) -> bool {
    builtin_cast_oid(source, target).is_some()
}
