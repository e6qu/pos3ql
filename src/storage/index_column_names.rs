//! An index's column names, which PostgreSQL chooses once from its keys and
//! keeps through later renames of the table's columns, and which `ALTER
//! TABLE index RENAME COLUMN` changes. The table keeps each name that no
//! longer matches the one its index's keys would give, by index identity
//! and attribute number; identities are never reused, so an entry whose
//! index is gone names nothing.

use super::relation_identities::RelationIdentity;
use super::{DefinitionBacking, SqlName, TableDefBuilder, TableDefinition};
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql_err;

/// The most kept index column names one table holds.
pub(crate) const MAX_INDEX_COLUMN_NAMES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IndexColumnName {
    pub(crate) index: RelationIdentity,
    /// The index attribute, numbered from 1.
    pub(crate) attribute: u16,
    pub(crate) name: SqlName,
}

impl IndexColumnName {
    pub(crate) const EMPTY: Self = Self {
        index: RelationIdentity::FIRST,
        attribute: 0,
        name: SqlName::EMPTY,
    };
}

impl<B: DefinitionBacking> TableDefinition<B> {
    pub(crate) fn index_column_names(&self) -> &[IndexColumnName] {
        &self.index_column_names.as_ref()[..self.n_index_column_names]
    }

    /// The kept name of attribute `attribute` of the index `index`.
    pub(crate) fn index_column_name(
        &self,
        index: RelationIdentity,
        attribute: u16,
    ) -> Option<SqlName> {
        self.index_column_names()
            .iter()
            .find(|kept| kept.index == index && kept.attribute == attribute)
            .map(|kept| kept.name)
    }

    /// Whether every kept name is named, numbered from 1 and kept once.
    pub(crate) fn index_column_names_are_valid(&self) -> bool {
        self.n_index_column_names <= MAX_INDEX_COLUMN_NAMES
            && self.n_index_column_names <= self.index_column_names.as_ref().len()
            && self
                .index_column_names()
                .iter()
                .enumerate()
                .all(|(position, kept)| {
                    !kept.name.as_str().is_empty()
                        && kept.attribute >= 1
                        && usize::from(kept.attribute) <= super::MAX_INDEX_COLS
                        && !self.index_column_names()[..position].iter().any(|earlier| {
                            earlier.index == kept.index && earlier.attribute == kept.attribute
                        })
                })
    }
}

impl TableDefBuilder {
    /// Keeps `name` for attribute `attribute` of `index`, or forgets its kept
    /// name when `name` is `None`, the name its keys give.
    pub(crate) fn set_index_column_name(
        &mut self,
        index: RelationIdentity,
        attribute: u16,
        name: Option<SqlName>,
    ) -> Result<(), SqlError> {
        let count = self.n_index_column_names;
        let position = self.index_column_names[..count]
            .iter()
            .position(|kept| kept.index == index && kept.attribute == attribute);
        match (position, name) {
            (Some(position), Some(name)) => self.index_column_names[position].name = name,
            (Some(position), None) => {
                self.index_column_names
                    .copy_within(position + 1..count, position);
                self.n_index_column_names -= 1;
                self.index_column_names[self.n_index_column_names] = IndexColumnName::EMPTY;
            }
            (None, Some(name)) => {
                if count == MAX_INDEX_COLUMN_NAMES {
                    return Err(sql_err!(
                        sqlstate::PROGRAM_LIMIT_EXCEEDED,
                        "table \"{}\" keeps more than {} renamed index column names",
                        self.name.as_str(),
                        MAX_INDEX_COLUMN_NAMES
                    ));
                }
                self.index_column_names[count] = IndexColumnName {
                    index,
                    attribute,
                    name,
                };
                self.n_index_column_names += 1;
            }
            (None, None) => {}
        }
        Ok(())
    }

    /// Forgets the kept names of indexes `live` does not name.
    pub(crate) fn retain_index_column_names(&mut self, live: impl Fn(RelationIdentity) -> bool) {
        let mut count = 0;
        for position in 0..self.n_index_column_names {
            let kept = self.index_column_names[position];
            if live(kept.index) {
                self.index_column_names[count] = kept;
                count += 1;
            }
        }
        self.index_column_names[count..self.n_index_column_names].fill(IndexColumnName::EMPTY);
        self.n_index_column_names = count;
    }
}
