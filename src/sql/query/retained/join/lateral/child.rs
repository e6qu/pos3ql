//! A retained query level whose inputs are bound by the enclosing join.

use super::*;
use crate::mem::arena::LeasedArena;
use crate::sql::ast::{BoundLiteralValue, Join, OrderBy, SourcePosition, WrittenQuery};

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
    ) -> Result<Option<Self>, SqlError> {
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
        let admitted = {
            let work = memory.arena();
            let binding = Binding {
                scope,
                outer,
                storage,
                txid,
                arena: work,
                describe: true,
            };
            let probe = binding.select(select).and_then(|bound| match bound {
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
                    StatementUse::Lateral,
                    None,
                )
                .map(|reader| reader.is_some()),
                None => Ok(false),
            });
            // A typed NULL describes a binding without reading an outer row.
            // If planning needs a real value, leave this shape with general execution.
            match probe {
                Ok(admitted) => admitted,
                Err(error)
                    if matches!(
                        error.sqlstate.as_str(),
                        sqlstate::PROGRAM_LIMIT_EXCEEDED | sqlstate::QUERY_CANCELED
                    ) =>
                {
                    return Err(error);
                }
                Err(_) => false,
            }
        };
        if !admitted {
            return Ok(None);
        }
        memory.reset();
        let mut value = Some(memory);
        let memory = arena
            .alloc_owned_slice_with(1, |_| value.take().expect("one child arena"))
            .map_err(|_| arena_full())?;
        Ok(Some(Self {
            reader: None,
            memory,
            returned: 0,
            replay: 0,
        }))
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
        pull: &mut Pull<'_, 'a>,
    ) -> Result<Option<RetainedRow<'a>>, SqlError> {
        // SAFETY: the unique child arena header is in the parent arena and
        // cannot move. Only this record keeps references into its allocations.
        // Rescan clears the reader before reset runs its finalizers. A row is
        // copied into the parent arena before any borrow leaves this method.
        let arena: &'a Arena = unsafe { &*core::ptr::from_ref(self.memory[0].arena()) };
        if self.reader.is_none() {
            let binding = Binding {
                scope,
                outer,
                arena,
                storage: pull.storage,
                txid: pull.txid,
                describe: false,
            };
            let opened = (|| {
                let bound = binding.select(select)?.ok_or_else(child_plan_changed)?;
                RetainedSelect::open_mode(
                    pull.storage,
                    pull.txid,
                    bound,
                    &[],
                    arena,
                    arena,
                    None,
                    RetainedMode::Statement,
                    RetainedUse::Stream,
                    StatementUse::Lateral,
                    None,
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
            let params = &[];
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
        && select.from.as_ref().is_some_and(|from| {
            core::iter::once(&from.base)
                .chain(from.joins.iter().map(|join| &join.table))
                .all(|table| {
                    !table.lateral
                        && table.sample.is_none()
                        && table.cte.is_none()
                        && table.join_members.is_none()
                        && if table.is_function_source() {
                            table.func_args.is_some()
                                && table.rows_from.is_none()
                                && from.joins.is_empty()
                        } else if let Some(query) = table.subquery {
                            literal_source(query).is_some()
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

struct Binding<'r, 'a: 'r, 'definition, 'outer> {
    scope: &'r QueryScope<'definition>,
    outer: &'r scan::JoinRow<'r, 'r, 'outer>,
    storage: &'r Storage,
    txid: u32,
    arena: &'a Arena,
    describe: bool,
}

struct BindingError(SqlError);

impl From<crate::mem::arena::ArenaFull> for BindingError {
    fn from(_: crate::mem::arena::ArenaFull) -> Self {
        Self(arena_full())
    }
}

impl<'a> Binding<'_, 'a, '_, '_> {
    fn select(&self, select: &'a Select<'a>) -> Result<Option<&'a Select<'a>>, SqlError> {
        let inputs = select.from.as_ref().expect("a child source");
        let catalog = storage_catalog(self.storage, self.arena, self.txid);
        let columns = CatalogScopeCols {
            scope: self.scope,
            outer: Some(self.outer),
            storage: self.storage,
            txid: self.txid,
            arena: self.arena,
        };
        let expressions = select
            .items
            .iter()
            .filter_map(|item| match item {
                SelectItem::Expr { expression, .. } => Some(*expression),
                _ => None,
            })
            .chain(select.where_clause)
            .chain(select.having)
            .chain(select.limit)
            .chain(select.offset)
            .chain(inputs.joins.iter().filter_map(|join| join.on));
        for expression in expressions {
            if !safe(expression, &columns, &catalog)? {
                return Ok(None);
            }
        }
        let mut items = crate::mem::arena::ArenaList::new(self.arena);
        for item in select.items {
            let rewritten = match *item {
                SelectItem::Expr { expression, alias } => {
                    let bound = self.expression(expression, self.scope)?;
                    let alias = alias.or_else(|| match expression {
                        Expr::Column { name, .. } if !core::ptr::eq(expression, bound) => {
                            Some(*name)
                        }
                        _ => None,
                    });
                    SelectItem::Expr {
                        expression: bound,
                        alias,
                    }
                }
                SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => *item,
                SelectItem::RecordStar(_) => return Ok(None),
            };
            items.push(rewritten).map_err(|_| arena_full())?;
        }
        let key = |expression: &'a Expr<'a>, output_first: bool| {
            if let Expr::Column { qualifier: None, name } = expression
                && (output_first || self.scope.probe_column(None, name).is_none())
                && items.as_slice().iter().any(|item| matches!(item, SelectItem::Expr { alias: Some(alias), .. } if alias == name))
            {
                return Ok(Some(expression));
            }
            safe(expression, &columns, &catalog)?
                .then(|| self.expression(expression, self.scope))
                .transpose()
        };
        let mut order = crate::mem::arena::ArenaList::new(self.arena);
        for item in select.order_by {
            let Some(expression) = key(item.expression, true)? else {
                return Ok(None);
            };
            order
                .push(OrderBy {
                    expression,
                    ..*item
                })
                .map_err(|_| arena_full())?;
        }
        let keys = |expressions: &'a [&'a Expr<'a>], output_first| {
            let mut keys = crate::mem::arena::ArenaList::new(self.arena);
            for expression in expressions {
                let Some(bound) = key(expression, output_first)? else {
                    return Ok(None);
                };
                keys.push(bound).map_err(|_| arena_full())?;
            }
            Ok::<_, SqlError>(Some(keys.as_slice()))
        };
        let Some(group_by) = keys(select.group_by, false)? else {
            return Ok(None);
        };
        let Some(distinct_on) = keys(select.distinct_on, true)? else {
            return Ok(None);
        };
        let mut joins = crate::mem::arena::ArenaList::new(self.arena);
        for join in inputs.joins {
            joins
                .push(Join {
                    on: self.optional(join.on)?,
                    ..*join
                })
                .map_err(|_| arena_full())?;
        }
        let Some(base) = self.source(&inputs.base)? else {
            return Ok(None);
        };
        Ok(Some(
            self.arena
                .alloc(Select {
                    items: items.as_slice(),
                    from: Some(FromClause {
                        base,
                        joins: joins.as_slice(),
                    }),
                    where_clause: self.optional(select.where_clause)?,
                    group_by,
                    distinct_on,
                    having: self.optional(select.having)?,
                    order_by: order.as_slice(),
                    limit: self.optional(select.limit)?,
                    offset: self.optional(select.offset)?,
                    ..*select
                })
                .map_err(|_| arena_full())?,
        ))
    }

    fn optional(&self, expression: Option<&'a Expr<'a>>) -> Result<Option<&'a Expr<'a>>, SqlError> {
        expression
            .map(|expression| self.expression(expression, self.scope))
            .transpose()
    }

    fn expression(
        &self,
        expression: &'a Expr<'a>,
        scope: &QueryScope<'_>,
    ) -> Result<&'a Expr<'a>, SqlError> {
        crate::sql::ast::rewrite_expression(expression, self.arena, &mut |node| {
            let Expr::Column { qualifier, name } = node else {
                return Ok(None);
            };
            if scope.probe_column(*qualifier, name).is_some() {
                return Ok(None);
            }
            let value = if self.describe {
                Datum::Null
            } else {
                self.outer.lookup(*qualifier, name).map_err(BindingError)?
            };
            self.literal(node, value).map(Some).map_err(BindingError)
        })
        .map_err(|error: BindingError| error.0)
    }

    fn source(&self, input: &TableRef<'a>) -> Result<Option<TableRef<'a>>, SqlError> {
        let Some(arguments) = input.func_args else {
            return Ok(Some(*input));
        };
        let empty = QueryScope::singleton(self.storage, self.txid, self.arena)?;
        let columns = CatalogScopeCols {
            scope: &empty,
            outer: Some(self.outer),
            storage: self.storage,
            txid: self.txid,
            arena: self.arena,
        };
        let catalog = storage_catalog(self.storage, self.arena, self.txid);
        let mut bound = crate::mem::arena::ArenaList::new(self.arena);
        for argument in arguments {
            if !safe(argument, &columns, &catalog)?
                || !grouping::before_input_end(argument, &columns, &catalog)?
            {
                return Ok(None);
            }
            bound
                .push(self.expression(argument, &empty)?)
                .map_err(|_| arena_full())?;
        }
        Ok(Some(TableRef {
            func_args: Some(bound.as_slice()),
            ..*input
        }))
    }

    fn literal(
        &self,
        expression: &'a Expr<'a>,
        value: Datum<'_>,
    ) -> Result<&'a Expr<'a>, SqlError> {
        let catalog = storage_catalog(self.storage, self.arena, self.txid);
        let columns = crate::sql::eval::RuntimeColumnTypes {
            row: self.outer,
            catalog: Some(&catalog),
        };
        let (type_oid, type_mod) = crate::sql::exec::infer_type_res(expression, &columns)?;
        let (collation, _) = crate::sql::eval::described_expression_collation(
            expression,
            self.outer,
            Some(&catalog),
        )?;
        let value = crate::sql::exec::encode_projected_pub(&[value], self.arena)?;
        Ok(self
            .arena
            .alloc(Expr::BoundLiteral {
                value: BoundLiteralValue::Folded(value),
                type_oid,
                type_mod: i32::from(type_mod),
                collation: Some(collation),
                source: expression,
            })
            .map_err(|_| arena_full())?)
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
        && !expression.contains_subquery()
        && !crate::sql::query::expr_has_window(expression)
        && !crate::sql::eval::routine_input_handoff(expression, Some(catalog))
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
