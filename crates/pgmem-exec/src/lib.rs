//! pgmem's query engine: the binder (name and type resolution, operator overloading,
//! parameter inference), the executor (relational operators, DML with constraint
//! enforcement, DDL), the builtin function library, and the per-connection [`Session`].

pub mod agg;
pub mod bind;
pub mod cast;
pub mod catalog_views;
pub mod copy;
pub mod ddl;
mod ddl_attrs;
mod ddl_sequences;
mod ddl_views;
pub mod deparse;
pub mod deps;
mod detail_privileges;
pub mod dml;
pub mod eval;
mod ext_alter;
mod extensions;
mod fielddeps;
mod fk_deps;
pub mod funcs;
pub mod functions;
mod hashorder;
mod inherit;
mod join;
pub mod lock_levels;
pub mod opclass;
mod ownership;
pub mod partition;
mod partition_index;
mod partition_prune;
pub mod plan;
pub mod plpgsql;
pub mod portal;
mod privilege_uses;
pub mod reg;
mod reindex;
mod reloptions;
pub mod rls;
pub mod roles;
mod rowtype_deps;
pub mod run;
pub mod sequences;
pub mod session;
pub mod settings;
mod statement;
pub mod statistics;
mod triggers;
mod typeattrs;
pub mod typeddl;
pub mod usercast;
pub mod usertypes;
pub mod views;
pub mod window;

pub use plan::{OutCol, Row};
pub use session::{Clock, CopyIn, CopyOut, Description, Notice, QueryResult, ServerClock, Session, SessionEnv, TxStatus};
