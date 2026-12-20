//! A LATERAL subquery over a planned table scan. Each outer binding restarts its
//! qualification and bounds against the same inner snapshot.

use super::*;
use crate::sql::query::index_paths::join_query::LateralRel;
use crate::sql::query::scan::PathBookmark;

#[derive(Clone, Copy)]
pub(super) struct Position<'a> {
    scan: PathBookmark<'a>,
    skip: u64,
    remaining: u64,
}

pub(super) struct LateralScan<'a> {
    scan: ScanRecord<'a>,
    offset: u64,
    limit: u64,
    skip: u64,
    remaining: u64,
    mark: Option<ArenaMark>,
    projecting: bool,
}

impl<'a> LateralScan<'a> {
    pub(super) fn open(
        storage: &Storage,
        txid: u32,
        lateral: LateralRel<'a>,
        layout: &JoinLayout<'a>,
        arena: &'a Arena,
        hooks: &EvalHooks<'_, 'a>,
    ) -> Result<Self, SqlError> {
        let mut node = crate::sql::query::scan::PathScan::lateral(
            storage,
            txid,
            lateral.select,
            lateral.retained.expect("an admitted LATERAL scan"),
            arena,
            hooks,
        )?;
        node.rescan();
        let offset =
            crate::sql::exec::eval_offset_pub(lateral.select.offset, arena, &[], hooks, None)?;
        let limit =
            crate::sql::exec::eval_limit_pub(lateral.select.limit, arena, &[], hooks, None)?;
        Ok(Self {
            scan: ScanRecord {
                node,
                param: lateral.relids,
                outer: arena
                    .alloc_slice_with(layout.width, |_| Datum::Null)
                    .map_err(|_| arena_full())?,
            },
            offset,
            limit,
            skip: offset,
            remaining: limit,
            mark: None,
            projecting: false,
        })
    }

    pub(super) fn rescan(&mut self) {
        self.scan.node.rescan();
        self.skip = self.offset;
        self.remaining = self.limit;
        self.mark = None;
        self.projecting = false;
    }

    pub(super) fn stop(&mut self) {
        self.scan.node.stop();
    }

    pub(super) fn bookmark<'p>(
        &self,
        state: &Arena,
        arena: &'p Arena,
    ) -> Result<Position<'p>, SqlError> {
        debug_assert!(!self.projecting);
        Ok(Position {
            scan: self.scan.node.bookmark(state, arena, true)?,
            skip: self.skip,
            remaining: self.remaining,
        })
    }

    pub(super) fn restore_bookmark(
        &mut self,
        state: &Arena,
        position: Position<'_>,
        row_start: ArenaMark,
    ) -> Result<(), SqlError> {
        self.scan.node.restore_bookmark(state, position.scan)?;
        self.skip = position.skip;
        self.remaining = position.remaining;
        self.mark = Some(row_start);
        Ok(())
    }
}

impl<'a> Step<'_, '_, 'a> {
    pub(super) fn retained_lateral(&mut self, id: u32, table: usize) -> Result<bool, SqlError> {
        let cx = self.cx;
        let relation = cx.model.rels[table].lateral.expect("a LATERAL relation");
        let Record::RetainedLateral(record) = &mut self.records[id as usize] else {
            unreachable!("retained LATERAL record");
        };
        if record.remaining == 0 {
            return Ok(false);
        }
        let ScanRecord { node, param, outer } = &mut record.scan;
        cx.fill_parameter_row(self.bound, *param, outer);
        let outer_row = JoinRow {
            scope: cx.scope,
            values: JoinRowValues::Flat {
                values: outer,
                offsets: cx.offsets,
                present: &[],
            },
            rowids: &[],
            visible: cx.scope.n,
            arena: cx.arena,
        };
        let _block = instrument::enter_block(self.block.child(scan_segment(table)));
        loop {
            if !record.projecting {
                if !node.has_input() {
                    Self::release(cx.arena, false, &mut record.mark);
                }
                if !node.next(
                    cx.storage,
                    self.scratch.reborrow(),
                    cx.arena,
                    &[],
                    cx.hooks,
                    Some(&outer_row),
                )? {
                    return Ok(false);
                }
                record.projecting = true;
            }
            let projection = cx.arena.mark();
            let mut values = [Datum::Null; crate::sql::query::MAX_PROJ];
            let row = node.row(cx.arena);
            let width = match crate::sql::query::project_row(
                relation.select.items,
                row.scope,
                &row,
                cx.arena,
                &[],
                cx.hooks,
                &mut values,
                Some(&outer_row),
            ) {
                Ok(width) => width,
                Err(error) => {
                    // SAFETY: the scan row predates the failed projection.
                    unsafe { cx.arena.rewind_to(projection) };
                    return Err(error);
                }
            };
            // LIMIT consumes the subquery's projected rows, including those
            // OFFSET discards. They can raise a projection error.
            if record.skip > 0 {
                record.skip -= 1;
                record.projecting = false;
                continue;
            }
            debug_assert_eq!(width, relation.widths.len());
            let output = cx
                .arena
                .alloc_slice_with(width + cx.model.expressions.len(), |index| {
                    values[..width].get(index).copied().unwrap_or(Datum::Null)
                })
                .map_err(|_| arena_full())?;
            self.bound[table] = Some(BaseRow {
                values: output,
                rowid: None,
                present: true,
            });
            record.projecting = false;
            record.remaining -= 1;
            return Ok(true);
        }
    }
}
