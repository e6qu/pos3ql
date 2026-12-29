//! A namespace move stages each affected definition in its owning transaction.

use super::*;
use crate::sql::txn::DdlUndo;
use crate::storage::{rename_schema_name, rename_schema_qualified_sql, rename_user_type_schema};

pub(crate) fn rename(
    storage: &Storage,
    txn: &mut TxnState,
    slot: usize,
    name: SqlName,
    arena: &Arena,
) -> Result<(), SqlError> {
    let source = storage.prepare_schema_name(slot, txn.txid)?;
    let old = source.name();
    let undo = storage.stage_schema_name(source, name)?;
    txn.record_catalog_change(storage, DdlUndo::SchemaRenamed(undo))?;

    // Publish type identities privately before rebinding their dependents.
    for slot in 0..storage.domain_count() {
        let definition = storage.domain_for(slot, txn.txid);
        if definition.database != storage.current_database_oid()
            || !definition.visible_to(txn.txid)
            || definition.schema != old
        {
            continue;
        }
        let (_, target) = storage.prepare_domain_edit(slot, txn.txid)?;
        let change = storage.stage_domain_identity(target, name, definition.name, txn.txid)?;
        txn.record_catalog_change(storage, DdlUndo::DomainAltered(change))?;
    }
    for slot in 0..storage.enum_count() {
        let definition = storage.enum_for(slot, txn.txid);
        if definition.database != storage.current_database_oid()
            || !definition.visible_to(txn.txid)
            || definition.schema != old
        {
            continue;
        }
        let (definition, target) = storage.prepare_enum_edit(slot, txn.txid)?;
        let members = arena
            .alloc_slice_with(definition.members().len(), |_| {
                crate::storage::EnumMember::EMPTY
            })
            .map_err(|_| arena_full())?;
        for (target, member) in members.iter_mut().zip(definition.members()) {
            *target = member;
        }
        let change = storage.stage_enum_alter(target, name, definition.name, members, txn.txid)?;
        txn.record_catalog_change(storage, DdlUndo::EnumAltered(change))?;
    }
    for slot in 0..storage.composite_count() {
        let mut definition = storage.composite_for(slot, txn.txid);
        if definition.database != storage.current_database_oid() || !definition.visible_to(txn.txid)
        {
            continue;
        }
        let mut changed = rename_schema_name(&mut definition.schema, old, name);
        for field in definition.fields.iter_mut().take(definition.n_fields) {
            changed |= rename_user_type_schema(&mut field.user_type, old, name);
        }
        if changed {
            let (_, target) = storage.prepare_composite_edit(slot, txn.txid)?;
            let change = storage.stage_composite_alter(target, definition, txn.txid)?;
            txn.record_catalog_change(storage, DdlUndo::CompositeAltered(change))?;
        }
    }
    for slot in 0..storage.domain_count() {
        let definition = storage.domain_for(slot, txn.txid);
        if definition.database != storage.current_database_oid() || !definition.visible_to(txn.txid)
        {
            continue;
        }
        let mut spec = crate::storage::DomainSpec {
            base_domain: definition.base_domain,
            base_user_type: definition.base_user_type,
            base: definition.base,
            base_type_mod: definition.base_type_mod,
            collation: definition.collation,
            not_null: definition.not_null,
            not_null_name: definition.not_null_name,
            not_null_identity: definition.not_null_identity,
            default_expr: definition.default_expr,
            default_inputs: definition.default_inputs.clone(),
            checks: definition.checks,
            n_checks: definition.n_checks,
        };
        let mut changed = rename_user_type_schema(&mut spec.base_domain, old, name);
        changed |= rename_user_type_schema(&mut spec.base_user_type, old, name);
        if let Some(default) = &mut spec.default_expr {
            changed |= rename_schema_qualified_sql(
                default,
                &mut [],
                old,
                name,
                crate::sql::parser::StoredSqlKind::Expression,
                arena,
            )?;
        }
        for check in spec.checks.iter_mut().take(spec.n_checks) {
            let (prefix, expression) = crate::sql::domain_check::split(check.expression.as_str())?;
            let mut expression = crate::util::StackStr::<CHECK_SQL_MAX>::from_str(expression);
            if rename_schema_qualified_sql(
                &mut expression,
                &mut [],
                old,
                name,
                crate::sql::parser::StoredSqlKind::Expression,
                arena,
            )? {
                check.expression =
                    crate::sql::domain_check::with_expression(prefix, expression.as_str())?;
                changed = true;
            }
        }
        if changed {
            let (_, target) = storage.prepare_domain_edit(slot, txn.txid)?;
            let change = storage.stage_domain_alter(target, spec, txn.txid)?;
            txn.record_catalog_change(storage, DdlUndo::DomainAltered(change))?;
        }
    }

    for slot in 0..storage.table_count() {
        if storage.table(slot).database() != storage.current_database_oid()
            || !storage.table_slot_visible_to(slot, txn.txid)
        {
            continue;
        }
        let (target, selected) = storage.select_table_definition(slot, txn.txid);
        let mut definition = crate::storage::TableDefBuilder::from_definition(&selected);
        if source.rewrite_table(storage, name, &mut definition, arena)? {
            let mut mapping = [None; MAX_COLUMNS];
            for (entry, column) in mapping.iter_mut().zip(definition.columns()) {
                *entry = Some(column.name);
            }
            txn.write_table_definition(
                storage,
                target,
                definition,
                &mapping,
                crate::storage::RowRewrite::Preserved,
                crate::storage::ColumnSet::EMPTY,
            )?;
        }
    }
    for slot in 0..storage.index_count() {
        if let Some(prior) =
            storage.stage_index_schema_references(slot, old, name, txn.txid, arena)?
        {
            txn.record_catalog_change(
                storage,
                DdlUndo::IndexAltered {
                    slot: slot as u32,
                    prior,
                },
            )?;
        }
    }
    for slot in 0..storage.trigger_capacity() {
        let trigger = storage.trigger(slot);
        if trigger.database != storage.current_database_oid() || !trigger.visible_to(txn.txid) {
            continue;
        }
        let Some(mut when) = trigger.definition_to(txn.txid).when else {
            continue;
        };
        if !rename_schema_qualified_sql(
            &mut when,
            &mut [],
            old,
            name,
            crate::sql::parser::StoredSqlKind::Expression,
            arena,
        )? {
            continue;
        }
        if let crate::storage::TriggerAlter::Changed { prior } =
            storage.alter_trigger_when(slot, Some(when), txn.txid)?
        {
            txn.record_catalog_change(
                storage,
                DdlUndo::TriggerAltered {
                    slot: slot as u32,
                    prior,
                },
            )?;
        }
    }
    for slot in 0..storage.extended_statistics_count() {
        let statistics = storage.extended_statistics(slot);
        if statistics.database != storage.current_database_oid() || !statistics.visible_to(txn.txid)
        {
            continue;
        }
        let mut keys = [crate::storage::ExtendedStatisticsKey::Column(SqlName::EMPTY);
            crate::storage::MAX_EXTENDED_STATISTICS_KEYS];
        let current = statistics.keys_for(txn.txid);
        keys[..current.len()].copy_from_slice(current);
        let mut changed = false;
        for key in &mut keys[..current.len()] {
            if let crate::storage::ExtendedStatisticsKey::Expression(source) = key {
                changed |= rename_schema_qualified_sql(
                    source,
                    &mut [],
                    old,
                    name,
                    crate::sql::parser::StoredSqlKind::Expression,
                    arena,
                )?;
            }
        }
        if !changed {
            continue;
        }
        let prior = storage.alter_extended_statistics_keys(slot, keys, txn.txid)?;
        txn.record_catalog_change(
            storage,
            DdlUndo::StatisticsKeysAltered {
                slot: slot as u32,
                prior,
            },
        )?;
    }
    for slot in 0..storage.sequence_count() {
        let sequence = storage.sequence_for(slot, txn.txid);
        if sequence.database != storage.current_database_oid() || !sequence.visible_to(txn.txid) {
            continue;
        }
        let mut schema = sequence.schema;
        let mut owner = sequence.owner;
        let mut generator_for = sequence.generator_for;
        let mut changed = rename_schema_name(&mut schema, old, name);
        if let Some(owner) = &mut owner {
            changed |= rename_schema_name(&mut owner.table_schema, old, name);
        }
        if let Some(generator) = &mut generator_for {
            changed |= rename_schema_name(&mut generator.table_schema, old, name);
        }
        if !changed {
            continue;
        }
        let target = storage.prepare_sequence_edit(slot, txn.txid)?;
        let change = storage.stage_sequence_alter(
            target,
            crate::storage::SequenceAlteration {
                schema,
                name: sequence.name,
                spec: SeqSpec {
                    data_type: sequence.data_type,
                    increment: sequence.increment,
                    min_value: sequence.min_value,
                    max_value: sequence.max_value,
                    start_value: sequence.start_value,
                    cache: sequence.cache,
                    cycle: sequence.cycle,
                },
                owner,
                generator_for,
                persistence: sequence.persistence,
                restart: None,
            },
            txn.txid,
        )?;
        txn.record_sequence_change(storage, change)?;
    }
    for slot in 0..storage.view_count() {
        let view = storage.view(slot);
        if view.database != storage.current_database_oid()
            || !view.visible_to(txn.txid)
            || view.schema_for(txn.txid) != old
        {
            continue;
        }
        let change = storage.stage_view_schema(
            storage.prepare_view_edit(slot, txn.txid)?,
            name,
            txn.txid,
        )?;
        txn.record_catalog_change(
            storage,
            DdlUndo::ViewChanged(crate::storage::ViewPublication::Altered(change)),
        )?;
    }
    for slot in 0..storage.routine_count() {
        let routine = storage.routine_for(slot, txn.txid);
        if routine.database != storage.current_database_oid() || !routine.visible_to(txn.txid) {
            continue;
        }
        if routine.schema_for(txn.txid) == old {
            let change = storage.alter_routine_identity(
                storage.prepare_routine_edit(slot, txn.txid)?,
                name,
                routine.name_for(txn.txid),
                txn.txid,
            )?;
            txn.record_routine_change(storage, change)?;
        }
        let mut definition = crate::storage::RoutineDefinition {
            arguments: routine.arguments,
            argument_count: routine.argument_count,
            parameters: routine.parameters,
            parameter_count: routine.parameter_count,
            kind: routine.kind,
            result_columns: routine.result_columns,
            result_column_count: routine.result_column_count,
            language: routine.language,
            attributes: routine.attributes,
            configs: routine.configs,
            config_count: routine.config_count,
            body_kind: routine.body_kind,
            body: routine.body,
            creation_path: routine.creation_path,
        };
        let original_definition = definition;
        let mut dependencies = storage.snapshot_routine_dependencies_for(slot, txn.txid, arena)?;
        let changed = source.rewrite_routine(name, &mut definition, arena)?;
        if changed
            || dependencies
                .entries()
                .iter()
                .any(|dependency| dependency.schema == old || dependency.referenced_schema == old)
        {
            dependencies.rename_schema(old, name);
            let inputs = storage.relocate_stored_type_inputs(
                dependencies.type_inputs(),
                |section| match section {
                    crate::storage::StoredInputSection::RoutineBody => Some((
                        original_definition.body.as_str(),
                        definition.body.as_str(),
                        definition.body_kind.bound_sql_kind().ok()?,
                    )),
                    crate::storage::StoredInputSection::ParameterDefault(index) => Some((
                        original_definition
                            .parameters
                            .get(usize::from(index))?
                            .mode
                            .default_sql()?,
                        definition
                            .parameters
                            .get(usize::from(index))?
                            .mode
                            .default_sql()?,
                        super::super::parser::StoredSqlKind::Expression,
                    )),
                    _ => None,
                },
                dependencies.view(),
                arena,
            )?;
            dependencies.set_type_inputs(inputs);
            let change = storage.replace_routine(
                storage.prepare_routine_edit(slot, txn.txid)?,
                definition,
                crate::storage::RoutineDependencies::Replace(dependencies.view()),
                txn.txid,
            )?;
            txn.record_routine_change(storage, change)?;
        }
    }
    for slot in 0..storage.rule_count() {
        let Some(rule) = storage.rule_slot_visible_to(slot, txn.txid) else {
            continue;
        };
        let dependencies = storage.snapshot_rule_dependencies(slot, txn.txid, arena)?;
        if !source.rewrites_rule(name, rule.definition_for(txn.txid), arena)?
            && !dependencies
                .entries()
                .iter()
                .any(|dependency| dependency.schema == old || dependency.referenced_schema == old)
        {
            continue;
        }
        let (change, _) = storage.alter_rule(
            storage.prepare_rule_edit(slot, txn.txid)?,
            crate::storage::RuleMetadataChange::Schema {
                old,
                new: name,
                arena,
            },
            txn.txid,
        )?;
        txn.record_catalog_change(storage, DdlUndo::RuleAltered(change))?;
    }
    for slot in 0..storage.policy_count() {
        let policy = storage.policy(slot);
        if policy.database != storage.current_database_oid() || !policy.visible_to(txn.txid) {
            continue;
        }
        let mut definition = policy.definition_for(txn.txid);
        let original_definition = definition;
        let mut changed = false;
        for expression in [&mut definition.using, &mut definition.with_check]
            .into_iter()
            .flatten()
        {
            changed |= rename_schema_qualified_sql(
                expression,
                &mut [],
                old,
                name,
                crate::sql::parser::StoredSqlKind::Expression,
                arena,
            )?;
        }
        let mut dependencies = storage.snapshot_policy_dependencies(slot, txn.txid, arena)?;
        changed |= dependencies.rename_schema(old, name);
        if !changed {
            continue;
        }
        let inputs = storage.relocate_stored_type_inputs(
            dependencies.type_inputs(),
            |section| {
                let (old, new) = match section {
                    crate::storage::StoredInputSection::PolicyUsing => (
                        original_definition.using.as_ref()?,
                        definition.using.as_ref()?,
                    ),
                    crate::storage::StoredInputSection::PolicyCheck => (
                        original_definition.with_check.as_ref()?,
                        definition.with_check.as_ref()?,
                    ),
                    _ => return None,
                };
                Some((
                    old.as_str(),
                    new.as_str(),
                    super::super::parser::StoredSqlKind::Expression,
                ))
            },
            dependencies.view(),
            arena,
        )?;
        dependencies.set_type_inputs(inputs);
        let mut roles = ArenaList::new(arena);
        for role in storage.policy_roles(slot, txn.txid).iter() {
            roles.push(*role).map_err(|_| arena_full())?;
        }
        let prior =
            storage.alter_policy(slot, definition, roles.as_slice(), &dependencies, txn.txid)?;
        txn.record_catalog_change(
            storage,
            DdlUndo::PolicyAltered {
                slot: slot as u32,
                prior,
            },
        )?;
    }
    for slot in 0..storage.matview_count() {
        let view = storage.matview_for(slot, txn.txid);
        if view.database != storage.current_database_oid() || !view.visible_to(txn.txid) {
            continue;
        }
        let mut sql = view.sql;
        let mut path = view.creation_path;
        crate::storage::rename_schema_path(&mut path, old, name)?;
        let changed = rename_schema_qualified_sql(
            &mut sql,
            &mut [],
            old,
            name,
            crate::sql::parser::StoredSqlKind::Statements,
            arena,
        )?;
        let dependencies = storage.snapshot_matview_dependencies(slot, txn.txid, arena)?;
        if changed
            || path != view.creation_path
            || dependencies
                .entries()
                .iter()
                .any(|dependency| dependency.schema == old || dependency.referenced_schema == old)
        {
            let change = storage.stage_matview_query_schema(
                storage.prepare_matview_edit(slot, txn.txid)?,
                old,
                name,
                txn.txid,
                arena,
            )?;
            txn.record_catalog_change(storage, DdlUndo::MatviewQueryChanged(change))?;
        }
    }
    // Capture each family before changing it: catalog iterators borrow storage,
    // while journal exhaustion must be able to undo the just-staged edit.
    let mut collations = ArenaList::new(arena);
    for entry in storage
        .collations_visible_to(txn.txid)
        .filter(|(_, definition)| definition.schema == old)
    {
        collations.push(entry).map_err(|_| arena_full())?;
    }
    for &(slot, mut definition) in collations.as_slice() {
        definition.schema = name;
        let prior = storage.alter_collation(slot, definition, txn.txid)?;
        txn.record_catalog_change(
            storage,
            DdlUndo::CollationAltered {
                slot: slot as u32,
                prior,
            },
        )?;
    }
    let mut conversions = ArenaList::new(arena);
    for entry in storage
        .conversions_visible_to(txn.txid)
        .filter(|(_, definition)| definition.schema == old)
    {
        conversions.push(entry).map_err(|_| arena_full())?;
    }
    for &(slot, mut definition) in conversions.as_slice() {
        definition.schema = name;
        let prior = storage.alter_conversion(slot, definition, txn.txid)?;
        txn.record_catalog_change(
            storage,
            DdlUndo::ConversionAltered {
                slot: slot as u32,
                prior,
            },
        )?;
    }
    let mut text_search = ArenaList::new(arena);
    for entry in storage
        .text_search_objects_visible_to(txn.txid)
        .filter(|(_, definition)| definition.schema() == old)
    {
        text_search.push(entry).map_err(|_| arena_full())?;
    }
    for &(slot, mut definition) in text_search.as_slice() {
        definition.rename(Some(name), None);
        let prior = storage.alter_text_search_object(slot, definition, txn.txid)?;
        txn.record_catalog_change(
            storage,
            DdlUndo::TextSearchAltered {
                slot: slot as u32,
                prior,
            },
        )?;
    }
    let mut operators = ArenaList::new(arena);
    for entry in storage
        .operators_visible_to(txn.txid)
        .filter(|(_, definition)| definition.schema == old)
    {
        operators.push(entry).map_err(|_| arena_full())?;
    }
    for &(slot, mut definition) in operators.as_slice() {
        definition.schema = name;
        let prior = storage.stage_operator_definition(slot, definition, txn.txid)?;
        txn.record_catalog_change(
            storage,
            DdlUndo::OperatorAltered {
                slot: slot as u32,
                prior,
            },
        )?;
    }
    let mut families = ArenaList::new(arena);
    for entry in storage
        .operator_families_visible_to(txn.txid)
        .filter(|(_, definition)| definition.schema == old)
    {
        families.push(entry).map_err(|_| arena_full())?;
    }
    for &(slot, mut definition) in families.as_slice() {
        definition.schema = name;
        let prior = storage.stage_operator_family_definition(slot, definition, txn.txid)?;
        txn.record_catalog_change(
            storage,
            DdlUndo::OperatorFamilyAltered {
                slot: slot as u32,
                prior,
            },
        )?;
    }
    let mut classes = ArenaList::new(arena);
    for entry in storage
        .operator_classes_visible_to(txn.txid)
        .filter(|(_, definition)| definition.schema == old)
    {
        classes.push(entry).map_err(|_| arena_full())?;
    }
    for &(slot, mut definition) in classes.as_slice() {
        definition.schema = name;
        let prior = storage.stage_operator_class_definition(slot, definition, txn.txid)?;
        txn.record_catalog_change(
            storage,
            DdlUndo::OperatorClassAltered {
                slot: slot as u32,
                prior,
            },
        )?;
    }
    for slot in 0..storage.extended_statistics_count() {
        let statistics = storage.extended_statistics(slot);
        if statistics.database != storage.current_database_oid() || !statistics.visible_to(txn.txid)
        {
            continue;
        }
        let mut definition = statistics.definition_for(txn.txid);
        if !rename_schema_name(&mut definition.schema, old, name) {
            continue;
        }
        let prior = storage.alter_extended_statistics(slot, definition, txn.txid)?;
        txn.record_catalog_change(
            storage,
            DdlUndo::StatisticsAltered {
                slot: slot as u32,
                prior,
            },
        )?;
    }
    for slot in 0..storage.comment_capacity() {
        if let Some(prior) = storage.stage_schema_comment_name(slot, old, name, txn.txid)? {
            txn.record_catalog_change(
                storage,
                DdlUndo::CommentIdentityChanged {
                    slot: slot as u32,
                    prior,
                },
            )?;
        }
    }
    Ok(())
}
