//! A cursor owns its parsed query and copied parameters across client commands.

use super::*;
use crate::sql::ast::{Select, SetQuery, Stmt};
use std::rc::Rc;

#[derive(Clone, Copy)]
pub(crate) struct CursorLocal<'a> {
    pub name: SqlName,
    pub type_oid: i32,
    pub value: Datum<'a>,
    /// The body's rule for a column that shares this variable's name.
    pub conflict: crate::sql::guc::VariableConflict,
}

#[derive(Clone, Copy)]
pub(crate) enum CursorStatement<'a> {
    Select(&'a Select<'a>),
    SetQuery(&'a SetQuery<'a>),
}

pub(crate) struct CursorQuery {
    // Every reference in BoundQuery points into arena's allocation. Drop the
    // bound value before resetting or freeing that allocation.
    bound: Option<BoundQuery<'static>>,
    pub(crate) retained: Option<crate::sql::query::RetainedSelect<'static>>,
    /// Where the retained source's bytes start in `arena`.
    retained_mark: Option<crate::mem::arena::ArenaMark>,
    result_type_oids: Option<crate::mem::arena::FrozenArenaSliceHandle<i32>>,
    /// The client query that opened the cursor, as `pg_cursors` shows it;
    /// retained at the arena's tail while the query and its rows are released.
    statement: Option<crate::mem::arena::FrozenArenaSliceHandle<u8>>,
    // Deferred stores identify their owner by address, even when a cursor
    // slot is moved into or out of a portal.
    arena: Rc<Arena>,
    /// Dedicated storage keeps optional positions from consuming row scratch.
    checkpoint_arena: Option<Box<Arena>>,
    rebuilt_checkpoint_arena: Option<Box<Arena>>,
    rebuilt_checkpoints: bool,
    owner: crate::sql::type_input_plans::Owner,
    snapshot: Option<CursorSnapshot>,
    /// Keeps the external runs the retained source writes, such as an
    /// `IN` list's, while the stream, portal or cursor reads them.
    run_owner: Option<crate::storage::StatementFileLease>,
}

/// The snapshot a cursor's query reads, taken when the cursor opens: its
/// transaction's changes from earlier commands and commits through the
/// opening statement's commit position. The lease keeps those row versions
/// until the query has produced its rows or the cursor closes.
struct CursorSnapshot {
    command: u32,
    lease: crate::storage::StatementSnapshotLease,
}

struct BoundQuery<'a> {
    statement: CursorStatement<'a>,
    params: &'a [Datum<'a>],
    parameter_types: &'a [i32],
    /// The parse inputs, kept so a query whose `WITH` queries write can be
    /// parsed again into the arena of the statement that first reads it.
    source: &'a str,
    bindings: &'a [crate::sql::parser::NamedParameter<'a>],
    inputs: &'a [crate::sql::type_inputs::Binding<'a>],
    image: crate::sql::type_inputs::InputImage,
    /// The share of its rows the cursor plans for, taken from
    /// `cursor_tuple_fraction` as it opened.
    fraction: crate::sql::ast::CursorFraction,
}

/// `select` planned as a declared cursor's query (`CURSOR_OPT_FAST_PLAN`).
fn fast_plan<'a>(
    select: &'a Select<'a>,
    fraction: crate::sql::ast::CursorFraction,
    arena: &'a Arena,
) -> Result<&'a Select<'a>, SqlError> {
    arena
        .alloc(Select {
            cursor_fraction: fraction,
            ..*select
        })
        .map(|select| &*select)
        .map_err(|_| crate::sql::query::arena_full_pub())
}

/// A cursor query parsed again into a statement's arena.
pub(crate) struct ReparsedQuery<'w> {
    pub statement: &'w Select<'w>,
    pub params: &'w [Datum<'w>],
    pub parameter_types: &'w [i32],
    pub owner: crate::sql::type_input_plans::Owner,
    /// The opening command and commit position the query reads.
    pub snapshot: (u32, u64),
}

fn missing_snapshot() -> SqlError {
    sql_err!(
        sqlstate::INTERNAL_ERROR,
        "cursor query has no retained snapshot"
    )
}

fn query_full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "cursor query and parameters exceed cursor_query_bytes"
    )
}

fn copy_values<'a>(
    arena: &'a Arena,
    values: &[Datum],
    full: fn() -> SqlError,
) -> Result<&'a [Datum<'a>], SqlError> {
    let length = crate::sql::exec::projected_row_len(values)?;
    let encoded = arena
        .alloc_slice_with(length, |_| 0u8)
        .map_err(|_| full())?;
    crate::sql::exec::encode_projected_into(values, encoded)?;
    let copied = arena
        .alloc_slice_with(values.len(), |_| Datum::Null)
        .map_err(|_| full())?;
    // Width and tags were written above; the remaining decode failure is
    // insufficient arena space for a nested record's field descriptors.
    crate::sql::exec::decode_projected_row_into(encoded, arena, copied).map_err(|_| full())?;
    Ok(copied)
}

/// Positional parameters followed by routine variables bound as parameters:
/// each local by name, then each field of a record local qualified by the
/// local's name, as PostgreSQL's PL/pgSQL parser hook resolves them.
pub(crate) struct BoundLocals<'a> {
    pub parameters: &'a [Datum<'a>],
    pub parameter_types: &'a [i32],
    pub bindings: &'a [crate::sql::parser::NamedParameter<'a>],
}

/// Copies `params` and `locals` into `arena` and numbers each local after
/// the positional parameters. `full` names the arena that ran out.
pub(crate) fn bind_locals<'a>(
    arena: &'a Arena,
    params: &[Datum],
    locals: &[CursorLocal],
    full: fn() -> SqlError,
) -> Result<BoundLocals<'a>, SqlError> {
    let values = copy_values(arena, params, full)?;
    let field_count = |value| match value {
        Datum::Record(fields) | Datum::Composite { fields, .. } => fields.len(),
        _ => 0,
    };
    let count = locals.iter().try_fold(params.len(), |count, local| {
        count
            .checked_add(1 + field_count(local.value))
            .ok_or_else(full)
    })?;
    if count > u16::MAX as usize {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "captured routine variables exceed 65535 parameters"
        ));
    }
    let parameters = arena
        .alloc_slice_with(count, |index| {
            values.get(index).copied().unwrap_or(Datum::Null)
        })
        .map_err(|_| full())?;
    let parameter_types = arena
        .alloc_slice_with(count, |index| {
            if index < params.len() {
                crate::sql::exec::bound_parameter_type_oid((index + 1) as u32).unwrap_or(0)
            } else {
                0
            }
        })
        .map_err(|_| full())?;
    let bindings = arena
        .alloc_slice_with(count - params.len(), |_| {
            crate::sql::parser::NamedParameter {
                qualifier: None,
                name: "",
                index: 0,
                conflict: crate::sql::guc::VariableConflict::Error,
            }
        })
        .map_err(|_| full())?;
    let mut at = params.len();
    for local in locals {
        let name = arena.alloc_str(local.name.as_str()).map_err(|_| full())?;
        let copied = copy_values(arena, &[local.value], full)?[0];
        parameters[at] = copied;
        parameter_types[at] = local.type_oid;
        bindings[at - params.len()] = crate::sql::parser::NamedParameter {
            qualifier: None,
            name,
            index: at as u32 + 1,
            conflict: local.conflict,
        };
        at += 1;
        if let Datum::Record(fields) | Datum::Composite { fields, .. } = copied {
            for field in fields {
                parameters[at] = field.value;
                parameter_types[at] = field.type_oid;
                bindings[at - params.len()] = crate::sql::parser::NamedParameter {
                    qualifier: Some(name),
                    name: field.name,
                    index: at as u32 + 1,
                    conflict: local.conflict,
                };
                at += 1;
            }
        }
    }
    Ok(BoundLocals {
        parameters,
        parameter_types,
        bindings,
    })
}

impl CursorQuery {
    pub(crate) const ARENA_HEADER_BYTES: usize =
        core::mem::size_of::<Arena>() + 2 * core::mem::size_of::<usize>();

    pub(crate) fn new(budget: &mut Budget, bytes: usize) -> Result<Self, BudgetError> {
        budget.draw(Self::ARENA_HEADER_BYTES, "cursor query arena header")?;
        Ok(Self {
            bound: None,
            retained: None,
            retained_mark: None,
            result_type_oids: None,
            statement: None,
            arena: Rc::new(Arena::new(budget, "cursor_query_bytes", bytes)?),
            checkpoint_arena: None,
            rebuilt_checkpoint_arena: None,
            rebuilt_checkpoints: false,
            owner: crate::sql::type_input_plans::Owner::Unlocated,
            snapshot: None,
            run_owner: None,
        })
    }

    const fn checkpoint_bytes(query_bytes: usize) -> usize {
        let bytes = query_bytes / 8;
        if bytes < 64 << 10 { bytes } else { 64 << 10 }
    }

    const fn rebuilt_checkpoint_bytes(query_bytes: usize) -> usize {
        if query_bytes < 64 << 10 {
            0
        } else if query_bytes >= 512 << 10 {
            1 << 20
        } else {
            query_bytes * 2
        }
    }

    pub(super) const fn checkpoint_budget(query_bytes: usize) -> usize {
        let small = Self::checkpoint_bytes(query_bytes);
        let large = Self::rebuilt_checkpoint_bytes(query_bytes);
        small
            + large
            + ((small != 0) as usize + (large != 0) as usize) * core::mem::size_of::<Arena>()
    }

    pub(super) fn for_sql_cursor(budget: &mut Budget, bytes: usize) -> Result<Self, BudgetError> {
        let mut query = Self::new(budget, bytes)?;
        let checkpoint_bytes = Self::checkpoint_bytes(bytes);
        if checkpoint_bytes != 0 {
            budget.draw(
                core::mem::size_of::<Arena>(),
                "cursor checkpoint arena header",
            )?;
            query.checkpoint_arena = Some(Box::new(Arena::new(
                budget,
                "cursor checkpoints",
                checkpoint_bytes,
            )?));
        }
        let batch_bytes = Self::rebuilt_checkpoint_bytes(bytes);
        if batch_bytes != 0 {
            budget.draw(
                core::mem::size_of::<Arena>(),
                "cursor rebuilt join checkpoints",
            )?;
            query.rebuilt_checkpoint_arena = Some(Box::new(Arena::new(
                budget,
                "cursor rebuilt join checkpoints",
                batch_bytes,
            )?));
        }
        Ok(query)
    }

    /// Selects the owner of the runs the retained source writes.
    fn enter_runs(&self) -> Option<crate::storage::RunOwnerScope> {
        self.run_owner
            .as_ref()
            .map(crate::storage::StatementFileLease::enter_runs)
    }

    pub(crate) fn clear(&mut self) {
        self.retained = None;
        if let Some(arena) = self.checkpoint_arena.as_mut() {
            arena.reset();
        }
        if let Some(arena) = self.rebuilt_checkpoint_arena.as_mut() {
            arena.reset();
        }
        self.rebuilt_checkpoints = false;
        self.retained_mark = None;
        self.result_type_oids = None;
        self.statement = None;
        self.bound = None;
        Rc::get_mut(&mut self.arena)
            .expect("cursor arena owner")
            .reset();
        self.run_owner = None;
        self.snapshot = None;
        self.owner = crate::sql::type_input_plans::Owner::Unlocated;
    }

    /// Records the opening client query; called once on a cleared query.
    pub(crate) fn set_statement(&mut self, statement: &str) -> Result<(), SqlError> {
        let bytes = statement.as_bytes();
        let retained = self
            .arena
            .retain_slice_with(bytes.len(), |index| bytes[index])
            .map_err(|_| query_full())?;
        self.statement = Some(
            self.arena
                .freeze_retained_slice(retained)
                .map_err(|_| query_full())?,
        );
        Ok(())
    }

    /// The opening client query, or empty once the cursor's query failed.
    pub(crate) fn statement(&self) -> &str {
        self.statement
            .and_then(|handle| self.arena.retained_slice(handle).ok())
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
            .unwrap_or("")
    }

    /// Where the bound query's private copy of its text lives.
    pub(crate) fn bound_text(&self) -> Option<crate::sql::error_position::CopiedText> {
        self.bound
            .as_ref()
            .map(|bound| crate::sql::error_position::CopiedText::of(bound.source))
    }

    pub(crate) fn owner(&self) -> crate::sql::type_input_plans::Owner {
        self.owner
    }

    pub(crate) fn is_bound(&self) -> bool {
        self.bound.is_some()
    }

    pub(crate) fn result_type_oids(&self) -> Result<Option<&[i32]>, SqlError> {
        self.result_type_oids
            .map(|handle| {
                self.arena.retained_slice(handle).map_err(|_| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "cursor SQL result types are inactive"
                    )
                })
            })
            .transpose()
    }

    /// The query has data-modifying `WITH` queries: PostgreSQL runs it
    /// whole, once, when the cursor is first read.
    pub(crate) fn writes(&self) -> bool {
        self.bound.as_ref().is_some_and(|bound| {
            let with = match bound.statement {
                CursorStatement::Select(select) => select.with,
                CursorStatement::SetQuery(query) => query.with,
            };
            with.iter().any(|cte| cte.dml.is_some())
        })
    }

    /// Parses the bound query again into `arena`, so it can run while the
    /// cursor pool lends its buffers and lets nested statements use it.
    pub(crate) fn reparse_into<'w>(&self, arena: &'w Arena) -> Result<ReparsedQuery<'w>, SqlError> {
        let bound = self.bound.as_ref().ok_or_else(|| {
            sql_err!(
                sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cursor query is not bound"
            )
        })?;
        let snapshot = self
            .snapshot
            .as_ref()
            .map(|snapshot| (snapshot.command, snapshot.lease.snapshot()))
            .ok_or_else(missing_snapshot)?;
        let full = crate::sql::query::arena_full_pub;
        let source = arena.alloc_str(bound.source).map_err(|_| full())?;
        let params = copy_values(arena, bound.params, full)?;
        let parameter_types = arena
            .alloc_slice_copy(bound.parameter_types)
            .map_err(|_| full())?;
        let bindings = arena
            .alloc_slice_with(bound.bindings.len(), |_| {
                crate::sql::parser::NamedParameter {
                    qualifier: None,
                    name: "",
                    index: 0,
                    conflict: crate::sql::guc::VariableConflict::Error,
                }
            })
            .map_err(|_| full())?;
        for (copy, binding) in bindings.iter_mut().zip(bound.bindings) {
            *copy = crate::sql::parser::NamedParameter {
                qualifier: match binding.qualifier {
                    Some(qualifier) => Some(arena.alloc_str(qualifier).map_err(|_| full())?),
                    None => None,
                },
                name: arena.alloc_str(binding.name).map_err(|_| full())?,
                index: binding.index,
                conflict: binding.conflict,
            };
        }
        let bytes = arena
            .alloc_slice_with(bound.image.encoded_len(bound.inputs)?, |_| 0u8)
            .map_err(|_| full())?;
        bound.image.encode_into(bound.inputs, bytes)?;
        let inputs = bound.image.decode(bytes, arena)?;
        let statement = crate::sql::type_input_plans::with_owner(self.owner, || {
            crate::sql::exec::with_bound_parameter_types(parameter_types, || {
                crate::sql::parser::parse_cursor_command(
                    source,
                    arena,
                    bindings,
                    inputs,
                    |_| Ok(()),
                )
            })
        })?;
        let Stmt::Select(statement) = statement else {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "a cursor query with data-modifying WITH queries must be a SELECT"
            ));
        };
        let statement = fast_plan(statement, bound.fraction, arena)?;
        Ok(ReparsedQuery {
            statement,
            params,
            parameter_types,
            owner: self.owner,
            snapshot,
        })
    }

    /// Takes the opening statement's snapshot: `command` is its command
    /// identifier, and the storage's current commit snapshot is retained.
    pub(crate) fn retain_snapshot(
        &mut self,
        storage: &crate::storage::Storage,
        txid: u32,
        command: u32,
    ) -> Result<(), SqlError> {
        if self.snapshot.is_none() {
            self.snapshot = Some(CursorSnapshot {
                command,
                lease: storage.retain_cursor_snapshot(txid, storage.commit_snapshot())?,
            });
        }
        Ok(())
    }

    /// The opening command, which bounds the own-transaction changes the
    /// query reads.
    pub(crate) fn snapshot_command(&self) -> Result<u32, SqlError> {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.command)
            .ok_or_else(missing_snapshot)
    }

    /// Reads with the cursor's snapshot until the scope drops.
    pub(crate) fn enter_snapshot(
        &self,
        storage: &crate::storage::Storage,
    ) -> Result<crate::storage::ReadSnapshotScope, SqlError> {
        let snapshot = self.snapshot.as_ref().ok_or_else(missing_snapshot)?;
        snapshot.lease.validate_storage(storage)?;
        Ok(storage.cursor_snapshot(snapshot.command, snapshot.lease.snapshot()))
    }

    pub(crate) fn finish_source(&mut self) {
        self.retained = None;
        if let Some(arena) = self.checkpoint_arena.as_mut() {
            arena.reset();
        }
        self.retained_mark = None;
        self.bound = None;
        // Held rows keep their declared types after the query and its readers
        // end. Their checked tail storage survives front reclamation.
        let arena = Rc::get_mut(&mut self.arena).expect("cursor arena owner");
        arena.run_finalizers();
        arena.recycle_front();
        self.run_owner = None;
        self.snapshot = None;
        self.owner = crate::sql::type_input_plans::Owner::Unlocated;
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "a cursor query binds its text, parameters, locals and typed inputs"
    )]
    pub(crate) fn bind(
        &mut self,
        sql: &str,
        params: &[Datum],
        locals: &[CursorLocal],
        inputs: &[crate::sql::type_inputs::Binding<'_>],
        image: crate::sql::type_inputs::InputImage,
        owner: crate::sql::type_input_plans::Owner,
        validate: impl FnOnce(&crate::sql::parser::Parser<'_>) -> Result<(), SqlError>,
        analyse: impl for<'x> FnOnce(&'x Stmt<'x>, &'x Arena) -> Result<&'x Stmt<'x>, SqlError>,
    ) -> Result<(), SqlError> {
        // The opening statement stays at the arena's tail.
        self.finish_source();
        self.result_type_oids = None;
        self.owner = owner;
        let full = query_full;
        let source = self.arena.alloc_str(sql).map_err(|_| full())?;
        let BoundLocals {
            parameters,
            parameter_types,
            bindings,
        } = bind_locals(&self.arena, params, locals, full)?;
        let bytes = self
            .arena
            .alloc_slice_with(image.encoded_len(inputs)?, |_| 0u8)
            .map_err(|_| full())?;
        image.encode_into(inputs, bytes)?;
        let inputs = image.decode(bytes, &self.arena)?;
        let statement = crate::sql::parser::parse_cursor_command(
            source,
            &self.arena,
            bindings,
            inputs,
            validate,
        )?;
        let statement = analyse(statement, &self.arena)?;
        // Every cursor opened here is declared, by `DECLARE` or a
        // procedural `OPEN`, and plans for the fraction of its rows
        // `cursor_tuple_fraction` sets as it opens.
        let fraction = crate::sql::ast::CursorFraction::fast_plan(crate::sql::guc::planner_value(
            "cursor_tuple_fraction",
        ));
        let statement = match statement {
            Stmt::Select(select) => {
                CursorStatement::Select(fast_plan(select, fraction, &self.arena)?)
            }
            Stmt::SetQuery(query) => CursorStatement::SetQuery(query),
            _ => {
                return Err(sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "cursor queries other than SELECT are not supported"
                ));
            }
        };
        let bound = BoundQuery {
            statement,
            params: parameters,
            parameter_types,
            source,
            bindings,
            inputs,
            image,
            fraction,
        };
        // The parser only borrows the copied source and this private arena.
        // Parameter encoding and structural decoding copy every borrowed
        // value into the same allocation. No caller or Storage borrow remains.
        // with_query shortens these lifetimes; its result cannot borrow them.
        self.bound =
            Some(unsafe { core::mem::transmute::<BoundQuery<'_>, BoundQuery<'static>>(bound) });
        Ok(())
    }

    /// Records the SQL result types of the bound query once.
    pub(crate) fn prepare_result_types(
        &mut self,
        storage: &crate::storage::Storage,
        txid: u32,
    ) -> Result<(), SqlError> {
        let bound = self.bound.as_ref().expect("bound cursor query");
        if self.result_type_oids.is_none() {
            let mut types = [0; crate::sql::MAX_PROJ];
            let count = self
                .arena
                .with_remaining_region(|scratch| {
                    crate::sql::type_input_plans::with_owner(self.owner, || {
                        crate::sql::exec::with_bound_parameter_types(bound.parameter_types, || {
                            let mut columns =
                                [crate::sql::types::ColDesc::new("", 0, 0); crate::sql::MAX_PROJ];
                            let count = match bound.statement {
                                CursorStatement::Select(select) => {
                                    let select = crate::sql::query::expand_ctes(
                                        select, storage, txid, scratch,
                                    )?;
                                    crate::sql::query::describe_select(
                                        select,
                                        storage,
                                        txid,
                                        scratch,
                                        &mut columns,
                                        crate::sql::exec::DescriptionTarget::Sql,
                                        None,
                                    )?
                                }
                                CursorStatement::SetQuery(query) => {
                                    crate::sql::query::describe_set_query(
                                        storage,
                                        txid,
                                        query,
                                        &mut columns,
                                        scratch,
                                        crate::sql::exec::DescriptionTarget::Sql,
                                    )?
                                }
                            };
                            for (target, column) in types.iter_mut().zip(&columns[..count]) {
                                *target = column.type_oid;
                            }
                            Ok::<_, SqlError>(count)
                        })
                    })
                })
                .map_err(|_| query_full())??;
            let types = self
                .arena
                .retain_slice_with(count, |index| types[index])
                .map_err(|_| query_full())?;
            self.result_type_oids =
                Some(self.arena.freeze_retained_slice(types).map_err(|_| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "cursor SQL result types are inactive"
                    )
                })?);
        }
        Ok(())
    }

    /// Opens the retained source of the bound query, planning a join in
    /// `planning` (the statement's memory), which the source does not
    /// borrow: the caller reclaims it.
    pub(crate) fn prepare_source(
        &mut self,
        storage: &crate::storage::Storage,
        txid: u32,
        responder: &mut crate::pg::respond::Responder<'_>,
        reader_use: crate::sql::query::RetainedUse,
        planning: &Arena,
    ) -> Result<bool, SqlError> {
        self.prepare_result_types(storage, txid)?;
        if self.run_owner.is_none() {
            self.run_owner = storage.retain_run_owner()?;
        }
        let _runs = self.enter_runs();
        let bound = self.bound.as_ref().expect("bound cursor query");
        let mark = self.arena.mark();
        let statement = crate::sql::type_input_plans::with_owner(self.owner, || {
            crate::sql::exec::with_bound_parameter_types(bound.parameter_types, || {
                let select = match bound.statement {
                    CursorStatement::Select(select) => select,
                    CursorStatement::SetQuery(query) => {
                        crate::sql::query::set_query_select(query, &self.arena)?
                    }
                };
                match reader_use {
                    crate::sql::query::RetainedUse::Stream => {
                        crate::sql::query::stream_query(select, storage, txid, &self.arena)
                    }
                    crate::sql::query::RetainedUse::Cursor => crate::sql::query::cursor_query(
                        select,
                        storage,
                        txid,
                        &self.arena,
                        bound.params,
                    ),
                }
            })
        });
        let statement = match statement {
            Ok(Some(statement)) => statement,
            // The retained executor cannot run this query.
            Ok(None) => {
                // SAFETY: nothing borrows the rejected query's bytes.
                unsafe { self.arena.rewind_to(mark) };
                return Ok(false);
            }
            Err(error) => {
                // SAFETY: nothing borrows the rejected query's bytes.
                unsafe { self.arena.rewind_to(mark) };
                return Err(error);
            }
        };
        let source = crate::sql::type_input_plans::with_owner(self.owner, || {
            crate::sql::exec::with_bound_parameter_types(bound.parameter_types, || {
                crate::sql::query::RetainedSelect::open(
                    storage,
                    txid,
                    statement,
                    bound.params,
                    &self.arena,
                    planning,
                    responder,
                    reader_use,
                )
            })
        });
        let source = match source {
            Ok(source) => source,
            Err(error) => {
                // No retained source escaped; pending invocation arguments are
                // copied into the caller's invocation frame before yielding.
                unsafe { self.arena.rewind_to(mark) };
                return Err(error);
            }
        };
        match source {
            Some(source) => {
                // SAFETY: the source borrows only the cursor arena and its
                // bytes. Its allocation stays in place and the source drops first.
                self.retained = Some(unsafe {
                    core::mem::transmute::<
                        crate::sql::query::RetainedSelect<'_>,
                        crate::sql::query::RetainedSelect<'static>,
                    >(source)
                });
                self.retained_mark = Some(mark);
                Ok(true)
            }
            None => {
                // No source or borrowed description escaped the rejected plan.
                unsafe { self.arena.rewind_to(mark) };
                Ok(false)
            }
        }
    }

    pub(crate) fn prepare_row(
        &mut self,
        storage: &crate::storage::Storage,
        txid: u32,
        observed_at: i64,
        work: &Arena,
        buffers: &mut crate::storage::RowCursorBuffers,
    ) -> Result<bool, SqlError> {
        let _snapshot = self
            .snapshot
            .as_ref()
            .map(|_| self.enter_snapshot(storage))
            .transpose()?;
        let _runs = self.enter_runs();
        let bound = self.bound.as_ref().expect("bound cursor query");
        let source = self.retained.as_mut().expect("retained cursor input");
        let arena: &'static Arena = unsafe { &*Rc::as_ptr(&self.arena) };
        crate::sql::type_input_plans::with_owner(self.owner, || {
            crate::sql::exec::with_bound_parameter_types(bound.parameter_types, || {
                source.prepare_cursor_row(
                    storage,
                    txid,
                    observed_at,
                    arena,
                    crate::storage::CursorScratch::Reader(&mut *buffers),
                    work,
                    bound.params,
                )
            })
        })
    }

    /// Builds the retained source's hash tables; see
    /// [`crate::sql::query::RetainedSelect::build_tables`].
    pub(crate) fn build_tables(
        &mut self,
        storage: &crate::storage::Storage,
        txid: u32,
        observed_at: i64,
        work: &Arena,
        buffers: &mut crate::storage::RowCursorBuffers,
    ) -> Result<(), SqlError> {
        let _snapshot = self
            .snapshot
            .as_ref()
            .map(|_| self.enter_snapshot(storage))
            .transpose()?;
        let _runs = self.enter_runs();
        let source = self.retained.as_mut().expect("retained cursor input");
        let arena: &'static Arena = unsafe { &*Rc::as_ptr(&self.arena) };
        source.build_tables(
            storage,
            txid,
            observed_at,
            arena,
            crate::storage::CursorScratch::Reader(&mut *buffers),
            work,
        )
    }

    /// Drops a retained source whose builds did not fit, with its leases,
    /// so the cursor saves its rows instead.
    pub(crate) fn discard_source(&mut self) {
        self.retained = None;
        if let Some(mark) = self.retained_mark.take() {
            // SAFETY: the dropped source was the last user of its bytes.
            unsafe { self.arena.rewind_to(mark) };
        }
    }

    /// Returns the retained source to its first row; see
    /// [`crate::sql::query::RetainedSelect::rewind`].
    pub(crate) fn rewind_source(&mut self) -> Result<(), SqlError> {
        let source = self.retained.as_mut().expect("retained cursor input");
        let arena: &'static Arena = unsafe { &*Rc::as_ptr(&self.arena) };
        source.rewind(arena)
    }

    pub(super) fn save_checkpoint(&mut self, index: usize) -> Result<bool, SqlError> {
        let (arena, slots) = if self.rebuilt_checkpoints {
            (
                self.rebuilt_checkpoint_arena.as_deref(),
                CURSOR_REBUILT_CHECKPOINTS,
            )
        } else {
            (self.checkpoint_arena.as_deref(), CURSOR_CHECKPOINTS)
        };
        let Some(checkpoints) = arena else {
            return Ok(false);
        };
        let source = self.retained.as_mut().expect("retained cursor input");
        // SAFETY: both arena addresses are stable, and the plan is dropped
        // before either cursor-owned arena is reset or freed.
        let checkpoints: &'static Arena = unsafe { &*core::ptr::from_ref(checkpoints) };
        let arena: &'static Arena = unsafe { &*Rc::as_ptr(&self.arena) };
        source.save_checkpoint(
            arena,
            CheckpointStorage {
                arena: checkpoints,
                slots,
            },
            index,
        )
    }

    pub(super) fn keep_finished_input(&mut self) -> usize {
        if let Some(source) = self.retained.as_mut() {
            // SAFETY: the checkpoint arena stays in place and the retained
            // source drops before that arena is reset or freed.
            let positions = self
                .checkpoint_arena
                .as_deref()
                .map(|arena| unsafe { &*core::ptr::from_ref(arena) });
            source.keep_finished_input(positions);
            self.rebuilt_checkpoints =
                self.rebuilt_checkpoint_arena.is_some() && source.rewinds_rebuilt_stores();
        }
        if self.rebuilt_checkpoints {
            CURSOR_REBUILT_CHECKPOINTS
        } else {
            CURSOR_CHECKPOINTS
        }
    }

    pub(super) fn restore_checkpoint(&mut self, index: usize) -> Result<(), SqlError> {
        let source = self.retained.as_mut().expect("retained cursor input");
        source.restore_checkpoint(&self.arena, index)
    }

    pub(crate) fn source(&self) -> Option<&crate::sql::query::RetainedSelect<'static>> {
        self.retained.as_ref()
    }

    pub(crate) fn lock_pending(
        &self,
        storage: &crate::storage::Storage,
        txid: u32,
    ) -> Result<bool, SqlError> {
        self.retained
            .as_ref()
            .expect("retained cursor input")
            .lock_pending(storage, txid)
    }

    pub(crate) fn recheck_pending(
        &mut self,
        storage: &crate::storage::Storage,
        txid: u32,
    ) -> Result<crate::sql::query::LockedRow, SqlError> {
        let _runs = self.enter_runs();
        let arena: &'static Arena = unsafe { &*Rc::as_ptr(&self.arena) };
        self.retained
            .as_mut()
            .expect("retained cursor input")
            .recheck_pending(storage, txid, arena)
    }

    pub(crate) fn take_limits(&mut self, work: &Arena) -> Result<Option<(u64, u64)>, SqlError> {
        let _runs = self.enter_runs();
        let bound = self.bound.as_ref().expect("bound cursor query");
        let source = self.retained.as_mut().expect("retained cursor input");
        crate::sql::type_input_plans::with_owner(self.owner, || {
            crate::sql::exec::with_bound_parameter_types(bound.parameter_types, || {
                source.take_cursor_limits(work, bound.params)
            })
        })
    }

    /// Makes saved input `index` the source's pending row; a wait may have
    /// left it pending already.
    pub(crate) fn prepare_saved_input(
        &mut self,
        index: usize,
        bytes: &[u8],
    ) -> Result<(), SqlError> {
        let source = self.retained.as_mut().expect("retained cursor input");
        let arena: &'static Arena = unsafe { &*Rc::as_ptr(&self.arena) };
        source.prepare_saved_row(index, bytes, arena)
    }

    pub(crate) fn evaluate_predicate(
        &self,
        storage: &crate::storage::Storage,
        txid: u32,
        work: &Arena,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
        invocations: Option<&crate::sql::query::RoutineInvocationState>,
        frame: &Arena,
    ) -> Result<bool, SqlError> {
        let _runs = self.enter_runs();
        let bound = self.bound.as_ref().expect("bound cursor query");
        crate::sql::type_input_plans::with_owner(self.owner, || {
            crate::sql::exec::with_bound_parameter_types(bound.parameter_types, || {
                self.retained
                    .as_ref()
                    .expect("retained cursor input")
                    .evaluate_statement_predicate(
                        storage,
                        txid,
                        work,
                        bound.params,
                        sequences,
                        invocations,
                        frame,
                    )
            })
        })
    }

    /// The values of the ORDER BY expressions a saved input row carries.
    pub(crate) fn evaluate_order_keys<'frame>(
        &'frame self,
        storage: &crate::storage::Storage,
        txid: u32,
        frame: &'frame Arena,
    ) -> Result<&'frame [Datum<'frame>], SqlError> {
        let _runs = self.enter_runs();
        let bound = self.bound.as_ref().expect("bound cursor query");
        crate::sql::type_input_plans::with_owner(self.owner, || {
            crate::sql::exec::with_bound_parameter_types(bound.parameter_types, || {
                self.retained
                    .as_ref()
                    .expect("retained cursor input")
                    .evaluate_order_keys(storage, txid, frame, bound.params)
            })
        })
    }

    pub(crate) fn items_len(&self) -> usize {
        self.retained
            .as_ref()
            .expect("retained cursor input")
            .statement_items_len()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "cursor row expressions retain typed values in their external invocation frame"
    )]
    pub(crate) fn evaluate_item<'frame>(
        &self,
        index: usize,
        storage: &crate::storage::Storage,
        txid: u32,
        work: &Arena,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
        invocations: Option<&crate::sql::query::RoutineInvocationState>,
        frame: &'frame Arena,
    ) -> Result<&'frame [Datum<'frame>], SqlError> {
        let _runs = self.enter_runs();
        let bound = self.bound.as_ref().expect("bound cursor query");
        crate::sql::type_input_plans::with_owner(self.owner, || {
            crate::sql::exec::with_bound_parameter_types(bound.parameter_types, || {
                self.retained
                    .as_ref()
                    .expect("retained cursor input")
                    .evaluate_statement_item(
                        index,
                        storage,
                        txid,
                        work,
                        bound.params,
                        sequences,
                        invocations,
                        frame,
                    )
            })
        })
    }

    pub(crate) fn skip_row(&mut self) -> bool {
        self.retained
            .as_mut()
            .expect("retained cursor input")
            .skip_statement_row()
    }

    pub(crate) fn finish_row(&mut self, emitted: bool) {
        self.retained
            .as_mut()
            .expect("retained cursor input")
            .finish_statement_row(&self.arena, emitted);
    }

    pub(crate) fn with_query<R>(
        &self,
        use_query: impl for<'a> FnOnce(CursorStatement<'a>, &'a [Datum<'a>], &'a Arena) -> R,
    ) -> Result<R, SqlError> {
        let bound = self.bound.as_ref().ok_or_else(|| {
            sql_err!(
                sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cursor query is not bound"
            )
        })?;
        Ok(crate::sql::type_input_plans::with_owner(self.owner, || {
            crate::sql::exec::with_bound_parameter_types(bound.parameter_types, || {
                use_query(bound.statement, bound.params, &self.arena)
            })
        }))
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    #[test]
    fn cursor_owned_query_releases_held_source_without_losing_declared_result_types() {
        let mut budget = Budget::new(8192 + CursorQuery::ARENA_HEADER_BYTES);
        let mut query = CursorQuery::new(&mut budget, 8192).unwrap();
        let (query, saved) = crate::mem::guard::forbid_alloc(|| {
            query
                .bind(
                    "SELECT 1",
                    &[],
                    &[],
                    &[],
                    crate::sql::type_inputs::InputImage::Admitted,
                    crate::sql::type_input_plans::Owner::Unlocated,
                    |_| Ok(()),
                    |statement, _| Ok(statement),
                )
                .unwrap();
            query.arena.alloc_slice_with(512, |_| 0xccu8).unwrap();
            let types = query
                .arena
                .retain_slice_with(2, |index| [23, 123456][index])
                .unwrap();
            let types = query.arena.freeze_retained_slice(types).unwrap();
            query.result_type_oids = Some(types);
            let before = query.arena.used();
            query.finish_source();
            assert!(!query.is_bound());
            assert!(query.retained.is_none());
            assert_eq!(query.result_type_oids().unwrap(), Some(&[23, 123456][..]));
            assert!(query.arena.used() < before);
            assert!(query.arena.used() <= Arena::retained_slice_capacity::<i32>(2).unwrap());
            (query, types)
        });
        let mut moved = query;
        crate::mem::guard::forbid_alloc(|| {
            moved.arena.alloc_slice_with(512, |_| 0xddu8).unwrap();
            assert_eq!(moved.result_type_oids().unwrap(), Some(&[23, 123456][..]));
            moved.clear();
            assert!(moved.result_type_oids().unwrap().is_none());
            assert!(moved.arena.retained_slice(saved).is_err());
            assert_eq!(moved.arena.used(), 0);
        });
    }

    #[test]
    fn cursor_owned_query_keeps_source_parameters_and_nested_records_after_moves() {
        let mut budget = Budget::new((32 << 10) + CursorQuery::ARENA_HEADER_BYTES);
        let mut query = CursorQuery::new(&mut budget, 16 << 10).unwrap();
        let mut source = String::from("SELECT $1, $2");
        let mut text = String::from("captured");
        let fields = [crate::sql::types::RecordField {
            name: "label",
            type_oid: crate::sql::types::oid::TEXT,
            type_mod: -1,
            value: Datum::Text(&text),
        }];
        crate::mem::guard::forbid_alloc(|| {
            query.bind(
                &source,
                &[Datum::Text(&text), Datum::Record(&fields)],
                &[],
                &[],
                crate::sql::type_inputs::InputImage::Admitted,
                crate::sql::type_input_plans::Owner::Unlocated,
                |_| Ok(()),
                |statement, _| Ok(statement),
            )
        })
        .unwrap();
        source.clear();
        text.clear();
        let mut moved = query;
        crate::mem::guard::forbid_alloc(|| {
            moved.with_query(|statement, params, _| {
                assert!(
                    matches!(statement, CursorStatement::Select(select) if select.items.len() == 2)
                );
                assert_eq!(params[0], Datum::Text("captured"));
                let Datum::Record(fields) = params[1] else {
                    panic!("typed record")
                };
                assert_eq!(fields[0].name, "label");
                assert_eq!(fields[0].value, Datum::Text("captured"));
            })
        })
        .unwrap();
        moved.clear();
        assert_eq!(
            moved.with_query(|_, _, _| ()).unwrap_err().sqlstate,
            sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE
        );
        crate::mem::guard::forbid_alloc(|| {
            moved.bind(
                "SELECT 42",
                &[],
                &[],
                &[],
                crate::sql::type_inputs::InputImage::Admitted,
                crate::sql::type_input_plans::Owner::Unlocated,
                |_| Ok(()),
                |statement, _| Ok(statement),
            )
        })
        .unwrap();
        moved
            .with_query(|_, params, _| assert!(params.is_empty()))
            .unwrap();
    }

    #[test]
    fn cursor_owned_query_preserves_null_types_beyond_routine_argument_limit() {
        use crate::sql::exec::{bound_parameter_type_oid, with_bound_parameter_types};
        use crate::sql::types::oid;

        let mut budget = Budget::new((64 << 10) + CursorQuery::ARENA_HEADER_BYTES);
        let mut query = CursorQuery::new(&mut budget, 64 << 10).unwrap();
        let types = [oid::DATE; 101];
        let params = [Datum::Null; 101];
        crate::mem::guard::forbid_alloc(|| {
            with_bound_parameter_types(&types, || {
                query.bind(
                    "SELECT $101",
                    &params,
                    &[],
                    &[],
                    crate::sql::type_inputs::InputImage::Admitted,
                    crate::sql::type_input_plans::Owner::Unlocated,
                    |_| Ok(()),
                    |statement, _| Ok(statement),
                )
            })
        })
        .unwrap();
        assert_eq!(bound_parameter_type_oid(101), None);
        let other_types = [oid::INT4; 101];
        crate::mem::guard::forbid_alloc(|| {
            with_bound_parameter_types(&other_types, || {
                query
                    .with_query(|_, params, _| {
                        assert_eq!(params[100], Datum::Null);
                        assert_eq!(bound_parameter_type_oid(101), Some(oid::DATE));
                        assert_eq!(bound_parameter_type_oid(0), None);
                        assert_eq!(bound_parameter_type_oid(102), None);
                    })
                    .unwrap();
                assert_eq!(bound_parameter_type_oid(101), Some(oid::INT4));
            });
        });
        assert_eq!(bound_parameter_type_oid(101), None);
    }

    #[test]
    fn cursor_owned_query_parameter_types_restore_after_unwind() {
        use crate::sql::exec::{bound_parameter_type_oid, with_bound_parameter_types};
        use crate::sql::types::oid;

        with_bound_parameter_types(&[oid::DATE, 0], || {
            assert_eq!(bound_parameter_type_oid(2), None);
            let result = std::panic::catch_unwind(|| {
                with_bound_parameter_types(&[oid::INT4], || {
                    assert_eq!(bound_parameter_type_oid(1), Some(oid::INT4));
                    panic!("unwind the nested parameter context");
                });
            });
            assert!(result.is_err());
            assert_eq!(bound_parameter_type_oid(1), Some(oid::DATE));
        });
        assert_eq!(bound_parameter_type_oid(1), None);
    }

    #[test]
    fn cursor_owned_query_copies_routine_locals_and_record_type_metadata() {
        use crate::sql::types::{RecordField, oid};

        let mut budget = Budget::new((64 << 10) + CursorQuery::ARENA_HEADER_BYTES);
        let mut query = CursorQuery::new(&mut budget, 64 << 10).unwrap();
        let mut text = String::from("opening value");
        let fields = [RecordField {
            name: "label",
            type_oid: oid::TEXT,
            type_mod: -1,
            value: Datum::Text(&text),
        }];
        let locals = [
            CursorLocal {
                name: SqlName::parse("r").unwrap(),
                type_oid: oid::RECORD,
                value: Datum::Record(&fields),
                conflict: crate::sql::guc::VariableConflict::Error,
            },
            CursorLocal {
                name: SqlName::parse("d").unwrap(),
                type_oid: oid::DATE,
                value: Datum::Null,
                conflict: crate::sql::guc::VariableConflict::Error,
            },
            CursorLocal {
                name: SqlName::parse("found").unwrap(),
                type_oid: oid::BOOL,
                value: Datum::Bool(true),
                conflict: crate::sql::guc::VariableConflict::Error,
            },
        ];
        crate::mem::guard::forbid_alloc(|| {
            query.bind(
                "SELECT r.label, d, found",
                &[],
                &locals,
                &[],
                crate::sql::type_inputs::InputImage::Admitted,
                crate::sql::type_input_plans::Owner::Unlocated,
                |_| Ok(()),
                |statement, _| Ok(statement),
            )
        })
        .unwrap();
        text.clear();
        crate::mem::guard::forbid_alloc(|| {
            query.with_query(|statement, params, arena| {
                let CursorStatement::Select(select) = statement else {
                    panic!("SELECT")
                };
                let crate::sql::ast::SelectItem::Expr { expression, .. } = select.items[0] else {
                    panic!("expression")
                };
                let value = crate::sql::eval::eval_full(
                    expression,
                    arena,
                    params,
                    &crate::sql::eval::NoColumns,
                    &crate::sql::eval::NO_HOOKS,
                )
                .unwrap();
                assert_eq!(value, Datum::Text("opening value"));
                assert_eq!(params[2], Datum::Null);
                assert_eq!(
                    crate::sql::exec::bound_parameter_type_oid(3),
                    Some(oid::DATE)
                );
                assert_eq!(params[3], Datum::Bool(true));
            })
        })
        .unwrap();
    }

    #[test]
    fn cursor_owned_query_retains_wide_records_after_input_memory_is_freed() {
        use crate::sql::types::{RecordField, oid};

        let mut budget = Budget::new((256 << 10) + CursorQuery::ARENA_HEADER_BYTES);
        let mut query = CursorQuery::new(&mut budget, 256 << 10).unwrap();
        let names: Vec<_> = (0..256).map(|index| format!("field{index}")).collect();
        let mut text = String::from("opening value");
        let fields: Vec<_> = names
            .iter()
            .map(|name| RecordField {
                name,
                type_oid: oid::TEXT,
                type_mod: -1,
                value: Datum::Text(&text),
            })
            .collect();
        let local = CursorLocal {
            name: SqlName::parse("r").unwrap(),
            type_oid: oid::RECORD,
            value: Datum::Record(&fields),
            conflict: crate::sql::guc::VariableConflict::Error,
        };
        crate::mem::guard::forbid_alloc(|| {
            query.bind(
                "SELECT $1, r.field255",
                &[Datum::Record(&fields)],
                &[local],
                &[],
                crate::sql::type_inputs::InputImage::Admitted,
                crate::sql::type_input_plans::Owner::Unlocated,
                |_| Ok(()),
                |statement, _| Ok(statement),
            )
        })
        .unwrap();
        drop(fields);
        drop(names);
        text.clear();
        crate::mem::guard::forbid_alloc(|| {
            query.with_query(|_, params, arena| {
                let detached = crate::sql::exec::detach_routine_datum(params[0], arena).unwrap();
                let Datum::Record(fields) = detached else {
                    panic!("record parameter")
                };
                assert_eq!(fields.len(), 256);
                assert_eq!(fields[255].name, "field255");
                assert_eq!(fields[255].value, Datum::Text("opening value"));
                assert_eq!(params[257], Datum::Text("opening value"));
            })
        })
        .unwrap();
    }

    #[test]
    fn cursor_owned_query_keeps_captured_types_separate_from_sql_routine_formals() {
        use crate::sql::ast::SelectItem;
        use crate::sql::types::{ColType, oid};

        let mut budget = Budget::new((32 << 10) + CursorQuery::ARENA_HEADER_BYTES);
        let mut query = CursorQuery::new(&mut budget, 16 << 10).unwrap();
        let arena = Arena::new(&mut budget, "routine parameter parsing", 4096).unwrap();
        let formal = [crate::storage::RoutineArgumentDef {
            name: SqlName::parse("p").unwrap(),
            ctype: ColType::Int4,
            user_type: None,
        }];
        crate::mem::guard::forbid_alloc(|| {
            let _formal_scope = crate::sql::exec::enter_routine_parameter_types(
                &formal,
                None,
                crate::sql::ast::Collation::None,
            )
            .unwrap();
            assert_eq!(
                crate::sql::exec::bound_parameter_type_oid(1),
                Some(oid::INT4)
            );
            crate::sql::exec::with_bound_parameter_types(&[oid::DATE], || {
                let mut parser = crate::sql::parser::Parser::new("SELECT p", &arena)
                    .unwrap()
                    .with_routine_parameters("f", &formal)
                    .unwrap();
                let Stmt::Select(select) = parser.next_stmt().unwrap().unwrap() else {
                    panic!("SELECT")
                };
                let SelectItem::Expr { expression, .. } = select.items[0] else {
                    panic!("expression")
                };
                assert_eq!(
                    crate::sql::exec::infer_type_pub(expression, None)
                        .unwrap()
                        .0,
                    oid::INT4
                );
            });
            query
                .bind(
                    "SELECT p",
                    &[],
                    &[CursorLocal {
                        name: SqlName::parse("p").unwrap(),
                        type_oid: oid::DATE,
                        value: Datum::Null,
                        conflict: crate::sql::guc::VariableConflict::Error,
                    }],
                    &[],
                    crate::sql::type_inputs::InputImage::Admitted,
                    crate::sql::type_input_plans::Owner::Unlocated,
                    |_| Ok(()),
                    |statement, _| Ok(statement),
                )
                .unwrap();
            query
                .with_query(|statement, _, _| {
                    let CursorStatement::Select(select) = statement else {
                        panic!("SELECT")
                    };
                    let SelectItem::Expr { expression, .. } = select.items[0] else {
                        panic!("expression")
                    };
                    assert_eq!(
                        crate::sql::exec::infer_type_pub(expression, None)
                            .unwrap()
                            .0,
                        oid::DATE
                    );
                })
                .unwrap();
        });
    }

    #[test]
    fn cursor_owned_query_nested_parameter_scopes_restore_the_innermost_declaration() {
        use crate::sql::exec::{
            bound_parameter_type_oid, enter_routine_parameter_types, with_bound_parameter_types,
        };
        use crate::sql::types::{ColType, oid};
        let formal = [crate::storage::RoutineArgumentDef {
            name: SqlName::parse("p").unwrap(),
            ctype: ColType::Int4,
            user_type: None,
        }];
        with_bound_parameter_types(&[oid::DATE], || {
            {
                let _formal_scope =
                    enter_routine_parameter_types(&formal, None, crate::sql::ast::Collation::None)
                        .unwrap();
                assert_eq!(bound_parameter_type_oid(1), Some(oid::INT4));
                with_bound_parameter_types(&[oid::TEXT], || {
                    assert_eq!(bound_parameter_type_oid(1), Some(oid::TEXT))
                });
                assert_eq!(bound_parameter_type_oid(1), Some(oid::INT4));
            }
            assert_eq!(bound_parameter_type_oid(1), Some(oid::DATE));
        });
        let source = vec![oid::DATE];
        let escaped = with_bound_parameter_types(&source, || {
            enter_routine_parameter_types(&formal, None, crate::sql::ast::Collation::None).unwrap()
        });
        drop(source);
        drop(escaped);
        assert_eq!(bound_parameter_type_oid(1), None);
    }

    #[test]
    fn cursor_owned_query_rejects_extra_commands_and_recovers_after_capacity_errors() {
        let mut budget = Budget::new(4096 + CursorQuery::ARENA_HEADER_BYTES);
        let mut query = CursorQuery::new(&mut budget, 4096).unwrap();
        assert_eq!(
            query
                .bind(
                    "SELECT 1; SELECT 2",
                    &[],
                    &[],
                    &[],
                    crate::sql::type_inputs::InputImage::Admitted,
                    crate::sql::type_input_plans::Owner::Unlocated,
                    |_| Ok(()),
                    |statement, _| Ok(statement),
                )
                .unwrap_err()
                .sqlstate,
            sqlstate::INVALID_CURSOR_DEFINITION
        );
        let wide = "x".repeat(8192);
        let error = crate::mem::guard::forbid_alloc(|| {
            query.bind(
                &wide,
                &[],
                &[],
                &[],
                crate::sql::type_inputs::InputImage::Admitted,
                crate::sql::type_input_plans::Owner::Unlocated,
                |_| Ok(()),
                |statement, _| Ok(statement),
            )
        })
        .unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        assert!(error.message.as_str().contains("cursor_query_bytes"));
        let error = crate::mem::guard::forbid_alloc(|| {
            query.bind(
                "SELECT $1",
                &[Datum::Text(&wide)],
                &[],
                &[],
                crate::sql::type_inputs::InputImage::Admitted,
                crate::sql::type_input_plans::Owner::Unlocated,
                |_| Ok(()),
                |statement, _| Ok(statement),
            )
        })
        .unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        assert!(error.message.as_str().contains("cursor_query_bytes"));
        crate::mem::guard::forbid_alloc(|| {
            query.bind(
                "SELECT 1",
                &[],
                &[],
                &[],
                crate::sql::type_inputs::InputImage::Admitted,
                crate::sql::type_input_plans::Owner::Unlocated,
                |_| Ok(()),
                |statement, _| Ok(statement),
            )
        })
        .unwrap();
    }
    #[test]
    fn cursor_owned_query_retains_domain_parameter_identity_without_borrowing_catalog() {
        use crate::sql::exec::{
            bound_parameter_type_oid, enter_routine_parameter_types, with_bound_parameter_types,
        };
        use crate::sql::types::{ColType, oid};
        struct DomainCatalog;
        impl crate::sql::eval::CatalogAccess for DomainCatalog {
            fn type_schema_exists(&self, _: &str) -> bool {
                unreachable!()
            }

            fn relation_is_visible(&self, _: i32) -> Option<bool> {
                unreachable!()
            }

            fn type_is_visible(&self, _: i32) -> Option<bool> {
                unreachable!()
            }

            fn function_is_visible(&self, _: i32) -> Option<bool> {
                unreachable!()
            }

            fn collation_is_visible(&self, _: i32) -> Option<bool> {
                unreachable!()
            }

            fn relation_is_publishable(&self, _: i32) -> Option<bool> {
                unreachable!()
            }

            fn index_def<'a>(
                &self,
                _: i32,
                _: i32,
                _: bool,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                unreachable!()
            }

            fn constraint_def<'a>(
                &self,
                _: i32,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                unreachable!()
            }

            fn partition_key_def<'a>(
                &self,
                _: i32,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                unreachable!()
            }

            fn relname<'a>(&self, _: i32, _: &'a Arena) -> Result<Option<&'a str>, SqlError> {
                unreachable!()
            }

            fn reloid(&self, _: &str) -> Result<Option<i32>, SqlError> {
                unreachable!()
            }

            fn comment<'a>(
                &self,
                _: crate::sql::eval::DescriptionTarget<'_>,
                _: u32,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                unreachable!()
            }

            fn declared_user_type_oid(
                &self,
                ctype: ColType,
                identity: crate::storage::UserTypeName,
            ) -> Option<i32> {
                assert_eq!(ctype, ColType::Date);
                assert_eq!(identity.name.as_str(), "cursor_day");
                Some(123456)
            }
        }
        let formal = [crate::storage::RoutineArgumentDef {
            name: SqlName::parse("p").unwrap(),
            ctype: ColType::Date,
            user_type: Some(crate::storage::UserTypeName::declaration(
                SqlName::parse("public").unwrap(),
                SqlName::parse("cursor_day").unwrap(),
            )),
        }];
        let mut budget = Budget::new((16 << 10) + CursorQuery::ARENA_HEADER_BYTES);
        let mut query = CursorQuery::new(&mut budget, 16 << 10).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            with_bound_parameter_types(&[oid::INT4], || {
                let scope = {
                    let catalog = DomainCatalog;
                    enter_routine_parameter_types(
                        &formal,
                        Some(&catalog),
                        crate::sql::ast::Collation::None,
                    )
                    .unwrap()
                };
                assert_eq!(bound_parameter_type_oid(1), Some(123456));
                query
                    .bind(
                        "SELECT $1",
                        &[Datum::Null],
                        &[],
                        &[],
                        crate::sql::type_inputs::InputImage::Admitted,
                        crate::sql::type_input_plans::Owner::Unlocated,
                        |_| Ok(()),
                        |statement, _| Ok(statement),
                    )
                    .unwrap();
                drop(scope);
                assert_eq!(bound_parameter_type_oid(1), Some(oid::INT4));
                let error =
                    enter_routine_parameter_types(&formal, None, crate::sql::ast::Collation::None)
                        .err()
                        .expect("missing declared type");
                assert_eq!(error.sqlstate, sqlstate::UNDEFINED_OBJECT);
                assert_eq!(bound_parameter_type_oid(1), Some(oid::INT4));
                let too_many = [formal[0]; 101];
                let error = enter_routine_parameter_types(
                    &too_many,
                    Some(&DomainCatalog),
                    crate::sql::ast::Collation::None,
                )
                .err()
                .expect("argument limit");
                assert_eq!(error.sqlstate, sqlstate::TOO_MANY_ARGUMENTS);
                assert_eq!(bound_parameter_type_oid(1), Some(oid::INT4));
            });
            query
                .with_query(|_, params, _| {
                    assert_eq!(params[0], Datum::Null);
                    assert_eq!(bound_parameter_type_oid(1), Some(123456));
                })
                .unwrap();
        });
        assert_eq!(bound_parameter_type_oid(1), None);
    }
    #[test]
    fn cursor_owned_query_record_expansion_checks_the_complete_field_count() {
        let mut budget = Budget::new((2 << 20) + CursorQuery::ARENA_HEADER_BYTES);
        let mut query = CursorQuery::new(&mut budget, 2 << 20).unwrap();
        for fields in [crate::sql::MAX_PROJ - 1, crate::sql::MAX_PROJ] {
            let values = vec!["1"; fields].join(",");
            let sql = format!("SELECT ROW((ROW({values})).*, 1)");
            crate::mem::guard::forbid_alloc(|| {
                query
                    .bind(
                        &sql,
                        &[],
                        &[],
                        &[],
                        crate::sql::type_inputs::InputImage::Admitted,
                        crate::sql::type_input_plans::Owner::Unlocated,
                        |_| Ok(()),
                        |statement, _| Ok(statement),
                    )
                    .unwrap();
                query
                    .with_query(|statement, _, _| {
                        let CursorStatement::Select(select) = statement else {
                            panic!("SELECT")
                        };
                        let crate::sql::ast::SelectItem::Expr { expression, .. } = select.items[0]
                        else {
                            panic!("expression")
                        };
                        let mut visited = 0;
                        let result = crate::sql::exec::record_shape_metadata(
                            expression,
                            &crate::sql::exec::NoCols,
                            |_, _| {
                                visited += 1;
                            },
                        );
                        assert_eq!(visited, crate::sql::MAX_PROJ);
                        if fields == crate::sql::MAX_PROJ {
                            let error = result.unwrap_err();
                            assert_eq!(error.sqlstate, sqlstate::TOO_MANY_COLUMNS);
                            let error = crate::sql::exec::infer_type_res(
                                expression,
                                &crate::sql::exec::NoCols,
                            )
                            .unwrap_err();
                            assert_eq!(error.sqlstate, sqlstate::TOO_MANY_COLUMNS);
                            assert_eq!(
                                error.message.as_str(),
                                "ROW expressions can have at most 1664 entries"
                            );
                        } else {
                            assert_eq!(result.unwrap(), Some(crate::sql::MAX_PROJ));
                        }
                    })
                    .unwrap();
            });
        }
    }
}
