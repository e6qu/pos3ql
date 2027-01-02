//! Arena-allocated AST. Every node is `Copy`; child links are arena
//! references, so an entire statement tree lives exactly as long as the
//! per-statement arena and costs nothing to drop.

use crate::sql::types::ColType;
use crate::util::StackStr;

mod expression_copy;
pub(crate) use expression_copy::{duplicate_expression, rewrite_expression, rewrite_expressions};

/// A normalized PostgreSQL configuration parameter identity.  Configuration
/// parameters are not SQL objects: they may be dotted and their spelling is
/// case-insensitive, so keeping them separate prevents object ACL code from
/// accepting an invalid target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParameterName(StackStr<63>);

impl ParameterName {
    pub const EMPTY: Self = Self(StackStr::new());

    pub fn parse(value: &str) -> Option<Self> {
        if value.is_empty()
            || value.len() > 63
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        {
            return None;
        }
        use core::fmt::Write;
        let mut normalized = StackStr::new();
        for byte in value.bytes() {
            let _ = normalized.write_char((byte as char).to_ascii_lowercase());
        }
        Some(Self(normalized))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub const fn is_empty(self) -> bool {
        self.0.len() == 0
    }
}

/// A PostgreSQL two-phase transaction identifier. PostgreSQL requires a
/// quoted value shorter than 200 bytes; constructing the closed value at the
/// parse boundary keeps overlong or truncated identifiers out of execution,
/// catalogs, and durability records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparedTransactionId(StackStr<199>);

impl PreparedTransactionId {
    pub const EMPTY: Self = Self(StackStr::new());

    pub fn parse(value: &str) -> Option<Self> {
        if value.as_bytes().contains(&0) {
            return None;
        }
        let value = StackStr::from_str(value);
        (!value.is_truncated()).then_some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// A possibly schema-qualified relation name, as written. `schema: None`
/// means the statement spelled a bare name that resolves through the session
/// search path; carrying the pair everywhere makes losing a qualifier
/// impossible by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualName<'a> {
    pub schema: Option<&'a str>,
    pub name: &'a str,
}

/// A syntactically valid collation reference. Catalog lookup happens at the
/// statement's transaction-visible binding boundary, never in the lexer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedCollation<'a> {
    Builtin(Collation),
    Named(&'a QualName<'a>),
}

impl ParsedCollation<'_> {
    pub const DEFAULT: Self = Self::Builtin(Collation::Default);

    pub const fn builtin(self) -> Option<Collation> {
        match self {
            Self::Builtin(collation) => Some(collation),
            Self::Named(_) => None,
        }
    }
}

/// The privilege identity used while expanding a view body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewSecurity {
    Definer,
    Invoker,
}

/// The view option keeps an explicit `false` distinct from the PostgreSQL
/// default, because `pg_class.reloptions` exposes that distinction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewSecurityBarrier {
    Default,
    Enabled,
    Disabled,
}

impl ViewSecurityBarrier {
    pub const fn from_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

/// PostgreSQL's three view options.  Parsing them as a closed state keeps a
/// later executor from treating a misspelled option as inert catalog text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewOptionValue {
    CheckOption(ViewCheckOption),
    SecurityBarrier(bool),
    SecurityInvoker(bool),
}

/// A view option with its value as written, which `reloptions` lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewOption {
    pub value: ViewOptionValue,
    pub spelling: crate::storage::ReloptionSpelling,
}

impl ViewOption {
    pub const fn name(self) -> ViewOptionName {
        match self.value {
            ViewOptionValue::CheckOption(_) => ViewOptionName::CheckOption,
            ViewOptionValue::SecurityBarrier(_) => ViewOptionName::SecurityBarrier,
            ViewOptionValue::SecurityInvoker(_) => ViewOptionName::SecurityInvoker,
        }
    }
}

/// One option name accepted by `ALTER VIEW ... RESET (...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewOptionName {
    CheckOption,
    SecurityBarrier,
    SecurityInvoker,
}

/// `check_option` is neither a boolean nor an arbitrary string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewCheckOption {
    Local,
    Cascaded,
}

/// One `ALTER VIEW` action.  Options and exposed-column operations remain
/// separate from stored-query replacement, preserving PostgreSQL's object
/// identity and dependency semantics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlterViewAction<'a> {
    SetDefault {
        column: &'a str,
        expression: &'a str,
    },
    DropDefault {
        column: &'a str,
    },
    RenameColumn {
        from: &'a str,
        to: &'a str,
    },
    RenameTo(&'a str),
    SetSchema(&'a str),
    SetOptions(&'a [ViewOption]),
    ResetOptions(&'a [ViewOptionName]),
    /// `ALTER TABLE` subcommands; execution rejects those PostgreSQL does
    /// not perform on a view.
    TableActions(&'a [AlterAction<'a>]),
}

/// `ALTER MATERIALIZED VIEW` deliberately exposes only operations whose
/// backing-relation effects have one durable implementation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlterMaterializedViewAction<'a> {
    RenameTo(&'a str),
    SetSchema(&'a str),
    /// The table-like metadata actions PostgreSQL permits on a materialized
    /// view. They are already typed `ALTER TABLE` states, so the backing
    /// relation cannot acquire an unparsed second definition.
    TableActions(&'a [AlterAction<'a>]),
}

/// One explicitly named relation in a publication.  An empty `columns` slice
/// means the PostgreSQL default: publish every column.  Keeping the selected
/// names beside their relation prevents later execution from losing a column
/// list while resolving a batch of targets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PublicationTarget<'a> {
    pub relation: QualName<'a>,
    /// PostgreSQL distinguishes an explicit table member from its ordinary
    /// inheritance descendants. Partitions remain implicit publication
    /// members as required by the replication protocol.
    pub descendants: PublicationDescendants,
    pub columns: &'a [&'a str],
    pub filter: Option<&'a Expr<'a>>,
    pub filter_text: Option<&'a str>,
}

/// The table-selection contract written by `[ ONLY ] table_name [ * ]`.
/// `Include` is PostgreSQL's default and `*` spelling; it is not inferred
/// after parsing so catalog, WAL, and checkpoint state retain it exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationDescendants {
    Only,
    Include,
}

/// The selected comparison algorithm and database-local object lifetime.
/// Its private encoding cannot be confused with a reusable catalog slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogCollation {
    creation: [u8; 3],
    algorithm: CollationAlgorithm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum CollationAlgorithm {
    Bytewise,
    DatabaseLocale,
    UnicodeCaseMapping,
}

impl CatalogCollation {
    pub(crate) const fn from_creation(
        created_at: u64,
        database_locale: bool,
        unicode_case: bool,
    ) -> Option<Self> {
        if created_at == 0 || created_at > crate::storage::MAX_CATALOG_CREATION {
            return None;
        }
        let algorithm = match (database_locale, unicode_case) {
            (false, false) => CollationAlgorithm::Bytewise,
            (true, false) => CollationAlgorithm::DatabaseLocale,
            (false, true) => CollationAlgorithm::UnicodeCaseMapping,
            (true, true) => return None,
        };
        let bytes = (created_at as u32).to_le_bytes();
        Some(Self {
            creation: [bytes[0], bytes[1], bytes[2]],
            algorithm,
        })
    }

    pub(crate) const fn created_at(self) -> u64 {
        u32::from_le_bytes([self.creation[0], self.creation[1], self.creation[2], 0]) as u64
    }
    pub(crate) const fn database_locale(self) -> bool {
        matches!(self.algorithm, CollationAlgorithm::DatabaseLocale)
    }
    pub(crate) const fn unicode_case(self) -> bool {
        matches!(self.algorithm, CollationAlgorithm::UnicodeCaseMapping)
    }
    pub(crate) const fn oid(self) -> i32 {
        crate::storage::OidBand::Collation.oid(self.created_at())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collation {
    None,
    Default,
    C,
    Posix,
    UcsBasic,
    PgUnicodeFast,
    /// An immutable comparison choice, independent of name and physical slot.
    Catalog(CatalogCollation),
}

// The algorithm's unused tags also encode built-ins, avoiding a second tag
// and alignment padding in every copied column and execution schema.
const _: [(); 4] = [(); core::mem::size_of::<Collation>()];
const _: [(); 1] = [(); core::mem::align_of::<Collation>()];

impl Collation {
    /// Every built-in catalog collation. `None` is an attribute state, not a
    /// catalog object, so it deliberately cannot appear in this list.
    pub const BUILTIN: [Self; 5] = [
        Self::Default,
        Self::C,
        Self::Posix,
        Self::UcsBasic,
        Self::PgUnicodeFast,
    ];

    pub const fn oid(self) -> i32 {
        match self {
            Self::None => 0,
            Self::Default => 100,
            Self::C => 950,
            Self::Posix => 951,
            Self::UcsBasic => 962,
            Self::PgUnicodeFast => 6411,
            Self::Catalog(selected) => selected.oid(),
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Default => "default",
            Self::C => "C",
            Self::Posix => "POSIX",
            Self::UcsBasic => "ucs_basic",
            Self::PgUnicodeFast => "pg_unicode_fast",
            Self::Catalog(_) => "<catalog collation>",
        }
    }

    pub const fn provider(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Default => "d",
            Self::C | Self::Posix => "c",
            Self::UcsBasic | Self::PgUnicodeFast => "b",
            Self::Catalog(_) => "",
        }
    }

    pub const fn encoding(self) -> i32 {
        match self {
            Self::UcsBasic | Self::PgUnicodeFast => 6,
            Self::None | Self::Default | Self::C | Self::Posix => -1,
            Self::Catalog(_) => -1,
        }
    }

    pub const fn libc_locale(self) -> &'static str {
        match self {
            Self::C => "C",
            Self::Posix => "POSIX",
            Self::None | Self::Default | Self::UcsBasic | Self::PgUnicodeFast => "",
            Self::Catalog(_) => "",
        }
    }

    pub const fn code(self) -> u32 {
        match self {
            Self::Default => 0,
            Self::C => 1,
            Self::Posix => 2,
            Self::UcsBasic => 3,
            Self::None => 4,
            Self::Catalog(selected) => {
                0x8000_0000
                    | (selected.created_at() as u32) << 2
                    | (selected.unicode_case() as u32) << 1
                    | selected.database_locale() as u32
            }
            Self::PgUnicodeFast => 133,
        }
    }

    pub const fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Default),
            1 => Some(Self::C),
            2 => Some(Self::Posix),
            3 => Some(Self::UcsBasic),
            4 => Some(Self::None),
            133 => Some(Self::PgUnicodeFast),
            _ if code & 0x8000_0000 != 0 => {
                match CatalogCollation::from_creation(
                    ((code & 0x7fff_ffff) >> 2) as u64,
                    code & 1 != 0,
                    code & 2 != 0,
                ) {
                    Some(selected) => Some(Self::Catalog(selected)),
                    None => None,
                }
            }
            _ => None,
        }
    }
}

/// A role specification accepted by `CREATE SCHEMA AUTHORIZATION`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaAuthorization<'a> {
    Name(&'a str),
    CurrentRole,
    CurrentUser,
    SessionUser,
}

/// A `CREATE SCHEMA` name is either written explicitly or derived from the
/// resolved authorization role at execution time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaName<'a> {
    Explicit(&'a str),
    Authorization,
}

/// A statement PostgreSQL permits inside CREATE SCHEMA. Keeping this distinct
/// from [`Stmt`] makes the parser's grammar guarantee available to execution.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CreateSchemaElement<'a> {
    Table(CreateTable<'a>),
    View {
        name: QualName<'a>,
        persistence: RelationPersistence,
        columns: &'a [&'a str],
        or_replace: bool,
        security: ViewSecurity,
        security_barrier: ViewSecurityBarrier,
        check_option: Option<ViewCheckOption>,
        /// The written options in `reloptions` order, with a trailing
        /// `WITH CHECK OPTION` clause last.
        option_order: crate::storage::ViewOptionOrder,
        sql: &'a str,
    },
    Index {
        name: Option<&'a str>,
        table: QualName<'a>,
        build: IndexBuildMode,
        scope: IndexTargetScope,
        if_not_exists: bool,
        method: IndexAccessMethod,
        columns: &'a [IndexColumn<'a>],
        include_columns: &'a [&'a str],
        nulls_not_distinct: bool,
        predicate: Option<&'a Expr<'a>>,
        predicate_text: Option<&'a str>,
        /// The written `WITH (...)` list, checked when the statement runs.
        options: &'a [WrittenReloption<'a>],
        tablespace: Option<&'a str>,
        unique: bool,
    },
    Sequence {
        name: QualName<'a>,
        if_not_exists: bool,
        options: SeqOptions<'a>,
    },
    Trigger(CreateTrigger<'a>),
    Grant {
        privileges: &'a [PrivilegeSpec<'a>],
        target: PrivilegeTarget<'a>,
        grantees: &'a [&'a str],
        grant_option: bool,
        grantor: Option<&'a str>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaintenanceTarget<'a> {
    pub table: QualName<'a>,
    pub columns: &'a [&'a str],
    pub inheritance: RelationInheritance,
}

/// The VACUUM options that change what it does. The others PostgreSQL
/// accepts are checked as it checks them and select nothing this engine has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacuumOptions {
    pub full: bool,
    pub analyze: bool,
    /// Skip a relation whose lock is not immediately available.
    pub skip_locked: bool,
    /// Vacuum the tables themselves (`PROCESS_MAIN`), not only analyze them.
    pub process_main: bool,
    pub index_cleanup: IndexCleanup,
    /// Update only the database-wide statistics, vacuuming no table.
    pub only_database_stats: bool,
    /// `VERBOSE`: report each relation as it is processed.
    pub verbose: bool,
    /// `FREEZE` or `DISABLE_PAGE_SKIPPING`: the vacuum is aggressive.
    pub aggressive: bool,
    /// `PROCESS_TOAST`: vacuum each table's TOAST table too.
    pub process_toast: bool,
}

impl VacuumOptions {
    pub const DEFAULT: Self = Self {
        full: false,
        analyze: false,
        skip_locked: false,
        process_main: true,
        index_cleanup: IndexCleanup::Auto,
        only_database_stats: false,
        verbose: false,
        aggressive: false,
        process_toast: true,
    };
}

/// VACUUM's `INDEX_CLEANUP`: whether it removes dead rows' index entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexCleanup {
    /// Unless the dead rows leave entries on fewer than 2% of the pages.
    Auto,
    On,
    Off,
}

/// The ANALYZE options that change what it does. `BUFFER_USAGE_LIMIT` is
/// checked but sizes only PostgreSQL's shared-buffer ring, which this engine
/// does not have; `VERBOSE` is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalyzeOptions {
    /// Skip a relation whose lock is not immediately available.
    pub skip_locked: bool,
    /// `VERBOSE`: report each relation as it is analyzed.
    pub verbose: bool,
}

/// EXPLAIN's output representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainFormat {
    Text,
    Json,
    Xml,
    Yaml,
}

/// Whether EXPLAIN ANALYZE measures result serialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainSerialize {
    None,
    Text,
    Binary,
}

/// Whether EXPLAIN plans against the bound values supplied by the caller or
/// the declared parameter shape of a prepared query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainPlanMode {
    Custom,
    Generic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionIsolation {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl TransactionIsolation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadUncommitted => "read uncommitted",
            Self::ReadCommitted => "read committed",
            Self::RepeatableRead => "repeatable read",
            Self::Serializable => "serializable",
        }
    }
}

/// The spelling that opened a transaction block; PostgreSQL reports it as the
/// command tag and in SQL-function errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionStart {
    Begin,
    StartTransaction,
}

impl TransactionStart {
    pub const fn command_name(self) -> &'static str {
        match self {
            Self::Begin => "BEGIN",
            Self::StartTransaction => "START TRANSACTION",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionOption {
    Isolation(TransactionIsolation),
    ReadOnly(bool),
    Deferrable(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionTarget {
    Current,
    SessionDefaults { local: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingSyntax {
    DecodedValue,
    /// Several comma-separated items, joined with `", "`, for a parameter
    /// that accepts a list only once PL/pgSQL has loaded.
    DecodedList,
    Default,
    FromCurrent,
    TimeZone,
    TimeZoneInterval(i32),
}

/// PostgreSQL EXPLAIN options. Keeping the complete option state in the AST
/// prevents accepted syntax from being forgotten between parse and execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExplainOptions {
    pub analyze: bool,
    pub verbose: bool,
    pub costs: bool,
    pub settings: bool,
    pub buffers: bool,
    pub wal: bool,
    pub timing: bool,
    pub summary: bool,
    pub memory: bool,
    pub plan_mode: ExplainPlanMode,
    pub serialize: ExplainSerialize,
    pub format: ExplainFormat,
}

impl ExplainOptions {
    pub const DEFAULT: Self = Self {
        analyze: false,
        verbose: false,
        costs: true,
        settings: false,
        buffers: false,
        wal: false,
        timing: true,
        summary: false,
        memory: false,
        plan_mode: ExplainPlanMode::Custom,
        serialize: ExplainSerialize::None,
        format: ExplainFormat::Text,
    };
}

impl<'a> QualName<'a> {
    pub fn bare(name: &'a str) -> Self {
        QualName { schema: None, name }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stmt<'a> {
    Select(Select<'a>),
    /// EXPLAIN [(options)] statement. The referenced statement is arena-owned
    /// so the recursive AST remains finite and allocation-free at execution.
    Explain {
        options: ExplainOptions,
        statement: &'a Stmt<'a>,
    },
    /// A `WITH` clause whose main statement modifies data. Query main
    /// statements carry their CTEs directly on [`Select`] / [`SetQuery`];
    /// keeping DML in this wrapper avoids four duplicate `with` fields and
    /// makes it impossible for execution to accept and then lose the clause.
    With {
        ctes: &'a [Cte<'a>],
        statement: &'a Stmt<'a>,
    },
    CreateTable(CreateTable<'a>),
    Insert(Insert<'a>),
    Update(Update<'a>),
    Delete(Delete<'a>),
    Merge(Merge<'a>),
    Begin(&'a [TransactionOption], TransactionStart),
    Commit,
    Rollback,
    PrepareTransaction(PreparedTransactionId),
    CommitPrepared(PreparedTransactionId),
    RollbackPrepared(PreparedTransactionId),
    /// SAVEPOINT name.
    Savepoint(&'a str),
    /// RELEASE [SAVEPOINT] name.
    ReleaseSavepoint(&'a str),
    /// ROLLBACK TO [SAVEPOINT] name.
    RollbackToSavepoint(&'a str),
    /// Change the transaction-local timing of one or more deferrable
    /// constraints. Names remain structured so search-path resolution happens
    /// once against catalog identities at execution.
    SetConstraints {
        targets: ConstraintTargets<'a>,
        mode: ConstraintMode,
    },
    /// LOCK [TABLE] relation [, ...] [IN lockmode MODE] [NOWAIT].
    LockTable {
        tables: &'a [QualName<'a>],
        mode: TableLockMode,
        nowait: bool,
    },
    DropTable(DropTable<'a>),
    /// TRUNCATE [TABLE] name [, ...] [RESTART IDENTITY | CONTINUE IDENTITY]
    /// [CASCADE | RESTRICT].
    Truncate {
        tables: &'a [QualName<'a>],
        restart_identity: bool,
        cascade: bool,
    },
    /// CREATE [OR REPLACE] VIEW name AS <select>. `sql` is the raw SELECT text,
    /// stored and re-expanded as a derived table at query time.
    CreateView {
        name: QualName<'a>,
        persistence: RelationPersistence,
        /// Output names are part of the view's durable relation identity, not
        /// aliases discarded after parsing the SELECT body.
        columns: &'a [&'a str],
        or_replace: bool,
        security: ViewSecurity,
        security_barrier: ViewSecurityBarrier,
        check_option: Option<ViewCheckOption>,
        /// The written options in `reloptions` order, with a trailing
        /// `WITH CHECK OPTION` clause last.
        option_order: crate::storage::ViewOptionOrder,
        sql: &'a str,
    },
    /// `ALTER VIEW` retains a closed action rather than sharing the broader
    /// table-action grammar, whose accepted states are deliberately different.
    AlterView {
        name: QualName<'a>,
        if_exists: bool,
        action: AlterViewAction<'a>,
    },
    AlterMaterializedView {
        name: QualName<'a>,
        if_exists: bool,
        action: AlterMaterializedViewAction<'a>,
    },
    /// A rewrite rule is parsed into its closed event/mode states and complete
    /// action statements. Source slices are retained for durable catalog text.
    CreateRule(CreateRule<'a>),
    AlterRule {
        name: &'a str,
        table: QualName<'a>,
        new_name: &'a str,
    },
    DropRule(DropRule<'a>),
    /// A SQL routine retains its parsed invocation contract and body spelling.
    /// The executor resolves every type before the definition reaches storage.
    CreateRoutine(CreateRoutine<'a>),
    /// A user-defined aggregate keeps its invocation shape separate from its
    /// support-function contract. Ordered-set direct arguments are therefore
    /// never accidentally fed to the transition function.
    CreateAggregate(CreateAggregate<'a>),
    CreateCast(CreateCast<'a>),
    DropCast(DropCast<'a>),
    CreateTransform(CreateTransform<'a>),
    DropTransform(DropTransform<'a>),
    CreateOperator(CreateOperator<'a>),
    AlterOperator {
        identity: OperatorIdentity<'a>,
        action: AlterOperatorAction<'a>,
    },
    DropOperator {
        identities: &'a [OperatorIdentity<'a>],
        if_exists: bool,
        cascade: bool,
    },
    CreateOperatorFamily {
        name: QualName<'a>,
        method: IndexAccessMethod,
    },
    AlterOperatorFamily {
        name: QualName<'a>,
        method: IndexAccessMethod,
        action: AlterOperatorFamilyAction<'a>,
    },
    DropOperatorFamily {
        names: &'a [QualName<'a>],
        method: IndexAccessMethod,
        if_exists: bool,
        cascade: bool,
    },
    CreateOperatorClass(CreateOperatorClass<'a>),
    AlterOperatorClass {
        name: QualName<'a>,
        method: IndexAccessMethod,
        action: AlterOperatorClassAction<'a>,
    },
    DropOperatorClass {
        names: &'a [QualName<'a>],
        method: IndexAccessMethod,
        if_exists: bool,
        cascade: bool,
    },
    /// `CALL procedure(args)`: unlike a scalar expression call, this can run a
    /// complete SQL statement body and therefore has its own statement node.
    Call {
        name: QualName<'a>,
        arguments: &'a [&'a Expr<'a>],
        argument_names: &'a [Option<&'a str>],
        variadic: bool,
    },
    /// An anonymous PL/pgSQL block. Unsupported languages are rejected before
    /// this node is constructed.
    Do {
        body: &'a str,
    },
    CreateLanguage(CreateLanguage<'a>),
    AlterLanguage {
        name: &'a str,
        action: AlterLanguageAction<'a>,
    },
    DropLanguage {
        names: &'a [&'a str],
        if_exists: bool,
        cascade: bool,
    },
    DropFunction {
        functions: &'a [RoutineIdentity<'a>],
        if_exists: bool,
        cascade: bool,
    },
    DropProcedure {
        procedures: &'a [RoutineIdentity<'a>],
        if_exists: bool,
        cascade: bool,
    },
    DropRoutine {
        routines: &'a [RoutineIdentity<'a>],
        if_exists: bool,
        cascade: bool,
    },
    DropAggregate {
        aggregates: &'a [AggregateIdentity<'a>],
        if_exists: bool,
        cascade: bool,
    },
    /// The shared routine forms retain the written target kind; that makes a
    /// function/procedure mismatch an explicit error rather than a name-only
    /// lookup.
    AlterRoutine {
        kind: RoutineTargetKind,
        routine: RoutineIdentity<'a>,
        actions: &'a [AlterRoutineAction<'a>],
    },
    AlterAggregate {
        aggregate: AggregateIdentity<'a>,
        action: AlterRoutineAction<'a>,
    },
    CreateExtension {
        name: &'a str,
        if_not_exists: bool,
        schema: Option<&'a str>,
        version: Option<&'a str>,
        cascade: bool,
    },
    AlterExtension {
        name: &'a str,
        action: AlterExtensionAction<'a>,
    },
    AlterMaterializedViewExtensionDependency {
        name: QualName<'a>,
        extension: &'a str,
        enabled: bool,
    },
    DropExtension {
        names: &'a [&'a str],
        if_exists: bool,
        cascade: bool,
    },
    /// DROP VIEW [IF EXISTS] name.
    DropView {
        names: &'a [QualName<'a>],
        if_exists: bool,
        cascade: bool,
    },
    CreateCollation(CreateCollation<'a>),
    AlterCollation {
        name: QualName<'a>,
        action: AlterCollationAction<'a>,
    },
    DropCollation {
        name: QualName<'a>,
        if_exists: bool,
        cascade: bool,
    },
    CreateConversion(CreateConversion<'a>),
    AlterConversion {
        name: QualName<'a>,
        action: AlterConversionAction<'a>,
    },
    DropConversion {
        name: QualName<'a>,
        if_exists: bool,
        cascade: bool,
    },
    CreateForeignDataWrapper(CreateForeignDataWrapper<'a>),
    AlterForeignDataWrapper {
        name: &'a str,
        action: AlterForeignDataWrapperAction<'a>,
    },
    DropForeignDataWrapper {
        names: &'a [&'a str],
        if_exists: bool,
        cascade: bool,
    },
    CreateForeignServer(CreateForeignServer<'a>),
    AlterForeignServer {
        name: &'a str,
        action: AlterForeignServerAction<'a>,
    },
    DropForeignServer {
        names: &'a [&'a str],
        if_exists: bool,
        cascade: bool,
    },
    CreateUserMapping(CreateUserMapping<'a>),
    AlterUserMapping(AlterUserMapping<'a>),
    DropUserMapping(DropUserMapping<'a>),
    CreateForeignTable(CreateForeignTable<'a>),
    AlterForeignTable(AlterTable<'a>),
    DropForeignTable(DropTable<'a>),
    ImportForeignSchema(ImportForeignSchema<'a>),
    CreateTextSearchParser(CreateTextSearchParser<'a>),
    CreateTextSearchTemplate(CreateTextSearchTemplate<'a>),
    CreateTextSearchDictionary(CreateTextSearchDictionary<'a>),
    CreateTextSearchConfiguration(CreateTextSearchConfiguration<'a>),
    AlterTextSearch {
        kind: TextSearchObjectKind,
        name: QualName<'a>,
        action: AlterTextSearchAction<'a>,
    },
    DropTextSearch {
        kind: TextSearchObjectKind,
        names: &'a [QualName<'a>],
        if_exists: bool,
        cascade: bool,
    },
    /// CREATE PUBLICATION name FOR { ALL TABLES | TABLE table [(column [, ...])] [, ...] }
    /// [WITH (publish = 'insert, update, delete, truncate')].
    CreatePublication {
        name: &'a str,
        all_tables: bool,
        tables: &'a [PublicationTarget<'a>],
        schemas: &'a [&'a str],
        publish: PublicationOperations,
        publish_via_partition_root: bool,
        publish_generated_columns: PublishGeneratedColumns,
    },
    /// ALTER PUBLICATION name SET (publish = ...) or change its explicit
    /// relation membership.
    AlterPublication {
        name: &'a str,
        action: AlterPublicationAction<'a>,
    },
    /// DROP PUBLICATION [IF EXISTS] name [, ...].
    DropPublication {
        names: &'a [&'a str],
        if_exists: bool,
    },
    /// CREATE SUBSCRIPTION name CONNECTION 'conninfo' PUBLICATION name [, ...].
    /// Option states are carried explicitly so execution cannot conflate a
    /// PostgreSQL default with an option the client supplied.
    CreateSubscription {
        name: &'a str,
        connection: &'a str,
        publications: &'a [&'a str],
        options: SubscriptionOptions<'a>,
    },
    /// ALTER SUBSCRIPTION lifecycle operation.
    AlterSubscription {
        name: &'a str,
        action: AlterSubscriptionAction<'a>,
    },
    /// DROP SUBSCRIPTION [IF EXISTS] name [CASCADE | RESTRICT].
    DropSubscription {
        name: &'a str,
        if_exists: bool,
    },
    /// A row trigger definition.  Its timing, event set, target relation and
    /// function identity are separate typed fields so execution cannot
    /// reinterpret a trigger as a different DML event.
    CreateTrigger(CreateTrigger<'a>),
    CreateEventTrigger(CreateEventTrigger<'a>),
    AlterEventTrigger {
        name: &'a str,
        action: AlterEventTriggerAction<'a>,
    },
    DropEventTrigger {
        name: &'a str,
        if_exists: bool,
        cascade: bool,
    },
    /// ALTER TRIGGER has only identity/enabled-state operations; the typed
    /// action keeps those distinct from a definition replacement.
    AlterTrigger {
        trigger: TriggerIdentity<'a>,
        action: AlterTriggerAction<'a>,
    },
    /// DROP TRIGGER [IF EXISTS] name ON table.
    DropTrigger {
        trigger: TriggerIdentity<'a>,
        if_exists: bool,
        cascade: bool,
    },
    /// A row-security policy whose command-specific expression shape was
    /// validated while parsing. In particular, INSERT cannot carry USING and
    /// SELECT/DELETE cannot carry WITH CHECK.
    CreatePolicy(CreatePolicy<'a>),
    AlterPolicy(AlterPolicy<'a>),
    DropPolicy {
        policy: PolicyIdentity<'a>,
        if_exists: bool,
        cascade: bool,
    },
    /// A named extended-statistics definition. The key shape distinguishes
    /// PostgreSQL's one-expression form from multivariate statistics before
    /// execution can observe an invalid kind/key combination.
    CreateStatistics(CreateStatistics<'a>),
    AlterStatistics {
        name: QualName<'a>,
        action: AlterStatisticsAction<'a>,
    },
    DropStatistics {
        names: &'a [QualName<'a>],
        if_exists: bool,
        cascade: bool,
    },
    /// Table-producing DDL retains its written command kind because PostgreSQL
    /// exposes distinct event-trigger tags for SELECT INTO and CREATE TABLE AS.
    CreateTableAs {
        name: QualName<'a>,
        columns: &'a [&'a str],
        /// The query's text; empty when `execute` names the query.
        sql: &'a str,
        /// `AS EXECUTE name [(arguments)]`: the prepared statement whose
        /// query fills the table.
        execute: Option<TableAsExecute<'a>>,
        with_data: bool,
        if_not_exists: bool,
        kind: CreateTableAsKind,
        options: TableAsOptions<'a>,
        persistence: RelationPersistence,
    },
    /// REFRESH MATERIALIZED VIEW name — re-run the stored query, replacing rows.
    RefreshMaterializedView {
        name: QualName<'a>,
    },
    /// DROP MATERIALIZED VIEW [IF EXISTS] name.
    DropMaterializedView {
        names: &'a [QualName<'a>],
        if_exists: bool,
        cascade: bool,
    },
    /// CREATE SEQUENCE [IF NOT EXISTS] name [options].
    CreateSequence {
        name: QualName<'a>,
        if_not_exists: bool,
        options: SeqOptions<'a>,
        persistence: RelationPersistence,
    },
    /// ALTER SEQUENCE has exactly one typed action.  A rename cannot carry
    /// parameter options or a schema move into execution.
    AlterSequence {
        name: QualName<'a>,
        if_exists: bool,
        action: AlterSequenceAction<'a>,
    },
    /// DROP SEQUENCE [IF EXISTS] name [, ...].
    DropSequence {
        names: &'a [QualName<'a>],
        if_exists: bool,
        cascade: bool,
    },
    /// CREATE DOMAIN name [AS] basetype [ constraint ... ].
    CreateDomain(CreateDomain<'a>),
    /// ALTER DOMAIN name <action>.
    AlterDomain {
        name: QualName<'a>,
        action: AlterDomainAction<'a>,
    },
    /// DROP DOMAIN [IF EXISTS] name [, ...] [CASCADE|RESTRICT].
    DropDomain {
        names: &'a [QualName<'a>],
        /// PostgreSQL's `TypeNameToString` of each name, for diagnostics.
        written: &'a [&'a str],
        if_exists: bool,
        cascade: bool,
    },
    /// CREATE TYPE name AS ENUM ('label', ...).
    CreateEnum {
        name: QualName<'a>,
        labels: &'a [&'a str],
    },
    /// CREATE TYPE name AS (field type [, ...]).
    CreateComposite {
        name: QualName<'a>,
        fields: &'a [CompositeField<'a>],
    },
    /// ALTER TYPE name <action> (enum ADD VALUE / RENAME).
    /// `ALTER TYPE name action`, or a comma-separated list of `ADD`, `DROP`
    /// and `ALTER ATTRIBUTE` commands.
    AlterType {
        name: QualName<'a>,
        actions: &'a [AlterTypeAction<'a>],
    },
    /// DROP TYPE [IF EXISTS] name [, ...] [CASCADE|RESTRICT].
    DropType {
        names: &'a [QualName<'a>],
        /// PostgreSQL's `TypeNameToString` of each name, for diagnostics.
        written: &'a [&'a str],
        if_exists: bool,
        cascade: bool,
    },
    /// CREATE INDEX with every syntax default resolved at the parse boundary.
    CreateIndex {
        name: Option<&'a str>,
        table: QualName<'a>,
        build: IndexBuildMode,
        scope: IndexTargetScope,
        if_not_exists: bool,
        method: IndexAccessMethod,
        columns: &'a [IndexColumn<'a>],
        /// Non-key covering columns. A distinct AST field makes it impossible
        /// for execution to accidentally use them for ordering or uniqueness.
        include_columns: &'a [&'a str],
        /// Whether NULL key values participate in uniqueness equality.
        nulls_not_distinct: bool,
        /// The parsed `WHERE` membership predicate. Keeping this separate
        /// from the durable spelling makes an absent predicate impossible to
        /// confuse with an always-true one.
        predicate: Option<&'a Expr<'a>>,
        /// Exact source retained for WAL and checkpoints; it is parsed again
        /// only at the catalog boundary that evaluates a row.
        predicate_text: Option<&'a str>,
        /// The written `WITH (...)` list, checked when the statement runs.
        options: &'a [WrittenReloption<'a>],
        tablespace: Option<&'a str>,
        unique: bool,
    },
    /// ALTER INDEX [IF EXISTS] name RENAME TO new_name.
    AlterIndex {
        name: QualName<'a>,
        if_exists: bool,
        action: AlterIndexAction<'a>,
    },
    /// ALTER INDEX ALL IN TABLESPACE ... SET TABLESPACE ... .
    AlterIndexesTablespace {
        source: &'a str,
        owners: &'a [&'a str],
        target: &'a str,
        nowait: bool,
    },
    /// ALTER TABLE ALL IN TABLESPACE ... SET TABLESPACE ... .
    AlterTablesTablespace {
        source: &'a str,
        owners: &'a [&'a str],
        target: &'a str,
        nowait: bool,
    },
    /// DROP INDEX [CONCURRENTLY] [IF EXISTS] name [, ...] [CASCADE|RESTRICT].
    DropIndex {
        names: &'a [QualName<'a>],
        if_exists: bool,
        build: IndexBuildMode,
        cascade: bool,
    },
    /// REINDEX. Target class and options are complete typed parse states.
    Reindex {
        target: ReindexTarget,
        name: Option<QualName<'a>>,
        options: ReindexOptions<'a>,
    },
    /// CLUSTER either reuses every relation's recorded clustering index or
    /// selects one index for a single table. `All` cannot accidentally carry
    /// a stray relation or index name.
    Cluster {
        target: ClusterTarget<'a>,
        verbose: bool,
    },
    /// SET values retain decoded SQL strings separately from DEFAULT and the
    /// numeric/interval TIME ZONE forms. The GUC store validates the value.
    Set {
        name: &'a str,
        value: &'a str,
        local: bool,
        syntax: SettingSyntax,
    },
    SetCatalog(&'a str),
    /// RESET name / RESET ALL restores one or every settable GUC to default.
    Reset(Option<&'a str>),
    AlterSystem {
        name: Option<&'a str>,
        value: Option<&'a str>,
    },
    SetTransaction {
        target: TransactionTarget,
        options: &'a [TransactionOption],
    },
    /// SET TRANSACTION SNAPSHOT 'snapshot_id'.
    SetTransactionSnapshot {
        snapshot: &'a str,
        local: bool,
    },
    /// SET ROLE role | NONE and RESET ROLE.
    SetRole {
        role: Option<&'a str>,
        local: bool,
        reset: bool,
    },
    /// SET [LOCAL] SESSION AUTHORIZATION role | DEFAULT and
    /// RESET SESSION AUTHORIZATION. Unlike SET ROLE, this changes both
    /// session_user and current_user while the authenticated identity remains
    /// the authority used to permit the change.
    SetSessionAuthorization {
        role: Option<&'a str>,
        local: bool,
        reset: bool,
    },
    Show(&'a str),
    /// SHOW ALL: every readable setting as (name, setting, description).
    ShowAll,
    Discard(DiscardTarget),
    /// Snapshot to object storage now.
    Checkpoint,
    AlterTable(AlterTable<'a>),
    /// SQL-level PREPARE name [(types)] AS <statement>; `sql` is the raw
    /// statement text and `param_types` the declared `$n` type names (empty if
    /// none were declared).
    Prepare {
        name: &'a str,
        sql: &'a str,
        param_types: &'a [&'a str],
    },
    /// SQL-level EXECUTE name(args).
    ExecutePrepared {
        name: &'a str,
        args: &'a [&'a Expr<'a>],
    },
    /// DEALLOCATE name | ALL (None = ALL).
    Deallocate(Option<&'a str>),
    /// COPY table [(columns)] FROM STDIN / TO STDOUT — the bulk-data
    /// subprotocol, text format.
    Copy(CopyStmt<'a>),
    /// A set-operation query (UNION / INTERSECT / EXCEPT). A lone SELECT stays
    /// `Select` above; this variant appears only when a set operator is present.
    SetQuery(SetQuery<'a>),
    /// CREATE SCHEMA [IF NOT EXISTS] name [AUTHORIZATION role] [element ...].
    /// Elements are the grammar-permitted CREATE forms, executed with the new
    /// schema as their creation target.
    CreateSchema {
        name: SchemaName<'a>,
        authorization: Option<SchemaAuthorization<'a>>,
        if_not_exists: bool,
        elements: &'a [&'a CreateSchemaElement<'a>],
    },
    /// DROP SCHEMA [IF EXISTS] name [, ...] [CASCADE | RESTRICT].
    DropSchema {
        names: &'a [&'a str],
        if_exists: bool,
        cascade: bool,
    },
    /// ALTER SCHEMA has a closed identity or ownership transition.
    AlterSchema {
        name: &'a str,
        action: AlterSchemaAction<'a>,
    },
    CreateDatabase {
        name: &'a str,
        options: CreateDatabaseOptions<'a>,
    },
    AlterDatabase {
        name: &'a str,
        action: AlterDatabaseAction<'a>,
    },
    DropDatabase {
        name: &'a str,
        if_exists: bool,
        force: bool,
    },
    CreateTablespace {
        name: &'a str,
        owner: Option<&'a str>,
        location: &'a str,
        options: TablespaceOptions,
    },
    AlterTablespace {
        name: &'a str,
        action: AlterTablespaceAction<'a>,
    },
    DropTablespace {
        name: &'a str,
        if_exists: bool,
    },
    /// CREATE ACCESS METHOD defines a database-local relation implementation.
    /// The handler kind is parsed separately from its spelling so execution
    /// cannot accidentally install an index handler on a table method.
    CreateAccessMethod {
        name: &'a str,
        method_type: AccessMethodType,
        handler: QualName<'a>,
    },
    /// DROP ACCESS METHOD [IF EXISTS] name [CASCADE | RESTRICT].
    DropAccessMethod {
        names: &'a [&'a str],
        if_exists: bool,
        cascade: bool,
    },
    /// DECLARE name [BINARY] [SCROLL|NO SCROLL] CURSOR [WITH|WITHOUT HOLD] FOR select.
    /// `sql` is the raw SELECT text, materialized at DECLARE.
    DeclareCursor {
        name: &'a str,
        binary: bool,
        scroll: crate::sql::cursor::CursorScroll,
        hold: bool,
        /// Exact DECLARE command text exposed through the cursor catalogs.
        statement: &'a str,
        /// Raw SELECT text parsed and materialized at DECLARE.
        sql: &'a str,
    },
    /// FETCH/MOVE direction [FROM|IN] cursor. MOVE positions without rows.
    FetchCursor {
        name: &'a str,
        motion: crate::sql::cursor::FetchMotion,
        move_only: bool,
    },
    /// CLOSE cursor | CLOSE ALL (None).
    CloseCursor(Option<&'a str>),
    /// VACUUM [options] [table [(columns)] [, ...]] — drives this engine's
    /// checkpoint/compaction and optionally refreshes exact live statistics.
    Vacuum {
        targets: &'a [MaintenanceTarget<'a>],
        options: VacuumOptions,
    },
    /// ANALYZE [options] [table [(columns)] [, ...]] — validates the requested
    /// relations and walks the exact live row state used by the planner.
    Analyze {
        targets: &'a [MaintenanceTarget<'a>],
        options: AnalyzeOptions,
    },
    /// LISTEN channel — register interest; delivered notifications arrive as
    /// asynchronous NotificationResponse messages.
    Listen(&'a str),
    /// UNLISTEN channel, or UNLISTEN * to drop every registration.
    Unlisten(Option<&'a str>),
    /// NOTIFY channel [, payload] — raise a notification (delivered at commit).
    Notify {
        channel: &'a str,
        payload: Option<&'a str>,
    },
    /// COMMENT ON <object> IS { 'text' | NULL }. `text: None` removes it.
    Comment {
        target: CommentTarget<'a>,
        text: Option<&'a str>,
    },
    /// A parsed provider, target, and label prevent malformed security-label
    /// syntax from being hidden by the absent native provider boundary.
    SecurityLabel {
        provider: Option<&'a str>,
        target: SecurityLabelTarget<'a>,
        label: Option<&'a str>,
    },
    /// LOAD is intentionally not an application extension point: object-store
    /// durability cannot safely host a session-loaded native library.
    Load(&'a str),
    /// ALTER <supported object> name OWNER TO role, including a validated
    /// command that leaves the current owner unchanged.
    AlterOwner {
        kind: AlterOwnerKind,
        name: QualName<'a>,
        role: &'a str,
        if_exists: bool,
    },
    AlterLargeObjectOwner {
        oid: LargeObjectId,
        role: &'a str,
    },
    /// CREATE ROLE / USER / GROUP. USER differs only in its default LOGIN
    /// attribute; GROUP is PostgreSQL's compatibility spelling for ROLE.
    CreateRole {
        name: &'a str,
        options: RoleOptions<'a>,
        memberships: RoleMembershipClauses<'a>,
    },
    /// ALTER ROLE / USER role-specification [WITH] role-option ...
    AlterRole {
        role: RoleSpecification<'a>,
        options: RoleOptions<'a>,
    },
    AlterRoleRename {
        role: RoleSpecification<'a>,
        new_name: &'a str,
    },
    AlterRoleSetting {
        role: Option<RoleSpecification<'a>>,
        database: Option<&'a str>,
        action: RoleSettingAction<'a>,
    },
    /// DROP ROLE / USER / GROUP [IF EXISTS] name [, ...].
    DropRole {
        names: &'a [&'a str],
        if_exists: bool,
    },
    GrantRole {
        syntax: RoleMembershipSyntax,
        roles: &'a [&'a str],
        members: &'a [&'a str],
        options: RoleMembershipPatch,
        grantor: Option<&'a str>,
    },
    RevokeRole {
        syntax: RoleMembershipSyntax,
        roles: &'a [&'a str],
        members: &'a [&'a str],
        option: Option<RoleMembershipOption>,
        grantor: Option<&'a str>,
        cascade: bool,
    },
    GrantPrivileges {
        privileges: &'a [PrivilegeSpec<'a>],
        target: PrivilegeTarget<'a>,
        grantees: &'a [&'a str],
        grant_option: bool,
        grantor: Option<&'a str>,
    },
    RevokePrivileges {
        grant_option_only: bool,
        privileges: &'a [PrivilegeSpec<'a>],
        target: PrivilegeTarget<'a>,
        grantees: &'a [&'a str],
        grantor: Option<&'a str>,
        cascade: bool,
    },
    GrantParameterPrivileges {
        privileges: ParameterPrivileges,
        names: &'a [ParameterName],
        grantees: &'a [&'a str],
        grant_option: bool,
        grantor: Option<&'a str>,
    },
    RevokeParameterPrivileges {
        grant_option_only: bool,
        privileges: ParameterPrivileges,
        names: &'a [ParameterName],
        grantees: &'a [&'a str],
        grantor: Option<&'a str>,
        cascade: bool,
    },
    AlterDefaultPrivileges {
        roles: &'a [&'a str],
        schemas: &'a [&'a str],
        action: DefaultPrivilegeAction<'a>,
    },
    ReassignOwned {
        roles: &'a [&'a str],
        new_owner: &'a str,
    },
    DropOwned {
        roles: &'a [&'a str],
        cascade: bool,
    },
}

impl Stmt<'_> {
    /// Whether PostgreSQL runs parse analysis on this statement as a query
    /// or query-bearing command, positioning relation and column errors.
    pub(crate) fn is_analyzed_query(&self) -> bool {
        matches!(
            self,
            Stmt::Select(_)
                | Stmt::SetQuery(_)
                | Stmt::With { .. }
                | Stmt::Insert(_)
                | Stmt::Update(_)
                | Stmt::Delete(_)
                | Stmt::Merge(_)
                | Stmt::Explain { .. }
                | Stmt::CreateView { .. }
                | Stmt::CreateTableAs { .. }
                | Stmt::DeclareCursor { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleEvent {
    Select,
    Insert,
    Update,
    Delete,
}

impl RuleEvent {
    pub const fn catalog_code(self) -> u8 {
        match self {
            Self::Select => b'1',
            Self::Update => b'2',
            Self::Insert => b'3',
            Self::Delete => b'4',
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleMode {
    Also,
    Instead,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RuleAction<'a> {
    pub statement: &'a Stmt<'a>,
    pub sql: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreateRule<'a> {
    pub name: &'a str,
    pub or_replace: bool,
    pub event: RuleEvent,
    pub table: QualName<'a>,
    pub condition: Option<&'a Expr<'a>>,
    pub condition_sql: Option<&'a str>,
    pub mode: RuleMode,
    /// Empty is the typed representation of `DO ... NOTHING`.
    pub actions: &'a [RuleAction<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropRule<'a> {
    pub name: &'a str,
    pub table: QualName<'a>,
    pub if_exists: bool,
    pub cascade: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateTableAsKind {
    Table,
    MaterializedView,
    SelectInto,
}

impl CreateTableAsKind {
    pub(crate) fn ddl_tag(self) -> &'static str {
        match self {
            Self::Table => "CREATE TABLE AS",
            Self::MaterializedView => "CREATE MATERIALIZED VIEW",
            Self::SelectInto => "SELECT INTO",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateCollationDefinition<'a> {
    From(QualName<'a>),
    Options {
        locale: Option<&'a str>,
        lc_collate: Option<&'a str>,
        lc_ctype: Option<&'a str>,
        provider: Option<ParsedCollationProvider>,
        deterministic: Option<bool>,
        rules: Option<&'a str>,
        version: Option<&'a str>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedCollationProvider {
    Builtin,
    Libc,
    Icu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateCollation<'a> {
    pub name: QualName<'a>,
    pub if_not_exists: bool,
    pub definition: CreateCollationDefinition<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterCollationAction<'a> {
    RefreshVersion,
    Rename(&'a str),
    Owner(&'a str),
    SetSchema(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateConversion<'a> {
    pub default: bool,
    pub name: QualName<'a>,
    pub source_encoding: crate::storage::PgEncoding,
    pub destination_encoding: crate::storage::PgEncoding,
    pub function: QualName<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterConversionAction<'a> {
    Rename(&'a str),
    Owner(&'a str),
    SetSchema(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForeignOption<'a> {
    pub name: &'a str,
    pub value: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignOptionAction<'a> {
    Add(ForeignOption<'a>),
    Set(ForeignOption<'a>),
    Drop(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignDataHandler<'a> {
    None,
    Function(QualName<'a>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignDataValidator<'a> {
    None,
    Function(QualName<'a>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateForeignDataWrapper<'a> {
    pub name: &'a str,
    pub handler: ForeignDataHandler<'a>,
    pub validator: ForeignDataValidator<'a>,
    pub options: &'a [ForeignOption<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterForeignDataWrapperAction<'a> {
    Definition {
        handler: Option<ForeignDataHandler<'a>>,
        validator: Option<ForeignDataValidator<'a>>,
        options: &'a [ForeignOptionAction<'a>],
    },
    Owner(&'a str),
    Rename(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateForeignServer<'a> {
    pub name: &'a str,
    pub if_not_exists: bool,
    pub server_type: Option<&'a str>,
    pub version: Option<&'a str>,
    pub wrapper: &'a str,
    pub options: &'a [ForeignOption<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterForeignServerAction<'a> {
    Definition {
        /// Outer `None` means VERSION was not mentioned; inner `None` is
        /// PostgreSQL's `VERSION NULL` and removes the version.
        version: Option<Option<&'a str>>,
        options: &'a [ForeignOptionAction<'a>],
    },
    Owner(&'a str),
    Rename(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignUser<'a> {
    Named(&'a str),
    CurrentRole,
    CurrentUser,
    User,
    Public,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateUserMapping<'a> {
    pub user: ForeignUser<'a>,
    pub server: &'a str,
    pub if_not_exists: bool,
    pub options: &'a [ForeignOption<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlterUserMapping<'a> {
    pub user: ForeignUser<'a>,
    pub server: &'a str,
    pub options: &'a [ForeignOptionAction<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropUserMapping<'a> {
    pub user: ForeignUser<'a>,
    pub server: &'a str,
    pub if_exists: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreateForeignTable<'a> {
    pub relation: CreateTable<'a>,
    pub server: &'a str,
    pub options: &'a [ForeignOption<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignSchemaSelection<'a> {
    All,
    LimitTo(&'a [&'a str]),
    Except(&'a [&'a str]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportForeignSchema<'a> {
    pub remote_schema: &'a str,
    pub selection: ForeignSchemaSelection<'a>,
    pub server: &'a str,
    pub local_schema: &'a str,
    pub options: &'a [ForeignOption<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextSearchObjectKind {
    Parser,
    Template,
    Dictionary,
    Configuration,
}

impl TextSearchObjectKind {
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Parser => "text search parser",
            Self::Template => "text search template",
            Self::Dictionary => "text search dictionary",
            Self::Configuration => "text search configuration",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateTextSearchParser<'a> {
    pub name: QualName<'a>,
    pub start: QualName<'a>,
    pub gettoken: QualName<'a>,
    pub end: QualName<'a>,
    pub headline: Option<QualName<'a>>,
    pub lextypes: QualName<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateTextSearchTemplate<'a> {
    pub name: QualName<'a>,
    pub init: Option<QualName<'a>>,
    pub lexize: QualName<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSearchOption<'a> {
    pub name: &'a str,
    pub value: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateTextSearchDictionary<'a> {
    pub name: QualName<'a>,
    pub template: QualName<'a>,
    pub options: &'a [TextSearchOption<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextSearchConfigurationSource<'a> {
    Parser(QualName<'a>),
    Copy(QualName<'a>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateTextSearchConfiguration<'a> {
    pub name: QualName<'a>,
    pub source: TextSearchConfigurationSource<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextSearchMappingAction<'a> {
    Set {
        replace_existing: bool,
        token_types: &'a [&'a str],
        dictionaries: &'a [QualName<'a>],
    },
    Replace {
        token_types: Option<&'a [&'a str]>,
        old: QualName<'a>,
        new: QualName<'a>,
    },
    Drop {
        if_exists: bool,
        token_types: &'a [&'a str],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterTextSearchAction<'a> {
    Rename(&'a str),
    Owner(&'a str),
    SetSchema(&'a str),
    DictionaryOptions(&'a [TextSearchOption<'a>]),
    ConfigurationMapping(TextSearchMappingAction<'a>),
}

/// A parsed named-composite attribute. Keeping the field name and type spelling
/// together prevents the executor from accepting a name-only half-definition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompositeField<'a> {
    pub name: &'a str,
    pub type_name: &'a str,
    pub type_mod: i32,
    /// The collation `COLLATE` selected; without one the type's own applies.
    pub collation: Option<ParsedCollation<'a>>,
    /// The `COLLATE` keyword's location where PostgreSQL positions a
    /// collation error (`ALTER TYPE`); unknown in `CREATE TYPE`.
    pub collation_position: SourcePosition,
}

/// A parsed ALTER INDEX operation. Keeping the supported operation typed
/// prevents execution from accepting an index alteration it cannot enact.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlterIndexAction<'a> {
    Rename(&'a str),
    SetTablespace(&'a str),
    SetOptions(&'a [WrittenReloption<'a>]),
    ResetOptions(&'a [WrittenReloption<'a>]),
    SetStatistics {
        column: StatisticsColumn<'a>,
        target: i32,
    },
    /// The `ALTER TABLE` subcommands PostgreSQL's `ALTER INDEX` takes.
    TableActions(&'a [AlterAction<'a>]),
    AttachPartition(QualName<'a>),
    ExtensionDependency {
        extension: &'a str,
        enabled: bool,
    },
}

/// The column `ALTER [COLUMN] ... SET STATISTICS` names: by name, or by
/// number, which only an index's columns take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatisticsColumn<'a> {
    Name(&'a str),
    Number(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TablespaceCost(u64);

impl TablespaceCost {
    pub fn new(value: f64) -> Option<Self> {
        (value.is_finite() && value >= 0.0).then_some(Self(value.to_bits()))
    }

    pub fn from_bits(bits: u64) -> Option<Self> {
        Self::new(f64::from_bits(bits))
    }

    pub fn bits(self) -> u64 {
        self.0
    }

    pub fn value(self) -> f64 {
        f64::from_bits(self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TablespaceOptions {
    pub random_page_cost: Option<TablespaceCost>,
    pub seq_page_cost: Option<TablespaceCost>,
    pub effective_io_concurrency: Option<i32>,
    pub maintenance_io_concurrency: Option<i32>,
}

impl TablespaceOptions {
    pub const DEFAULT: Self = Self {
        random_page_cost: None,
        seq_page_cost: None,
        effective_io_concurrency: None,
        maintenance_io_concurrency: None,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TablespaceOptionNames {
    pub random_page_cost: bool,
    pub seq_page_cost: bool,
    pub effective_io_concurrency: bool,
    pub maintenance_io_concurrency: bool,
}

impl TablespaceOptionNames {
    pub const EMPTY: Self = Self {
        random_page_cost: false,
        seq_page_cost: false,
        effective_io_concurrency: false,
        maintenance_io_concurrency: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterTablespaceAction<'a> {
    Rename(&'a str),
    SetOwner(&'a str),
    SetOptions(TablespaceOptions),
    ResetOptions(TablespaceOptionNames),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseStrategy {
    WalLog,
    FileCopy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseLocaleProvider {
    Builtin,
    Libc,
    Icu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateDatabaseOptions<'a> {
    pub owner: Option<&'a str>,
    pub template: Option<&'a str>,
    pub encoding: Option<&'a str>,
    pub strategy: Option<DatabaseStrategy>,
    pub locale_provider: Option<DatabaseLocaleProvider>,
    pub collate: Option<&'a str>,
    pub ctype: Option<&'a str>,
    pub locale: Option<&'a str>,
    pub collation_version: Option<&'a str>,
    pub tablespace: Option<&'a str>,
    pub allow_connections: Option<bool>,
    pub connection_limit: Option<i32>,
    pub is_template: Option<bool>,
    pub oid: Option<i32>,
}

impl CreateDatabaseOptions<'_> {
    pub const EMPTY: Self = Self {
        owner: None,
        template: None,
        encoding: None,
        strategy: None,
        locale_provider: None,
        collate: None,
        ctype: None,
        locale: None,
        collation_version: None,
        tablespace: None,
        allow_connections: None,
        connection_limit: None,
        is_template: None,
        oid: None,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterDatabaseAction<'a> {
    Options {
        allow_connections: Option<bool>,
        connection_limit: Option<i32>,
        is_template: Option<bool>,
    },
    Rename(&'a str),
    SetOwner(&'a str),
    SetTablespace(&'a str),
    RefreshCollationVersion,
    Set {
        name: &'a str,
        value: RoutineConfigValue<'a>,
    },
    Reset(Option<&'a str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscardTarget {
    All,
    Plans,
    Sequences,
    Temporary,
}

/// PostgreSQL's blocking and concurrent index lifecycle paths have different
/// transaction and lock contracts. They cannot be inferred from an optional
/// keyword after parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexBuildMode {
    Blocking,
    Concurrent,
}

/// Whether CREATE INDEX recursively creates indexes for partitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexTargetScope {
    Recurse,
    Only,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GistBuffering {
    Auto,
    On,
    Off,
}

/// Options attached to one BRIN operator class invocation. These live on an
/// index attribute (`pg_attribute.attoptions`), not on the index relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexOperatorClassOptions<'a> {
    pub values_per_range: Option<u16>,
    pub n_distinct_per_range: Option<i32>,
    /// Retain PostgreSQL's decimal spelling for catalog deparse.
    pub false_positive_rate: Option<&'a str>,
    pub siglen: Option<u16>,
}

impl IndexOperatorClassOptions<'_> {
    pub const DEFAULT: Self = Self {
        values_per_range: None,
        n_distinct_per_range: None,
        false_positive_rate: None,
        siglen: None,
    };

    pub const fn is_empty(self) -> bool {
        self.values_per_range.is_none()
            && self.n_distinct_per_range.is_none()
            && self.false_positive_rate.is_none()
            && self.siglen.is_none()
    }
}

/// Row-change operations a publication emits through logical replication.
/// PostgreSQL enables all four when the WITH clause is omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationOperations {
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
    pub truncate: bool,
}

/// The creation options that determine whether a subscriber must make a
/// remote connection or create a publisher slot. The defaults are PostgreSQL
/// syntax defaults, captured before execution rather than inferred later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionOptions<'a> {
    pub connect: SubscriptionConnect,
    pub enabled: bool,
    pub copy_data: bool,
    pub slot: SubscriptionSlotPlan<'a>,
    pub behavior: SubscriptionBehavior,
}

/// PostgreSQL-visible behavior retained by a subscription after creation.
/// Defaults are resolved by the parser, so the catalog and worker receive one
/// complete state rather than a bag of optional strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionBehavior {
    pub binary: bool,
    pub streaming: SubscriptionStreaming,
    pub synchronous_commit: SubscriptionSynchronousCommit,
    pub two_phase: bool,
    pub disable_on_error: bool,
    pub password_required: bool,
    pub run_as_owner: bool,
    pub origin: SubscriptionOrigin,
    pub failover: bool,
}

impl SubscriptionBehavior {
    pub const POSTGRESQL_18_DEFAULT: Self = Self {
        binary: false,
        streaming: SubscriptionStreaming::Parallel,
        synchronous_commit: SubscriptionSynchronousCommit::Off,
        two_phase: false,
        disable_on_error: false,
        password_required: true,
        run_as_owner: false,
        origin: SubscriptionOrigin::Any,
        failover: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionStreaming {
    Off,
    On,
    Parallel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionSynchronousCommit {
    Off,
    Local,
    RemoteWrite,
    On,
    RemoteApply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionOrigin {
    None,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionSlotSetting<'a> {
    Named(&'a str),
    Absent,
}

/// Transactional `ALTER SUBSCRIPTION SET` patch. Each field is typed before
/// execution; `None` means the SQL did not name that setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionSettingsPatch<'a> {
    pub slot: Option<SubscriptionSlotSetting<'a>>,
    pub binary: Option<bool>,
    pub streaming: Option<SubscriptionStreaming>,
    pub synchronous_commit: Option<SubscriptionSynchronousCommit>,
    pub two_phase: Option<bool>,
    pub disable_on_error: Option<bool>,
    pub password_required: Option<bool>,
    pub run_as_owner: Option<bool>,
    pub origin: Option<SubscriptionOrigin>,
    pub failover: Option<bool>,
}

/// Whether CREATE SUBSCRIPTION may contact the publisher. `Deferred` is the
/// complete `connect = false` state; it cannot carry an enabled or copy plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionConnect {
    Now,
    Deferred,
}

/// A slot name has already been resolved as PostgreSQL's default or an
/// explicit identifier, but does not yet borrow the subscription name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionSlotName<'a> {
    Default,
    Named(&'a str),
}

/// Remote-slot ownership is decided at the parse boundary. This prevents a
/// later worker from treating an external slot as one it may drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionSlotPlan<'a> {
    Managed(SubscriptionSlotName<'a>),
    External(SubscriptionSlotName<'a>),
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterSubscriptionAction<'a> {
    Enable,
    Disable,
    SetConnection(&'a str),
    SetPublications {
        publications: &'a [&'a str],
        refresh: SubscriptionPublicationRefresh,
    },
    AddPublications {
        publications: &'a [&'a str],
        refresh: SubscriptionPublicationRefresh,
    },
    DropPublications {
        publications: &'a [&'a str],
        refresh: SubscriptionPublicationRefresh,
    },
    RefreshPublications {
        copy_data: bool,
    },
    SetOptions(SubscriptionSettingsPatch<'a>),
    Skip {
        lsn: Option<u64>,
    },
    SetOwner(&'a str),
    Rename(&'a str),
}

/// The instant at which a trigger observes a DML change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    Before,
    After,
    InsteadOf,
}

impl TriggerTiming {
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Before => 0,
            Self::After => 1,
            Self::InsteadOf => 2,
        }
    }

    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Before),
            1 => Some(Self::After),
            2 => Some(Self::InsteadOf),
            _ => None,
        }
    }
}

/// PostgreSQL's trigger granularity. The parser records the SQL default
/// explicitly, so execution never infers row behavior from omission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerLevel {
    Row,
    Statement,
}

impl TriggerLevel {
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Row => 0,
            Self::Statement => 1,
        }
    }

    pub(crate) const fn from_code(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Row),
            1 => Some(Self::Statement),
            _ => None,
        }
    }
}

/// A non-empty, known trigger event set. Only the durable decoder constructs
/// this from bytes; catalog state cannot carry an unknown event bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerEvents(u8);

impl TriggerEvents {
    pub(crate) const INSERT: u8 = 1;
    pub(crate) const UPDATE: u8 = 2;
    pub(crate) const DELETE: u8 = 4;
    pub(crate) const TRUNCATE: u8 = 8;
    const ALL: u8 = Self::INSERT | Self::UPDATE | Self::DELETE | Self::TRUNCATE;

    pub(crate) const fn from_bits(bits: u8) -> Option<Self> {
        if bits != 0 && bits & !Self::ALL == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub(crate) const fn bits(self) -> u8 {
        self.0
    }

    pub(crate) const fn contains(self, event: u8) -> bool {
        self.0 & event != 0
    }

    pub(crate) const fn has_truncate(self) -> bool {
        self.contains(Self::TRUNCATE)
    }
}

/// One DML operation a trigger can observe.  The parser collects one or more
/// of these into a non-empty fixed list, rather than exposing a boolean soup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
    Truncate,
}

/// The table-qualified identity PostgreSQL uses for ALTER/DROP TRIGGER.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerIdentity<'a> {
    pub name: &'a str,
    pub table: QualName<'a>,
}

/// The named relations exposed by an AFTER statement trigger.  This is an
/// algebraic state rather than two independently optional names, so a durable
/// trigger cannot carry duplicate aliases or an empty transition declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTransitionTables<'a> {
    None,
    Old(&'a str),
    New(&'a str),
    OldNew { old: &'a str, new: &'a str },
}

impl<'a> TriggerTransitionTables<'a> {
    pub(crate) const fn old(self) -> Option<&'a str> {
        match self {
            Self::Old(old) | Self::OldNew { old, .. } => Some(old),
            Self::None | Self::New(_) => None,
        }
    }

    pub(crate) const fn new_table(self) -> Option<&'a str> {
        match self {
            Self::New(new) | Self::OldNew { new, .. } => Some(new),
            Self::None | Self::Old(_) => None,
        }
    }
}

/// A parsed trigger definition whose ordinary and constraint forms retain
/// their distinct legal states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateTrigger<'a> {
    pub or_replace: bool,
    pub name: &'a str,
    pub kind: TriggerKind<'a>,
    pub timing: TriggerTiming,
    pub level: TriggerLevel,
    pub events: &'a [TriggerEvent],
    /// Empty means every UPDATE; otherwise this trigger fires only for an
    /// UPDATE whose SET list names at least one listed column.
    pub update_columns: &'a [&'a str],
    pub table: QualName<'a>,
    pub transition_tables: TriggerTransitionTables<'a>,
    /// Parser-validated source retained for the bounded durable catalog form.
    pub when: Option<&'a str>,
    pub function: QualName<'a>,
    pub arguments: &'a [&'a str],
}

/// Ordinary and constraint triggers have different legal timing and
/// transaction behavior. Keeping the forms distinct prevents durable ordinary
/// triggers from accidentally acquiring deferrability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind<'a> {
    Ordinary,
    Constraint {
        referenced_table: Option<QualName<'a>>,
        timing: ConstraintTiming,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterTriggerAction<'a> {
    Rename(&'a str),
    DependsOnExtension { extension: &'a str, enabled: bool },
}

/// PostgreSQL's SET PUBLICATION refresh choice. A fresh copy is distinct from
/// a stream-definition change and is never inferred from an omitted option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionPublicationRefresh {
    Refresh { copy_data: bool },
    NoRefresh,
}

/// The validated state change requested by `ALTER PUBLICATION`.  Membership
/// actions carry relations, never a textual clause that execution could
/// partially reinterpret.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlterPublicationAction<'a> {
    SetOptions {
        publish: Option<PublicationOperations>,
        publish_via_partition_root: Option<bool>,
        publish_generated_columns: Option<PublishGeneratedColumns>,
    },
    SetOwner(&'a str),
    Rename(&'a str),
    SetTargets {
        tables: &'a [PublicationTarget<'a>],
        schemas: &'a [&'a str],
    },
    AddTargets {
        tables: &'a [PublicationTarget<'a>],
        schemas: &'a [&'a str],
    },
    DropTargets {
        tables: &'a [PublicationTarget<'a>],
        schemas: &'a [&'a str],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishGeneratedColumns {
    None,
    Stored,
}

impl PublicationOperations {
    pub const ALL: Self = Self {
        insert: true,
        update: true,
        delete: true,
        truncate: true,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    All,
    Select,
    Insert,
    Update,
    Delete,
    Truncate,
    References,
    Trigger,
    Usage,
    Create,
    Execute,
    Maintain,
    Connect,
    Temporary,
    Set,
    AlterSystem,
}

/// The only privileges PostgreSQL permits on a configuration parameter.
/// This closed type is deliberately distinct from object privileges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParameterPrivileges(u8);

impl ParameterPrivileges {
    pub const NONE: Self = Self(0);
    pub const SET: Self = Self(1 << 0);
    pub const ALTER_SYSTEM: Self = Self(1 << 1);
    pub const ALL: Self = Self(Self::SET.0 | Self::ALTER_SYSTEM.0);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn from_bits(bits: u8) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrivilegeSpec<'a> {
    pub privilege: Privilege,
    /// A non-empty list is a column privilege and can only target a relation.
    pub columns: &'a [&'a str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultPrivilegeObjectKind {
    Tables,
    Sequences,
    Functions,
    Types,
    Schemas,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultPrivilegeAction<'a> {
    Grant {
        privileges: &'a [Privilege],
        kind: DefaultPrivilegeObjectKind,
        grantees: &'a [&'a str],
        grant_option: bool,
    },
    Revoke {
        grant_option_only: bool,
        privileges: &'a [Privilege],
        kind: DefaultPrivilegeObjectKind,
        grantees: &'a [&'a str],
        cascade: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeObjectKind {
    Table,
    Sequence,
    Schema,
    Tablespace,
    Database,
    Type,
    ProceduralLanguage,
    ForeignDataWrapper,
    ForeignServer,
    AllTablesInSchema,
    AllSequencesInSchema,
    AllFunctionsInSchema,
    AllProceduresInSchema,
    AllRoutinesInSchema,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeTarget<'a> {
    Parameters(&'a [ParameterName]),
    Objects {
        kind: PrivilegeObjectKind,
        names: &'a [QualName<'a>],
    },
    /// Routine targets include argument types and the syntactic kind. A name
    /// alone cannot identify an overload or distinguish a procedure.
    Routines {
        kind: RoutineTargetKind,
        identities: &'a [RoutineIdentity<'a>],
    },
    LargeObjects(&'a [LargeObjectId]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LargeObjectId(u32);

impl LargeObjectId {
    pub const fn parse(value: u32) -> Option<Self> {
        if value == 0 { None } else { Some(Self(value)) }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineTargetKind {
    Function,
    Procedure,
    Aggregate,
    Either,
}

impl RoutineTargetKind {
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Procedure => "procedure",
            Self::Aggregate => "aggregate",
            Self::Either => "routine",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleMembershipSyntax {
    GrantRevoke,
    AlterGroup,
}

impl RoleMembershipSyntax {
    pub(crate) fn grant_tag(self) -> &'static str {
        match self {
            Self::GrantRevoke => "GRANT ROLE",
            Self::AlterGroup => "ALTER ROLE",
        }
    }

    pub(crate) fn revoke_tag(self) -> &'static str {
        match self {
            Self::GrantRevoke => "REVOKE ROLE",
            Self::AlterGroup => "ALTER ROLE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleMembershipOption {
    Admin,
    Inherit,
    Set,
}

/// PostgreSQL role specifications keep session identities distinct from quoted
/// role names with the same spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleSpecification<'a> {
    Name(&'a str),
    CurrentRole,
    CurrentUser,
    SessionUser,
}

/// Membership option changes are patches. PostgreSQL preserves an existing
/// option when it is omitted; defaults are applied only to a new edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleMembershipPatch {
    pub admin: Option<bool>,
    pub inherit: Option<bool>,
    pub set: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleMembershipClauses<'a> {
    /// Parent roles granted to the new role by `IN ROLE` / `IN GROUP`.
    pub in_roles: &'a [&'a str],
    /// Existing roles made members of the new role by `ROLE`.
    pub role_members: &'a [&'a str],
    /// Existing roles made members of the new role with admin option.
    pub admin_members: &'a [&'a str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleSettingAction<'a> {
    Set {
        name: &'a str,
        value: RoutineConfigValue<'a>,
    },
    Reset(Option<&'a str>),
}

impl RoleMembershipPatch {
    pub const EMPTY: Self = Self {
        admin: None,
        inherit: None,
        set: None,
    };
}

/// Attribute changes shared by CREATE ROLE and ALTER ROLE. `None` means the
/// option was not written (CREATE applies PostgreSQL's defaults; ALTER keeps
/// the current value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleOptions<'a> {
    pub superuser: Option<bool>,
    pub inherit: Option<bool>,
    pub create_role: Option<bool>,
    pub create_database: Option<bool>,
    pub can_login: Option<bool>,
    pub replication: Option<bool>,
    pub bypass_row_level_security: Option<bool>,
    pub connection_limit: Option<i32>,
    /// Obsolete PostgreSQL spelling retained as an explicit no-state option.
    pub sysid: Option<i32>,
    /// `Some(None)` is PASSWORD NULL; `None` means no PASSWORD clause.
    pub password: Option<Option<RolePasswordSpec<'a>>>,
    /// Canonical source text of a PostgreSQL VALID UNTIL timestamp literal.
    pub valid_until: Option<&'a str>,
}

/// A password is either plaintext or a complete imported PostgreSQL verifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RolePasswordSpec<'a> {
    Plaintext(&'a str),
    ScramVerifier(crate::pg::auth::ScramServer),
    Md5Verifier(crate::storage::Md5Verifier),
}

impl RoleOptions<'_> {
    pub const EMPTY: Self = Self {
        superuser: None,
        inherit: None,
        create_role: None,
        create_database: None,
        can_login: None,
        replication: None,
        bypass_row_level_security: None,
        connection_limit: None,
        sysid: None,
        password: None,
        valid_until: None,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastContext {
    Explicit,
    Assignment,
    Implicit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastMethod<'a> {
    Function {
        name: QualName<'a>,
        argument_types: &'a [&'a str],
    },
    Binary,
    InOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateCast<'a> {
    pub source_type: &'a str,
    pub target_type: &'a str,
    pub method: CastMethod<'a>,
    pub context: CastContext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropCast<'a> {
    pub source_type: &'a str,
    pub target_type: &'a str,
    /// PostgreSQL's `TypeNameToString` spellings, for the skip notice.
    pub source_written: &'a str,
    pub target_written: &'a str,
    pub if_exists: bool,
    pub cascade: bool,
}

/// A transform function retains its optional signature, so an omitted
/// signature cannot be confused with an unqualified function name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransformFunction<'a> {
    pub name: QualName<'a>,
    pub argument_types: &'a [&'a str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateTransform<'a> {
    pub type_name: &'a str,
    pub language: &'a str,
    pub from_sql: Option<TransformFunction<'a>>,
    pub to_sql: Option<TransformFunction<'a>>,
    pub or_replace: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropTransform<'a> {
    pub type_name: &'a str,
    pub language: &'a str,
    pub if_exists: bool,
    pub cascade: bool,
}

/// Executable index access methods. Parsing produces this closed value before
/// catalog mutation, so unsupported handlers cannot become inert metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexAccessMethod {
    Btree,
    Hash,
    Brin,
    Gist,
    Gin,
    SpGist,
}

impl IndexAccessMethod {
    pub const fn code(self) -> u8 {
        match self {
            Self::Btree => 0,
            Self::Hash => 1,
            Self::Brin => 2,
            Self::Gist => 3,
            Self::Gin => 4,
            Self::SpGist => 5,
        }
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Btree),
            1 => Some(Self::Hash),
            2 => Some(Self::Brin),
            3 => Some(Self::Gist),
            4 => Some(Self::Gin),
            5 => Some(Self::SpGist),
            _ => None,
        }
    }

    /// `pg_am.oid`.
    pub const fn oid(self) -> i32 {
        match self {
            Self::Btree => 403,
            Self::Hash => 405,
            Self::Brin => 3580,
            Self::Gist => 783,
            Self::Gin => 2742,
            Self::SpGist => 4000,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Btree => "btree",
            Self::Hash => "hash",
            Self::Brin => "brin",
            Self::Gist => "gist",
            Self::Gin => "gin",
            Self::SpGist => "spgist",
        }
    }
}

/// The PostgreSQL relation class implemented by an access-method handler.
/// This is a closed parser boundary: a handler cannot reach catalog mutation
/// until its table/index contract is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessMethodType {
    Table,
    Index,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorOperands<'a> {
    Prefix(&'a str),
    Binary { left: &'a str, right: &'a str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatorIdentity<'a> {
    pub name: QualName<'a>,
    pub operands: OperatorOperands<'a>,
}

pub(crate) const CATALOG_OPERATOR_CALL_PREFIX: &str = "\u{1}operator\u{1f}";

pub(crate) fn catalog_operator_call(name: &str) -> Option<(Option<&str>, &str)> {
    let encoded = name.strip_prefix(CATALOG_OPERATOR_CALL_PREFIX)?;
    let (schema, operator) = encoded.split_once('\u{1f}')?;
    Some(((!schema.is_empty()).then_some(schema), operator))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateOperator<'a> {
    pub name: QualName<'a>,
    pub function: QualName<'a>,
    pub operands: OperatorOperands<'a>,
    pub commutator: Option<QualName<'a>>,
    pub negator: Option<QualName<'a>>,
    pub hashes: bool,
    pub merges: bool,
}

/// The two independently writable selectivity hooks of `ALTER OPERATOR`.
/// Keeping these separate from immutable operator attributes prevents an
/// invalid alteration from reaching the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatorSelectivityReset {
    pub restrict: bool,
    pub join: bool,
}

impl OperatorSelectivityReset {
    pub const NONE: Self = Self {
        restrict: false,
        join: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterOperatorAction<'a> {
    Owner(&'a str),
    SetSchema(&'a str),
    ResetSelectivity(OperatorSelectivityReset),
}

/// Btree operator strategies are a closed 1..=5 domain. A raw integer can
/// therefore never enter durable operator-family state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtreeStrategy {
    Less = 1,
    LessEqual,
    Equal,
    GreaterEqual,
    Greater,
}

impl BtreeStrategy {
    pub const fn from_number(number: u32) -> Option<Self> {
        match number {
            1 => Some(Self::Less),
            2 => Some(Self::LessEqual),
            3 => Some(Self::Equal),
            4 => Some(Self::GreaterEqual),
            5 => Some(Self::Greater),
            _ => None,
        }
    }

    pub const fn number(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorFamilyMember<'a> {
    Operator {
        strategy: BtreeStrategy,
        operator: OperatorIdentity<'a>,
    },
    CompareFunction {
        left_type: &'a str,
        right_type: &'a str,
        function: QualName<'a>,
        argument_types: &'a [&'a str],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterOperatorFamilyAction<'a> {
    Add(&'a [OperatorFamilyMember<'a>]),
    Drop(&'a [OperatorFamilyMemberIdentity<'a>]),
    Rename(&'a str),
    Owner(&'a str),
    SetSchema(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorFamilyMemberIdentity<'a> {
    Operator {
        strategy: BtreeStrategy,
        left_type: &'a str,
        right_type: &'a str,
    },
    CompareFunction {
        left_type: &'a str,
        right_type: &'a str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorClassMember<'a> {
    Operator {
        strategy: BtreeStrategy,
        operator: QualName<'a>,
        operand_types: Option<(&'a str, &'a str)>,
    },
    CompareFunction {
        operand_types: Option<(&'a str, &'a str)>,
        function: QualName<'a>,
        argument_types: &'a [&'a str],
    },
    Storage(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateOperatorClass<'a> {
    pub name: QualName<'a>,
    pub default: bool,
    pub input_type: &'a str,
    pub method: IndexAccessMethod,
    pub family: Option<QualName<'a>>,
    pub members: &'a [OperatorClassMember<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterOperatorClassAction<'a> {
    Rename(&'a str),
    Owner(&'a str),
    SetSchema(&'a str),
}

/// One executable index key. A plain column retains its resolved name; every
/// other key is an expression with durable canonical source. Btree defaults
/// depend on direction: ascending keys put NULLs last, descending keys first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IndexColumn<'a> {
    pub column: Option<&'a str>,
    pub expression: &'a Expr<'a>,
    pub expression_text: &'a str,
    pub collation: Option<ParsedCollation<'a>>,
    pub operator_class: Option<QualName<'a>>,
    pub operator_class_options: IndexOperatorClassOptions<'a>,
    pub descending: bool,
    pub ordering_specified: bool,
    pub nulls_first: bool,
    pub nulls_order_specified: bool,
}

/// One `EXCLUDE` element as written: an index element (a column, a function
/// call or a parenthesized expression) and the operator after `WITH`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExclusionElementSpec<'a> {
    pub key: IndexColumn<'a>,
    pub operator: &'a str,
}

/// The relation class selected by REINDEX. Other PostgreSQL forms require
/// global/catalog state this engine does not expose as a user relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReindexTarget {
    Index,
    Table,
    Schema,
    Database,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReindexOptions<'a> {
    pub build: IndexBuildMode,
    pub tablespace: Option<&'a str>,
    pub verbose: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterTarget<'a> {
    All,
    Table {
        table: QualName<'a>,
        index: Option<QualName<'a>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterOwnerKind {
    Schema,
    Type,
    Domain,
    Table,
    Index,
    ForeignTable,
    View,
    MaterializedView,
    Sequence,
    Statistics,
}

/// `ALTER SCHEMA` accepts only these two transitions. Keeping ownership here
/// rather than in the generic owner form prevents a schema rename from being
/// represented as an unrelated relation operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterSchemaAction<'a> {
    RenameTo(&'a str),
    OwnerTo(&'a str),
}

/// Which kind of relation a `COMMENT ON` names — PostgreSQL rejects a comment
/// whose keyword does not match the object's actual kind (42809).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentRelKind {
    Table,
    View,
    MaterializedView,
    Index,
    Sequence,
    ForeignTable,
}

impl CommentRelKind {
    /// The noun PostgreSQL uses in `"x" is not a <noun>`.
    pub fn noun(self) -> &'static str {
        match self {
            CommentRelKind::Table => "table",
            CommentRelKind::View => "view",
            CommentRelKind::MaterializedView => "materialized view",
            CommentRelKind::Index => "index",
            CommentRelKind::Sequence => "sequence",
            CommentRelKind::ForeignTable => "foreign table",
        }
    }
}

/// The object a COMMENT applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentTarget<'a> {
    /// TABLE / VIEW / MATERIALIZED VIEW / INDEX / SEQUENCE / FOREIGN TABLE name.
    Relation {
        kind: CommentRelKind,
        name: QualName<'a>,
    },
    /// COLUMN table.column.
    Column {
        relation: QualName<'a>,
        column: &'a str,
    },
    /// SCHEMA name.
    Schema(&'a str),
    /// TABLESPACE name.
    Tablespace(&'a str),
    Database(&'a str),
    LargeObject(LargeObjectId),
    Collation(QualName<'a>),
    Conversion(QualName<'a>),
    TextSearch {
        kind: TextSearchObjectKind,
        name: QualName<'a>,
    },
    EventTrigger(&'a str),
    /// EXTENSION name.
    Extension(&'a str),
    /// TRIGGER name ON relation; trigger names are relation-local.
    Trigger(TriggerIdentity<'a>),
    /// RULE name ON relation; rewrite-rule names are relation-local.
    Rule(TriggerIdentity<'a>),
    /// POLICY name ON table; policy names are relation-local.
    Policy(PolicyIdentity<'a>),
    /// CONSTRAINT name ON table; constraint names are relation-local.
    Constraint {
        name: &'a str,
        table: QualName<'a>,
    },
    Statistics(QualName<'a>),
    /// ROLE name; roles are cluster-wide catalog objects.
    Role(&'a str),
    /// ACCESS METHOD name. The catalog-visible identity is a fixed OID.
    AccessMethod(&'a str),
    /// PROCEDURAL LANGUAGE name. The catalog-visible identity is a fixed OID.
    ProceduralLanguage(&'a str),
    /// CAST (source AS target).
    Cast {
        source_type: &'a str,
        target_type: &'a str,
    },
    /// OPERATOR name (left, right), including PostgreSQL's `NONE` prefix form.
    Operator(OperatorIdentity<'a>),
    /// OPERATOR FAMILY name USING access method.
    OperatorFamily {
        name: QualName<'a>,
        method: IndexAccessMethod,
    },
    /// OPERATOR CLASS name USING access method.
    OperatorClass {
        name: QualName<'a>,
        method: IndexAccessMethod,
    },
    /// PostgreSQL resolves this name before rejecting the form.
    ForeignDataWrapper(&'a str),
    ForeignServer(&'a str),
    Publication(&'a str),
    Subscription(&'a str),
    /// FUNCTION / PROCEDURE / ROUTINE identity, including its PostgreSQL
    /// overload signature.
    Routine {
        kind: RoutineTargetKind,
        identity: RoutineIdentity<'a>,
    },
    /// TYPE name, or DOMAIN name when `domain_only` requires that kind.
    Type {
        name: &'a str,
        domain_only: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityLabelRelationKind {
    Table,
    View,
    MaterializedView,
    Sequence,
    ForeignTable,
}

/// The PostgreSQL object classes accepted by `SECURITY LABEL`. This is kept
/// separate from `COMMENT` because their surface grammars differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityLabelTarget<'a> {
    Aggregate(AggregateIdentity<'a>),
    Relation {
        kind: SecurityLabelRelationKind,
        name: QualName<'a>,
    },
    Column {
        relation: QualName<'a>,
        column: &'a str,
    },
    Routine {
        kind: RoutineTargetKind,
        identity: RoutineIdentity<'a>,
    },
    Database(&'a str),
    Type {
        name: &'a str,
        domain_only: bool,
    },
    EventTrigger(&'a str),
    LargeObject(LargeObjectId),
    ProceduralLanguage(&'a str),
    Publication(&'a str),
    Role(&'a str),
    Schema(&'a str),
    Subscription(&'a str),
    Tablespace(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

/// A tree of set operations over SELECT leaves (INTERSECT binds tighter than
/// UNION/EXCEPT; UNION and EXCEPT are left-associative).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SetTree<'a> {
    Select(&'a Select<'a>),
    Op {
        /// VALUES and explicit UNION ALL differ in automatic cursor scrolling.
        syntax: SetOperationSyntax,
        operator: SetOp,
        all: bool,
        left: &'a SetTree<'a>,
        right: &'a SetTree<'a>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOperationSyntax {
    Explicit,
    Values,
}

/// A set-operation query plus the trailing ORDER BY / LIMIT / OFFSET that apply
/// to the whole combined result.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SetQuery<'a> {
    /// WITH CTEs prefixed to the whole set operation.
    pub with: &'a [Cte<'a>],
    pub body: &'a SetTree<'a>,
    pub order_by: &'a [OrderBy<'a>],
    pub limit: Option<&'a Expr<'a>>,
    pub offset: Option<&'a Expr<'a>>,
    /// `FETCH FIRST n ROWS WITH TIES`: after the limit, also keep rows tying
    /// with the last one on the `ORDER BY` keys.
    pub with_ties: bool,
    /// Trailing `FOR UPDATE`/… clauses. A set operation can never be locked, so
    /// a non-empty list here is rejected at execution; carried only to raise
    /// PostgreSQL's exact error.
    pub locking: &'a [LockClause<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Select<'a> {
    pub items: &'a [SelectItem<'a>],
    pub distinct: bool,
    /// `DISTINCT ON (exprs)`: keep the first row per distinct value of these
    /// expressions (in ORDER BY order). Empty = plain DISTINCT or none.
    pub distinct_on: &'a [&'a Expr<'a>],
    /// The `WINDOW` clause's definitions in written order. PostgreSQL numbers
    /// their sort keys before those of inline `OVER (...)` specifications,
    /// which decides the order its window evaluation leaves rows in.
    pub windows: &'a [&'a WindowSpec<'a>],
    pub from: Option<FromClause<'a>>,
    pub where_clause: Option<&'a Expr<'a>>,
    pub group_by: &'a [&'a Expr<'a>],
    /// Whether duplicate grouping sets are retained (`ALL`, PostgreSQL's
    /// default) or collapsed before aggregation (`DISTINCT`).
    pub grouping_set_quantifier: GroupingSetQuantifier,
    /// Grouping sets for `ROLLUP`/`CUBE`/`GROUPING SETS`. Empty means a plain
    /// `GROUP BY`: one implicit set containing every `group_by` expression.
    pub grouping_sets: &'a [GroupingSet<'a>],
    pub having: Option<&'a Expr<'a>>,
    pub order_by: &'a [OrderBy<'a>],
    pub limit: Option<&'a Expr<'a>>,
    pub offset: Option<&'a Expr<'a>>,
    /// `FETCH FIRST n ROWS WITH TIES`: after the limit, also keep rows tying
    /// with the last one on the `ORDER BY` keys.
    pub with_ties: bool,
    /// Non-recursive `WITH` common table expressions. Expanded into derived
    /// tables before execution; empty after expansion.
    pub with: &'a [Cte<'a>],
    /// When present, this "select" is actually a set-operation query (used in
    /// subquery position): its rows come from `set_body`, and only `order_by`
    /// / `limit` / `offset` above apply. `items`/`from`/etc. are unused.
    pub set_body: Option<&'a SetTree<'a>>,
    /// `FOR UPDATE`/`FOR SHARE`/… row-locking clauses, in written order. Empty
    /// when the query carries none.
    pub locking: &'a [LockClause<'a>],
    /// How the query was written where execution no longer needs it.
    pub written: WrittenQuery<'a>,
    /// The subquery `preprocess_minmax_aggregates` builds for a `min` or
    /// `max` aggregate: its `LIMIT 1` runs over the ordered path the
    /// planner built by hand, so postgres_fdw does not ship it. It holds
    /// the address of the aggregate call it replaces, which identifies the
    /// subquery to `EXPLAIN ANALYZE` wherever the rewrite is built.
    pub minmax_subquery: Option<usize>,
    /// The identity of the query this one rebinds (a `WITH` query's or
    /// view's names substituted), which `EXPLAIN ANALYZE` counts it by.
    pub instrument_origin: Option<u64>,
    /// The share of the rows the planner expects a cursor over this query
    /// level to read.
    pub cursor_fraction: CursorFraction,
}

/// The tuple fraction `standard_planner` takes from a cursor's options:
/// a declared cursor (`CURSOR_OPT_FAST_PLAN`) plans for
/// `cursor_tuple_fraction` of its rows, any other query for all of them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorFraction(f64);

impl Default for CursorFraction {
    fn default() -> Self {
        Self::ALL
    }
}

impl CursorFraction {
    /// Every row (`tuple_fraction` 0).
    pub const ALL: Self = Self(0.0);

    /// A declared cursor's fraction of `cursor_tuple_fraction`: 1 means
    /// every row, and 0 a vanishing share (`1e-10`) that still favors the
    /// fastest start.
    pub fn fast_plan(setting: f64) -> Self {
        if setting >= 1.0 {
            Self::ALL
        } else if setting <= 0.0 {
            Self(1e-10)
        } else {
            Self(setting)
        }
    }

    /// The fraction, 0 for every row.
    pub fn value(self) -> f64 {
        self.0
    }
}

impl Select<'_> {
    /// Whether the query groups its rows without an aggregate: by `GROUP
    /// BY` keys or grouping sets (`GROUP BY ()` is one empty set) or under a
    /// `HAVING`. An aggregate call groups a query too.
    pub(crate) fn groups_rows(&self) -> bool {
        !self.group_by.is_empty() || !self.grouping_sets.is_empty() || self.having.is_some()
    }

    /// The identity `EXPLAIN ANALYZE` counts this subquery's operators by:
    /// its address, for a `min`/`max` subquery its aggregate's, or for a
    /// rebound query the original's.
    pub(crate) fn instrument_identity(&self) -> u64 {
        self.minmax_subquery.map_or_else(
            || {
                self.instrument_origin
                    .unwrap_or(core::ptr::from_ref(self) as usize as u64)
            },
            |aggregate| aggregate as u64,
        )
    }
}

/// The written form of a query level that its executable fields expand,
/// kept so that `pg_get_viewdef` and `pg_get_ruledef` print it as written.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WrittenQuery<'a> {
    /// The level is one row of a `VALUES` list.
    pub values: bool,
    /// `LIMIT ALL`, which executes as no limit.
    pub limit_all: bool,
    /// The `GROUP BY` elements, by position in `group_by`, when the clause
    /// holds grouping sets.
    pub grouping: &'a [GroupingElement<'a>],
    /// The level is a PL/pgSQL expression written with query clauses
    /// (`count(*) FROM t`): its value is its one row's, and a second row is
    /// the procedure's error, not a scalar subquery's.
    pub procedural: bool,
}

impl WrittenQuery<'_> {
    pub const PLAIN: Self = Self {
        values: false,
        limit_all: false,
        grouping: &[],
        procedural: false,
    };
}

/// One written `GROUP BY` element.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GroupingElement<'a> {
    /// One expression, by its position in `group_by`.
    Expression(u16),
    /// A parenthesized list, `(a, b)` or `()`.
    List(&'a [u16]),
    Rollup(&'a [GroupingElement<'a>]),
    Cube(&'a [GroupingElement<'a>]),
    Sets(&'a [GroupingElement<'a>]),
}

impl Select<'_> {
    /// A query level with no items or clauses, for building one field by field.
    pub const EMPTY: Self = Self {
        items: &[],
        distinct: false,
        distinct_on: &[],
        windows: &[],
        from: None,
        where_clause: None,
        group_by: &[],
        grouping_set_quantifier: GroupingSetQuantifier::All,
        grouping_sets: &[],
        having: None,
        order_by: &[],
        limit: None,
        offset: None,
        with_ties: false,
        with: &[],
        set_body: None,
        locking: &[],
        written: WrittenQuery::PLAIN,
        minmax_subquery: None,
        instrument_origin: None,
        cursor_fraction: crate::sql::ast::CursorFraction::ALL,
    };
}

/// A variable-width bitmap over a query's flat `GROUP BY` expression list.
/// Missing high words are zero, which keeps narrow and empty sets compact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupingSet<'a> {
    pub(crate) words: &'a [u64],
}

impl GroupingSet<'_> {
    pub const EMPTY: Self = Self { words: &[] };

    pub(crate) fn contains(self, index: usize) -> bool {
        self.words
            .get(index / u64::BITS as usize)
            .is_some_and(|word| word & (1u64 << (index % u64::BITS as usize)) != 0)
    }

    pub(crate) fn is_empty(self) -> bool {
        self.words.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupingSetQuantifier {
    All,
    Distinct,
}

/// The strength of a `FOR ...` row-locking clause, strongest first (this order
/// is how PostgreSQL combines two clauses naming the same table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockStrength {
    Update,
    NoKeyUpdate,
    Share,
    KeyShare,
}

impl LockStrength {
    /// The clause keyword as PostgreSQL spells it in errors (`FOR UPDATE`, …).
    pub fn keyword(self) -> &'static str {
        match self {
            LockStrength::Update => "FOR UPDATE",
            LockStrength::NoKeyUpdate => "FOR NO KEY UPDATE",
            LockStrength::Share => "FOR SHARE",
            LockStrength::KeyShare => "FOR KEY SHARE",
        }
    }
}

/// What a row-locking clause does when a target row is already locked by another
/// transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockWait {
    /// Block until the lock is released (PostgreSQL's default).
    Wait,
    /// Raise `55P03` rather than wait.
    NoWait,
    /// Omit the locked row from the result.
    SkipLocked,
}

/// PostgreSQL's table-level lock modes, weakest to strongest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TableLockMode {
    AccessShare,
    RowShare,
    RowExclusive,
    ShareUpdateExclusive,
    Share,
    ShareRowExclusive,
    Exclusive,
    AccessExclusive,
}

/// A single `FOR { UPDATE | NO KEY UPDATE | SHARE | KEY SHARE } [OF t, …]
/// [NOWAIT | SKIP LOCKED]` row-locking clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockClause<'a> {
    pub strength: LockStrength,
    /// Tables named in `OF`; empty means every base table in the FROM clause.
    pub of: &'a [&'a str],
    pub wait: LockWait,
}

/// PostgreSQL's materialization directive on one common table expression.
/// Keeping the three grammar states distinct lets execution apply the
/// evaluate-once contract without inferring it from missing syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CteMaterialization {
    Default,
    Materialized,
    NotMaterialized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CteSearchOrder {
    BreadthFirst,
    DepthFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CteSearch<'a> {
    pub order: CteSearchOrder,
    pub columns: &'a [&'a str],
    pub sequence_column: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CteCycle<'a> {
    pub columns: &'a [&'a str],
    pub mark_column: &'a str,
    pub mark: CteCycleMark<'a>,
    pub path_column: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CteCycleMark<'a> {
    Boolean,
    Custom {
        value: &'a Expr<'a>,
        default: &'a Expr<'a>,
    },
}

/// The derived-table alias of the query `INSERT INTO t (a[1]) SELECT ...`
/// assigns subscripted targets from; it cannot be written in SQL.
pub const INSERT_SUBSCRIPT_SOURCE: &str = "*INSERT source*";

/// One `WITH name [(col, ...)] AS (SELECT ...)` common table expression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cte<'a> {
    pub name: &'a str,
    /// Optional output-column rename list (`WITH t(n) AS ...`); empty = none.
    pub columns: &'a [&'a str],
    /// The WITH clause carried the RECURSIVE keyword (a self-referencing body
    /// is executed by fixpoint iteration rather than inline expansion).
    pub recursive: bool,
    pub materialization: CteMaterialization,
    pub search: Option<CteSearch<'a>>,
    pub cycle: Option<CteCycle<'a>>,
    /// The CTE body as a query. For a data-modifying CTE (`dml` is `Some`) this
    /// is a placeholder and unused.
    pub query: &'a Select<'a>,
    /// A data-modifying CTE body (`WITH x AS (INSERT/UPDATE/DELETE ... RETURNING
    /// ...)`): the statement runs exactly once and its RETURNING rows become the
    /// CTE relation. `None` for an ordinary query CTE.
    pub dml: Option<&'a Stmt<'a>>,
}

/// The materialized rows of a recursive CTE, bound during CTE expansion so a
/// `FROM cte_name` reference resolves to a pre-computed row set instead of an
/// inline subquery. Rows are projected-encoded; type, typmod, and collation
/// metadata retain the exact derived-relation state without a storage-layer
/// dependency.
#[derive(Debug, Clone, Copy)]
pub struct MaterializedCte<'a> {
    pub column_names: &'a [&'a str],
    pub column_types: &'a [(i32, i16, i32)],
    pub column_collations: &'a [Collation],
    /// Reusable relation metadata for references with the same effective
    /// column names.
    /// A recursive CTE resolves the same relation once per iteration, so
    /// rebuilding a full PostgreSQL-width definition there would consume the
    /// statement arena in proportion to recursion depth.
    pub(crate) definition: Option<crate::storage::RelationDefinition<'a>>,
    pub(crate) source: MaterializedCteSource<'a>,
}

impl PartialEq for MaterializedCte<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.column_names == other.column_names
            && self.column_types == other.column_types
            && self.column_collations == other.column_collations
            && self.source == other.source
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum MaterializedCteSource<'a> {
    Inline(&'a [&'a [u8]]),
    RecursiveInline(&'a core::sync::atomic::AtomicUsize),
    RecursiveExternal(&'a core::sync::atomic::AtomicUsize),
    /// A data-modifying `WITH` query that runs when its rows are first read.
    Write(WriteQuerySource<'a>),
    /// An ordinary `WITH` query evaluated once, when a scan first reads it,
    /// as PostgreSQL's CTE scan runs it: a query that is never read never
    /// runs, and its calls happen after the main query's earlier ones.
    Deferred(DeferredCteQuery<'a>),
    /// A recursive `WITH` query run an iteration at a time as its readers
    /// pull rows, as PostgreSQL's `Recursive Union` under a CTE scan runs: a
    /// reader that stops (a `LIMIT`) leaves the later iterations unrun.
    Recursive(crate::sql::query::RecursiveCteQuery<'a>),
}

/// The query of a [`MaterializedCteSource::Deferred`] source and the rows
/// its readers pulled so far. The rows live in the statement arena's
/// persistent tail, which per-row rewinds cannot reclaim.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DeferredCteQuery<'a> {
    pub name: &'a str,
    pub tree: &'a SetTree<'a>,
    /// The block of an explained plan the query runs in: its statement's
    /// `CTE name` InitPlan, wherever its rows are first read.
    pub block: crate::sql::query::instrument::BlockId,
    /// The query calls a volatile function, so running it again to reach
    /// rows past an earlier run would evaluate its first rows twice.
    pub volatile: bool,
    /// The query calls a user-defined routine, whose body running again
    /// for rows already returned would repeat its notices.
    pub calls_routines: bool,
    /// The query was analysed with names around its statement (a routine's
    /// variables, or the query levels of a subquery planned on its own),
    /// which only a run pushing rows to its reader can read.
    pub enclosed: bool,
    /// The query reads columns of the query levels around the subquery
    /// whose `WITH` clause holds it, as PostgreSQL's CTE plan takes their
    /// values as parameters: it runs with its reader's enclosing row, and
    /// again for each new query level its readers start.
    pub correlated: bool,
    /// Zero until read, then the address of the persistent store its readers
    /// share (`DeferredCteStore`).
    pub rows: &'a core::sync::atomic::AtomicUsize,
    /// Set for a correlated query: what it reads around the subquery holding
    /// it, and the names this reader resolves past the levels in between.
    pub shadowing: Option<&'a CteShadowing<'a>>,
}

impl<'a> DeferredCteQuery<'a> {
    /// The names this reader resolves past query levels between it and the
    /// level holding the `WITH` clause.
    pub(crate) fn shadowed(&self) -> &'a [ShadowedReference<'a>] {
        self.shadowing.map_or(&[], |shadowing| shadowing.shadowed)
    }

    /// The identity of the subquery whose runs each run a correlated query
    /// once, shared by its readers there.
    pub(crate) fn holder(&self) -> Option<u64> {
        self.shadowing
            .and_then(|shadowing| shadowing.enclosing.holder())
    }
}

/// What a correlated `WITH` query reads around the subquery holding it, and
/// the names one of its readers resolves past the query levels between them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CteShadowing<'a> {
    pub enclosing: &'a crate::sql::query::CteEnclosing<'a>,
    pub shadowed: &'a [ShadowedReference<'a>],
}

/// A name a correlated `WITH` query reads from the query levels around the
/// subquery holding it, which `levels` query levels between one of its
/// readers and that subquery answer too. PostgreSQL binds the name when it
/// analyses the `WITH` query, before those levels exist, so the reader
/// resolves it past them (see [`crate::sql::eval::ShadowedEnclosing`]). A
/// whole-row reference is spelled as an unqualified name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShadowedReference<'a> {
    pub qualifier: Option<&'a str>,
    pub name: &'a str,
    pub levels: u32,
}

/// A data-modifying `WITH` query bound into one statement attempt. The
/// statement that owns `with` and its parameters outlives every attempt and
/// every pending run of the query, so the run can borrow them again.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WriteQuerySource<'a> {
    pub with: &'a [Cte<'a>],
    pub index: usize,
    pub params: (usize, usize),
    /// The block of an explained plan the query runs in: its statement's
    /// `CTE name` InitPlan, wherever it is first read.
    pub block: crate::sql::query::instrument::BlockId,
}

#[derive(Clone, Copy)]
pub(crate) struct MaterializedCteInlineSource {
    pub address: usize,
    pub length: usize,
}

impl PartialEq for MaterializedCteSource<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Inline(left), Self::Inline(right)) => left == right,
            (Self::RecursiveInline(left), Self::RecursiveInline(right)) => {
                core::ptr::eq(left, right)
            }
            (Self::RecursiveExternal(left), Self::RecursiveExternal(right)) => {
                core::ptr::eq(left, right)
            }
            (Self::Write(left), Self::Write(right)) => {
                core::ptr::eq(left.with, right.with) && left.index == right.index
            }
            (Self::Deferred(left), Self::Deferred(right)) => core::ptr::eq(left.rows, right.rows),
            (Self::Recursive(left), Self::Recursive(right)) => left.same_query(&right),
            _ => false,
        }
    }
}

/// Which calls [`Expr::contains_call`] looks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CallScope {
    Any,
    Routines,
}

impl Expr<'_> {
    /// A `ROW(...)` or `(a, b, ...)` constructor. PostgreSQL compares two of
    /// these field by field with SQL-standard NULL semantics, while every
    /// other composite comparison uses the record operators.
    pub(crate) fn is_row_constructor(&self) -> bool {
        matches!(
            self,
            Expr::Call {
                kind: CallKind::SqlSyntax,
                name,
                ..
            } if name.eq_ignore_ascii_case("row")
        )
    }

    /// Whether this is a written or already folded constant value.
    pub(crate) const fn is_literal_constant(&self) -> bool {
        matches!(
            self,
            Expr::Null
                | Expr::Bool(_)
                | Expr::Int(_)
                | Expr::Float(_)
                | Expr::NumericLit(_)
                | Expr::Str(_)
                | Expr::BitLit(_)
                | Expr::BoundLiteral { .. }
        )
    }

    /// Whether PostgreSQL's planner folds this expression to a constant, as
    /// it does a literal, a parameter of a custom plan, and operators and
    /// casts over them.
    pub(crate) fn folds_to_constant(&self) -> bool {
        match self {
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::Param(_)
            | Expr::BoundLiteral { .. } => true,
            Expr::Unary { operand, .. }
            | Expr::Cast { operand, .. }
            | Expr::Collate { operand, .. } => operand.folds_to_constant(),
            Expr::Binary { left, right, .. } => {
                left.folds_to_constant() && right.folds_to_constant()
            }
            // `textlike` and its kin are immutable, so a pattern match of
            // constants folds too.
            Expr::Like {
                operand,
                pattern,
                escape,
                ..
            } => {
                operand.folds_to_constant()
                    && pattern.folds_to_constant()
                    && escape.is_none_or(|escape| escape.folds_to_constant())
            }
            _ => false,
        }
    }
}

impl<'a> MaterializedCte<'a> {
    /// The query of a `WITH` query that reads the levels around the
    /// subquery holding it, which its readers run with their enclosing row.
    pub(crate) fn correlated_query(&self) -> Option<&'a SetTree<'a>> {
        match self.source {
            MaterializedCteSource::Deferred(query) if query.correlated => Some(query.tree),
            MaterializedCteSource::Recursive(query) => query.correlated_terms(),
            _ => None,
        }
    }

    /// The names this reader of a correlated query resolves past query
    /// levels between it and the level holding the `WITH` clause.
    pub(crate) fn shadowed(&self) -> &'a [ShadowedReference<'a>] {
        match self.source {
            MaterializedCteSource::Deferred(query) => query.shadowed(),
            MaterializedCteSource::Recursive(query) => query.shadowed(),
            _ => &[],
        }
    }

    pub(crate) fn rows(&self) -> &'a [&'a [u8]] {
        match self.source {
            MaterializedCteSource::Inline(rows) => rows,
            MaterializedCteSource::RecursiveInline(source) => inline_rows(source),
            MaterializedCteSource::Recursive(query) => query.completed_rows(),
            // Only a read runs the query; see `read_rows`.
            MaterializedCteSource::Write(_)
            | MaterializedCteSource::Deferred(_)
            | MaterializedCteSource::RecursiveExternal(_) => &[],
        }
    }

    /// The rows a scan reads. A data-modifying `WITH` query runs here, when its
    /// rows are first read, as PostgreSQL's CTE scan runs it.
    pub(crate) fn read_rows(
        &self,
        arena: &'a crate::mem::arena::Arena,
        query: Option<crate::sql::query::DeferredCteRead<'_, 'a>>,
    ) -> Result<&'a [&'a [u8]], crate::sql::SqlError> {
        match self.source {
            MaterializedCteSource::Write(source) => {
                crate::sql::query::read_write_query(&source, arena)
            }
            MaterializedCteSource::Deferred(deferred) => {
                crate::sql::query::read_deferred_cte(deferred, arena, query)
            }
            MaterializedCteSource::Recursive(recursive) => recursive.read_all(arena, query),
            _ => Ok(self.rows()),
        }
    }

    pub(crate) fn external_run(&self) -> Option<crate::sql::external::ExternalRun> {
        match self.source {
            MaterializedCteSource::RecursiveExternal(address) => {
                let address = address.load(core::sync::atomic::Ordering::Relaxed);
                if address == 0 {
                    None
                } else {
                    // Each address names an immutable arena-owned run value.
                    Some(unsafe { *(address as *const crate::sql::external::ExternalRun) })
                }
            }
            MaterializedCteSource::Recursive(query) => query.completed_run(),
            MaterializedCteSource::Inline(_)
            | MaterializedCteSource::RecursiveInline(_)
            | MaterializedCteSource::Write(_)
            | MaterializedCteSource::Deferred(_) => None,
        }
    }
}

fn inline_rows<'a>(source: &core::sync::atomic::AtomicUsize) -> &'a [&'a [u8]] {
    let source = source.load(core::sync::atomic::Ordering::Relaxed);
    if source == 0 {
        return &[];
    }
    // The selector names one immutable arena-owned descriptor, so an update
    // cannot expose a pointer/length from different rows.
    let source = unsafe { &*(source as *const MaterializedCteInlineSource) };
    unsafe { core::slice::from_raw_parts(source.address as *const &'a [u8], source.length) }
}

/// A base table plus a chain of joins (nested-loop order).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FromClause<'a> {
    /// (table name, optional alias).
    pub base: TableRef<'a>,
    pub joins: &'a [Join<'a>],
}

/// Whether a relation source includes its inheritance/partition descendants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationInheritance {
    Descendants,
    Only,
}

/// The built-in PostgreSQL sampling methods pos3ql can execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableSampleMethod {
    System,
    Bernoulli,
}

/// A relation's typed `TABLESAMPLE` clause.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TableSample<'a> {
    pub method: TableSampleMethod,
    pub percentage: &'a Expr<'a>,
    pub repeatable: Option<&'a Expr<'a>>,
}

/// Source provenance does not participate in SQL expression equality. Runtime
/// plan keys must extract the actual offset, never compare this annotation.
#[derive(Debug, Clone, Copy)]
pub struct SourcePosition {
    offset: Option<usize>,
    /// The node is one part of a single grammar construct the parser
    /// expanded (`BETWEEN`'s connective), which PostgreSQL's grammar does not
    /// merge into a surrounding `AND`/`OR` list.
    expanded: bool,
}

impl SourcePosition {
    pub const UNKNOWN: Self = Self::new(None);
    pub const fn new(offset: Option<usize>) -> Self {
        Self {
            offset,
            expanded: false,
        }
    }
    pub const fn get(self) -> Option<usize> {
        self.offset
    }
    /// This position, marking its node as an expanded grammar construct.
    pub const fn expanded(self) -> Self {
        Self {
            expanded: true,
            ..self
        }
    }
    pub const fn is_expanded(self) -> bool {
        self.expanded
    }
}

impl PartialEq for SourcePosition {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}
impl Eq for SourcePosition {}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TableRef<'a> {
    /// Optional schema qualifier (pg_catalog / information_schema / public).
    pub schema: Option<&'a str>,
    pub table: &'a str,
    pub alias: Option<&'a str>,
    /// Derived table: `FROM (SELECT ...) alias`. When set, `table` is empty and
    /// `alias` is the (required) correlation name.
    pub subquery: Option<&'a Select<'a>>,
    /// Table function: `FROM func(args) alias`. When set, `table` is the
    /// function name and these are its argument expressions.
    pub func_args: Option<&'a [&'a Expr<'a>]>,
    /// Empty for positional function sources; otherwise parallel to
    /// `func_args`. The parser constructs both together.
    pub func_argument_names: &'a [Option<&'a str>],
    /// The last function-source argument is an already-packed array.
    pub func_variadic: bool,
    /// Actual function-name token offset in the owning SQL source.
    pub func_source_position: SourcePosition,
    /// `ROWS FROM (f(...), g(...))`: each entry is a function-only table
    /// reference. The outer source owns the shared alias and ordinality, so a
    /// parsed table source is either one function or one non-empty function
    /// group, never both.
    pub rows_from: Option<&'a [TableRef<'a>]>,
    /// Column-alias list (`alias(c1, c2, ...)`): renames leading output columns.
    pub col_alias: Option<&'a [&'a str]>,
    /// Default inheritance traversal or explicit `ONLY` selection.
    pub inheritance: RelationInheritance,
    /// Sampling applies only to a physical table or materialized view.
    pub sample: Option<TableSample<'a>>,
    /// Materialized recursive-CTE reference: when set, this FROM item reads the
    /// pre-computed row set instead of a table or subquery.
    pub cte: Option<&'a MaterializedCte<'a>>,
    /// `func(args) WITH ORDINALITY`: append a 1-based `bigint` ordinality column
    /// to a table function's output. Only valid on a table-function FROM item.
    pub with_ordinality: bool,
    /// `LATERAL (subquery)` / `LATERAL func(...)`: the FROM item may reference
    /// columns of the FROM items to its left, and is re-evaluated per outer row.
    pub lateral: bool,
    /// Role slot whose privileges apply to this physical relation reference.
    /// Set only by stored-view expansion; ordinary parsed references use the
    /// current effective role.
    pub authorization_role: Option<u16>,
    /// Catalog slot pinned by stored-query dependency expansion. Parsed SQL
    /// never sets this; it prevents a captured relation from being rebound or
    /// rejected by the executing session's namespace visibility rules.
    pub bound_table: Option<u16>,
    /// Source view retained across expansion so projected column privileges
    /// remain enforceable after its body becomes a derived table.
    pub view_access: Option<u16>,
    /// A parenthesized join, `(a JOIN b ON ...)`, runs as the derived table
    /// in `subquery`. Unaliased, its member tables (and `USING` aliases)
    /// stay addressable by these names outside it: the subquery's output is
    /// the join's own columns, then each member's columns (`m.*`), then one
    /// `num_nulls(m)` per table member marking whether that member was
    /// null-extended. An alias hides the members, which then only name
    /// what an error reports as out of reach, and the output is the join's
    /// own columns.
    pub join_members: Option<&'a [JoinMember<'a>]>,
}

/// A name a parenthesized join exposes to its enclosing FROM clause.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JoinMember<'a> {
    pub name: &'a str,
    /// A `USING (...) AS alias` name qualifies merged columns only; it has
    /// no row presence of its own.
    pub using_alias: bool,
}

impl TableRef<'_> {
    pub const fn is_function_source(&self) -> bool {
        self.func_args.is_some() || self.rows_from.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Join<'a> {
    pub table: TableRef<'a>,
    pub kind: JoinKind,
    /// ON condition; None for CROSS JOIN and for USING/NATURAL joins (whose
    /// equality predicate is synthesized at plan time, where the joined
    /// tables' columns are known).
    pub on: Option<&'a Expr<'a>>,
    /// Typed `USING` clause. Keeping its optional alias inside the clause
    /// makes an alias without merged columns unrepresentable.
    pub using: Option<JoinUsing<'a>>,
    /// NATURAL join: the using-column list is every common column name,
    /// resolved at plan time.
    pub natural: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JoinUsing<'a> {
    /// Each name resolves once on the left join tree and once on the right.
    pub columns: &'a [&'a str],
    /// Qualifies only the merged columns and shares the table-alias namespace.
    pub alias: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
    /// A comma in the FROM list: a cross join that also starts a new FROM
    /// item, so later USING, NATURAL and ON clauses cannot see the tables
    /// before it.
    Comma,
    /// A `WHERE` clause's `EXISTS` or `IN` subquery pulled up into the
    /// query (PostgreSQL's `pull_up_sublinks`): each left row is returned
    /// once when some right row satisfies the condition. The parser never
    /// produces it, and the right item's columns answer only qualified
    /// references.
    Semi,
    /// A pulled-up `NOT EXISTS` subquery: each left row is returned when no
    /// right row satisfies the condition.
    Anti,
}

impl JoinKind {
    /// Whether the join pairs every left row with every right row.
    pub const fn is_cross(self) -> bool {
        matches!(self, Self::Cross | Self::Comma)
    }

    /// Whether the join keeps unmatched rows of its right side, so a
    /// `LATERAL` right side cannot read its left side.
    pub const fn is_right_or_full(self) -> bool {
        matches!(self, Self::Right | Self::Full)
    }

    /// Whether the join is a pulled-up subquery's: its right item only
    /// decides which left rows are returned.
    pub const fn is_semi_or_anti(self) -> bool {
        matches!(self, Self::Semi | Self::Anti)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SelectItem<'a> {
    /// `*`, with the position of the star where the statement was parsed.
    Wildcard(SourcePosition),
    /// `t.*`: every column of the named FROM item (its own copies, even for
    /// USING/NATURAL-merged columns).
    TableWildcard(&'a str),
    /// `(expr).*`: expand a record-valued expression into its fields as
    /// separate columns (`(ROW(1,2)).*`, `(json_each(j)).*`, `(t).*`).
    RecordStar(&'a Expr<'a>),
    Expr {
        expression: &'a Expr<'a>,
        alias: Option<&'a str>,
    },
}

/// A window function's resolved `OVER` clause.
#[derive(Debug, Clone, Copy)]
pub struct WindowSpec<'a> {
    /// The `WINDOW` clause name this specification was defined under, which
    /// `OVER name` keeps for deparsing.
    pub name: Option<&'a str>,
    /// The window an `OVER (base ...)` or `AS (base ...)` copy extends.
    pub base: Option<&'a str>,
    /// A copy took its `ORDER BY` from `base`.
    pub copied_order: bool,
    pub partition_by: &'a [&'a Expr<'a>],
    pub order_by: &'a [OrderBy<'a>],
    /// Explicit `ROWS`/`RANGE`/`GROUPS` frame; None = the default frame
    /// (`RANGE UNBOUNDED PRECEDING AND CURRENT ROW`).
    pub frame: Option<WindowFrame<'a>>,
}

/// Names only record how the specification was written; two specifications
/// that partition, order and frame rows alike evaluate alike.
impl PartialEq for WindowSpec<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.partition_by == other.partition_by
            && self.order_by == other.order_by
            && self.frame == other.frame
    }
}

/// An explicit window frame clause.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowFrame<'a> {
    pub units: FrameUnits,
    /// Written as `BETWEEN start AND end`; otherwise `end` is the implied
    /// `CURRENT ROW`.
    pub between: bool,
    pub start: FrameBound<'a>,
    pub end: FrameBound<'a>,
    pub exclusion: FrameExclusion,
}

/// The frame's `EXCLUDE` clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameExclusion {
    /// `EXCLUDE NO OTHERS` (the default): nothing removed.
    NoOthers,
    /// `EXCLUDE CURRENT ROW`.
    CurrentRow,
    /// `EXCLUDE GROUP`: the current row and its ORDER BY peers.
    Group,
    /// `EXCLUDE TIES`: the peers but not the current row itself.
    Ties,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameUnits {
    Rows,
    Range,
    Groups,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FrameBound<'a> {
    UnboundedPreceding,
    Preceding(&'a Expr<'a>),
    CurrentRow,
    Following(&'a Expr<'a>),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrderBy<'a> {
    pub expression: &'a Expr<'a>,
    pub descending: bool,
    /// NULLs sort first. PostgreSQL's default is NULLS LAST for ASC and
    /// NULLS FIRST for DESC.
    pub nulls_first: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreateTable<'a> {
    pub name: QualName<'a>,
    pub columns: &'a [ColumnDef<'a>],
    /// Table-level constraints (multi-column PK/UNIQUE, CHECK, FOREIGN KEY),
    /// plus column-level CHECK/REFERENCES desugared into this list.
    pub constraints: &'a [TableConstraint<'a>],
    /// `LIKE source [INCLUDING ...]` elements, expanded against the catalog
    /// when the statement runs.
    pub likes: &'a [LikeClause<'a>],
    /// The table's partitioning role.  This is structured at parse time so
    /// execution never needs to reinterpret a SQL fragment as a bound.
    pub partition: PartitionClause<'a>,
    /// PostgreSQL table inheritance or typed-table membership. The executor
    /// rejects these closed states until it can preserve their scan and
    /// dependency semantics through durable storage.
    pub membership: TableMembership<'a>,
    /// Relation persistence requested by the client. Temporary tables are the
    /// only variant excluded from object-native durable storage.
    pub persistence: RelationPersistence,
    /// Transaction-end behavior. PostgreSQL only permits non-default actions
    /// on temporary tables.
    pub on_commit: OnCommitAction,
    /// The PostgreSQL table access method, resolved before storage mutation.
    pub access_method: TableAccessMethod<'a>,
    /// An explicit relation tablespace. `None` selects the database default.
    pub tablespace: Option<&'a str>,
    /// Heap storage options. They are parsed as a closed state rather than
    /// accepted as inert catalog text.
    pub storage_options: RelationStorageOptions<'a>,
    pub if_not_exists: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TableMembership<'a> {
    None,
    Inherits(&'a [QualName<'a>]),
    OfType(QualName<'a>),
}

/// One storage parameter as written: `[namespace.]name [= value]`, the value
/// as PostgreSQL's `defGetString` gives it (an integer constant normalized, a
/// keyword or unquoted name folded, anything else as written). Which names
/// and values a relation accepts is checked when the statement runs, in the
/// order written, as PostgreSQL validates them against the relation's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrittenReloption<'a> {
    pub namespace: Option<&'a str>,
    pub name: &'a str,
    pub value: Option<&'a str>,
}

/// A `WITH (...)`, `SET (...)` or `RESET (...)` list of storage parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelationStorageOptions<'a> {
    pub written: &'a [WrittenReloption<'a>],
}

impl RelationStorageOptions<'_> {
    pub const DEFAULT: Self = Self { written: &[] };

    pub const fn is_empty(self) -> bool {
        self.written.is_empty()
    }
}

/// Parsed access-method spelling; only an executable variant can reach a
/// durable relation definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAccessMethod<'a> {
    /// No `USING` clause: a partitioned table records none, and any other
    /// table takes its partition parent's or `default_table_access_method`.
    Unspecified,
    Heap,
    /// A syntactically valid access-method name whose catalog resolution is
    /// deferred to execution. It cannot reach storage unless it resolves to
    /// one of the executable variants above.
    Named(&'a str),
}

/// The relation metadata accepted before the AS query of a table-producing
/// command. Keeping it whole avoids a parser/executor boundary where one
/// option can be carried without the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableAsOptions<'a> {
    pub access_method: TableAccessMethod<'a>,
    pub tablespace: Option<&'a str>,
    pub storage_options: RelationStorageOptions<'a>,
    pub on_commit: OnCommitAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnCommitAction {
    PreserveRows,
    DeleteRows,
    Drop,
}

impl<'a> TableAsOptions<'a> {
    pub const DEFAULT: Self = Self {
        access_method: TableAccessMethod::Heap,
        tablespace: None,
        storage_options: RelationStorageOptions::DEFAULT,
        on_commit: OnCommitAction::PreserveRows,
    };
}

/// PostgreSQL's table-persistence grammar, parsed before execution decides
/// whether the object-native durability contract can realize it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationPersistence {
    Permanent,
    Unlogged,
    Temporary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnStorage {
    Plain,
    External,
    Extended,
    Main,
}

impl ColumnStorage {
    pub const fn code(self) -> u8 {
        match self {
            Self::Plain => b'p',
            Self::External => b'e',
            Self::Extended => b'x',
            Self::Main => b'm',
        }
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            b'p' => Some(Self::Plain),
            b'e' => Some(Self::External),
            b'x' => Some(Self::Extended),
            b'm' => Some(Self::Main),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnCompression {
    Default,
    Pglz,
    Lz4,
}

impl ColumnCompression {
    pub const fn code(self) -> u8 {
        match self {
            Self::Default => 0,
            Self::Pglz => b'p',
            Self::Lz4 => b'l',
        }
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Default),
            b'p' => Some(Self::Pglz),
            b'l' => Some(Self::Lz4),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PartitionClause<'a> {
    None,
    By {
        strategy: PartitionStrategy,
        columns: &'a [&'a str],
    },
    Of {
        parent: QualName<'a>,
        bound: PartitionBound<'a>,
        subpartition: Option<PartitionBy<'a>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PartitionBy<'a> {
    pub strategy: PartitionStrategy,
    pub columns: &'a [&'a str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionStrategy {
    Range,
    List,
    Hash,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PartitionBound<'a> {
    /// `DEFAULT`, at its keyword (PostgreSQL's bound location).
    Default { location: SourcePosition },
    /// `FROM (...) TO (...)`, at its `FROM`.
    Range {
        from: &'a [&'a Expr<'a>],
        to: &'a [&'a Expr<'a>],
        location: SourcePosition,
    },
    /// `IN (...)`, at its `IN`.
    List {
        values: &'a [&'a Expr<'a>],
        location: SourcePosition,
    },
    /// `WITH (MODULUS m, REMAINDER r)`, at its `WITH`. The grammar takes
    /// unsigned integer constants only.
    Hash {
        modulus: i32,
        remainder: i32,
        location: SourcePosition,
    },
}

/// One `LIKE source [INCLUDING ...]` element of a `CREATE TABLE`. The copied
/// columns always carry their name, type and NOT NULL; each flag adds one more
/// group, exactly as PostgreSQL splits them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LikeClause<'a> {
    /// How many of `CreateTable::columns` precede this element, so
    /// `(z int, LIKE src, w text)` keeps PostgreSQL's column order.
    pub at: usize,
    pub source: QualName<'a>,
    /// `INCLUDING DEFAULTS`.
    pub defaults: bool,
    /// `INCLUDING CONSTRAINTS` — CHECK constraints. NOT NULL is not part of
    /// this group; it always copies.
    pub constraints: bool,
    /// `INCLUDING INDEXES` — PRIMARY KEY, UNIQUE, and secondary indexes.
    pub indexes: bool,
    /// `INCLUDING IDENTITY` — the auto-increment flag.
    pub identity: bool,
    /// `INCLUDING GENERATED` — the STORED generation expression; without it a
    /// generated column is copied as a plain column.
    pub generated: bool,
    /// `INCLUDING STORAGE` — the source column's TOAST storage policy.
    pub storage: bool,
    /// `INCLUDING COMPRESSION` — the source column's compression policy.
    pub compression: bool,
    /// `INCLUDING COMMENTS` — comments on copied catalog objects.
    pub comments: bool,
    /// `INCLUDING STATISTICS` — extended statistics definitions.
    pub statistics: bool,
}

/// A finite PostgreSQL `n_distinct` override. Negative values express a row
/// fraction and must not be below `-1`; non-negative values are exact counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatisticsDistinct(u32);

impl StatisticsDistinct {
    pub fn new(value: f64) -> Option<Self> {
        let value = value as f32;
        (value.is_finite() && value >= -1.0).then_some(Self(value.to_bits()))
    }

    pub fn value(self) -> f64 {
        f64::from(f32::from_bits(self.0))
    }

    const fn bits(self) -> u32 {
        self.0
    }

    fn from_bits(bits: u32) -> Option<Self> {
        let value = f32::from_bits(bits);
        (value.is_finite() && value >= -1.0).then_some(Self(bits))
    }
}

/// The two PostgreSQL per-column statistics overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnStatisticsOptions(u64);

impl ColumnStatisticsOptions {
    // PostgreSQL rejects NaN, so one canonical NaN payload is a compact,
    // unrepresentable-value sentinel for an absent override.
    const ABSENT: u32 = 0x7fc0_0000;
    pub const DEFAULT: Self = Self(((Self::ABSENT as u64) << 32) | Self::ABSENT as u64);

    const fn low(self) -> u32 {
        self.0 as u32
    }

    const fn high(self) -> u32 {
        (self.0 >> 32) as u32
    }

    fn replace_low(&mut self, value: u32) {
        self.0 = (self.0 & !u64::from(u32::MAX)) | u64::from(value);
    }

    fn replace_high(&mut self, value: u32) {
        self.0 = (self.0 & u64::from(u32::MAX)) | (u64::from(value) << 32);
    }

    pub fn n_distinct(self) -> Option<StatisticsDistinct> {
        if self.low() != Self::ABSENT {
            Some(StatisticsDistinct(self.low()))
        } else {
            None
        }
    }

    pub fn n_distinct_inherited(self) -> Option<StatisticsDistinct> {
        if self.high() != Self::ABSENT {
            Some(StatisticsDistinct(self.high()))
        } else {
            None
        }
    }

    pub fn set_n_distinct(&mut self, value: StatisticsDistinct) {
        self.replace_low(value.bits());
    }

    pub fn set_n_distinct_inherited(&mut self, value: StatisticsDistinct) {
        self.replace_high(value.bits());
    }

    pub fn reset_n_distinct(&mut self) {
        self.replace_low(Self::ABSENT);
    }

    pub fn reset_n_distinct_inherited(&mut self) {
        self.replace_high(Self::ABSENT);
    }

    pub(crate) fn encoded(self) -> (u8, u32, u32) {
        (
            u8::from(self.low() != Self::ABSENT) | (u8::from(self.high() != Self::ABSENT) << 1),
            if self.low() == Self::ABSENT {
                0
            } else {
                self.low()
            },
            if self.high() == Self::ABSENT {
                0
            } else {
                self.high()
            },
        )
    }

    pub(crate) fn decode(present: u8, n_distinct: u32, n_distinct_inherited: u32) -> Option<Self> {
        if present & !3 != 0
            || (present & 1 != 0 && StatisticsDistinct::from_bits(n_distinct).is_none())
            || (present & 2 != 0 && StatisticsDistinct::from_bits(n_distinct_inherited).is_none())
            || (present & 1 == 0 && n_distinct != 0)
            || (present & 2 == 0 && n_distinct_inherited != 0)
        {
            return None;
        }
        let mut result = Self::DEFAULT;
        if present & 1 != 0 {
            result.replace_low(n_distinct);
        }
        if present & 2 != 0 {
            result.replace_high(n_distinct_inherited);
        }
        Some(result)
    }
}

/// Names selected by `ALTER COLUMN ... RESET (...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnStatisticsOptionNames {
    pub n_distinct: bool,
    pub n_distinct_inherited: bool,
}

impl ColumnStatisticsOptionNames {
    pub const DEFAULT: Self = Self {
        n_distinct: false,
        n_distinct_inherited: false,
    };
}

/// A table-level constraint, or a column-level constraint desugared to name
/// its single column. `source_position` is where the constraint was written
/// (its `CONSTRAINT name` prefix when named), which PostgreSQL's errors about
/// the constraint point at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TableConstraint<'a> {
    PrimaryKey {
        source_position: SourcePosition,
        name: Option<&'a str>,
        columns: &'a [&'a str],
        timing: ConstraintTiming,
    },
    Unique {
        source_position: SourcePosition,
        name: Option<&'a str>,
        columns: &'a [&'a str],
        timing: ConstraintTiming,
        nulls_not_distinct: bool,
    },
    Check {
        source_position: SourcePosition,
        name: Option<&'a str>,
        expression: &'a Expr<'a>,
        /// Source text of the predicate, stored durably and re-parsed at
        /// enforcement time.
        text: &'a str,
        validation: ConstraintValidation,
        /// `NO INHERIT`: the constraint stays local to its table.
        no_inherit: bool,
    },
    ForeignKey {
        source_position: SourcePosition,
        name: Option<&'a str>,
        columns: &'a [&'a str],
        parent: QualName<'a>,
        /// Referenced columns; empty means "the parent's primary key".
        parent_cols: &'a [&'a str],
        on_delete: FkAction,
        /// The referencing columns `ON DELETE SET NULL (...)` or `SET
        /// DEFAULT (...)` changes; empty means all of them.
        delete_set_columns: &'a [&'a str],
        on_update: FkAction,
        timing: ConstraintTiming,
        validation: ConstraintValidation,
    },
    /// PostgreSQL 18's table-level `NOT NULL column`.
    NotNull {
        source_position: SourcePosition,
        name: Option<&'a str>,
        column: &'a str,
        /// `NOT VALID` written where it leaves the constraint unvalidated
        /// (`ALTER TABLE ... ADD`); CREATE TABLE validates it.
        not_valid: bool,
        /// `NO INHERIT`: the constraint stays local to its table.
        no_inherit: bool,
    },
    Exclusion {
        source_position: SourcePosition,
        name: Option<&'a str>,
        /// The access method enforcing the constraint (`USING`, B-tree by
        /// default).
        method: IndexAccessMethod,
        elements: &'a [ExclusionElementSpec<'a>],
        predicate: Option<&'a Expr<'a>>,
        predicate_text: Option<&'a str>,
        timing: ConstraintTiming,
    },
}

impl TableConstraint<'_> {
    pub const fn source_position(&self) -> SourcePosition {
        match self {
            Self::PrimaryKey {
                source_position, ..
            }
            | Self::Unique {
                source_position, ..
            }
            | Self::Check {
                source_position, ..
            }
            | Self::ForeignKey {
                source_position, ..
            }
            | Self::NotNull {
                source_position, ..
            }
            | Self::Exclusion {
                source_position, ..
            } => *source_position,
        }
    }
}

/// The transaction-local check mode selected by a constraint definition or
/// `SET CONSTRAINTS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintMode {
    Immediate,
    Deferred,
}

/// A constraint is either permanently immediate or has an explicit initial
/// mode. This prevents `INITIALLY DEFERRED` from existing independently of
/// `DEFERRABLE` after parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintTiming {
    NotDeferrable,
    Deferrable(ConstraintMode),
}

impl ConstraintTiming {
    pub const fn is_deferrable(self) -> bool {
        matches!(self, Self::Deferrable(_))
    }

    pub const fn initially_deferred(self) -> bool {
        matches!(self, Self::Deferrable(ConstraintMode::Deferred))
    }
}

/// Validation and enforcement cannot form the contradictory state "validated
/// but not enforced".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintValidation {
    EnforcedValidated,
    EnforcedNotValid,
    NotEnforced,
}

impl ConstraintValidation {
    pub const fn enforced(self) -> bool {
        !matches!(self, Self::NotEnforced)
    }

    pub const fn validated(self) -> bool {
        matches!(self, Self::EnforcedValidated)
    }
}

/// `ALL` is a semantic selector, not a constraint named `all`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintTargets<'a> {
    All,
    Named(&'a [QualName<'a>]),
}

/// A MIN/MAXVALUE option, three-valued so ALTER SEQUENCE can tell "left alone"
/// (`Unset`) from "reset to the type default" (`NoBound`) from an explicit value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeqBound {
    Unset,
    NoBound,
    Value(i64),
}

/// Parsed CREATE/ALTER SEQUENCE options, each `None`/`Unset` when the clause was
/// omitted. The executor computes defaults and validates; for ALTER an omitted
/// option keeps the sequence's current setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeqOptions<'a> {
    /// AS <type> — the raw type name (`smallint`/`integer`/`bigint` and aliases).
    pub data_type: Option<&'a str>,
    pub increment: Option<i64>,
    pub min_value: SeqBound,
    pub max_value: SeqBound,
    pub start: Option<i64>,
    pub cache: Option<i64>,
    /// Some(true) = CYCLE, Some(false) = NO CYCLE, None = unspecified.
    pub cycle: Option<bool>,
    /// None = no RESTART clause; Some(None) = RESTART (to start value);
    /// Some(Some(n)) = RESTART WITH n. (ALTER only.)
    pub restart: Option<Option<i64>>,
    /// None = omitted; Some(None) = OWNED BY NONE; Some(Some(owner)) assigns
    /// the sequence to a table column.
    pub owned_by: Option<Option<SeqOwner<'a>>>,
}

/// One `ALTER SEQUENCE` action after its target has been parsed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlterSequenceAction<'a> {
    Options(SeqOptions<'a>),
    RenameTo(&'a str),
    SetSchema(&'a str),
    SetPersistence(RelationPersistence),
    /// `ALTER TABLE` subcommands; a sequence takes only `SET LOGGED` and
    /// `SET UNLOGGED`, which parse as [`Self::SetPersistence`] alone.
    TableActions(&'a [AlterAction<'a>]),
}

impl<'a> SeqOptions<'a> {
    pub const EMPTY: SeqOptions<'a> = SeqOptions {
        data_type: None,
        increment: None,
        min_value: SeqBound::Unset,
        max_value: SeqBound::Unset,
        start: None,
        cache: None,
        cycle: None,
        restart: None,
        owned_by: None,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeqOwner<'a> {
    pub table: QualName<'a>,
    pub column: &'a str,
}

/// A `CREATE DOMAIN name [AS] basetype[(typmod)] [constraint...]`. The base
/// type name and its typmod are raw (resolved in exec); constraint predicate
/// and default expressions are raw source text, re-parsed when enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainNullability<'a> {
    Unspecified,
    Nullable,
    NotNull { name: Option<&'a str> },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreateDomain<'a> {
    pub name: QualName<'a>,
    pub base_type: &'a str,
    pub base_type_mod: i32,
    pub nullability: DomainNullability<'a>,
    pub default_text: Option<&'a str>,
    pub checks: &'a [DomainCheck<'a>],
    /// The collation `COLLATE` selected; without one the base type's applies.
    pub collation: Option<ParsedCollation<'a>>,
    /// Where the base type is written, which positions a collation the base
    /// type cannot have.
    pub base_type_position: SourcePosition,
}

/// An input-capable routine parameter either requires a call argument or owns
/// a parsed default. Keeping `VARIADIC` separate prevents an INOUT/OUT
/// parameter from accidentally acquiring variadic call semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineArgumentMode<'a> {
    In { default_text: Option<&'a str> },
    Out,
    InOut { default_text: Option<&'a str> },
    Variadic { default_text: Option<&'a str> },
}

impl<'a> RoutineArgumentMode<'a> {
    pub const fn is_input(self) -> bool {
        !matches!(self, Self::Out)
    }

    pub const fn is_output(self) -> bool {
        matches!(self, Self::Out | Self::InOut { .. })
    }

    pub const fn default_text(self) -> Option<&'a str> {
        match self {
            Self::In { default_text }
            | Self::InOut { default_text }
            | Self::Variadic { default_text } => default_text,
            Self::Out => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineArgument<'a> {
    pub mode: RoutineArgumentMode<'a>,
    /// PostgreSQL permits unnamed input and output parameters. Absence is a
    /// distinct state rather than an empty identifier accepted by accident.
    pub name: Option<&'a str>,
    pub type_name: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineResultColumn<'a> {
    pub name: &'a str,
    pub type_name: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AggregateArgument<'a> {
    pub name: &'a str,
    pub type_name: &'a str,
    pub variadic: bool,
}

/// The syntactic aggregate kind determines which arguments are accumulated.
/// Keeping the alternatives distinct prevents ordinary aggregates from
/// acquiring direct arguments or hypothetical semantics later in execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateArguments<'a> {
    Normal(&'a [AggregateArgument<'a>]),
    OrderedSet {
        direct: &'a [AggregateArgument<'a>],
        aggregated: &'a [AggregateArgument<'a>],
        hypothetical: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFinalModify {
    ReadOnly,
    Shareable,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineParallel {
    Safe,
    Restricted,
    Unsafe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AggregateFinal<'a> {
    pub function: QualName<'a>,
    pub extra: bool,
    pub modify: AggregateFinalModify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AggregateMoving<'a> {
    pub transition: QualName<'a>,
    pub inverse: QualName<'a>,
    pub state_type: &'a str,
    pub state_space: Option<u32>,
    pub final_function: Option<AggregateFinal<'a>>,
    pub initial_condition: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AggregatePartial<'a> {
    pub combine: QualName<'a>,
    pub serial: Option<QualName<'a>>,
    pub deserial: Option<QualName<'a>>,
}

/// A parsed aggregate definition. Required options are non-optional and option
/// families that must be complete are represented by their own value types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AggregateDefinition<'a> {
    pub transition: QualName<'a>,
    pub state_type: &'a str,
    pub state_space: Option<u32>,
    pub final_function: Option<AggregateFinal<'a>>,
    pub partial: Option<AggregatePartial<'a>>,
    pub moving: Option<AggregateMoving<'a>>,
    pub initial_condition: Option<&'a str>,
    pub sort_operator: Option<&'a str>,
    pub parallel: RoutineParallel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateAggregate<'a> {
    pub name: QualName<'a>,
    pub or_replace: bool,
    pub arguments: AggregateArguments<'a>,
    pub definition: AggregateDefinition<'a>,
}

/// An aggregate named by its argument types. PostgreSQL identifies it by the
/// full input list; `ORDER BY` placement does not select a different aggregate.
/// An empty list is the `(*)` form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AggregateIdentity<'a> {
    pub name: QualName<'a>,
    /// Direct arguments first, then aggregated arguments.
    pub argument_types: &'a [RoutineArgumentType<'a>],
}

impl<'a> AggregateIdentity<'a> {
    pub fn routine(self) -> RoutineIdentity<'a> {
        RoutineIdentity {
            name: self.name,
            argument_types: self.argument_types,
            signature_is_explicit: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateRoutine<'a> {
    pub source_position: SourcePosition,
    pub name: QualName<'a>,
    pub or_replace: bool,
    pub arguments: &'a [RoutineArgument<'a>],
    pub kind: RoutineCreateKind<'a>,
    pub language: RoutineLanguage,
    pub attributes: RoutineAttributes,
    pub configs: &'a [RoutineConfigClause<'a>],
    pub body: RoutineBody<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineConfigClause<'a> {
    pub name: &'a str,
    pub value: RoutineConfigValue<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineConfigValue<'a> {
    Default,
    Value(&'a str),
    Current,
}

/// The three PostgreSQL SQL-routine body forms have different binding and
/// catalog semantics, so the body spelling cannot safely stand in for its
/// form. `Return` stores the expression text; `Atomic` stores the statements
/// between BEGIN ATOMIC and END.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineBody<'a> {
    String(&'a str),
    Return(&'a str),
    Atomic(&'a str),
    /// `AS 'file' [, 'link symbol']` of a `LANGUAGE C` routine; without a
    /// symbol the routine's name is its symbol.
    Library {
        file: &'a str,
        symbol: Option<&'a str>,
    },
}

impl<'a> RoutineBody<'a> {
    /// The text `pg_proc.prosrc` keeps: a C routine's link symbol, which
    /// defaults to the routine's `name`.
    pub fn stored_text(self, name: &'a str) -> &'a str {
        match self {
            Self::String(body) | Self::Return(body) | Self::Atomic(body) => body,
            Self::Library { symbol, .. } => symbol.unwrap_or(name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineEstimate(u64);

impl RoutineEstimate {
    pub fn new(value: f64) -> Option<Self> {
        (value.is_finite() && value > 0.0).then_some(Self(value.to_bits()))
    }

    pub fn get(self) -> f64 {
        f64::from_bits(self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineAttributes {
    pub strict: bool,
    pub volatility: RoutineVolatility,
    pub parallel: RoutineParallel,
    pub security_definer: bool,
    pub leakproof: bool,
    pub cost: Option<RoutineEstimate>,
    pub rows: Option<RoutineEstimate>,
}

impl Default for RoutineAttributes {
    fn default() -> Self {
        Self {
            strict: false,
            volatility: RoutineVolatility::Volatile,
            parallel: RoutineParallel::Unsafe,
            security_definer: false,
            leakproof: false,
            cost: None,
            rows: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineVolatility {
    Immutable,
    Stable,
    Volatile,
}

/// The parser accepts only languages whose execution contract is represented
/// by the routine kind; callers never receive an unchecked language string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineLanguage {
    Sql,
    PlPgSql,
    /// Binds to a native routine pos3ql implements for a built-in module.
    C,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateLanguage<'a> {
    pub name: &'a str,
    pub or_replace: bool,
    pub trusted: bool,
    pub handler: Option<QualName<'a>>,
    pub inline: Option<QualName<'a>>,
    pub validator: Option<QualName<'a>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterLanguageAction<'a> {
    Rename(&'a str),
    SetOwner(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineCreateKind<'a> {
    Function {
        result_type: &'a str,
        set_returning: bool,
    },
    /// OUT/INOUT parameters define the result contract. An optional RETURNS
    /// clause is retained only so execution can resolve and prove that it
    /// agrees with the implied scalar/record type.
    OutputFunction {
        declared_result_type: Option<&'a str>,
        set_returning: bool,
    },
    TableFunction {
        columns: &'a [RoutineResultColumn<'a>],
    },
    Trigger,
    EventTrigger,
    Procedure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterRoutineAction<'a> {
    SetOwner(&'a str),
    Rename(&'a str),
    SetSchema(&'a str),
    ExtensionDependency {
        extension: &'a str,
        enabled: bool,
    },
    SetStrict(bool),
    SetVolatility(RoutineVolatility),
    SetLeakproof(bool),
    SetSecurityDefiner(bool),
    SetParallel(RoutineParallel),
    SetCost(RoutineEstimate),
    SetRows(RoutineEstimate),
    SetConfig {
        name: &'a str,
        value: RoutineConfigValue<'a>,
    },
    ResetConfig(Option<&'a str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionRelationKind {
    Table,
    ForeignTable,
    View,
    MaterializedView,
    Sequence,
}

/// A closed extension-member identity prevents unsupported object kinds from
/// reaching the durable dependency graph as unchecked names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionMemberIdentity<'a> {
    Aggregate(AggregateIdentity<'a>),
    Routine {
        kind: RoutineTargetKind,
        identity: RoutineIdentity<'a>,
    },
    Relation {
        kind: ExtensionRelationKind,
        name: QualName<'a>,
    },
    Schema(&'a str),
    Domain(QualName<'a>),
    Type(QualName<'a>),
    EventTrigger(&'a str),
    ForeignDataWrapper(&'a str),
    ForeignServer(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterExtensionAction<'a> {
    Update {
        version: Option<&'a str>,
    },
    SetSchema(&'a str),
    Member {
        add: bool,
        object: ExtensionMemberIdentity<'a>,
    },
}

/// One input argument type in a routine identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineArgumentType<'a> {
    /// The normalized type name the resolver reads.
    pub name: &'a str,
    /// The schema written before the type name, if any.
    pub schema: Option<&'a str>,
    /// PostgreSQL's spelling of the written type name in skip notices and
    /// missing-type errors: keyword types become `pg_catalog.int4` and the
    /// like, other names keep their written qualification, and modifiers are
    /// dropped.
    pub written: &'a str,
}

impl RoutineArgumentType<'_> {
    /// Fills fixed parse buffers before arguments are written.
    pub const EMPTY: Self = Self {
        name: "",
        schema: None,
        written: "",
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineIdentity<'a> {
    pub name: QualName<'a>,
    pub argument_types: &'a [RoutineArgumentType<'a>],
    /// `false` only for the PostgreSQL shorthand `DROP FUNCTION name`.
    pub signature_is_explicit: bool,
}

/// One domain `[CONSTRAINT name] CHECK (expr)` — `name` is `None` when the
/// constraint was written unnamed (the executor generates `<domain>_check`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DomainCheck<'a> {
    pub name: Option<&'a str>,
    pub expression: &'a str,
    /// PostgreSQL validates existing rows separately from enforcement of new
    /// values; the closed constraint state carries both facts.
    pub validation: ConstraintValidation,
}

/// One `ALTER DOMAIN` action.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlterDomainAction<'a> {
    AddCheck(DomainCheck<'a>),
    DropConstraint {
        name: &'a str,
        if_exists: bool,
        cascade: bool,
    },
    RenameConstraint {
        from: &'a str,
        to: &'a str,
    },
    ValidateConstraint(&'a str),
    SetNotNull,
    DropNotNull,
    SetDefault(&'a str),
    DropDefault,
    Rename(&'a str),
    SetSchema(&'a str),
}

/// One `ALTER TYPE` action. Enum and named-composite actions are distinct
/// variants, so execution cannot apply an enum mutation to an attribute layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlterTypeAction<'a> {
    /// ADD VALUE [IF NOT EXISTS] 'label' [ {BEFORE|AFTER} 'existing' ].
    AddValue {
        label: &'a str,
        if_not_exists: bool,
        before: Option<&'a str>,
        after: Option<&'a str>,
    },
    /// RENAME TO new_name (renames the type itself, not a value).
    RenameTo(&'a str),
    /// SET SCHEMA new_schema. The durable type identity remains its catalog slot.
    SetSchema(&'a str),
    /// RENAME VALUE 'old' TO 'new'.
    RenameValue { from: &'a str, to: &'a str },
    /// ADD ATTRIBUTE name type [CASCADE|RESTRICT].
    AddAttribute {
        field: CompositeField<'a>,
        cascade: bool,
    },
    /// DROP ATTRIBUTE [IF EXISTS] name [CASCADE|RESTRICT].
    DropAttribute {
        name: &'a str,
        if_exists: bool,
        cascade: bool,
    },
    /// RENAME ATTRIBUTE old TO new [CASCADE|RESTRICT].
    RenameAttribute {
        from: &'a str,
        to: &'a str,
        cascade: bool,
    },
    /// ALTER ATTRIBUTE name [SET DATA] TYPE type.
    AlterAttributeType {
        name: &'a str,
        type_name: &'a str,
        type_mod: i32,
        collation: Option<ParsedCollation<'a>>,
        collation_position: SourcePosition,
        cascade: bool,
    },
}

/// Referential action for a foreign key's ON DELETE / ON UPDATE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FkAction {
    /// NO ACTION (the default) and RESTRICT both reject; NO ACTION is
    /// deferrable in PostgreSQL, RESTRICT is not, but we check immediately.
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DropTable<'a> {
    pub names: &'a [QualName<'a>],
    pub if_exists: bool,
    pub cascade: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColumnDef<'a> {
    /// Where the definition starts, which orders it among the table's
    /// constraints as PostgreSQL numbers them.
    pub source_position: SourcePosition,
    pub name: &'a str,
    pub type_name: &'a str,
    /// PostgreSQL atttypmod for the declared type: -1 when no `(...)` modifier.
    /// varchar(n)/char(n) encode `n + 4`; numeric(p,s) encodes `((p<<16)|s)+4`.
    pub type_mod: i32,
    /// The collation `COLLATE` selected; without one the type's own applies.
    pub collation: Option<ParsedCollation<'a>>,
    /// The `COLLATE` keyword's location, which positions a collation error.
    pub collation_position: SourcePosition,
    /// Foreign-column options are parsed only by CREATE FOREIGN TABLE. An
    /// ordinary table can therefore reach execution only with an empty list.
    pub foreign_options: &'a [ForeignOption<'a>],
    /// Explicit TOAST-storage policy. `None` selects the declared type's
    /// PostgreSQL default before the definition becomes durable.
    pub storage: Option<ColumnStorage>,
    /// The PostgreSQL compression policy. `Default` remains distinct from an
    /// explicit algorithm in `pg_attribute.attcompression`.
    pub compression: ColumnCompression,
    pub not_null: bool,
    pub not_null_name: Option<&'a str>,
    /// `NOT NULL NO INHERIT` is a distinct constraint state, not a later
    /// executor-side exception to ordinary table inheritance.
    pub not_null_inheritable: bool,
    pub unique: bool,
    pub primary: bool,
    /// DEFAULT expression. A literal-only default is folded to a constant at
    /// execution; anything with a function call (`now()`, `nextval(...)`, …) is
    /// stored as `default_text` and re-evaluated per inserted row.
    pub default: Option<&'a Expr<'a>>,
    /// The raw source text of the DEFAULT expression, for storing non-constant
    /// defaults and for `pg_get_expr` / `\d` reconstruction.
    pub default_text: Option<&'a str>,
    /// `GENERATED ALWAYS AS (expr) [STORED | VIRTUAL]`: the raw source text of
    /// the generation expression, computed from the row's other columns.
    pub generated_text: Option<&'a str>,
    /// The generation kind; `VIRTUAL` when neither keyword is written.
    pub generated_kind: crate::storage::Generation,
    /// `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY [(options)]`.
    pub identity: Option<IdentitySpec<'a>>,
}

/// A `GENERATED ... AS IDENTITY` specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentitySpec<'a> {
    /// `ALWAYS` (reject explicit inserts) vs `BY DEFAULT` (explicit allowed).
    pub always: bool,
    /// Optional PostgreSQL-generated or user-selected backing sequence name.
    pub sequence_name: Option<QualName<'a>>,
    /// The backing sequence's full parameter set.
    pub options: SeqOptions<'a>,
}

/// The result of parsing a `GENERATED` column clause.
pub enum ColGen<'a> {
    /// `ALWAYS AS (expr) [STORED | VIRTUAL]`.
    Generated(&'a str, crate::storage::Generation),
    /// `{ ALWAYS | BY DEFAULT } AS IDENTITY [(options)]`.
    Identity(IdentitySpec<'a>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CopyStmt<'a> {
    pub table: QualName<'a>,
    /// Empty means "all columns in table order".
    pub columns: &'a [&'a str],
    /// `COPY (query) TO STDOUT`: the parenthesized query's raw text, re-parsed at
    /// execution. When set, `table`/`columns` are unused and only `TO` is legal.
    pub query: Option<&'a str>,
    /// `TO STDOUT` when true; `FROM STDIN` otherwise.
    pub to: bool,
    pub options: CopyOptions<'a>,
    /// `COPY FROM ... WHERE` predicate, parsed with the statement so invalid
    /// syntax cannot enter the streaming protocol.
    pub where_clause: Option<&'a Expr<'a>>,
    /// The parsed predicate's exact source. COPY input outlives the statement
    /// arena, so execution owns this bounded source in its setup.
    pub where_text: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CopyFormat {
    /// Tab-delimited, backslash-escaped (the default).
    Text,
    /// Comma-separated with double-quote quoting.
    Csv,
    /// PostgreSQL's length-framed binary wire format.
    Binary,
}

/// The header contract for text or CSV COPY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyHeader {
    None,
    Skip,
    Match,
}

/// COPY FROM's conversion-error policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyErrorAction {
    Stop,
    Ignore,
}

/// Notices emitted for rows discarded by `ON_ERROR ignore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyLogVerbosity {
    Default,
    Verbose,
    Silent,
}

/// The `WITH (...)` options of a COPY, as written. Character options are stored
/// as given; the effective values (format defaults filled in) are resolved at
/// execution. The `force_*` column lists name columns, resolved against the
/// table there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CopyOptions<'a> {
    pub format: CopyFormat,
    /// Field separator; `None` = the format default (tab for text, comma CSV).
    pub delimiter: Option<u8>,
    /// The string that stands for NULL; `None` = the format default (`\N` text,
    /// empty CSV).
    pub null_string: Option<&'a str>,
    /// CSV/text header handling. `MATCH` validates names during COPY FROM.
    pub header: CopyHeader,
    /// Text/CSV COPY FROM conversion-error handling.
    pub on_error: CopyErrorAction,
    /// Maximum discarded conversion errors when `on_error` is `Ignore`.
    pub reject_limit: Option<u64>,
    /// Reporting policy for discarded conversion errors.
    pub log_verbosity: CopyLogVerbosity,
    /// COPY FROM text/CSV sentinel that selects a column default.
    pub default_string: Option<&'a str>,
    /// CSV only: the quoting character (default `"`).
    pub quote: Option<u8>,
    /// CSV only: the character that escapes a quote inside a quoted field
    /// (default: the quote character itself).
    pub escape: Option<u8>,
    /// CSV output: quote every column unconditionally (`FORCE_QUOTE *`).
    pub force_quote_all: bool,
    /// CSV output: columns to always quote.
    pub force_quote: &'a [&'a str],
    /// CSV input: columns whose empty unquoted field is the empty string, not
    /// NULL, even when it matches the NULL string.
    pub force_not_null: &'a [&'a str],
    /// CSV input: `FORCE_NOT_NULL *`, every column.
    pub force_not_null_all: bool,
    /// CSV input: columns whose quoted value matching the NULL string is NULL.
    pub force_null: &'a [&'a str],
    /// CSV input: `FORCE_NULL *`, every column.
    pub force_null_all: bool,
}

impl CopyOptions<'_> {
    /// The default text-format options.
    pub const TEXT: CopyOptions<'static> = CopyOptions {
        format: CopyFormat::Text,
        delimiter: None,
        null_string: None,
        header: CopyHeader::None,
        on_error: CopyErrorAction::Stop,
        reject_limit: None,
        log_verbosity: CopyLogVerbosity::Default,
        default_string: None,
        quote: None,
        escape: None,
        force_quote_all: false,
        force_quote: &[],
        force_not_null: &[],
        force_not_null_all: false,
        force_null: &[],
        force_null_all: false,
    };

    /// The effective field delimiter (text/CSV; unused for binary).
    pub fn delimiter_byte(&self) -> u8 {
        self.delimiter.unwrap_or(match self.format {
            CopyFormat::Csv => b',',
            CopyFormat::Text | CopyFormat::Binary => b'\t',
        })
    }

    /// The effective quote character (CSV).
    pub fn quote_byte(&self) -> u8 {
        self.quote.unwrap_or(b'"')
    }

    /// The effective escape character (CSV): the quote character by default.
    pub fn escape_byte(&self) -> u8 {
        self.escape.unwrap_or_else(|| self.quote_byte())
    }

    /// The effective NULL sentinel (text/CSV; unused for binary).
    pub fn null_str(&self) -> &str {
        self.null_string.unwrap_or(match self.format {
            CopyFormat::Csv => "",
            CopyFormat::Text | CopyFormat::Binary => "\\N",
        })
    }

    pub fn is_csv(&self) -> bool {
        matches!(self.format, CopyFormat::Csv)
    }

    pub fn is_binary(&self) -> bool {
        matches!(self.format, CopyFormat::Binary)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Returning<'a> {
    /// `RETURNING` output items (empty = no clause).
    pub items: &'a [SelectItem<'a>],
    /// The name visible for the pre-change target row. `None` means the
    /// PostgreSQL spelling `old`; a supplied alias hides that spelling.
    pub old_alias: Option<&'a str>,
    /// The name visible for the post-change target row. `None` means the
    /// PostgreSQL spelling `new`; a supplied alias hides that spelling.
    pub new_alias: Option<&'a str>,
}

impl<'a> Returning<'a> {
    pub const NONE: Self = Self {
        items: &[],
        old_alias: None,
        new_alias: None,
    };

    pub const fn is_empty(self) -> bool {
        self.items.is_empty()
    }

    /// The only name visible for the pre-change image in this output scope.
    pub const fn old_name(self) -> &'a str {
        match self.old_alias {
            Some(alias) => alias,
            None => "old",
        }
    }

    /// The only name visible for the post-change image in this output scope.
    pub const fn new_name(self) -> &'a str {
        match self.new_alias {
            Some(alias) => alias,
            None => "new",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Insert<'a> {
    pub source_position: SourcePosition,
    pub table: QualName<'a>,
    /// `INSERT INTO t AS alias`: the target's only name in ON CONFLICT and
    /// RETURNING once given.
    pub alias: Option<&'a str>,
    /// Empty means "all columns in table order".
    pub columns: &'a [&'a str],
    /// `VALUES` rows. Empty when the source is a `SELECT` (`select` is set).
    pub rows: &'a [&'a [&'a Expr<'a>]],
    /// `INSERT ... SELECT` source, when present. Mutually exclusive with `rows`.
    pub select: Option<&'a Select<'a>>,
    /// ON CONFLICT clause, when present.
    pub on_conflict: Option<OnConflict<'a>>,
    pub returning: Returning<'a>,
    /// `OVERRIDING { SYSTEM | USER } VALUE` for identity columns.
    pub overriding: Overriding,
    /// A rewrite rule's multi-row `VALUES` action run over its source rows:
    /// when non-empty, the `select` source's last output column is the
    /// zero-based `VALUES` row, and entry `n` holds the target positions row
    /// `n` writes as `DEFAULT`.
    pub values_defaults: &'a [crate::storage::ColumnSet],
}

/// `OVERRIDING` mode for `INSERT` into a table with identity columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overriding {
    /// No OVERRIDING clause.
    None,
    /// `OVERRIDING SYSTEM VALUE` — an explicit value into a `GENERATED ALWAYS`
    /// identity column is accepted instead of rejected.
    System,
    /// `OVERRIDING USER VALUE` — an explicit value into a `GENERATED BY DEFAULT`
    /// identity column is ignored in favor of the identity sequence.
    User,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnConflict<'a> {
    /// Conflict-target keys (`ON CONFLICT (a, lower(b))`); empty means no
    /// column-inference target was given (either a named `constraint`, or —
    /// with neither — any unique constraint for DO NOTHING).
    pub target: &'a [OnConflictTarget<'a>],
    /// A named arbiter constraint (`ON CONFLICT ON CONSTRAINT name`); mutually
    /// exclusive with a column `target`.
    pub constraint: Option<&'a str>,
    /// The inference `WHERE` after a column `target`, which selects partial
    /// unique indexes whose predicate it implies.
    pub target_where: Option<&'a Expr<'a>>,
    /// Where the target's opening parenthesis was written, which PostgreSQL
    /// reports for a target column that does not exist.
    pub target_position: SourcePosition,
    /// `None` = DO NOTHING; `Some` = DO UPDATE SET .... Assignments may
    /// reference the target row's columns and `excluded.<col>` (the proposed
    /// row).
    pub update: Option<&'a [(&'a str, &'a Expr<'a>)]>,
    /// Optional WHERE on DO UPDATE.
    pub update_where: Option<&'a Expr<'a>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnConflictTarget<'a> {
    pub expression: &'a Expr<'a>,
    /// A column written directly in the target list uses its opening
    /// parenthesis for analysis errors. A parenthesized expression keeps
    /// its own source location.
    pub bare_column: bool,
    pub collation: Option<ParsedCollation<'a>>,
    pub operator_class: Option<QualName<'a>>,
    pub ordering_specified: bool,
    pub nulls_order_specified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Update<'a> {
    pub source_position: SourcePosition,
    pub table: QualName<'a>,
    /// `UPDATE ONLY` leaves inheritance children out.
    pub inheritance: RelationInheritance,
    pub alias: Option<&'a str>,
    pub assignments: &'a [(&'a str, &'a Expr<'a>)],
    /// Extra tables joined for the assignment/WHERE (`UPDATE t SET ... FROM e`).
    pub from: Option<&'a FromClause<'a>>,
    pub where_clause: Option<&'a Expr<'a>>,
    pub returning: Returning<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Delete<'a> {
    pub table: QualName<'a>,
    /// `DELETE FROM ONLY` leaves inheritance children out.
    pub inheritance: RelationInheritance,
    pub alias: Option<&'a str>,
    /// Extra tables joined for the WHERE (`DELETE FROM t USING e`).
    pub using: Option<&'a FromClause<'a>>,
    pub where_clause: Option<&'a Expr<'a>>,
    pub returning: Returning<'a>,
}

/// `MERGE INTO target [AS alias] USING source [AS alias] ON cond WHEN ...`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Merge<'a> {
    pub source_position: SourcePosition,
    pub target: QualName<'a>,
    /// Whether target-row matching includes inheritance descendants. INSERT
    /// actions always name `target` itself, as PostgreSQL specifies.
    pub target_inheritance: RelationInheritance,
    /// Correlation name for the target (defaults to its table name).
    pub target_alias: Option<&'a str>,
    /// The data source: a table, subquery, or `(VALUES ...)`.
    pub source: TableRef<'a>,
    pub on: &'a Expr<'a>,
    pub whens: &'a [MergeWhen<'a>],
    pub returning: Returning<'a>,
}

/// The candidate-row kind selected by a MERGE `WHEN` clause.
///
/// The parser resolves PostgreSQL's implicit `NOT MATCHED` spelling to
/// `NotMatchedByTarget`, so later stages never need to infer its meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMatchKind {
    Matched,
    NotMatchedBySource,
    NotMatchedByTarget,
}

impl MergeMatchKind {
    pub const fn index(self) -> usize {
        match self {
            Self::Matched => 0,
            Self::NotMatchedBySource => 1,
            Self::NotMatchedByTarget => 2,
        }
    }
}

/// Actions valid for a candidate that has a target row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MergeTargetAction<'a> {
    Update(&'a [(&'a str, &'a Expr<'a>)]),
    Delete,
    DoNothing,
}

/// Actions valid for a candidate that has a source row but no target row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MergeSourceAction<'a> {
    Insert {
        columns: &'a [&'a str],
        values: &'a [&'a Expr<'a>],
        default_values: bool,
        overriding: Overriding,
    },
    DoNothing,
}

/// One `WHEN ... [AND cond] THEN action` clause. Its variant carries the only
/// action domain PostgreSQL permits for that candidate state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MergeWhen<'a> {
    Matched {
        cond: Option<&'a Expr<'a>>,
        action: MergeTargetAction<'a>,
    },
    NotMatchedBySource {
        cond: Option<&'a Expr<'a>>,
        action: MergeTargetAction<'a>,
    },
    NotMatchedByTarget {
        cond: Option<&'a Expr<'a>>,
        action: MergeSourceAction<'a>,
    },
}

/// A non-storable view over the typed action domains for executor walks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MergeActionRef<'a> {
    Update(&'a [(&'a str, &'a Expr<'a>)]),
    Delete,
    Insert {
        columns: &'a [&'a str],
        values: &'a [&'a Expr<'a>],
        default_values: bool,
        overriding: Overriding,
    },
    DoNothing,
}

/// The prepared statement `CREATE TABLE ... AS EXECUTE` runs, and its
/// arguments.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TableAsExecute<'a> {
    pub name: &'a str,
    pub args: &'a [&'a Expr<'a>],
}

impl<'a> MergeWhen<'a> {
    pub const fn kind(self) -> MergeMatchKind {
        match self {
            Self::Matched { .. } => MergeMatchKind::Matched,
            Self::NotMatchedBySource { .. } => MergeMatchKind::NotMatchedBySource,
            Self::NotMatchedByTarget { .. } => MergeMatchKind::NotMatchedByTarget,
        }
    }

    pub const fn condition(self) -> Option<&'a Expr<'a>> {
        match self {
            Self::Matched { cond, .. }
            | Self::NotMatchedBySource { cond, .. }
            | Self::NotMatchedByTarget { cond, .. } => cond,
        }
    }

    pub const fn action(self) -> MergeActionRef<'a> {
        match self {
            Self::Matched { action, .. } | Self::NotMatchedBySource { action, .. } => {
                match action {
                    MergeTargetAction::Update(assignments) => MergeActionRef::Update(assignments),
                    MergeTargetAction::Delete => MergeActionRef::Delete,
                    MergeTargetAction::DoNothing => MergeActionRef::DoNothing,
                }
            }
            Self::NotMatchedByTarget { action, .. } => match action {
                MergeSourceAction::Insert {
                    columns,
                    values,
                    default_values,
                    overriding,
                } => MergeActionRef::Insert {
                    columns,
                    values,
                    default_values,
                    overriding,
                },
                MergeSourceAction::DoNothing => MergeActionRef::DoNothing,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlterTable<'a> {
    pub table: QualName<'a>,
    /// ALTER TABLE IF EXISTS: a missing target emits a notice and succeeds.
    pub if_exists: bool,
    /// `ONLY` suppresses permitted descendant propagation.
    pub only: bool,
    /// One or more subcommands. PostgreSQL applies a comma-separated list in a
    /// fixed pass order (drops, then type changes, then adds, then constraints,
    /// then column-attribute changes), not left to right; the parser sorts the
    /// list into that order. The standalone forms (RENAME …, SET SCHEMA) are
    /// never combined and arrive as a single-element list.
    pub actions: &'a [AlterAction<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlterAction<'a> {
    RenameTable(&'a str),
    /// `OWNER TO role` within a subcommand list; alone it is
    /// [`Stmt::AlterOwner`].
    Owner(&'a str),
    /// ALTER TABLE ... SET SCHEMA new_schema.
    SetSchema(&'a str),
    SetForeignOptions(&'a [ForeignOptionAction<'a>]),
    SetColumnForeignOptions {
        column: &'a str,
        options: &'a [ForeignOptionAction<'a>],
    },
    RenameColumn {
        from: &'a str,
        to: &'a str,
    },
    AddColumn {
        definition: ColumnDef<'a>,
        if_not_exists: bool,
    },
    DropColumn {
        name: &'a str,
        if_exists: bool,
        cascade: bool,
    },
    /// ALTER [COLUMN] col SET DEFAULT expr.
    SetDefault {
        column: &'a str,
        value: &'a Expr<'a>,
        value_text: &'a str,
    },
    /// ALTER [COLUMN] col DROP DEFAULT.
    DropDefault {
        column: &'a str,
    },
    /// ALTER [COLUMN] col ADD GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY.
    AddIdentity {
        column: &'a str,
        spec: IdentitySpec<'a>,
    },
    /// ALTER [COLUMN] col DROP IDENTITY [IF EXISTS].
    DropIdentity {
        column: &'a str,
        if_exists: bool,
    },
    /// ALTER [COLUMN] col SET GENERATED { ALWAYS | BY DEFAULT }.
    SetIdentityMode {
        column: &'a str,
        always: bool,
    },
    /// ALTER [COLUMN] col SET EXPRESSION AS (expr).
    SetGeneratedExpression {
        column: &'a str,
        expression_text: &'a str,
    },
    /// ALTER [COLUMN] col DROP EXPRESSION [IF EXISTS]. This changes a stored
    /// generated column back into an ordinary writable column while retaining
    /// its already-materialized values.
    DropGeneratedExpression {
        column: &'a str,
        if_exists: bool,
    },
    /// ALTER [COLUMN] col SET identity-sequence options.
    AlterIdentitySequence {
        column: &'a str,
        options: SeqOptions<'a>,
    },
    /// ALTER [COLUMN] col SET NOT NULL — validated against existing rows.
    SetNotNull {
        column: &'a str,
    },
    /// ALTER [COLUMN] col DROP NOT NULL.
    DropNotNull {
        column: &'a str,
    },
    /// ALTER [COLUMN] col SET STATISTICS target, the column named or, of an
    /// index, numbered. `-1` is PostgreSQL's `DEFAULT` target; the target is
    /// checked as the statement runs.
    SetStatistics {
        column: StatisticsColumn<'a>,
        target: i32,
    },
    /// ALTER [COLUMN] col SET (n_distinct = …, n_distinct_inherited = …).
    SetStatisticsOptions {
        column: &'a str,
        options: ColumnStatisticsOptions,
    },
    /// ALTER [COLUMN] col RESET (n_distinct [, n_distinct_inherited]).
    ResetStatisticsOptions {
        column: &'a str,
        options: ColumnStatisticsOptionNames,
    },
    SetStorage {
        column: &'a str,
        storage: ColumnStorage,
    },
    /// ALTER [COLUMN] col SET STORAGE DEFAULT.
    ResetStorage {
        column: &'a str,
    },
    SetCompression {
        column: &'a str,
        compression: ColumnCompression,
    },
    /// ALTER [COLUMN] col [SET DATA] TYPE newtype [USING expr]. Without `using`
    /// the stored value is cast through the assignment cast; with it, `using`
    /// is evaluated per row (the old columns in scope) and cast to the type.
    AlterColumnType {
        column: &'a str,
        type_name: &'a str,
        type_mod: i32,
        collation: Option<ParsedCollation<'a>>,
        /// The `COLLATE` keyword's location, which positions a collation error.
        collation_position: SourcePosition,
        using: Option<&'a Expr<'a>>,
    },
    /// ALTER TABLE ... ADD [CONSTRAINT name] <table constraint>. Existing rows
    /// are validated against the new constraint before it is attached.
    AddConstraint(TableConstraint<'a>),
    /// ALTER TABLE ... ADD [CONSTRAINT name] { UNIQUE | PRIMARY KEY } USING
    /// INDEX. The index and the constraint become one durable dependency.
    AttachIndexConstraint {
        name: Option<&'a str>,
        index: QualName<'a>,
        primary: bool,
        timing: ConstraintTiming,
    },
    /// ALTER TABLE ... DROP CONSTRAINT [IF EXISTS] name.
    DropConstraint {
        name: &'a str,
        if_exists: bool,
        cascade: bool,
    },
    /// ALTER TABLE ... RENAME CONSTRAINT old TO new.
    RenameConstraint {
        from: &'a str,
        to: &'a str,
    },
    AlterConstraint {
        name: &'a str,
        alteration: ConstraintAlteration,
    },
    /// Executor-generated descendant update for a named NOT NULL constraint.
    /// SQL input always reaches this through `AlterConstraint`.
    SetNotNullInheritance {
        column: &'a str,
        inherit: bool,
    },
    ValidateConstraint(&'a str),
    /// ALTER TABLE trigger-state command with a parser-classified target.
    SetTriggerEnabled {
        target: TriggerEnableTarget<'a>,
        enabled: TriggerEnableMode,
    },
    /// ALTER TABLE ... {ENABLE|DISABLE} [REPLICA|ALWAYS] RULE name.
    SetRuleEnabled {
        name: &'a str,
        enabled: TriggerEnableMode,
    },
    SetRowLevelSecurity(RowLevelSecurityAlteration),
    SetPersistence(RelationPersistence),
    /// `SET (...)`: table storage parameters or view options, which each
    /// relation kind checks against the ones it has.
    SetStorageOptions(RelationStorageOptions<'a>),
    ResetStorageOptions(RelationStorageOptions<'a>),
    SetInheritance {
        parent: QualName<'a>,
        inherit: bool,
    },
    /// ALTER TABLE ... SET TABLESPACE name.
    SetTablespace(&'a str),
    /// ALTER TABLE ... SET ACCESS METHOD heap.
    SetAccessMethod(TableAccessMethod<'a>),
    /// ALTER TABLE ... SET ACCESS METHOD DEFAULT resolves the server's
    /// configured default at the executor boundary.
    ResetAccessMethod,
    /// ALTER TABLE ... CLUSTER ON index selects the default index for a later
    /// CLUSTER command without rewriting rows.
    SetCluster(QualName<'a>),
    /// ALTER TABLE ... SET WITHOUT CLUSTER clears that selection.
    ClearCluster,
    /// PostgreSQL retains this historical spelling as a no-state operation.
    SetWithoutOids,
    /// `OF` and `NOT OF` are one identity transition: a table is either bound
    /// to one resolved composite type or explicitly has no typed-table edge.
    SetTypeMembership(Option<QualName<'a>>),
    /// ALTER TABLE ... REPLICA IDENTITY controls the old tuple emitted for
    /// logical UPDATE and DELETE messages.
    SetReplicaIdentity(ReplicaIdentityTarget<'a>),
    AttachPartition {
        child: QualName<'a>,
        bound: PartitionBound<'a>,
    },
    DetachPartition {
        child: QualName<'a>,
        mode: PartitionDetachMode,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionDetachMode {
    Immediate,
    Concurrent,
    Finalize,
}

/// The closed SQL forms of `ALTER TABLE ... REPLICA IDENTITY`. An index target
/// remains a qualified relation name until catalog resolution proves it is a
/// usable index of the altered table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplicaIdentityTarget<'a> {
    Default,
    Full,
    Nothing,
    Index(QualName<'a>),
}

/// The independently optional attributes of `ALTER CONSTRAINT name
/// ConstraintAttributeSpec`: deferrability and enforceability, which only a
/// foreign key takes, and `NO INHERIT`, which only a not-null constraint
/// takes. Execution combines them with the existing typed definition before
/// accepting the new state; an empty list changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForeignKeyConstraintAlteration {
    pub deferrable: Option<bool>,
    pub initially: Option<ConstraintMode>,
    pub enforced: Option<bool>,
    pub no_inherit: bool,
}

/// `ALTER CONSTRAINT`: an attribute list (a lone `NO INHERIT` is the not-null
/// form), or `INHERIT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintAlteration {
    ForeignKey(ForeignKeyConstraintAlteration),
    NotNullInheritance { inherit: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEnableMode {
    Origin,
    Replica,
    Always,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventTriggerEvent {
    Login,
    DdlCommandStart,
    DdlCommandEnd,
    SqlDrop,
    TableRewrite,
}

impl EventTriggerEvent {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::DdlCommandStart => "ddl_command_start",
            Self::DdlCommandEnd => "ddl_command_end",
            Self::SqlDrop => "sql_drop",
            Self::TableRewrite => "table_rewrite",
        }
    }

    pub const fn supports_tag_filter(self) -> bool {
        matches!(
            self,
            Self::DdlCommandStart | Self::DdlCommandEnd | Self::SqlDrop
        )
    }

    pub const fn code(self) -> u8 {
        match self {
            Self::Login => 0,
            Self::DdlCommandStart => 1,
            Self::DdlCommandEnd => 2,
            Self::SqlDrop => 3,
            Self::TableRewrite => 4,
        }
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Login),
            1 => Some(Self::DdlCommandStart),
            2 => Some(Self::DdlCommandEnd),
            3 => Some(Self::SqlDrop),
            4 => Some(Self::TableRewrite),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateEventTrigger<'a> {
    pub name: &'a str,
    pub event: EventTriggerEvent,
    pub tags: &'a [&'a str],
    pub function: QualName<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterEventTriggerAction<'a> {
    SetEnabled(TriggerEnableMode),
    SetOwner(&'a str),
    Rename(&'a str),
}

/// `ALL` and `USER` are command selectors, not trigger names. Keeping them
/// distinct preserves quoted names such as `"all"` at the parse boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEnableTarget<'a> {
    Name(&'a str),
    All,
    User,
}

/// ALTER TABLE's independently durable row-security flags. ENABLE controls
/// whether policies apply; FORCE controls whether the table owner is subject
/// to them. Keeping the four commands distinct prevents one flag from being
/// inferred from the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowLevelSecurityAlteration {
    Enable,
    Disable,
    Force,
    NoForce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyPermissiveness {
    Permissive,
    Restrictive,
}

/// PostgreSQL role specifications accepted by a policy TO clause. PUBLIC is
/// a real all-roles state, not a role name; the three dynamic spellings are
/// resolved to catalog identities when the DDL executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyRole<'a> {
    Public,
    CurrentRole,
    CurrentUser,
    SessionUser,
    Named(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PolicyExpression<'a> {
    pub expression: &'a Expr<'a>,
    pub source: &'a str,
}

/// The legal expression shape for each CREATE POLICY command. This enum is
/// the parse boundary: invalid USING/WITH CHECK combinations cannot reach the
/// catalog as a bag of optional fields.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PolicyCommand<'a> {
    All {
        using: Option<PolicyExpression<'a>>,
        with_check: Option<PolicyExpression<'a>>,
    },
    Select {
        using: Option<PolicyExpression<'a>>,
    },
    Insert {
        with_check: Option<PolicyExpression<'a>>,
    },
    Update {
        using: Option<PolicyExpression<'a>>,
        with_check: Option<PolicyExpression<'a>>,
    },
    Delete {
        using: Option<PolicyExpression<'a>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreatePolicy<'a> {
    pub name: &'a str,
    pub table: QualName<'a>,
    pub permissiveness: PolicyPermissiveness,
    pub roles: &'a [PolicyRole<'a>],
    pub command: PolicyCommand<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyIdentity<'a> {
    pub name: &'a str,
    pub table: QualName<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlterPolicy<'a> {
    pub identity: PolicyIdentity<'a>,
    pub action: AlterPolicyAction<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlterPolicyAction<'a> {
    /// `RENAME TO name`.
    Rename(&'a str),
    Change {
        /// None means retain the role list; Some(empty) is impossible because
        /// the parser requires at least one role after TO.
        roles: Option<&'a [PolicyRole<'a>]>,
        using: Option<PolicyExpression<'a>>,
        with_check: Option<PolicyExpression<'a>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatisticsName<'a> {
    Generated,
    Explicit {
        name: QualName<'a>,
        if_not_exists: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatisticsKinds(u8);

impl StatisticsKinds {
    const NDISTINCT: u8 = 1;
    const DEPENDENCIES: u8 = 2;
    const MCV: u8 = 4;

    pub const ALL: Self = Self(Self::NDISTINCT | Self::DEPENDENCIES | Self::MCV);
    pub const EXPRESSION: Self = Self(0);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub fn insert_ndistinct(&mut self) -> bool {
        self.insert(Self::NDISTINCT)
    }

    pub fn insert_dependencies(&mut self) -> bool {
        self.insert(Self::DEPENDENCIES)
    }

    pub fn insert_mcv(&mut self) -> bool {
        self.insert(Self::MCV)
    }

    fn insert(&mut self, kind: u8) -> bool {
        let fresh = self.0 & kind == 0;
        self.0 |= kind;
        fresh
    }

    pub const fn ndistinct(self) -> bool {
        self.0 & Self::NDISTINCT != 0
    }

    pub const fn dependencies(self) -> bool {
        self.0 & Self::DEPENDENCIES != 0
    }

    pub const fn mcv(self) -> bool {
        self.0 & Self::MCV != 0
    }

    pub const fn code(self) -> u8 {
        self.0
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        if code != 0 && code & !Self::ALL.0 == 0 {
            Some(Self(code))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatisticsExpression<'a> {
    pub expression: &'a Expr<'a>,
    pub source: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StatisticsKey<'a> {
    Column(&'a str),
    Expression(StatisticsExpression<'a>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StatisticsKeys<'a> {
    Expression(StatisticsExpression<'a>),
    Multivariate {
        kinds: StatisticsKinds,
        keys: &'a [StatisticsKey<'a>],
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreateStatistics<'a> {
    pub name: StatisticsName<'a>,
    pub keys: StatisticsKeys<'a>,
    pub table: QualName<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatisticsTarget {
    Default,
    Value(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterStatisticsAction<'a> {
    Owner(&'a str),
    Rename(&'a str),
    SetSchema(&'a str),
    SetTarget(StatisticsTarget),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterSource {
    SqlRoutine,
    /// `p.f` in a SQL-language routine, where `p` names a composite
    /// parameter: a column `f` of a FROM item `p` wins, and otherwise the
    /// reference is field `f` (the node's `name`) of parameter `index`, as
    /// PostgreSQL's `sql_fn_post_column_ref` resolves it.
    SqlRoutineField,
    /// A PL/pgSQL variable captured by a cursor query, with the body's
    /// `plpgsql.variable_conflict` rule for a column of the same name.
    PlpgsqlCursor(crate::sql::guc::VariableConflict),
}

/// What a parameter reference means when a column has the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParameterCollision {
    Column,
    Parameter,
    Ambiguous,
}

impl ParameterSource {
    pub(crate) const fn collision(self) -> ParameterCollision {
        use crate::sql::guc::VariableConflict;
        match self {
            Self::SqlRoutine
            | Self::SqlRoutineField
            | Self::PlpgsqlCursor(VariableConflict::UseColumn) => ParameterCollision::Column,
            Self::PlpgsqlCursor(VariableConflict::UseVariable) => ParameterCollision::Parameter,
            Self::PlpgsqlCursor(VariableConflict::Error) => ParameterCollision::Ambiguous,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastBinding {
    /// Resolve a user-defined cast before attempting the builtin conversion.
    Resolve,
    /// The query selected the builtin conversion; do not resolve it again.
    Builtin,
}

/// Distinguishes SQL grammar constructs from ordinary namespace-resolved calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    Routine,
    SqlSyntax,
}

/// The producer determines which encoded value contract the executor checks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BoundLiteralValue<'a> {
    CheckedArrayInput(&'a [u8]),
    /// Encoded by the executor after materializing a catalog default.
    CachedDefault(&'a [u8]),
    /// The planner's folded value of the constant expression `source`.
    /// Matching against stored index keys reads `source`.
    Folded(&'a [u8]),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Expr<'a> {
    Null,
    Bool(bool),
    /// Integer literal that fit in i64.
    Int(i64),
    Float(f64),
    /// Decimal/exponent literal, kept as text; parsed to NUMERIC at eval
    /// time. PostgreSQL types these as numeric, not float8.
    NumericLit(&'a str),
    Str(&'a str),
    /// Bit-string literal (`B'1010'` / `X'1F'`): `B` or `X`, then the written
    /// digits, typed `bit(len)`.
    BitLit(&'a str),
    Column {
        /// Optional table/alias qualifier.
        qualifier: Option<&'a str>,
        name: &'a str,
    },
    /// A bound routine name. SQL routine arguments yield to table columns;
    /// procedural cursor locals reject a column-name collision. `source`
    /// also selects the declaration that supplies the parameter's type.
    RoutineParam {
        qualifier: Option<&'a str>,
        name: &'a str,
        index: u32,
        source: ParameterSource,
    },
    Param(u32),
    /// An aggregate call inside a subquery whose arguments read only columns
    /// of the query `levels_up` levels out, which therefore computes it per
    /// group (PostgreSQL's `agglevelsup`). Here it reads that query's value
    /// for the current group; `call` is the node the owning query folds.
    OuterAggregate {
        call: &'a Expr<'a>,
        levels_up: u32,
    },
    Unary {
        source_position: SourcePosition,
        operator: UnaryOp,
        operand: &'a Expr<'a>,
    },
    Binary {
        source_position: SourcePosition,
        operator: BinaryOp,
        left: &'a Expr<'a>,
        right: &'a Expr<'a>,
    },
    Cast {
        source_position: SourcePosition,
        operand: &'a Expr<'a>,
        type_name: &'a str,
        /// Encoded atttypmod for `::numeric(p,s)` / `::varchar(n)`, or -1.
        type_mod: i32,
        binding: CastBinding,
        /// The coercion context: `Explicit` for a written cast, otherwise
        /// the implicit or assignment coercion analysis inserted, which
        /// applies a domain's length coercion without truncating.
        context: CastContext,
    },
    /// Input checking or catalog-default materialization has already run.
    /// Source syntax is retained for deparsers and dependency capture only.
    BoundLiteral {
        value: BoundLiteralValue<'a>,
        type_oid: i32,
        type_mod: i32,
        collation: Option<Collation>,
        source: &'a Expr<'a>,
    },
    /// A planned routine default keeps its declared input type without an
    /// extra conversion. Routine input preparation performs its one coercion;
    /// inserted defaults do not contribute to the enclosing call's collation.
    BoundDefault {
        expression: &'a Expr<'a>,
        type_oid: i32,
    },
    /// An explicit collation that remains part of expression identity until
    /// the comparison, ordering, or key path consumes it.
    Collate {
        /// The `COLLATE` keyword's location.
        source_position: SourcePosition,
        operand: &'a Expr<'a>,
        collation: ParsedCollation<'a>,
    },
    IsNull {
        operand: &'a Expr<'a>,
        negated: bool,
    },
    /// Function call. `star` marks `count(*)`; `distinct` marks
    /// `count(DISTINCT x)`; `order_by` carries an aggregate's `ORDER BY`
    /// (e.g. `string_agg(x, ',' ORDER BY y)`), empty otherwise.
    Call {
        kind: CallKind,
        name: &'a str,
        /// Captured catalog identity for a stored call; SQL text carries names only.
        bound_oid: Option<i32>,
        /// Null-input behavior selected while preparing this query.
        bound_strict: Option<bool>,
        /// Byte offset in the exact SQL source owned by this execution plan.
        source_position: SourcePosition,
        args: &'a [&'a Expr<'a>],
        /// Empty for positional calls; otherwise parallel to `args` and
        /// populated only for named notation parsed after positional inputs.
        argument_names: &'a [Option<&'a str>],
        /// The final argument was introduced by the `VARIADIC` keyword and is
        /// already the declared array, rather than an element to pack.
        variadic: bool,
        star: bool,
        distinct: bool,
        order_by: &'a [OrderBy<'a>],
        /// `OVER (...)` window clause, when the call is a window function.
        over: Option<&'a WindowSpec<'a>>,
        /// `FILTER (WHERE cond)` on an aggregate: rows where `cond` is not true
        /// are excluded from that aggregate.
        filter: Option<&'a Expr<'a>>,
    },
    /// `expression [NOT] IN (list)`, located at its `IN` (or `NOT`).
    InList {
        source_position: SourcePosition,
        operand: &'a Expr<'a>,
        list: &'a [&'a Expr<'a>],
        negated: bool,
    },
    /// `expression [NOT] LIKE/ILIKE pattern`, located at its operator.
    Like {
        source_position: SourcePosition,
        operand: &'a Expr<'a>,
        pattern: &'a Expr<'a>,
        negated: bool,
        case_insensitive: bool,
        /// `ESCAPE c`: the character that quotes a literal `%` or `_` in the
        /// pattern. `None` is PostgreSQL's default of a backslash; an empty
        /// string disables escaping entirely.
        escape: Option<&'a Expr<'a>>,
    },
    /// POSIX regex match: `operand ~ pattern` (`!~`, `~*`, `!~*`).
    Match {
        /// The operator's location.
        source_position: SourcePosition,
        operand: &'a Expr<'a>,
        pattern: &'a Expr<'a>,
        negated: bool,
        case_insensitive: bool,
    },
    /// `CASE [operand] WHEN .. THEN .. [ELSE ..] END`.
    Case {
        operand: Option<&'a Expr<'a>>,
        whens: &'a [(&'a Expr<'a>, &'a Expr<'a>)],
        otherwise: Option<&'a Expr<'a>>,
        /// The syntax this node represents. PostgreSQL labels `IS TRUE` and
        /// `IS DISTINCT FROM` output columns `?column?`, not `case`, and
        /// deparses them in their own spelling.
        origin: CaseOrigin,
    },
    /// The DEFAULT keyword inside INSERT VALUES.
    DefaultMarker,
    /// Scalar subquery: must yield one column, at most one row.
    Subquery(&'a Select<'a>),
    /// A parenthesized subquery used as the right-hand side of a multi-column
    /// DML assignment. It must yield `arity` columns and at most one row.
    RowSubquery {
        select: &'a Select<'a>,
        arity: u8,
    },
    /// `expression [NOT] IN (SELECT ...)`.
    InSubquery {
        operand: &'a Expr<'a>,
        select: &'a Select<'a>,
        negated: bool,
    },
    /// `operand operator ANY/ALL (SELECT ...)` for operators other than the
    /// `IN`/`NOT IN` spellings represented above.
    QuantifiedSubquery {
        operand: &'a Expr<'a>,
        operator: BinaryOp,
        select: &'a Select<'a>,
        all: bool,
    },
    /// `EXISTS (SELECT ...)`: true when the subquery yields at least one row.
    /// `NOT EXISTS` parses as `NOT` wrapping this.
    Exists(&'a Select<'a>),
    /// An `EXISTS` subquery the planner runs as a hashed `ANY` subplan
    /// (`convert_EXISTS_to_ANY`): `any` is the `IN` of the enclosing query's
    /// compared values over the rewritten query, which reads no column of
    /// the enclosing query and runs whole when first evaluated. Unlike `IN`
    /// it is false, never NULL, when no row matches. `exists` is the query
    /// as written, planned (and numbered) first.
    HashedExists {
        exists: &'a Select<'a>,
        any: &'a Expr<'a>,
    },
    /// `ARRAY(SELECT ...)`: builds a one-dimensional array from a single-column
    /// subquery's rows, in row order.
    ArraySubquery(&'a Select<'a>),
    /// `ARRAY[e1, e2, ...]` array constructor.
    Array(&'a [&'a Expr<'a>]),
    /// `base[index]` array element access (1-based).
    Subscript {
        base: &'a Expr<'a>,
        index: &'a Expr<'a>,
    },
    /// Array slice `base[lower:upper]`; either bound may be omitted (`base[:2]`,
    /// `base[2:]`, `base[:]`), defaulting to the array's first / last element.
    Slice {
        base: &'a Expr<'a>,
        lower: Option<&'a Expr<'a>>,
        upper: Option<&'a Expr<'a>>,
    },
    /// `(base).field` composite field access. Used by driver introspection with
    /// the `_pg_expandarray` set function, whose result exposes `.x` (element)
    /// and `.n` (1-based ordinal).
    Field {
        base: &'a Expr<'a>,
        field: &'a str,
    },
    /// An ordinal field of a bound record projection or DML subquery.
    /// Labels cannot change which physical field an expression selects.
    RecordFieldIndex {
        base: &'a Expr<'a>,
        index: u16,
    },
    /// `t.*` in an expression position: the table's typed composite row.
    WholeRow(&'a str),
    /// A three-part column reference `schema.table.column`: the qualifier
    /// pair must match an unaliased FROM entry that really is that schema's
    /// table (PostgreSQL's rule), then resolves like `table.column`.
    SchemaColumn {
        schema: &'a str,
        table: &'a str,
        name: &'a str,
    },
    /// Typed executor state carried after a recursive CTE row's visible
    /// columns. The SQL grammar cannot construct this node; SEARCH/CYCLE
    /// rewriting uses it to retain parent paths without exposing hidden
    /// columns through `*`.
    RecursiveState {
        qualifier: &'a str,
        index: u8,
        ctype: ColType,
    },
    /// `operand operator ANY/ALL (array)` — quantified comparison.
    AnyAll {
        /// The operator's location.
        source_position: SourcePosition,
        operand: &'a Expr<'a>,
        operator: BinaryOp,
        array: &'a Expr<'a>,
        all: bool,
    },
}

/// The SQL construct an [`Expr::Case`] node was parsed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseOrigin {
    /// A `CASE` expression the query wrote.
    Written,
    /// `x IS [NOT] TRUE` (`value`) or `x IS [NOT] FALSE`: one `WHEN` whose
    /// condition is `x`, or `NOT x` for `FALSE`.
    BooleanTest { value: bool, negated: bool },
    /// `x IS [NOT] DISTINCT FROM y`: `WHEN x IS NULL AND y IS NULL`, then
    /// `WHEN x IS NULL OR y IS NULL`, else the `=` comparison of `x` and `y`
    /// (negated for `IS DISTINCT FROM`), as PostgreSQL's `DistinctExpr` calls
    /// the equality operator's function.
    DistinctFrom { negated: bool },
    /// `x IS [NOT] UNKNOWN`: one `WHEN` whose condition is `x IS [NOT] NULL`,
    /// for a boolean `x`.
    UnknownTest { negated: bool },
}

pub(crate) fn is_volatile_function(name: &str) -> bool {
    // Every PostgreSQL 18.6 built-in declared volatile (`provolatile = 'v'`),
    // whichever overload a call selects, plus extension routines below.
    if super::catalog::builtin_callable_signatures(name.strip_prefix("pg_catalog.").unwrap_or(name))
        .any(|signature| signature.catalog.volatility == "v")
    {
        return true;
    }
    const NAMES: &[&str] = &[
        "clock_timestamp",
        "timeofday",
        "random",
        "random_normal",
        "setseed",
        "nextval",
        "currval",
        "lastval",
        "setval",
        "gen_random_uuid",
        "uuidv4",
        "uuidv7",
        "pg_catalog.gen_random_uuid",
        "pg_catalog.uuidv4",
        "pg_catalog.uuidv7",
        "uuid_generate_v1",
        "uuid_generate_v4",
        "txid_status",
        "pg_xact_status",
        "pg_is_in_recovery",
        "pg_jit_available",
        "pg_reload_conf",
        "pg_blocking_pids",
        "pg_cancel_backend",
        "pg_terminate_backend",
        "pg_log_backend_memory_contexts",
        "pg_notification_queue_usage",
        "pg_advisory_lock",
        "pg_advisory_lock_shared",
        "pg_try_advisory_lock",
        "pg_try_advisory_lock_shared",
        "pg_advisory_unlock",
        "pg_advisory_unlock_shared",
        "pg_advisory_unlock_all",
        "pg_advisory_xact_lock",
        "pg_advisory_xact_lock_shared",
        "pg_try_advisory_xact_lock",
        "pg_try_advisory_xact_lock_shared",
        "set_config",
    ];
    NAMES
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
        || matches!(
            name,
            "pg_logical_emit_message"
                | "pg_create_logical_replication_slot"
                | "pg_drop_replication_slot"
                | "pg_copy_logical_replication_slot"
                | "pg_replication_slot_advance"
                | "pg_stat_reset_replication_slot"
                | "pg_stat_reset_subscription_stats"
                | "pg_stat_force_next_flush"
                | "pg_stat_clear_snapshot"
                | "pg_stat_reset"
                | "pg_stat_reset_slru"
                | "pg_stat_reset_shared"
                | "pg_stat_reset_single_table_counters"
                | "pg_stat_reset_single_function_counters"
                | "pg_stat_reset_backend_stats"
                | "lo_create"
                | "lo_import"
                | "lo_export"
                | "lo_open"
                | "lo_close"
                | "loread"
                | "lowrite"
                | "lo_lseek"
                | "lo_creat"
                | "lo_tell"
                | "lo_unlink"
                | "lo_truncate"
                | "lo_lseek64"
                | "lo_tell64"
                | "lo_truncate64"
                | "lo_from_bytea"
                | "lo_get"
                | "lo_put"
        )
}

fn is_nonimmutable_function(name: &str) -> bool {
    const STABLE_NAMES: &[&str] = &[
        "now",
        "current_timestamp",
        "current_date",
        "current_time",
        "localtime",
        "localtimestamp",
        "statement_timestamp",
        "transaction_timestamp",
        "current_user",
        "session_user",
        "user",
        "current_role",
        "current_schema",
        "current_database",
        "current_catalog",
        "pg_backend_pid",
        "current_setting",
        "txid_current",
        "txid_current_if_assigned",
        "txid_current_snapshot",
        "pg_current_xact_id",
        "pg_current_xact_id_if_assigned",
        "pg_current_snapshot",
        "pg_typeof",
    ];
    is_volatile_function(name)
        || STABLE_NAMES
            .iter()
            .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// Whether a call of `name` with `arity` arguments may be volatile or
/// stable: [`is_nonimmutable_function`], or a PostgreSQL 18.6 built-in
/// overload of that arity that is not immutable (`to_tsquery(text)` reads
/// `default_text_search_config`, where `to_tsquery(regconfig, text)` does
/// not). The planner folds only immutable calls.
pub(crate) fn is_nonimmutable_call(name: &str, arity: usize) -> bool {
    is_nonimmutable_function(name)
        || super::catalog::builtin_callable_signatures(
            name.strip_prefix("pg_catalog.").unwrap_or(name),
        )
        .any(|signature| {
            signature.catalog.volatility != "i"
                && (signature.required_arguments..=signature.arguments.len()).contains(&arity)
                || signature.catalog.volatility != "i"
                    && signature.variadic_element.is_some()
                    && arity >= signature.required_arguments
        })
}

impl<'a> Expr<'a> {
    /// The expression as written: a constant the planner folded reads as
    /// its source, which names and deparses it.
    pub(crate) fn written(&self) -> &Expr<'a> {
        match self {
            Expr::BoundLiteral {
                value: BoundLiteralValue::Folded(_),
                source,
                ..
            } => source.written(),
            _ => self,
        }
    }

    /// The operands of `x IS [NOT] DISTINCT FROM y` and whether it is negated
    /// (`IS NOT DISTINCT FROM`).
    pub(crate) fn distinct_from_operands(&self) -> Option<(&'a Expr<'a>, &'a Expr<'a>, bool)> {
        let Expr::Case {
            origin: CaseOrigin::DistinctFrom { negated },
            otherwise: Some(otherwise),
            ..
        } = self
        else {
            return None;
        };
        let otherwise: &'a Expr<'a> = otherwise;
        let equality: &'a Expr<'a> = match otherwise {
            Expr::Unary {
                operator: UnaryOp::Not,
                operand,
                ..
            } if !negated => operand,
            _ if *negated => otherwise,
            _ => return None,
        };
        match equality {
            Expr::Binary {
                operator: BinaryOp::Eq,
                left,
                right,
                ..
            } => Some((left, right, *negated)),
            _ => None,
        }
    }

    /// The operand of `x IS [NOT] TRUE/FALSE`, the tested value and whether
    /// the test is negated.
    pub(crate) fn boolean_test_operand(&self) -> Option<(&'a Expr<'a>, bool, bool)> {
        let Expr::Case {
            origin: CaseOrigin::BooleanTest { value, negated },
            whens: [(condition, _)],
            ..
        } = self
        else {
            return None;
        };
        let condition: &'a Expr<'a> = condition;
        let operand = if *value {
            condition
        } else {
            match condition {
                Expr::Unary {
                    operator: UnaryOp::Not,
                    operand,
                    ..
                } => operand,
                _ => return None,
            }
        };
        Some((operand, *value, *negated))
    }

    /// The operand of `x IS [NOT] UNKNOWN` and whether the test is negated.
    pub(crate) fn unknown_test_operand(&self) -> Option<(&'a Expr<'a>, bool)> {
        let Expr::Case {
            origin: CaseOrigin::UnknownTest { negated },
            whens: [(Expr::IsNull { operand, .. }, _)],
            ..
        } = self
        else {
            return None;
        };
        Some((operand, *negated))
    }

    /// The boolean operand of a desugared `IS [NOT] TRUE/FALSE/UNKNOWN` and
    /// the test's spelling, for its type check.
    pub(crate) fn boolean_test_argument(&self) -> Option<(&'a Expr<'a>, &'static str)> {
        if let Some((operand, value, negated)) = self.boolean_test_operand() {
            return Some((
                operand,
                match (value, negated) {
                    (true, false) => "IS TRUE",
                    (true, true) => "IS NOT TRUE",
                    (false, false) => "IS FALSE",
                    (false, true) => "IS NOT FALSE",
                },
            ));
        }
        self.unknown_test_operand().map(|(operand, negated)| {
            (
                operand,
                if negated {
                    "IS NOT UNKNOWN"
                } else {
                    "IS UNKNOWN"
                },
            )
        })
    }

    pub(crate) const fn source_position(&self) -> SourcePosition {
        match self {
            Self::Call {
                source_position, ..
            }
            | Self::Cast {
                source_position, ..
            }
            | Self::Binary {
                source_position, ..
            }
            | Self::Unary {
                source_position, ..
            } => *source_position,
            _ => SourcePosition::UNKNOWN,
        }
    }

    /// Whether this expression is an aggregate-function call.
    pub fn is_aggregate(&self) -> bool {
        matches!(
            self,
            Expr::Call { kind, name, .. }
                if (*kind == CallKind::SqlSyntax && (name.starts_with("__json_arrayagg_") || name.starts_with("__json_objectagg_"))) || matches!(name.strip_prefix("pg_catalog.").unwrap_or(name), "count" | "sum" | "avg" | "min" | "max" | "bool_and" | "bool_or" | "every" | "bit_and" | "bit_or" | "bit_xor" | "string_agg" | "array_agg" | "xmlagg" | "json_agg" | "json_agg_strict" | "jsonb_agg" | "jsonb_agg_strict" | "json_object_agg" | "json_object_agg_strict" | "json_object_agg_unique" | "json_object_agg_unique_strict" | "jsonb_object_agg" | "jsonb_object_agg_strict" | "jsonb_object_agg_unique" | "jsonb_object_agg_unique_strict" | "percentile_cont" | "percentile_disc" | "mode" | "var_pop" | "var_samp" | "variance" | "stddev_pop" | "stddev_samp" | "stddev" | "corr" | "covar_pop" | "covar_samp" | "regr_slope" | "regr_intercept" | "regr_r2" | "regr_count" | "regr_avgx" | "regr_avgy" | "regr_sxx" | "regr_syy" | "regr_sxy" | "range_agg" | "range_intersect_agg")
        )
    }

    /// True for an aggregate *use* — an aggregate call with no `OVER` clause,
    /// which is what makes a query grouped. `sum(x) OVER (...)` names an
    /// aggregate but is a window function: it groups nothing, and asking
    /// [`Self::is_aggregate`] (which only looks at the name) would say it does.
    pub fn is_aggregate_use(&self) -> bool {
        self.is_aggregate() && matches!(self, Expr::Call { over: None, .. })
    }

    /// Whether syntax has only constant inputs. Catalog-aware callers still
    /// classify function volatility and named-type checks before evaluation.
    pub fn is_constant(&self, catalog_aware: bool) -> bool {
        /// Set-returning functions expand to multiple rows and are never a
        /// foldable constant.
        fn is_set_returning(name: &str) -> bool {
            super::query::is_builtin_set_routine(name)
        }
        match self {
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. } => true,
            Expr::WholeRow(_) | Expr::SchemaColumn { .. } => false,
            // A custom plan's parameter is a constant (`PARAM_FLAG_CONST`).
            Expr::Param(index) => crate::sql::eval::custom_plan_binds(*index),
            Expr::Column { .. }
            | Expr::RecursiveState { .. }
            | Expr::RoutineParam { .. }
            | Expr::OuterAggregate { .. }
            | Expr::Subquery(_)
            | Expr::RowSubquery { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. }
            | Expr::Exists(_)
            | Expr::HashedExists { .. }
            | Expr::ArraySubquery(_)
            | Expr::DefaultMarker => false,
            // A catalog-free probe cannot classify a named type's input or
            // checks. Catalog-aware evaluation decides whether these can fold.
            Expr::Cast { type_name, .. }
                if !catalog_aware
                    && crate::sql::types::ColType::from_sql_name(type_name).is_none() =>
            {
                false
            }
            Expr::Unary { operand, .. }
            | Expr::Cast { operand, .. }
            | Expr::BoundDefault {
                expression: operand,
                ..
            }
            | Expr::Collate { operand, .. }
            | Expr::IsNull { operand, .. } => operand.is_constant(catalog_aware),
            Expr::Binary { left, right, .. } => {
                left.is_constant(catalog_aware) && right.is_constant(catalog_aware)
            }
            Expr::InList { operand, list, .. } => {
                operand.is_constant(catalog_aware)
                    && list.iter().all(|e| e.is_constant(catalog_aware))
            }
            Expr::Like {
                operand,
                pattern,
                escape,
                ..
            } => {
                operand.is_constant(catalog_aware)
                    && pattern.is_constant(catalog_aware)
                    && escape.is_none_or(|expression| expression.is_constant(catalog_aware))
            }
            Expr::Match {
                operand, pattern, ..
            } => operand.is_constant(catalog_aware) && pattern.is_constant(catalog_aware),
            Expr::Case {
                operand,
                whens,
                otherwise,
                ..
            } => {
                operand
                    .map(|o| o.is_constant(catalog_aware))
                    .unwrap_or(true)
                    && whens
                        .iter()
                        .all(|(c, r)| c.is_constant(catalog_aware) && r.is_constant(catalog_aware))
                    && otherwise
                        .map(|e| e.is_constant(catalog_aware))
                        .unwrap_or(true)
            }
            // Aggregates, windows, set-returning functions, and non-immutable
            // calls are never constants. In particular, probing a volatile
            // call for plan-time errors would itself change session state.
            Expr::Call {
                name, args, over, ..
            } => {
                over.is_none()
                    && !self.is_aggregate()
                    && !is_set_returning(name)
                    && !is_nonimmutable_call(name, args.len())
                    && args.iter().all(|a| a.is_constant(catalog_aware))
            }
            Expr::Array(items) => items.iter().all(|e| e.is_constant(catalog_aware)),
            Expr::Subscript { base, index } => {
                base.is_constant(catalog_aware) && index.is_constant(catalog_aware)
            }
            Expr::Slice { base, lower, upper } => {
                base.is_constant(catalog_aware)
                    && lower.is_none_or(|e| e.is_constant(catalog_aware))
                    && upper.is_none_or(|e| e.is_constant(catalog_aware))
            }
            Expr::Field { base, .. } | Expr::RecordFieldIndex { base, .. } => {
                base.is_constant(catalog_aware)
            }
            Expr::AnyAll { operand, array, .. } => {
                operand.is_constant(catalog_aware) && array.is_constant(catalog_aware)
            }
        }
    }

    /// Whether the expression tree contains a function call — the marker of a
    /// non-constant DEFAULT (`now()`, `nextval(...)`, `random()`, …) that must be
    /// evaluated per inserted row rather than folded once.
    pub fn contains_call(&self) -> bool {
        self.contains_call_in(CallScope::Any)
    }

    /// Whether evaluating the expression can run a routine: a `ROW(...)`
    /// constructor only assembles its fields, so the planner can treat
    /// `ROW(1, 'a')::t` as the constant PostgreSQL folds it to.
    pub fn calls_routine(&self) -> bool {
        self.contains_call_in(CallScope::Routines)
    }

    fn contains_call_in(&self, scope: CallScope) -> bool {
        match self {
            Expr::Call { args, .. }
                if scope == CallScope::Routines && self.is_row_constructor() =>
            {
                args.iter().any(|argument| argument.contains_call_in(scope))
            }
            Expr::Call { .. } | Expr::OuterAggregate { .. } => true,
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. }
            | Expr::Column { .. }
            | Expr::RoutineParam { .. }
            | Expr::WholeRow(_)
            | Expr::SchemaColumn { .. }
            | Expr::RecursiveState { .. }
            | Expr::Param(_)
            | Expr::DefaultMarker => false,
            Expr::Unary { operand, .. }
            | Expr::Cast { operand, .. }
            | Expr::BoundDefault {
                expression: operand,
                ..
            }
            | Expr::Collate { operand, .. }
            | Expr::IsNull { operand, .. }
            | Expr::Field { base: operand, .. }
            | Expr::RecordFieldIndex { base: operand, .. } => operand.contains_call_in(scope),
            Expr::Slice { base, lower, upper } => {
                base.contains_call_in(scope)
                    || lower.is_some_and(|e| e.contains_call_in(scope))
                    || upper.is_some_and(|e| e.contains_call_in(scope))
            }
            Expr::Binary { left, right, .. }
            | Expr::Subscript {
                base: left,
                index: right,
            }
            | Expr::AnyAll {
                operand: left,
                array: right,
                ..
            } => left.contains_call_in(scope) || right.contains_call_in(scope),
            Expr::InList { operand, list, .. } => {
                operand.contains_call_in(scope) || list.iter().any(|e| e.contains_call_in(scope))
            }
            Expr::Like {
                operand,
                pattern,
                escape,
                ..
            } => {
                operand.contains_call_in(scope)
                    || pattern.contains_call_in(scope)
                    || escape.is_some_and(|expression| expression.contains_call_in(scope))
            }
            Expr::Match {
                operand, pattern, ..
            } => operand.contains_call_in(scope) || pattern.contains_call_in(scope),
            Expr::Case {
                operand,
                whens,
                otherwise,
                ..
            } => {
                operand.map(|o| o.contains_call_in(scope)).unwrap_or(false)
                    || whens
                        .iter()
                        .any(|(c, r)| c.contains_call_in(scope) || r.contains_call_in(scope))
                    || otherwise
                        .map(|o| o.contains_call_in(scope))
                        .unwrap_or(false)
            }
            Expr::Array(items) => items.iter().any(|e| e.contains_call_in(scope)),
            // A subquery-bearing default is rejected elsewhere; treat it as
            // non-foldable to be safe.
            Expr::Subquery(_)
            | Expr::RowSubquery { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. }
            | Expr::Exists(_)
            | Expr::HashedExists { .. }
            | Expr::ArraySubquery(_) => true,
        }
    }

    /// Whether the expression tree contains a subquery — disallowed in a column
    /// generation expression (0A000).
    pub fn contains_subquery(&self) -> bool {
        self.first_subquery().is_some()
    }

    /// The first subquery of the tree in source order: the one PostgreSQL's
    /// parse analysis reports.
    pub fn first_subquery(&self) -> Option<&Expr<'a>> {
        fn first<'s, 'a: 's>(
            mut expressions: impl Iterator<Item = &'s Expr<'a>>,
        ) -> Option<&'s Expr<'a>> {
            expressions.find_map(|expression| expression.first_subquery())
        }
        match self {
            Expr::Subquery(_)
            | Expr::RowSubquery { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. }
            | Expr::Exists(_)
            | Expr::ArraySubquery(_) => Some(self),
            Expr::HashedExists { any, .. } => any.first_subquery(),
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. }
            | Expr::Column { .. }
            | Expr::RoutineParam { .. }
            | Expr::WholeRow(_)
            | Expr::SchemaColumn { .. }
            | Expr::RecursiveState { .. }
            | Expr::Param(_)
            | Expr::OuterAggregate { .. }
            | Expr::DefaultMarker => None,
            Expr::Unary { operand, .. }
            | Expr::Cast { operand, .. }
            | Expr::BoundDefault {
                expression: operand,
                ..
            }
            | Expr::Collate { operand, .. }
            | Expr::IsNull { operand, .. }
            | Expr::Field { base: operand, .. }
            | Expr::RecordFieldIndex { base: operand, .. } => operand.first_subquery(),
            Expr::Slice { base, lower, upper } => {
                first([Some(*base), *lower, *upper].into_iter().flatten())
            }
            Expr::Binary { left, right, .. }
            | Expr::Subscript {
                base: left,
                index: right,
            }
            | Expr::AnyAll {
                operand: left,
                array: right,
                ..
            }
            | Expr::Match {
                operand: left,
                pattern: right,
                ..
            } => first([*left, *right].into_iter()),
            Expr::Call {
                args,
                order_by,
                over,
                filter,
                ..
            } => first(args.iter().copied())
                .or_else(|| first(order_by.iter().map(|order| order.expression)))
                .or_else(|| filter.and_then(|filter| filter.first_subquery()))
                .or_else(|| {
                    let window = (*over)?;
                    first(window.partition_by.iter().copied())
                        .or_else(|| first(window.order_by.iter().map(|order| order.expression)))
                        .or_else(|| {
                            let frame = window.frame?;
                            first([frame.start, frame.end].into_iter().filter_map(|bound| {
                                match bound {
                                    FrameBound::Preceding(expression)
                                    | FrameBound::Following(expression) => Some(expression),
                                    _ => None,
                                }
                            }))
                        })
                }),
            Expr::InList { operand, list, .. } => {
                first(core::iter::once(*operand).chain(list.iter().copied()))
            }
            Expr::Like {
                operand,
                pattern,
                escape,
                ..
            } => first(
                [Some(*operand), Some(*pattern), *escape]
                    .into_iter()
                    .flatten(),
            ),
            Expr::Case {
                operand,
                whens,
                otherwise,
                ..
            } => first(
                operand
                    .iter()
                    .copied()
                    .chain(
                        whens
                            .iter()
                            .flat_map(|(condition, result)| [*condition, *result]),
                    )
                    .chain(*otherwise),
            ),
            Expr::Array(items) => first(items.iter().copied()),
        }
    }

    /// Whether the tree calls a volatile or stable function — one whose value can
    /// vary across rows or statements (`now`, `random`, `nextval`, `current_user`,
    /// …). Such a function is disallowed in a column generation expression
    /// (PostgreSQL requires immutability, 42P17). Every other function is treated
    /// as immutable.
    pub fn contains_nonimmutable_function(&self) -> Option<&str> {
        self.find_function(&is_nonimmutable_call)
    }

    /// As [`Self::contains_nonimmutable_function`], also treating a function
    /// as non-immutable when `changed` reports that the database altered it.
    pub fn contains_nonimmutable_function_with(
        &self,
        changed: &dyn Fn(&str) -> bool,
    ) -> Option<&str> {
        self.find_function(&|name, arity| is_nonimmutable_call(name, arity) || changed(name))
    }

    /// The volatile subset relevant to PostgreSQL's CTE inlining rule.
    pub fn contains_volatile_function(&self) -> Option<&str> {
        self.find_function(&|name, _| is_volatile_function(name))
    }

    pub(crate) fn find_function(&self, matches: &dyn Fn(&str, usize) -> bool) -> Option<&str> {
        match self {
            Expr::Call { name, args, .. } => {
                if matches(name, args.len()) {
                    return Some(name);
                }
                args.iter().find_map(|a| a.find_function(matches))
            }
            Expr::OuterAggregate { call, .. } => call.find_function(matches),
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. }
            | Expr::Column { .. }
            | Expr::RoutineParam { .. }
            | Expr::WholeRow(_)
            | Expr::SchemaColumn { .. }
            | Expr::RecursiveState { .. }
            | Expr::Param(_)
            | Expr::DefaultMarker
            | Expr::Subquery(_)
            | Expr::RowSubquery { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. }
            | Expr::Exists(_)
            | Expr::HashedExists { .. }
            | Expr::ArraySubquery(_) => None,
            Expr::Unary { operand, .. }
            | Expr::Cast { operand, .. }
            | Expr::BoundDefault {
                expression: operand,
                ..
            }
            | Expr::Collate { operand, .. }
            | Expr::IsNull { operand, .. }
            | Expr::Field { base: operand, .. }
            | Expr::RecordFieldIndex { base: operand, .. } => operand.find_function(matches),
            Expr::Slice { base, lower, upper } => base
                .find_function(matches)
                .or_else(|| lower.and_then(|e| e.find_function(matches)))
                .or_else(|| upper.and_then(|e| e.find_function(matches))),
            Expr::Binary { left, right, .. }
            | Expr::Subscript {
                base: left,
                index: right,
            }
            | Expr::AnyAll {
                operand: left,
                array: right,
                ..
            } => left
                .find_function(matches)
                .or_else(|| right.find_function(matches)),
            Expr::InList { operand, list, .. } => operand
                .find_function(matches)
                .or_else(|| list.iter().find_map(|e| e.find_function(matches))),
            Expr::Like {
                operand,
                pattern,
                escape,
                ..
            } => operand
                .find_function(matches)
                .or_else(|| pattern.find_function(matches))
                .or_else(|| escape.and_then(|expression| expression.find_function(matches))),
            Expr::Match {
                operand, pattern, ..
            } => operand
                .find_function(matches)
                .or_else(|| pattern.find_function(matches)),
            Expr::Case {
                operand,
                whens,
                otherwise,
                ..
            } => operand
                .and_then(|o| o.find_function(matches))
                .or_else(|| {
                    whens.iter().find_map(|(c, r)| {
                        c.find_function(matches)
                            .or_else(|| r.find_function(matches))
                    })
                })
                .or_else(|| otherwise.and_then(|o| o.find_function(matches))),
            Expr::Array(items) => items.iter().find_map(|e| e.find_function(matches)),
        }
    }

    /// Visits every column reference in the tree (by unqualified name), for
    /// validating a generation expression's dependencies.
    pub fn for_each_column(&self, f: &mut dyn FnMut(&str)) {
        match self {
            Expr::Column { name, .. } | Expr::RoutineParam { name, .. } => f(name),
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. }
            | Expr::WholeRow(_)
            | Expr::SchemaColumn { .. }
            | Expr::RecursiveState { .. }
            | Expr::Param(_)
            | Expr::OuterAggregate { .. }
            | Expr::DefaultMarker
            | Expr::Subquery(_)
            | Expr::RowSubquery { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. }
            | Expr::Exists(_)
            | Expr::HashedExists { .. }
            | Expr::ArraySubquery(_) => {}
            Expr::Unary { operand, .. }
            | Expr::Cast { operand, .. }
            | Expr::BoundDefault {
                expression: operand,
                ..
            }
            | Expr::Collate { operand, .. }
            | Expr::IsNull { operand, .. }
            | Expr::Field { base: operand, .. }
            | Expr::RecordFieldIndex { base: operand, .. } => operand.for_each_column(f),
            Expr::Slice { base, lower, upper } => {
                base.for_each_column(f);
                if let Some(e) = lower {
                    e.for_each_column(f);
                }
                if let Some(e) = upper {
                    e.for_each_column(f);
                }
            }
            Expr::Binary { left, right, .. }
            | Expr::Subscript {
                base: left,
                index: right,
            }
            | Expr::AnyAll {
                operand: left,
                array: right,
                ..
            } => {
                left.for_each_column(f);
                right.for_each_column(f);
            }
            Expr::Call { args, .. } => args.iter().for_each(|a| a.for_each_column(f)),
            Expr::InList { operand, list, .. } => {
                operand.for_each_column(f);
                list.iter().for_each(|e| e.for_each_column(f));
            }
            Expr::Like {
                operand,
                pattern,
                escape,
                ..
            } => {
                operand.for_each_column(f);
                pattern.for_each_column(f);
                if let Some(expression) = escape {
                    expression.for_each_column(f);
                }
            }
            Expr::Match {
                operand, pattern, ..
            } => {
                operand.for_each_column(f);
                pattern.for_each_column(f);
            }
            Expr::Case {
                operand,
                whens,
                otherwise,
                ..
            } => {
                if let Some(o) = operand {
                    o.for_each_column(f);
                }
                for (c, r) in *whens {
                    c.for_each_column(f);
                    r.for_each_column(f);
                }
                if let Some(o) = otherwise {
                    o.for_each_column(f);
                }
            }
            Expr::Array(items) => items.iter().for_each(|e| e.for_each_column(f)),
        }
    }

    /// Visits column references while preserving an optional table qualifier.
    /// Subqueries own their bindings and are visited by their enclosing query;
    /// the operand an `IN`, `ANY` or `ALL` subquery compares belongs to this
    /// query.
    pub fn for_each_column_reference(&self, f: &mut dyn FnMut(Option<&str>, &str)) {
        match self {
            Expr::Column { qualifier, name } => f(*qualifier, name),
            Expr::HashedExists { any, .. } => any.for_each_column_reference(f),
            Expr::InSubquery { operand, .. } | Expr::QuantifiedSubquery { operand, .. } => {
                operand.for_each_column_reference(f);
            }
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. }
            | Expr::WholeRow(_)
            | Expr::SchemaColumn { .. }
            | Expr::RecursiveState { .. }
            | Expr::Param(_)
            | Expr::OuterAggregate { .. }
            | Expr::RoutineParam { .. }
            | Expr::DefaultMarker
            | Expr::Subquery(_)
            | Expr::RowSubquery { .. }
            | Expr::Exists(_)
            | Expr::ArraySubquery(_) => {}
            Expr::Unary { operand, .. }
            | Expr::Cast { operand, .. }
            | Expr::BoundDefault {
                expression: operand,
                ..
            }
            | Expr::Collate { operand, .. }
            | Expr::IsNull { operand, .. }
            | Expr::Field { base: operand, .. }
            | Expr::RecordFieldIndex { base: operand, .. } => operand.for_each_column_reference(f),
            Expr::Slice { base, lower, upper } => {
                base.for_each_column_reference(f);
                if let Some(expression) = lower {
                    expression.for_each_column_reference(f);
                }
                if let Some(expression) = upper {
                    expression.for_each_column_reference(f);
                }
            }
            Expr::Binary { left, right, .. }
            | Expr::Subscript {
                base: left,
                index: right,
            }
            | Expr::AnyAll {
                operand: left,
                array: right,
                ..
            } => {
                left.for_each_column_reference(f);
                right.for_each_column_reference(f);
            }
            Expr::Call { args, .. } => args.iter().for_each(|argument| {
                argument.for_each_column_reference(f);
            }),
            Expr::InList { operand, list, .. } => {
                operand.for_each_column_reference(f);
                list.iter()
                    .for_each(|expression| expression.for_each_column_reference(f));
            }
            Expr::Like {
                operand,
                pattern,
                escape,
                ..
            } => {
                operand.for_each_column_reference(f);
                pattern.for_each_column_reference(f);
                if let Some(expression) = escape {
                    expression.for_each_column_reference(f);
                }
            }
            Expr::Match {
                operand, pattern, ..
            } => {
                operand.for_each_column_reference(f);
                pattern.for_each_column_reference(f);
            }
            Expr::Case {
                operand,
                whens,
                otherwise,
                ..
            } => {
                if let Some(expression) = operand {
                    expression.for_each_column_reference(f);
                }
                for (condition, result) in *whens {
                    condition.for_each_column_reference(f);
                    result.for_each_column_reference(f);
                }
                if let Some(expression) = otherwise {
                    expression.for_each_column_reference(f);
                }
            }
            Expr::Array(items) => items.iter().for_each(|expression| {
                expression.for_each_column_reference(f);
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
    /// `~` bitwise NOT (integers).
    BitNot,
    /// PostgreSQL's prefix arithmetic operators `|/`, `||/` and `@`. They are
    /// operators rather than the functions they compute — a column they produce
    /// is `?column?`, not `sqrt` — so they are their own nodes and delegate to
    /// those functions when evaluated.
    SquareRoot,
    CubeRoot,
    AbsoluteValue,
    /// `!! tsquery`, the text-search NOT operator.
    TextSearchNot,
}

impl UnaryOp {
    /// The scalar function a prefix arithmetic operator computes.
    pub fn arithmetic_function(self) -> Option<&'static str> {
        match self {
            UnaryOp::SquareRoot => Some("sqrt"),
            UnaryOp::CubeRoot => Some("cbrt"),
            UnaryOp::AbsoluteValue => Some("abs"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    /// Locale-independent text ordering operators used by pattern operator
    /// classes (`~<~`, `~<=~`, `~>~`, and `~>=~`).
    PatternLt,
    PatternLtEq,
    PatternGt,
    PatternGtEq,
    And,
    Or,
    Concat,
    /// `@@`.
    TextSearchMatch,
    /// `@@@`, PostgreSQL's deprecated `tsvector`/`tsquery` match operator: a
    /// separate operator, which a user may also define for other types.
    TextSearchMatchAlias,
    /// `<->` between two tsquery values.
    TextSearchPhrase,
    /// `json -> key/index` — returns json/jsonb.
    JsonGet,
    /// `json ->> key/index` — returns text.
    JsonGetText,
    /// `json #> path` — extract by text[] path, returns json/jsonb.
    JsonPath,
    /// `json #>> path` — extract by text[] path, returns text.
    JsonPathText,
    /// `jsonb #- path` — delete the value at a text[] path, returns jsonb.
    JsonDeletePath,
    /// `jsonb ? key` — does the object have the key (or the array the element)?
    JsonExists,
    /// `jsonb ?| array` — does it have any of the keys?
    JsonExistsAny,
    /// `jsonb ?& array` — does it have all of the keys?
    JsonExistsAll,
    /// `jsonb @? jsonpath` — does the path produce any item?
    JsonPathExists,
    /// PostgreSQL's text prefix predicate (`^@`, implemented by starts_with).
    StartsWith,
    /// Integer bitwise operators.
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    /// `^` exponentiation (double precision).
    Pow,
    /// `@>` contains, `<@` contained by, `&&` overlaps (ranges).
    Contains,
    ContainedBy,
    Overlaps,
    /// `&<` does not extend right, `&>` does not extend left, `-|-` adjacent
    /// (ranges). `<<`/`>>` reuse `Shl`/`Shr`; `+`/`-`/`*` reuse the arithmetic
    /// operators (dispatched on range operands).
    NotRightOf,
    NotLeftOf,
    Adjacent,
    Same,
    Below,
    Above,
    NotAbove,
    NotBelow,
    BelowPoint,
    AbovePoint,
    /// `<<=` network "is contained within or equals", `>>=` network "contains
    /// or equals". (`<<`/`>>` reuse `Shl`/`Shr`, dispatched on network operands.)
    NetContainedEq,
    NetContainsEq,
    /// Pattern match, used only as the operator of a quantified `LIKE ANY/ALL`
    /// (`ILike` is the case-insensitive form). Plain `x LIKE y` uses `Expr::Like`.
    Like,
    ILike,
    /// POSIX match, used only as the operator of a quantified `~ ANY/ALL`
    /// (`RegexIMatch` is `~*`). Plain `x ~ y` uses `Expr::Match`.
    RegexMatch,
    RegexIMatch,
    /// The negated forms (`!~~`, `!~~*`, `!~`, `!~*`) of the quantified
    /// pattern operators above.
    NotLike,
    NotILike,
    RegexNotMatch,
    RegexNotIMatch,
}

impl BinaryOp {
    pub(crate) const fn from_operator_name(name: &str) -> Option<Self> {
        Some(match name.as_bytes() {
            b"+" => Self::Add,
            b"-" => Self::Sub,
            b"*" => Self::Mul,
            b"/" => Self::Div,
            b"%" => Self::Mod,
            b"=" => Self::Eq,
            b"<>" | b"!=" => Self::NotEq,
            b"<" => Self::Lt,
            b"<=" => Self::LtEq,
            b">" => Self::Gt,
            b">=" => Self::GtEq,
            b"~<~" => Self::PatternLt,
            b"~<=~" => Self::PatternLtEq,
            b"~>~" => Self::PatternGt,
            b"~>=~" => Self::PatternGtEq,
            b"||" => Self::Concat,
            b"@@" => Self::TextSearchMatch,
            b"@@@" => Self::TextSearchMatchAlias,
            b"<->" => Self::TextSearchPhrase,
            b"->" => Self::JsonGet,
            b"->>" => Self::JsonGetText,
            b"#>" => Self::JsonPath,
            b"#>>" => Self::JsonPathText,
            b"#-" => Self::JsonDeletePath,
            b"?" => Self::JsonExists,
            b"?|" => Self::JsonExistsAny,
            b"?&" => Self::JsonExistsAll,
            b"@?" => Self::JsonPathExists,
            b"^@" => Self::StartsWith,
            b"&" => Self::BitAnd,
            b"|" => Self::BitOr,
            b"#" => Self::BitXor,
            b"<<" => Self::Shl,
            b">>" => Self::Shr,
            b"^" => Self::Pow,
            b"@>" => Self::Contains,
            b"<@" => Self::ContainedBy,
            b"&&" => Self::Overlaps,
            b"&<" => Self::NotRightOf,
            b"&>" => Self::NotLeftOf,
            b"-|-" => Self::Adjacent,
            b"~=" => Self::Same,
            b"<<|" => Self::Below,
            b"|>>" => Self::Above,
            b"&<|" => Self::NotAbove,
            b"|&>" => Self::NotBelow,
            b"<^" => Self::BelowPoint,
            b">^" => Self::AbovePoint,
            b"<<=" => Self::NetContainedEq,
            b">>=" => Self::NetContainsEq,
            _ => return None,
        })
    }

    pub(crate) const fn operator_name(self) -> Option<&'static str> {
        Some(match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::Eq => "=",
            Self::NotEq => "<>",
            Self::Lt => "<",
            Self::LtEq => "<=",
            Self::Gt => ">",
            Self::GtEq => ">=",
            Self::PatternLt => "~<~",
            Self::PatternLtEq => "~<=~",
            Self::PatternGt => "~>~",
            Self::PatternGtEq => "~>=~",
            Self::Concat => "||",
            Self::TextSearchMatch => "@@",
            Self::TextSearchMatchAlias => "@@@",
            Self::TextSearchPhrase => "<->",
            Self::JsonGet => "->",
            Self::JsonGetText => "->>",
            Self::JsonPath => "#>",
            Self::JsonPathText => "#>>",
            Self::JsonDeletePath => "#-",
            Self::JsonExists => "?",
            Self::JsonExistsAny => "?|",
            Self::JsonExistsAll => "?&",
            Self::JsonPathExists => "@?",
            Self::StartsWith => "^@",
            Self::BitAnd => "&",
            Self::BitOr => "|",
            Self::BitXor => "#",
            Self::Shl => "<<",
            Self::Shr => ">>",
            Self::Pow => "^",
            Self::Contains => "@>",
            Self::ContainedBy => "<@",
            Self::Overlaps => "&&",
            Self::NotRightOf => "&<",
            Self::NotLeftOf => "&>",
            Self::Adjacent => concat!("-", "|", "-"),
            Self::Same => "~=",
            Self::Below => "<<|",
            Self::Above => "|>>",
            Self::NotAbove => "&<|",
            Self::NotBelow => "|&>",
            Self::BelowPoint => "<^",
            Self::AbovePoint => ">^",
            Self::NetContainedEq => "<<=",
            Self::NetContainsEq => ">>=",
            Self::Like => "~~",
            Self::ILike => "~~*",
            Self::RegexMatch => "~",
            Self::RegexIMatch => "~*",
            Self::NotLike => "!~~",
            Self::NotILike => "!~~*",
            Self::RegexNotMatch => "!~",
            Self::RegexNotIMatch => "!~*",
            Self::And | Self::Or => return None,
        })
    }

    /// Binding power for the Pratt parser; higher binds tighter.
    /// Mirrors PostgreSQL's operator precedence table.
    pub fn precedence(self) -> u8 {
        match self {
            Self::Or => 1,
            Self::And => 2,
            Self::Eq
            | Self::NotEq
            | Self::Lt
            | Self::LtEq
            | Self::Gt
            | Self::GtEq
            | Self::PatternLt
            | Self::PatternLtEq
            | Self::PatternGt
            | Self::PatternGtEq => 4,
            // Containment/overlap/adjacency operators bind like comparisons.
            Self::Contains | Self::ContainedBy | Self::Overlaps => 4,
            Self::TextSearchMatch | Self::TextSearchMatchAlias => 4,
            Self::NotRightOf | Self::NotLeftOf | Self::Adjacent => 4,
            Self::Same
            | Self::Below
            | Self::Above
            | Self::NotAbove
            | Self::NotBelow
            | Self::BelowPoint
            | Self::AbovePoint => 4,
            Self::NetContainedEq | Self::NetContainsEq => 4,
            Self::Like
            | Self::ILike
            | Self::RegexMatch
            | Self::RegexIMatch
            | Self::NotLike
            | Self::NotILike
            | Self::RegexNotMatch
            | Self::RegexNotIMatch => 4,
            Self::JsonExists | Self::JsonExistsAny | Self::JsonExistsAll | Self::JsonPathExists => {
                4
            }
            Self::StartsWith => 4,
            Self::Concat => 5,
            Self::TextSearchPhrase => 5,
            // Bitwise OR/XOR/AND and shifts sit between comparison and addition,
            // matching PostgreSQL (they are non-standard, mid-precedence).
            Self::BitOr | Self::BitXor => 5,
            Self::BitAnd => 5,
            Self::Shl | Self::Shr => 5,
            Self::Add | Self::Sub => 6,
            Self::Mul | Self::Div | Self::Mod => 7,
            // Exponentiation binds tighter than multiplication.
            Self::Pow => 8,
            // JSON accessors bind tightest among binary operators.
            Self::JsonGet
            | Self::JsonGetText
            | Self::JsonPath
            | Self::JsonPathText
            | Self::JsonDeletePath => 9,
        }
    }
}
