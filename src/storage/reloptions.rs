//! PostgreSQL's heap storage parameters (`heap_reloptions`): the names a
//! table, materialized view or TOAST table accepts, how each value is
//! checked, and the lists `pg_class.reloptions` shows, each value as written.
//! pos3ql runs no autovacuum; only `fillfactor` changes how rows are packed.

use super::{SqlError, sqlstate};
use crate::sql::ast::WrittenReloption;
use crate::sql_err;

/// One heap storage parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeapOption {
    Fillfactor,
    ToastTupleTarget,
    ParallelWorkers,
    AutovacuumEnabled,
    UserCatalogTable,
    VacuumTruncate,
    VacuumIndexCleanup,
    AutovacuumVacuumThreshold,
    AutovacuumVacuumMaxThreshold,
    AutovacuumVacuumInsertThreshold,
    AutovacuumAnalyzeThreshold,
    AutovacuumVacuumCostLimit,
    AutovacuumFreezeMinAge,
    AutovacuumFreezeMaxAge,
    AutovacuumFreezeTableAge,
    AutovacuumMultixactFreezeMinAge,
    AutovacuumMultixactFreezeMaxAge,
    AutovacuumMultixactFreezeTableAge,
    LogAutovacuumMinDuration,
    AutovacuumVacuumCostDelay,
    AutovacuumVacuumScaleFactor,
    AutovacuumVacuumInsertScaleFactor,
    AutovacuumAnalyzeScaleFactor,
    VacuumMaxEagerFreezeFailureRate,
}

/// How `parse_one_reloption` reads an option's value.
#[derive(Clone, Copy)]
enum OptionKind {
    Bool,
    Integer(i32, i32),
    Real(f64, f64),
    /// `vacuum_index_cleanup`'s `StdRdOptIndexCleanup`.
    IndexCleanup,
}

impl HeapOption {
    const ALL: [Self; 24] = [
        Self::Fillfactor,
        Self::ToastTupleTarget,
        Self::ParallelWorkers,
        Self::AutovacuumEnabled,
        Self::UserCatalogTable,
        Self::VacuumTruncate,
        Self::VacuumIndexCleanup,
        Self::AutovacuumVacuumThreshold,
        Self::AutovacuumVacuumMaxThreshold,
        Self::AutovacuumVacuumInsertThreshold,
        Self::AutovacuumAnalyzeThreshold,
        Self::AutovacuumVacuumCostLimit,
        Self::AutovacuumFreezeMinAge,
        Self::AutovacuumFreezeMaxAge,
        Self::AutovacuumFreezeTableAge,
        Self::AutovacuumMultixactFreezeMinAge,
        Self::AutovacuumMultixactFreezeMaxAge,
        Self::AutovacuumMultixactFreezeTableAge,
        Self::LogAutovacuumMinDuration,
        Self::AutovacuumVacuumCostDelay,
        Self::AutovacuumVacuumScaleFactor,
        Self::AutovacuumVacuumInsertScaleFactor,
        Self::AutovacuumAnalyzeScaleFactor,
        Self::VacuumMaxEagerFreezeFailureRate,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Fillfactor => "fillfactor",
            Self::ToastTupleTarget => "toast_tuple_target",
            Self::ParallelWorkers => "parallel_workers",
            Self::AutovacuumEnabled => "autovacuum_enabled",
            Self::UserCatalogTable => "user_catalog_table",
            Self::VacuumTruncate => "vacuum_truncate",
            Self::VacuumIndexCleanup => "vacuum_index_cleanup",
            Self::AutovacuumVacuumThreshold => "autovacuum_vacuum_threshold",
            Self::AutovacuumVacuumMaxThreshold => "autovacuum_vacuum_max_threshold",
            Self::AutovacuumVacuumInsertThreshold => "autovacuum_vacuum_insert_threshold",
            Self::AutovacuumAnalyzeThreshold => "autovacuum_analyze_threshold",
            Self::AutovacuumVacuumCostLimit => "autovacuum_vacuum_cost_limit",
            Self::AutovacuumFreezeMinAge => "autovacuum_freeze_min_age",
            Self::AutovacuumFreezeMaxAge => "autovacuum_freeze_max_age",
            Self::AutovacuumFreezeTableAge => "autovacuum_freeze_table_age",
            Self::AutovacuumMultixactFreezeMinAge => "autovacuum_multixact_freeze_min_age",
            Self::AutovacuumMultixactFreezeMaxAge => "autovacuum_multixact_freeze_max_age",
            Self::AutovacuumMultixactFreezeTableAge => "autovacuum_multixact_freeze_table_age",
            Self::LogAutovacuumMinDuration => "log_autovacuum_min_duration",
            Self::AutovacuumVacuumCostDelay => "autovacuum_vacuum_cost_delay",
            Self::AutovacuumVacuumScaleFactor => "autovacuum_vacuum_scale_factor",
            Self::AutovacuumVacuumInsertScaleFactor => "autovacuum_vacuum_insert_scale_factor",
            Self::AutovacuumAnalyzeScaleFactor => "autovacuum_analyze_scale_factor",
            Self::VacuumMaxEagerFreezeFailureRate => "vacuum_max_eager_freeze_failure_rate",
        }
    }

    const fn kind(self) -> OptionKind {
        const INT_MAX: i32 = i32::MAX;
        match self {
            Self::AutovacuumEnabled | Self::UserCatalogTable | Self::VacuumTruncate => {
                OptionKind::Bool
            }
            Self::VacuumIndexCleanup => OptionKind::IndexCleanup,
            Self::Fillfactor => OptionKind::Integer(10, 100),
            Self::ToastTupleTarget => OptionKind::Integer(128, 8160),
            Self::ParallelWorkers => OptionKind::Integer(0, 1024),
            Self::AutovacuumVacuumThreshold | Self::AutovacuumAnalyzeThreshold => {
                OptionKind::Integer(0, INT_MAX)
            }
            Self::AutovacuumVacuumMaxThreshold
            | Self::AutovacuumVacuumInsertThreshold
            | Self::LogAutovacuumMinDuration => OptionKind::Integer(-1, INT_MAX),
            Self::AutovacuumVacuumCostLimit => OptionKind::Integer(1, 10000),
            Self::AutovacuumFreezeMinAge | Self::AutovacuumMultixactFreezeMinAge => {
                OptionKind::Integer(0, 1_000_000_000)
            }
            Self::AutovacuumFreezeMaxAge => OptionKind::Integer(100_000, 2_000_000_000),
            Self::AutovacuumMultixactFreezeMaxAge => OptionKind::Integer(10_000, 2_000_000_000),
            Self::AutovacuumFreezeTableAge | Self::AutovacuumMultixactFreezeTableAge => {
                OptionKind::Integer(0, 2_000_000_000)
            }
            Self::AutovacuumVacuumCostDelay
            | Self::AutovacuumVacuumScaleFactor
            | Self::AutovacuumVacuumInsertScaleFactor
            | Self::AutovacuumAnalyzeScaleFactor => OptionKind::Real(0.0, 100.0),
            Self::VacuumMaxEagerFreezeFailureRate => OptionKind::Real(0.0, 1.0),
        }
    }

    /// Whether a TOAST table (the `toast.` namespace) accepts the option.
    const fn applies_to_toast(self) -> bool {
        !matches!(
            self,
            Self::Fillfactor
                | Self::ToastTupleTarget
                | Self::ParallelWorkers
                | Self::UserCatalogTable
                | Self::AutovacuumAnalyzeThreshold
                | Self::AutovacuumAnalyzeScaleFactor
        )
    }

    /// The option `name` names for a table, or for its TOAST table; names
    /// compare exactly, as the grammar has already folded unquoted ones.
    fn named(name: &str, toast: bool) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|option| option.name() == name && (!toast || option.applies_to_toast()))
    }

    const fn code(self) -> u8 {
        self as u8 + 1
    }

    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code.checked_sub(1)?)).copied()
    }

    /// `parse_one_reloption`'s check of `value`.
    fn check(self, value: &str) -> Result<(), SqlError> {
        let name = self.name();
        match self.kind() {
            OptionKind::Bool => {
                if parse_reloption_bool(value).is_none() {
                    return Err(sql_err!(
                        sqlstate::INVALID_PARAMETER_VALUE,
                        "invalid value for boolean option \"{}\": {}",
                        name,
                        value
                    ));
                }
            }
            OptionKind::Integer(minimum, maximum) => {
                let Some(parsed) = parse_int_option(value) else {
                    return Err(sql_err!(
                        sqlstate::INVALID_PARAMETER_VALUE,
                        "invalid value for integer option \"{}\": {}",
                        name,
                        value
                    ));
                };
                if !(minimum..=maximum).contains(&parsed) {
                    return Err(crate::sql::eval::with_detail(
                        sql_err!(
                            sqlstate::INVALID_PARAMETER_VALUE,
                            "value {} out of bounds for option \"{}\"",
                            value,
                            name
                        ),
                        format_args!("Valid values are between \"{minimum}\" and \"{maximum}\"."),
                    ));
                }
            }
            OptionKind::Real(minimum, maximum) => {
                let Some(parsed) = parse_real_option(value) else {
                    return Err(sql_err!(
                        sqlstate::INVALID_PARAMETER_VALUE,
                        "invalid value for floating point option \"{}\": {}",
                        name,
                        value
                    ));
                };
                if !(minimum..=maximum).contains(&parsed) {
                    return Err(crate::sql::eval::with_detail(
                        sql_err!(
                            sqlstate::INVALID_PARAMETER_VALUE,
                            "value {} out of bounds for option \"{}\"",
                            value,
                            name
                        ),
                        format_args!(
                            "Valid values are between \"{minimum:.6}\" and \"{maximum:.6}\"."
                        ),
                    ));
                }
            }
            OptionKind::IndexCleanup => {
                let known = ["auto", "on", "off", "true", "false", "yes", "no", "1", "0"]
                    .iter()
                    .any(|word| word.eq_ignore_ascii_case(value));
                if !known {
                    return Err(crate::sql::eval::with_detail(
                        sql_err!(
                            sqlstate::INVALID_PARAMETER_VALUE,
                            "invalid value for enum option \"{}\": {}",
                            name,
                            value
                        ),
                        format_args!("Valid values are \"on\", \"off\", and \"auto\"."),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// The longest value a stored storage parameter keeps as written.
pub(crate) const RELOPTION_VALUE_MAX: usize = 32;

/// A heap storage parameter with its value as written, for the table or
/// (`toast`) its TOAST table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapReloption {
    option: HeapOption,
    toast: bool,
    len: u8,
    bytes: [u8; RELOPTION_VALUE_MAX],
}

impl HeapReloption {
    const EMPTY: Self = Self {
        option: HeapOption::Fillfactor,
        toast: false,
        len: 0,
        bytes: [0; RELOPTION_VALUE_MAX],
    };

    /// A checked option. Every value an option accepts is ASCII.
    fn new(option: HeapOption, toast: bool, value: &str) -> Result<Self, SqlError> {
        option.check(value)?;
        if value.len() > RELOPTION_VALUE_MAX || !value.is_ascii() {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "storage parameter \"{}\" value exceeds {} bytes",
                option.name(),
                RELOPTION_VALUE_MAX
            ));
        }
        let mut bytes = [0; RELOPTION_VALUE_MAX];
        bytes[..value.len()].copy_from_slice(value.as_bytes());
        Ok(Self {
            option,
            toast,
            len: value.len() as u8,
            bytes,
        })
    }

    pub const fn option(&self) -> HeapOption {
        self.option
    }

    pub fn value(&self) -> &str {
        core::str::from_utf8(&self.bytes[..usize::from(self.len)])
            .expect("storage parameter values are ASCII")
    }
}

/// The number of heap storage parameters.
pub(crate) const HEAP_OPTION_COUNT: usize = HeapOption::ALL.len();

/// The most options a table and its TOAST table keep together.
const MAX_HEAP_RELOPTIONS: usize = 2 * HEAP_OPTION_COUNT;

/// The table's storage parameters, then its TOAST table's, each list in
/// `pg_class.reloptions` order: as written, with each later `ALTER ... SET`
/// moving the options it sets to the end (`transformRelOptions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableStorageOptions {
    entries: [HeapReloption; MAX_HEAP_RELOPTIONS],
    len: u8,
}

impl TableStorageOptions {
    pub const DEFAULT: Self = Self {
        entries: [HeapReloption::EMPTY; MAX_HEAP_RELOPTIONS],
        len: 0,
    };

    fn entries(&self) -> &[HeapReloption] {
        &self.entries[..usize::from(self.len)]
    }

    /// The table's options, or with `toast` its TOAST table's.
    pub fn listed(&self, toast: bool) -> impl Iterator<Item = &HeapReloption> + Clone {
        self.entries()
            .iter()
            .filter(move |entry| entry.toast == toast)
    }

    pub fn fillfactor(&self) -> Option<u8> {
        self.listed(false)
            .find(|entry| entry.option == HeapOption::Fillfactor)
            .and_then(|entry| parse_int_option(entry.value()))
            .and_then(|value| u8::try_from(value).ok())
    }

    /// The table's `autovacuum_enabled`, when set.
    pub fn autovacuum_enabled(&self) -> Option<bool> {
        self.listed(false)
            .find(|entry| entry.option == HeapOption::AutovacuumEnabled)
            .and_then(|entry| parse_reloption_bool(entry.value()))
    }

    /// `pg_class.reloptions` entries of the table, or with `toast` of its
    /// TOAST table.
    pub fn for_each_reloption(&self, toast: bool, mut each: impl FnMut(core::fmt::Arguments<'_>)) {
        for entry in self.listed(toast) {
            each(format_args!("{}={}", entry.option.name(), entry.value()));
        }
    }

    /// The options `CREATE TABLE`, `CREATE TABLE AS` or `CREATE MATERIALIZED
    /// VIEW` writes. As in PostgreSQL, a false `oids` is accepted and
    /// dropped, the table's options are checked before its TOAST table's,
    /// and a table without a TOAST table keeps none of the latter.
    pub fn created(
        written: &[WrittenReloption<'_>],
        partitioned: bool,
        has_toast: bool,
    ) -> Result<Self, SqlError> {
        check_namespaces(written)?;
        for entry in written {
            if entry.namespace.is_none() && entry.name == "oids" && written_boolean(entry)? {
                return Err(sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "tables declared WITH OIDS are not supported"
                ));
            }
        }
        let main = written
            .iter()
            .filter(|entry| entry.namespace.is_none() && entry.name != "oids");
        let mut options = Self::DEFAULT;
        if partitioned {
            if main.clone().next().is_some() {
                return Err(partitioned_options());
            }
        } else {
            options.append_checked(main, false)?;
        }
        let toast = written.iter().filter(|entry| entry.namespace.is_some());
        let mut toast_options = Self::DEFAULT;
        toast_options.append_checked(toast, true)?;
        if has_toast && !partitioned {
            options.extend(toast_options.entries())?;
        }
        Ok(options)
    }

    /// `ALTER TABLE ... SET (...)`: each option set leaves its place and
    /// follows the options kept. A table without a TOAST table ignores
    /// `toast.` options unchecked, as PostgreSQL does.
    pub fn set(
        &self,
        written: &[WrittenReloption<'_>],
        partitioned: bool,
        has_toast: bool,
    ) -> Result<Self, SqlError> {
        check_namespaces(written)?;
        let mut options = Self::DEFAULT;
        for toast in [false, true] {
            if toast && (!has_toast || partitioned) {
                continue;
            }
            let set = written
                .iter()
                .filter(move |entry| entry.namespace.is_some() == toast);
            let kept = self.listed(toast).filter(|entry| {
                !set.clone()
                    .any(|written| written.name == entry.option.name())
            });
            if partitioned && (kept.clone().next().is_some() || set.clone().next().is_some()) {
                return Err(partitioned_options());
            }
            options.extend_kept(kept)?;
            options.append_checked(set, toast)?;
        }
        Ok(options)
    }

    /// `ALTER TABLE ... RESET (...)`: a name the relation does not list
    /// changes nothing.
    pub fn reset(&self, written: &[WrittenReloption<'_>]) -> Result<Self, SqlError> {
        check_reset_values(written)?;
        let mut options = Self::DEFAULT;
        options.extend_kept(self.entries().iter().filter(|entry| {
            !written.iter().any(|written| {
                written.namespace.is_some() == entry.toast && written.name == entry.option.name()
            })
        }))?;
        Ok(options)
    }

    fn extend(&mut self, entries: &[HeapReloption]) -> Result<(), SqlError> {
        self.extend_kept(entries.iter())
    }

    fn extend_kept<'e>(
        &mut self,
        entries: impl Iterator<Item = &'e HeapReloption>,
    ) -> Result<(), SqlError> {
        for entry in entries {
            let slot = self
                .entries
                .get_mut(usize::from(self.len))
                .ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "too many storage parameters"))?;
            *slot = *entry;
            self.len += 1;
        }
        Ok(())
    }

    /// `parseRelOptionsInternal` over the written options of one list, in
    /// order, after the options this list keeps.
    fn append_checked<'w, 'a: 'w>(
        &mut self,
        written: impl Iterator<Item = &'w WrittenReloption<'a>>,
        toast: bool,
    ) -> Result<(), SqlError> {
        for entry in written {
            let Some(option) = HeapOption::named(entry.name, toast) else {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "unrecognized parameter \"{}\"",
                    entry.name
                ));
            };
            if self.listed(toast).any(|listed| listed.option == option) {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "parameter \"{}\" specified more than once",
                    entry.name
                ));
            }
            let parsed = HeapReloption::new(option, toast, entry.value.unwrap_or("true"))?;
            self.extend(&[parsed])?;
        }
        Ok(())
    }

    /// The image the journal and checkpoints keep: the count, then each
    /// option's code, list (`1` for the TOAST table), value length and value.
    pub fn encode(&self, mut append: impl FnMut(&[u8]) -> bool) -> bool {
        let mut ok = append(&[self.len]);
        for entry in self.entries() {
            ok &= append(&[entry.option.code(), u8::from(entry.toast), entry.len])
                && append(entry.value().as_bytes());
        }
        ok
    }

    pub fn encoded_len(&self) -> usize {
        1 + self
            .entries()
            .iter()
            .map(|entry| 3 + usize::from(entry.len))
            .sum::<usize>()
    }

    /// The inverse of [`Self::encode`], and the bytes it read; `None` for an
    /// image no relation could have written.
    pub fn decode(bytes: &[u8]) -> Option<(Self, usize)> {
        let count = usize::from(*bytes.first()?);
        let mut at = 1;
        let mut options = Self::DEFAULT;
        for _ in 0..count {
            let option = HeapOption::from_code(*bytes.get(at)?)?;
            let toast = match *bytes.get(at + 1)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let len = usize::from(*bytes.get(at + 2)?);
            let value = core::str::from_utf8(bytes.get(at + 3..at + 3 + len)?).ok()?;
            at += 3 + len;
            if (toast && !option.applies_to_toast())
                || options.listed(toast).any(|listed| listed.option == option)
            {
                return None;
            }
            let entry = HeapReloption::new(option, toast, value).ok()?;
            options.extend(&[entry]).ok()?;
        }
        Some((options, at))
    }
}

/// `transformRelOptions`' namespace check: a table accepts `toast.` options.
fn check_namespaces(written: &[WrittenReloption<'_>]) -> Result<(), SqlError> {
    for entry in written {
        if let Some(namespace) = entry.namespace
            && namespace != "toast"
        {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "unrecognized parameter namespace \"{}\"",
                namespace
            ));
        }
    }
    Ok(())
}

/// One index storage parameter, of the access methods' `amoptions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexOption {
    Fillfactor,
    DeduplicateItems,
    PagesPerRange,
    Autosummarize,
    Buffering,
    Fastupdate,
    GinPendingListLimit,
}

/// An index storage parameter's value, read from its written spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IndexOptionValue {
    Integer(u32),
    Boolean(bool),
    Buffering(crate::sql::ast::GistBuffering),
}

impl IndexOption {
    const ALL: [Self; 7] = [
        Self::Fillfactor,
        Self::DeduplicateItems,
        Self::PagesPerRange,
        Self::Autosummarize,
        Self::Buffering,
        Self::Fastupdate,
        Self::GinPendingListLimit,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Fillfactor => "fillfactor",
            Self::DeduplicateItems => "deduplicate_items",
            Self::PagesPerRange => "pages_per_range",
            Self::Autosummarize => "autosummarize",
            Self::Buffering => "buffering",
            Self::Fastupdate => "fastupdate",
            Self::GinPendingListLimit => "gin_pending_list_limit",
        }
    }

    /// Whether indexes of `method` take the option.
    const fn applies_to(self, method: crate::sql::ast::IndexAccessMethod) -> bool {
        use crate::sql::ast::IndexAccessMethod as Method;
        match self {
            Self::Fillfactor => matches!(
                method,
                Method::Btree | Method::Hash | Method::Gist | Method::SpGist
            ),
            Self::DeduplicateItems => matches!(method, Method::Btree),
            Self::PagesPerRange | Self::Autosummarize => matches!(method, Method::Brin),
            Self::Buffering => matches!(method, Method::Gist),
            Self::Fastupdate | Self::GinPendingListLimit => matches!(method, Method::Gin),
        }
    }

    const fn code(self) -> u8 {
        self as u8 + 1
    }

    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code.checked_sub(1)?)).copied()
    }

    /// `parse_one_reloption`'s reading of `value`.
    fn parse(self, value: &str) -> Result<IndexOptionValue, SqlError> {
        use crate::sql::ast::GistBuffering;
        let name = self.name();
        let integer = |minimum: i32, maximum: i32| {
            let parsed = parse_int_option(value).ok_or_else(|| {
                sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "invalid value for integer option \"{}\": {}",
                    name,
                    value
                )
            })?;
            if !(minimum..=maximum).contains(&parsed) {
                return Err(crate::sql::eval::with_detail(
                    sql_err!(
                        sqlstate::INVALID_PARAMETER_VALUE,
                        "value {} out of bounds for option \"{}\"",
                        value,
                        name
                    ),
                    format_args!("Valid values are between \"{minimum}\" and \"{maximum}\"."),
                ));
            }
            Ok(IndexOptionValue::Integer(parsed as u32))
        };
        let boolean = || {
            parse_reloption_bool(value)
                .map(IndexOptionValue::Boolean)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INVALID_PARAMETER_VALUE,
                        "invalid value for boolean option \"{}\": {}",
                        name,
                        value
                    )
                })
        };
        match self {
            Self::Fillfactor => integer(10, 100),
            Self::PagesPerRange => integer(1, 131_072),
            Self::GinPendingListLimit => integer(64, i32::MAX),
            Self::DeduplicateItems | Self::Autosummarize | Self::Fastupdate => boolean(),
            Self::Buffering => [
                ("auto", GistBuffering::Auto),
                ("on", GistBuffering::On),
                ("off", GistBuffering::Off),
            ]
            .into_iter()
            .find(|(word, _)| word.eq_ignore_ascii_case(value))
            .map(|(_, buffering)| IndexOptionValue::Buffering(buffering))
            .ok_or_else(|| {
                crate::sql::eval::with_detail(
                    sql_err!(
                        sqlstate::INVALID_PARAMETER_VALUE,
                        "invalid value for enum option \"buffering\": {}",
                        value
                    ),
                    format_args!("Valid values are \"on\", \"off\", and \"auto\"."),
                )
            }),
        }
    }
}

/// The number of index storage parameters.
pub(crate) const INDEX_OPTION_COUNT: usize = IndexOption::ALL.len();

/// An index storage parameter with its value as written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexReloption {
    option: IndexOption,
    value: IndexOptionValue,
    len: u8,
    bytes: [u8; RELOPTION_VALUE_MAX],
}

impl IndexReloption {
    const EMPTY: Self = Self {
        option: IndexOption::Fillfactor,
        value: IndexOptionValue::Integer(0),
        len: 0,
        bytes: [0; RELOPTION_VALUE_MAX],
    };

    fn new(option: IndexOption, written: &str) -> Result<Self, SqlError> {
        let value = option.parse(written)?;
        if written.len() > RELOPTION_VALUE_MAX {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "storage parameter \"{}\" value exceeds {} bytes",
                option.name(),
                RELOPTION_VALUE_MAX
            ));
        }
        let mut bytes = [0; RELOPTION_VALUE_MAX];
        bytes[..written.len()].copy_from_slice(written.as_bytes());
        Ok(Self {
            option,
            value,
            len: written.len() as u8,
            bytes,
        })
    }

    pub const fn option(&self) -> IndexOption {
        self.option
    }

    /// The value as written.
    pub fn written(&self) -> &str {
        core::str::from_utf8(&self.bytes[..usize::from(self.len)])
            .expect("index storage parameter values are checked text")
    }
}

/// An index's storage parameters in `pg_class.reloptions` order: as written,
/// with each later `ALTER INDEX ... SET` moving the options it sets to the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexStorageOptions {
    entries: [IndexReloption; INDEX_OPTION_COUNT],
    len: u8,
}

impl IndexStorageOptions {
    pub const DEFAULT: Self = Self {
        entries: [IndexReloption::EMPTY; INDEX_OPTION_COUNT],
        len: 0,
    };

    pub fn listed(&self) -> &[IndexReloption] {
        &self.entries[..usize::from(self.len)]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn value(&self, option: IndexOption) -> Option<IndexOptionValue> {
        self.listed()
            .iter()
            .find(|entry| entry.option == option)
            .map(|entry| entry.value)
    }

    fn integer(&self, option: IndexOption) -> Option<u32> {
        match self.value(option)? {
            IndexOptionValue::Integer(value) => Some(value),
            _ => None,
        }
    }

    fn boolean(&self, option: IndexOption) -> Option<bool> {
        match self.value(option)? {
            IndexOptionValue::Boolean(value) => Some(value),
            _ => None,
        }
    }

    pub fn fillfactor(&self) -> Option<u8> {
        self.integer(IndexOption::Fillfactor)
            .map(|value| value as u8)
    }

    pub fn deduplicate_items(&self) -> Option<bool> {
        self.boolean(IndexOption::DeduplicateItems)
    }

    pub fn pages_per_range(&self) -> Option<u32> {
        self.integer(IndexOption::PagesPerRange)
    }

    pub fn autosummarize(&self) -> Option<bool> {
        self.boolean(IndexOption::Autosummarize)
    }

    pub fn buffering(&self) -> Option<crate::sql::ast::GistBuffering> {
        match self.value(IndexOption::Buffering)? {
            IndexOptionValue::Buffering(value) => Some(value),
            _ => None,
        }
    }

    pub fn fastupdate(&self) -> Option<bool> {
        self.boolean(IndexOption::Fastupdate)
    }

    pub fn gin_pending_list_limit(&self) -> Option<u32> {
        self.integer(IndexOption::GinPendingListLimit)
    }

    /// Whether indexes of `method` take every listed option.
    pub fn fits(&self, method: crate::sql::ast::IndexAccessMethod) -> bool {
        self.listed()
            .iter()
            .all(|entry| entry.option.applies_to(method))
    }

    /// `CREATE INDEX ... WITH (...)`, which takes no namespace.
    pub fn created(
        written: &[WrittenReloption<'_>],
        method: crate::sql::ast::IndexAccessMethod,
    ) -> Result<Self, SqlError> {
        if let Some(namespace) = written.iter().find_map(|entry| entry.namespace) {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "unrecognized parameter namespace \"{}\"",
                namespace
            ));
        }
        let mut options = Self::DEFAULT;
        options.append_checked(written.iter(), method)?;
        Ok(options)
    }

    /// `ALTER INDEX ... SET (...)`: each option set leaves its place and
    /// follows the options kept. A `toast.` option is dropped, since an
    /// index has no TOAST table.
    pub fn set(
        &self,
        written: &[WrittenReloption<'_>],
        method: crate::sql::ast::IndexAccessMethod,
    ) -> Result<Self, SqlError> {
        check_namespaces(written)?;
        let set = written.iter().filter(|entry| entry.namespace.is_none());
        let mut options = Self::DEFAULT;
        for entry in self.listed() {
            if !set
                .clone()
                .any(|written| written.name == entry.option.name())
            {
                options.push(*entry)?;
            }
        }
        options.append_checked(set, method)?;
        Ok(options)
    }

    /// `ALTER INDEX ... RESET (...)`: a name the index does not list changes
    /// nothing.
    pub fn reset(&self, written: &[WrittenReloption<'_>]) -> Result<Self, SqlError> {
        check_reset_values(written)?;
        let mut options = Self::DEFAULT;
        for entry in self.listed() {
            if !written
                .iter()
                .any(|written| written.namespace.is_none() && written.name == entry.option.name())
            {
                options.push(*entry)?;
            }
        }
        Ok(options)
    }

    fn push(&mut self, entry: IndexReloption) -> Result<(), SqlError> {
        let slot = self
            .entries
            .get_mut(usize::from(self.len))
            .ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "too many storage parameters"))?;
        *slot = entry;
        self.len += 1;
        Ok(())
    }

    /// `parseRelOptionsInternal` over the written options, in order, after
    /// the options kept.
    fn append_checked<'w, 'a: 'w>(
        &mut self,
        written: impl Iterator<Item = &'w WrittenReloption<'a>>,
        method: crate::sql::ast::IndexAccessMethod,
    ) -> Result<(), SqlError> {
        for entry in written {
            let Some(option) = IndexOption::ALL
                .into_iter()
                .find(|option| option.name() == entry.name && option.applies_to(method))
            else {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "unrecognized parameter \"{}\"",
                    entry.name
                ));
            };
            if self.value(option).is_some() {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "parameter \"{}\" specified more than once",
                    entry.name
                ));
            }
            self.push(IndexReloption::new(option, entry.value.unwrap_or("true"))?)?;
        }
        Ok(())
    }

    /// Options of `method` written `name=value`, as `CREATE INDEX` takes them.
    #[cfg(test)]
    pub(crate) fn written(
        method: crate::sql::ast::IndexAccessMethod,
        options: &[(&str, &str)],
    ) -> Self {
        let mut written = [WrittenReloption {
            namespace: None,
            name: "",
            value: None,
        }; INDEX_OPTION_COUNT];
        for (entry, (name, value)) in written.iter_mut().zip(options) {
            entry.name = name;
            entry.value = Some(value);
        }
        Self::created(&written[..options.len()], method).expect("valid index options")
    }

    /// The image the journal and checkpoints keep: the count, then each
    /// option's code, value length and value.
    pub fn encode(&self, mut append: impl FnMut(&[u8]) -> bool) -> bool {
        let mut ok = append(&[self.len]);
        for entry in self.listed() {
            ok &= append(&[entry.option.code(), entry.len]) && append(entry.written().as_bytes());
        }
        ok
    }

    pub fn encoded_len(&self) -> usize {
        1 + self
            .listed()
            .iter()
            .map(|entry| 2 + usize::from(entry.len))
            .sum::<usize>()
    }

    /// The inverse of [`Self::encode`], and the bytes it read; `None` for an
    /// image no index could have written.
    pub fn decode(bytes: &[u8]) -> Option<(Self, usize)> {
        let count = usize::from(*bytes.first()?);
        let mut at = 1;
        let mut options = Self::DEFAULT;
        for _ in 0..count {
            let option = IndexOption::from_code(*bytes.get(at)?)?;
            let len = usize::from(*bytes.get(at + 1)?);
            let value = core::str::from_utf8(bytes.get(at + 2..at + 2 + len)?).ok()?;
            at += 2 + len;
            if options.value(option).is_some() {
                return None;
            }
            options
                .push(IndexReloption::new(option, value).ok()?)
                .ok()?;
        }
        Some((options, at))
    }
}

/// `transformRelOptions`' check of a `RESET` list.
pub(crate) fn check_reset_values(written: &[WrittenReloption<'_>]) -> Result<(), SqlError> {
    if written.iter().any(|entry| entry.value.is_some()) {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "RESET must not include values for parameters"
        ));
    }
    Ok(())
}

/// Why a view rejects a written option, in `transformRelOptions` and
/// `view_reloptions` order.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ViewOptionError<'a> {
    Namespace(&'a str),
    Unrecognized(&'a str),
    Duplicate(&'a str),
    Boolean(&'a str, &'a str),
    CheckOption(&'a str),
}

impl ViewOptionError<'_> {
    pub(crate) fn message(&self, output: &mut dyn core::fmt::Write) -> core::fmt::Result {
        match self {
            Self::Namespace(namespace) => {
                write!(output, "unrecognized parameter namespace \"{namespace}\"")
            }
            Self::Unrecognized(name) => write!(output, "unrecognized parameter \"{name}\""),
            Self::Duplicate(name) => {
                write!(output, "parameter \"{name}\" specified more than once")
            }
            Self::Boolean(name, value) => {
                write!(
                    output,
                    "invalid value for boolean option \"{name}\": {value}"
                )
            }
            Self::CheckOption(value) => write!(
                output,
                "invalid value for enum option \"check_option\": {value}"
            ),
        }
    }

    pub(crate) const fn detail(&self) -> Option<&'static str> {
        match self {
            Self::CheckOption(_) => Some("Valid values are \"local\" and \"cascaded\"."),
            _ => None,
        }
    }

    pub(crate) fn into_sql(self) -> SqlError {
        let mut message = crate::util::StackStr::<256>::new();
        let _ = self.message(&mut message);
        let error = sql_err!(sqlstate::INVALID_PARAMETER_VALUE, "{}", message.as_str());
        match self.detail() {
            Some(detail) => crate::sql::eval::with_detail(error, format_args!("{detail}")),
            None => error,
        }
    }
}

/// A view's written options, checked in order: a view keeps no TOAST table,
/// so `toast.` options are accepted and dropped.
pub(crate) fn view_options<'a>(
    written: &[WrittenReloption<'a>],
) -> Result<([crate::sql::ast::ViewOption; 3], usize), ViewOptionError<'a>> {
    use crate::sql::ast::{ViewCheckOption, ViewOption, ViewOptionValue};
    for entry in written {
        if let Some(namespace) = entry.namespace
            && namespace != "toast"
        {
            return Err(ViewOptionError::Namespace(namespace));
        }
    }
    let mut options = [ViewOption {
        value: ViewOptionValue::SecurityInvoker(false),
        spelling: super::ReloptionSpelling::EMPTY,
    }; 3];
    let mut count = 0;
    for entry in written.iter().filter(|entry| entry.namespace.is_none()) {
        let value = entry.value.unwrap_or("true");
        let boolean = || {
            parse_reloption_bool(value)
                .zip(super::ReloptionSpelling::new(value))
                .ok_or(ViewOptionError::Boolean(entry.name, value))
        };
        let kind = match entry.name {
            "security_barrier" => crate::sql::ast::ViewOptionName::SecurityBarrier,
            "security_invoker" => crate::sql::ast::ViewOptionName::SecurityInvoker,
            "check_option" => crate::sql::ast::ViewOptionName::CheckOption,
            name => return Err(ViewOptionError::Unrecognized(name)),
        };
        if options[..count].iter().any(|listed| listed.name() == kind) {
            return Err(ViewOptionError::Duplicate(entry.name));
        }
        let option = match entry.name {
            "security_barrier" => {
                let (enabled, spelling) = boolean()?;
                ViewOption {
                    value: ViewOptionValue::SecurityBarrier(enabled),
                    spelling,
                }
            }
            "security_invoker" => {
                let (enabled, spelling) = boolean()?;
                ViewOption {
                    value: ViewOptionValue::SecurityInvoker(enabled),
                    spelling,
                }
            }
            "check_option" => {
                let checked = if value.eq_ignore_ascii_case("local") {
                    ViewCheckOption::Local
                } else if value.eq_ignore_ascii_case("cascaded") {
                    ViewCheckOption::Cascaded
                } else {
                    return Err(ViewOptionError::CheckOption(value));
                };
                ViewOption {
                    value: ViewOptionValue::CheckOption(checked),
                    spelling: super::ReloptionSpelling::new(value)
                        .ok_or(ViewOptionError::CheckOption(value))?,
                }
            }
            name => return Err(ViewOptionError::Unrecognized(name)),
        };
        options[count] = option;
        count += 1;
    }
    Ok((options, count))
}

fn partitioned_options() -> SqlError {
    crate::sql::error_position::with_hint(
        sql_err!(
            sqlstate::WRONG_OBJECT_TYPE,
            "cannot specify storage parameters for a partitioned table"
        ),
        "Specify storage parameters for its leaf partitions instead.",
    )
}

/// `defGetBoolean` of a written option.
fn written_boolean(entry: &WrittenReloption<'_>) -> Result<bool, SqlError> {
    let Some(value) = entry.value else {
        return Ok(true);
    };
    for (word, result) in [
        ("true", true),
        ("false", false),
        ("on", true),
        ("off", false),
        ("1", true),
        ("0", false),
    ] {
        if value.eq_ignore_ascii_case(word) {
            return Ok(result);
        }
    }
    Err(sql_err!(
        sqlstate::SYNTAX_ERROR,
        "{} requires a Boolean value",
        entry.name
    ))
}

/// PostgreSQL's `parse_bool`: a nonempty, case-insensitive prefix of
/// `true`, `false`, `yes` or `no`, at least two letters of `on` or `off`, or
/// `1` or `0`, without surrounding whitespace.
pub(crate) fn parse_reloption_bool(value: &str) -> Option<bool> {
    if value.trim() != value {
        return None;
    }
    crate::sql::eval::parse_bool(value).ok()
}

/// PostgreSQL's `parse_int` for an option without units: `strtol` with base
/// 0 (decimal, `0x` hexadecimal or `0` octal), or a decimal fraction or
/// exponent rounded half to even, surrounded by optional whitespace.
pub(crate) fn parse_int_option(text: &str) -> Option<i32> {
    let bytes = text.as_bytes();
    let mut at = bytes
        .iter()
        .position(|byte| !is_c_space(*byte))
        .unwrap_or(bytes.len());
    let start = at;
    let negative = match bytes.get(at) {
        Some(b'-') => {
            at += 1;
            true
        }
        Some(b'+') => {
            at += 1;
            false
        }
        _ => false,
    };
    let (radix, digits_at) = match (bytes.get(at), bytes.get(at + 1), bytes.get(at + 2)) {
        (Some(b'0'), Some(b'x' | b'X'), Some(digit)) if digit.is_ascii_hexdigit() => (16, at + 2),
        (Some(b'0'), _, _) => (8, at),
        _ => (10, at),
    };
    let mut end = digits_at;
    let mut value: i128 = 0;
    let mut overflow = false;
    while let Some(digit) = bytes
        .get(end)
        .and_then(|byte| char::from(*byte).to_digit(radix))
    {
        value = value * i128::from(radix) + i128::from(digit);
        overflow |= value > i128::from(i64::MAX);
        end += 1;
    }
    let mut rounded = if negative { -value } else { value };
    if matches!(bytes.get(end), Some(b'.' | b'e' | b'E')) || overflow {
        let (parsed, float_end) = strtod(text, start)?;
        if !parsed.is_finite() {
            return None;
        }
        let parsed = parsed.round_ties_even();
        if parsed.abs() > 1e30 {
            return None;
        }
        rounded = parsed as i128;
        end = float_end;
    } else if end == digits_at && radix != 8 {
        return None;
    }
    if !bytes[end..].iter().all(|byte| is_c_space(*byte)) {
        return None;
    }
    i32::try_from(rounded).ok()
}

/// PostgreSQL's `parse_real` for an option without units: `strtod`
/// surrounded by optional whitespace, without NaN or a value out of range.
pub(crate) fn parse_real_option(text: &str) -> Option<f64> {
    let start = text
        .bytes()
        .position(|byte| !is_c_space(byte))
        .unwrap_or(text.len());
    let (value, end) = strtod(text, start)?;
    if value.is_nan() || !text.as_bytes()[end..].iter().all(|byte| is_c_space(*byte)) {
        return None;
    }
    Some(value)
}

const fn is_c_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0B' | b'\x0C')
}

/// C's `strtod` from `start`: the value and the end of the longest prefix it
/// reads; `None` when it reads nothing or the value is out of range
/// (`ERANGE`).
fn strtod(text: &str, start: usize) -> Option<(f64, usize)> {
    let bytes = text.as_bytes();
    let mut at = start;
    let negative = match bytes.get(at) {
        Some(b'-') => {
            at += 1;
            true
        }
        Some(b'+') => {
            at += 1;
            false
        }
        _ => false,
    };
    let sign = if negative { -1.0 } else { 1.0 };
    let rest = &text[at..];
    for (word, value) in [
        ("infinity", f64::INFINITY),
        ("inf", f64::INFINITY),
        ("nan", f64::NAN),
    ] {
        if rest
            .get(..word.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(word))
        {
            return Some((sign * value, at + word.len()));
        }
    }
    if matches!(
        (bytes.get(at), bytes.get(at + 1)),
        (Some(b'0'), Some(b'x' | b'X'))
    ) && let Some((value, end)) = hexadecimal_float(bytes, at + 2)
    {
        return Some((sign * value, end));
    }
    let mut end = at;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    let mut digits = end - at;
    if bytes.get(end) == Some(&b'.') {
        let fraction = end + 1;
        let mut after = fraction;
        while bytes.get(after).is_some_and(u8::is_ascii_digit) {
            after += 1;
        }
        digits += after - fraction;
        if digits != 0 {
            end = after;
        }
    }
    if digits == 0 {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let mut exponent = end + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        if bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
            while bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
                exponent += 1;
            }
            end = exponent;
        }
    }
    let value: f64 = text[at..end].parse().ok()?;
    let mantissa_nonzero = text[at..end]
        .bytes()
        .take_while(|byte| !matches!(byte, b'e' | b'E'))
        .any(|byte| matches!(byte, b'1'..=b'9'));
    // `strtod` reports overflow and underflow as `ERANGE`.
    if value.is_infinite() || (mantissa_nonzero && (value == 0.0 || value.is_subnormal())) {
        return None;
    }
    Some((sign * value, end))
}

/// The hexadecimal digits, fraction and binary exponent after `0x`.
fn hexadecimal_float(bytes: &[u8], start: usize) -> Option<(f64, usize)> {
    let mut end = start;
    let mut value = 0.0f64;
    let mut digits = 0;
    while let Some(digit) = bytes
        .get(end)
        .and_then(|byte| char::from(*byte).to_digit(16))
    {
        value = value * 16.0 + f64::from(digit);
        digits += 1;
        end += 1;
    }
    let mut scale = 0i32;
    if bytes.get(end) == Some(&b'.') {
        let mut after = end + 1;
        while let Some(digit) = bytes
            .get(after)
            .and_then(|byte| char::from(*byte).to_digit(16))
        {
            value = value * 16.0 + f64::from(digit);
            scale -= 4;
            digits += 1;
            after += 1;
        }
        if digits != 0 {
            end = after;
        }
    }
    if digits == 0 {
        return None;
    }
    if matches!(bytes.get(end), Some(b'p' | b'P')) {
        let mut exponent = end + 1;
        let negative = match bytes.get(exponent) {
            Some(b'-') => {
                exponent += 1;
                true
            }
            Some(b'+') => {
                exponent += 1;
                false
            }
            _ => false,
        };
        let digits_at = exponent;
        let mut power = 0i32;
        while let Some(digit) = bytes.get(exponent).filter(|byte| byte.is_ascii_digit()) {
            power = power
                .saturating_mul(10)
                .saturating_add(i32::from(digit - b'0'));
            exponent += 1;
        }
        if exponent != digits_at {
            scale = scale.saturating_add(if negative { -power } else { power });
            end = exponent;
        }
    }
    let value = value * 2f64.powi(scale);
    if value.is_infinite() || value.is_subnormal() {
        return None;
    }
    Some((value, end))
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    #[test]
    fn index_options_round_trip_as_written_and_reject_impossible_images() {
        let options = IndexStorageOptions::written(
            crate::sql::ast::IndexAccessMethod::Btree,
            &[("deduplicate_items", "of"), ("fillfactor", "  50 ")],
        );
        let mut image = [0u8; 64];
        let mut len = 0;
        assert!(options.encode(|bytes| {
            image[len..len + bytes.len()].copy_from_slice(bytes);
            len += bytes.len();
            true
        }));
        assert_eq!(len, options.encoded_len());
        assert_eq!(
            IndexStorageOptions::decode(&image[..len]),
            Some((options, len))
        );
        let listed = options.listed();
        assert_eq!((listed[0].written(), listed[1].written()), ("of", "  50 "));
        // A truncated image, an unknown option and a repeated one.
        assert!(IndexStorageOptions::decode(&image[..len - 1]).is_none());
        let mut unknown = image;
        unknown[1] = 0xff;
        assert!(IndexStorageOptions::decode(&unknown[..len]).is_none());
        let mut repeated = image;
        let second = 1 + 2 + usize::from(image[2]);
        repeated[second] = image[1];
        assert!(IndexStorageOptions::decode(&repeated[..len]).is_none());
    }

    fn written<'a>(
        namespace: Option<&'a str>,
        name: &'a str,
        value: &'a str,
    ) -> WrittenReloption<'a> {
        WrittenReloption {
            namespace,
            name,
            value: Some(value),
        }
    }

    fn message(error: SqlError) -> String {
        let text = error.message.as_str();
        text.lines().next().unwrap_or(text).to_owned()
    }

    #[test]
    fn values_are_kept_as_written_and_checked_as_postgresql_does() {
        let options = TableStorageOptions::created(
            &[
                written(None, "fillfactor", "070"),
                written(None, "autovacuum_vacuum_scale_factor", " 0.5 "),
                written(None, "vacuum_index_cleanup", "YES"),
                written(Some("toast"), "autovacuum_enabled", "off"),
            ],
            false,
            true,
        )
        .unwrap();
        let mut listed = Vec::new();
        options.for_each_reloption(false, |entry| listed.push(entry.to_string()));
        assert_eq!(
            listed,
            [
                "fillfactor=070",
                "autovacuum_vacuum_scale_factor= 0.5 ",
                "vacuum_index_cleanup=YES"
            ]
        );
        assert_eq!(options.fillfactor(), Some(56));
        let mut toast = Vec::new();
        options.for_each_reloption(true, |entry| toast.push(entry.to_string()));
        assert_eq!(toast, ["autovacuum_enabled=off"]);
        let (decoded, used) = {
            let mut image = Vec::new();
            assert!(options.encode(|bytes| {
                image.extend_from_slice(bytes);
                true
            }));
            assert_eq!(image.len(), options.encoded_len());
            TableStorageOptions::decode(&image).unwrap()
        };
        assert_eq!(decoded, options);
        assert_eq!(used, options.encoded_len());
    }

    #[test]
    fn errors_follow_postgresql_order() {
        let error = |list: &[WrittenReloption<'_>]| {
            message(TableStorageOptions::created(list, false, false).unwrap_err())
        };
        assert_eq!(
            error(&[
                written(None, "nosuch", "1"),
                written(Some("foo"), "bar", "1")
            ]),
            "unrecognized parameter namespace \"foo\""
        );
        assert_eq!(
            error(&[
                written(Some("toast"), "nosuch", "1"),
                written(None, "fillfactor", "5")
            ]),
            "value 5 out of bounds for option \"fillfactor\""
        );
        assert_eq!(
            error(&[written(Some("toast"), "fillfactor", "50")]),
            "unrecognized parameter \"fillfactor\""
        );
        assert_eq!(
            error(&[written(None, "fillfactor", "080")]),
            "invalid value for integer option \"fillfactor\": 080"
        );
        assert_eq!(
            error(&[
                written(None, "fillfactor", "50"),
                written(None, "fillfactor", "60")
            ]),
            "parameter \"fillfactor\" specified more than once"
        );
        assert_eq!(
            error(&[written(None, "oids", "true")]),
            "tables declared WITH OIDS are not supported"
        );
        assert_eq!(
            error(&[written(None, "autovacuum_vacuum_scale_factor", "1e-400")]),
            "invalid value for floating point option \"autovacuum_vacuum_scale_factor\": 1e-400"
        );
        assert_eq!(
            error(&[written(None, "autovacuum_enabled", " on")]),
            "invalid value for boolean option \"autovacuum_enabled\":  on"
        );
        assert!(
            TableStorageOptions::created(&[written(None, "oids", "off")], false, false).is_ok()
        );
        assert_eq!(
            message(
                TableStorageOptions::created(&[written(None, "fillfactor", "50")], true, false)
                    .unwrap_err()
            ),
            "cannot specify storage parameters for a partitioned table"
        );
    }

    #[test]
    fn set_moves_options_to_the_end_and_reset_removes_them() {
        let options = TableStorageOptions::created(
            &[
                written(None, "fillfactor", "70"),
                written(None, "parallel_workers", "3"),
                written(None, "autovacuum_enabled", "off"),
            ],
            false,
            false,
        )
        .unwrap();
        let options = options
            .set(
                &[
                    written(None, "fillfactor", "80"),
                    written(Some("toast"), "bogus", "1"),
                ],
                false,
                false,
            )
            .unwrap();
        let mut listed = Vec::new();
        options.for_each_reloption(false, |entry| listed.push(entry.to_string()));
        assert_eq!(
            listed,
            [
                "parallel_workers=3",
                "autovacuum_enabled=off",
                "fillfactor=80"
            ]
        );
        let options = options
            .reset(&[WrittenReloption {
                namespace: None,
                name: "parallel_workers",
                value: None,
            }])
            .unwrap();
        assert_eq!(options.listed(false).count(), 2);
        assert_eq!(
            message(
                options
                    .reset(&[written(None, "fillfactor", "1")])
                    .unwrap_err()
            ),
            "RESET must not include values for parameters"
        );
    }

    #[test]
    fn numbers_parse_as_c_does() {
        assert_eq!(parse_int_option("0x20"), Some(32));
        assert_eq!(parse_int_option(" 50 "), Some(50));
        assert_eq!(parse_int_option("50.5"), Some(50));
        assert_eq!(parse_int_option("080"), None);
        assert_eq!(parse_int_option("3000000000"), None);
        assert_eq!(parse_real_option("0x1p2"), Some(4.0));
        assert_eq!(parse_real_option("inf"), Some(f64::INFINITY));
        assert_eq!(parse_real_option(".5e3"), Some(500.0));
        assert_eq!(parse_real_option("nan"), None);
        assert_eq!(parse_real_option("1e400"), None);
        assert_eq!(parse_real_option("x"), None);
        assert_eq!(parse_reloption_bool("of"), Some(false));
        assert_eq!(parse_reloption_bool("o"), None);
    }
}
