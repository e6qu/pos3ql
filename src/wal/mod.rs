//! Preallocated, checksummed write-ahead log and recovery codec.

pub(crate) mod crc32c;

use crate::mem::mutex::{Mutex, MutexGuard};
use crate::sql::eval::sqlstate;
use core::sync::atomic::{AtomicU32, Ordering};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

use crate::config::Config;
use crate::mem::budget::{Budget, BudgetError};
use crate::mem::buffer::FixedBuf;
use crate::sql::eval::SqlError;
use crate::sql::types::ColType;
use crate::sql_err;
use crate::storage::{
    CheckConstraint, ColumnDefault, ColumnMeta, ColumnSet, ColumnStatistics, DefinitionBacking,
    DependencyClass, ExtendedStatisticsData, ExtendedStatisticsMcv, FkAction, ForeignKey,
    MAX_COLUMNS, MAX_INDEX_COLS, MAX_RELATION_COLUMNS, OwnedDatum, PartitionBound,
    PartitionBoundValue, PartitionDef, PartitionStrategy, RoleAttributes,
    SerializedStoredQueryDependency, SqlName, StoredDependencyIdentity, StoredQueryDependencies,
    TableDef, TableDefBuilder, TableDefinition, TableStatistics, UniqueKey,
};
use crate::util::StackStr;

use crc32c::crc32c;

thread_local! {
    /// The journal position of the last commit the calling thread journaled
    /// since [`begin_thread_commits`], or 0.
    static THREAD_COMMIT_LSN: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Starts recording the commits the calling thread journals. A statement
/// step runs on one thread, so what it records is the step's own commits.
pub(crate) fn begin_thread_commits() {
    THREAD_COMMIT_LSN.with(|lsn| lsn.set(0));
}

/// The journal position of the last commit the calling thread journaled
/// since [`begin_thread_commits`].
pub(crate) fn thread_commit_lsn() -> Option<u64> {
    Some(THREAD_COMMIT_LSN.with(core::cell::Cell::get)).filter(|lsn| *lsn != 0)
}

/// On-disk record header length shared by recovery and logical decoding.
pub(crate) const HEADER_LEN: usize = 24;
pub(crate) const RECORD_VERSION: u8 = 39;

/// One contiguous, committed journal range ready for immutable publication.
/// Construction is private to the journal, so callers cannot pair an LSN with
/// offsets from another batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommittedBatch {
    first_lsn: u64,
    start: u64,
    end: u64,
}

impl CommittedBatch {
    pub(crate) const fn first_lsn(self) -> u64 {
        self.first_lsn
    }

    pub(crate) const fn byte_len(self) -> usize {
        (self.end - self.start) as usize
    }

    pub(crate) const fn start(self) -> u64 {
        self.start
    }
}
#[cfg(test)]
const TABLE_STATISTICS_V3: u8 = u8::MAX - 1;
#[cfg(test)]
const TABLE_STATISTICS_V4: u8 = u8::MAX - 2;
#[cfg(test)]
const TABLE_STATISTICS_V5: u8 = 251;
#[cfg(test)]
const TABLE_STATISTICS_V6: u8 = 250;
/// Each analyzed column carries the creation stamp of the index whose key it
/// is (0 for a table column) and its value distribution's bytes, after the
/// relation's heap and all-visible page counts.
const TABLE_STATISTICS_V7: u8 = 249;
/// An index's OID, relation pages and tuples, then its layout's pages,
/// height, leaves and table row changes.
const INDEX_RELATION_COUNTS_BYTES: usize = 4 + 4 + 4 + 8 + 4 + 8 + 8;
/// Format, validity, rows, width, generation, pages, all-visible pages and
/// the column count.
const STATISTICS_HEADER: usize = 1 + 1 + 8 + 4 + 8 + 8 + 8 + 2;

// One registry defines both durable discriminants and startup recognition.
macro_rules! wal_record_kinds {
    ($( $(#[$attribute:meta])* $name:ident = $value:literal; )*) => {
        $( $(#[$attribute])* const $name: u8 = $value; )*
        fn record_kind_known(kind: u8) -> bool {
            matches!(kind, $( $name )|*)
        }
        const _: () = {
            let kinds = [$( $value ),*];
            let mut index = 0;
            while index < kinds.len() {
                assert!(kinds[index] != 0, "zero WAL kind");
                let mut previous = 0;
                while previous < index {
                    assert!(kinds[index] != kinds[previous], "duplicate WAL kind");
                    previous += 1;
                }
                index += 1;
            }
        };
    };
}

wal_record_kinds! {
    KIND_CREATE = 1;
    KIND_DROP = 2;
    KIND_UPSERT = 3;
    KIND_DELETE = 4;
    KIND_CREATE_VIEW = 5;
    KIND_DROP_VIEW = 6;
    KIND_CREATE_INDEX = 7;
    KIND_DROP_INDEX = 8;
    KIND_CREATE_SCHEMA = 10;
    KIND_DROP_SCHEMA = 11;
    KIND_SET_TABLE_SCHEMA = 12;
    KIND_DROP_FK = 13;
    KIND_CREATE_MATVIEW = 14;
    KIND_DROP_MATVIEW = 15;
    KIND_SET_MATVIEW_POPULATED = 16;
    KIND_CREATE_SEQUENCE = 17;
    KIND_DROP_SEQUENCE = 18;
    KIND_SEQUENCE_ADVANCE = 19;
    KIND_COMMENT = 20;
    KIND_CREATE_DOMAIN = 21;
    KIND_DROP_DOMAIN = 22;
    KIND_CREATE_ENUM = 23;
    KIND_DROP_ENUM = 24;
    KIND_RENAME_ENUM = 25;
    KIND_ANALYZE = 26;
    KIND_UPSERT_ROLE = 27;
    KIND_DROP_ROLE = 28;
    KIND_UPSERT_ROLE_MEMBERSHIP = 29;
    KIND_DROP_ROLE_MEMBERSHIP = 30;
    KIND_SET_OBJECT_OWNER = 31;
    KIND_SET_OBJECT_ACL = 32;
    KIND_REWRITE_TABLE = 33;
    KIND_SET_DEFAULT_ACL = 34;
/// Retains reservations consumed by coalesced metadata changes, including
/// create-and-remove sequences that leave no live catalog row.
    KIND_CATALOG_RESERVATION = 157;
    KIND_SET_PARTITION_TRIGGER = 158;
    KIND_SET_BUILTIN_ROUTINE = 159;
/// Trigger alterations carry the trigger's `WHEN` condition, which a column or
/// schema rename rewrites. Kind 57, without the condition, is rejected.
    KIND_ALTER_TRIGGER_V2 = 160;
/// Index alterations carry the complete key expressions and predicate, which
/// column, table and schema renames rewrite. Kind 71, with only the mutable
/// settings, is rejected.
    KIND_ALTER_INDEX_DEFINITION_V2 = 161;
/// Foreign-data wrappers name their handler and validator by routine OID.
/// Kind 115, with only a postgres_fdw flag, is rejected.
    KIND_SET_FOREIGN_DATA_WRAPPER_V2 = 171;
// Publication records carry the typed ordinary-descendant selection added
// after the original record layout. New kinds make older bytes fail recovery
// loudly instead of being reinterpreted as a different catalog contract.
    KIND_CREATE_PUBLICATION_V2 = 128;
    KIND_DROP_PUBLICATION = 36;
    KIND_ALTER_PUBLICATION_V2 = 129;
/// Recovery-only state transition emitted after an unclean startup. It makes
/// the in-memory reset of every unlogged relation durable across later clean
/// restarts without exposing the reset through logical replication.
    KIND_RESET_UNLOGGED_RELATIONS = 130;
/// User-defined logical decoding message. It is durable engine WAL but has no
/// storage replay effect; pgoutput consumes it in command order.
    KIND_LOGICAL_MESSAGE = 131;
    KIND_BRIN_MAINTENANCE = 132;
/// Text-search definitions retain two-byte catalog positions.
    KIND_SET_TEXT_SEARCH = 133;
/// Wide relation column sets. V2 publication alterations and original trigger
/// records remain readable as one-word sets; V2 publication creation is rejected.
    KIND_CREATE_PUBLICATION_V3 = 139;
    KIND_ALTER_PUBLICATION_V3 = 140;
    KIND_CREATE_TRIGGER_V2 = 141;
/// Routine result counts widened from one byte to PostgreSQL's tuple width.
    KIND_CREATE_ROUTINE_V2 = 142;
    KIND_CREATE_COMPOSITE_V2 = 143;
/// View columns carry their names, types and defaults. Kinds 5 and 126,
/// whose columns have no types, are rejected.
    KIND_CREATE_VIEW_V2 = 144;
    KIND_SET_VIEW_COLUMNS_V2 = 145;
/// Policy role counts widened from one byte to the configured role catalog.
/// Kind 69 remains decodable so existing journals retain their durable meaning.
    KIND_SET_POLICY_V2 = 146;
/// Enum label counts widened from one byte to the startup-configured capacity.
/// Kinds 23 and 147 are rejected; only the current enum kind is decoded.
    KIND_CREATE_ENUM_V2 = 147;
    KIND_CREATE_ENUM_V3 = 149;
    KIND_ANALYZE_EXTENDED_STATISTICS_V2 = 150;
    KIND_ANALYZE_EXTENDED_STATISTICS_V3 = 180;
/// One index's `pg_class.relpages` and `reltuples` and page layout, written
/// in place like PostgreSQL's `vac_update_relstats`.
    KIND_INDEX_RELATION_COUNTS = 181;
    KIND_CREATE_DOMAIN_TYPED = 151;
    KIND_CREATE_VIEW_BOUND = 152;
    KIND_UPSERT_V2 = 153;
    KIND_CREATE_TYPED = 154;
    KIND_PREPARED_CATALOG_ROW = 155;
    KIND_SET_RELATION_INDEX_HINT = 156;
    KIND_SET_PUBLICATION_OWNER = 43;
    KIND_RENAME_PUBLICATION = 44;
    KIND_CREATE_ROUTINE = 45;
    KIND_DROP_ROUTINE = 46;
    KIND_ALTER_ROUTINE_IDENTITY = 47;
    KIND_ALTER_DOMAIN_IDENTITY = 48;
    KIND_RENAME_INDEX = 49;
    KIND_CREATE_SUBSCRIPTION = 50;
    KIND_DROP_SUBSCRIPTION = 51;
    KIND_ADVANCE_SUBSCRIPTION = 52;
    KIND_SET_SUBSCRIPTION_ENABLED = 53;
    KIND_ALTER_SUBSCRIPTION = 54;
    KIND_CREATE_TRIGGER = 55;
    KIND_DROP_TRIGGER = 56;
    KIND_ALTER_TRIGGER = 57;
    KIND_CREATE_COMPOSITE = 58;
    KIND_DROP_COMPOSITE = 59;
    KIND_ALTER_ENUM_IDENTITY = 60;
    KIND_ALTER_COMPOSITE_IDENTITY = 148;
    KIND_SET_SUBSCRIPTION_BOOTSTRAP = 61;
    KIND_RESET_SUBSCRIPTION_RELATIONS = 62;
    KIND_ADD_SUBSCRIPTION_RELATION = 63;
    KIND_FAIL_SUBSCRIPTION = 65;
    KIND_SET_SUBSCRIPTION_OWNER = 66;
    KIND_RENAME_SUBSCRIPTION = 67;
    KIND_ALTER_REPLICATION_SLOT = 68;
    KIND_SET_POLICY = 69;
    KIND_DROP_POLICY = 70;
    KIND_ALTER_INDEX_DEFINITION = 71;
    KIND_CREATE_TABLESPACE = 72;
    KIND_ALTER_TABLESPACE = 73;
    KIND_DROP_TABLESPACE = 74;
    KIND_SET_EXTENDED_STATISTICS = 75;
    KIND_DROP_EXTENDED_STATISTICS = 76;
    KIND_ANALYZE_EXTENDED_STATISTICS = 77;
    KIND_UPSERT_EXTENSION = 78;
    KIND_DROP_EXTENSION = 79;
    KIND_SET_EXTENSION_DEPENDENCY = 80;
    KIND_SET_SEQUENCE_SCHEMA = 81;
    KIND_SET_VIEW_SCHEMA = 82;
    KIND_SET_EXTENSION_CONFIG = 83;
    KIND_SET_ROLE_SETTING = 84;
    KIND_SET_COLUMN_ACL = 85;
    KIND_SET_CAST = 86;
    KIND_DROP_CAST = 87;
    KIND_SET_OPERATOR = 88;
    KIND_DROP_OPERATOR = 89;
    KIND_SET_OPERATOR_FAMILY = 90;
    KIND_DROP_OPERATOR_FAMILY = 91;
    KIND_SET_OPERATOR_CLASS = 92;
    KIND_DROP_OPERATOR_CLASS = 93;
    KIND_CREATE_DATABASE = 94;
    KIND_ALTER_DATABASE = 95;
    KIND_DROP_DATABASE = 96;
    KIND_SET_SYSTEM_SETTING = 97;
    KIND_DATABASE_SCOPE = 98;
    KIND_SET_COLLATION = 99;
    KIND_DROP_COLLATION = 100;
    KIND_SET_CONVERSION = 101;
    KIND_DROP_CONVERSION = 102;
    KIND_SET_EVENT_TRIGGER = 103;
    KIND_DROP_EVENT_TRIGGER = 104;
    KIND_SET_RULE = 105;
    KIND_DROP_RULE = 106;
    KIND_SET_PARAMETER_ACL = 123;
    KIND_PREPARE_TRANSACTION = 107;
    KIND_COMMIT_PREPARED = 108;
    KIND_ROLLBACK_PREPARED = 109;
    KIND_PREPARED_LOCKS = 110;
    KIND_DROP_TEXT_SEARCH = 112;
    KIND_CREATE_LARGE_OBJECT = 113;
    KIND_DROP_LARGE_OBJECT = 114;
    KIND_SET_FOREIGN_DATA_WRAPPER = 115;
    KIND_SET_FOREIGN_SERVER = 116;
    KIND_SET_USER_MAPPING = 117;
    KIND_SET_FOREIGN_TABLE = 118;
    KIND_CREATE_ACCESS_METHOD = 119;
    KIND_RENAME_VIEW = 120;
    KIND_DROP_ACCESS_METHOD = 121;
    KIND_RENAME_ROLE = 122;
    KIND_RENAME_SEQUENCE = 124;
    KIND_RENAME_SCHEMA = 125;
    KIND_SET_VIEW_COLUMNS = 126;
    KIND_SET_VIEW_OPTIONS = 127;
/// A durable transaction boundary. Logical replication may expose only the
/// records preceding one of these markers.
    KIND_COMMIT = 37;
    KIND_CREATE_REPLICATION_SLOT = 38;
    KIND_DROP_REPLICATION_SLOT = 39;
    KIND_ADVANCE_REPLICATION_SLOT = 40;
    KIND_TRUNCATE = 41;
    KIND_TRUNCATE_WIDE = 134;
}

/// A table definition is an independently versioned payload inside the
/// object-native logical WAL. Replays reject a definition from an incompatible
/// schema instead of assigning later bytes to a different column property.
const TABLE_DEF_PAYLOAD_VERSION: u8 = 30;
const DOMAIN_PAYLOAD_VERSION: u8 = 250;
const NO_DOMAIN_BASE_CREATION: u32 = 0;

fn access_class_has_oid(class: u8) -> bool {
    class == crate::storage::AccessClass::Routine as u8
        || class == crate::storage::AccessClass::LargeObject as u8
        || class == crate::storage::AccessClass::BuiltinRoutine as u8
}

fn table_needs_typed_journal<B: DefinitionBacking>(def: &TableDefinition<B>) -> bool {
    def.columns().iter().any(|column| {
        column
            .default
            .expression()
            .is_some_and(|source| crate::sql::enum_values::checks::is_bound(source.as_str()))
    })
}

fn domain_needs_typed_journal(def: &crate::storage::DomainDef) -> bool {
    def.default_expr
        .is_some_and(|source| crate::sql::enum_values::checks::is_bound(source.as_str()))
        || def.checks().iter().any(|check| {
            crate::sql::domain_check::split(check.expression.as_str())
                .is_ok_and(|(_, source)| crate::sql::enum_values::checks::is_bound(source))
        })
        || (def.base_user_type.is_some() && matches!(def.base, ColType::Array(_)))
}

/// A domain's direct enum/composite base uses its durable catalog slot during
/// replay. Names are catalog projections and can change after an older domain
/// image was written.
fn domain_base_creation(def: &crate::storage::DomainDef) -> Option<u32> {
    match (def.base_user_type, def.base) {
        (Some(_), ColType::Enum(creation) | ColType::Composite(creation)) => {
            creation.map(|creation| creation.created_at() as u32)
        }
        (Some(_), ColType::Array(element)) => element
            .user_type_identity()
            .map(|creation| creation.created_at() as u32),
        (None, _) => Some(NO_DOMAIN_BASE_CREATION),
        (Some(_), _) => None,
    }
}

/// SQLSTATE 53100 disk_full.
const JOURNAL_FULL: &str = "53100";

fn append_stored_dependency_name(buffer: &mut FixedBuf, name: &str) -> bool {
    name.len() <= u8::MAX as usize
        && buffer.append(&[name.len() as u8])
        && buffer.append(name.as_bytes())
}

fn append_column_set(buffer: &mut FixedBuf, columns: ColumnSet) -> bool {
    columns
        .words()
        .iter()
        .all(|word| buffer.append(&word.to_le_bytes()))
}

fn take_column_set(payload: &[u8], at: &mut usize) -> Option<ColumnSet> {
    let mut columns = ColumnSet::EMPTY;
    for index in 0..ColumnSet::ENCODED_BYTES / core::mem::size_of::<u64>() {
        let word = u64::from_le_bytes(payload.get(*at..*at + 8)?.try_into().ok()?);
        *at += 8;
        if !columns.set_word(index, word) {
            return None;
        }
    }
    Some(columns)
}

fn take_stored_type_inputs<'a>(payload: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    let length =
        u32::from_le_bytes(payload.get(*at..at.checked_add(4)?)?.try_into().ok()?) as usize;
    *at += 4;
    let end = at.checked_add(length)?;
    let bytes = payload.get(*at..end)?;
    crate::storage::StoredTypeInputs::validate_encoded(bytes).ok()?;
    *at = end;
    Some(bytes)
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum WalColumnSets<'a> {
    Captured(&'a [ColumnSet]),
    Encoded { bytes: &'a [u8], wide: bool },
}

impl WalColumnSets<'_> {
    fn append(self, buffer: &mut FixedBuf, count: usize) -> bool {
        match self {
            Self::Captured(columns) => {
                columns.len() == count
                    && columns
                        .iter()
                        .copied()
                        .all(|columns| append_column_set(buffer, columns))
            }
            Self::Encoded { bytes, wide: true } => {
                bytes.len() == count * ColumnSet::ENCODED_BYTES && buffer.append(bytes)
            }
            Self::Encoded { bytes, wide: false } => {
                if bytes.len() != count * core::mem::size_of::<u64>() {
                    return false;
                }
                bytes.as_chunks::<8>().0.iter().all(|bytes| {
                    append_column_set(buffer, ColumnSet::from_low_word(u64::from_le_bytes(*bytes)))
                })
            }
        }
    }

    pub(crate) fn materialize(
        self,
        count: usize,
    ) -> Option<[ColumnSet; crate::storage::MAX_PUBLICATION_TABLES]> {
        if count > crate::storage::MAX_PUBLICATION_TABLES {
            return None;
        }
        let mut result = [ColumnSet::EMPTY; crate::storage::MAX_PUBLICATION_TABLES];
        match self {
            Self::Captured(columns) => result[..count].copy_from_slice(columns.get(..count)?),
            Self::Encoded { bytes, wide } => {
                let mut at = 0;
                for target in &mut result[..count] {
                    *target = if wide {
                        take_column_set(bytes, &mut at)?
                    } else {
                        let word = u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?);
                        at += 8;
                        ColumnSet::from_low_word(word)
                    };
                }
                if at != bytes.len() {
                    return None;
                }
            }
        }
        Some(result)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum WalViewColumns<'a> {
    Captured {
        columns: &'a crate::storage::ViewColumns,
        default_inputs: &'a crate::storage::StoredTypeInputs,
    },
    Encoded(&'a [u8]),
}

impl<'a> WalViewColumns<'a> {
    fn encoded_len(self) -> usize {
        match self {
            Self::Captured {
                columns,
                default_inputs,
            } => {
                3 + 4
                    + default_inputs.bytes().len()
                    + columns
                        .names()
                        .iter()
                        .enumerate()
                        .map(|(index, name)| {
                            1 + name.as_str().len()
                                + crate::storage::ViewColumnType::ENCODED_BYTES
                                + encoded_view_column_default_len(
                                    columns.default_at(index).expect("view column exists"),
                                )
                        })
                        .sum::<usize>()
            }
            Self::Encoded(bytes) => bytes.len(),
        }
    }

    fn append(self, buffer: &mut FixedBuf) -> bool {
        match self {
            Self::Captured {
                columns,
                default_inputs,
            } => append_view_columns(buffer, columns, default_inputs.bytes()),
            Self::Encoded(bytes) => buffer.append(bytes),
        }
    }

    fn decode(self) -> Option<(crate::storage::ViewColumns, &'a [u8])> {
        match self {
            Self::Captured {
                columns,
                default_inputs,
            } => Some((*columns, default_inputs.bytes())),
            Self::Encoded(bytes) => decode_view_columns(bytes),
        }
    }

    pub(crate) fn materialize(
        self,
        storage: &crate::storage::Storage,
        txid: u32,
    ) -> Result<
        (
            crate::storage::ViewColumns,
            crate::storage::StoredTypeInputs,
        ),
        SqlError,
    > {
        if let Self::Captured {
            columns,
            default_inputs,
        } = self
        {
            return Ok((*columns, default_inputs.clone()));
        }
        let (columns, bytes) = self
            .decode()
            .ok_or_else(|| sql_err!(sqlstate::DATA_EXCEPTION, "corrupt view column image"))?;
        let inputs = storage.restore_definition_type_inputs(
            bytes,
            |section| {
                let crate::storage::StoredInputSection::ViewDefault(attribute) = section else {
                    return None;
                };
                columns.default_sql(usize::from(attribute) - 1)
            },
            txid,
        )?;
        Ok((columns, inputs))
    }
}

/// Stored-query dependencies cross the WAL boundary in one of two compact
/// forms: a reference to the creation-time set while appending, or a slice of
/// the encoded record while replaying. Keeping the fixed dependency array out
/// of [`WalOp`] prevents every WAL operation from inheriting the largest
/// variant's stack footprint.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WalStoredQueryDependencies<'a> {
    Captured(crate::storage::StoredQueryDependencyView<'a>),
    Encoded(&'a [u8]),
}

impl WalStoredQueryDependencies<'_> {
    fn encoded_len(self) -> usize {
        match self {
            Self::Captured(dependencies) => {
                2 + 4
                    + dependencies
                        .type_inputs()
                        .map_or(0, |inputs| inputs.bytes().len())
                    + dependencies
                        .entries()
                        .iter()
                        .map(|dependency| {
                            1 + 1
                                + dependency.identity.storage_key().len()
                                + 2 * ColumnSet::ENCODED_BYTES
                                + 1
                                + dependency.schema.as_str().len()
                                + 1
                                + dependency.name.as_str().len()
                                + 1
                                + dependency.referenced_schema.as_str().len()
                                + 1
                                + dependency.referenced_name.as_str().len()
                        })
                        .sum::<usize>()
            }
            Self::Encoded(bytes) => bytes.len(),
        }
    }

    fn append(self, buffer: &mut FixedBuf) -> bool {
        match self {
            Self::Captured(dependencies) => {
                let mut ok = buffer.append(&[0xfc, dependencies.entries().len() as u8]);
                for dependency in dependencies.entries() {
                    ok &= buffer.append(&[dependency.class as u8])
                        && append_stored_dependency_name(
                            buffer,
                            dependency.identity.storage_key().as_str(),
                        )
                        && append_column_set(buffer, dependency.referenced_columns)
                        && append_column_set(buffer, dependency.written_columns)
                        && append_stored_dependency_name(buffer, dependency.schema.as_str())
                        && append_stored_dependency_name(buffer, dependency.name.as_str())
                        && append_stored_dependency_name(
                            buffer,
                            dependency.referenced_schema.as_str(),
                        )
                        && append_stored_dependency_name(
                            buffer,
                            dependency.referenced_name.as_str(),
                        );
                }
                let inputs = dependencies
                    .type_inputs()
                    .map_or(&[][..], |inputs| inputs.bytes());
                ok && u32::try_from(inputs.len()).is_ok()
                    && buffer.append(&(inputs.len() as u32).to_le_bytes())
                    && buffer.append(inputs)
            }
            Self::Encoded(bytes) => buffer.append(bytes),
        }
    }

    #[inline(never)]
    pub(crate) fn materialize<'source>(
        self,
        storage: &crate::storage::Storage,
        txid: u32,
        source: impl FnMut(crate::storage::StoredInputSection) -> Option<&'source str>,
    ) -> Result<StoredQueryDependencies, SqlError> {
        match self {
            Self::Captured(dependencies) => Ok(StoredQueryDependencies::from_recovery_view(
                dependencies,
                dependencies.entries().len().max(1),
            )),
            Self::Encoded(bytes) => {
                let (mut dependencies, inputs) = decode_stored_query_dependencies(bytes)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::DATA_EXCEPTION,
                            "corrupt stored-query dependencies in journal"
                        )
                    })?;
                let inputs = storage.restore_stored_type_inputs(
                    inputs,
                    source,
                    dependencies.view(),
                    txid,
                )?;
                dependencies.set_type_inputs(inputs);
                Ok(dependencies)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WalTableStatistics<'a> {
    Captured(&'a TableStatistics),
    Encoded(&'a [u8]),
}

impl WalTableStatistics<'_> {
    fn encoded_len(self) -> usize {
        match self {
            Self::Captured(statistics) => {
                2 + 8
                    + 4
                    + 8
                    + 8
                    + 8
                    + 2
                    + statistics
                        .columns
                        .iter()
                        .map(|record| {
                            8 + 2
                                + 4
                                + 8
                                + 4
                                + 4
                                + 4
                                + statistics.columns.distribution_bytes(*record).len()
                        })
                        .sum::<usize>()
            }
            Self::Encoded(bytes) => bytes.len(),
        }
    }

    fn append(self, buffer: &mut FixedBuf) -> bool {
        match self {
            Self::Captured(statistics) => {
                let valid_columns = statistics.columns.len();
                let mut ok = buffer.append(&[TABLE_STATISTICS_V7])
                    && buffer.append(&[u8::from(statistics.valid)])
                    && buffer.append(&statistics.rows.to_le_bytes())
                    && buffer.append(&statistics.average_row_width.to_le_bytes())
                    && buffer.append(&statistics.analyzed_generation.to_le_bytes())
                    && buffer.append(&statistics.pages.to_le_bytes())
                    && buffer.append(&statistics.all_visible_pages.to_le_bytes())
                    && buffer.append(&(valid_columns as u16).to_le_bytes());
                for record in statistics.columns.iter() {
                    let column = record.statistics();
                    ok &= buffer.append(&record.index().to_le_bytes())
                        && buffer.append(&record.attribute().to_le_bytes())
                        && buffer.append(&column.null_fraction.to_bits().to_le_bytes())
                        && buffer.append(&column.distinct_values.to_le_bytes())
                        && buffer.append(&column.distinct_fraction.to_bits().to_le_bytes())
                        && buffer.append(&column.average_width.to_le_bytes());
                    let distribution = statistics.columns.distribution_bytes(*record);
                    ok &= buffer.append(&(distribution.len() as u32).to_le_bytes())
                        && buffer.append(distribution);
                }
                ok
            }
            Self::Encoded(bytes) => buffer.append(bytes),
        }
    }

    pub(crate) fn materialize(
        self,
        pool: &std::sync::Arc<crate::mem::lease_pool::LeasePool>,
        reuse: Option<&TableStatistics>,
    ) -> Result<TableStatistics, SqlError> {
        match self {
            Self::Captured(statistics) => Ok(statistics.clone()),
            Self::Encoded(bytes) => decode_table_statistics(bytes, pool, reuse),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalExtendedStatisticsKey<'a> {
    Column(&'a str),
    Expression(&'a str),
}

impl WalExtendedStatisticsKey<'_> {
    pub(crate) const EMPTY: Self = Self::Column("");
}

/// A built-in routine's changeable `pg_proc` attributes: five attribute
/// bytes, cost and rows as IEEE-754 bits, then the settings count and each
/// setting's name and value, each with a one-byte length.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WalBuiltinRoutineImage<'a> {
    Captured(&'a crate::storage::BuiltinRoutineAttributes),
    Encoded(&'a [u8]),
}

const BUILTIN_ROUTINE_IMAGE_BYTES: usize = 5 + 8 + 8;

impl WalBuiltinRoutineImage<'_> {
    fn encoded_len(self) -> usize {
        match self {
            Self::Captured(image) => {
                BUILTIN_ROUTINE_IMAGE_BYTES
                    + 1
                    + image
                        .configs()
                        .iter()
                        .map(|config| 2 + config.name.as_str().len() + config.value.len())
                        .sum::<usize>()
            }
            Self::Encoded(bytes) => bytes.len(),
        }
    }

    fn append(self, buffer: &mut FixedBuf) -> bool {
        match self {
            Self::Captured(image) => {
                let attributes = image.attributes;
                buffer.append(&[
                    u8::from(attributes.strict),
                    attributes.volatility.code(),
                    attributes.parallel.code(),
                    u8::from(attributes.security_definer),
                    u8::from(attributes.leakproof),
                ]) && buffer.append(&image.cost().to_bits().to_le_bytes())
                    && buffer.append(&image.rows().to_bits().to_le_bytes())
                    && buffer.append(&[image.configs().len() as u8])
                    && image.configs().iter().all(|config| {
                        let name = config.name.as_str().as_bytes();
                        let value = config.value.as_str().as_bytes();
                        buffer.append(&[name.len() as u8])
                            && buffer.append(name)
                            && buffer.append(&[value.len() as u8])
                            && buffer.append(value)
                    })
            }
            Self::Encoded(bytes) => buffer.append(bytes),
        }
    }

    /// Parses and validates the image for `routine`; `None` for any malformed
    /// byte.
    pub(crate) fn materialize(
        self,
        routine: crate::storage::BuiltinRoutineOid,
    ) -> Option<crate::storage::BuiltinRoutineAttributes> {
        let bytes = match self {
            Self::Captured(image) => return Some(*image),
            Self::Encoded(bytes) => bytes,
        };
        decode_builtin_routine_image(routine, bytes)
    }
}

/// Decodes one built-in routine image; `None` for any malformed or trailing
/// byte.
pub(crate) fn decode_builtin_routine_image(
    routine: crate::storage::BuiltinRoutineOid,
    bytes: &[u8],
) -> Option<crate::storage::BuiltinRoutineAttributes> {
    let flag = |byte: u8| match byte {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    let fixed: &[u8; BUILTIN_ROUTINE_IMAGE_BYTES] =
        bytes.get(..BUILTIN_ROUTINE_IMAGE_BYTES)?.try_into().ok()?;
    let attributes = crate::storage::RoutineAttributes {
        strict: flag(fixed[0])?,
        volatility: crate::storage::RoutineVolatility::from_code(fixed[1])?,
        parallel: crate::storage::RoutineParallel::from_code(fixed[2])?,
        security_definer: flag(fixed[3])?,
        leakproof: flag(fixed[4])?,
        cost_bits: Some(u64::from_le_bytes(fixed[5..13].try_into().ok()?)),
        rows_bits: Some(u64::from_le_bytes(fixed[13..21].try_into().ok()?)),
    };
    let mut rest = &bytes[BUILTIN_ROUTINE_IMAGE_BYTES..];
    let (&count, tail) = rest.split_first()?;
    rest = tail;
    let count = usize::from(count);
    if count > crate::storage::MAX_BUILTIN_ROUTINE_CONFIGS {
        return None;
    }
    let mut configs =
        [crate::storage::RoutineConfig::EMPTY; crate::storage::MAX_BUILTIN_ROUTINE_CONFIGS];
    for config in &mut configs[..count] {
        let mut field = || -> Option<&str> {
            let (&length, tail) = rest.split_first()?;
            let (text, tail) = tail.split_at_checked(usize::from(length))?;
            rest = tail;
            core::str::from_utf8(text).ok()
        };
        let name = crate::storage::SqlName::parse(field()?).ok()?;
        let value = field()?;
        if value.len() > crate::storage::ROUTINE_CONFIG_VALUE_MAX {
            return None;
        }
        *config = crate::storage::RoutineConfig {
            name,
            value: crate::util::StackStr::from_str(value),
        };
    }
    if !rest.is_empty() {
        return None;
    }
    crate::storage::BuiltinRoutineAttributes::new(routine, attributes, &configs[..count]).ok()
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WalExtendedStatisticsData<'a> {
    Captured(&'a ExtendedStatisticsData),
    Encoded(&'a [u8]),
}

/// Leads the extended-statistics image of the current format; journals of
/// earlier formats are rejected.
const EXTENDED_STATISTICS_MAGIC: &[u8; 4] = b"XST4";

impl WalExtendedStatisticsData<'_> {
    fn encoded_len(self) -> usize {
        match self {
            Self::Captured(data) => {
                EXTENDED_STATISTICS_MAGIC.len()
                    + 2
                    + 8 * 2
                    + 1
                    + 2
                    + usize::from(data.ndistinct_built) * data.ndistinct.len() * 8
                    + 1
                    + 2
                    + usize::from(data.dependencies_built) * data.dependency_degree_bits.len() * 8
                    + data.expression_statistics.len() * (1 + 4 + 8 + 4 + 4 + 2)
                    + data
                        .expression_distributions
                        .iter()
                        .map(|distribution| distribution.as_bytes().len())
                        .sum::<usize>()
                    + 2
                    + data.mcv[..usize::from(data.n_mcv)]
                        .iter()
                        .map(|entry| 8 + 8 + 2 + entry.values.as_str().len())
                        .sum::<usize>()
            }
            Self::Encoded(bytes) => bytes.len(),
        }
    }

    fn append(self, buffer: &mut FixedBuf) -> bool {
        match self {
            Self::Captured(data) => {
                let mut ok = buffer.append(EXTENDED_STATISTICS_MAGIC)
                    && buffer.append(&[u8::from(data.valid), u8::from(data.inherited)])
                    && buffer.append(&data.analyzed_generation.to_le_bytes())
                    && buffer.append(&data.rows.to_le_bytes());
                ok &= buffer.append(&[u8::from(data.ndistinct_built)])
                    && buffer.append(&(data.ndistinct.len() as u16).to_le_bytes());
                if data.ndistinct_built {
                    for value in data.ndistinct {
                        ok &= buffer.append(&value.to_le_bytes());
                    }
                }
                ok &= buffer.append(&[u8::from(data.dependencies_built)])
                    && buffer.append(&(data.dependency_degree_bits.len() as u16).to_le_bytes());
                if data.dependencies_built {
                    for bits in data.dependency_degree_bits {
                        ok &= buffer.append(&bits.to_le_bytes());
                    }
                }
                for (column, distribution) in data
                    .expression_statistics
                    .into_iter()
                    .zip(&data.expression_distributions)
                {
                    ok &= buffer.append(&[u8::from(column.valid)])
                        && buffer.append(&column.null_fraction.to_bits().to_le_bytes())
                        && buffer.append(&column.distinct_values.to_le_bytes())
                        && buffer.append(&column.distinct_fraction.to_bits().to_le_bytes())
                        && buffer.append(&column.average_width.to_le_bytes())
                        && buffer.append(&(distribution.as_bytes().len() as u16).to_le_bytes())
                        && buffer.append(distribution.as_bytes());
                }
                ok &= buffer.append(&data.n_mcv.to_le_bytes());
                for entry in &data.mcv[..usize::from(data.n_mcv)] {
                    ok &= buffer.append(&entry.count.to_le_bytes())
                        && buffer.append(&entry.base_frequency_bits.to_le_bytes())
                        && buffer.append(&(entry.values.as_str().len() as u16).to_le_bytes())
                        && buffer.append(entry.values.as_str().as_bytes());
                }
                ok
            }
            Self::Encoded(bytes) => buffer.append(bytes),
        }
    }

    pub(crate) fn materialize(self) -> Result<ExtendedStatisticsData, SqlError> {
        match self {
            Self::Captured(data) => Ok(*data),
            Self::Encoded(bytes) => decode_extended_statistics_data(bytes).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "corrupt extended statistics in journal"
                )
            }),
        }
    }
}

/// A trigger's durable relation class. Recovery must not reinterpret a view
/// trigger as a table trigger based only on a matching schema/name pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriggerTargetKind {
    Table,
    View,
}

impl TriggerTargetKind {
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Table => 0,
            Self::View => 1,
        }
    }

    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Table),
            1 => Some(Self::View),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WalPolicyRoles<'a> {
    Names(&'a [SqlName]),
    Encoded { bytes: &'a [u8], count: usize },
}

impl<'a> WalPolicyRoles<'a> {
    pub(crate) fn len(self) -> usize {
        match self {
            Self::Names(names) => names.len(),
            Self::Encoded { count, .. } => count,
        }
    }

    pub(crate) fn iter(self) -> WalPolicyRoleIter<'a> {
        WalPolicyRoleIter {
            roles: self,
            index: 0,
            byte_offset: 0,
        }
    }
}

pub(crate) struct WalPolicyRoleIter<'a> {
    roles: WalPolicyRoles<'a>,
    index: usize,
    byte_offset: usize,
}

impl<'a> Iterator for WalPolicyRoleIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index == self.roles.len() {
            return None;
        }
        self.index += 1;
        match self.roles {
            WalPolicyRoles::Names(names) => Some(names[self.index - 1].as_str()),
            WalPolicyRoles::Encoded { bytes, .. } => {
                let length = usize::from(bytes[self.byte_offset]);
                let start = self.byte_offset + 1;
                let end = start + length;
                self.byte_offset = end;
                Some(core::str::from_utf8(&bytes[start..end]).expect("validated policy role name"))
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.roles.len() - self.index;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for WalPolicyRoleIter<'_> {}

pub(crate) struct DecodedEnum<'a> {
    pub(crate) slot: u16,
    pub(crate) created_at: u64,
    pub(crate) schema: crate::storage::SqlName,
    pub(crate) name: crate::storage::SqlName,
    pub(crate) count: usize,
    members_payload: &'a [u8],
}

fn enum_payload_name<'a>(payload: &'a [u8], at: &mut usize) -> Result<&'a str, SqlError> {
    let invalid = || sql_err!(sqlstate::DATA_EXCEPTION, "invalid enum journal payload");
    let length = usize::from(*payload.get(*at).ok_or_else(invalid)?);
    *at += 1;
    let bytes = payload.get(*at..*at + length).ok_or_else(invalid)?;
    *at += length;
    core::str::from_utf8(bytes).map_err(|_| invalid())
}

pub(crate) fn decode_enum_payload(payload: &[u8]) -> Result<DecodedEnum<'_>, SqlError> {
    let invalid = || {
        sql_err!(
            sqlstate::DATA_EXCEPTION,
            "invalid enum journal source identity"
        )
    };
    let slot = u16::from_le_bytes(
        payload
            .get(..2)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(invalid)?,
    );
    let created_at = u64::from_le_bytes(
        payload
            .get(2..10)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(invalid)?,
    );
    if crate::storage::TypeCreation::parse(created_at).is_none() {
        return Err(invalid());
    }
    let mut at = 10usize;
    let name = crate::storage::SqlName::parse(enum_payload_name(payload, &mut at)?)?;
    let schema = crate::storage::SqlName::parse(enum_payload_name(payload, &mut at)?)?;
    let count = u32::from_le_bytes(
        payload
            .get(at..at + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(invalid)?,
    ) as usize;
    at += 4;
    Ok(DecodedEnum {
        slot,
        created_at,
        schema,
        name,
        count,
        members_payload: &payload[at..],
    })
}

impl DecodedEnum<'_> {
    pub(crate) fn read_members(
        &self,
        members: &mut [crate::storage::EnumMember],
    ) -> Result<(), SqlError> {
        let invalid = || sql_err!(sqlstate::DATA_EXCEPTION, "invalid enum journal payload");
        if members.len() != self.count {
            return Err(invalid());
        }
        let payload = self.members_payload;
        let mut at = 0usize;
        for member in members.iter_mut() {
            let label = crate::storage::SqlName::parse(enum_payload_name(payload, &mut at)?)?;
            let sort = f64::from_le_bytes(
                payload
                    .get(at..at + 8)
                    .and_then(|bytes| bytes.try_into().ok())
                    .ok_or_else(|| {
                        sql_err!(sqlstate::INTERNAL_ERROR, "invalid enum journal payload")
                    })?,
            );
            at += 8;
            let legacy_label = match *payload.get(at).ok_or_else(invalid)? {
                0 => {
                    at += 1;
                    None
                }
                1 => {
                    at += 1;
                    Some(crate::storage::SqlName::parse(enum_payload_name(
                        payload, &mut at,
                    )?)?)
                }
                _ => return Err(invalid()),
            };
            let identity = u32::from_le_bytes(
                payload
                    .get(at..at + 4)
                    .and_then(|bytes| bytes.try_into().ok())
                    .ok_or_else(invalid)?,
            );
            at += 4;
            let identity = crate::storage::EnumLabelIdentity::parse(u64::from(identity))
                .ok_or_else(invalid)?;
            *member = crate::storage::EnumMember {
                identity: Some(identity),
                label,
                legacy_label,
                sort,
            };
        }
        if at != payload.len() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid enum journal payload"
            ));
        }
        Ok(())
    }
}

pub(crate) fn apply_enum_payload(
    storage: &crate::storage::Storage,
    payload: &[u8],
) -> Result<(), SqlError> {
    let definition = decode_enum_payload(payload)?;
    let slot = usize::from(definition.slot);
    if slot >= storage.enum_count()
        || storage.enum_for(slot, 0).visible_to(0)
            && (storage.enum_for(slot, 0).database != storage.current_database_oid()
                || storage.enum_for(slot, 0).created_at != definition.created_at)
        || storage
            .enum_slot(definition.schema.as_str(), definition.name.as_str(), 0)
            .is_some_and(|existing| existing != slot)
    {
        return Err(sql_err!(
            sqlstate::DATA_EXCEPTION,
            "invalid enum journal source identity"
        ));
    }
    let mut members = storage.enum_replay_members(definition.count)?;
    definition.read_members(&mut members)?;
    drop(members);
    let allocated = storage.finish_enum_replay(
        definition.schema,
        definition.name,
        definition.count,
        definition.created_at,
    )?;
    storage.restore_type_identity(
        crate::storage::NamedTypeSlot::Enum(allocated),
        crate::storage::NamedTypeSlot::Enum(slot),
        definition.created_at,
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum TableDefinitionSource<'a> {
    Stored(&'a TableDef),
    Builder(&'a TableDefBuilder),
}

impl<'a> From<&'a TableDef> for TableDefinitionSource<'a> {
    fn from(definition: &'a TableDef) -> Self {
        Self::Stored(definition)
    }
}
impl<'a> From<&'a TableDefBuilder> for TableDefinitionSource<'a> {
    fn from(definition: &'a TableDefBuilder) -> Self {
        Self::Builder(definition)
    }
}
impl TableDefinitionSource<'_> {
    fn validate(self) -> Result<(), SqlError> {
        match self {
            Self::Stored(definition) => validate_table_definition(definition),
            Self::Builder(definition) => validate_table_definition(definition),
        }
    }
    fn needs_typed_journal(self) -> bool {
        match self {
            Self::Stored(definition) => table_needs_typed_journal(definition),
            Self::Builder(definition) => table_needs_typed_journal(definition),
        }
    }
    fn payload_len(self) -> usize {
        match self {
            Self::Stored(definition) => table_payload_len(definition),
            Self::Builder(definition) => table_payload_len(definition),
        }
    }
    fn append_payload(
        self,
        buffer: &mut FixedBuf,
        identity: crate::storage::CatalogPosition,
    ) -> bool {
        match self {
            Self::Stored(definition) => append_table_payload(buffer, identity, definition),
            Self::Builder(definition) => append_table_payload(buffer, identity, definition),
        }
    }
}

fn validate_table_definition<B: DefinitionBacking>(
    definition: &TableDefinition<B>,
) -> Result<(), SqlError> {
    crate::storage::Storage::validate_not_null_names(definition)?;
    if !definition.attributes.validate(definition.n_columns) {
        return Err(sql_err!(
            sqlstate::DATA_EXCEPTION,
            "invalid column attribute layout before journaling"
        ));
    }
    Ok(())
}

fn table_payload_len<B: DefinitionBacking>(def: &TableDefinition<B>) -> usize {
    let mut n = 10 + 1 + 1 + def.name.as_str().len() + 2 + 4 + 2;
    n += def.attributes.encoded_len();
    n += match def.access_method {
        crate::storage::TableAccessMethod::Unspecified
        | crate::storage::TableAccessMethod::Heap => 1,
        crate::storage::TableAccessMethod::Catalog(_) => 5,
    };
    for (column, c) in def.columns().iter().enumerate() {
        let default_value = c.default.constant().copied();
        n += 1 + c.name.as_str().len() + 4 + 4 + encoded_default_len(&default_value);
        n += 1 + def.not_null_names.as_ref()[column].map_or(0, |name| name.as_str().len());
        // Non-constant DEFAULT text: 2-byte length prefix + bytes.
        n += 2 + c
            .default
            .expression()
            .map(|e| e.as_str().len())
            .unwrap_or(0);
        n += 2; // attstattarget
        n += 9; // attoptions presence byte plus two float4 bit patterns
        n += 2; // attstorage + attcompression
        n += 1; // attgenerated
        // User-defined column: name, then a format marker and schema.
        if let Some(identity) = c.user_type {
            n += 1 + identity.storage_name().as_str().len();
            n += 2 + identity.schema.as_str().len();
        }
    }
    // uniques
    n += 1;
    for uk in def.uniques() {
        n += 1 + uk.name.as_str().len() + 4 + uk.n_cols * 2;
    }
    // checks
    n += 1;
    for check in def.checks() {
        n += 1 + check.name.as_str().len() + 4 + check.expression.as_str().len();
    }
    // foreign keys
    n += 1;
    for fk in def.fkeys() {
        n += 1
            + fk.name.as_str().len()
            + 1
            + fk.n_cols * 2
            + 1
            + fk.parent.as_str().len()
            + 1
            + fk.n_parent_cols * 2
            + 8
            + 1
            + fk.n_delete_set_cols * 2
            + 4
            + 3 * crate::storage::ConstraintIdentity::ENCODED_BYTES;
    }
    // exclusion constraints
    n += 1;
    for exclusion in def.exclusions() {
        n += 1
            + exclusion.name.as_str().len()
            + 4
            + exclusion
                .elements()
                .map(|element| match element {
                    crate::storage::ExclusionElement::Column(_) => 7 + EXCLUSION_KEY_OPTIONS_BYTES,
                    crate::storage::ExclusionElement::Expression(text) => {
                        7 + EXCLUSION_KEY_OPTIONS_BYTES + text.len()
                    }
                })
                .sum::<usize>()
            + 2
            + exclusion
                .predicate
                .as_ref()
                .map_or(0, |predicate| predicate.as_str().len());
    }
    n += 1 + def.schema.as_str().len();
    for fk in def.fkeys() {
        n += 1 + fk.parent_schema.as_str().len();
    }
    n += def.n_columns * crate::sql::ast::Collation::None.code().to_le_bytes().len();
    n += encoded_partition_len(def.partition);
    n += 1 + def.inheritance.parents_ref().len() * 2;
    n += match def.type_membership {
        crate::storage::TableTypeMembership::None => 1,
        crate::storage::TableTypeMembership::Composite(reference) => {
            2 + reference.storage_key().len()
        }
    };
    n += def.storage_options.encoded_len();
    n += 3 + 16;
    n += def
        .inline_key_names()
        .iter()
        .map(|key| 2 + 1 + key.name.as_str().len())
        .sum::<usize>();
    n += 2 + def
        .index_column_names()
        .iter()
        .map(|kept| 8 + 2 + 1 + kept.name.as_str().len())
        .sum::<usize>();
    n += 2 + def
        .fkey_clones()
        .iter()
        .map(|clone| {
            crate::storage::ConstraintIdentity::ENCODED_BYTES
                + crate::storage::CatalogPosition::ENCODED_BYTES
                + 1
                + clone.name.as_str().len()
        })
        .sum::<usize>();
    n += def.table_index_identities().count() * 8;
    n += def.constraint_identities().count() * crate::storage::ConstraintIdentity::ENCODED_BYTES;
    n += 1 + def
        .expression_dependencies()
        .iter()
        .map(expression_dependency_len)
        .sum::<usize>();
    n += 4 + def.type_inputs.as_ref().bytes().len();
    n
}

/// An index's expression dependencies in a journal record: the entries
/// being journaled, or the encoded entries of a decoded record.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ExpressionDependencyList<'a> {
    Entries(&'a [crate::storage::ExpressionDependency]),
    Encoded { count: u8, bytes: &'a [u8] },
}

impl<'a> ExpressionDependencyList<'a> {
    fn encoded_len(&self) -> usize {
        1 + match self {
            Self::Entries(entries) => entries.iter().map(expression_dependency_len).sum(),
            Self::Encoded { bytes, .. } => bytes.len(),
        }
    }

    fn append(&self, buffer: &mut FixedBuf) -> bool {
        match self {
            Self::Entries(entries) => {
                u8::try_from(entries.len()).is_ok_and(|count| buffer.append(&[count]))
                    && entries
                        .iter()
                        .all(|entry| append_expression_dependency(buffer, entry))
            }
            Self::Encoded { count, bytes } => buffer.append(&[*count]) && buffer.append(bytes),
        }
    }

    fn decode(payload: &'a [u8], at: &mut usize) -> Option<Self> {
        let count = *payload.get(*at)?;
        *at += 1;
        let start = *at;
        for _ in 0..count {
            decode_expression_dependency(payload, at)?;
        }
        Some(Self::Encoded {
            count,
            bytes: &payload[start..*at],
        })
    }

    /// The entries, in journal order.
    pub(crate) fn entries(self) -> impl Iterator<Item = crate::storage::ExpressionDependency> + 'a {
        let (entries, count, bytes): (&'a [crate::storage::ExpressionDependency], u8, &'a [u8]) =
            match self {
                Self::Entries(entries) => (entries, 0, &[]),
                Self::Encoded { count, bytes } => (&[], count, bytes),
            };
        let mut at = 0;
        entries
            .iter()
            .copied()
            .chain((0..count).map_while(move |_| decode_expression_dependency(bytes, &mut at)))
    }
}

fn expression_dependency_len(entry: &crate::storage::ExpressionDependency) -> usize {
    expression_dependency_bytes(entry, &mut [0; EXPRESSION_DEPENDENCY_BYTES])
        .unwrap_or(usize::MAX / 4)
}

fn append_expression_dependency(
    buffer: &mut FixedBuf,
    entry: &crate::storage::ExpressionDependency,
) -> bool {
    let mut bytes = [0; EXPRESSION_DEPENDENCY_BYTES];
    expression_dependency_bytes(entry, &mut bytes)
        .is_some_and(|length| buffer.append(&bytes[..length]))
}

/// The most bytes one encoded expression dependency takes.
pub(crate) const EXPRESSION_DEPENDENCY_BYTES: usize = 512;

/// The journal encoding of one expression dependency: its owner, class,
/// identity key and the four names (current and as written). The slot is
/// bound again on use.
pub(crate) fn expression_dependency_bytes(
    entry: &crate::storage::ExpressionDependency,
    output: &mut [u8; EXPRESSION_DEPENDENCY_BYTES],
) -> Option<usize> {
    struct Writer<'o> {
        output: &'o mut [u8; EXPRESSION_DEPENDENCY_BYTES],
        length: usize,
    }
    impl Writer<'_> {
        fn bytes(&mut self, bytes: &[u8]) -> Option<()> {
            self.output
                .get_mut(self.length..self.length + bytes.len())?
                .copy_from_slice(bytes);
            self.length += bytes.len();
            Some(())
        }
        fn name(&mut self, text: &str) -> Option<()> {
            self.bytes(&[u8::try_from(text.len()).ok()?])?;
            self.bytes(text.as_bytes())
        }
    }
    let mut writer = Writer { output, length: 0 };
    writer.bytes(&[entry.owner.code()])?;
    match entry.owner {
        crate::storage::ExpressionOwner::Check(owner)
        | crate::storage::ExpressionOwner::Column(owner) => writer.name(owner.as_str())?,
        crate::storage::ExpressionOwner::IndexKey(position) => writer.bytes(&[position])?,
        crate::storage::ExpressionOwner::IndexPredicate => {}
        crate::storage::ExpressionOwner::ExclusionKey(owner, position) => {
            writer.name(owner.as_str())?;
            writer.bytes(&[position])?
        }
        crate::storage::ExpressionOwner::ExclusionPredicate(owner) => {
            writer.name(owner.as_str())?
        }
    }
    writer.bytes(&[entry.class as u8])?;
    writer.name(entry.identity.storage_key().as_str())?;
    writer.name(entry.schema.as_str())?;
    writer.name(entry.name.as_str())?;
    writer.name(entry.referenced_schema.as_str())?;
    writer.name(entry.referenced_name.as_str())?;
    Some(writer.length)
}

/// One exclusion element's key options: the written and resolved operator
/// classes, the key collation and a flag byte (descending, nulls first,
/// explicit collation).
pub(crate) const EXCLUSION_KEY_OPTIONS_BYTES: usize = 15;

pub(crate) fn encode_exclusion_key_options(
    options: &crate::storage::ExclusionKeyOptions,
) -> [u8; EXCLUSION_KEY_OPTIONS_BYTES] {
    let mut bytes = [0; EXCLUSION_KEY_OPTIONS_BYTES];
    bytes[..5].copy_from_slice(&crate::storage::IndexOperatorClass::encode(options.class));
    bytes[5..10].copy_from_slice(&crate::storage::IndexOperatorClass::encode(
        options.resolved_class,
    ));
    bytes[10..14].copy_from_slice(&options.collation.code().to_le_bytes());
    bytes[14] = u8::from(options.descending)
        | (u8::from(options.nulls_first) << 1)
        | (u8::from(options.explicit_collation) << 2);
    bytes
}

pub(crate) fn decode_exclusion_key_options(
    bytes: [u8; EXCLUSION_KEY_OPTIONS_BYTES],
) -> Option<crate::storage::ExclusionKeyOptions> {
    let class = crate::storage::IndexOperatorClass::decode(bytes[..5].try_into().ok()?)?;
    let resolved_class = Some(crate::storage::IndexOperatorClass::decode(
        bytes[5..10].try_into().ok()?,
    )??);
    let collation =
        crate::sql::ast::Collation::from_code(u32::from_le_bytes(bytes[10..14].try_into().ok()?))?;
    if bytes[14] & !0b111 != 0 {
        return None;
    }
    Some(crate::storage::ExclusionKeyOptions {
        class,
        resolved_class,
        collation,
        explicit_collation: bytes[14] & 4 != 0,
        descending: bytes[14] & 1 != 0,
        nulls_first: bytes[14] & 2 != 0,
    })
}

pub(crate) fn decode_expression_dependency(
    payload: &[u8],
    at: &mut usize,
) -> Option<crate::storage::ExpressionDependency> {
    let code = *payload.get(*at)?;
    *at += 1;
    let owner = match code {
        1 => crate::storage::ExpressionOwner::Check(
            SqlName::parse(stored_dependency_name(payload, at)?).ok()?,
        ),
        2 => crate::storage::ExpressionOwner::Column(
            SqlName::parse(stored_dependency_name(payload, at)?).ok()?,
        ),
        3 => {
            let position = *payload.get(*at)?;
            *at += 1;
            crate::storage::ExpressionOwner::IndexKey(position)
        }
        4 => crate::storage::ExpressionOwner::IndexPredicate,
        5 => {
            let owner = SqlName::parse(stored_dependency_name(payload, at)?).ok()?;
            let position = *payload.get(*at)?;
            *at += 1;
            crate::storage::ExpressionOwner::ExclusionKey(owner, position)
        }
        6 => crate::storage::ExpressionOwner::ExclusionPredicate(
            SqlName::parse(stored_dependency_name(payload, at)?).ok()?,
        ),
        _ => return None,
    };
    let class = DependencyClass::from_code(*payload.get(*at)?)?;
    *at += 1;
    let identity =
        StoredDependencyIdentity::from_storage(class, stored_dependency_name(payload, at)?)?;
    let mut names = [SqlName::EMPTY; 4];
    for name in &mut names {
        *name = SqlName::parse(stored_dependency_name(payload, at)?).ok()?;
    }
    Some(crate::storage::ExpressionDependency {
        owner,
        class,
        identity,
        schema: names[0],
        name: names[1],
        referenced_schema: names[2],
        referenced_name: names[3],
    })
}

fn append_table_payload<B: DefinitionBacking>(
    buffer: &mut FixedBuf,
    identity: crate::storage::CatalogPosition,
    def: &TableDefinition<B>,
) -> bool {
    let mut ok = crate::storage::Storage::validate_not_null_names(def).is_ok()
        && crate::storage::Storage::validate_inline_key_names(def).is_ok()
        && def.attributes.validate(def.n_columns)
        && buffer.append(&[TABLE_DEF_PAYLOAD_VERSION])
        && buffer.append(&identity.encode())
        && name_bytes(buffer, def.name.as_str());
    ok &= buffer.append(&(def.n_columns as u16).to_le_bytes());
    ok &= buffer.append(&[
        u8::from(def.has_toast),
        match def.kind {
            crate::storage::TableKind::Local => 0,
            crate::storage::TableKind::Foreign => 1,
        },
        def.persistence.code(),
        match def.on_commit {
            crate::storage::OnCommitAction::PreserveRows => 0,
            crate::storage::OnCommitAction::DeleteRows => 1,
            crate::storage::OnCommitAction::Drop => 2,
        },
    ]);
    ok &= buffer.append(&def.tablespace.to_le_bytes());
    ok &= match def.access_method {
        crate::storage::TableAccessMethod::Heap => buffer.append(&[0]),
        crate::storage::TableAccessMethod::Catalog(oid) => {
            buffer.append(&[1]) && buffer.append(&oid.get().to_le_bytes())
        }
        crate::storage::TableAccessMethod::Unspecified => buffer.append(&[2]),
    };
    ok &= def.attributes.append(buffer);
    for (column, c) in def.columns().iter().enumerate() {
        ok &= name_bytes(buffer, c.name.as_str());
        // Bit 7 (the last free per-column flag bit) marks a domain-typed
        // column, whose domain name is appended after the fixed fields.
        let flags = u8::from(c.not_null.is_required())
            | (u8::from(c.unique) << 1)
            | (u8::from(c.primary) << 2)
            | (u8::from(c.auto_increment) << 3)
            | (u8::from(c.default.is_generated()) << 4)
            | (u8::from(c.is_identity) << 5)
            | (u8::from(c.identity_always) << 6)
            | (u8::from(c.user_type.is_some()) << 7);
        ok &= buffer.append(&[c.ctype.code(), flags]);
        ok &= buffer.append(&[c.not_null.code()]);
        // NOT NULL inheritability in bit 0, `attislocal` in bit 1, a NOT
        // VALID NOT NULL constraint in bit 2.
        ok &= buffer.append(&[u8::from(c.not_null_inheritable)
            | (u8::from(c.local) << 1)
            | (u8::from(!c.proven_not_null() && c.not_null.is_required()) << 2)]);
        // The generation kind (`pg_attribute.attgenerated`), zero when none.
        ok &= buffer.append(&[c
            .default
            .generation()
            .map_or(0, crate::storage::Generation::code)]);
        ok &= name_bytes(
            buffer,
            def.not_null_names.as_ref()[column]
                .as_ref()
                .map_or("", |name| name.as_str()),
        );
        ok &= buffer.append(&c.type_mod.to_le_bytes());
        let default_value = c.default.constant().copied();
        ok &= append_default(buffer, &default_value);
        let de = c.default.expression().map_or("", |e| e.as_str());
        ok &= buffer.append(&(de.len() as u16).to_le_bytes());
        ok &= buffer.append(de.as_bytes());
        ok &= buffer.append(&c.statistics_target.to_le_bytes());
        let (option_flags, n_distinct, n_distinct_inherited) = c.statistics_options.encoded();
        ok &= buffer.append(&[option_flags]);
        ok &= buffer.append(&n_distinct.to_le_bytes());
        ok &= buffer.append(&n_distinct_inherited.to_le_bytes());
        ok &= buffer.append(&[c.storage.code(), c.compression.code()]);
        if let Some(identity) = c.user_type {
            ok &= name_bytes(buffer, identity.storage_name().as_str());
            ok &= buffer.append(&[u8::MAX]);
            ok &= name_bytes(buffer, identity.schema.as_str());
        }
    }
    // Multi-column UNIQUE/PRIMARY KEY constraints.
    ok &= buffer.append(&[def.n_uniques as u8]);
    for uk in def.uniques() {
        ok &= name_bytes(buffer, uk.name.as_str());
        ok &= buffer.append(&[
            uk.kind.code(),
            uk.n_cols as u8,
            uk.timing.code(),
            uk.recheck.code(),
        ]);
        for &c in uk.columns() {
            ok &= buffer.append(&c.to_le_bytes());
        }
    }
    // CHECK constraints.
    ok &= buffer.append(&[def.n_checks as u8]);
    for check in def.checks() {
        ok &= name_bytes(buffer, check.name.as_str());
        let e = check.expression.as_str();
        ok &= buffer.append(&[check.validation.code(), check.inheritance_code()]);
        ok &= buffer.append(&(e.len() as u16).to_le_bytes());
        ok &= buffer.append(e.as_bytes());
    }
    // FOREIGN KEY constraints.
    ok &= buffer.append(&[def.n_fkeys as u8]);
    for fk in def.fkeys() {
        ok &= name_bytes(buffer, fk.name.as_str());
        ok &= buffer.append(&[fk.n_cols as u8]);
        for &c in fk.columns() {
            ok &= buffer.append(&c.to_le_bytes());
        }
        ok &= name_bytes(buffer, fk.parent.as_str());
        ok &= buffer.append(&[fk.n_parent_cols as u8]);
        for &c in fk.parent_cols() {
            ok &= buffer.append(&c.to_le_bytes());
        }
        ok &= buffer.append(&[
            fk.on_delete.code(),
            fk.on_update.code(),
            fk.timing.code(),
            fk.validation.code(),
            fk.trigger_enabled[0].code(),
            fk.trigger_enabled[1].code(),
            fk.trigger_enabled[2].code(),
            fk.trigger_enabled[3].code(),
        ]);
        ok &= buffer.append(&[fk.n_delete_set_cols as u8]);
        for &c in fk.delete_set_cols() {
            ok &= buffer.append(&c.to_le_bytes());
        }
        // Only a chosen referenced index is durable.
        ok &= fk.referenced_index.identity().is_some_and(|identity| {
            u32::try_from(identity.created_at())
                .is_ok_and(|created_at| buffer.append(&created_at.to_le_bytes()))
        });
        // The parent key it is attached to and its trigger stamps.
        ok &= fk.trigger_stamps_consistent();
        for stamp in [fk.inherited_from, fk.action_triggers, fk.check_triggers] {
            ok &= buffer.append(&stamp.map_or([0; 4], |stamp| stamp.to_le_bytes()));
        }
    }
    ok &= buffer.append(&[def.n_exclusions as u8]);
    for exclusion in def.exclusions() {
        ok &= name_bytes(buffer, exclusion.name.as_str());
        ok &= buffer.append(&[
            exclusion.len() as u8,
            exclusion.timing.code(),
            exclusion.method.code(),
            exclusion.recheck.code(),
        ]);
        // Each element: tag 0 and a column position, or tag 1 and a
        // length-prefixed canonical expression; then the operator OID and
        // the key options.
        for ((element, operator), options) in exclusion
            .elements()
            .zip(exclusion.operators())
            .zip(exclusion.options())
        {
            match element {
                crate::storage::ExclusionElement::Column(column) => {
                    ok &= buffer.append(&[0]);
                    ok &= buffer.append(&column.to_le_bytes());
                }
                crate::storage::ExclusionElement::Expression(text) => {
                    ok &= buffer.append(&[1]);
                    ok &= buffer.append(&(text.len() as u16).to_le_bytes());
                    ok &= buffer.append(text.as_bytes());
                }
            }
            ok &= buffer.append(&operator.oid().to_le_bytes());
            ok &= buffer.append(&encode_exclusion_key_options(options));
        }
        let predicate = exclusion.predicate.as_ref().map(|value| value.as_str());
        ok &=
            buffer.append(&(predicate.map_or(u16::MAX, |value| value.len() as u16)).to_le_bytes());
        if let Some(predicate) = predicate {
            ok &= buffer.append(predicate.as_bytes());
        }
    }
    ok &= name_bytes(buffer, def.schema.as_str());
    for fk in def.fkeys() {
        ok &= name_bytes(buffer, fk.parent_schema.as_str());
    }
    for column in def.columns() {
        ok &= buffer.append(&column.collation.code().to_le_bytes());
    }
    ok &= append_partition(buffer, def.partition);
    ok &= buffer.append(&[def.inheritance.parents_ref().len() as u8]);
    for parent in def.inheritance.parents_ref() {
        ok &= buffer.append(&parent.to_le_bytes());
    }
    match def.type_membership {
        crate::storage::TableTypeMembership::None => ok &= buffer.append(&[0]),
        crate::storage::TableTypeMembership::Composite(reference) => {
            ok &= buffer.append(&[1]) && name_bytes(buffer, reference.storage_key().as_str());
        }
    }
    ok &= def.storage_options.encode(|bytes| buffer.append(bytes));
    ok &= buffer.append(&[
        u8::from(def.row_level_security.enabled),
        u8::from(def.row_level_security.forced),
        def.replica_identity.code(),
    ]);
    for stamp in def.key_index_marks.encode() {
        ok &= buffer.append(&stamp.to_le_bytes());
    }
    for key in def.inline_key_names() {
        ok &= buffer.append(&key.attribute.to_le_bytes()) && name_bytes(buffer, key.name.as_str());
    }
    ok &= def.index_column_names_are_valid()
        && buffer.append(&(def.n_index_column_names as u16).to_le_bytes());
    for kept in def.index_column_names() {
        ok &= buffer.append(&kept.index.created_at().to_le_bytes())
            && buffer.append(&kept.attribute.to_le_bytes())
            && name_bytes(buffer, kept.name.as_str());
    }
    ok &= buffer.append(&(def.n_fkey_clones as u16).to_le_bytes());
    for clone in def.fkey_clones() {
        ok &= buffer.append(&clone.foreign_key.to_le_bytes())
            && buffer.append(&clone.partition.encode())
            && name_bytes(buffer, clone.name.as_str());
    }
    for identity in def.table_index_identities() {
        ok &= identity.is_some()
            && buffer.append(
                &identity
                    .map_or(0, |identity| identity.created_at())
                    .to_le_bytes(),
            );
    }
    for identity in def.constraint_identities() {
        let Some(identity) = identity else {
            return false;
        };
        ok &= buffer.append(&identity.to_le_bytes());
    }
    ok &= buffer.append(&[def.expression_dependencies().len() as u8]);
    for entry in def.expression_dependencies() {
        ok &= append_expression_dependency(buffer, entry);
    }
    let inputs = def.type_inputs.as_ref().bytes();
    ok &= u32::try_from(inputs.len()).is_ok()
        && buffer.append(&(inputs.len() as u32).to_le_bytes())
        && buffer.append(inputs);
    ok
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "catalog definitions are fixed inline values by design; WalOp lives briefly on the bounded worker stack"
)]
pub(crate) enum WalOp<'a> {
    /// Database identity for following records in a staged transaction.
    DatabaseScope {
        oid: i32,
    },
    CreateLargeObject {
        oid: u32,
        created_at: u64,
        allocated: bool,
    },
    DropLargeObject {
        oid: u32,
    },
    SetForeignDataWrapper {
        slot: u16,
        created_at: u64,
        owner: u16,
        definition: Option<crate::storage::foreign::ForeignDataWrapperDefinition>,
    },
    SetForeignServer {
        slot: u16,
        created_at: u64,
        owner: u16,
        definition: Option<crate::storage::foreign::ForeignServerDefinition>,
    },
    SetUserMapping {
        slot: u16,
        created_at: u64,
        definition: Option<crate::storage::foreign::UserMappingDefinition>,
    },
    SetForeignTable {
        slot: u16,
        created_at: u64,
        definition: &'a Option<crate::storage::foreign::ForeignTableDefinition>,
    },
    RestoreForeignTable(&'a [u8]),
    /// A table definition staged by the SQL executor. Borrowing keeps the WAL
    /// operation payload small even when configured inline schema bounds
    /// make `TableDefBuilder` large.
    CreateTable {
        identity: crate::storage::CatalogPosition,
        definition: TableDefinitionSource<'a>,
    },
    /// A validated table-definition payload read from WAL. Replay materializes
    /// it into its bounded stack scratch only at the table-application choke
    /// point, rather than inflating every decoded WAL operation.
    RestoreTable(&'a [u8]),
    RestoreTypedTable(&'a [u8]),
    /// Begins ALTER TABLE's in-place definition/row rewrite. The immediately
    /// following CreateTable record supplies the final definition; this marker
    /// carries the old identity and composed column ordinals without inflating
    /// every WAL operation by another inline TableDefBuilder. `rows` is what
    /// the rewrite did to the rows, so a prepared transaction's rows keep the
    /// index keys of the columns whose values it kept.
    BeginTableRewrite {
        previous_schema: &'a str,
        previous_name: &'a str,
        rows: crate::storage::RowRewrite,
        column_mapping: [u16; MAX_COLUMNS],
    },
    DropTable {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
    },
    Upsert {
        schema: &'a str,
        table: &'a str,
        rowid: u64,
        row: &'a [u8],
        /// True when this replaces a committed row rather than inserting one.
        is_update: bool,
        /// The previous committed image, retained for pgoutput's replica
        /// identity tuple. Inserts carry no old image.
        old_row: Option<&'a [u8]>,
        command_id: u32,
    },
    Delete {
        schema: &'a str,
        table: &'a str,
        rowid: u64,
        /// The removed committed image, retained for pgoutput's replica
        /// identity tuple.
        old_row: Option<&'a [u8]>,
        command_id: u32,
        /// The deletion half of a partition move; see `PendingChange`.
        moved_out: bool,
    },
    /// Statement-level logical change. Heap rows remain separate DELETE WAL
    /// records for recovery; the command lets pgoutput publish the protocol's
    /// compact truncate message without guessing from those records.
    Truncate {
        /// Length-prefixed schema/table pairs, excluding the count byte.
        tables: &'a [u8],
        table_count: usize,
        cascade: bool,
        restart_identity: bool,
        command_id: u32,
    },
    /// A payload emitted through `pg_logical_emit_message`. Transactional
    /// records share their caller's commit boundary; nontransactional records
    /// live in their own committed WAL batch.
    LogicalMessage {
        transactional: bool,
        message_lsn: u64,
        command_id: u32,
        prefix: &'a str,
        content: &'a [u8],
    },
    CreateView {
        identity: crate::storage::ViewCatalogIdentity,
        schema: &'a str,
        name: &'a str,
        columns: WalViewColumns<'a>,
        sql: &'a str,
        /// The creator's search_path, under which the body re-resolves.
        path: &'a str,
        options: crate::storage::ViewOptions,
        dependencies: WalStoredQueryDependencies<'a>,
    },
    DropView {
        schema: &'a str,
        name: &'a str,
    },
    SetViewOptions {
        schema: &'a str,
        name: &'a str,
        options: crate::storage::ViewOptions,
    },
    SetViewColumns {
        schema: &'a str,
        name: &'a str,
        columns: WalViewColumns<'a>,
    },
    RenameView {
        schema: &'a str,
        name: &'a str,
        new_name: &'a str,
    },
    SetRule {
        slot: u16,
        created_at: u64,
        target: TriggerTargetKind,
        table_schema: &'a str,
        table: &'a str,
        name: &'a str,
        event: crate::storage::RewriteEvent,
        mode: crate::storage::RewriteMode,
        enabled: crate::storage::RuleEnabled,
        source: &'a str,
        condition: Option<crate::storage::RuleTextSpan>,
        actions: [crate::storage::RuleTextSpan; crate::storage::MAX_RULE_ACTIONS],
        action_count: u8,
        returning_action: Option<u8>,
        path: &'a str,
        dependencies: WalStoredQueryDependencies<'a>,
    },
    DropRule {
        target: TriggerTargetKind,
        table_schema: &'a str,
        table: &'a str,
        name: &'a str,
    },
    CreatePublication {
        created_at: u64,
        name: &'a str,
        owner: u16,
        all_tables: bool,
        tables: [u16; crate::storage::MAX_PUBLICATION_TABLES],
        table_column_masks: WalColumnSets<'a>,
        table_include_descendants: [bool; crate::storage::MAX_PUBLICATION_TABLES],
        table_filter_sql: [StackStr<{ crate::storage::PUBLICATION_FILTER_SQL_MAX }>;
            crate::storage::MAX_PUBLICATION_TABLES],
        table_count: usize,
        schemas: [u8; crate::storage::MAX_PUBLICATION_SCHEMAS],
        schema_count: usize,
        publish_insert: bool,
        publish_update: bool,
        publish_delete: bool,
        publish_truncate: bool,
        publish_via_partition_root: bool,
        publish_generated_columns: crate::storage::PublishGeneratedColumns,
    },
    DropPublication {
        name: &'a str,
    },
    /// The complete post-ALTER definition.  Replay never derives a new
    /// publication from a possibly different predecessor.
    AlterPublication {
        name: &'a str,
        all_tables: bool,
        tables: [u16; crate::storage::MAX_PUBLICATION_TABLES],
        table_column_masks: WalColumnSets<'a>,
        table_include_descendants: [bool; crate::storage::MAX_PUBLICATION_TABLES],
        table_filter_sql: [StackStr<{ crate::storage::PUBLICATION_FILTER_SQL_MAX }>;
            crate::storage::MAX_PUBLICATION_TABLES],
        table_count: usize,
        schemas: [u8; crate::storage::MAX_PUBLICATION_SCHEMAS],
        schema_count: usize,
        publish_insert: bool,
        publish_update: bool,
        publish_delete: bool,
        publish_truncate: bool,
        publish_via_partition_root: bool,
        publish_generated_columns: crate::storage::PublishGeneratedColumns,
    },
    SetPublicationOwner {
        name: &'a str,
        owner: u16,
    },
    RenamePublication {
        name: &'a str,
        new_name: &'a str,
    },
    CreateSubscription {
        created_at: u64,
        name: &'a str,
        owner: u16,
        connection: &'a str,
        publications: [crate::storage::SqlName; crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS],
        publication_count: usize,
        enabled: bool,
        slot: crate::storage::SubscriptionSlot,
        behavior: crate::storage::SubscriptionBehavior,
        bootstrap: crate::storage::SubscriptionBootstrap,
    },
    DropSubscription {
        name: &'a str,
    },
    /// The confirmed publisher position paired with the local transaction
    /// that applied it.  Recovery must replay it after the transaction's row
    /// images, never from a transport-side acknowledgement alone.
    AdvanceSubscription {
        name: &'a str,
        created_at: u64,
        definition_generation: u64,
        confirmed_lsn: u64,
        local_lsn: u64,
    },
    SetSubscriptionEnabled {
        name: &'a str,
        enabled: bool,
    },
    SetSubscriptionBootstrap {
        name: &'a str,
        bootstrap: crate::storage::SubscriptionBootstrap,
    },
    ResetSubscriptionRelations {
        name: &'a str,
        created_at: u64,
        definition_generation: u64,
    },
    AddSubscriptionRelation {
        name: &'a str,
        created_at: u64,
        definition_generation: u64,
        schema: &'a str,
        table: &'a str,
        state: crate::storage::SubscriptionRelationState,
    },
    FailSubscription {
        name: &'a str,
        created_at: u64,
        definition_generation: u64,
        sqlstate: &'a str,
        message: &'a str,
    },
    AlterSubscription {
        name: &'a str,
        connection: &'a str,
        publications: [crate::storage::SqlName; crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS],
        publication_count: usize,
        slot: crate::storage::SubscriptionSlot,
        behavior: crate::storage::SubscriptionBehavior,
    },
    SetSubscriptionOwner {
        name: &'a str,
        owner: u16,
    },
    RenameSubscription {
        name: &'a str,
        new_name: &'a str,
    },
    CreateTrigger {
        identity: crate::storage::CatalogPosition,
        name: &'a str,
        target: TriggerTargetKind,
        table_schema: &'a str,
        table: &'a str,
        function_schema: &'a str,
        function: &'a str,
        or_replace: bool,
        constraint: bool,
        constraint_timing: u8,
        referenced_schema: Option<&'a str>,
        referenced_table: Option<&'a str>,
        timing: u8,
        level: crate::sql::ast::TriggerLevel,
        events: crate::sql::ast::TriggerEvents,
        update_columns: ColumnSet,
        old_table: Option<&'a str>,
        new_table: Option<&'a str>,
        when: Option<&'a str>,
        arguments: [&'a str; crate::storage::MAX_TRIGGER_ARGUMENTS],
        argument_count: usize,
    },
    DropTrigger {
        identity: crate::storage::CatalogPosition,
        name: &'a str,
        target: TriggerTargetKind,
        table_schema: &'a str,
        table: &'a str,
    },
    AlterTrigger {
        identity: crate::storage::CatalogPosition,
        name: &'a str,
        target: TriggerTargetKind,
        table_schema: &'a str,
        table: &'a str,
        new_name: &'a str,
        enabled: u8,
        /// The complete condition after the change.
        when: Option<&'a str>,
    },
    SetPolicy {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        table: &'a str,
        name: &'a str,
        command: u8,
        permissive: bool,
        roles: WalPolicyRoles<'a>,
        using: Option<&'a str>,
        with_check: Option<&'a str>,
        dependencies: WalStoredQueryDependencies<'a>,
    },
    DropPolicy {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        table: &'a str,
        name: &'a str,
    },
    /// Marks every preceding record in the committed batch as one atomic
    /// transaction. `assigned_transaction_identity` preserves whether SQL
    /// exposed this internal transaction number as a PostgreSQL full XID.
    Commit {
        transaction_id: u32,
        assigned_transaction_identity: bool,
        /// PostgreSQL-epoch microseconds at durable commit. Legacy records
        /// decode as `None`; point-in-time recovery rejects an ambiguous
        /// timestamp target rather than guessing.
        committed_at: Option<i64>,
    },
    /// Terminates a durable batch without making its preceding operations
    /// visible. The batch remains addressable by `gid` until a later typed
    /// resolution record commits or rolls it back.
    PrepareTransaction {
        transaction_id: u32,
        owner: crate::storage::RoleOid,
        database: i32,
        prepared_at: i64,
        gid: &'a str,
    },
    PreparedLocks {
        transaction_id: u32,
        encoded: &'a [u8],
    },
    CommitPrepared {
        gid: &'a str,
    },
    RollbackPrepared {
        gid: &'a str,
    },
    CreateReplicationSlot {
        name: &'a str,
        restart_lsn: u64,
        behavior: crate::storage::ReplicationSlotBehavior,
    },
    AlterReplicationSlot {
        name: &'a str,
        behavior: crate::storage::ReplicationSlotBehavior,
    },
    DropReplicationSlot {
        name: &'a str,
    },
    AdvanceReplicationSlot {
        name: &'a str,
        confirmed_flush_lsn: u64,
    },
    CreateIndex {
        relation: crate::storage::IndexRelationSource,
        created_at: u64,
        schema: &'a str,
        name: &'a str,
        table: &'a str,
        method: crate::sql::ast::IndexAccessMethod,
        columns: [u16; MAX_INDEX_COLS],
        /// Canonical source for expression keys; `None` denotes the matching
        /// physical table column in `columns`.
        expressions: [Option<&'a str>; MAX_INDEX_COLS],
        include_columns: [u16; MAX_INDEX_COLS],
        collations: [crate::sql::ast::Collation; MAX_INDEX_COLS],
        explicit_collations: [bool; MAX_INDEX_COLS],
        operator_classes: [Option<crate::storage::IndexOperatorClass>; MAX_INDEX_COLS],
        resolved_operator_classes: [Option<crate::storage::IndexOperatorClass>; MAX_INDEX_COLS],
        operator_class_options: [crate::storage::IndexOperatorClassOptions; MAX_INDEX_COLS],
        descending: [bool; MAX_INDEX_COLS],
        nulls_first: [bool; MAX_INDEX_COLS],
        n_cols: usize,
        n_include_cols: usize,
        nulls_not_distinct: bool,
        /// Absent for a full-table index; otherwise the canonical predicate
        /// source persisted alongside the physical key columns.
        predicate: Option<&'a str>,
        unique: bool,
        /// Journaled without its parent slot, which replay does not reproduce.
        definition: crate::storage::IndexMutableDefinition,
        /// The creation stamp of the partitioned index this index is attached
        /// to.
        parent: Option<u64>,
        /// What the key expressions and predicate were bound to.
        expression_dependencies: ExpressionDependencyList<'a>,
    },
    /// Absolute unsummarized-range state for one BRIN index. Maintenance is
    /// nontransactional, so a later commit can durably publish work left by a
    /// rolled-back transaction without replaying a delta twice.
    BrinMaintenance {
        index_created_at: u64,
        pages_per_range: u32,
        summarized_until_page: u64,
        unsummarized_ranges: [u64; crate::storage::MAX_BRIN_UNSUMMARIZED_RANGES],
        range_count: u8,
    },
    /// Absolute relation counts of the index `oid` of the record's database,
    /// which a later commit can publish for a rolled-back transaction.
    IndexRelationCounts {
        oid: i32,
        counts: crate::storage::IndexRelationCounts,
    },
    AlterIndexDefinition {
        schema: &'a str,
        name: &'a str,
        /// Journaled without its parent slot, which replay does not reproduce.
        definition: crate::storage::IndexMutableDefinition,
        /// The creation stamp of the partitioned index this index is attached
        /// to.
        parent: Option<u64>,
        /// The complete key expressions and predicate after the change.
        expressions: [Option<&'a str>; MAX_INDEX_COLS],
        predicate: Option<&'a str>,
    },
    CreateTablespace {
        created_at: u64,
        name: &'a str,
        location: &'a str,
        options: crate::storage::TablespaceOptions,
        owner: u16,
    },
    AlterTablespace {
        name: &'a str,
        new_name: &'a str,
        options: crate::storage::TablespaceOptions,
        owner: u16,
    },
    DropTablespace {
        name: &'a str,
    },
    CreateAccessMethod {
        identity: crate::storage::CatalogPosition,
        name: &'a str,
        handler: crate::storage::TableAccessMethodHandler,
    },
    DropAccessMethod {
        name: &'a str,
    },
    CreateDatabase {
        oid: i32,
        template_oid: i32,
        positions: crate::storage::WalDatabaseClonePositions<'a>,
        definition: crate::storage::DatabaseDefinition,
        owner: u16,
    },
    AlterDatabase {
        oid: i32,
        definition: crate::storage::DatabaseDefinition,
        owner: u16,
    },
    DropDatabase {
        oid: i32,
    },
    DropIndex {
        schema: &'a str,
        name: &'a str,
    },
    RenameIndex {
        schema: &'a str,
        name: &'a str,
        new_name: &'a str,
    },
    CreateSchema {
        identity: crate::storage::SchemaIdentity,
        name: &'a str,
    },
    DropSchema {
        identity: crate::storage::SchemaIdentity,
        name: &'a str,
    },
    RenameSchema {
        identity: crate::storage::SchemaIdentity,
        name: &'a str,
        new_name: &'a str,
    },
    UpsertExtension {
        name: &'a str,
        schema: &'a str,
        version: &'a str,
        relocatable: bool,
        owner: &'a str,
        created_at: u64,
    },
    DropExtension {
        name: &'a str,
    },
    SetExtensionDependency {
        extension: &'a str,
        class: crate::storage::AccessClass,
        object_oid: i32,
        schema: &'a str,
        name: &'a str,
        kind: crate::storage::ExtensionDependencyKind,
        exists: bool,
    },
    SetExtensionConfig {
        extension: &'a str,
        ordinal: u16,
        relation_kind: crate::storage::ExtensionConfigRelationKind,
        schema: &'a str,
        name: &'a str,
        condition: &'a str,
        exists: bool,
    },
    /// ALTER TABLE ... SET SCHEMA: a definition-only move. Replay moves the
    /// table and its indexes and repoints every inbound foreign key, all
    /// deterministically, so no row images are journaled.
    SetTableSchema {
        schema: &'a str,
        name: &'a str,
        new_schema: &'a str,
    },
    SetSequenceSchema {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
        new_schema: &'a str,
    },
    RenameSequence {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
        new_name: &'a str,
    },
    SetViewSchema {
        schema: &'a str,
        name: &'a str,
        new_schema: &'a str,
    },
    /// DROP SCHEMA CASCADE severing an inbound foreign key on a table that
    /// survives: a definition-only removal, replayed by constraint name.
    DropTableFk {
        schema: &'a str,
        table: &'a str,
        fk_name: &'a str,
    },
    /// CREATE MATERIALIZED VIEW: its rows replay as the backing table's own
    /// Upsert records; this records only the defining query and populated state.
    CreateMatview {
        identity: crate::storage::CatalogPosition,
        backing: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
        sql: &'a str,
        path: &'a str,
        dependencies: WalStoredQueryDependencies<'a>,
        populated: bool,
    },
    DropMatview {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
    },
    /// REFRESH / WITH [NO] DATA changing whether the matview is populated.
    SetMatviewPopulated {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
        populated: bool,
    },
    /// CREATE SEQUENCE (or ALTER SEQUENCE — the full parameter set is journaled
    /// absolutely, so an ALTER replays as a redefinition). `data_type` is the
    /// `SeqType` discriminant.
    CreateSequence {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
        data_type: crate::storage::SeqType,
        increment: i64,
        min_value: i64,
        max_value: i64,
        start_value: i64,
        cache: i64,
        cycle: bool,
        restart: Option<i64>,
        owner: Option<crate::storage::SequenceOwner>,
        generator_for: Option<crate::storage::SequenceOwner>,
        persistence: crate::storage::RelationPersistence,
    },
    DropSequence {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
    },
    /// CREATE or ALTER DOMAIN stages a borrowed absolute definition. Catalog
    /// lifecycle state is not journaled; replay establishes that state.
    CreateDomain(u16, &'a crate::storage::DomainDef),
    /// The validated durable domain image, materialized only while applying it.
    RestoreDomain(&'a [u8]),
    RestoreTypedDomain(&'a [u8]),
    DropDomain {
        schema: &'a str,
        name: &'a str,
    },
    /// CREATE TYPE ... AS ENUM (or ALTER TYPE ... ADD VALUE — journaled
    /// absolutely, so an ALTER replays as a redefinition). Carries the whole
    /// definition as a borrowed startup-bounded member image.
    CreateEnum {
        slot: u16,
        created_at: u64,
        schema: &'a str,
        name: &'a str,
        members: &'a [crate::storage::EnumMember],
    },
    /// A validated current enum image, materialized only in recovery scratch.
    RestoreEnum {
        payload: &'a [u8],
    },
    DropEnum {
        schema: &'a str,
        name: &'a str,
    },
    RenameEnum {
        schema: &'a str,
        old_name: &'a str,
        new_name: &'a str,
    },
    AlterEnumIdentity {
        schema: &'a str,
        name: &'a str,
        new_schema: &'a str,
        new_name: &'a str,
    },
    AlterCompositeIdentity {
        schema: &'a str,
        name: &'a str,
        new_schema: &'a str,
        new_name: &'a str,
    },
    /// CREATE TYPE ... AS (...). Each field carries its durable user-type
    /// identity beside the representation code, so recovery never trusts a
    /// catalog slot from a prior process.
    /// A composite definition at its durable catalog identity. The slot is
    /// part of the record: fields and rows refer to it directly.
    CreateComposite {
        slot: u16,
        definition: &'a crate::storage::CompositeDef,
    },
    RestoreComposite {
        payload: &'a [u8],
        wide_fields: bool,
    },
    DropComposite {
        schema: &'a str,
        name: &'a str,
    },
    CreateRoutine {
        identity: crate::storage::CatalogPosition,
        definition: &'a crate::storage::RoutineDef,
        dependencies: WalStoredQueryDependencies<'a>,
    },
    RestoreRoutine {
        payload: &'a [u8],
        wide_results: bool,
    },
    SetCast {
        identity: crate::storage::CatalogPosition,
        definition: crate::storage::CastDef,
    },
    DropCast {
        source: crate::storage::RoutineResult,
        target: crate::storage::RoutineResult,
    },
    SetOperator {
        identity: crate::storage::CatalogPosition,
        definition: crate::storage::OperatorDefinition,
    },
    DropOperator {
        schema: &'a str,
        name: &'a str,
        signature: crate::storage::OperatorSignature,
    },
    SetOperatorFamily {
        identity: crate::storage::CatalogPosition,
        definition: &'a crate::storage::OperatorFamilyDefinition,
    },
    RestoreOperatorFamily(&'a [u8]),
    DropOperatorFamily {
        schema: &'a str,
        name: &'a str,
    },
    SetOperatorClass {
        identity: crate::storage::CatalogPosition,
        definition: &'a crate::storage::OperatorClassDefinition,
    },
    RestoreOperatorClass(&'a [u8]),
    DropOperatorClass {
        schema: &'a str,
        name: &'a str,
    },
    SetCollation {
        slot: u8,
        created_at: u64,
        definition: crate::storage::CollationDefinition,
    },
    DropCollation {
        schema: &'a str,
        name: &'a str,
    },
    SetConversion {
        slot: u8,
        created_at: u64,
        definition: crate::storage::ConversionDefinition,
    },
    DropConversion {
        schema: &'a str,
        name: &'a str,
    },
    SetTextSearch {
        slot: u16,
        created_at: u64,
        definition: crate::storage::TextSearchDefinition,
    },
    DropTextSearch {
        kind: crate::sql::ast::TextSearchObjectKind,
        schema: &'a str,
        name: &'a str,
    },
    SetEventTrigger {
        slot: u8,
        created_at: u64,
        definition: crate::storage::EventTriggerDefinition,
    },
    DropEventTrigger {
        name: &'a str,
    },
    DropRoutine {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
        argument_signature: &'a [u8],
    },
    AlterRoutineIdentity {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
        argument_signature: &'a [u8],
        new_schema: &'a str,
        new_name: &'a str,
    },
    AlterDomainIdentity {
        schema: &'a str,
        name: &'a str,
        new_schema: &'a str,
        new_name: &'a str,
    },
    /// A `nextval`/`setval`/`RESTART` advance: the absolute value state, so
    /// replay is idempotent. Advances are non-transactional (they survive
    /// ROLLBACK), matching PostgreSQL's sequence gaps.
    SequenceAdvance {
        identity: crate::storage::CatalogPosition,
        schema: &'a str,
        name: &'a str,
        last: i64,
        is_called: bool,
        /// The image's generation: replay keeps the newest image it reads.
        generation: u64,
    },
    /// Clears every unlogged table and resets every unlogged sequence after an
    /// unclean startup. The operation is global because recovery has already
    /// restored every database into one storage image.
    ResetUnloggedRelations,
    /// A `COMMENT ON` set or removal. `class` is the [`CommentClass`]
    /// discriminant; `subid` is 0 for a relation/schema or the column number;
    /// `text == None` is a removal. Absolute, so replay is idempotent.
    ///
    /// [`CommentClass`]: crate::storage::CommentClass
    Comment {
        class: u8,
        schema: &'a str,
        name: &'a str,
        subid: u32,
        text: Option<&'a str>,
    },
    Analyze {
        schema: &'a str,
        table: &'a str,
        statistics: WalTableStatistics<'a>,
        origin: crate::storage::StatisticsOrigin,
    },
    /// Complete catalog image for CREATE and every ALTER. Names identify the
    /// table during cold replay; keys are already parsed into durable forms.
    SetExtendedStatistics {
        created_at: u64,
        schema: &'a str,
        name: &'a str,
        table_schema: &'a str,
        table: &'a str,
        target: Option<u16>,
        kinds: u8,
        expression_only: bool,
        keys: [WalExtendedStatisticsKey<'a>; crate::storage::MAX_EXTENDED_STATISTICS_KEYS],
        key_count: usize,
    },
    DropExtendedStatistics {
        schema: &'a str,
        name: &'a str,
    },
    AnalyzeExtendedStatistics {
        schema: &'a str,
        name: &'a str,
        statistics: WalExtendedStatisticsData<'a>,
    },
    /// Absolute role definition, shared by CREATE and ALTER so replay is
    /// idempotent and a manifest/WAL handoff cannot expose a partial option set.
    UpsertRole {
        slot: u16,
        oid: crate::storage::RoleOid,
        name: &'a str,
        attributes: RoleAttributes,
    },
    DropRole {
        name: &'a str,
    },
    /// Preserve a role's durable slot identity across a rename.
    RenameRole {
        name: &'a str,
        new_name: &'a str,
    },
    UpsertRoleMembership {
        identity: crate::storage::CatalogPosition,
        role: crate::storage::RoleOid,
        member: crate::storage::RoleOid,
        grantor: crate::storage::RoleOid,
        options: crate::storage::RoleMembershipOptions,
    },
    DropRoleMembership {
        identity: crate::storage::CatalogPosition,
    },
    SetRoleSetting {
        role: Option<&'a str>,
        database: Option<i32>,
        name: &'a str,
        value: Option<&'a str>,
    },
    SetSystemSetting {
        name: &'a str,
        value: Option<&'a str>,
    },
    SetObjectOwner {
        class: u8,
        /// Stable identity for overloaded routines; zero for name-unique classes.
        object_oid: i32,
        schema: &'a str,
        name: &'a str,
        owner: &'a str,
    },
    SetObjectAcl {
        class: u8,
        /// Stable identity for overloaded routines; zero for name-unique classes.
        object_oid: i32,
        schema: &'a str,
        name: &'a str,
        grantee: &'a str,
        grantor: &'a str,
        privileges: crate::storage::PrivilegeSet,
        grant_options: crate::storage::PrivilegeSet,
        order: core::num::NonZeroU64,
    },
    SetColumnAcl {
        class: u8,
        schema: &'a str,
        name: &'a str,
        column: u16,
        grantee: &'a str,
        grantor: &'a str,
        privileges: crate::storage::PrivilegeSet,
        grant_options: crate::storage::PrivilegeSet,
    },
    SetDefaultAcl {
        slot: u16,
        expected: Option<crate::storage::DefaultAclGrantImage>,
        image: Option<crate::storage::DefaultAclGrantImage>,
    },
    ReserveCatalogSequence(core::num::NonZeroU64),
    SetPartitionTrigger {
        expected: Option<crate::storage::PartitionTriggerImage>,
        image: Option<crate::storage::PartitionTriggerImage>,
    },
    SetParameterAcl {
        parameter: &'a str,
        expected: Option<crate::storage::ParameterAclOid>,
        image: Option<crate::storage::ParameterAclImage<'a>>,
    },
    /// The complete committed attribute image of a built-in routine's row in
    /// one database. Owner and privileges use the object owner and ACL kinds.
    SetBuiltinRoutine {
        database: i32,
        routine: crate::storage::BuiltinRoutineOid,
        image: WalBuiltinRoutineImage<'a>,
    },
    PreparedCatalogRow {
        relation: crate::storage::CatalogRelationIdentity,
        row: crate::storage::HistoricalCatalogRow<'a>,
    },
    SetRelationIndexHint {
        position: crate::storage::CatalogPosition,
        has_index: bool,
    },
}

// Wide durable images belong to borrowed staging or isolated replay frames,
// not every journal-dispatch frame (including logical replication).
const _: () = assert!(core::mem::size_of::<WalOp<'static>>() <= (32 << 10));

pub struct Wal {
    file: File,
    capacity: u64,
    /// The durable buffer and its position, shared by every committer; one
    /// lock keeps the single commit order.
    journal: Mutex<Journal>,
    /// One fixed staging buffer per possible active connection. A stage is
    /// claimed lazily by transaction id and released at commit or rollback.
    /// Only the step running its transaction uses a claimed stage.
    stages: Vec<TransactionStage>,
}

struct Journal {
    /// Bytes ready to become durable. Transactional work reaches this buffer
    /// only through [`Wal::commit_stage`], so one connection can never flush
    /// another connection's uncommitted records.
    buffer: FixedBuf,
    /// File offset where the next buffered byte lands.
    write_offset: u64,
    last_lsn: u64,
    dirty: bool,
    /// First LSN of the batch currently buffered (for segment upload).
    batch_first_lsn: u64,
    /// Bytes appended since the last upload capture.
    batch_start_offset: u64,
}

struct TransactionStage {
    /// The claiming transaction, or zero while free. Claimed by
    /// compare-and-swap; released after the buffer is cleared.
    transaction_id: AtomicU32,
    state: Mutex<StageState>,
}

struct StageState {
    database: crate::storage::DatabaseOid,
    buffer: FixedBuf,
}

#[derive(Debug)]
pub enum WalSetupError {
    UnsupportedRecordFormat,
    Budget(BudgetError),
    Io(&'static str, std::io::Error),
    /// The journal on disk is larger than `wal_bytes` — refusing to
    /// truncate someone's log because a config shrank.
    ShrinkRefused {
        file: u64,
        config: u64,
    },
    Replay(SqlError),
}

impl std::fmt::Display for WalSetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedRecordFormat => f.write_str("unsupported journal record format"),
            Self::Budget(e) => write!(f, "wal: {e}"),
            Self::Io(what, e) => write!(f, "wal: {what}: {e}"),
            Self::ShrinkRefused { file, config } => write!(
                f,
                "wal: journal is {file} bytes but wal_bytes is {config}; refusing to truncate"
            ),
            Self::Replay(e) => write!(f, "wal: replay failed: {}", e.message.as_str()),
        }
    }
}

impl std::error::Error for WalSetupError {}

impl From<BudgetError> for WalSetupError {
    fn from(e: BudgetError) -> Self {
        Self::Budget(e)
    }
}

fn append_record(buffer: &mut FixedBuf, lsn: u64, operation: &WalOp) -> Result<(), SqlError> {
    if let WalOp::CreateTable { definition, .. } = operation {
        definition.validate()?;
    }
    if let WalOp::CreateIndex {
        n_cols,
        n_include_cols,
        resolved_operator_classes,
        ..
    } = operation
    {
        if *n_cols > MAX_INDEX_COLS || *n_include_cols > MAX_INDEX_COLS {
            return Err(sql_err!(
                sqlstate::INVALID_OBJECT_DEFINITION,
                "index journal column count exceeds MAX_INDEX_COLS ({})",
                MAX_INDEX_COLS
            ));
        }
        if resolved_operator_classes[..*n_cols]
            .iter()
            .any(Option::is_none)
        {
            return Err(sql_err!(
                sqlstate::INVALID_OBJECT_DEFINITION,
                "index journal record has an unresolved operator class"
            ));
        }
    }
    let payload_len = encoded_payload_len(operation);
    let total = HEADER_LEN + payload_len;
    if buffer.capacity() - buffer.len() < total {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "transaction exceeds wal_buffer_bytes ({}); raise it or commit in smaller batches",
            buffer.capacity()
        ));
    }
    let mark = buffer.mark();
    let mut appended = buffer.append(&[0u8; 4]);
    appended &= buffer.append(&(payload_len as u32).to_le_bytes());
    appended &= buffer.append(&lsn.to_le_bytes());
    appended &= buffer.append(&[op_kind(operation), RECORD_VERSION, 0, 0, 0, 0, 0, 0]);
    appended &= append_payload(buffer, operation);
    assert!(appended, "record size was checked against buffer capacity");
    assert_eq!(
        buffer.len(),
        mark + total,
        "WAL payload length must match record kind {}",
        op_kind(operation)
    );

    let filled = buffer.filled_mut();
    let crc = crc32c(&filled[mark + 4..mark + total]);
    filled[mark..mark + 4].copy_from_slice(&crc.to_le_bytes());
    Ok(())
}

impl Wal {
    /// Opens `<data_dir>/journal.wal` and fixes its logical length. Filesystem
    /// space is not guaranteed until writes succeed.
    pub fn open(config: &Config, budget: &mut Budget) -> Result<Self, WalSetupError> {
        crate::sql::set_execution_database_oid(crate::storage::DatabaseOid::POSTGRES);
        std::fs::create_dir_all(&config.data_dir)
            .map_err(|e| WalSetupError::Io("create data_dir", e))?;
        let path = format!("{}/journal.wal", config.data_dir);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| WalSetupError::Io("open journal", e))?;
        let len = file
            .metadata()
            .map_err(|e| WalSetupError::Io("stat journal", e))?
            .len();
        let capacity = config.wal_bytes as u64;
        if len > capacity {
            return Err(WalSetupError::ShrinkRefused {
                file: len,
                config: capacity,
            });
        }
        if len < capacity {
            file.set_len(capacity)
                .map_err(|e| WalSetupError::Io("size journal", e))?;
        }
        let mut stages = Vec::with_capacity(config.max_connections as usize);
        for _ in 0..config.max_connections {
            stages.push(TransactionStage {
                transaction_id: AtomicU32::new(0),
                state: Mutex::new(StageState {
                    database: crate::storage::DatabaseOid::POSTGRES,
                    buffer: FixedBuf::new(
                        budget,
                        "transaction_wal_stage",
                        config.wal_buffer_bytes,
                    )?,
                }),
            });
        }
        Ok(Self {
            file,
            capacity,
            journal: Mutex::new(Journal {
                buffer: FixedBuf::new(budget, "wal_buffer", config.wal_buffer_bytes)?,
                write_offset: 0,
                last_lsn: 0,
                dirty: false,
                batch_first_lsn: 0,
                batch_start_offset: 0,
            }),
            stages,
        })
    }

    fn journal(&self) -> MutexGuard<'_, Journal> {
        self.journal.lock().expect("WAL journal lock poisoned")
    }

    pub fn last_lsn(&self) -> u64 {
        self.journal().last_lsn
    }

    pub fn used_bytes(&self) -> u64 {
        let journal = self.journal();
        journal.write_offset + journal.buffer.len() as u64
    }

    pub fn capacity_bytes(&self) -> u64 {
        self.capacity
    }

    /// Replays complete committed or prepared batches from the journal.
    /// Valid records preceding a torn terminal marker are discarded together;
    /// no transaction prefix can become visible after a crash. Positions the
    /// write cursor at the last complete boundary. Startup only.
    pub(crate) fn replay(
        &mut self,
        floor: u64,
        mut apply: impl for<'a> FnMut(u64, &'a [u8]) -> Result<(), SqlError>,
    ) -> Result<(), WalSetupError> {
        let journal = self.journal.get_mut().expect("WAL journal lock poisoned");
        journal.buffer.clear();
        let mut file_offset = 0u64; // next byte to read from the file
        let mut parsed_offset = 0u64;
        let mut last_seen_lsn = 0u64;
        let mut pending: Vec<(u64, Vec<u8>)> = Vec::new();
        'outer: loop {
            let space = journal.buffer.writable();
            if space.is_empty() {
                // A record larger than the buffer can never be written by
                // append(), so this is corruption; stop here.
                break;
            }
            let want = space.len().min((self.capacity - file_offset) as usize);
            if want == 0 {
                break;
            }
            let n = self
                .file
                .read_at(&mut space[..want], file_offset)
                .map_err(|e| WalSetupError::Io("read journal", e))?;
            if n == 0 {
                break;
            }
            journal.buffer.advance(n);
            file_offset += n as u64;

            loop {
                let data = journal.buffer.readable();
                if data.len() < HEADER_LEN {
                    continue 'outer;
                }
                let stored_crc = u32::from_le_bytes(data[0..4].try_into().unwrap());
                let payload_len = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
                let lsn = u64::from_le_bytes(data[8..16].try_into().unwrap());
                let kind = data[16];
                if lsn <= last_seen_lsn {
                    break 'outer;
                }
                let total = HEADER_LEN + payload_len;
                let Some(record_end) = parsed_offset
                    .checked_add(total as u64)
                    .filter(|end| *end <= self.capacity)
                else {
                    break 'outer;
                };
                if payload_len > journal.buffer.capacity() - HEADER_LEN {
                    // A damaged length is not proof that the configured buffer
                    // shrank. Check the claimed record without growing it.
                    let mut checksum = crc32c::Crc32c::new();
                    checksum.update(&data[4..HEADER_LEN]);
                    let mut scratch = [0u8; 4096];
                    let mut offset = parsed_offset + HEADER_LEN as u64;
                    while offset < record_end {
                        let count = scratch.len().min((record_end - offset) as usize);
                        let read = self
                            .file
                            .read_at(&mut scratch[..count], offset)
                            .map_err(|error| WalSetupError::Io("validate journal record", error))?;
                        if read == 0 {
                            break 'outer;
                        }
                        checksum.update(&scratch[..read]);
                        offset += read as u64;
                    }
                    if checksum.finish() != stored_crc {
                        break 'outer;
                    }
                    if !record_kind_known(kind)
                        || data[17] != RECORD_VERSION
                        || data[18..24].iter().any(|byte| *byte != 0)
                    {
                        return Err(WalSetupError::UnsupportedRecordFormat);
                    }
                    return Err(WalSetupError::Replay(sql_err!(
                        sqlstate::PROGRAM_LIMIT_EXCEEDED,
                        "wal_buffer_bytes is too small to replay the journal"
                    )));
                }
                if data.len() < total {
                    continue 'outer;
                }
                if crc32c(&data[4..total]) != stored_crc {
                    break 'outer;
                }
                if !record_kind_known(kind)
                    || data[17] != RECORD_VERSION
                    || data[18..24].iter().any(|byte| *byte != 0)
                {
                    return Err(WalSetupError::UnsupportedRecordFormat);
                }
                if decode_op(kind, &data[HEADER_LEN..total]).is_none() {
                    return Err(WalSetupError::Replay(sql_err!(
                        sqlstate::DATA_EXCEPTION,
                        "invalid journal operation payload (kind {}, LSN {})",
                        kind,
                        lsn
                    )));
                }
                last_seen_lsn = lsn;
                pending.push((lsn, data[16..total].to_vec()));
                parsed_offset += total as u64;
                journal.buffer.consume(total);
                if !matches!(kind, KIND_COMMIT | KIND_PREPARE_TRANSACTION) {
                    continue;
                }

                for (record_lsn, record) in &pending {
                    if *record_lsn > floor {
                        apply(*record_lsn, record).map_err(WalSetupError::Replay)?;
                    }
                }
                journal.last_lsn = lsn;
                journal.write_offset = parsed_offset;
                pending.clear();
            }
        }
        journal.buffer.clear();
        Ok(())
    }

    fn stage_index(&self, transaction_id: u32) -> Option<usize> {
        assert_ne!(
            transaction_id, 0,
            "zero is reserved for an unclaimed WAL stage"
        );
        self.stages
            .iter()
            .position(|stage| stage.transaction_id.load(Ordering::Acquire) == transaction_id)
    }

    fn stage_state(&self, index: usize) -> MutexGuard<'_, StageState> {
        self.stages[index]
            .state
            .lock()
            .expect("WAL stage lock poisoned")
    }

    /// The stage of `transaction_id`, locked, claiming a free one first.
    fn claim_stage(
        &self,
        transaction_id: u32,
    ) -> Result<(usize, MutexGuard<'_, StageState>), SqlError> {
        if let Some(index) = self.stage_index(transaction_id) {
            let state = self.stage_state(index);
            if state.database != crate::sql::execution_database_oid() {
                return Err(sql_err!(
                    sqlstate::INVALID_TRANSACTION_TERMINATION,
                    "transaction WAL cannot cross database catalogs"
                ));
            }
            return Ok((index, state));
        }
        for (index, stage) in self.stages.iter().enumerate() {
            if stage
                .transaction_id
                .compare_exchange(0, transaction_id, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let mut state = self.stage_state(index);
                state.database = crate::sql::execution_database_oid();
                state.buffer.clear();
                return Ok((index, state));
            }
        }
        Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "concurrent WAL staging exceeds max_connections ({})",
            self.stages.len()
        ))
    }

    /// Frees a stage whose buffer is empty; the caller holds its lock.
    fn release_stage(&self, index: usize, state: &mut StageState) {
        state.buffer.clear();
        self.stages[index]
            .transaction_id
            .store(0, Ordering::Release);
    }

    pub(crate) fn select_database(&self, database: crate::storage::DatabaseOid) {
        crate::sql::set_execution_database_oid(database);
    }

    /// Byte position inside one transaction's private stage. Savepoints use
    /// this to discard only their own tail.
    pub fn stage_mark(&self, transaction_id: u32) -> usize {
        self.stage_index(transaction_id)
            .map_or(0, |index| self.stage_state(index).buffer.mark())
    }

    #[cfg(test)]
    pub(crate) fn staged_bytes_for_tests(&self, transaction_id: u32) -> Vec<u8> {
        self.stage_index(transaction_id)
            .map_or_else(Vec::new, |index| {
                self.stage_state(index).buffer.readable().to_vec()
            })
    }

    /// Current record/byte totals in one transaction's private stage.
    /// EXPLAIN WAL snapshots this before and after execution; publication
    /// still owns the same bytes and does not depend on the telemetry.
    pub(crate) fn stage_stats(&self, transaction_id: u32) -> (u64, u64) {
        let Some(index) = self.stage_index(transaction_id) else {
            return (0, 0);
        };
        let state = self.stage_state(index);
        let staged = state.buffer.readable();
        let mut offset = 0usize;
        let mut records = 0u64;
        while offset < staged.len() {
            debug_assert!(staged.len() - offset >= HEADER_LEN);
            let payload_len =
                u32::from_le_bytes(staged[offset + 4..offset + 8].try_into().unwrap()) as usize;
            let total = HEADER_LEN + payload_len;
            debug_assert!(offset + total <= staged.len());
            offset += total;
            records = records.saturating_add(1);
        }
        (records, staged.len() as u64)
    }

    pub(crate) fn commit_boundary_bytes() -> usize {
        HEADER_LEN
            + encoded_payload_len(&WalOp::Commit {
                transaction_id: 0,
                assigned_transaction_identity: false,
                committed_at: Some(0),
            })
    }

    pub(crate) fn prepare_boundary_bytes(
        metadata: crate::sql::two_phase::PreparedTransactionMetadata,
    ) -> usize {
        HEADER_LEN
            + encoded_payload_len(&WalOp::PrepareTransaction {
                transaction_id: metadata.transaction_id,
                owner: metadata.owner,
                database: metadata.database.get(),
                prepared_at: metadata.prepared_at,
                gid: metadata.gid.as_str(),
            })
    }

    pub fn truncate_stage(&self, transaction_id: u32, mark: usize) {
        let Some(index) = self.stage_index(transaction_id) else {
            debug_assert_eq!(mark, 0);
            return;
        };
        let mut state = self.stage_state(index);
        state.buffer.truncate_to(mark);
        if state.buffer.is_empty() {
            self.release_stage(index, &mut state);
        }
    }

    pub fn discard_stage(&self, transaction_id: u32) {
        if let Some(index) = self.stage_index(transaction_id) {
            let mut state = self.stage_state(index);
            self.release_stage(index, &mut state);
        }
    }

    /// Resolve a shared reservation before claiming a transaction stage. Failure
    /// must reach the caller's existing staging-error rollback path.
    pub(crate) fn stage_reserved(
        &self,
        transaction_id: u32,
        position: crate::storage::ReservedLogPosition,
        operation: &WalOp,
    ) -> Result<(), SqlError> {
        self.stage(transaction_id, position.resolve()?, operation)
    }

    /// Encodes one record into a transaction-private buffer. The LSN is
    /// provisional: commit rewrites staged records into commit order before
    /// their CRCs are finalized in the durable batch.
    pub(crate) fn stage(
        &self,
        transaction_id: u32,
        provisional_lsn: u64,
        operation: &WalOp,
    ) -> Result<(), SqlError> {
        crate::sql::step_gate::assert_journal_owner("a journal record");
        let fresh = self.stage_index(transaction_id).is_none();
        let (_, mut state) = self.claim_stage(transaction_id)?;
        if fresh {
            append_record(
                &mut state.buffer,
                provisional_lsn,
                &WalOp::DatabaseScope {
                    oid: crate::sql::execution_database_oid().get(),
                },
            )?;
        }
        append_record(&mut state.buffer, provisional_lsn, operation)
    }

    /// Publishes exactly one transaction's staged records into the durable
    /// batch, assigning monotonically increasing commit-order LSNs. Returns
    /// the last assigned LSN, or `lsn_floor` for a transaction with no WAL.
    pub fn commit_stage(&self, transaction_id: u32, lsn_floor: u64) -> Result<u64, SqlError> {
        self.commit_stage_with_transaction_identity(transaction_id, lsn_floor, false)
    }

    pub(crate) fn commit_stage_with_transaction_identity(
        &self,
        transaction_id: u32,
        lsn_floor: u64,
        assigned_transaction_identity: bool,
    ) -> Result<u64, SqlError> {
        crate::sql::step_gate::assert_commit_owner("a journal commit");

        self.finish_stage(
            transaction_id,
            lsn_floor,
            &WalOp::Commit {
                transaction_id,
                assigned_transaction_identity,
                committed_at: Some(crate::sql::datetime::now_micros()),
            },
            None,
        )
    }

    pub(crate) fn prepare_stage(
        &self,
        metadata: crate::sql::two_phase::PreparedTransactionMetadata,
        lsn_floor: u64,
        records: &mut FixedBuf,
    ) -> Result<u64, SqlError> {
        if self.stage_index(metadata.transaction_id).is_none() {
            let (_, mut state) = self.claim_stage(metadata.transaction_id)?;
            append_record(
                &mut state.buffer,
                lsn_floor,
                &WalOp::DatabaseScope {
                    oid: metadata.database.get(),
                },
            )?;
        }
        self.finish_stage(
            metadata.transaction_id,
            lsn_floor,
            &WalOp::PrepareTransaction {
                transaction_id: metadata.transaction_id,
                owner: metadata.owner,
                database: metadata.database.get(),
                prepared_at: metadata.prepared_at,
                gid: metadata.gid.as_str(),
            },
            Some(records),
        )
    }

    fn finish_stage(
        &self,
        transaction_id: u32,
        lsn_floor: u64,
        boundary: &WalOp<'_>,
        mut captured_records: Option<&mut FixedBuf>,
    ) -> Result<u64, SqlError> {
        let Some(index) = self.stage_index(transaction_id) else {
            return Ok(lsn_floor);
        };
        // Lock order: a stage, then the journal.
        let mut stage = self.stage_state(index);
        let staged_len = stage.buffer.len();
        if staged_len == 0 {
            self.release_stage(index, &mut stage);
            return Ok(lsn_floor);
        }
        let staged = stage.buffer.readable();
        let mut record_count = 0_u64;
        let mut capture_bytes = 0;
        let mut staged_offset = 0;
        while staged_offset < staged_len {
            assert!(
                staged_len - staged_offset >= HEADER_LEN,
                "staged WAL contains a complete record header"
            );
            let payload_len = u32::from_le_bytes(
                staged[staged_offset + 4..staged_offset + 8]
                    .try_into()
                    .expect("record header is complete"),
            ) as usize;
            let total = HEADER_LEN + payload_len;
            assert!(
                staged_offset + total <= staged_len,
                "staged WAL contains a complete encoded record"
            );
            staged_offset += total;
            record_count += 1;
            // The prepared image keeps the LSN, length and raw record.
            // Only the journal record's CRC is omitted.
            capture_bytes += total - size_of::<u32>();
        }
        if let Some(records) = captured_records.as_ref()
            && capture_bytes > records.capacity()
        {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "prepared transaction exceeds wal_buffer_bytes ({})",
                records.capacity()
            ));
        }
        let final_lsn = lsn_floor
            .checked_add(record_count)
            .and_then(|lsn| lsn.checked_add(1))
            .ok_or_else(|| sql_err!(sqlstate::PROGRAM_LIMIT_EXCEEDED, "WAL LSN space exhausted"))?;
        let boundary_bytes = HEADER_LEN + encoded_payload_len(boundary);
        let mut journal = self.journal();
        if journal.buffer.capacity() - journal.buffer.len() < staged_len + boundary_bytes {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "transaction exceeds wal_buffer_bytes ({}); raise it or commit in smaller batches",
                journal.buffer.capacity()
            ));
        }
        if journal
            .write_offset
            .checked_add(journal.buffer.len() as u64)
            .and_then(|used| used.checked_add((staged_len + boundary_bytes) as u64))
            .is_none_or(|used| used > self.capacity)
        {
            return Err(sql_err!(
                JOURNAL_FULL,
                "WAL journal is full; run CHECKPOINT (or raise wal_bytes)"
            ));
        }
        assert!(
            journal.buffer.is_empty(),
            "a prior committed WAL batch must be flushed before another commit"
        );
        assert!(
            lsn_floor >= journal.last_lsn,
            "commit LSN floor must not regress"
        );

        let durable_mark = journal.buffer.mark();
        let appended = journal.buffer.append(stage.buffer.readable());
        assert!(
            appended,
            "stage size was checked against durable buffer capacity"
        );

        let mut next_lsn = lsn_floor;
        let mut offset = durable_mark;
        while offset < durable_mark + staged_len {
            let payload_len = u32::from_le_bytes(
                journal.buffer.filled_mut()[offset + 4..offset + 8]
                    .try_into()
                    .expect("record header is complete"),
            ) as usize;
            let total = HEADER_LEN + payload_len;
            assert!(
                offset + total <= durable_mark + staged_len,
                "staged WAL contains a complete encoded record"
            );
            next_lsn += 1;
            let filled = journal.buffer.filled_mut();
            filled[offset + 8..offset + 16].copy_from_slice(&next_lsn.to_le_bytes());
            let crc = crc32c(&filled[offset + 4..offset + total]);
            filled[offset..offset + 4].copy_from_slice(&crc.to_le_bytes());
            offset += total;
        }
        assert_eq!(next_lsn + 1, final_lsn);
        if let Some(records) = captured_records.as_mut() {
            records.clear();
            let durable = journal.buffer.readable();
            let mut at = durable_mark;
            while at < durable_mark + staged_len {
                let payload_len =
                    u32::from_le_bytes(durable[at + 4..at + 8].try_into().unwrap()) as usize;
                let total = HEADER_LEN + payload_len;
                let raw = &durable[at + 16..at + total];
                let lsn = &durable[at + 8..at + 16];
                assert!(
                    records.append(lsn)
                        && records.append(&(raw.len() as u32).to_le_bytes())
                        && records.append(raw),
                    "the prepared image was sized before journal mutation"
                );
                at += total;
            }
        }
        // A transaction becomes replayable only when its typed terminal marker
        // is present. Recovery retains prepare batches and applies commit
        // batches; a torn prefix is neither.
        append_record(&mut journal.buffer, final_lsn, boundary)?;
        if staged_len > 0 && journal.batch_first_lsn == 0 {
            journal.batch_first_lsn = lsn_floor + 1;
            journal.batch_start_offset = journal.write_offset + durable_mark as u64;
        }
        journal.last_lsn = final_lsn;
        journal.dirty = true;
        drop(journal);
        self.release_stage(index, &mut stage);
        THREAD_COMMIT_LSN.with(|lsn| lsn.set(lsn.get().max(final_lsn)));
        Ok(final_lsn)
    }

    /// Appends one already-committed record. This exists for recovery-format
    /// tests; transactional SQL must use [`Self::stage`] and
    /// [`Self::commit_stage`].
    #[cfg(test)]
    pub(crate) fn append_committed(&self, lsn: u64, operation: &WalOp) -> Result<(), SqlError> {
        let mut journal = self.journal();
        if journal.write_offset
            + journal.buffer.len() as u64
            + (HEADER_LEN + encoded_payload_len(operation)) as u64
            > self.capacity
        {
            return Err(sql_err!(
                JOURNAL_FULL,
                "WAL journal is full; run CHECKPOINT (or raise wal_bytes)"
            ));
        }
        assert!(lsn > journal.last_lsn, "LSNs must be strictly increasing");
        if journal.batch_first_lsn == 0 {
            journal.batch_first_lsn = lsn;
            journal.batch_start_offset = journal.write_offset + journal.buffer.len() as u64;
        }
        append_record(&mut journal.buffer, lsn, operation)?;
        journal.last_lsn = lsn;
        journal.dirty = true;
        Ok(())
    }

    /// Bytes of committed-but-not-yet-uploaded WAL accumulated in the current
    /// upload batch (the marker is cleared once its bytes are uploaded). Zero
    /// when nothing awaits upload.
    pub fn pending_batch_bytes(&self) -> u64 {
        let journal = self.journal();
        if journal.batch_first_lsn == 0 {
            return 0;
        }
        journal
            .write_offset
            .saturating_sub(journal.batch_start_offset)
    }

    /// Reads `len` bytes at file `offset` into `out` (for segment upload).
    pub fn read_range(&self, offset: u64, out: &mut [u8]) -> std::io::Result<()> {
        use std::os::unix::fs::FileExt;
        self.file.read_exact_at(out, offset)
    }

    /// Reads one complete transaction strictly newer than `floor` without
    /// changing recovery state. `scratch` is caller-owned fixed storage: the
    /// callback receives the complete framed transaction only after its Commit
    /// record has passed CRC and framing validation.
    pub fn next_committed_after(
        &self,
        floor: u64,
        ceiling: u64,
        scratch: &mut FixedBuf,
        mut apply: impl FnMut(u64, &[u8]) -> Result<(), SqlError>,
    ) -> Result<Option<u64>, SqlError> {
        scratch.clear();
        let (write_offset, record_limit) = {
            let journal = self.journal();
            (journal.write_offset, journal.buffer.capacity())
        };
        let mut offset = 0u64;
        let mut previous_lsn = 0u64;
        while offset < write_offset {
            let mut header = [0u8; HEADER_LEN];
            self.file
                .read_exact_at(&mut header, offset)
                .map_err(|_| sql_err!(sqlstate::IO_ERROR, "cannot read durable WAL record"))?;
            let payload_len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            let lsn = u64::from_le_bytes(header[8..16].try_into().unwrap());
            let total = HEADER_LEN.checked_add(payload_len).ok_or_else(|| {
                sql_err!(
                    sqlstate::PROTOCOL_VIOLATION,
                    "corrupt durable WAL record length"
                )
            })?;
            if total > record_limit
                || offset
                    .checked_add(total as u64)
                    .is_none_or(|end| end > write_offset)
                || lsn <= previous_lsn
            {
                return Err(sql_err!(
                    sqlstate::PROTOCOL_VIOLATION,
                    "corrupt durable WAL record"
                ));
            }
            previous_lsn = lsn;
            if lsn > ceiling {
                scratch.clear();
                return Ok(None);
            }
            if lsn <= floor {
                offset += total as u64;
                continue;
            }
            if scratch.capacity() - scratch.len() < total {
                return Err(sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "one committed WAL transaction exceeds replication buffer"
                ));
            }
            let mark = scratch.mark();
            assert!(scratch.append(&header));
            let payload = &mut scratch.writable()[..payload_len];
            self.file
                .read_exact_at(payload, offset + HEADER_LEN as u64)
                .map_err(|_| sql_err!(sqlstate::IO_ERROR, "cannot read durable WAL payload"))?;
            scratch.advance(payload_len);
            if crc32c(&scratch.filled_mut()[mark + 4..mark + total])
                != u32::from_le_bytes(header[..4].try_into().unwrap())
                || decode_record(&scratch.readable()[mark + 16..mark + total]).is_none()
            {
                return Err(sql_err!(
                    sqlstate::PROTOCOL_VIOLATION,
                    "corrupt durable WAL record"
                ));
            }
            offset += total as u64;
            if header[16] != KIND_COMMIT {
                continue;
            }
            apply(lsn, scratch.readable())?;
            scratch.clear();
            return Ok(Some(lsn));
        }
        scratch.clear();
        Ok(None)
    }

    /// Makes everything appended so far durable. Aborts the process on I/O
    /// failure: the in-memory state is already ahead of the journal, and
    /// restart-with-replay is the only consistent way forward.
    pub fn commit(&self) {
        self.sync_publication(false);
    }

    /// Sync and optionally take the upload range under the journal lock.
    /// A concurrent append belongs to a later durable frontier and range.
    pub(crate) fn sync_publication(&self, take_batch: bool) -> (u64, Option<CommittedBatch>) {
        let mut journal = self.journal();
        if journal.dirty {
            self.flush_buffer(&mut journal);
            if !fsync_durable(self.file.as_raw_fd()) {
                die("pos3ql: WAL fsync failed; aborting for consistency\n");
            }
            journal.dirty = false;
        }
        let batch = (take_batch && journal.batch_first_lsn != 0).then(|| CommittedBatch {
            first_lsn: core::mem::take(&mut journal.batch_first_lsn),
            start: journal.batch_start_offset,
            end: journal.write_offset,
        });
        (journal.last_lsn, batch)
    }

    /// After a checkpoint made everything up to the current LSN durable in
    /// object storage, the journal restarts from the beginning. Stale bytes
    /// beyond the new tail are defused by the monotonic-LSN replay rule.
    pub fn reset_after_checkpoint(&self) {
        let mut journal = self.journal();
        journal.buffer.clear();
        journal.write_offset = 0;
        journal.dirty = false;
        journal.batch_first_lsn = 0;
        journal.batch_start_offset = 0;
    }

    fn flush_buffer(&self, journal: &mut Journal) {
        if journal.buffer.is_empty() {
            return;
        }
        let data = journal.buffer.readable();
        if self.file.write_all_at(data, journal.write_offset).is_err() {
            die("pos3ql: WAL write failed; aborting for consistency\n");
        }
        journal.write_offset += data.len() as u64;
        let n = data.len();
        journal.buffer.consume(n);
    }
}

/// Durable sync: F_FULLFSYNC on macOS (plain fsync does not reach the
/// platter there), fdatasync on Linux, fsync elsewhere.
fn fsync_durable(fd: std::os::fd::RawFd) -> bool {
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::fcntl(fd, libc::F_FULLFSYNC, 0) };
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::fdatasync(fd) };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let rc = unsafe { libc::fsync(fd) };
    rc == 0
}

/// Post-freeze fatal path: raw write + abort (no allocating panic).
fn die(msg: &str) -> ! {
    unsafe {
        libc::write(2, msg.as_ptr().cast(), msg.len());
    }
    std::process::abort();
}

fn op_kind(operation: &WalOp) -> u8 {
    match operation {
        WalOp::DatabaseScope { .. } => KIND_DATABASE_SCOPE,
        WalOp::CreateLargeObject { .. } => KIND_CREATE_LARGE_OBJECT,
        WalOp::DropLargeObject { .. } => KIND_DROP_LARGE_OBJECT,
        WalOp::SetForeignDataWrapper { .. } => KIND_SET_FOREIGN_DATA_WRAPPER_V2,
        WalOp::SetForeignServer { .. } => KIND_SET_FOREIGN_SERVER,
        WalOp::SetUserMapping { .. } => KIND_SET_USER_MAPPING,
        WalOp::SetForeignTable { .. } | WalOp::RestoreForeignTable(_) => KIND_SET_FOREIGN_TABLE,
        WalOp::CreateTable { definition, .. } => {
            if definition.needs_typed_journal() {
                KIND_CREATE_TYPED
            } else {
                KIND_CREATE
            }
        }
        WalOp::RestoreTable(_) => KIND_CREATE,
        WalOp::RestoreTypedTable(_) => KIND_CREATE_TYPED,
        WalOp::DropTable { .. } => KIND_DROP,
        WalOp::Upsert { .. } => KIND_UPSERT_V2,
        WalOp::Delete { .. } => KIND_DELETE,
        WalOp::Truncate { .. } => KIND_TRUNCATE_WIDE,
        WalOp::LogicalMessage { .. } => KIND_LOGICAL_MESSAGE,
        WalOp::CreateView { sql, .. } => {
            if crate::sql::enum_values::is_bound_query(sql) {
                KIND_CREATE_VIEW_BOUND
            } else {
                KIND_CREATE_VIEW_V2
            }
        }
        WalOp::DropView { .. } => KIND_DROP_VIEW,
        WalOp::SetViewOptions { .. } => KIND_SET_VIEW_OPTIONS,
        WalOp::SetViewColumns { .. } => KIND_SET_VIEW_COLUMNS_V2,
        WalOp::RenameView { .. } => KIND_RENAME_VIEW,
        WalOp::SetRule { .. } => KIND_SET_RULE,
        WalOp::DropRule { .. } => KIND_DROP_RULE,
        WalOp::CreatePublication { .. } => KIND_CREATE_PUBLICATION_V3,
        WalOp::DropPublication { .. } => KIND_DROP_PUBLICATION,
        WalOp::AlterPublication { .. } => KIND_ALTER_PUBLICATION_V3,
        WalOp::SetPublicationOwner { .. } => KIND_SET_PUBLICATION_OWNER,
        WalOp::RenamePublication { .. } => KIND_RENAME_PUBLICATION,
        WalOp::CreateSubscription { .. } => KIND_CREATE_SUBSCRIPTION,
        WalOp::DropSubscription { .. } => KIND_DROP_SUBSCRIPTION,
        WalOp::AdvanceSubscription { .. } => KIND_ADVANCE_SUBSCRIPTION,
        WalOp::SetSubscriptionEnabled { .. } => KIND_SET_SUBSCRIPTION_ENABLED,
        WalOp::SetSubscriptionBootstrap { .. } => KIND_SET_SUBSCRIPTION_BOOTSTRAP,
        WalOp::ResetSubscriptionRelations { .. } => KIND_RESET_SUBSCRIPTION_RELATIONS,
        WalOp::AddSubscriptionRelation { .. } => KIND_ADD_SUBSCRIPTION_RELATION,
        WalOp::FailSubscription { .. } => KIND_FAIL_SUBSCRIPTION,
        WalOp::AlterSubscription { .. } => KIND_ALTER_SUBSCRIPTION,
        WalOp::SetSubscriptionOwner { .. } => KIND_SET_SUBSCRIPTION_OWNER,
        WalOp::RenameSubscription { .. } => KIND_RENAME_SUBSCRIPTION,
        WalOp::AlterReplicationSlot { .. } => KIND_ALTER_REPLICATION_SLOT,
        WalOp::CreateTrigger { .. } => KIND_CREATE_TRIGGER_V2,
        WalOp::DropTrigger { .. } => KIND_DROP_TRIGGER,
        WalOp::AlterTrigger { .. } => KIND_ALTER_TRIGGER_V2,
        WalOp::SetPolicy { .. } => KIND_SET_POLICY_V2,
        WalOp::DropPolicy { .. } => KIND_DROP_POLICY,
        WalOp::Commit { .. } => KIND_COMMIT,
        WalOp::PrepareTransaction { .. } => KIND_PREPARE_TRANSACTION,
        WalOp::PreparedLocks { .. } => KIND_PREPARED_LOCKS,
        WalOp::CommitPrepared { .. } => KIND_COMMIT_PREPARED,
        WalOp::RollbackPrepared { .. } => KIND_ROLLBACK_PREPARED,
        WalOp::CreateReplicationSlot { .. } => KIND_CREATE_REPLICATION_SLOT,
        WalOp::DropReplicationSlot { .. } => KIND_DROP_REPLICATION_SLOT,
        WalOp::AdvanceReplicationSlot { .. } => KIND_ADVANCE_REPLICATION_SLOT,
        WalOp::CreateIndex { .. } => KIND_CREATE_INDEX,
        WalOp::BrinMaintenance { .. } => KIND_BRIN_MAINTENANCE,
        WalOp::IndexRelationCounts { .. } => KIND_INDEX_RELATION_COUNTS,
        WalOp::AlterIndexDefinition { .. } => KIND_ALTER_INDEX_DEFINITION_V2,
        WalOp::CreateTablespace { .. } => KIND_CREATE_TABLESPACE,
        WalOp::AlterTablespace { .. } => KIND_ALTER_TABLESPACE,
        WalOp::DropTablespace { .. } => KIND_DROP_TABLESPACE,
        WalOp::CreateAccessMethod { .. } => KIND_CREATE_ACCESS_METHOD,
        WalOp::DropAccessMethod { .. } => KIND_DROP_ACCESS_METHOD,
        WalOp::CreateDatabase { .. } => KIND_CREATE_DATABASE,
        WalOp::AlterDatabase { .. } => KIND_ALTER_DATABASE,
        WalOp::DropDatabase { .. } => KIND_DROP_DATABASE,
        WalOp::DropIndex { .. } => KIND_DROP_INDEX,
        WalOp::RenameIndex { .. } => KIND_RENAME_INDEX,
        WalOp::CreateSchema { .. } => KIND_CREATE_SCHEMA,
        WalOp::DropSchema { .. } => KIND_DROP_SCHEMA,
        WalOp::RenameSchema { .. } => KIND_RENAME_SCHEMA,
        WalOp::UpsertExtension { .. } => KIND_UPSERT_EXTENSION,
        WalOp::DropExtension { .. } => KIND_DROP_EXTENSION,
        WalOp::SetExtensionDependency { .. } => KIND_SET_EXTENSION_DEPENDENCY,
        WalOp::SetTableSchema { .. } => KIND_SET_TABLE_SCHEMA,
        WalOp::SetSequenceSchema { .. } => KIND_SET_SEQUENCE_SCHEMA,
        WalOp::RenameSequence { .. } => KIND_RENAME_SEQUENCE,
        WalOp::SetViewSchema { .. } => KIND_SET_VIEW_SCHEMA,
        WalOp::SetExtensionConfig { .. } => KIND_SET_EXTENSION_CONFIG,
        WalOp::DropTableFk { .. } => KIND_DROP_FK,
        WalOp::CreateMatview { .. } => KIND_CREATE_MATVIEW,
        WalOp::DropMatview { .. } => KIND_DROP_MATVIEW,
        WalOp::SetMatviewPopulated { .. } => KIND_SET_MATVIEW_POPULATED,
        WalOp::CreateSequence { .. } => KIND_CREATE_SEQUENCE,
        WalOp::DropSequence { .. } => KIND_DROP_SEQUENCE,
        WalOp::SequenceAdvance { .. } => KIND_SEQUENCE_ADVANCE,
        WalOp::ResetUnloggedRelations => KIND_RESET_UNLOGGED_RELATIONS,
        WalOp::Comment { .. } => KIND_COMMENT,
        WalOp::CreateDomain(_, definition) => {
            if domain_needs_typed_journal(definition) {
                KIND_CREATE_DOMAIN_TYPED
            } else {
                KIND_CREATE_DOMAIN
            }
        }
        WalOp::RestoreDomain(_) => KIND_CREATE_DOMAIN,
        WalOp::RestoreTypedDomain(_) => KIND_CREATE_DOMAIN_TYPED,
        WalOp::DropDomain { .. } => KIND_DROP_DOMAIN,
        WalOp::CreateEnum { .. } | WalOp::RestoreEnum { .. } => KIND_CREATE_ENUM_V3,
        WalOp::DropEnum { .. } => KIND_DROP_ENUM,
        WalOp::RenameEnum { .. } => KIND_RENAME_ENUM,
        WalOp::AlterEnumIdentity { .. } => KIND_ALTER_ENUM_IDENTITY,
        WalOp::AlterCompositeIdentity { .. } => KIND_ALTER_COMPOSITE_IDENTITY,
        WalOp::CreateComposite { .. }
        | WalOp::RestoreComposite {
            wide_fields: true, ..
        } => KIND_CREATE_COMPOSITE_V2,
        WalOp::RestoreComposite {
            wide_fields: false, ..
        } => KIND_CREATE_COMPOSITE,
        WalOp::DropComposite { .. } => KIND_DROP_COMPOSITE,
        WalOp::CreateRoutine { .. }
        | WalOp::RestoreRoutine {
            wide_results: true, ..
        } => KIND_CREATE_ROUTINE_V2,
        WalOp::RestoreRoutine {
            wide_results: false,
            ..
        } => KIND_CREATE_ROUTINE,
        WalOp::SetCast { .. } => KIND_SET_CAST,
        WalOp::DropCast { .. } => KIND_DROP_CAST,
        WalOp::SetOperator { .. } => KIND_SET_OPERATOR,
        WalOp::DropOperator { .. } => KIND_DROP_OPERATOR,
        WalOp::SetOperatorFamily { .. } | WalOp::RestoreOperatorFamily(_) => {
            KIND_SET_OPERATOR_FAMILY
        }
        WalOp::DropOperatorFamily { .. } => KIND_DROP_OPERATOR_FAMILY,
        WalOp::SetOperatorClass { .. } | WalOp::RestoreOperatorClass(_) => KIND_SET_OPERATOR_CLASS,
        WalOp::DropOperatorClass { .. } => KIND_DROP_OPERATOR_CLASS,
        WalOp::SetCollation { .. } => KIND_SET_COLLATION,
        WalOp::DropCollation { .. } => KIND_DROP_COLLATION,
        WalOp::SetConversion { .. } => KIND_SET_CONVERSION,
        WalOp::DropConversion { .. } => KIND_DROP_CONVERSION,
        WalOp::SetTextSearch { .. } => KIND_SET_TEXT_SEARCH,
        WalOp::DropTextSearch { .. } => KIND_DROP_TEXT_SEARCH,
        WalOp::SetEventTrigger { .. } => KIND_SET_EVENT_TRIGGER,
        WalOp::DropEventTrigger { .. } => KIND_DROP_EVENT_TRIGGER,
        WalOp::DropRoutine { .. } => KIND_DROP_ROUTINE,
        WalOp::AlterRoutineIdentity { .. } => KIND_ALTER_ROUTINE_IDENTITY,
        WalOp::AlterDomainIdentity { .. } => KIND_ALTER_DOMAIN_IDENTITY,
        WalOp::Analyze { .. } => KIND_ANALYZE,
        WalOp::SetExtendedStatistics { .. } => KIND_SET_EXTENDED_STATISTICS,
        WalOp::DropExtendedStatistics { .. } => KIND_DROP_EXTENDED_STATISTICS,
        WalOp::AnalyzeExtendedStatistics { .. } => KIND_ANALYZE_EXTENDED_STATISTICS_V3,
        WalOp::UpsertRole { .. } => KIND_UPSERT_ROLE,
        WalOp::DropRole { .. } => KIND_DROP_ROLE,
        WalOp::RenameRole { .. } => KIND_RENAME_ROLE,
        WalOp::UpsertRoleMembership { .. } => KIND_UPSERT_ROLE_MEMBERSHIP,
        WalOp::DropRoleMembership { .. } => KIND_DROP_ROLE_MEMBERSHIP,
        WalOp::SetRoleSetting { .. } => KIND_SET_ROLE_SETTING,
        WalOp::SetSystemSetting { .. } => KIND_SET_SYSTEM_SETTING,
        WalOp::SetObjectOwner { .. } => KIND_SET_OBJECT_OWNER,
        WalOp::SetObjectAcl { .. } => KIND_SET_OBJECT_ACL,
        WalOp::SetColumnAcl { .. } => KIND_SET_COLUMN_ACL,
        WalOp::BeginTableRewrite { .. } => KIND_REWRITE_TABLE,
        WalOp::SetDefaultAcl { .. } => KIND_SET_DEFAULT_ACL,
        WalOp::ReserveCatalogSequence(_) => KIND_CATALOG_RESERVATION,
        WalOp::SetPartitionTrigger { .. } => KIND_SET_PARTITION_TRIGGER,
        WalOp::SetParameterAcl { .. } => KIND_SET_PARAMETER_ACL,
        WalOp::SetBuiltinRoutine { .. } => KIND_SET_BUILTIN_ROUTINE,
        WalOp::PreparedCatalogRow { .. } => KIND_PREPARED_CATALOG_ROW,
        WalOp::SetRelationIndexHint { .. } => KIND_SET_RELATION_INDEX_HINT,
    }
}

fn default_acl_image_len(image: crate::storage::DefaultAclGrantImage) -> usize {
    14 + usize::from(image.identity.schema.is_some()) * 8 + usize::from(image.grantee.is_some()) * 4
}

fn append_default_acl_image(
    buffer: &mut crate::mem::FixedBuf,
    image: crate::storage::DefaultAclGrantImage,
) -> bool {
    let flags =
        u8::from(image.identity.schema.is_some()) | (u8::from(image.grantee.is_some()) << 1);
    let mut ok = buffer.append(&image.identity.creation.get().to_le_bytes())
        && buffer.append(&image.identity.owner.get().to_le_bytes())
        && buffer.append(&[image.identity.class as u8, flags]);
    if let Some(schema) = image.identity.schema {
        ok &= buffer.append(&schema.created_at().to_le_bytes());
    }
    if let Some(grantee) = image.grantee {
        ok &= buffer.append(&grantee.get().to_le_bytes());
    }
    ok && buffer.append(&image.privileges.0.to_le_bytes())
        && buffer.append(&image.grant_options.0.to_le_bytes())
}

fn take_default_acl_image(
    payload: &[u8],
    at: &mut usize,
) -> Option<crate::storage::DefaultAclGrantImage> {
    let creation = u32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
    *at += 4;
    let creation = crate::storage::CatalogIdentity::parse(u64::from(creation))?;
    let owner = i32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
    *at += 4;
    let owner = crate::storage::RoleOid::parse(owner)?;
    let class = crate::storage::DefaultPrivilegeClass::from_u8(*payload.get(*at)?)?;
    *at += 1;
    let flags = *payload.get(*at)?;
    *at += 1;
    if flags & !3 != 0 {
        return None;
    }
    let schema = if flags & 1 != 0 {
        let creation = u64::from_le_bytes(payload.get(*at..*at + 8)?.try_into().ok()?);
        *at += 8;
        Some(crate::storage::SchemaIdentity::parse(creation)?)
    } else {
        None
    };
    let grantee = if flags & 2 != 0 {
        let oid = i32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
        *at += 4;
        Some(crate::storage::RoleOid::parse(oid)?)
    } else {
        None
    };
    let privileges = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
    *at += 2;
    let grant_options = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
    *at += 2;
    if privileges & !class.all_privileges().0 != 0 || grant_options & !privileges != 0 {
        return None;
    }
    let image = crate::storage::DefaultAclGrantImage {
        identity: crate::storage::DefaultAclIdentity {
            creation,
            owner,
            schema,
            class,
        },
        grantee,
        privileges: crate::storage::PrivilegeSet(privileges),
        grant_options: crate::storage::PrivilegeSet(grant_options),
    };
    image.validate().ok()?;
    Some(image)
}

fn encoded_payload_len(operation: &WalOp) -> usize {
    fn foreign_options_len(options: crate::storage::foreign::ForeignOptions) -> usize {
        1 + options
            .entries()
            .iter()
            .map(|option| 1 + option.name.as_str().len() + 2 + option.value.as_str().len())
            .sum::<usize>()
    }
    fn optional_foreign_value_len(
        value: Option<crate::util::StackStr<{ crate::storage::foreign::FOREIGN_OPTION_VALUE_MAX }>>,
    ) -> usize {
        1 + value.map_or(0, |value| 2 + value.as_str().len())
    }
    fn routine_result_len(result: crate::storage::RoutineResult) -> usize {
        2 + result.user_type.map_or(0, |identity| {
            1 + identity.schema.as_str().len() + 1 + identity.storage_name().as_str().len()
        })
    }
    fn operator_signature_len(signature: crate::storage::OperatorSignature) -> usize {
        1 + signature.left.map_or(0, routine_result_len)
            + signature.right.map_or(0, routine_result_len)
    }
    fn text_search_definition_len(definition: crate::storage::TextSearchDefinition) -> usize {
        let common =
            1 + definition.schema().as_str().len() + 1 + definition.name().as_str().len() + 4;
        common
            + match definition {
                crate::storage::TextSearchDefinition::Parser { .. } => 20,
                crate::storage::TextSearchDefinition::Template { .. } => 9,
                crate::storage::TextSearchDefinition::Dictionary { options, .. } => {
                    8 + 1 + options.as_str().len() + 3
                }
                crate::storage::TextSearchDefinition::Configuration { mappings, .. } => {
                    8 + mappings
                        .counts
                        .iter()
                        .map(|count| 1 + usize::from(*count) * 4)
                        .sum::<usize>()
                }
            }
    }
    match operation {
        WalOp::DatabaseScope { .. } => 4,
        WalOp::CreateLargeObject { .. } => 13,
        WalOp::DropLargeObject { .. } => 4,
        WalOp::SetForeignDataWrapper { definition, .. } => {
            13 + definition.map_or(0, |definition| {
                // Name, handler and validator routine OIDs, options.
                1 + definition.name.as_str().len() + 8 + foreign_options_len(definition.options)
            })
        }
        WalOp::SetForeignServer { definition, .. } => {
            13 + definition.map_or(0, |definition| {
                1 + definition.name.as_str().len()
                    + 2
                    + optional_foreign_value_len(definition.server_type)
                    + optional_foreign_value_len(definition.version)
                    + foreign_options_len(definition.options)
            })
        }
        WalOp::SetUserMapping { definition, .. } => {
            11 + definition.map_or(0, |definition| {
                2 + 3 + foreign_options_len(definition.options)
            })
        }
        WalOp::SetForeignTable { definition, .. } => {
            11 + definition.as_ref().map_or(0, |definition| {
                4 + foreign_options_len(definition.options)
                    + 1
                    + definition.column_options.entries().len() * 3
                    + definition
                        .column_options
                        .entries()
                        .iter()
                        .map(|column| {
                            1 + column.option.name.as_str().len()
                                + 2
                                + column.option.value.as_str().len()
                        })
                        .sum::<usize>()
            })
        }
        WalOp::RestoreTable(payload) | WalOp::RestoreTypedTable(payload) => payload.len(),
        WalOp::CreateTable { definition, .. } => definition.payload_len(),
        WalOp::BeginTableRewrite {
            previous_schema,
            previous_name,
            rows,
            ..
        } => {
            1 + previous_schema.len()
                + 1
                + previous_name.len()
                + 1
                + if rows.rewrites() {
                    ColumnSet::ENCODED_BYTES
                } else {
                    0
                }
                + MAX_COLUMNS * 2
        }
        WalOp::DropTable { schema, name, .. } => 10 + 1 + name.len() + 1 + schema.len(),
        WalOp::Upsert {
            schema,
            table,
            row,
            old_row,
            ..
        } => {
            1 + table.len()
                + 8
                + 4
                + row.len()
                + 1
                + schema.len()
                + 2
                + old_row.map_or(0, |old| 4 + old.len())
                + 4
        }
        WalOp::Delete {
            schema,
            table,
            old_row,
            ..
        } => {
            1 + table.len() + 8 + 1 + schema.len() + 1 + old_row.map_or(0, |old| 4 + old.len()) + 4
        }
        WalOp::Truncate { tables, .. } => 2 + tables.len() + 1 + 4,
        WalOp::LogicalMessage {
            prefix, content, ..
        } => 1 + 8 + 4 + 2 + prefix.len() + 4 + content.len(),
        WalOp::CreateView {
            identity: _,
            schema,
            name,
            columns,
            sql,
            path,
            options: _,
            dependencies,
        } => {
            crate::storage::ViewCatalogIdentity::ENCODED_BYTES
                + 1
                + name.len()
                + columns.encoded_len()
                + 2
                + sql.len()
                + 1
                + schema.len()
                + 2
                + path.len()
                + crate::storage::ViewOptions::ENCODED_BYTES
                + dependencies.encoded_len()
        }
        WalOp::DropView { schema, name } => 1 + name.len() + 1 + schema.len(),
        WalOp::SetViewOptions { schema, name, .. } => {
            1 + name.len() + 1 + schema.len() + crate::storage::ViewOptions::ENCODED_BYTES
        }
        WalOp::SetViewColumns {
            schema,
            name,
            columns,
        } => 1 + name.len() + 1 + schema.len() + columns.encoded_len(),
        WalOp::RenameView {
            schema,
            name,
            new_name,
        } => 1 + name.len() + 1 + schema.len() + 1 + new_name.len(),
        WalOp::SetRule {
            table_schema,
            table,
            name,
            source,
            action_count,
            path,
            dependencies,
            ..
        } => {
            1 + 8
                + 2
                + 2
                + table_schema.len()
                + 1
                + table.len()
                + 1
                + name.len()
                + 2
                + 2
                + source.len()
                + 4
                + 1
                + usize::from(*action_count) * 4
                + 1
                + 2
                + path.len()
                + dependencies.encoded_len()
        }
        WalOp::DropRule {
            table_schema,
            table,
            name,
            ..
        } => 1 + 1 + table_schema.len() + 1 + table.len() + 1 + name.len(),
        WalOp::CreatePublication {
            name,
            table_count,
            schema_count,
            table_filter_sql,
            ..
        } => {
            8 + 1
                + name.len()
                + 2
                + 1
                + 1
                + 1
                + table_count * (3 + ColumnSet::ENCODED_BYTES)
                + schema_count
                + table_filter_sql[..*table_count]
                    .iter()
                    .map(|filter| 2 + filter.as_str().len())
                    .sum::<usize>()
        }
        WalOp::DropPublication { name } => 1 + name.len(),
        WalOp::AlterPublication {
            name,
            table_count,
            schema_count,
            table_filter_sql,
            ..
        } => {
            1 + name.len()
                + 1
                + 1
                + 1
                + table_count * (3 + ColumnSet::ENCODED_BYTES)
                + schema_count
                + table_filter_sql[..*table_count]
                    .iter()
                    .map(|filter| 2 + filter.as_str().len())
                    .sum::<usize>()
        }
        WalOp::SetPublicationOwner { name, .. } => 1 + name.len() + 2,
        WalOp::RenamePublication { name, new_name } => 1 + name.len() + 1 + new_name.len(),
        WalOp::CreateSubscription {
            name,
            connection,
            publications,
            publication_count,
            slot,
            ..
        } => {
            8 + 1
                + name.len()
                + 2
                + 2
                + connection.len()
                + 1
                + publications[..*publication_count]
                    .iter()
                    .map(|name| 1 + name.as_str().len())
                    .sum::<usize>()
                + 1
                + 1
                + 18
                + match slot {
                    crate::storage::SubscriptionSlot::Absent => 1,
                    crate::storage::SubscriptionSlot::External(name)
                    | crate::storage::SubscriptionSlot::Managed(name) => 2 + name.as_str().len(),
                }
        }
        WalOp::DropSubscription { name } => 1 + name.len(),
        WalOp::AdvanceSubscription { name, .. } => 1 + name.len() + 8 + 8 + 8 + 8,
        WalOp::SetSubscriptionEnabled { name, .. } => 1 + name.len() + 1,
        WalOp::SetSubscriptionBootstrap { name, .. } => 1 + name.len() + 1,
        WalOp::ResetSubscriptionRelations { name, .. } => 1 + name.len() + 8 + 8,
        WalOp::AddSubscriptionRelation {
            name,
            schema,
            table,
            ..
        } => 1 + name.len() + 8 + 8 + 1 + schema.len() + 1 + table.len() + 1,
        WalOp::FailSubscription { name, message, .. } => {
            1 + name.len() + 8 + 8 + 5 + 1 + message.len()
        }
        WalOp::AlterSubscription {
            name,
            connection,
            publications,
            publication_count,
            slot,
            ..
        } => {
            1 + name.len()
                + 2
                + connection.len()
                + 1
                + publications[..*publication_count]
                    .iter()
                    .map(|publication| 1 + publication.as_str().len())
                    .sum::<usize>()
                + 18
                + match slot {
                    crate::storage::SubscriptionSlot::Absent => 1,
                    crate::storage::SubscriptionSlot::External(name)
                    | crate::storage::SubscriptionSlot::Managed(name) => 2 + name.as_str().len(),
                }
        }
        WalOp::SetSubscriptionOwner { name, .. } => 1 + name.len() + 2,
        WalOp::RenameSubscription { name, new_name } => 1 + name.len() + 1 + new_name.len(),
        WalOp::CreateTrigger {
            name,
            target: _,
            table_schema,
            table,
            function_schema,
            function,
            referenced_schema,
            referenced_table,
            old_table,
            new_table,
            when,
            arguments,
            argument_count,
            ..
        } => {
            crate::storage::CatalogPosition::ENCODED_BYTES
                + 1
                + name.len()
                + 1
                + 1
                + table_schema.len()
                + 1
                + table.len()
                + 1
                + function_schema.len()
                + 1
                + function.len()
                + 4
                + referenced_schema.map_or(0, str::len)
                + referenced_table.map_or(0, str::len)
                + 8
                + ColumnSet::ENCODED_BYTES
                + old_table.map_or(0, str::len)
                + new_table.map_or(0, str::len)
                + when.map_or(0, str::len)
                + 1
                + arguments[..*argument_count]
                    .iter()
                    .map(|argument| 1 + argument.len())
                    .sum::<usize>()
        }
        WalOp::DropTrigger {
            name,
            target: _,
            table_schema,
            table,
            ..
        } => {
            crate::storage::CatalogPosition::ENCODED_BYTES
                + 1
                + name.len()
                + 1
                + 1
                + table_schema.len()
                + 1
                + table.len()
        }
        WalOp::AlterTrigger {
            name,
            target: _,
            table_schema,
            table,
            new_name,
            when,
            ..
        } => {
            crate::storage::CatalogPosition::ENCODED_BYTES
                + 1
                + name.len()
                + 1
                + 1
                + table_schema.len()
                + 1
                + table.len()
                + 1
                + new_name.len()
                + 1
                + 2
                + when.map_or(0, str::len)
        }
        WalOp::SetPolicy {
            schema,
            table,
            name,
            roles,
            using,
            with_check,
            dependencies,
            ..
        } => {
            crate::storage::CatalogPosition::ENCODED_BYTES
                + 1
                + schema.len()
                + 1
                + table.len()
                + 1
                + name.len()
                + 6
                + roles.iter().map(|role| 1 + role.len()).sum::<usize>()
                + 2
                + using.map_or(0, str::len)
                + 2
                + with_check.map_or(0, str::len)
                + dependencies.encoded_len()
        }
        WalOp::DropPolicy {
            schema,
            table,
            name,
            ..
        } => {
            crate::storage::CatalogPosition::ENCODED_BYTES
                + 1
                + schema.len()
                + 1
                + table.len()
                + 1
                + name.len()
        }
        WalOp::Commit { committed_at, .. } => 5 + usize::from(committed_at.is_some()) * 8,
        WalOp::PrepareTransaction { gid, .. } => 4 + 4 + 4 + 8 + 1 + gid.len(),
        WalOp::PreparedLocks { encoded, .. } => 4 + 4 + encoded.len(),
        WalOp::CommitPrepared { gid } | WalOp::RollbackPrepared { gid } => 1 + gid.len(),
        WalOp::CreateReplicationSlot { name, .. } => 1 + name.len() + 8 + 1,
        WalOp::AlterReplicationSlot { name, .. } => 1 + name.len() + 1,
        WalOp::DropReplicationSlot { name } => 1 + name.len(),
        WalOp::AdvanceReplicationSlot { name, .. } => 1 + name.len() + 8,
        WalOp::CreateIndex {
            created_at: _,
            schema,
            name,
            table,
            n_cols,
            predicate,
            n_include_cols,
            expressions,
            operator_class_options,
            expression_dependencies,
            definition,
            ..
        } => {
            crate::storage::IndexRelationSource::ENCODED_BYTES
                + 8
                + 1
                + name.len()
                + 1
                + table.len()
                + 1
                + 1
                + n_cols * 2
                + 1
                + schema.len()
                + 1
                + n_cols
                + 2
                + predicate.map_or(0, |text| 2 + text.len())
                + 2
                + n_include_cols * 2
                + 2
                + 5
                + expressions
                    .iter()
                    .take(*n_cols)
                    .enumerate()
                    .filter(|(_, value)| value.is_some())
                    .map(|(_, value)| 2 + value.unwrap().len())
                    .sum::<usize>()
                + n_cols * (crate::sql::ast::Collation::None.code().to_le_bytes().len() + 1)
                + n_cols * 5
                + 1
                + n_cols * 5
                + 1
                + operator_class_options
                    .iter()
                    .take(*n_cols)
                    .map(|options| {
                        1 + 2
                            + 4
                            + 1
                            + options.false_positive_rate.map_or(0, |value| value.len())
                            + usize::from(options.siglen.is_some()) * 2
                    })
                    .sum::<usize>()
                + 3
                + 2
                + index_definition_len(definition)
                + 1
                + expression_dependencies.encoded_len()
        }
        WalOp::BrinMaintenance { range_count, .. } => 8 + 4 + 8 + 1 + usize::from(*range_count) * 8,
        WalOp::IndexRelationCounts { .. } => INDEX_RELATION_COUNTS_BYTES,
        WalOp::AlterIndexDefinition {
            schema,
            name,
            definition,
            expressions,
            predicate,
            ..
        } => {
            1 + schema.len()
                + 1
                + name.len()
                + index_definition_len(definition)
                + 4
                + expressions
                    .iter()
                    .flatten()
                    .map(|text| 2 + text.len())
                    .sum::<usize>()
                + 1
                + predicate.map_or(0, |text| 2 + text.len())
        }
        WalOp::CreateTablespace { name, location, .. } => {
            8 + 1 + name.len() + 2 + location.len() + 24 + 2
        }
        WalOp::AlterTablespace { name, new_name, .. } => {
            1 + name.len() + 1 + new_name.len() + 24 + 2
        }
        WalOp::DropTablespace { name } => 1 + name.len(),
        WalOp::CreateAccessMethod { name, .. } => {
            crate::storage::CatalogPosition::ENCODED_BYTES + 1 + name.len() + 1
        }
        WalOp::DropAccessMethod { name } => 1 + name.len(),
        WalOp::CreateDatabase {
            definition,
            positions,
            ..
        } => 10 + database_definition_len(*definition) + positions.encoded_len(),
        WalOp::AlterDatabase { definition, .. } => 6 + database_definition_len(*definition),
        WalOp::DropDatabase { .. } => 4,
        WalOp::DropIndex { schema, name } => 1 + name.len() + 1 + schema.len(),
        WalOp::RenameIndex {
            schema,
            name,
            new_name,
        } => 1 + schema.len() + 1 + name.len() + 1 + new_name.len(),
        WalOp::CreateSchema { name, .. } | WalOp::DropSchema { name, .. } => 8 + 1 + name.len(),
        WalOp::RenameSchema { name, new_name, .. } => 8 + 1 + name.len() + 1 + new_name.len(),
        WalOp::UpsertExtension {
            name,
            schema,
            version,
            owner,
            ..
        } => 8 + 1 + name.len() + 1 + schema.len() + 1 + version.len() + 1 + owner.len() + 1,
        WalOp::DropExtension { name } => 1 + name.len(),
        WalOp::SetExtensionDependency {
            extension,
            class,
            schema,
            name,
            ..
        } => {
            1 + extension.len()
                + 1
                + usize::from(*class == crate::storage::AccessClass::Routine) * 4
                + 1
                + schema.len()
                + 1
                + name.len()
                + 2
        }
        WalOp::SetExtensionConfig {
            extension,
            schema,
            name,
            condition,
            ..
        } => {
            1 + extension.len()
                + 2
                + 1
                + 1
                + schema.len()
                + 1
                + name.len()
                + 2
                + condition.len()
                + 1
        }
        WalOp::SetTableSchema {
            schema,
            name,
            new_schema,
        }
        | WalOp::SetViewSchema {
            schema,
            name,
            new_schema,
        } => 1 + schema.len() + 1 + name.len() + 1 + new_schema.len(),
        WalOp::SetSequenceSchema {
            schema,
            name,
            new_schema,
            ..
        } => 10 + 1 + schema.len() + 1 + name.len() + 1 + new_schema.len(),
        WalOp::RenameSequence {
            schema,
            name,
            new_name,
            ..
        } => 10 + 1 + schema.len() + 1 + name.len() + 1 + new_name.len(),
        WalOp::DropTableFk {
            schema,
            table,
            fk_name,
        } => 1 + schema.len() + 1 + table.len() + 1 + fk_name.len(),
        WalOp::CreateMatview {
            schema,
            name,
            sql,
            path,
            dependencies,
            ..
        } => {
            20 + 1
                + name.len()
                + 2
                + sql.len()
                + 1
                + schema.len()
                + 2
                + path.len()
                + 1
                + dependencies.encoded_len()
        }
        WalOp::DropMatview { schema, name, .. } => 10 + 1 + name.len() + 1 + schema.len(),
        WalOp::SetMatviewPopulated { schema, name, .. } => {
            10 + 1 + name.len() + 1 + schema.len() + 1
        }
        WalOp::CreateSequence {
            schema,
            name,
            owner,
            generator_for,
            restart,
            ..
        } => {
            // name, schema, then 1 (data_type) + 5×8 (increment/min/max/start/
            // cache) + 1 (cycle).
            10 + 1
                + name.len()
                + 1
                + schema.len()
                + 2
                + 5 * 8
                + 1
                + 1
                + restart.map_or(1, |_| 9)
                + owner.map_or(0, |owner| {
                    1 + owner.table_schema.as_str().len()
                        + 1
                        + owner.table.as_str().len()
                        + 1
                        + owner.column.as_str().len()
                })
                + 1
                + generator_for.map_or(0, |generator| {
                    1 + generator.table_schema.as_str().len()
                        + 1
                        + generator.table.as_str().len()
                        + 1
                        + generator.column.as_str().len()
                })
        }
        WalOp::DropSequence { schema, name, .. } => 10 + 1 + name.len() + 1 + schema.len(),
        WalOp::CreateDomain(_, def) => {
            let de = def.default_expr.map(|e| e.as_str().len()).unwrap_or(0);
            let parent = def.base_domain.map(|d| d.storage_name().len()).unwrap_or(0);
            let parent_schema = def
                .base_domain
                .map(|d| d.schema.as_str().len())
                .unwrap_or(0);
            let base_name = def
                .base_user_type
                .map(|d| d.storage_name().len())
                .unwrap_or(0);
            let base_schema = def
                .base_user_type
                .map(|d| d.schema.as_str().len())
                .unwrap_or(0);
            let mut n = 1
                + def.not_null_name.map_or(0, |name| name.as_str().len())
                + 2
                + 8
                + 1
                + def.name.as_str().len()
                + 1
                + def.schema.as_str().len()
                + 1
                + 1
                + parent
                + 1
                + parent_schema
                + 1
                + base_name
                + 1
                + base_schema
                + 1
                + crate::storage::TypeCreation::ENCODED_BYTES
                + 4
                + 4
                + 1
                + 2
                + de
                + 1;
            for c in def.checks() {
                n += 1 + c.name.as_str().len() + 2 + c.expression.as_str().len() + 1;
            }
            n += def.constraint_identities().count()
                * crate::storage::ConstraintIdentity::ENCODED_BYTES;
            n += 4 + def.default_inputs.bytes().len();
            n
        }
        WalOp::RestoreDomain(payload)
        | WalOp::RestoreTypedDomain(payload)
        | WalOp::RestoreRoutine { payload, .. }
        | WalOp::RestoreForeignTable(payload)
        | WalOp::RestoreOperatorFamily(payload)
        | WalOp::RestoreOperatorClass(payload) => payload.len(),
        WalOp::RestoreComposite { payload, .. } => payload.len(),
        WalOp::DropDomain { schema, name } => 1 + name.len() + 1 + schema.len(),
        WalOp::CreateEnum {
            schema,
            name,
            members,
            ..
        } => {
            let mut n = 2 + 8 + 1 + name.len() + 1 + schema.len() + 4;
            for m in *members {
                n += 1
                    + m.label.as_str().len()
                    + 8
                    + 1
                    + m.legacy_label.map_or(0, |label| 1 + label.as_str().len())
                    + 4;
            }
            n
        }
        WalOp::RestoreEnum { payload, .. } => payload.len(),
        WalOp::DropEnum { schema, name } => 1 + name.len() + 1 + schema.len(),
        WalOp::RenameEnum {
            schema,
            old_name,
            new_name,
        } => 1 + old_name.len() + 1 + schema.len() + 1 + new_name.len(),
        WalOp::AlterEnumIdentity {
            schema,
            name,
            new_schema,
            new_name,
        }
        | WalOp::AlterCompositeIdentity {
            schema,
            name,
            new_schema,
            new_name,
        } => 1 + schema.len() + 1 + name.len() + 1 + new_schema.len() + 1 + new_name.len(),
        WalOp::CreateComposite {
            definition: def, ..
        } => {
            let mut n = 2 + 8 + 1 + def.name.as_str().len() + 1 + def.schema.as_str().len() + 2;
            for field in def.fields() {
                n += 1
                    + field.name.as_str().len()
                    + 2
                    + 1
                    + 1
                    + 1
                    + 4
                    + field.collation.code().to_le_bytes().len()
                    + 1;
                if let Some(identity) = field.user_type {
                    n += 1
                        + identity.schema.as_str().len()
                        + 1
                        + identity.storage_name().as_str().len();
                }
            }
            n
        }
        WalOp::DropComposite { schema, name } => 1 + name.len() + 1 + schema.len(),
        WalOp::CreateRoutine {
            definition: def,
            dependencies,
            ..
        } => {
            10 + 2
                + 3
                + 4
                + def.attributes.cost_bits.map_or(1, |_| 9)
                + def.attributes.rows_bits.map_or(1, |_| 9)
                + 1
                + def
                    .configs()
                    .iter()
                    .map(|config| 1 + config.name.as_str().len() + 2 + config.value.as_str().len())
                    .sum::<usize>()
                + 1
                + def.name.as_str().len()
                + 1
                + def.schema.as_str().len()
                + 1
                + def
                    .arguments()
                    .iter()
                    .map(|argument| {
                        1 + argument.name.as_str().len()
                            + 1
                            + 1
                            + argument.user_type.map_or(0, |identity| {
                                1 + identity.schema.as_str().len()
                                    + 1
                                    + identity.storage_name().as_str().len()
                            })
                    })
                    .sum::<usize>()
                + 1
                + def
                    .parameters()
                    .iter()
                    .map(|parameter| {
                        1 + parameter.name.as_str().len()
                            + 1
                            + 1
                            + parameter.user_type.map_or(0, |identity| {
                                1 + identity.schema.as_str().len()
                                    + 1
                                    + identity.storage_name().as_str().len()
                            })
                            + 1
                            + 2
                            + parameter
                                .mode
                                .default()
                                .map_or(0, |default| default.as_str().len())
                    })
                    .sum::<usize>()
                + 1
                + 1
                + match def.kind {
                    crate::storage::RoutineKind::Function { result }
                    | crate::storage::RoutineKind::SetFunction { result } => {
                        result.user_type.map_or(0, |identity| {
                            1 + identity.schema.as_str().len()
                                + 1
                                + identity.storage_name().as_str().len()
                        })
                    }
                    crate::storage::RoutineKind::Aggregate(aggregate) => {
                        aggregate.result_type.user_type.map_or(0, |identity| {
                            1 + identity.schema.as_str().len()
                                + 1
                                + identity.storage_name().as_str().len()
                        })
                    }
                    _ => 0,
                }
                + 2
                + match def.kind {
                    crate::storage::RoutineKind::Aggregate(aggregate) => {
                        aggregate.encode_wire().as_str().len()
                    }
                    _ => def.body.as_str().len(),
                }
                + 1
                + match def.kind {
                    crate::storage::RoutineKind::TableFunction
                    | crate::storage::RoutineKind::RecordFunction { .. } => {
                        2 + def.result_columns[..def.result_column_count]
                            .iter()
                            .map(|column| {
                                1 + column.name.as_str().len()
                                    + 1
                                    + 1
                                    + column.user_type.map_or(0, |identity| {
                                        1 + identity.schema.as_str().len()
                                            + 1
                                            + identity.storage_name().as_str().len()
                                    })
                            })
                            .sum::<usize>()
                    }
                    crate::storage::RoutineKind::Function { .. }
                    | crate::storage::RoutineKind::SetFunction { .. }
                    | crate::storage::RoutineKind::Trigger
                    | crate::storage::RoutineKind::EventTrigger
                    | crate::storage::RoutineKind::Procedure
                    | crate::storage::RoutineKind::Aggregate(_) => 0,
                }
                + 1
                + def.creation_path.as_str().len()
                + dependencies.encoded_len()
        }
        WalOp::SetCast { definition, .. } => {
            crate::storage::CatalogPosition::ENCODED_BYTES
                + routine_result_len(definition.source)
                + routine_result_len(definition.target)
                + 1
                + usize::from(matches!(
                    definition.method,
                    crate::storage::CastMethod::Function(_)
                )) * 4
                + 1
        }
        WalOp::DropCast { source, target } => {
            routine_result_len(*source) + routine_result_len(*target)
        }
        WalOp::SetOperator { definition, .. } => {
            let result = definition
                .implementation
                .result()
                .unwrap_or(crate::storage::RoutineResult::TEXT);
            crate::storage::CatalogPosition::ENCODED_BYTES
                + 1
                + definition.schema.as_str().len()
                + 1
                + definition.name.as_str().len()
                + operator_signature_len(definition.signature)
                + routine_result_len(result)
                + 4
                + 4
                + 4
                + 1
                + 4
        }
        WalOp::DropOperator {
            schema,
            name,
            signature,
        } => 1 + schema.len() + 1 + name.len() + operator_signature_len(*signature),
        WalOp::SetOperatorFamily { definition, .. } => {
            crate::storage::CatalogPosition::ENCODED_BYTES
                + 1
                + definition.schema.as_str().len()
                + 1
                + definition.name.as_str().len()
                + 4
                + 1
                + definition
                    .operators
                    .iter()
                    .filter(|member| member.used)
                    .map(|member| {
                        1 + routine_result_len(member.left) + routine_result_len(member.right) + 4
                    })
                    .sum::<usize>()
                + 1
                + definition
                    .functions
                    .iter()
                    .filter(|member| member.used)
                    .map(|member| {
                        routine_result_len(member.left) + routine_result_len(member.right) + 4
                    })
                    .sum::<usize>()
        }
        WalOp::DropOperatorFamily { schema, name } | WalOp::DropOperatorClass { schema, name } => {
            1 + schema.len() + 1 + name.len()
        }
        WalOp::SetCollation { definition, .. } => {
            1 + 8
                + 1
                + definition.schema.as_str().len()
                + 1
                + definition.name.as_str().len()
                + 4
                + 3
                + 1
                + definition.collate.as_str().len()
                + 1
                + definition.ctype.as_str().len()
                + 1
                + definition.locale.as_str().len()
                + 1
                + definition.rules.as_str().len()
                + 1
                + definition.version.as_str().len()
                + 1
        }
        WalOp::DropCollation { schema, name } | WalOp::DropConversion { schema, name } => {
            1 + schema.len() + 1 + name.len()
        }
        WalOp::SetConversion { definition, .. } => {
            1 + 8 + 1 + definition.schema.as_str().len() + 1 + definition.name.as_str().len() + 11
        }
        WalOp::SetTextSearch { definition, .. } => {
            2 + 8 + 1 + text_search_definition_len(*definition)
        }
        WalOp::DropTextSearch { schema, name, .. } => 1 + 1 + schema.len() + 1 + name.len(),
        WalOp::SetEventTrigger { definition, .. } => {
            1 + 8
                + 1
                + definition.name.as_str().len()
                + 7
                + definition
                    .tags
                    .values()
                    .iter()
                    .map(|tag| 1 + tag.as_str().len())
                    .sum::<usize>()
        }
        WalOp::DropEventTrigger { name } => 1 + name.len(),
        WalOp::SetOperatorClass { definition, .. } => {
            crate::storage::CatalogPosition::ENCODED_BYTES
                + 1
                + definition.schema.as_str().len()
                + 1
                + definition.name.as_str().len()
                + 4
                + 4
                + routine_result_len(definition.input)
                + routine_result_len(definition.storage)
                + 1
                + 1
                + definition
                    .operators
                    .iter()
                    .filter(|member| member.used)
                    .map(|member| {
                        1 + routine_result_len(member.left) + routine_result_len(member.right) + 4
                    })
                    .sum::<usize>()
                + 1
                + definition
                    .functions
                    .iter()
                    .filter(|member| member.used)
                    .map(|member| {
                        routine_result_len(member.left) + routine_result_len(member.right) + 4
                    })
                    .sum::<usize>()
        }
        WalOp::DropRoutine {
            schema,
            name,
            argument_signature,
            ..
        } => 10 + 1 + name.len() + 1 + schema.len() + argument_signature.len(),
        WalOp::AlterRoutineIdentity {
            schema,
            name,
            argument_signature,
            new_schema,
            new_name,
            ..
        } => {
            10 + 1
                + name.len()
                + 1
                + schema.len()
                + argument_signature.len()
                + 1
                + new_schema.len()
                + 1
                + new_name.len()
        }
        WalOp::AlterDomainIdentity {
            schema,
            name,
            new_schema,
            new_name,
        } => 1 + name.len() + 1 + schema.len() + 1 + new_schema.len() + 1 + new_name.len(),
        WalOp::SequenceAdvance { schema, name, .. } => {
            10 + 1 + name.len() + 1 + schema.len() + 8 + 1 + 8
        }
        WalOp::ResetUnloggedRelations => 0,
        WalOp::Comment {
            schema, name, text, ..
        } => 1 + name.len() + 1 + schema.len() + 1 + 4 + 1 + text.map_or(0, |t| 2 + t.len()),
        WalOp::Analyze {
            schema,
            table,
            statistics,
            ..
        } => 1 + table.len() + 1 + schema.len() + 1 + statistics.encoded_len(),
        WalOp::SetExtendedStatistics {
            schema,
            name,
            table_schema,
            table,
            keys,
            key_count,
            ..
        } => {
            8 + 1
                + schema.len()
                + 1
                + name.len()
                + 1
                + table_schema.len()
                + 1
                + table.len()
                + 2
                + 1
                + 1
                + 1
                + keys[..*key_count]
                    .iter()
                    .map(|key| match key {
                        WalExtendedStatisticsKey::Column(column) => 1 + 1 + column.len(),
                        WalExtendedStatisticsKey::Expression(expression) => {
                            1 + 2 + expression.len()
                        }
                    })
                    .sum::<usize>()
        }
        WalOp::DropExtendedStatistics { schema, name } => 1 + schema.len() + 1 + name.len(),
        WalOp::AnalyzeExtendedStatistics {
            schema,
            name,
            statistics,
        } => 1 + schema.len() + 1 + name.len() + statistics.encoded_len(),
        WalOp::UpsertRole {
            name, attributes, ..
        } => {
            let credential_len = match attributes.password {
                None => 0,
                Some(crate::storage::RoleCredential::Scram(password)) => {
                    1 + password.salt.as_bytes().len() + 32 + 32 + 4
                }
                Some(crate::storage::RoleCredential::Md5(_)) => 32,
            };
            6 + 1
                + name.len()
                + 2
                + 4
                + 1
                + credential_len
                + 1
                + attributes
                    .valid_until
                    .as_ref()
                    .map_or(0, |value| value.as_str().len())
        }
        WalOp::DropRole { name } => 1 + name.len(),
        WalOp::RenameRole { name, new_name } => 1 + name.len() + 1 + new_name.len(),
        WalOp::UpsertRoleMembership { .. } => crate::storage::CatalogPosition::ENCODED_BYTES + 13,
        WalOp::DropRoleMembership { .. } => crate::storage::CatalogPosition::ENCODED_BYTES,
        WalOp::SetRoleSetting {
            role,
            database,
            name,
            value,
        } => {
            1 + role.map_or(0, |role| 1 + role.len())
                + usize::from(database.is_some()) * 4
                + 1
                + name.len()
                + value.map_or(0, |value| 2 + value.len())
        }
        WalOp::SetSystemSetting { name, value } => {
            1 + name.len() + 1 + value.map_or(0, |value| 2 + value.len())
        }
        WalOp::SetObjectOwner {
            class,
            schema,
            name,
            owner,
            ..
        } => {
            1 + usize::from(access_class_has_oid(*class)) * 4
                + 1
                + schema.len()
                + 1
                + name.len()
                + 1
                + owner.len()
        }
        WalOp::SetObjectAcl {
            class,
            schema,
            name,
            grantee,
            grantor,
            ..
        } => {
            1 + usize::from(access_class_has_oid(*class)) * 4
                + 1
                + schema.len()
                + 1
                + name.len()
                + 1
                + grantee.len()
                + 1
                + grantor.len()
                + 12
        }
        WalOp::SetColumnAcl {
            schema,
            name,
            grantee,
            grantor,
            ..
        } => 1 + 1 + schema.len() + 1 + name.len() + 2 + 1 + grantee.len() + 1 + grantor.len() + 4,
        WalOp::ReserveCatalogSequence(_) => 8,
        WalOp::SetPartitionTrigger { expected, image } => {
            1 + 25 * (usize::from(expected.is_some()) + usize::from(image.is_some()))
        }
        WalOp::SetDefaultAcl {
            expected, image, ..
        } => 3 + expected.map_or(0, default_acl_image_len) + image.map_or(0, default_acl_image_len),
        WalOp::SetParameterAcl {
            parameter, image, ..
        } => {
            1 + parameter.len() + 4 + 1 + image.map_or(0, |image| 8 + image.grants().encoded_len())
        }
        WalOp::PreparedCatalogRow { row, .. } => 28usize
            .saturating_add(row.key.len())
            .saturating_add(row.before.map_or(0, |image| image.bytes.len())),
        WalOp::SetRelationIndexHint { .. } => crate::storage::CatalogPosition::ENCODED_BYTES + 1,
        WalOp::SetBuiltinRoutine { image, .. } => 4 + 4 + image.encoded_len(),
    }
}

fn database_definition_len(definition: crate::storage::DatabaseDefinition) -> usize {
    1 + definition.name.as_str().len()
        + 2
        + 2
        + definition.collate.as_str().len()
        + 2
        + definition.ctype.as_str().len()
        + 2
        + definition.locale.as_str().len()
        + 2
        + definition.collation_version.as_str().len()
        + 1
        + 4
        + 2
}

fn encoded_partition_len(partition: PartitionDef) -> usize {
    let scheme = partition
        .scheme
        .map_or(0, |scheme| 2 + usize::from(scheme.n_keys) * 2);
    let bound_len = |bound| match bound {
        PartitionBound::Default => 1,
        PartitionBound::Hash { .. } => 1 + 8,
        PartitionBound::List { n_values, values } => {
            2 + values[..usize::from(n_values)]
                .iter()
                .map(|value| encoded_default_len(&Some(*value)))
                .sum::<usize>()
        }
        PartitionBound::Range {
            n_keys,
            lower,
            upper,
        } => {
            2 + (0..usize::from(n_keys))
                .map(|i| encoded_bound_value_len(lower[i]) + encoded_bound_value_len(upper[i]))
                .sum::<usize>()
        }
    };
    let attachment = partition
        .attachment
        .map_or(0, |attachment| 3 + bound_len(attachment.bound));
    let detached = partition.detached_bound.map_or(0, |detached| {
        1 + detached.name.as_str().len()
            + 2
            + usize::from(detached.scheme.n_keys) * 2
            + bound_len(detached.bound)
    });
    1 + scheme + attachment + detached
}

fn encoded_bound_value_len(value: PartitionBoundValue) -> usize {
    match value {
        PartitionBoundValue::MinValue | PartitionBoundValue::MaxValue => 1,
        PartitionBoundValue::Value(value) => 1 + encoded_default_len(&Some(value)),
    }
}

fn append_partition(buffer: &mut FixedBuf, partition: PartitionDef) -> bool {
    let flags = u8::from(partition.scheme.is_some())
        | (u8::from(partition.attachment.is_some()) << 1)
        | (u8::from(partition.detached_bound.is_some()) << 2);
    let mut ok = buffer.append(&[flags]);
    if let Some(scheme) = partition.scheme {
        let strategy = match scheme.strategy {
            PartitionStrategy::Range => 0,
            PartitionStrategy::List => 1,
            PartitionStrategy::Hash => 2,
        };
        ok &= buffer.append(&[strategy, scheme.n_keys]);
        for key in &scheme.keys[..usize::from(scheme.n_keys)] {
            ok &= buffer.append(&key.to_le_bytes());
        }
    }
    if let Some(attachment) = partition.attachment {
        ok &= buffer.append(&attachment.parent.to_le_bytes());
        ok &= buffer.append(&[match attachment.state {
            crate::storage::PartitionAttachmentState::Attached => 0,
            crate::storage::PartitionAttachmentState::DetachPending => 1,
        }]);
        ok &= append_partition_bound(buffer, attachment.bound);
    }
    if let Some(detached) = partition.detached_bound {
        let strategy = match detached.scheme.strategy {
            PartitionStrategy::Range => 0,
            PartitionStrategy::List => 1,
            PartitionStrategy::Hash => 2,
        };
        ok &= append_partition_name(buffer, detached.name.as_str());
        ok &= buffer.append(&[strategy, detached.scheme.n_keys]);
        for key in &detached.scheme.keys[..usize::from(detached.scheme.n_keys)] {
            ok &= buffer.append(&key.to_le_bytes());
        }
        ok &= append_partition_bound(buffer, detached.bound);
    }
    ok
}

fn append_partition_bound(buffer: &mut FixedBuf, bound: PartitionBound) -> bool {
    match bound {
        PartitionBound::Default => buffer.append(&[0]),
        PartitionBound::Range {
            lower,
            upper,
            n_keys,
        } => {
            let mut ok = buffer.append(&[1, n_keys]);
            for i in 0..usize::from(n_keys) {
                ok &= append_bound_value(buffer, lower[i]) && append_bound_value(buffer, upper[i]);
            }
            ok
        }
        PartitionBound::List { values, n_values } => {
            let mut ok = buffer.append(&[2, n_values]);
            for value in &values[..usize::from(n_values)] {
                ok &= append_default(buffer, &Some(*value));
            }
            ok
        }
        PartitionBound::Hash { modulus, remainder } => {
            buffer.append(&[3])
                && buffer.append(&modulus.to_le_bytes())
                && buffer.append(&remainder.to_le_bytes())
        }
    }
}

fn append_partition_name(buffer: &mut FixedBuf, name: &str) -> bool {
    name.len() <= u8::MAX as usize
        && buffer.append(&[name.len() as u8])
        && buffer.append(name.as_bytes())
}

fn append_bound_value(buffer: &mut FixedBuf, value: PartitionBoundValue) -> bool {
    match value {
        PartitionBoundValue::MinValue => buffer.append(&[0]),
        PartitionBoundValue::Value(value) => {
            buffer.append(&[1]) && append_default(buffer, &Some(value))
        }
        PartitionBoundValue::MaxValue => buffer.append(&[2]),
    }
}

/// Bytes this operation occupies in the journal, including its fixed record
/// header. EXPLAIN uses the production codec's sizing rule so WAL telemetry
/// cannot drift from the bytes commit will write.
pub(crate) fn encoded_record_len(operation: &WalOp) -> usize {
    HEADER_LEN + encoded_payload_len(operation)
}

fn append_subscription_behavior(
    buffer: &mut FixedBuf,
    behavior: crate::storage::SubscriptionBehavior,
) -> bool {
    buffer.append(&[
        u8::from(behavior.binary),
        behavior.streaming.code(),
        behavior.synchronous_commit.code(),
        u8::from(behavior.two_phase),
        u8::from(behavior.disable_on_error),
        u8::from(behavior.password_required),
        u8::from(behavior.run_as_owner),
        behavior.origin.code(),
        u8::from(behavior.failover),
        u8::from(behavior.skip_lsn.is_some()),
    ]) && buffer.append(&behavior.skip_lsn.unwrap_or(0).to_le_bytes())
}

fn append_index_definition(
    buffer: &mut FixedBuf,
    definition: crate::storage::IndexMutableDefinition,
    parent: Option<u64>,
) -> bool {
    // A parent is named by its creation stamp; zero means none.
    let Some(parent) = parent.map_or(Some(0), |parent| {
        u32::try_from(parent).ok().filter(|parent| *parent != 0)
    }) else {
        return false;
    };
    if definition.parent.is_some() != (parent != 0) {
        return false;
    }
    let kind = definition.kind.code();
    let mut ok = buffer.append(&definition.tablespace.to_le_bytes());
    for statistic in definition.statistics {
        ok &= buffer.append(&statistic.to_le_bytes());
    }
    ok &= buffer.append(&parent.to_le_bytes());
    ok && buffer.append(&[
        kind,
        u8::from(definition.clustered),
        u8::from(definition.replica_identity),
        u8::from(definition.immediate),
    ]) && definition.options.encode(|bytes| buffer.append(bytes))
}

/// The bytes [`append_index_definition`] writes.
fn index_definition_len(definition: &crate::storage::IndexMutableDefinition) -> usize {
    2 + MAX_INDEX_COLS * 2 + 4 + 4 + definition.options.encoded_len()
}

fn append_tablespace_options(
    buffer: &mut FixedBuf,
    options: crate::storage::TablespaceOptions,
) -> bool {
    buffer.append(
        &options
            .random_page_cost
            .map_or(u64::MAX, crate::sql::ast::TablespaceCost::bits)
            .to_le_bytes(),
    ) && buffer.append(
        &options
            .seq_page_cost
            .map_or(u64::MAX, crate::sql::ast::TablespaceCost::bits)
            .to_le_bytes(),
    ) && buffer.append(
        &options
            .effective_io_concurrency
            .unwrap_or(i32::MIN)
            .to_le_bytes(),
    ) && buffer.append(
        &options
            .maintenance_io_concurrency
            .unwrap_or(i32::MIN)
            .to_le_bytes(),
    )
}

fn append_database_definition(
    buffer: &mut FixedBuf,
    definition: crate::storage::DatabaseDefinition,
) -> bool {
    let short = |buffer: &mut FixedBuf, value: &str| {
        value.len() <= u16::MAX as usize
            && buffer.append(&(value.len() as u16).to_le_bytes())
            && buffer.append(value.as_bytes())
    };
    definition.name.as_str().len() <= u8::MAX as usize
        && buffer.append(&[definition.name.as_str().len() as u8])
        && buffer.append(definition.name.as_str().as_bytes())
        && buffer.append(&[
            definition.encoding.code() as u8,
            definition.locale_provider.code(),
        ])
        && short(buffer, definition.collate.as_str())
        && short(buffer, definition.ctype.as_str())
        && short(buffer, definition.locale.as_str())
        && short(buffer, definition.collation_version.as_str())
        && buffer.append(&[
            u8::from(definition.allow_connections) | (u8::from(definition.is_template) << 1)
        ])
        && buffer.append(&definition.connection_limit.to_le_bytes())
        && buffer.append(&definition.tablespace.to_le_bytes())
}

fn name_bytes(buffer: &mut FixedBuf, name: &str) -> bool {
    name.len() <= u8::MAX as usize
        && buffer.append(&[name.len() as u8])
        && buffer.append(name.as_bytes())
}

fn append_payload(buffer: &mut FixedBuf, operation: &WalOp) -> bool {
    fn append_routine_result(buffer: &mut FixedBuf, result: crate::storage::RoutineResult) -> bool {
        let mut ok = buffer.append(&[result.ctype.code()]);
        match result.user_type {
            Some(identity) => {
                ok &= buffer.append(&[1]);
                for name in [identity.schema.as_str(), identity.storage_name().as_str()] {
                    ok &= buffer.append(&[name.len() as u8]) && buffer.append(name.as_bytes());
                }
            }
            None => ok &= buffer.append(&[0]),
        }
        ok
    }
    fn append_operator_signature(
        buffer: &mut FixedBuf,
        signature: crate::storage::OperatorSignature,
    ) -> bool {
        let flags = u8::from(signature.left.is_some()) | (u8::from(signature.right.is_some()) << 1);
        let mut ok = buffer.append(&[flags]);
        if let Some(left) = signature.left {
            ok &= append_routine_result(buffer, left);
        }
        if let Some(right) = signature.right {
            ok &= append_routine_result(buffer, right);
        }
        ok
    }
    fn append_text_search_definition(
        buffer: &mut FixedBuf,
        definition: crate::storage::TextSearchDefinition,
    ) -> bool {
        let name = |buffer: &mut FixedBuf, value: &str| {
            value.len() <= u8::MAX as usize
                && buffer.append(&[value.len() as u8])
                && buffer.append(value.as_bytes())
        };
        let mut ok = name(buffer, definition.schema().as_str())
            && name(buffer, definition.name().as_str())
            && buffer.append(&definition.oid().to_le_bytes());
        ok &= match definition {
            crate::storage::TextSearchDefinition::Parser {
                start,
                gettoken,
                end,
                headline,
                lextypes,
                ..
            } => {
                buffer.append(&start.to_le_bytes())
                    && buffer.append(&gettoken.to_le_bytes())
                    && buffer.append(&end.to_le_bytes())
                    && buffer.append(&headline.to_le_bytes())
                    && buffer.append(&lextypes.to_le_bytes())
            }
            crate::storage::TextSearchDefinition::Template {
                init, lexize, kind, ..
            } => {
                buffer.append(&init.to_le_bytes())
                    && buffer.append(&lexize.to_le_bytes())
                    && buffer.append(&[kind.code()])
            }
            crate::storage::TextSearchDefinition::Dictionary {
                owner,
                template,
                options,
                behavior: executable,
                ..
            } => {
                buffer.append(&owner.to_le_bytes())
                    && buffer.append(&template.to_le_bytes())
                    && name(buffer, options.as_str())
                    && buffer.append(&executable.code())
            }
            crate::storage::TextSearchDefinition::Configuration {
                owner,
                parser,
                mappings,
                ..
            } => {
                let mut encoded =
                    buffer.append(&owner.to_le_bytes()) && buffer.append(&parser.to_le_bytes());
                for token in 0..crate::storage::TEXT_SEARCH_TOKEN_TYPES {
                    let count = mappings.counts[token];
                    encoded &= count as usize <= crate::storage::TEXT_SEARCH_DICTIONARIES_PER_TOKEN
                        && buffer.append(&[count]);
                    for dictionary in mappings.dictionaries[token].iter().take(count as usize) {
                        encoded &= buffer.append(&dictionary.to_le_bytes());
                    }
                }
                encoded
            }
        };
        ok
    }
    fn append_foreign_options(
        buffer: &mut FixedBuf,
        options: crate::storage::foreign::ForeignOptions,
    ) -> bool {
        let mut ok = buffer.append(&[options.entries().len() as u8]);
        for option in options.entries() {
            let name = option.name.as_str();
            let value = option.value.as_str();
            ok &= name.len() <= u8::MAX as usize
                && value.len() <= u16::MAX as usize
                && buffer.append(&[name.len() as u8])
                && buffer.append(name.as_bytes())
                && buffer.append(&(value.len() as u16).to_le_bytes())
                && buffer.append(value.as_bytes());
        }
        ok
    }
    fn append_optional_foreign_value<const N: usize>(
        buffer: &mut FixedBuf,
        value: Option<crate::util::StackStr<N>>,
    ) -> bool {
        match value {
            None => buffer.append(&[0]),
            Some(value) => {
                let value = value.as_str();
                buffer.append(&[1])
                    && value.len() <= u16::MAX as usize
                    && buffer.append(&(value.len() as u16).to_le_bytes())
                    && buffer.append(value.as_bytes())
            }
        }
    }
    match operation {
        WalOp::DatabaseScope { oid } => buffer.append(&oid.to_le_bytes()),
        WalOp::CreateLargeObject {
            oid,
            created_at,
            allocated,
        } => {
            buffer.append(&oid.to_le_bytes())
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&[u8::from(*allocated)])
        }
        WalOp::DropLargeObject { oid } => buffer.append(&oid.to_le_bytes()),
        WalOp::SetForeignDataWrapper {
            slot,
            created_at,
            owner,
            definition,
        } => {
            let mut ok = buffer.append(&slot.to_le_bytes())
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&owner.to_le_bytes())
                && buffer.append(&[u8::from(definition.is_some())]);
            if let Some(definition) = definition {
                ok &= name_bytes(buffer, definition.name.as_str())
                    && buffer.append(&definition.handler.routine_oid().to_le_bytes())
                    && buffer.append(&definition.validator.routine_oid().to_le_bytes())
                    && append_foreign_options(buffer, definition.options);
            }
            ok
        }
        WalOp::SetForeignServer {
            slot,
            created_at,
            owner,
            definition,
        } => {
            let mut ok = buffer.append(&slot.to_le_bytes())
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&owner.to_le_bytes())
                && buffer.append(&[u8::from(definition.is_some())]);
            if let Some(definition) = definition {
                ok &= name_bytes(buffer, definition.name.as_str())
                    && buffer.append(&definition.wrapper.to_le_bytes())
                    && append_optional_foreign_value(buffer, definition.server_type)
                    && append_optional_foreign_value(buffer, definition.version)
                    && append_foreign_options(buffer, definition.options);
            }
            ok
        }
        WalOp::SetUserMapping {
            slot,
            created_at,
            definition,
        } => {
            let mut ok = buffer.append(&slot.to_le_bytes())
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&[u8::from(definition.is_some())]);
            if let Some(definition) = definition {
                let (kind, role) = match definition.user {
                    crate::storage::foreign::ForeignMappingUser::Public => (0, u16::MAX),
                    crate::storage::foreign::ForeignMappingUser::Role(role) => (1, role),
                };
                ok &= buffer.append(&definition.server.to_le_bytes())
                    && buffer.append(&[kind])
                    && buffer.append(&role.to_le_bytes())
                    && append_foreign_options(buffer, definition.options);
            }
            ok
        }
        WalOp::SetForeignTable {
            slot,
            created_at,
            definition,
        } => {
            let mut ok = buffer.append(&slot.to_le_bytes())
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&[u8::from(definition.is_some())]);
            if let Some(definition) = definition {
                ok &= buffer.append(&definition.table.to_le_bytes())
                    && buffer.append(&definition.server.to_le_bytes())
                    && append_foreign_options(buffer, definition.options)
                    && buffer.append(&[definition.column_options.entries().len() as u8]);
                for column in definition.column_options.entries() {
                    ok &= buffer.append(&column.column.to_le_bytes());
                    let mut one = crate::storage::foreign::ForeignOptions::EMPTY;
                    ok &= one
                        .restore_option(column.option.name.as_str(), column.option.value.as_str())
                        .is_ok()
                        && append_foreign_options(buffer, one);
                }
            }
            ok
        }
        WalOp::RestoreTable(payload) | WalOp::RestoreTypedTable(payload) => buffer.append(payload),
        WalOp::CreateTable {
            identity,
            definition,
        } => definition.append_payload(buffer, *identity),
        WalOp::BeginTableRewrite {
            previous_schema,
            previous_name,
            rows,
            column_mapping,
        } => {
            let mut ok = name_bytes(buffer, previous_schema) && name_bytes(buffer, previous_name);
            ok &= match rows {
                crate::storage::RowRewrite::Preserved => buffer.append(&[0]),
                crate::storage::RowRewrite::Rewritten { kept_values } => {
                    buffer.append(&[1]) && append_column_set(buffer, *kept_values)
                }
            };
            for column in column_mapping {
                ok &= buffer.append(&column.to_le_bytes());
            }
            ok
        }
        WalOp::DropTable {
            identity,
            schema,
            name,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
        }
        WalOp::Upsert {
            schema,
            table,
            rowid,
            row,
            is_update,
            old_row,
            command_id,
        } => {
            name_bytes(buffer, table)
                && buffer.append(&rowid.to_le_bytes())
                && buffer.append(&(row.len() as u32).to_le_bytes())
                && buffer.append(row)
                && name_bytes(buffer, schema)
                && buffer.append(&[u8::from(*is_update)])
                && buffer.append(&[u8::from(old_row.is_some())])
                && old_row.is_none_or(|old| {
                    buffer.append(&(old.len() as u32).to_le_bytes()) && buffer.append(old)
                })
                && buffer.append(&command_id.to_le_bytes())
        }
        WalOp::Delete {
            schema,
            table,
            rowid,
            old_row,
            command_id,
            moved_out,
        } => {
            name_bytes(buffer, table)
                && buffer.append(&rowid.to_le_bytes())
                && name_bytes(buffer, schema)
                && buffer.append(&[u8::from(old_row.is_some()) | (u8::from(*moved_out) << 1)])
                && old_row.is_none_or(|old| {
                    buffer.append(&(old.len() as u32).to_le_bytes()) && buffer.append(old)
                })
                && buffer.append(&command_id.to_le_bytes())
        }
        WalOp::Truncate {
            tables,
            table_count,
            cascade,
            restart_identity,
            command_id,
        } => {
            *table_count > 0
                && *table_count <= u16::MAX as usize
                && buffer.append(&(*table_count as u16).to_le_bytes())
                && buffer.append(tables)
                && buffer.append(&[u8::from(*cascade) | (u8::from(*restart_identity) << 1)])
                && buffer.append(&command_id.to_le_bytes())
        }
        WalOp::LogicalMessage {
            transactional,
            message_lsn,
            command_id,
            prefix,
            content,
        } => {
            prefix.len() <= u16::MAX as usize
                && content.len() <= u32::MAX as usize
                && buffer.append(&[u8::from(*transactional)])
                && buffer.append(&message_lsn.to_le_bytes())
                && buffer.append(&command_id.to_le_bytes())
                && buffer.append(&(prefix.len() as u16).to_le_bytes())
                && buffer.append(prefix.as_bytes())
                && buffer.append(&(content.len() as u32).to_le_bytes())
                && buffer.append(content)
        }
        WalOp::CreateView {
            identity,
            schema,
            name,
            columns,
            sql,
            path,
            options,
            dependencies,
        } => {
            buffer.append(&(identity.slot() as u16).to_le_bytes())
                && buffer.append(&identity.created_at().to_le_bytes())
                && buffer.append(&(identity.return_rule_slot() as u16).to_le_bytes())
                && buffer.append(&identity.return_rule_created_at().to_le_bytes())
                && name_bytes(buffer, name)
                && columns.append(buffer)
                && buffer.append(&(sql.len() as u16).to_le_bytes())
                && buffer.append(sql.as_bytes())
                && name_bytes(buffer, schema)
                && buffer.append(&(path.len() as u16).to_le_bytes())
                && buffer.append(path.as_bytes())
                && buffer.append(&options.encode())
                && dependencies.append(buffer)
        }
        WalOp::DropView { schema, name } => name_bytes(buffer, name) && name_bytes(buffer, schema),
        WalOp::SetViewOptions {
            schema,
            name,
            options,
        } => {
            name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && buffer.append(&options.encode())
        }
        WalOp::SetViewColumns {
            schema,
            name,
            columns,
        } => name_bytes(buffer, name) && name_bytes(buffer, schema) && columns.append(buffer),
        WalOp::RenameView {
            schema,
            name,
            new_name,
        } => name_bytes(buffer, name) && name_bytes(buffer, schema) && name_bytes(buffer, new_name),
        WalOp::SetRule {
            slot,
            created_at,
            target,
            table_schema,
            table,
            name,
            event,
            mode,
            enabled,
            source,
            condition,
            actions,
            action_count,
            returning_action,
            path,
            dependencies,
        } => {
            let condition = condition.unwrap_or(crate::storage::RuleTextSpan {
                start: u16::MAX,
                len: 0,
            });
            let mut ok = buffer.append(&slot.to_le_bytes())
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&[target.code()])
                && name_bytes(buffer, table_schema)
                && name_bytes(buffer, table)
                && name_bytes(buffer, name)
                && buffer.append(&[*event as u8, *mode as u8, enabled.code()])
                && source.len() <= u16::MAX as usize
                && buffer.append(&(source.len() as u16).to_le_bytes())
                && buffer.append(source.as_bytes())
                && buffer.append(&condition.start.to_le_bytes())
                && buffer.append(&condition.len.to_le_bytes())
                && buffer.append(&[*action_count]);
            for action in &actions[..usize::from(*action_count)] {
                ok &= buffer.append(&action.start.to_le_bytes())
                    && buffer.append(&action.len.to_le_bytes());
            }
            ok && buffer.append(&[returning_action.unwrap_or(u8::MAX)])
                && path.len() <= u16::MAX as usize
                && buffer.append(&(path.len() as u16).to_le_bytes())
                && buffer.append(path.as_bytes())
                && dependencies.append(buffer)
        }
        WalOp::DropRule {
            target,
            table_schema,
            table,
            name,
        } => {
            buffer.append(&[target.code()])
                && name_bytes(buffer, table_schema)
                && name_bytes(buffer, table)
                && name_bytes(buffer, name)
        }
        WalOp::CreatePublication {
            created_at,
            name,
            owner,
            all_tables,
            tables,
            table_column_masks,
            table_include_descendants,
            table_filter_sql,
            table_count,
            publish_insert,
            publish_update,
            publish_delete,
            publish_truncate,
            publish_via_partition_root,
            publish_generated_columns,
            schemas,
            schema_count,
        } => {
            let flags = u8::from(*all_tables)
                | (u8::from(*publish_insert) << 1)
                | (u8::from(*publish_update) << 2)
                | (u8::from(*publish_delete) << 3)
                | (u8::from(*publish_truncate) << 4)
                | (u8::from(*publish_via_partition_root) << 5);
            let flags = flags
                | (u8::from(matches!(
                    publish_generated_columns,
                    crate::storage::PublishGeneratedColumns::Stored
                )) << 6);
            let mut ok = buffer.append(&created_at.to_le_bytes())
                && name_bytes(buffer, name)
                && buffer.append(&owner.to_le_bytes())
                && buffer.append(&[flags, *table_count as u8, *schema_count as u8]);
            for table in &tables[..*table_count] {
                ok = ok && buffer.append(&table.to_le_bytes());
            }
            ok = ok && table_column_masks.append(buffer, *table_count);
            for descendants in &table_include_descendants[..*table_count] {
                ok = ok && buffer.append(&[u8::from(*descendants)]);
            }
            for filter in &table_filter_sql[..*table_count] {
                ok = ok
                    && buffer.append(&(filter.as_str().len() as u16).to_le_bytes())
                    && buffer.append(filter.as_str().as_bytes());
            }
            ok = ok && buffer.append(&schemas[..*schema_count]);
            ok
        }
        WalOp::DropPublication { name } => name_bytes(buffer, name),
        WalOp::AlterPublication {
            name,
            all_tables,
            tables,
            table_column_masks,
            table_include_descendants,
            table_filter_sql,
            table_count,
            schemas,
            schema_count,
            publish_insert,
            publish_update,
            publish_delete,
            publish_truncate,
            publish_via_partition_root,
            publish_generated_columns,
        } => {
            let flags = u8::from(*all_tables)
                | (u8::from(*publish_insert) << 1)
                | (u8::from(*publish_update) << 2)
                | (u8::from(*publish_delete) << 3)
                | (u8::from(*publish_truncate) << 4)
                | (u8::from(*publish_via_partition_root) << 5);
            let flags = flags
                | (u8::from(matches!(
                    publish_generated_columns,
                    crate::storage::PublishGeneratedColumns::Stored
                )) << 6);
            let mut ok = name_bytes(buffer, name)
                && buffer.append(&[flags, *table_count as u8, *schema_count as u8]);
            for table in &tables[..*table_count] {
                ok = ok && buffer.append(&table.to_le_bytes());
            }
            ok = ok && table_column_masks.append(buffer, *table_count);
            for descendants in &table_include_descendants[..*table_count] {
                ok = ok && buffer.append(&[u8::from(*descendants)]);
            }
            for filter in &table_filter_sql[..*table_count] {
                ok = ok
                    && buffer.append(&(filter.as_str().len() as u16).to_le_bytes())
                    && buffer.append(filter.as_str().as_bytes());
            }
            ok = ok && buffer.append(&schemas[..*schema_count]);
            ok
        }
        WalOp::SetPublicationOwner { name, owner } => {
            name_bytes(buffer, name) && buffer.append(&owner.to_le_bytes())
        }
        WalOp::RenamePublication { name, new_name } => {
            name_bytes(buffer, name) && name_bytes(buffer, new_name)
        }
        WalOp::CreateSubscription {
            created_at,
            name,
            owner,
            connection,
            publications,
            publication_count,
            enabled,
            slot,
            behavior,
            bootstrap,
        } => {
            *created_at != 0
                && connection.len() <= u16::MAX as usize
                && *publication_count <= crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS
                && buffer.append(&created_at.to_le_bytes())
                && name_bytes(buffer, name)
                && buffer.append(&owner.to_le_bytes())
                && buffer.append(&(connection.len() as u16).to_le_bytes())
                && buffer.append(connection.as_bytes())
                && buffer.append(&[*publication_count as u8])
                && publications[..*publication_count]
                    .iter()
                    .all(|publication| name_bytes(buffer, publication.as_str()))
                && buffer.append(&[u8::from(*enabled)])
                && buffer.append(&[bootstrap.code()])
                && append_subscription_behavior(buffer, *behavior)
                && match slot {
                    crate::storage::SubscriptionSlot::Absent => buffer.append(&[0]),
                    crate::storage::SubscriptionSlot::External(name) => {
                        buffer.append(&[1]) && name_bytes(buffer, name.as_str())
                    }
                    crate::storage::SubscriptionSlot::Managed(name) => {
                        buffer.append(&[2]) && name_bytes(buffer, name.as_str())
                    }
                }
        }
        WalOp::DropSubscription { name } => name_bytes(buffer, name),
        WalOp::AdvanceSubscription {
            name,
            created_at,
            definition_generation,
            confirmed_lsn,
            local_lsn,
        } => {
            name_bytes(buffer, name)
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&definition_generation.to_le_bytes())
                && buffer.append(&confirmed_lsn.to_le_bytes())
                && buffer.append(&local_lsn.to_le_bytes())
        }
        WalOp::SetSubscriptionEnabled { name, enabled } => {
            name_bytes(buffer, name) && buffer.append(&[u8::from(*enabled)])
        }
        WalOp::SetSubscriptionBootstrap { name, bootstrap } => {
            name_bytes(buffer, name) && buffer.append(&[bootstrap.code()])
        }
        WalOp::ResetSubscriptionRelations {
            name,
            created_at,
            definition_generation,
        } => {
            name_bytes(buffer, name)
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&definition_generation.to_le_bytes())
        }
        WalOp::AddSubscriptionRelation {
            name,
            created_at,
            definition_generation,
            schema,
            table,
            state,
        } => {
            name_bytes(buffer, name)
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&definition_generation.to_le_bytes())
                && name_bytes(buffer, schema)
                && name_bytes(buffer, table)
                && buffer.append(&[state.code()])
        }
        WalOp::FailSubscription {
            name,
            created_at,
            definition_generation,
            sqlstate,
            message,
        } => {
            sqlstate.len() == 5
                && message.len() <= u8::MAX as usize
                && name_bytes(buffer, name)
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&definition_generation.to_le_bytes())
                && buffer.append(sqlstate.as_bytes())
                && name_bytes(buffer, message)
        }
        WalOp::AlterSubscription {
            name,
            connection,
            publications,
            publication_count,
            slot,
            behavior,
        } => {
            connection.len() <= u16::MAX as usize
                && *publication_count <= crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS
                && name_bytes(buffer, name)
                && buffer.append(&(connection.len() as u16).to_le_bytes())
                && buffer.append(connection.as_bytes())
                && buffer.append(&[*publication_count as u8])
                && publications[..*publication_count]
                    .iter()
                    .all(|publication| name_bytes(buffer, publication.as_str()))
                && append_subscription_behavior(buffer, *behavior)
                && match slot {
                    crate::storage::SubscriptionSlot::Absent => buffer.append(&[0]),
                    crate::storage::SubscriptionSlot::External(name) => {
                        buffer.append(&[1]) && name_bytes(buffer, name.as_str())
                    }
                    crate::storage::SubscriptionSlot::Managed(name) => {
                        buffer.append(&[2]) && name_bytes(buffer, name.as_str())
                    }
                }
        }
        WalOp::SetSubscriptionOwner { name, owner } => {
            name_bytes(buffer, name) && buffer.append(&owner.to_le_bytes())
        }
        WalOp::RenameSubscription { name, new_name } => {
            name_bytes(buffer, name) && name_bytes(buffer, new_name)
        }
        WalOp::Commit {
            transaction_id,
            assigned_transaction_identity,
            committed_at,
        } => {
            buffer.append(&transaction_id.to_le_bytes())
                && buffer.append(&[u8::from(*assigned_transaction_identity)])
                && committed_at.is_none_or(|value| buffer.append(&value.to_le_bytes()))
        }
        WalOp::PrepareTransaction {
            transaction_id,
            owner,
            database,
            prepared_at,
            gid,
        } => {
            buffer.append(&transaction_id.to_le_bytes())
                && buffer.append(&owner.get().to_le_bytes())
                && buffer.append(&database.to_le_bytes())
                && buffer.append(&prepared_at.to_le_bytes())
                && name_bytes(buffer, gid)
        }
        WalOp::PreparedLocks {
            transaction_id,
            encoded,
        } => {
            encoded.len() <= u32::MAX as usize
                && buffer.append(&transaction_id.to_le_bytes())
                && buffer.append(&(encoded.len() as u32).to_le_bytes())
                && buffer.append(encoded)
        }
        WalOp::CommitPrepared { gid } | WalOp::RollbackPrepared { gid } => name_bytes(buffer, gid),
        WalOp::CreateReplicationSlot {
            name,
            restart_lsn,
            behavior,
        } => {
            name_bytes(buffer, name)
                && buffer.append(&restart_lsn.to_le_bytes())
                && buffer.append(&[behavior.code()])
        }
        WalOp::AlterReplicationSlot { name, behavior } => {
            name_bytes(buffer, name) && buffer.append(&[behavior.code()])
        }
        WalOp::DropReplicationSlot { name } => name_bytes(buffer, name),
        WalOp::AdvanceReplicationSlot {
            name,
            confirmed_flush_lsn,
        } => name_bytes(buffer, name) && buffer.append(&confirmed_flush_lsn.to_le_bytes()),
        WalOp::CreateIndex {
            relation,
            created_at,
            schema,
            name,
            table,
            method,
            columns,
            expressions,
            include_columns,
            collations,
            explicit_collations,
            operator_classes,
            resolved_operator_classes,
            operator_class_options,
            descending,
            nulls_first,
            n_cols,
            n_include_cols,
            nulls_not_distinct,
            predicate,
            unique,
            definition,
            parent,
            expression_dependencies,
        } => {
            let mut ok = buffer.append(&created_at.to_le_bytes())
                && buffer.append(&relation.encode())
                && name_bytes(buffer, name)
                && name_bytes(buffer, table)
                && buffer.append(&[u8::from(*unique), *n_cols as u8]);
            for c in &columns[..*n_cols] {
                ok &= buffer.append(&c.to_le_bytes());
            }
            ok &= name_bytes(buffer, schema);
            ok &= buffer.append(&[0xa1]);
            for i in 0..*n_cols {
                ok &= buffer.append(&[u8::from(descending[i]) | (u8::from(nulls_first[i]) << 1)]);
            }
            ok &= buffer.append(&[0xa2]);
            ok &= match predicate {
                Some(text) => {
                    text.len() <= u16::MAX as usize
                        && buffer.append(&[1])
                        && buffer.append(&(text.len() as u16).to_le_bytes())
                        && buffer.append(text.as_bytes())
                }
                None => buffer.append(&[0]),
            };
            ok &= buffer.append(&[0xa3, *n_include_cols as u8]);
            for column in &include_columns[..*n_include_cols] {
                ok &= buffer.append(&column.to_le_bytes());
            }
            ok &= buffer.append(&[0xa4, u8::from(*nulls_not_distinct)]);
            let expression_mask = expressions[..*n_cols]
                .iter()
                .enumerate()
                .fold(0u32, |mask, (index, expression)| {
                    mask | (u32::from(expression.is_some()) << index)
                });
            // 0xa5 used a one-byte mask when index keys were limited to eight.
            // Keep decoding it below; new records use the full PostgreSQL
            // index-attribute boundary.
            ok &= buffer.append(&[0xb0]) && buffer.append(&expression_mask.to_le_bytes());
            for expression in expressions[..*n_cols].iter().flatten() {
                ok &= expression.len() <= u16::MAX as usize
                    && buffer.append(&(expression.len() as u16).to_le_bytes())
                    && buffer.append(expression.as_bytes());
            }
            ok &= buffer.append(&[0xa6]);
            for position in 0..*n_cols {
                ok &= buffer.append(&collations[position].code().to_le_bytes())
                    && buffer.append(&[u8::from(explicit_collations[position])]);
            }
            ok &= buffer.append(&[0xa7]);
            for operator_class in &operator_classes[..*n_cols] {
                ok &= buffer.append(&crate::storage::IndexOperatorClass::encode(*operator_class));
            }
            ok &= buffer.append(&[0xa9]);
            for operator_class in &resolved_operator_classes[..*n_cols] {
                ok &= operator_class.is_some()
                    && buffer.append(&crate::storage::IndexOperatorClass::encode(*operator_class));
            }
            ok &= buffer.append(&[0xac]);
            for options in &operator_class_options[..*n_cols] {
                let rate = options
                    .false_positive_rate
                    .as_ref()
                    .map_or("", |value| value.as_str());
                ok &= rate.len() <= u8::MAX as usize
                    && buffer.append(&[u8::from(options.values_per_range.is_some())
                        | (u8::from(options.n_distinct_per_range.is_some()) << 1)
                        | (u8::from(options.false_positive_rate.is_some()) << 2)
                        | (u8::from(options.siglen.is_some()) << 3)])
                    && buffer.append(&options.values_per_range.unwrap_or(0).to_le_bytes())
                    && buffer.append(&options.n_distinct_per_range.unwrap_or(0).to_le_bytes())
                    && buffer.append(&[rate.len() as u8])
                    && buffer.append(rate.as_bytes())
                    && (options.siglen.is_none()
                        || buffer.append(&options.siglen.unwrap_or(0).to_le_bytes()));
            }
            ok &= buffer.append(&[0xaa, method.code()]);
            ok &= buffer.append(&[0xa8]);
            ok && append_index_definition(buffer, *definition, *parent)
                && buffer.append(&[0xa7])
                && expression_dependencies.append(buffer)
        }
        WalOp::IndexRelationCounts { oid, counts } => {
            buffer.append(&oid.to_le_bytes())
                && buffer.append(&counts.pages.to_le_bytes())
                && buffer.append(&counts.tuples.to_bits().to_le_bytes())
                && buffer.append(&counts.layout.pages.to_le_bytes())
                && buffer.append(&counts.layout.height.to_le_bytes())
                && buffer.append(&counts.layout.leaves.to_le_bytes())
                && buffer.append(&counts.layout.changes.to_le_bytes())
        }
        WalOp::BrinMaintenance {
            index_created_at,
            pages_per_range,
            summarized_until_page,
            unsummarized_ranges,
            range_count,
        } => {
            let count = usize::from(*range_count);
            if count > crate::storage::MAX_BRIN_UNSUMMARIZED_RANGES {
                return false;
            }
            let mut ok = buffer.append(&index_created_at.to_le_bytes())
                && buffer.append(&pages_per_range.to_le_bytes())
                && buffer.append(&summarized_until_page.to_le_bytes())
                && buffer.append(&[*range_count]);
            for range in &unsummarized_ranges[..count] {
                ok &= buffer.append(&range.to_le_bytes());
            }
            ok
        }
        WalOp::AlterIndexDefinition {
            schema,
            name,
            definition,
            parent,
            expressions,
            predicate,
        } => {
            let mask = expressions
                .iter()
                .enumerate()
                .fold(0u32, |mask, (index, expression)| {
                    mask | (u32::from(expression.is_some()) << index)
                });
            name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && append_index_definition(buffer, *definition, *parent)
                && buffer.append(&mask.to_le_bytes())
                && expressions.iter().flatten().all(|text| {
                    text.len() <= u16::MAX as usize
                        && buffer.append(&(text.len() as u16).to_le_bytes())
                        && buffer.append(text.as_bytes())
                })
                && match predicate {
                    Some(text) => {
                        text.len() <= u16::MAX as usize
                            && buffer.append(&[1])
                            && buffer.append(&(text.len() as u16).to_le_bytes())
                            && buffer.append(text.as_bytes())
                    }
                    None => buffer.append(&[0]),
                }
        }
        WalOp::CreateTablespace {
            created_at,
            name,
            location,
            options,
            owner,
        } => {
            buffer.append(&created_at.to_le_bytes())
                && name_bytes(buffer, name)
                && location.len() <= u16::MAX as usize
                && buffer.append(&(location.len() as u16).to_le_bytes())
                && buffer.append(location.as_bytes())
                && append_tablespace_options(buffer, *options)
                && buffer.append(&owner.to_le_bytes())
        }
        WalOp::AlterTablespace {
            name,
            new_name,
            options,
            owner,
        } => {
            name_bytes(buffer, name)
                && name_bytes(buffer, new_name)
                && append_tablespace_options(buffer, *options)
                && buffer.append(&owner.to_le_bytes())
        }
        WalOp::DropTablespace { name } => name_bytes(buffer, name),
        WalOp::CreateAccessMethod {
            identity,
            name,
            handler,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && buffer.append(&[handler.code()])
        }
        WalOp::DropAccessMethod { name } => name_bytes(buffer, name),
        WalOp::CreateDatabase {
            oid,
            template_oid,
            positions,
            definition,
            owner,
        } => {
            buffer.append(&oid.to_le_bytes())
                && buffer.append(&template_oid.to_le_bytes())
                && append_database_definition(buffer, *definition)
                && buffer.append(&owner.to_le_bytes())
                && positions.append(buffer)
        }
        WalOp::AlterDatabase {
            oid,
            definition,
            owner,
        } => {
            buffer.append(&oid.to_le_bytes())
                && append_database_definition(buffer, *definition)
                && buffer.append(&owner.to_le_bytes())
        }
        WalOp::DropDatabase { oid } => buffer.append(&oid.to_le_bytes()),
        WalOp::DropIndex { schema, name } => name_bytes(buffer, name) && name_bytes(buffer, schema),
        WalOp::RenameIndex {
            schema,
            name,
            new_name,
        } => name_bytes(buffer, schema) && name_bytes(buffer, name) && name_bytes(buffer, new_name),
        WalOp::CreateSchema { identity, name } | WalOp::DropSchema { identity, name } => {
            buffer.append(&identity.created_at().to_le_bytes()) && name_bytes(buffer, name)
        }
        WalOp::RenameSchema {
            identity,
            name,
            new_name,
        } => {
            buffer.append(&identity.created_at().to_le_bytes())
                && name_bytes(buffer, name)
                && name_bytes(buffer, new_name)
        }
        WalOp::UpsertExtension {
            name,
            schema,
            version,
            relocatable,
            owner,
            created_at,
        } => {
            buffer.append(&created_at.to_le_bytes())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && name_bytes(buffer, version)
                && buffer.append(&[u8::from(*relocatable)])
                && name_bytes(buffer, owner)
        }
        WalOp::DropExtension { name } => name_bytes(buffer, name),
        WalOp::SetExtensionDependency {
            extension,
            class,
            object_oid,
            schema,
            name,
            kind,
            exists,
        } => {
            name_bytes(buffer, extension)
                && buffer.append(&[*class as u8])
                && (*class != crate::storage::AccessClass::Routine
                    || buffer.append(&object_oid.to_le_bytes()))
                && name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && buffer.append(&[kind.to_u8(), u8::from(*exists)])
        }
        WalOp::SetExtensionConfig {
            extension,
            ordinal,
            relation_kind,
            schema,
            name,
            condition,
            exists,
        } => {
            name_bytes(buffer, extension)
                && buffer.append(&ordinal.to_le_bytes())
                && buffer.append(&[relation_kind.to_u8()])
                && name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && u16::try_from(condition.len()).ok().is_some_and(|length| {
                    buffer.append(&length.to_le_bytes()) && buffer.append(condition.as_bytes())
                })
                && buffer.append(&[u8::from(*exists)])
        }
        WalOp::SetTableSchema {
            schema,
            name,
            new_schema,
        }
        | WalOp::SetViewSchema {
            schema,
            name,
            new_schema,
        } => {
            name_bytes(buffer, schema) && name_bytes(buffer, name) && name_bytes(buffer, new_schema)
        }
        WalOp::SetSequenceSchema {
            identity,
            schema,
            name,
            new_schema,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && name_bytes(buffer, new_schema)
        }
        WalOp::RenameSequence {
            identity,
            schema,
            name,
            new_name,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && name_bytes(buffer, new_name)
        }
        WalOp::DropTableFk {
            schema,
            table,
            fk_name,
        } => name_bytes(buffer, schema) && name_bytes(buffer, table) && name_bytes(buffer, fk_name),
        WalOp::CreateMatview {
            identity,
            backing,
            schema,
            name,
            sql,
            path,
            dependencies,
            populated,
        } => {
            buffer.append(&identity.encode())
                && buffer.append(&backing.encode())
                && name_bytes(buffer, name)
                && buffer.append(&(sql.len() as u16).to_le_bytes())
                && buffer.append(sql.as_bytes())
                && name_bytes(buffer, schema)
                && buffer.append(&(path.len() as u16).to_le_bytes())
                && buffer.append(path.as_bytes())
                && buffer.append(&[u8::from(*populated)])
                && dependencies.append(buffer)
        }
        WalOp::DropMatview {
            identity,
            schema,
            name,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
        }
        WalOp::SetMatviewPopulated {
            identity,
            schema,
            name,
            populated,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && buffer.append(&[u8::from(*populated)])
        }
        WalOp::CreateSequence {
            identity,
            schema,
            name,
            data_type,
            increment,
            min_value,
            max_value,
            start_value,
            cache,
            cycle,
            restart,
            owner,
            generator_for,
            persistence,
        } => {
            let mut ok = buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && buffer.append(&[persistence.code(), data_type.to_u8()])
                && buffer.append(&increment.to_le_bytes())
                && buffer.append(&min_value.to_le_bytes())
                && buffer.append(&max_value.to_le_bytes())
                && buffer.append(&start_value.to_le_bytes())
                && buffer.append(&cache.to_le_bytes())
                && buffer.append(&[u8::from(*cycle)])
                && buffer.append(&[u8::from(restart.is_some())]);
            if let Some(value) = restart {
                ok &= buffer.append(&value.to_le_bytes());
            }
            ok &= buffer.append(&[u8::from(owner.is_some())]);
            if let Some(owner) = owner {
                ok &= name_bytes(buffer, owner.table_schema.as_str())
                    && name_bytes(buffer, owner.table.as_str())
                    && name_bytes(buffer, owner.column.as_str());
            }
            ok &= buffer.append(&[u8::from(generator_for.is_some())]);
            if let Some(generator) = generator_for {
                ok &= name_bytes(buffer, generator.table_schema.as_str())
                    && name_bytes(buffer, generator.table.as_str())
                    && name_bytes(buffer, generator.column.as_str());
            }
            ok
        }
        WalOp::DropSequence {
            identity,
            schema,
            name,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
        }
        WalOp::CreateDomain(slot, def) => {
            let de = def.default_expr.as_ref().map(|e| e.as_str()).unwrap_or("");
            let parent_name = def
                .base_domain
                .map(crate::storage::UserTypeName::storage_name);
            let base_name = def
                .base_user_type
                .map(crate::storage::UserTypeName::storage_name);
            let mut ok = def.not_null == def.not_null_name.is_some()
                && def
                    .not_null_name
                    .is_none_or(|name| !name.as_str().is_empty())
                && buffer.append(&slot.to_le_bytes())
                && buffer.append(&def.created_at.to_le_bytes())
                && name_bytes(buffer, def.name.as_str())
                && name_bytes(buffer, def.schema.as_str())
                && buffer.append(&[DOMAIN_PAYLOAD_VERSION])
                && name_bytes(
                    buffer,
                    parent_name.as_ref().map(|name| name.as_str()).unwrap_or(""),
                )
                && name_bytes(
                    buffer,
                    def.base_domain
                        .as_ref()
                        .map(|identity| identity.schema.as_str())
                        .unwrap_or(""),
                )
                && name_bytes(
                    buffer,
                    base_name.as_ref().map(|name| name.as_str()).unwrap_or(""),
                )
                && name_bytes(
                    buffer,
                    def.base_user_type
                        .as_ref()
                        .map(|identity| identity.schema.as_str())
                        .unwrap_or(""),
                )
                && buffer.append(&[def.base.code()])
                && domain_base_creation(def)
                    .is_some_and(|creation| buffer.append(&creation.to_le_bytes()))
                && buffer.append(&def.base_type_mod.to_le_bytes())
                && buffer.append(&def.collation.code().to_le_bytes())
                && buffer.append(&[u8::from(def.not_null)])
                && name_bytes(
                    buffer,
                    def.not_null_name.as_ref().map_or("", |name| name.as_str()),
                )
                && buffer.append(&(de.len() as u16).to_le_bytes())
                && buffer.append(de.as_bytes())
                && buffer.append(&[def.n_checks as u8]);
            for c in def.checks() {
                ok &= name_bytes(buffer, c.name.as_str())
                    && buffer.append(&(c.expression.as_str().len() as u16).to_le_bytes())
                    && buffer.append(c.expression.as_str().as_bytes())
                    && buffer.append(&[c.validation.code()]);
            }
            for identity in def.constraint_identities() {
                let Some(identity) = identity else {
                    return false;
                };
                ok &= buffer.append(&identity.to_le_bytes());
            }
            let inputs = def.default_inputs.bytes();
            ok && u32::try_from(inputs.len()).is_ok()
                && buffer.append(&(inputs.len() as u32).to_le_bytes())
                && buffer.append(inputs)
        }
        WalOp::RestoreDomain(payload)
        | WalOp::RestoreTypedDomain(payload)
        | WalOp::RestoreRoutine { payload, .. }
        | WalOp::RestoreForeignTable(payload)
        | WalOp::RestoreOperatorFamily(payload)
        | WalOp::RestoreOperatorClass(payload) => buffer.append(payload),
        WalOp::DropDomain { schema, name } => {
            name_bytes(buffer, name) && name_bytes(buffer, schema)
        }
        WalOp::CreateEnum {
            slot,
            created_at,
            schema,
            name,
            members,
        } => {
            let Ok(count) = u32::try_from(members.len()) else {
                return false;
            };
            let mut ok = buffer.append(&slot.to_le_bytes())
                && buffer.append(&created_at.to_le_bytes())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && buffer.append(&count.to_le_bytes());
            for m in *members {
                ok &= name_bytes(buffer, m.label.as_str()) && buffer.append(&m.sort.to_le_bytes());
                ok &= buffer.append(&[u8::from(m.legacy_label.is_some())]);
                if let Some(label) = m.legacy_label {
                    ok &= name_bytes(buffer, label.as_str());
                }
                let Some(identity) = m.identity else {
                    return false;
                };
                ok &= buffer.append(&(identity.created_at() as u32).to_le_bytes());
            }
            ok
        }
        WalOp::RestoreEnum { payload, .. } => buffer.append(payload),
        WalOp::DropEnum { schema, name } => name_bytes(buffer, name) && name_bytes(buffer, schema),
        WalOp::RenameEnum {
            schema,
            old_name,
            new_name,
        } => {
            name_bytes(buffer, old_name)
                && name_bytes(buffer, schema)
                && name_bytes(buffer, new_name)
        }
        WalOp::AlterEnumIdentity {
            schema,
            name,
            new_schema,
            new_name,
        }
        | WalOp::AlterCompositeIdentity {
            schema,
            name,
            new_schema,
            new_name,
        } => {
            name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && name_bytes(buffer, new_schema)
                && name_bytes(buffer, new_name)
        }
        WalOp::CreateComposite {
            slot,
            definition: def,
        } => {
            let mut ok = buffer.append(&slot.to_le_bytes())
                && buffer.append(&def.created_at.to_le_bytes())
                && name_bytes(buffer, def.name.as_str())
                && name_bytes(buffer, def.schema.as_str())
                && buffer.append(&(def.n_fields as u16).to_le_bytes());
            for field in def.fields() {
                ok &= name_bytes(buffer, field.name.as_str())
                    && buffer.append(&field.attribute_number.to_le_bytes())
                    && buffer.append(&[u8::from(field.dropped)])
                    && buffer.append(&[u8::from(field.not_null)])
                    && buffer.append(&[field.ctype.code()])
                    && buffer.append(&field.type_mod.to_le_bytes())
                    && buffer.append(&field.collation.code().to_le_bytes());
                match field.user_type {
                    Some(identity) => {
                        ok &= buffer.append(&[1])
                            && name_bytes(buffer, identity.schema.as_str())
                            && name_bytes(buffer, identity.storage_name().as_str())
                    }
                    None => ok &= buffer.append(&[0]),
                }
            }
            ok
        }
        WalOp::RestoreComposite { payload, .. } => buffer.append(payload),
        WalOp::DropComposite { schema, name } => {
            name_bytes(buffer, name) && name_bytes(buffer, schema)
        }
        WalOp::CreateRoutine {
            identity,
            definition: def,
            dependencies,
        } => {
            let mut ok = identity.created_at() == def.created_at
                && buffer.append(&identity.encode())
                && buffer.append(&def.ownership.committed().owner.to_le_bytes())
                && name_bytes(buffer, def.name.as_str())
                && name_bytes(buffer, def.schema.as_str())
                && buffer.append(&[def.argument_count as u8]);
            for argument in def.arguments() {
                ok &= name_bytes(buffer, argument.name.as_str())
                    && buffer.append(&[argument.ctype.code()]);
                match argument.user_type {
                    Some(identity) => {
                        ok &= buffer.append(&[1])
                            && name_bytes(buffer, identity.schema.as_str())
                            && name_bytes(buffer, identity.storage_name().as_str());
                    }
                    None => ok &= buffer.append(&[0]),
                }
            }
            ok &= buffer.append(&[def.parameter_count as u8]);
            for parameter in def.parameters() {
                ok &= name_bytes(buffer, parameter.name.as_str())
                    && buffer.append(&[parameter.ctype.code()]);
                match parameter.user_type {
                    Some(identity) => {
                        ok &= buffer.append(&[1])
                            && name_bytes(buffer, identity.schema.as_str())
                            && name_bytes(buffer, identity.storage_name().as_str());
                    }
                    None => ok &= buffer.append(&[0]),
                }
                let default = parameter.mode.default();
                ok &= buffer.append(&[parameter.mode.code()]);
                let default = default.as_ref().map_or("", crate::util::StackStr::as_str);
                ok &= buffer.append(&(default.len() as u16).to_le_bytes())
                    && buffer.append(default.as_bytes());
            }
            let result = match def.kind {
                crate::storage::RoutineKind::Function { result }
                | crate::storage::RoutineKind::SetFunction { result } => result,
                crate::storage::RoutineKind::Aggregate(aggregate) => aggregate.result_type,
                _ => crate::storage::RoutineResult::TEXT,
            };
            ok &= buffer.append(&[result.ctype.code()]);
            match result.user_type {
                Some(identity) => {
                    ok &= buffer.append(&[1])
                        && name_bytes(buffer, identity.schema.as_str())
                        && name_bytes(buffer, identity.storage_name().as_str());
                }
                None => ok &= buffer.append(&[0]),
            }
            let aggregate_body = match def.kind {
                crate::storage::RoutineKind::Aggregate(aggregate) => Some(aggregate.encode_wire()),
                _ => None,
            };
            let body = aggregate_body
                .as_ref()
                .map_or(def.body.as_str(), crate::util::StackStr::as_str);
            ok &=
                buffer.append(&(body.len() as u16).to_le_bytes()) && buffer.append(body.as_bytes());
            ok &= buffer.append(&[
                u8::from(def.attributes.strict),
                def.attributes.volatility.code(),
                def.attributes.parallel.code(),
                def.body_kind.code(),
                def.language.code(),
                u8::from(def.attributes.security_definer),
                u8::from(def.attributes.leakproof),
            ]);
            for estimate in [def.attributes.cost_bits, def.attributes.rows_bits] {
                match estimate {
                    Some(bits) => {
                        ok &= buffer.append(&[1]) && buffer.append(&bits.to_le_bytes());
                    }
                    None => ok &= buffer.append(&[0]),
                }
            }
            ok &= buffer.append(&[def.config_count as u8]);
            for config in def.configs() {
                ok &= name_bytes(buffer, config.name.as_str());
                let value = config.value.as_str().as_bytes();
                ok &= buffer.append(&(value.len() as u16).to_le_bytes()) && buffer.append(value);
            }
            ok &= buffer.append(&[def.kind.wire_code()]);
            if matches!(
                def.kind,
                crate::storage::RoutineKind::TableFunction
                    | crate::storage::RoutineKind::RecordFunction { .. }
            ) {
                ok &= def.result_column_count <= u16::MAX as usize
                    && buffer.append(&(def.result_column_count as u16).to_le_bytes());
                for column in &def.result_columns[..def.result_column_count] {
                    ok &= name_bytes(buffer, column.name.as_str())
                        && buffer.append(&[column.ctype.code()]);
                    match column.user_type {
                        Some(identity) => {
                            ok &= buffer.append(&[1])
                                && name_bytes(buffer, identity.schema.as_str())
                                && name_bytes(buffer, identity.storage_name().as_str());
                        }
                        None => ok &= buffer.append(&[0]),
                    }
                }
            }
            ok &= name_bytes(buffer, def.creation_path.as_str()) && dependencies.append(buffer);
            ok
        }
        WalOp::SetCast {
            identity,
            definition,
        } => {
            assert_eq!(
                identity.created_at(),
                definition.created_at,
                "cast image lifetime must match its position"
            );
            let mut ok = buffer.append(&identity.encode())
                && append_routine_result(buffer, definition.source)
                && append_routine_result(buffer, definition.target);
            ok &= match definition.method {
                crate::storage::CastMethod::Function(slot) => {
                    buffer.append(b"f") && buffer.append(&slot.to_le_bytes())
                }
                crate::storage::CastMethod::Binary => buffer.append(b"b"),
                crate::storage::CastMethod::InOut => buffer.append(b"i"),
            };
            ok && buffer.append(&[definition.context.code()])
        }
        WalOp::DropCast { source, target } => {
            append_routine_result(buffer, *source) && append_routine_result(buffer, *target)
        }
        WalOp::SetOperator {
            identity,
            definition,
        } => {
            let result = definition
                .implementation
                .result()
                .unwrap_or(crate::storage::RoutineResult::TEXT);
            let function = definition.implementation.routine().unwrap_or(0);
            buffer.append(&identity.encode())
                && name_bytes(buffer, definition.schema.as_str())
                && name_bytes(buffer, definition.name.as_str())
                && append_operator_signature(buffer, definition.signature)
                && append_routine_result(buffer, result)
                && buffer.append(&function.to_le_bytes())
                && buffer.append(&definition.commutator.unwrap_or(0).to_le_bytes())
                && buffer.append(&definition.negator.unwrap_or(0).to_le_bytes())
                && buffer
                    .append(&[u8::from(definition.hashes) | (u8::from(definition.merges) << 1)])
                && buffer.append(&definition.owner.to_le_bytes())
        }
        WalOp::DropOperator {
            schema,
            name,
            signature,
        } => {
            name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && append_operator_signature(buffer, *signature)
        }
        WalOp::SetCollation {
            slot,
            created_at,
            definition,
        } => {
            buffer.append(&[*slot])
                && buffer.append(&created_at.to_le_bytes())
                && name_bytes(buffer, definition.schema.as_str())
                && name_bytes(buffer, definition.name.as_str())
                && buffer.append(&definition.owner.to_le_bytes())
                && buffer.append(&[
                    definition.provider as u8,
                    u8::from(definition.deterministic),
                    definition
                        .encoding
                        .map_or(u8::MAX, |encoding| encoding.code() as u8),
                ])
                && name_bytes(buffer, definition.collate.as_str())
                && name_bytes(buffer, definition.ctype.as_str())
                && name_bytes(buffer, definition.locale.as_str())
                && name_bytes(buffer, definition.rules.as_str())
                && name_bytes(buffer, definition.version.as_str())
                && buffer.append(&[match definition.behavior {
                    crate::storage::CollationBehavior::Bytewise => 0,
                    crate::storage::CollationBehavior::Database => 1,
                }])
        }
        WalOp::DropCollation { schema, name } | WalOp::DropConversion { schema, name } => {
            name_bytes(buffer, schema) && name_bytes(buffer, name)
        }
        WalOp::SetConversion {
            slot,
            created_at,
            definition,
        } => {
            buffer.append(&[*slot])
                && buffer.append(&created_at.to_le_bytes())
                && name_bytes(buffer, definition.schema.as_str())
                && name_bytes(buffer, definition.name.as_str())
                && buffer.append(&definition.owner.to_le_bytes())
                && buffer.append(&[
                    definition.source.code() as u8,
                    definition.destination.code() as u8,
                ])
                && buffer.append(&definition.procedure.to_le_bytes())
                && buffer.append(&[u8::from(definition.default)])
        }
        WalOp::SetTextSearch {
            slot,
            created_at,
            definition,
        } => {
            buffer.append(&slot.to_le_bytes())
                && buffer.append(&created_at.to_le_bytes())
                && buffer.append(&[match definition.kind() {
                    crate::sql::ast::TextSearchObjectKind::Parser => 0,
                    crate::sql::ast::TextSearchObjectKind::Template => 1,
                    crate::sql::ast::TextSearchObjectKind::Dictionary => 2,
                    crate::sql::ast::TextSearchObjectKind::Configuration => 3,
                }])
                && append_text_search_definition(buffer, *definition)
        }
        WalOp::DropTextSearch { kind, schema, name } => {
            buffer.append(&[match kind {
                crate::sql::ast::TextSearchObjectKind::Parser => 0,
                crate::sql::ast::TextSearchObjectKind::Template => 1,
                crate::sql::ast::TextSearchObjectKind::Dictionary => 2,
                crate::sql::ast::TextSearchObjectKind::Configuration => 3,
            }]) && name_bytes(buffer, schema)
                && name_bytes(buffer, name)
        }
        WalOp::SetEventTrigger {
            slot,
            created_at,
            definition,
        } => {
            buffer.append(&[*slot])
                && buffer.append(&created_at.to_le_bytes())
                && name_bytes(buffer, definition.name.as_str())
                && buffer.append(&[definition.event.code()])
                && buffer.append(&definition.function.to_le_bytes())
                && buffer.append(&[definition.enabled.code()])
                && buffer.append(&definition.ownership.committed().owner.to_le_bytes())
                && buffer.append(&[definition.tags.values().len() as u8])
                && definition
                    .tags
                    .values()
                    .iter()
                    .all(|tag| name_bytes(buffer, tag.as_str()))
        }
        WalOp::DropEventTrigger { name } => name_bytes(buffer, name),
        WalOp::SetOperatorFamily {
            identity,
            definition,
        } => {
            let operator_count = definition
                .operators
                .iter()
                .filter(|member| member.used)
                .count();
            let function_count = definition
                .functions
                .iter()
                .filter(|member| member.used)
                .count();
            let mut ok = buffer.append(&identity.encode())
                && name_bytes(buffer, definition.schema.as_str())
                && name_bytes(buffer, definition.name.as_str())
                && buffer.append(&definition.owner.to_le_bytes())
                && buffer.append(&[operator_count as u8]);
            for member in definition.operators.iter().filter(|member| member.used) {
                ok &= buffer.append(&[member.strategy.number()])
                    && append_routine_result(buffer, member.left)
                    && append_routine_result(buffer, member.right)
                    && buffer.append(&member.operator.to_le_bytes());
            }
            ok &= buffer.append(&[function_count as u8]);
            for member in definition.functions.iter().filter(|member| member.used) {
                ok &= append_routine_result(buffer, member.left)
                    && append_routine_result(buffer, member.right)
                    && buffer.append(&member.function.to_le_bytes());
            }
            ok
        }
        WalOp::DropOperatorFamily { schema, name } | WalOp::DropOperatorClass { schema, name } => {
            name_bytes(buffer, schema) && name_bytes(buffer, name)
        }
        WalOp::SetOperatorClass {
            identity,
            definition,
        } => {
            let operator_count = definition
                .operators
                .iter()
                .filter(|member| member.used)
                .count();
            let function_count = definition
                .functions
                .iter()
                .filter(|member| member.used)
                .count();
            let mut ok = buffer.append(&identity.encode())
                && name_bytes(buffer, definition.schema.as_str())
                && name_bytes(buffer, definition.name.as_str())
                && buffer.append(&definition.owner.to_le_bytes())
                && buffer.append(&definition.family.to_le_bytes())
                && append_routine_result(buffer, definition.input)
                && append_routine_result(buffer, definition.storage)
                && buffer.append(&[u8::from(definition.default)])
                && buffer.append(&[operator_count as u8]);
            for member in definition.operators.iter().filter(|member| member.used) {
                ok &= buffer.append(&[member.strategy.number()])
                    && append_routine_result(buffer, member.left)
                    && append_routine_result(buffer, member.right)
                    && buffer.append(&member.operator.to_le_bytes());
            }
            ok &= buffer.append(&[function_count as u8]);
            for member in definition.functions.iter().filter(|member| member.used) {
                ok &= append_routine_result(buffer, member.left)
                    && append_routine_result(buffer, member.right)
                    && buffer.append(&member.function.to_le_bytes());
            }
            ok
        }
        WalOp::DropRoutine {
            identity,
            schema,
            name,
            argument_signature,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && buffer.append(argument_signature)
        }
        WalOp::AlterRoutineIdentity {
            identity,
            schema,
            name,
            argument_signature,
            new_schema,
            new_name,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && buffer.append(argument_signature)
                && name_bytes(buffer, new_schema)
                && name_bytes(buffer, new_name)
        }
        WalOp::AlterDomainIdentity {
            schema,
            name,
            new_schema,
            new_name,
        } => {
            name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && name_bytes(buffer, new_schema)
                && name_bytes(buffer, new_name)
        }
        WalOp::SequenceAdvance {
            identity,
            schema,
            name,
            last,
            is_called,
            generation,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && buffer.append(&last.to_le_bytes())
                && buffer.append(&[u8::from(*is_called)])
                && buffer.append(&generation.to_le_bytes())
        }
        WalOp::ResetUnloggedRelations => true,
        WalOp::Comment {
            class,
            schema,
            name,
            subid,
            text,
        } => {
            let mut ok = name_bytes(buffer, name)
                && name_bytes(buffer, schema)
                && buffer.append(&[*class])
                && buffer.append(&subid.to_le_bytes());
            match text {
                Some(t) => {
                    ok &= buffer.append(&[1u8])
                        && buffer.append(&(t.len() as u16).to_le_bytes())
                        && buffer.append(t.as_bytes());
                }
                None => ok &= buffer.append(&[0u8]),
            }
            ok
        }
        WalOp::UpsertRole {
            name,
            attributes,
            oid,
            slot,
        } => {
            let flags = u16::from(attributes.superuser)
                | (u16::from(attributes.inherit) << 1)
                | (u16::from(attributes.create_role) << 2)
                | (u16::from(attributes.create_database) << 3)
                | (u16::from(attributes.can_login) << 4)
                | (u16::from(attributes.replication) << 5)
                | (u16::from(attributes.bypass_row_level_security) << 6)
                | (u16::from(attributes.password.is_some()) << 7)
                | (u16::from(attributes.valid_until.is_some()) << 8);
            buffer.append(&oid.get().to_le_bytes())
                && buffer.append(&slot.to_le_bytes())
                && name_bytes(buffer, name)
                && buffer.append(&flags.to_le_bytes())
                && buffer.append(&attributes.connection_limit.to_le_bytes())
                && match attributes.password {
                    None => buffer.append(&[0]),
                    Some(crate::storage::RoleCredential::Scram(password)) => {
                        buffer.append(&[1])
                            && buffer.append(&[password.salt.as_bytes().len() as u8])
                            && buffer.append(password.salt.as_bytes())
                            && buffer.append(&password.stored_key)
                            && buffer.append(&password.server_key)
                            && buffer.append(&password.iterations.to_le_bytes())
                    }
                    Some(crate::storage::RoleCredential::Md5(password)) => {
                        buffer.append(&[2]) && buffer.append(&password.hash)
                    }
                }
                && name_bytes(
                    buffer,
                    attributes
                        .valid_until
                        .as_ref()
                        .map_or("", |value| value.as_str()),
                )
        }
        WalOp::DropRole { name } => name_bytes(buffer, name),
        WalOp::RenameRole { name, new_name } => {
            name_bytes(buffer, name) && name_bytes(buffer, new_name)
        }
        WalOp::UpsertRoleMembership {
            identity,
            role,
            member,
            grantor,
            options,
        } => {
            let flags = u8::from(options.admin)
                | (u8::from(options.inherit) << 1)
                | (u8::from(options.set) << 2);
            buffer.append(&identity.encode())
                && buffer.append(&role.get().to_le_bytes())
                && buffer.append(&member.get().to_le_bytes())
                && buffer.append(&grantor.get().to_le_bytes())
                && buffer.append(&[flags])
        }
        WalOp::DropRoleMembership { identity } => buffer.append(&identity.encode()),
        WalOp::SetRoleSetting {
            role,
            database,
            name,
            value,
        } => {
            let flags = u8::from(database.is_some())
                | (u8::from(role.is_some()) << 1)
                | (u8::from(value.is_some()) << 2);
            buffer.append(&[flags])
                && role.is_none_or(|role| name_bytes(buffer, role))
                && database.is_none_or(|database| buffer.append(&database.to_le_bytes()))
                && name_bytes(buffer, name)
                && value.is_none_or(|value| {
                    buffer.append(&(value.len() as u16).to_le_bytes())
                        && buffer.append(value.as_bytes())
                })
        }
        WalOp::SetSystemSetting { name, value } => {
            name_bytes(buffer, name)
                && buffer.append(&[u8::from(value.is_some())])
                && value.is_none_or(|value| {
                    buffer.append(&(value.len() as u16).to_le_bytes())
                        && buffer.append(value.as_bytes())
                })
        }
        WalOp::SetObjectOwner {
            class,
            object_oid,
            schema,
            name,
            owner,
        } => {
            buffer.append(&[*class])
                && (!access_class_has_oid(*class) || buffer.append(&object_oid.to_le_bytes()))
                && name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && name_bytes(buffer, owner)
        }
        WalOp::SetObjectAcl {
            class,
            object_oid,
            schema,
            name,
            grantee,
            grantor,
            privileges,
            grant_options,
            order,
        } => {
            buffer.append(&[*class])
                && (!access_class_has_oid(*class) || buffer.append(&object_oid.to_le_bytes()))
                && name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && name_bytes(buffer, grantee)
                && name_bytes(buffer, grantor)
                && buffer.append(&privileges.0.to_le_bytes())
                && buffer.append(&grant_options.0.to_le_bytes())
                && buffer.append(&order.get().to_le_bytes())
        }
        WalOp::SetColumnAcl {
            class,
            schema,
            name,
            column,
            grantee,
            grantor,
            privileges,
            grant_options,
        } => {
            buffer.append(&[*class])
                && name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && buffer.append(&column.to_le_bytes())
                && name_bytes(buffer, grantee)
                && name_bytes(buffer, grantor)
                && buffer.append(&privileges.0.to_le_bytes())
                && buffer.append(&grant_options.0.to_le_bytes())
        }
        WalOp::ReserveCatalogSequence(value) => buffer.append(&value.get().to_le_bytes()),
        WalOp::SetPartitionTrigger { expected, image } => {
            assert_ne!(
                expected, image,
                "journal inherited trigger changes have an effect"
            );
            let flags = u8::from(expected.is_some()) | (u8::from(image.is_some()) << 1);
            let mut ok = buffer.append(&[flags]);
            for image in [expected, image].into_iter().flatten() {
                ok &= buffer.append(&image.creation.get().to_le_bytes())
                    && buffer.append(&image.trigger.encode())
                    && buffer.append(&image.table.encode())
                    && buffer.append(&[image.enabled.code()]);
            }
            ok
        }
        WalOp::SetDefaultAcl {
            slot,
            expected,
            image,
        } => {
            assert_ne!(
                expected, image,
                "journal default privilege changes have an effect"
            );
            let flags = u8::from(expected.is_some()) | (u8::from(image.is_some()) << 1);
            let mut ok = buffer.append(&slot.to_le_bytes()) && buffer.append(&[flags]);
            if let Some(expected) = expected {
                ok &= append_default_acl_image(buffer, *expected);
            }
            if let Some(image) = image {
                ok &= append_default_acl_image(buffer, *image);
            }
            ok
        }
        WalOp::SetParameterAcl {
            parameter,
            expected,
            image,
        } => {
            let mut ok = name_bytes(buffer, parameter)
                && buffer.append(&expected.map_or(0, |oid| oid.get()).to_le_bytes())
                && buffer.append(&[u8::from(image.is_some())]);
            if let Some(image) = image {
                let Ok(count) = u32::try_from(image.grants().len()) else {
                    return false;
                };
                ok &= buffer.append(&image.oid().get().to_le_bytes())
                    && buffer.append(&count.to_le_bytes());
                for grant in image.grants().iter() {
                    ok &= buffer.append(&grant.encode());
                }
            }
            ok
        }
        WalOp::SetRelationIndexHint {
            position,
            has_index,
        } => buffer.append(&position.encode()) && buffer.append(&[u8::from(*has_index)]),
        WalOp::SetBuiltinRoutine {
            database,
            routine,
            image,
        } => {
            buffer.append(&database.to_le_bytes())
                && buffer.append(&routine.get().to_le_bytes())
                && image.append(buffer)
        }
        WalOp::PreparedCatalogRow { relation, row } => {
            let Ok(key_length) = u32::try_from(row.key.len()) else {
                return false;
            };
            let Ok(row_length) = u32::try_from(row.before.map_or(0, |image| image.bytes.len()))
            else {
                return false;
            };
            buffer.append(
                &relation
                    .database
                    .map_or(0, |database| database.get())
                    .to_le_bytes(),
            ) && buffer.append(&relation.relation.get().to_le_bytes())
                && buffer.append(&key_length.to_le_bytes())
                && buffer.append(
                    &row.before
                        .map_or(0, |image| image.count.get())
                        .to_le_bytes(),
                )
                && buffer.append(&row_length.to_le_bytes())
                && buffer.append(
                    &row.before
                        .and_then(|image| image.root)
                        .map_or(0, core::num::NonZeroU64::get)
                        .to_le_bytes(),
                )
                && buffer.append(row.key)
                && buffer.append(row.before.map_or(&[], |image| image.bytes))
        }
        WalOp::Analyze {
            schema,
            table,
            statistics,
            origin,
        } => {
            name_bytes(buffer, table)
                && name_bytes(buffer, schema)
                && buffer.append(&[*origin as u8])
                && statistics.append(buffer)
        }
        WalOp::SetExtendedStatistics {
            created_at,
            schema,
            name,
            table_schema,
            table,
            target,
            kinds,
            expression_only,
            keys,
            key_count,
        } => {
            let mut ok = *key_count <= crate::storage::MAX_EXTENDED_STATISTICS_KEYS
                && buffer.append(&created_at.to_le_bytes())
                && name_bytes(buffer, schema)
                && name_bytes(buffer, name)
                && name_bytes(buffer, table_schema)
                && name_bytes(buffer, table)
                && buffer.append(&target.map_or(-1i16, |value| value as i16).to_le_bytes())
                && buffer.append(&[*kinds, u8::from(*expression_only), *key_count as u8]);
            for key in &keys[..*key_count] {
                ok &= match key {
                    WalExtendedStatisticsKey::Column(column) => {
                        buffer.append(&[0]) && name_bytes(buffer, column)
                    }
                    WalExtendedStatisticsKey::Expression(expression) => {
                        buffer.append(&[1])
                            && u16::try_from(expression.len()).ok().is_some_and(|length| {
                                buffer.append(&length.to_le_bytes())
                                    && buffer.append(expression.as_bytes())
                            })
                    }
                };
            }
            ok
        }
        WalOp::DropExtendedStatistics { schema, name } => {
            name_bytes(buffer, schema) && name_bytes(buffer, name)
        }
        WalOp::AnalyzeExtendedStatistics {
            schema,
            name,
            statistics,
        } => name_bytes(buffer, schema) && name_bytes(buffer, name) && statistics.append(buffer),
        WalOp::CreateTrigger {
            identity,
            name,
            target,
            table_schema,
            table,
            function_schema,
            function,
            or_replace,
            constraint,
            constraint_timing,
            referenced_schema,
            referenced_table,
            timing,
            level,
            events,
            update_columns,
            old_table,
            new_table,
            when,
            arguments,
            argument_count,
        } => {
            let when_len = when.map_or(0usize, |value| value.len() + 1);
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && buffer.append(&[target.code()])
                && name_bytes(buffer, table_schema)
                && name_bytes(buffer, table)
                && name_bytes(buffer, function_schema)
                && name_bytes(buffer, function)
                && buffer.append(&[
                    u8::from(*or_replace),
                    u8::from(*constraint),
                    *constraint_timing,
                ])
                && name_bytes(buffer, referenced_schema.unwrap_or(""))
                && name_bytes(buffer, referenced_table.unwrap_or(""))
                && buffer.append(&[*timing, level.code(), events.bits()])
                && append_column_set(buffer, *update_columns)
                && name_bytes(buffer, old_table.unwrap_or(""))
                && name_bytes(buffer, new_table.unwrap_or(""))
                && u16::try_from(when_len)
                    .ok()
                    .is_some_and(|length| buffer.append(&length.to_le_bytes()))
                && when.is_none_or(|value| buffer.append(value.as_bytes()))
                && (*argument_count <= crate::storage::MAX_TRIGGER_ARGUMENTS)
                && buffer.append(&[*argument_count as u8])
                && arguments[..*argument_count]
                    .iter()
                    .all(|argument| name_bytes(buffer, argument))
        }
        WalOp::DropTrigger {
            identity,
            name,
            target,
            table_schema,
            table,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && buffer.append(&[target.code()])
                && name_bytes(buffer, table_schema)
                && name_bytes(buffer, table)
        }
        WalOp::AlterTrigger {
            identity,
            name,
            target,
            table_schema,
            table,
            new_name,
            enabled,
            when,
        } => {
            let when_len = when.map_or(0usize, |value| value.len() + 1);
            buffer.append(&identity.encode())
                && name_bytes(buffer, name)
                && buffer.append(&[target.code()])
                && name_bytes(buffer, table_schema)
                && name_bytes(buffer, table)
                && name_bytes(buffer, new_name)
                && buffer.append(&[*enabled])
                && u16::try_from(when_len)
                    .ok()
                    .is_some_and(|length| buffer.append(&length.to_le_bytes()))
                && when.is_none_or(|value| buffer.append(value.as_bytes()))
        }
        WalOp::SetPolicy {
            identity,
            schema,
            table,
            name,
            command,
            permissive,
            roles,
            using,
            with_check,
            dependencies,
        } => {
            let append_expression = |buffer: &mut FixedBuf, value: Option<&str>| {
                let length = value.map_or(u16::MAX, |source| source.len() as u16);
                buffer.append(&length.to_le_bytes())
                    && value.is_none_or(|source| buffer.append(source.as_bytes()))
            };
            buffer.append(&identity.encode())
                && name_bytes(buffer, schema)
                && name_bytes(buffer, table)
                && name_bytes(buffer, name)
                && buffer.append(&[*command, u8::from(*permissive)])
                && u32::try_from(roles.len())
                    .ok()
                    .is_some_and(|count| buffer.append(&count.to_le_bytes()))
                && roles.iter().all(|role| name_bytes(buffer, role))
                && append_expression(buffer, *using)
                && append_expression(buffer, *with_check)
                && dependencies.append(buffer)
        }
        WalOp::DropPolicy {
            identity,
            schema,
            table,
            name,
        } => {
            buffer.append(&identity.encode())
                && name_bytes(buffer, schema)
                && name_bytes(buffer, table)
                && name_bytes(buffer, name)
        }
    }
}

/// Decodes an uploaded-segment record starting at the kind byte. The
/// on-disk record header is `crc(4) len(4) lsn(8) kind(1) version(1) pad(6)`; callers
/// pass the slice from the kind byte onward, so the payload begins 8 bytes
/// in (kind + version + 6 pad), matching the local journal layout.
pub(crate) fn decode_record(record: &[u8]) -> Option<WalOp<'_>> {
    if record.len() < 8 || record[1] != RECORD_VERSION || record[2..8].iter().any(|byte| *byte != 0)
    {
        return None;
    }
    decode_op(record[0], &record[8..])
}

fn stored_dependency_name<'a>(payload: &'a [u8], at: &mut usize) -> Option<&'a str> {
    let length = *payload.get(*at)? as usize;
    *at += 1;
    let bytes = payload.get(*at..*at + length)?;
    *at += length;
    core::str::from_utf8(bytes).ok()
}

fn validate_stored_query_dependencies(payload: &[u8]) -> bool {
    if payload.first() != Some(&0xfc) {
        return false;
    }
    let Some(&count) = payload.get(1) else {
        return false;
    };
    if usize::from(count) > crate::storage::MAX_STORED_QUERY_DEPENDENCIES {
        return false;
    }
    let mut at = 2;
    for _ in 0..count {
        let Some(class) = payload
            .get(at)
            .and_then(|code| DependencyClass::from_code(*code))
        else {
            return false;
        };
        at += 1;
        let Some(key) = stored_dependency_name(payload, &mut at) else {
            return false;
        };
        if StoredDependencyIdentity::from_storage(class, key).is_none() {
            return false;
        }
        // Read columns, then written columns.
        if take_column_set(payload, &mut at).is_none()
            || take_column_set(payload, &mut at).is_none()
        {
            return false;
        }
        for _ in 0..4 {
            if stored_dependency_name(payload, &mut at)
                .and_then(|name| SqlName::parse(name).ok())
                .is_none()
            {
                return false;
            }
        }
    }
    let Some(length) = payload
        .get(at..at + 4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("checked length")) as usize)
    else {
        return false;
    };
    at += 4;
    let Some(end) = at.checked_add(length) else {
        return false;
    };
    end == payload.len()
        && crate::storage::StoredTypeInputs::validate_encoded(&payload[at..end]).is_ok()
}

#[inline(never)]
fn decode_stored_query_dependencies(payload: &[u8]) -> Option<(StoredQueryDependencies, &[u8])> {
    if !validate_stored_query_dependencies(payload) {
        return None;
    }
    let count = usize::from(payload[1]);
    let mut at = 2;
    let mut dependencies = StoredQueryDependencies::with_recovery_limit(count.max(1));
    for _ in 0..count {
        let class = DependencyClass::from_code(payload[at])?;
        at += 1;
        let identity = StoredDependencyIdentity::from_storage(
            class,
            stored_dependency_name(payload, &mut at)?,
        )?;
        let referenced_columns = take_column_set(payload, &mut at)?;
        let written_columns = take_column_set(payload, &mut at)?;
        let schema = SqlName::parse(stored_dependency_name(payload, &mut at)?).ok()?;
        let name = SqlName::parse(stored_dependency_name(payload, &mut at)?).ok()?;
        let referenced_schema = SqlName::parse(stored_dependency_name(payload, &mut at)?).ok()?;
        let referenced_name = SqlName::parse(stored_dependency_name(payload, &mut at)?).ok()?;
        dependencies
            .serialized_push(SerializedStoredQueryDependency {
                class,
                identity,
                schema,
                name,
                referenced_schema,
                referenced_name,
                referenced_columns,
                written_columns,
            })
            .ok()?;
    }
    let length = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?) as usize;
    at += 4;
    Some((dependencies, payload.get(at..at.checked_add(length)?)?))
}

fn decode_statistics_column<'p>(
    payload: &'p [u8],
    at: &mut usize,
) -> Option<(crate::storage::AnalyzedColumn, &'p [u8])> {
    let index = u64::from_le_bytes(payload.get(*at..*at + 8)?.try_into().ok()?);
    *at += 8;
    let attribute = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
    *at += 2;
    let null_fraction = f32::from_bits(u32::from_le_bytes(
        payload.get(*at..*at + 4)?.try_into().ok()?,
    ));
    *at += 4;
    let distinct_values = u64::from_le_bytes(payload.get(*at..*at + 8)?.try_into().ok()?);
    *at += 8;
    let distinct_fraction = f32::from_bits(u32::from_le_bytes(
        payload.get(*at..*at + 4)?.try_into().ok()?,
    ));
    *at += 4;
    let average_width = u32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
    *at += 4;
    let length = u32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?) as usize;
    *at += 4;
    let distribution = payload.get(*at..at.checked_add(length)?)?;
    *at += length;
    if length != 0 && crate::storage::ColumnDistribution::parse(distribution).is_none() {
        return None;
    }
    let statistics = ColumnStatistics {
        valid: true,
        null_fraction,
        distinct_values,
        distinct_fraction,
        average_width,
    };
    let record = crate::storage::AnalyzedColumn::keyed(index, attribute, statistics).ok()?;
    Some((record, distribution))
}

/// The column count and distribution bytes of a valid payload.
fn validate_table_statistics_payload(payload: &[u8]) -> Option<(usize, usize)> {
    if payload.len() < STATISTICS_HEADER || payload[0] != TABLE_STATISTICS_V7 || payload[1] > 1 {
        return None;
    }
    let count = usize::from(u16::from_le_bytes(
        payload[STATISTICS_HEADER - 2..STATISTICS_HEADER]
            .try_into()
            .ok()?,
    ));
    if count > crate::storage::MAX_STATISTICS_RECORDS {
        return None;
    }
    let mut at = STATISTICS_HEADER;
    let mut previous = None;
    let mut values = 0usize;
    for _ in 0..count {
        let (column, distribution) = decode_statistics_column(payload, &mut at)?;
        if previous.is_some_and(|previous| column.key() <= previous) {
            return None;
        }
        previous = Some(column.key());
        values += distribution.len();
    }
    (at == payload.len()).then_some((count, values))
}

fn decode_table_statistics(
    payload: &[u8],
    pool: &std::sync::Arc<crate::mem::lease_pool::LeasePool>,
    reuse: Option<&TableStatistics>,
) -> Result<TableStatistics, SqlError> {
    let invalid = || {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "corrupt or unsupported table statistics in journal"
        )
    };
    let (count, value_bytes) = validate_table_statistics_payload(payload).ok_or_else(invalid)?;
    let reusable = reuse.filter(|image| {
        if image.columns.len() != count {
            return false;
        }
        let mut at = STATISTICS_HEADER;
        image.columns.iter().all(|column| {
            decode_statistics_column(payload, &mut at).is_some_and(|(decoded, distribution)| {
                decoded.statistics() == column.statistics()
                    && decoded.key() == column.key()
                    && distribution == image.columns.distribution_bytes(*column)
            })
        })
    });
    let columns = if let Some(image) = reusable {
        image.columns.clone()
    } else {
        let lease_error = |error| sql_err!(sqlstate::PROGRAM_LIMIT_EXCEEDED, "{}", error);
        let mut records = pool.lease(count).map_err(lease_error)?;
        let mut values = pool.lease::<u8>(value_bytes).map_err(lease_error)?;
        let mut at = STATISTICS_HEADER;
        for _ in 0..count {
            let (record, distribution) =
                decode_statistics_column(payload, &mut at).ok_or_else(invalid)?;
            let record = record.with_distribution(values.len(), distribution.len())?;
            values
                .extend_from_slice(distribution)
                .expect("validated distribution bytes were reserved");
            records
                .push_reserved(record)
                .expect("validated statistics count was reserved");
        }
        crate::storage::ColumnImages::new(records.freeze(), values.freeze())?
    };
    Ok(TableStatistics {
        valid: payload[1] == 1,
        rows: u64::from_le_bytes(payload[2..10].try_into().map_err(|_| invalid())?),
        average_row_width: u32::from_le_bytes(payload[10..14].try_into().map_err(|_| invalid())?),
        analyzed_generation: u64::from_le_bytes(payload[14..22].try_into().map_err(|_| invalid())?),
        pages: u64::from_le_bytes(payload[22..30].try_into().map_err(|_| invalid())?),
        all_visible_pages: u64::from_le_bytes(payload[30..38].try_into().map_err(|_| invalid())?),
        columns,
    })
}

fn decode_extended_statistics_data(payload: &[u8]) -> Option<ExtendedStatisticsData> {
    let mut at = EXTENDED_STATISTICS_MAGIC.len();
    if payload.get(..at)? != EXTENDED_STATISTICS_MAGIC {
        return None;
    }
    let take_bool = |at: &mut usize| {
        let value = match *payload.get(*at)? {
            0 => false,
            1 => true,
            _ => return None,
        };
        *at += 1;
        Some(value)
    };
    let take_u64 = |at: &mut usize| {
        let value = u64::from_le_bytes(payload.get(*at..*at + 8)?.try_into().ok()?);
        *at += 8;
        Some(value)
    };
    let take_u16 = |at: &mut usize| {
        let value = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
        *at += 2;
        Some(usize::from(value))
    };
    let mut data = ExtendedStatisticsData::EMPTY;
    data.valid = take_bool(&mut at)?;
    data.inherited = take_bool(&mut at)?;
    data.analyzed_generation = take_u64(&mut at)?;
    data.rows = take_u64(&mut at)?;
    data.ndistinct_built = take_bool(&mut at)?;
    if take_u16(&mut at)? != data.ndistinct.len() {
        return None;
    }
    if data.ndistinct_built {
        for value in &mut data.ndistinct {
            *value = take_u64(&mut at)?;
        }
    }
    data.dependencies_built = take_bool(&mut at)?;
    if take_u16(&mut at)? != data.dependency_degree_bits.len() {
        return None;
    }
    if data.dependencies_built {
        for bits in &mut data.dependency_degree_bits {
            *bits = take_u64(&mut at)?;
            let degree = f64::from_bits(*bits);
            if !(0.0..=1.0).contains(&degree) {
                return None;
            }
        }
    }
    for (column, distribution) in data
        .expression_statistics
        .iter_mut()
        .zip(&mut data.expression_distributions)
    {
        let column_valid = take_bool(&mut at)?;
        let null_fraction = f32::from_bits(u32::from_le_bytes(
            payload.get(at..at + 4)?.try_into().ok()?,
        ));
        at += 4;
        let column_distinct = take_u64(&mut at)?;
        let distinct_fraction = f32::from_bits(u32::from_le_bytes(
            payload.get(at..at + 4)?.try_into().ok()?,
        ));
        at += 4;
        let average_width = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
        at += 4;
        *column = ColumnStatistics {
            valid: column_valid,
            null_fraction,
            distinct_values: column_distinct,
            distinct_fraction,
            average_width,
        };
        if !column.fractions_valid() {
            return None;
        }
        let length = take_u16(&mut at)?;
        let encoded = payload.get(at..at + length)?;
        at += length;
        if length != 0 {
            crate::storage::statistics::distribution::ColumnDistribution::parse(encoded)?;
        }
        *distribution = crate::storage::ExpressionDistribution::new(encoded)?;
    }
    let n_mcv = take_u16(&mut at)?;
    if n_mcv > crate::storage::MAX_EXTENDED_STATISTICS_MCV {
        return None;
    }
    for entry in &mut data.mcv[..n_mcv] {
        let count = take_u64(&mut at)?;
        let base_frequency_bits = take_u64(&mut at)?;
        let base_frequency = f64::from_bits(base_frequency_bits);
        if !(0.0..=1.0).contains(&base_frequency) {
            return None;
        }
        let length = take_u16(&mut at)?;
        let value = core::str::from_utf8(payload.get(at..at + length)?).ok()?;
        at += length;
        let values = StackStr::from_str(value);
        if values.is_truncated() {
            return None;
        }
        *entry = ExtendedStatisticsMcv {
            count,
            base_frequency_bits,
            values,
        };
    }
    data.n_mcv = n_mcv as u16;
    (at == payload.len()).then_some(data)
}

fn decode_subscription_behavior(
    payload: &[u8],
    at: &mut usize,
) -> Option<crate::storage::SubscriptionBehavior> {
    let boolean = |value| match value {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    let behavior = crate::storage::SubscriptionBehavior {
        binary: boolean(*payload.get(*at)?)?,
        streaming: crate::storage::SubscriptionStreaming::from_code(*payload.get(*at + 1)?)?,
        synchronous_commit: crate::storage::SubscriptionSynchronousCommit::from_code(
            *payload.get(*at + 2)?,
        )?,
        two_phase: boolean(*payload.get(*at + 3)?)?,
        disable_on_error: boolean(*payload.get(*at + 4)?)?,
        password_required: boolean(*payload.get(*at + 5)?)?,
        run_as_owner: boolean(*payload.get(*at + 6)?)?,
        origin: crate::storage::SubscriptionOrigin::from_code(*payload.get(*at + 7)?)?,
        failover: boolean(*payload.get(*at + 8)?)?,
        skip_lsn: match *payload.get(*at + 9)? {
            0 => None,
            1 => Some(u64::from_le_bytes(
                payload.get(*at + 10..*at + 18)?.try_into().ok()?,
            )),
            _ => return None,
        },
    };
    *at += 18;
    Some(behavior)
}

/// An index's journaled definition, without a parent slot, and its parent
/// index's creation stamp.
fn decode_index_definition(
    payload: &[u8],
    at: &mut usize,
) -> Option<(crate::storage::IndexMutableDefinition, Option<u64>)> {
    let tablespace = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
    *at += 2;
    let mut statistics = [-1; MAX_INDEX_COLS];
    for statistic in &mut statistics {
        *statistic = i16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
        *at += 2;
        if !(-1..=10_000).contains(statistic) {
            return None;
        }
    }
    let parent = u32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
    *at += 4;
    let kind = crate::storage::IndexKind::from_code(*payload.get(*at)?)?;
    *at += 1;
    let clustered = match *payload.get(*at)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    *at += 1;
    let replica_identity = match *payload.get(*at)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    *at += 1;
    let immediate = match *payload.get(*at)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    *at += 1;
    let (options, read) = crate::storage::IndexStorageOptions::decode(payload.get(*at..)?)?;
    *at += read;
    if (clustered || replica_identity) && !matches!(kind, crate::storage::IndexKind::Ordinary) {
        return None;
    }
    Some((
        crate::storage::IndexMutableDefinition {
            tablespace,
            options,
            statistics,
            parent: None,
            kind,
            clustered,
            replica_identity,
            immediate,
        },
        (parent != 0).then_some(u64::from(parent)),
    ))
}

fn decode_tablespace_options(
    payload: &[u8],
    at: &mut usize,
) -> Option<crate::storage::TablespaceOptions> {
    let cost = |raw| {
        if raw == u64::MAX {
            Some(None)
        } else {
            crate::sql::ast::TablespaceCost::from_bits(raw).map(Some)
        }
    };
    let concurrency = |raw| (raw != i32::MIN).then_some(raw);
    let random_page_cost_bits = u64::from_le_bytes(payload.get(*at..*at + 8)?.try_into().ok()?);
    *at += 8;
    let seq_page_cost_bits = u64::from_le_bytes(payload.get(*at..*at + 8)?.try_into().ok()?);
    *at += 8;
    let effective_io_concurrency = i32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
    *at += 4;
    let maintenance_io_concurrency =
        i32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
    *at += 4;
    Some(crate::storage::TablespaceOptions {
        random_page_cost: cost(random_page_cost_bits)?,
        seq_page_cost: cost(seq_page_cost_bits)?,
        effective_io_concurrency: concurrency(effective_io_concurrency),
        maintenance_io_concurrency: concurrency(maintenance_io_concurrency),
    })
}

fn decode_database_definition(
    payload: &[u8],
    at: &mut usize,
) -> Option<crate::storage::DatabaseDefinition> {
    let name_len = usize::from(*payload.get(*at)?);
    *at += 1;
    let name = core::str::from_utf8(payload.get(*at..*at + name_len)?).ok()?;
    *at += name_len;
    let encoding = crate::storage::DatabaseEncoding::from_code(*payload.get(*at)?)?;
    *at += 1;
    let locale_provider = crate::storage::DatabaseLocaleProvider::from_code(*payload.get(*at)?)?;
    *at += 1;
    let short = |at: &mut usize| -> Option<&str> {
        let len = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?) as usize;
        *at += 2;
        let value = core::str::from_utf8(payload.get(*at..*at + len)?).ok()?;
        *at += len;
        Some(value)
    };
    let collate = short(at)?;
    let ctype = short(at)?;
    let locale = short(at)?;
    let collation_version = short(at)?;
    let flags = *payload.get(*at)?;
    *at += 1;
    if flags & !7 != 0 {
        return None;
    }
    let connection_limit = i32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
    *at += 4;
    let tablespace = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
    *at += 2;
    let collate = crate::util::StackStr::from_str(collate);
    let ctype = crate::util::StackStr::from_str(ctype);
    let locale = crate::util::StackStr::from_str(locale);
    let collation_version = crate::util::StackStr::from_str(collation_version);
    if collate.is_truncated()
        || ctype.is_truncated()
        || locale.is_truncated()
        || collation_version.is_truncated()
        || connection_limit < -1
    {
        return None;
    }
    Some(crate::storage::DatabaseDefinition {
        name: crate::storage::SqlName::parse(name).ok()?,
        encoding,
        locale_provider,
        collate,
        ctype,
        locale,
        collation_version,
        allow_connections: flags & 1 != 0,
        connection_limit,
        is_template: flags & 2 != 0,
        tablespace,
    })
}

fn decode_catalog_name<'a>(payload: &'a [u8], at: &mut usize) -> Option<&'a str> {
    let length = usize::from(*payload.get(*at)?);
    *at += 1;
    let value = core::str::from_utf8(payload.get(*at..*at + length)?).ok()?;
    *at += length;
    Some(value)
}

fn decode_routine_result(payload: &[u8], at: &mut usize) -> Option<crate::storage::RoutineResult> {
    let ctype = ColType::from_code(*payload.get(*at)?)?;
    *at += 1;
    let user_type = match *payload.get(*at)? {
        0 => {
            *at += 1;
            None
        }
        1 => {
            *at += 1;
            Some(
                crate::storage::UserTypeName::from_storage(
                    SqlName::parse(decode_catalog_name(payload, at)?).ok()?,
                    decode_catalog_name(payload, at)?,
                )
                .ok()?,
            )
        }
        _ => return None,
    };
    Some(crate::storage::RoutineResult { ctype, user_type })
}

fn decode_operator_signature(
    payload: &[u8],
    at: &mut usize,
) -> Option<crate::storage::OperatorSignature> {
    let flags = *payload.get(*at)?;
    *at += 1;
    if flags & !3 != 0 || flags == 0 {
        return None;
    }
    let left = if flags & 1 != 0 {
        Some(decode_routine_result(payload, at)?)
    } else {
        None
    };
    let right = if flags & 2 != 0 {
        Some(decode_routine_result(payload, at)?)
    } else {
        None
    };
    Some(crate::storage::OperatorSignature { left, right })
}

fn decode_foreign_options(
    payload: &[u8],
    at: &mut usize,
) -> Option<crate::storage::foreign::ForeignOptions> {
    let count = *payload.get(*at)? as usize;
    *at += 1;
    if count > crate::storage::foreign::MAX_FOREIGN_OPTIONS {
        return None;
    }
    let mut options = crate::storage::foreign::ForeignOptions::EMPTY;
    for _ in 0..count {
        let name_len = *payload.get(*at)? as usize;
        *at += 1;
        let name = core::str::from_utf8(payload.get(*at..*at + name_len)?).ok()?;
        *at += name_len;
        let value_len = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?) as usize;
        *at += 2;
        let value = core::str::from_utf8(payload.get(*at..*at + value_len)?).ok()?;
        *at += value_len;
        options.restore_option(name, value).ok()?;
    }
    Some(options)
}

fn decode_optional_foreign_value(
    payload: &[u8],
    at: &mut usize,
) -> Option<Option<StackStr<{ crate::storage::foreign::FOREIGN_OPTION_VALUE_MAX }>>> {
    match *payload.get(*at)? {
        0 => {
            *at += 1;
            Some(None)
        }
        1 => {
            *at += 1;
            let len = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?) as usize;
            *at += 2;
            let value = core::str::from_utf8(payload.get(*at..*at + len)?).ok()?;
            *at += len;
            let value = StackStr::from_str(value);
            (!value.is_truncated()).then_some(Some(value))
        }
        _ => None,
    }
}

/// Keep branch-local fixed scratch out of the shared dispatch frame. Debug
/// builds otherwise reserve every variant's temporaries in one worker frame.
#[inline(never)]
fn decode_large_op<'a>(decode: impl FnOnce() -> Option<WalOp<'a>>) -> Option<WalOp<'a>> {
    decode()
}

fn bounded_wal_text<const N: usize>(source: &str) -> Option<StackStr<N>> {
    let text = StackStr::from_str(source);
    (!text.is_truncated()).then_some(text)
}

fn stored_boolean(code: u8) -> Option<bool> {
    match code {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn decode_op(kind: u8, payload: &[u8]) -> Option<WalOp<'_>> {
    decode_op_inner(kind, payload, WalDecodeOutput::NONE)
}

pub(crate) fn decode_table_payload(
    payload: &[u8],
) -> Option<(crate::storage::CatalogPosition, TableDefBuilder, &[u8])> {
    let mut definition = None;
    decode_op_inner(
        KIND_CREATE,
        payload,
        WalDecodeOutput {
            table: Some(&mut definition),
            ..WalDecodeOutput::NONE
        },
    )?;
    definition
}

pub(crate) fn decode_domain_payload(
    payload: &[u8],
) -> Option<(u16, crate::storage::DomainDef, &[u8])> {
    let mut definition = None;
    decode_op_inner(
        KIND_CREATE_DOMAIN,
        payload,
        WalDecodeOutput {
            domain: Some(&mut definition),
            ..WalDecodeOutput::NONE
        },
    )?;
    let (definition, inputs) = definition?;
    Some((
        u16::from_le_bytes(payload.get(..2)?.try_into().ok()?),
        definition,
        inputs,
    ))
}

#[inline(never)]
pub(crate) fn decode_routine_payload(
    payload: &[u8],
    wide_results: bool,
) -> Option<(
    crate::storage::CatalogPosition,
    crate::storage::RoutineDef,
    WalStoredQueryDependencies<'_>,
)> {
    let mut decoded = None;
    decode_op_inner(
        if wide_results {
            KIND_CREATE_ROUTINE_V2
        } else {
            KIND_CREATE_ROUTINE
        },
        payload,
        WalDecodeOutput {
            routine: Some(&mut decoded),
            ..WalDecodeOutput::NONE
        },
    )?;
    decoded
}

#[inline(never)]
pub(crate) fn decode_composite_payload(
    payload: &[u8],
    wide_fields: bool,
) -> Option<(u16, crate::storage::CompositeDef)> {
    let mut decoded = None;
    decode_op_inner(
        if wide_fields {
            KIND_CREATE_COMPOSITE_V2
        } else {
            KIND_CREATE_COMPOSITE
        },
        payload,
        WalDecodeOutput {
            composite: Some(&mut decoded),
            ..WalDecodeOutput::NONE
        },
    )?;
    decoded
}

#[inline(never)]
pub(crate) fn decode_foreign_table_payload(
    payload: &[u8],
) -> Option<(
    u16,
    u64,
    Option<crate::storage::foreign::ForeignTableDefinition>,
)> {
    let mut decoded = None;
    decode_op_inner(
        KIND_SET_FOREIGN_TABLE,
        payload,
        WalDecodeOutput {
            foreign_table: Some(&mut decoded),
            ..WalDecodeOutput::NONE
        },
    )?;
    decoded
}

#[inline(never)]
pub(crate) fn decode_operator_family_payload(
    payload: &[u8],
) -> Option<(
    crate::storage::CatalogPosition,
    crate::storage::OperatorFamilyDefinition,
)> {
    let mut decoded = None;
    decode_op_inner(
        KIND_SET_OPERATOR_FAMILY,
        payload,
        WalDecodeOutput {
            operator_family: Some(&mut decoded),
            ..WalDecodeOutput::NONE
        },
    )?;
    decoded
}

#[inline(never)]
pub(crate) fn decode_operator_class_payload(
    payload: &[u8],
) -> Option<(
    crate::storage::CatalogPosition,
    crate::storage::OperatorClassDefinition,
)> {
    let mut decoded = None;
    decode_op_inner(
        KIND_SET_OPERATOR_CLASS,
        payload,
        WalDecodeOutput {
            operator_class: Some(&mut decoded),
            ..WalDecodeOutput::NONE
        },
    )?;
    decoded
}

struct WalDecodeOutput<'output, 'payload> {
    table: Option<
        &'output mut Option<(
            crate::storage::CatalogPosition,
            TableDefBuilder,
            &'payload [u8],
        )>,
    >,
    domain: Option<&'output mut Option<(crate::storage::DomainDef, &'payload [u8])>>,
    routine: Option<
        &'output mut Option<(
            crate::storage::CatalogPosition,
            crate::storage::RoutineDef,
            WalStoredQueryDependencies<'payload>,
        )>,
    >,
    composite: Option<&'output mut Option<(u16, crate::storage::CompositeDef)>>,
    foreign_table: Option<
        &'output mut Option<(
            u16,
            u64,
            Option<crate::storage::foreign::ForeignTableDefinition>,
        )>,
    >,
    operator_family: Option<
        &'output mut Option<(
            crate::storage::CatalogPosition,
            crate::storage::OperatorFamilyDefinition,
        )>,
    >,
    operator_class: Option<
        &'output mut Option<(
            crate::storage::CatalogPosition,
            crate::storage::OperatorClassDefinition,
        )>,
    >,
}

impl WalDecodeOutput<'_, '_> {
    const NONE: Self = Self {
        table: None,
        domain: None,
        routine: None,
        composite: None,
        foreign_table: None,
        operator_family: None,
        operator_class: None,
    };
}

fn take_catalog_position(
    payload: &[u8],
    at: &mut usize,
) -> Option<crate::storage::CatalogPosition> {
    let end = at.checked_add(crate::storage::CatalogPosition::ENCODED_BYTES)?;
    let position = crate::storage::CatalogPosition::decode(payload.get(*at..end)?)?;
    *at = end;
    Some(position)
}

fn decode_op_inner<'a>(
    kind: u8,
    payload: &'a [u8],
    output: WalDecodeOutput<'_, 'a>,
) -> Option<WalOp<'a>> {
    let WalDecodeOutput {
        table: decoded_table,
        domain: decoded_domain,
        routine: decoded_routine,
        composite: decoded_composite,
        foreign_table: decoded_foreign_table,
        operator_family: decoded_operator_family,
        operator_class: decoded_operator_class,
    } = output;
    let mut at = 0usize;
    let take_name = |at: &mut usize| -> Option<&str> {
        let len = *payload.get(*at)? as usize;
        *at += 1;
        let raw = payload.get(*at..*at + len)?;
        *at += len;
        core::str::from_utf8(raw).ok()
    };
    let take_view_options = |at: &mut usize| -> Option<crate::storage::ViewOptions> {
        let end = *at + crate::storage::ViewOptions::ENCODED_BYTES;
        let options = crate::storage::ViewOptions::decode(payload.get(*at..end)?.try_into().ok()?)?;
        *at = end;
        Some(options)
    };
    match kind {
        KIND_DATABASE_SCOPE => decode_large_op(|| {
            let oid = i32::from_le_bytes(payload.get(..4)?.try_into().ok()?);
            at = 4;
            (at == payload.len()).then_some(WalOp::DatabaseScope { oid })
        }),
        KIND_CREATE_LARGE_OBJECT => decode_large_op(|| {
            let oid = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?);
            let created_at = u64::from_le_bytes(payload.get(4..12)?.try_into().ok()?);
            let allocated = match *payload.get(12)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at = 13;
            (oid != 0 && at == payload.len()).then_some(WalOp::CreateLargeObject {
                oid,
                created_at,
                allocated,
            })
        }),
        KIND_DROP_LARGE_OBJECT => decode_large_op(|| {
            let oid = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?);
            at = 4;
            (oid != 0 && at == payload.len()).then_some(WalOp::DropLargeObject { oid })
        }),
        KIND_SET_FOREIGN_DATA_WRAPPER_V2 => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let definition = match *payload.get(at)? {
                0 => {
                    at += 1;
                    None
                }
                1 => {
                    at += 1;
                    let name = SqlName::parse(take_name(&mut at)?).ok()?;
                    let handler = crate::storage::foreign::ForeignDataHandler::from_routine_oid(
                        i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?),
                    )?;
                    at += 4;
                    let validator =
                        crate::storage::foreign::ForeignDataValidator::from_routine_oid(
                            i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?),
                        )?;
                    at += 4;
                    Some(crate::storage::foreign::ForeignDataWrapperDefinition {
                        name,
                        handler,
                        validator,
                        options: decode_foreign_options(payload, &mut at)?,
                    })
                }
                _ => return None,
            };
            (at == payload.len()).then_some(WalOp::SetForeignDataWrapper {
                slot,
                created_at,
                owner,
                definition,
            })
        }),
        KIND_SET_FOREIGN_SERVER => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let definition = match *payload.get(at)? {
                0 => {
                    at += 1;
                    None
                }
                1 => {
                    at += 1;
                    let name = SqlName::parse(take_name(&mut at)?).ok()?;
                    let wrapper = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                    at += 2;
                    Some(crate::storage::foreign::ForeignServerDefinition {
                        name,
                        wrapper,
                        server_type: decode_optional_foreign_value(payload, &mut at)?,
                        version: decode_optional_foreign_value(payload, &mut at)?,
                        options: decode_foreign_options(payload, &mut at)?,
                    })
                }
                _ => return None,
            };
            (at == payload.len()).then_some(WalOp::SetForeignServer {
                slot,
                created_at,
                owner,
                definition,
            })
        }),
        KIND_SET_USER_MAPPING => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let definition = match *payload.get(at)? {
                0 => {
                    at += 1;
                    None
                }
                1 => {
                    at += 1;
                    let server = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                    at += 2;
                    let user = match *payload.get(at)? {
                        0 => crate::storage::foreign::ForeignMappingUser::Public,
                        1 => {
                            let role =
                                u16::from_le_bytes(payload.get(at + 1..at + 3)?.try_into().ok()?);
                            crate::storage::foreign::ForeignMappingUser::Role(role)
                        }
                        _ => return None,
                    };
                    at += 3;
                    Some(crate::storage::foreign::UserMappingDefinition {
                        server,
                        user,
                        options: decode_foreign_options(payload, &mut at)?,
                    })
                }
                _ => return None,
            };
            (at == payload.len()).then_some(WalOp::SetUserMapping {
                slot,
                created_at,
                definition,
            })
        }),
        KIND_SET_FOREIGN_TABLE => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let definition = match *payload.get(at)? {
                0 => {
                    at += 1;
                    None
                }
                1 => {
                    at += 1;
                    let table = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                    at += 2;
                    let server = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                    at += 2;
                    let options = decode_foreign_options(payload, &mut at)?;
                    let count = *payload.get(at)? as usize;
                    at += 1;
                    if count > crate::storage::foreign::MAX_FOREIGN_COLUMN_OPTIONS {
                        return None;
                    }
                    let mut column_options = crate::storage::foreign::ForeignColumnOptions::EMPTY;
                    for _ in 0..count {
                        let column = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                        at += 2;
                        let one = decode_foreign_options(payload, &mut at)?;
                        if one.entries().len() != 1 {
                            return None;
                        }
                        column_options.append(column, one).ok()?;
                    }
                    Some(crate::storage::foreign::ForeignTableDefinition {
                        table,
                        server,
                        options,
                        column_options,
                    })
                }
                _ => return None,
            };
            if at != payload.len() {
                return None;
            }
            if let Some(output) = decoded_foreign_table {
                *output = Some((slot, created_at, definition));
            }
            Some(WalOp::RestoreForeignTable(payload))
        }),
        KIND_CREATE | KIND_CREATE_TYPED => decode_large_op(|| {
            let table_version = payload.get(at).copied()?;
            if table_version != TABLE_DEF_PAYLOAD_VERSION {
                return None;
            }
            at += 1;
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let n_cols = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
            at += 2;
            if n_cols > MAX_RELATION_COLUMNS {
                return None;
            }
            let has_toast = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let table_kind = match *payload.get(at)? {
                0 => crate::storage::TableKind::Local,
                1 => crate::storage::TableKind::Foreign,
                _ => return None,
            };
            at += 1;
            let persistence = crate::storage::RelationPersistence::from_code(*payload.get(at)?)?;
            at += 1;
            let on_commit = match *payload.get(at)? {
                0 => crate::storage::OnCommitAction::PreserveRows,
                1 => crate::storage::OnCommitAction::DeleteRows,
                2 => crate::storage::OnCommitAction::Drop,
                _ => return None,
            };
            at += 1;
            let tablespace = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let access_method = match *payload.get(at)? {
                0 => {
                    at += 1;
                    crate::storage::TableAccessMethod::Heap
                }
                1 => {
                    at += 1;
                    let access_method = crate::storage::TableAccessMethod::Catalog(
                        crate::storage::AccessMethodOid::parse(i32::from_le_bytes(
                            payload.get(at..at + 4)?.try_into().ok()?,
                        ))?,
                    );
                    at += 4;
                    access_method
                }
                2 => {
                    at += 1;
                    crate::storage::TableAccessMethod::Unspecified
                }
                _ => return None,
            };
            let attributes = crate::storage::column_attributes::ColumnAttributes::<
                crate::storage::InlineDefinition,
            >::decode(payload, &mut at)?;
            if !attributes.validate(n_cols) {
                return None;
            }
            let mut def = TableDefBuilder {
                name: SqlName::parse(name).ok()?,
                columns: [ColumnMeta::EMPTY; MAX_COLUMNS],
                n_columns: n_cols,
                attributes,
                has_toast,
                kind: table_kind,
                persistence,
                on_commit,
                tablespace,
                access_method,
                ..TableDefBuilder::empty()
            };
            for i in 0..n_cols {
                let col_name = take_name(&mut at)?;
                let meta = payload.get(at..at + 2)?;
                at += 2;
                let not_null = crate::storage::NotNullOrigin::from_code(*payload.get(at)?)?;
                at += 1;
                let column_flags = *payload.get(at)?;
                if column_flags & !7 != 0 {
                    return None;
                }
                let not_null_inheritable = column_flags & 1 != 0;
                let local = column_flags & 2 != 0;
                let not_null_validated = column_flags & 4 == 0;
                // Only a NOT NULL constraint can be NOT VALID.
                if !not_null_validated && !not_null.is_required() {
                    return None;
                }
                at += 1;
                let generation = match *payload.get(at)? {
                    0 => None,
                    code => Some(crate::storage::Generation::from_code(code)?),
                };
                at += 1;
                if generation.is_some() != (meta[1] & 16 != 0) {
                    return None;
                }
                let name = take_name(&mut at)?;
                let not_null_name = if name.is_empty() {
                    None
                } else {
                    Some(SqlName::parse(name).ok()?)
                };
                if not_null.is_required() != not_null_name.is_some() {
                    return None;
                }
                let type_mod = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().unwrap());
                at += 4;
                let default_value = decode_default(payload, &mut at)?;
                let de_len =
                    u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
                at += 2;
                let default_expr = if de_len > 0 {
                    let s = core::str::from_utf8(payload.get(at..at + de_len)?).ok()?;
                    at += de_len;
                    Some(bounded_wal_text(s)?)
                } else {
                    None
                };
                let statistics_target =
                    i16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                let option_flags = *payload.get(at)?;
                at += 1;
                if option_flags & !3 != 0 {
                    return None;
                }
                let n_distinct_bits = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                let n_distinct_inherited_bits =
                    u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                let statistics_options = crate::sql::ast::ColumnStatisticsOptions::decode(
                    option_flags,
                    n_distinct_bits,
                    n_distinct_inherited_bits,
                )?;
                let storage = crate::sql::ast::ColumnStorage::from_code(*payload.get(at)?)?;
                let compression =
                    crate::sql::ast::ColumnCompression::from_code(*payload.get(at + 1)?)?;
                at += 2;
                // Bit 7 set means a durable user-type identity follows.
                let user_type = if meta[1] & 128 != 0 {
                    let name = take_name(&mut at)?;
                    let schema = if payload.get(at).copied() == Some(u8::MAX) {
                        at += 1;
                        SqlName::parse(take_name(&mut at)?).ok()?
                    } else {
                        return None;
                    };
                    Some(crate::storage::UserTypeName::from_storage(schema, name).ok()?)
                } else {
                    None
                };
                let default = ColumnDefault::from_parts(default_value, default_expr, generation)?;
                def.not_null_names[i] = not_null_name;
                def.columns[i] = ColumnMeta {
                    name: SqlName::parse(col_name).ok()?,
                    ctype: ColType::from_code(meta[0])?,
                    type_mod,
                    collation: crate::sql::ast::Collation::None,
                    storage,
                    compression,
                    not_null,
                    not_null_inheritable,
                    not_null_validated,
                    unique: meta[1] & 2 != 0,
                    primary: meta[1] & 4 != 0,
                    auto_increment: meta[1] & 8 != 0,
                    default,
                    is_identity: meta[1] & 32 != 0,
                    identity_always: meta[1] & 64 != 0,
                    user_type,
                    statistics_target,
                    statistics_options,
                    local,
                };
            }
            // Multi-column UNIQUE/PRIMARY KEY constraints.
            let n_uniques = *payload.get(at)? as usize;
            at += 1;
            if n_uniques > crate::storage::MAX_UNIQUES {
                return None;
            }
            def.n_uniques = n_uniques;
            for u in 0..n_uniques {
                let uname = take_name(&mut at)?;
                let meta = payload.get(at..at + 4)?;
                at += 4;
                let n = meta[1] as usize;
                if n == 0 || n > MAX_INDEX_COLS {
                    return None;
                }
                let mut uk = UniqueKey::EMPTY;
                uk.name = SqlName::parse(uname).ok()?;
                uk.kind = crate::storage::UniqueKeyKind::from_code(meta[0])?;
                uk.timing = crate::storage::ConstraintTiming::from_code(meta[2])?;
                uk.recheck = crate::storage::recheck_trigger_mode(uk.timing, meta[3])?;
                uk.n_cols = n;
                for position in 0..n {
                    let column = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap());
                    at += 2;
                    if usize::from(column) >= def.n_columns
                        || uk.columns[..position].contains(&column)
                    {
                        return None;
                    }
                    uk.columns[position] = column;
                }
                def.uniques[u] = uk;
            }
            // CHECK constraints.
            let n_checks = *payload.get(at)? as usize;
            at += 1;
            if n_checks > crate::storage::MAX_CHECKS {
                return None;
            }
            def.n_checks = n_checks;
            for slot in &mut def.checks[..n_checks] {
                let constraint_name = take_name(&mut at)?;
                let validation =
                    crate::storage::ConstraintValidation::from_code(*payload.get(at)?)?;
                let (no_inherit, local) =
                    CheckConstraint::from_inheritance_code(*payload.get(at + 1)?)?;
                at += 2;
                let elen =
                    u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
                at += 2;
                let raw = payload.get(at..at + elen)?;
                at += elen;
                let text = core::str::from_utf8(raw).ok()?;
                let mut check = CheckConstraint::EMPTY;
                check.name = SqlName::parse(constraint_name).ok()?;
                check.validation = validation;
                check.no_inherit = no_inherit;
                check.local = local;
                core::fmt::Write::write_str(&mut check.expression, text).ok()?;
                if check.expression.is_truncated() {
                    return None;
                }
                *slot = check;
            }
            // FOREIGN KEY constraints.
            let n_fkeys = *payload.get(at)? as usize;
            at += 1;
            if n_fkeys > crate::storage::MAX_FKEYS {
                return None;
            }
            def.n_fkeys = n_fkeys;
            for slot in &mut def.fkeys[..n_fkeys] {
                let fname = take_name(&mut at)?;
                let nc = *payload.get(at)? as usize;
                at += 1;
                if nc > MAX_INDEX_COLS {
                    return None;
                }
                let mut fk = ForeignKey::EMPTY;
                fk.name = SqlName::parse(fname).ok()?;
                fk.n_cols = nc;
                for c in fk.columns.iter_mut().take(nc) {
                    *c = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap());
                    at += 2;
                }
                let parent_name = take_name(&mut at)?;
                fk.parent = SqlName::parse(parent_name).ok()?;
                let np = *payload.get(at)? as usize;
                at += 1;
                if np > MAX_INDEX_COLS {
                    return None;
                }
                fk.n_parent_cols = np;
                for c in fk.parent_cols.iter_mut().take(np) {
                    *c = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap());
                    at += 2;
                }
                let acts = payload.get(at..at + 8)?;
                at += 8;
                fk.on_delete = FkAction::from_code(acts[0])?;
                fk.on_update = FkAction::from_code(acts[1])?;
                fk.timing = crate::storage::ConstraintTiming::from_code(acts[2])?;
                fk.validation = crate::storage::ConstraintValidation::from_code(acts[3])?;
                for (mode, &code) in fk.trigger_enabled.iter_mut().zip(&acts[4..]) {
                    *mode = crate::storage::TriggerEnabled::from_code(code)?;
                }
                let n_set = *payload.get(at)? as usize;
                at += 1;
                if n_set > nc {
                    return None;
                }
                fk.n_delete_set_cols = n_set;
                for c in fk.delete_set_cols.iter_mut().take(n_set) {
                    *c = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap());
                    at += 2;
                }
                let referenced = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                fk.referenced_index = crate::storage::ReferencedIndex::Index(
                    crate::storage::RelationIdentity::parse(u64::from(referenced))?,
                );
                let mut stamps = [None; 3];
                for stamp in &mut stamps {
                    let bytes: [u8; 4] = payload.get(at..at + 4)?.try_into().ok()?;
                    at += 4;
                    if bytes != [0; 4] {
                        *stamp = Some(crate::storage::ConstraintIdentity::from_le_bytes(bytes)?);
                    }
                }
                [fk.inherited_from, fk.action_triggers, fk.check_triggers] = stamps;
                if !fk.trigger_stamps_consistent() {
                    return None;
                }
                *slot = fk;
            }
            let n_exclusions = *payload.get(at)? as usize;
            at += 1;
            if n_exclusions > crate::storage::MAX_EXCLUSIONS {
                return None;
            }
            def.n_exclusions = n_exclusions;
            for slot in &mut def.exclusions[..n_exclusions] {
                let mut exclusion = crate::storage::ExclusionConstraint::EMPTY;
                exclusion.name = SqlName::parse(take_name(&mut at)?).ok()?;
                let meta = payload.get(at..at + 4)?;
                at += 4;
                let n_cols = meta[0] as usize;
                if n_cols == 0 || n_cols > MAX_INDEX_COLS {
                    return None;
                }
                exclusion.timing = crate::storage::ConstraintTiming::from_code(meta[1])?;
                exclusion.method = crate::sql::ast::IndexAccessMethod::from_code(meta[2])?;
                exclusion.recheck =
                    crate::storage::recheck_trigger_mode(exclusion.timing, meta[3])?;
                for _ in 0..n_cols {
                    let tag = *payload.get(at)?;
                    at += 1;
                    let element = match tag {
                        0 => {
                            let column =
                                u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                            at += 2;
                            crate::storage::ExclusionElement::Column(column)
                        }
                        1 => {
                            let len = usize::from(u16::from_le_bytes(
                                payload.get(at..at + 2)?.try_into().ok()?,
                            ));
                            at += 2;
                            let text = core::str::from_utf8(payload.get(at..at + len)?).ok()?;
                            at += len;
                            crate::storage::ExclusionElement::Expression(text)
                        }
                        _ => return None,
                    };
                    let operator = crate::storage::ExclusionOperator::from_stored(
                        i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?),
                    )?;
                    at += 4;
                    let options = decode_exclusion_key_options(
                        payload
                            .get(at..at + EXCLUSION_KEY_OPTIONS_BYTES)?
                            .try_into()
                            .ok()?,
                    )?;
                    at += EXCLUSION_KEY_OPTIONS_BYTES;
                    exclusion.push(element, operator, options).ok()?;
                }
                let predicate_len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                if predicate_len != u16::MAX {
                    let predicate_len = predicate_len as usize;
                    let source = core::str::from_utf8(payload.get(at..at + predicate_len)?).ok()?;
                    at += predicate_len;
                    let predicate = crate::util::StackStr::from_str(source);
                    if predicate.is_truncated() {
                        return None;
                    }
                    exclusion.predicate = Some(predicate);
                }
                *slot = exclusion;
            }
            def.schema = SqlName::parse(take_name(&mut at)?).ok()?;
            for f in 0..def.n_fkeys {
                def.fkeys[f].parent_schema = SqlName::parse(take_name(&mut at)?).ok()?;
            }
            for column in &mut def.columns[..n_cols] {
                let code = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                column.collation = crate::sql::ast::Collation::from_code(code)?;
            }
            def.partition = decode_partition(payload, &mut at)?;
            let n_parents = *payload.get(at)? as usize;
            at += 1;
            if n_parents > crate::storage::MAX_TABLE_INHERITANCE_PARENTS {
                return None;
            }
            for _ in 0..n_parents {
                let parent = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                def.inheritance.append(usize::from(parent)).ok()?;
            }
            let membership_tag = *payload.get(at)?;
            at += 1;
            def.type_membership = match membership_tag {
                0 => crate::storage::TableTypeMembership::None,
                1 => {
                    let reference =
                        crate::storage::TypeReference::from_storage(take_name(&mut at)?).ok()?;
                    reference.composite_slot()?;
                    crate::storage::TableTypeMembership::Composite(reference)
                }
                _ => return None,
            };
            let (storage_options, used) =
                crate::storage::TableStorageOptions::decode(payload.get(at..)?)?;
            def.storage_options = storage_options;
            at += used;
            def.row_level_security = crate::storage::RowLevelSecurityState {
                enabled: match *payload.get(at)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                },
                forced: match *payload.get(at + 1)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                },
            };
            at += 2;
            def.replica_identity =
                crate::storage::ReplicaIdentityMode::from_code(*payload.get(at)?)?;
            at += 1;
            let mut stamps = [0u64; 2];
            for stamp in &mut stamps {
                *stamp = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
                at += 8;
            }
            def.key_index_marks = crate::storage::KeyIndexMarks::decode(stamps)?;
            let inline_keys = def
                .columns()
                .iter()
                .filter(|column| column.primary || column.unique)
                .count();
            for _ in 0..inline_keys {
                let attribute = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                let name = SqlName::parse(take_name(&mut at)?).ok()?;
                def.inline_key_names[def.n_inline_key_names] =
                    crate::storage::InlineKeyName { attribute, name };
                def.n_inline_key_names += 1;
            }
            crate::storage::Storage::validate_inline_key_names(&def).ok()?;
            let kept_names = usize::from(u16::from_le_bytes(
                payload.get(at..at + 2)?.try_into().ok()?,
            ));
            at += 2;
            if kept_names > crate::storage::MAX_INDEX_COLUMN_NAMES {
                return None;
            }
            for kept in &mut def.index_column_names[..kept_names] {
                let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
                at += 8;
                kept.index = crate::storage::RelationIdentity::parse(created_at)?;
                kept.attribute = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                kept.name = SqlName::parse(take_name(&mut at)?).ok()?;
            }
            def.n_index_column_names = kept_names;
            if !def.index_column_names_are_valid() {
                return None;
            }
            let clones = usize::from(u16::from_le_bytes(
                payload.get(at..at + 2)?.try_into().ok()?,
            ));
            at += 2;
            if clones > crate::storage::MAX_FKEY_CLONES {
                return None;
            }
            for clone in &mut def.fkey_clones[..clones] {
                let bytes =
                    payload.get(at..at + crate::storage::ConstraintIdentity::ENCODED_BYTES)?;
                at += crate::storage::ConstraintIdentity::ENCODED_BYTES;
                clone.foreign_key =
                    crate::storage::ConstraintIdentity::from_le_bytes(bytes.try_into().ok()?)?;
                clone.partition = crate::storage::CatalogPosition::decode(
                    payload.get(at..at + crate::storage::CatalogPosition::ENCODED_BYTES)?,
                )?;
                at += crate::storage::CatalogPosition::ENCODED_BYTES;
                clone.name = SqlName::parse(take_name(&mut at)?).ok()?;
            }
            def.n_fkey_clones = clones;
            // Stored names are authoritative during later column remapping.
            def.not_null_name_edits = crate::storage::ColumnSet::all(n_cols);
            for identity in def.table_index_identities_mut() {
                let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
                at += 8;
                *identity = Some(crate::storage::RelationIdentity::parse(created_at)?);
            }
            for identity in def.constraint_identities_mut() {
                let bytes =
                    payload.get(at..at + crate::storage::ConstraintIdentity::ENCODED_BYTES)?;
                at += crate::storage::ConstraintIdentity::ENCODED_BYTES;
                *identity = Some(crate::storage::ConstraintIdentity::from_le_bytes(
                    bytes.try_into().ok()?,
                )?);
            }
            crate::storage::validate_constraint_lifetimes(
                def.constraint_identities(),
                identity.created_at(),
            )
            .ok()?;
            if !def.fkey_clones_are_valid() {
                return None;
            }
            let dependencies = usize::from(*payload.get(at)?);
            at += 1;
            if dependencies > crate::storage::MAX_TABLE_EXPRESSION_DEPENDENCIES {
                return None;
            }
            for slot in &mut def.expression_dependencies[..dependencies] {
                *slot = decode_expression_dependency(payload, &mut at)
                    .filter(|entry| entry.owner.belongs_to_table())?;
            }
            def.n_expression_dependencies = dependencies;
            for (position, identity) in def.table_index_identities().enumerate() {
                if def
                    .table_index_identities()
                    .take(position)
                    .any(|earlier| earlier == identity)
                {
                    return None;
                }
            }
            let length = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?) as usize;
            at += 4;
            let inputs = payload.get(at..at.checked_add(length)?)?;
            at += length;
            if at != payload.len()
                || crate::storage::StoredTypeInputs::validate_encoded(inputs).is_err()
            {
                return None;
            }
            if decoded_table.is_none()
                && (kind == KIND_CREATE_TYPED) != table_needs_typed_journal(&def)
            {
                return None;
            }
            if let Some(output) = decoded_table {
                *output = Some((identity, def, inputs));
            }
            Some(if kind == KIND_CREATE_TYPED {
                WalOp::RestoreTypedTable(payload)
            } else {
                WalOp::RestoreTable(payload)
            })
        }),
        KIND_REWRITE_TABLE => decode_large_op(|| {
            let previous_schema = take_name(&mut at)?;
            let previous_name = take_name(&mut at)?;
            let tag = *payload.get(at)?;
            at += 1;
            let rows = match tag {
                0 => crate::storage::RowRewrite::Preserved,
                1 => crate::storage::RowRewrite::Rewritten {
                    kept_values: take_column_set(payload, &mut at)?,
                },
                _ => return None,
            };
            let mut column_mapping = [u16::MAX; MAX_COLUMNS];
            for target in &mut column_mapping {
                *target = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
            }
            (at == payload.len()).then_some(WalOp::BeginTableRewrite {
                previous_schema,
                previous_name,
                rows,
                column_mapping,
            })
        }),
        KIND_DROP => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropTable {
                identity,
                schema,
                name,
            })
        }),
        KIND_UPSERT | KIND_UPSERT_V2 => decode_large_op(|| {
            let table = take_name(&mut at)?;
            let rowid = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().unwrap());
            at += 8;
            let row_len = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().unwrap()) as usize;
            at += 4;
            let row = payload.get(at..at + row_len)?;
            at += row_len;
            let schema = take_name(&mut at)?;
            let is_update = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            let old_row = match *payload.get(at)? {
                0 => {
                    at += 1;
                    None
                }
                1 => {
                    at += 1;
                    let length =
                        u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?) as usize;
                    at += 4;
                    let old = payload.get(at..at + length)?;
                    at += length;
                    Some(old)
                }
                _ => return None,
            };
            let command_id = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            (at == payload.len()).then_some(WalOp::Upsert {
                schema,
                table,
                rowid,
                row,
                is_update,
                old_row,
                command_id,
            })
        }),
        KIND_DELETE => decode_large_op(|| {
            let table = take_name(&mut at)?;
            let rowid = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().unwrap());
            at += 8;
            let schema = take_name(&mut at)?;
            // Bit 0: the old image follows; bit 1: the deletion moved the
            // row to another partition.
            let flags = *payload.get(at)?;
            if flags > 3 {
                return None;
            }
            at += 1;
            let old_row = if flags & 1 == 1 {
                let length = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?) as usize;
                at += 4;
                let old = payload.get(at..at + length)?;
                at += length;
                Some(old)
            } else {
                None
            };
            let command_id = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            (at == payload.len()).then_some(WalOp::Delete {
                schema,
                table,
                rowid,
                old_row,
                command_id,
                moved_out: flags & 2 == 2,
            })
        }),
        KIND_TRUNCATE | KIND_TRUNCATE_WIDE => decode_large_op(|| {
            let count = if kind == KIND_TRUNCATE {
                let count = *payload.get(at)? as usize;
                at += 1;
                count
            } else {
                let count = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                at += 2;
                count
            };
            if count == 0 {
                return None;
            }
            let tables_start = at;
            for _ in 0..count {
                let _ = take_name(&mut at)?;
                let _ = take_name(&mut at)?;
            }
            let tables_end = at;
            let flags = *payload.get(at)?;
            at += 1;
            if flags & !3 != 0 {
                return None;
            }
            let command_id = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            (at == payload.len()).then_some(WalOp::Truncate {
                tables: &payload[tables_start..tables_end],
                table_count: count,
                cascade: flags & 1 != 0,
                restart_identity: flags & 2 != 0,
                command_id,
            })
        }),
        KIND_LOGICAL_MESSAGE => decode_large_op(|| {
            let transactional = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            let message_lsn = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let command_id = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let prefix_len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            let prefix = core::str::from_utf8(payload.get(at..at + prefix_len)?).ok()?;
            at += prefix_len;
            let content_len =
                u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?) as usize;
            at += 4;
            let content = payload.get(at..at + content_len)?;
            at += content_len;
            (at == payload.len()).then_some(WalOp::LogicalMessage {
                transactional,
                message_lsn,
                command_id,
                prefix,
                content,
            })
        }),
        KIND_CREATE_VIEW | KIND_SET_VIEW_COLUMNS => None,
        KIND_CREATE_VIEW_V2 | KIND_CREATE_VIEW_BOUND => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let return_rule = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let return_rule_created_at =
                u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let identity = crate::storage::ViewCatalogIdentity::new(
                slot,
                created_at,
                return_rule,
                return_rule_created_at,
            )?;
            let name = take_name(&mut at)?;
            let columns_start = at;
            let column_count =
                u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            if column_count > crate::storage::MAX_RELATION_COLUMNS {
                return None;
            }
            for _ in 0..column_count {
                take_name(&mut at)?;
                take_view_column_type(payload, &mut at)?;
                decode_view_column_default(payload, &mut at)?;
            }
            take_stored_type_inputs(payload, &mut at)?;
            let columns = WalViewColumns::Encoded(payload.get(columns_start..at)?);
            let sql_len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
            at += 2;
            let raw = payload.get(at..at + sql_len)?;
            at += sql_len;
            let sql = core::str::from_utf8(raw).ok()?;
            if (kind == KIND_CREATE_VIEW_BOUND) != crate::sql::enum_values::is_bound_query(sql) {
                return None;
            }
            let schema = take_name(&mut at)?;
            let path_len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            let raw = payload.get(at..at + path_len)?;
            at += path_len;
            let path = core::str::from_utf8(raw).ok()?;
            crate::sql::guc::validate_search_path(path).ok()?;
            let options = take_view_options(&mut at)?;
            let encoded = payload.get(at..)?;
            if !validate_stored_query_dependencies(encoded) {
                return None;
            }
            at = payload.len();
            let dependencies = WalStoredQueryDependencies::Encoded(encoded);
            (at == payload.len()).then_some(WalOp::CreateView {
                identity,
                schema,
                name,
                columns,
                sql,
                path,
                options,
                dependencies,
            })
        }),
        KIND_DROP_VIEW => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropView { schema, name })
        }),
        KIND_SET_VIEW_OPTIONS => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let options = take_view_options(&mut at)?;
            (at == payload.len()).then_some(WalOp::SetViewOptions {
                schema,
                name,
                options,
            })
        }),
        KIND_SET_VIEW_COLUMNS_V2 => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let columns_start = at;
            let count = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            if count > crate::storage::MAX_RELATION_COLUMNS {
                return None;
            }
            for _ in 0..count {
                take_name(&mut at)?;
                take_view_column_type(payload, &mut at)?;
                decode_view_column_default(payload, &mut at)?;
            }
            take_stored_type_inputs(payload, &mut at)?;
            let columns = WalViewColumns::Encoded(payload.get(columns_start..at)?);
            (at == payload.len()).then_some(WalOp::SetViewColumns {
                schema,
                name,
                columns,
            })
        }),
        KIND_RENAME_VIEW => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::RenameView {
                schema,
                name,
                new_name,
            })
        }),
        KIND_SET_RULE => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let target = TriggerTargetKind::from_code(*payload.get(at)?)?;
            at += 1;
            let table_schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let event = crate::storage::RewriteEvent::from_code(*payload.get(at)?)?;
            at += 1;
            let mode = crate::storage::RewriteMode::from_code(*payload.get(at)?)?;
            at += 1;
            let enabled = crate::storage::RuleEnabled::from_code(*payload.get(at)?)?;
            at += 1;
            let source_len = usize::from(u16::from_le_bytes(
                payload.get(at..at + 2)?.try_into().ok()?,
            ));
            at += 2;
            let source = core::str::from_utf8(payload.get(at..at + source_len)?).ok()?;
            at += source_len;
            let condition_start = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let condition_len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let valid_span = |span: crate::storage::RuleTextSpan| {
                let start = usize::from(span.start);
                let end = start.checked_add(usize::from(span.len));
                end.is_some_and(|end| {
                    end <= source.len()
                        && source.is_char_boundary(start)
                        && source.is_char_boundary(end)
                })
            };
            let condition = if condition_start == u16::MAX {
                if condition_len != 0 {
                    return None;
                }
                None
            } else {
                let span = crate::storage::RuleTextSpan {
                    start: condition_start,
                    len: condition_len,
                };
                valid_span(span).then_some(span)?.into()
            };
            let action_count = *payload.get(at)?;
            at += 1;
            if usize::from(action_count) > crate::storage::MAX_RULE_ACTIONS {
                return None;
            }
            let mut actions = [crate::storage::RuleTextSpan { start: 0, len: 0 };
                crate::storage::MAX_RULE_ACTIONS];
            for action in &mut actions[..usize::from(action_count)] {
                action.start = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                action.len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                if !valid_span(*action) {
                    return None;
                }
            }
            let returning_action = match *payload.get(at)? {
                u8::MAX => None,
                index if index < action_count => Some(index),
                _ => return None,
            };
            at += 1;
            let path_len = usize::from(u16::from_le_bytes(
                payload.get(at..at + 2)?.try_into().ok()?,
            ));
            at += 2;
            let path = core::str::from_utf8(payload.get(at..at + path_len)?).ok()?;
            crate::sql::guc::validate_search_path(path).ok()?;
            at += path_len;
            let encoded = payload.get(at..)?;
            if !validate_stored_query_dependencies(encoded) {
                return None;
            }
            let dependencies = WalStoredQueryDependencies::Encoded(encoded);
            Some(WalOp::SetRule {
                slot,
                created_at,
                target,
                table_schema,
                table,
                name,
                event,
                mode,
                enabled,
                source,
                condition,
                actions,
                action_count,
                returning_action,
                path,
                dependencies,
            })
        }),
        KIND_DROP_RULE => decode_large_op(|| {
            let target = TriggerTargetKind::from_code(*payload.get(at)?)?;
            at += 1;
            let table_schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropRule {
                target,
                table_schema,
                table,
                name,
            })
        }),
        KIND_CREATE_PUBLICATION_V2 => None,
        KIND_CREATE_PUBLICATION_V3 => decode_large_op(|| {
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            crate::storage::CatalogIdentity::parse(created_at)?;
            let name = take_name(&mut at)?;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let flags = *payload.get(at)?;
            at += 1;
            if flags & !0x7f != 0 {
                return None;
            }
            let count = *payload.get(at)? as usize;
            at += 1;
            let schema_count = *payload.get(at)? as usize;
            at += 1;
            if count > crate::storage::MAX_PUBLICATION_TABLES {
                return None;
            }
            if schema_count > crate::storage::MAX_PUBLICATION_SCHEMAS {
                return None;
            }
            let mut tables = [u16::MAX; crate::storage::MAX_PUBLICATION_TABLES];
            for table in &mut tables[..count] {
                *table = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
            }
            let mask_bytes = count * ColumnSet::ENCODED_BYTES;
            let encoded_masks = payload.get(at..at + mask_bytes)?;
            at += mask_bytes;
            let table_column_masks = WalColumnSets::Encoded {
                bytes: encoded_masks,
                wide: true,
            };
            let mut table_include_descendants = [false; crate::storage::MAX_PUBLICATION_TABLES];
            for descendants in &mut table_include_descendants[..count] {
                *descendants = match *payload.get(at)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
                at += 1;
            }
            let mut table_filter_sql = [StackStr::new(); crate::storage::MAX_PUBLICATION_TABLES];
            for filter in &mut table_filter_sql[..count] {
                let len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                at += 2;
                core::fmt::Write::write_str(
                    filter,
                    core::str::from_utf8(payload.get(at..at + len)?).ok()?,
                )
                .ok()?;
                if filter.is_truncated() {
                    return None;
                }
                at += len;
            }
            let mut schemas = [u8::MAX; crate::storage::MAX_PUBLICATION_SCHEMAS];
            schemas[..schema_count].copy_from_slice(payload.get(at..at + schema_count)?);
            at += schema_count;
            (at == payload.len()).then_some(WalOp::CreatePublication {
                created_at,
                name,
                owner,
                all_tables: flags & 1 != 0,
                tables,
                table_column_masks,
                table_include_descendants,
                table_filter_sql,
                table_count: count,
                schemas,
                schema_count,
                publish_insert: flags & 2 != 0,
                publish_update: flags & 4 != 0,
                publish_delete: flags & 8 != 0,
                publish_truncate: flags & 16 != 0,
                publish_via_partition_root: flags & 32 != 0,
                publish_generated_columns: if flags & 64 != 0 {
                    crate::storage::PublishGeneratedColumns::Stored
                } else {
                    crate::storage::PublishGeneratedColumns::None
                },
            })
        }),
        KIND_DROP_PUBLICATION => decode_large_op(|| {
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropPublication { name })
        }),
        KIND_ALTER_PUBLICATION_V2 | KIND_ALTER_PUBLICATION_V3 => decode_large_op(|| {
            let wide_columns = kind == KIND_ALTER_PUBLICATION_V3;
            let name = take_name(&mut at)?;
            let flags = *payload.get(at)?;
            at += 1;
            let count = *payload.get(at)? as usize;
            at += 1;
            let schema_count = *payload.get(at)? as usize;
            at += 1;
            if count > crate::storage::MAX_PUBLICATION_TABLES {
                return None;
            }
            if schema_count > crate::storage::MAX_PUBLICATION_SCHEMAS {
                return None;
            }
            let mut tables = [u16::MAX; crate::storage::MAX_PUBLICATION_TABLES];
            for table in &mut tables[..count] {
                *table = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
            }
            let mask_bytes = count
                * if wide_columns {
                    ColumnSet::ENCODED_BYTES
                } else {
                    core::mem::size_of::<u64>()
                };
            let encoded_masks = payload.get(at..at + mask_bytes)?;
            at += mask_bytes;
            let table_column_masks = WalColumnSets::Encoded {
                bytes: encoded_masks,
                wide: wide_columns,
            };
            let mut table_include_descendants = [false; crate::storage::MAX_PUBLICATION_TABLES];
            for descendants in &mut table_include_descendants[..count] {
                *descendants = match *payload.get(at)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
                at += 1;
            }
            let mut table_filter_sql = [StackStr::new(); crate::storage::MAX_PUBLICATION_TABLES];
            for filter in &mut table_filter_sql[..count] {
                let len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                at += 2;
                core::fmt::Write::write_str(
                    filter,
                    core::str::from_utf8(payload.get(at..at + len)?).ok()?,
                )
                .ok()?;
                if filter.is_truncated() {
                    return None;
                }
                at += len;
            }
            let mut schemas = [u8::MAX; crate::storage::MAX_PUBLICATION_SCHEMAS];
            schemas[..schema_count].copy_from_slice(payload.get(at..at + schema_count)?);
            at += schema_count;
            (at == payload.len()).then_some(WalOp::AlterPublication {
                name,
                all_tables: flags & 1 != 0,
                tables,
                table_column_masks,
                table_include_descendants,
                table_filter_sql,
                table_count: count,
                schemas,
                schema_count,
                publish_insert: flags & 2 != 0,
                publish_update: flags & 4 != 0,
                publish_delete: flags & 8 != 0,
                publish_truncate: flags & 16 != 0,
                publish_via_partition_root: flags & 32 != 0,
                publish_generated_columns: if flags & 64 != 0 {
                    crate::storage::PublishGeneratedColumns::Stored
                } else {
                    crate::storage::PublishGeneratedColumns::None
                },
            })
        }),
        KIND_SET_PUBLICATION_OWNER => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            (at == payload.len()).then_some(WalOp::SetPublicationOwner { name, owner })
        }),
        KIND_RENAME_PUBLICATION => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::RenamePublication { name, new_name })
        }),
        KIND_CREATE_SUBSCRIPTION => decode_large_op(|| {
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            if created_at == 0 {
                return None;
            }
            let name = take_name(&mut at)?;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let connection_len =
                u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            let connection = core::str::from_utf8(payload.get(at..at + connection_len)?).ok()?;
            at += connection_len;
            let count = *payload.get(at)? as usize;
            at += 1;
            if count > crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS {
                return None;
            }
            let mut publications =
                [crate::storage::SqlName::EMPTY; crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS];
            for publication in &mut publications[..count] {
                *publication = crate::storage::SqlName::parse(take_name(&mut at)?).ok()?;
            }
            let enabled = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            let bootstrap = crate::storage::SubscriptionBootstrap::from_code(*payload.get(at)?)?;
            at += 1;
            let behavior = decode_subscription_behavior(payload, &mut at)?;
            let slot_kind = *payload.get(at)?;
            at += 1;
            let slot = match slot_kind {
                0 => crate::storage::SubscriptionSlot::Absent,
                1 => crate::storage::SubscriptionSlot::External(
                    crate::storage::ReplicationSlotName::parse(take_name(&mut at)?).ok()?,
                ),
                2 => crate::storage::SubscriptionSlot::Managed(
                    crate::storage::ReplicationSlotName::parse(take_name(&mut at)?).ok()?,
                ),
                _ => return None,
            };
            (at == payload.len()).then_some(WalOp::CreateSubscription {
                created_at,
                name,
                owner,
                connection,
                publications,
                publication_count: count,
                enabled,
                slot,
                behavior,
                bootstrap,
            })
        }),
        KIND_DROP_SUBSCRIPTION => decode_large_op(|| {
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropSubscription { name })
        }),
        KIND_ADVANCE_SUBSCRIPTION => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let definition_generation =
                u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let confirmed_lsn = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            // Records written before replication-origin catalog support end
            // after confirmed_lsn. Their replay LSN supplies local progress.
            let local_lsn = if at == payload.len() {
                0
            } else {
                let value = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
                at += 8;
                value
            };
            (at == payload.len()).then_some(WalOp::AdvanceSubscription {
                name,
                created_at,
                definition_generation,
                confirmed_lsn,
                local_lsn,
            })
        }),
        KIND_SET_SUBSCRIPTION_ENABLED => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let enabled = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            (at == payload.len()).then_some(WalOp::SetSubscriptionEnabled { name, enabled })
        }),
        KIND_SET_SUBSCRIPTION_BOOTSTRAP => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let bootstrap = crate::storage::SubscriptionBootstrap::from_code(*payload.get(at)?)?;
            at += 1;
            (at == payload.len()).then_some(WalOp::SetSubscriptionBootstrap { name, bootstrap })
        }),
        KIND_RESET_SUBSCRIPTION_RELATIONS => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let definition_generation =
                u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            (at == payload.len()).then_some(WalOp::ResetSubscriptionRelations {
                name,
                created_at,
                definition_generation,
            })
        }),
        KIND_ADD_SUBSCRIPTION_RELATION => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let definition_generation =
                u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let state = crate::storage::SubscriptionRelationState::from_code(*payload.get(at)?)?;
            at += 1;
            (at == payload.len()).then_some(WalOp::AddSubscriptionRelation {
                name,
                created_at,
                definition_generation,
                schema,
                table,
                state,
            })
        }),
        KIND_FAIL_SUBSCRIPTION => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let definition_generation =
                u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let sqlstate = core::str::from_utf8(payload.get(at..at + 5)?).ok()?;
            crate::sql::eval::SqlState::parse(sqlstate)?;
            at += 5;
            let message = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::FailSubscription {
                name,
                created_at,
                definition_generation,
                sqlstate,
                message,
            })
        }),
        KIND_ALTER_SUBSCRIPTION => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let connection_len =
                u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            let connection = core::str::from_utf8(payload.get(at..at + connection_len)?).ok()?;
            at += connection_len;
            let count = *payload.get(at)? as usize;
            at += 1;
            if count > crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS {
                return None;
            }
            let mut publications =
                [crate::storage::SqlName::EMPTY; crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS];
            for publication in &mut publications[..count] {
                *publication = crate::storage::SqlName::parse(take_name(&mut at)?).ok()?;
            }
            let behavior = decode_subscription_behavior(payload, &mut at)?;
            let slot_kind = *payload.get(at)?;
            at += 1;
            let slot = match slot_kind {
                0 => crate::storage::SubscriptionSlot::Absent,
                1 => crate::storage::SubscriptionSlot::External(
                    crate::storage::ReplicationSlotName::parse(take_name(&mut at)?).ok()?,
                ),
                2 => crate::storage::SubscriptionSlot::Managed(
                    crate::storage::ReplicationSlotName::parse(take_name(&mut at)?).ok()?,
                ),
                _ => return None,
            };
            (at == payload.len()).then_some(WalOp::AlterSubscription {
                name,
                connection,
                publications,
                publication_count: count,
                slot,
                behavior,
            })
        }),
        KIND_SET_SUBSCRIPTION_OWNER => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            (at == payload.len()).then_some(WalOp::SetSubscriptionOwner { name, owner })
        }),
        KIND_RENAME_SUBSCRIPTION => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::RenameSubscription { name, new_name })
        }),
        KIND_CREATE_TRIGGER | KIND_CREATE_TRIGGER_V2 => decode_large_op(|| {
            let wide_columns = kind == KIND_CREATE_TRIGGER_V2;
            let identity = take_catalog_position(payload, &mut at)?;
            crate::storage::CatalogIdentity::parse(identity.created_at())?;
            let name = take_name(&mut at)?;
            let target = TriggerTargetKind::from_code(*payload.get(at)?)?;
            at += 1;
            let table_schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let function_schema = take_name(&mut at)?;
            let function = take_name(&mut at)?;
            let or_replace = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let constraint = match *payload.get(at + 1)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let constraint_timing = *payload.get(at + 2)?;
            crate::storage::ConstraintTiming::from_code(constraint_timing)?;
            at += 3;
            let referenced_schema = take_name(&mut at)?;
            let referenced_table = take_name(&mut at)?;
            let referenced_schema = (!referenced_schema.is_empty()).then_some(referenced_schema);
            let referenced_table = (!referenced_table.is_empty()).then_some(referenced_table);
            if (!constraint
                && (constraint_timing != crate::storage::ConstraintTiming::NotDeferrable.code()
                    || referenced_schema.is_some()
                    || referenced_table.is_some()))
                || referenced_schema.is_some() != referenced_table.is_some()
            {
                return None;
            }
            let timing = *payload.get(at)?;
            let typed_timing = crate::sql::ast::TriggerTiming::from_code(timing)?;
            let level = crate::sql::ast::TriggerLevel::from_code(*payload.get(at + 1)?)?;
            let events = crate::sql::ast::TriggerEvents::from_bits(*payload.get(at + 2)?)?;
            at += 3;
            let update_columns = if wide_columns {
                take_column_set(payload, &mut at)?
            } else {
                let word = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
                at += 8;
                ColumnSet::from_low_word(word)
            };
            let old_table = take_name(&mut at)?;
            let new_table = take_name(&mut at)?;
            let old_table = (!old_table.is_empty()).then_some(old_table);
            let new_table = (!new_table.is_empty()).then_some(new_table);
            let when_len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            let when = if when_len == 0 {
                None
            } else {
                let length = when_len - 1;
                let value = core::str::from_utf8(payload.get(at..at + length)?).ok()?;
                at += length;
                Some(value)
            };
            let argument_count = usize::from(*payload.get(at)?);
            at += 1;
            if argument_count > crate::storage::MAX_TRIGGER_ARGUMENTS {
                return None;
            }
            let mut arguments = [""; crate::storage::MAX_TRIGGER_ARGUMENTS];
            for argument in arguments.iter_mut().take(argument_count) {
                *argument = take_name(&mut at)?;
            }
            let transition_tables =
                crate::storage::TriggerTransitionTables::from_names(old_table, new_table)?;
            (!(or_replace && constraint)
                && crate::storage::trigger_shape_is_valid(
                    target == TriggerTargetKind::View,
                    constraint,
                    typed_timing,
                    level,
                    events,
                    update_columns,
                    transition_tables,
                )
                && at == payload.len())
            .then_some(WalOp::CreateTrigger {
                identity,
                name,
                target,
                table_schema,
                table,
                function_schema,
                function,
                or_replace,
                constraint,
                constraint_timing,
                referenced_schema,
                referenced_table,
                timing,
                level,
                events,
                update_columns,
                old_table,
                new_table,
                when,
                arguments,
                argument_count,
            })
        }),
        KIND_DROP_TRIGGER => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            crate::storage::CatalogIdentity::parse(identity.created_at())?;
            let name = take_name(&mut at)?;
            let target = TriggerTargetKind::from_code(*payload.get(at)?)?;
            at += 1;
            let table_schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropTrigger {
                identity,
                name,
                target,
                table_schema,
                table,
            })
        }),
        KIND_ALTER_TRIGGER | KIND_SET_FOREIGN_DATA_WRAPPER => None,
        KIND_ALTER_TRIGGER_V2 => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            crate::storage::CatalogIdentity::parse(identity.created_at())?;
            let name = take_name(&mut at)?;
            let target = TriggerTargetKind::from_code(*payload.get(at)?)?;
            at += 1;
            let table_schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            let enabled = *payload.get(at)?;
            crate::storage::TriggerEnabled::from_code(enabled)?;
            at += 1;
            let when_len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            let when = if when_len == 0 {
                None
            } else {
                let length = when_len - 1;
                let value = core::str::from_utf8(payload.get(at..at + length)?).ok()?;
                at += length;
                Some(value)
            };
            (at == payload.len()).then_some(WalOp::AlterTrigger {
                identity,
                name,
                target,
                table_schema,
                table,
                new_name,
                enabled,
                when,
            })
        }),
        KIND_SET_POLICY | KIND_SET_POLICY_V2 => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            crate::storage::CatalogIdentity::parse(identity.created_at())?;
            let schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let command = *payload.get(at)?;
            crate::storage::PolicyCommandKind::from_code(command)?;
            let permissive = match *payload.get(at + 1)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 2;
            let role_count = if kind == KIND_SET_POLICY {
                let count = usize::from(*payload.get(at)?);
                at += 1;
                count
            } else {
                let count = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                usize::try_from(count).ok()?
            };
            if role_count == 0
                || (kind == KIND_SET_POLICY && role_count > crate::storage::MAX_DEFINITION_ITEMS)
            {
                return None;
            }
            let roles_start = at;
            for _ in 0..role_count {
                SqlName::parse(take_name(&mut at)?).ok()?;
            }
            let roles = WalPolicyRoles::Encoded {
                bytes: &payload[roles_start..at],
                count: role_count,
            };
            let mut take_expression = || {
                let length = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                if length == u16::MAX {
                    return Some(None);
                }
                let length = usize::from(length);
                let source = core::str::from_utf8(payload.get(at..at + length)?).ok()?;
                at += length;
                Some(Some(source))
            };
            let using = take_expression()?;
            let with_check = take_expression()?;
            let encoded = payload.get(at..)?;
            decode_stored_query_dependencies(encoded)?;
            at = payload.len();
            (at == payload.len()).then_some(WalOp::SetPolicy {
                identity,
                schema,
                table,
                name,
                command,
                permissive,
                roles,
                using,
                with_check,
                dependencies: WalStoredQueryDependencies::Encoded(encoded),
            })
        }),
        KIND_DROP_POLICY => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            crate::storage::CatalogIdentity::parse(identity.created_at())?;
            let schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropPolicy {
                identity,
                schema,
                table,
                name,
            })
        }),
        KIND_COMMIT if payload.is_empty() => Some(WalOp::Commit {
            transaction_id: 0,
            assigned_transaction_identity: false,
            committed_at: None,
        }),
        KIND_COMMIT => decode_large_op(|| {
            let transaction_id = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?);
            let (assigned_transaction_identity, committed_at) = match payload.get(4..) {
                // Commit records written before transaction introspection had
                // no client-visible full-XID state to recover.
                Some([]) => (false, None),
                Some([0]) => (false, None),
                Some([1]) => (true, None),
                Some(tail @ [0 | 1, ..]) if tail.len() == 9 => (
                    tail[0] != 0,
                    Some(i64::from_le_bytes(tail[1..].try_into().ok()?)),
                ),
                _ => return None,
            };
            Some(WalOp::Commit {
                transaction_id,
                assigned_transaction_identity,
                committed_at,
            })
        }),
        KIND_PREPARE_TRANSACTION => decode_large_op(|| {
            let transaction_id = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let owner = crate::storage::RoleOid::parse(i32::from_le_bytes(
                payload.get(at..at + 4)?.try_into().ok()?,
            ))?;
            at += 4;
            let database = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let prepared_at = i64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let gid = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::PrepareTransaction {
                transaction_id,
                owner,
                database,
                prepared_at,
                gid,
            })
        }),
        KIND_PREPARED_LOCKS => decode_large_op(|| {
            let transaction_id = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let length = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?) as usize;
            at += 4;
            let encoded = payload.get(at..at + length)?;
            at += length;
            (at == payload.len()).then_some(WalOp::PreparedLocks {
                transaction_id,
                encoded,
            })
        }),
        KIND_COMMIT_PREPARED => decode_large_op(|| {
            let gid = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::CommitPrepared { gid })
        }),
        KIND_ROLLBACK_PREPARED => decode_large_op(|| {
            let gid = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::RollbackPrepared { gid })
        }),
        KIND_CREATE_REPLICATION_SLOT => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let restart_lsn = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let behavior = crate::storage::ReplicationSlotBehavior::from_code(*payload.get(at)?)?;
            at += 1;
            (at == payload.len()).then_some(WalOp::CreateReplicationSlot {
                name,
                restart_lsn,
                behavior,
            })
        }),
        KIND_ALTER_REPLICATION_SLOT => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let behavior = crate::storage::ReplicationSlotBehavior::from_code(*payload.get(at)?)?;
            at += 1;
            (at == payload.len()).then_some(WalOp::AlterReplicationSlot { name, behavior })
        }),
        KIND_DROP_REPLICATION_SLOT => decode_large_op(|| {
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropReplicationSlot { name })
        }),
        KIND_ADVANCE_REPLICATION_SLOT => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let confirmed_flush_lsn = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            (at == payload.len()).then_some(WalOp::AdvanceReplicationSlot {
                name,
                confirmed_flush_lsn,
            })
        }),
        KIND_CREATE_MATVIEW => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let backing = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let sql_len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
            at += 2;
            let sql = core::str::from_utf8(payload.get(at..at + sql_len)?).ok()?;
            at += sql_len;
            let schema = take_name(&mut at)?;
            let path_len =
                u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
            at += 2;
            let path = core::str::from_utf8(payload.get(at..at + path_len)?).ok()?;
            crate::sql::guc::validate_search_path(path).ok()?;
            at += path_len;
            let populated = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let encoded = payload.get(at..)?;
            if !validate_stored_query_dependencies(encoded) {
                return None;
            }
            at = payload.len();
            let dependencies = WalStoredQueryDependencies::Encoded(encoded);
            (at == payload.len()).then_some(WalOp::CreateMatview {
                identity,
                backing,
                schema,
                name,
                sql,
                path,
                dependencies,
                populated,
            })
        }),
        KIND_DROP_MATVIEW => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropMatview {
                identity,
                schema,
                name,
            })
        }),
        KIND_SET_MATVIEW_POPULATED => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let populated = stored_boolean(*payload.get(at)?)?;
            at += 1;
            (at == payload.len()).then_some(WalOp::SetMatviewPopulated {
                identity,
                schema,
                name,
                populated,
            })
        }),
        KIND_CREATE_INDEX => decode_large_op(|| {
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let relation = crate::storage::IndexRelationSource::decode(
                payload.get(at..at + crate::storage::IndexRelationSource::ENCODED_BYTES)?,
            )?;
            at += crate::storage::IndexRelationSource::ENCODED_BYTES;
            let name = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let unique = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let n_cols = *payload.get(at)? as usize;
            at += 1;
            if n_cols > MAX_INDEX_COLS {
                return None;
            }
            let mut columns = [0u16; MAX_INDEX_COLS];
            let mut expressions = [None; MAX_INDEX_COLS];
            for c in columns.iter_mut().take(n_cols) {
                *c = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap());
                at += 2;
            }
            let schema = take_name(&mut at)?;
            let mut descending = [false; MAX_INDEX_COLS];
            let mut nulls_first = [false; MAX_INDEX_COLS];
            let mut predicate = None;
            let mut include_columns = [0u16; MAX_INDEX_COLS];
            if *payload.get(at)? != 0xa1 {
                return None;
            }
            at += 1;
            for i in 0..n_cols {
                let flags = *payload.get(at)?;
                at += 1;
                if flags & !0b11 != 0 {
                    return None;
                }
                descending[i] = flags & 1 != 0;
                nulls_first[i] = flags & 2 != 0;
            }
            if *payload.get(at)? != 0xa2 {
                return None;
            }
            at += 1;
            match *payload.get(at)? {
                0 => at += 1,
                1 => {
                    at += 1;
                    let len =
                        u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                    at += 2;
                    let raw = payload.get(at..at + len)?;
                    at += len;
                    predicate = Some(core::str::from_utf8(raw).ok()?);
                }
                _ => return None,
            }
            if *payload.get(at)? != 0xa3 {
                return None;
            }
            at += 1;
            let n_include_cols = *payload.get(at)? as usize;
            at += 1;
            if n_include_cols > MAX_INDEX_COLS {
                return None;
            }
            for column in include_columns.iter_mut().take(n_include_cols) {
                *column = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
            }
            if *payload.get(at)? != 0xa4 {
                return None;
            }
            at += 1;
            let nulls_not_distinct = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            if *payload.get(at)? != 0xb0 {
                return None;
            }
            at += 1;
            let mask = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            if n_cols < u32::BITS as usize && mask >> n_cols != 0 {
                return None;
            }
            for (index, expression) in expressions.iter_mut().enumerate().take(n_cols) {
                if mask & (1u32 << index) == 0 {
                    continue;
                }
                let len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                at += 1;
                at += 1;
                let raw = payload.get(at..at + len)?;
                at += len;
                *expression = Some(core::str::from_utf8(raw).ok()?);
            }
            if *payload.get(at)? != 0xa6 {
                return None;
            }
            at += 1;
            let mut collations = [crate::sql::ast::Collation::Default; MAX_INDEX_COLS];
            let mut explicit_collations = [false; MAX_INDEX_COLS];
            for position in 0..n_cols {
                let code = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                explicit_collations[position] = match *payload.get(at)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
                at += 1;
                collations[position] = crate::sql::ast::Collation::from_code(code)?;
            }
            if *payload.get(at)? != 0xa7 {
                return None;
            }
            at += 1;
            let mut operator_classes = [None; MAX_INDEX_COLS];
            for operator_class in operator_classes.iter_mut().take(n_cols) {
                *operator_class = crate::storage::IndexOperatorClass::decode(
                    payload.get(at..at + 5)?.try_into().ok()?,
                )?;
                at += 5;
            }
            if *payload.get(at)? != 0xa9 {
                return None;
            }
            at += 1;
            let mut resolved_operator_classes = [None; MAX_INDEX_COLS];
            for operator_class in resolved_operator_classes.iter_mut().take(n_cols) {
                *operator_class = Some(crate::storage::IndexOperatorClass::decode(
                    payload.get(at..at + 5)?.try_into().ok()?,
                )??);
                at += 5;
            }
            let mut operator_class_options =
                [crate::storage::IndexOperatorClassOptions::DEFAULT; MAX_INDEX_COLS];
            if payload.get(at) != Some(&0xac) {
                return None;
            }
            at += 1;
            for options in operator_class_options.iter_mut().take(n_cols) {
                let flags = *payload.get(at)?;
                at += 1;
                if flags & !0b1111 != 0 {
                    return None;
                }
                let values_per_range =
                    u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                let n_distinct_per_range =
                    i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                let rate_len = *payload.get(at)? as usize;
                at += 1;
                let rate = core::str::from_utf8(payload.get(at..at + rate_len)?).ok()?;
                at += rate_len;
                let siglen = if flags & 8 != 0 {
                    let value = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                    at += 2;
                    Some((1..=2024).contains(&value).then_some(value)?)
                } else {
                    None
                };
                let false_positive_rate = if flags & 4 != 0 {
                    let parsed = rate.parse::<f64>().ok()?;
                    if !parsed.is_finite() || !(0.000_1..=0.25).contains(&parsed) {
                        return None;
                    }
                    let stored = crate::util::StackStr::from_str(rate);
                    if stored.is_truncated() {
                        return None;
                    }
                    Some(stored)
                } else if rate_len == 0 {
                    None
                } else {
                    return None;
                };
                *options = crate::storage::IndexOperatorClassOptions {
                    values_per_range: if flags & 1 != 0 {
                        Some(
                            (8..=256)
                                .contains(&values_per_range)
                                .then_some(values_per_range)?,
                        )
                    } else if values_per_range == 0 {
                        None
                    } else {
                        return None;
                    },
                    n_distinct_per_range: if flags & 2 != 0 {
                        Some((n_distinct_per_range >= -1).then_some(n_distinct_per_range)?)
                    } else if n_distinct_per_range == 0 {
                        None
                    } else {
                        return None;
                    },
                    false_positive_rate,
                    siglen,
                };
            }
            if *payload.get(at)? != 0xaa {
                return None;
            }
            at += 1;
            let method = crate::sql::ast::IndexAccessMethod::from_code(*payload.get(at)?)?;
            at += 1;
            if *payload.get(at)? != 0xa8 {
                return None;
            }
            at += 1;
            let (definition, parent) = decode_index_definition(payload, &mut at)?;
            if *payload.get(at)? != 0xa7 {
                return None;
            }
            at += 1;
            let expression_dependencies = ExpressionDependencyList::decode(payload, &mut at)?;
            (at == payload.len()).then_some(WalOp::CreateIndex {
                relation,
                created_at,
                schema,
                name,
                table,
                method,
                columns,
                expressions,
                include_columns,
                collations,
                explicit_collations,
                operator_classes,
                resolved_operator_classes,
                operator_class_options,
                descending,
                nulls_first,
                n_cols,
                n_include_cols,
                nulls_not_distinct,
                predicate,
                unique,
                definition,
                parent,
                expression_dependencies,
            })
        }),
        KIND_BRIN_MAINTENANCE => decode_large_op(|| {
            let index_created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let pages_per_range = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            if !(1..=131_072).contains(&pages_per_range) {
                return None;
            }
            let summarized_until_page =
                u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let count = *payload.get(at)? as usize;
            at += 1;
            if count > crate::storage::MAX_BRIN_UNSUMMARIZED_RANGES {
                return None;
            }
            let mut unsummarized_ranges = [0; crate::storage::MAX_BRIN_UNSUMMARIZED_RANGES];
            for range in unsummarized_ranges.iter_mut().take(count) {
                *range = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
                at += 8;
            }
            (at == payload.len()).then_some(WalOp::BrinMaintenance {
                index_created_at,
                pages_per_range,
                summarized_until_page,
                unsummarized_ranges,
                range_count: count as u8,
            })
        }),
        KIND_INDEX_RELATION_COUNTS => {
            let bytes: &[u8; INDEX_RELATION_COUNTS_BYTES] = payload.try_into().ok()?;
            let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            let long = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
            let tuples = f32::from_bits(word(8));
            let layout = crate::storage::IndexLayout {
                pages: long(12),
                height: word(20),
                leaves: long(24),
                changes: long(32),
            };
            (tuples >= -1.0 && layout.pages != 0).then_some(WalOp::IndexRelationCounts {
                oid: word(0) as i32,
                counts: crate::storage::IndexRelationCounts {
                    pages: word(4),
                    tuples,
                    layout,
                },
            })
        }
        KIND_ALTER_INDEX_DEFINITION => None,
        KIND_ALTER_INDEX_DEFINITION_V2 => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let (definition, parent) = decode_index_definition(payload, &mut at)?;
            let mask = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let mut expressions = [None; MAX_INDEX_COLS];
            for (index, expression) in expressions.iter_mut().enumerate() {
                if mask & (1 << index) == 0 {
                    continue;
                }
                let length = usize::from(u16::from_le_bytes(
                    payload.get(at..at + 2)?.try_into().ok()?,
                ));
                at += 2;
                *expression = Some(core::str::from_utf8(payload.get(at..at + length)?).ok()?);
                at += length;
            }
            let predicate = match *payload.get(at)? {
                0 => {
                    at += 1;
                    None
                }
                1 => {
                    let length = usize::from(u16::from_le_bytes(
                        payload.get(at + 1..at + 3)?.try_into().ok()?,
                    ));
                    at += 3;
                    let text = core::str::from_utf8(payload.get(at..at + length)?).ok()?;
                    at += length;
                    Some(text)
                }
                _ => return None,
            };
            (at == payload.len()).then_some(WalOp::AlterIndexDefinition {
                schema,
                name,
                definition,
                parent,
                expressions,
                predicate,
            })
        }),
        KIND_CREATE_TABLESPACE => decode_large_op(|| {
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let name = take_name(&mut at)?;
            let location_len =
                u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            let location = core::str::from_utf8(payload.get(at..at + location_len)?).ok()?;
            at += location_len;
            let options = decode_tablespace_options(payload, &mut at)?;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            (at == payload.len()).then_some(WalOp::CreateTablespace {
                created_at,
                name,
                location,
                options,
                owner,
            })
        }),
        KIND_ALTER_TABLESPACE => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            let options = decode_tablespace_options(payload, &mut at)?;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            (at == payload.len()).then_some(WalOp::AlterTablespace {
                name,
                new_name,
                options,
                owner,
            })
        }),
        KIND_DROP_TABLESPACE => decode_large_op(|| {
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropTablespace { name })
        }),
        KIND_CREATE_ACCESS_METHOD => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let handler = crate::storage::TableAccessMethodHandler::from_code(*payload.get(at)?)?;
            at += 1;
            (at == payload.len()).then_some(WalOp::CreateAccessMethod {
                identity,
                name,
                handler,
            })
        }),
        KIND_DROP_ACCESS_METHOD => decode_large_op(|| {
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropAccessMethod { name })
        }),
        KIND_CREATE_DATABASE => decode_large_op(|| {
            let oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let template_oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let definition = decode_database_definition(payload, &mut at)?;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let positions = crate::storage::DatabaseClonePositions::decode(payload.get(at..)?)?;
            at = payload.len();
            (at == payload.len()).then_some(WalOp::CreateDatabase {
                oid,
                template_oid,
                positions: crate::storage::WalDatabaseClonePositions::Encoded(positions),
                definition,
                owner,
            })
        }),
        KIND_ALTER_DATABASE => decode_large_op(|| {
            let oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let definition = decode_database_definition(payload, &mut at)?;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            (at == payload.len()).then_some(WalOp::AlterDatabase {
                oid,
                definition,
                owner,
            })
        }),
        KIND_DROP_DATABASE => decode_large_op(|| {
            let oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            (at == payload.len()).then_some(WalOp::DropDatabase { oid })
        }),
        KIND_DROP_INDEX => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropIndex { schema, name })
        }),
        KIND_RENAME_INDEX => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::RenameIndex {
                schema,
                name,
                new_name,
            })
        }),
        KIND_CREATE_SEQUENCE => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let persistence = crate::storage::RelationPersistence::from_code(*payload.get(at)?)?;
            at += 1;
            let data_type = crate::storage::SeqType::from_u8(*payload.get(at)?)?;
            at += 1;
            let take_i64 = |at: &mut usize| -> Option<i64> {
                let v = i64::from_le_bytes(payload.get(*at..*at + 8)?.try_into().unwrap());
                *at += 8;
                Some(v)
            };
            let increment = take_i64(&mut at)?;
            let min_value = take_i64(&mut at)?;
            let max_value = take_i64(&mut at)?;
            let start_value = take_i64(&mut at)?;
            let cache = take_i64(&mut at)?;
            let cycle = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let restarted = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let restart = if restarted {
                Some(take_i64(&mut at)?)
            } else {
                None
            };
            let has_owner = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let owner = if has_owner {
                Some(crate::storage::SequenceOwner {
                    table_schema: crate::storage::SqlName::parse(take_name(&mut at)?).ok()?,
                    table: crate::storage::SqlName::parse(take_name(&mut at)?).ok()?,
                    column: crate::storage::SqlName::parse(take_name(&mut at)?).ok()?,
                })
            } else {
                None
            };
            let has_generator = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let generator_for = if has_generator {
                Some(crate::storage::SequenceOwner {
                    table_schema: crate::storage::SqlName::parse(take_name(&mut at)?).ok()?,
                    table: crate::storage::SqlName::parse(take_name(&mut at)?).ok()?,
                    column: crate::storage::SqlName::parse(take_name(&mut at)?).ok()?,
                })
            } else {
                None
            };
            (at == payload.len()).then_some(WalOp::CreateSequence {
                identity,
                schema,
                name,
                data_type,
                increment,
                min_value,
                max_value,
                start_value,
                cache,
                cycle,
                restart,
                owner,
                generator_for,
                persistence,
            })
        }),
        KIND_DROP_SEQUENCE => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropSequence {
                identity,
                schema,
                name,
            })
        }),
        KIND_SEQUENCE_ADVANCE => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let last = i64::from_le_bytes(payload.get(at..at + 8)?.try_into().unwrap());
            at += 8;
            let is_called = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let generation = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().unwrap());
            at += 8;
            (at == payload.len()).then_some(WalOp::SequenceAdvance {
                identity,
                schema,
                name,
                last,
                is_called,
                generation,
            })
        }),
        KIND_RESET_UNLOGGED_RELATIONS => {
            decode_large_op(|| (at == payload.len()).then_some(WalOp::ResetUnloggedRelations))
        }
        KIND_COMMENT => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let class = *payload.get(at)?;
            at += 1;
            let subid = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().unwrap());
            at += 4;
            let present = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let text = if present {
                let len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
                at += 2;
                let raw = payload.get(at..at + len)?;
                at += len;
                Some(core::str::from_utf8(raw).ok()?)
            } else {
                None
            };
            (at == payload.len()).then_some(WalOp::Comment {
                class,
                schema,
                name,
                subid,
                text,
            })
        }),
        KIND_CREATE_DOMAIN | KIND_CREATE_DOMAIN_TYPED => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            if usize::from(slot) >= crate::storage::MAX_DOMAIN_CATALOG_SLOTS || created_at == 0 {
                return None;
            }
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let payload_version = *payload.get(at)?;
            if payload_version != DOMAIN_PAYLOAD_VERSION {
                return None;
            }
            at += 1;
            let base_domain_name = take_name(&mut at)?;
            let base_domain = if base_domain_name.is_empty() {
                None
            } else {
                Some(base_domain_name)
            };
            let base_domain_schema_name = take_name(&mut at)?;
            let base_domain_schema = if base_domain_schema_name.is_empty() {
                None
            } else {
                Some(SqlName::parse(base_domain_schema_name).ok()?)
            };
            let base_domain = match (base_domain, base_domain_schema) {
                (None, None) => None,
                (Some(name), Some(schema)) => {
                    Some(crate::storage::UserTypeName::from_storage(schema, name).ok()?)
                }
                _ => return None,
            };
            let base_name = take_name(&mut at)?;
            let base_schema = take_name(&mut at)?;
            let base_user_type = match (base_name.is_empty(), base_schema.is_empty()) {
                (true, true) => None,
                (false, false) => Some(
                    crate::storage::UserTypeName::from_storage(
                        SqlName::parse(base_schema).ok()?,
                        base_name,
                    )
                    .ok()?,
                ),
                _ => return None,
            };
            let base = crate::sql::types::ColType::from_code(*payload.get(at)?)?;
            at += 1;
            let raw_creation = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let base = match (base_user_type, base, raw_creation) {
                (Some(_), ColType::Enum(_), value) => {
                    ColType::Enum(Some(crate::storage::TypeCreation::parse(u64::from(value))?))
                }
                (Some(_), ColType::Composite(_), value) => {
                    ColType::Composite(Some(crate::storage::TypeCreation::parse(u64::from(value))?))
                }
                (Some(_), ColType::Array(element), value) => {
                    let creation = crate::storage::TypeCreation::parse(u64::from(value))?;
                    ColType::Array(match element {
                        crate::sql::types::ArrElem::Enum(_) => {
                            crate::sql::types::ArrElem::Enum(Some(creation))
                        }
                        crate::sql::types::ArrElem::Composite(_) => {
                            crate::sql::types::ArrElem::Composite(Some(creation))
                        }
                        crate::sql::types::ArrElem::Domain {
                            base_code,
                            base_identity,
                            ..
                        } => crate::sql::types::ArrElem::Domain {
                            identity: Some(creation),
                            base_code,
                            base_identity,
                        },
                        _ => return None,
                    })
                }
                (None, base, NO_DOMAIN_BASE_CREATION) => base,
                _ => return None,
            };
            let base_type_mod = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().unwrap());
            at += 4;
            let collation = crate::sql::ast::Collation::from_code(u32::from_le_bytes(
                payload.get(at..at + 4)?.try_into().unwrap(),
            ))?;
            at += 4;
            let not_null = stored_boolean(*payload.get(at)?)?;
            at += 1;
            let not_null_text = take_name(&mut at)?;
            let not_null_name = if not_null_text.is_empty() {
                None
            } else {
                Some(SqlName::parse(not_null_text).ok()?)
            };
            if not_null != not_null_name.is_some() {
                return None;
            }
            let de_len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
            at += 2;
            let de = core::str::from_utf8(payload.get(at..at + de_len)?).ok()?;
            at += de_len;
            let default_expr = if de_len > 0 {
                Some(bounded_wal_text(de)?)
            } else {
                None
            };
            let n_checks = *payload.get(at)? as usize;
            at += 1;
            if n_checks > crate::storage::MAX_DOMAIN_CHECKS {
                return None;
            }
            let mut checks =
                [crate::storage::CheckConstraint::EMPTY; crate::storage::MAX_DOMAIN_CHECKS];
            for check in checks.iter_mut().take(n_checks) {
                let cname = take_name(&mut at)?;
                let elen =
                    u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
                at += 2;
                let expr = core::str::from_utf8(payload.get(at..at + elen)?).ok()?;
                at += elen;
                let validation =
                    crate::storage::ConstraintValidation::from_code(*payload.get(at)?)?;
                at += 1;
                *check = crate::storage::CheckConstraint {
                    identity: None,
                    name: SqlName::parse(cname).ok()?,
                    expression: bounded_wal_text(expr)?,
                    validation,
                    // Domain constraints are never inherited.
                    no_inherit: false,
                    local: true,
                };
            }
            for check in checks.iter_mut().take(n_checks) {
                let bytes =
                    payload.get(at..at + crate::storage::ConstraintIdentity::ENCODED_BYTES)?;
                at += crate::storage::ConstraintIdentity::ENCODED_BYTES;
                check.identity = Some(crate::storage::ConstraintIdentity::from_le_bytes(
                    bytes.try_into().ok()?,
                )?);
            }
            let not_null_identity = if not_null {
                let bytes =
                    payload.get(at..at + crate::storage::ConstraintIdentity::ENCODED_BYTES)?;
                at += crate::storage::ConstraintIdentity::ENCODED_BYTES;
                Some(crate::storage::ConstraintIdentity::from_le_bytes(
                    bytes.try_into().ok()?,
                )?)
            } else {
                None
            };
            let inputs = take_stored_type_inputs(payload, &mut at)?;
            if at != payload.len() {
                return None;
            }
            let definition = crate::storage::DomainDef {
                database: crate::storage::DatabaseOid::POSTGRES,
                created_at,
                schema: SqlName::parse(schema).ok()?,
                name: SqlName::parse(name).ok()?,
                ownership: crate::storage::Ownership::BOOTSTRAP,
                base_domain,
                base_user_type,
                base,
                base_type_mod,
                collation,
                not_null,
                not_null_name,
                not_null_identity,
                default_expr,
                default_inputs: crate::storage::StoredTypeInputs::EMPTY,
                checks,
                n_checks,
                pending_definition: None,
                ddl_state: crate::storage::CatalogDdlState::Absent,
            };
            crate::storage::validate_constraint_lifetimes(
                definition.constraint_identities(),
                definition.created_at,
            )
            .ok()?;
            if decoded_domain.is_none()
                && (kind == KIND_CREATE_DOMAIN_TYPED) != domain_needs_typed_journal(&definition)
            {
                return None;
            }
            if let Some(output) = decoded_domain {
                *output = Some((definition, inputs));
            }
            Some(if kind == KIND_CREATE_DOMAIN_TYPED {
                WalOp::RestoreTypedDomain(payload)
            } else {
                WalOp::RestoreDomain(payload)
            })
        }),
        KIND_DROP_DOMAIN => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropDomain { schema, name })
        }),
        KIND_CREATE_ENUM | KIND_CREATE_ENUM_V2 => None,
        KIND_CREATE_ENUM_V3 => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            if usize::from(slot) >= crate::storage::MAX_ENUM_CATALOG_SLOTS || created_at == 0 {
                return None;
            }
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            SqlName::parse(name).ok()?;
            SqlName::parse(schema).ok()?;
            let n_members = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?) as usize;
            at += 4;
            for _ in 0..n_members {
                let label = take_name(&mut at)?;
                SqlName::parse(label).ok()?;
                let _sort = f64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
                at += 8;
                match *payload.get(at)? {
                    0 => {
                        at += 1;
                    }
                    1 => {
                        at += 1;
                        SqlName::parse(take_name(&mut at)?).ok()?;
                    }
                    _ => return None,
                }
                let identity = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                crate::storage::EnumLabelIdentity::parse(u64::from(identity))?;
                at += 4;
            }
            (at == payload.len()).then_some(WalOp::RestoreEnum { payload })
        }),
        KIND_DROP_ENUM => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropEnum { schema, name })
        }),
        KIND_RENAME_ENUM => decode_large_op(|| {
            let old_name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::RenameEnum {
                schema,
                old_name,
                new_name,
            })
        }),
        KIND_CREATE_COMPOSITE | KIND_CREATE_COMPOSITE_V2 => decode_large_op(|| {
            let wide_fields = kind == KIND_CREATE_COMPOSITE_V2;
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            if created_at == 0 {
                return None;
            }
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let n_fields = if wide_fields {
                let count = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                at += 2;
                count
            } else {
                let count = *payload.get(at)? as usize;
                at += 1;
                count
            };
            if n_fields > crate::storage::MAX_COMPOSITE_FIELDS {
                return None;
            }
            let mut fields =
                [crate::storage::CompositeFieldDef::EMPTY; crate::storage::MAX_COMPOSITE_FIELDS];
            for field in fields.iter_mut().take(n_fields) {
                let field_name = take_name(&mut at)?;
                let attribute_number =
                    u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
                at += 2;
                let dropped = match *payload.get(at)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
                at += 1;
                let not_null = match *payload.get(at)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
                at += 1;
                let code = *payload.get(at)?;
                at += 1;
                let type_mod = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                let collation = crate::sql::ast::Collation::from_code(u32::from_le_bytes(
                    payload.get(at..at + 4)?.try_into().ok()?,
                ))?;
                at += 4;
                let has_user_type = *payload.get(at)?;
                at += 1;
                let user_type = match has_user_type {
                    0 => None,
                    1 => Some(
                        crate::storage::UserTypeName::from_storage(
                            SqlName::parse(take_name(&mut at)?).ok()?,
                            take_name(&mut at)?,
                        )
                        .ok()?,
                    ),
                    _ => return None,
                };
                *field = crate::storage::CompositeFieldDef {
                    attribute_number,
                    name: SqlName::parse(field_name).ok()?,
                    ctype: crate::sql::types::ColType::from_code(code)?,
                    type_mod,
                    collation,
                    user_type,
                    dropped,
                    not_null,
                };
            }
            if at != payload.len() {
                return None;
            }
            let definition = crate::storage::CompositeDef {
                database: crate::storage::DatabaseOid::POSTGRES,
                created_at,
                schema: SqlName::parse(schema).ok()?,
                name: SqlName::parse(name).ok()?,
                ownership: crate::storage::Ownership::BOOTSTRAP,
                fields,
                n_fields,
                pending_definition: None,
                ddl_state: crate::storage::CatalogDdlState::Absent,
            };
            if let Some(output) = decoded_composite {
                *output = Some((slot, definition));
            }
            Some(WalOp::RestoreComposite {
                payload,
                wide_fields,
            })
        }),
        KIND_DROP_COMPOSITE => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropComposite { schema, name })
        }),
        KIND_CREATE_ROUTINE | KIND_CREATE_ROUTINE_V2 => decode_large_op(|| {
            let wide_results = kind == KIND_CREATE_ROUTINE_V2;
            let identity = take_catalog_position(payload, &mut at)?;
            let created_at = identity.created_at();
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let argument_count = *payload.get(at)? as usize;
            at += 1;
            if argument_count > crate::storage::MAX_ROUTINE_ARGUMENTS {
                return None;
            }
            let mut arguments =
                [crate::storage::RoutineArgumentDef::EMPTY; crate::storage::MAX_ROUTINE_ARGUMENTS];
            for argument in arguments.iter_mut().take(argument_count) {
                let argument_name = take_name(&mut at)?;
                let ctype = ColType::from_code(*payload.get(at)?)?;
                at += 1;
                let user_type = match *payload.get(at)? {
                    0 => None,
                    1 => {
                        at += 1;
                        Some(
                            crate::storage::UserTypeName::from_storage(
                                SqlName::parse(take_name(&mut at)?).ok()?,
                                take_name(&mut at)?,
                            )
                            .ok()?,
                        )
                    }
                    _ => return None,
                };
                if user_type.is_none() {
                    at += 1;
                }
                *argument = crate::storage::RoutineArgumentDef {
                    name: SqlName::parse(argument_name).ok()?,
                    ctype,
                    user_type,
                };
            }
            let parameter_count = *payload.get(at)? as usize;
            at += 1;
            if parameter_count > crate::storage::MAX_ROUTINE_ARGUMENTS {
                return None;
            }
            let mut parameters =
                [crate::storage::RoutineParameterDef::EMPTY; crate::storage::MAX_ROUTINE_ARGUMENTS];
            for parameter in parameters.iter_mut().take(parameter_count) {
                let parameter_name = take_name(&mut at)?;
                let ctype = ColType::from_code(*payload.get(at)?)?;
                at += 1;
                let user_type = match *payload.get(at)? {
                    0 => None,
                    1 => {
                        at += 1;
                        Some(
                            crate::storage::UserTypeName::from_storage(
                                SqlName::parse(take_name(&mut at)?).ok()?,
                                take_name(&mut at)?,
                            )
                            .ok()?,
                        )
                    }
                    _ => return None,
                };
                if user_type.is_none() {
                    at += 1;
                }
                let mode_code = *payload.get(at)?;
                at += 1;
                let default_len =
                    u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                at += 2;
                if default_len > crate::storage::ROUTINE_DEFAULT_MAX {
                    return None;
                }
                let default_text = core::str::from_utf8(payload.get(at..at + default_len)?).ok()?;
                at += default_len;
                let default =
                    (default_len != 0).then(|| crate::util::StackStr::from_str(default_text));
                *parameter = crate::storage::RoutineParameterDef {
                    name: SqlName::parse(parameter_name).ok()?,
                    ctype,
                    user_type,
                    mode: crate::storage::RoutineParameterMode::from_code(mode_code, default)?,
                };
            }
            let result_code = *payload.get(at)?;
            at += 1;
            let result_user_type = match *payload.get(at)? {
                0 => None,
                1 => {
                    at += 1;
                    Some(
                        crate::storage::UserTypeName::from_storage(
                            SqlName::parse(take_name(&mut at)?).ok()?,
                            take_name(&mut at)?,
                        )
                        .ok()?,
                    )
                }
                _ => return None,
            };
            if result_user_type.is_none() {
                at += 1;
            }
            let result = crate::storage::RoutineResult {
                ctype: ColType::from_code(result_code)?,
                user_type: result_user_type,
            };
            let body_len =
                u16::from_le_bytes(payload.get(at..at + 2)?.try_into().unwrap()) as usize;
            at += 2;
            if body_len > crate::storage::ROUTINE_SQL_MAX {
                return None;
            }
            let body = core::str::from_utf8(payload.get(at..at + body_len)?).ok()?;
            at += body_len;
            let attributes = crate::storage::RoutineAttributes {
                strict: match *payload.get(at)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                },
                volatility: crate::storage::RoutineVolatility::from_code(*payload.get(at + 1)?)?,
                parallel: crate::storage::RoutineParallel::from_code(*payload.get(at + 2)?)?,
                security_definer: false,
                leakproof: false,
                cost_bits: None,
                rows_bits: None,
            };
            at += 3;
            let body_kind = crate::storage::RoutineBodyKind::from_code(*payload.get(at)?)?;
            let language = crate::storage::RoutineLanguage::from_code(*payload.get(at + 1)?)?;
            let security_definer = match *payload.get(at + 2)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let leakproof = match *payload.get(at + 3)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 4;
            let mut estimates = [None; 2];
            for estimate in &mut estimates {
                *estimate = match *payload.get(at)? {
                    0 => {
                        at += 1;
                        None
                    }
                    1 => {
                        at += 1;
                        let bits = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
                        at += 8;
                        let value = f64::from_bits(bits);
                        Some((value.is_finite() && value > 0.0).then_some(bits)?)
                    }
                    _ => return None,
                };
            }
            let attributes = crate::storage::RoutineAttributes {
                security_definer,
                leakproof,
                cost_bits: estimates[0],
                rows_bits: estimates[1],
                ..attributes
            };
            let config_count = *payload.get(at)? as usize;
            at += 1;
            if config_count > crate::storage::MAX_ROUTINE_CONFIGS {
                return None;
            }
            let mut configs =
                [crate::storage::RoutineConfig::EMPTY; crate::storage::MAX_ROUTINE_CONFIGS];
            for config in &mut configs[..config_count] {
                let name = SqlName::parse(take_name(&mut at)?).ok()?;
                let len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                at += 2;
                if len > crate::storage::ROUTINE_CONFIG_VALUE_MAX {
                    return None;
                }
                let value = core::str::from_utf8(payload.get(at..at + len)?).ok()?;
                at += len;
                let value = crate::util::StackStr::from_str(value);
                if value.is_truncated() {
                    return None;
                }
                *config = crate::storage::RoutineConfig { name, value };
            }
            let mut result_columns = [crate::storage::RoutineArgumentDef::EMPTY;
                crate::storage::MAX_ROUTINE_OUTPUT_COLUMNS];
            let mut result_column_count = 0;
            let code = *payload.get(at)?;
            at += 1;
            let kind = if matches!(code, 3 | 6 | 7) {
                result_column_count = if wide_results {
                    let count =
                        u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                    at += 2;
                    count
                } else {
                    let count = *payload.get(at)? as usize;
                    at += 1;
                    count
                };
                if result_column_count > crate::storage::MAX_ROUTINE_OUTPUT_COLUMNS {
                    return None;
                }
                for column in result_columns.iter_mut().take(result_column_count) {
                    let name = take_name(&mut at)?;
                    let ctype = ColType::from_code(*payload.get(at)?)?;
                    at += 1;
                    let user_type = match *payload.get(at)? {
                        0 => None,
                        1 => {
                            at += 1;
                            Some(
                                crate::storage::UserTypeName::from_storage(
                                    SqlName::parse(take_name(&mut at)?).ok()?,
                                    take_name(&mut at)?,
                                )
                                .ok()?,
                            )
                        }
                        _ => return None,
                    };
                    if user_type.is_none() {
                        at += 1;
                    }
                    *column = crate::storage::RoutineArgumentDef {
                        name: SqlName::parse(name).ok()?,
                        ctype,
                        user_type,
                    };
                }
                crate::storage::RoutineKind::from_wire_code(code, result)?
            } else if code == 5 {
                crate::storage::RoutineKind::Aggregate(
                    crate::storage::AggregateRoutine::decode_wire(body)?,
                )
            } else {
                crate::storage::RoutineKind::from_wire_code(code, result)?
            };
            let creation_path = crate::util::StackStr::from_str(take_name(&mut at)?);
            crate::storage::validate_stored_search_path(&creation_path).ok()?;
            let encoded_dependencies = payload.get(at..)?;
            if !validate_stored_query_dependencies(encoded_dependencies) {
                return None;
            }
            let definition = crate::storage::RoutineDef {
                database: crate::storage::DatabaseOid::POSTGRES,
                created_at,
                version: created_at,
                ddl_version: created_at,
                schema: SqlName::parse(schema).ok()?,
                name: SqlName::parse(name).ok()?,
                pending_identity: None,
                pending_definition: None,
                arguments,
                argument_count,
                parameters,
                parameter_count,
                kind,
                result_columns,
                result_column_count,
                language,
                attributes,
                configs,
                config_count,
                body_kind,
                body: crate::util::StackStr::from_str(body),
                creation_path,
                ownership: crate::storage::Ownership {
                    owner,
                    pending: None,
                },
                ddl_state: crate::storage::CatalogDdlState::Absent,
            };
            if let Some(output) = decoded_routine {
                *output = Some((
                    identity,
                    definition,
                    WalStoredQueryDependencies::Encoded(encoded_dependencies),
                ));
            }
            Some(WalOp::RestoreRoutine {
                payload,
                wide_results,
            })
        }),
        KIND_SET_CAST => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let source = decode_routine_result(payload, &mut at)?;
            let target = decode_routine_result(payload, &mut at)?;
            let method = match *payload.get(at)? {
                b'f' => {
                    at += 1;
                    let oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                    at += 4;
                    if oid <= 0 {
                        return None;
                    }
                    crate::storage::CastMethod::Function(oid)
                }
                b'b' => {
                    at += 1;
                    crate::storage::CastMethod::Binary
                }
                b'i' => {
                    at += 1;
                    crate::storage::CastMethod::InOut
                }
                _ => return None,
            };
            let context = crate::storage::CastContext::from_code(*payload.get(at)?)?;
            at += 1;
            (at == payload.len()).then_some(WalOp::SetCast {
                identity,
                definition: crate::storage::CastDef {
                    database: crate::storage::DatabaseOid::POSTGRES,
                    created_at: identity.created_at(),
                    source,
                    target,
                    method,
                    context,
                    ddl_state: crate::storage::CatalogDdlState::Absent,
                },
            })
        }),
        KIND_DROP_CAST => decode_large_op(|| {
            let source = decode_routine_result(payload, &mut at)?;
            let target = decode_routine_result(payload, &mut at)?;
            (at == payload.len()).then_some(WalOp::DropCast { source, target })
        }),
        KIND_SET_OPERATOR => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let schema = SqlName::parse(take_name(&mut at)?).ok()?;
            let name = SqlName::parse(take_name(&mut at)?).ok()?;
            let signature = decode_operator_signature(payload, &mut at)?;
            let result = decode_routine_result(payload, &mut at)?;
            let function = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let commutator = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let negator = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            if function < 0 || commutator < 0 || negator < 0 {
                return None;
            }
            let flags = *payload.get(at)?;
            at += 1;
            if flags & !3 != 0 {
                return None;
            }
            let owner = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            if owner <= 0 {
                return None;
            }
            (at == payload.len()).then_some(WalOp::SetOperator {
                identity,
                definition: crate::storage::OperatorDefinition {
                    schema,
                    name,
                    signature,
                    implementation: if function == 0 {
                        crate::storage::OperatorImplementation::Shell
                    } else {
                        crate::storage::OperatorImplementation::Function {
                            routine: function,
                            result,
                        }
                    },
                    commutator: (commutator != 0).then_some(commutator),
                    negator: (negator != 0).then_some(negator),
                    hashes: flags & 1 != 0,
                    merges: flags & 2 != 0,
                    owner,
                },
            })
        }),
        KIND_DROP_OPERATOR => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let signature = decode_operator_signature(payload, &mut at)?;
            (at == payload.len()).then_some(WalOp::DropOperator {
                schema,
                name,
                signature,
            })
        }),
        KIND_SET_COLLATION => decode_large_op(|| {
            let slot = *payload.get(at)?;
            at += 1;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let schema = SqlName::parse(take_name(&mut at)?).ok()?;
            let name = SqlName::parse(take_name(&mut at)?).ok()?;
            let owner = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            if owner <= 0 {
                return None;
            }
            let provider = match *payload.get(at)? {
                b'd' => crate::storage::CollationProvider::Default,
                b'b' => crate::storage::CollationProvider::Builtin,
                b'c' => crate::storage::CollationProvider::Libc,
                b'i' => crate::storage::CollationProvider::Icu,
                _ => return None,
            };
            at += 1;
            let deterministic = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            let encoding = match *payload.get(at)? {
                u8::MAX => None,
                code => Some(crate::storage::PgEncoding::from_code(code)?),
            };
            at += 1;
            let fixed128 = |value: &str| {
                let value = StackStr::<128>::from_str(value);
                (!value.is_truncated()).then_some(value)
            };
            let collate = fixed128(take_name(&mut at)?)?;
            let ctype = fixed128(take_name(&mut at)?)?;
            let locale = fixed128(take_name(&mut at)?)?;
            let rules = fixed128(take_name(&mut at)?)?;
            let version_text = take_name(&mut at)?;
            let version = StackStr::<64>::from_str(version_text);
            if version.is_truncated() {
                return None;
            }
            let behavior = match *payload.get(at)? {
                0 => crate::storage::CollationBehavior::Bytewise,
                1 => crate::storage::CollationBehavior::Database,
                _ => return None,
            };
            at += 1;
            (at == payload.len()).then_some(WalOp::SetCollation {
                slot,
                created_at,
                definition: crate::storage::CollationDefinition {
                    schema,
                    name,
                    owner,
                    provider,
                    deterministic,
                    encoding,
                    collate,
                    ctype,
                    locale,
                    rules,
                    version,
                    behavior,
                },
            })
        }),
        KIND_DROP_COLLATION | KIND_DROP_CONVERSION => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            if at != payload.len() {
                return None;
            }
            Some(if kind == KIND_DROP_COLLATION {
                WalOp::DropCollation { schema, name }
            } else {
                WalOp::DropConversion { schema, name }
            })
        }),
        KIND_SET_CONVERSION => decode_large_op(|| {
            let slot = *payload.get(at)?;
            at += 1;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let schema = SqlName::parse(take_name(&mut at)?).ok()?;
            let name = SqlName::parse(take_name(&mut at)?).ok()?;
            let owner = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            if owner <= 0 {
                return None;
            }
            let source = crate::storage::PgEncoding::from_code(*payload.get(at)?)?;
            at += 1;
            let destination = crate::storage::PgEncoding::from_code(*payload.get(at)?)?;
            at += 1;
            let procedure = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let default = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            (at == payload.len()).then_some(WalOp::SetConversion {
                slot,
                created_at,
                definition: crate::storage::ConversionDefinition {
                    schema,
                    name,
                    owner,
                    source,
                    destination,
                    procedure,
                    default,
                },
            })
        }),
        KIND_SET_TEXT_SEARCH => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let object_kind = *payload.get(at)?;
            at += 1;
            let schema = SqlName::parse(take_name(&mut at)?).ok()?;
            let name = SqlName::parse(take_name(&mut at)?).ok()?;
            let oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let read_i32 = |at: &mut usize| {
                let value = i32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
                *at += 4;
                Some(value)
            };
            let read_behavior = |at: &mut usize| {
                let behavior = crate::storage::TextSearchDictionaryBehavior::from_code(
                    payload.get(*at..*at + 3)?.try_into().ok()?,
                )?;
                *at += 3;
                Some(behavior)
            };
            let definition = match object_kind {
                0 => crate::storage::TextSearchDefinition::Parser {
                    schema,
                    name,
                    oid,
                    start: read_i32(&mut at)?,
                    gettoken: read_i32(&mut at)?,
                    end: read_i32(&mut at)?,
                    headline: read_i32(&mut at)?,
                    lextypes: read_i32(&mut at)?,
                },
                1 => crate::storage::TextSearchDefinition::Template {
                    schema,
                    name,
                    oid,
                    init: read_i32(&mut at)?,
                    lexize: read_i32(&mut at)?,
                    kind: {
                        let kind =
                            crate::storage::TextSearchTemplateKind::from_code(*payload.get(at)?)?;
                        at += 1;
                        kind
                    },
                },
                2 => {
                    let owner = read_i32(&mut at)?;
                    let template = read_i32(&mut at)?;
                    let options = StackStr::<512>::from_str(take_name(&mut at)?);
                    if options.is_truncated() {
                        return None;
                    }
                    crate::storage::TextSearchDefinition::Dictionary {
                        schema,
                        name,
                        oid,
                        owner,
                        template,
                        options,
                        behavior: read_behavior(&mut at)?,
                    }
                }
                3 => {
                    let owner = read_i32(&mut at)?;
                    let parser = read_i32(&mut at)?;
                    let mut mappings = crate::storage::TextSearchMappings::EMPTY;
                    for token in 0..crate::storage::TEXT_SEARCH_TOKEN_TYPES {
                        let count = usize::from(*payload.get(at)?);
                        at += 1;
                        if count > crate::storage::TEXT_SEARCH_DICTIONARIES_PER_TOKEN {
                            return None;
                        }
                        mappings.counts[token] = count as u8;
                        for dictionary in mappings.dictionaries[token].iter_mut().take(count) {
                            *dictionary = read_i32(&mut at)?;
                        }
                    }
                    crate::storage::TextSearchDefinition::Configuration {
                        schema,
                        name,
                        oid,
                        owner,
                        parser,
                        mappings,
                    }
                }
                _ => return None,
            };
            (at == payload.len()).then_some(WalOp::SetTextSearch {
                slot,
                created_at,
                definition,
            })
        }),
        KIND_DROP_TEXT_SEARCH => decode_large_op(|| {
            let kind = match *payload.get(at)? {
                0 => crate::sql::ast::TextSearchObjectKind::Parser,
                1 => crate::sql::ast::TextSearchObjectKind::Template,
                2 => crate::sql::ast::TextSearchObjectKind::Dictionary,
                3 => crate::sql::ast::TextSearchObjectKind::Configuration,
                _ => return None,
            };
            at += 1;
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropTextSearch { kind, schema, name })
        }),
        KIND_SET_EVENT_TRIGGER => decode_large_op(|| {
            let slot = *payload.get(at)?;
            at += 1;
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let name = SqlName::parse(take_name(&mut at)?).ok()?;
            let event = crate::sql::ast::EventTriggerEvent::from_code(*payload.get(at)?)?;
            at += 1;
            let function = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let enabled = crate::storage::TriggerEnabled::from_code(*payload.get(at)?)?;
            at += 1;
            let owner = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let tag_count = usize::from(*payload.get(at)?);
            at += 1;
            if tag_count > crate::storage::MAX_EVENT_TRIGGER_TAGS {
                return None;
            }
            let mut tag_values = [""; crate::storage::MAX_EVENT_TRIGGER_TAGS];
            for tag in tag_values.iter_mut().take(tag_count) {
                *tag = take_name(&mut at)?;
            }
            let tags = crate::storage::EventTriggerTags::parse(&tag_values[..tag_count]).ok()?;
            (at == payload.len()).then_some(WalOp::SetEventTrigger {
                slot,
                created_at,
                definition: crate::storage::EventTriggerDefinition {
                    name,
                    event,
                    function,
                    tags,
                    enabled,
                    ownership: crate::storage::Ownership {
                        owner,
                        pending: None,
                    },
                },
            })
        }),
        KIND_DROP_EVENT_TRIGGER => decode_large_op(|| {
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropEventTrigger { name })
        }),
        KIND_SET_OPERATOR_FAMILY => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let schema = SqlName::parse(take_name(&mut at)?).ok()?;
            let name = SqlName::parse(take_name(&mut at)?).ok()?;
            let owner = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            if owner <= 0 {
                return None;
            }
            let operator_count = usize::from(*payload.get(at)?);
            at += 1;
            if operator_count > crate::storage::MAX_OPERATOR_FAMILY_MEMBERS {
                return None;
            }
            let mut operators = [crate::storage::OperatorFamilyOperator::EMPTY;
                crate::storage::MAX_OPERATOR_FAMILY_MEMBERS];
            for member in &mut operators[..operator_count] {
                let strategy =
                    crate::sql::ast::BtreeStrategy::from_number(u32::from(*payload.get(at)?))?;
                at += 1;
                let left = decode_routine_result(payload, &mut at)?;
                let right = decode_routine_result(payload, &mut at)?;
                let operator = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                if operator <= 0 {
                    return None;
                }
                *member = crate::storage::OperatorFamilyOperator {
                    used: true,
                    strategy,
                    left,
                    right,
                    operator,
                };
            }
            let function_count = usize::from(*payload.get(at)?);
            at += 1;
            if function_count > crate::storage::MAX_OPERATOR_FAMILY_MEMBERS {
                return None;
            }
            let mut functions = [crate::storage::OperatorFamilyFunction::EMPTY;
                crate::storage::MAX_OPERATOR_FAMILY_MEMBERS];
            for member in &mut functions[..function_count] {
                let left = decode_routine_result(payload, &mut at)?;
                let right = decode_routine_result(payload, &mut at)?;
                let function = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                if function <= 0 {
                    return None;
                }
                *member = crate::storage::OperatorFamilyFunction {
                    used: true,
                    left,
                    right,
                    function,
                };
            }
            if at != payload.len() {
                return None;
            }
            let definition = crate::storage::OperatorFamilyDefinition {
                schema,
                name,
                owner,
                operators,
                functions,
            };
            if let Some(output) = decoded_operator_family {
                *output = Some((identity, definition));
            }
            Some(WalOp::RestoreOperatorFamily(payload))
        }),
        KIND_DROP_OPERATOR_FAMILY | KIND_DROP_OPERATOR_CLASS => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            if at != payload.len() {
                return None;
            }
            Some(if kind == KIND_DROP_OPERATOR_FAMILY {
                WalOp::DropOperatorFamily { schema, name }
            } else {
                WalOp::DropOperatorClass { schema, name }
            })
        }),
        KIND_SET_OPERATOR_CLASS => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let schema = SqlName::parse(take_name(&mut at)?).ok()?;
            let name = SqlName::parse(take_name(&mut at)?).ok()?;
            let owner = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            if owner <= 0 {
                return None;
            }
            let family = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            if family <= 0 {
                return None;
            }
            let input = decode_routine_result(payload, &mut at)?;
            let storage = decode_routine_result(payload, &mut at)?;
            let default = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            let operator_count = usize::from(*payload.get(at)?);
            at += 1;
            if operator_count > crate::storage::MAX_OPERATOR_FAMILY_MEMBERS {
                return None;
            }
            let mut operators = [crate::storage::OperatorFamilyOperator::EMPTY;
                crate::storage::MAX_OPERATOR_FAMILY_MEMBERS];
            for member in &mut operators[..operator_count] {
                let strategy =
                    crate::sql::ast::BtreeStrategy::from_number(u32::from(*payload.get(at)?))?;
                at += 1;
                let left = decode_routine_result(payload, &mut at)?;
                let right = decode_routine_result(payload, &mut at)?;
                let operator = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                if operator <= 0 {
                    return None;
                }
                *member = crate::storage::OperatorFamilyOperator {
                    used: true,
                    strategy,
                    left,
                    right,
                    operator,
                };
            }
            let function_count = usize::from(*payload.get(at)?);
            at += 1;
            if function_count > crate::storage::MAX_OPERATOR_FAMILY_MEMBERS {
                return None;
            }
            let mut functions = [crate::storage::OperatorFamilyFunction::EMPTY;
                crate::storage::MAX_OPERATOR_FAMILY_MEMBERS];
            for member in &mut functions[..function_count] {
                let left = decode_routine_result(payload, &mut at)?;
                let right = decode_routine_result(payload, &mut at)?;
                let function = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                if function <= 0 {
                    return None;
                }
                *member = crate::storage::OperatorFamilyFunction {
                    used: true,
                    left,
                    right,
                    function,
                };
            }
            if at != payload.len() {
                return None;
            }
            let definition = crate::storage::OperatorClassDefinition {
                schema,
                name,
                owner,
                family,
                input,
                storage,
                default,
                operators,
                functions,
            };
            if let Some(output) = decoded_operator_class {
                *output = Some((identity, definition));
            }
            Some(WalOp::RestoreOperatorClass(payload))
        }),
        KIND_DROP_ROUTINE => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let argument_signature = payload.get(at..)?;
            at = payload.len();
            if at != payload.len() {
                return None;
            }
            Some(WalOp::DropRoutine {
                identity,
                schema,
                name,
                argument_signature,
            })
        }),
        KIND_ALTER_ROUTINE_IDENTITY => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let signature_start = at;
            let count = *payload.get(at)? as usize;
            at += 1;
            for _ in 0..count {
                at += 2;
                match *payload.get(at - 1)? {
                    0 => {}
                    1 => {
                        let _ = take_name(&mut at)?;
                        let _ = take_name(&mut at)?;
                    }
                    _ => return None,
                }
            }
            let argument_signature = payload.get(signature_start..at)?;
            let new_schema = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::AlterRoutineIdentity {
                identity,
                schema,
                name,
                argument_signature,
                new_schema,
                new_name,
            })
        }),
        KIND_ALTER_DOMAIN_IDENTITY => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let new_schema = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::AlterDomainIdentity {
                schema,
                name,
                new_schema,
                new_name,
            })
        }),
        KIND_ALTER_ENUM_IDENTITY => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let new_schema = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::AlterEnumIdentity {
                schema,
                name,
                new_schema,
                new_name,
            })
        }),
        KIND_ALTER_COMPOSITE_IDENTITY => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let new_schema = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::AlterCompositeIdentity {
                schema,
                name,
                new_schema,
                new_name,
            })
        }),
        KIND_CREATE_SCHEMA => decode_large_op(|| {
            let identity = crate::storage::SchemaIdentity::parse(u64::from_le_bytes(
                payload.get(at..at + 8)?.try_into().ok()?,
            ))?;
            at += 8;
            if identity.is_initial_public() {
                return None;
            }
            let name = take_name(&mut at)?;
            let _ = crate::storage::SqlName::parse(name).ok()?;
            (at == payload.len() && !name.is_empty())
                .then_some(WalOp::CreateSchema { identity, name })
        }),
        KIND_DROP_SCHEMA => decode_large_op(|| {
            let identity = crate::storage::SchemaIdentity::parse(u64::from_le_bytes(
                payload.get(at..at + 8)?.try_into().ok()?,
            ))?;
            at += 8;
            let name = take_name(&mut at)?;
            let _ = crate::storage::SqlName::parse(name).ok()?;
            (at == payload.len() && !name.is_empty())
                .then_some(WalOp::DropSchema { identity, name })
        }),
        KIND_RENAME_SCHEMA => decode_large_op(|| {
            let identity = crate::storage::SchemaIdentity::parse(u64::from_le_bytes(
                payload.get(at..at + 8)?.try_into().ok()?,
            ))?;
            at += 8;
            let name = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            let _ = crate::storage::SqlName::parse(name).ok()?;
            let _ = crate::storage::SqlName::parse(new_name).ok()?;
            (at == payload.len() && !name.is_empty() && !new_name.is_empty() && name != new_name)
                .then_some(WalOp::RenameSchema {
                    identity,
                    name,
                    new_name,
                })
        }),
        KIND_UPSERT_EXTENSION => decode_large_op(|| {
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let name = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let version = take_name(&mut at)?;
            let relocatable = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            let owner = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::UpsertExtension {
                name,
                schema,
                version,
                relocatable,
                owner,
                created_at,
            })
        }),
        KIND_DROP_EXTENSION => decode_large_op(|| {
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropExtension { name })
        }),
        KIND_SET_EXTENSION_DEPENDENCY => decode_large_op(|| {
            let extension = take_name(&mut at)?;
            let class = *payload.get(at)?;
            at += 1;
            let class = crate::storage::AccessClass::from_u8(class)?;
            let object_oid = if class == crate::storage::AccessClass::Routine {
                let oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                oid
            } else {
                0
            };
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let kind = crate::storage::ExtensionDependencyKind::from_u8(*payload.get(at)?)?;
            let exists = match *payload.get(at + 1)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 2;
            (at == payload.len()).then_some(WalOp::SetExtensionDependency {
                extension,
                class,
                object_oid,
                schema,
                name,
                kind,
                exists,
            })
        }),
        KIND_SET_TABLE_SCHEMA => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let new_schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::SetTableSchema {
                schema,
                name,
                new_schema,
            })
        }),
        KIND_SET_SEQUENCE_SCHEMA => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let new_schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::SetSequenceSchema {
                identity,
                schema,
                name,
                new_schema,
            })
        }),
        KIND_RENAME_SEQUENCE => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::RenameSequence {
                identity,
                schema,
                name,
                new_name,
            })
        }),
        KIND_SET_VIEW_SCHEMA => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let new_schema = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::SetViewSchema {
                schema,
                name,
                new_schema,
            })
        }),
        KIND_SET_EXTENSION_CONFIG => decode_large_op(|| {
            let extension = take_name(&mut at)?;
            let ordinal = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let relation_kind =
                crate::storage::ExtensionConfigRelationKind::from_u8(*payload.get(at)?)?;
            at += 1;
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let condition_len =
                u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
            at += 2;
            let condition = core::str::from_utf8(payload.get(at..at + condition_len)?).ok()?;
            at += condition_len;
            let exists = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            (at == payload.len()).then_some(WalOp::SetExtensionConfig {
                extension,
                ordinal,
                relation_kind,
                schema,
                name,
                condition,
                exists,
            })
        }),
        KIND_DROP_FK => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let fk_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropTableFk {
                schema,
                table,
                fk_name,
            })
        }),
        KIND_ANALYZE => decode_large_op(|| {
            let table = take_name(&mut at)?;
            let schema = take_name(&mut at)?;
            let origin = match *payload.get(at)? {
                0 => crate::storage::StatisticsOrigin::Analyze,
                1 => crate::storage::StatisticsOrigin::Definition,
                2 => crate::storage::StatisticsOrigin::RelationCounts,
                _ => return None,
            };
            at += 1;
            let encoded = payload.get(at..)?;
            validate_table_statistics_payload(encoded)?;
            Some(WalOp::Analyze {
                schema,
                table,
                statistics: WalTableStatistics::Encoded(encoded),
                origin,
            })
        }),
        KIND_SET_EXTENDED_STATISTICS => decode_large_op(|| {
            let created_at = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
            at += 8;
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let table_schema = take_name(&mut at)?;
            let table = take_name(&mut at)?;
            let target_raw = i16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let target = match target_raw {
                -1 => None,
                0..=10_000 => Some(target_raw as u16),
                _ => return None,
            };
            let kinds = *payload.get(at)?;
            at += 1;
            let expression_only = match *payload.get(at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 1;
            if (expression_only && kinds != 0)
                || (!expression_only
                    && crate::sql::ast::StatisticsKinds::from_code(kinds).is_none())
            {
                return None;
            }
            let key_count = *payload.get(at)? as usize;
            at += 1;
            if key_count == 0 || key_count > crate::storage::MAX_EXTENDED_STATISTICS_KEYS {
                return None;
            }
            let mut keys =
                [WalExtendedStatisticsKey::EMPTY; crate::storage::MAX_EXTENDED_STATISTICS_KEYS];
            for key in &mut keys[..key_count] {
                *key = match *payload.get(at)? {
                    0 => {
                        at += 1;
                        let column = take_name(&mut at)?;
                        WalExtendedStatisticsKey::Column(column)
                    }
                    1 => {
                        at += 1;
                        let length =
                            u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                        at += 2;
                        let expression =
                            core::str::from_utf8(payload.get(at..at + length)?).ok()?;
                        at += length;
                        WalExtendedStatisticsKey::Expression(expression)
                    }
                    _ => return None,
                };
            }
            (at == payload.len()).then_some(WalOp::SetExtendedStatistics {
                created_at,
                schema,
                name,
                table_schema,
                table,
                target,
                kinds,
                expression_only,
                keys,
                key_count,
            })
        }),
        KIND_DROP_EXTENDED_STATISTICS => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropExtendedStatistics { schema, name })
        }),
        // Statistics of earlier formats (hashed MCV items, approximate
        // estimators) are rejected; ANALYZE computes them again.
        KIND_ANALYZE_EXTENDED_STATISTICS | KIND_ANALYZE_EXTENDED_STATISTICS_V2 => None,
        KIND_ANALYZE_EXTENDED_STATISTICS_V3 => decode_large_op(|| {
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let encoded = payload.get(at..)?;
            let decoded = decode_extended_statistics_data(encoded)?;
            if WalExtendedStatisticsData::Captured(&decoded).encoded_len() != encoded.len() {
                return None;
            }
            Some(WalOp::AnalyzeExtendedStatistics {
                schema,
                name,
                statistics: WalExtendedStatisticsData::Encoded(encoded),
            })
        }),
        KIND_UPSERT_ROLE => decode_large_op(|| {
            let oid = crate::storage::RoleOid::parse(i32::from_le_bytes(
                payload.get(at..at + 4)?.try_into().ok()?,
            ))?;
            at += 4;
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            if slot == u16::MAX || (slot == 0) != (oid == crate::storage::RoleOid::BOOTSTRAP) {
                return None;
            }
            let name = take_name(&mut at)?;
            let flags = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            if flags & !0x01ff != 0 {
                return None;
            }
            let connection_limit = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let credential_kind = *payload.get(at)?;
            at += 1;
            let password = match credential_kind {
                0 => None,
                1 => {
                    let salt_len = usize::from(*payload.get(at)?);
                    at += 1;
                    let salt =
                        crate::pg::auth::ScramSalt::from_bytes(payload.get(at..at + salt_len)?)?;
                    at += salt_len;
                    let stored_key = payload.get(at..at + 32)?.try_into().ok()?;
                    at += 32;
                    let server_key = payload.get(at..at + 32)?.try_into().ok()?;
                    at += 32;
                    let iterations = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                    at += 4;
                    (iterations != 0).then_some(crate::storage::RoleCredential::Scram(
                        crate::pg::auth::ScramServer {
                            salt,
                            stored_key,
                            server_key,
                            iterations,
                        },
                    ))
                }
                2 => {
                    let hash: [u8; 32] = payload.get(at..at + 32)?.try_into().ok()?;
                    at += 32;
                    hash.iter().all(u8::is_ascii_hexdigit).then_some(
                        crate::storage::RoleCredential::Md5(crate::storage::Md5Verifier { hash }),
                    )
                }
                _ => return None,
            };
            let valid_until = take_name(&mut at)?;
            let password_present = flags & (1 << 7) != 0;
            let valid_until_present = flags & (1 << 8) != 0;
            if at != payload.len()
                || valid_until.len() > crate::storage::ROLE_VALID_UNTIL_MAX
                || (password_present != password.is_some())
                || (valid_until_present == valid_until.is_empty())
            {
                return None;
            }
            Some(WalOp::UpsertRole {
                oid,
                slot,
                name,
                attributes: RoleAttributes {
                    superuser: flags & 1 != 0,
                    inherit: flags & (1 << 1) != 0,
                    create_role: flags & (1 << 2) != 0,
                    create_database: flags & (1 << 3) != 0,
                    can_login: flags & (1 << 4) != 0,
                    replication: flags & (1 << 5) != 0,
                    bypass_row_level_security: flags & (1 << 6) != 0,
                    connection_limit,
                    password,
                    valid_until: valid_until_present
                        .then(|| crate::util::StackStr::from_str(valid_until)),
                },
            })
        }),
        KIND_DROP_ROLE => decode_large_op(|| {
            let name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::DropRole { name })
        }),
        KIND_RENAME_ROLE => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let new_name = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::RenameRole { name, new_name })
        }),
        KIND_UPSERT_ROLE_MEMBERSHIP => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            crate::storage::Storage::require_membership_identity(identity).ok()?;
            let mut take_role = || {
                let oid = crate::storage::RoleOid::parse(i32::from_le_bytes(
                    payload.get(at..at + 4)?.try_into().ok()?,
                ))?;
                at += 4;
                Some(oid)
            };
            let role = take_role()?;
            let member = take_role()?;
            let grantor = take_role()?;
            let flags = *payload.get(at)?;
            at += 1;
            if at != payload.len() || flags & !0x07 != 0 {
                return None;
            }
            Some(WalOp::UpsertRoleMembership {
                identity,
                role,
                member,
                grantor,
                options: crate::storage::RoleMembershipOptions {
                    admin: flags & 1 != 0,
                    inherit: flags & 2 != 0,
                    set: flags & 4 != 0,
                },
            })
        }),
        KIND_DROP_ROLE_MEMBERSHIP => decode_large_op(|| {
            let identity = take_catalog_position(payload, &mut at)?;
            crate::storage::Storage::require_membership_identity(identity).ok()?;
            (at == payload.len()).then_some(WalOp::DropRoleMembership { identity })
        }),
        KIND_SET_ROLE_SETTING => decode_large_op(|| {
            let flags = *payload.get(at)?;
            at += 1;
            if flags & !0x07 != 0 || flags & 0x02 == 0 && flags & 0x01 == 0 {
                return None;
            }
            let role = if flags & 0x02 != 0 {
                Some(take_name(&mut at)?)
            } else {
                None
            };
            let database = if flags & 0x01 != 0 {
                let oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                Some(oid)
            } else {
                None
            };
            let name = take_name(&mut at)?;
            let value = if flags & 0x04 != 0 {
                let len = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                at += 2;
                let value = core::str::from_utf8(payload.get(at..at + len)?).ok()?;
                at += len;
                Some(value)
            } else {
                None
            };
            (at == payload.len()).then_some(WalOp::SetRoleSetting {
                role,
                database,
                name,
                value,
            })
        }),
        KIND_SET_SYSTEM_SETTING => decode_large_op(|| {
            let name = take_name(&mut at)?;
            let present = *payload.get(at)?;
            at += 1;
            let value = match present {
                0 => None,
                1 => {
                    let len =
                        u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
                    at += 2;
                    let value = core::str::from_utf8(payload.get(at..at + len)?).ok()?;
                    at += len;
                    Some(value)
                }
                _ => return None,
            };
            (at == payload.len()).then_some(WalOp::SetSystemSetting { name, value })
        }),
        KIND_SET_OBJECT_OWNER => decode_large_op(|| {
            let class = *payload.get(at)?;
            at += 1;
            crate::storage::AccessClass::from_u8(class)?;
            let object_oid = if access_class_has_oid(class) {
                let object_oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                object_oid
            } else {
                0
            };
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let owner = take_name(&mut at)?;
            (at == payload.len()).then_some(WalOp::SetObjectOwner {
                class,
                object_oid,
                schema,
                name,
                owner,
            })
        }),
        KIND_SET_OBJECT_ACL => decode_large_op(|| {
            let class = *payload.get(at)?;
            at += 1;
            let class = crate::storage::AccessClass::from_u8(class)?;
            let object_oid = if access_class_has_oid(class as u8) {
                let object_oid = i32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
                at += 4;
                object_oid
            } else {
                0
            };
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let grantee = take_name(&mut at)?;
            let grantor = take_name(&mut at)?;
            let privileges = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let grant_options = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let order = core::num::NonZeroU64::new(u64::from_le_bytes(
                payload.get(at..at + 8)?.try_into().ok()?,
            ))?;
            at += 8;
            if privileges & !crate::storage::all_object_privileges(class).0 != 0
                || grant_options & !privileges != 0
            {
                return None;
            }
            (at == payload.len()).then_some(WalOp::SetObjectAcl {
                class: class as u8,
                object_oid,
                schema,
                name,
                grantee,
                grantor,
                privileges: crate::storage::PrivilegeSet(privileges),
                grant_options: crate::storage::PrivilegeSet(grant_options),
                order,
            })
        }),
        KIND_SET_COLUMN_ACL => decode_large_op(|| {
            let class = *payload.get(at)?;
            at += 1;
            let class = crate::storage::AccessClass::from_u8(class)?;
            if !matches!(
                class,
                crate::storage::AccessClass::Table
                    | crate::storage::AccessClass::View
                    | crate::storage::AccessClass::MaterializedView
            ) {
                return None;
            }
            let schema = take_name(&mut at)?;
            let name = take_name(&mut at)?;
            let column = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let grantee = take_name(&mut at)?;
            let grantor = take_name(&mut at)?;
            let privileges = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let grant_options = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            let allowed = crate::storage::PrivilegeSet::SELECT
                .union(crate::storage::PrivilegeSet::INSERT)
                .union(crate::storage::PrivilegeSet::UPDATE)
                .union(crate::storage::PrivilegeSet::REFERENCES);
            if privileges & !allowed.0 != 0 || grant_options & !privileges != 0 {
                return None;
            }
            (at == payload.len()).then_some(WalOp::SetColumnAcl {
                class: class as u8,
                schema,
                name,
                column,
                grantee,
                grantor,
                privileges: crate::storage::PrivilegeSet(privileges),
                grant_options: crate::storage::PrivilegeSet(grant_options),
            })
        }),
        KIND_SET_PARTITION_TRIGGER => decode_large_op(|| {
            let flags = *payload.first()?;
            if flags == 0 || flags & !3 != 0 {
                return None;
            }
            let mut at = 1;
            let mut take = || -> Option<crate::storage::PartitionTriggerImage> {
                let creation = crate::storage::CatalogIdentity::parse(u64::from(
                    u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?),
                ))?;
                at += 4;
                let trigger = crate::storage::CatalogPosition::decode(payload.get(at..at + 10)?)?;
                crate::storage::CatalogIdentity::parse(trigger.created_at())?;
                at += 10;
                let table = crate::storage::CatalogPosition::decode(payload.get(at..at + 10)?)?;
                at += 10;
                let enabled = crate::storage::TriggerEnabled::from_code(*payload.get(at)?)?;
                at += 1;
                Some(crate::storage::PartitionTriggerImage {
                    creation,
                    trigger,
                    table,
                    enabled,
                })
            };
            let expected = if flags & 1 != 0 { Some(take()?) } else { None };
            let image = if flags & 2 != 0 { Some(take()?) } else { None };
            (at == payload.len()
                && expected != image
                && !expected.zip(image).is_some_and(|(old, new)| {
                    old.trigger.slot() != new.trigger.slot() || old.table.slot() != new.table.slot()
                }))
            .then_some(WalOp::SetPartitionTrigger { expected, image })
        }),
        KIND_CATALOG_RESERVATION => decode_large_op(|| {
            let value = u64::from_le_bytes(payload.try_into().ok()?);
            Some(WalOp::ReserveCatalogSequence(core::num::NonZeroU64::new(
                value,
            )?))
        }),
        KIND_SET_DEFAULT_ACL => decode_large_op(|| {
            let slot = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?);
            at += 2;
            if slot == u16::MAX {
                return None;
            }
            let flags = *payload.get(at)?;
            at += 1;
            if flags == 0 || flags & !3 != 0 {
                return None;
            }
            let expected = if flags & 1 != 0 {
                Some(take_default_acl_image(payload, &mut at)?)
            } else {
                None
            };
            let image = if flags & 2 != 0 {
                Some(take_default_acl_image(payload, &mut at)?)
            } else {
                None
            };
            (at == payload.len() && expected != image).then_some(WalOp::SetDefaultAcl {
                slot,
                expected,
                image,
            })
        }),
        KIND_SET_BUILTIN_ROUTINE => decode_large_op(|| {
            let database = i32::from_le_bytes(payload.get(..4)?.try_into().ok()?);
            crate::storage::DatabaseOid::parse(database)?;
            let routine = crate::storage::BuiltinRoutineOid::parse(i32::from_le_bytes(
                payload.get(4..8)?.try_into().ok()?,
            ))?;
            let image = WalBuiltinRoutineImage::Encoded(payload.get(8..)?);
            image.materialize(routine)?;
            Some(WalOp::SetBuiltinRoutine {
                database,
                routine,
                image,
            })
        }),
        KIND_SET_RELATION_INDEX_HINT => decode_large_op(|| {
            let position = crate::storage::CatalogPosition::decode(payload.get(..10)?)?;
            if payload.len() != 11 {
                return None;
            }
            let has_index = match payload[10] {
                0 => false,
                1 => true,
                _ => return None,
            };
            Some(WalOp::SetRelationIndexHint {
                position,
                has_index,
            })
        }),
        KIND_PREPARED_CATALOG_ROW => decode_large_op(|| {
            use core::num::{NonZeroU32, NonZeroUsize};
            let database = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?);
            let database = if database == 0 {
                None
            } else {
                Some(crate::storage::DatabaseOid::parse(database as i32)?)
            };
            let relation =
                NonZeroU32::new(u32::from_le_bytes(payload.get(4..8)?.try_into().ok()?))?;
            let key_length = NonZeroUsize::new(u32::from_le_bytes(
                payload.get(8..12)?.try_into().ok()?,
            ) as usize)?
            .get();
            let count = u32::from_le_bytes(payload.get(12..16)?.try_into().ok()?);
            let row_length = u32::from_le_bytes(payload.get(16..20)?.try_into().ok()?) as usize;
            let root = core::num::NonZeroU64::new(u64::from_le_bytes(
                payload.get(20..28)?.try_into().ok()?,
            ));
            let key_end = 28usize.checked_add(key_length)?;
            let row_end = key_end.checked_add(row_length)?;
            if row_end != payload.len() {
                return None;
            }
            let key = payload.get(28..key_end)?;
            let before = match (NonZeroU32::new(count), row_length) {
                (None, 0) if root.is_none() => None,
                (Some(count), length) if length > 0 && (root.is_none() || count.get() == 1) => {
                    Some(crate::storage::CatalogRowImage {
                        bytes: payload.get(key_end..row_end)?,
                        count,
                        root,
                    })
                }
                _ => return None,
            };
            Some(WalOp::PreparedCatalogRow {
                relation: crate::storage::CatalogRelationIdentity { database, relation },
                row: crate::storage::HistoricalCatalogRow { key, before },
            })
        }),
        KIND_SET_PARAMETER_ACL => decode_large_op(|| {
            let parameter = take_name(&mut at)?;
            crate::sql::ast::ParameterName::parse(parameter)?;
            let expected = u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let expected = if expected == 0 {
                None
            } else {
                Some(crate::storage::ParameterAclOid::parse(expected)?)
            };
            let present = *payload.get(at)?;
            at += 1;
            let image = match present {
                0 => None,
                1 => {
                    let oid = crate::storage::ParameterAclOid::parse(u32::from_le_bytes(
                        payload.get(at..at + 4)?.try_into().ok()?,
                    ))?;
                    at += 4;
                    let count =
                        u32::from_le_bytes(payload.get(at..at + 4)?.try_into().ok()?) as usize;
                    at += 4;
                    let end = count
                        .checked_mul(crate::storage::ParameterAclGrant::BYTES)?
                        .checked_add(at)?;
                    let grants = crate::storage::ParameterAclGrants::parse(payload.get(at..end)?)?;
                    at = end;
                    Some(crate::storage::ParameterAclImage::new(oid, grants)?)
                }
                _ => return None,
            };
            (at == payload.len()).then_some(WalOp::SetParameterAcl {
                parameter,
                expected,
                image,
            })
        }),
        _ => None,
    }
}

pub(crate) fn encoded_default_len(d: &Option<OwnedDatum>) -> usize {
    1 + match d {
        None | Some(OwnedDatum::Null) => 0,
        Some(OwnedDatum::Bool(_)) => 1,
        Some(OwnedDatum::Char(_)) => 1,
        Some(OwnedDatum::Int4(_)) | Some(OwnedDatum::Oid(_)) | Some(OwnedDatum::Cid(_)) => 4,
        Some(OwnedDatum::Tid(_)) => 6,
        Some(OwnedDatum::Int8(_))
        | Some(OwnedDatum::Xid8(_))
        | Some(OwnedDatum::PgLsn(_))
        | Some(OwnedDatum::Money(_))
        | Some(OwnedDatum::Float8(_)) => 8,
        Some(OwnedDatum::AclItem { len, .. }) => 1 + *len as usize,
        Some(OwnedDatum::Snapshot { len, .. }) => 2 + *len as usize,
        Some(OwnedDatum::Regtype { len, .. }) => 5 + *len as usize,
        Some(OwnedDatum::RegObject { len, .. }) => 9 + *len as usize,
        Some(OwnedDatum::Date(_)) => 4,
        Some(OwnedDatum::Timestamp(_))
        | Some(OwnedDatum::Timestamptz(_))
        | Some(OwnedDatum::Time(_)) => 8,
        Some(OwnedDatum::Timetz(..)) => 12,
        Some(OwnedDatum::Interval(_)) | Some(OwnedDatum::Uuid(_)) => 16,
        Some(OwnedDatum::Text { len, .. }) => 1 + *len as usize,
        Some(OwnedDatum::PgNodeTree { len, .. }) => 1 + *len as usize,
        Some(OwnedDatum::JsonPath { len, .. }) => 1 + *len as usize,
        Some(OwnedDatum::Geometry { len, .. }) => 2 + *len as usize,
        Some(OwnedDatum::TextSearch { len, .. }) => 2 + *len as usize,
        Some(OwnedDatum::Numeric { nbytes, .. }) => 6 + *nbytes as usize,
        Some(OwnedDatum::Inet(_)) | Some(OwnedDatum::Cidr(_)) => 18,
        Some(OwnedDatum::Macaddr(_)) => 6,
        Some(OwnedDatum::Macaddr8(_)) => 8,
        // slot(2) + sort(8) + len(1) + label bytes.
        Some(OwnedDatum::Enum { label, member, .. }) => {
            crate::storage::TypeCreation::ENCODED_BYTES
                + 8
                + 1
                + usize::from(member.is_some()) * 4
                + label.as_str().len()
        }
        Some(OwnedDatum::Json { len, .. }) | Some(OwnedDatum::Bit { len, .. }) => 2 + *len as usize,
        Some(OwnedDatum::Bytea { len, .. }) => 1 + *len as usize,
        Some(OwnedDatum::Array { len, .. }) => {
            1 + crate::storage::CACHED_ARRAY_ELEMENT_BYTES + *len as usize
        }
        Some(OwnedDatum::Int2Vector { len, .. }) | Some(OwnedDatum::OidVector { len, .. }) => {
            5 + *len as usize
        }
        Some(OwnedDatum::Range { len, .. }) => 3 + *len as usize,
    }
}

fn encoded_view_default_len(default: crate::storage::ColumnDefault) -> usize {
    match default {
        crate::storage::ColumnDefault::None => 1,
        crate::storage::ColumnDefault::Constant { value, expression } => {
            1 + encoded_default_len(&Some(value)) + 2 + expression.as_str().len()
        }
        crate::storage::ColumnDefault::Expression(expression) => 1 + 2 + expression.as_str().len(),
        crate::storage::ColumnDefault::Generated { .. } => {
            unreachable!("view columns cannot carry generated expressions")
        }
    }
}

/// A view column default followed, when present, by its `pg_attrdef` stamp.
fn encoded_view_column_default_len(default: crate::storage::ColumnDefault) -> usize {
    encoded_view_default_len(default)
        + if matches!(default, crate::storage::ColumnDefault::None) {
            0
        } else {
            crate::storage::ConstraintIdentity::ENCODED_BYTES
        }
}

fn decode_view_column_default(
    payload: &[u8],
    at: &mut usize,
) -> Option<(
    crate::storage::ColumnDefault,
    Option<crate::storage::ConstraintIdentity>,
)> {
    let default = decode_view_default(payload, at)?;
    if matches!(default, crate::storage::ColumnDefault::None) {
        return Some((default, None));
    }
    let bytes = payload.get(*at..*at + crate::storage::ConstraintIdentity::ENCODED_BYTES)?;
    *at += crate::storage::ConstraintIdentity::ENCODED_BYTES;
    let identity = crate::storage::ConstraintIdentity::from_le_bytes(bytes.try_into().ok()?)?;
    Some((default, Some(identity)))
}

fn append_view_columns(
    buffer: &mut FixedBuf,
    columns: &crate::storage::ViewColumns,
    default_inputs: &[u8],
) -> bool {
    buffer.append(&(columns.len() as u16).to_le_bytes())
        && buffer.append(&[u8::from(columns.has_aliases())])
        && columns.names().iter().enumerate().all(|(index, name)| {
            let default = columns.default_at(index).expect("view column exists");
            name.as_str().len() <= u8::MAX as usize
                && buffer.append(&[name.as_str().len() as u8])
                && buffer.append(name.as_str().as_bytes())
                && buffer.append(&columns.types()[index].to_le_bytes())
                && append_view_default(buffer, default)
                && (matches!(default, crate::storage::ColumnDefault::None)
                    || columns
                        .default_identity(index)
                        .is_some_and(|identity| buffer.append(&identity.to_le_bytes())))
        })
        && u32::try_from(default_inputs.len()).is_ok()
        && buffer.append(&(default_inputs.len() as u32).to_le_bytes())
        && buffer.append(default_inputs)
}

fn take_view_column_type(payload: &[u8], at: &mut usize) -> Option<crate::storage::ViewColumnType> {
    let bytes = payload.get(*at..*at + crate::storage::ViewColumnType::ENCODED_BYTES)?;
    *at += crate::storage::ViewColumnType::ENCODED_BYTES;
    crate::storage::ViewColumnType::from_le_bytes(bytes.try_into().ok()?)
}

fn decode_view_columns(payload: &[u8]) -> Option<(crate::storage::ViewColumns, &[u8])> {
    let count = u16::from_le_bytes(payload.get(..2)?.try_into().ok()?) as usize;
    let mut at = 2;
    if count > crate::storage::MAX_COLUMNS {
        return None;
    }
    let aliases = match *payload.get(at)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    at += 1;
    let mut names = [""; crate::storage::MAX_COLUMNS];
    let mut types = [crate::storage::ViewColumnType::PLACEHOLDER; crate::storage::MAX_COLUMNS];
    let mut default_indexes = [0usize; crate::storage::MAX_VIEW_DEFAULTS];
    let mut defaults = [crate::storage::ColumnDefault::NONE; crate::storage::MAX_VIEW_DEFAULTS];
    let mut identities = [None; crate::storage::MAX_VIEW_DEFAULTS];
    let mut default_count = 0usize;
    for (index, name) in names[..count].iter_mut().enumerate() {
        let len = *payload.get(at)? as usize;
        at += 1;
        *name = core::str::from_utf8(payload.get(at..at + len)?).ok()?;
        at += len;
        types[index] = take_view_column_type(payload, &mut at)?;
        let (default, identity) = decode_view_column_default(payload, &mut at)?;
        if !matches!(default, crate::storage::ColumnDefault::None) {
            if default_count == defaults.len() {
                return None;
            }
            default_indexes[default_count] = index;
            defaults[default_count] = default;
            identities[default_count] = identity;
            default_count += 1;
        }
    }
    let inputs = take_stored_type_inputs(payload, &mut at)?;
    if at != payload.len() {
        return None;
    }
    let mut columns = crate::storage::ViewColumns::from_names(&names[..count], &types[..count])
        .ok()?
        .with_aliases(aliases);
    for index in 0..default_count {
        columns = columns
            .with_default(default_indexes[index], defaults[index])
            .ok()?
            .with_default_identity(default_indexes[index], identities[index]?)?;
    }
    crate::storage::validate_constraint_identities(columns.default_identities()).ok()?;
    Some((columns, inputs))
}

fn append_view_default(buffer: &mut FixedBuf, default: crate::storage::ColumnDefault) -> bool {
    match default {
        crate::storage::ColumnDefault::None => buffer.append(&[0]),
        crate::storage::ColumnDefault::Constant { value, expression } => {
            let bytes = expression.as_str().as_bytes();
            buffer.append(&[1])
                && append_default(buffer, &Some(value))
                && buffer.append(&(bytes.len() as u16).to_le_bytes())
                && buffer.append(bytes)
        }
        crate::storage::ColumnDefault::Expression(expression) => {
            let bytes = expression.as_str().as_bytes();
            let tag = if crate::sql::enum_values::checks::is_bound(expression.as_str()) {
                3
            } else {
                2
            };
            buffer.append(&[tag])
                && buffer.append(&(bytes.len() as u16).to_le_bytes())
                && buffer.append(bytes)
        }
        crate::storage::ColumnDefault::Generated { .. } => {
            unreachable!("view columns cannot carry generated expressions")
        }
    }
}

fn decode_view_default(payload: &[u8], at: &mut usize) -> Option<crate::storage::ColumnDefault> {
    let tag = *payload.get(*at)?;
    *at += 1;
    let expression = |at: &mut usize| {
        let len = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?) as usize;
        *at += 2;
        if len > crate::storage::DEFAULT_EXPR_MAX {
            return None;
        }
        let bytes = payload.get(*at..*at + len)?;
        *at += len;
        let source = core::str::from_utf8(bytes).ok()?;
        let stored = StackStr::from_str(source);
        (!stored.is_truncated()).then_some(stored)
    };
    match tag {
        0 => Some(crate::storage::ColumnDefault::NONE),
        1 => {
            let value = decode_default(payload, at)??;
            crate::storage::ColumnDefault::from_parts(Some(value), Some(expression(at)?), None)
        }
        2 | 3 => {
            let expression = expression(at)?;
            if (tag == 3) != crate::sql::enum_values::checks::is_bound(expression.as_str()) {
                return None;
            }
            crate::storage::ColumnDefault::from_parts(None, Some(expression), None)
        }
        _ => None,
    }
}

pub(crate) fn append_default(buffer: &mut FixedBuf, d: &Option<OwnedDatum>) -> bool {
    let mut scratch = [0u8; MAX_DEFAULT_ENCODED];
    let n = encode_default_bytes(d, &mut scratch);
    buffer.append(&scratch[..n])
}

/// Largest encoded default: an enum's tag, identity, ordering key, length and
/// bounded label. Array and ACL payloads carry less metadata.
pub(crate) const MAX_DEFAULT_ENCODED: usize = 10 + crate::storage::MAX_DEFAULT_TEXT;

/// Stack encoding of a column default; returns the byte count.
pub(crate) fn encode_default_bytes(d: &Option<OwnedDatum>, out: &mut [u8]) -> usize {
    match d {
        None => {
            out[0] = 0;
            1
        }
        Some(OwnedDatum::Null) => {
            out[0] = 1;
            1
        }
        Some(OwnedDatum::Bool(b)) => {
            out[0] = 2;
            out[1] = u8::from(*b);
            2
        }
        Some(OwnedDatum::Char(byte)) => {
            out[0] = 30;
            out[1] = *byte;
            2
        }
        Some(OwnedDatum::Int4(v)) => {
            out[0] = 3;
            out[1..5].copy_from_slice(&v.to_le_bytes());
            5
        }
        Some(OwnedDatum::Oid(v)) => {
            out[0] = 27;
            out[1..5].copy_from_slice(&v.to_le_bytes());
            5
        }
        Some(OwnedDatum::Tid(v)) => {
            out[0] = 38;
            out[1..5].copy_from_slice(&v.block.to_le_bytes());
            out[5..7].copy_from_slice(&v.offset.to_le_bytes());
            7
        }
        Some(OwnedDatum::Cid(v)) => {
            out[0] = 39;
            out[1..5].copy_from_slice(&v.to_le_bytes());
            5
        }
        Some(OwnedDatum::Xid8(v)) => {
            out[0] = 35;
            out[1..9].copy_from_slice(&v.to_le_bytes());
            9
        }
        Some(OwnedDatum::Snapshot { legacy, len, bytes }) => {
            out[0] = 36;
            out[1] = u8::from(*legacy);
            out[2] = *len;
            out[3..3 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            3 + *len as usize
        }
        Some(OwnedDatum::Int8(v)) => {
            out[0] = 4;
            out[1..9].copy_from_slice(&v.to_le_bytes());
            9
        }
        Some(OwnedDatum::PgLsn(v)) => {
            out[0] = 33;
            out[1..9].copy_from_slice(&v.to_le_bytes());
            9
        }
        Some(OwnedDatum::AclItem { len, bytes }) => {
            out[0] = 40;
            out[1] = *len;
            out[2..2 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            2 + *len as usize
        }
        Some(OwnedDatum::Money(v)) => {
            out[0] = 37;
            out[1..9].copy_from_slice(&v.to_le_bytes());
            9
        }
        Some(OwnedDatum::Regtype {
            referenced_oid,
            len,
            bytes,
        }) => {
            out[0] = 25;
            out[1..5].copy_from_slice(&referenced_oid.to_le_bytes());
            out[5] = *len;
            out[6..6 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            6 + *len as usize
        }
        Some(OwnedDatum::RegObject {
            kind,
            referenced_oid,
            len,
            bytes,
        }) => {
            out[0] = 26;
            out[1..5].copy_from_slice(&kind.oid().to_le_bytes());
            out[5..9].copy_from_slice(&referenced_oid.to_le_bytes());
            out[9] = *len;
            out[10..10 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            10 + *len as usize
        }
        Some(OwnedDatum::Float8(v)) => {
            out[0] = 5;
            out[1..9].copy_from_slice(&v.to_le_bytes());
            9
        }
        Some(OwnedDatum::Date(value)) => {
            out[0] = 13;
            out[1..5].copy_from_slice(&value.to_le_bytes());
            5
        }
        Some(OwnedDatum::Timestamp(value)) => {
            out[0] = 14;
            out[1..9].copy_from_slice(&value.to_le_bytes());
            9
        }
        Some(OwnedDatum::Timestamptz(value)) => {
            out[0] = 15;
            out[1..9].copy_from_slice(&value.to_le_bytes());
            9
        }
        Some(OwnedDatum::Time(value)) => {
            out[0] = 16;
            out[1..9].copy_from_slice(&value.to_le_bytes());
            9
        }
        Some(OwnedDatum::Timetz(time, zone)) => {
            out[0] = 17;
            out[1..9].copy_from_slice(&time.to_le_bytes());
            out[9..13].copy_from_slice(&zone.to_le_bytes());
            13
        }
        Some(OwnedDatum::Interval(value)) => {
            out[0] = 18;
            out[1..5].copy_from_slice(&value.months.to_le_bytes());
            out[5..9].copy_from_slice(&value.days.to_le_bytes());
            out[9..17].copy_from_slice(&value.micros.to_le_bytes());
            17
        }
        Some(OwnedDatum::Uuid(value)) => {
            out[0] = 19;
            out[1..17].copy_from_slice(value);
            17
        }
        Some(OwnedDatum::Text { len, bytes }) => {
            out[0] = 6;
            out[1] = *len;
            out[2..2 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            2 + *len as usize
        }
        Some(OwnedDatum::JsonPath { len, bytes }) => {
            out[0] = 34;
            out[1] = *len;
            out[2..2 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            2 + *len as usize
        }
        Some(OwnedDatum::Geometry { kind, len, bytes }) => {
            out[0] = 29;
            out[1] = kind.code();
            out[2] = *len;
            out[3..3 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            3 + *len as usize
        }
        Some(OwnedDatum::TextSearch { query, len, bytes }) => {
            out[0] = 28;
            out[1] = u8::from(*query);
            out[2] = *len;
            out[3..3 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            3 + *len as usize
        }
        Some(OwnedDatum::PgNodeTree { len, bytes }) => {
            out[0] = 43;
            out[1] = *len;
            out[2..2 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            2 + *len as usize
        }
        Some(OwnedDatum::Numeric {
            sign,
            weight,
            dscale,
            nbytes,
            digits,
        }) => {
            out[0] = 7;
            out[1] = *sign;
            out[2..4].copy_from_slice(&weight.to_le_bytes());
            out[4..6].copy_from_slice(&dscale.to_le_bytes());
            out[6] = *nbytes;
            out[7..7 + *nbytes as usize].copy_from_slice(&digits[..*nbytes as usize]);
            7 + *nbytes as usize
        }
        Some(OwnedDatum::Inet(n)) | Some(OwnedDatum::Cidr(n)) => {
            out[0] = if matches!(d, Some(OwnedDatum::Cidr(_))) {
                9
            } else {
                8
            };
            out[1] = n.family();
            out[2] = n.bits();
            out[3..19].copy_from_slice(n.addr());
            19
        }
        Some(OwnedDatum::Macaddr(b)) => {
            out[0] = 10;
            out[1..7].copy_from_slice(b);
            7
        }
        Some(OwnedDatum::Macaddr8(b)) => {
            out[0] = 11;
            out[1..9].copy_from_slice(b);
            9
        }
        Some(OwnedDatum::Enum {
            slot,
            member,
            sort,
            label,
        }) => {
            out[0] = if member.is_some() { 201 } else { 202 };
            out[1..5].copy_from_slice(&slot.to_le_bytes());
            out[5..13].copy_from_slice(&sort.to_le_bytes());
            let prefix = if let Some(member) = member {
                out[13..17].copy_from_slice(&member.ordinal().to_le_bytes());
                17
            } else {
                13
            };
            let bytes = label.as_str().as_bytes();
            out[prefix] = bytes.len() as u8;
            out[prefix + 1..prefix + 1 + bytes.len()].copy_from_slice(bytes);
            prefix + 1 + bytes.len()
        }
        Some(OwnedDatum::Json { jsonb, len, bytes }) => {
            out[0] = 20;
            out[1] = u8::from(*jsonb);
            out[2] = *len;
            out[3..3 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            3 + *len as usize
        }
        Some(OwnedDatum::Array {
            element,
            len,
            bytes,
        }) => {
            const D: usize = crate::storage::CACHED_ARRAY_ELEMENT_BYTES;
            out[0] = 200;
            out[1..1 + D].copy_from_slice(&element.bytes());
            out[1 + D] = *len;
            out[2 + D..2 + D + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            2 + D + *len as usize
        }
        Some(OwnedDatum::Range {
            kind,
            multirange,
            len,
            bytes,
        }) => {
            out[0] = 22;
            out[1] = kind.code();
            out[2] = u8::from(*multirange);
            out[3] = *len;
            out[4..4 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            4 + *len as usize
        }
        Some(OwnedDatum::Bit {
            varying,
            len,
            bytes,
        }) => {
            out[0] = 23;
            out[1] = u8::from(*varying);
            out[2] = *len;
            out[3..3 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            3 + *len as usize
        }
        Some(OwnedDatum::Bytea { len, bytes }) => {
            out[0] = 24;
            out[1] = *len;
            out[2..2 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            2 + *len as usize
        }
        Some(OwnedDatum::Int2Vector {
            lower_bound,
            len,
            bytes,
        }) => {
            out[0] = 31;
            out[1] = *len;
            out[2..6].copy_from_slice(&lower_bound.to_le_bytes());
            out[6..6 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            6 + *len as usize
        }
        Some(OwnedDatum::OidVector {
            lower_bound,
            len,
            bytes,
        }) => {
            out[0] = 32;
            out[1] = *len;
            out[2..6].copy_from_slice(&lower_bound.to_le_bytes());
            out[6..6 + *len as usize].copy_from_slice(&bytes[..*len as usize]);
            6 + *len as usize
        }
    }
}

/// Also used by the manifest codec.
pub(crate) fn decode_default(payload: &[u8], at: &mut usize) -> Option<Option<OwnedDatum>> {
    let tag = *payload.get(*at)?;
    *at += 1;
    Some(match tag {
        0 => None,
        1 => Some(OwnedDatum::Null),
        2 => {
            let b = *payload.get(*at)?;
            *at += 1;
            Some(OwnedDatum::Bool(stored_boolean(b)?))
        }
        30 => {
            let byte = *payload.get(*at)?;
            *at += 1;
            Some(OwnedDatum::Char(byte))
        }
        3 => {
            let b = payload.get(*at..*at + 4)?;
            *at += 4;
            Some(OwnedDatum::Int4(i32::from_le_bytes(b.try_into().unwrap())))
        }
        27 => {
            let b = payload.get(*at..*at + 4)?;
            *at += 4;
            Some(OwnedDatum::Oid(u32::from_le_bytes(b.try_into().unwrap())))
        }
        38 => {
            let block = u32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
            let offset = u16::from_le_bytes(payload.get(*at + 4..*at + 6)?.try_into().ok()?);
            *at += 6;
            Some(OwnedDatum::Tid(crate::sql::types::Tid { block, offset }))
        }
        39 => {
            let b = payload.get(*at..*at + 4)?;
            *at += 4;
            Some(OwnedDatum::Cid(u32::from_le_bytes(b.try_into().unwrap())))
        }
        35 => {
            let b = payload.get(*at..*at + 8)?;
            *at += 8;
            Some(OwnedDatum::Xid8(u64::from_le_bytes(b.try_into().unwrap())))
        }
        36 => {
            let legacy = match *payload.get(*at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let len = *payload.get(*at + 1)? as usize;
            *at += 2;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            crate::sql::snapshot::Snapshot::restore(&bytes[..len]).ok()?;
            Some(OwnedDatum::Snapshot {
                legacy,
                len: len as u8,
                bytes,
            })
        }
        4 => {
            let b = payload.get(*at..*at + 8)?;
            *at += 8;
            Some(OwnedDatum::Int8(i64::from_le_bytes(b.try_into().unwrap())))
        }
        33 => {
            let b = payload.get(*at..*at + 8)?;
            *at += 8;
            Some(OwnedDatum::PgLsn(u64::from_le_bytes(b.try_into().unwrap())))
        }
        43 => {
            let len = *payload.get(*at)? as usize;
            *at += 1;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            crate::sql::catalog_node::CatalogNode::from_encoded(
                core::str::from_utf8(&bytes[..len]).ok()?,
            )?;
            Some(OwnedDatum::PgNodeTree {
                len: len as u8,
                bytes,
            })
        }
        40 => {
            let len = *payload.get(*at)? as usize;
            *at += 1;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            crate::sql::acl::from_stored(&bytes[..len]).ok()?;
            Some(OwnedDatum::AclItem {
                len: len as u8,
                bytes,
            })
        }
        37 => {
            let b = payload.get(*at..*at + 8)?;
            *at += 8;
            Some(OwnedDatum::Money(i64::from_le_bytes(b.try_into().unwrap())))
        }
        5 => {
            let b = payload.get(*at..*at + 8)?;
            *at += 8;
            Some(OwnedDatum::Float8(f64::from_le_bytes(
                b.try_into().unwrap(),
            )))
        }
        6 => {
            let len = *payload.get(*at)? as usize;
            *at += 1;
            if len > crate::storage::MAX_DEFAULT_TEXT {
                return None;
            }
            let raw = payload.get(*at..*at + len)?;
            *at += len;
            core::str::from_utf8(raw).ok()?;
            let mut bytes = [0u8; crate::storage::MAX_DEFAULT_TEXT];
            bytes[..len].copy_from_slice(raw);
            Some(OwnedDatum::Text {
                len: len as u8,
                bytes,
            })
        }
        7 => {
            let sign = *payload.get(*at)?;
            if sign > 4 {
                return None;
            }
            let weight = i16::from_le_bytes(payload.get(*at + 1..*at + 3)?.try_into().unwrap());
            let dscale = u16::from_le_bytes(payload.get(*at + 3..*at + 5)?.try_into().unwrap());
            let nbytes = *payload.get(*at + 5)? as usize;
            *at += 6;
            if nbytes > crate::storage::MAX_DEFAULT_TEXT {
                return None;
            }
            let raw = payload.get(*at..*at + nbytes)?;
            *at += nbytes;
            let mut digits = [0u8; crate::storage::MAX_DEFAULT_TEXT];
            digits[..nbytes].copy_from_slice(raw);
            Some(OwnedDatum::Numeric {
                sign,
                weight,
                dscale,
                nbytes: nbytes as u8,
                digits,
            })
        }
        8 | 9 => {
            let b = payload.get(*at..*at + 18)?;
            *at += 18;
            Some(if tag == 9 {
                OwnedDatum::Cidr(crate::sql::net::NetAddr::new_cidr(
                    b[0],
                    b[1],
                    b[2..18].try_into().unwrap(),
                )?)
            } else {
                OwnedDatum::Inet(crate::sql::net::NetAddr::new(
                    b[0],
                    b[1],
                    b[2..18].try_into().unwrap(),
                )?)
            })
        }
        10 => {
            let b = payload.get(*at..*at + 6)?;
            *at += 6;
            Some(OwnedDatum::Macaddr(b.try_into().unwrap()))
        }
        11 => {
            let b = payload.get(*at..*at + 8)?;
            *at += 8;
            Some(OwnedDatum::Macaddr8(b.try_into().unwrap()))
        }
        201 | 202 => {
            let slot = crate::storage::TypeCreation::from_le_bytes(
                payload.get(*at..*at + 4)?.try_into().ok()?,
            )?;
            let sort = f64::from_le_bytes(payload.get(*at + 4..*at + 12)?.try_into().unwrap());
            *at += 12;
            let member = if tag == 201 {
                let member = u32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
                *at += 4;
                Some(crate::sql::types::EnumMemberId::from_ordinal(member)?)
            } else {
                None
            };
            let len = *payload.get(*at)? as usize;
            *at += 1;
            let raw = payload.get(*at..*at + len)?;
            *at += len;
            let label = SqlName::parse(core::str::from_utf8(raw).ok()?).ok()?;
            Some(OwnedDatum::Enum {
                slot,
                member,
                sort,
                label,
            })
        }
        13 => {
            let bytes = payload.get(*at..*at + 4)?;
            *at += 4;
            Some(OwnedDatum::Date(i32::from_le_bytes(
                bytes.try_into().unwrap(),
            )))
        }
        14..=16 => {
            let bytes = payload.get(*at..*at + 8)?;
            *at += 8;
            let value = i64::from_le_bytes(bytes.try_into().unwrap());
            Some(match tag {
                14 => OwnedDatum::Timestamp(value),
                15 => OwnedDatum::Timestamptz(value),
                _ => OwnedDatum::Time(value),
            })
        }
        17 => {
            let bytes = payload.get(*at..*at + 12)?;
            *at += 12;
            Some(OwnedDatum::Timetz(
                i64::from_le_bytes(bytes[..8].try_into().unwrap()),
                i32::from_le_bytes(bytes[8..].try_into().unwrap()),
            ))
        }
        18 => {
            let bytes = payload.get(*at..*at + 16)?;
            *at += 16;
            Some(OwnedDatum::Interval(crate::sql::types::Interval {
                months: i32::from_le_bytes(bytes[..4].try_into().unwrap()),
                days: i32::from_le_bytes(bytes[4..8].try_into().unwrap()),
                micros: i64::from_le_bytes(bytes[8..].try_into().unwrap()),
            }))
        }
        19 => {
            let bytes = payload.get(*at..*at + 16)?;
            *at += 16;
            Some(OwnedDatum::Uuid(bytes.try_into().unwrap()))
        }
        20 => {
            let jsonb = stored_boolean(*payload.get(*at)?)?;
            let len = *payload.get(*at + 1)? as usize;
            *at += 2;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            core::str::from_utf8(&bytes[..len]).ok()?;
            Some(OwnedDatum::Json {
                jsonb,
                len: len as u8,
                bytes,
            })
        }
        34 => {
            let len = *payload.get(*at)? as usize;
            *at += 1;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            core::str::from_utf8(&bytes[..len]).ok()?;
            Some(OwnedDatum::JsonPath {
                len: len as u8,
                bytes,
            })
        }
        200 => {
            const D: usize = crate::storage::CACHED_ARRAY_ELEMENT_BYTES;
            let element = crate::storage::CachedArrayElement::from_bytes(
                payload.get(*at..*at + D)?.try_into().ok()?,
            )?;
            let len = *payload.get(*at + D)? as usize;
            *at += D + 1;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            Some(OwnedDatum::Array {
                element,
                len: len as u8,
                bytes,
            })
        }
        22 => {
            let kind = crate::sql::types::RangeKind::from_code(*payload.get(*at)?)?;
            let multirange = stored_boolean(*payload.get(*at + 1)?)?;
            let len = *payload.get(*at + 2)? as usize;
            *at += 3;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            core::str::from_utf8(&bytes[..len]).ok()?;
            Some(OwnedDatum::Range {
                kind,
                multirange,
                len: len as u8,
                bytes,
            })
        }
        23 => {
            let varying = stored_boolean(*payload.get(*at)?)?;
            let len = *payload.get(*at + 1)? as usize;
            *at += 2;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            core::str::from_utf8(&bytes[..len]).ok()?;
            Some(OwnedDatum::Bit {
                varying,
                len: len as u8,
                bytes,
            })
        }
        24 => {
            let len = *payload.get(*at)? as usize;
            *at += 1;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            Some(OwnedDatum::Bytea {
                len: len as u8,
                bytes,
            })
        }
        31 | 32 => {
            let len = *payload.get(*at)? as usize;
            let lower_bound =
                i32::from_le_bytes(payload.get(*at + 1..*at + 5)?.try_into().unwrap());
            *at += 5;
            if (tag == 31 && !len.is_multiple_of(2)) || (tag == 32 && !len.is_multiple_of(4)) {
                return None;
            }
            let width = if tag == 31 { 2 } else { 4 };
            lower_bound.checked_add((len / width) as i32)?;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            Some(if tag == 31 {
                OwnedDatum::Int2Vector {
                    lower_bound,
                    len: len as u8,
                    bytes,
                }
            } else {
                OwnedDatum::OidVector {
                    lower_bound,
                    len: len as u8,
                    bytes,
                }
            })
        }
        25 => {
            let referenced_oid = i32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().unwrap());
            let len = *payload.get(*at + 4)? as usize;
            *at += 5;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            core::str::from_utf8(&bytes[..len]).ok()?;
            Some(OwnedDatum::Regtype {
                referenced_oid,
                len: len as u8,
                bytes,
            })
        }
        26 => {
            let type_oid = i32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().unwrap());
            let referenced_oid =
                i32::from_le_bytes(payload.get(*at + 4..*at + 8)?.try_into().unwrap());
            let len = *payload.get(*at + 8)? as usize;
            *at += 9;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            core::str::from_utf8(&bytes[..len]).ok()?;
            Some(OwnedDatum::RegObject {
                kind: crate::storage::RegObjectType::from_oid(type_oid)?,
                referenced_oid,
                len: len as u8,
                bytes,
            })
        }
        28 => {
            let query = match *payload.get(*at)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let len = *payload.get(*at + 1)? as usize;
            *at += 2;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            core::str::from_utf8(&bytes[..len]).ok()?;
            Some(OwnedDatum::TextSearch {
                query,
                len: len as u8,
                bytes,
            })
        }
        29 => {
            let kind = crate::sql::types::GeometryKind::from_code(*payload.get(*at)?)?;
            let len = *payload.get(*at + 1)? as usize;
            *at += 2;
            let bytes = decode_bounded_default_bytes(payload, at, len)?;
            core::str::from_utf8(&bytes[..len]).ok()?;
            Some(OwnedDatum::Geometry {
                kind,
                len: len as u8,
                bytes,
            })
        }
        _ => return None,
    })
}

fn decode_partition(payload: &[u8], at: &mut usize) -> Option<PartitionDef> {
    let flags = *payload.get(*at)?;
    *at += 1;
    if flags & !7 != 0 {
        return None;
    }
    let scheme = if flags & 1 != 0 {
        let strategy = match *payload.get(*at)? {
            0 => PartitionStrategy::Range,
            1 => PartitionStrategy::List,
            2 => PartitionStrategy::Hash,
            _ => return None,
        };
        *at += 1;
        let n_keys = *payload.get(*at)?;
        *at += 1;
        if usize::from(n_keys) > crate::storage::MAX_PARTITION_KEYS {
            return None;
        }
        let mut keys = [0u16; crate::storage::MAX_PARTITION_KEYS];
        for key in &mut keys[..usize::from(n_keys)] {
            *key = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
            *at += 2;
        }
        Some(crate::storage::PartitionScheme {
            strategy,
            keys,
            n_keys,
        })
    } else {
        None
    };
    let attachment = if flags & 2 != 0 {
        let parent = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
        *at += 2;
        let state = match *payload.get(*at)? {
            0 => crate::storage::PartitionAttachmentState::Attached,
            1 => crate::storage::PartitionAttachmentState::DetachPending,
            _ => return None,
        };
        *at += 1;
        let bound = decode_partition_bound(payload, at)?;
        Some(crate::storage::PartitionAttachment {
            parent,
            bound,
            state,
        })
    } else {
        None
    };
    let detached_bound = if flags & 4 != 0 {
        let name = SqlName::parse(decode_partition_name(payload, at)?).ok()?;
        let strategy = match *payload.get(*at)? {
            0 => PartitionStrategy::Range,
            1 => PartitionStrategy::List,
            2 => PartitionStrategy::Hash,
            _ => return None,
        };
        *at += 1;
        let n_keys = *payload.get(*at)?;
        *at += 1;
        if usize::from(n_keys) > crate::storage::MAX_PARTITION_KEYS {
            return None;
        }
        let mut keys = [0u16; crate::storage::MAX_PARTITION_KEYS];
        for key in &mut keys[..usize::from(n_keys)] {
            *key = u16::from_le_bytes(payload.get(*at..*at + 2)?.try_into().ok()?);
            *at += 2;
        }
        Some(crate::storage::DetachedPartitionBound {
            identity: None,
            name,
            scheme: crate::storage::PartitionScheme {
                strategy,
                keys,
                n_keys,
            },
            bound: decode_partition_bound(payload, at)?,
        })
    } else {
        None
    };
    Some(PartitionDef {
        scheme,
        attachment,
        detached_bound,
    })
}

fn decode_partition_name<'a>(payload: &'a [u8], at: &mut usize) -> Option<&'a str> {
    let len = usize::from(*payload.get(*at)?);
    *at += 1;
    let name = core::str::from_utf8(payload.get(*at..*at + len)?).ok()?;
    *at += len;
    Some(name)
}

fn decode_partition_bound(payload: &[u8], at: &mut usize) -> Option<PartitionBound> {
    let tag = *payload.get(*at)?;
    *at += 1;
    match tag {
        0 => Some(PartitionBound::Default),
        1 => {
            let n_keys = *payload.get(*at)?;
            *at += 1;
            if usize::from(n_keys) > crate::storage::MAX_PARTITION_KEYS {
                return None;
            }
            let mut lower = [PartitionBoundValue::MinValue; crate::storage::MAX_PARTITION_KEYS];
            let mut upper = lower;
            for i in 0..usize::from(n_keys) {
                lower[i] = decode_bound_value(payload, at)?;
                upper[i] = decode_bound_value(payload, at)?;
            }
            Some(PartitionBound::Range {
                lower,
                upper,
                n_keys,
            })
        }
        2 => {
            let n_values = *payload.get(*at)?;
            *at += 1;
            if usize::from(n_values) > crate::storage::MAX_PARTITION_LIST_VALUES {
                return None;
            }
            let mut values = [OwnedDatum::Null; crate::storage::MAX_PARTITION_LIST_VALUES];
            for value in &mut values[..usize::from(n_values)] {
                *value = decode_default(payload, at)??;
            }
            Some(PartitionBound::List { values, n_values })
        }
        3 => {
            let modulus = u32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
            *at += 4;
            let remainder = u32::from_le_bytes(payload.get(*at..*at + 4)?.try_into().ok()?);
            *at += 4;
            Some(PartitionBound::Hash { modulus, remainder })
        }
        _ => None,
    }
}

fn decode_bound_value(payload: &[u8], at: &mut usize) -> Option<PartitionBoundValue> {
    let tag = *payload.get(*at)?;
    *at += 1;
    match tag {
        0 => Some(PartitionBoundValue::MinValue),
        1 => Some(PartitionBoundValue::Value(decode_default(payload, at)??)),
        2 => Some(PartitionBoundValue::MaxValue),
        _ => None,
    }
}

fn decode_bounded_default_bytes(
    payload: &[u8],
    at: &mut usize,
    len: usize,
) -> Option<[u8; crate::storage::MAX_DEFAULT_TEXT]> {
    if len > crate::storage::MAX_DEFAULT_TEXT {
        return None;
    }
    let raw = payload.get(*at..*at + len)?;
    *at += len;
    let mut bytes = [0; crate::storage::MAX_DEFAULT_TEXT];
    bytes[..len].copy_from_slice(raw);
    Some(bytes)
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;

    #[test]
    fn schema_name_wal_records_reject_invalid_identities_names_and_trailing_bytes() {
        crate::mem::guard::forbid_alloc(|| {
            let mut record = [0_u8; 128];
            record[0] = KIND_CREATE_SCHEMA;
            record[1] = RECORD_VERSION;
            record[8..16].copy_from_slice(&77_u64.to_le_bytes());
            record[16] = 3;
            record[17..20].copy_from_slice(b"nsp");
            match decode_record(&record[..20]) {
                Some(WalOp::CreateSchema { identity, name }) => {
                    assert_eq!(identity.created_at(), 77);
                    assert_eq!(name, "nsp");
                }
                _ => panic!("valid schema creation record rejected"),
            }
            assert!(decode_record(&record[..21]).is_none());
            for created_at in [0_u64, 10_000_000, u64::MAX] {
                record[8..16].copy_from_slice(&created_at.to_le_bytes());
                assert!(decode_record(&record[..20]).is_none());
            }
            record[8..16].copy_from_slice(&77_u64.to_le_bytes());
            record[16] = 0;
            assert!(decode_record(&record[..17]).is_none());
            record[16] = 64;
            record[17..81].fill(b'n');
            assert!(decode_record(&record[..81]).is_none());
            record[16] = 3;
            record[17..20].copy_from_slice(b"nsp");
            record[8..16].copy_from_slice(&0_u64.to_le_bytes());
            record[0] = KIND_DROP_SCHEMA;
            assert!(
                matches!(decode_record(&record[..20]), Some(WalOp::DropSchema { identity, .. }) if identity.is_initial_public())
            );
            record[0] = KIND_RENAME_SCHEMA;
            record[20] = 3;
            record[21..24].copy_from_slice(b"new");
            assert!(
                matches!(decode_record(&record[..24]), Some(WalOp::RenameSchema { identity, name: "nsp", new_name: "new" }) if identity.is_initial_public())
            );
            record[21..24].copy_from_slice(b"nsp");
            assert!(decode_record(&record[..24]).is_none());
            record[20] = 0;
            assert!(decode_record(&record[..21]).is_none());
        });
    }
    fn encode_catalog_operation<'a>(operation: &WalOp<'_>, bytes: &'a mut [u8]) -> &'a [u8] {
        let mut budget = Budget::new(bytes.len());
        let mut payload = FixedBuf::new(
            &mut budget,
            "catalog operation payload",
            encoded_payload_len(operation),
        )
        .unwrap();
        assert!(append_payload(&mut payload, operation));
        assert_eq!(payload.len(), encoded_payload_len(operation));
        let len = payload.len();
        bytes[..len].copy_from_slice(payload.readable());
        &bytes[..len]
    }

    #[test]
    fn cast_and_operator_catalog_payloads_round_trip_strictly() {
        let public = SqlName::parse("public").unwrap();
        let custom = crate::storage::RoutineResult {
            ctype: ColType::Enum(Some(crate::storage::TypeCreation::parse(7).unwrap())),
            user_type: Some(crate::storage::UserTypeName::declaration(
                public,
                SqlName::parse("mood").unwrap(),
            )),
        };
        let binary_signature = crate::storage::OperatorSignature {
            left: Some(custom),
            right: Some(custom),
        };
        let operator = crate::storage::OperatorDefinition {
            schema: public,
            name: SqlName::parse("===").unwrap(),
            signature: binary_signature,
            implementation: crate::storage::OperatorImplementation::Function {
                routine: 701_003,
                result: crate::storage::RoutineResult::builtin(ColType::Bool),
            },
            commutator: Some(620_011),
            negator: None,
            hashes: true,
            merges: true,
            owner: 10,
        };
        let mut family = crate::storage::OperatorFamilyDefinition {
            schema: public,
            name: SqlName::parse("mood_ops").unwrap(),
            owner: 10,
            operators: [crate::storage::OperatorFamilyOperator::EMPTY;
                crate::storage::MAX_OPERATOR_FAMILY_MEMBERS],
            functions: [crate::storage::OperatorFamilyFunction::EMPTY;
                crate::storage::MAX_OPERATOR_FAMILY_MEMBERS],
        };
        family.operators[0] = crate::storage::OperatorFamilyOperator {
            used: true,
            strategy: crate::sql::ast::BtreeStrategy::Equal,
            left: custom,
            right: custom,
            operator: 620_011,
        };
        family.functions[0] = crate::storage::OperatorFamilyFunction {
            used: true,
            left: custom,
            right: custom,
            function: 701_004,
        };
        let class = crate::storage::OperatorClassDefinition {
            schema: public,
            name: SqlName::parse("mood_ops").unwrap(),
            owner: 10,
            family: 640_012,
            input: custom,
            storage: custom,
            default: true,
            operators: family.operators,
            functions: family.functions,
        };
        let collation = crate::storage::CollationDefinition {
            schema: public,
            name: SqlName::parse("byte_order").unwrap(),
            owner: 10,
            provider: crate::storage::CollationProvider::Libc,
            deterministic: true,
            encoding: None,
            collate: StackStr::from_str("C"),
            ctype: StackStr::from_str("C"),
            locale: StackStr::from_str("C"),
            rules: StackStr::new(),
            version: StackStr::from_str("1"),
            behavior: crate::storage::CollationBehavior::Bytewise,
        };
        let conversion = crate::storage::ConversionDefinition {
            schema: public,
            name: SqlName::parse("latin1_to_utf8").unwrap(),
            owner: 10,
            source: crate::storage::PgEncoding::LATIN1,
            destination: crate::storage::PgEncoding::UTF8,
            procedure: 4374,
            default: true,
        };
        let event_trigger = crate::storage::EventTriggerDefinition {
            name: SqlName::parse("audit_ddl").unwrap(),
            event: crate::sql::ast::EventTriggerEvent::DdlCommandEnd,
            function: 7,
            tags: crate::storage::EventTriggerTags::parse(&["CREATE TABLE", "ALTER TABLE"])
                .unwrap(),
            enabled: crate::storage::TriggerEnabled::Always,
            ownership: crate::storage::Ownership {
                owner: 0,
                pending: None,
            },
        };
        let text_search = crate::storage::TextSearchDefinition::Parser {
            schema: public,
            name: SqlName::parse("parser_300").unwrap(),
            oid: 310_300,
            start: 3717,
            gettoken: 3718,
            end: 3719,
            headline: 3720,
            lextypes: 3721,
        };
        let operations = [
            WalOp::CreateAccessMethod {
                identity: crate::storage::CatalogPosition::new(7, 8).unwrap(),
                name: "catalog_heap",
                handler: crate::storage::TableAccessMethodHandler::Heap,
            },
            WalOp::SetCast {
                identity: crate::storage::CatalogPosition::new(3, 9).unwrap(),
                definition: crate::storage::CastDef {
                    database: crate::storage::DatabaseOid::POSTGRES,
                    created_at: 9,
                    source: custom,
                    target: crate::storage::RoutineResult::TEXT,
                    method: crate::storage::CastMethod::Function(701_002),
                    context: crate::storage::CastContext::Assignment,
                    ddl_state: crate::storage::CatalogDdlState::Present,
                },
            },
            WalOp::DropCast {
                source: custom,
                target: crate::storage::RoutineResult::TEXT,
            },
            WalOp::SetOperator {
                identity: crate::storage::CatalogPosition::new(4, 11).unwrap(),
                definition: operator,
            },
            WalOp::DropOperator {
                schema: "public",
                name: "===",
                signature: binary_signature,
            },
            WalOp::SetOperatorFamily {
                identity: crate::storage::CatalogPosition::new(4, 12).unwrap(),
                definition: &family,
            },
            WalOp::DropOperatorFamily {
                schema: "public",
                name: "mood_ops",
            },
            WalOp::SetOperatorClass {
                identity: crate::storage::CatalogPosition::new(4, 13).unwrap(),
                definition: &class,
            },
            WalOp::DropOperatorClass {
                schema: "public",
                name: "mood_ops",
            },
            WalOp::SetCollation {
                slot: 7,
                created_at: 14,
                definition: collation,
            },
            WalOp::DropCollation {
                schema: "public",
                name: "byte_order",
            },
            WalOp::SetConversion {
                slot: 9,
                created_at: 15,
                definition: conversion,
            },
            WalOp::DropConversion {
                schema: "public",
                name: "latin1_to_utf8",
            },
            WalOp::SetTextSearch {
                slot: 300,
                created_at: 16,
                definition: text_search,
            },
            WalOp::SetEventTrigger {
                slot: 3,
                created_at: 17,
                definition: event_trigger,
            },
            WalOp::DropEventTrigger { name: "audit_ddl" },
        ];
        for operation in operations {
            let mut bytes = [0; 4096];
            let payload = encode_catalog_operation(&operation, &mut bytes);
            let kind = op_kind(&operation);
            assert!(decode_op(kind, payload).is_some());
            assert!(decode_op(kind, &payload[..payload.len() - 1]).is_none());
            let mut trailing = [0; 4097];
            trailing[..payload.len()].copy_from_slice(payload);
            assert!(decode_op(kind, &trailing[..payload.len() + 1]).is_none());
        }

        // Retired kind 111 encoded one-byte slots and must never be guessed
        // from a payload framed as the current journal format.
        let operation = WalOp::SetTextSearch {
            slot: 7,
            created_at: 18,
            definition: text_search,
        };
        let mut bytes = [0; 4096];
        let payload = encode_catalog_operation(&operation, &mut bytes);
        let mut legacy = [0; 4096];
        legacy[0] = payload[0];
        legacy[1..payload.len() - 1].copy_from_slice(&payload[2..]);
        assert!(decode_op(111, &legacy[..payload.len() - 1]).is_none());
    }

    #[test]
    fn catalog_snapshot_node_defaults_validate_format_and_round_trip() {
        use crate::sql::types::Datum;
        let mut encoded = [0u8; MAX_DEFAULT_ENCODED];
        crate::mem::guard::forbid_alloc(|| {
            let node = crate::sql::catalog_node::CatalogNode::NULL;
            let value = OwnedDatum::from_datum(&Datum::PgNodeTree(node)).unwrap();
            let length = encode_default_bytes(&Some(value), &mut encoded);
            assert_eq!(length, encoded_default_len(&Some(value)));
            let mut at = 0;
            assert_eq!(
                decode_default(&encoded[..length], &mut at),
                Some(Some(value))
            );
            assert_eq!(value.as_datum(), Datum::PgNodeTree(node));
            assert_eq!(at, length);
            for truncated in 0..length {
                assert!(decode_default(&encoded[..truncated], &mut 0).is_none());
            }
            encoded[2] = b'x';
            assert!(decode_default(&encoded[..length], &mut 0).is_none());
        });
    }

    #[test]
    fn compact_catalog_defaults_keep_postgresql_label_and_reference_types() {
        use crate::sql::types::Datum;
        assert!(core::mem::size_of::<OwnedDatum>() <= 136);
        let label = "é".repeat(31) + "a";
        let too_long = "é".repeat(32);
        let mut encoded = [0u8; MAX_DEFAULT_ENCODED];
        crate::mem::guard::forbid_alloc(|| {
            for member in [None, crate::sql::types::EnumMemberId::from_ordinal(7)] {
                let value = OwnedDatum::from_datum(&Datum::Enum {
                    slot: crate::storage::TypeCreation::parse(7).unwrap(),
                    member,
                    sort: 1.0,
                    label: &label,
                })
                .unwrap();
                let length = encode_default_bytes(&Some(value), &mut encoded);
                assert_eq!(length, encoded_default_len(&Some(value)));
                let mut at = 0;
                assert_eq!(
                    decode_default(&encoded[..length], &mut at),
                    Some(Some(value))
                );
                assert_eq!(at, length);
                let prefix = if member.is_some() { 17 } else { 13 };
                encoded[prefix] = 64;
                encoded[length] = b'x';
                at = 0;
                assert!(decode_default(&encoded[..length + 1], &mut at).is_none());
            }
            assert!(
                OwnedDatum::from_datum(&Datum::Enum {
                    slot: crate::storage::TypeCreation::parse(7).unwrap(),
                    member: None,
                    sort: 1.0,
                    label: &too_long,
                })
                .is_err()
            );
            for ctype in [
                ColType::Regproc,
                ColType::Regprocedure,
                ColType::Regoper,
                ColType::Regoperator,
                ColType::Regclass,
                ColType::Regnamespace,
                ColType::Regrole,
                ColType::Regconfig,
                ColType::Regdictionary,
                ColType::Regcollation,
            ] {
                let value = OwnedDatum::from_datum(&Datum::RegObject {
                    type_oid: ctype.oid(),
                    referenced_oid: 37,
                    name: "public.object",
                })
                .unwrap();
                let length = encode_default_bytes(&Some(value), &mut encoded);
                assert_eq!(
                    i32::from_le_bytes(encoded[1..5].try_into().unwrap()),
                    ctype.oid()
                );
                let mut at = 0;
                assert_eq!(
                    decode_default(&encoded[..length], &mut at),
                    Some(Some(value))
                );
                assert_eq!(at, length);
                assert!(matches!(value.as_datum(), Datum::RegObject {
                    type_oid, referenced_oid: 37, name: "public.object",
                } if type_oid == ctype.oid()));
            }
            for oid in [
                -1,
                ColType::Int4.oid(),
                ColType::Oid.oid(),
                ColType::Regtype.oid(),
            ] {
                assert!(
                    OwnedDatum::from_datum(&Datum::RegObject {
                        type_oid: oid,
                        referenced_oid: 37,
                        name: "public.object",
                    })
                    .is_err()
                );
                encoded[1..5].copy_from_slice(&oid.to_le_bytes());
                let mut at = 0;
                assert!(decode_default(&encoded[..23], &mut at).is_none());
            }
        });
    }

    #[test]
    fn typed_default_codec_size_and_round_trip_agree() {
        let mut text = [0u8; crate::storage::MAX_DEFAULT_TEXT];
        text[..3].copy_from_slice(b"101");
        let mut vector = [0u8; crate::storage::MAX_DEFAULT_TEXT];
        vector[..4].copy_from_slice(&[1, 0, 2, 0]);
        let defaults = [
            None,
            Some(OwnedDatum::Char(0xff)),
            Some(OwnedDatum::Date(8_767)),
            Some(OwnedDatum::Interval(crate::sql::types::Interval {
                months: 1,
                days: 2,
                micros: 3,
            })),
            Some(OwnedDatum::Uuid([7; 16])),
            Some(OwnedDatum::Regtype {
                referenced_oid: 23,
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::Json {
                jsonb: true,
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::Geometry {
                kind: crate::sql::types::GeometryKind::Point,
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::Array {
                element: crate::storage::CachedArrayElement::from_element(
                    crate::sql::types::ArrElem::Int4,
                )
                .unwrap(),
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::Array {
                element: crate::storage::CachedArrayElement::from_element(
                    crate::sql::types::ArrElem::Enum(Some(
                        crate::storage::TypeCreation::parse(513).unwrap(),
                    )),
                )
                .unwrap(),
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::Array {
                element: crate::storage::CachedArrayElement::from_element(
                    crate::sql::types::ArrElem::Domain {
                        identity: Some(crate::storage::TypeCreation::parse(769).unwrap()),
                        base_code: crate::sql::types::ColType::Composite(Some(
                            crate::storage::TypeCreation::parse(1025).unwrap(),
                        ))
                        .code(),
                        base_identity: Some(crate::storage::TypeCreation::parse(1025).unwrap()),
                    },
                )
                .unwrap(),
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::Array {
                element: crate::storage::CachedArrayElement::from_element(
                    crate::sql::types::ArrElem::Composite(Some(
                        crate::storage::TypeCreation::parse(1281).unwrap(),
                    )),
                )
                .unwrap(),
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::AclItem {
                len: 19,
                bytes: {
                    let mut bytes = [0u8; crate::storage::MAX_DEFAULT_TEXT];
                    bytes[..4].copy_from_slice(&101u32.to_le_bytes());
                    bytes[4..8].copy_from_slice(&10u32.to_le_bytes());
                    bytes[8..10].copy_from_slice(&2u16.to_le_bytes());
                    bytes[10..12].copy_from_slice(&2u16.to_le_bytes());
                    bytes[12..19].copy_from_slice(b"r=r*/pg");
                    bytes
                },
            }),
            Some(OwnedDatum::Range {
                kind: crate::sql::types::RangeKind::Int4,
                multirange: false,
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::Bit {
                varying: false,
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::Bytea {
                len: 3,
                bytes: text,
            }),
            Some(OwnedDatum::Int2Vector {
                lower_bound: -3,
                len: 4,
                bytes: vector,
            }),
            Some(OwnedDatum::OidVector {
                lower_bound: -3,
                len: 4,
                bytes: vector,
            }),
        ];
        for default in defaults {
            let mut encoded = [0u8; MAX_DEFAULT_ENCODED];
            let len = encode_default_bytes(&default, &mut encoded);
            assert_eq!(len, encoded_default_len(&default));
            let mut at = 0;
            assert_eq!(decode_default(&encoded[..len], &mut at), Some(default));
            assert_eq!(at, len);
        }
    }

    #[test]
    fn trigger_alteration_carries_its_condition_and_rejects_the_retired_kind() {
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "trigger-alteration", 512).unwrap();
        for when in [Some("(new.renamed > 0)"), None] {
            payload.clear();
            let operation = WalOp::AlterTrigger {
                identity: crate::storage::CatalogPosition::new(3, 41).unwrap(),
                name: "audit",
                target: TriggerTargetKind::Table,
                table_schema: "public",
                table: "orders",
                new_name: "audit",
                enabled: b'O',
                when,
            };
            assert!(append_payload(&mut payload, &operation));
            assert_eq!(payload.len(), encoded_payload_len(&operation));
            let encoded = payload.readable();
            assert!(matches!(
                decode_op(KIND_ALTER_TRIGGER_V2, encoded),
                Some(WalOp::AlterTrigger { when: decoded, .. }) if decoded == when
            ));
            assert!(decode_op(KIND_ALTER_TRIGGER, encoded).is_none());
            for truncated in 0..encoded.len() {
                assert!(decode_op(KIND_ALTER_TRIGGER_V2, &encoded[..truncated]).is_none());
            }
        }
    }

    #[test]
    fn logical_message_payload_round_trips_binary_content_strictly() {
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "logical-message", 256).unwrap();
        let operation = WalOp::LogicalMessage {
            transactional: true,
            message_lsn: 0x1234_5678_9abc_def0,
            command_id: 17,
            prefix: "binary-prefix",
            content: b"a\0b\xff",
        };
        assert!(append_payload(&mut payload, &operation));
        assert_eq!(payload.len(), encoded_payload_len(&operation));
        let encoded = payload.readable();
        let Some(WalOp::LogicalMessage {
            transactional,
            message_lsn,
            command_id,
            prefix,
            content,
        }) = decode_op(KIND_LOGICAL_MESSAGE, encoded)
        else {
            panic!("logical message did not decode")
        };
        assert!(transactional);
        assert_eq!(message_lsn, 0x1234_5678_9abc_def0);
        assert_eq!(command_id, 17);
        assert_eq!(prefix, "binary-prefix");
        assert_eq!(content, b"a\0b\xff");
        for truncated in 0..encoded.len() {
            assert!(
                decode_op(KIND_LOGICAL_MESSAGE, &encoded[..truncated]).is_none(),
                "accepted truncated logical message at {truncated}"
            );
        }
    }

    #[test]
    fn typed_default_decoder_rejects_invalid_tags_and_lengths() {
        let mut oversized_bytea = [0u8; MAX_DEFAULT_ENCODED];
        oversized_bytea[..2].copy_from_slice(&[24, (crate::storage::MAX_DEFAULT_TEXT + 1) as u8]);
        let mut at = 0;
        assert_eq!(decode_default(&oversized_bytea, &mut at), None);

        let mut invalid_range = [0u8; MAX_DEFAULT_ENCODED];
        invalid_range[..4].copy_from_slice(&[22, 42, 0, 0]);
        let mut at = 0;
        assert_eq!(decode_default(&invalid_range[..4], &mut at), None);

        let invalid_numeric_sign = [7, 5, 0, 0, 0, 0, 0];
        let mut at = 0;
        assert_eq!(decode_default(&invalid_numeric_sign, &mut at), None);
    }

    #[test]
    fn stored_query_dependency_columns_round_trip_in_wal() {
        let mut dependencies = StoredQueryDependencies::EMPTY;
        dependencies
            .serialized_push(SerializedStoredQueryDependency {
                class: DependencyClass::Table,
                identity: StoredDependencyIdentity::from_storage(DependencyClass::Table, "t:31")
                    .unwrap(),
                schema: SqlName::parse("public").unwrap(),
                name: SqlName::parse("items").unwrap(),
                referenced_schema: SqlName::parse("").unwrap(),
                referenced_name: SqlName::parse("items").unwrap(),
                referenced_columns: ColumnSet::from_low_word(0b101),
                written_columns: ColumnSet::EMPTY,
            })
            .unwrap();
        dependencies
            .serialized_push(SerializedStoredQueryDependency {
                class: DependencyClass::Routine,
                identity: StoredDependencyIdentity::RoutineOid(
                    crate::storage::ROUTINE_OID_BASE + 7,
                ),
                schema: SqlName::parse("public").unwrap(),
                name: SqlName::parse("expanded").unwrap(),
                referenced_schema: SqlName::parse("").unwrap(),
                referenced_name: SqlName::parse("original_function").unwrap(),
                referenced_columns: crate::storage::ColumnSet::EMPTY,
                written_columns: crate::storage::ColumnSet::EMPTY,
            })
            .unwrap();
        let mut budget = crate::mem::budget::Budget::new(1024);
        let mut encoded = FixedBuf::new(&mut budget, "wal dependency test", 1024).unwrap();
        assert!(WalStoredQueryDependencies::Captured(dependencies.view()).append(&mut encoded));
        assert_eq!(
            decode_stored_query_dependencies(encoded.readable())
                .unwrap()
                .0,
            dependencies
        );
        assert_eq!(
            encoded.readable().len(),
            WalStoredQueryDependencies::Captured(dependencies.view()).encoded_len()
        );
        for (class, key) in [
            (DependencyClass::Table, "t:41"),
            (DependencyClass::View, "v:42"),
            (DependencyClass::Table, "t:9999999"),
            (DependencyClass::View, "v:9999999"),
            (DependencyClass::Domain, "d:1:41"),
            (DependencyClass::Enum, "e:2:42"),
            (DependencyClass::Composite, "c:3:43"),
        ] {
            let mut dependencies = StoredQueryDependencies::EMPTY;
            dependencies
                .serialized_push(SerializedStoredQueryDependency {
                    class,
                    identity: StoredDependencyIdentity::from_storage(class, key).unwrap(),
                    schema: SqlName::parse("public").unwrap(),
                    name: SqlName::parse("current_type").unwrap(),
                    referenced_schema: SqlName::parse("").unwrap(),
                    referenced_name: SqlName::parse("original_type").unwrap(),
                    referenced_columns: ColumnSet::EMPTY,
                    written_columns: ColumnSet::EMPTY,
                })
                .unwrap();
            encoded.clear();
            assert!(WalStoredQueryDependencies::Captured(dependencies.view()).append(&mut encoded));
            assert_eq!(
                encoded.readable().len(),
                WalStoredQueryDependencies::Captured(dependencies.view()).encoded_len()
            );
            assert_eq!(
                decode_stored_query_dependencies(encoded.readable())
                    .unwrap()
                    .0,
                dependencies
            );
            let mut wrong_kind = encoded.readable().to_vec();
            wrong_kind[4] = b'x';
            assert!(!validate_stored_query_dependencies(&wrong_kind));
            assert!(StoredDependencyIdentity::from_storage(class, "0").is_none());
        }
    }

    #[test]
    fn stored_relation_dependency_wal_rejects_missing_or_wrong_lifetimes() {
        let mut budget = crate::mem::budget::Budget::new(1024);
        let mut payload =
            FixedBuf::new(&mut budget, "relation dependency validation", 1024).unwrap();
        for (class, key) in [
            (DependencyClass::Table, "0"),
            (DependencyClass::View, "0"),
            (DependencyClass::Table, "t:0"),
            (DependencyClass::View, "v:0"),
            (DependencyClass::Table, "v:31"),
            (DependencyClass::View, "t:31"),
            (DependencyClass::Table, "t:10000000"),
            (DependencyClass::View, "v:18446744073709551616"),
            (DependencyClass::Table, "t:-1"),
            (DependencyClass::View, "v:"),
            (DependencyClass::Table, "t:1:31"),
        ] {
            let encode = |payload: &mut FixedBuf, key: &str| {
                payload.clear();
                assert!(payload.append(&[0xfc, 1, class as u8]));
                assert!(append_stored_dependency_name(payload, key));
                assert!(append_column_set(payload, ColumnSet::EMPTY));
                assert!(append_column_set(payload, ColumnSet::EMPTY));
                for name in ["public", "items", "", "items"] {
                    assert!(append_stored_dependency_name(payload, name));
                }
                assert!(payload.append(&0u32.to_le_bytes()));
            };
            encode(
                &mut payload,
                if class == DependencyClass::Table {
                    "t:31"
                } else {
                    "v:31"
                },
            );
            assert!(validate_stored_query_dependencies(payload.readable()));
            encode(&mut payload, key);
            assert!(
                !validate_stored_query_dependencies(payload.readable()),
                "{class:?} {key}"
            );
            assert!(decode_stored_query_dependencies(payload.readable()).is_none());
            assert!(StoredDependencyIdentity::from_storage(class, key).is_none());
        }
    }

    #[test]
    fn operation_does_not_embed_wide_schema_definitions() {
        assert!(
            core::mem::size_of::<WalOp<'static>>() < core::mem::size_of::<TableDefBuilder>(),
            "WalOp {} must remain smaller than TableDefBuilder {}",
            core::mem::size_of::<WalOp<'static>>(),
            core::mem::size_of::<TableDefBuilder>()
        );
        assert!(
            core::mem::size_of::<WalOp<'static>>()
                < core::mem::size_of::<crate::storage::DomainDef>()
        );
        assert!(
            core::mem::size_of::<WalOp<'static>>()
                < core::mem::size_of::<crate::storage::foreign::ForeignTableDefinition>()
        );
        assert!(
            core::mem::size_of::<WalOp<'static>>()
                < core::mem::size_of::<crate::storage::OperatorFamilyDefinition>()
        );
        assert!(
            core::mem::size_of::<WalOp<'static>>()
                < core::mem::size_of::<crate::storage::OperatorClassDefinition>()
        );
    }

    #[test]
    fn stored_default_boolean_flags_are_canonical() {
        crate::mem::guard::forbid_alloc(|| {
            for invalid in [2, 127, 255] {
                for encoded in [
                    [2, invalid, 0, 0],
                    [20, invalid, 0, 0],
                    [22, 0, invalid, 0],
                    [23, invalid, 0, 0],
                ] {
                    assert!(decode_default(&encoded, &mut 0).is_none());
                }
            }
            for valid in [0, 1] {
                assert_eq!(
                    decode_default(&[2, valid], &mut 0),
                    Some(Some(OwnedDatum::Bool(valid == 1)))
                );
            }
        });
    }

    #[test]
    fn subscription_creation_codec_requires_its_durable_source_identity() {
        let publications =
            [crate::storage::SqlName::EMPTY; crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS];
        let operation = |created_at| WalOp::CreateSubscription {
            created_at,
            name: "saved_subscription",
            owner: 0,
            connection: "host=127.0.0.1",
            publications,
            publication_count: 0,
            enabled: false,
            slot: crate::storage::SubscriptionSlot::Absent,
            behavior: crate::storage::SubscriptionBehavior::POSTGRESQL_18_DEFAULT,
            bootstrap: crate::storage::SubscriptionBootstrap::Deferred,
        };
        let mut budget = Budget::new(1024);
        let mut buffer = FixedBuf::new(&mut budget, "subscription creation payload", 1024).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(append_payload(&mut buffer, &operation(41)));
            assert_eq!(buffer.len(), encoded_payload_len(&operation(41)));
            assert!(matches!(
                decode_op(KIND_CREATE_SUBSCRIPTION, buffer.readable()),
                Some(WalOp::CreateSubscription { created_at: 41, .. })
            ));
            for length in 0..buffer.len() {
                assert!(
                    decode_op(KIND_CREATE_SUBSCRIPTION, &buffer.readable()[..length]).is_none()
                );
            }
            buffer.filled_mut()[..8].fill(0);
            assert!(decode_op(KIND_CREATE_SUBSCRIPTION, buffer.readable()).is_none());
            buffer.clear();
            assert!(!append_payload(&mut buffer, &operation(0)));
            assert!(buffer.is_empty());
        });
    }

    #[test]
    fn subscription_advance_codec_retains_its_complete_stream_identity() {
        let mut budget = Budget::new(1024);
        let mut buffer = FixedBuf::new(&mut budget, "subscription advance wal", 1024).unwrap();
        append_record(
            &mut buffer,
            9,
            &WalOp::AdvanceSubscription {
                name: "apply_changes",
                created_at: 41,
                definition_generation: 7,
                confirmed_lsn: 99,
                local_lsn: 101,
            },
        )
        .unwrap();
        let WalOp::AdvanceSubscription {
            name,
            created_at,
            definition_generation,
            confirmed_lsn,
            local_lsn,
        } = decode_record(&buffer.readable()[16..]).unwrap()
        else {
            panic!("expected subscription advance WAL operation");
        };
        assert_eq!(name, "apply_changes");
        assert_eq!(created_at, 41);
        assert_eq!(definition_generation, 7);
        assert_eq!(confirmed_lsn, 99);
        assert_eq!(local_lsn, 101);

        let legacy = &buffer.readable()[16..buffer.len() - 8];
        let WalOp::AdvanceSubscription { local_lsn, .. } = decode_record(legacy).unwrap() else {
            panic!("expected legacy subscription advance WAL operation");
        };
        assert_eq!(local_lsn, 0);
    }

    #[test]
    fn extended_statistics_codec_round_trips_every_kind_and_rejects_bad_degrees() {
        let mut data = crate::storage::ExtendedStatisticsData::EMPTY;
        data.valid = true;
        data.rows = 100;
        data.ndistinct_built = true;
        data.ndistinct[0] = 7;
        data.dependencies_built = true;
        data.dependency_degree_bits[1] = 0.5f64.to_bits();
        data.mcv[0] = crate::storage::ExtendedStatisticsMcv {
            count: 80,
            base_frequency_bits: 0.81f64.to_bits(),
            values: StackStr::from_str("{1,1}"),
        };
        data.n_mcv = 1;
        let captured = WalExtendedStatisticsData::Captured(&data);
        let mut budget = Budget::new(65536);
        let mut encoded = FixedBuf::new(
            &mut budget,
            "extended statistics wal",
            captured.encoded_len(),
        )
        .unwrap();
        assert!(captured.append(&mut encoded));
        assert_eq!(encoded.len(), captured.encoded_len());
        assert_eq!(
            WalExtendedStatisticsData::Encoded(encoded.readable())
                .materialize()
                .unwrap(),
            data
        );
        // An earlier format, without the leading magic, is rejected.
        assert!(
            WalExtendedStatisticsData::Encoded(&encoded.readable()[4..])
                .materialize()
                .is_err()
        );
        data.dependency_degree_bits[1] = 1.5f64.to_bits();
        let captured = WalExtendedStatisticsData::Captured(&data);
        encoded.clear();
        assert!(captured.append(&mut encoded));
        assert!(
            WalExtendedStatisticsData::Encoded(encoded.readable())
                .materialize()
                .is_err()
        );
    }

    #[test]
    fn object_acl_codec_keeps_routine_identity() {
        let mut budget = Budget::new(1024);
        let mut buffer = FixedBuf::new(&mut budget, "routine acl wal", 1024).unwrap();
        append_record(
            &mut buffer,
            9,
            &WalOp::SetObjectAcl {
                class: crate::storage::AccessClass::Routine as u8,
                object_oid: 16_401,
                schema: "public",
                name: "answer",
                grantee: "PUBLIC",
                grantor: "postgres",
                privileges: crate::storage::PrivilegeSet::EXECUTE,
                grant_options: crate::storage::PrivilegeSet::NONE,
                order: core::num::NonZeroU64::new(7).unwrap(),
            },
        )
        .unwrap();
        let WalOp::SetObjectAcl {
            object_oid, order, ..
        } = decode_record(&buffer.readable()[16..]).unwrap()
        else {
            panic!("expected object ACL WAL operation");
        };
        assert_eq!(object_oid, 16_401);
        assert_eq!(order.get(), 7);

        let mut invalid_budget = Budget::new(1024);
        let mut invalid =
            FixedBuf::new(&mut invalid_budget, "invalid object acl wal", 1024).unwrap();
        assert!(append_payload(
            &mut invalid,
            &WalOp::SetObjectAcl {
                class: crate::storage::AccessClass::Table as u8,
                object_oid: 0,
                schema: "public",
                name: "documents",
                grantee: "reader",
                grantor: "postgres",
                privileges: crate::storage::PrivilegeSet::EXECUTE,
                grant_options: crate::storage::PrivilegeSet::NONE,
                order: core::num::NonZeroU64::new(7).unwrap(),
            }
        ));
        assert!(decode_op(KIND_SET_OBJECT_ACL, invalid.readable()).is_none());
        invalid.clear();
        assert!(invalid.append(&buffer.readable()[HEADER_LEN..]));
        assert!(decode_op(KIND_SET_OBJECT_ACL, invalid.readable()).is_some());
        let length = invalid.len();
        for removed in 1..=8 {
            assert!(
                decode_op(KIND_SET_OBJECT_ACL, &invalid.readable()[..length - removed]).is_none()
            );
        }
        invalid.filled_mut()[length - 8..].fill(0);
        assert!(decode_op(KIND_SET_OBJECT_ACL, invalid.readable()).is_none());
    }

    #[test]
    fn enum_codec_preserves_label_identities_and_rejects_old_payloads() {
        let members = [
            crate::storage::EnumMember {
                identity: crate::storage::EnumLabelIdentity::parse(2),
                label: crate::storage::SqlName::parse("first").unwrap(),
                legacy_label: None,
                sort: 1.0,
            },
            crate::storage::EnumMember {
                identity: crate::storage::EnumLabelIdentity::parse(3),
                label: crate::storage::SqlName::parse("second").unwrap(),
                legacy_label: None,
                sort: 2.0,
            },
        ];
        let operation = WalOp::CreateEnum {
            slot: 0,
            created_at: 1,
            schema: "public",
            name: "mood",
            members: &members,
        };
        let mut bytes = [0; 4096];
        let payload = encode_catalog_operation(&operation, &mut bytes);
        assert!(matches!(
            decode_op(KIND_CREATE_ENUM_V3, payload),
            Some(WalOp::RestoreEnum { .. })
        ));
        assert!(decode_op(KIND_CREATE_ENUM_V3, &payload[..payload.len() - 1]).is_none());

        let mut legacy = [0; 256];
        legacy[2..10].copy_from_slice(&1u64.to_le_bytes());
        let mut at = 10;
        for value in ["mood", "public"] {
            legacy[at] = value.len() as u8;
            at += 1;
            legacy[at..at + value.len()].copy_from_slice(value.as_bytes());
            at += value.len();
        }
        legacy[at] = members.len() as u8;
        at += 1;
        for member in members {
            legacy[at] = member.label.as_str().len() as u8;
            at += 1;
            legacy[at..at + member.label.as_str().len()]
                .copy_from_slice(member.label.as_str().as_bytes());
            at += member.label.as_str().len();
            legacy[at..at + 8].copy_from_slice(&member.sort.to_le_bytes());
            at += 8;
        }
        let prefix = 10 + 1 + "mood".len() + 1 + "public".len();
        let mut wide = [0u8; 256];
        wide[..prefix].copy_from_slice(&legacy[..prefix]);
        wide[prefix..prefix + 4].copy_from_slice(&(members.len() as u32).to_le_bytes());
        wide[prefix + 4..at + 3].copy_from_slice(&legacy[prefix + 1..at]);
        assert!(decode_op(KIND_CREATE_ENUM_V2, &wide[..at + 3]).is_none());
        crate::mem::guard::forbid_alloc(|| {
            assert!(decode_op(KIND_CREATE_ENUM, &legacy[..at]).is_none());
        });
    }

    #[test]
    fn enum_value_identity_journal_versions_keep_source_and_hash_provenance() {
        let mut domain = crate::storage::DomainDef {
            created_at: 1,
            ..crate::storage::DomainDef::EMPTY
        };
        domain.schema = SqlName::parse("public").unwrap();
        domain.name = SqlName::parse("guarded_state").unwrap();
        domain.base = ColType::Enum(Some(crate::storage::TypeCreation::parse(1).unwrap()));
        domain.base_user_type = Some(crate::storage::UserTypeName::declaration(
            domain.schema,
            SqlName::parse("state").unwrap(),
        ));
        domain.n_checks = 1;
        domain.checks[0].identity = crate::storage::ConstraintIdentity::parse(2);
        domain.checks[0].name = SqlName::parse("allowed").unwrap();
        domain.checks[0].expression =
            StackStr::from_str("pos3ql-enum-check-v1\nVALUE = /*p3c:0*/'old'");
        let columns = crate::storage::ViewColumns::from_names(
            &["state"],
            &[crate::storage::ViewColumnType::INT4],
        )
        .unwrap()
        .with_default(
            0,
            crate::storage::ColumnDefault::Expression(StackStr::from_str(
                "pos3ql-enum-check-v1\n/*p3c:0*/'old'",
            )),
        )
        .unwrap()
        .with_default_identity(0, crate::storage::ConstraintIdentity::parse(31).unwrap())
        .unwrap();
        let dependencies = crate::storage::StoredQueryDependencies::EMPTY;
        let statistics = crate::storage::ExtendedStatisticsData::EMPTY;
        let mut budget = Budget::new(32768);
        let mut payload = FixedBuf::new(&mut budget, "enum journal versions", 16384).unwrap();
        let mut reencoded = FixedBuf::new(&mut budget, "enum journal replay", 16384).unwrap();
        let mut table = sample_def();
        table.columns[0].ctype =
            ColType::Enum(Some(crate::storage::TypeCreation::parse(1).unwrap()));
        table.columns[0].user_type = domain.base_user_type;
        table.columns[0].default = crate::storage::ColumnDefault::Expression(StackStr::from_str(
            "pos3ql-enum-check-v1\n/*p3c:0*/'old'",
        ));
        let attribute = usize::from(table.attribute_number(0) - 1);
        table.attribute_identities[attribute].default =
            crate::storage::ConstraintIdentity::parse(36);
        let operations = [
            (
                KIND_CREATE_TYPED,
                WalOp::CreateTable {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    definition: (&table).into(),
                },
            ),
            (KIND_CREATE_DOMAIN_TYPED, WalOp::CreateDomain(0, &domain)),
            (
                KIND_CREATE_VIEW_BOUND,
                WalOp::CreateView {
                    identity: crate::storage::ViewCatalogIdentity::new(0, 7, 0, 8).unwrap(),
                    schema: "public",
                    name: "states",
                    columns: WalViewColumns::Captured {
                        columns: &columns,
                        default_inputs: &crate::storage::StoredTypeInputs::EMPTY,
                    },
                    sql: "pos3ql-bound-query-v1\nSELECT /*p3e:0:0*/'old'::state",
                    path: "public",
                    options: crate::storage::ViewOptions::DEFAULT,
                    dependencies: WalStoredQueryDependencies::Captured(dependencies.view()),
                },
            ),
            (
                KIND_ANALYZE_EXTENDED_STATISTICS_V3,
                WalOp::AnalyzeExtendedStatistics {
                    schema: "public",
                    name: "state_statistics",
                    statistics: WalExtendedStatisticsData::Captured(&statistics),
                },
            ),
            (
                KIND_UPSERT_V2,
                WalOp::Upsert {
                    schema: "public",
                    table: "states",
                    rowid: 7,
                    row: b"ROWBYTES",
                    is_update: false,
                    old_row: None,
                    command_id: 3,
                },
            ),
        ];
        crate::mem::guard::forbid_alloc(|| {
            for (kind, operation) in &operations {
                payload.clear();
                assert_eq!(op_kind(operation), *kind);
                assert!(append_payload(&mut payload, operation));
                let decoded = decode_op(*kind, payload.readable()).unwrap();
                assert_eq!(op_kind(&decoded), *kind);
                reencoded.clear();
                assert!(append_payload(&mut reencoded, &decoded));
                assert_eq!(payload.readable(), reencoded.readable());
                for end in 0..payload.len() {
                    assert!(
                        decode_op(*kind, &payload.readable()[..end]).is_none(),
                        "accepted truncated kind {kind} at {end}"
                    );
                }
                assert!(reencoded.append(&[0]));
                assert!(decode_op(*kind, reencoded.readable()).is_none());
                match *kind {
                    KIND_CREATE_TYPED => {
                        assert!(decode_op(KIND_CREATE, payload.readable()).is_none());
                        let (_, decoded, _) = decode_table_payload(payload.readable()).unwrap();
                        assert_eq!(decoded.columns[0].default, table.columns[0].default);
                    }
                    KIND_CREATE_DOMAIN_TYPED => {
                        assert!(decode_op(KIND_CREATE_DOMAIN, payload.readable()).is_none());
                        assert_eq!(
                            decode_domain_payload(payload.readable())
                                .unwrap()
                                .1
                                .checks()[0]
                                .expression,
                            domain.checks[0].expression
                        );
                    }
                    KIND_CREATE_VIEW_BOUND => {
                        assert!(decode_op(KIND_CREATE_VIEW_V2, payload.readable()).is_none());
                        let WalOp::CreateView {
                            columns: decoded_columns,
                            ..
                        } = decoded
                        else {
                            panic!("expected typed view");
                        };
                        assert_eq!(
                            decoded_columns.decode().unwrap().0.default_at(0),
                            columns.default_at(0)
                        );
                    }
                    KIND_ANALYZE_EXTENDED_STATISTICS_V3 => {
                        for retired in [
                            KIND_ANALYZE_EXTENDED_STATISTICS,
                            KIND_ANALYZE_EXTENDED_STATISTICS_V2,
                        ] {
                            assert!(decode_op(retired, payload.readable()).is_none());
                        }
                    }
                    KIND_UPSERT_V2 => {
                        let old = decode_op(KIND_UPSERT, payload.readable()).unwrap();
                        assert_eq!(op_kind(&old), KIND_UPSERT_V2);
                    }
                    _ => unreachable!(),
                }
            }
        });
        domain.n_checks = 0;
        for element in [
            crate::sql::types::ArrElem::Enum(Some(crate::storage::TypeCreation::parse(7).unwrap())),
            crate::sql::types::ArrElem::Composite(Some(
                crate::storage::TypeCreation::parse(9).unwrap(),
            )),
            crate::sql::types::ArrElem::domain(
                crate::storage::TypeCreation::parse(11).unwrap(),
                ColType::Enum(Some(crate::storage::TypeCreation::parse(7).unwrap())),
            )
            .unwrap(),
        ] {
            domain.base = ColType::Array(element);
            let operation = WalOp::CreateDomain(0, &domain);
            crate::mem::guard::forbid_alloc(|| {
                payload.clear();
                assert_eq!(op_kind(&operation), KIND_CREATE_DOMAIN_TYPED);
                assert!(append_payload(&mut payload, &operation));
                let decoded = decode_op(KIND_CREATE_DOMAIN_TYPED, payload.readable()).unwrap();
                assert_eq!(op_kind(&decoded), KIND_CREATE_DOMAIN_TYPED);
                assert!(decode_op(KIND_CREATE_DOMAIN, payload.readable()).is_none());
                let (_, definition, _) = decode_domain_payload(payload.readable()).unwrap();
                let ColType::Array(rebound) = definition.base else {
                    panic!("expected array base");
                };
                assert_eq!(rebound.user_type_identity(), element.user_type_identity());
                assert_eq!(definition.base_user_type, domain.base_user_type);
                reencoded.clear();
                assert!(append_payload(&mut reencoded, &decoded));
                assert_eq!(payload.readable(), reencoded.readable());
                for end in 0..payload.len() {
                    assert!(
                        decode_op(KIND_CREATE_DOMAIN_TYPED, &payload.readable()[..end]).is_none()
                    );
                }
            });
        }
        domain.base = ColType::Enum(Some(crate::storage::TypeCreation::parse(1).unwrap()));
        domain.default_expr = Some(StackStr::from_str("pos3ql-enum-check-v1\n/*p3c:0*/'old'"));
        crate::mem::guard::forbid_alloc(|| {
            payload.clear();
            let operation = WalOp::CreateDomain(0, &domain);
            assert_eq!(op_kind(&operation), KIND_CREATE_DOMAIN_TYPED);
            assert!(append_payload(&mut payload, &operation));
            assert!(decode_op(KIND_CREATE_DOMAIN, payload.readable()).is_none());
            let (_, decoded, _) = decode_domain_payload(payload.readable()).unwrap();
            assert_eq!(decoded.default_expr, domain.default_expr);
            payload.clear();
            assert!(append_view_default(
                &mut payload,
                columns.default_at(0).unwrap()
            ));
            assert_eq!(payload.readable()[0], 3);
            let mut at = 0;
            assert_eq!(
                decode_view_default(payload.readable(), &mut at),
                columns.default_at(0)
            );
            assert_eq!(at, payload.len());
            reencoded.clear();
            assert!(reencoded.append(&[2]));
            assert!(reencoded.append(&payload.readable()[1..]));
            at = 0;
            assert!(decode_view_default(reencoded.readable(), &mut at).is_none());
        });
        let widest = OwnedDatum::RegObject {
            kind: crate::storage::RegObjectType::Regclass,
            referenced_oid: 1,
            len: crate::storage::MAX_DEFAULT_TEXT as u8,
            bytes: [b'x'; crate::storage::MAX_DEFAULT_TEXT],
        };
        crate::mem::guard::forbid_alloc(|| {
            payload.clear();
            assert!(append_default(&mut payload, &Some(widest)));
            assert_eq!(payload.len(), MAX_DEFAULT_ENCODED);
            let mut at = 0;
            assert_eq!(
                decode_default(payload.readable(), &mut at),
                Some(Some(widest))
            );
            assert_eq!(at, payload.len());
        });
    }

    #[test]
    fn prepared_catalog_row_codec_preserves_scope_absence_and_multiplicity() {
        use crate::storage::{
            CatalogRelationIdentity, CatalogRowImage, DatabaseOid, HistoricalCatalogRow,
        };
        use core::num::NonZeroU32;
        for has_index in [false, true] {
            let position = crate::storage::CatalogPosition::new(7, 17).unwrap();
            let mut bytes = [0; 32];
            let encoded = encode_catalog_operation(
                &WalOp::SetRelationIndexHint {
                    position,
                    has_index,
                },
                &mut bytes,
            );
            assert!(
                matches!(decode_op(KIND_SET_RELATION_INDEX_HINT, encoded), Some(WalOp::SetRelationIndexHint { position: actual, has_index: flag }) if actual == position && flag == has_index)
            );
            for end in 0..encoded.len() {
                assert!(decode_op(KIND_SET_RELATION_INDEX_HINT, &encoded[..end]).is_none());
            }
            let mut invalid = [0; 11];
            invalid.copy_from_slice(encoded);
            invalid[10] = 2;
            assert!(decode_op(KIND_SET_RELATION_INDEX_HINT, &invalid).is_none());
            invalid.copy_from_slice(encoded);
            invalid[2..10].fill(0);
            assert!(decode_op(KIND_SET_RELATION_INDEX_HINT, &invalid).is_none());
        }
        for database in [None, Some(DatabaseOid::POSTGRES)] {
            for before in [
                None,
                Some(CatalogRowImage {
                    bytes: b"old catalog row",
                    count: NonZeroU32::new(3).unwrap(),
                    root: None,
                }),
                Some(CatalogRowImage {
                    bytes: b"old catalog row",
                    count: NonZeroU32::new(1).unwrap(),
                    root: core::num::NonZeroU64::new(19),
                }),
            ] {
                let relation = CatalogRelationIdentity {
                    database,
                    relation: NonZeroU32::new(1234).unwrap(),
                };
                let row = HistoricalCatalogRow {
                    key: b"row key",
                    before,
                };
                let mut bytes = [0; 256];
                let payload = encode_catalog_operation(
                    &WalOp::PreparedCatalogRow { relation, row },
                    &mut bytes,
                );
                let Some(WalOp::PreparedCatalogRow {
                    relation: decoded_relation,
                    row: decoded_row,
                }) = decode_op(KIND_PREPARED_CATALOG_ROW, payload)
                else {
                    panic!("prepared catalog row did not round trip");
                };
                assert_eq!(decoded_relation, relation);
                assert_eq!(decoded_row, row);
                for end in 0..payload.len() {
                    assert!(decode_op(KIND_PREPARED_CATALOG_ROW, &payload[..end]).is_none());
                }
                let mut invalid = [0; 256];
                invalid[..payload.len()].copy_from_slice(payload);
                invalid[8..12].fill(0);
                assert!(decode_op(KIND_PREPARED_CATALOG_ROW, &invalid[..payload.len()]).is_none());
                invalid[..payload.len()].copy_from_slice(payload);
                invalid[12..16].copy_from_slice(&u32::from(before.is_none()).to_le_bytes());
                assert!(decode_op(KIND_PREPARED_CATALOG_ROW, &invalid[..payload.len()]).is_none());
                if before.is_none() {
                    invalid[..payload.len()].copy_from_slice(payload);
                    invalid[20..28].copy_from_slice(&19u64.to_le_bytes());
                    assert!(
                        decode_op(KIND_PREPARED_CATALOG_ROW, &invalid[..payload.len()]).is_none()
                    );
                }
            }
        }
    }

    #[test]
    fn builtin_routine_codec_keeps_database_routine_and_attributes() {
        use crate::storage::{BuiltinRoutineAttributes, BuiltinRoutineOid, RoutineVolatility};
        let lower = BuiltinRoutineOid::parse(870).unwrap();
        let mut attributes = BuiltinRoutineAttributes::catalog(lower).attributes;
        attributes.volatility = RoutineVolatility::Stable;
        attributes.cost_bits = Some(5.0f64.to_bits());
        let image = BuiltinRoutineAttributes::new(
            lower,
            attributes,
            &[crate::storage::RoutineConfig {
                name: crate::storage::SqlName::parse("search_path").unwrap(),
                value: crate::util::StackStr::from_str("pg_catalog, \"$user\""),
            }],
        )
        .unwrap();
        let operation = WalOp::SetBuiltinRoutine {
            database: 5,
            routine: lower,
            image: WalBuiltinRoutineImage::Captured(&image),
        };
        let mut bytes = [0; 256];
        let payload = encode_catalog_operation(&operation, &mut bytes);
        let Some(WalOp::SetBuiltinRoutine {
            database,
            routine,
            image: decoded,
        }) = decode_op(KIND_SET_BUILTIN_ROUTINE, payload)
        else {
            panic!("built-in routine row did not round trip");
        };
        assert_eq!((database, routine), (5, lower));
        assert_eq!(decoded.materialize(lower), Some(image));
        let mut invalid = [0; 256];
        invalid[..payload.len()].copy_from_slice(payload);
        // A truncated setting is corruption, not a shorter list.
        assert!(decode_op(KIND_SET_BUILTIN_ROUTINE, &invalid[..payload.len() - 1]).is_none());
        // Flags are bytes 0 or 1; any other value is corruption.
        invalid[8] = 2;
        assert!(decode_op(KIND_SET_BUILTIN_ROUTINE, &invalid[..payload.len()]).is_none());
        invalid[8] = 0;
        let Some(WalOp::SetBuiltinRoutine { image: changed, .. }) =
            decode_op(KIND_SET_BUILTIN_ROUTINE, &invalid[..payload.len()])
        else {
            panic!("a changed strictness is a valid built-in routine row");
        };
        assert_eq!(
            changed
                .materialize(lower)
                .map(|image| image.attributes.strict),
            Some(false)
        );
        invalid[..payload.len()].copy_from_slice(payload);
        invalid[4..8].copy_from_slice(&16_384i32.to_le_bytes());
        assert!(decode_op(KIND_SET_BUILTIN_ROUTINE, &invalid[..payload.len()]).is_none());
        assert!(decode_op(KIND_SET_BUILTIN_ROUTINE, &payload[..payload.len() - 1]).is_none());
    }

    #[test]
    fn parameter_acl_codec_is_typed_and_strict() {
        use crate::storage::{
            ParameterAclGrant, ParameterAclGrants, ParameterAclImage, ParameterAclOid,
        };
        let oid = ParameterAclOid::parse(20_001_001).unwrap();
        let grants = [ParameterAclGrant::parse(17002, 10, 3, 1).unwrap()];
        let operation = WalOp::SetParameterAcl {
            parameter: "event_triggers",
            expected: None,
            image: Some(
                ParameterAclImage::new(oid, ParameterAclGrants::from_slice(&grants)).unwrap(),
            ),
        };
        let mut bytes = [0; 4096];
        let payload = encode_catalog_operation(&operation, &mut bytes);
        let Some(WalOp::SetParameterAcl {
            parameter,
            expected,
            image: Some(image),
        }) = decode_op(KIND_SET_PARAMETER_ACL, payload)
        else {
            panic!("parameter ACL row did not round trip");
        };
        assert_eq!(parameter, "event_triggers");
        assert_eq!(expected, None);
        assert_eq!(image.oid(), oid);
        assert_eq!(image.grants().iter().next(), Some(grants[0]));

        let mut invalid = [0; 4096];
        invalid[..payload.len()].copy_from_slice(payload);
        let grant_options_offset = payload.len() - 1;
        invalid[grant_options_offset] = 4;
        assert!(decode_op(KIND_SET_PARAMETER_ACL, &invalid[..payload.len()]).is_none());
        assert!(decode_op(KIND_SET_PARAMETER_ACL, &payload[..payload.len() - 1]).is_none());
    }

    #[test]
    fn large_object_codec_keeps_unsigned_identity_and_catalog_order() {
        let mut budget = Budget::new(2048);
        let mut buffer = FixedBuf::new(&mut budget, "large-object WAL", 2048).unwrap();
        append_record(
            &mut buffer,
            9,
            &WalOp::CreateLargeObject {
                oid: u32::MAX,
                created_at: 73,
                allocated: true,
            },
        )
        .unwrap();
        let WalOp::CreateLargeObject {
            oid,
            created_at,
            allocated,
        } = decode_record(&buffer.readable()[16..]).unwrap()
        else {
            panic!("expected large-object creation WAL operation");
        };
        assert_eq!((oid, created_at), (u32::MAX, 73));
        assert!(allocated);

        buffer.clear();
        append_record(
            &mut buffer,
            10,
            &WalOp::SetObjectAcl {
                class: crate::storage::AccessClass::LargeObject as u8,
                object_oid: -1,
                schema: "",
                name: "4294967295",
                grantee: "PUBLIC",
                grantor: "postgres",
                privileges: crate::storage::PrivilegeSet::SELECT,
                grant_options: crate::storage::PrivilegeSet::NONE,
                order: core::num::NonZeroU64::new(7).unwrap(),
            },
        )
        .unwrap();
        let WalOp::SetObjectAcl { object_oid, .. } =
            decode_record(&buffer.readable()[16..]).unwrap()
        else {
            panic!("expected large-object ACL WAL operation");
        };
        assert_eq!(object_oid as u32, u32::MAX);
    }

    #[test]
    fn newest_role_and_column_acl_records_replay_from_the_journal() {
        let dir = temp_dir("role-column-acl-replay");
        let config = test_config(&dir);
        let mut budget = Budget::new(1 << 20);
        {
            let wal = Wal::open(&config, &mut budget).unwrap();
            wal.append_committed(
                1,
                &WalOp::SetRoleSetting {
                    role: Some("reader"),
                    database: Some(5),
                    name: "application_name",
                    value: Some("durable"),
                },
            )
            .unwrap();
            wal.append_committed(
                2,
                &WalOp::SetColumnAcl {
                    class: crate::storage::AccessClass::Table as u8,
                    schema: "public",
                    name: "documents",
                    column: 3,
                    grantee: "reader",
                    grantor: "postgres",
                    privileges: crate::storage::PrivilegeSet::SELECT,
                    grant_options: crate::storage::PrivilegeSet::NONE,
                },
            )
            .unwrap();
            wal.append_committed(
                3,
                &WalOp::Commit {
                    transaction_id: 1,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            wal.commit();
        }
        let mut replay_budget = Budget::new(1 << 20);
        let mut wal = Wal::open(&config, &mut replay_budget).unwrap();
        let seen = collect_replay_operations(&mut wal, 0);
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].contains("SetRoleSetting"), "{}", seen[0]);
        assert!(seen[1].contains("SetColumnAcl"), "{}", seen[1]);
        assert!(seen[1].contains("column: 3"), "{}", seen[1]);
    }

    #[test]
    fn newest_record_kinds_survive_journal_startup_and_wide_truncate_replay() {
        let dir = temp_dir("newest-record-kinds-wide-truncate-replay");
        let config = test_config(&dir);
        let mut tables = Vec::new();
        for table in 0..300 {
            let name = format!("t{table}");
            tables.extend_from_slice(&[1, b's', name.len() as u8]);
            tables.extend_from_slice(name.as_bytes());
        }
        let mut payload = 300_u16.to_le_bytes().to_vec();
        payload.extend_from_slice(&tables);
        payload.push(1);
        payload.extend_from_slice(&8_u32.to_le_bytes());
        crate::mem::guard::forbid_alloc(|| {
            assert!(matches!(
                decode_op(KIND_TRUNCATE_WIDE, &payload),
                Some(WalOp::Truncate {
                    table_count: 300,
                    command_id: 8,
                    ..
                })
            ));
            assert!(decode_op(KIND_TRUNCATE_WIDE, &payload[..payload.len() - 1]).is_none());
        });
        let flags_at = payload.len() - 5;
        payload[flags_at] = 4;
        assert!(decode_op(KIND_TRUNCATE_WIDE, &payload).is_none());
        payload[flags_at] = 1;
        payload[..2].copy_from_slice(&0_u16.to_le_bytes());
        assert!(decode_op(KIND_TRUNCATE_WIDE, &payload).is_none());
        payload[..2].copy_from_slice(&299_u16.to_le_bytes());
        assert!(decode_op(KIND_TRUNCATE_WIDE, &payload).is_none());
        let text_search = crate::storage::TextSearchDefinition::Parser {
            schema: crate::storage::SqlName::parse("public").unwrap(),
            name: crate::storage::SqlName::parse("parser_300").unwrap(),
            oid: 310_300,
            start: 3717,
            gettoken: 3718,
            end: 3719,
            headline: 3720,
            lextypes: 3721,
        };
        let mut budget = Budget::new(1 << 20);
        {
            let wal = Wal::open(&config, &mut budget).unwrap();
            wal.append_committed(
                1,
                &WalOp::BrinMaintenance {
                    index_created_at: 44,
                    pages_per_range: 32,
                    summarized_until_page: 128,
                    unsummarized_ranges: [0; crate::storage::MAX_BRIN_UNSUMMARIZED_RANGES],
                    range_count: 0,
                },
            )
            .unwrap();
            wal.append_committed(
                2,
                &WalOp::SetTextSearch {
                    slot: 300,
                    created_at: 16,
                    definition: text_search,
                },
            )
            .unwrap();
            wal.append_committed(
                3,
                &WalOp::Truncate {
                    tables: &tables,
                    table_count: 300,
                    cascade: true,
                    restart_identity: false,
                    command_id: 8,
                },
            )
            .unwrap();
            wal.append_committed(
                4,
                &WalOp::Commit {
                    transaction_id: 1,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            wal.commit();
        }
        let mut replay_budget = Budget::new(1 << 20);
        let mut wal = Wal::open(&config, &mut replay_budget).unwrap();
        let seen = collect_replay_operations(&mut wal, 0);
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(seen[0].contains("BrinMaintenance"));
        assert!(seen[1].contains("SetTextSearch") && seen[1].contains("slot: 300"));
        assert!(seen[2].contains("Truncate") && seen[2].contains("table_count: 300"));
    }

    #[test]
    fn column_acl_codec_accepts_view_relation_classes() {
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "view column acl wal", 1024).unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::SetColumnAcl {
                class: crate::storage::AccessClass::View as u8,
                schema: "public",
                name: "documents_view",
                column: 0,
                grantee: "reader",
                grantor: "postgres",
                privileges: crate::storage::PrivilegeSet::SELECT,
                grant_options: crate::storage::PrivilegeSet::NONE,
            }
        ));
        assert!(matches!(
            decode_op(KIND_SET_COLUMN_ACL, payload.readable()),
            Some(WalOp::SetColumnAcl {
                class,
                column: 0,
                ..
            }) if class == crate::storage::AccessClass::View as u8
        ));
    }

    #[test]
    fn extension_catalog_wal_round_trips_typed_dependencies() {
        let mut budget = Budget::new(4096);
        let mut buffer = FixedBuf::new(&mut budget, "extension wal", 4096).unwrap();
        append_record(
            &mut buffer,
            1,
            &WalOp::UpsertExtension {
                name: "typed_ext",
                schema: "extensions",
                version: "2.0",
                relocatable: true,
                owner: "postgres",
                created_at: 47,
            },
        )
        .unwrap();
        let Some(WalOp::UpsertExtension {
            name,
            schema,
            version,
            relocatable,
            owner,
            created_at,
        }) = decode_record(&buffer.readable()[16..])
        else {
            panic!("expected extension definition WAL operation");
        };
        assert_eq!(
            (name, schema, version, relocatable, owner, created_at),
            ("typed_ext", "extensions", "2.0", true, "postgres", 47)
        );

        buffer.clear();
        append_record(
            &mut buffer,
            2,
            &WalOp::SetExtensionDependency {
                extension: "typed_ext",
                class: crate::storage::AccessClass::Routine,
                object_oid: 100_007,
                schema: "extensions",
                name: "typed_identity",
                kind: crate::storage::ExtensionDependencyKind::Automatic,
                exists: true,
            },
        )
        .unwrap();
        let Some(WalOp::SetExtensionDependency {
            extension,
            class,
            object_oid,
            schema,
            name,
            kind,
            exists,
        }) = decode_record(&buffer.readable()[16..])
        else {
            panic!("expected extension dependency WAL operation");
        };
        assert_eq!(extension, "typed_ext");
        assert_eq!(class, crate::storage::AccessClass::Routine);
        assert_eq!(object_oid, 100_007);
        assert_eq!((schema, name), ("extensions", "typed_identity"));
        assert_eq!(kind, crate::storage::ExtensionDependencyKind::Automatic);
        assert!(exists);

        buffer.clear();
        append_record(
            &mut buffer,
            3,
            &WalOp::SetExtensionConfig {
                extension: "typed_ext",
                ordinal: 4,
                relation_kind: crate::storage::ExtensionConfigRelationKind::Table,
                schema: "extensions",
                name: "typed_config",
                condition: "WHERE NOT built_in",
                exists: true,
            },
        )
        .unwrap();
        let Some(WalOp::SetExtensionConfig {
            extension,
            ordinal,
            relation_kind,
            schema,
            name,
            condition,
            exists,
        }) = decode_record(&buffer.readable()[16..])
        else {
            panic!("expected extension configuration WAL operation");
        };
        assert_eq!(extension, "typed_ext");
        assert_eq!(ordinal, 4);
        assert_eq!(
            relation_kind,
            crate::storage::ExtensionConfigRelationKind::Table
        );
        assert_eq!((schema, name), ("extensions", "typed_config"));
        assert_eq!(condition, "WHERE NOT built_in");
        assert!(exists);

        buffer.clear();
        append_record(&mut buffer, 4, &WalOp::DropExtension { name: "typed_ext" }).unwrap();
        assert!(matches!(
            decode_record(&buffer.readable()[16..]),
            Some(WalOp::DropExtension { name: "typed_ext" })
        ));
    }

    fn test_config(dir: &str) -> Config {
        let mut c = Config::default_dev();
        c.data_dir = dir.to_string();
        c.wal_bytes = 1 << 16;
        c.wal_buffer_bytes = 1 << 12;
        c
    }

    fn temp_dir(name: &str) -> String {
        crate::config::unique_test_dir(&format!("wal-{name}"))
            .to_str()
            .unwrap()
            .to_string()
    }

    fn sample_exclusion_options() -> crate::storage::ExclusionKeyOptions {
        crate::storage::ExclusionKeyOptions {
            resolved_class: Some(crate::storage::IndexOperatorClass::Gist(
                crate::sql::types::GistOperatorClass::Range,
            )),
            ..crate::storage::ExclusionKeyOptions::DEFAULT
        }
    }

    fn sample_def() -> TableDefBuilder {
        let mut def = TableDefBuilder {
            name: SqlName::parse("t").unwrap(),
            columns: [ColumnMeta::EMPTY; MAX_COLUMNS],
            n_columns: 2,
            ..TableDefBuilder::empty()
        };
        def.columns[0] = ColumnMeta {
            name: SqlName::parse("id").unwrap(),
            ctype: ColType::Int4,
            type_mod: -1,
            collation: crate::sql::ast::Collation::None,
            storage: crate::sql::ast::ColumnStorage::Plain,
            compression: crate::sql::ast::ColumnCompression::Default,
            not_null: crate::storage::NotNullOrigin::Local,
            not_null_inheritable: true,
            not_null_validated: true,
            unique: true,
            primary: true,
            auto_increment: false,
            default: ColumnDefault::NONE,
            is_identity: false,
            identity_always: false,
            user_type: None,
            statistics_target: -1,
            statistics_options: crate::sql::ast::ColumnStatisticsOptions::DEFAULT,
            local: true,
        };
        def.columns[1] = ColumnMeta {
            name: SqlName::parse("v").unwrap(),
            ctype: ColType::Text,
            type_mod: -1,
            collation: crate::sql::ast::Collation::C,
            storage: crate::sql::ast::ColumnStorage::Extended,
            compression: crate::sql::ast::ColumnCompression::Lz4,
            not_null: crate::storage::NotNullOrigin::Nullable,
            not_null_inheritable: true,
            not_null_validated: true,
            unique: false,
            primary: false,
            auto_increment: false,
            default: ColumnDefault::Constant {
                value: OwnedDatum::Int4(7),
                expression: crate::util::StackStr::from_str("7"),
            },
            is_identity: false,
            identity_always: false,
            user_type: None,
            statistics_target: -1,
            statistics_options: crate::sql::ast::ColumnStatisticsOptions::DEFAULT,
            local: true,
        };
        def.has_toast = true;
        def.set_index_column_name(
            crate::storage::RelationIdentity::parse(9).unwrap(),
            1,
            Some(SqlName::parse("kept").unwrap()),
        )
        .unwrap();
        // Exercise every durable constraint state in one table record.
        let mut uk = UniqueKey::EMPTY;
        uk.name = SqlName::parse("t_id_v_key").unwrap();
        uk.columns[0] = 0;
        uk.columns[1] = 1;
        uk.n_cols = 2;
        uk.timing = crate::storage::ConstraintTiming::DeferrableDeferred;
        def.uniques[0] = uk;
        def.n_uniques = 1;
        let mut check = CheckConstraint::EMPTY;
        check.name = SqlName::parse("t_check").unwrap();
        core::fmt::Write::write_str(&mut check.expression, "id > 0").unwrap();
        check.validation = crate::storage::ConstraintValidation::NotEnforced;
        def.checks[0] = check;
        def.n_checks = 1;
        let mut fk = ForeignKey::EMPTY;
        fk.name = SqlName::parse("t_id_fkey").unwrap();
        fk.columns[0] = 0;
        fk.n_cols = 1;
        fk.parent = SqlName::parse("parent").unwrap();
        fk.parent_cols[0] = 3;
        fk.n_parent_cols = 1;
        fk.on_delete = FkAction::Restrict;
        fk.timing = crate::storage::ConstraintTiming::DeferrableImmediate;
        fk.validation = crate::storage::ConstraintValidation::EnforcedNotValid;
        fk.referenced_index = crate::storage::ReferencedIndex::Index(
            crate::storage::RelationIdentity::parse(7).unwrap(),
        );
        fk.action_triggers = crate::storage::ConstraintIdentity::parse(91);
        fk.check_triggers = crate::storage::ConstraintIdentity::parse(92);
        def.fkeys[0] = fk;
        def.n_fkeys = 1;
        let mut exclusion = crate::storage::ExclusionConstraint::EMPTY;
        exclusion.name = SqlName::parse("t_id_excl").unwrap();
        exclusion
            .push(
                crate::storage::ExclusionElement::Column(0),
                crate::storage::ExclusionOperator::from_oid(3897).unwrap(),
                sample_exclusion_options(),
            )
            .unwrap();
        exclusion
            .push(
                crate::storage::ExclusionElement::Expression("int4range(id, id + 1, '[]')"),
                crate::storage::ExclusionOperator::user(crate::storage::OPERATOR_OID_BASE + 9)
                    .unwrap(),
                crate::storage::ExclusionKeyOptions {
                    class: Some(crate::storage::IndexOperatorClass::Btree(
                        crate::sql::types::BtreeOperatorClass::TextPattern,
                    )),
                    resolved_class: Some(crate::storage::IndexOperatorClass::Btree(
                        crate::sql::types::BtreeOperatorClass::TextPattern,
                    )),
                    collation: crate::sql::ast::Collation::Posix,
                    explicit_collation: true,
                    descending: true,
                    nulls_first: false,
                },
            )
            .unwrap();
        exclusion.predicate = Some(crate::util::StackStr::from_str("id > 0"));
        exclusion.timing = crate::storage::ConstraintTiming::DeferrableDeferred;
        def.exclusions[0] = exclusion;
        def.n_exclusions = 1;
        def.attributes.initialize(def.n_columns).unwrap();
        def.set_column_key_name(0, SqlName::parse("t_pkey").unwrap())
            .unwrap();
        crate::storage::constraint_names::table(
            &mut def,
            crate::storage::constraint_names::GeneratedNames::InSchema(&|_| false),
        )
        .unwrap();
        for (position, identity) in def.table_index_identities_mut().enumerate() {
            *identity = crate::storage::RelationIdentity::parse(position as u64 + 100);
        }
        for (position, identity) in def.constraint_identities_mut().enumerate() {
            *identity = crate::storage::ConstraintIdentity::parse(position as u64 + 200);
        }
        def
    }

    #[test]
    fn stored_and_builder_table_backings_encode_identical_payloads_without_workspace() {
        let definition = sample_def();
        let attributes = usize::from(definition.attributes.count);
        let bytes = [
            core::mem::size_of_val(definition.columns()),
            core::mem::size_of_val(&definition.not_null_names[..definition.n_columns]),
            core::mem::size_of_val(&definition.attribute_identities[..attributes]),
            core::mem::size_of_val(&definition.inline_index_identities[..attributes]),
            core::mem::size_of_val(&definition.inline_constraint_identities[..attributes]),
            core::mem::size_of_val(definition.inline_key_names()),
            core::mem::size_of_val(definition.index_column_names()),
            core::mem::size_of_val(definition.uniques()),
            core::mem::size_of_val(definition.checks()),
            core::mem::size_of_val(definition.fkeys()),
            core::mem::size_of_val(definition.exclusions()),
            core::mem::size_of_val(&definition.attributes.slots[..attributes]),
        ]
        .into_iter()
        .map(|bytes| bytes.next_multiple_of(64))
        .sum();
        let payload_bytes = table_payload_len(&definition);
        let mut budget = Budget::new(
            crate::mem::lease_pool::LeasePool::budget_bytes(bytes, 12) + 2 * payload_bytes,
        );
        let pool = crate::mem::lease_pool::LeasePool::new(
            &mut budget,
            crate::mem::lease_pool::Purpose::TABLE_METADATA,
            bytes,
            12,
        )
        .unwrap();
        let mut from_builder =
            FixedBuf::new(&mut budget, "builder table payload", payload_bytes).unwrap();
        let mut from_stored =
            FixedBuf::new(&mut budget, "stored table payload", payload_bytes).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let stored = definition.freeze(&pool).unwrap();
            assert!(pool.lease::<u8>(1).is_err());
            let identity = crate::storage::CatalogPosition::new(0, 50).unwrap();
            let builder = WalOp::CreateTable {
                identity,
                definition: (&definition).into(),
            };
            let stored = WalOp::CreateTable {
                identity,
                definition: (&stored).into(),
            };
            assert_eq!(encoded_payload_len(&builder), payload_bytes);
            assert_eq!(encoded_payload_len(&stored), payload_bytes);
            assert!(append_payload(&mut from_builder, &builder));
            assert!(append_payload(&mut from_stored, &stored));
            assert_eq!(from_builder.readable(), from_stored.readable());
            let (position, decoded, _) = decode_table_payload(from_stored.readable()).unwrap();
            assert_eq!(position, identity);
            assert_eq!(decoded.columns(), definition.columns());
            assert_eq!(decoded.inline_key_names(), definition.inline_key_names());
            assert_eq!(
                decoded.index_column_names(),
                definition.index_column_names()
            );
            assert!(
                decoded
                    .constraint_identities()
                    .eq(definition.constraint_identities())
            );
            assert!(
                decoded
                    .table_index_identities()
                    .eq(definition.table_index_identities())
            );
            assert_eq!(
                decoded.inline_constraint_identities,
                definition.inline_constraint_identities
            );
            assert_eq!(decoded.uniques[0].identity, definition.uniques[0].identity);
            assert_eq!(
                decoded.exclusions[0].identity,
                definition.exclusions[0].identity
            );
            assert!(
                decoded.exclusions[0]
                    .elements()
                    .eq(definition.exclusions[0].elements())
            );
            assert_eq!(
                decoded.column_constraint_identity(0),
                definition.column_constraint_identity(0)
            );
        });
        assert!(pool.lease::<u8>(bytes).is_ok());
        assert_eq!(budget.remaining(), 0);
    }

    #[test]
    fn table_payload_rejects_unknown_and_overlong_exclusion_elements() {
        let definition = sample_def();
        let operation = WalOp::CreateTable {
            identity: crate::storage::CatalogPosition::new(0, 50).unwrap(),
            definition: (&definition).into(),
        };
        let mut budget = Budget::new(encoded_payload_len(&operation));
        let mut buffer = FixedBuf::new(
            &mut budget,
            "table payload",
            encoded_payload_len(&operation),
        )
        .unwrap();
        assert!(append_payload(&mut buffer, &operation));
        let payload = buffer.readable().to_vec();
        assert!(decode_table_payload(&payload).is_some());
        let expression = b"int4range(id, id + 1, '[]')";
        let at = payload
            .windows(expression.len())
            .position(|window| window == expression)
            .unwrap();
        // The element's tag precedes its two-byte length.
        assert_eq!(payload[at - 3], 1);
        let mut unknown_tag = payload.clone();
        unknown_tag[at - 3] = 2;
        assert!(decode_table_payload(&unknown_tag).is_none());
        let mut overlong = payload.clone();
        overlong[at - 2..at].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(decode_table_payload(&overlong).is_none());
        let mut invalid_text = payload;
        invalid_text[at] = 0xff;
        assert!(decode_table_payload(&invalid_text).is_none());
    }

    fn collect_replay(wal: &mut Wal) -> Vec<String> {
        collect_replay_from(wal, 0)
    }

    fn collect_replay_from(wal: &mut Wal, floor: u64) -> Vec<String> {
        let mut seen = Vec::new();
        wal.replay(floor, |lsn, record| {
            let operation = decode_record(record).unwrap();
            let shown = match operation {
                WalOp::RestoreTable(payload) => {
                    let (_, definition, _) = decode_table_payload(payload).unwrap();
                    format!("{lsn}:CreateTable({definition:?})")
                }
                WalOp::RestoreDomain(payload) => {
                    let (_, definition, _) = decode_domain_payload(payload).unwrap();
                    format!("{lsn}:CreateDomain({definition:?})")
                }
                operation => format!("{lsn}:{operation:?}"),
            };
            seen.push(shown);
            Ok(())
        })
        .unwrap();
        seen
    }

    fn collect_replay_operations(wal: &mut Wal, floor: u64) -> Vec<String> {
        collect_replay_from(wal, floor)
            .into_iter()
            .filter(|record| !record.contains(":Commit {"))
            .collect()
    }

    #[test]
    fn inline_key_name_payload_preserves_names_and_rejects_wrong_stable_attributes() {
        let definition = sample_def();
        let mut budget = Budget::new(32768);
        let mut payload =
            FixedBuf::new(&mut budget, "inline key name journal proof", 32768).unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateTable {
                identity: crate::storage::CatalogPosition::new(0, 50).unwrap(),
                definition: (&definition).into(),
            }
        ));
        let position = payload
            .readable()
            .windows(9)
            .position(|bytes| bytes == b"\x01\x00\x06t_pkey")
            .unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let (_, restored, _) = decode_table_payload(payload.readable()).unwrap();
            assert_eq!(restored.column_key_name(0), definition.column_key_name(0));
            for attribute in [0u16, 2, u16::MAX] {
                payload.filled_mut()[position..position + 2]
                    .copy_from_slice(&attribute.to_le_bytes());
                assert!(decode_table_payload(payload.readable()).is_none());
            }
        });
    }

    #[test]
    fn relation_identity_table_payload_rejects_missing_duplicate_and_invalid_index_stamps() {
        let definition = sample_def();
        let mut budget = Budget::new(1 << 20);
        let mut payload = FixedBuf::new(&mut budget, "relation identity payload", 32768).unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateTable {
                identity: crate::storage::CatalogPosition::new(0, 50).unwrap(),
                definition: (&definition).into(),
            }
        ));
        let bytes = payload.readable();
        assert!(decode_table_payload(bytes).is_some());
        assert!(decode_table_payload(&bytes[..bytes.len() - 1]).is_none());
        for invalid in [0, crate::storage::MAX_RELATION_GENERATION + 1, 101] {
            let mut corrupt = bytes.to_vec();
            // The type-input length and the empty expression dependency
            // count follow the constraint identities.
            let end = corrupt.len()
                - 5
                - definition.constraint_identities().count()
                    * crate::storage::ConstraintIdentity::ENCODED_BYTES;
            corrupt[end - 8..end].copy_from_slice(&invalid.to_le_bytes());
            assert!(
                decode_table_payload(&corrupt).is_none(),
                "accepted index creation stamp {invalid}"
            );
        }
    }

    #[test]
    fn constraint_identity_table_payload_rejects_missing_duplicate_and_pre_owner_stamps() {
        let definition = sample_def();
        let mut budget = Budget::new(32768);
        let mut payload = FixedBuf::new(&mut budget, "constraint identity payload", 32768).unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateTable {
                identity: crate::storage::CatalogPosition::new(0, 50).unwrap(),
                definition: (&definition).into(),
            }
        ));
        let length = payload.len();
        assert!(definition.constraint_identities().count() > 1);
        let first = definition
            .constraint_identities()
            .next()
            .unwrap()
            .unwrap()
            .created_at();
        // The last identity precedes the empty expression dependency count
        // and the type-input length.
        let last: [u8; 4] = payload.readable()[length - 9..length - 5]
            .try_into()
            .unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(decode_table_payload(payload.readable()).is_some());
            for missing in 1..=4 {
                assert!(decode_table_payload(&payload.readable()[..length - missing]).is_none());
            }
            for invalid in [0, 50, crate::storage::MAX_CONSTRAINT_CREATION + 1, first] {
                payload.filled_mut()[length - 9..length - 5]
                    .copy_from_slice(&(invalid as u32).to_le_bytes());
                assert!(
                    decode_table_payload(payload.readable()).is_none(),
                    "accepted constraint identity {invalid}"
                );
            }
            payload.filled_mut()[length - 9..length - 5].copy_from_slice(&last);
            assert!(decode_table_payload(payload.readable()).is_some());
        });
    }

    #[test]
    fn catalog_snapshot_table_payload_validates_unique_modes_and_attribute_layouts() {
        use crate::storage::UniqueKeyKind;
        let mut definition = sample_def();
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "typed table payload", 4096).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            for kind in [
                UniqueKeyKind::UniqueNullsDistinct,
                UniqueKeyKind::Primary,
                UniqueKeyKind::UniqueNullsNotDistinct,
            ] {
                definition.uniques[0].kind = kind;
                payload.clear();
                assert!(append_payload(
                    &mut payload,
                    &WalOp::CreateTable {
                        identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                        definition: (&definition).into(),
                    }
                ));
                let (_, restored, _) = decode_table_payload(payload.readable()).unwrap();
                assert_eq!(restored.uniques[0].kind, kind);
                assert_eq!(restored.attributes, definition.attributes);
                assert_eq!(restored.not_null_names[0], definition.not_null_names[0]);
                let name = definition.uniques[0].name.as_str().as_bytes();
                let kind_at = payload
                    .readable()
                    .windows(name.len())
                    .position(|bytes| bytes == name)
                    .unwrap()
                    + name.len();
                payload.filled_mut()[kind_at] = u8::MAX;
                assert!(decode_table_payload(payload.readable()).is_none());
                payload.filled_mut()[kind_at] = kind.code();
                payload.filled_mut()[kind_at + 1] = 0;
                assert!(decode_table_payload(payload.readable()).is_none());
            }
            definition.attributes.slots[1] = definition.attributes.slots[0];
            payload.clear();
            assert_eq!(
                append_record(
                    &mut payload,
                    1,
                    &WalOp::CreateTable {
                        identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                        definition: (&definition).into(),
                    }
                )
                .unwrap_err()
                .sqlstate,
                sqlstate::DATA_EXCEPTION
            );
            assert_eq!(payload.len(), 0);
        });
    }

    #[test]
    fn truncated_table_payload_is_rejected() {
        let definition = sample_def();
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "truncated table payload", 4096).unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateTable {
                identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                definition: (&definition).into()
            }
        ));
        let truncated_len = payload.len() - definition.n_columns;
        assert!(decode_op(KIND_CREATE, &payload.readable()[..truncated_len]).is_none());
    }

    #[test]
    fn table_payload_keeps_each_generated_column_kind() {
        let mut definition = sample_def();
        definition.columns[1].default = ColumnDefault::Generated {
            expression: StackStr::from_str("upper(id::text)"),
            kind: crate::storage::Generation::Virtual,
        };
        let mut budget = Budget::new(8192);
        let mut payload = FixedBuf::new(&mut budget, "generated table payload", 4096).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(append_payload(
                &mut payload,
                &WalOp::CreateTable {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    definition: (&definition).into(),
                }
            ));
            let (_, decoded, _) = decode_table_payload(payload.readable()).unwrap();
            assert_eq!(
                decoded.columns[1].default.generation(),
                Some(crate::storage::Generation::Virtual)
            );
            assert_eq!(decoded.columns[0].default.generation(), None);
        });
    }

    #[test]
    fn table_payload_requires_the_foreign_key_referenced_index() {
        let mut budget = Budget::new(8192);
        let mut payload = FixedBuf::new(&mut budget, "foreign key payload", 4096).unwrap();
        let mut pending = sample_def();
        pending.fkeys[0].referenced_index = crate::storage::ReferencedIndex::PendingKey;
        let mut marked = sample_def();
        let stamp = 0x0089_c3e1u32;
        marked.fkeys[0].referenced_index = crate::storage::ReferencedIndex::Index(
            crate::storage::RelationIdentity::parse(u64::from(stamp)).unwrap(),
        );
        crate::mem::guard::forbid_alloc(|| {
            let identity = crate::storage::CatalogPosition::new(0, 1).unwrap();
            assert!(!append_payload(
                &mut payload,
                &WalOp::CreateTable {
                    identity,
                    definition: (&pending).into(),
                }
            ));
            payload.clear();
            assert!(append_payload(
                &mut payload,
                &WalOp::CreateTable {
                    identity,
                    definition: (&marked).into(),
                }
            ));
            let (_, decoded, _) = decode_table_payload(payload.readable()).unwrap();
            assert_eq!(
                (
                    decoded.fkeys[0].inherited_from,
                    decoded.fkeys[0].action_triggers,
                    decoded.fkeys[0].check_triggers
                ),
                (
                    None,
                    crate::storage::ConstraintIdentity::parse(91),
                    crate::storage::ConstraintIdentity::parse(92)
                )
            );
            // Trigger stamps must fit the key: action triggers exactly when
            // it is not attached, and none for a NOT ENFORCED key.
            for (inherited_from, action, check, validation) in [
                (
                    None,
                    None,
                    Some(92),
                    crate::storage::ConstraintValidation::EnforcedValidated,
                ),
                (
                    Some(90),
                    Some(91),
                    Some(92),
                    crate::storage::ConstraintValidation::EnforcedValidated,
                ),
                (
                    None,
                    Some(91),
                    None,
                    crate::storage::ConstraintValidation::EnforcedValidated,
                ),
                (
                    None,
                    Some(91),
                    Some(92),
                    crate::storage::ConstraintValidation::NotEnforced,
                ),
            ] {
                let mut inconsistent = marked.clone();
                inconsistent.fkeys[0].inherited_from =
                    inherited_from.and_then(crate::storage::ConstraintIdentity::parse);
                inconsistent.fkeys[0].action_triggers =
                    action.and_then(crate::storage::ConstraintIdentity::parse);
                inconsistent.fkeys[0].check_triggers =
                    check.and_then(crate::storage::ConstraintIdentity::parse);
                inconsistent.fkeys[0].validation = validation;
                payload.clear();
                assert!(!append_payload(
                    &mut payload,
                    &WalOp::CreateTable {
                        identity,
                        definition: (&inconsistent).into(),
                    }
                ));
            }
            assert_eq!(
                decoded.fkeys[0].referenced_index.identity(),
                crate::storage::RelationIdentity::parse(u64::from(stamp))
            );
            // A zero stamp names no index and is rejected.
            let bytes = payload.readable();
            let at = bytes
                .windows(4)
                .position(|window| window == stamp.to_le_bytes())
                .unwrap();
            let mut zeroed = [0u8; 4096];
            let zeroed = &mut zeroed[..bytes.len()];
            zeroed.copy_from_slice(bytes);
            zeroed[at..at + 4].fill(0);
            assert!(decode_table_payload(zeroed).is_none());
        });
    }

    #[test]
    fn table_payload_rejects_versions_with_the_removed_increment_cache() {
        let definition = sample_def();
        let mut budget = Budget::new(8192);
        let mut current = FixedBuf::new(&mut budget, "current table payload", 4096).unwrap();
        let mut incompatible = FixedBuf::new(&mut budget, "old table payload", 4096).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(append_payload(
                &mut current,
                &WalOp::CreateTable {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    definition: (&definition).into(),
                }
            ));
            assert_eq!(current.readable()[0], TABLE_DEF_PAYLOAD_VERSION);
            assert!(decode_table_payload(current.readable()).is_some());
            for version in (0..TABLE_DEF_PAYLOAD_VERSION).chain(core::iter::once(u8::MAX)) {
                incompatible.clear();
                assert!(incompatible.append(&[version]));
                assert!(incompatible.append(&current.readable()[1..]));
                assert!(decode_table_payload(incompatible.readable()).is_none());
            }
        });
    }

    #[test]
    fn table_payload_keeps_a_not_valid_not_null_constraint_only_on_its_column() {
        let mut definition = sample_def();
        definition.columns[0].not_null_validated = false;
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "not valid payload", 4096).unwrap();
        let mut encode = |definition: &TableDefBuilder| {
            payload.clear();
            assert!(append_payload(
                &mut payload,
                &WalOp::CreateTable {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    definition: definition.into(),
                }
            ));
            let (_, restored, _) = decode_table_payload(payload.readable()).unwrap();
            (
                restored.columns[0].not_null_validated,
                restored.columns[1].not_null_validated,
            )
        };
        crate::mem::guard::forbid_alloc(|| {
            assert_eq!(encode(&definition), (false, true));
            // A nullable column encodes no NOT VALID bit, whatever it holds.
            definition.columns[1].not_null_validated = false;
            assert_eq!(encode(&definition), (false, true));
        });
    }

    #[test]
    fn table_payload_preserves_every_supported_collation_code() {
        let mut definition = sample_def();
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "table collation payload", 4096).unwrap();
        let named = [
            (1, false, false),
            (41, true, false),
            (9_999_999, false, true),
        ]
        .map(|(creation, database, unicode)| {
            crate::sql::ast::Collation::Catalog(
                crate::sql::ast::CatalogCollation::from_creation(creation, database, unicode)
                    .unwrap(),
            )
        });
        for collation in crate::sql::ast::Collation::BUILTIN
            .into_iter()
            .chain([crate::sql::ast::Collation::None])
            .chain(named)
        {
            definition.columns[1].collation = collation;
            crate::mem::guard::forbid_alloc(|| {
                payload.clear();
                assert!(append_payload(
                    &mut payload,
                    &WalOp::CreateTable {
                        identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                        definition: (&definition).into()
                    }
                ));
                assert_eq!(
                    payload.len(),
                    encoded_payload_len(&WalOp::CreateTable {
                        identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                        definition: (&definition).into(),
                    })
                );
                let (_, restored, _) = decode_table_payload(payload.readable()).unwrap();
                assert_eq!(restored.columns[1].collation, collation);
            });
        }
    }

    #[test]
    fn table_payload_round_trip_preserves_typed_partition_bounds() {
        let mut definition = sample_def();
        definition.columns[0].not_null = crate::storage::NotNullOrigin::LocalAndInherited;
        definition.inheritance.append(3).unwrap();
        definition.inheritance.append(7).unwrap();
        definition.type_membership = crate::storage::TableTypeMembership::Composite(
            crate::storage::TypeReference::from_storage("c:11:41").unwrap(),
        );
        definition.partition = PartitionDef::child(
            4,
            PartitionBound::Range {
                lower: [PartitionBoundValue::Value(OwnedDatum::Int4(10));
                    crate::storage::MAX_PARTITION_KEYS],
                upper: [PartitionBoundValue::Value(OwnedDatum::Int4(20));
                    crate::storage::MAX_PARTITION_KEYS],
                n_keys: 1,
            },
        );
        definition.partition.attachment.as_mut().unwrap().state =
            crate::storage::PartitionAttachmentState::DetachPending;
        definition.partition.detached_bound = Some(crate::storage::DetachedPartitionBound {
            identity: crate::storage::ConstraintIdentity::parse(300),
            name: SqlName::parse("detached_bound_check").unwrap(),
            scheme: crate::storage::PartitionScheme {
                strategy: PartitionStrategy::Range,
                keys: [0; crate::storage::MAX_PARTITION_KEYS],
                n_keys: 1,
            },
            bound: PartitionBound::Range {
                lower: [PartitionBoundValue::Value(OwnedDatum::Int4(10));
                    crate::storage::MAX_PARTITION_KEYS],
                upper: [PartitionBoundValue::Value(OwnedDatum::Int4(20));
                    crate::storage::MAX_PARTITION_KEYS],
                n_keys: 1,
            },
        });
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "partition table payload", 4096).unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateTable {
                identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                definition: (&definition).into()
            }
        ));
        let (_, restored, _) = decode_table_payload(payload.readable())
            .expect("partition table definition did not decode");
        assert_eq!(restored.inheritance.parents_ref(), &[3, 7]);
        assert_eq!(restored.type_membership, definition.type_membership);
        let Some(crate::storage::PartitionAttachment {
            parent,
            state,
            bound:
                PartitionBound::Range {
                    lower,
                    upper,
                    n_keys,
                },
            ..
        }) = restored.partition.attachment
        else {
            panic!("partition metadata lost")
        };
        assert_eq!((parent, n_keys), (4, 1));
        assert_eq!(
            state,
            crate::storage::PartitionAttachmentState::DetachPending
        );
        assert!(matches!(
            restored.partition.detached_bound,
            Some(crate::storage::DetachedPartitionBound {
                identity: Some(identity),
                name,
                scheme: crate::storage::PartitionScheme {
                    strategy: PartitionStrategy::Range,
                    n_keys: 1,
                    ..
                },
                bound: PartitionBound::Range { n_keys: 1, .. },
                ..
            }) if name.as_str() == "detached_bound_check" && identity.created_at() == 300
        ));
        assert_eq!(
            restored.columns[0].not_null,
            crate::storage::NotNullOrigin::LocalAndInherited
        );
        assert_eq!(restored.n_exclusions, 1);
        assert_eq!(
            restored.exclusions[0].elements().collect::<Vec<_>>(),
            [
                crate::storage::ExclusionElement::Column(0),
                crate::storage::ExclusionElement::Expression("int4range(id, id + 1, '[]')"),
            ]
        );
        assert_eq!(
            restored.exclusions[0].options(),
            sample_def().exclusions[0].options()
        );
        assert_eq!(
            restored.exclusions[0].operators()[1].oid(),
            crate::storage::OPERATOR_OID_BASE + 9
        );
        assert_eq!(
            (
                restored.exclusions[0].operators()[0],
                restored.exclusions[0].timing,
                restored.exclusions[0]
                    .predicate
                    .as_ref()
                    .map(|predicate| predicate.as_str()),
            ),
            (
                crate::storage::ExclusionOperator::from_oid(3897).unwrap(),
                crate::storage::ConstraintTiming::DeferrableDeferred,
                Some("id > 0"),
            )
        );
        assert_eq!(
            restored.uniques[0].timing,
            crate::storage::ConstraintTiming::DeferrableDeferred
        );
        assert_eq!(
            restored.checks[0].validation,
            crate::storage::ConstraintValidation::NotEnforced
        );
        assert_eq!(
            (
                restored.fkeys[0].timing,
                restored.fkeys[0].validation,
                restored.fkeys[0].referenced_index,
            ),
            (
                crate::storage::ConstraintTiming::DeferrableImmediate,
                crate::storage::ConstraintValidation::EnforcedNotValid,
                crate::storage::ReferencedIndex::Index(
                    crate::storage::RelationIdentity::parse(7).unwrap()
                ),
            )
        );
        assert!(matches!(
            lower[0],
            PartitionBoundValue::Value(OwnedDatum::Int4(10))
        ));
        assert!(matches!(
            upper[0],
            PartitionBoundValue::Value(OwnedDatum::Int4(20))
        ));
    }

    #[test]
    fn catalog_lifetime_privileges_and_partition_triggers_journal_rejects_corrupt_images() {
        use crate::storage::{
            CatalogIdentity, CatalogPosition, DefaultAclGrantImage, DefaultAclIdentity,
            DefaultPrivilegeClass, PartitionTriggerImage, PrivilegeSet, RoleOid, SchemaIdentity,
            TriggerEnabled,
        };
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "catalog image payload", 2048).unwrap();
        let mut restored = FixedBuf::new(&mut budget, "catalog image roundtrip", 2048).unwrap();
        let default = DefaultAclGrantImage {
            identity: DefaultAclIdentity {
                creation: CatalogIdentity::parse(41).unwrap(),
                owner: RoleOid::BOOTSTRAP,
                schema: Some(SchemaIdentity::parse(17).unwrap()),
                class: DefaultPrivilegeClass::Table,
            },
            grantee: Some(RoleOid::parse(16_400).unwrap()),
            privileges: PrivilegeSet::SELECT,
            grant_options: PrivilegeSet::NONE,
        };
        let trigger = PartitionTriggerImage {
            creation: CatalogIdentity::parse(42).unwrap(),
            trigger: CatalogPosition::new(3, 18).unwrap(),
            table: CatalogPosition::new(5, 19).unwrap(),
            enabled: TriggerEnabled::Replica,
        };
        let mut roundtrip = |operation: WalOp| {
            payload.clear();
            restored.clear();
            let kind = op_kind(&operation);
            crate::mem::guard::forbid_alloc(|| {
                assert!(append_payload(&mut payload, &operation));
                assert_eq!(payload.len(), encoded_payload_len(&operation));
                let decoded =
                    decode_op(kind, payload.readable()).expect("valid saved catalog image");
                assert!(append_payload(&mut restored, &decoded));
                assert_eq!(payload.readable(), restored.readable());
                for truncated in 0..payload.len() {
                    assert!(decode_op(kind, &payload.readable()[..truncated]).is_none());
                }
                assert!(payload.append(&[0]));
                assert!(decode_op(kind, payload.readable()).is_none());
            });
        };
        roundtrip(WalOp::SetDefaultAcl {
            slot: 3,
            expected: None,
            image: Some(default),
        });
        roundtrip(WalOp::SetDefaultAcl {
            slot: 3,
            expected: Some(default),
            image: None,
        });
        roundtrip(WalOp::SetDefaultAcl {
            slot: 3,
            expected: Some(default),
            image: Some(DefaultAclGrantImage {
                privileges: PrivilegeSet::INSERT,
                ..default
            }),
        });
        roundtrip(WalOp::SetPartitionTrigger {
            expected: None,
            image: Some(trigger),
        });
        roundtrip(WalOp::SetPartitionTrigger {
            expected: Some(trigger),
            image: None,
        });
        roundtrip(WalOp::SetPartitionTrigger {
            expected: Some(trigger),
            image: Some(PartitionTriggerImage {
                enabled: TriggerEnabled::Disabled,
                ..trigger
            }),
        });
        roundtrip(WalOp::ReserveCatalogSequence(
            core::num::NonZeroU64::new(43).unwrap(),
        ));
        let membership = CatalogPosition::new(3, 43).unwrap();
        roundtrip(WalOp::UpsertRoleMembership {
            identity: membership,
            role: RoleOid::BOOTSTRAP,
            member: RoleOid::parse(16_400).unwrap(),
            grantor: RoleOid::BOOTSTRAP,
            options: crate::storage::RoleMembershipOptions::DEFAULT,
        });
        roundtrip(WalOp::DropRoleMembership {
            identity: membership,
        });
        assert!(decode_op(KIND_CATALOG_RESERVATION, &[0; 8]).is_none());
        payload.clear();
        assert!(append_payload(
            &mut payload,
            &WalOp::UpsertRoleMembership {
                identity: membership,
                role: RoleOid::BOOTSTRAP,
                member: RoleOid::parse(16_400).unwrap(),
                grantor: RoleOid::BOOTSTRAP,
                options: crate::storage::RoleMembershipOptions::DEFAULT,
            }
        ));
        let valid = payload.readable().to_vec();
        for oid in [0i32, 11, 16_384, -1] {
            for offset in [10, 14, 18] {
                let mut corrupt = valid.clone();
                corrupt[offset..offset + 4].copy_from_slice(&oid.to_le_bytes());
                assert!(decode_op(KIND_UPSERT_ROLE_MEMBERSHIP, &corrupt).is_none());
            }
        }
        payload.clear();
        assert!(append_payload(
            &mut payload,
            &WalOp::SetPartitionTrigger {
                expected: None,
                image: Some(trigger)
            }
        ));
        let valid = payload.readable().to_vec();
        for (offset, replacement) in [(0, 0), (0, 4), (25, b'?')] {
            let mut corrupt = valid.clone();
            corrupt[offset] = replacement;
            assert!(decode_op(KIND_SET_PARTITION_TRIGGER, &corrupt).is_none());
        }
        for birth in [0u32, 10_000_000, u32::MAX] {
            let mut corrupt = valid.clone();
            corrupt[1..5].copy_from_slice(&birth.to_le_bytes());
            assert!(decode_op(KIND_SET_PARTITION_TRIGGER, &corrupt).is_none());
        }
        payload.clear();
        assert!(append_payload(
            &mut payload,
            &WalOp::SetDefaultAcl {
                slot: 3,
                expected: None,
                image: Some(default)
            }
        ));
        let valid = payload.readable().to_vec();
        for (offset, replacement) in [(2, 0), (2, 4), (11, 255), (12, 4)] {
            let mut corrupt = valid.clone();
            corrupt[offset] = replacement;
            assert!(decode_op(KIND_SET_DEFAULT_ACL, &corrupt).is_none());
        }
    }

    #[test]
    fn create_trigger_payload_requires_typed_qualification() {
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "trigger payload", 1024).unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateTrigger {
                identity: crate::storage::CatalogPosition::new(3, 41).unwrap(),
                name: "audit_row",
                target: TriggerTargetKind::Table,
                table_schema: "public",
                table: "orders",
                function_schema: "public",
                function: "audit_order",
                or_replace: false,
                constraint: false,
                constraint_timing: crate::storage::ConstraintTiming::NotDeferrable.code(),
                referenced_schema: None,
                referenced_table: None,
                timing: 0,
                level: crate::sql::ast::TriggerLevel::Row,
                events: crate::sql::ast::TriggerEvents::from_bits(1).unwrap(),
                update_columns: ColumnSet::EMPTY,
                old_table: None,
                new_table: None,
                when: None,
                arguments: [""; crate::storage::MAX_TRIGGER_ARGUMENTS],
                argument_count: 0,
            },
        ));
        let incomplete_payload = &payload.readable()[..payload.len() - 10];
        assert!(decode_op(KIND_CREATE_TRIGGER_V2, incomplete_payload).is_none());
    }

    #[test]
    fn create_trigger_payload_retains_transition_table_aliases() {
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "transition trigger payload", 1024).unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateTrigger {
                identity: crate::storage::CatalogPosition::new(3, 41).unwrap(),
                name: "audit_statement",
                target: TriggerTargetKind::Table,
                table_schema: "public",
                table: "orders",
                function_schema: "public",
                function: "audit_orders",
                or_replace: false,
                constraint: false,
                constraint_timing: crate::storage::ConstraintTiming::NotDeferrable.code(),
                referenced_schema: None,
                referenced_table: None,
                timing: 1,
                level: crate::sql::ast::TriggerLevel::Statement,
                events: crate::sql::ast::TriggerEvents::from_bits(2).unwrap(),
                update_columns: ColumnSet::EMPTY,
                old_table: Some("old_orders"),
                new_table: Some("new_orders"),
                when: None,
                arguments: [""; crate::storage::MAX_TRIGGER_ARGUMENTS],
                argument_count: 0,
            },
        ));
        let Some(WalOp::CreateTrigger {
            old_table,
            new_table,
            ..
        }) = decode_op(KIND_CREATE_TRIGGER_V2, payload.readable())
        else {
            panic!("transition trigger did not decode");
        };
        assert_eq!(old_table, Some("old_orders"));
        assert_eq!(new_table, Some("new_orders"));
    }

    #[test]
    fn create_view_trigger_payload_retains_its_relation_kind() {
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "view trigger payload", 1024).unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateTrigger {
                identity: crate::storage::CatalogPosition::new(3, 41).unwrap(),
                name: "write_view",
                target: TriggerTargetKind::View,
                table_schema: "public",
                table: "orders_view",
                function_schema: "public",
                function: "write_orders",
                or_replace: false,
                constraint: false,
                constraint_timing: crate::storage::ConstraintTiming::NotDeferrable.code(),
                referenced_schema: None,
                referenced_table: None,
                timing: 2,
                level: crate::sql::ast::TriggerLevel::Row,
                events: crate::sql::ast::TriggerEvents::from_bits(1).unwrap(),
                update_columns: ColumnSet::EMPTY,
                old_table: None,
                new_table: None,
                when: None,
                arguments: [""; crate::storage::MAX_TRIGGER_ARGUMENTS],
                argument_count: 0,
            },
        ));
        let Some(WalOp::CreateTrigger { target, timing, .. }) =
            decode_op(KIND_CREATE_TRIGGER_V2, payload.readable())
        else {
            panic!("view trigger did not decode");
        };
        assert_eq!(target, TriggerTargetKind::View);
        assert_eq!(timing, 2);
    }

    #[test]
    fn view_catalog_identity_rejects_missing_zero_and_reused_stamps() {
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "view identity codec", 2048).unwrap();
        let columns = crate::storage::ViewColumns::from_names(
            &["value"],
            &[crate::storage::ViewColumnType::INT4],
        )
        .unwrap();
        let dependencies = crate::storage::StoredQueryDependencies::EMPTY;
        let identity = crate::storage::ViewCatalogIdentity::new(2, 7, 3, 8).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(append_payload(
                &mut payload,
                &WalOp::CreateView {
                    identity,
                    schema: "public",
                    name: "retained_view",
                    columns: WalViewColumns::Captured {
                        columns: &columns,
                        default_inputs: &crate::storage::StoredTypeInputs::EMPTY
                    },
                    sql: "SELECT 1 AS value",
                    path: "public",
                    options: crate::storage::ViewOptions::DEFAULT,
                    dependencies: WalStoredQueryDependencies::Captured(dependencies.view()),
                }
            ));
            let Some(WalOp::CreateView {
                identity: decoded, ..
            }) = decode_op(KIND_CREATE_VIEW_V2, payload.readable())
            else {
                panic!("view identity did not decode");
            };
            assert_eq!(decoded, identity);
            // Views journaled without column types are rejected.
            assert!(decode_op(KIND_CREATE_VIEW, payload.readable()).is_none());
            for end in 0..crate::storage::ViewCatalogIdentity::ENCODED_BYTES {
                assert!(decode_op(KIND_CREATE_VIEW_V2, &payload.readable()[..end]).is_none());
            }
            payload.filled_mut()[2..10].fill(0);
            assert!(decode_op(KIND_CREATE_VIEW_V2, payload.readable()).is_none());
            payload.filled_mut()[2..10].copy_from_slice(&7u64.to_le_bytes());
            payload.filled_mut()[12..20].fill(0);
            assert!(decode_op(KIND_CREATE_VIEW_V2, payload.readable()).is_none());
            payload.filled_mut()[12..20].copy_from_slice(&7u64.to_le_bytes());
            assert!(decode_op(KIND_CREATE_VIEW_V2, payload.readable()).is_none());
        });
    }

    #[test]
    fn policy_and_view_security_payloads_roundtrip() {
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "security payload", 4096).unwrap();
        let roles = [SqlName::parse("reader").unwrap()];
        let dependencies = crate::storage::StoredQueryDependencies::EMPTY;
        let create_columns = crate::storage::ViewColumns::from_derived_names(
            &["value"],
            &[crate::storage::ViewColumnType::INT4],
        )
        .unwrap()
        .with_default(
            0,
            crate::storage::ColumnDefault::Expression(StackStr::from_str("random()")),
        )
        .unwrap()
        .with_default_identity(0, crate::storage::ConstraintIdentity::parse(32).unwrap())
        .unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::SetPolicy {
                identity: crate::storage::CatalogPosition::new(3, 41).unwrap(),
                schema: "public",
                table: "protected",
                name: "reader_rows",
                command: crate::storage::PolicyCommandKind::Update.code(),
                permissive: false,
                roles: WalPolicyRoles::Names(&roles),
                using: Some("tenant = 'reader'"),
                with_check: Some("tenant = current_user"),
                dependencies: WalStoredQueryDependencies::Captured(dependencies.view()),
            },
        ));
        let Some(WalOp::SetPolicy {
            command,
            permissive,
            roles,
            using,
            with_check,
            ..
        }) = decode_op(KIND_SET_POLICY_V2, payload.readable())
        else {
            panic!("policy payload did not decode");
        };
        assert_eq!(command, crate::storage::PolicyCommandKind::Update.code());
        assert!(!permissive);
        assert_eq!(roles.len(), 1);
        assert_eq!(roles.iter().next(), Some("reader"));
        assert_eq!(using, Some("tenant = 'reader'"));
        assert_eq!(with_check, Some("tenant = current_user"));

        payload.clear();
        let append_name = |buffer: &mut FixedBuf, value: &str| {
            buffer.append(&[value.len() as u8]) && buffer.append(value.as_bytes())
        };
        let using = "tenant = 'reader'";
        let with_check = "tenant = current_user";
        assert!(
            payload.append(
                &crate::storage::CatalogPosition::new(3, 41)
                    .unwrap()
                    .encode()
            )
        );
        assert!(
            append_name(&mut payload, "public")
                && append_name(&mut payload, "protected")
                && append_name(&mut payload, "reader_rows")
                && payload.append(&[crate::storage::PolicyCommandKind::Update.code(), 0, 1,])
                && append_name(&mut payload, "reader")
                && payload.append(&(using.len() as u16).to_le_bytes())
                && payload.append(using.as_bytes())
                && payload.append(&(with_check.len() as u16).to_le_bytes())
                && payload.append(with_check.as_bytes())
                && WalStoredQueryDependencies::Captured(dependencies.view()).append(&mut payload)
        );
        let Some(WalOp::SetPolicy { roles, .. }) = decode_op(KIND_SET_POLICY, payload.readable())
        else {
            panic!("legacy policy payload did not decode");
        };
        assert_eq!(roles.iter().collect::<Vec<_>>(), ["reader"]);

        payload.clear();
        let written_options = crate::storage::ViewOptions {
            security: crate::storage::ViewSecurity::Invoker,
            security_barrier: crate::storage::ViewSecurityBarrier::Enabled,
            check_option: Some(crate::storage::ViewCheckOption::Cascaded),
            query_origin: crate::storage::ViewQueryOrigin::ReturnRule,
            order: crate::storage::ViewOptionOrder::EMPTY
                .with_last(
                    crate::sql::ast::ViewOptionName::CheckOption,
                    crate::storage::ReloptionSpelling::new("CASCADED").unwrap(),
                )
                .with_last(
                    crate::sql::ast::ViewOptionName::SecurityInvoker,
                    crate::storage::ReloptionSpelling::new("on").unwrap(),
                )
                .with_last(
                    crate::sql::ast::ViewOptionName::SecurityBarrier,
                    crate::storage::ReloptionSpelling::new("1").unwrap(),
                ),
        };
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateView {
                identity: crate::storage::ViewCatalogIdentity::new(0, 7, 0, 8).unwrap(),
                schema: "public",
                name: "reader_view",
                columns: WalViewColumns::Captured {
                    columns: &create_columns,
                    default_inputs: &crate::storage::StoredTypeInputs::EMPTY
                },
                sql: "SELECT * FROM protected",
                path: "public",
                options: written_options,
                dependencies: WalStoredQueryDependencies::Captured(dependencies.view()),
            },
        ));
        let Some(WalOp::CreateView {
            identity,
            options,
            columns,
            ..
        }) = decode_op(KIND_CREATE_VIEW_V2, payload.readable())
        else {
            panic!("view payload did not decode");
        };
        assert_eq!(
            identity,
            crate::storage::ViewCatalogIdentity::new(0, 7, 0, 8).unwrap()
        );
        let (columns, _) = columns.decode().unwrap();
        assert_eq!(options, written_options);
        assert!(!columns.has_aliases());
        assert_eq!(columns.names()[0].as_str(), "value");
        assert!(matches!(
            columns.default_at(0),
            Some(crate::storage::ColumnDefault::Expression(source)) if source.as_str() == "random()"
        ));
        payload.clear();
        let columns = crate::storage::ViewColumns::from_names(
            &["published_value", "live_value"],
            &[crate::storage::ViewColumnType::INT4; 2],
        )
        .unwrap()
        .with_default(
            0,
            crate::storage::ColumnDefault::Constant {
                value: OwnedDatum::Int4(22),
                expression: StackStr::from_str("22"),
            },
        )
        .and_then(|columns| {
            columns.with_default(
                1,
                crate::storage::ColumnDefault::Expression(StackStr::from_str("random()")),
            )
        })
        .unwrap()
        .with_default_identity(0, crate::storage::ConstraintIdentity::parse(33).unwrap())
        .unwrap()
        .with_default_identity(1, crate::storage::ConstraintIdentity::parse(34).unwrap())
        .unwrap();
        assert!(append_payload(
            &mut payload,
            &WalOp::SetViewColumns {
                schema: "public",
                name: "reader_view",
                columns: WalViewColumns::Captured {
                    columns: &columns,
                    default_inputs: &crate::storage::StoredTypeInputs::EMPTY
                },
            },
        ));
        let Some(WalOp::SetViewColumns { columns, .. }) =
            decode_op(KIND_SET_VIEW_COLUMNS_V2, payload.readable())
        else {
            panic!("view-column payload did not decode");
        };
        let (columns, _) = columns.decode().unwrap();
        assert!(columns.has_aliases());
        assert_eq!(columns.names()[0].as_str(), "published_value");
        assert!(matches!(
            columns.default_at(0),
            Some(crate::storage::ColumnDefault::Constant {
                value: OwnedDatum::Int4(22),
                ..
            })
        ));
        assert!(matches!(
            columns.default_at(1),
            Some(crate::storage::ColumnDefault::Expression(source)) if source.as_str() == "random()"
        ));
        payload.clear();
        assert!(append_payload(
            &mut payload,
            &WalOp::SetViewOptions {
                schema: "public",
                name: "reader_view",
                options: written_options,
            },
        ));
        assert!(matches!(
            decode_op(KIND_SET_VIEW_OPTIONS, payload.readable()),
            Some(WalOp::SetViewOptions { options, .. }) if options == written_options
        ));
        // Options outside their listed order are corrupt, not defaults.
        payload.clear();
        assert!(append_payload(
            &mut payload,
            &WalOp::SetViewOptions {
                schema: "public",
                name: "reader_view",
                options: crate::storage::ViewOptions {
                    order: crate::storage::ViewOptionOrder::EMPTY,
                    ..written_options
                },
            },
        ));
        assert!(decode_op(KIND_SET_VIEW_OPTIONS, payload.readable()).is_none());
    }

    #[test]
    fn create_trigger_payload_retains_arguments() {
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "trigger argument payload", 1024).unwrap();
        let mut arguments = [""; crate::storage::MAX_TRIGGER_ARGUMENTS];
        arguments[0] = "audit";
        arguments[1] = "v1";
        assert!(append_payload(
            &mut payload,
            &WalOp::CreateTrigger {
                identity: crate::storage::CatalogPosition::new(3, 41).unwrap(),
                name: "audit_row",
                target: TriggerTargetKind::Table,
                table_schema: "public",
                table: "orders",
                function_schema: "public",
                function: "audit_order",
                or_replace: false,
                constraint: false,
                constraint_timing: crate::storage::ConstraintTiming::NotDeferrable.code(),
                referenced_schema: None,
                referenced_table: None,
                timing: 0,
                level: crate::sql::ast::TriggerLevel::Row,
                events: crate::sql::ast::TriggerEvents::from_bits(1).unwrap(),
                update_columns: ColumnSet::EMPTY,
                old_table: None,
                new_table: None,
                when: None,
                arguments,
                argument_count: 2,
            },
        ));
        let Some(WalOp::CreateTrigger {
            arguments,
            argument_count,
            ..
        }) = decode_op(KIND_CREATE_TRIGGER_V2, payload.readable())
        else {
            panic!("trigger arguments did not decode");
        };
        assert_eq!(argument_count, 2);
        assert_eq!(&arguments[..argument_count], ["audit", "v1"]);
    }

    #[test]
    fn composite_lifecycle_payload_keeps_slot_and_physical_attributes() {
        let mut fields =
            [crate::storage::CompositeFieldDef::EMPTY; crate::storage::MAX_COMPOSITE_FIELDS];
        fields[0] = crate::storage::CompositeFieldDef {
            attribute_number: 1,
            name: crate::storage::SqlName::parse("retained").unwrap(),
            ctype: ColType::Composite(Some(crate::storage::TypeCreation::parse(3).unwrap())),
            type_mod: -1,
            collation: crate::sql::ast::Collation::None,
            user_type: Some(crate::storage::UserTypeName::declaration(
                crate::storage::SqlName::parse("public").unwrap(),
                crate::storage::SqlName::parse("root").unwrap(),
            )),
            dropped: false,
            not_null: true,
        };
        fields[1] = crate::storage::CompositeFieldDef {
            attribute_number: 2,
            name: crate::storage::SqlName::parse("........pg.dropped.2........").unwrap(),
            ctype: ColType::Text,
            type_mod: -1,
            collation: crate::sql::ast::Collation::Default,
            user_type: None,
            dropped: true,
            not_null: false,
        };
        let definition = crate::storage::CompositeDef {
            database: crate::storage::DatabaseOid::POSTGRES,
            created_at: 1,
            schema: crate::storage::SqlName::parse("public").unwrap(),
            name: crate::storage::SqlName::parse("evolving").unwrap(),
            ownership: crate::storage::Ownership::BOOTSTRAP,
            fields,
            n_fields: 2,
            pending_definition: None,
            ddl_state: crate::storage::CatalogDdlState::Absent,
        };
        let op = WalOp::CreateComposite {
            slot: 7,
            definition: &definition,
        };
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "composite WAL", 2048).unwrap();
        assert!(append_payload(&mut payload, &op));
        let (slot, definition) =
            decode_composite_payload(payload.readable(), true).expect("composite WAL decodes");
        assert_eq!(slot, 7);
        assert_eq!(definition.fields()[0].attribute_number, 1);
        assert!(definition.fields()[0].not_null);
        assert_eq!(
            definition.fields()[0]
                .user_type
                .expect("composite field identity")
                .name
                .as_str(),
            "root"
        );
        assert_eq!(definition.fields()[1].attribute_number, 2);
        assert!(definition.fields()[1].dropped);
        assert_eq!(
            definition.fields()[1].collation,
            crate::sql::ast::Collation::Default
        );

        payload.clear();
        let drop = WalOp::DropComposite {
            schema: "public",
            name: "evolving",
        };
        assert!(append_payload(&mut payload, &drop));
        assert!(matches!(
            decode_op(KIND_DROP_COMPOSITE, payload.readable()),
            Some(WalOp::DropComposite {
                schema: "public",
                name: "evolving"
            })
        ));
    }

    #[test]
    fn roundtrip_all_ops() {
        let dir = temp_dir("roundtrip");
        let config = test_config(&dir);
        let mut budget = Budget::new(1 << 20);
        let sequence_link = crate::storage::SequenceOwner {
            table_schema: crate::storage::SqlName::parse("public").unwrap(),
            table: crate::storage::SqlName::parse("t").unwrap(),
            column: crate::storage::SqlName::parse("id").unwrap(),
        };
        {
            let wal = Wal::open(&config, &mut budget).unwrap();
            wal.append_committed(
                1,
                &WalOp::CreateTable {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    definition: (&sample_def()).into(),
                },
            )
            .unwrap();
            wal.append_committed(
                2,
                &WalOp::Upsert {
                    schema: "public",
                    table: "t",
                    rowid: 1,
                    row: b"ROWBYTES",
                    is_update: false,
                    old_row: None,
                    command_id: 0,
                },
            )
            .unwrap();
            wal.append_committed(
                3,
                &WalOp::Delete {
                    schema: "public",
                    table: "t",
                    rowid: 1,
                    old_row: None,
                    command_id: 0,
                    moved_out: false,
                },
            )
            .unwrap();
            wal.append_committed(
                4,
                &WalOp::DropTable {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    schema: "public",
                    name: "t",
                },
            )
            .unwrap();
            wal.append_committed(
                5,
                &WalOp::CreateSequence {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    schema: "public",
                    name: "s",
                    data_type: crate::storage::SeqType::Integer,
                    increment: 2,
                    min_value: 1,
                    max_value: 100,
                    start_value: 5,
                    cache: 1,
                    cycle: true,
                    restart: None,
                    owner: Some(sequence_link),
                    generator_for: Some(sequence_link),
                    persistence: crate::storage::RelationPersistence::Permanent,
                },
            )
            .unwrap();
            wal.append_committed(
                6,
                &WalOp::SequenceAdvance {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    schema: "public",
                    name: "s",
                    last: 42,
                    is_called: true,
                    generation: 7,
                },
            )
            .unwrap();
            wal.append_committed(
                7,
                &WalOp::DropSequence {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    schema: "public",
                    name: "s",
                },
            )
            .unwrap();
            wal.append_committed(
                8,
                &WalOp::Comment {
                    class: 0,
                    schema: "public",
                    name: "t",
                    subid: 2,
                    text: Some("a column comment"),
                },
            )
            .unwrap();
            wal.append_committed(
                9,
                &WalOp::Comment {
                    class: 1,
                    schema: "",
                    name: "s",
                    subid: 0,
                    text: None,
                },
            )
            .unwrap();
            wal.append_committed(
                10,
                &WalOp::CreateReplicationSlot {
                    name: "changes",
                    restart_lsn: 10,
                    behavior: crate::storage::ReplicationSlotBehavior::DEFAULT,
                },
            )
            .unwrap();
            wal.append_committed(
                11,
                &WalOp::AdvanceReplicationSlot {
                    name: "changes",
                    confirmed_flush_lsn: 11,
                },
            )
            .unwrap();
            wal.append_committed(12, &WalOp::DropReplicationSlot { name: "changes" })
                .unwrap();
            let mut publication_tables = [u16::MAX; crate::storage::MAX_PUBLICATION_TABLES];
            publication_tables[0] = 3;
            publication_tables[1] = 7;
            let publication_masks = [ColumnSet::EMPTY; crate::storage::MAX_PUBLICATION_TABLES];
            wal.append_committed(
                13,
                &WalOp::CreatePublication {
                    created_at: 17,
                    name: "changes",
                    owner: 7,
                    all_tables: false,
                    tables: publication_tables,
                    table_column_masks: WalColumnSets::Captured(&publication_masks[..2]),
                    table_include_descendants: [false; crate::storage::MAX_PUBLICATION_TABLES],
                    table_filter_sql: [StackStr::new(); crate::storage::MAX_PUBLICATION_TABLES],
                    table_count: 2,
                    schemas: [u8::MAX; crate::storage::MAX_PUBLICATION_SCHEMAS],
                    schema_count: 0,
                    publish_insert: true,
                    publish_update: true,
                    publish_delete: true,
                    publish_truncate: true,
                    publish_via_partition_root: false,
                    publish_generated_columns: crate::storage::PublishGeneratedColumns::None,
                },
            )
            .unwrap();
            wal.append_committed(
                14,
                &WalOp::AlterPublication {
                    name: "changes",
                    all_tables: false,
                    tables: publication_tables,
                    table_column_masks: WalColumnSets::Captured(&publication_masks[..2]),
                    table_include_descendants: [false; crate::storage::MAX_PUBLICATION_TABLES],
                    table_filter_sql: [StackStr::new(); crate::storage::MAX_PUBLICATION_TABLES],
                    table_count: 2,
                    schemas: [u8::MAX; crate::storage::MAX_PUBLICATION_SCHEMAS],
                    schema_count: 0,
                    publish_insert: true,
                    publish_update: false,
                    publish_delete: true,
                    publish_truncate: false,
                    publish_via_partition_root: true,
                    publish_generated_columns: crate::storage::PublishGeneratedColumns::Stored,
                },
            )
            .unwrap();
            wal.append_committed(
                15,
                &WalOp::SetPublicationOwner {
                    name: "changes",
                    owner: 9,
                },
            )
            .unwrap();
            wal.append_committed(
                16,
                &WalOp::RenamePublication {
                    name: "changes",
                    new_name: "renamed_changes",
                },
            )
            .unwrap();
            wal.append_committed(
                17,
                &WalOp::AlterRoutineIdentity {
                    identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                    schema: "public",
                    name: "routine",
                    argument_signature: &[1, 23, 0],
                    new_schema: "other",
                    new_name: "renamed_routine",
                },
            )
            .unwrap();
            wal.append_committed(
                18,
                &WalOp::AlterDomainIdentity {
                    schema: "public",
                    name: "domain",
                    new_schema: "other",
                    new_name: "renamed_domain",
                },
            )
            .unwrap();
            wal.append_committed(
                19,
                &WalOp::RenameIndex {
                    schema: "public",
                    name: "old_index",
                    new_name: "new_index",
                },
            )
            .unwrap();
            wal.append_committed(
                20,
                &WalOp::CreateTrigger {
                    identity: crate::storage::CatalogPosition::new(3, 41).unwrap(),
                    name: "audit_row",
                    target: TriggerTargetKind::Table,
                    table_schema: "public",
                    table: "orders",
                    function_schema: "public",
                    function: "audit_order",
                    or_replace: false,
                    constraint: false,
                    constraint_timing: crate::storage::ConstraintTiming::NotDeferrable.code(),
                    referenced_schema: None,
                    referenced_table: None,
                    timing: 0,
                    level: crate::sql::ast::TriggerLevel::Row,
                    events: crate::sql::ast::TriggerEvents::from_bits(3).unwrap(),
                    update_columns: ColumnSet::from_low_word(3),
                    old_table: None,
                    new_table: None,
                    when: Some("NEW.total > OLD.total"),
                    arguments: [""; crate::storage::MAX_TRIGGER_ARGUMENTS],
                    argument_count: 0,
                },
            )
            .unwrap();
            wal.append_committed(
                21,
                &WalOp::AlterTrigger {
                    identity: crate::storage::CatalogPosition::new(3, 41).unwrap(),
                    name: "audit_row",
                    target: TriggerTargetKind::Table,
                    table_schema: "public",
                    table: "orders",
                    new_name: "audit_row_disabled",
                    enabled: b'D',
                    when: Some("NEW.total > OLD.total"),
                },
            )
            .unwrap();
            wal.append_committed(
                22,
                &WalOp::DropTrigger {
                    identity: crate::storage::CatalogPosition::new(3, 41).unwrap(),
                    name: "audit_row_disabled",
                    target: TriggerTargetKind::Table,
                    table_schema: "public",
                    table: "orders",
                },
            )
            .unwrap();
            let mut publications =
                [crate::storage::SqlName::EMPTY; crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS];
            publications[0] = crate::storage::SqlName::parse("sales").unwrap();
            publications[1] = crate::storage::SqlName::parse("inventory").unwrap();
            wal.append_committed(
                23,
                &WalOp::AlterSubscription {
                    name: "apply_changes",
                    connection: "host=127.0.0.2 port=5433 user=repl dbname=publisher application_name=apply_changes sslmode=disable",
                    publications,
                    publication_count: 2,
                    slot: crate::storage::SubscriptionSlot::External(
                        crate::storage::ReplicationSlotName::parse("apply_changes").unwrap(),
                    ),
                    behavior: crate::storage::SubscriptionBehavior::POSTGRESQL_18_DEFAULT,
                },
            )
            .unwrap();
            wal.append_committed(
                24,
                &WalOp::AlterEnumIdentity {
                    schema: "public",
                    name: "mood",
                    new_schema: "types",
                    new_name: "state",
                },
            )
            .unwrap();
            wal.append_committed(
                25,
                &WalOp::Commit {
                    transaction_id: 1,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            wal.commit();
        }
        let mut budget2 = Budget::new(1 << 20);
        let mut wal = Wal::open(&config, &mut budget2).unwrap();
        let seen = collect_replay_operations(&mut wal, 0);
        assert_eq!(seen.len(), 24);
        assert!(seen[0].starts_with("1:CreateTable"));
        // Constraints survive the encode/replay round-trip.
        assert!(seen[0].contains("t_id_v_key"), "unique key: {}", seen[0]);
        assert!(seen[0].contains("t_check"), "check: {}", seen[0]);
        assert!(
            seen[0].contains("t_id_fkey") && seen[0].contains("parent"),
            "fkey: {}",
            seen[0]
        );
        assert!(seen[1].contains("rowid: 1"));
        assert!(seen[3].starts_with("4:DropTable"));
        // Sequence ops survive the encode/replay round-trip.
        assert!(
            seen[4].contains("CreateSequence"),
            "seq create: {}",
            seen[4]
        );
        assert!(
            seen[4].contains("cycle: true") && seen[4].contains("increment: 2"),
            "seq params: {}",
            seen[4]
        );
        assert!(
            seen[5].contains("SequenceAdvance") && seen[5].contains("last: 42"),
            "seq advance: {}",
            seen[5]
        );
        assert!(seen[6].contains("DropSequence"), "seq drop: {}", seen[6]);
        // Comment ops survive the encode/replay round-trip (set and removal).
        assert!(
            seen[7].contains("Comment")
                && seen[7].contains("subid: 2")
                && seen[7].contains("a column comment"),
            "comment set: {}",
            seen[7]
        );
        assert!(
            seen[8].contains("Comment") && seen[8].contains("text: None"),
            "comment removal: {}",
            seen[8]
        );
        assert!(
            seen[9].contains("CreateReplicationSlot") && seen[9].contains("changes"),
            "replication slot: {}",
            seen[9]
        );
        assert!(seen[10].contains("AdvanceReplicationSlot"), "{}", seen[10]);
        assert!(seen[11].contains("DropReplicationSlot"), "{}", seen[11]);
        assert!(
            seen[12].contains("CreatePublication") && seen[12].contains("owner: 7"),
            "publication creation: {}",
            seen[12]
        );
        assert!(
            seen[13].contains("AlterPublication")
                && seen[14].contains("SetPublicationOwner")
                && seen[15].contains("RenamePublication")
                && seen[13].contains("table_count: 2")
                && seen[13].contains("publish_update: false"),
            "publication alter: {}",
            seen[13]
        );
        assert!(
            seen[16].contains("AlterRoutineIdentity") && seen[16].contains("renamed_routine"),
            "routine identity: {}",
            seen[16]
        );
        assert!(
            seen[17].contains("AlterDomainIdentity") && seen[17].contains("renamed_domain"),
            "domain identity: {}",
            seen[17]
        );
        assert!(
            seen[18].contains("RenameIndex") && seen[18].contains("new_index"),
            "index identity: {}",
            seen[18]
        );
        assert!(seen[19].contains("CreateTrigger"), "{}", seen[19]);
        assert!(seen[20].contains("AlterTrigger"), "{}", seen[20]);
        assert!(seen[21].contains("DropTrigger"), "{}", seen[21]);
        assert!(seen[22].contains("AlterSubscription"), "{}", seen[22]);
        assert!(
            seen[23].contains("AlterEnumIdentity")
                && seen[23].contains("new_schema: \"types\"")
                && seen[23].contains("new_name: \"state\""),
            "enum identity: {}",
            seen[23]
        );
        assert_eq!(wal.last_lsn(), 25);
        // Appending continues after the replayed tail.
        wal.append_committed(
            26,
            &WalOp::DropTable {
                identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
                schema: "public",
                name: "u",
            },
        )
        .unwrap();
        wal.append_committed(
            27,
            &WalOp::Commit {
                transaction_id: 2,
                assigned_transaction_identity: false,
                committed_at: None,
            },
        )
        .unwrap();
        wal.commit();
    }

    #[test]
    fn obsolete_publication_layouts_are_never_reinterpreted() {
        assert!(decode_op(35, &[]).is_none());
        assert!(decode_op(42, &[]).is_none());
        assert_ne!(KIND_CREATE_PUBLICATION_V2, 35);
        assert_ne!(KIND_ALTER_PUBLICATION_V2, 42);
    }

    #[test]
    fn type_reference_moves_composite_name_journal_has_a_bounded_grammar() {
        let operation = WalOp::AlterCompositeIdentity {
            schema: "before",
            name: "old_type",
            new_schema: "after",
            new_name: "new_type",
        };
        let bytes = encoded_payload_len(&operation);
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "composite names", bytes + 1).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert_eq!(op_kind(&operation), KIND_ALTER_COMPOSITE_IDENTITY);
            assert!(record_kind_known(KIND_ALTER_COMPOSITE_IDENTITY));
            assert!(append_payload(&mut payload, &operation));
            assert_eq!(payload.len(), bytes);
            assert!(matches!(
                decode_op(KIND_ALTER_COMPOSITE_IDENTITY, payload.readable()),
                Some(WalOp::AlterCompositeIdentity {
                    schema: "before",
                    name: "old_type",
                    new_schema: "after",
                    new_name: "new_type",
                })
            ));
            for end in 0..bytes {
                assert!(
                    decode_op(KIND_ALTER_COMPOSITE_IDENTITY, &payload.readable()[..end]).is_none()
                );
            }
            assert!(payload.append(&[0]));
            assert!(decode_op(KIND_ALTER_COMPOSITE_IDENTITY, payload.readable()).is_none());
        });
    }

    #[test]
    fn table_rewrite_marker_roundtrip_preserves_column_mapping() {
        let dir = temp_dir("table-rewrite-roundtrip");
        let config = test_config(&dir);
        let mut column_mapping = [u16::MAX; MAX_COLUMNS];
        column_mapping[0] = 0;
        column_mapping[1] = 1;
        let mut kept_values = ColumnSet::EMPTY;
        kept_values.insert(1);
        kept_values.insert(MAX_COLUMNS - 1);
        let mut budget = Budget::new(1 << 20);
        {
            let wal = Wal::open(&config, &mut budget).unwrap();
            wal.append_committed(
                1,
                &WalOp::BeginTableRewrite {
                    previous_schema: "public",
                    previous_name: "t",
                    rows: crate::storage::RowRewrite::Rewritten { kept_values },
                    column_mapping,
                },
            )
            .unwrap();
            wal.append_committed(
                2,
                &WalOp::Commit {
                    transaction_id: 1,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            wal.commit();
        }
        let mut replay_budget = Budget::new(1 << 20);
        let mut wal = Wal::open(&config, &mut replay_budget).unwrap();
        let mut seen = false;
        wal.replay(0, |lsn, record| {
            let operation = decode_record(record).unwrap();
            if matches!(operation, WalOp::Commit { .. }) {
                return Ok(());
            }
            let WalOp::BeginTableRewrite {
                previous_schema,
                previous_name,
                rows,
                column_mapping,
            } = operation
            else {
                panic!("expected table rewrite");
            };
            assert_eq!(lsn, 1);
            assert_eq!(previous_schema, "public");
            assert_eq!(previous_name, "t");
            assert_eq!(rows, crate::storage::RowRewrite::Rewritten { kept_values });
            assert_eq!(column_mapping[0], 0);
            assert_eq!(column_mapping[1], 1);
            assert!(column_mapping[2..].iter().all(|column| *column == u16::MAX));
            seen = true;
            Ok(())
        })
        .unwrap();
        assert!(seen);
    }

    #[test]
    fn index_journal_admission_rejects_incomplete_keys_without_changing_the_prefix() {
        let mut budget = Budget::new(4096);
        let mut buffer = FixedBuf::new(&mut budget, "index journal admission", 4096).unwrap();
        append_record(&mut buffer, 1, &WalOp::DatabaseScope { oid: 5 }).unwrap();
        let mark = buffer.mark();
        let mut prefix = [0u8; 64];
        prefix[..mark].copy_from_slice(buffer.readable());
        crate::mem::guard::forbid_alloc(|| {
            for (n_cols, n_include_cols, missing) in [
                (1, 0, true),
                (MAX_INDEX_COLS + 1, 0, false),
                (1, MAX_INDEX_COLS + 1, false),
                (2, 0, false),
            ] {
                let mut classes = [Some(crate::storage::IndexOperatorClass::Btree(
                    crate::sql::types::BtreeOperatorClass::Int4,
                )); MAX_INDEX_COLS];
                if missing {
                    classes[0] = None;
                }
                let operation = WalOp::CreateIndex {
                    relation: crate::storage::IndexRelationSource::Table,
                    created_at: 42,
                    schema: "public",
                    name: "rows_pkey",
                    table: "rows",
                    method: crate::sql::ast::IndexAccessMethod::Btree,
                    columns: [0; MAX_INDEX_COLS],
                    expressions: [None; MAX_INDEX_COLS],
                    include_columns: [0; MAX_INDEX_COLS],
                    collations: [crate::sql::ast::Collation::None; MAX_INDEX_COLS],
                    explicit_collations: [false; MAX_INDEX_COLS],
                    operator_classes: [None; MAX_INDEX_COLS],
                    resolved_operator_classes: classes,
                    operator_class_options: [crate::storage::IndexOperatorClassOptions::DEFAULT;
                        MAX_INDEX_COLS],
                    descending: [false; MAX_INDEX_COLS],
                    nulls_first: [false; MAX_INDEX_COLS],
                    n_cols,
                    n_include_cols,
                    nulls_not_distinct: false,
                    predicate: None,
                    unique: true,
                    definition: crate::storage::IndexMutableDefinition::DEFAULT,
                    parent: None,
                    expression_dependencies: ExpressionDependencyList::Entries(&[]),
                };
                let result = append_record(&mut buffer, 2, &operation);
                if missing || n_cols > MAX_INDEX_COLS || n_include_cols > MAX_INDEX_COLS {
                    assert_eq!(
                        result.unwrap_err().sqlstate,
                        sqlstate::INVALID_OBJECT_DEFINITION
                    );
                    assert_eq!(buffer.readable(), &prefix[..mark]);
                } else {
                    result.unwrap();
                    let Some(WalOp::CreateIndex {
                        resolved_operator_classes,
                        ..
                    }) = decode_op(KIND_CREATE_INDEX, &buffer.readable()[mark + HEADER_LEN..])
                    else {
                        panic!("complete index journal record must decode");
                    };
                    assert_eq!(&resolved_operator_classes[..n_cols], &classes[..n_cols]);
                }
            }
        });
    }

    #[test]
    fn toast_index_journal_source_retains_exact_owner_and_rejects_ambiguous_tags() {
        let owner = crate::storage::CatalogPosition::new(7, 39).unwrap();
        let mut classes = [None; MAX_INDEX_COLS];
        classes[0] = Some(crate::storage::IndexOperatorClass::Btree(
            crate::sql::types::BtreeOperatorClass::Oid,
        ));
        classes[1] = Some(crate::storage::IndexOperatorClass::Btree(
            crate::sql::types::BtreeOperatorClass::Int4,
        ));
        let mut columns = [0; MAX_INDEX_COLS];
        columns[1] = 1;
        let operation = WalOp::CreateIndex {
            relation: crate::storage::IndexRelationSource::Toast(owner),
            created_at: 42,
            schema: "pg_toast",
            name: "pg_toast_300000039_index",
            table: "pg_toast_300000039",
            method: crate::sql::ast::IndexAccessMethod::Btree,
            columns,
            expressions: [None; MAX_INDEX_COLS],
            include_columns: [0; MAX_INDEX_COLS],
            collations: [crate::sql::ast::Collation::None; MAX_INDEX_COLS],
            explicit_collations: [false; MAX_INDEX_COLS],
            operator_classes: [None; MAX_INDEX_COLS],
            resolved_operator_classes: classes,
            operator_class_options: [crate::storage::IndexOperatorClassOptions::DEFAULT;
                MAX_INDEX_COLS],
            descending: [false; MAX_INDEX_COLS],
            nulls_first: [false; MAX_INDEX_COLS],
            n_cols: 2,
            n_include_cols: 0,
            nulls_not_distinct: false,
            predicate: None,
            unique: true,
            definition: crate::storage::IndexMutableDefinition::DEFAULT,
            parent: None,
            expression_dependencies: ExpressionDependencyList::Entries(&[]),
        };
        let length = encoded_payload_len(&operation);
        let mut budget = Budget::new(length);
        let mut payload =
            FixedBuf::new(&mut budget, "TOAST index owner journal proof", length).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(append_payload(&mut payload, &operation));
            assert_eq!(payload.len(), length);
            let Some(WalOp::CreateIndex { relation, .. }) =
                decode_op(KIND_CREATE_INDEX, payload.readable())
            else {
                panic!("current TOAST source must decode");
            };
            assert_eq!(relation, crate::storage::IndexRelationSource::Toast(owner));
            for invalid in [0, 2] {
                payload.filled_mut()[8] = invalid;
                assert!(decode_op(KIND_CREATE_INDEX, payload.readable()).is_none());
            }
        });
    }

    #[test]
    fn partial_index_payload_round_trips_without_name_length_limits() {
        let mut expressions = [None; MAX_INDEX_COLS];
        expressions[0] = Some("lower(value)");
        let operation = WalOp::CreateIndex {
            relation: crate::storage::IndexRelationSource::Table,
            created_at: 42,
            schema: "public",
            name: "active_values",
            table: "rows",
            method: crate::sql::ast::IndexAccessMethod::Btree,
            columns: [1; MAX_INDEX_COLS],
            expressions,
            include_columns: [2; MAX_INDEX_COLS],
            collations: [crate::sql::ast::Collation::Default; MAX_INDEX_COLS],
            explicit_collations: [false; MAX_INDEX_COLS],
            operator_classes: [None; MAX_INDEX_COLS],
            resolved_operator_classes: [Some(crate::storage::IndexOperatorClass::Btree(
                crate::sql::types::BtreeOperatorClass::Text,
            )); MAX_INDEX_COLS],
            operator_class_options: [crate::storage::IndexOperatorClassOptions::DEFAULT;
                MAX_INDEX_COLS],
            descending: [false; MAX_INDEX_COLS],
            nulls_first: [false; MAX_INDEX_COLS],
            n_cols: 1,
            n_include_cols: 1,
            nulls_not_distinct: true,
            predicate: Some("active AND value IS NOT NULL"),
            unique: true,
            definition: crate::storage::IndexMutableDefinition {
                clustered: true,
                ..crate::storage::IndexMutableDefinition::DEFAULT
            },
            parent: None,
            expression_dependencies: ExpressionDependencyList::Entries(&[]),
        };
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(
            &mut budget,
            "partial index WAL payload",
            encoded_payload_len(&operation),
        )
        .unwrap();
        assert!(append_payload(&mut payload, &operation));
        assert_eq!(payload.len(), encoded_payload_len(&operation));
        let Some(WalOp::CreateIndex {
            predicate,
            include_columns,
            n_include_cols,
            nulls_not_distinct,
            definition,
            ..
        }) = decode_op(KIND_CREATE_INDEX, payload.readable())
        else {
            panic!("partial index WAL payload must decode");
        };
        assert_eq!(n_include_cols, 1);
        assert_eq!(include_columns[0], 2);
        assert!(nulls_not_distinct);
        assert!(definition.clustered);
        assert_eq!(predicate, Some("active AND value IS NOT NULL"));

        // Current records require the wide mask, including when only one key
        // is present; a legacy payload inside a current envelope is invalid.
        let current = payload.readable();
        let mut legacy = [0u8; 4096];
        {
            let expression_mask_at = current
                .windows(5)
                .position(|window| window == [0xb0, 1, 0, 0, 0])
                .expect("wide expression mask marker");
            legacy[..expression_mask_at].copy_from_slice(&current[..expression_mask_at]);
            legacy[expression_mask_at] = 0xa5;
            legacy[expression_mask_at + 1] = 1;
            legacy[expression_mask_at + 2..current.len() - 3]
                .copy_from_slice(&current[expression_mask_at + 5..]);
            assert!(decode_op(KIND_CREATE_INDEX, &legacy[..current.len() - 3]).is_none());
        }

        // A missing method must not select btree implicitly.
        let method_at = current
            .windows(3)
            .rposition(|window| window == [0xaa, 0, 0xa8])
            .expect("encoded btree method marker");
        legacy.fill(0);
        legacy[..method_at].copy_from_slice(&current[..method_at]);
        legacy[method_at..current.len() - 2].copy_from_slice(&current[method_at + 2..]);
        assert!(decode_op(KIND_CREATE_INDEX, &legacy[..current.len() - 2]).is_none());

        let options_at = current[..method_at]
            .iter()
            .rposition(|byte| *byte == 0xac)
            .expect("encoded operator-class options marker");
        let removed = method_at - options_at;
        legacy[..options_at].copy_from_slice(&current[..options_at]);
        legacy[options_at..current.len() - removed].copy_from_slice(&current[method_at..]);
        assert!(decode_op(KIND_CREATE_INDEX, &legacy[..current.len() - removed]).is_none());
    }

    #[test]
    fn hash_index_payload_round_trips_typed_method_and_operator_class() {
        let hash_class =
            crate::storage::IndexOperatorClass::Hash(crate::sql::types::HashOperatorClass::Int4);
        let operation = WalOp::CreateIndex {
            relation: crate::storage::IndexRelationSource::Table,
            created_at: 43,
            schema: "public",
            name: "hash_values",
            table: "rows",
            method: crate::sql::ast::IndexAccessMethod::Hash,
            columns: [0; MAX_INDEX_COLS],
            expressions: [None; MAX_INDEX_COLS],
            include_columns: [0; MAX_INDEX_COLS],
            collations: [crate::sql::ast::Collation::Default; MAX_INDEX_COLS],
            explicit_collations: [false; MAX_INDEX_COLS],
            operator_classes: [Some(hash_class); MAX_INDEX_COLS],
            resolved_operator_classes: [Some(hash_class); MAX_INDEX_COLS],
            operator_class_options: [crate::storage::IndexOperatorClassOptions::DEFAULT;
                MAX_INDEX_COLS],
            descending: [false; MAX_INDEX_COLS],
            nulls_first: [false; MAX_INDEX_COLS],
            n_cols: 1,
            n_include_cols: 0,
            nulls_not_distinct: false,
            predicate: None,
            unique: false,
            definition: crate::storage::IndexMutableDefinition::DEFAULT,
            parent: None,
            expression_dependencies: ExpressionDependencyList::Entries(&[]),
        };
        let mut bytes = [0; 4096];
        let payload = encode_catalog_operation(&operation, &mut bytes);
        let Some(WalOp::CreateIndex {
            method,
            operator_classes,
            resolved_operator_classes,
            ..
        }) = decode_op(KIND_CREATE_INDEX, payload)
        else {
            panic!("hash index WAL payload must decode");
        };
        assert_eq!(method, crate::sql::ast::IndexAccessMethod::Hash);
        assert_eq!(operator_classes[0], Some(hash_class));
        assert_eq!(resolved_operator_classes[0], Some(hash_class));
    }

    #[test]
    fn gist_index_payload_round_trips_class_options_and_buffering() {
        let gist_class = crate::storage::IndexOperatorClass::Gist(
            crate::sql::types::GistOperatorClass::TsVector,
        );
        let mut operator_class_options =
            [crate::storage::IndexOperatorClassOptions::DEFAULT; MAX_INDEX_COLS];
        operator_class_options[0].siglen = Some(64);
        let operation = WalOp::CreateIndex {
            relation: crate::storage::IndexRelationSource::Table,
            created_at: 44,
            schema: "public",
            name: "gist_documents_search",
            table: "documents",
            method: crate::sql::ast::IndexAccessMethod::Gist,
            columns: [0; MAX_INDEX_COLS],
            expressions: [None; MAX_INDEX_COLS],
            include_columns: [0; MAX_INDEX_COLS],
            collations: [crate::sql::ast::Collation::None; MAX_INDEX_COLS],
            explicit_collations: [false; MAX_INDEX_COLS],
            operator_classes: [Some(gist_class); MAX_INDEX_COLS],
            resolved_operator_classes: [Some(gist_class); MAX_INDEX_COLS],
            operator_class_options,
            descending: [false; MAX_INDEX_COLS],
            nulls_first: [false; MAX_INDEX_COLS],
            n_cols: 1,
            n_include_cols: 0,
            nulls_not_distinct: false,
            predicate: None,
            unique: false,
            definition: crate::storage::IndexMutableDefinition {
                options: crate::storage::IndexStorageOptions::written(
                    crate::sql::ast::IndexAccessMethod::Gist,
                    &[("buffering", "on")],
                ),
                ..crate::storage::IndexMutableDefinition::DEFAULT
            },
            parent: None,
            expression_dependencies: ExpressionDependencyList::Entries(&[]),
        };
        let mut bytes = [0; 4096];
        let payload = encode_catalog_operation(&operation, &mut bytes);
        let Some(WalOp::CreateIndex {
            method,
            operator_classes,
            resolved_operator_classes,
            operator_class_options,
            definition,
            ..
        }) = decode_op(KIND_CREATE_INDEX, payload)
        else {
            panic!("GiST index WAL payload must decode");
        };
        assert_eq!(method, crate::sql::ast::IndexAccessMethod::Gist);
        assert_eq!(operator_classes[0], Some(gist_class));
        assert_eq!(resolved_operator_classes[0], Some(gist_class));
        assert_eq!(operator_class_options[0].siglen, Some(64));
        assert_eq!(
            definition.options.buffering(),
            Some(crate::sql::ast::GistBuffering::On)
        );
    }

    #[test]
    fn gin_and_spgist_index_payloads_round_trip_typed_classes_and_options() {
        let cases = [
            (
                crate::sql::ast::IndexAccessMethod::Gin,
                crate::storage::IndexOperatorClass::Gin(
                    crate::sql::types::GinOperatorClass::JsonbPath,
                ),
                crate::storage::IndexStorageOptions::written(
                    crate::sql::ast::IndexAccessMethod::Gin,
                    &[("fastupdate", "of"), ("gin_pending_list_limit", "256")],
                ),
            ),
            (
                crate::sql::ast::IndexAccessMethod::SpGist,
                crate::storage::IndexOperatorClass::SpGist(
                    crate::sql::types::SpGistOperatorClass::KdPoint,
                ),
                crate::storage::IndexStorageOptions::written(
                    crate::sql::ast::IndexAccessMethod::SpGist,
                    &[("fillfactor", "75")],
                ),
            ),
        ];
        for (method, class, options) in cases {
            let operation = WalOp::CreateIndex {
                relation: crate::storage::IndexRelationSource::Table,
                created_at: 45,
                schema: "public",
                name: "special_values",
                table: "rows",
                method,
                columns: [0; MAX_INDEX_COLS],
                expressions: [None; MAX_INDEX_COLS],
                include_columns: [0; MAX_INDEX_COLS],
                collations: [crate::sql::ast::Collation::Default; MAX_INDEX_COLS],
                explicit_collations: [false; MAX_INDEX_COLS],
                operator_classes: [Some(class); MAX_INDEX_COLS],
                resolved_operator_classes: [Some(class); MAX_INDEX_COLS],
                operator_class_options: [crate::storage::IndexOperatorClassOptions::DEFAULT;
                    MAX_INDEX_COLS],
                descending: [false; MAX_INDEX_COLS],
                nulls_first: [false; MAX_INDEX_COLS],
                n_cols: 1,
                n_include_cols: usize::from(method == crate::sql::ast::IndexAccessMethod::SpGist),
                nulls_not_distinct: false,
                predicate: None,
                unique: false,
                definition: crate::storage::IndexMutableDefinition {
                    options,
                    ..crate::storage::IndexMutableDefinition::DEFAULT
                },
                parent: None,
                expression_dependencies: ExpressionDependencyList::Entries(&[]),
            };
            let mut bytes = [0; 4096];
            let payload = encode_catalog_operation(&operation, &mut bytes);
            let Some(WalOp::CreateIndex {
                method: decoded_method,
                operator_classes,
                resolved_operator_classes,
                definition,
                ..
            }) = decode_op(KIND_CREATE_INDEX, payload)
            else {
                panic!("special index WAL payload must decode");
            };
            assert_eq!(decoded_method, method);
            assert_eq!(operator_classes[0], Some(class));
            assert_eq!(resolved_operator_classes[0], Some(class));
            assert_eq!(definition.options, options);
        }
    }

    #[test]
    fn brin_maintenance_payload_round_trips_absolute_bounded_state() {
        let mut ranges = [0; crate::storage::MAX_BRIN_UNSUMMARIZED_RANGES];
        ranges[0] = 32;
        ranges[1] = 96;
        let operation = WalOp::BrinMaintenance {
            index_created_at: 44,
            pages_per_range: 32,
            summarized_until_page: 128,
            unsummarized_ranges: ranges,
            range_count: 2,
        };
        let mut bytes = [0; 4096];
        let payload = encode_catalog_operation(&operation, &mut bytes);
        let Some(WalOp::BrinMaintenance {
            index_created_at,
            pages_per_range,
            summarized_until_page,
            unsummarized_ranges,
            range_count,
        }) = decode_op(KIND_BRIN_MAINTENANCE, payload)
        else {
            panic!("BRIN maintenance WAL payload must decode");
        };
        assert_eq!(index_created_at, 44);
        assert_eq!(pages_per_range, 32);
        assert_eq!(summarized_until_page, 128);
        assert_eq!(range_count, 2);
        assert_eq!(&unsummarized_ranges[..2], &[32, 96]);

        let mut corrupt = [0; 1024];
        corrupt[..payload.len()].copy_from_slice(payload);
        corrupt[20] = (crate::storage::MAX_BRIN_UNSUMMARIZED_RANGES + 1) as u8;
        assert!(decode_op(KIND_BRIN_MAINTENANCE, &corrupt[..payload.len()]).is_none());
    }

    #[test]
    fn index_relation_counts_round_trip_and_reject_invalid_counts() {
        let counts = crate::storage::IndexRelationCounts {
            pages: 74,
            tuples: 10_000.0,
            layout: crate::storage::IndexLayout {
                pages: 74,
                height: 1,
                leaves: 72,
                changes: 10_003,
            },
        };
        let operation = WalOp::IndexRelationCounts {
            oid: 16_400,
            counts,
        };
        let mut bytes = [0; 256];
        let payload = encode_catalog_operation(&operation, &mut bytes);
        assert_eq!(payload.len(), INDEX_RELATION_COUNTS_BYTES);
        let Some(WalOp::IndexRelationCounts {
            oid,
            counts: decoded,
        }) = decode_op(KIND_INDEX_RELATION_COUNTS, payload)
        else {
            panic!("index relation counts WAL payload must decode");
        };
        assert_eq!((oid, decoded), (16_400, counts));
        // A NaN or below -1 tuple count, a layout without pages, or a short
        // payload is corrupt.
        let mut corrupt = [0; INDEX_RELATION_COUNTS_BYTES];
        corrupt.copy_from_slice(payload);
        corrupt[8..12].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
        assert!(decode_op(KIND_INDEX_RELATION_COUNTS, &corrupt).is_none());
        corrupt.copy_from_slice(payload);
        corrupt[12..20].copy_from_slice(&0u64.to_le_bytes());
        assert!(decode_op(KIND_INDEX_RELATION_COUNTS, &corrupt).is_none());
        assert!(decode_op(KIND_INDEX_RELATION_COUNTS, &payload[..20]).is_none());
    }

    #[test]
    fn concurrent_index_states_round_trip_with_exact_catalog_flags() {
        use crate::storage::IndexKind;
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "index lifecycle WAL", 1024).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            for (kind, valid, ready, live) in [
                (IndexKind::Ordinary, true, true, true),
                (IndexKind::OrdinaryUnbuilt, false, false, true),
                (IndexKind::OrdinaryReady, false, true, true),
                (IndexKind::OrdinaryDead, false, false, false),
                (IndexKind::Partitioned { valid: false }, false, true, true),
                (IndexKind::Partitioned { valid: true }, true, true, true),
            ] {
                let definition = crate::storage::IndexMutableDefinition {
                    kind,
                    ..crate::storage::IndexMutableDefinition::DEFAULT
                };
                payload.clear();
                assert!(append_index_definition(&mut payload, definition, None));
                let mut at = 0;
                let (decoded, parent) =
                    decode_index_definition(payload.readable(), &mut at).unwrap();
                assert_eq!(at, payload.len());
                assert_eq!(decoded, definition);
                assert_eq!(parent, None);
                assert_eq!(
                    (
                        decoded.kind.valid(),
                        decoded.kind.ready(),
                        decoded.kind.live()
                    ),
                    (valid, ready, live)
                );
                assert_eq!(IndexKind::from_code(kind.code()), Some(kind));
                let invalidated = kind.invalidated();
                assert!(!invalidated.valid());
                assert_eq!(invalidated.ready(), ready);
                assert_eq!(invalidated.live(), live);
                assert_eq!(invalidated.invalidated(), invalidated);
            }
            for kind in [
                IndexKind::OrdinaryUnbuilt,
                IndexKind::OrdinaryReady,
                IndexKind::OrdinaryDead,
                IndexKind::Partitioned { valid: true },
            ] {
                for (clustered, replica_identity) in [(true, false), (false, true)] {
                    payload.clear();
                    assert!(append_index_definition(
                        &mut payload,
                        crate::storage::IndexMutableDefinition {
                            kind,
                            clustered,
                            replica_identity,
                            ..crate::storage::IndexMutableDefinition::DEFAULT
                        },
                        None,
                    ));
                    assert!(decode_index_definition(payload.readable(), &mut 0).is_none());
                }
            }
            // A parent is journaled by its creation stamp, never its slot.
            let attached = crate::storage::IndexMutableDefinition {
                parent: Some(3),
                ..crate::storage::IndexMutableDefinition::DEFAULT
            };
            payload.clear();
            assert!(append_index_definition(&mut payload, attached, Some(42)));
            let (decoded, parent) = decode_index_definition(payload.readable(), &mut 0).unwrap();
            assert_eq!((decoded.parent, parent), (None, Some(42)));
            for (definition, parent) in [
                (attached, None),
                (crate::storage::IndexMutableDefinition::DEFAULT, Some(42)),
                (attached, Some(0)),
                (attached, Some(u64::from(u32::MAX) + 1)),
            ] {
                payload.clear();
                assert!(!append_index_definition(&mut payload, definition, parent));
            }
            assert_eq!(IndexKind::from_code(6), None);
            assert_eq!(IndexKind::from_code(u8::MAX), None);
        });
    }

    #[test]
    fn clustered_index_definition_payload_round_trips() {
        let operation = WalOp::AlterIndexDefinition {
            schema: "public",
            name: "clustered_rows",
            definition: crate::storage::IndexMutableDefinition {
                clustered: true,
                immediate: false,
                ..crate::storage::IndexMutableDefinition::DEFAULT
            },
            parent: None,
            expressions: {
                let mut expressions = [None; MAX_INDEX_COLS];
                expressions[1] = Some("lower(renamed)");
                expressions
            },
            predicate: None,
        };
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(
            &mut budget,
            "clustered index definition WAL payload",
            encoded_payload_len(&operation),
        )
        .unwrap();
        assert!(append_payload(&mut payload, &operation));
        assert_eq!(payload.len(), encoded_payload_len(&operation));
        let Some(WalOp::AlterIndexDefinition {
            schema,
            name,
            definition,
            parent: None,
            expressions,
            predicate,
        }) = decode_op(KIND_ALTER_INDEX_DEFINITION_V2, payload.readable())
        else {
            panic!("clustered index definition WAL payload must decode");
        };
        assert_eq!(schema, "public");
        assert_eq!(name, "clustered_rows");
        assert!(definition.clustered);
        assert!(!definition.immediate);
        assert_eq!(expressions[..3], [None, Some("lower(renamed)"), None]);
        assert_eq!(predicate, None);
        assert!(decode_op(KIND_ALTER_INDEX_DEFINITION, payload.readable()).is_none());
        let immediate_at = payload.len() - 4 - (2 + "lower(renamed)".len()) - 1 - 15;
        payload.filled_mut()[immediate_at] = 2;
        crate::mem::guard::forbid_alloc(|| {
            assert!(decode_op(KIND_ALTER_INDEX_DEFINITION_V2, payload.readable()).is_none());
        });
    }

    #[test]
    fn wide_domain_payload_round_trips_without_embedding_the_definition() {
        let mut definition = crate::storage::DomainDef {
            created_at: 1,
            ..crate::storage::DomainDef::EMPTY
        };
        definition.schema = SqlName::parse("public").unwrap();
        definition.name = SqlName::parse("wide_domain").unwrap();
        definition.base = ColType::Int4;
        definition.default_expr = Some(StackStr::from_str("64"));
        definition.n_checks = crate::storage::MAX_DOMAIN_CHECKS;
        for (index, check) in definition.checks.iter_mut().enumerate() {
            check.identity = crate::storage::ConstraintIdentity::parse(index as u64 + 2);
            check.name = SqlName::parse(&format!("wide_check_{index}")).unwrap();
            check.expression = StackStr::from_str("VALUE >= 0");
            check.validation = crate::storage::ConstraintValidation::NotEnforced;
        }
        let operation = WalOp::CreateDomain(0, &definition);
        let length = encoded_payload_len(&operation);
        let mut budget = Budget::new(length);
        let mut payload = FixedBuf::new(&mut budget, "wide domain payload", length).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(append_payload(&mut payload, &operation));
            let Some(WalOp::RestoreDomain(encoded)) =
                decode_op(KIND_CREATE_DOMAIN, payload.readable())
            else {
                panic!("expected encoded domain image");
            };
            let (_, decoded, _) = decode_domain_payload(encoded).unwrap();
            assert_eq!(decoded.schema, definition.schema);
            assert_eq!(decoded.name, definition.name);
            assert_eq!(decoded.base, definition.base);
            assert_eq!(decoded.default_expr, definition.default_expr);
            assert_eq!(decoded.n_checks, definition.n_checks);
            for (actual, expected) in decoded.checks().iter().zip(definition.checks()) {
                assert_eq!(actual.name, expected.name);
                assert_eq!(actual.expression, expected.expression);
                assert_eq!(actual.validation, expected.validation);
            }
            assert!(decode_domain_payload(&encoded[..encoded.len() - 1]).is_none());
        });
    }

    #[test]
    fn domain_and_view_default_inputs_round_trip_without_rebinding_or_heap_allocation() {
        use crate::mem::{
            arena::Arena,
            lease_pool::{LeasePool, Purpose},
        };
        use crate::sql::{
            type_inputs::{Binding, InputKind},
            types::{ArrElem, Datum},
        };
        use crate::storage::{StoredInputSection, StoredInputSource, StoredTypeInputs};
        let mut budget = Budget::new(32768);
        let arena = Arena::new(&mut budget, "default codec scratch", 8192).unwrap();
        let pool = LeasePool::new(&mut budget, Purpose::TABLE_METADATA, 2048, 4).unwrap();
        let mut payload = FixedBuf::new(&mut budget, "default codec payload", 8192).unwrap();
        let source = "'{41}'::integer[]";
        crate::mem::guard::forbid_alloc(|| {
            let raw = crate::sql::array::build(&[Datum::Int4(41)], &arena).unwrap();
            let encoded = crate::sql::exec::encode_projected_pub(
                &[Datum::Array {
                    element: ArrElem::Int4,
                    raw,
                }],
                &arena,
            )
            .unwrap();
            let input = Binding {
                kind: InputKind::ExplicitCast,
                start: 0,
                end: source.len(),
                type_oid: ColType::Array(ArrElem::Int4).oid(),
                type_mod: -1,
                collation: None,
                encoded,
            };
            let dependencies = crate::storage::StoredQueryDependencyView::new(&[]);
            let domain_inputs = StoredTypeInputs::from_sources(
                &[StoredInputSource {
                    section: StoredInputSection::DomainDefault,
                    sql: source,
                    bindings: &[input],
                }],
                dependencies,
                &pool,
            )
            .unwrap();
            let domain = crate::storage::DomainDef {
                schema: SqlName::parse("public").unwrap(),
                name: SqlName::parse("default_array").unwrap(),
                created_at: 1,
                base: ColType::Array(ArrElem::Int4),
                default_expr: Some(StackStr::from_str(source)),
                default_inputs: domain_inputs,
                ..crate::storage::DomainDef::EMPTY
            };
            let operation = WalOp::CreateDomain(0, &domain);
            assert!(append_payload(&mut payload, &operation));
            assert_eq!(payload.len(), encoded_payload_len(&operation));
            let (_, decoded, inputs) = decode_domain_payload(payload.readable()).unwrap();
            assert_eq!(decoded.default_expr, domain.default_expr);
            assert_eq!(inputs, domain.default_inputs.bytes());
            let missing = payload.len() - inputs.len() - 4;
            assert!(decode_domain_payload(&payload.readable()[..missing]).is_none());
            let version = 2 + 8 + 1 + domain.name.as_str().len() + 1 + domain.schema.as_str().len();
            payload.filled_mut()[version] = DOMAIN_PAYLOAD_VERSION + 1;
            assert!(decode_domain_payload(payload.readable()).is_none());
            payload.filled_mut()[version] = DOMAIN_PAYLOAD_VERSION;
            let root_at = payload.len() - domain.default_inputs.bytes().len();
            payload.filled_mut()[root_at] = b'X';
            assert!(decode_domain_payload(payload.readable()).is_none());

            let view_inputs = StoredTypeInputs::from_sources(
                &[StoredInputSource {
                    section: StoredInputSection::ViewDefault(1),
                    sql: source,
                    bindings: &[input],
                }],
                dependencies,
                &pool,
            )
            .unwrap();
            let columns = crate::storage::ViewColumns::from_names(
                &["value"],
                &[crate::storage::ViewColumnType::INT4],
            )
            .unwrap()
            .with_default(
                0,
                crate::storage::ColumnDefault::Expression(StackStr::from_str(source)),
            )
            .unwrap()
            .with_default_identity(0, crate::storage::ConstraintIdentity::parse(35).unwrap())
            .unwrap();
            for create in [true, false] {
                let columns_image = WalViewColumns::Captured {
                    columns: &columns,
                    default_inputs: &view_inputs,
                };
                let operation = if create {
                    WalOp::CreateView {
                        identity: crate::storage::ViewCatalogIdentity::new(0, 1, 0, 2).unwrap(),
                        schema: "public",
                        name: "default_view",
                        columns: columns_image,
                        sql: "SELECT ARRAY[1] AS value",
                        path: "public",
                        options: crate::storage::ViewOptions::DEFAULT,
                        dependencies: WalStoredQueryDependencies::Captured(dependencies),
                    }
                } else {
                    WalOp::SetViewColumns {
                        schema: "public",
                        name: "default_view",
                        columns: columns_image,
                    }
                };
                payload.clear();
                assert!(append_payload(&mut payload, &operation));
                assert_eq!(payload.len(), encoded_payload_len(&operation));
                let decoded_columns =
                    match decode_op(op_kind(&operation), payload.readable()).unwrap() {
                        WalOp::CreateView { columns, .. }
                        | WalOp::SetViewColumns { columns, .. } => columns,
                        _ => panic!("expected view column image"),
                    };
                let (decoded, inputs) = decoded_columns.decode().unwrap();
                assert_eq!(decoded.default_at(0), columns.default_at(0));
                assert_eq!(inputs, view_inputs.bytes());
                for end in 0..payload.len() {
                    assert!(decode_op(op_kind(&operation), &payload.readable()[..end]).is_none());
                }
            }
        });
    }

    #[test]
    fn domain_payload_rejects_overlong_text_and_invalid_boolean_codes() {
        fn payload(default: &str, expression: &str, not_null: u8, not_null_name: &str) -> Vec<u8> {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&1u64.to_le_bytes());
            for name in ["bounded_domain", "public"] {
                bytes.push(name.len() as u8);
                bytes.extend_from_slice(name.as_bytes());
            }
            bytes.extend_from_slice(&[DOMAIN_PAYLOAD_VERSION, 0, 0, 0, 0]);
            bytes.push(ColType::Int4.code());
            bytes.extend_from_slice(&NO_DOMAIN_BASE_CREATION.to_le_bytes());
            bytes.extend_from_slice(&(-1_i32).to_le_bytes());
            bytes.extend_from_slice(&crate::sql::ast::Collation::None.code().to_le_bytes());
            bytes.push(not_null);
            bytes.push(not_null_name.len() as u8);
            bytes.extend_from_slice(not_null_name.as_bytes());
            bytes.extend_from_slice(&(default.len() as u16).to_le_bytes());
            bytes.extend_from_slice(default.as_bytes());
            bytes.extend_from_slice(&[1, 5]);
            bytes.extend_from_slice(b"check");
            bytes.extend_from_slice(&(expression.len() as u16).to_le_bytes());
            bytes.extend_from_slice(expression.as_bytes());
            bytes.push(crate::storage::ConstraintValidation::EnforcedValidated.code());
            bytes.extend_from_slice(&2u32.to_le_bytes());
            if not_null == 1 {
                bytes.extend_from_slice(&3u32.to_le_bytes());
            }
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes
        }
        let valid = payload("7", "VALUE > 0", 1, "bounded_domain_not_null");
        assert!(decode_op(KIND_CREATE_DOMAIN, &valid).is_some());
        let (_, restored, _) = decode_domain_payload(&valid).unwrap();
        assert_eq!(
            restored.not_null_name.unwrap().as_str(),
            "bounded_domain_not_null"
        );
        assert!(decode_domain_payload(&payload("7", "VALUE > 0", 0, "")).is_some());
        for end in 0..valid.len() {
            assert!(decode_domain_payload(&valid[..end]).is_none());
        }
        for invalid in [
            payload(
                &"1".repeat(crate::storage::DEFAULT_EXPR_MAX + 1),
                "VALUE > 0",
                1,
                "bounded_domain_not_null",
            ),
            payload(
                "7",
                &"x".repeat(crate::storage::CHECK_SQL_MAX + 1),
                1,
                "bounded_domain_not_null",
            ),
            payload("7", "VALUE > 0", 2, "bounded_domain_not_null"),
            payload("7", "VALUE > 0", 1, ""),
            payload("7", "VALUE > 0", 0, "unexpected_name"),
        ] {
            assert!(decode_op(KIND_CREATE_DOMAIN, &invalid).is_none());
            assert!(decode_domain_payload(&invalid).is_none());
        }
    }

    #[test]
    fn domain_payload_without_durable_base_slot_is_rejected() {
        fn push_name(payload: &mut Vec<u8>, value: &str) {
            payload.push(value.len() as u8);
            payload.extend_from_slice(value.as_bytes());
        }

        let mut payload = Vec::new();
        push_name(&mut payload, "positive");
        push_name(&mut payload, "public");
        payload.push(ColType::Int4.code());
        payload.extend_from_slice(&(-1_i32).to_le_bytes());
        payload.push(1);
        payload.extend_from_slice(&(1_u16).to_le_bytes());
        payload.extend_from_slice(b"7");
        payload.push(1);
        push_name(&mut payload, "positive_check");
        payload.extend_from_slice(&(9_u16).to_le_bytes());
        payload.extend_from_slice(b"VALUE > 0");

        assert!(decode_op(KIND_CREATE_DOMAIN, &payload).is_none());
    }

    #[test]
    fn domain_payload_rejects_partial_parent_identity() {
        fn push_name(payload: &mut Vec<u8>, value: &str) {
            payload.push(value.len() as u8);
            payload.extend_from_slice(value.as_bytes());
        }

        let mut payload = Vec::new();
        push_name(&mut payload, "child");
        push_name(&mut payload, "public");
        payload.push(u8::MAX);
        push_name(&mut payload, "parent");
        push_name(&mut payload, "");
        payload.push(ColType::Int4.code());
        payload.extend_from_slice(&(-1_i32).to_le_bytes());
        payload.push(0);
        payload.extend_from_slice(&(0_u16).to_le_bytes());
        payload.push(0);

        assert!(decode_op(KIND_CREATE_DOMAIN, &payload).is_none());
    }

    #[test]
    fn metadata_wal_positions_and_restart_flags_reject_corruption() {
        let identity = crate::storage::CatalogPosition::new(7, 42).unwrap();
        let backing = crate::storage::CatalogPosition::new(8, 43).unwrap();
        let empty_dependencies = crate::storage::StoredQueryDependencies::EMPTY;
        let operations = [
            WalOp::CreateMatview {
                identity,
                backing,
                schema: "public",
                name: "report",
                sql: "SELECT 1 AS value",
                path: "public",
                dependencies: WalStoredQueryDependencies::Captured(empty_dependencies.view()),
                populated: true,
            },
            WalOp::DropMatview {
                identity,
                schema: "public",
                name: "report",
            },
            WalOp::SetMatviewPopulated {
                identity,
                schema: "public",
                name: "report",
                populated: false,
            },
            WalOp::RenameSequence {
                identity,
                schema: "public",
                name: "counter",
                new_name: "renamed",
            },
            WalOp::SetSequenceSchema {
                identity,
                schema: "public",
                name: "counter",
                new_schema: "other",
            },
            WalOp::DropTable {
                identity,
                schema: "public",
                name: "report",
            },
            WalOp::CreateSequence {
                identity,
                schema: "public",
                name: "counter",
                data_type: crate::storage::SeqType::Bigint,
                increment: 1,
                min_value: 1,
                max_value: i64::MAX,
                start_value: 10,
                cache: 1,
                cycle: false,
                restart: Some(50),
                owner: None,
                generator_for: None,
                persistence: crate::storage::RelationPersistence::Permanent,
            },
        ];
        let mut budget = Budget::new(8192);
        let mut payload = FixedBuf::new(&mut budget, "metadata WAL", 4096).unwrap();
        let mut encoded = FixedBuf::new(&mut budget, "metadata WAL reencoded", 4096).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            for operation in &operations {
                payload.clear();
                assert!(append_payload(&mut payload, operation));
                assert_eq!(payload.len(), encoded_payload_len(operation));
                let decoded = decode_op(op_kind(operation), payload.readable()).unwrap();
                encoded.clear();
                assert!(append_payload(&mut encoded, &decoded));
                assert_eq!(encoded.readable(), payload.readable());
                for end in 0..payload.len() {
                    assert!(decode_op(op_kind(operation), &payload.readable()[..end]).is_none());
                }
                payload.filled_mut()[2..10].fill(0);
                assert!(decode_op(op_kind(operation), payload.readable()).is_none());
            }
            let operation = &operations[6];
            payload.clear();
            assert!(append_payload(&mut payload, operation));
            let restart_flag = 10 + 1 + "counter".len() + 1 + "public".len() + 2 + 5 * 8 + 1;
            assert_eq!(payload.readable()[restart_flag], 1);
            payload.filled_mut()[restart_flag] = 2;
            assert!(decode_op(op_kind(operation), payload.readable()).is_none());
        });
    }

    #[test]
    fn routine_payload_rejects_corrupt_dependency_suffix() {
        let definition = crate::storage::RoutineDef {
            created_at: 1,
            schema: crate::storage::SqlName::parse("public").unwrap(),
            name: crate::storage::SqlName::parse("durable_routine").unwrap(),
            body: crate::util::StackStr::from_str("SELECT 1"),
            creation_path: crate::util::StackStr::from_str("public"),
            ddl_state: crate::storage::CatalogDdlState::Present,
            ownership: crate::storage::Ownership {
                owner: 0,
                pending: Some(crate::storage::PendingOwnership { txid: 7, owner: 42 }),
            },
            ..crate::storage::RoutineDef::EMPTY
        };
        let empty_dependencies = crate::storage::StoredQueryDependencies::EMPTY;
        let operation = WalOp::CreateRoutine {
            identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
            definition: &definition,
            dependencies: WalStoredQueryDependencies::Captured(empty_dependencies.view()),
        };
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(
            &mut budget,
            "routine WAL payload",
            encoded_payload_len(&operation),
        )
        .unwrap();
        assert!(append_payload(&mut payload, &operation));
        assert!(decode_op(KIND_CREATE_ROUTINE, payload.readable()).is_some());
        let (_, restored, _) = decode_routine_payload(payload.readable(), false).unwrap();
        assert_eq!(restored.ownership.owner, 42);
        let dependencies_len =
            WalStoredQueryDependencies::Captured(empty_dependencies.view()).encoded_len();
        let path_offset = payload.len() - dependencies_len - 1 - "public".len();
        assert_eq!(payload.readable()[path_offset], "public".len() as u8);
        assert_eq!(
            &payload.readable()[path_offset + 1..path_offset + 7],
            b"public"
        );
        let mut malformed = FixedBuf::new(&mut budget, "oversized routine path WAL", 2048).unwrap();
        let oversized = ["a".repeat(129), "é".repeat(65)];
        crate::mem::guard::forbid_alloc(|| {
            for path in &oversized {
                malformed.clear();
                assert!(malformed.append(&payload.readable()[..path_offset]));
                assert!(malformed.append(&[path.len() as u8]));
                assert!(malformed.append(path.as_bytes()));
                assert!(malformed.append(&payload.readable()[path_offset + 7..]));
                // The complete encoded field exceeds the destination; it must
                // be rejected rather than installed as a clipped valid prefix.
                assert!(decode_op(KIND_CREATE_ROUTINE, malformed.readable()).is_none());
            }
        });
        let last = payload.len() - 1;
        payload.filled_mut()[last] = 0xff;
        assert!(decode_op(KIND_CREATE_ROUTINE, payload.readable()).is_none());
    }

    #[test]
    fn stored_query_payloads_reject_invalid_and_oversized_creation_paths() {
        let oversized = "a".repeat(crate::sql::guc::SEARCH_PATH_BYTES + 1);
        let oversized_utf8 = "é".repeat(crate::sql::guc::SEARCH_PATH_BYTES / 2 + 1);
        let columns = crate::storage::ViewColumns::from_names(
            &["value"],
            &[crate::storage::ViewColumnType::INT4],
        )
        .unwrap();
        let dependencies = crate::storage::StoredQueryDependencies::EMPTY;
        let identity = crate::storage::CatalogPosition::new(0, 1).unwrap();
        let mut budget = Budget::new(4096);
        let mut payload = FixedBuf::new(&mut budget, "stored path validation", 4096).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            for (path, valid) in [
                ("public", true),
                ("", true),
                ("\"quoted, path\",public", true),
                ("\"é\",public", true),
                ("public,", false),
                ("\"unterminated", false),
                ("public public", false),
                ("public,,other", false),
                (oversized.as_str(), false),
                (oversized_utf8.as_str(), false),
            ] {
                let operations = [
                    WalOp::CreateView {
                        identity: crate::storage::ViewCatalogIdentity::new(0, 1, 0, 2).unwrap(),
                        schema: "public",
                        name: "saved_view",
                        columns: WalViewColumns::Captured {
                            columns: &columns,
                            default_inputs: &crate::storage::StoredTypeInputs::EMPTY,
                        },
                        sql: "SELECT 1 AS value",
                        path,
                        options: crate::storage::ViewOptions::DEFAULT,
                        dependencies: WalStoredQueryDependencies::Captured(dependencies.view()),
                    },
                    WalOp::CreateMatview {
                        identity,
                        backing: crate::storage::CatalogPosition::new(0, 2).unwrap(),
                        schema: "public",
                        name: "saved_matview",
                        sql: "SELECT 1 AS value",
                        path,
                        dependencies: WalStoredQueryDependencies::Captured(dependencies.view()),
                        populated: false,
                    },
                    WalOp::SetRule {
                        slot: 0,
                        created_at: 1,
                        target: TriggerTargetKind::Table,
                        table_schema: "public",
                        table: "source",
                        name: "saved_rule",
                        event: crate::storage::RewriteEvent::Insert,
                        mode: crate::storage::RewriteMode::Also,
                        enabled: crate::storage::RuleEnabled::Origin,
                        source: "NOTHING",
                        condition: None,
                        actions: [crate::storage::RuleTextSpan { start: 0, len: 0 };
                            crate::storage::MAX_RULE_ACTIONS],
                        action_count: 0,
                        returning_action: None,
                        path,
                        dependencies: WalStoredQueryDependencies::Captured(dependencies.view()),
                    },
                ];
                for operation in operations {
                    payload.clear();
                    assert!(append_payload(&mut payload, &operation));
                    assert_eq!(
                        decode_op(op_kind(&operation), payload.readable()).is_some(),
                        valid,
                        "{path:?}"
                    );
                }
                if path.len() <= crate::sql::guc::SEARCH_PATH_BYTES {
                    let definition = crate::storage::RoutineDef {
                        created_at: 1,
                        schema: crate::storage::SqlName::parse("public").unwrap(),
                        name: crate::storage::SqlName::parse("saved_routine").unwrap(),
                        body: crate::util::StackStr::from_str("SELECT 1"),
                        creation_path: crate::util::StackStr::from_str(path),
                        ddl_state: crate::storage::CatalogDdlState::Present,
                        ..crate::storage::RoutineDef::EMPTY
                    };
                    let operation = WalOp::CreateRoutine {
                        identity,
                        definition: &definition,
                        dependencies: WalStoredQueryDependencies::Captured(dependencies.view()),
                    };
                    payload.clear();
                    assert!(append_payload(&mut payload, &operation));
                    assert_eq!(
                        decode_op(op_kind(&operation), payload.readable()).is_some(),
                        valid,
                        "{path:?}"
                    );
                }
            }
        });
    }

    #[test]
    fn deletion_records_keep_the_partition_move_flag_and_reject_unknown_flags() {
        let mut budget = Budget::new(1 << 16);
        let mut payload = FixedBuf::new(&mut budget, "deletion flags", 256).unwrap();
        for (old_row, moved_out) in [
            (None, false),
            (None, true),
            (Some(&b"OLD"[..]), false),
            (Some(&b"OLD"[..]), true),
        ] {
            let operation = WalOp::Delete {
                schema: "public",
                table: "pt1",
                rowid: 7,
                old_row,
                command_id: 3,
                moved_out,
            };
            payload.clear();
            assert!(append_payload(&mut payload, &operation));
            assert_eq!(payload.len(), encoded_payload_len(&operation));
            let Some(WalOp::Delete {
                old_row: decoded_old,
                moved_out: decoded_moved,
                ..
            }) = decode_op(KIND_DELETE, payload.readable())
            else {
                panic!("deletion record must decode");
            };
            assert_eq!((decoded_old, decoded_moved), (old_row, moved_out));
        }
        let operation = WalOp::Delete {
            schema: "public",
            table: "pt1",
            rowid: 7,
            old_row: None,
            command_id: 3,
            moved_out: false,
        };
        payload.clear();
        assert!(append_payload(&mut payload, &operation));
        let mut bytes = payload.readable().to_vec();
        let flags = bytes.len() - 5;
        bytes[flags] = 4;
        assert!(decode_op(KIND_DELETE, &bytes).is_none());
    }

    #[test]
    fn transaction_stages_publish_independently_in_commit_order() {
        let dir = temp_dir("transaction-stages");
        let config = test_config(&dir);
        let mut budget = Budget::new(1 << 20);
        {
            let wal = Wal::open(&config, &mut budget).unwrap();
            wal.stage(
                11,
                1,
                &WalOp::Delete {
                    schema: "public",
                    table: "late",
                    rowid: 1,
                    old_row: None,
                    command_id: 0,
                    moved_out: false,
                },
            )
            .unwrap();
            let savepoint = wal.stage_mark(11);
            wal.stage(
                11,
                2,
                &WalOp::Delete {
                    schema: "public",
                    table: "savepoint_discarded",
                    rowid: 2,
                    old_row: None,
                    command_id: 0,
                    moved_out: false,
                },
            )
            .unwrap();
            wal.truncate_stage(11, savepoint);
            wal.stage(
                22,
                3,
                &WalOp::Delete {
                    schema: "public",
                    table: "middle",
                    rowid: 20,
                    old_row: None,
                    command_id: 0,
                    moved_out: false,
                },
            )
            .unwrap();
            wal.stage(
                33,
                4,
                &WalOp::Delete {
                    schema: "public",
                    table: "rolled_back",
                    rowid: 30,
                    old_row: None,
                    command_id: 0,
                    moved_out: false,
                },
            )
            .unwrap();

            assert_eq!(wal.commit_stage(22, 50).unwrap(), 53);
            wal.commit();
            wal.discard_stage(33);
            assert_eq!(wal.commit_stage(11, 53).unwrap(), 56);
            wal.commit();
        }

        let mut replay_budget = Budget::new(1 << 20);
        let mut wal = Wal::open(&config, &mut replay_budget).unwrap();
        let seen = collect_replay(&mut wal);
        assert_eq!(seen.len(), 6);
        assert!(seen[0].starts_with("51:DatabaseScope"));
        assert!(seen[1].starts_with("52:") && seen[1].contains("middle"));
        assert!(seen[2].starts_with("53:Commit"));
        assert!(seen[3].starts_with("54:DatabaseScope"));
        assert!(seen[4].starts_with("55:") && seen[4].contains("late"));
        assert!(seen[5].starts_with("56:Commit"));
        assert!(!seen.iter().any(|record| {
            record.contains("savepoint_discarded") || record.contains("rolled_back")
        }));
    }

    #[test]
    fn wide_routine_wal_borrows_staging_and_decodes_without_heap_growth() {
        use crate::storage::{
            MAX_ROUTINE_ARGUMENTS, MAX_ROUTINE_CONFIGS, MAX_ROUTINE_OUTPUT_COLUMNS,
            RoutineArgumentDef, RoutineConfig, RoutineParameterDef, RoutineParameterMode,
        };
        let mut definition = crate::storage::RoutineDef::EMPTY;
        definition.schema = SqlName::parse("public").unwrap();
        definition.name = SqlName::parse("wide_wal_routine").unwrap();
        definition.kind = crate::storage::RoutineKind::TableFunction;
        definition.body = StackStr::from_str("SELECT 1");
        definition.created_at = 1;
        definition.argument_count = MAX_ROUTINE_ARGUMENTS;
        definition.parameter_count = MAX_ROUTINE_ARGUMENTS;
        definition.result_column_count = MAX_ROUTINE_OUTPUT_COLUMNS;
        definition.config_count = MAX_ROUTINE_CONFIGS;
        let name = SqlName::parse(&"n".repeat(63)).unwrap();
        let default = StackStr::from_str(&"1".repeat(crate::storage::ROUTINE_DEFAULT_MAX));
        definition.arguments.fill(RoutineArgumentDef {
            name,
            ctype: ColType::Int4,
            user_type: None,
        });
        definition.result_columns.fill(RoutineArgumentDef {
            name,
            ctype: ColType::Int4,
            user_type: None,
        });
        definition.parameters.fill(RoutineParameterDef {
            name,
            ctype: ColType::Int4,
            user_type: None,
            mode: RoutineParameterMode::In {
                default: Some(default),
            },
        });
        for config in &mut definition.configs {
            *config = RoutineConfig {
                name,
                value: StackStr::from_str(&"v".repeat(crate::storage::ROUTINE_CONFIG_VALUE_MAX)),
            };
        }
        let empty_dependencies = crate::storage::StoredQueryDependencies::EMPTY;
        let operation = WalOp::CreateRoutine {
            identity: crate::storage::CatalogPosition::new(0, 1).unwrap(),
            definition: &definition,
            dependencies: WalStoredQueryDependencies::Captured(empty_dependencies.view()),
        };
        let mut budget = Budget::new(256 << 10);
        let mut payload = FixedBuf::new(
            &mut budget,
            "wide routine payload",
            encoded_payload_len(&operation),
        )
        .unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(append_payload(&mut payload, &operation));
            assert!(matches!(
                decode_op(KIND_CREATE_ROUTINE_V2, payload.readable()),
                Some(WalOp::RestoreRoutine { .. })
            ));
            let (_, decoded, dependencies) =
                decode_routine_payload(payload.readable(), true).unwrap();
            assert_eq!(decoded.argument_count, MAX_ROUTINE_ARGUMENTS);
            assert_eq!(decoded.result_column_count, MAX_ROUTINE_OUTPUT_COLUMNS);
            assert_eq!(decoded.config_count, MAX_ROUTINE_CONFIGS);
            assert_eq!(
                decoded.parameters[MAX_ROUTINE_ARGUMENTS - 1]
                    .mode
                    .default()
                    .unwrap()
                    .as_str(),
                default.as_str()
            );
            assert_eq!(
                decoded.configs[MAX_ROUTINE_CONFIGS - 1].value.len(),
                crate::storage::ROUTINE_CONFIG_VALUE_MAX
            );
            let WalStoredQueryDependencies::Encoded(bytes) = dependencies else {
                panic!("decoded routine must retain its encoded dependency image");
            };
            assert!(decode_stored_query_dependencies(bytes).is_some());
            assert!(
                decode_routine_payload(&payload.readable()[..payload.len() - 1], true).is_none()
            );
        });
    }

    #[test]
    fn wide_table_statistics_round_trip_stable_attributes_and_rejects_old_formats() {
        use crate::mem::lease_pool::{LeasePool, Purpose};
        let mut pool_budget = Budget::new(LeasePool::budget_bytes(4096, 16));
        let pool = LeasePool::new(&mut pool_budget, Purpose::STATISTICS, 4096, 16).unwrap();
        let mut statistics = TableStatistics::EMPTY;
        statistics.valid = true;
        statistics.rows = 7;
        statistics.average_row_width = 12;
        statistics.analyzed_generation = 9;
        let mut columns = pool.lease(2).unwrap();
        let column = ColumnStatistics {
            valid: true,
            null_fraction: 0.125,
            distinct_values: 6,
            distinct_fraction: 0.0,
            average_width: 4,
        };
        columns
            .push_reserved(crate::storage::AnalyzedColumn::new(1600, column).unwrap())
            .unwrap();
        columns
            .push_reserved(crate::storage::AnalyzedColumn::of_index(77, 32, column).unwrap())
            .unwrap();
        assert!(crate::storage::AnalyzedColumn::of_index(77, 33, column).is_err());
        assert!(crate::storage::AnalyzedColumn::of_index(0, 1, column).is_err());
        statistics.columns = crate::storage::ColumnImages::new(
            columns.freeze(),
            crate::mem::lease_pool::SharedSlice::EMPTY,
        )
        .unwrap();
        let mut tight_budget = Budget::new(LeasePool::budget_bytes(128, 1));
        let tight_pool = LeasePool::new(&mut tight_budget, Purpose::STATISTICS, 128, 1).unwrap();
        let mut admitted = statistics.clone();
        admitted.columns = crate::storage::ColumnImages::new(
            tight_pool.copy_slice(&statistics.columns).unwrap(),
            crate::mem::lease_pool::SharedSlice::EMPTY,
        )
        .unwrap();
        let mut budget = Budget::new(1024);
        let mut payload = FixedBuf::new(&mut budget, "wide table statistics", 1024).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(WalTableStatistics::Captured(&statistics).append(&mut payload));
            assert_eq!(payload.readable()[0], TABLE_STATISTICS_V7);
            assert_eq!(
                WalTableStatistics::Encoded(payload.readable())
                    .materialize(&pool, None)
                    .unwrap(),
                statistics
            );
            assert!(
                WalTableStatistics::Encoded(payload.readable())
                    .materialize(&tight_pool, None)
                    .is_err()
            );
            let pinned = WalTableStatistics::Encoded(payload.readable())
                .materialize(&tight_pool, Some(&admitted))
                .unwrap();
            assert_eq!(pinned, statistics);
            assert!(tight_pool.lease::<u8>(1).is_err());
            for old in [
                TABLE_STATISTICS_V3,
                TABLE_STATISTICS_V4,
                TABLE_STATISTICS_V5,
                TABLE_STATISTICS_V6,
            ] {
                let mut bytes = [0u8; 24];
                bytes[0] = old;
                assert!(
                    WalTableStatistics::Encoded(&bytes)
                        .materialize(&pool, None)
                        .is_err()
                );
            }
            assert_eq!(payload.len(), 108);
            let mut malformed = [0u8; 108];
            malformed.copy_from_slice(payload.readable());
            for attribute in [0u16, 1601] {
                malformed[48..50].copy_from_slice(&attribute.to_le_bytes());
                assert!(
                    WalTableStatistics::Encoded(&malformed)
                        .materialize(&pool, None)
                        .is_err()
                );
            }
            // An index's key position past the index's 32 keys, and records
            // out of (index, attribute) order.
            malformed.copy_from_slice(payload.readable());
            malformed[82..84].copy_from_slice(&33u16.to_le_bytes());
            assert!(
                WalTableStatistics::Encoded(&malformed)
                    .materialize(&pool, None)
                    .is_err()
            );
            malformed.copy_from_slice(payload.readable());
            malformed[40..74].copy_from_slice(&payload.readable()[74..108]);
            malformed[74..108].copy_from_slice(&payload.readable()[40..74]);
            assert!(
                WalTableStatistics::Encoded(&malformed)
                    .materialize(&pool, None)
                    .is_err()
            );
            malformed.copy_from_slice(payload.readable());
            malformed[50..54].copy_from_slice(&2.0f32.to_bits().to_le_bytes());
            assert!(
                WalTableStatistics::Encoded(&malformed)
                    .materialize(&pool, None)
                    .is_err()
            );
            let mut duplicate = [0u8; 142];
            duplicate[..108].copy_from_slice(payload.readable());
            duplicate[108..].copy_from_slice(&payload.readable()[74..]);
            duplicate[38..40].copy_from_slice(&3u16.to_le_bytes());
            assert!(
                WalTableStatistics::Encoded(&duplicate)
                    .materialize(&pool, None)
                    .is_err()
            );
            assert!(validate_table_statistics_payload(&payload.readable()[..107]).is_none());
            payload.clear();
            assert!(WalTableStatistics::Captured(&TableStatistics::EMPTY).append(&mut payload));
            assert_eq!(
                WalTableStatistics::Encoded(payload.readable())
                    .materialize(&pool, None)
                    .unwrap(),
                TableStatistics::EMPTY
            );
        });
    }

    #[test]
    fn transaction_stage_pool_is_bounded_and_reusable() {
        let dir = temp_dir("transaction-stage-pool");
        let mut config = test_config(&dir);
        config.max_connections = 2;
        let mut budget = Budget::new(1 << 20);
        let wal = Wal::open(&config, &mut budget).unwrap();
        let operation = WalOp::Delete {
            schema: "public",
            table: "t",
            rowid: 1,
            old_row: None,
            command_id: 0,
            moved_out: false,
        };
        wal.stage(1, 1, &operation).unwrap();
        wal.stage(2, 2, &operation).unwrap();
        let error = wal.stage(3, 3, &operation).unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        wal.discard_stage(1);
        wal.stage(3, 3, &operation).unwrap();
    }

    #[test]
    fn truncate_round_trips_as_a_statement_event() {
        let mut budget = Budget::new(1024);
        let mut buffer = FixedBuf::new(&mut budget, "truncate wal", 1024).unwrap();
        let expected_tables = [
            6, b'p', b'u', b'b', b'l', b'i', b'c', 5, b'f', b'i', b'r', b's', b't', 5, b'a', b'u',
            b'd', b'i', b't', 6, b's', b'e', b'c', b'o', b'n', b'd',
        ];
        append_record(
            &mut buffer,
            9,
            &WalOp::Truncate {
                tables: &expected_tables,
                table_count: 2,
                cascade: true,
                restart_identity: true,
                command_id: 17,
            },
        )
        .unwrap();
        let WalOp::Truncate {
            tables,
            table_count,
            cascade,
            restart_identity,
            command_id,
        } = decode_record(&buffer.readable()[16..]).unwrap()
        else {
            panic!("expected truncate WAL operation")
        };
        assert_eq!(table_count, 2);
        assert_eq!(tables, expected_tables);
        assert!(cascade);
        assert!(restart_identity);
        assert_eq!(command_id, 17);
        let mut legacy = Vec::new();
        legacy.push(2);
        legacy.extend_from_slice(&expected_tables);
        legacy.push(3);
        legacy.extend_from_slice(&17u32.to_le_bytes());
        crate::mem::guard::forbid_alloc(|| {
            assert!(matches!(
                decode_op(KIND_TRUNCATE, &legacy),
                Some(WalOp::Truncate {
                    table_count: 2,
                    command_id: 17,
                    ..
                })
            ));
            assert!(decode_op(KIND_TRUNCATE, &legacy[..legacy.len() - 1]).is_none());
        });
    }

    #[test]
    fn unlogged_recovery_reset_round_trips_without_payload() {
        let mut budget = Budget::new(128);
        let mut payload = FixedBuf::new(&mut budget, "unlogged reset WAL", 64).unwrap();
        assert!(append_payload(&mut payload, &WalOp::ResetUnloggedRelations));
        assert!(payload.is_empty());
        assert!(matches!(
            decode_op(KIND_RESET_UNLOGGED_RELATIONS, payload.readable()),
            Some(WalOp::ResetUnloggedRelations)
        ));
    }

    #[test]
    fn commit_timestamp_extends_the_backward_readable_commit_record() {
        let mut legacy = 7_u32.to_le_bytes().to_vec();
        legacy.push(1);
        assert!(matches!(
            decode_op(KIND_COMMIT, &legacy),
            Some(WalOp::Commit {
                transaction_id: 7,
                assigned_transaction_identity: true,
                committed_at: None,
            })
        ));

        let mut budget = Budget::new(128);
        let mut current = FixedBuf::new(&mut budget, "commit timestamp WAL", 64).unwrap();
        assert!(append_payload(
            &mut current,
            &WalOp::Commit {
                transaction_id: 9,
                assigned_transaction_identity: false,
                committed_at: Some(820_497_600_123_456),
            }
        ));
        assert!(matches!(
            decode_op(KIND_COMMIT, current.readable()),
            Some(WalOp::Commit {
                transaction_id: 9,
                assigned_transaction_identity: false,
                committed_at: Some(820_497_600_123_456),
            })
        ));
    }

    #[test]
    fn unsupported_record_versions_leave_a_valid_journal_intact() {
        for version in [0, RECORD_VERSION - 1, RECORD_VERSION + 1] {
            let dir = temp_dir(&format!("record-version-{version}"));
            let config = test_config(&dir);
            let mut budget = Budget::new(1 << 20);
            {
                let wal = Wal::open(&config, &mut budget).unwrap();
                wal.append_committed(
                    1,
                    &WalOp::Commit {
                        transaction_id: 1,
                        assigned_transaction_identity: false,
                        committed_at: None,
                    },
                )
                .unwrap();
                wal.commit();
            }
            let path = format!("{dir}/journal.wal");
            let mut bytes = std::fs::read(&path).unwrap();
            let length = HEADER_LEN + u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
            assert!(decode_record(&bytes[16..length]).is_some());
            bytes[17] = version;
            let crc = crc32c(&bytes[4..length]);
            bytes[..4].copy_from_slice(&crc.to_le_bytes());
            assert!(decode_record(&bytes[16..length]).is_none());
            std::fs::write(&path, &bytes).unwrap();
            let mut budget = Budget::new(1 << 20);
            let mut wal = Wal::open(&config, &mut budget).unwrap();
            let mut callbacks = 0;
            assert!(matches!(
                wal.replay(0, |_, _| {
                    callbacks += 1;
                    Ok(())
                }),
                Err(WalSetupError::UnsupportedRecordFormat)
            ));
            assert_eq!(callbacks, 0);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            drop(wal);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn replay_checks_oversized_record_crc_before_reporting_a_small_buffer() {
        let dir = temp_dir("replay-record-length");
        let config = test_config(&dir);
        let large_start;
        {
            let mut budget = Budget::new(1 << 20);
            let wal = Wal::open(&config, &mut budget).unwrap();
            wal.append_committed(
                1,
                &WalOp::Delete {
                    schema: "public",
                    table: "t",
                    rowid: 1,
                    old_row: None,
                    command_id: 0,
                    moved_out: false,
                },
            )
            .unwrap();
            wal.append_committed(
                2,
                &WalOp::Commit {
                    transaction_id: 1,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            large_start = wal.journal().buffer.len();
            wal.append_committed(
                3,
                &WalOp::Upsert {
                    schema: "public",
                    table: "t",
                    rowid: 2,
                    row: &[0u8; 256],
                    is_update: false,
                    old_row: None,
                    command_id: 0,
                },
            )
            .unwrap();
            wal.append_committed(
                4,
                &WalOp::Commit {
                    transaction_id: 2,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            wal.commit();
        }
        let path = format!("{dir}/journal.wal");
        let original = std::fs::read(&path).unwrap();
        let mut small = config.clone();
        small.wal_buffer_bytes = 128;
        {
            let mut budget = Budget::new(1 << 20);
            let mut wal = Wal::open(&small, &mut budget).unwrap();
            assert!(matches!(wal.replay(0, |_, _| Ok(())),
                Err(WalSetupError::Replay(error)) if error.sqlstate == sqlstate::PROGRAM_LIMIT_EXCEEDED));
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
        for claimed in [8192u32, u32::MAX] {
            let mut corrupted = original.clone();
            corrupted[large_start + 4..large_start + 8].copy_from_slice(&claimed.to_le_bytes());
            std::fs::write(&path, corrupted).unwrap();
            let mut budget = Budget::new(1 << 20);
            let mut wal = Wal::open(&small, &mut budget).unwrap();
            let mut seen = Vec::new();
            wal.replay(0, |lsn, _| {
                seen.push(lsn);
                Ok(())
            })
            .unwrap();
            assert_eq!(seen, [1, 2]);
            assert_eq!(wal.last_lsn(), 2);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_record_discards_its_transaction_without_hiding_a_prior_commit() {
        let dir = temp_dir("corrupt");
        let config = test_config(&dir);
        let mut budget = Budget::new(1 << 20);
        {
            let wal = Wal::open(&config, &mut budget).unwrap();
            wal.append_committed(
                1,
                &WalOp::Delete {
                    schema: "public",
                    table: "t",
                    rowid: 1,
                    old_row: None,
                    command_id: 0,
                    moved_out: false,
                },
            )
            .unwrap();
            wal.append_committed(
                2,
                &WalOp::Commit {
                    transaction_id: 1,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            for lsn in 3..=5 {
                wal.append_committed(
                    lsn,
                    &WalOp::Delete {
                        schema: "public",
                        table: "t",
                        rowid: lsn,
                        old_row: None,
                        command_id: 0,
                        moved_out: false,
                    },
                )
                .unwrap();
            }
            wal.append_committed(
                6,
                &WalOp::Commit {
                    transaction_id: 2,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            wal.commit();
        }
        // Flip one byte in the second transaction's second record.
        let path = format!("{dir}/journal.wal");
        let mut bytes = std::fs::read(&path).unwrap();
        let record_len = HEADER_LEN
            + encoded_payload_len(&WalOp::Delete {
                schema: "public",
                table: "t",
                rowid: 1,
                old_row: None,
                command_id: 0,
                moved_out: false,
            });
        let commit_len = HEADER_LEN
            + encoded_payload_len(&WalOp::Commit {
                transaction_id: 1,
                assigned_transaction_identity: false,
                committed_at: None,
            });
        bytes[record_len + commit_len + record_len + HEADER_LEN] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();

        let mut budget2 = Budget::new(1 << 20);
        let mut wal = Wal::open(&config, &mut budget2).unwrap();
        let seen = collect_replay_operations(&mut wal, 0);
        assert_eq!(
            seen.len(),
            1,
            "the prior commit survives and the corrupt transaction is atomic"
        );
    }

    #[test]
    fn replay_floor_skips_checkpointed_records() {
        let dir = temp_dir("floor");
        let config = test_config(&dir);
        let mut budget = Budget::new(1 << 20);
        {
            let wal = Wal::open(&config, &mut budget).unwrap();
            for lsn in 1..=5 {
                wal.append_committed(
                    lsn,
                    &WalOp::Delete {
                        schema: "public",
                        table: "t",
                        rowid: lsn,
                        old_row: None,
                        command_id: 0,
                        moved_out: false,
                    },
                )
                .unwrap();
            }
            wal.append_committed(
                6,
                &WalOp::Commit {
                    transaction_id: 1,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            wal.commit();
        }
        let mut budget2 = Budget::new(1 << 20);
        let mut wal = Wal::open(&config, &mut budget2).unwrap();
        let seen = collect_replay_operations(&mut wal, 3);
        assert_eq!(seen.len(), 2, "only records above the floor apply");
        assert!(seen[0].starts_with("4:"));
        assert_eq!(wal.last_lsn(), 6, "scan still tracks the true tail");
    }

    #[test]
    fn reset_after_checkpoint_defuses_stale_tail() {
        let dir = temp_dir("reset");
        let config = test_config(&dir);
        let mut budget = Budget::new(1 << 20);
        {
            let wal = Wal::open(&config, &mut budget).unwrap();
            for lsn in 1..=10 {
                wal.append_committed(
                    lsn,
                    &WalOp::Delete {
                        schema: "public",
                        table: "t",
                        rowid: lsn,
                        old_row: None,
                        command_id: 0,
                        moved_out: false,
                    },
                )
                .unwrap();
            }
            wal.append_committed(
                11,
                &WalOp::Commit {
                    transaction_id: 1,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            wal.commit();
            // Checkpoint at lsn 11; journal restarts with two tail records.
            wal.reset_after_checkpoint();
            wal.append_committed(
                12,
                &WalOp::Delete {
                    schema: "public",
                    table: "t",
                    rowid: 12,
                    old_row: None,
                    command_id: 0,
                    moved_out: false,
                },
            )
            .unwrap();
            wal.append_committed(
                13,
                &WalOp::Delete {
                    schema: "public",
                    table: "t",
                    rowid: 13,
                    old_row: None,
                    command_id: 0,
                    moved_out: false,
                },
            )
            .unwrap();
            wal.append_committed(
                14,
                &WalOp::Commit {
                    transaction_id: 2,
                    assigned_transaction_identity: false,
                    committed_at: None,
                },
            )
            .unwrap();
            wal.commit();
        }
        let mut budget2 = Budget::new(1 << 20);
        let mut wal = Wal::open(&config, &mut budget2).unwrap();
        // The checkpoint says floor = 11; stale records 4..11 still sit in
        // the file beyond the new tail but must not replay.
        let seen = collect_replay_operations(&mut wal, 11);
        assert_eq!(seen.len(), 2);
        assert!(seen[0].starts_with("12:"));
        assert!(seen[1].starts_with("13:"));
    }

    #[test]
    fn journal_full_is_a_clean_error() {
        let dir = temp_dir("full");
        let mut config = test_config(&dir);
        config.wal_bytes = 256;
        let mut budget = Budget::new(1 << 20);
        let wal = Wal::open(&config, &mut budget).unwrap();
        let mut lsn = 0;
        let err = loop {
            lsn += 1;
            match wal.append_committed(
                lsn,
                &WalOp::Upsert {
                    schema: "public",
                    table: "t",
                    rowid: lsn,
                    row: &[0u8; 32],
                    is_update: false,
                    old_row: None,
                    command_id: 0,
                },
            ) {
                Ok(()) => {}
                Err(e) => break e,
            }
        };
        assert_eq!(err.sqlstate, "53100");
        wal.commit();
    }

    #[test]
    fn oversized_record_is_rejected() {
        let dir = temp_dir("oversized");
        let mut config = test_config(&dir);
        config.wal_buffer_bytes = 128;
        let mut budget = Budget::new(1 << 20);
        let wal = Wal::open(&config, &mut budget).unwrap();
        let big = [0u8; 256];
        let err = wal
            .append_committed(
                1,
                &WalOp::Upsert {
                    schema: "public",
                    table: "t",
                    rowid: 1,
                    row: &big,
                    is_update: false,
                    old_row: None,
                    command_id: 0,
                },
            )
            .unwrap_err();
        assert_eq!(err.sqlstate, "54000");
    }

    #[test]
    fn transaction_staging_does_not_allocate() {
        let dir = temp_dir("noalloc");
        let config = test_config(&dir);
        let mut budget = Budget::new(1 << 20);
        let wal = Wal::open(&config, &mut budget).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            for lsn in 1..=16 {
                wal.stage(
                    1,
                    lsn,
                    &WalOp::Delete {
                        schema: "public",
                        table: "t",
                        rowid: lsn,
                        old_row: None,
                        command_id: 0,
                        moved_out: false,
                    },
                )
                .unwrap();
            }
            assert_eq!(wal.commit_stage(1, 16).unwrap(), 34);
        });
        wal.commit();
    }

    #[test]
    fn undersized_prepare_capture_leaves_the_stage_retryable() {
        let dir = temp_dir("prepare-capture-capacity");
        let config = test_config(&dir);
        let mut budget = Budget::new(1 << 20);
        let wal = Wal::open(&config, &mut budget).unwrap();
        let boundary = WalOp::PrepareTransaction {
            transaction_id: 1,
            owner: crate::storage::RoleOid::BOOTSTRAP,
            database: 5,
            prepared_at: 0,
            gid: "prepare_capture",
        };
        wal.stage(1, 1, &WalOp::DatabaseScope { oid: 5 }).unwrap();
        let mark = wal.stage_mark(1);
        let mut small = FixedBuf::new(&mut budget, "small capture", 8).unwrap();
        assert!(small.append(b"old"));
        let error = wal
            .finish_stage(1, 0, &boundary, Some(&mut small))
            .unwrap_err();
        assert_eq!(error.sqlstate, "54000");
        assert_eq!(small.readable(), b"old");
        assert_eq!(wal.stage_mark(1), mark);
        assert!(wal.journal().buffer.is_empty());

        let mut enough = FixedBuf::new(&mut budget, "prepare capture", mark).unwrap();
        assert!(wal.finish_stage(1, 0, &boundary, Some(&mut enough)).is_ok());
        assert!(!enough.is_empty());
        assert_eq!(wal.stage_mark(1), 0);
        wal.commit();
    }

    #[test]
    fn committed_cursor_never_exposes_a_partial_transaction() {
        let dir = temp_dir("committed-cursor");
        let config = test_config(&dir);
        let mut budget = Budget::new(1 << 20);
        let wal = Wal::open(&config, &mut budget).unwrap();
        wal.stage(
            1,
            1,
            &WalOp::Delete {
                schema: "public",
                table: "t",
                rowid: 1,
                old_row: None,
                command_id: 0,
                moved_out: false,
            },
        )
        .unwrap();
        wal.commit();
        let mut scratch = FixedBuf::new(&mut budget, "cursor scratch", 4096).unwrap();
        assert!(
            wal.next_committed_after(0, u64::MAX, &mut scratch, |_, _| Ok(()))
                .unwrap()
                .is_none()
        );

        let commit_lsn = wal.commit_stage(1, 0).unwrap();
        wal.commit();
        for ceiling in [0, commit_lsn - 1] {
            assert_eq!(
                wal.next_committed_after(0, ceiling, &mut scratch, |_, _| {
                    panic!("an unpublished transaction must not reach logical decoding")
                })
                .unwrap(),
                None
            );
            assert!(scratch.is_empty());
        }
        assert_eq!(
            wal.next_committed_after(0, commit_lsn, &mut scratch, |lsn, _| {
                assert_eq!(lsn, commit_lsn);
                Ok(())
            })
            .unwrap(),
            Some(commit_lsn)
        );
        let mut seen = [(0u64, 0u8); 3];
        let mut count = 0;
        assert_eq!(
            wal.next_committed_after(0, u64::MAX, &mut scratch, |lsn, record| {
                let mut at = 0;
                while at < record.len() {
                    let length =
                        u32::from_le_bytes(record[at + 4..at + 8].try_into().unwrap()) as usize;
                    let total = HEADER_LEN + length;
                    seen[count] = (
                        u64::from_le_bytes(record[at + 8..at + 16].try_into().unwrap()),
                        record[at + 16],
                    );
                    count += 1;
                    at += total;
                }
                assert_eq!(lsn, commit_lsn);
                Ok(())
            })
            .unwrap(),
            Some(commit_lsn)
        );
        assert_eq!(count, 3);
        assert_eq!(seen[0].1, KIND_DATABASE_SCOPE);
        assert_eq!(seen[1].1, KIND_DELETE);
        assert_eq!(seen[2].1, KIND_COMMIT);
        let mut transaction_id = 0;
        wal.next_committed_after(0, u64::MAX, &mut scratch, |_, transaction| {
            let commit = &transaction[transaction.len() - Wal::commit_boundary_bytes()..];
            if let WalOp::Commit {
                transaction_id: value,
                ..
            } = decode_record(&commit[16..]).unwrap()
            {
                transaction_id = value;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(transaction_id, 1);
        assert!(
            wal.next_committed_after(commit_lsn, u64::MAX, &mut scratch, |_, _| Ok(()))
                .unwrap()
                .is_none()
        );
    }
}
