//! A hash index over the key images of uncommitted row versions.
//!
//! A unique or foreign-key check must see every pending image of its table
//! that might hold the key. This index answers "which pending rows might
//! hold this key" by hash, so a check reads only those rows instead of every
//! pending row: a bulk insert of N rows checks in O(N), not O(N²).
//!
//! A registration names one probed key: a table slot and either its physical
//! key columns or an evaluated key. An evaluated key
//! is a unique index's key, its expressions evaluated, or the equality
//! elements of an exclusion constraint; a row outside the index's or the
//! constraint's predicate, or whose key a NULL keeps distinct, has no entry.
//! A pending row version with an image,
//! published while a registration of its table is maintained, owns one entry
//! for it holding the hash of that version's key. Releasing the version
//! (commit, rollback, savepoint rollback, table removal) removes its entries,
//! under the same row-version ownership as the version itself. Callers
//! re-verify every candidate against the row's bytes: a shared hash or an
//! older version's entry is only a false positive. A reader of newest images
//! ([`Storage::for_each_pending_key_change`]) skips rows whose newest
//! version holds no entry with the hash.
//!
//! A registration is complete when every row's newest pending image has its
//! entry. The first probe of a key creates the registration and completes it
//! from the table's pending rows, as a whole-table check did; later writes
//! maintain it. Undoing a write can expose an older image published before
//! the registration existed; the registration then builds again. Entries and
//! registrations are reserved at startup. Exhausting either is a named error.

use core::fmt;
use core::ops::ControlFlow;

use super::row_images::RowVersionIdentity;
use super::row_versions::RowVersionState;
use super::{ColType, MAX_COLUMNS, MAX_INDEX_COLS, RowHome, Storage, row_ownership, rowenc};
use crate::mem::budget::{Budget, BudgetError};
use crate::mem::fixed_vec::{FixedVec, Zeroable};
use crate::mem::lease_pool::MutableSlice;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql::types::Datum;
use crate::sql_err;

#[cfg(test)]
thread_local! {
    /// Pending row images the worker's key probes and builds read.
    pub(crate) static PENDING_KEY_ROWS_READ: core::cell::Cell<u64> =
        const { core::cell::Cell::new(0) };
}

fn count_row_read() {
    #[cfg(test)]
    PENDING_KEY_ROWS_READ.with(|read| read.set(read.get() + 1));
}

/// One probed key of one table, in that table's physical column positions,
/// or an evaluated key. Collations need no part: equal keys are equal bytes
/// under every collation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PendingKeySignature {
    table: usize,
    len: usize,
    columns: [u16; MAX_INDEX_COLS],
    evaluated: Option<EvaluatedKey>,
}

/// A key [`Storage::evaluated_key_hash`] evaluates from a row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EvaluatedKey {
    /// The key of the unique index created at this time.
    Index(u64),
    /// The equality elements of the named exclusion constraint.
    Exclusion(super::SqlName),
}

impl PendingKeySignature {
    pub(crate) fn new(table: usize, columns: &[u16]) -> Result<Self, SqlError> {
        if columns.len() > MAX_INDEX_COLS {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "pending key signature has {} columns",
                columns.len()
            ));
        }
        let mut signature = Self {
            table,
            len: columns.len(),
            columns: [0; MAX_INDEX_COLS],
            evaluated: None,
        };
        signature.columns[..columns.len()].copy_from_slice(columns);
        Ok(signature)
    }

    /// The evaluated key `key` of `table`.
    pub(crate) fn evaluated(table: usize, key: EvaluatedKey) -> Self {
        Self {
            table,
            len: 0,
            columns: [0; MAX_INDEX_COLS],
            evaluated: Some(key),
        }
    }

    pub(super) fn table(&self) -> usize {
        self.table
    }

    pub(super) fn columns(&self) -> &[u16] {
        &self.columns[..self.len]
    }
}

/// Node and bucket links store `index + 1`; zero is "none", so the arrays
/// start as the allocator's zero pages and are never written at startup.
#[derive(Clone, Copy)]
struct KeyNode {
    hash: u64,
    rowid: u64,
    registration: u32,
    previous: u32,
    next: u32,
    /// The next entry owned by the same row version.
    version_next: u32,
}

// SAFETY: every field is an integer, so all-zero bytes are a valid node.
unsafe impl Zeroable for KeyNode {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RegistrationState {
    Free,
    /// Writers already maintain it; a probe must still give the newest
    /// images published before then their entries.
    Building,
    Complete,
    /// A writer could not hash this key (its table shape no longer has the
    /// key's columns). No probe uses it; it is freed with its last entry.
    Retired,
}

#[derive(Clone, Copy)]
struct Registration {
    state: RegistrationState,
    signature: PendingKeySignature,
    entries: usize,
    /// Advances each time the registration must build again, so a build
    /// that started earlier cannot complete it.
    generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingKeySetupError {
    Budget(BudgetError),
    CapacityOverflow,
}

impl From<BudgetError> for PendingKeySetupError {
    fn from(error: BudgetError) -> Self {
        Self::Budget(error)
    }
}

impl fmt::Display for PendingKeySetupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Budget(error) => error.fmt(formatter),
            Self::CapacityOverflow => formatter.write_str(
                "txn_rows and the transaction limits exceed the pending key index layout",
            ),
        }
    }
}

impl std::error::Error for PendingKeySetupError {}

/// Whether a registration's existing pending rows still need entries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum PendingKeyRegistration {
    Building { id: u32, generation: u64 },
    Complete(u32),
}

pub(super) struct PendingKeyIndex {
    buckets: FixedVec<u32>,
    mask: usize,
    nodes: FixedVec<KeyNode>,
    /// Nodes below this index have been used at least once.
    unused: usize,
    /// Released nodes, linked through `next`.
    free: u32,
    len: usize,
    registrations: FixedVec<Registration>,
    /// Advances whenever the set of maintained registrations changes, so a
    /// write prepared against an older set is prepared again.
    epoch: u64,
}

fn link(index: usize) -> u32 {
    (index + 1) as u32
}

fn unlink(link: u32) -> Option<usize> {
    (link != 0).then(|| link as usize - 1)
}

impl PendingKeyIndex {
    fn bucket_count(entries: usize) -> Option<usize> {
        entries
            .checked_next_power_of_two()
            .map(|count| count.max(8))
    }

    /// Bytes `new` draws, or `usize::MAX` when the layout is unrepresentable.
    pub(super) fn budget_bytes(entries: usize, registrations: usize) -> usize {
        Self::checked_budget_bytes(entries, registrations).unwrap_or(usize::MAX)
    }

    fn checked_budget_bytes(entries: usize, registrations: usize) -> Option<usize> {
        if entries >= u32::MAX as usize || registrations >= u32::MAX as usize {
            return None;
        }
        Self::bucket_count(entries)?
            .checked_mul(size_of::<u32>())?
            .checked_add(entries.checked_mul(size_of::<KeyNode>())?)?
            .checked_add(registrations.checked_mul(size_of::<Registration>())?)
    }

    pub(super) fn new(
        budget: &mut Budget,
        entries: usize,
        registrations: usize,
    ) -> Result<Self, PendingKeySetupError> {
        Self::checked_budget_bytes(entries, registrations)
            .ok_or(PendingKeySetupError::CapacityOverflow)?;
        let buckets = Self::bucket_count(entries).ok_or(PendingKeySetupError::CapacityOverflow)?;
        let mut owned = FixedVec::new(budget, "pending key registrations", registrations)?;
        for _ in 0..registrations {
            owned
                .push(Registration {
                    state: RegistrationState::Free,
                    signature: PendingKeySignature {
                        table: 0,
                        len: 0,
                        columns: [0; MAX_INDEX_COLS],
                        evaluated: None,
                    },
                    entries: 0,
                    generation: 0,
                })
                .expect("registration capacity was reserved");
        }
        Ok(Self {
            buckets: FixedVec::zeroed(budget, "pending key buckets", buckets)?,
            mask: buckets - 1,
            nodes: FixedVec::zeroed(budget, "pending key entries", entries)?,
            unused: 0,
            free: 0,
            len: 0,
            registrations: owned,
            epoch: 0,
        })
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn available(&self) -> usize {
        self.nodes.len() - self.len
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn full(&self, needed: usize) -> SqlError {
        sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "pending key index is full ({} entries, {} needed); raise txn_rows",
            self.nodes.len(),
            needed
        )
    }

    fn home(&self, registration: u32, hash: u64) -> usize {
        let mixed = hash ^ u64::from(registration).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (mixed as usize) & self.mask
    }

    fn maintained(state: RegistrationState) -> bool {
        matches!(
            state,
            RegistrationState::Building | RegistrationState::Complete
        )
    }

    /// Visits every registration a write to `table` must maintain.
    pub(super) fn for_each_maintained(
        &self,
        table: usize,
        mut visit: impl FnMut(u32, &PendingKeySignature),
    ) {
        for (id, registration) in self.registrations.iter().enumerate() {
            if Self::maintained(registration.state) && registration.signature.table == table {
                visit(id as u32, &registration.signature);
            }
        }
    }

    pub(super) fn maintained_count(&self, table: usize) -> usize {
        let mut count = 0;
        self.for_each_maintained(table, |_, _| count += 1);
        count
    }

    pub(super) fn lookup(&self, signature: &PendingKeySignature) -> Option<PendingKeyRegistration> {
        self.registrations
            .iter()
            .enumerate()
            .find_map(|(id, registration)| {
                if registration.signature != *signature {
                    return None;
                }
                match registration.state {
                    RegistrationState::Building => Some(PendingKeyRegistration::Building {
                        id: id as u32,
                        generation: registration.generation,
                    }),
                    RegistrationState::Complete => {
                        Some(PendingKeyRegistration::Complete(id as u32))
                    }
                    RegistrationState::Free | RegistrationState::Retired => None,
                }
            })
    }

    /// Starts maintaining `signature`: every later write to its table adds
    /// entries for it, and the caller builds the entries of earlier images.
    /// A free slot is used first, then a registration holding no entries.
    pub(super) fn register(
        &mut self,
        signature: PendingKeySignature,
    ) -> Result<(u32, u64), SqlError> {
        let position = self
            .registrations
            .iter()
            .position(|registration| registration.state == RegistrationState::Free)
            .or_else(|| {
                self.registrations
                    .iter()
                    .position(|registration| registration.entries == 0)
            })
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "pending key index has no free key registration ({}); raise max_value_indexes",
                    self.registrations.len()
                )
            })?;
        let generation = self.registrations[position].generation + 1;
        self.registrations[position] = Registration {
            state: RegistrationState::Building,
            signature,
            entries: 0,
            generation,
        };
        self.epoch += 1;
        Ok((position as u32, generation))
    }

    /// Whether registration `id` still maintains `signature`.
    pub(super) fn maintains(&self, id: u32, signature: &PendingKeySignature) -> bool {
        let registration = &self.registrations[id as usize];
        Self::maintained(registration.state) && registration.signature == *signature
    }

    /// Completes a build that started at `generation`, unless the
    /// registration had to build again or changed meanwhile.
    pub(super) fn complete(
        &mut self,
        id: u32,
        signature: &PendingKeySignature,
        generation: u64,
    ) -> bool {
        let registration = &mut self.registrations[id as usize];
        if registration.state != RegistrationState::Building
            || registration.signature != *signature
            || registration.generation != generation
        {
            return false;
        }
        registration.state = RegistrationState::Complete;
        true
    }

    /// A row of `table` now shows an older image, owning the entries that
    /// start at `head`. A registration lacking that image's entry builds again.
    pub(super) fn expose(&mut self, table: usize, head: u32) {
        for id in 0..self.registrations.len() {
            let registration = self.registrations[id];
            if Self::maintained(registration.state)
                && registration.signature.table == table
                && !self.version_has(head, id as u32)
            {
                let registration = &mut self.registrations[id];
                registration.state = RegistrationState::Building;
                registration.generation += 1;
            }
        }
    }

    /// Stops maintaining a registration a writer cannot hash.
    pub(super) fn retire(&mut self, id: u32) {
        let registration = &mut self.registrations[id as usize];
        if !Self::maintained(registration.state) {
            return;
        }
        registration.state = if registration.entries == 0 {
            RegistrationState::Free
        } else {
            RegistrationState::Retired
        };
        self.epoch += 1;
    }

    /// Whether the version whose entries start at `head` has one for `id`.
    pub(super) fn version_has(&self, head: u32, id: u32) -> bool {
        let mut cursor = head;
        while let Some(index) = unlink(cursor) {
            let node = &self.nodes[index];
            if node.registration == id {
                return true;
            }
            cursor = node.version_next;
        }
        false
    }

    /// Whether the version whose entries start at `head` holds `hash` for
    /// registration `id`.
    pub(super) fn version_holds(&self, head: u32, id: u32, hash: u64) -> bool {
        let mut cursor = head;
        while let Some(index) = unlink(cursor) {
            let node = &self.nodes[index];
            if node.registration == id && node.hash == hash {
                return true;
            }
            cursor = node.version_next;
        }
        false
    }

    /// The entry a version whose entries start at `head` holds for the
    /// complete registration `id`: `None` unless `id` is complete, when a
    /// newest image without an entry holds no key.
    fn complete_version_hash(&self, head: u32, id: u32) -> Option<KeyHash> {
        if self.registrations[id as usize].state != RegistrationState::Complete {
            return None;
        }
        let mut cursor = head;
        while let Some(index) = unlink(cursor) {
            let node = &self.nodes[index];
            if node.registration == id {
                return Some(KeyHash::Entry(node.hash));
            }
            cursor = node.version_next;
        }
        Some(KeyHash::Absent)
    }

    /// Adds `rowid`'s key hash for registration `id` to the version whose
    /// entries start at `head`.
    pub(super) fn insert(
        &mut self,
        head: &mut u32,
        id: u32,
        hash: u64,
        rowid: u64,
    ) -> Result<(), SqlError> {
        let index = if let Some(index) = unlink(self.free) {
            self.free = self.nodes[index].next;
            index
        } else if self.unused < self.nodes.len() {
            self.unused += 1;
            self.unused - 1
        } else {
            return Err(self.full(1));
        };
        let bucket = self.home(id, hash);
        let first = self.buckets[bucket];
        self.nodes[index] = KeyNode {
            hash,
            rowid,
            registration: id,
            previous: 0,
            next: first,
            version_next: *head,
        };
        if let Some(next) = unlink(first) {
            self.nodes[next].previous = link(index);
        }
        self.buckets[bucket] = link(index);
        *head = link(index);
        self.len += 1;
        self.registrations[id as usize].entries += 1;
        Ok(())
    }

    /// Removes every entry of the version whose entries start at `head`.
    pub(super) fn release(&mut self, head: u32) {
        let mut cursor = head;
        while let Some(index) = unlink(cursor) {
            let node = self.nodes[index];
            match unlink(node.previous) {
                Some(previous) => self.nodes[previous].next = node.next,
                None => {
                    let bucket = self.home(node.registration, node.hash);
                    self.buckets[bucket] = node.next;
                }
            }
            if let Some(next) = unlink(node.next) {
                self.nodes[next].previous = node.previous;
            }
            let registration = &mut self.registrations[node.registration as usize];
            registration.entries -= 1;
            if registration.entries == 0 && registration.state == RegistrationState::Retired {
                registration.state = RegistrationState::Free;
            }
            self.nodes[index].next = self.free;
            self.free = link(index);
            self.len -= 1;
            cursor = node.version_next;
        }
    }

    /// Visits the row of every entry of registration `id` with `hash`. A row
    /// appears once for each of its versions holding that hash.
    pub(super) fn probe(&self, id: u32, hash: u64, mut visit: impl FnMut(u64)) {
        let mut cursor = self.buckets[self.home(id, hash)];
        while let Some(index) = unlink(cursor) {
            let node = &self.nodes[index];
            if node.registration == id && node.hash == hash {
                visit(node.rowid);
            }
            cursor = node.next;
        }
    }
}

/// A pending image's key for one registration.
#[derive(Clone, Copy)]
enum KeyHash {
    /// The image's entry holds this hash.
    Entry(u64),
    /// The image is outside a partial index: it holds no key.
    Absent,
    /// The writer's table shape lacks the key: the registration retires.
    Unrepresentable,
}

#[derive(Clone, Copy)]
struct PreparedKey {
    registration: u32,
    signature: PendingKeySignature,
    hash: KeyHash,
    /// The entry of the row's preceding pending image, for an evaluated key
    /// a table rewrite may keep.
    preceding: Option<KeyHash>,
}

/// A table rewrite's image of `rowid`, which keeps the values of
/// `kept_values` (the rewritten definition's ordinals) from the row's
/// preceding pending image.
#[derive(Clone, Copy)]
pub(super) struct RewrittenKeys {
    pub(super) rowid: u64,
    pub(super) kept_values: super::ColumnSet,
}

/// One pending image's key hashes for the registrations maintained when it
/// was prepared. Publication retries the write if that set changed since.
pub(super) struct PreparedPendingKeys {
    epoch: u64,
    keys: Option<MutableSlice<PreparedKey>>,
}

impl PreparedPendingKeys {
    fn keys(&self) -> &[PreparedKey] {
        self.keys.as_ref().map_or(&[], |keys| keys.as_slice())
    }

    /// Whether the maintained registrations changed after preparation.
    pub(super) fn stale(&self, versions: &RowVersionState) -> bool {
        versions.pending_keys.epoch() != self.epoch
    }

    /// Fails before publication when the entries cannot be stored.
    pub(super) fn admit(&self, versions: &RowVersionState) -> Result<(), SqlError> {
        let needed = self
            .keys()
            .iter()
            .filter(|key| matches!(key.hash, KeyHash::Entry(_)))
            .count();
        if versions.pending_keys.available() < needed {
            return Err(versions.pending_keys.full(needed));
        }
        Ok(())
    }

    /// Gives the version just pushed into `slot` its entries.
    pub(super) fn publish(&self, versions: &mut RowVersionState, slot: usize, rowid: u64) {
        let RowVersionState {
            pending_row_versions,
            pending_keys,
            ..
        } = versions;
        for key in self.keys() {
            match key.hash {
                KeyHash::Entry(hash) => pending_keys
                    .insert(
                        &mut pending_row_versions[slot].keys,
                        key.registration,
                        hash,
                        rowid,
                    )
                    .expect("pending key entries were admitted before publication"),
                KeyHash::Absent => {}
                KeyHash::Unrepresentable => pending_keys.retire(key.registration),
            }
        }
    }
}

/// Hashes `signature`'s key in a decoded physical row of the table's current
/// shape.
fn signature_hash(
    storage: &Storage,
    transaction: u32,
    signature: &PendingKeySignature,
    values: &[Datum],
) -> Result<KeyHash, SqlError> {
    if let Some(key) = signature.evaluated {
        return Ok(
            match storage.evaluated_key_hash(signature.table, transaction, key, values)? {
                Some(Some(hash)) => KeyHash::Entry(hash),
                Some(None) => KeyHash::Absent,
                None => KeyHash::Unrepresentable,
            },
        );
    }
    if signature
        .columns()
        .iter()
        .any(|&column| usize::from(column) >= values.len())
    {
        return Ok(KeyHash::Unrepresentable);
    }
    crate::sql::eval::hash_key_catalog(storage, transaction, values, signature.columns())
        .map(KeyHash::Entry)
}

impl Storage {
    /// `values`' entry under `key`, an evaluated key of `table`, as the
    /// writer's `transaction` sees the table: `Some(None)` when the row holds
    /// no entry, `None` when the table's shape no longer has that key.
    fn evaluated_key_hash(
        &self,
        table: usize,
        transaction: u32,
        key: EvaluatedKey,
        values: &[Datum],
    ) -> Result<Option<Option<u64>>, SqlError> {
        let selection =
            super::key_preparation::ValueKeyPreparation::capture(self, table, transaction)?;
        let definition = selection.definition();
        if values.len() != definition.n_columns {
            return Ok(None);
        }
        let arena = self
            .index_arena
            .local()
            .lock()
            .expect("index expression arena lock poisoned");
        let mark = arena.mark();
        let result = match key {
            EvaluatedKey::Index(created_at) => match selection.find_index(self, created_at)? {
                Some(index) => crate::sql::exec::constraints::unique_index_entry_hash(
                    self,
                    transaction,
                    definition,
                    &index,
                    values,
                    &arena,
                )
                .map(Some),
                None => Ok(None),
            },
            EvaluatedKey::Exclusion(name) => {
                match definition
                    .exclusions()
                    .iter()
                    .find(|exclusion| exclusion.name == name)
                {
                    Some(exclusion) => crate::sql::exec::constraints::exclusion_entry_hash(
                        self,
                        transaction,
                        definition,
                        exclusion,
                        values,
                        &arena,
                    )
                    .map(Some),
                    None => Ok(None),
                }
            }
        };
        // SAFETY: only the hash leaves; every evaluated value was allocated
        // above this mark.
        unsafe { arena.rewind_to(mark) };
        result
    }

    /// The columns, as `transaction` sees `table`, that `key`'s entry reads:
    /// its columns, its expressions' and its predicate's; `None` when the
    /// table's shape no longer has that key.
    fn evaluated_key_columns(
        &self,
        table: usize,
        transaction: u32,
        key: EvaluatedKey,
    ) -> Result<Option<super::ColumnSet>, SqlError> {
        let selection =
            super::key_preparation::ValueKeyPreparation::capture(self, table, transaction)?;
        let definition = selection.definition();
        let arena = self
            .index_arena
            .local()
            .lock()
            .expect("index expression arena lock poisoned");
        let mark = arena.mark();
        let reads = |text: &str| -> Result<super::ColumnSet, SqlError> {
            let expression = crate::sql::parser::parse_expr(text, &arena)?;
            crate::sql::exec::check_referenced_columns(expression, definition)
        };
        let result = (|| {
            let mut columns = super::ColumnSet::EMPTY;
            match key {
                EvaluatedKey::Index(created_at) => {
                    let Some(index) = selection.find_index(self, created_at)? else {
                        return Ok(None);
                    };
                    for (position, expression) in
                        index.expressions[..index.n_cols].iter().enumerate()
                    {
                        match expression {
                            Some(source) => columns |= reads(source.as_str())?,
                            None => columns.insert(usize::from(index.columns[position])),
                        }
                    }
                    if let Some(source) = index.predicate {
                        columns |= reads(source.as_str())?;
                    }
                }
                EvaluatedKey::Exclusion(name) => {
                    let Some(exclusion) = definition
                        .exclusions()
                        .iter()
                        .find(|exclusion| exclusion.name == name)
                    else {
                        return Ok(None);
                    };
                    for element in exclusion.elements() {
                        match element {
                            super::ExclusionElement::Column(column) => {
                                columns.insert(usize::from(column));
                            }
                            super::ExclusionElement::Expression(text) => columns |= reads(text)?,
                        }
                    }
                    if let Some(predicate) = exclusion.predicate {
                        columns |= reads(predicate.as_str())?;
                    }
                }
            }
            Ok(Some(columns))
        })();
        // SAFETY: only the column set leaves; parsed expressions were
        // allocated above this mark.
        unsafe { arena.rewind_to(mark) };
        result
    }

    /// Hashes a pending image for every key registration of its table. A
    /// deletion has no key and needs no entries.
    pub(super) fn prepare_pending_keys(
        &self,
        table: usize,
        transaction: u32,
        image: Option<&super::row_heap::HeapRowRead>,
        schema: &[ColType],
        rewritten: Option<RewrittenKeys>,
    ) -> Result<PreparedPendingKeys, SqlError> {
        // A rewrite keeps the row's preceding pending image's entries of the
        // evaluated keys over kept columns: PostgreSQL computes no key when
        // it does not rewrite the table, and pos3ql's rewrite keeps the
        // values those keys read.
        let preceding_head = rewritten.and_then(|rewritten| {
            let (versions, rows) = row_ownership::acquire(|| {
                Ok((
                    self.row_versions.try_read_for_batch()?,
                    self.tables[table].rows.try_read_for_batch()?,
                ))
            });
            rows.get(&rewritten.rowid)
                .and_then(|state| state.pending.tail)
                .filter(|&slot| versions.pending_row_versions[slot].change.txid == transaction)
                .map(|slot| versions.pending_row_versions[slot].keys)
        });
        loop {
            let (epoch, count) = {
                let versions = row_ownership::acquire(|| self.row_versions.try_read_for_batch());
                let count = if image.is_some() {
                    versions.pending_keys.maintained_count(table)
                } else {
                    0
                };
                (versions.pending_keys.epoch(), count)
            };
            let Some(image) = image.filter(|_| count != 0) else {
                return Ok(PreparedPendingKeys { epoch, keys: None });
            };
            let mut keys = self
                .metadata_pool
                .lease::<PreparedKey>(count)
                .map_err(|error| sql_err!(sqlstate::PROGRAM_LIMIT_EXCEEDED, "{}", error))?;
            {
                let versions = row_ownership::acquire(|| self.row_versions.try_read_for_batch());
                if versions.pending_keys.epoch() != epoch {
                    continue;
                }
                versions
                    .pending_keys
                    .for_each_maintained(table, |registration, signature| {
                        let preceding = preceding_head
                            .filter(|_| signature.evaluated.is_some())
                            .and_then(|head| {
                                versions
                                    .pending_keys
                                    .complete_version_hash(head, registration)
                            });
                        keys.push_reserved(PreparedKey {
                            registration,
                            signature: *signature,
                            hash: KeyHash::Absent,
                            preceding,
                        })
                        .expect("registration count was reserved under the same epoch");
                    });
            }
            let mut values = [Datum::Null; MAX_COLUMNS];
            rowenc::decode(image, schema, &mut values[..schema.len()])?;
            for key in keys.as_mut_slice() {
                key.hash = match (key.preceding, key.signature.evaluated, rewritten) {
                    (Some(preceding), Some(evaluated), Some(rewritten))
                        if self
                            .evaluated_key_columns(table, transaction, evaluated)?
                            .is_some_and(|columns| columns.is_subset_of(rewritten.kept_values)) =>
                    {
                        preceding
                    }
                    _ => {
                        signature_hash(self, transaction, &key.signature, &values[..schema.len()])?
                    }
                };
            }
            return Ok(PreparedPendingKeys {
                epoch,
                keys: Some(keys),
            });
        }
    }

    /// Whether the newest pending version of `rowid` holds an entry with
    /// `hash` for `signature`. A registration no longer maintained (a writer
    /// retired it meanwhile) cannot tell, so every row counts.
    pub(super) fn newest_pending_holds_key(
        &self,
        signature: &PendingKeySignature,
        rowid: u64,
        hash: u64,
    ) -> bool {
        let (versions, rows) = row_ownership::acquire(|| {
            Ok((
                self.row_versions.try_read_for_batch()?,
                self.tables[signature.table].rows.try_read_for_batch()?,
            ))
        });
        let Some(PendingKeyRegistration::Complete(id)) = versions.pending_keys.lookup(signature)
        else {
            return true;
        };
        let Some(slot) = rows.get(&rowid).and_then(|state| state.pending.tail) else {
            return false;
        };
        versions
            .pending_keys
            .version_holds(versions.pending_row_versions[slot].keys, id, hash)
    }

    /// Visits, once each and in rowid order, every row with a pending version
    /// whose `signature` key hashes to `hash`, including every row whose
    /// newest pending image does. The first probe of a key builds its
    /// registration from the table's pending rows. Callers verify each row.
    pub(crate) fn for_each_pending_key_row(
        &self,
        signature: &PendingKeySignature,
        transaction: u32,
        hash: u64,
        each: &mut dyn FnMut(u64) -> Result<ControlFlow<()>, SqlError>,
    ) -> Result<(), SqlError> {
        let rowids = loop {
            {
                let versions = row_ownership::acquire(|| self.row_versions.try_read_for_batch());
                if let Some(PendingKeyRegistration::Complete(id)) =
                    versions.pending_keys.lookup(signature)
                {
                    break self.row_walks.retain_pending_key_probe(
                        &versions.pending_keys,
                        id,
                        hash,
                    )?;
                }
            }
            let (id, generation) = {
                let mut versions =
                    row_ownership::acquire(|| self.row_versions.try_write_for_batch());
                match versions.pending_keys.lookup(signature) {
                    Some(PendingKeyRegistration::Complete(_)) => continue,
                    Some(PendingKeyRegistration::Building { id, generation }) => (id, generation),
                    None => versions.pending_keys.register(*signature)?,
                }
            };
            if self.build_pending_keys(signature, id, transaction)? {
                let mut versions =
                    row_ownership::acquire(|| self.row_versions.try_write_for_batch());
                versions.pending_keys.complete(id, signature, generation);
            }
        };
        let mut previous = None;
        for rowid in rowids.iter() {
            if previous == Some(rowid) {
                continue;
            }
            previous = Some(rowid);
            count_row_read();
            if each(rowid)?.is_break() {
                break;
            }
        }
        Ok(())
    }

    /// Gives every row's newest pending image published before registration
    /// `id` existed its entry, as a whole-table check reads those images.
    /// Images published since already have one. Returns false when the
    /// registration stopped maintaining `signature` meanwhile.
    fn build_pending_keys(
        &self,
        signature: &PendingKeySignature,
        id: u32,
        transaction: u32,
    ) -> Result<bool, SqlError> {
        let table = signature.table();
        let mut schema = [ColType::Bool; MAX_COLUMNS];
        let columns = self.table_def(table, transaction).schema(&mut schema);
        let (target, rowids) = self.retain_metadata_walk_rows(table)?;
        for rowid in rowids.iter() {
            let Some(row) = self.capture_resident_row_metadata(target, rowid)? else {
                continue;
            };
            let (Some(change), Some(identity)) = (row.pending_last(), row.pending_head_identity())
            else {
                continue;
            };
            let Some(location) = change.loc else {
                continue;
            };
            let image = row
                .pin_owned(
                    table,
                    rowid,
                    Some((
                        RowVersionIdentity::Pending(identity),
                        Some(RowHome::Heap(location)),
                    )),
                )?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "pending row version has no retained image"
                    )
                })?;
            drop(row);
            count_row_read();
            let hash = self.with_row_bytes(table, rowid, image, |bytes| {
                let mut values = [Datum::Null; MAX_COLUMNS];
                rowenc::decode(bytes, &schema[..columns], &mut values[..columns])?;
                signature_hash(self, transaction, signature, &values[..columns])
            })?;
            let hash = match hash {
                KeyHash::Entry(hash) => hash,
                KeyHash::Absent => continue,
                KeyHash::Unrepresentable => {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "probed key is outside the table's row shape"
                    ));
                }
            };
            let (mut versions, rows) = row_ownership::acquire(|| {
                Ok((
                    self.row_versions.try_write_for_batch()?,
                    self.tables[table].rows.try_read_for_batch()?,
                ))
            });
            if !versions.pending_keys.maintains(id, signature) {
                return Ok(false);
            }
            let Some(state) = rows.get(&rowid) else {
                continue;
            };
            let RowVersionState {
                pending_row_versions,
                pending_keys,
                ..
            } = &mut *versions;
            // A newer image has its entry already. An undo that exposed an
            // older image without one made the registration build again.
            let mut slot = state.pending.tail;
            while let Some(index) = slot {
                let version = &mut pending_row_versions[index];
                if version.identity == identity {
                    if !pending_keys.version_has(version.keys, id) {
                        pending_keys.insert(&mut version.keys, id, hash, rowid)?;
                    }
                    break;
                }
                slot = version.previous;
            }
        }
        Ok(true)
    }
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;

    fn signature(table: usize, column: u16) -> PendingKeySignature {
        PendingKeySignature::new(table, &[column]).unwrap()
    }

    /// The probed rows, sorted, gathered without allocating.
    fn rows(index: &PendingKeyIndex, id: u32, hash: u64) -> Vec<u64> {
        let mut found = [0u64; 64];
        let mut count = 0;
        crate::mem::guard::forbid_alloc(|| {
            index.probe(id, hash, |rowid| {
                found[count] = rowid;
                count += 1;
            })
        });
        let mut found = found[..count].to_vec();
        found.sort_unstable();
        found
    }

    #[test]
    fn version_entries_follow_their_versions_and_capacity_is_named() {
        let mut budget = Budget::new(PendingKeyIndex::budget_bytes(4, 2));
        let mut index = PendingKeyIndex::new(&mut budget, 4, 2).unwrap();
        assert_eq!(budget.remaining(), 0);
        let (id, generation) = index.register(signature(3, 0)).unwrap();
        assert_eq!(
            index.lookup(&signature(3, 0)),
            Some(PendingKeyRegistration::Building { id, generation })
        );
        assert!(!index.complete(id, &signature(3, 0), generation + 1));
        assert!(index.complete(id, &signature(3, 0), generation));
        assert_eq!(
            index.lookup(&signature(3, 0)),
            Some(PendingKeyRegistration::Complete(id))
        );
        let (mut first, mut second, mut third) = (0, 0, 0);
        crate::mem::guard::forbid_alloc(|| {
            index.insert(&mut first, id, 7, 1).unwrap();
            index.insert(&mut second, id, 7, 2).unwrap();
            index.insert(&mut third, id, 8, 2).unwrap();
        });
        assert!(index.version_has(second, id));
        assert!(!index.version_has(0, id));
        assert_eq!(rows(&index, id, 7), [1, 2]);
        assert_eq!(rows(&index, id, 8), [2]);
        crate::mem::guard::forbid_alloc(|| index.release(second));
        assert_eq!(rows(&index, id, 7), [1]);
        let (other, _) = index.register(signature(3, 1)).unwrap();
        index.insert(&mut third, other, 7, 2).unwrap();
        assert_eq!(rows(&index, id, 7), [1]);
        assert_eq!(rows(&index, other, 7), [2]);
        let mut fourth = 0;
        index.insert(&mut fourth, id, 9, 4).unwrap();
        let mut fifth = 0;
        let error = index.insert(&mut fifth, id, 9, 5).unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        let error = index.register(signature(4, 0)).unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        index.release(third);
        index.release(first);
        index.release(fourth);
        assert_eq!(index.len(), 0);
        assert!(rows(&index, id, 7).is_empty());
        // A registration without entries yields its slot to a new key.
        let (reused, _) = index.register(signature(4, 0)).unwrap();
        assert!(index.lookup(&signature(4, 0)).is_some());
        assert!(reused == id || reused == other);
    }

    #[test]
    fn retired_registrations_stop_matching_and_free_with_their_last_entry() {
        let mut budget = Budget::new(PendingKeyIndex::budget_bytes(4, 1));
        let mut index = PendingKeyIndex::new(&mut budget, 4, 1).unwrap();
        let (id, generation) = index.register(signature(1, 0)).unwrap();
        assert!(index.complete(id, &signature(1, 0), generation));
        let mut head = 0;
        index.insert(&mut head, id, 3, 9).unwrap();
        let epoch = index.epoch();
        index.retire(id);
        assert!(index.epoch() > epoch);
        assert_eq!(index.lookup(&signature(1, 0)), None);
        assert_eq!(index.maintained_count(1), 0);
        assert!(index.register(signature(1, 0)).is_err());
        index.release(head);
        assert!(index.register(signature(1, 0)).is_ok());
    }

    fn storage_rows(storage: &Storage, key: &PendingKeySignature, value: i32) -> Vec<u64> {
        let hash =
            crate::sql::eval::hash_key_catalog(storage, 7, &[Datum::Int4(value)], &[0]).unwrap();
        let mut found = Vec::new();
        storage
            .for_each_pending_key_row(key, 7, hash, &mut |rowid| {
                found.push(rowid);
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        found
    }

    /// Writes maintain a built key; commit releases the entries; an undo
    /// that exposes an image published before the key existed rebuilds it.
    #[test]
    fn storage_versions_own_their_entries_through_writes_commit_and_undo() {
        use crate::storage::tests::{make_def, test_budget, test_config};
        let config = test_config();
        let mut budget = test_budget(&config);
        let storage = Storage::new(&config, &mut budget, 0).unwrap();
        let table = storage
            .create_table(make_def("pending_keys", &[("id", ColType::Int4, false)]))
            .unwrap();
        let image = |storage: &Storage, value: i32| {
            Some(storage.heap.append_row(&[Datum::Int4(value)]).unwrap())
        };
        let key = PendingKeySignature::new(table, &[0]).unwrap();
        // Published before the key is registered: only the newest image
        // (11) is built.
        let first = image(&storage, 10);
        storage.write_pending(table, 1, 7, 1, first).unwrap();
        let second = image(&storage, 11);
        let newer = storage.write_pending(table, 1, 7, 2, second).unwrap();
        assert!(storage_rows(&storage, &key, 10).is_empty());
        assert_eq!(storage_rows(&storage, &key, 11), [1]);
        // A later write is indexed at publication, without another build.
        let third = image(&storage, 20);
        storage.write_pending(table, 2, 7, 3, third).unwrap();
        let read = PENDING_KEY_ROWS_READ.with(core::cell::Cell::get);
        assert_eq!(storage_rows(&storage, &key, 20), [2]);
        assert_eq!(PENDING_KEY_ROWS_READ.with(core::cell::Cell::get), read + 1);
        // Undo exposes image 10, which has no entry: the key builds again.
        storage.restore_pending(table, 1, 7, newer);
        assert_eq!(storage_rows(&storage, &key, 10), [1]);
        assert!(storage_rows(&storage, &key, 11).is_empty());
        storage.commit_row(table, 1, 7, 9).unwrap();
        storage.commit_row(table, 2, 7, 10).unwrap();
        assert!(storage_rows(&storage, &key, 10).is_empty());
        assert!(storage_rows(&storage, &key, 20).is_empty());
        assert_eq!(storage.row_versions.read().pending_keys.len(), 0);
    }

    #[test]
    fn exposing_an_image_without_its_entry_builds_the_key_again() {
        let mut budget = Budget::new(PendingKeyIndex::budget_bytes(4, 2));
        let mut index = PendingKeyIndex::new(&mut budget, 4, 2).unwrap();
        let (id, generation) = index.register(signature(5, 0)).unwrap();
        assert!(index.complete(id, &signature(5, 0), generation));
        let (other, other_generation) = index.register(signature(6, 0)).unwrap();
        assert!(index.complete(other, &signature(6, 0), other_generation));
        let mut indexed = 0;
        index.insert(&mut indexed, id, 1, 1).unwrap();
        index.expose(5, indexed);
        assert_eq!(
            index.lookup(&signature(5, 0)),
            Some(PendingKeyRegistration::Complete(id))
        );
        index.expose(5, 0);
        let Some(PendingKeyRegistration::Building {
            id: again,
            generation: next,
        }) = index.lookup(&signature(5, 0))
        else {
            panic!("an exposed image without its entry left the key complete");
        };
        assert_eq!(again, id);
        assert!(next > generation);
        assert!(!index.complete(id, &signature(5, 0), generation));
        assert!(index.complete(id, &signature(5, 0), next));
        // Another table's registration is untouched.
        assert_eq!(
            index.lookup(&signature(6, 0)),
            Some(PendingKeyRegistration::Complete(other))
        );
    }

    #[test]
    fn differential_against_reference_multimap() {
        let mut state: u64 = 0x5eed_1234_abcd_0001;
        let mut next = move || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
            state
        };
        let mut budget = Budget::new(PendingKeyIndex::budget_bytes(64, 2));
        let mut index = PendingKeyIndex::new(&mut budget, 64, 2).unwrap();
        let ids = [
            index.register(signature(0, 0)).unwrap().0,
            index.register(signature(0, 1)).unwrap().0,
        ];
        // Each version: its head and the (registration, hash, rowid) it owns.
        type Owned = Vec<(u32, u64, u64)>;
        let mut versions: Vec<(u32, Owned)> = Vec::new();
        for _ in 0..20_000 {
            match next() % 3 {
                0 if index.available() >= 2 => {
                    let rowid = next() % 50;
                    let mut head = 0;
                    let mut owned = Vec::new();
                    for id in ids {
                        let hash = next() % 6;
                        index.insert(&mut head, id, hash, rowid).unwrap();
                        owned.push((id, hash, rowid));
                    }
                    versions.push((head, owned));
                }
                1 if !versions.is_empty() => {
                    let position = (next() as usize) % versions.len();
                    let (head, _) = versions.swap_remove(position);
                    index.release(head);
                }
                _ => {
                    let id = ids[(next() % 2) as usize];
                    let hash = next() % 6;
                    let mut want: Vec<u64> = versions
                        .iter()
                        .flat_map(|(_, owned)| owned.iter())
                        .filter(|(owner, candidate, _)| *owner == id && *candidate == hash)
                        .map(|(_, _, rowid)| *rowid)
                        .collect();
                    want.sort_unstable();
                    assert_eq!(rows(&index, id, hash), want);
                }
            }
            let held: usize = versions.iter().map(|(_, owned)| owned.len()).sum();
            assert_eq!(index.len(), held);
        }
    }
}
