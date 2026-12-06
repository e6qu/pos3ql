//! SQL relation identities use durable creation stamps, never reusable slots.

use core::num::NonZeroU32;

use super::Storage;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql_err;

pub(crate) const MAX_RELATION_GENERATION: u64 = 9_999_999;
pub(crate) const FIRST_RELATION_OID: i32 = super::OidBand::Relation.base();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RelationIdentity(NonZeroU32);

impl RelationIdentity {
    /// The first relation generation, an empty slot's placeholder.
    pub(crate) const FIRST: Self = Self(NonZeroU32::MIN);

    pub(crate) fn parse(created_at: u64) -> Option<Self> {
        if created_at > MAX_RELATION_GENERATION {
            return None;
        }
        NonZeroU32::new(u32::try_from(created_at).ok()?).map(Self)
    }

    pub(crate) fn created_at(self) -> u64 {
        u64::from(self.0.get())
    }

    pub(crate) fn oid(self) -> i32 {
        FIRST_RELATION_OID + self.0.get() as i32
    }

    pub(crate) fn companion_oid(self, first: i32) -> i32 {
        first + self.0.get() as i32
    }
}

impl<B: super::DefinitionBacking> super::TableDefinition<B> {
    pub(crate) fn column_index_identity(&self, column: usize) -> Option<RelationIdentity> {
        let attribute = usize::from(self.attributes.number(column)? - 1);
        self.inline_index_identities.as_ref()[attribute]
    }

    pub(crate) fn implicit_index_identities(
        &self,
    ) -> impl Iterator<Item = Option<RelationIdentity>> + '_ {
        self.inline_index_identities.as_ref()[..usize::from(self.attributes.count)]
            .iter()
            .zip(self.attributes.slots.as_ref())
            .filter_map(|(identity, slot)| match *slot {
                super::column_attributes::AttributeSlot::Live(column)
                    if self.columns.as_ref()[usize::from(column)].primary
                        || self.columns.as_ref()[usize::from(column)].unique =>
                {
                    Some(*identity)
                }
                _ => None,
            })
            .chain(self.uniques().iter().map(|key| key.index_identity))
            .chain(self.exclusions().iter().map(|key| key.index_identity))
    }

    pub(crate) fn table_index_identities(
        &self,
    ) -> impl Iterator<Item = Option<RelationIdentity>> + '_ {
        self.implicit_index_identities()
            .chain(self.has_toast.then_some(self.toast_index_identity))
    }

    /// Visits each primary key and unique constraint's index: its identity
    /// (none until reserved), key columns, whether it is checked
    /// immediately, and whether it is the primary key.
    pub(crate) fn for_each_key_index(
        &self,
        mut visit: impl FnMut(Option<RelationIdentity>, &[u16], bool, bool),
    ) {
        for (column, metadata) in self.columns().iter().enumerate() {
            if metadata.primary || metadata.unique {
                visit(
                    self.column_index_identity(column),
                    &[column as u16],
                    true,
                    metadata.primary,
                );
            }
        }
        for key in self.uniques() {
            visit(
                key.index_identity,
                key.columns(),
                !key.timing.is_deferrable(),
                key.kind.is_primary(),
            );
        }
    }

    pub(crate) fn implicit_index_oid(&self, position: usize) -> i32 {
        self.columns()
            .iter()
            .enumerate()
            .filter(|(_, column)| column.primary || column.unique)
            .map(|(column, _)| self.column_index_identity(column))
            .chain(self.uniques().iter().map(|key| key.index_identity))
            .chain(self.exclusions().iter().map(|key| key.index_identity))
            .nth(position)
            .flatten()
            .expect("admitted implicit index has a durable identity")
            .oid()
    }
}

impl super::TableDefBuilder {
    pub(crate) fn take_column_index_identity(&mut self, column: usize) -> Option<RelationIdentity> {
        let attribute = usize::from(self.attributes.number(column)? - 1);
        self.inline_index_identities[attribute].take()
    }

    pub(crate) fn implicit_index_identities_mut(
        &mut self,
    ) -> impl Iterator<Item = &mut Option<RelationIdentity>> {
        self.index_identities_mut(false)
    }

    pub(crate) fn table_index_identities_mut(
        &mut self,
    ) -> impl Iterator<Item = &mut Option<RelationIdentity>> {
        self.index_identities_mut(true)
    }

    fn index_identities_mut(
        &mut self,
        include_toast: bool,
    ) -> impl Iterator<Item = &mut Option<RelationIdentity>> {
        let columns = &self.columns;
        self.inline_index_identities[..usize::from(self.attributes.count)]
            .iter_mut()
            .zip(&self.attributes.slots)
            .filter_map(move |(identity, slot)| match *slot {
                super::column_attributes::AttributeSlot::Live(column)
                    if columns[usize::from(column)].primary
                        || columns[usize::from(column)].unique =>
                {
                    Some(identity)
                }
                _ => None,
            })
            .chain(
                self.uniques[..self.n_uniques]
                    .iter_mut()
                    .map(|key| &mut key.index_identity),
            )
            .chain(
                self.exclusions[..self.n_exclusions]
                    .iter_mut()
                    .map(|key| &mut key.index_identity),
            )
            .chain((include_toast && self.has_toast).then_some(&mut self.toast_index_identity))
    }
}

impl Storage {
    /// A new relation stamp, for an index PostgreSQL drops and creates again
    /// under a new OID.
    pub(crate) fn reserve_relation_identity(&self) -> Result<RelationIdentity, SqlError> {
        RelationIdentity::parse(
            self.catalog_sequence
                .next_bounded(MAX_RELATION_GENERATION, "relation")?,
        )
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "bounded creation stamp is not a relation identity"
            )
        })
    }

    pub(crate) fn reserve_table_catalog_identities(
        &self,
        definition: &mut super::TableDefBuilder,
    ) -> Result<(), SqlError> {
        self.reserve_declared_table_catalog_identities(definition, None, false)
    }

    /// Reserves a table's missing identities, numbering its NOT NULL, key and
    /// exclusion constraints and key indexes as `declared` when given;
    /// `creating` when the table itself is new.
    pub(crate) fn reserve_declared_table_catalog_identities(
        &self,
        definition: &mut super::TableDefBuilder,
        declared: Option<&super::ConstraintDeclarationOrder>,
        creating: bool,
    ) -> Result<(), SqlError> {
        Self::validate_inline_key_names(definition)?;
        definition.prune_expression_dependencies();
        self.reserve_constraint_identities(definition, declared, creating)?;
        definition.has_toast |= definition
            .columns()
            .iter()
            .any(|column| column.ctype.typlen() == -1);
        if !definition.has_toast {
            definition.toast_index_identity = None;
        }
        for (identity, slot) in definition
            .inline_index_identities
            .iter_mut()
            .zip(&definition.attributes.slots)
        {
            let active = match *slot {
                super::column_attributes::AttributeSlot::Live(column) => {
                    definition.columns[usize::from(column)].primary
                        || definition.columns[usize::from(column)].unique
                }
                _ => false,
            };
            if !active {
                *identity = None;
            }
        }
        // PostgreSQL creates the primary key's index first, then the other
        // key and exclusion indexes.
        let next = || {
            RelationIdentity::parse(
                self.catalog_sequence
                    .next_bounded(MAX_RELATION_GENERATION, "relation")?,
            )
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "bounded creation stamp is not a relation identity"
                )
            })
        };
        super::constraint_identities::for_each_key_in_creation_order(
            definition,
            declared,
            |item| {
                match item {
                    super::constraint_identities::CreationItem::Key(_, identity) => {
                        if identity.is_none() {
                            *identity = Some(next()?);
                        }
                    }
                    super::constraint_identities::CreationItem::IndexCopy(stamp) => {
                        stamp.set(Some(next()?));
                    }
                }
                Ok(())
            },
        )?;
        for identity in definition.table_index_identities_mut() {
            if identity.is_none() {
                *identity = Some(
                    RelationIdentity::parse(
                        self.catalog_sequence
                            .next_bounded(MAX_RELATION_GENERATION, "relation")?,
                    )
                    .expect("bounded creation stamp is a relation identity"),
                );
            }
        }
        Self::resolve_pending_referenced_indexes(definition)?;
        // A dropped or recreated key takes its CLUSTER and replica identity
        // marks with it, as dropping an index clears them in PostgreSQL.
        let mut marks = definition.key_index_marks;
        for mark in [&mut marks.clustered, &mut marks.replica_identity] {
            if mark.is_some_and(|mark| {
                !definition
                    .key_index_identities()
                    .any(|identity| identity == mark)
            }) {
                *mark = None;
            }
        }
        definition.key_index_marks = marks;
        Ok(())
    }

    /// A foreign key referencing a key its own statement creates on the
    /// same table depends on that key's index, now that it has an identity:
    /// the primary key, or the oldest immediate unique key over exactly the
    /// referenced columns (PostgreSQL's `transformFkeyCheckAttrs`).
    fn resolve_pending_referenced_indexes(
        definition: &mut super::TableDefBuilder,
    ) -> Result<(), SqlError> {
        for position in 0..definition.n_fkeys {
            let foreign_key = definition.fkeys[position];
            let primary = match foreign_key.referenced_index {
                super::ReferencedIndex::Index(_) => continue,
                super::ReferencedIndex::PendingPrimaryKey => true,
                super::ReferencedIndex::PendingKey => false,
            };
            if foreign_key.parent_schema != definition.schema
                || foreign_key.parent != definition.name
            {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "foreign key \"{}\" has no referenced index",
                    foreign_key.name.as_str()
                ));
            }
            let referenced = foreign_key.parent_cols();
            let mut chosen: Option<RelationIdentity> = None;
            definition.for_each_key_index(|identity, columns, immediate, is_primary| {
                let matches = if primary {
                    is_primary
                } else {
                    immediate
                        && columns.len() == referenced.len()
                        && referenced.iter().all(|column| columns.contains(column))
                };
                if matches
                    && let Some(identity) = identity
                    && chosen.is_none_or(|best| identity.created_at() < best.created_at())
                {
                    chosen = Some(identity);
                }
            });
            let chosen = chosen.ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "foreign key \"{}\" has no referenced index",
                    foreign_key.name.as_str()
                )
            })?;
            definition.fkeys[position].referenced_index = super::ReferencedIndex::Index(chosen);
        }
        Ok(())
    }

    pub(super) fn validate_table_catalog_identities<B: super::DefinitionBacking>(
        &self,
        definition: &super::TableDefinition<B>,
        owner_birth: u64,
    ) -> Result<(), SqlError> {
        Self::validate_inline_key_names(definition)?;
        super::validate_constraint_lifetimes(definition.constraint_identities(), owner_birth)?;
        if !definition.key_index_marks_valid() {
            return Err(sql_err!(
                sqlstate::DATA_EXCEPTION,
                "saved CLUSTER or replica identity mark names no key index"
            ));
        }
        for (position, identity) in definition.table_index_identities().enumerate() {
            let identity = identity.ok_or_else(|| {
                sql_err!(
                    sqlstate::DATA_EXCEPTION,
                    "saved implicit index has no creation identity"
                )
            })?;
            if definition
                .table_index_identities()
                .take(position)
                .any(|earlier| earlier == Some(identity))
            {
                return Err(sql_err!(
                    sqlstate::DATA_EXCEPTION,
                    "saved implicit index creation identity is duplicated"
                ));
            }
        }
        if let Some(foreign_key) = definition
            .fkeys()
            .iter()
            .find(|foreign_key| foreign_key.referenced_index.identity().is_none())
        {
            return Err(sql_err!(
                sqlstate::DATA_EXCEPTION,
                "saved foreign key \"{}\" has no referenced index",
                foreign_key.name.as_str()
            ));
        }
        for identity in definition.table_index_identities().flatten() {
            self.catalog_sequence.observe(identity.created_at());
        }
        for identity in definition.constraint_identities().flatten() {
            self.catalog_sequence.observe(identity.created_at());
        }
        Ok(())
    }
}

impl Storage {
    /// Recovery has exclusive startup access. A fixed bitmap checks one stamp
    /// range at a time, without reserving memory proportional to catalog churn.
    pub(crate) fn validate_restored_relation_identities(
        &self,
        saved_sequence: u64,
    ) -> Result<(), SqlError> {
        const WORDS: usize = 1024;
        const WIDTH: u64 = (WORDS * u64::BITS as usize) as u64;
        let indexes = self.index_catalog();
        let types = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        let views = self.view_rule_catalog();
        let sequences = self.sequence_catalog();
        self.validate_restored_key_names(super::RelationNameSources {
            indexes: &indexes,
            views: &views.views,
            sequences: &sequences.definitions,
            composites: &types.composites,
        })?;
        for (_, database) in self.databases_visible_to(0) {
            // Inspect one range even when a corrupt manifest claims no reservations.
            let last = saved_sequence.clamp(1, MAX_RELATION_GENERATION);
            for first in (1..=last).step_by(WIDTH as usize) {
                let mut seen = [0u64; WORDS];
                let mut check = |created_at: u64| -> Result<(), SqlError> {
                    if RelationIdentity::parse(created_at).is_none() || created_at > saved_sequence
                    {
                        return Err(sql_err!(
                            sqlstate::DATA_EXCEPTION,
                            "restored relation creation identity is invalid"
                        ));
                    }
                    if !(first..first + WIDTH).contains(&created_at) {
                        return Ok(());
                    }
                    let offset = (created_at - first) as usize;
                    let bit = 1u64 << (offset % u64::BITS as usize);
                    let word = &mut seen[offset / u64::BITS as usize];
                    if *word & bit != 0 {
                        return Err(sql_err!(
                            sqlstate::DATA_EXCEPTION,
                            "restored relation creation identity is duplicated"
                        ));
                    }
                    *word |= bit;
                    Ok(())
                };
                for (slot, table) in self.tables.iter().enumerate() {
                    let identity = table.identity();
                    if slot == self.large_object_page_table()
                        || identity.database != database.oid
                        || identity.existence == super::CatalogDdlState::Absent
                    {
                        continue;
                    }
                    check(identity.created_at)?;
                    let definition = table.definition();
                    if definition.has_toast {
                        let toast = definition.toast_index_identity.ok_or_else(|| {
                            sql_err!(
                                sqlstate::DATA_EXCEPTION,
                                "restored TOAST index has no identity"
                            )
                        })?;
                        let owner = super::CatalogPosition::new(slot, identity.created_at)?;
                        if !indexes.iter().any(|index| {
                            index.database == database.oid
                                && index.ddl_state != super::CatalogDdlState::Absent
                                && index.relation == super::IndexRelationSource::Toast(owner)
                                && index.created_at == toast.created_at()
                        }) {
                            check(toast.created_at())?;
                        }
                    }
                    // An implicit key and its materialized backing catalog
                    // entry describe one relation only when their key agrees.
                    let backing = |identity: RelationIdentity,
                                   name: Option<super::SqlName>,
                                   columns: &[u16],
                                   unique: bool| {
                        indexes.iter().any(|index| {
                            index.database == database.oid
                                && index.ddl_state != super::CatalogDdlState::Absent
                                && index.relation == super::IndexRelationSource::Table
                                && index.created_at == identity.created_at()
                                && index.schema == definition.schema
                                && index.table == definition.name
                                && Some(index.name) == name
                                && index.unique == unique
                                && index.n_cols == columns.len()
                                && index.columns[..index.n_cols] == *columns
                                && index.expressions[..index.n_cols]
                                    .iter()
                                    .all(Option::is_none)
                        })
                    };
                    for (column, _) in definition
                        .columns()
                        .iter()
                        .enumerate()
                        .filter(|(_, column)| column.primary || column.unique)
                    {
                        let identity =
                            definition.column_index_identity(column).ok_or_else(|| {
                                sql_err!(
                                    sqlstate::DATA_EXCEPTION,
                                    "restored inline index has no identity"
                                )
                            })?;
                        if !backing(
                            identity,
                            definition.column_key_name(column),
                            &[column as u16],
                            true,
                        ) {
                            check(identity.created_at())?;
                        }
                    }
                    for key in definition.uniques() {
                        let identity = key.index_identity.ok_or_else(|| {
                            sql_err!(
                                sqlstate::DATA_EXCEPTION,
                                "restored unique index has no identity"
                            )
                        })?;
                        if !backing(identity, Some(key.name), key.columns(), true) {
                            check(identity.created_at())?;
                        }
                    }
                    for key in definition.exclusions() {
                        let identity = key.index_identity.ok_or_else(|| {
                            sql_err!(
                                sqlstate::DATA_EXCEPTION,
                                "restored exclusion index has no identity"
                            )
                        })?;
                        let backed = indexes.iter().any(|index| {
                            index.database == database.oid
                                && index.ddl_state != super::CatalogDdlState::Absent
                                && index.relation == super::IndexRelationSource::Table
                                && index.created_at == identity.created_at()
                                && index.schema == definition.schema
                                && index.table == definition.name
                                && index.name == key.name
                                && !index.unique
                                && index.n_cols == key.len()
                                && key.elements().enumerate().all(|(position, element)| {
                                    match element {
                                        super::ExclusionElement::Column(column) => {
                                            index.expressions[position].is_none()
                                                && index.columns[position] == column
                                        }
                                        super::ExclusionElement::Expression(text) => index
                                            .expressions[position]
                                            .as_ref()
                                            .is_some_and(|stored| stored.as_str() == text),
                                    }
                                })
                        });
                        if !backed {
                            check(identity.created_at())?;
                        }
                    }
                }
                for index in indexes.iter().filter(|index| {
                    index.database == database.oid
                        && index.ddl_state != super::CatalogDdlState::Absent
                }) {
                    check(index.created_at)?;
                }
                for view in views.views.iter().filter(|view| {
                    view.database == database.oid
                        && view.ddl_state != super::CatalogDdlState::Absent
                }) {
                    check(view.created_at)?;
                }
                for sequence in sequences.definitions.iter().filter(|sequence| {
                    sequence.database == database.oid
                        && sequence.ddl_state != super::CatalogDdlState::Absent
                }) {
                    check(sequence.created_at)?;
                }
                for composite in types.composites.iter().filter(|composite| {
                    composite.database == database.oid
                        && composite.ddl_state != super::CatalogDdlState::Absent
                }) {
                    check(composite.created_at)?;
                }
            }
        }
        Ok(())
    }
}
