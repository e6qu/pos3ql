//! SQL UPDATE and MERGE move a row through the old and new leaf triggers.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_move<'arena>(
    storage: &Storage,
    txn: &mut TxnState,
    selected: PhysicalRow,
    old_target: crate::storage::TableDefinitionTarget,
    old_definition: &TableDef,
    old_values: &[Datum<'arena>],
    target: usize,
    definition: &TableDef,
    generated: &[Option<&'arena Expr<'arena>>],
    values: &mut [Datum<'arena>],
    arena: &'arena Arena,
    services: &mut TriggerServices<'_>,
    responder: &mut Responder,
) -> Result<bool, SqlError> {
    let (old_table, rowid, _) = selected.local_parts();
    if !fire_partition_row_triggers(
        storage,
        txn,
        arena,
        services,
        responder,
        old_table,
        old_definition,
        TriggerEvents::DELETE,
        true,
        false,
        ColumnSet::EMPTY,
        Some(old_values),
        None,
    )? {
        return Ok(false);
    }
    if !dml_row_available(storage, txn, selected, "updated")? {
        return Ok(false);
    }
    txn.move_row_out(
        storage,
        old_target,
        rowid,
        txn.command_id(),
        crate::storage::RowWriteStatistics::Tracked,
    )?;

    for (column, value) in definition.columns().iter().zip(values.iter_mut()) {
        if column.default.is_generated() {
            *value = Datum::Null;
        }
    }
    if !fire_partition_row_triggers(
        storage,
        txn,
        arena,
        services,
        responder,
        target,
        definition,
        TriggerEvents::INSERT,
        true,
        false,
        ColumnSet::EMPTY,
        None,
        Some(values),
    )? {
        if table_is_referenced(
            storage,
            old_definition.schema.as_str(),
            old_definition.name.as_str(),
            txn.txid,
        ) {
            apply_fk_parent_actions(
                storage,
                txn,
                old_definition.schema.as_str(),
                old_definition.name.as_str(),
                old_values,
                None,
                arena,
            )?;
        }
        fire_partition_row_triggers(
            storage,
            txn,
            arena,
            services,
            responder,
            old_table,
            old_definition,
            TriggerEvents::DELETE,
            false,
            false,
            ColumnSet::EMPTY,
            Some(old_values),
            None,
        )?;
        return Ok(false);
    }
    compute_generated(definition, generated, values, storage, txn.txid, arena)?;
    crate::sql::exec::constraints::check_partition_constraint(
        storage,
        target,
        definition,
        values,
        txn.txid,
        crate::sql::exec::constraints::RowDescription::Write {
            table: target,
            written: ColumnSet::EMPTY,
        },
    )?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn fire_after_move<'arena>(
    storage: &Storage,
    txn: &mut TxnState,
    old_table: usize,
    old_definition: &TableDef,
    old_values: &[Datum<'arena>],
    target: usize,
    definition: &TableDef,
    values: &mut [Datum<'arena>],
    arena: &'arena Arena,
    services: &mut TriggerServices<'_>,
    responder: &mut Responder,
) -> Result<(), SqlError> {
    fire_partition_row_triggers(
        storage,
        txn,
        arena,
        services,
        responder,
        old_table,
        old_definition,
        TriggerEvents::DELETE,
        false,
        false,
        ColumnSet::EMPTY,
        Some(old_values),
        None,
    )?;
    fire_partition_row_triggers(
        storage,
        txn,
        arena,
        services,
        responder,
        target,
        definition,
        TriggerEvents::INSERT,
        false,
        false,
        ColumnSet::EMPTY,
        None,
        Some(values),
    )?;
    Ok(())
}
