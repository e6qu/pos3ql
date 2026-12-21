//! A retained query level whose inputs are bound by the enclosing join.

use super::*;
use crate::mem::arena::LeasedArena;
use crate::sql::ast::{BoundLiteralValue, Join, OrderBy, SourcePosition, WrittenQuery};
use core::cell::Cell;

// The child's planner and reader use one reusable lease. Sorts and groups
// reserve their row storage separately from the same plan-build pool.
const PLAN_BYTES: usize = 512 << 10;

pub(in super::super) struct Child<'a> {
    reader: Option<&'a mut RetainedSelect<'a>>,
    memory: OwnedArenaSlice<'a, LeasedArena>,
    returned: usize,
    replay: usize,
}

impl<'a> Child<'a> {
    pub(super) fn admit(
        select: &'a Select<'a>,
        scope: &QueryScope<'a>,
        outer: &scan::JoinRow<'_, '_, '_>,
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
    ) -> Result<Option<(Self, InputTables<'a>)>, SqlError> {
        let backing = storage
            .plan_build()
            .lease::<u8>(PLAN_BYTES)
            .map_err(|error| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "retained LATERAL child exceeds plan_build_bytes: {}",
                    error
                )
                .plan_build_exhausted()
            })?;
        let mut memory = LeasedArena::new("retained LATERAL child", backing);
        let sources = {
            let work = memory.arena();
            let inputs = InputProbe::new(work);
            let binding = Binding {
                outer,
                storage,
                txid,
                arena: work,
                inputs: Some(&inputs),
                outer_references: Cell::new(0),
            };
            let probe = binding.bind(select, scope).and_then(|bound| match bound {
                Some(bound) => RetainedSelect::open_mode(
                    storage,
                    txid,
                    bound,
                    &[],
                    work,
                    work,
                    None,
                    RetainedMode::Statement,
                    RetainedUse::Stream,
                    StatementUse::Lateral(crate::sql::query::ProducerMemory::Retained),
                    Some(work),
                )
                .map(|reader| reader.is_some()),
                None => Ok(false),
            });
            // A typed NULL describes a binding without reading an outer row.
            // If planning needs a real value, leave this shape with general execution.
            match probe {
                Ok(true) => {
                    let collected = inputs.sources();
                    InputTables {
                        tables: arena
                            .alloc_slice_copy(collected.tables)
                            .map_err(|_| arena_full())?,
                        deferred: collected.deferred,
                    }
                }
                Ok(false) => return Ok(None),
                Err(error)
                    if matches!(
                        error.sqlstate.as_str(),
                        sqlstate::PROGRAM_LIMIT_EXCEEDED | sqlstate::QUERY_CANCELED
                    ) =>
                {
                    return Err(error);
                }
                Err(_) => return Ok(None),
            }
        };
        memory.reset();
        let mut value = Some(memory);
        let memory = arena
            .alloc_owned_slice_with(1, |_| value.take().expect("one child arena"))
            .map_err(|_| arena_full())?;
        Ok(Some((
            Self {
                reader: None,
                memory,
                returned: 0,
                replay: 0,
            },
            sources,
        )))
    }

    pub(super) fn rescan(&mut self, replay: usize) {
        self.reader = None;
        self.memory[0].reset();
        self.returned = 0;
        self.replay = replay;
    }

    pub(super) fn position(&self) -> usize {
        self.returned.max(self.replay)
    }

    pub(super) fn next(
        &mut self,
        select: &'a Select<'a>,
        scope: &QueryScope<'a>,
        outer: &scan::JoinRow<'_, '_, '_>,
        shared: SharedReaders<'a>,
        pull: &mut Pull<'_, 'a>,
    ) -> Result<Option<RetainedRow<'a>>, SqlError> {
        // SAFETY: the unique child arena header is in the parent arena and
        // cannot move. Only this record keeps references into its allocations.
        // Rescan clears the reader before reset runs its finalizers. A row is
        // copied into the parent arena before any borrow leaves this method.
        let arena: &'a Arena = unsafe { &*core::ptr::from_ref(self.memory[0].arena()) };
        if self.reader.is_none() {
            let binding = Binding {
                outer,
                arena,
                storage: pull.storage,
                txid: pull.txid,
                inputs: None,
                outer_references: Cell::new(0),
            };
            let opened = (|| {
                let bound = binding
                    .bind(select, scope)?
                    .ok_or_else(child_plan_changed)?;
                RetainedSelect::open_mode(
                    pull.storage,
                    pull.txid,
                    bound,
                    shared.params,
                    arena,
                    arena,
                    None,
                    RetainedMode::Statement,
                    RetainedUse::Stream,
                    StatementUse::Lateral(shared.memory),
                    shared.owner,
                )?
                .ok_or_else(child_plan_changed)
            })();
            let reader = match opened
                .and_then(|reader| arena.alloc_finalized(reader).map_err(|_| arena_full()))
            {
                Ok(reader) => reader,
                Err(error) => {
                    self.memory[0].reset();
                    return Err(error);
                }
            };
            self.reader = Some(reader);
        }
        let reader = self.reader.as_deref_mut().expect("opened child");
        loop {
            check_timeout()?;
            let params = shared.params;
            if let Some((skip, remaining)) = reader.statement_bounds(
                pull.storage,
                pull.txid,
                pull.work,
                params,
                pull.sequences,
            )? {
                reader.apply_statement_bounds(skip, remaining);
            }
            if reader.limit_reached() {
                return Ok(None);
            }
            reader.start_generator(pull.storage, pull.txid, arena, params)?;
            if !reader.prepare_statement_row(
                pull.storage,
                pull.txid,
                pull.observed_at,
                arena,
                pull.scratch.reborrow(),
                pull.work,
                params,
                pull.sequences,
            )? {
                return Ok(None);
            }
            let work = pull.work;
            let mark = work.mark();
            let result = (|| {
                if !reader.evaluate_statement_predicate(
                    pull.storage,
                    pull.txid,
                    work,
                    params,
                    None,
                    None,
                    work,
                )? {
                    reader.finish_statement_row(arena, false);
                    return Ok(None);
                }
                let mut values = crate::mem::arena::ArenaList::new(work);
                for index in 0..reader.statement_items_len() {
                    let item = reader.evaluate_statement_item(
                        index,
                        pull.storage,
                        pull.txid,
                        work,
                        params,
                        None,
                        None,
                        work,
                    )?;
                    for value in item {
                        values.push(*value).map_err(|_| arena_full())?;
                    }
                }
                if reader.skip_statement_row() {
                    reader.finish_statement_row(arena, false);
                    return Ok(None);
                }
                let output = (self.returned >= self.replay)
                    .then(|| {
                        crate::sql::exec::encode_projected_pub(values.as_slice(), pull.state_arena)
                    })
                    .transpose()?;
                reader.finish_statement_row(arena, true);
                self.returned += 1;
                Ok::<_, SqlError>(output)
            })();
            // SAFETY: any returned row was copied into the parent state arena.
            // Evaluation failures leave the child's pending row in its own arena.
            unsafe { work.rewind_to(mark) };
            if let Some(bytes) = result? {
                return Ok(Some(RetainedRow::Literal(bytes)));
            }
        }
    }
}

fn child_plan_changed() -> SqlError {
    sql_err!(
        sqlstate::INTERNAL_ERROR,
        "retained LATERAL child changed shape after binding"
    )
}

pub(super) fn supported(select: &Select<'_>, storage: &Storage, txid: u32) -> bool {
    join_clauses_retained(select, true, true)
        && select.windows.is_empty()
        && select.from.as_ref().is_none_or(|from| {
            core::iter::once(&from.base)
                .chain(from.joins.iter().map(|join| &join.table))
                .all(|table| {
                    table.sample.is_none()
                        && table.join_members.is_none()
                        && if let Some(cte) = table.cte {
                            matches!(cte.source, MaterializedCteSource::Deferred(query) if independent(query))
                        } else if table.is_function_source() {
                            table.func_args.is_some() && table.rows_from.is_none()
                        } else if let Some(query) = table.subquery {
                            table.lateral || literal_source(query).is_some()
                        } else {
                            matches!(
                                storage.resolve_relation(table.schema, table.table, txid),
                                Some(crate::storage::ResolvedRelation::Table(_))
                            )
                        }
                })
        })
}

/// The SELECT that a FROM item written as a lateral function executes.
pub(super) fn function<'a>(
    table: &TableRef<'a>,
    arena: &'a Arena,
) -> Result<&'a Select<'a>, SqlError> {
    let items = arena
        .alloc([SelectItem::Wildcard(SourcePosition::UNKNOWN)])
        .map_err(|_| arena_full())?;
    Ok(arena
        .alloc(Select {
            items,
            distinct: false,
            distinct_on: &[],
            from: Some(FromClause {
                base: TableRef {
                    lateral: false,
                    ..*table
                },
                joins: &[],
            }),
            where_clause: None,
            group_by: &[],
            grouping_set_quantifier: crate::sql::ast::GroupingSetQuantifier::All,
            grouping_sets: &[],
            having: None,
            order_by: &[],
            limit: None,
            offset: None,
            with_ties: false,
            with: &[],
            set_body: None,
            locking: &[],
            windows: &[],
            written: WrittenQuery::PLAIN,
            minmax_subquery: None,
            instrument_origin: None,
            cursor_fraction: crate::sql::ast::CursorFraction::ALL,
        })
        .map_err(|_| arena_full())?)
}

struct Binding<'r, 'a: 'r, 'outer> {
    outer: &'r scan::JoinRow<'r, 'r, 'outer>,
    storage: &'r Storage,
    txid: u32,
    arena: &'a Arena,
    inputs: Option<&'r InputProbe<'a>>,
    outer_references: Cell<usize>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the rewrite carries SQL diagnostics without allocating heap storage"
)]
enum BindingError {
    Unsupported,
    Sql(SqlError),
}

impl From<SqlError> for BindingError {
    fn from(error: SqlError) -> Self {
        Self::Sql(error)
    }
}

impl From<crate::mem::arena::ArenaFull> for BindingError {
    fn from(_: crate::mem::arena::ArenaFull) -> Self {
        Self::Sql(arena_full())
    }
}

type ResolveLocal<'r> = dyn Fn(Option<&str>, &str) -> Result<bool, SqlError> + 'r;

/// The earlier query levels still read their own rows. The last level in
/// columns is the already available row whose values the rewrite copies.
#[derive(Clone, Copy)]
struct Enclosing<'r, 'v> {
    columns: &'r dyn ColumnLookup<'v>,
    local: Option<&'r ResolveLocal<'r>>,
}

#[derive(Clone, Copy)]
struct Level<'r, 'd, 'v> {
    scope: &'r QueryScope<'d>,
    visible: usize,
    enclosing: Enclosing<'r, 'v>,
}

impl<'r, 'd, 'v> Level<'r, 'd, 'v> {
    fn current_column(self, qualifier: Option<&str>, name: &str) -> Result<bool, SqlError> {
        match self.scope.find_column_prefix(self.visible, qualifier, name) {
            Ok(_) => Ok(true),
            Err(error)
                if error.sqlstate == sqlstate::UNDEFINED_TABLE
                    || qualifier.is_none() && error.sqlstate == sqlstate::UNDEFINED_COLUMN =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn local_column(self, qualifier: Option<&str>, name: &str) -> Result<bool, SqlError> {
        if self.current_column(qualifier, name)? {
            return Ok(true);
        }
        self.enclosing
            .local
            .map_or(Ok(false), |local| local(qualifier, name))
    }

    fn columns<'s>(
        self,
        storage: &'s Storage,
        txid: u32,
        arena: &'s Arena,
    ) -> CatalogScopeCols<'r, 'd, 'v, 's> {
        CatalogScopeCols {
            scope: self.scope,
            outer: Some(self.enclosing.columns),
            storage,
            txid,
            arena,
        }
    }
}

impl<'a> Binding<'_, 'a, '_> {
    fn bind(
        &self,
        select: &'a Select<'a>,
        scope: &QueryScope<'_>,
    ) -> Result<Option<&'a Select<'a>>, SqlError> {
        match self.select(
            select,
            Level {
                scope,
                visible: scope.n,
                enclosing: Enclosing {
                    columns: self.outer,
                    local: None,
                },
            },
        ) {
            Ok(bound) => Ok(Some(bound)),
            Err(BindingError::Unsupported) => Ok(None),
            Err(BindingError::Sql(error)) => Err(error),
        }
    }

    fn remember_tables(&self, scope: &QueryScope<'_>) -> Result<(), BindingError> {
        if let Some(inputs) = self.inputs {
            for &slot in &scope.slots[..scope.n] {
                inputs.table(slot)?;
            }
        }
        Ok(())
    }

    fn select(
        &self,
        select: &'a Select<'a>,
        level: Level<'_, '_, '_>,
    ) -> Result<&'a Select<'a>, BindingError> {
        crate::sql::stack_depth::check_stack_depth()?;
        if !supported(select, self.storage, self.txid) {
            return Err(BindingError::Unsupported);
        }
        self.remember_tables(level.scope)?;
        let mut items = crate::mem::arena::ArenaList::new(self.arena);
        for item in select.items {
            let rewritten = match *item {
                SelectItem::Expr { expression, alias } => SelectItem::Expr {
                    expression: self.expression(expression, level)?,
                    alias,
                },
                SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => *item,
                SelectItem::RecordStar(_) => return Err(BindingError::Unsupported),
            };
            items.push(rewritten)?;
        }
        let key = |expression: &'a Expr<'a>, clause| {
            if let Expr::Column {
                qualifier: None,
                name,
            } = expression
                && (clause != "GROUP BY" || !level.current_column(None, name)?)
                && !core::ptr::eq(
                    crate::sql::exec::resolve_output_name(expression, select.items, clause)?,
                    expression,
                )
            {
                return Ok(expression);
            }
            self.expression(expression, level)
        };
        let mut order = crate::mem::arena::ArenaList::new(self.arena);
        for item in select.order_by {
            order.push(OrderBy {
                expression: key(item.expression, "ORDER BY")?,
                ..*item
            })?;
        }
        let keys = |expressions: &'a [&'a Expr<'a>], clause| {
            let mut keys = crate::mem::arena::ArenaList::new(self.arena);
            for expression in expressions {
                keys.push(key(expression, clause)?)?;
            }
            Ok::<_, BindingError>(keys.as_slice())
        };
        let from = select
            .from
            .as_ref()
            .map(|inputs| {
                let mut joins = crate::mem::arena::ArenaList::new(self.arena);
                for (index, join) in inputs.joins.iter().enumerate() {
                    let left = Level {
                        visible: index + 1,
                        ..level
                    };
                    let joined = Level {
                        visible: index + 2,
                        ..level
                    };
                    if join.on.is_some_and(Expr::contains_subquery) {
                        return Err(BindingError::Unsupported);
                    }
                    joins.push(Join {
                        table: self.source(&join.table, left)?,
                        on: self.optional(join.on, joined)?,
                        ..*join
                    })?;
                }
                Ok(FromClause {
                    base: self.source(
                        &inputs.base,
                        Level {
                            visible: 0,
                            ..level
                        },
                    )?,
                    joins: joins.as_slice(),
                })
            })
            .transpose()?;
        if [select.limit, select.offset]
            .into_iter()
            .flatten()
            .any(Expr::contains_subquery)
        {
            return Err(BindingError::Unsupported);
        }
        Ok(self.arena.alloc(Select {
            items: items.as_slice(),
            from,
            where_clause: self.optional(select.where_clause, level)?,
            group_by: keys(select.group_by, "GROUP BY")?,
            distinct_on: keys(select.distinct_on, "DISTINCT ON")?,
            having: self.optional(select.having, level)?,
            order_by: order.as_slice(),
            limit: self.optional(select.limit, level)?,
            offset: self.optional(select.offset, level)?,
            ..*select
        })?)
    }

    fn optional(
        &self,
        expression: Option<&'a Expr<'a>>,
        level: Level<'_, '_, '_>,
    ) -> Result<Option<&'a Expr<'a>>, BindingError> {
        expression
            .map(|expression| self.expression(expression, level))
            .transpose()
    }

    fn expression(
        &self,
        expression: &'a Expr<'a>,
        level: Level<'_, '_, '_>,
    ) -> Result<&'a Expr<'a>, BindingError> {
        let catalog = storage_catalog(self.storage, self.arena, self.txid);
        let columns = level.columns(self.storage, self.txid, self.arena);
        let bound = crate::sql::ast::rewrite_expression(expression, self.arena, &mut |node| {
            let sublink = |select| {
                // First-read expression subqueries own their stores separately.
                if crate::sql::query::cte::select_relations(select, &mut |table| {
                    usize::from(table.cte.is_some())
                }) != 0
                {
                    return Err(BindingError::Unsupported);
                }
                let before = self.outer_references.get();
                let bound = self.nested(select, level)?;
                // Subqueries independent of this binding may use one slot
                // for the whole statement. Do not start a copy for each row.
                if self.outer_references.get() == before {
                    return Err(BindingError::Unsupported);
                }
                Ok(bound)
            };
            let replaced = match *node {
                Expr::Column { qualifier, name } => {
                    if level.local_column(qualifier, name)? {
                        return Ok(None);
                    }
                    return self.literal(node, qualifier, name).map(Some);
                }
                Expr::Subquery(select) => Expr::Subquery(sublink(select)?),
                Expr::Exists(select) => Expr::Exists(sublink(select)?),
                Expr::ArraySubquery(select) => Expr::ArraySubquery(sublink(select)?),
                Expr::RowSubquery { select, arity } => Expr::RowSubquery {
                    select: sublink(select)?,
                    arity,
                },
                Expr::InSubquery {
                    operand,
                    select,
                    negated,
                } => Expr::InSubquery {
                    operand: self.expression(operand, level)?,
                    select: sublink(select)?,
                    negated,
                },
                Expr::QuantifiedSubquery {
                    operand,
                    operator,
                    select,
                    all,
                } => Expr::QuantifiedSubquery {
                    operand: self.expression(operand, level)?,
                    operator,
                    select: sublink(select)?,
                    all,
                },
                _ => return Ok(None),
            };
            Ok(Some(self.arena.alloc(replaced)?))
        })?;
        if !safe(bound, &columns, &catalog)? {
            return Err(BindingError::Unsupported);
        }
        Ok(bound)
    }

    fn with_enclosing<T>(
        &self,
        level: Level<'_, '_, '_>,
        bind: impl FnOnce(Enclosing<'_, '_>) -> Result<T, BindingError>,
    ) -> Result<T, BindingError> {
        let row = scan::JoinRow {
            scope: level.scope,
            values: scan::JoinRowValues::Flat {
                values: &[],
                offsets: &[],
                present: &[],
            },
            rowids: &[],
            visible: level.visible,
            arena: self.arena,
        };
        let outer = crate::sql::query::scope::OuterColumnTypes(level.enclosing.columns);
        let columns = scan::Chained {
            inner: &row,
            outer: Some(&outer),
        };
        let local = |qualifier: Option<&str>, name: &str| level.local_column(qualifier, name);
        bind(Enclosing {
            columns: &columns,
            local: Some(&local),
        })
    }

    fn nested(
        &self,
        select: &'a Select<'a>,
        level: Level<'_, '_, '_>,
    ) -> Result<&'a Select<'a>, BindingError> {
        self.with_enclosing(level, |enclosing| {
            let scope = match &select.from {
                Some(from) => QueryScope::resolve_schema_with_join_conditions(
                    self.storage,
                    from,
                    self.txid,
                    self.arena,
                    Some(enclosing.columns),
                )?,
                None => QueryScope::singleton(self.storage, self.txid, self.arena)?,
            };
            self.select(
                select,
                Level {
                    scope: &scope,
                    visible: scope.n,
                    enclosing,
                },
            )
        })
    }

    fn source(
        &self,
        input: &'a TableRef<'a>,
        level: Level<'_, '_, '_>,
    ) -> Result<TableRef<'a>, BindingError> {
        if let Some(inputs) = self.inputs
            && let Some(cte) = input.cte
            && let MaterializedCteSource::Deferred(query) = cte.source
            && !inputs.producer(query, self.storage, self.txid)?
        {
            return Err(BindingError::Unsupported);
        }
        if let Some(select) = input.subquery.filter(|_| input.lateral) {
            return Ok(TableRef {
                subquery: Some(self.nested(select, level)?),
                ..*input
            });
        }
        let Some(arguments) = input.func_args else {
            return Ok(*input);
        };
        self.with_enclosing(level, |enclosing| {
            let empty = QueryScope::singleton(self.storage, self.txid, self.arena)?;
            let empty = Level {
                scope: &empty,
                visible: 0,
                enclosing,
            };
            let columns = empty.columns(self.storage, self.txid, self.arena);
            let catalog = storage_catalog(self.storage, self.arena, self.txid);
            let mut bound = crate::mem::arena::ArenaList::new(self.arena);
            for argument in arguments {
                if argument.contains_subquery()
                    || !grouping::before_input_end(argument, &columns, &catalog)?
                {
                    return Err(BindingError::Unsupported);
                }
                bound.push(self.expression(argument, empty)?)?;
            }
            Ok(TableRef {
                func_args: Some(bound.as_slice()),
                ..*input
            })
        })
    }

    fn literal(
        &self,
        expression: &'a Expr<'a>,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<&'a Expr<'a>, BindingError> {
        let value = if self.inputs.is_some() {
            Datum::Null
        } else {
            self.outer.lookup(qualifier, name)?
        };
        let type_oid = self.outer.resolve_column_type(qualifier, name)?.oid();
        let value = crate::sql::exec::encode_projected_pub(&[value], self.arena)?;
        self.outer_references.set(self.outer_references.get() + 1);
        Ok(self.arena.alloc(Expr::BoundLiteral {
            value: BoundLiteralValue::Folded(value),
            type_oid,
            type_mod: self.outer.column_type_mod(qualifier, name),
            collation: Some(self.outer.collation(qualifier, name)),
            source: expression,
        })?)
    }
}

fn safe(
    expression: &Expr<'_>,
    columns: &CatalogScopeCols<'_, '_, '_, '_>,
    catalog: &dyn crate::sql::eval::CatalogAccess,
) -> Result<bool, SqlError> {
    let mut supported = true;
    crate::sql::query::walk_expression_tree(expression, &mut |node| {
        supported &= !matches!(
            node,
            Expr::Param(_)
                | Expr::RoutineParam { .. }
                | Expr::WholeRow(_)
                | Expr::SchemaColumn { .. }
        );
    })?;
    Ok(supported
        && !crate::sql::query::expr_has_window(expression)
        && !crate::sql::eval::routine_input_handoff_kept_subqueries(
            expression,
            Some(catalog),
            &|_| false,
        )
        && !crate::sql::query::predicate_safety::expression_properties(
            expression,
            columns,
            columns.storage,
            columns.txid,
            crate::sql::query::predicate_safety::AnalysisStage::RuntimeProjection,
            columns.arena,
        )?
        .volatile)
}
