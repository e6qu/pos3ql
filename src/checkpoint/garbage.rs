//! Resumable file retention and deletion. Durable writers stay paused while
//! the captured keep-set is used; foreground row edits remain in memory.

use super::*;

const ROOTS_PER_TURN: usize = 64;

#[derive(Clone, Copy)]
pub(super) enum FileRootProgress {
    MergeOutput {
        next: usize,
    },
    Table {
        slot: usize,
        source: TableRootSource,
    },
}

#[derive(Clone, Copy)]
pub(super) enum TableRootSource {
    Published(usize),
    Installed(usize),
    IndexBindings,
    CompletedMerge,
}

#[derive(Clone, Copy)]
#[allow(
    clippy::large_enum_variant,
    reason = "listing cursors are startup-reserved"
)]
pub(super) enum FileGcProgress {
    Unloaded,
    Roots {
        progress: FileRootProgress,
        revision: u64,
    },
    Backups {
        cursor: ListCursor,
    },
    Manifests {
        index: usize,
    },
    Walk {
        position: usize,
    },
    List {
        cursor: ListCursor,
    },
    Delete {
        next: Option<ListCursor>,
    },
}

impl Checkpointer {
    pub(super) fn reset_file_gc(&mut self) {
        self.file_io.cancel();
        self.file_gc = FileGcProgress::Unloaded;
        self.file_index_walk = None;
        self.file_backup_scratch.clear();
        self.file_backup_roster_loaded = false;
        self.block_garbage_loaded = false;
        self.doomed_blocks.clear();
        self.legacy_garbage_loaded = false;
        self.garbage_scratch.clear();
    }

    /// Collection has captured its keep-set: until it finishes or yields,
    /// no producer may write a block that set does not name.
    pub(super) fn file_gc_holds_keep_set(&self) -> bool {
        !matches!(self.file_gc, FileGcProgress::Unloaded)
    }

    pub(crate) fn file_io_ready(&self) -> bool {
        self.file_io.ready()
    }

    /// Errors before marking completes discard the incomplete decision. Once
    /// deletion starts, a failed request retains its exact key and cursor.
    pub(super) fn collect_block_garbage_batch(
        &mut self,
        storage: &Storage,
    ) -> Result<bool, SqlError> {
        if self.sweeping || self.manifest_publication_pending() || !self.block_output.is_empty() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "file cleanup waits for checkpoint output and manifest publication"
            ));
        }
        #[cfg(feature = "checkpoint-profile")]
        let profile = (
            checkpoint_profile_start(),
            self.file_io.block_gets(),
            self.doomed_blocks.len(),
            match self.file_gc {
                FileGcProgress::List { .. } => "gc_list",
                FileGcProgress::Delete { .. } => "gc_delete",
                _ => "gc_keep",
            },
        );
        let result = self.advance_file_gc(storage);
        #[cfg(feature = "checkpoint-profile")]
        profile_checkpoint_phase(
            profile.3,
            storage.lsn(),
            None,
            profile.0,
            crate::store::BlockIoStats::default(),
            crate::store::BlockIoStats {
                object_gets: self.file_io.block_gets().saturating_sub(profile.1),
                ..crate::store::BlockIoStats::default()
            },
            if profile.3 == "gc_delete" {
                profile.2.saturating_sub(self.doomed_blocks.len())
            } else {
                0
            },
        );
        if result.is_err() && !self.block_garbage_loaded {
            self.reset_file_gc();
        }
        result
    }

    fn capture_retained_gc_roots(
        &mut self,
        storage: &Storage,
        reset: bool,
    ) -> Result<(), SqlError> {
        storage.copy_retained_spill_roots(true, &mut self.garbage_sst_roots)?;
        storage.copy_retained_index_roots(&mut self.garbage_index_roots)?;
        let mut keep = if reset {
            BlockKeepSet::new(&mut self.roster_scratch, &mut self.garbage_seen)
        } else {
            BlockKeepSet {
                blocks: &mut self.roster_scratch,
                seen: &mut self.garbage_seen,
            }
        };
        for h in self.garbage_sst_roots.iter().copied() {
            keep.insert_root(h.roster, BlockType::SstRoster)?;
        }
        for roster in self.garbage_index_roots.iter().copied() {
            keep.insert_root(roster, BlockType::ValueIndexRoster)?;
        }
        Ok(())
    }

    fn advance_gc_roots(
        &mut self,
        storage: &Storage,
        mut progress: FileRootProgress,
    ) -> Result<Option<FileRootProgress>, SqlError> {
        use FileRootProgress::{MergeOutput, Table};
        use TableRootSource::{CompletedMerge, IndexBindings, Installed, Published};

        let mut keep = BlockKeepSet {
            blocks: &mut self.roster_scratch,
            seen: &mut self.garbage_seen,
        };
        for _ in 0..ROOTS_PER_TURN {
            progress = match progress {
                MergeOutput { next } => {
                    if let Some(job) = &self.merge_job {
                        if let Some(id) = self.merge_writer.roster_so_far().get(next) {
                            // Output written by a paused merge may still lack a roster.
                            keep.insert(*id)?;
                            progress = MergeOutput { next: next + 1 };
                            continue;
                        }
                        for source in [job.old0, job.old1] {
                            keep.insert_root(source.handle.roster, BlockType::SstRoster)?;
                        }
                        if let MergePhase::Finish {
                            merged: Some(merged),
                        } = job.phase
                        {
                            keep.insert_root(merged.handle.roster, BlockType::SstRoster)?;
                        }
                    }
                    Table {
                        slot: 0,
                        source: Published(0),
                    }
                }
                Table { slot, .. } if slot == self.prev_ssts.len() => return Ok(None),
                Table { slot, source } => {
                    let source = match source {
                        Published(next) => {
                            let previous = &self.prev_ssts[slot];
                            if next < previous.n {
                                let root = previous.ssts[next].expect("published generation");
                                keep.insert_root(root.handle.roster, BlockType::SstRoster)?;
                                Published(next + 1)
                            } else {
                                Installed(0)
                            }
                        }
                        Installed(next) => {
                            // A table can still own files from a local install that
                            // predates the manifest after a concurrent schema change.
                            let handle = (slot < storage.physical_table_count())
                                .then(|| storage.table(slot))
                                .filter(|table| {
                                    table.live()
                                        && table.definition().persistence
                                            != crate::storage::RelationPersistence::Temporary
                                })
                                .and_then(|table| table.spill_generations().handle(next));
                            if let Some(handle) = handle {
                                keep.insert_root(handle.roster, BlockType::SstRoster)?;
                                Installed(next + 1)
                            } else {
                                IndexBindings
                            }
                        }
                        IndexBindings => {
                            // Binding positions can move after DDL. Visit the
                            // table's fixed-width binding list in the same turn.
                            if slot < storage.physical_table_count() {
                                for binding in 0..storage.value_binding_count(slot) {
                                    if let Some(handle) =
                                        storage.value_binding_handle(slot, binding)
                                    {
                                        keep.insert_root(
                                            handle.roster,
                                            BlockType::ValueIndexRoster,
                                        )?;
                                    }
                                }
                            }
                            CompletedMerge
                        }
                        CompletedMerge => {
                            if let Some(merged) = self.merge_done[slot].and_then(|done| done.merged)
                            {
                                keep.insert_root(merged.handle.roster, BlockType::SstRoster)?;
                            }
                            progress = Table {
                                slot: slot + 1,
                                source: Published(0),
                            };
                            continue;
                        }
                    };
                    Table { slot, source }
                }
            };
        }
        Ok(Some(progress))
    }

    fn advance_file_gc(&mut self, storage: &Storage) -> Result<bool, SqlError> {
        match self.file_gc {
            FileGcProgress::Unloaded => {
                self.capture_retained_gc_roots(storage, true)?;
                self.file_index_walk = None;
                self.file_gc = FileGcProgress::Roots {
                    progress: FileRootProgress::MergeOutput { next: 0 },
                    revision: storage.file_alias_revision(),
                };
            }
            FileGcProgress::Roots {
                mut progress,
                revision,
            } => {
                let current_revision = storage.file_alias_revision();
                if current_revision != revision
                    && let FileRootProgress::Table { .. } = progress
                {
                    progress = FileRootProgress::Table {
                        slot: 0,
                        source: TableRootSource::Published(0),
                    };
                }
                if let Some(progress) = self.advance_gc_roots(storage, progress)? {
                    self.file_gc = FileGcProgress::Roots {
                        progress,
                        revision: current_revision,
                    };
                    return Ok(false);
                }
                // A reader may have pinned an installed file before a table
                // change removed it from the part of the inventory still ahead.
                self.capture_retained_gc_roots(storage, false)?;
                if self.file_backup_roster_loaded {
                    self.file_gc = FileGcProgress::Manifests { index: 0 };
                } else {
                    self.file_backup_scratch.clear();
                    self.file_gc = FileGcProgress::Backups {
                        cursor: ListCursor::START,
                    };
                }
            }
            FileGcProgress::Backups { cursor } => {
                let names = &mut self.file_backup_scratch;
                let mut invalid = false;
                let Poll::Ready(next) =
                    self.file_io
                        .list("backups/", cursor, self.file_io.page_keys(), |key| {
                            let Some(name) = key
                                .strip_prefix("backups/")
                                .and_then(|rest| rest.strip_suffix("/manifest"))
                            else {
                                return;
                            };
                            if validate_backup_name(name).is_err()
                                || names.len() == names.capacity()
                            {
                                invalid = true;
                            } else {
                                names.push(StackStr::from_str(name));
                            }
                        })?
                else {
                    return Ok(false);
                };
                if invalid {
                    return Err(sql_err!(
                        sqlstate::PROGRAM_LIMIT_EXCEEDED,
                        "backup roster exceeds max_backups ({}) or contains an invalid backup name",
                        names.capacity()
                    ));
                }
                if let Some(cursor) = next {
                    self.file_gc = FileGcProgress::Backups { cursor };
                } else {
                    names.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
                    names.dedup_by(|a, b| a.as_str() == b.as_str());
                    self.file_backup_roster_loaded = true;
                    self.file_gc = FileGcProgress::Manifests { index: 0 };
                }
            }
            FileGcProgress::Manifests { index } => {
                if index > self.file_backup_scratch.len() {
                    self.file_gc = FileGcProgress::Walk { position: 0 };
                    return Ok(false);
                }
                if index != 0 || self.manifest_present {
                    let key = if index == 0 {
                        StackStr::<128>::from_str(MANIFEST_KEY)
                    } else {
                        stack_format!(
                            128,
                            "backups/{}/manifest",
                            self.file_backup_scratch[index - 1].as_str()
                        )
                    };
                    let Poll::Ready(bytes) = self.file_io.get(key.as_str())? else {
                        return Ok(false);
                    };
                    if bytes.len() > self.manifest_buf.capacity() {
                        return Err(manifest_full());
                    }
                    let mut keep = BlockKeepSet {
                        blocks: &mut self.roster_scratch,
                        seen: &mut self.garbage_seen,
                    };
                    retain_manifest_blocks(&mut keep, bytes)?;
                }
                self.file_gc = FileGcProgress::Manifests { index: index + 1 };
            }
            FileGcProgress::Walk { mut position } => {
                // At most one block's metadata per turn. Leaf identities need
                // no GET: the complete row roster already names their extents.
                let end = position
                    .saturating_add(ROOTS_PER_TURN)
                    .min(self.roster_scratch.len());
                while position < end && self.roster_scratch[position].1.is_none() {
                    position += 1;
                }
                if position == self.roster_scratch.len() {
                    self.block_garbage_loaded = true;
                    self.file_gc = FileGcProgress::List {
                        cursor: ListCursor::START,
                    };
                    return Ok(false);
                }
                self.file_gc = FileGcProgress::Walk { position };
                if position == end {
                    return Ok(false);
                }
                let (id, kind) = self.roster_scratch[position];
                self.sst_arena.reset();
                let scratch = self
                    .sst_arena
                    .alloc_slice_with(crate::store::MAX_PAYLOAD, |_| 0u8)
                    .map_err(|_| sql_err!(SQLSTATE_IO, "gc scratch"))?;
                let mut keep = BlockKeepSet {
                    blocks: &mut self.roster_scratch,
                    seen: &mut self.garbage_seen,
                };
                if kind == Some(BlockType::SstRoster) {
                    let Poll::Ready((len, kind)) =
                        read_gc_block(&mut self.file_io, &self.blocks, &id, scratch)?
                    else {
                        return Ok(false);
                    };
                    if kind != BlockType::SstRoster || !len.is_multiple_of(32) {
                        return Err(sql_err!(
                            SQLSTATE_IO,
                            "invalid saved row roster type or length"
                        ));
                    }
                    for bytes in scratch[..len].as_chunks::<32>().0 {
                        keep.insert(BlockId(*bytes))?;
                    }
                } else {
                    let walk = self
                        .file_index_walk
                        .get_or_insert_with(|| crate::store::ValueRosterWalk::new(id));
                    let mut read_error = None;
                    let result = walk.step(
                        &mut |id, into| match read_gc_block(
                            &mut self.file_io,
                            &self.blocks,
                            id,
                            into,
                        ) {
                            Ok(Poll::Ready(block)) => Ok(block),
                            Ok(Poll::Pending) => Err(StoreError::NotReady),
                            Err(error) => {
                                read_error = Some(error);
                                Err(StoreError::Unavailable)
                            }
                        },
                        scratch,
                        &mut |id, _| keep.insert(id).is_ok(),
                    );
                    if let Some(error) = read_error {
                        return Err(error);
                    }
                    match result {
                        Ok(crate::store::ValueRosterStep::Pending)
                        | Err(crate::store::ValueIndexError::Store(StoreError::NotReady)) => {
                            return Ok(false);
                        }
                        Ok(crate::store::ValueRosterStep::Done) => self.file_index_walk = None,
                        Ok(crate::store::ValueRosterStep::Full) => {
                            return Err(sql_err!(
                                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                                "block garbage collection keep-set exceeds checkpoint_live_blocks ({})",
                                keep.capacity()
                            ));
                        }
                        Err(error) => {
                            return Err(sql_err!(
                                SQLSTATE_IO,
                                "corrupt persistent value-index roster: {:?}",
                                error
                            ));
                        }
                    }
                }
                self.file_gc = FileGcProgress::Walk {
                    position: position + 1,
                };
            }
            FileGcProgress::List { cursor } => {
                let keep = &self.garbage_seen;
                let doomed = &mut self.doomed_blocks;
                let limit = self.file_io.page_keys().min(doomed.capacity());
                let mut invalid = false;
                let Poll::Ready(next) = self.file_io.list("blocks/", cursor, limit, |key| {
                    let Some(id) = key
                        .strip_prefix("blocks/")
                        .and_then(|hex| parse_block_id(hex).ok())
                    else {
                        invalid = true;
                        return;
                    };
                    if keep.get(&id).is_none() {
                        doomed.push(StackStr::from_str(key));
                    }
                })?
                else {
                    return Ok(false);
                };
                if invalid {
                    doomed.clear();
                    return Err(sql_err!(SQLSTATE_IO, "unrecognized immutable block key"));
                }
                self.file_gc = FileGcProgress::Delete { next };
            }
            FileGcProgress::Delete { next } => {
                for _ in 0..self.delete_objects_per_beat.min(self.doomed_blocks.len()) {
                    if self.gc_yields_to_capture && !self.file_io.busy() {
                        return Ok(false);
                    }
                    let key = *self.doomed_blocks.last().expect("staged block deletion");
                    if self.file_io.delete(key.as_str())?.is_pending() {
                        return Ok(false);
                    }
                    self.doomed_blocks.pop();
                }
                if self.doomed_blocks.is_empty() {
                    if let Some(cursor) = next {
                        self.file_gc = FileGcProgress::List { cursor };
                    } else {
                        self.file_gc = FileGcProgress::Unloaded;
                        self.block_garbage_loaded = false;
                        return Ok(!storage.take_retained_file_reclamation());
                    }
                }
            }
        }
        Ok(false)
    }
}

/// Reuse cache bytes without consuming a statement's pending request. Cache
/// misses use the cleanup client's own signed request and fixed response buffer.
fn read_gc_block(
    io: &mut MetadataIo,
    blocks: &std::sync::Arc<Mutex<TieredStore<OwnedObjectStore>>>,
    id: &BlockId,
    into: &mut [u8],
) -> Result<Poll<(usize, BlockType)>, SqlError> {
    if !io.busy()
        && let Some(block) = blocks
            .lock()
            .expect("block store lock poisoned")
            .get_cached(id, into)
            .map_err(|error| sql_err!(SQLSTATE_IO, "gc cached block: {:?}", error))?
    {
        return Ok(Poll::Ready(block));
    }
    let mut hex = [0; 64];
    id.write_key(&mut hex);
    let key = stack_format!(
        128,
        "blocks/{}",
        core::str::from_utf8(&hex).expect("hex block key")
    );
    let Poll::Ready(bytes) = io.get(key.as_str())? else {
        return Ok(Poll::Pending);
    };
    let block = crate::store::decode(bytes, true)
        .map_err(|error| sql_err!(SQLSTATE_IO, "gc block verification: {:?}", error))?;
    if block.id != *id {
        return Err(sql_err!(SQLSTATE_IO, "gc block identity mismatch"));
    }
    if into.len() < block.payload.len() {
        return Err(sql_err!(SQLSTATE_IO, "gc block buffer too small"));
    }
    into[..block.payload.len()].copy_from_slice(block.payload);
    blocks
        .lock()
        .expect("block store lock poisoned")
        .cache_verified(*id, block.block_type, block.payload);
    Ok(Poll::Ready((block.payload.len(), block.block_type)))
}
