//! A retained grouping: `GROUP BY`, `HAVING` and aggregates computed by the
//! reader itself in `plan_build_bytes`.
//!
//! At the first row the reader reads its whole input (one table, generator
//! calls, a literal list or a retained join) and filters it. How it keeps
//! that input is decided before any row, from the aggregates alone:
//!
//! - When every aggregate's transition state fits a saved layout, it keeps
//!   each group's key and running values in a balanced tree. Each row folds
//!   on arrival. Hash grouping also remembers group identities and the
//!   observations that determine PostgreSQL's hash memory usage.
//! - Otherwise it saves each passing row's grouping keys and the input
//!   columns its aggregates read, orders them by key (equal keys keep input
//!   order), and folds each group over its rows in input order.
//!   Hash grouping replays those transitions' allocations in arrival order.
//!
//! Either way a storage wait keeps what was saved and the input position, so
//! input is never read twice, and a group folds its rows in input order with
//! the general executor's aggregate states. Results, the order of groups
//! (keys ascending, NULLs last) and the key a group reports (its first input
//! row's, as PostgreSQL's hashed grouping keeps) match the general executor.
//! A supported hash grouping replays the hash table's output order.
//! Folding calls no routine body. `HAVING` and the output list run per group
//! as its row is returned, so a routine call there hands off on its row.

use super::*;
use crate::mem::lease_pool::{LeaseError, MutableSlice};
use crate::sql::ast::{CastBinding, Collation, GroupingSet};
use crate::sql::query::aggregate::{AggState, FixedState};
// The materialized grouping's comparator, so both paths form the same groups
// and keep the same first-row representatives.
use crate::sql::query::group::compare_group_rows;
use crate::sql::query::postgres_memory::MemoryStep;
use crate::sql::query::transition_memory::{
    ModelledState, Observed, StateMemory, TransitionLog, TransitionModel,
};

/// Aggregate calls by address in the output list, `HAVING` and `ORDER BY`.
pub(super) type AggregateNodes<'a> = &'a [(*const Expr<'a>, &'a Expr<'a>)];

#[derive(Clone, Copy)]
pub(super) struct GroupingPlan<'a> {
    pub(super) aggregates: AggregateNodes<'a>,
    pub(super) needs_hash_order: bool,
}

/// How a retained reader treats a statement's grouping.
pub(super) enum Grouping<'a> {
    /// No `GROUP BY`, `HAVING` or aggregate call.
    Plain,
    /// The reader groups and aggregates itself: the statement with its
    /// `GROUP BY` positions resolved, and its aggregate calls.
    Grouped {
        statement: &'a Select<'a>,
        plan: GroupingPlan<'a>,
    },
}

fn group_full(error: LeaseError) -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "retained grouping exceeds plan_build_bytes: {}",
        error
    )
    .plan_build_exhausted()
}

/// Whether `expression` may run while the input is read: as a sort key,
/// it is non-volatile, hands no call off to a routine and casts only
/// through builtin paths.
pub(super) fn before_input_end<'a>(
    expression: &'a Expr<'a>,
    columns: &CatalogScopeCols<'_, 'a, '_, '_>,
    catalog: &dyn crate::sql::eval::CatalogAccess,
) -> Result<bool, SqlError> {
    let storage = columns.storage;
    let mut safe_casts = true;
    validate_statement_casts(expression, columns, &mut safe_casts)?;
    if !safe_casts
        || !retained_expression(expression, catalog, Some((storage, columns.txid)))
        || !retained_scalar_calls(expression, columns)?
        || super::predicate_safety::expression_properties(
            expression,
            columns,
            storage,
            columns.txid,
            super::predicate_safety::AnalysisStage::RuntimeProjection,
            columns.arena,
        )?
        .volatile
    {
        return Ok(false);
    }
    let arena = columns.arena;
    let mark = arena.mark();
    let admitted = bound_input(expression, arena).map(|bound| {
        !crate::sql::eval::routine_input_handoff_kept_subqueries(bound, Some(catalog), &|_| false)
    });
    // SAFETY: the probe keeps only its admission answer.
    unsafe { arena.rewind_to(mark) };
    admitted
}

/// The grouping's cast check has excluded user-defined conversions.
fn bind_cast<'a>(
    node: &'a Expr<'a>,
    arena: &'a Arena,
) -> Result<Option<&'a Expr<'a>>, crate::mem::arena::ArenaFull> {
    let Expr::Cast {
        source_position,
        operand,
        type_name,
        type_mod,
        binding: CastBinding::Resolve,
        context,
    } = *node
    else {
        return Ok(None);
    };
    let operand =
        crate::sql::ast::rewrite_expression(operand, arena, &mut |node| bind_cast(node, arena))?;
    Ok(Some(arena.alloc(Expr::Cast {
        source_position,
        operand,
        type_name,
        type_mod,
        binding: CastBinding::Builtin,
        context,
    })?))
}

fn bound_input<'a>(expression: &'a Expr<'a>, arena: &'a Arena) -> Result<&'a Expr<'a>, SqlError> {
    crate::sql::ast::rewrite_expression(expression, arena, &mut |node| bind_cast(node, arena))
        .map_err(|_| arena_full())
}

/// Whether an aggregate's state folds without a stored routine body: a
/// builtin aggregate, or a custom one whose support functions are builtins.
/// Object-store mode combines partial custom states the general executor's
/// way, which only it reproduces.
fn aggregate_folds_here<'a>(
    node: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    scope: &QueryScope<'a>,
    arena: &'a Arena,
) -> bool {
    let mark = arena.mark();
    let mut state = AggState::default();
    let admitted = state
        .init(
            node,
            storage,
            txid,
            &super::CatalogScopeCols {
                scope,
                outer: None,
                storage,
                txid,
                arena,
            },
            arena,
        )
        .is_ok()
        && state
            .custom_support_oids()
            .all(|oid| storage.routine_slot_by_oid(oid, txid).is_none())
        && !(storage.spill_attached() && state.supports_partial());
    // SAFETY: the probe state and its allocations end here.
    unsafe { arena.rewind_to(mark) };
    admitted
}

/// Decides, before the statement runs, whether a retained reader computes
/// its grouping itself. `None` leaves the statement to the general executor,
/// which also reports any error in it.
pub(super) fn admit_grouping<'a>(
    statement: &'a Select<'a>,
    columns: &CatalogScopeCols<'_, 'a, '_, '_>,
    catalog: &dyn crate::sql::eval::CatalogAccess,
    join_hash_order: bool,
    arena: &'a Arena,
) -> Result<Option<Grouping<'a>>, SqlError> {
    let (scope, storage, txid) = (columns.scope, columns.storage, columns.txid);
    let mut aggregates = crate::mem::arena::ArenaList::new(arena);
    for expression in statement
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                Some(*expression)
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => None,
        })
        .chain(statement.having)
        .chain(statement.order_by.iter().map(|order| order.expression))
    {
        if super::collect_aggs(expression, &mut aggregates, storage, txid, columns).is_err() {
            return Ok(None);
        }
    }
    // A user function that could answer an aggregate's name, such as a
    // `sum(integer)` function, is resolved by the general executor.
    if aggregates
        .as_slice()
        .iter()
        .any(|&(_, aggregate)| match aggregate {
            Expr::Call { name, args, .. } => {
                storage.has_non_aggregate_routine_candidate(name, args.len(), txid)
            }
            _ => false,
        })
    {
        return Ok(None);
    }
    let plain = aggregates.is_empty() && !statement.groups_rows();
    // DISTINCT ON keeps each first row of a retained sort.
    if plain && (!statement.distinct || !statement.distinct_on.is_empty()) {
        return Ok(Some(Grouping::Plain));
    }
    // Plain DISTINCT groups by its output list, as the general executor
    // deduplicates the output sorted by it.
    if !statement.grouping_sets.is_empty()
        || statement.distinct && !plain
        || !statement.distinct_on.is_empty()
        || statement.with_ties
        || !statement.locking.is_empty()
        || statement.group_by.len() > crate::sql::parser::MAX_GROUP_TERMS
        || statement
            .items
            .iter()
            .any(|item| !matches!(item, SelectItem::Expr { .. }))
    {
        return Ok(None);
    }
    let Ok(statement) =
        super::resolve_group_ordinals(statement, Some(scope), arena, storage, txid, None)
    else {
        return Ok(None);
    };
    let source = (statement, statement.distinct);
    let statement = if statement.distinct {
        let keys = arena
            .alloc_slice_with(statement.items.len(), |index| {
                match statement.items[index] {
                    SelectItem::Expr { expression, .. } => expression,
                    _ => unreachable!("only expression items are admitted"),
                }
            })
            .map_err(|_| arena_full())?;
        &*arena
            .alloc(Select {
                group_by: keys,
                distinct: false,
                ..*statement
            })
            .map_err(|_| arena_full())?
    } else {
        statement
    };
    if super::check_key_types(statement, scope, arena, storage, txid).is_err() {
        return Ok(None);
    }
    let needs_hash_order = !crate::sql::query::group::groups_in_key_order(
        storage, scope, txid, statement, source, arena,
    )?;
    if needs_hash_order && (!join_hash_order || source.1 || !statement.order_by.is_empty()) {
        return Ok(None);
    }
    let aggregates = aggregates.as_slice();
    let mut pointers = [core::ptr::null::<Expr<'a>>(); MAX_PROJ];
    if aggregates.len() > pointers.len() {
        return Ok(None);
    }
    for (pointer, (node, _)) in pointers.iter_mut().zip(aggregates) {
        *pointer = *node;
    }
    let pointers = &pointers[..aggregates.len()];
    // The grouped output: every column reference grouped, and only
    // expressions the reader evaluates per group.
    for expression in statement
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        })
        .chain(statement.having)
    {
        let mut safe_casts = true;
        validate_statement_casts(expression, columns, &mut safe_casts)?;
        if !safe_casts
            || crate::sql::query::group::ungrouped_column(
                expression,
                statement.group_by,
                scope,
                aggregates,
            )
            .is_some()
            || !retained_expression_with(
                expression,
                catalog,
                Some((storage, txid)),
                Leaves::Aggregates(pointers),
            )
            || !retained_scalar_calls_except(expression, columns, pointers)?
        {
            return Ok(None);
        }
    }
    // WHERE is checked conjunct by conjunct, as the general executor
    // flattens it.
    let mut conjuncts = [&Expr::Null; crate::sql::query::plan::MAX_CONJUNCTS];
    let mut count = 0;
    if let Some(predicate) = statement.where_clause
        && !crate::sql::query::plan::flatten_and(predicate, &mut conjuncts, &mut count)
    {
        return Ok(None);
    }
    for expression in statement
        .group_by
        .iter()
        .copied()
        .chain(conjuncts[..count].iter().copied())
    {
        if !before_input_end(expression, columns, catalog)? {
            return Ok(None);
        }
    }
    for (_, node) in aggregates {
        let Expr::Call {
            args,
            order_by,
            filter,
            over: None,
            ..
        } = node
        else {
            return Ok(None);
        };
        for expression in args
            .iter()
            .copied()
            .chain(order_by.iter().map(|order| order.expression))
            .chain(*filter)
        {
            if !before_input_end(expression, columns, catalog)? {
                return Ok(None);
            }
        }
        if !aggregate_folds_here(node, storage, txid, scope, arena) {
            return Ok(None);
        }
    }
    // ORDER BY over groups: only a prefix of the keys, ascending with NULLs
    // last, which is the order groups are formed in.
    for (index, order) in statement.order_by.iter().enumerate() {
        let Ok(target) = super::resolve_order_target(
            order.expression,
            statement.items,
            scope,
            arena,
            storage,
            txid,
            None,
        ) else {
            return Ok(None);
        };
        let key = statement.group_by.get(index);
        if order.descending
            || order.nulls_first
            || !key.is_some_and(|key| {
                **key == *target || crate::sql::query::group::same_scope_column(scope, key, target)
            })
        {
            return Ok(None);
        }
    }
    Ok(Some(Grouping::Grouped {
        statement,
        plan: GroupingPlan {
            aggregates,
            needs_hash_order,
        },
    }))
}

/// A retained grouping consumes joined rows in the chosen join's order,
/// which can differ from the ordering below a GroupAggregate.
pub(super) fn independent_of_input_order<'a>(
    plan: GroupingPlan<'a>,
    columns: &CatalogScopeCols<'_, 'a, '_, '_>,
    arena: &'a Arena,
) -> bool {
    let mark = arena.mark();
    let admitted = plan.aggregates.iter().all(|&(_, call)| {
        let mut state = AggState::default();
        state
            .init(call, columns.storage, columns.txid, columns, arena)
            .is_ok()
            && match state.fixed_state(call, columns) {
                Some(FixedState::Count) => true,
                Some(FixedState::Integer | FixedState::Bool) => !plan.needs_hash_order,
                _ => false,
            }
    });
    // SAFETY: no transition state or probe allocation survives the check.
    unsafe { arena.rewind_to(mark) };
    admitted
}

/// Whether the chosen join already produces groups in their output order.
pub(super) fn modeled_presorted(model: &super::index_paths::join_query::ModeledJoin<'_>) -> bool {
    let upper = model.plan.upper;
    upper.sort.is_none()
        && upper.group.is_some_and(|group| {
            !group.keys.as_slice().is_empty() && !group.hashed && group.input_sort.is_none()
        })
}

fn retains_hash_aggregates(
    plan: GroupingPlan<'_>,
    columns: &CatalogScopeCols<'_, '_, '_, '_>,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let mark = arena.mark();
    let result = plan
        .aggregates
        .iter()
        .try_fold(true, |admitted, &(_, call)| {
            let mut state = AggState::default();
            state.init(call, columns.storage, columns.txid, columns, arena)?;
            if !admitted || state.fixed_state(call, columns).is_some() {
                return Ok(admitted);
            }
            if !state.collects_hash_inputs() {
                return Ok(false);
            }
            let Some(super::AggregateRoutine::Builtin(oid)) =
                super::aggregate_routine(call, columns.storage, columns.txid, columns)?
            else {
                return Ok(false);
            };
            use crate::sql::catalog::{TransitionSpace, builtin_aggregate_cost};
            Ok(builtin_aggregate_cost(oid).is_some_and(|cost| {
                let TransitionSpace::Fixed(bytes) = cost.space else {
                    return false;
                };
                matches!(
                    StateMemory::of(cost.transition, f64::from(bytes)),
                    Some(StateMemory::StringAgg | StateMemory::ArrayAgg)
                )
            }))
        });
    // SAFETY: only the admission result survives the probe.
    unsafe { arena.rewind_to(mark) };
    result
}

pub(super) fn admits_modeled_hash(
    statement: &Select<'_>,
    plan: GroupingPlan<'_>,
    model: &super::index_paths::join_query::ModeledJoin<'_>,
    columns: &CatalogScopeCols<'_, '_, '_, '_>,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let Some(group) = model.group.filter(|group| group.hashed && !group.distinct) else {
        return Ok(false);
    };
    if !retains_hash_aggregates(plan, columns, arena)? {
        return Ok(false);
    }
    if !plan.needs_hash_order {
        return Ok(true);
    }
    if group.keys.is_empty() || group.hash_agg.is_none() {
        return Ok(false);
    }
    for &(position, _) in group.keys {
        let (oid, _) = crate::sql::exec::infer_type_res(statement.group_by[position], columns)?;
        if !ColType::from_oid(oid).is_some_and(|kind| {
            crate::sql::query::group::key_type_hash_order(kind, columns.storage, columns.txid)
                .is_ok_and(|supported| supported)
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The hash grouping order of the chosen join.
pub(super) fn modeled_hash_order<'a>(
    statement: &'a Select<'a>,
    plan: GroupingPlan<'a>,
    model: &super::index_paths::join_query::ModeledJoin<'a>,
    columns: &CatalogScopeCols<'_, 'a, '_, '_>,
    arena: &'a Arena,
) -> Result<Option<HashOrder<'a>>, SqlError> {
    if !admits_modeled_hash(statement, plan, model, columns, arena)? {
        return Ok(None);
    }
    let group = model.group.expect("modeled hash grouping");
    hash_order(
        statement,
        plan,
        columns,
        arena,
        group.keys,
        group.hash_agg.expect("hash sizing"),
    )
}

pub(super) struct TableHashGrouping<'a> {
    pub(super) order: Option<HashOrder<'a>>,
    /// The chosen index, index-only or bitmap input. A sequential input
    /// already has a retained physical scan.
    pub(super) indexed_input: Option<super::index_paths::ScanPath<'a>>,
}

/// Keep the same input path when the grouping folds arrival-ordered
/// transitions. Replay the table's output order when a reader observes it.
pub(super) fn table_hash_grouping<'a>(
    statement: &'a Select<'a>,
    plan: GroupingPlan<'a>,
    columns: &CatalogScopeCols<'_, 'a, '_, '_>,
    arena: &'a Arena,
) -> Result<Option<TableHashGrouping<'a>>, SqlError> {
    let scope = columns.scope;
    let (storage, txid) = (columns.storage, columns.txid);
    let Some(from) = statement.from.as_ref() else {
        return Ok(None);
    };
    if scope.slots[0] == usize::MAX {
        return Ok(None);
    }
    let planned =
        crate::sql::query::group::planner_statement(statement, scope, storage, txid, arena)?;
    let Some(hash) = crate::sql::explain::grouping_strategy(
        storage, txid, planned, false, scope, from, columns, arena,
    )?
    else {
        return Ok(None);
    };
    let indexed_input = if hash.scan.kind == super::index_paths::ScanKind::Seq {
        None
    } else {
        if statement.where_clause.is_some_and(Expr::contains_subquery) {
            return Ok(None);
        }
        Some(hash.scan)
    };
    let order = if plan.needs_hash_order {
        if hash.len == 0
            || !retains_hash_aggregates(plan, columns, arena)?
            || !crate::sql::query::group::hash_order_supported(&hash, storage, txid)
                .is_ok_and(|supported| supported)
        {
            return Ok(None);
        }
        let keys = arena
            .alloc_slice_with(hash.len, |index| (hash.entries[index], 0))
            .map_err(|_| arena_full())?;
        let Some(order) = hash_order(statement, plan, columns, arena, keys, hash.sizing)? else {
            return Ok(None);
        };
        Some(order)
    } else {
        None
    };
    Ok(Some(TableHashGrouping {
        order,
        indexed_input,
    }))
}

fn hash_order<'a>(
    statement: &'a Select<'a>,
    plan: GroupingPlan<'a>,
    columns: &CatalogScopeCols<'_, 'a, '_, '_>,
    arena: &'a Arena,
    keys: &'a [(usize, u8)],
    sizing: super::postgres_memory::HashAggSizing,
) -> Result<Option<HashOrder<'a>>, SqlError> {
    let mut trace = crate::mem::arena::ArenaList::new(arena);
    if sizing.input_driven {
        let Some(models) = crate::sql::query::group::modelled_transitions(
            statement,
            plan.aggregates,
            columns.storage,
            columns.txid,
            columns,
            arena,
        )?
        else {
            return Ok(None);
        };
        for &model in models {
            if model.memory.input_driven() {
                trace.push(model).map_err(|_| arena_full())?;
            }
        }
    }
    Ok(Some(HashOrder {
        keys,
        sizing,
        trace: trace.as_slice(),
    }))
}

#[derive(Clone, Copy)]
pub(super) struct HashOrder<'a> {
    keys: &'a [(usize, u8)],
    sizing: super::postgres_memory::HashAggSizing,
    trace: &'a [ModelledState],
}

struct HashInput<'a> {
    order: HashOrder<'a>,
    /// One entry per input row, in arrival order. Fixed states save the
    /// group identity. Collecting states save the input record's byte offset.
    arrival: MutableSlice<u32>,
    trace: Option<TransitionTrace<'a>>,
}

#[derive(Clone, Copy)]
enum TransitionEntry {
    Skipped,
    Called,
    Copied {
        stored: u32,
        detoasted: u32,
        ordering: Option<core::cmp::Ordering>,
    },
    Numeric(u32, u32),
}

/// Observations are appended in executor order and replayed in planner
/// order, which can differ when a call occurs in HAVING or ORDER BY.
struct TransitionTrace<'a> {
    models: &'a [ModelledState],
    slots: &'a [Option<(usize, ModelledState)>],
    entries: MutableSlice<TransitionEntry>,
    numeric: MutableSlice<u8>,
}

impl<'a> TransitionTrace<'a> {
    fn new(
        storage: &Storage,
        arena: &'a Arena,
        models: &'a [ModelledState],
        aggregates: usize,
    ) -> Result<Self, SqlError> {
        let slots = arena
            .alloc_slice_with(aggregates, |_| None)
            .map_err(|_| arena_full())?;
        let mut next = 0;
        for (aggregate, slot) in slots.iter_mut().enumerate() {
            if let Some(&model) = models.iter().find(|model| model.aggregate == aggregate) {
                *slot = Some((next, model));
                next += 1;
            }
        }
        debug_assert_eq!(next, models.len());
        Ok(Self {
            models,
            slots,
            entries: storage.plan_build().lease(0).map_err(group_full)?,
            numeric: storage.plan_build().lease(0).map_err(group_full)?,
        })
    }

    fn observe(
        &mut self,
        aggregate: usize,
        observed: Observed<'_>,
        work: &Arena,
    ) -> Result<(), SqlError> {
        let Some((_, model)) = self.slots[aggregate] else {
            return Ok(());
        };
        let entry = if let Observed::Called {
            value, ordering, ..
        } = observed
        {
            match model.memory {
                StateMemory::FirstCall(_) => TransitionEntry::Called,
                StateMemory::Copied { .. } => match model.copied_input(value, ordering)? {
                    Observed::Copied {
                        stored,
                        detoasted,
                        ordering,
                    } => TransitionEntry::Copied {
                        stored,
                        detoasted,
                        ordering,
                    },
                    _ => TransitionEntry::Skipped,
                },
                StateMemory::Numeric { .. } if value.is_null() => TransitionEntry::Called,
                StateMemory::Numeric { .. } => {
                    let encoded = encode_values(&[value], work)?;
                    let (at, len) = append_record(&mut self.numeric, encoded)?;
                    TransitionEntry::Numeric(at, len)
                }
                _ => unreachable!("only input-driven saved states have observations"),
            }
        } else {
            TransitionEntry::Skipped
        };
        self.entries.push(entry).map_err(group_full)
    }

    fn replay<'w>(
        &'w self,
        work: &'w Arena,
        groups: usize,
        arrival: &[u32],
    ) -> Result<TransitionModel<'w>, SqlError> {
        let mut model = TransitionModel::new(work, self.models, groups, arrival.len())?;
        for (row, &group) in arrival.iter().enumerate() {
            let start = row * self.models.len();
            model.row(group as usize, |aggregate| {
                let (slot, _) = self.slots[aggregate].expect("transition has an observation");
                Ok(match self.entries.as_slice()[start + slot] {
                    TransitionEntry::Skipped => Observed::NotCalled,
                    TransitionEntry::Called => Observed::Called {
                        value: Datum::Null,
                        extra: Datum::Null,
                        ordering: None,
                    },
                    TransitionEntry::Copied {
                        stored,
                        detoasted,
                        ordering,
                    } => Observed::Copied {
                        stored,
                        detoasted,
                        ordering,
                    },
                    TransitionEntry::Numeric(at, len) => {
                        let record = &self.numeric.as_slice()[at as usize..(at + len) as usize];
                        Observed::Called {
                            value: crate::sql::exec::decode_projected_pub(record, 0),
                            extra: Datum::Null,
                            ordering: None,
                        }
                    }
                })
            })?;
        }
        Ok(model)
    }
}

/// The source columns a grouped reader reads: its output list, filter,
/// `HAVING`, keys and `ORDER BY`.
pub(super) fn input_demand<'a>(
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    statement: &'a Select<'a>,
    arena: &'a Arena,
) -> Result<PaxReadDemand, SqlError> {
    let mut expressions = crate::mem::arena::ArenaList::new(arena);
    for expression in statement
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        })
        .chain(statement.where_clause)
        .chain(statement.having)
        .chain(statement.group_by.iter().copied())
        .chain(statement.order_by.iter().map(|order| order.expression))
    {
        expressions.push(expression).map_err(|_| arena_full())?;
    }
    Ok(pax_column_demand(scope, from, expressions.as_slice()))
}

#[derive(Clone, Copy)]
enum Phase {
    /// Reading input: saved rows grow.
    Filling,
    /// Input is ordered; groups before entry `next` are folded.
    Folding { next: usize },
    /// Groups are folded; group `next` is returned next.
    Output { next: usize },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PresortedInput {
    Reading,
    End,
}

/// How a grouping keeps its input, chosen before any row is read.
#[derive(Clone, Copy)]
enum Method<'a> {
    /// Per group, a key in `inputs`, a tree node, and `stride` bytes of
    /// transitions with slots for the values they hold.
    States {
        layouts: &'a [FixedState],
        stride: usize,
    },
    /// Some state grows: every input row's keys and aggregated columns.
    Inputs,
}

/// A node of the groups' AVL tree; its index is its group's.
#[derive(Clone, Copy)]
struct TreeNode {
    left: u32,
    right: u32,
    height: u32,
}

#[derive(Clone, Copy)]
struct PendingTransitions {
    group: u32,
    next: usize,
    offset: usize,
}

const NO_NODE: u32 = u32::MAX;

/// A held value's slot: offset, length (`u32::MAX` for none) and capacity.
const SLOT_BYTES: usize = 12;
const NO_VALUE: u32 = u32::MAX;

/// Bytes one aggregate's state takes in a group's states.
fn state_bytes(layout: FixedState) -> usize {
    layout.bytes() + layout.value_slots() * SLOT_BYTES
}

fn slot_field(slot: &[u8; SLOT_BYTES], index: usize) -> u32 {
    u32::from_le_bytes(
        slot[index * 4..index * 4 + 4]
            .try_into()
            .expect("slot field"),
    )
}

/// The value a slot holds, copied into `work`.
fn load_value<'w>(
    values: &[u8],
    slot: &[u8; SLOT_BYTES],
    work: &'w Arena,
) -> Result<Option<Datum<'w>>, SqlError> {
    let (offset, length) = (slot_field(slot, 0) as usize, slot_field(slot, 1));
    if length == NO_VALUE {
        return Ok(None);
    }
    let bytes = work
        .alloc_slice_copy(&values[offset..offset + length as usize])
        .map_err(|_| arena_full())?;
    crate::sql::exec::decode_projected_col_record(bytes, 0, work).map(Some)
}

fn load_values<'w>(
    values: &[u8],
    slots: &[u8],
    work: &'w Arena,
) -> Result<[Option<Datum<'w>>; 2], SqlError> {
    let mut held = [None; 2];
    for (value, slot) in held.iter_mut().zip(slots.as_chunks::<SLOT_BYTES>().0) {
        *value = load_value(values, slot, work)?;
    }
    Ok(held)
}

/// Saves `value` in its slot: in place when it fits, else appended.
fn store_value(
    values: &mut MutableSlice<u8>,
    slot: &mut [u8; SLOT_BYTES],
    value: Option<Datum<'_>>,
    work: &Arena,
) -> Result<(), SqlError> {
    let Some(value) = value else {
        slot[4..8].copy_from_slice(&NO_VALUE.to_le_bytes());
        return Ok(());
    };
    let encoded = encode_values(&[value], work)?;
    let too_large = || {
        sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "retained grouping exceeds 4 GiB of values"
        )
        .plan_build_exhausted()
    };
    let length = u32::try_from(encoded.len())
        .ok()
        .filter(|&length| length != NO_VALUE)
        .ok_or_else(too_large)?;
    let (mut offset, capacity) = (slot_field(slot, 0), slot_field(slot, 2));
    if length > capacity {
        let start = values.len();
        offset = u32::try_from(start).map_err(|_| too_large())?;
        let maximum = values.max_entries().min(NO_VALUE as usize);
        let size = encoded.len();
        let grown = (capacity as usize)
            .saturating_mul(2)
            .min(maximum.saturating_sub(start))
            .max(size);
        if start
            .checked_add(grown)
            .is_none_or(|end| end > NO_VALUE as usize)
        {
            return Err(too_large());
        }
        reserve(values, start + grown)?;
        values.extend_from_slice(encoded).map_err(group_full)?;
        for _ in size..grown {
            values.push_reserved(0).map_err(group_full)?;
        }
        slot[8..12].copy_from_slice(&(grown as u32).to_le_bytes());
    } else {
        values.as_mut_slice()[offset as usize..offset as usize + encoded.len()]
            .copy_from_slice(encoded);
    }
    slot[..4].copy_from_slice(&offset.to_le_bytes());
    slot[4..8].copy_from_slice(&length.to_le_bytes());
    Ok(())
}

/// An AVL tree of `u32::MAX` nodes is at most 46 levels deep.
const MAX_TREE_DEPTH: usize = 64;

pub(super) struct GroupState<'a> {
    method: Method<'a>,
    /// Each aggregate's state as initialized before any row.
    templates: &'a [AggState<'a>],
    keys: &'a [&'a Expr<'a>],
    input_keys: &'a [&'a Expr<'a>],
    collations: &'a [Collation],
    set: GroupingSet<'a>,
    aggregates: &'a [&'a Expr<'a>],
    pointers: &'a [*const Expr<'a>],
    having: Option<&'a Expr<'a>>,
    /// The input columns the aggregates read; other columns save as NULL.
    demand: &'a PaxReadDemand,
    /// Saved input: with fixed states, one key record per group; otherwise
    /// one record per input row: its keys, then per source a presence flag
    /// and its row's columns.
    inputs: MutableSlice<(u32, u32)>,
    input_bytes: MutableSlice<u8>,
    folded_bytes: usize,
    /// With fixed states: the groups' tree, its root and their states.
    tree: MutableSlice<TreeNode>,
    root: u32,
    states: MutableSlice<u8>,
    /// Arena-backed values held by transitions.
    values: MutableSlice<u8>,
    /// The output order of fixed-state groups or saved hash groups.
    order: MutableSlice<u32>,
    /// Without fixed states: one record per group, its keys, then its
    /// aggregate results.
    groups: MutableSlice<(u32, u32)>,
    group_bytes: MutableSlice<u8>,
    /// A CTE using sorted grouping only folds the group its reader needs.
    pull_groups: bool,
    presorted: Option<PresortedInput>,
    phase: Phase,
    current: Option<usize>,
    pending: Option<PendingTransitions>,
    hash_input: Option<HashInput<'a>>,
}

fn push_record(
    entries: &mut MutableSlice<(u32, u32)>,
    bytes: &mut MutableSlice<u8>,
    record: &[u8],
) -> Result<(), SqlError> {
    let (start, length) = append_record(bytes, record)?;
    if let Err(error) = entries.push((start, length)) {
        bytes.truncate(start as usize);
        return Err(group_full(error));
    }
    Ok(())
}

fn append_record(bytes: &mut MutableSlice<u8>, record: &[u8]) -> Result<(u32, u32), SqlError> {
    let start = bytes.len();
    let end = start + record.len();
    let (Ok(start32), Ok(length32), Ok(_)) = (
        u32::try_from(start),
        u32::try_from(record.len()),
        u32::try_from(end),
    ) else {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "retained grouping exceeds 4 GiB of rows"
        )
        .plan_build_exhausted());
    };
    reserve(bytes, end)?;
    bytes.extend_from_slice(record).map_err(group_full)?;
    Ok((start32, length32))
}

/// Reserves room for `required` entries, growing geometrically: each move
/// copies the entries saved so far.
fn reserve<T>(slice: &mut MutableSlice<T>, required: usize) -> Result<(), SqlError> {
    if required > slice.capacity_entries() {
        let grown = slice
            .capacity_entries()
            .saturating_mul(2)
            .min(slice.max_entries())
            .max(required);
        slice.reserve_exact(grown).map_err(group_full)?;
    }
    Ok(())
}

fn height(tree: &[TreeNode], node: u32) -> u32 {
    if node == NO_NODE {
        0
    } else {
        tree[node as usize].height
    }
}

fn update_height(tree: &mut [TreeNode], node: u32) {
    let (left, right) = (tree[node as usize].left, tree[node as usize].right);
    tree[node as usize].height = 1 + height(tree, left).max(height(tree, right));
}

fn rotate_right(tree: &mut [TreeNode], node: u32) -> u32 {
    let left = tree[node as usize].left;
    tree[node as usize].left = tree[left as usize].right;
    tree[left as usize].right = node;
    update_height(tree, node);
    update_height(tree, left);
    left
}

fn rotate_left(tree: &mut [TreeNode], node: u32) -> u32 {
    let right = tree[node as usize].right;
    tree[node as usize].right = tree[right as usize].left;
    tree[right as usize].left = node;
    update_height(tree, node);
    update_height(tree, right);
    right
}

/// Restores the AVL balance at `node`; returns the subtree's new root.
fn rebalance(tree: &mut [TreeNode], node: u32) -> u32 {
    update_height(tree, node);
    let (left, right) = (tree[node as usize].left, tree[node as usize].right);
    let (left_height, right_height) = (height(tree, left), height(tree, right));
    if left_height > right_height + 1 {
        let inner = tree[left as usize];
        if height(tree, inner.left) < height(tree, inner.right) {
            tree[node as usize].left = rotate_left(tree, left);
        }
        return rotate_right(tree, node);
    }
    if right_height > left_height + 1 {
        let inner = tree[right as usize];
        if height(tree, inner.right) < height(tree, inner.left) {
            tree[node as usize].right = rotate_right(tree, right);
        }
        return rotate_left(tree, node);
    }
    node
}

fn record<'b>(entries: &MutableSlice<(u32, u32)>, bytes: &'b [u8], index: usize) -> &'b [u8] {
    let (start, length) = entries.as_slice()[index];
    &bytes[start as usize..(start + length) as usize]
}

impl<'a> GroupState<'a> {
    pub(super) fn new(
        storage: &Storage,
        txid: u32,
        statement: &'a Select<'a>,
        from: &'a FromClause<'a>,
        aggregates: AggregateNodes<'a>,
        scope: &QueryScope<'a>,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let keys = statement.group_by;
        let input_keys = crate::sql::ast::rewrite_expressions(
            keys,
            arena,
            &mut |node| bind_cast(node, arena),
            &mut false,
        )
        .map_err(|_| arena_full())?;
        let collations = arena
            .alloc_slice_with(keys.len(), |_| Collation::None)
            .map_err(|_| arena_full())?;
        for (collation, key) in collations.iter_mut().zip(keys) {
            *collation = scope.expression_collation(storage, arena, key)?;
        }
        let words = keys.len().div_ceil(u64::BITS as usize);
        let set = GroupingSet {
            words: arena
                .alloc_slice_with(words, |index| {
                    let tail = keys.len() % u64::BITS as usize;
                    if index + 1 == words && tail != 0 {
                        (1u64 << tail) - 1
                    } else {
                        u64::MAX
                    }
                })
                .map_err(|_| arena_full())?,
        };
        let pointers = arena
            .alloc_slice_with(aggregates.len(), |index| aggregates[index].0)
            .map_err(|_| arena_full())?;
        let expressions = arena
            .alloc_slice_with(aggregates.len(), |index| aggregates[index].1)
            .map_err(|_| arena_full())?;
        for expression in expressions.iter_mut() {
            *expression = bound_input(expression, arena)?;
        }
        let demand = &*arena
            .alloc(pax_column_demand(scope, from, expressions))
            .map_err(|_| arena_full())?;
        let templates = arena
            .alloc_slice_with(aggregates.len(), |_| AggState::default())
            .map_err(|_| arena_full())?;
        let layouts = arena
            .alloc_slice_with(aggregates.len(), |_| FixedState::Count)
            .map_err(|_| arena_full())?;
        let mut fixed = true;
        let mut stride = 0;
        for ((template, layout), &node) in templates
            .iter_mut()
            .zip(layouts.iter_mut())
            .zip(expressions.iter())
        {
            let columns = super::CatalogScopeCols {
                scope,
                outer: None,
                storage,
                txid,
                arena,
            };
            template.init(node, storage, txid, &columns, arena)?;
            match template.fixed_state(node, &columns) {
                Some(state) => {
                    *layout = state;
                    stride += state_bytes(state);
                }
                None => fixed = false,
            }
        }
        let method = if fixed {
            Method::States { layouts, stride }
        } else {
            Method::Inputs
        };
        let pool = storage.plan_build();
        Ok(Self {
            method,
            templates,
            keys,
            input_keys,
            collations,
            set,
            aggregates: expressions,
            pointers,
            having: statement.having,
            demand,
            inputs: pool.lease(0).map_err(group_full)?,
            input_bytes: pool.lease(0).map_err(group_full)?,
            folded_bytes: 0,
            tree: pool.lease(0).map_err(group_full)?,
            root: NO_NODE,
            states: pool.lease(0).map_err(group_full)?,
            values: pool.lease(0).map_err(group_full)?,
            order: pool.lease(0).map_err(group_full)?,
            groups: pool.lease(0).map_err(group_full)?,
            group_bytes: pool.lease(0).map_err(group_full)?,
            pull_groups: false,
            presorted: None,
            phase: Phase::Filling,
            current: None,
            pending: None,
            hash_input: None,
        })
    }

    pub(super) fn with_hash_order(
        mut self,
        storage: &Storage,
        order: Option<HashOrder<'a>>,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        if let Some(order) = order {
            self.hash_input = Some(HashInput {
                order,
                arrival: storage.plan_build().lease(0).map_err(group_full)?,
                trace: (matches!(self.method, Method::States { .. }) && !order.trace.is_empty())
                    .then(|| {
                        TransitionTrace::new(storage, arena, order.trace, self.aggregates.len())
                    })
                    .transpose()?,
            });
        }
        Ok(self)
    }

    pub(super) fn filling(&self) -> bool {
        matches!(self.phase, Phase::Filling)
    }

    pub(super) fn has_current(&self) -> bool {
        self.current.is_some()
    }

    pub(super) fn finish_row(&mut self) {
        if self.current.is_some()
            && let Some(input) = self.presorted
        {
            self.inputs.truncate(0);
            self.input_bytes.clear();
            self.tree.truncate(0);
            self.root = NO_NODE;
            self.states.truncate(0);
            self.values.clear();
            self.order.truncate(0);
            self.groups.truncate(0);
            self.group_bytes.clear();
            self.phase = match input {
                PresortedInput::Reading => Phase::Filling,
                PresortedInput::End => Phase::Output { next: 0 },
            };
        }
        self.current = None;
    }

    pub(super) fn read_presorted(&mut self) {
        debug_assert!(!self.keys.is_empty());
        debug_assert!(self.hash_input.is_none());
        self.presorted = Some(PresortedInput::Reading);
    }

    pub(super) fn reads_presorted(&self) -> bool {
        self.presorted.is_some()
    }

    pub(super) fn pull_sorted_groups(&mut self) {
        // Keep the sorted inputs and advance transitions only for the
        // current group, including transitions that may return an error.
        self.method = Method::Inputs;
        self.pull_groups = true;
    }

    pub(super) fn uses_hash_order(&self) -> bool {
        self.hash_input.is_some()
    }

    pub(super) fn requires_sorted_aggregation(&self) -> bool {
        self.aggregates.iter().any(|&aggregate| {
            matches!(aggregate, Expr::Call { distinct, order_by, .. }
                if *distinct || !order_by.is_empty())
        })
    }

    /// Takes one passing input row: folds it into its group's fixed states,
    /// or saves its keys and the columns its aggregates read. A presorted
    /// reader leaves the first row of the next group with its input node.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn accept<'work>(
        &mut self,
        scope: &QueryScope<'_>,
        storage: &Storage,
        txid: u32,
        row: &scan::JoinRow<'_, 'work, '_>,
        work: &'work Arena,
        params: &[Datum<'work>],
        hooks: &EvalHooks<'_, 'work>,
    ) -> Result<bool, SqlError>
    where
        'a: 'work,
    {
        let Method::States { layouts, stride } = self.method else {
            let record = self.encode_input(scope, storage, row, work, params, hooks)?;
            if self.ends_group(storage, txid, record)? {
                return Ok(false);
            }
            if let Some(hash) = self.hash_input.as_mut() {
                reserve(&mut hash.arrival, self.inputs.len() + 1)?;
            }
            push_record(&mut self.inputs, &mut self.input_bytes, record)?;
            if let Some(hash) = self.hash_input.as_mut() {
                let offset = self.inputs.as_slice().last().expect("saved row").0;
                hash.arrival.push_reserved(offset).map_err(group_full)?;
            }
            return Ok(true);
        };
        let mut pending = if let Some(pending) = self.pending {
            pending
        } else {
            let mut keys = crate::mem::arena::ArenaList::new(work);
            self.push_keys(&mut keys, storage, row, work, params, hooks)?;
            let key = encode_values(keys.as_slice(), work)?;
            if self.ends_group(storage, txid, key)? {
                return Ok(false);
            }
            let group = self.find_or_insert(storage, txid, key)?;
            PendingTransitions {
                group: group as u32,
                next: 0,
                offset: group * stride,
            }
        };
        self.pending = Some(pending);
        while pending.next < layouts.len() {
            let layout = layouts[pending.next];
            let template = &self.templates[pending.next];
            let node = self.aggregates[pending.next];
            let end = pending.offset + state_bytes(layout);
            let saved = &mut self.states.as_mut_slice()[pending.offset..end];
            let (state, slots) = saved.split_at_mut(layout.bytes());
            let mut values = load_values(self.values.as_slice(), slots, work)?;
            let observed = template.update_fixed(
                layout,
                state,
                &mut values,
                node,
                work,
                params,
                row,
                hooks,
            )?;
            if matches!(observed, Observed::Called { value, .. } if !value.is_null()) {
                for (slot, value) in slots.as_chunks_mut::<SLOT_BYTES>().0.iter_mut().zip(values) {
                    store_value(&mut self.values, slot, value, work)?;
                }
            }
            if let Some(trace) = self
                .hash_input
                .as_mut()
                .and_then(|hash| hash.trace.as_mut())
            {
                trace.observe(pending.next, observed, work)?;
            }
            // The reader keeps this input row when a later transition waits.
            pending = PendingTransitions {
                next: pending.next + 1,
                offset: end,
                ..pending
            };
            self.pending = Some(pending);
        }
        if let Some(hash) = self.hash_input.as_mut() {
            hash.arrival.push(pending.group).map_err(group_full)?;
        }
        self.pending = None;
        Ok(true)
    }

    fn ends_group(&self, storage: &Storage, txid: u32, key: &[u8]) -> Result<bool, SqlError> {
        if self.presorted.is_none() || self.inputs.is_empty() {
            return Ok(false);
        }
        let first = record(&self.inputs, self.input_bytes.as_slice(), 0);
        Ok(!compare_group_rows(storage, txid, self.collations, first, key)?.is_eq())
    }

    fn push_keys<'work>(
        &self,
        values: &mut crate::mem::arena::ArenaList<'work, Datum<'work>>,
        storage: &Storage,
        row: &scan::JoinRow<'_, 'work, '_>,
        work: &'work Arena,
        params: &[Datum<'work>],
        hooks: &EvalHooks<'_, 'work>,
    ) -> Result<(), SqlError>
    where
        'a: 'work,
    {
        for (key, &collation) in self.input_keys.iter().zip(self.collations) {
            let value = crate::sql::eval::group_key_view(eval_full(key, work, params, row, hooks)?);
            storage.validate_text_collation(collation, &value)?;
            values.push(value).map_err(|_| arena_full())?;
        }
        Ok(())
    }

    /// The group whose key equals `key`, created with fresh states when it
    /// is new.
    fn find_or_insert(
        &mut self,
        storage: &Storage,
        txid: u32,
        key: &[u8],
    ) -> Result<usize, SqlError> {
        let Method::States { layouts, stride } = self.method else {
            unreachable!("only fixed states keep a tree");
        };
        let mut path = [(NO_NODE, false); MAX_TREE_DEPTH];
        let mut depth = 0;
        let mut node = self.root;
        while node != NO_NODE {
            let existing = record(&self.inputs, self.input_bytes.as_slice(), node as usize);
            let left = match compare_group_rows(storage, txid, self.collations, key, existing)? {
                core::cmp::Ordering::Equal => return Ok(node as usize),
                ordering => ordering.is_lt(),
            };
            let entry = self.tree.as_slice()[node as usize];
            path[depth] = (node, left);
            depth += 1;
            node = if left { entry.left } else { entry.right };
        }
        let index = self.tree.len();
        let added = u32::try_from(index)
            .ok()
            .filter(|&index| index != NO_NODE)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "retained grouping exceeds {} groups",
                    NO_NODE
                )
                .plan_build_exhausted()
            })?;
        reserve(&mut self.states, (index + 1) * stride)?;
        reserve(&mut self.tree, index + 1)?;
        push_record(&mut self.inputs, &mut self.input_bytes, key)?;
        let start = self.states.len();
        for _ in 0..stride {
            self.states.push_reserved(0).map_err(group_full)?;
        }
        let mut offset = start;
        for (template, &layout) in self.templates.iter().zip(layouts) {
            let saved = &mut self.states.as_mut_slice()[offset..offset + state_bytes(layout)];
            let (state, slots) = saved.split_at_mut(layout.bytes());
            template.initial_fixed(layout, state)?;
            for slot in slots.as_chunks_mut::<SLOT_BYTES>().0 {
                slot[4..8].copy_from_slice(&NO_VALUE.to_le_bytes());
            }
            offset += state_bytes(layout);
        }
        self.tree
            .push_reserved(TreeNode {
                left: NO_NODE,
                right: NO_NODE,
                height: 1,
            })
            .map_err(group_full)?;
        let tree = self.tree.as_mut_slice();
        let mut child = added;
        for &(parent, left) in path[..depth].iter().rev() {
            if left {
                tree[parent as usize].left = child;
            } else {
                tree[parent as usize].right = child;
            }
            let before = tree[parent as usize].height;
            child = rebalance(tree, parent);
            if child == parent && tree[parent as usize].height == before {
                // Nothing above this subtree changed.
                return Ok(index);
            }
        }
        self.root = child;
        Ok(index)
    }

    /// Encodes one passing input row: its keys, then its sources' columns
    /// the aggregates read.
    fn encode_input<'work>(
        &self,
        scope: &QueryScope<'_>,
        storage: &Storage,
        row: &scan::JoinRow<'_, 'work, '_>,
        work: &'work Arena,
        params: &[Datum<'work>],
        hooks: &EvalHooks<'_, 'work>,
    ) -> Result<&'work [u8], SqlError>
    where
        'a: 'work,
    {
        let mut values = crate::mem::arena::ArenaList::new(work);
        self.push_keys(&mut values, storage, row, work, params, hooks)?;
        for table in 0..scope.n {
            let width = scope.row_width(table);
            let saved = row
                .table_values(table)
                .filter(|_| row.table_present(table) == Some(true));
            values
                .push(Datum::Bool(saved.is_some()))
                .map_err(|_| arena_full())?;
            let n_columns = scope.defs.get(table).expect("resolved").n_columns;
            for column in 0..width {
                let value = saved
                    .filter(|_| self.demand.references_column(table, column, n_columns))
                    .and_then(|columns| columns.get(column).copied())
                    .unwrap_or(Datum::Null);
                values.push(value).map_err(|_| arena_full())?;
            }
        }
        encode_values(values.as_slice(), work)
    }

    /// Ends the input: orders the groups by key, or the saved input rows by
    /// key with equal keys in input order.
    pub(super) fn finish_input(
        &mut self,
        storage: &Storage,
        txid: u32,
        work: &Arena,
    ) -> Result<(), SqlError> {
        if self.presorted.is_some() {
            self.presorted = Some(PresortedInput::End);
        }
        self.finish_group_input(storage, txid, work)
    }

    /// A presorted reader can close the group at a key change.
    pub(super) fn finish_group_input(
        &mut self,
        storage: &Storage,
        txid: u32,
        work: &Arena,
    ) -> Result<(), SqlError> {
        debug_assert!(self.pending.is_none(), "an input row still has transitions");
        if let Method::States { .. } = self.method {
            // A query without GROUP BY has one group, even over no rows.
            if self.keys.is_empty() && self.tree.is_empty() {
                let mark = work.mark();
                let created = encode_values(&[], work)
                    .and_then(|key| self.find_or_insert(storage, txid, key));
                // SAFETY: the key was copied into the grouping's lease.
                unsafe { work.rewind_to(mark) };
                created?;
            }
            if self.hash_input.is_some() {
                self.finish_hash_order(storage, txid, work)?;
                self.phase = Phase::Folding { next: 0 };
                return Ok(());
            }
            reserve(&mut self.order, self.tree.len())?;
            let tree = self.tree.as_slice();
            let mut stack = [NO_NODE; MAX_TREE_DEPTH];
            let mut depth = 0;
            let mut node = self.root;
            while node != NO_NODE || depth > 0 {
                while node != NO_NODE {
                    stack[depth] = node;
                    depth += 1;
                    node = tree[node as usize].left;
                }
                depth -= 1;
                let visited = stack[depth];
                self.order.push_reserved(visited).map_err(group_full)?;
                node = tree[visited as usize].right;
            }
            self.phase = Phase::Folding { next: 0 };
            return Ok(());
        }
        if self.presorted.is_some() {
            self.phase = Phase::Folding { next: 0 };
            return Ok(());
        }
        let collations = self.collations;
        let bytes = self.input_bytes.as_slice();
        crate::util::try_sort_unstable_by(self.inputs.as_mut_slice(), |left, right| {
            let left_row = &bytes[left.0 as usize..(left.0 + left.1) as usize];
            let right_row = &bytes[right.0 as usize..(right.0 + right.1) as usize];
            Ok(
                compare_group_rows(storage, txid, collations, left_row, right_row)?
                    .then(left.0.cmp(&right.0)),
            )
        })?;
        self.phase = Phase::Folding { next: 0 };
        Ok(())
    }

    /// Puts the groups in their hash table's order.
    fn finish_hash_order(
        &mut self,
        storage: &Storage,
        txid: u32,
        work: &Arena,
    ) -> Result<(), SqlError> {
        let hash = self.hash_input.as_ref().expect("hash grouping order");
        work.with_remaining_region(|region| {
            let keys = region
                .alloc_slice_with(self.tree.len(), |index| {
                    record(&self.inputs, self.input_bytes.as_slice(), index)
                })
                .map_err(|_| arena_full())?;
            let model = hash
                .trace
                .as_ref()
                .map(|trace| trace.replay(region, self.tree.len(), hash.arrival.as_slice()))
                .transpose()?;
            replay_hash_groups(
                storage,
                txid,
                region,
                hash.order,
                hash.arrival.as_slice(),
                keys,
                model.as_ref().map(TransitionModel::log),
                &mut self.order,
            )
        })
        .map_err(|_| arena_full())??;
        self.hash_input = None;
        Ok(())
    }

    fn input_group_end(
        &self,
        storage: &Storage,
        txid: u32,
        start: usize,
    ) -> Result<usize, SqlError> {
        let total = self.inputs.len();
        if self.presorted.is_some() || start == total {
            return Ok(total);
        }
        let bytes = self.input_bytes.as_slice();
        let first = record(&self.inputs, bytes, start);
        let mut end = start + 1;
        while end < total
            && compare_group_rows(
                storage,
                txid,
                self.collations,
                first,
                record(&self.inputs, bytes, end),
            )?
            .is_eq()
        {
            end += 1;
        }
        Ok(end)
    }

    /// Fold each group's saved rows once, then present the hash simulator
    /// with the transitions in scan order. All input stays available until
    /// the hash order is known, so a failed fold can release its output.
    fn fold_hash_inputs<'w>(
        &mut self,
        scope: &QueryScope<'_>,
        storage: &Storage,
        txid: u32,
        work: &'w Arena,
        params: &[Datum<'w>],
        subqueries: Option<&'w crate::sql::eval::SubqueryValues<'w, 'w>>,
    ) -> Result<(), SqlError> {
        let result = work
            .with_remaining_region(|work| {
                let hash = self.hash_input.as_ref().expect("hash grouping order");
                let total = self.inputs.len();
                let group_of = work
                    .alloc_slice_with(total, |_| 0u32)
                    .map_err(|_| arena_full())?;
                let measures_transitions = !hash.order.trace.is_empty();
                let measured_rows = if measures_transitions { total } else { 0 };
                let folded_at = work
                    .alloc_slice_with(measured_rows, |_| 0u32)
                    .map_err(|_| arena_full())?;
                let starts = work
                    .alloc_slice_with(measured_rows + 1, |_| 0u32)
                    .map_err(|_| arena_full())?;
                let mut steps = storage
                    .plan_build()
                    .lease::<MemoryStep>(0)
                    .map_err(group_full)?;
                let bytes = self.input_bytes.as_slice();
                let arrivals = hash.arrival.as_slice();
                let mut start = 0;
                while start < total {
                    check_timeout()?;
                    let group = self.groups.len();
                    let end = self.input_group_end(storage, txid, start)?;
                    for (position, &(row_offset, _)) in
                        self.inputs.as_slice()[start..end].iter().enumerate()
                    {
                        let arrival = arrivals
                            .binary_search(&row_offset)
                            .expect("saved row has an arrival position");
                        group_of[arrival] = group as u32;
                        if let Some(folded) = folded_at.get_mut(arrival) {
                            *folded = (start + position) as u32;
                        }
                    }
                    // The model's retained allocations live with this group's
                    // scratch. Only its steps and the encoded output survive.
                    work.with_remaining_region(|scratch| {
                        let mut model = measures_transitions
                            .then(|| {
                                TransitionModel::new(scratch, hash.order.trace, 1, end - start)
                            })
                            .transpose()?;
                        let row = fold_group(
                            self.keys,
                            self.set,
                            self.templates,
                            self.aggregates,
                            scope,
                            storage,
                            txid,
                            (start..end).map(|row| record(&self.inputs, bytes, row)),
                            scratch,
                            params,
                            subqueries,
                            |states| {
                                if let Some(model) = model.as_mut() {
                                    model.row(0, |index| Ok(states[index].observed()))?;
                                }
                                Ok(())
                            },
                        )?;
                        push_record(&mut self.groups, &mut self.group_bytes, row)?;
                        if let Some(model) = model.as_ref() {
                            let log = model.log();
                            for (position, row_end) in
                                starts[start + 1..=end].iter_mut().enumerate()
                            {
                                let row = log.row(position);
                                let end =
                                    steps.len().checked_add(row.len()).ok_or_else(arena_full)?;
                                *row_end = u32::try_from(end).map_err(|_| arena_full())?;
                                reserve(&mut steps, end)?;
                                steps.extend_from_slice(row).map_err(group_full)?;
                            }
                        }
                        Ok::<_, SqlError>(())
                    })
                    .map_err(|_| arena_full())??;
                    start = end;
                }
                let keys = work
                    .alloc_slice_with(self.groups.len(), |group| {
                        record(&self.groups, self.group_bytes.as_slice(), group)
                    })
                    .map_err(|_| arena_full())?;
                replay_hash_groups(
                    storage,
                    txid,
                    work,
                    hash.order,
                    group_of,
                    keys,
                    measures_transitions.then(|| {
                        TransitionLog::from_group_order(starts, steps.as_slice(), folded_at)
                    }),
                    &mut self.order,
                )
            })
            .map_err(|_| arena_full())?;
        if result.is_err() {
            self.groups.clear();
            self.group_bytes.clear();
            self.order.clear();
        }
        result?;
        self.hash_input = None;
        self.inputs.clear();
        self.input_bytes.clear();
        self.phase = Phase::Output { next: 0 };
        Ok(())
    }

    /// Folds the next requested group or fills the grouped output for an
    /// eager reader. A failure keeps the last completed group boundary.
    pub(super) fn fold<'w>(
        &mut self,
        scope: &QueryScope<'_>,
        storage: &Storage,
        txid: u32,
        work: &'w Arena,
        params: &[Datum<'w>],
        // The reader's uncorrelated subqueries, which aggregate arguments read.
        subqueries: Option<&'w crate::sql::eval::SubqueryValues<'w, 'w>>,
    ) -> Result<(), SqlError> {
        let Phase::Folding { mut next } = self.phase else {
            return Ok(());
        };
        if let Method::States { .. } = self.method {
            // Each group's results are computed as it is returned.
            self.phase = Phase::Output { next: 0 };
            return Ok(());
        }
        if self.hash_input.is_some() {
            return self.fold_hash_inputs(scope, storage, txid, work, params, subqueries);
        }
        if self.pull_groups {
            self.groups.truncate(0);
            self.group_bytes.truncate(0);
        }
        // A query without GROUP BY has one group, even over no rows.
        let global = self.keys.is_empty();
        loop {
            let total = self.inputs.len();
            if next == total && (!global || !self.groups.is_empty()) {
                break;
            }
            check_timeout()?;
            let bytes = self.input_bytes.as_slice();
            let end = self.input_group_end(storage, txid, next)?;
            let mark = work.mark();
            let folded = fold_group(
                self.keys,
                self.set,
                self.templates,
                self.aggregates,
                scope,
                storage,
                txid,
                (next..end).map(|index| record(&self.inputs, bytes, index)),
                work,
                params,
                subqueries,
                |_| Ok(()),
            )
            .and_then(|group| push_record(&mut self.groups, &mut self.group_bytes, group));
            // SAFETY: the group's record was copied into its lease.
            unsafe { work.rewind_to(mark) };
            folded?;
            if self.presorted.is_some() {
                break;
            }
            self.folded_bytes += self.inputs.as_slice()[next..end]
                .iter()
                .map(|&(_, length)| length as usize)
                .sum::<usize>();
            next = end;
            let remaining = total - next;
            if remaining == 0 {
                self.inputs.clear();
                self.input_bytes.clear();
                self.folded_bytes = 0;
                next = 0;
            } else if next >= remaining
                && self.folded_bytes >= self.input_bytes.len() - self.folded_bytes
            {
                compact_inputs(&mut self.inputs, &mut self.input_bytes, next);
                self.folded_bytes = 0;
                next = 0;
            }
            self.phase = Phase::Folding { next };
            if self.pull_groups {
                return Ok(());
            }
        }
        self.phase = Phase::Output { next: 0 };
        Ok(())
    }

    /// Makes the next group current; `false` at the end.
    pub(super) fn advance(&mut self) -> bool {
        if self.pull_groups {
            self.current = (!self.groups.is_empty()).then_some(0);
            return self.current.is_some();
        }
        let Phase::Output { next } = &mut self.phase else {
            return false;
        };
        let total = match self.method {
            Method::States { .. } => self.order.len(),
            Method::Inputs => self.groups.len(),
        };
        if *next < total {
            self.current = Some(
                self.order
                    .as_slice()
                    .get(*next)
                    .map_or(*next, |&group| group as usize),
            );
            *next += 1;
            true
        } else {
            self.current = None;
            false
        }
    }

    /// Runs `each` over the current group: its key values and aggregate
    /// results bound as `HAVING` and the output list read them.
    pub(super) fn with_group<'work, R>(
        &'work self,
        scope: &QueryScope<'_>,
        work: &'work Arena,
        hooks: &EvalHooks<'_, 'work>,
        each: impl FnOnce(
            &crate::sql::query::materialize::ScopeSchema<'_, '_>,
            &EvalHooks<'_, 'work>,
        ) -> Result<R, SqlError>,
    ) -> Result<R, SqlError>
    where
        'a: 'work,
    {
        let index = self.current.ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "retained grouping has no current group"
            )
        })?;
        let values = work
            .alloc_slice_with(self.keys.len() + self.aggregates.len(), |_| Datum::Null)
            .map_err(|_| arena_full())?;
        match self.method {
            Method::States { layouts, stride } => {
                let (keys, results) = values.split_at_mut(self.keys.len());
                let key = record(&self.inputs, self.input_bytes.as_slice(), index);
                crate::sql::exec::decode_projected_row_into(key, work, keys)?;
                let mut offset = index * stride;
                for ((result, template), &layout) in
                    results.iter_mut().zip(self.templates).zip(layouts)
                {
                    let saved = &self.states.as_slice()[offset..offset + state_bytes(layout)];
                    let (state, slots) = saved.split_at(layout.bytes());
                    let values = load_values(self.values.as_slice(), slots, work)?;
                    *result = template.finish_fixed(layout, state, &values, work, hooks.catalog)?;
                    offset += state_bytes(layout);
                }
            }
            Method::Inputs => {
                let group = record(&self.groups, self.group_bytes.as_slice(), index);
                crate::sql::exec::decode_projected_row_into(group, work, values)?;
            }
        }
        let (keys, results) = values.split_at(self.keys.len());
        let group_hooks = EvalHooks {
            group: Some((self.keys, keys, self.set)),
            aggs: Some((self.pointers, results)),
            ..*hooks
        };
        each(
            &crate::sql::query::materialize::ScopeSchema(scope),
            &group_hooks,
        )
    }

    /// Whether the current group passes `HAVING`.
    pub(super) fn having_passes<'work>(
        &'work self,
        scope: &QueryScope<'_>,
        work: &'work Arena,
        params: &[Datum<'work>],
        hooks: &EvalHooks<'_, 'work>,
    ) -> Result<bool, SqlError>
    where
        'a: 'work,
    {
        let Some(having) = self.having else {
            return Ok(true);
        };
        self.with_group(scope, work, hooks, |row, hooks| {
            match eval_full(having, work, params, row, hooks)? {
                Datum::Bool(true) => Ok(true),
                Datum::Bool(false) | Datum::Null => Ok(false),
                _ => Err(sql_err!(
                    sqlstate::DATATYPE_MISMATCH,
                    "argument of HAVING must be type boolean"
                )),
            }
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn replay_hash_groups(
    storage: &Storage,
    txid: u32,
    work: &Arena,
    hash: HashOrder<'_>,
    group_of: &[u32],
    keys: &[&[u8]],
    transitions: Option<TransitionLog<'_>>,
    order: &mut MutableSlice<u32>,
) -> Result<(), SqlError> {
    let positions = work
        .alloc_slice_with(hash.keys.len(), |index| hash.keys[index].0)
        .map_err(|_| arena_full())?;
    reserve(order, keys.len())?;
    order.truncate(0);
    for _ in keys {
        order.push_reserved(0).map_err(group_full)?;
    }
    if crate::sql::query::group::hashed_order(
        storage,
        txid,
        work,
        group_of,
        keys,
        positions,
        hash.sizing,
        transitions,
        order.as_mut_slice(),
    )?
    .is_none()
    {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "retained hash grouping could not hash a planned key"
        ));
    }
    Ok(())
}

/// Uses the folded group's slots to visit the remaining rows in byte order.
/// The copies move left, leaving the entries in their original group order.
fn compact_inputs(
    entries: &mut MutableSlice<(u32, u32)>,
    bytes: &mut MutableSlice<u8>,
    folded: usize,
) {
    let (discarded, live) = entries.as_mut_slice().split_at_mut(folded);
    let by_offset = &mut discarded[..live.len()];
    for (index, (position, &(offset, _))) in by_offset.iter_mut().zip(live.iter()).enumerate() {
        *position = (offset, index as u32);
    }
    by_offset.sort_unstable_by_key(|&(offset, _)| offset);
    let mut end = 0;
    for &(_, index) in by_offset.iter() {
        let (offset, length) = &mut live[index as usize];
        let start = *offset as usize;
        bytes
            .as_mut_slice()
            .copy_within(start..start + *length as usize, end);
        *offset = end as u32;
        end += *length as usize;
    }
    let kept = live.len();
    entries.as_mut_slice().copy_within(folded.., 0);
    entries.truncate(kept);
    bytes.truncate(end);
    entries.shrink_to_fit();
    bytes.shrink_to_fit();
}

fn encode_values<'w>(values: &[Datum<'_>], work: &'w Arena) -> Result<&'w [u8], SqlError> {
    let length = crate::sql::exec::projected_row_len(values)?;
    let bytes = work
        .alloc_slice_with(length, |_| 0u8)
        .map_err(|_| arena_full())?;
    crate::sql::exec::encode_projected_into(values, bytes)?;
    Ok(bytes)
}

/// Folds one group's aggregates over its saved input rows, in input order,
/// and encodes its keys (its first row's) and results.
#[allow(clippy::too_many_arguments)]
fn fold_group<'t: 'w, 'w>(
    keys: &'w [&'w Expr<'w>],
    set: GroupingSet<'w>,
    templates: &[AggState<'t>],
    aggregates: &'w [&'w Expr<'w>],
    scope: &QueryScope<'_>,
    storage: &Storage,
    txid: u32,
    mut rows: impl Iterator<Item = &'w [u8]>,
    work: &'w Arena,
    params: &[Datum<'w>],
    subqueries: Option<&'w crate::sql::eval::SubqueryValues<'w, 'w>>,
    mut observe: impl FnMut(&[AggState<'w>]) -> Result<(), SqlError>,
) -> Result<&'w [u8], SqlError> {
    let catalog = StorageCatalog {
        storage,
        routine_workspace: work,
        txid,
        invocations: None,
        statement_arena: None,
    };
    let hooks = EvalHooks {
        catalog: Some(&catalog),
        subs: subqueries,
        ..crate::sql::eval::NO_HOOKS
    };
    let states = work
        .alloc_slice_with(aggregates.len(), |_| AggState::default())
        .map_err(|_| arena_full())?;
    for (state, template) in states.iter_mut().zip(templates) {
        *state = template.fresh_copy(work)?;
    }
    let offsets = work
        .alloc_slice_with(scope.n, |_| 0usize)
        .map_err(|_| arena_full())?;
    let mut width = keys.len();
    for (table, offset) in offsets.iter_mut().enumerate() {
        *offset = width + 1;
        width += 1 + scope.row_width(table);
    }
    let input = work
        .alloc_slice_with(width, |_| Datum::Null)
        .map_err(|_| arena_full())?;
    let output = work
        .alloc_slice_with(keys.len() + aggregates.len(), |_| Datum::Null)
        .map_err(|_| arena_full())?;
    let present = work
        .alloc_slice_with(scope.n, |_| false)
        .map_err(|_| arena_full())?;
    let rowids = work
        .alloc_slice_with(scope.n, |_| None)
        .map_err(|_| arena_full())?;
    let mut first = true;
    for row in rows.by_ref() {
        check_timeout()?;
        crate::sql::exec::decode_projected_row_into(row, work, input)?;
        if first {
            output[..keys.len()].copy_from_slice(&input[..keys.len()]);
            first = false;
        }
        for (present, &offset) in present.iter_mut().zip(offsets.iter()) {
            *present = matches!(input[offset - 1], Datum::Bool(true));
        }
        let row = scan::JoinRow {
            scope,
            values: scan::JoinRowValues::Flat {
                values: input,
                offsets,
                present,
            },
            rowids,
            visible: scope.n,
            arena: work,
        };
        for (state, &node) in states.iter_mut().zip(aggregates) {
            state.update(node, work, params, &row, &hooks)?;
        }
        observe(states)?;
    }
    let (key_values, results) = output.split_at_mut(keys.len());
    let direct_hooks = EvalHooks {
        group: Some((keys, &*key_values, set)),
        ..hooks
    };
    for (result, (state, &node)) in results.iter_mut().zip(states.iter_mut().zip(aggregates)) {
        state.initialize_direct_inputs(
            node,
            work,
            params,
            &crate::sql::query::materialize::ScopeSchema(scope),
            &direct_hooks,
        )?;
        *result = state.finish(work, hooks.catalog)?;
    }
    let length = crate::sql::exec::projected_row_len(output)?;
    let bytes = work
        .alloc_slice_with(length, |_| 0u8)
        .map_err(|_| arena_full())?;
    crate::sql::exec::encode_projected_into(output, bytes)?;
    Ok(bytes)
}
