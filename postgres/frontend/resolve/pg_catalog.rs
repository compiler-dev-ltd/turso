//! The rows of `pg_type`, `pg_cast` and `pg_proc` that PostgreSQL 18 has, as
//! the resolver reads them, with the type names that `format_type` writes.

use super::{CastRow, Catalog, ProcRow, TypeRow};
use crate::functions::format_type;
use turso_pg_typing::Builtins;

pub(crate) struct PgCatalog;

impl Catalog for PgCatalog {
    fn pg_type(&self, oid: i64) -> Option<TypeRow> {
        Builtins.pg_type(oid)
    }

    fn pg_type_oid(&self, name: &str) -> Option<i64> {
        Builtins.pg_type_oid(name)
    }

    fn pg_cast(&self, source: i64, target: i64) -> Option<CastRow> {
        Builtins.pg_cast(source, target)
    }

    fn pg_proc(&self, name: &str) -> Vec<ProcRow<'_>> {
        Builtins.pg_proc(name)
    }

    fn format_type_name(&self, oid: i64) -> String {
        format_type(oid, None)
    }
}
