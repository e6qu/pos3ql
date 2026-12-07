//! Index keys never need the routine engine.
//!
//! pos3ql derives an index's keys from its table's rows wherever it needs
//! them: in statements, but also in checkpoints, in reads of spilled rows and
//! in recovery, which run outside any statement. PL/pgSQL functions and
//! data-modifying SQL functions run only on the routine engine, which a
//! statement drives, so an index whose key or predicate reaches one could not
//! be maintained, and recovery could not rebuild it. Such an index is refused
//! when it is created, and a routine change that would make an existing index
//! reach one is refused too.
//!
//! A key reaches a routine through a function call, an operator or a cast,
//! and through the bodies of the SQL functions it calls, which are followed
//! to the routines their statements call. An SQL function that calls
//! `lastval()` is refused too: it reads the session's last sequence, which a
//! key computed outside the statement that formed it does not have.

use super::*;

/// The routines one check follows, and how many of them it has examined.
const MAX_FOLLOWED_ROUTINES: usize = 256;

struct FollowedRoutines {
    oids: [i32; MAX_FOLLOWED_ROUTINES],
    len: usize,
    next: usize,
}

impl FollowedRoutines {
    fn new() -> Self {
        Self {
            oids: [0; MAX_FOLLOWED_ROUTINES],
            len: 0,
            next: 0,
        }
    }

    fn push(&mut self, oid: i32) -> Result<(), SqlError> {
        if self.oids[..self.len].contains(&oid) {
            return Ok(());
        }
        if self.len == MAX_FOLLOWED_ROUTINES {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "an index expression reaches more than {} routines",
                MAX_FOLLOWED_ROUTINES
            ));
        }
        self.oids[self.len] = oid;
        self.len += 1;
        Ok(())
    }

    fn push_dependencies(
        &mut self,
        dependencies: &crate::storage::StoredQueryDependencies,
        storage: &Storage,
        txid: u32,
    ) -> Result<(), SqlError> {
        for dependency in dependencies.entries() {
            match dependency.identity {
                crate::storage::StoredDependencyIdentity::RoutineOid(oid) => self.push(oid)?,
                crate::storage::StoredDependencyIdentity::OperatorOid(oid) => {
                    if let Some(routine) = storage
                        .operator_slot_by_oid(oid, txid)
                        .and_then(|slot| storage.operator_for(slot, txid).implementation.routine())
                    {
                        self.push(routine)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn pop(&mut self) -> Option<i32> {
        let oid = self.oids[..self.len].get(self.next).copied();
        self.next += usize::from(oid.is_some());
        oid
    }
}

/// Refuses an index key or predicate (`what` is `expression` or `predicate`)
/// that reaches a routine needing the routine engine.
pub(crate) fn require_engine_free_index_expression<
    Definition0: crate::storage::DefinitionBacking,
>(
    expression: &Expr<'_>,
    table: &crate::storage::TableDefinition<Definition0>,
    storage: &Storage,
    txid: u32,
    what: &str,
    arena: &Arena,
) -> Result<(), SqlError> {
    let Some(oid) = expression_engine_routine(expression, table, storage, txid, arena)? else {
        return Ok(());
    };
    Err(crate::sql::eval::with_detail(
        sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "index {}s cannot call {}",
            what,
            describe_routine(oid, storage, txid, arena)?
        ),
        format_args!("{ENGINE_DETAIL}"),
    ))
}

const ENGINE_DETAIL: &str = "pos3ql computes index keys outside statements, where PL/pgSQL functions, data-modifying SQL functions and lastval() cannot run.";

/// Refuses a routine change after which an index or exclusion constraint
/// of the current database would reach a routine needing the routine engine.
pub(crate) fn require_engine_free_indexes(
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    for slot in 0..storage.index_count() {
        let Some(index) = storage.index_visible_to(slot, txid) else {
            continue;
        };
        if index.predicate.is_none() && index.expressions.iter().all(Option::is_none) {
            continue;
        }
        let Some(table) = storage.index_table_slot_to(slot, txid) else {
            continue;
        };
        let definition = storage.table_def(table, txid);
        let mark = arena.mark();
        let found = (|| {
            let sources = index
                .expressions
                .iter()
                .take(index.n_cols)
                .enumerate()
                .filter_map(|(position, source)| {
                    source.map(|source| {
                        (
                            source,
                            crate::storage::ExpressionOwner::IndexKey(position as u8),
                        )
                    })
                })
                .chain(
                    index
                        .predicate
                        .map(|source| (source, crate::storage::ExpressionOwner::IndexPredicate)),
                );
            for (source, owner) in sources {
                let expression = expression_bindings::bound_index_expression(
                    source.as_str(),
                    storage,
                    &index,
                    owner,
                    txid,
                    arena,
                )?;
                if let Some(oid) =
                    expression_engine_routine(expression, &definition, storage, txid, arena)?
                {
                    return Ok(Some(oid));
                }
            }
            Ok(None)
        })();
        refuse_reaching(
            index.name_for(txid).as_str(),
            found,
            mark,
            storage,
            txid,
            arena,
        )?;
    }
    for table in 0..storage.table_count() {
        if !storage.table_slot_visible_to(table, txid) {
            continue;
        }
        let definition = storage.table_def(table, txid);
        for exclusion in definition.exclusions() {
            let mark = arena.mark();
            let found = (|| {
                let scan =
                    constraints::ExclusionScan::new(exclusion, storage, txid, &definition, arena)?;
                let predicate =
                    constraints::exclusion_predicate(storage, txid, &definition, exclusion, arena)?;
                for expression in scan.expressions().chain(predicate) {
                    if let Some(oid) =
                        expression_engine_routine(expression, &definition, storage, txid, arena)?
                    {
                        return Ok(Some(oid));
                    }
                }
                Ok(None)
            })();
            refuse_reaching(exclusion.name.as_str(), found, mark, storage, txid, arena)?;
        }
    }
    Ok(())
}

/// Refuses the routine change when the index or constraint `name` reaches a
/// routine needing the engine, after rewinding `arena` to `mark`, where its
/// expressions began.
fn refuse_reaching(
    name: &str,
    found: Result<Option<i32>, SqlError>,
    mark: crate::mem::arena::ArenaMark,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let refusal = match found {
        Ok(None) => None,
        Ok(Some(oid)) => Some(describe_routine(oid, storage, txid, arena).map_or_else(
            |error| error,
            |routine| {
                crate::sql::eval::with_detail(
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "index \"{}\" would call {}",
                        name,
                        routine
                    ),
                    format_args!("{ENGINE_DETAIL}"),
                )
            },
        )),
        Err(error) => Some(error),
    };
    // SAFETY: the refusal owns its text; nothing else borrows the arena past
    // this index.
    unsafe { arena.rewind_to(mark) };
    refusal.map_or(Ok(()), Err)
}

/// The first routine `expression` reaches that needs the routine engine.
fn expression_engine_routine<Definition0: crate::storage::DefinitionBacking>(
    expression: &Expr<'_>,
    table: &crate::storage::TableDefinition<Definition0>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<Option<i32>, SqlError> {
    let columns = CatalogCols {
        remote_ctid: false,
        definition: Some(crate::storage::RelationDefinition::from_definition(table)),
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    let mut dependencies = storage.empty_stored_query_dependencies(arena)?;
    crate::sql::query::collect_runtime_expression(
        expression,
        storage,
        txid,
        &mut dependencies,
        arena,
        &columns,
    )?;
    let mut followed = FollowedRoutines::new();
    followed.push_dependencies(&dependencies, storage, txid)?;
    engine_routine(&mut followed, storage, txid, arena)
}

/// `function k(bigint)`, as `pg_describe_object` names the routine.
fn describe_routine<'a>(
    oid: i32,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a str, SqlError> {
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    crate::sql::eval::funcs::system::describe_object_text(&catalog, 1255, oid, 0, arena)?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "index expression routine {} has no description",
                oid
            )
        })
}

/// The first followed routine that needs the routine engine, following SQL
/// function bodies to the routines their statements call.
fn engine_routine(
    followed: &mut FollowedRoutines,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<Option<i32>, SqlError> {
    while let Some(oid) = followed.pop() {
        let Some(slot) = storage.routine_slot_by_oid(oid, txid) else {
            continue;
        };
        let routine = storage.routine_for(slot, txid);
        match routine.language {
            crate::storage::RoutineLanguage::PlPgSql => return Ok(Some(oid)),
            crate::storage::RoutineLanguage::Sql => {
                if sql_body_needs_engine(&routine, followed, storage, txid, arena)? {
                    return Ok(Some(oid));
                }
            }
            crate::storage::RoutineLanguage::Internal
            | crate::storage::RoutineLanguage::Native(_) => {}
        }
    }
    Ok(None)
}

/// Whether an SQL function's body writes or calls `lastval()`, and queues
/// the routines its statements call.
fn sql_body_needs_engine(
    routine: &crate::storage::RoutineDef,
    followed: &mut FollowedRoutines,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let body = if routine.body_kind == crate::storage::RoutineBodyKind::Return {
        let mut text = crate::mem::arena::ArenaString::new(arena);
        core::fmt::Write::write_fmt(&mut text, format_args!("SELECT {}", routine.body.as_str()))
            .map_err(|_| crate::sql::eval::arena_full())?;
        text.as_str()
    } else {
        arena
            .alloc_str(routine.body.as_str())
            .map_err(|_| crate::sql::eval::arena_full())?
    };
    let name = arena
        .alloc_str(routine.name.as_str())
        .map_err(|_| crate::sql::eval::arena_full())?;
    let mut parser = crate::sql::parser::Parser::new(body, arena)
        .and_then(|parser| parser.with_routine_parameters(name, routine.arguments()))
        .map_err(|error| crate::sql::parse_error_to_sql(&error))?;
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    let _parameters = enter_routine_parameter_types(
        routine.arguments(),
        Some(&catalog),
        crate::sql::ast::Collation::None,
    )?;
    while let Some(statement) = parser
        .next_stmt()
        .map_err(|error| crate::sql::parse_error_to_sql(&error))?
    {
        let query = match &statement {
            crate::sql::ast::Stmt::Select(select)
                if !crate::sql::query::statement_needs_engine(&statement) =>
            {
                crate::sql::query::RoutineQuery::Select(select)
            }
            crate::sql::ast::Stmt::SetQuery(query)
                if !crate::sql::query::statement_needs_engine(&statement) =>
            {
                crate::sql::query::RoutineQuery::Set(query)
            }
            _ => return Ok(true),
        };
        let lastval = |name: &str, arguments: usize| {
            arguments == 0 && matches!(name, "lastval" | "pg_catalog.lastval")
        };
        if crate::sql::query::query_calls_function(&query, &lastval) {
            return Ok(true);
        }
        let mut dependencies = storage.empty_stored_query_dependencies(arena)?;
        crate::sql::query::collect_runtime_statement(
            &statement,
            storage,
            txid,
            &mut dependencies,
            arena,
            None,
        )?;
        followed.push_dependencies(&dependencies, storage, txid)?;
    }
    Ok(false)
}
