//! Retained nested-loop joins: one retained source per FROM item, read one
//! joined row at a time.
//!
//! The levels follow the general executor's execution order (FROM order, or
//! its cost order for a cross join). An inner level rewinds its source for
//! each row of the level above it, as PostgreSQL's nested loop rescans its
//! inner plan. Every level's position, current row and match flag live in the
//! reader, so a storage wait at any level returns to the caller and the same
//! row is read again on resume.

use super::*;
use crate::mem::arena::OwnedArenaSlice;
use crate::mem::lease_pool::{LeaseError, MutableSlice};
use crate::sql::ast::{Collation, JoinKind};
use crate::sql::query::instrument::{self, Loop, Node, Role};

mod checkpoint;
mod lateral;

/// What one FROM item of a retained join reads.
pub(super) enum ItemShape<'a> {
    Table,
    Literals(usize),
    Generated(&'a [(crate::sql::query::generator::GeneratorKind, i32)]),
    Shared(SharedInput<'a>),
    Lateral(lateral::LateralPlan<'a>),
}

/// A reader position over a store owned by the statement or cursor.
#[derive(Clone, Copy)]
pub(super) enum SharedInput<'a> {
    Deferred(&'a crate::sql::ast::DeferredCteQuery<'a>),
    Produced(&'a crate::sql::ast::WriteQuerySource<'a>),
}

/// One FROM item of a retained join at its execution depth.
pub(super) struct JoinLevel<'a> {
    /// The scope index this level reads.
    table: usize,
    /// The level's source and current row; [`RetainedRow::Null`] is a LEFT
    /// or anti join's NULL-extended row.
    scan: ScanNode<'a>,
    lateral: Option<lateral::LateralScan<'a>>,
    /// How the level's rows join the rows of the levels above it.
    join: LevelJoin,
    /// The bound ON condition, including USING/NATURAL equalities.
    on: Option<&'a Expr<'a>>,
    /// Error-safe WHERE conjuncts whose tables are all bound at this level.
    pushdown: &'a [&'a Expr<'a>],
    /// The current row of the levels above found a partner here.
    matched: bool,
    /// The pending row passed ON and the pushed-down conjuncts.
    checked: bool,
    /// The source has not been read since the levels above moved.
    restart: bool,
    /// A hash join's build side: this level's source is read once into the
    /// table, which each row above probes.
    hash: Option<HashTable>,
    /// A RIGHT or FULL join's inner level: which of its rows found a partner.
    right: Option<RightMatches>,
}

impl JoinLevel<'_> {
    /// Once the hash build proves that no row can match, only a join that
    /// emits unmatched probe rows still needs them.
    fn empty_build_ends_join(&self) -> bool {
        !matches!(self.join, LevelJoin::Left | LevelJoin::Anti)
            && self
                .hash
                .as_ref()
                .is_some_and(|table| table.built && table.entries.is_empty())
    }
}

/// How one level's passing rows join the current row of the levels above.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LevelJoin {
    /// Each passing row joins.
    Inner,
    /// LEFT or FULL: a NULL row joins when no row passes.
    Left,
    /// A pulled-up `EXISTS` or `IN`: the first passing row joins, and the
    /// level then ends for the row above.
    Semi,
    /// A pulled-up `NOT EXISTS`: a NULL row joins when no row passes; a
    /// passing row ends the level and joins nothing.
    Anti,
    /// The hashed query rows of PostgreSQL's `Hash Right Semi Join`: each
    /// joins at its first passing probe row and never again.
    RightSemi,
    /// The hashed query rows of `Hash Right Anti Join`: a passing row only
    /// sets its match flag; the rows never matched return after the probe.
    RightAnti,
}

/// One flag per row of a RIGHT or FULL join's inner source, by its position
/// in the source's order, which every rescan repeats under the snapshot.
/// After the outer rows, the unmatched rows return NULL-extended, as the
/// general executor's post-pass returns them.
struct RightMatches {
    flags: MutableSlice<u8>,
    /// Rows read in the current pass.
    read: usize,
    /// The pending row's position.
    current: usize,
}

impl RightMatches {
    /// Extends the flags to cover row `index` of the right item.
    fn cover(&mut self, index: usize) -> Result<(), SqlError> {
        while self.flags.len() <= index {
            if self.flags.len() == self.flags.capacity_entries() {
                // Grow geometrically, as a hash join's rows do.
                let grown = self
                    .flags
                    .capacity_entries()
                    .saturating_mul(2)
                    .min(self.flags.max_entries())
                    .max(index + 1);
                self.flags.reserve_exact(grown).map_err(build_full)?;
            }
            self.flags.push_reserved(0).map_err(build_full)?;
        }
        Ok(())
    }
}

/// How far a RIGHT or FULL join has read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RightPass {
    /// No RIGHT or FULL join.
    None,
    Joining,
    /// Returning the inner rows nothing matched.
    Unmatched,
    Done,
}

/// The equi-keys of a hash join the general executor would choose.
#[derive(Clone, Copy)]
pub(super) struct HashShape {
    /// (probe column, build column) pairs.
    keys: [(usize, usize); 8],
    collations: [Collation; 8],
    count: usize,
    /// The planned build row count; it sizes the bucket array.
    capacity: usize,
    /// A probe row without a partner joins a NULL build row.
    preserve_probe: bool,
    /// The build rows no probe row matched return after the probe; the
    /// build then keeps rows whose key has a NULL, outside every bucket.
    preserve_build: bool,
    /// The semi or anti join of a pulled-up subquery's plan.
    filter: Option<crate::sql::query::scan::FilterJoin>,
}

#[derive(Clone, Copy)]
struct HashEntry {
    hash: u64,
    next: u32,
    start: u32,
    len: u32,
    indexed: bool,
}

/// The counters for one level and the scan or saved prefix it reads.
struct LevelAnalysis {
    scan: Node,
    material: Node,
    join: Node,
    hash: Node,
    scan_loop: Option<Loop>,
    material_loop: Option<Loop>,
    /// Positions in the source, including rows rejected by its filter.
    position: u64,
    read_prefix: u64,
}

impl LevelAnalysis {
    fn new(table: u16, depth: u16) -> Self {
        Self {
            scan: instrument::node(Role::Scan(table)),
            material: instrument::node(Role::Materialize(table)),
            join: instrument::node(Role::Join(depth)),
            hash: instrument::node(Role::Hash(table)),
            scan_loop: None,
            material_loop: None,
            position: 0,
            read_prefix: 0,
        }
    }

    fn start(&mut self) {
        self.finish();
        self.position = 0;
        if self.material.measured() {
            self.material_loop = Some(self.material.start());
            self.material.store_opened();
        } else {
            self.scan_loop = Some(self.scan.start());
        }
    }

    fn finish(&mut self) {
        self.scan_loop = None;
        self.material_loop = None;
    }

    /// An inner scan below Materialize counts only the newly reached
    /// portion of its source across the nested loop's rescans.
    fn read(&self) -> Option<instrument::Step> {
        (self.material.measured() && self.position >= self.read_prefix).then(|| self.scan.step())
    }

    fn candidate(
        &mut self,
        result: Candidate,
        scope: &QueryScope<'_>,
        level: &JoinLevel<'_>,
    ) -> Result<(), SqlError> {
        if level.hash.is_none() {
            self.position += 1;
            let fresh = !self.material.measured() || self.position > self.read_prefix;
            self.read_prefix = self.read_prefix.max(self.position);
            if result == Candidate::ScanFiltered {
                if fresh {
                    self.scan.filtered();
                }
                return Ok(());
            }
            if fresh {
                self.scan.row();
            }
            if self.material.measured() {
                self.material.row();
                if fresh && let Some(columns) = self.material.hash_columns() {
                    let mut values = [Datum::Null; MAX_COLUMNS];
                    let row = level.scan.pending.as_ref().expect("join candidate");
                    row.decode_table(scope, level.table, &mut values)?;
                    let definition = scope.defs.get(level.table).expect("join input definition");
                    let width = definition.n_columns;
                    let mut schema = [ColType::Bool; MAX_COLUMNS];
                    for (kind, column) in schema.iter_mut().zip(&definition.columns[..width]) {
                        *kind = column.ctype;
                    }
                    self.material.store_row(instrument::minimal_tuple_len(
                        columns.as_slice(),
                        &values[..width],
                        &schema[..width],
                    ));
                }
            }
        }
        match result {
            Candidate::JoinFiltered => self.join.join_filtered(),
            Candidate::Filtered => self.join.filtered(),
            Candidate::Included | Candidate::ScanFiltered => {}
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Candidate {
    Included,
    ScanFiltered,
    JoinFiltered,
    Filtered,
}

/// A hash join's build rows, in `plan_build_bytes` leases owned by the level.
/// Entries keep the build source's row order, which a RIGHT or FULL join's
/// match flags index.
struct HashTable {
    shape: HashShape,
    buckets: MutableSlice<u32>,
    entries: MutableSlice<HashEntry>,
    rows: MutableSlice<u8>,
    started: bool,
    built: bool,
    /// The next entry of the current probe's bucket chain, or, while the
    /// unmatched build rows return, the next entry in row order.
    next: u32,
    probe: u64,
}

const NO_ENTRY: u32 = u32::MAX;

fn build_full(error: LeaseError) -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "retained hash join build exceeds plan_build_bytes: {}",
        error
    )
    .plan_build_exhausted()
}

impl HashTable {
    fn new(storage: &Storage, shape: HashShape) -> Result<Self, SqlError> {
        let pool = storage.plan_build();
        let buckets_len = shape
            .capacity
            .max(1)
            .checked_mul(2)
            .and_then(usize::checked_next_power_of_two)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "retained hash join build estimate overflows"
                )
                .plan_build_exhausted()
            })?
            .max(16);
        let mut buckets = pool.lease::<u32>(buckets_len).map_err(build_full)?;
        for _ in 0..buckets_len {
            buckets.push_reserved(NO_ENTRY).map_err(build_full)?;
        }
        Ok(Self {
            shape,
            buckets,
            entries: pool
                .lease::<HashEntry>(shape.capacity.max(1))
                .map_err(build_full)?,
            rows: pool.lease::<u8>(0).map_err(build_full)?,
            started: false,
            built: false,
            next: NO_ENTRY,
            probe: 0,
        })
    }

    fn hash(
        &self,
        storage: &Storage,
        txid: u32,
        values: &[Datum<'_>],
        build: bool,
    ) -> Result<Option<u64>, SqlError> {
        let mut keys = [Datum::Null; 8];
        for (key, &(probe, built)) in keys.iter_mut().zip(&self.shape.keys[..self.shape.count]) {
            *key = values[if build { built } else { probe }];
            if key.is_null() {
                return Ok(None);
            }
        }
        const COLUMNS: [u16; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
        crate::sql::eval::hash_key_catalog(
            storage,
            txid,
            &keys[..self.shape.count],
            &COLUMNS[..self.shape.count],
        )
        .map(Some)
    }

    /// Adds one build row. A row with a NULL key can never match: it is kept,
    /// outside every bucket, only when unmatched build rows return.
    fn insert(
        &mut self,
        storage: &Storage,
        txid: u32,
        values: &[Datum<'_>],
    ) -> Result<(), SqlError> {
        let hash = self.hash(storage, txid, values, true)?;
        if hash.is_none() && !self.shape.preserve_build {
            return Ok(());
        }
        let length = crate::sql::exec::projected_row_len(values)?;
        let start = self.rows.len();
        let offset = |value: usize| {
            u32::try_from(value).map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "retained hash join build exceeds 4 GiB of rows"
                )
                .plan_build_exhausted()
            })
        };
        let (start32, len32) = (offset(start)?, offset(length)?);
        offset(start + length)?;
        let index = offset(self.entries.len())?;
        if self.entries.len() >= self.buckets.len() / 2 {
            self.grow_buckets()?;
        }
        let required = start + length;
        if required > self.rows.capacity_entries() {
            // Grow geometrically: each move copies the rows built so far.
            let grown = self
                .rows
                .capacity_entries()
                .saturating_mul(2)
                .min(self.rows.max_entries())
                .max(required);
            self.rows.reserve_exact(grown).map_err(build_full)?;
        }
        for _ in 0..length {
            self.rows.push_reserved(0).map_err(build_full)?;
        }
        crate::sql::exec::encode_projected_into(
            values,
            &mut self.rows.as_mut_slice()[start..start + length],
        )?;
        let bucket = hash.map(|hash| (hash as usize) & (self.buckets.len() - 1));
        self.entries
            .push(HashEntry {
                hash: hash.unwrap_or(0),
                next: bucket.map_or(NO_ENTRY, |bucket| self.buckets.as_slice()[bucket]),
                start: start32,
                len: len32,
                indexed: hash.is_some(),
            })
            .map_err(build_full)?;
        if let Some(bucket) = bucket {
            self.buckets.as_mut_slice()[bucket] = index;
        }
        Ok(())
    }

    /// Schema-only sources have no row count. Grow before the chains get
    /// long, keeping the newest entry first as in the original buckets.
    fn grow_buckets(&mut self) -> Result<(), SqlError> {
        let count = self.buckets.len() * 2;
        self.buckets.reserve_exact(count).map_err(build_full)?;
        self.buckets.as_mut_slice().fill(NO_ENTRY);
        while self.buckets.len() < count {
            self.buckets.push_reserved(NO_ENTRY).map_err(build_full)?;
        }
        let buckets = self.buckets.as_mut_slice();
        for (index, entry) in self.entries.as_mut_slice().iter_mut().enumerate() {
            if entry.indexed {
                let bucket = &mut buckets[(entry.hash as usize) & (count - 1)];
                entry.next = core::mem::replace(bucket, index as u32);
            }
        }
        Ok(())
    }

    /// The next entry in the current chain whose hash matches the probe,
    /// with its index.
    fn next_candidate(&mut self) -> Option<(usize, &[u8])> {
        while self.next != NO_ENTRY {
            let index = self.next as usize;
            let entry = self.entries.as_slice()[index];
            self.next = entry.next;
            if entry.hash == self.probe {
                let start = entry.start as usize;
                return Some((
                    index,
                    &self.rows.as_slice()[start..start + entry.len as usize],
                ));
            }
        }
        None
    }

    /// The next entry in row order, with its index, after [`Self::start_rows`].
    fn next_row(&mut self) -> Option<(usize, &[u8])> {
        let index = self.next as usize;
        let entry = *self.entries.as_slice().get(index)?;
        self.next += 1;
        let start = entry.start as usize;
        Some((
            index,
            &self.rows.as_slice()[start..start + entry.len as usize],
        ))
    }

    /// Starts reading every entry in row order.
    fn start_rows(&mut self) {
        self.next = 0;
    }
}

/// The levels of a retained join and the depth being read.
pub(super) struct JoinState<'a> {
    /// Execution order: the scope index read at each depth.
    order: &'a [usize],
    levels: OwnedArenaSlice<'a, JoinLevel<'a>>,
    analysis: Option<OwnedArenaSlice<'a, LevelAnalysis>>,
    depth: usize,
    right: RightPass,
    checkpoints: checkpoint::JoinCheckpoints<'a>,
}

fn source_ref<'a>(from: &'a FromClause<'a>, table: usize) -> &'a TableRef<'a> {
    if table == 0 {
        &from.base
    } else {
        &from.joins[table - 1].table
    }
}

/// Classifies a FROM item before its scope is resolved. A retained CTE must
/// have its statement's store available when the join opens.
pub(super) fn item_shape<'a>(
    tref: &'a TableRef<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Option<ItemShape<'a>> {
    if tref.lateral || tref.sample.is_some() {
        return None;
    }
    if tref.cte.is_some() {
        return shared_shape(tref).map(ItemShape::Shared);
    }
    if let Some(query) = tref.subquery {
        return literal_source(query).map(ItemShape::Literals);
    }
    if tref.is_function_source() {
        return retained_function_source(tref, storage, txid, arena, constant_function_argument)
            .map(ItemShape::Generated);
    }
    matches!(
        storage.resolve_relation(tref.schema, tref.table, txid),
        Some(crate::storage::ResolvedRelation::Table(_))
    )
    .then_some(ItemShape::Table)
}

fn shared_shape<'a>(tref: &'a TableRef<'a>) -> Option<SharedInput<'a>> {
    match &tref.cte?.source {
        crate::sql::ast::MaterializedCteSource::Deferred(query)
            if !query.correlated && !query.enclosed =>
        {
            Some(SharedInput::Deferred(query))
        }
        crate::sql::ast::MaterializedCteSource::Write(source) => {
            Some(SharedInput::Produced(source))
        }
        _ => None,
    }
}

/// Whether a physical table can be read by a retained level: a local,
/// unpartitioned table without descendants or row security for this role.
pub(super) fn retained_table(
    storage: &Storage,
    scope: &QueryScope<'_>,
    tref: &TableRef<'_>,
    table: usize,
    txid: u32,
) -> bool {
    if scope.derived[table].is_some() || scope.slots[table] == usize::MAX {
        return false;
    }
    let slot = scope.slots[table];
    let Some(definition) = scope.defs.stored(table) else {
        return false;
    };
    if definition.kind != crate::storage::TableKind::Local
        || definition.partition.is_partitioned()
        || (tref.inheritance == crate::sql::ast::RelationInheritance::Descendants
            && storage.relation_has_descendants(slot, txid))
    {
        return false;
    }
    let Some(role) = storage.current_role_slot(txid) else {
        return false;
    };
    let role = scope.authorization_roles[table].map_or(role, usize::from);
    !storage.row_security_applies(slot, role, txid)
}

/// The execution order and per-depth pushed-down WHERE conjuncts of a join
/// the retained reader holds, or `None` when the general executor would read
/// it another way (a hash join or index lookups per outer row) or a join
/// condition cannot be evaluated inside the reader.
pub(super) struct JoinShape<'a> {
    pub(super) order: &'a [usize],
    pub(super) items: OwnedArenaSlice<'a, Option<ItemShape<'a>>>,
    pub(super) pushdown: &'a [&'a [&'a Expr<'a>]],
    /// The second level's hash build, when the general executor hashes.
    pub(super) hash: Option<HashShape>,
}

fn item_tables<'s>(
    item: Option<&'s ItemShape<'_>>,
    slot: usize,
) -> impl Iterator<Item = usize> + 's {
    let table = matches!(item, Some(ItemShape::Table)).then_some(slot);
    let lateral = match item {
        Some(ItemShape::Lateral(plan)) => Some(plan),
        _ => None,
    };
    table
        .into_iter()
        .chain(lateral.into_iter().flat_map(|plan| plan.tables()))
}

impl JoinShape<'_> {
    pub(super) fn level_bytes(&self) -> usize {
        self.items
            .len()
            .saturating_mul(core::mem::size_of::<JoinLevel<'_>>())
    }

    pub(super) fn reads_deferred(&self) -> bool {
        self.items.iter().flatten().any(|item| match item {
            ItemShape::Shared(SharedInput::Deferred(_)) => true,
            ItemShape::Lateral(plan) => plan.reads_deferred(),
            _ => false,
        })
    }

    pub(super) fn tables<'s>(
        &'s self,
        scope: &'s QueryScope<'_>,
    ) -> impl Iterator<Item = usize> + 's {
        self.items
            .iter()
            .zip(scope.slots.iter().copied())
            .flat_map(|(item, slot)| item_tables(item.as_ref(), slot))
    }
}

/// Decides whether a joined FROM clause can be read by retained levels. The
/// result decides both a stream's eligibility and the reader that opens it,
/// so the two cannot disagree.
pub(super) fn join_shape<'a>(
    storage: &Storage,
    txid: u32,
    from: &'a FromClause<'a>,
    where_clause: Option<&'a Expr<'a>>,
    scope: &QueryScope<'a>,
    arena: &'a Arena,
) -> Result<Option<JoinShape<'a>>, SqlError> {
    if from.joins.is_empty() || scope.n != from.joins.len() + 1 {
        return Ok(None);
    }
    let mut items = arena
        .alloc_owned_slice_with(scope.n, |_| None)
        .map_err(|_| arena_full())?;
    for (table, item) in items.iter_mut().enumerate() {
        let tref = source_ref(from, table);
        let ordinary = (!tref.lateral)
            .then(|| item_shape(tref, storage, txid, arena))
            .flatten();
        let shape = if let Some(ordinary) = ordinary {
            ordinary
        } else if tref.lateral || tref.is_function_source() {
            if table == 0
                || !matches!(
                    from.joins[table - 1].kind,
                    JoinKind::Cross | JoinKind::Comma | JoinKind::Inner | JoinKind::Left
                )
            {
                return Ok(None);
            }
            let Some(plan) = lateral::LateralPlan::admit(tref, scope, table, storage, txid, arena)?
            else {
                return Ok(None);
            };
            ItemShape::Lateral(plan)
        } else {
            return Ok(None);
        };
        if matches!(shape, ItemShape::Table) && !retained_table(storage, scope, tref, table, txid) {
            return Ok(None);
        }
        *item = Some(shape);
    }
    // A RIGHT or FULL join of two items reads as the general executor's
    // hash join, or as its nested loop with match flags when the inner item
    // is a table or literal list.
    for (index, join) in from.joins.iter().enumerate() {
        match join.kind {
            JoinKind::Inner
            | JoinKind::Cross
            | JoinKind::Comma
            | JoinKind::Left
            | JoinKind::Semi
            | JoinKind::Anti => {}
            JoinKind::Right | JoinKind::Full if scope.n == 2 => {
                if join.kind == JoinKind::Full
                    && let Some(on) = join.on
                    && crate::sql::query::plan::check_full_join_condition(on, scope, index + 1)
                        .is_err()
                {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        }
    }
    let catalog = storage_catalog(storage, arena, txid);
    let columns = CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    for (index, join) in from.joins.iter().enumerate() {
        let Some(on) = join.on.or(scope.join_on[index]) else {
            continue;
        };
        // A USING or NATURAL condition is a chain of one equality per merged
        // column: the reader checks and evaluates its equalities one by one,
        // as the general executor's flattened join does, up to a WHERE
        // clause's conjunct count; a wider one stays with that executor.
        let mut conjuncts = [on; crate::sql::query::plan::MAX_CONJUNCTS];
        let mut count = 0;
        let conjuncts: &[&Expr] = if join.on.is_some() {
            core::slice::from_ref(&on)
        } else if crate::sql::query::plan::flatten_and(on, &mut conjuncts, &mut count) {
            &conjuncts[..count]
        } else {
            return Ok(None);
        };
        for &on in conjuncts {
            if !retained_expression(on, &catalog, Some((storage, txid)))
                || !retained_scalar_calls(on, &columns)?
                || crate::sql::eval::routine_input_handoff(on, Some(&catalog))
                || crate::sql::query::predicate_safety::expression_properties(
                    on,
                    &columns,
                    storage,
                    txid,
                    crate::sql::query::predicate_safety::AnalysisStage::RuntimeProjection,
                    arena,
                )?
                .volatile
            {
                return Ok(None);
            }
        }
    }
    let lateral = items
        .iter()
        .any(|item| matches!(item, Some(ItemShape::Lateral(_))));
    if lateral
        && from
            .joins
            .iter()
            .any(|join| matches!(join.kind, JoinKind::Right | JoinKind::Full))
    {
        return Ok(None);
    }
    let all_cross = !lateral && from.joins.iter().all(|join| join.kind.is_cross());
    let mut order = if all_cross {
        crate::sql::query::plan::join_order(storage, scope, where_clause, arena)?
    } else {
        arena
            .alloc_slice_with(scope.n, |index| index)
            .map_err(|_| arena_full())?
    };
    // The general executor's physical choice for the same statement: a hash
    // join is read as one, building the same side, and per-row index lookups
    // keep the join there, so a retained reader never turns an indexed or
    // column-hashed join into a full nested loop. A join hashed on
    // expressions of each side (`b.k = a.id + 1`) is read here as a nested
    // loop, which returns the same rows in its own order.
    // Tables, literal rows and shared stores can supply the build. They
    // also keep the right input's row positions across outer-join rescans.
    let keeps_input = |table: usize| {
        matches!(
            items[table],
            Some(ItemShape::Table | ItemShape::Literals(_) | ItemShape::Shared(_))
        )
    };
    let mut hash = None;
    if !lateral
        && let Some(plan) = crate::sql::query::scan::select_hash_join_plan(
            storage,
            scope,
            from,
            where_clause,
            order,
            None,
            false,
            txid,
            arena,
        )?
    {
        let layout = plan.key_layout();
        if !keeps_input(layout.build_table) {
            return Ok(None);
        }
        // The reader binds the probe at level zero and the build at level
        // one. A join that preserves build rows fills it before probing.
        order = arena
            .alloc_slice_copy(&[layout.probe_table, layout.build_table])
            .map_err(|_| arena_full())?;
        let count = layout.keys.len();
        let mut shape = HashShape {
            keys: [(0, 0); 8],
            collations: [Collation::None; 8],
            count,
            capacity: layout.capacity,
            preserve_probe: plan.preserves_probe_rows(),
            // A right anti join returns the hashed query rows nothing
            // matched, as a right join returns its unmatched build rows.
            preserve_build: plan.preserves_build_rows()
                || plan
                    .filter_join()
                    .is_some_and(|join| join.anti && !join.probes_left),
            filter: plan.filter_join(),
        };
        shape.keys[..count].copy_from_slice(layout.keys);
        shape.collations[..count].copy_from_slice(layout.collations);
        hash = Some(shape);
    }
    if hash.is_none()
        && from
            .joins
            .iter()
            .any(|join| matches!(join.kind, JoinKind::Right | JoinKind::Full))
        && !keeps_input(1)
    {
        return Ok(None);
    }
    for depth in 1..scope.n {
        if !lateral
            && crate::sql::query::scan::parameterized_index_access_plan(
                storage,
                scope,
                from,
                where_clause,
                order,
                depth,
                txid,
                false,
                arena,
            )?
            .is_some()
        {
            return Ok(None);
        }
    }
    // As the general nested loop does for inner and cross joins: each
    // error-safe WHERE conjunct prunes at the depth where its tables are
    // bound. The complete WHERE still runs on every joined row.
    let pushdown = arena
        .alloc_slice_with::<&[&Expr]>(scope.n, |_| &[])
        .map_err(|_| arena_full())?;
    let all_inner = from.joins.iter().all(|join| {
        matches!(
            join.kind,
            JoinKind::Inner | JoinKind::Cross | JoinKind::Comma
        )
    });
    if all_inner && let Some(predicate) = where_clause {
        let mut conjuncts = [predicate; crate::sql::query::plan::MAX_CONJUNCTS];
        let mut count = 0;
        let conjuncts: &[&Expr] =
            if crate::sql::query::plan::flatten_and(predicate, &mut conjuncts, &mut count) {
                &conjuncts[..count]
            } else {
                core::slice::from_ref(&predicate)
            };
        let mut scheduled = [(0usize, 0usize, &Expr::Null); crate::sql::query::plan::MAX_CONJUNCTS];
        let mut scheduled_count = 0;
        for (index, &conjunct) in conjuncts.iter().enumerate() {
            if !crate::sql::query::plan::is_error_safe(conjunct) {
                continue;
            }
            let Some(mask) = crate::sql::query::plan::expr_tables(conjunct, scope) else {
                continue;
            };
            let depth = order
                .iter()
                .rposition(|table| mask & (1 << table) != 0)
                .unwrap_or(0);
            scheduled[scheduled_count] = (depth, index, conjunct);
            scheduled_count += 1;
        }
        let scheduled = &mut scheduled[..scheduled_count];
        scheduled.sort_unstable_by_key(|&(depth, index, _)| (depth, index));
        let packed = arena
            .alloc_slice_with(scheduled.len(), |index| scheduled[index].2)
            .map_err(|_| arena_full())?;
        let mut start = 0;
        for (depth, buffer) in pushdown.iter_mut().enumerate() {
            let end = start + scheduled[start..].partition_point(|entry| entry.0 == depth);
            *buffer = &packed[start..end];
            start = end;
        }
    }
    Ok(Some(JoinShape {
        order,
        items,
        pushdown,
        hash,
    }))
}

/// Builds the retained levels of an admitted join. Literal sources are
/// already in `scope.derived`; physical sources capture their positions.
#[allow(clippy::too_many_arguments)]
pub(super) fn open_levels<'a>(
    storage: &Storage,
    txid: u32,
    from: &'a FromClause<'a>,
    scope: &QueryScope<'a>,
    mut shape: JoinShape<'a>,
    demand: PaxReadDemand,
    columns: &CatalogScopeCols<'_, 'a, '_, '_>,
    eliminated: bool,
    arena: &'a Arena,
    params: &[Datum<'a>],
    deferred: Option<&'a Arena>,
    memory: crate::sql::query::ProducerMemory,
) -> Result<JoinState<'a>, SqlError> {
    let on = arena
        .alloc_slice_with(scope.n, |_| None)
        .map_err(|_| arena_full())?;
    let pushdown = arena
        .alloc_slice_with(scope.n, |_| &[][..])
        .map_err(|_| arena_full())?;
    let masks = arena
        .alloc_slice_with(scope.n, |_| None::<&[bool; MAX_COLUMNS]>)
        .map_err(|_| arena_full())?;
    for (depth, &table) in shape.order.iter().enumerate() {
        // A USING or NATURAL condition runs as its separate equalities,
        // checked like the pushed-down conjuncts after them.
        let mut synthesized = [&Expr::Null; crate::sql::query::plan::MAX_CONJUNCTS];
        let mut synthesized_count = 0;
        // The join that adds a level's item; a hash join probing its second
        // item adds the first one below it.
        if depth > 0 {
            let join_index = table.max(1) - 1;
            let join = &from.joins[join_index];
            match (join.on, scope.join_on[join_index]) {
                (Some(condition), _) => {
                    on[depth] = Some(bind_expression(condition, arena, Some(columns), None)?);
                }
                (None, Some(condition)) => {
                    if !crate::sql::query::plan::flatten_and(
                        condition,
                        &mut synthesized,
                        &mut synthesized_count,
                    ) {
                        return Err(sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "retained join condition changed after admission"
                        ));
                    }
                }
                (None, None) => {}
            }
        }
        let bound = arena
            .alloc_slice_with(synthesized_count + shape.pushdown[depth].len(), |_| {
                &Expr::Null
            })
            .map_err(|_| arena_full())?;
        for (target, conjunct) in bound.iter_mut().zip(
            synthesized[..synthesized_count]
                .iter()
                .chain(shape.pushdown[depth]),
        ) {
            *target = bind_expression(conjunct, arena, Some(columns), None)?;
        }
        pushdown[depth] = bound;
        if let Some(mask) = demand.selected_mask(table) {
            let selected: [bool; MAX_COLUMNS] = core::array::from_fn(|column| {
                column < u64::BITS as usize && mask & (1 << column) != 0
            });
            masks[depth] = Some(arena.alloc(selected).map_err(|_| arena_full())?);
        }
    }
    let mut hash = match shape.hash {
        Some(hash) if !eliminated => Some(HashTable::new(storage, hash)?),
        _ => None,
    };
    let outer_join = |table: usize| (table > 0).then(|| from.joins[table - 1].kind);
    // A hash join keeps the unmatched rows its plan names; a nested loop
    // keeps a LEFT or FULL join's outer rows and a RIGHT or FULL join's
    // inner rows. A right semi join flags its hashed rows but returns no
    // unmatched ones.
    let (hash_join, right_join, right_flags) = match shape.hash {
        Some(hash) => {
            let join = match hash.filter {
                Some(filter) => match (filter.probes_left, filter.anti) {
                    (true, false) => LevelJoin::Semi,
                    (true, true) => LevelJoin::Anti,
                    (false, false) => LevelJoin::RightSemi,
                    (false, true) => LevelJoin::RightAnti,
                },
                None if hash.preserve_probe => LevelJoin::Left,
                None => LevelJoin::Inner,
            };
            (
                join,
                hash.preserve_build,
                hash.preserve_build || join == LevelJoin::RightSemi,
            )
        }
        None => {
            let right = from
                .joins
                .iter()
                .any(|join| matches!(join.kind, JoinKind::Right | JoinKind::Full));
            (LevelJoin::Inner, right, right)
        }
    };
    // The flags grow as the joining pass reads the right item: counting
    // its rows first would read storage before the join could wait.
    let mut right = if right_flags {
        let rows = scope.derived[shape.order[1]].map_or(64, <[_]>::len);
        Some(RightMatches {
            flags: storage
                .plan_build()
                .lease::<u8>(rows.max(1))
                .map_err(build_full)?,
            read: 0,
            current: 0,
        })
    } else {
        None
    };
    let cte_params: &[Datum<'a>] = if shape.items.iter().any(|item| {
        matches!(
            item,
            Some(ItemShape::Shared(SharedInput::Deferred(_)) | ItemShape::Lateral(_))
        )
    }) {
        arena.alloc_slice_copy(params).map_err(|_| arena_full())?
    } else {
        &[]
    };
    let shared_source = |shared| match shared {
        SharedInput::Deferred(query) => RetainedSource::Deferred {
            query: *query,
            next: 0,
            arena: deferred.expect("a retained CTE has a store owner"),
            txid,
            params: cte_params,
            memory,
        },
        SharedInput::Produced(source) => RetainedSource::Produced {
            source: *source,
            next: 0,
        },
    };
    let mut failure = None;
    let levels = arena
        .alloc_owned_slice_with(scope.n, |depth| {
            let table = shape.order[depth];
            let item = shape.items[table].take().expect("admitted join item");
            let mut lateral = None;
            let source = match item {
                ItemShape::Table => {
                    let mut cursor = RowCursor::closed();
                    if !eliminated
                        && failure.is_none()
                        && let Err(error) = cursor.open(storage, scope.slots[table], txid, arena)
                    {
                        failure = Some(error);
                    }
                    RetainedSource::Physical(cursor)
                }
                ItemShape::Literals(_) => RetainedSource::Literals {
                    rows: scope.derived[table].expect("literal join item owns encoded rows"),
                    next: 0,
                    scrollable: true,
                },
                ItemShape::Generated(kinds) => RetainedSource::Generated {
                    function: source_ref(from, table),
                    kinds,
                    generator: None,
                },
                ItemShape::Shared(shared) => shared_source(shared),
                ItemShape::Lateral(plan) => {
                    let source = match &plan.input {
                        lateral::Input::Singleton => RetainedSource::Singleton { available: true },
                        lateral::Input::Literals(rows) => RetainedSource::Literals {
                            rows,
                            next: 0,
                            scrollable: true,
                        },
                        lateral::Input::Shared(shared) => shared_source(*shared),
                        lateral::Input::Child(_) => RetainedSource::Singleton { available: false },
                    };
                    lateral = Some(lateral::LateralScan::new(
                        plan,
                        lateral::SharedReaders {
                            owner: deferred,
                            memory,
                            params: cte_params,
                        },
                    ));
                    source
                }
            };
            JoinLevel {
                table,
                scan: ScanNode::new(source, masks[depth]),
                lateral,
                join: match outer_join(table) {
                    _ if shape.hash.is_some() && depth == 1 => hash_join,
                    _ if shape.hash.is_some() => LevelJoin::Inner,
                    Some(JoinKind::Left | JoinKind::Full) => LevelJoin::Left,
                    Some(JoinKind::Semi) => LevelJoin::Semi,
                    Some(JoinKind::Anti) => LevelJoin::Anti,
                    Some(JoinKind::Inner | JoinKind::Cross | JoinKind::Comma | JoinKind::Right)
                    | None => LevelJoin::Inner,
                },
                on: on[depth],
                pushdown: pushdown[depth],
                matched: false,
                checked: false,
                restart: true,
                hash: if depth == 1 { hash.take() } else { None },
                right: if depth == 1 { right.take() } else { None },
            }
        })
        .map_err(|_| arena_full())?;
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(JoinState {
        order: shape.order,
        levels,
        analysis: instrument::active()
            .then(|| {
                arena.alloc_owned_slice_with(scope.n, |depth| {
                    LevelAnalysis::new(shape.order[depth] as u16, depth as u16)
                })
            })
            .transpose()
            .map_err(|_| arena_full())?,
        depth: 0,
        checkpoints: checkpoint::JoinCheckpoints::Unstarted,
        right: if right_join {
            RightPass::Joining
        } else {
            RightPass::None
        },
    })
}

impl<'a> JoinState<'a> {
    pub(super) fn has_pending(&self) -> bool {
        self.levels.iter().any(|level| level.scan.pending.is_some())
    }

    /// Whether every level holds a checked row: a joined row is ready.
    fn complete_row(&self) -> bool {
        self.depth + 1 == self.levels.len()
            && self
                .levels
                .last()
                .is_some_and(|level| level.scan.pending.is_some() && level.checked)
    }

    pub(super) fn tables<'s>(
        &'s self,
        scope: &'s QueryScope<'a>,
    ) -> impl Iterator<Item = usize> + 's {
        self.levels.iter().flat_map(|level| {
            matches!(level.scan.source, RetainedSource::Physical(_))
                .then(|| scope.slots[level.table])
                .into_iter()
                .chain(level.lateral.iter().flat_map(lateral::LateralScan::tables))
        })
    }

    pub(super) fn close(&mut self) {
        for level in self.levels.iter_mut() {
            level.scan.source.close();
            if let Some(lateral) = &mut level.lateral {
                lateral.rescan();
            }
        }
        if let Some(analysis) = self.analysis.as_mut() {
            for level in analysis.iter_mut() {
                level.finish();
            }
        }
    }

    /// Returns every level to its first row under the same snapshot. The
    /// driver holds no joined row; the rows the outer levels still hold for
    /// their inner levels are dropped, deepest first.
    pub(super) fn rewind(&mut self, state_arena: &Arena) -> Result<(), SqlError> {
        if self.complete_row() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "retained join rewound with a joined row"
            ));
        }
        for level in self.levels.iter_mut().rev() {
            level.scan.release(state_arena);
        }
        if let Some(analysis) = self.analysis.as_mut() {
            for level in analysis.iter_mut() {
                level.finish();
            }
        }
        for level in self.levels.iter_mut() {
            if level.hash.is_none() {
                level.scan.source.rewind(state_arena)?;
            }
            if let Some(lateral) = &mut level.lateral {
                lateral.rescan();
            }
            level.matched = false;
            level.checked = false;
            level.restart = true;
            if let Some(right) = &mut level.right {
                right.flags.as_mut_slice().fill(0);
                right.read = 0;
            }
        }
        self.depth = 0;
        if self.right != RightPass::None {
            self.right = RightPass::Joining;
        }
        Ok(())
    }

    /// Starts generator levels: their constant arguments are evaluated once,
    /// when the reader first runs.
    pub(super) fn start_generators(
        &mut self,
        storage: &Storage,
        txid: u32,
        state_arena: &'a Arena,
        params: &[Datum<'a>],
    ) -> Result<(), SqlError> {
        for level in self.levels.iter_mut() {
            start_generator_source(&mut level.scan.source, storage, txid, state_arena, params)?;
        }
        Ok(())
    }

    /// Drops the deepest row after the caller finished with it; the next
    /// call reads that level's next row.
    pub(super) fn finish_row(&mut self, state_arena: &Arena) {
        let level = &mut self.levels[self.depth];
        // Deeper levels hold no row; the caller dropped every evaluation
        // value of the finished row.
        level.scan.release(state_arena);
        level.checked = false;
    }

    /// Reads until every level holds a row that passed its join condition.
    /// `Ok(false)` is the end of the join. A wait leaves each level's
    /// position and row in place; the same call resumes it.
    pub(super) fn prepare_row(&mut self, pull: &mut Pull<'_, 'a>) -> Result<bool, SqlError> {
        let scope = pull.scope;
        let storage = pull.storage;
        let txid = pull.txid;
        let state_arena = pull.state_arena;
        let work = pull.work;
        if self.depth == 0 && self.right == RightPass::Joining && self.levels[1].hash.is_some() {
            // PostgreSQL skips the empty-probe check when unmatched build
            // rows must return (`HJ_FILL_INNER`). A build can hand off here
            // before the probe producer has run any of its rows.
            self.build_hash(1, pull)?;
            if self.levels[1].empty_build_ends_join() {
                return Ok(false);
            }
        }
        loop {
            check_timeout()?;
            if self.complete_row() {
                return Ok(true);
            }
            if self.right == RightPass::Done {
                return Ok(false);
            }
            let pass = self.right;
            let depth = self.depth;
            let join = self
                .analysis
                .as_ref()
                .map_or(Node::NONE, |levels| levels[depth].join);
            let _join = (depth + 1 < self.levels.len()).then(|| join.step());
            if self.levels[depth].restart {
                if self.levels[depth].hash.is_some() {
                    self.build_hash(depth, pull)?;
                    if self.levels[depth].empty_build_ends_join() {
                        self.depth = 0;
                        self.finish_row(state_arena);
                        return Ok(false);
                    }
                    if pass == RightPass::Unmatched {
                        // The outer row is NULL: every build row is visited.
                        self.levels[depth]
                            .hash
                            .as_mut()
                            .expect("hash level")
                            .start_rows();
                    } else {
                        self.start_probe(scope, storage, txid, work)?;
                    }
                } else {
                    let level = &mut self.levels[depth];
                    if depth > 0 {
                        level.scan.source.rewind(state_arena)?;
                        if let Some(lateral) = &mut level.lateral {
                            lateral.rescan();
                        }
                    }
                    if let RetainedSource::Physical(cursor) = &level.scan.source {
                        cursor
                            .selected_relation()
                            .record_scan(storage, txid, pull.observed_at)?;
                    }
                    if let Some(analysis) = self.analysis.as_mut() {
                        analysis[depth].start();
                    }
                }
                let level = &mut self.levels[depth];
                level.restart = false;
                level.matched = false;
                if let Some(right) = &mut level.right {
                    right.read = 0;
                }
            }
            let (outer, inner) = self.levels.split_at_mut(depth);
            let level = &mut inner[0];
            if level.scan.pending.is_none()
                && matches!(level.join, LevelJoin::Semi | LevelJoin::Anti)
                && level.matched
            {
                // A semi join's row joined, or an anti join's row passed or
                // its NULL row joined: the level ends for the row above.
                level.restart = true;
                if let Some(analysis) = self.analysis.as_mut() {
                    analysis[depth].finish();
                }
                self.depth -= 1;
                self.finish_row(state_arena);
                continue;
            }
            if level.scan.pending.is_none() {
                let _scan = self
                    .analysis
                    .as_ref()
                    .and_then(|levels| levels[depth].read());
                let mark = state_arena.mark();
                // A hash level's entry, which indexes its match flags.
                let mut entry = None;
                let next = match &mut level.hash {
                    Some(table) => if pass == RightPass::Unmatched {
                        table.next_row()
                    } else {
                        table.next_candidate()
                    }
                    .map(|(index, bytes)| {
                        entry = Some(index);
                        state_arena
                            .alloc_slice_copy(bytes)
                            .map(|values| RetainedRow::Saved {
                                rowid: None,
                                version: None,
                                values,
                            })
                            .map_err(|_| arena_full())
                    })
                    .transpose(),
                    None => {
                        if let Some(lateral) = &mut level.lateral {
                            let work_mark = work.mark();
                            let result = Self::with_levels(
                                outer,
                                self.order,
                                scope,
                                work,
                                level.table,
                                |row| lateral.next(&mut level.scan.source, pull, row),
                            );
                            // SAFETY: the correlated projection was encoded in
                            // the retained row arena before returning.
                            unsafe { work.rewind_to(work_mark) };
                            result
                        } else {
                            next_source_row(
                                &mut level.scan.source,
                                storage,
                                pull.sequences,
                                state_arena,
                                pull.scratch.reborrow(),
                                level.scan.decoded_columns,
                            )
                        }
                    }
                };
                let row = match next {
                    Ok(row) => row,
                    Err(error) => {
                        // Failed reads retain navigation state, not front scratch.
                        unsafe { state_arena.rewind_to(mark) };
                        return Err(error);
                    }
                };
                match row {
                    Some(row) => {
                        // Hash rows have already been counted by build_hash;
                        // their physical source is closed after the build.
                        if matches!(&row, RetainedRow::Physical(_))
                            && let RetainedSource::Physical(cursor) = &level.scan.source
                        {
                            cursor.selected_relation().record_tuple(storage, txid)?;
                        }
                        level.scan.pending = Some(PendingRow {
                            row,
                            mark,
                            counted: true,
                            saved: None,
                        });
                        level.checked = false;
                        if let Some(right) = &mut level.right {
                            right.current = entry.unwrap_or(right.read);
                            right.read += 1;
                            if pass != RightPass::Unmatched {
                                right.cover(right.current)?;
                            } else {
                                // Rows no left row reached (none, when the
                                // left item is empty) have no flag.
                                let matched = right
                                    .flags
                                    .as_slice()
                                    .get(right.current)
                                    .copied()
                                    .unwrap_or(0);
                                if matched != 0 {
                                    level.scan.pending = None;
                                    unsafe { state_arena.rewind_to(mark) };
                                    continue;
                                }
                                // The outer levels are NULL: no condition runs.
                                level.checked = true;
                            }
                        }
                    }
                    None if matches!(level.join, LevelJoin::Left | LevelJoin::Anti)
                        && !level.matched
                        && pass != RightPass::Unmatched =>
                    {
                        // No partner: the levels above join a NULL row here.
                        level.matched = true;
                        level.scan.pending = Some(PendingRow {
                            row: RetainedRow::Null,
                            mark,
                            counted: true,
                            saved: None,
                        });
                        level.checked = true;
                    }
                    None => {
                        if let Some(analysis) = self.analysis.as_mut() {
                            analysis[depth].finish();
                        }
                        unsafe { state_arena.rewind_to(mark) };
                        if depth == 0 && pass == RightPass::Joining {
                            // The outer rows are done: the inner level is
                            // read once more, below a NULL outer row.
                            self.right = RightPass::Unmatched;
                            let outer = &mut self.levels[0];
                            outer.scan.pending = Some(PendingRow {
                                row: RetainedRow::Null,
                                mark,
                                counted: true,
                                saved: None,
                            });
                            outer.checked = true;
                            self.depth = 1;
                            self.levels[1].restart = true;
                            continue;
                        }
                        if depth == 0 {
                            return Ok(false);
                        }
                        if pass == RightPass::Unmatched {
                            self.right = RightPass::Done;
                            self.levels[1].restart = true;
                            self.depth = 0;
                            self.finish_row(state_arena);
                            return Ok(false);
                        }
                        // This level is exhausted for the row above it.
                        level.restart = true;
                        self.depth -= 1;
                        self.finish_row(state_arena);
                        continue;
                    }
                }
            }
            if !self.levels[depth].checked {
                let candidate =
                    self.row_candidate(scope, storage, txid, work, pull.params, pull.subqueries)?;
                let level = &mut self.levels[depth];
                if let Some(analysis) = self.analysis.as_mut() {
                    analysis[depth].candidate(candidate, scope, level)?;
                }
                if candidate != Candidate::Included {
                    let pending = level.scan.pending.take().expect("checked join row");
                    unsafe { state_arena.rewind_to(pending.mark) };
                    continue;
                }
                level.checked = true;
                level.matched = true;
                let mut joined_before = false;
                if let Some(right) = &mut level.right {
                    let flag = right
                        .flags
                        .as_mut_slice()
                        .get_mut(right.current)
                        .ok_or_else(|| {
                            sql_err!(sqlstate::INTERNAL_ERROR, "join row count changed")
                        })?;
                    joined_before = *flag != 0;
                    *flag = 1;
                }
                let joins = match level.join {
                    LevelJoin::Inner | LevelJoin::Left | LevelJoin::Semi => true,
                    LevelJoin::RightSemi => !joined_before,
                    LevelJoin::Anti | LevelJoin::RightAnti => false,
                };
                if !joins {
                    let pending = level.scan.pending.take().expect("checked join row");
                    level.checked = false;
                    unsafe { state_arena.rewind_to(pending.mark) };
                    continue;
                }
            }
            if depth + 1 < self.levels.len() {
                join.row();
                self.depth += 1;
                self.levels[self.depth].restart = true;
            }
        }
    }

    /// Builds from tables and literal rows at DECLARE, so a cursor can
    /// check `plan_build_bytes` before returning its first row. Shared
    /// producers run only when the join pulls them.
    pub(super) fn build_hashes(&mut self, pull: &mut Pull<'_, 'a>) -> Result<(), SqlError> {
        for depth in 0..self.levels.len() {
            let level = &self.levels[depth];
            if level.hash.is_some()
                && matches!(
                    level.scan.source,
                    RetainedSource::Physical(_) | RetainedSource::Literals { .. }
                )
            {
                self.build_hash(depth, pull)?;
            }
        }
        Ok(())
    }

    /// Reads level `depth`'s whole source into its hash table once. A wait
    /// keeps the rows inserted so far and the source position.
    fn build_hash(&mut self, depth: usize, pull: &mut Pull<'_, 'a>) -> Result<(), SqlError> {
        let scope = pull.scope;
        let storage = pull.storage;
        let txid = pull.txid;
        let state_arena = pull.state_arena;
        let work = pull.work;
        let level = &mut self.levels[depth];
        let table = level.hash.as_mut().expect("hash level");
        if table.built {
            return Ok(());
        }
        let (hash, scan) = self
            .analysis
            .as_ref()
            .map_or((Node::NONE, Node::NONE), |levels| {
                (levels[depth].hash, levels[depth].scan)
            });
        let _hash = hash.step();
        let _scan = scan.step();
        if !table.started {
            if let RetainedSource::Physical(cursor) = &level.scan.source {
                cursor
                    .selected_relation()
                    .record_scan(storage, txid, pull.observed_at)?;
            }
            table.started = true;
        }
        loop {
            check_timeout()?;
            let mark = state_arena.mark();
            let row = next_source_row(
                &mut level.scan.source,
                storage,
                pull.sequences,
                state_arena,
                pull.scratch.reborrow(),
                level.scan.decoded_columns,
            );
            let row = match row {
                Ok(Some(row)) => row,
                Ok(None) => {
                    unsafe { state_arena.rewind_to(mark) };
                    table.built = true;
                    level.scan.source.close();
                    let tuples = table.entries.len() as u64;
                    hash.rows(tuples);
                    hash.hash_table(instrument::HashTable {
                        tuples,
                        own_bytes: table.rows.len()
                            + core::mem::size_of_val(table.entries.as_slice())
                            + core::mem::size_of_val(table.buckets.as_slice()),
                        ..instrument::HashTable::default()
                    });
                    return Ok(());
                }
                Err(error) => {
                    unsafe { state_arena.rewind_to(mark) };
                    return Err(error);
                }
            };
            let inserted = (|| {
                if let RetainedSource::Physical(cursor) = &level.scan.source {
                    cursor.selected_relation().record_tuple(storage, txid)?;
                }
                let pending = PendingRow {
                    row,
                    mark,
                    counted: true,
                    saved: None,
                };
                let work_mark = work.mark();
                let values = work
                    .alloc_slice_with(scope.row_width(level.table), |_| Datum::Null)
                    .map_err(|_| arena_full());
                let result = values.and_then(|values| {
                    pending.decode_table(scope, level.table, values)?;
                    let width = scope
                        .defs
                        .get(level.table)
                        .expect("build definition")
                        .n_columns;
                    table.insert(storage, txid, &values[..width])
                });
                // SAFETY: the decoded values were consumed by the insert.
                unsafe { work.rewind_to(work_mark) };
                result
            })();
            // SAFETY: the row was copied into the hash table or rejected.
            unsafe { state_arena.rewind_to(mark) };
            inserted?;
            scan.row();
        }
    }

    /// Hashes the rows above the current hash level and starts its bucket
    /// chain; a NULL key matches nothing.
    fn start_probe(
        &mut self,
        scope: &QueryScope<'a>,
        storage: &Storage,
        txid: u32,
        work: &Arena,
    ) -> Result<(), SqlError> {
        let depth = self.depth;
        let probe_table = self.levels[0].table;
        let mark = work.mark();
        let table = self.levels[depth].hash.as_ref().expect("hash level");
        let probe = self.with_row(scope, work, depth, |row| {
            table.hash(
                storage,
                txid,
                row.table_values(probe_table).expect("probe row is bound"),
                false,
            )
        });
        // SAFETY: the probe's decoded values were dropped with the row.
        unsafe { work.rewind_to(mark) };
        let probe = probe?;
        let table = self.levels[depth].hash.as_mut().expect("hash level");
        match probe {
            Some(hash) => {
                table.probe = hash;
                table.next = table.buckets.as_slice()[(hash as usize) & (table.buckets.len() - 1)];
            }
            None => table.next = NO_ENTRY,
        }
        Ok(())
    }

    /// Evaluates the ON condition and pushed-down conjuncts of the deepest
    /// row read so far against the rows above it.
    fn row_candidate(
        &self,
        scope: &QueryScope<'a>,
        storage: &Storage,
        txid: u32,
        work: &Arena,
        params: &[Datum<'_>],
        subqueries: Option<&crate::sql::eval::SubqueryValues<'_, '_>>,
    ) -> Result<Candidate, SqlError> {
        let level = &self.levels[self.depth];
        if level.on.is_none() && level.pushdown.is_empty() && level.hash.is_none() {
            return Ok(Candidate::Included);
        }
        let mark = work.mark();
        let result = self.with_row(scope, work, self.depth + 1, |row| {
            if let Some(table) = &level.hash {
                // A bucket holds colliding hashes too: compare the keys.
                let probe = row
                    .table_values(self.levels[0].table)
                    .expect("probe row is bound");
                let build = row.table_values(level.table).expect("build row is bound");
                for (index, &(probe_column, build_column)) in
                    table.shape.keys[..table.shape.count].iter().enumerate()
                {
                    if !crate::sql::eval::compare_datums_collated(
                        storage,
                        txid,
                        table.shape.collations[index],
                        &build[build_column],
                        &probe[probe_column],
                    )?
                    .is_eq()
                    {
                        return Ok(Candidate::JoinFiltered);
                    }
                }
            }
            let catalog = storage_catalog(storage, work, txid);
            let hooks = EvalHooks {
                catalog: Some(&catalog),
                subs: subqueries,
                ..crate::sql::eval::NO_HOOKS
            };
            if let Some(on) = level.on {
                match eval_full(on, work, params, row, &hooks)? {
                    Datum::Bool(true) => {}
                    Datum::Bool(false) | Datum::Null => return Ok(Candidate::JoinFiltered),
                    _ => {
                        return Err(sql_err!(
                            sqlstate::DATATYPE_MISMATCH,
                            "argument of JOIN/ON must be type boolean"
                        ));
                    }
                }
            }
            for conjunct in level.pushdown {
                if !crate::sql::query::plan::conjunct_passes(conjunct, work, params, row, &hooks)? {
                    return Ok(
                        if self.analysis.is_none()
                            || super::plan::expr_tables(conjunct, scope).is_some_and(|mask| {
                                1u64.checked_shl(level.table as u32) == Some(mask)
                            })
                        {
                            Candidate::ScanFiltered
                        } else {
                            Candidate::Filtered
                        },
                    );
                }
            }
            Ok(Candidate::Included)
        });
        // SAFETY: evaluation values were dropped with the row above.
        unsafe { work.rewind_to(mark) };
        result
    }

    /// Decodes the rows of the first `count` levels into `work` and passes
    /// them as one joined row.
    pub(super) fn with_row<'work, R>(
        &'work self,
        scope: &'work QueryScope<'a>,
        work: &'work Arena,
        count: usize,
        each: impl FnOnce(&scan::JoinRow<'_, 'work, '_>) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        Self::with_levels(
            &self.levels[..count],
            self.order,
            scope,
            work,
            scope.n,
            each,
        )
    }

    fn with_levels<'work, R>(
        levels: &'work [JoinLevel<'a>],
        order: &'a [usize],
        scope: &'work QueryScope<'a>,
        work: &'work Arena,
        visible: usize,
        each: impl FnOnce(&scan::JoinRow<'_, 'work, '_>) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        let bound = work
            .alloc_slice_with(scope.n, |_| None::<scan::BoundRow<'work>>)
            .map_err(|_| arena_full())?;
        let rowids = work
            .alloc_slice_with(scope.n, |_| None::<u64>)
            .map_err(|_| arena_full())?;
        for level in levels {
            let pending = level.scan.pending.as_ref().ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "retained join level has no current row"
                )
            })?;
            let rowid = match &pending.row {
                RetainedRow::Null => continue,
                RetainedRow::Physical(row) => Some(row.rowid),
                RetainedRow::Saved { rowid, .. } => *rowid,
                _ => None,
            };
            let values = work
                .alloc_slice_with(scope.row_width(level.table), |_| Datum::Null)
                .map_err(|_| arena_full())?;
            pending.decode_table(scope, level.table, values)?;
            bound[level.table] = Some(scan::BoundRow::Values { values });
            rowids[level.table] = rowid;
        }
        each(&scan::JoinRow {
            scope,
            values: scan::JoinRowValues::Bound {
                bound,
                order,
                count: levels.len(),
                buffers: &[],
                buffer_offsets: &[],
            },
            rowids,
            visible,
            arena: work,
        })
    }
}
