// Translated from PostgreSQL 18.6, src/backend/catalog/namespace.c. See licenses/postgres-license.md.

use super::catalog::{Catalog, INVALID_OID};
use super::Reason;

/// The name of the function of a call: the oid of the namespace of the schema
/// that the call names, and the name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FunctionName<'a> {
    pub namespace: Option<i64>,
    pub name: &'a str,
}

impl<'a> From<&'a str> for FunctionName<'a> {
    fn from(name: &'a str) -> Self {
        Self {
            namespace: None,
            name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuncCandidate {
    /// 0 when several rows take these argument types.
    pub oid: i64,
    pub args: Vec<i64>,
    /// The place of the namespace of the row in the search path.
    pub pathpos: usize,
}

pub fn funcname_get_candidates(
    catalog: &dyn Catalog,
    funcname: FunctionName<'_>,
    nargs: usize,
) -> Result<Vec<FuncCandidate>, Reason> {
    let mut result_list: Vec<FuncCandidate> = Vec::new();
    let active_search_path = match funcname.namespace {
        Some(_) => Vec::new(),
        None => catalog.search_path(),
    };

    for procform in catalog.pg_proc(funcname.name) {
        let proargtypes = procform.arg_types;
        let pronargs = proargtypes.len();

        let pathpos = match funcname.namespace {
            Some(namespace_id) => {
                if procform.namespace != namespace_id {
                    continue;
                }
                0
            }
            None => {
                let Some(pathpos) = active_search_path
                    .iter()
                    .position(|nsp| procform.namespace == *nsp)
                else {
                    continue;
                };
                pathpos
            }
        };

        if pronargs <= nargs && procform.variadic != INVALID_OID {
            return Err(Reason::Variadic);
        }

        if pronargs > nargs {
            if nargs + procform.default_count < pronargs {
                continue;
            }
            return Err(Reason::Defaults);
        }

        if pronargs != nargs {
            continue;
        }

        let prev_result = result_list
            .iter_mut()
            .find(|prev_result| prev_result.args == proargtypes);
        if let Some(prev_result) = prev_result {
            if pathpos > prev_result.pathpos {
                continue;
            }
            if pathpos == prev_result.pathpos {
                prev_result.oid = INVALID_OID;
                continue;
            }
            prev_result.oid = procform.oid;
            prev_result.pathpos = pathpos;
            continue;
        }

        result_list.insert(
            0,
            FuncCandidate {
                oid: procform.oid,
                args: proargtypes.to_vec(),
                pathpos,
            },
        );
    }

    Ok(result_list)
}

#[cfg(test)]
mod tests {
    use super::super::catalog::{CastRow, ProcRow, TypeRow};
    use super::*;

    const PG_CATALOG: i64 = 11;
    const PUBLIC: i64 = 2200;
    const OTHER: i64 = 16384;
    const INT4: i64 = 23;
    const TEXT: i64 = 25;

    /// (oid, pronamespace, proargtypes) of the rows named `f`.
    struct Rows {
        rows: Vec<(i64, i64, Vec<i64>)>,
        search_path: Vec<i64>,
    }

    impl Catalog for Rows {
        fn pg_type(&self, _oid: i64) -> Option<TypeRow> {
            unreachable!("the candidates do not read pg_type")
        }

        fn pg_type_oid(&self, _name: &str) -> Option<i64> {
            unreachable!("the candidates do not read pg_type")
        }

        fn pg_cast(&self, _source: i64, _target: i64) -> Option<CastRow> {
            unreachable!("the candidates do not read pg_cast")
        }

        fn pg_proc(&self, name: &str) -> Vec<ProcRow<'_>> {
            if name != "f" {
                return Vec::new();
            }
            self.rows
                .iter()
                .map(|(oid, namespace, arg_types)| ProcRow {
                    oid: *oid,
                    namespace: *namespace,
                    kind: 'f',
                    arg_types,
                    result: INT4,
                    variadic: INVALID_OID,
                    default_count: 0,
                })
                .collect()
        }

        fn search_path(&self) -> Vec<i64> {
            self.search_path.clone()
        }

        fn format_type_name(&self, _oid: i64) -> String {
            unreachable!("the candidates do not print a type")
        }
    }

    fn oids(rows: &Rows, name: FunctionName<'_>) -> Vec<i64> {
        let mut oids: Vec<i64> = funcname_get_candidates(rows, name, 1)
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.oid)
            .collect();
        oids.sort_unstable();
        oids
    }

    #[test]
    fn a_name_without_a_schema_finds_the_rows_of_the_search_path() {
        let rows = Rows {
            rows: vec![
                (1, PG_CATALOG, vec![TEXT]),
                (2, PUBLIC, vec![INT4]),
                (3, OTHER, vec![INT4]),
            ],
            search_path: vec![PG_CATALOG, PUBLIC],
        };
        assert_eq!(oids(&rows, "f".into()), vec![1, 2]);
    }

    #[test]
    fn rows_with_the_same_argument_types_give_the_one_earlier_in_the_search_path() {
        let rows = |search_path| Rows {
            rows: vec![(2, PUBLIC, vec![INT4]), (3, OTHER, vec![INT4])],
            search_path,
        };
        assert_eq!(oids(&rows(vec![PUBLIC, OTHER]), "f".into()), vec![2]);
        assert_eq!(oids(&rows(vec![OTHER, PUBLIC]), "f".into()), vec![3]);
    }

    #[test]
    fn a_name_with_a_schema_finds_the_rows_of_that_schema_only() {
        let rows = Rows {
            rows: vec![
                (1, PG_CATALOG, vec![TEXT]),
                (2, PUBLIC, vec![INT4]),
                (3, OTHER, vec![INT4]),
            ],
            search_path: vec![PG_CATALOG, PUBLIC],
        };
        let in_schema = |namespace| FunctionName {
            namespace: Some(namespace),
            name: "f",
        };
        assert_eq!(oids(&rows, in_schema(OTHER)), vec![3]);
        assert_eq!(oids(&rows, in_schema(PG_CATALOG)), vec![1]);
    }

    #[test]
    fn two_rows_of_one_schema_with_the_same_argument_types_are_ambiguous() {
        let rows = Rows {
            rows: vec![(2, PUBLIC, vec![INT4]), (3, PUBLIC, vec![INT4])],
            search_path: vec![PUBLIC],
        };
        assert_eq!(oids(&rows, "f".into()), vec![INVALID_OID]);
    }
}
