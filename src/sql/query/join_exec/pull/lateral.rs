//! A sequential LATERAL subquery. Each outer binding restarts its
//! qualification and bounds against the same inner snapshot.

use super::*;
use crate::sql::query::index_paths::join_query::LateralRel;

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
        let mut node = crate::sql::query::scan::PathScan::lateral_sequential(
            storage,
            txid,
            lateral.select,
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
                outer_forms: arena
                    .alloc_slice_with(layout.width, |_| StoredForm::Inline)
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
        let ScanRecord {
            node,
            param,
            outer,
            outer_forms,
        } = &mut record.scan;
        cx.fill_parameter_row(self.bound, *param, outer, outer_forms);
        let outer_row = JoinRow {
            scope: cx.scope,
            values: JoinRowValues::Flat {
                values: outer,
                offsets: cx.offsets,
                forms: Some(outer_forms),
            },
            rowids: &[],
            visible: cx.scope.n,
        };
        let _block = instrument::enter_block(self.block.child(scan_segment(table)));
        if !record.projecting {
            loop {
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
                if record.skip == 0 {
                    break;
                }
                record.skip -= 1;
            }
            record.projecting = true;
        }
        let mut values = [Datum::Null; crate::sql::query::MAX_PROJ];
        let mut forms = [StoredForm::Inline; crate::sql::query::MAX_PROJ];
        let row = node.row();
        let width = crate::sql::query::project_row(
            relation.select.items,
            row.scope,
            &row,
            cx.arena,
            &[],
            cx.hooks,
            &mut values,
            &mut forms,
            Some(&outer_row),
        )?;
        debug_assert_eq!(width, relation.widths.len());
        let output = cx
            .arena
            .alloc_slice_with(width + cx.model.expressions.len(), |index| {
                values[..width].get(index).copied().unwrap_or(Datum::Null)
            })
            .map_err(|_| arena_full())?;
        let forms = cx
            .arena
            .alloc_slice_copy(&forms[..width])
            .map_err(|_| arena_full())?;
        self.bound[table] = Some(BaseRow {
            values: output,
            forms,
            rowid: None,
        });
        record.projecting = false;
        record.remaining -= 1;
        Ok(true)
    }
}
