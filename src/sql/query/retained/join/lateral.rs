//! A LATERAL scan of a shared WITH query. Each outer tuple starts a new
//! reader position, while the producer and its saved rows remain shared.

use super::*;

pub(in super::super) struct LateralPlan<'a> {
    select: &'a Select<'a>,
    scope: OwnedArenaSlice<'a, QueryScope<'a>>,
    pub(super) input: SharedInput<'a>,
}

impl<'a> LateralPlan<'a> {
    pub(super) fn admit(
        tref: &'a TableRef<'a>,
        scope: &QueryScope<'a>,
        table: usize,
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
    ) -> Result<Option<Self>, SqlError> {
        let Some(select) = tref
            .subquery
            .filter(|_| tref.lateral && tref.sample.is_none())
        else {
            return Ok(None);
        };
        let Some(from) = select.from.as_ref() else {
            return Ok(None);
        };
        let Some(input) = shared_shape(&from.base) else {
            return Ok(None);
        };
        if !from.joins.is_empty()
            || from.base.sample.is_some()
            || !join_clauses_retained(select, false, false)
            || !select.distinct_on.is_empty()
            || !select.windows.is_empty()
            || select
                .items
                .iter()
                .any(|item| matches!(item, SelectItem::RecordStar(_)))
        {
            return Ok(None);
        }

        let outer = scan::JoinRow {
            scope,
            values: scan::JoinRowValues::Flat {
                values: &[],
                offsets: &[],
            },
            rowids: &[],
            visible: table,
            arena,
        };
        let inner = QueryScope::resolve_schema(storage, from, txid, arena, Some(&outer))?;
        let catalog = storage_catalog(storage, arena, txid);
        let columns = CatalogScopeCols {
            scope: &inner,
            outer: Some(&outer),
            storage,
            txid,
            arena,
        };
        let expressions = select.items.iter().filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        });
        for expression in expressions
            .chain(select.where_clause)
            .chain(select.limit)
            .chain(select.offset)
        {
            if expression.contains_subquery()
                || !grouping::before_input_end(expression, &columns, &catalog)?
            {
                return Ok(None);
            }
        }
        check_select_types(select, &inner, storage, txid, arena, Some(&outer))?;
        let select = super::super::super::fold_select_constants_nested(
            select, arena, storage, txid, &outer,
        )?;
        let mut inner = Some(inner);
        let scope = arena
            .alloc_owned_slice_with(1, |_| inner.take().expect("one LATERAL scope"))
            .map_err(|_| arena_full())?;
        Ok(Some(Self {
            select,
            scope,
            input,
        }))
    }
}

pub(super) struct LateralScan<'a> {
    plan: LateralPlan<'a>,
    bounds: Option<(u64, u64)>,
}

impl<'a> LateralScan<'a> {
    pub(super) fn new(plan: LateralPlan<'a>) -> Self {
        Self { plan, bounds: None }
    }

    pub(super) fn rescan(&mut self) {
        self.bounds = None;
    }

    pub(super) fn next(
        &mut self,
        source: &mut RetainedSource<'a>,
        pull: &mut Pull<'_, 'a>,
        outer: &scan::JoinRow<'_, '_, '_>,
    ) -> Result<Option<RetainedRow<'a>>, SqlError> {
        let work = pull.work;
        let select = self.plan.select;
        let (mut skip, mut remaining) = match self.bounds {
            Some(bounds) => bounds,
            None => {
                let mark = work.mark();
                let bounds = setops::set_query_bounds(
                    pull.storage,
                    pull.txid,
                    (select.limit, select.offset),
                    work,
                    pull.params,
                    pull.sequences,
                    Some(outer),
                );
                // SAFETY: only the two counts escape the bounds evaluation.
                unsafe { work.rewind_to(mark) };
                let bounds = bounds?;
                self.bounds = Some(bounds);
                bounds
            }
        };
        while remaining != 0 {
            check_timeout()?;
            let Some(RetainedRow::Literal(bytes)) = next_source_row(
                source,
                pull.storage,
                pull.sequences,
                pull.state_arena,
                pull.scratch.reborrow(),
                None,
            )?
            else {
                return Ok(None);
            };
            let mark = work.mark();
            let output = self.project(bytes, pull, outer, skip == 0);
            // SAFETY: output bytes are in the retained row's arena.
            unsafe { work.rewind_to(mark) };
            let output = match output {
                Ok(output) => output,
                Err(error) => {
                    // Retry the same saved row if evaluation paused.
                    match source {
                        RetainedSource::Deferred { next, .. }
                        | RetainedSource::Produced { next, .. } => *next -= 1,
                        _ => unreachable!("a lateral WITH reader"),
                    }
                    return Err(error);
                }
            };
            match output {
                LateralOutput::Filtered => {}
                LateralOutput::Skipped => skip -= 1,
                LateralOutput::Row(bytes) => {
                    remaining -= 1;
                    self.bounds = Some((skip, remaining));
                    return Ok(Some(RetainedRow::Literal(bytes)));
                }
            }
            self.bounds = Some((skip, remaining));
        }
        Ok(None)
    }

    fn project(
        &self,
        bytes: &[u8],
        pull: &Pull<'_, 'a>,
        outer: &scan::JoinRow<'_, '_, '_>,
        emit: bool,
    ) -> Result<LateralOutput<'a>, SqlError> {
        let scope = &self.plan.scope[0];
        let work = pull.work;
        let mut values = [Datum::Null; MAX_COLUMNS];
        crate::sql::exec::decode_projected_row_into(bytes, work, &mut values)?;
        let row = scan::JoinRow {
            scope,
            values: scan::JoinRowValues::Flat {
                values: &values[..scope.row_width(0)],
                offsets: &[0],
            },
            rowids: &[],
            visible: 1,
            arena: work,
        };
        let catalog = storage_catalog(pull.storage, work, pull.txid);
        let hooks = EvalHooks {
            catalog: Some(&catalog),
            ..crate::sql::eval::NO_HOOKS
        };
        let select = self.plan.select;
        if let Some(predicate) = select.where_clause {
            let columns = scan::Chained {
                inner: &row,
                outer: Some(outer),
            };
            if !plan::conjunct_passes(predicate, work, pull.params, &columns, &hooks)? {
                return Ok(LateralOutput::Filtered);
            }
        }
        let mut output = [Datum::Null; MAX_PROJ];
        let width = project_row(
            select.items,
            scope,
            &row,
            work,
            pull.params,
            &hooks,
            &mut output,
            Some(outer),
        )?;
        if emit {
            crate::sql::exec::encode_projected_pub(&output[..width], pull.state_arena)
                .map(LateralOutput::Row)
        } else {
            Ok(LateralOutput::Skipped)
        }
    }
}

enum LateralOutput<'a> {
    Filtered,
    Skipped,
    Row(&'a [u8]),
}
