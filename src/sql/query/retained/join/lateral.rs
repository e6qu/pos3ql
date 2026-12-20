//! Each outer tuple starts a LATERAL reader with its own inputs and bounds.

use super::*;

mod child;

pub(in super::super) struct LateralPlan<'a> {
    select: &'a Select<'a>,
    scope: OwnedArenaSlice<'a, QueryScope<'a>>,
    pub(super) input: Input<'a>,
}

pub(super) enum Input<'a> {
    Singleton,
    Literals(&'a [&'a [u8]]),
    Shared(SharedInput<'a>),
    Child(child::Child<'a>),
}

impl<'a> LateralPlan<'a> {
    pub(super) fn tables(&self) -> impl Iterator<Item = usize> + '_ {
        let scope = &self.scope[0];
        let tables = match &self.input {
            Input::Child(child) => child.tables(),
            _ => &scope.slots[..scope.n],
        };
        tables.iter().copied().filter(|&slot| slot != usize::MAX)
    }

    pub(super) fn admit(
        tref: &'a TableRef<'a>,
        scope: &QueryScope<'a>,
        table: usize,
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
    ) -> Result<Option<Self>, SqlError> {
        let scalar = retained_lateral_select(tref);
        let select = match (tref.subquery, tref.is_function_source()) {
            (Some(select), _) if tref.lateral => select,
            (None, true) => child::function(tref, arena)?,
            _ => return Ok(None),
        };
        if select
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
                present: &[],
            },
            rowids: &[],
            visible: table,
            arena,
        };
        let (inner, mut input) = match (scalar, &select.from) {
            (Some(_), None) => (
                QueryScope::singleton(storage, txid, arena)?,
                Some(Input::Singleton),
            ),
            (Some(_), Some(from)) => {
                let input = if let Some(shared) = shared_shape(&from.base) {
                    Some(Input::Shared(shared))
                } else if let Some(query) = from.base.subquery
                    && let Some(count) = literal_source(query)
                {
                    Some(Input::Literals(literal_rows(
                        storage,
                        txid,
                        query,
                        count,
                        arena,
                        &[],
                    )?))
                } else {
                    None
                };
                (
                    QueryScope::resolve_schema(storage, from, txid, arena, Some(&outer))?,
                    input,
                )
            }
            (None, Some(from)) if child::supported(select, storage, txid) => (
                QueryScope::resolve_schema_with_join_conditions(
                    storage,
                    from,
                    txid,
                    arena,
                    Some(&outer),
                )?,
                None,
            ),
            (None, None) if child::supported(select, storage, txid) => {
                (QueryScope::singleton(storage, txid, arena)?, None)
            }
            _ => return Ok(None),
        };
        let columns = CatalogScopeCols {
            scope: &inner,
            outer: Some(&outer),
            storage,
            txid,
            arena,
        };
        if input.is_some() && !lateral_expressions_retained(select, &columns)? {
            input = None;
        }
        let (select, input) = if let Some(input) = input {
            check_select_types(select, &inner, storage, txid, arena, Some(&outer))?;
            let select = super::super::super::fold_select_constants_nested(
                select, arena, storage, txid, &outer,
            )?;
            (select, input)
        } else {
            if !child::supported(select, storage, txid) {
                return Ok(None);
            }
            let Some(reader) = child::Child::admit(select, &inner, &outer, storage, txid, arena)?
            else {
                return Ok(None);
            };
            (select, Input::Child(reader))
        };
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
    pub(super) bounds: Option<(u64, u64)>,
}

impl<'a> LateralScan<'a> {
    pub(super) fn new(plan: LateralPlan<'a>) -> Self {
        Self { plan, bounds: None }
    }

    pub(super) fn rescan(&mut self) {
        if let Input::Child(child) = &mut self.plan.input {
            child.rescan(0);
        }
        self.bounds = None;
    }

    pub(super) fn tables(&self) -> impl Iterator<Item = usize> + '_ {
        self.plan.tables()
    }

    pub(super) fn child_position(&self) -> usize {
        match &self.plan.input {
            Input::Child(child) => child.position(),
            _ => 0,
        }
    }

    pub(super) fn restore_child(&mut self, position: usize) {
        if let Input::Child(child) = &mut self.plan.input {
            child.rescan(position);
        }
    }

    pub(super) fn next(
        &mut self,
        source: &mut RetainedSource<'a>,
        pull: &mut Pull<'_, 'a>,
        outer: &scan::JoinRow<'_, '_, '_>,
    ) -> Result<Option<RetainedRow<'a>>, SqlError> {
        if let Input::Child(child) = &mut self.plan.input {
            return child.next(self.plan.select, &self.plan.scope[0], outer, pull);
        }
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
            let Some(row) = next_source_row(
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
            let bytes = match row {
                RetainedRow::Singleton => None,
                RetainedRow::Literal(bytes) => Some(bytes),
                _ => unreachable!("admitted LATERAL input"),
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
                        RetainedSource::Singleton { available } => *available = true,
                        RetainedSource::Literals { next, .. }
                        | RetainedSource::Deferred { next, .. }
                        | RetainedSource::Produced { next, .. } => *next -= 1,
                        _ => unreachable!("admitted LATERAL input"),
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
        bytes: Option<&[u8]>,
        pull: &Pull<'_, 'a>,
        outer: &scan::JoinRow<'_, '_, '_>,
        emit: bool,
    ) -> Result<LateralOutput<'a>, SqlError> {
        let scope = &self.plan.scope[0];
        let work = pull.work;
        let mut values = [Datum::Null; MAX_COLUMNS];
        if let Some(bytes) = bytes {
            crate::sql::exec::decode_projected_row_into(bytes, work, &mut values)?;
        }
        let width = if scope.n == 0 { 0 } else { scope.row_width(0) };
        let row = scan::JoinRow {
            scope,
            values: scan::JoinRowValues::Flat {
                values: &values[..width],
                offsets: &[0],
                present: &[],
            },
            rowids: &[],
            visible: scope.n,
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
