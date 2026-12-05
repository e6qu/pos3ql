//! Parsing the data-definition statements.
//!
//! `CREATE TABLE` and its column definitions, constraints and `LIKE` clauses;
//! `CREATE INDEX`; `CREATE VIEW`; and the `DROP` family. Split from the rest of
//! the parser as a second `impl Parser` block: these share the cursor and the
//! token helpers with every other statement, but nothing else refers to them.

use super::{
    ColumnDef, CreateTable, DropTable, FkAction, LikeClause, PARSE_MESSAGE_BYTES, ParseError,
    Parser, QualName, Stmt, TableConstraint, Tok,
};
use crate::mem::arena::ArenaList;
use crate::sql::ast::{
    AggregateArgument, AggregateArguments, AggregateDefinition, AggregateFinal,
    AggregateFinalModify, AggregateIdentity, AggregateMoving, AggregatePartial, AlterDomainAction,
    AlterEventTriggerAction, AlterExtensionAction, AlterForeignDataWrapperAction,
    AlterForeignServerAction, AlterIndexAction, AlterOperatorAction, AlterOperatorClassAction,
    AlterOperatorFamilyAction, AlterPublicationAction, AlterRoutineAction, AlterStatisticsAction,
    AlterTablespaceAction, AlterTriggerAction, AlterTypeAction, BtreeStrategy, CastContext,
    CastMethod, ConstraintMode, ConstraintTiming, ConstraintValidation, CreateCast, CreateDomain,
    CreateEventTrigger, CreateForeignDataWrapper, CreateForeignServer, CreateForeignTable,
    CreateOperator, CreateOperatorClass, CreateRoutine, CreateRule, CreateSchemaElement,
    CreateStatistics, CreateTextSearchConfiguration, CreateTextSearchDictionary,
    CreateTextSearchParser, CreateTextSearchTemplate, CreateTransform, CreateTrigger, DomainCheck,
    EventTriggerEvent, Expr, ExtensionMemberIdentity, ExtensionRelationKind, ForeignDataHandler,
    ForeignDataValidator, ForeignOption, ForeignOptionAction, ForeignSchemaSelection, ForeignUser,
    ImportForeignSchema, IndexAccessMethod, IndexBuildMode, IndexStorageOptionNames,
    IndexStorageOptions, IndexTargetScope, OperatorClassMember, OperatorFamilyMember,
    OperatorFamilyMemberIdentity, OperatorIdentity, OperatorOperands, PartitionBound,
    PartitionClause, PartitionStrategy, PolicyCommand, PolicyExpression, PolicyIdentity,
    PolicyPermissiveness, PolicyRole, PublicationDescendants, PublicationOperations,
    PublicationTarget, RelationPersistence, RelationStorageOptions, RoleOptions, RoutineArgument,
    RoutineArgumentMode, RoutineArgumentType, RoutineCreateKind, RoutineIdentity, RoutineParallel,
    RoutineResultColumn, RoutineTargetKind, RuleAction, RuleEvent, RuleMode, SchemaAuthorization,
    SchemaName, SourcePosition, StatisticsExpression, StatisticsKey, StatisticsKeys,
    StatisticsKinds, StatisticsName, StatisticsTarget, SubscriptionBehavior, SubscriptionConnect,
    SubscriptionOptions, SubscriptionOrigin, SubscriptionSlotName, SubscriptionSlotPlan,
    SubscriptionStreaming, SubscriptionSynchronousCommit, TableAccessMethod, TableMembership,
    TablespaceOptionNames, TablespaceOptions, TextSearchConfigurationSource, TextSearchObjectKind,
    TextSearchOption, TransformFunction, TriggerEvent, TriggerIdentity, TriggerKind, TriggerTiming,
    TriggerTransitionTables, ViewSecurity, ViewSecurityBarrier,
};
use crate::sql::eval::sqlstate;

/// PostgreSQL's constraint attribute bits (`CAS_*` in its grammar).
const CAS_NOT_DEFERRABLE: u8 = 1 << 0;
const CAS_DEFERRABLE: u8 = 1 << 1;
const CAS_INITIALLY_IMMEDIATE: u8 = 1 << 2;
const CAS_INITIALLY_DEFERRED: u8 = 1 << 3;
const CAS_NOT_VALID: u8 = 1 << 4;
const CAS_NO_INHERIT: u8 = 1 << 5;
const CAS_NOT_ENFORCED: u8 = 1 << 6;
const CAS_ENFORCED: u8 = 1 << 7;

/// The attributes a constraint kind may carry, as PostgreSQL's
/// `processCASbits` permits them; `kind` names the kind in its errors.
#[derive(Clone, Copy)]
pub(super) struct ConstraintAttributeRules {
    kind: &'static str,
    defer: bool,
    enforce: bool,
    not_valid: bool,
    no_inherit: bool,
}

impl ConstraintAttributeRules {
    const fn key(kind: &'static str) -> Self {
        Self {
            kind,
            defer: true,
            enforce: false,
            not_valid: false,
            no_inherit: false,
        }
    }
    pub(super) const UNIQUE: Self = Self::key("UNIQUE");
    pub(super) const PRIMARY_KEY: Self = Self::key("PRIMARY KEY");
    pub(super) const EXCLUDE: Self = Self::key("EXCLUDE");
    pub(super) const CHECK: Self = Self {
        kind: "CHECK",
        defer: false,
        enforce: true,
        not_valid: true,
        no_inherit: true,
    };
    pub(super) const NOT_NULL: Self = Self {
        kind: "NOT NULL",
        defer: false,
        enforce: false,
        not_valid: true,
        no_inherit: true,
    };
    pub(super) const FOREIGN_KEY: Self = Self {
        kind: "FOREIGN KEY",
        defer: true,
        enforce: true,
        not_valid: true,
        no_inherit: false,
    };
}

/// A table constraint's resolved attributes.
pub(super) struct ConstraintAttributes {
    pub(super) timing: ConstraintTiming,
    pub(super) validation: ConstraintValidation,
    pub(super) no_inherit: bool,
}

/// Where a constraint is written, which decides what its attributes mean.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ConstraintSite {
    CreateTable,
    CreateForeignTable,
    AlterTable,
    /// After a column definition, where attributes are separate elements.
    Column,
}

impl ConstraintSite {
    /// PostgreSQL skips validating a CHECK or FOREIGN KEY written `NOT
    /// VALID` on a new ordinary table and marks it valid; a foreign table's
    /// and an added constraint stay not valid.
    fn written_validation(self, validation: ConstraintValidation) -> ConstraintValidation {
        if self == Self::CreateTable && validation == ConstraintValidation::EnforcedNotValid {
            ConstraintValidation::EnforcedValidated
        } else {
            validation
        }
    }
}

/// The constraint a column attribute element follows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ColumnAttributeTarget {
    /// None, or one that takes no attributes.
    None,
    Key,
    ForeignKey,
    Check,
}

fn multiple_deferrability(at: usize) -> ParseError {
    positioned_syntax_error(at, "multiple DEFERRABLE/NOT DEFERRABLE clauses not allowed")
}

fn multiple_enforcement(at: usize) -> ParseError {
    positioned_syntax_error(at, "multiple ENFORCED/NOT ENFORCED clauses not allowed")
}

fn deferred_not_deferrable(at: usize) -> ParseError {
    positioned_syntax_error(
        at,
        "constraint declared INITIALLY DEFERRED must be DEFERRABLE",
    )
}

fn positioned_syntax_error(at: usize, message: &str) -> ParseError {
    let mut error = ParseError::new(at, message);
    error.cursor = Some(at);
    error
}

/// The column attributes [`Parser::column_clauses`] keeps on the column
/// definition itself.
pub(super) struct ColumnClauses<'a> {
    pub(super) not_null: bool,
    pub(super) not_null_name: Option<&'a str>,
    pub(super) not_null_inheritable: bool,
    pub(super) unique: bool,
    pub(super) primary: bool,
    pub(super) default: Option<&'a Expr<'a>>,
    pub(super) default_text: Option<&'a str>,
    pub(super) generated_text: Option<&'a str>,
    pub(super) generated_kind: crate::storage::Generation,
    pub(super) identity: Option<crate::sql::ast::IdentitySpec<'a>>,
    /// The column's `COLLATE` and its keyword's location, written anywhere
    /// among the column's qualifiers (`SplitColQualList`).
    pub(super) collation: Option<(crate::sql::ast::ParsedCollation<'a>, SourcePosition)>,
}

fn rule_action_statement(statement: &Stmt<'_>) -> bool {
    match statement {
        Stmt::Select(_)
        | Stmt::SetQuery(_)
        | Stmt::Insert(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::Notify { .. } => true,
        Stmt::With { statement, .. } => rule_action_statement(statement),
        _ => false,
    }
}

fn rule_action_name(statement: &Stmt<'_>) -> &'static str {
    match statement {
        Stmt::Select(_) | Stmt::SetQuery(_) => "SELECT",
        Stmt::Insert(_) => "INSERT",
        Stmt::Update(_) => "UPDATE",
        Stmt::Delete(_) => "DELETE",
        Stmt::Notify { .. } => "NOTIFY",
        Stmt::With { statement, .. } => rule_action_name(statement),
        _ => "utility",
    }
}
use crate::stack_format;
use crate::storage::MAX_INDEX_COLS;

fn index_expression_source<'a>(expression: &Expr<'a>, text: &'a str) -> &'a str {
    // PostgreSQL's index definition printer discards redundant grouping around
    // a function call, while arithmetic grouping remains semantically useful.
    if !matches!(expression, Expr::Call { .. }) {
        return text;
    }
    let mut text = text.trim();
    while text.starts_with('(') && text.ends_with(')') {
        text = text[1..text.len() - 1].trim();
    }
    text
}

#[derive(Clone, Copy)]
struct AggregateOptions<'a> {
    transition: Option<QualName<'a>>,
    state_type: Option<&'a str>,
    state_space: Option<u32>,
    final_function: Option<QualName<'a>>,
    final_extra: Option<bool>,
    final_modify: Option<AggregateFinalModify>,
    combine: Option<QualName<'a>>,
    serial: Option<QualName<'a>>,
    deserial: Option<QualName<'a>>,
    initial_condition: Option<&'a str>,
    moving_transition: Option<QualName<'a>>,
    moving_inverse: Option<QualName<'a>>,
    moving_state_type: Option<&'a str>,
    moving_state_space: Option<u32>,
    moving_final: Option<QualName<'a>>,
    moving_final_extra: Option<bool>,
    moving_final_modify: Option<AggregateFinalModify>,
    moving_initial_condition: Option<&'a str>,
    sort_operator: Option<&'a str>,
    parallel: Option<RoutineParallel>,
    hypothetical: Option<bool>,
}

impl AggregateOptions<'_> {
    const EMPTY: Self = Self {
        transition: None,
        state_type: None,
        state_space: None,
        final_function: None,
        final_extra: None,
        final_modify: None,
        combine: None,
        serial: None,
        deserial: None,
        initial_condition: None,
        moving_transition: None,
        moving_inverse: None,
        moving_state_type: None,
        moving_state_space: None,
        moving_final: None,
        moving_final_extra: None,
        moving_final_modify: None,
        moving_initial_condition: None,
        sort_operator: None,
        parallel: None,
        hypothetical: None,
    };
}

impl<'a> Parser<'a> {
    fn index_collation_operand_source(&self, mut source: &'a str) -> Result<&'a str, ParseError> {
        use crate::sql::lexer::Lexer;
        loop {
            source = source.trim();
            if !source.starts_with('(') || !source.ends_with(')') {
                break;
            }
            let mut lexer = Lexer::new(source, self.arena);
            let mut depth = 0;
            let mut grouped = false;
            loop {
                match lexer
                    .next_token()
                    .map_err(|_| self.err_here("invalid index expression"))?
                {
                    Tok::Op("(") => depth += 1,
                    Tok::Op(")") => {
                        depth -= 1;
                        if depth == 0 {
                            grouped = lexer.token_end() == source.len();
                            break;
                        }
                    }
                    Tok::Eof => break,
                    _ => {}
                }
            }
            if !grouped {
                break;
            }
            source = &source[1..source.len() - 1];
        }
        let mut lexer = Lexer::new(source, self.arena);
        let mut depth = 0;
        let mut collation = None;
        loop {
            match lexer
                .next_token()
                .map_err(|_| self.err_here("invalid index expression"))?
            {
                Tok::Op("(" | "[") => depth += 1,
                Tok::Op(")" | "]") => depth -= 1,
                Tok::Ident("collate") if depth == 0 => collation = Some(lexer.token_start()),
                Tok::Eof => break,
                _ => {}
            }
        }
        collation
            .map(|at| source[..at].trim_end())
            .ok_or_else(|| self.err_here("index collation source is missing"))
    }

    fn event_trigger_event(&mut self) -> Result<EventTriggerEvent, ParseError> {
        let event = self.any_ident("event trigger event")?;
        if event.eq_ignore_ascii_case("login") {
            Ok(EventTriggerEvent::Login)
        } else if event.eq_ignore_ascii_case("ddl_command_start") {
            Ok(EventTriggerEvent::DdlCommandStart)
        } else if event.eq_ignore_ascii_case("ddl_command_end") {
            Ok(EventTriggerEvent::DdlCommandEnd)
        } else if event.eq_ignore_ascii_case("sql_drop") {
            Ok(EventTriggerEvent::SqlDrop)
        } else if event.eq_ignore_ascii_case("table_rewrite") {
            Ok(EventTriggerEvent::TableRewrite)
        } else {
            Err(self.err_here("unrecognized event name"))
        }
    }

    fn create_event_trigger(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("event trigger name")?;
        self.expect_ident("on")?;
        let event = self.event_trigger_event()?;
        let tags = if self.eat_ident("when")? {
            if !event.supports_tag_filter() {
                return Err(self.err_here("WHEN clause is not supported for this event"));
            }
            self.expect_ident("tag")?;
            self.expect_ident("in")?;
            self.expect_op("(")?;
            let mut tags = ArenaList::new(self.arena);
            loop {
                let tag = self.str_literal("command tag")?;
                self.push(&mut tags, tag)?;
                if self.eat_op(")")? {
                    break;
                }
                self.expect_op(",")?;
            }
            if self.eat_ident("and")? {
                return Err(self.err_here("filter variable TAG specified more than once"));
            }
            tags.as_slice()
        } else {
            &[]
        };
        self.expect_ident("execute")?;
        if !self.eat_ident("function")? {
            self.expect_ident("procedure")?;
        }
        let function = self.qual_name("event trigger function")?;
        self.expect_op("(")?;
        self.expect_op(")")?;
        Ok(Stmt::CreateEventTrigger(CreateEventTrigger {
            name,
            event,
            tags,
            function,
        }))
    }

    pub(super) fn alter_event_trigger(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("event trigger name")?;
        let action = if self.eat_ident("disable")? {
            AlterEventTriggerAction::SetEnabled(crate::sql::ast::TriggerEnableMode::Disabled)
        } else if self.eat_ident("enable")? {
            AlterEventTriggerAction::SetEnabled(if self.eat_ident("replica")? {
                crate::sql::ast::TriggerEnableMode::Replica
            } else if self.eat_ident("always")? {
                crate::sql::ast::TriggerEnableMode::Always
            } else {
                crate::sql::ast::TriggerEnableMode::Origin
            })
        } else if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterEventTriggerAction::SetOwner(self.any_ident("role name")?)
        } else if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterEventTriggerAction::Rename(self.col_ident("new event trigger name")?)
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterEventTrigger { name, action })
    }

    pub(super) fn drop_event_trigger(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.col_ident("event trigger name")?;
        let cascade = if self.eat_ident("cascade")? {
            true
        } else {
            let _ = self.eat_ident("restrict")?;
            false
        };
        Ok(Stmt::DropEventTrigger {
            name,
            if_exists,
            cascade,
        })
    }

    fn aggregate_argument(&mut self) -> Result<AggregateArgument<'a>, ParseError> {
        let _ = self.eat_ident("in")?;
        let variadic = self.eat_ident("variadic")?;
        // As for a routine argument, a complete type followed by an argument
        // boundary is unnamed; otherwise the first word is the name.
        let mark = self.lexer.mark();
        let (saved_peeked, saved_peek_at) = (self.peeked, self.peek_at);
        let candidate_type = self.type_name()?;
        let (name, type_name) = if matches!(self.peeked, Tok::Op("," | ")") | Tok::Ident("order")) {
            ("", candidate_type)
        } else {
            self.lexer.reset(mark);
            self.peeked = saved_peeked;
            self.peek_at = saved_peek_at;
            let name = self.any_ident("aggregate argument")?;
            (name, self.type_name()?)
        };
        Ok(AggregateArgument {
            name,
            type_name,
            variadic,
        })
    }

    fn aggregate_arguments(&mut self) -> Result<AggregateArguments<'a>, ParseError> {
        if self.eat_op("*")? {
            self.expect_op(")")?;
            return Ok(AggregateArguments::Normal(&[]));
        }
        let mut direct = [AggregateArgument {
            name: "",
            type_name: "",
            variadic: false,
        }; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut aggregated = direct;
        let mut direct_count = 0usize;
        let mut aggregated_count = 0usize;
        let mut ordered_set = false;
        if !self.eat_op(")")? {
            loop {
                if self.eat_ident("order")? {
                    self.expect_ident("by")?;
                    ordered_set = true;
                    if self.eat_op(")")? {
                        break;
                    }
                    continue;
                }
                let target = if ordered_set {
                    &mut aggregated
                } else {
                    &mut direct
                };
                let count = if ordered_set {
                    &mut aggregated_count
                } else {
                    &mut direct_count
                };
                if *count == target.len() {
                    return Err(self.limit("aggregate arguments", target.len()));
                }
                target[*count] = self.aggregate_argument()?;
                *count += 1;
                if self.eat_op(")")? {
                    break;
                }
                if !ordered_set && self.eat_ident("order")? {
                    self.expect_ident("by")?;
                    ordered_set = true;
                    if self.eat_op(")")? {
                        break;
                    }
                    continue;
                }
                self.expect_op(",")?;
            }
        }
        if ordered_set {
            Ok(AggregateArguments::OrderedSet {
                direct: self.arena_slice(&direct[..direct_count])?,
                aggregated: self.arena_slice(&aggregated[..aggregated_count])?,
                hypothetical: false,
            })
        } else {
            Ok(AggregateArguments::Normal(
                self.arena_slice(&direct[..direct_count])?,
            ))
        }
    }

    fn aggregate_option_equals(&mut self) -> Result<(), ParseError> {
        let _ = self.eat_op("=")?;
        Ok(())
    }

    fn aggregate_space(&mut self) -> Result<u32, ParseError> {
        self.aggregate_option_equals()?;
        u32::try_from(self.seq_int()?)
            .map_err(|_| self.err_here("aggregate state space is out of range"))
    }

    fn aggregate_modify(&mut self) -> Result<AggregateFinalModify, ParseError> {
        self.aggregate_option_equals()?;
        if self.eat_ident("read_only")? {
            Ok(AggregateFinalModify::ReadOnly)
        } else if self.eat_ident("shareable")? {
            Ok(AggregateFinalModify::Shareable)
        } else if self.eat_ident("read_write")? {
            Ok(AggregateFinalModify::ReadWrite)
        } else {
            Err(self.syntax_error_here())
        }
    }

    fn duplicate_aggregate_option(&self, name: &str) -> ParseError {
        let _ = name;
        self.err_here("aggregate option specified more than once")
    }

    fn create_aggregate(&mut self, or_replace: bool) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("aggregate name")?;
        self.expect_op("(")?;
        let starts_old_options = matches!(
            self.peeked,
            Tok::Ident(
                "sfunc"
                    | "stype"
                    | "sspace"
                    | "finalfunc"
                    | "finalfunc_extra"
                    | "finalfunc_modify"
                    | "combinefunc"
                    | "serialfunc"
                    | "deserialfunc"
                    | "initcond"
                    | "msfunc"
                    | "minvfunc"
                    | "mstype"
                    | "msspace"
                    | "mfinalfunc"
                    | "mfinalfunc_extra"
                    | "mfinalfunc_modify"
                    | "minitcond"
                    | "sortop"
                    | "parallel"
                    | "hypothetical"
            )
        );
        let (mut arguments, old_syntax) = if self.eat_ident("basetype")? {
            self.aggregate_option_equals()?;
            let arguments = if self.eat_ident("any")? {
                AggregateArguments::Normal(&[])
            } else {
                let type_name = self.type_name()?;
                let argument = [AggregateArgument {
                    name: "",
                    type_name,
                    variadic: false,
                }];
                AggregateArguments::Normal(self.arena_slice(&argument)?)
            };
            self.expect_op(",")?;
            (arguments, true)
        } else if starts_old_options {
            let mut error = self.err_here("aggregate input type must be specified");
            error.sqlstate = sqlstate::INVALID_FUNCTION_DEFINITION;
            return Err(error);
        } else {
            let arguments = self.aggregate_arguments()?;
            self.expect_op("(")?;
            (arguments, false)
        };
        let mut options = AggregateOptions::EMPTY;
        loop {
            if self.eat_ident("sfunc")? {
                if options.transition.is_some() {
                    return Err(self.duplicate_aggregate_option("SFUNC"));
                }
                self.aggregate_option_equals()?;
                options.transition = Some(self.qual_name("transition function")?);
            } else if self.eat_ident("stype")? {
                if options.state_type.is_some() {
                    return Err(self.duplicate_aggregate_option("STYPE"));
                }
                self.aggregate_option_equals()?;
                options.state_type = Some(self.type_name()?);
            } else if self.eat_ident("sspace")? {
                if options.state_space.is_some() {
                    return Err(self.duplicate_aggregate_option("SSPACE"));
                }
                options.state_space = Some(self.aggregate_space()?);
            } else if self.eat_ident("finalfunc")? {
                if options.final_function.is_some() {
                    return Err(self.duplicate_aggregate_option("FINALFUNC"));
                }
                self.aggregate_option_equals()?;
                options.final_function = Some(self.qual_name("final function")?);
            } else if self.eat_ident("finalfunc_extra")? {
                if options.final_extra.replace(true).is_some() {
                    return Err(self.duplicate_aggregate_option("FINALFUNC_EXTRA"));
                }
            } else if self.eat_ident("finalfunc_modify")? {
                if options.final_modify.is_some() {
                    return Err(self.duplicate_aggregate_option("FINALFUNC_MODIFY"));
                }
                options.final_modify = Some(self.aggregate_modify()?);
            } else if self.eat_ident("combinefunc")? {
                if options.combine.is_some() {
                    return Err(self.duplicate_aggregate_option("COMBINEFUNC"));
                }
                self.aggregate_option_equals()?;
                options.combine = Some(self.qual_name("combine function")?);
            } else if self.eat_ident("serialfunc")? {
                if options.serial.is_some() {
                    return Err(self.duplicate_aggregate_option("SERIALFUNC"));
                }
                self.aggregate_option_equals()?;
                options.serial = Some(self.qual_name("serialization function")?);
            } else if self.eat_ident("deserialfunc")? {
                if options.deserial.is_some() {
                    return Err(self.duplicate_aggregate_option("DESERIALFUNC"));
                }
                self.aggregate_option_equals()?;
                options.deserial = Some(self.qual_name("deserialization function")?);
            } else if self.eat_ident("initcond")? {
                if options.initial_condition.is_some() {
                    return Err(self.duplicate_aggregate_option("INITCOND"));
                }
                self.aggregate_option_equals()?;
                options.initial_condition = Some(self.str_literal("initial condition")?);
            } else if self.eat_ident("msfunc")? {
                if options.moving_transition.is_some() {
                    return Err(self.duplicate_aggregate_option("MSFUNC"));
                }
                self.aggregate_option_equals()?;
                options.moving_transition = Some(self.qual_name("moving transition function")?);
            } else if self.eat_ident("minvfunc")? {
                if options.moving_inverse.is_some() {
                    return Err(self.duplicate_aggregate_option("MINVFUNC"));
                }
                self.aggregate_option_equals()?;
                options.moving_inverse = Some(self.qual_name("moving inverse function")?);
            } else if self.eat_ident("mstype")? {
                if options.moving_state_type.is_some() {
                    return Err(self.duplicate_aggregate_option("MSTYPE"));
                }
                self.aggregate_option_equals()?;
                options.moving_state_type = Some(self.type_name()?);
            } else if self.eat_ident("msspace")? {
                if options.moving_state_space.is_some() {
                    return Err(self.duplicate_aggregate_option("MSSPACE"));
                }
                options.moving_state_space = Some(self.aggregate_space()?);
            } else if self.eat_ident("mfinalfunc")? {
                if options.moving_final.is_some() {
                    return Err(self.duplicate_aggregate_option("MFINALFUNC"));
                }
                self.aggregate_option_equals()?;
                options.moving_final = Some(self.qual_name("moving final function")?);
            } else if self.eat_ident("mfinalfunc_extra")? {
                if options.moving_final_extra.replace(true).is_some() {
                    return Err(self.duplicate_aggregate_option("MFINALFUNC_EXTRA"));
                }
            } else if self.eat_ident("mfinalfunc_modify")? {
                if options.moving_final_modify.is_some() {
                    return Err(self.duplicate_aggregate_option("MFINALFUNC_MODIFY"));
                }
                options.moving_final_modify = Some(self.aggregate_modify()?);
            } else if self.eat_ident("minitcond")? {
                if options.moving_initial_condition.is_some() {
                    return Err(self.duplicate_aggregate_option("MINITCOND"));
                }
                self.aggregate_option_equals()?;
                options.moving_initial_condition =
                    Some(self.str_literal("moving initial condition")?);
            } else if self.eat_ident("sortop")? {
                if options.sort_operator.is_some() {
                    return Err(self.duplicate_aggregate_option("SORTOP"));
                }
                self.aggregate_option_equals()?;
                let operator = match self.peeked {
                    Tok::Ident(value) | Tok::Op(value) => value,
                    _ => return Err(self.syntax_error_here()),
                };
                self.advance()?;
                options.sort_operator = Some(operator);
            } else if self.eat_ident("parallel")? {
                if options.parallel.is_some() {
                    return Err(self.duplicate_aggregate_option("PARALLEL"));
                }
                self.aggregate_option_equals()?;
                options.parallel = Some(if self.eat_ident("safe")? {
                    RoutineParallel::Safe
                } else if self.eat_ident("restricted")? {
                    RoutineParallel::Restricted
                } else if self.eat_ident("unsafe")? {
                    RoutineParallel::Unsafe
                } else {
                    return Err(self.syntax_error_here());
                });
            } else if self.eat_ident("hypothetical")? {
                if options.hypothetical.replace(true).is_some() {
                    return Err(self.duplicate_aggregate_option("HYPOTHETICAL"));
                }
            } else {
                return Err(self.syntax_error_here());
            }
            if self.eat_op(")")? {
                break;
            }
            self.expect_op(",")?;
        }
        let transition = options
            .transition
            .ok_or_else(|| self.err_here("aggregate SFUNC is required"))?;
        let state_type = options
            .state_type
            .ok_or_else(|| self.err_here("aggregate STYPE is required"))?;
        let ordered_set = matches!(arguments, AggregateArguments::OrderedSet { .. });
        let final_function = options.final_function.map(|function| AggregateFinal {
            function,
            extra: options.final_extra.unwrap_or(false),
            modify: options.final_modify.unwrap_or(if ordered_set {
                AggregateFinalModify::ReadWrite
            } else {
                AggregateFinalModify::ReadOnly
            }),
        });
        if final_function.is_none()
            && (options.final_extra.is_some() || options.final_modify.is_some())
        {
            return Err(self.err_here("FINALFUNC_EXTRA and FINALFUNC_MODIFY require FINALFUNC"));
        }
        if options.serial.is_some() != options.deserial.is_some() {
            return Err(self.err_here("SERIALFUNC and DESERIALFUNC must be specified together"));
        }
        if (options.serial.is_some() || options.deserial.is_some()) && options.combine.is_none() {
            return Err(self.err_here("SERIALFUNC and DESERIALFUNC require COMBINEFUNC"));
        }
        let partial = options.combine.map(|combine| AggregatePartial {
            combine,
            serial: options.serial,
            deserial: options.deserial,
        });
        let any_moving = options.moving_transition.is_some()
            || options.moving_inverse.is_some()
            || options.moving_state_type.is_some()
            || options.moving_state_space.is_some()
            || options.moving_final.is_some()
            || options.moving_final_extra.is_some()
            || options.moving_final_modify.is_some()
            || options.moving_initial_condition.is_some();
        let moving = if any_moving {
            let transition = options
                .moving_transition
                .ok_or_else(|| self.err_here("MSFUNC is required for moving aggregation"))?;
            let inverse = options
                .moving_inverse
                .ok_or_else(|| self.err_here("MINVFUNC is required for moving aggregation"))?;
            let state_type = options
                .moving_state_type
                .ok_or_else(|| self.err_here("MSTYPE is required for moving aggregation"))?;
            let final_function = options.moving_final.map(|function| AggregateFinal {
                function,
                extra: options.moving_final_extra.unwrap_or(false),
                modify: options
                    .moving_final_modify
                    .unwrap_or(AggregateFinalModify::ReadOnly),
            });
            if final_function.is_none()
                && (options.moving_final_extra.is_some() || options.moving_final_modify.is_some())
            {
                return Err(
                    self.err_here("MFINALFUNC_EXTRA and MFINALFUNC_MODIFY require MFINALFUNC")
                );
            }
            Some(AggregateMoving {
                transition,
                inverse,
                state_type,
                state_space: options.moving_state_space,
                final_function,
                initial_condition: options.moving_initial_condition,
            })
        } else {
            None
        };
        if options.hypothetical.unwrap_or(false) {
            arguments = match arguments {
                AggregateArguments::OrderedSet {
                    direct, aggregated, ..
                } => AggregateArguments::OrderedSet {
                    direct,
                    aggregated,
                    hypothetical: true,
                },
                AggregateArguments::Normal(_) => {
                    return Err(self.err_here("HYPOTHETICAL requires ordered-set arguments"));
                }
            };
        }
        if old_syntax && matches!(arguments, AggregateArguments::OrderedSet { .. }) {
            return Err(
                self.err_here("old aggregate syntax cannot define an ordered-set aggregate")
            );
        }
        Ok(Stmt::CreateAggregate(crate::sql::ast::CreateAggregate {
            name,
            or_replace,
            arguments,
            definition: AggregateDefinition {
                transition,
                state_type,
                state_space: options.state_space,
                final_function,
                partial,
                moving,
                initial_condition: options.initial_condition,
                sort_operator: options.sort_operator,
                parallel: options.parallel.unwrap_or(RoutineParallel::Unsafe),
            },
        }))
    }

    pub(super) fn alter_trigger(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("trigger name")?;
        self.expect_ident("on")?;
        let table = self.qual_name("trigger table")?;
        let action = if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterTriggerAction::Rename(self.col_ident("new trigger name")?)
        } else {
            let enabled = !self.eat_ident("no")?;
            self.expect_ident("depends")?;
            self.expect_ident("on")?;
            self.expect_ident("extension")?;
            AlterTriggerAction::DependsOnExtension {
                extension: self.col_ident("extension name")?,
                enabled,
            }
        };
        Ok(Stmt::AlterTrigger {
            trigger: TriggerIdentity { name, table },
            action,
        })
    }

    pub(super) fn alter_index(&mut self) -> Result<Stmt<'a>, ParseError> {
        if self.eat_ident("all")? {
            self.expect_ident("in")?;
            self.expect_ident("tablespace")?;
            let source = self.any_ident("tablespace name")?;
            let owners = if self.eat_ident("owned")? {
                self.expect_ident("by")?;
                self.role_name_list("role name")?
            } else {
                &[]
            };
            self.expect_ident("set")?;
            self.expect_ident("tablespace")?;
            let target = self.any_ident("tablespace name")?;
            let nowait = self.eat_ident("nowait")?;
            return Ok(Stmt::AlterIndexesTablespace {
                source,
                owners,
                target,
                nowait,
            });
        }
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.qual_name("index name")?;
        if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            return Ok(Stmt::AlterIndex {
                name,
                if_exists,
                action: AlterIndexAction::Rename(self.col_ident("new index name")?),
            });
        }
        let action = if self.eat_ident("set")? {
            if self.eat_ident("tablespace")? {
                AlterIndexAction::SetTablespace(self.any_ident("tablespace name")?)
            } else {
                self.expect_op("(")?;
                let options = self.index_storage_options()?;
                self.expect_op(")")?;
                AlterIndexAction::SetOptions(options)
            }
        } else if self.eat_ident("reset")? {
            self.expect_op("(")?;
            let options = self.index_storage_option_names()?;
            self.expect_op(")")?;
            AlterIndexAction::ResetOptions(options)
        } else if self.eat_ident("alter")? {
            let _ = self.eat_ident("column")?;
            let column = self.seq_int()?;
            let column = u16::try_from(column)
                .map_err(|_| self.err_here("index column number is out of range"))?;
            self.expect_ident("set")?;
            self.expect_ident("statistics")?;
            let target = self.seq_int()?;
            let target = i16::try_from(target)
                .map_err(|_| self.err_here("statistics target is out of range"))?;
            AlterIndexAction::SetStatistics { column, target }
        } else if self.eat_ident("attach")? {
            self.expect_ident("partition")?;
            AlterIndexAction::AttachPartition(self.qual_name("partition index name")?)
        } else if self.peeked == Tok::Ident("depends") || self.peeked == Tok::Ident("no") {
            if if_exists {
                return Err(self.err_here("IF EXISTS is not allowed with DEPENDS ON EXTENSION"));
            }
            let enabled = !self.eat_ident("no")?;
            self.expect_ident("depends")?;
            self.expect_ident("on")?;
            self.expect_ident("extension")?;
            AlterIndexAction::ExtensionDependency {
                extension: self.col_ident("extension name")?,
                enabled,
            }
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterIndex {
            name,
            if_exists,
            action,
        })
    }

    fn create_collation(&mut self) -> Result<Stmt<'a>, ParseError> {
        use crate::sql::ast::{CreateCollation, CreateCollationDefinition};
        let if_not_exists = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.qual_name("collation name")?;
        let definition = if self.eat_ident("from")? {
            CreateCollationDefinition::From(self.qual_name("source collation")?)
        } else {
            self.expect_op("(")?;
            let mut locale = None;
            let mut lc_collate = None;
            let mut lc_ctype = None;
            let mut provider = None;
            let mut deterministic = None;
            let mut rules = None;
            let mut version = None;
            if !self.eat_op(")")? {
                loop {
                    let option = self.any_ident("collation option")?;
                    self.expect_op("=")?;
                    let value = match self.peeked {
                        Tok::Ident(value) | Tok::Str(value) => value,
                        _ => return Err(self.err_here("collation option value is required")),
                    };
                    self.advance()?;
                    let duplicate = if option.eq_ignore_ascii_case("locale") {
                        locale.replace(value).is_some()
                    } else if option.eq_ignore_ascii_case("lc_collate") {
                        lc_collate.replace(value).is_some()
                    } else if option.eq_ignore_ascii_case("lc_ctype") {
                        lc_ctype.replace(value).is_some()
                    } else if option.eq_ignore_ascii_case("provider") {
                        let value = if value.eq_ignore_ascii_case("builtin") {
                            crate::sql::ast::ParsedCollationProvider::Builtin
                        } else if value.eq_ignore_ascii_case("libc") {
                            crate::sql::ast::ParsedCollationProvider::Libc
                        } else if value.eq_ignore_ascii_case("icu") {
                            crate::sql::ast::ParsedCollationProvider::Icu
                        } else {
                            return Err(self.err_here("unrecognized collation provider"));
                        };
                        provider.replace(value).is_some()
                    } else if option.eq_ignore_ascii_case("deterministic") {
                        let parsed = if value == "1"
                            || value.eq_ignore_ascii_case("true")
                            || value.eq_ignore_ascii_case("on")
                        {
                            true
                        } else if value == "0"
                            || value.eq_ignore_ascii_case("false")
                            || value.eq_ignore_ascii_case("off")
                        {
                            false
                        } else {
                            return Err(self.err_here("DETERMINISTIC requires a boolean value"));
                        };
                        deterministic.replace(parsed).is_some()
                    } else if option.eq_ignore_ascii_case("rules") {
                        rules.replace(value).is_some()
                    } else if option.eq_ignore_ascii_case("version") {
                        version.replace(value).is_some()
                    } else {
                        return Err(self.err_here("unrecognized collation option"));
                    };
                    if duplicate {
                        return Err(self.err_here("conflicting or redundant collation options"));
                    }
                    if self.eat_op(")")? {
                        break;
                    }
                    self.expect_op(",")?;
                }
            }
            CreateCollationDefinition::Options {
                locale,
                lc_collate,
                lc_ctype,
                provider,
                deterministic,
                rules,
                version,
            }
        };
        Ok(Stmt::CreateCollation(CreateCollation {
            name,
            if_not_exists,
            definition,
        }))
    }

    fn create_conversion(&mut self, default: bool) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("conversion name")?;
        self.expect_ident("for")?;
        let source_encoding = self.str_literal("source encoding")?;
        let source_encoding = crate::storage::PgEncoding::parse(source_encoding)
            .ok_or_else(|| self.err_here("invalid source encoding"))?;
        self.expect_ident("to")?;
        let destination_encoding = self.str_literal("destination encoding")?;
        let destination_encoding = crate::storage::PgEncoding::parse(destination_encoding)
            .ok_or_else(|| self.err_here("invalid destination encoding"))?;
        self.expect_ident("from")?;
        let function = self.qual_name("conversion function")?;
        Ok(Stmt::CreateConversion(crate::sql::ast::CreateConversion {
            default,
            name,
            source_encoding,
            destination_encoding,
            function,
        }))
    }

    pub(super) fn text_search_options(&mut self) -> Result<&'a [TextSearchOption<'a>], ParseError> {
        let mut options = [TextSearchOption {
            name: "",
            value: "",
        }; 32];
        let mut count = 0usize;
        loop {
            if count == options.len() {
                return Err(self.err_here("too many text search options"));
            }
            let name = self.col_ident("text search option name")?;
            self.expect_op("=")?;
            // Repeated options reach the template's init routine, which
            // reports them as PostgreSQL's do.
            let value = self.database_option_value("text search option value is required")?;
            options[count] = TextSearchOption { name, value };
            count += 1;
            if !self.eat_op(",")? {
                break;
            }
        }
        self.arena_slice(&options[..count])
    }

    fn create_text_search(&mut self) -> Result<Stmt<'a>, ParseError> {
        if self.eat_ident("parser")? {
            let name = self.any_name("text search parser name")?;
            self.expect_op("(")?;
            let mut start = None;
            let mut gettoken = None;
            let mut end = None;
            let mut headline = None;
            let mut lextypes = None;
            loop {
                let parameter = self.any_ident("text search parser parameter")?;
                self.expect_op("=")?;
                let routine = self.any_qual_name("text search parser routine")?;
                let destination = if parameter.eq_ignore_ascii_case("start") {
                    &mut start
                } else if parameter.eq_ignore_ascii_case("gettoken") {
                    &mut gettoken
                } else if parameter.eq_ignore_ascii_case("end") {
                    &mut end
                } else if parameter.eq_ignore_ascii_case("headline") {
                    &mut headline
                } else if parameter.eq_ignore_ascii_case("lextypes") {
                    &mut lextypes
                } else {
                    return Err(self.err_here("unrecognized text search parser parameter"));
                };
                if destination.replace(routine).is_some() {
                    return Err(self.err_here("duplicate text search parser parameter"));
                }
                if !self.eat_op(",")? {
                    break;
                }
            }
            self.expect_op(")")?;
            return Ok(Stmt::CreateTextSearchParser(CreateTextSearchParser {
                name,
                start: start.ok_or_else(|| self.err_here("START is required"))?,
                gettoken: gettoken.ok_or_else(|| self.err_here("GETTOKEN is required"))?,
                end: end.ok_or_else(|| self.err_here("END is required"))?,
                headline,
                lextypes: lextypes.ok_or_else(|| self.err_here("LEXTYPES is required"))?,
            }));
        }
        if self.eat_ident("template")? {
            let name = self.any_name("text search template name")?;
            self.expect_op("(")?;
            let mut init = None;
            let mut lexize = None;
            loop {
                let parameter = self.any_ident("text search template parameter")?;
                self.expect_op("=")?;
                let routine = self.any_qual_name("text search template routine")?;
                if parameter.eq_ignore_ascii_case("init") {
                    if init.replace(routine).is_some() {
                        return Err(self.err_here("duplicate INIT parameter"));
                    }
                } else if parameter.eq_ignore_ascii_case("lexize") {
                    if lexize.replace(routine).is_some() {
                        return Err(self.err_here("duplicate LEXIZE parameter"));
                    }
                } else {
                    return Err(self.err_here("unrecognized text search template parameter"));
                }
                if !self.eat_op(",")? {
                    break;
                }
            }
            self.expect_op(")")?;
            return Ok(Stmt::CreateTextSearchTemplate(CreateTextSearchTemplate {
                name,
                init,
                lexize: lexize.ok_or_else(|| self.err_here("LEXIZE is required"))?,
            }));
        }
        if self.eat_ident("dictionary")? {
            let name = self.any_name("text search dictionary name")?;
            self.expect_op("(")?;
            self.expect_ident("template")?;
            self.expect_op("=")?;
            let template = self.any_qual_name("text search template name")?;
            let options = if self.eat_op(",")? {
                self.text_search_options()?
            } else {
                &[]
            };
            self.expect_op(")")?;
            return Ok(Stmt::CreateTextSearchDictionary(
                CreateTextSearchDictionary {
                    name,
                    template,
                    options,
                },
            ));
        }
        if self.eat_ident("configuration")? {
            let name = self.any_name("text search configuration name")?;
            self.expect_op("(")?;
            let source = if self.eat_ident("parser")? {
                self.expect_op("=")?;
                TextSearchConfigurationSource::Parser(
                    self.any_qual_name("text search parser name")?,
                )
            } else if self.eat_ident("copy")? {
                self.expect_op("=")?;
                TextSearchConfigurationSource::Copy(
                    self.any_qual_name("text search configuration name")?,
                )
            } else {
                return Err(self.syntax_error_here());
            };
            self.expect_op(")")?;
            return Ok(Stmt::CreateTextSearchConfiguration(
                CreateTextSearchConfiguration { name, source },
            ));
        }
        Err(self.syntax_error_here())
    }

    pub(super) fn foreign_options(&mut self) -> Result<&'a [ForeignOption<'a>], ParseError> {
        self.expect_op("(")?;
        let mut options: ArenaList<'a, ForeignOption<'a>> = ArenaList::new(self.arena);
        if self.eat_op(")")? {
            return Ok(&[]);
        }
        loop {
            // A repeated name fails as PostgreSQL's transformGenericOptions
            // reports it, once the statement runs.
            let name = self.any_ident("foreign option name")?;
            let value = self.str_literal("foreign option value")?;
            self.push(&mut options, ForeignOption { name, value })?;
            if self.eat_op(")")? {
                break;
            }
            self.expect_op(",")?;
        }
        Ok(options.as_slice())
    }

    pub(super) fn alter_foreign_options(
        &mut self,
    ) -> Result<&'a [ForeignOptionAction<'a>], ParseError> {
        self.expect_op("(")?;
        let mut options = ArenaList::new(self.arena);
        if self.eat_op(")")? {
            return Ok(&[]);
        }
        loop {
            let operation = if self.eat_ident("set")? {
                1u8
            } else if self.eat_ident("drop")? {
                2u8
            } else {
                let _ = self.eat_ident("add")?;
                0u8
            };
            // Actions apply in order: a repeated ADD fails as a duplicate and a
            // repeated DROP as a missing option, as in PostgreSQL.
            let name = self.any_ident("foreign option name")?;
            let action = if operation == 2 {
                ForeignOptionAction::Drop(name)
            } else {
                let option = ForeignOption {
                    name,
                    value: self.str_literal("foreign option value")?,
                };
                if operation == 1 {
                    ForeignOptionAction::Set(option)
                } else {
                    ForeignOptionAction::Add(option)
                }
            };
            self.push(&mut options, action)?;
            if self.eat_op(")")? {
                break;
            }
            self.expect_op(",")?;
        }
        Ok(options.as_slice())
    }

    fn foreign_user(&mut self) -> Result<ForeignUser<'a>, ParseError> {
        if self.eat_ident("current_role")? {
            Ok(ForeignUser::CurrentRole)
        } else if self.eat_ident("current_user")? {
            Ok(ForeignUser::CurrentUser)
        } else if self.eat_ident("user")? {
            Ok(ForeignUser::User)
        } else if self.eat_ident("public")? {
            Ok(ForeignUser::Public)
        } else {
            Ok(ForeignUser::Named(self.col_ident("user mapping role")?))
        }
    }

    fn create_foreign_data_wrapper(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("foreign-data wrapper name")?;
        let handler = if self.eat_ident("handler")? {
            ForeignDataHandler::Function(self.qual_name("foreign-data wrapper handler")?)
        } else if self.eat_ident("no")? {
            self.expect_ident("handler")?;
            ForeignDataHandler::None
        } else {
            ForeignDataHandler::None
        };
        let validator = if self.eat_ident("validator")? {
            ForeignDataValidator::Function(self.qual_name("foreign-data wrapper validator")?)
        } else if self.eat_ident("no")? {
            self.expect_ident("validator")?;
            ForeignDataValidator::None
        } else {
            ForeignDataValidator::None
        };
        let options = if self.eat_ident("options")? {
            self.foreign_options()?
        } else {
            &[]
        };
        Ok(Stmt::CreateForeignDataWrapper(CreateForeignDataWrapper {
            name,
            handler,
            validator,
            options,
        }))
    }

    fn create_foreign_server(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_not_exists = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.col_ident("foreign server name")?;
        let server_type = if self.eat_ident("type")? {
            Some(self.str_literal("foreign server type")?)
        } else {
            None
        };
        let version = if self.eat_ident("version")? {
            Some(self.str_literal("foreign server version")?)
        } else {
            None
        };
        self.expect_ident("foreign")?;
        self.expect_ident("data")?;
        self.expect_ident("wrapper")?;
        let wrapper = self.col_ident("foreign-data wrapper name")?;
        let options = if self.eat_ident("options")? {
            self.foreign_options()?
        } else {
            &[]
        };
        Ok(Stmt::CreateForeignServer(CreateForeignServer {
            name,
            if_not_exists,
            server_type,
            version,
            wrapper,
            options,
        }))
    }

    fn create_user_mapping(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_not_exists = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        self.expect_ident("for")?;
        let user = self.foreign_user()?;
        self.expect_ident("server")?;
        let server = self.col_ident("foreign server name")?;
        let options = if self.eat_ident("options")? {
            self.foreign_options()?
        } else {
            &[]
        };
        Ok(Stmt::CreateUserMapping(
            crate::sql::ast::CreateUserMapping {
                user,
                server,
                if_not_exists,
                options,
            },
        ))
    }

    pub(super) fn alter_foreign_data_wrapper(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("foreign-data wrapper name")?;
        let action = if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterForeignDataWrapperAction::Owner(self.any_ident("role name")?)
        } else if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterForeignDataWrapperAction::Rename(self.col_ident("new foreign-data wrapper name")?)
        } else {
            let handler = if self.eat_ident("handler")? {
                Some(ForeignDataHandler::Function(
                    self.qual_name("foreign-data wrapper handler")?,
                ))
            } else if self.eat_ident("no")? {
                self.expect_ident("handler")?;
                Some(ForeignDataHandler::None)
            } else {
                None
            };
            let validator = if self.eat_ident("validator")? {
                Some(ForeignDataValidator::Function(
                    self.qual_name("foreign-data wrapper validator")?,
                ))
            } else if self.eat_ident("no")? {
                self.expect_ident("validator")?;
                Some(ForeignDataValidator::None)
            } else {
                None
            };
            let options = if self.eat_ident("options")? {
                self.alter_foreign_options()?
            } else {
                &[]
            };
            if handler.is_none() && validator.is_none() && options.is_empty() {
                return Err(self.syntax_error_here());
            }
            AlterForeignDataWrapperAction::Definition {
                handler,
                validator,
                options,
            }
        };
        Ok(Stmt::AlterForeignDataWrapper { name, action })
    }

    pub(super) fn alter_foreign_server(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("foreign server name")?;
        let action = if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterForeignServerAction::Owner(self.any_ident("role name")?)
        } else if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterForeignServerAction::Rename(self.col_ident("new foreign server name")?)
        } else {
            let version = if self.eat_ident("version")? {
                if self.eat_ident("null")? {
                    Some(None)
                } else {
                    Some(Some(self.str_literal("foreign server version")?))
                }
            } else {
                None
            };
            let options = if self.eat_ident("options")? {
                self.alter_foreign_options()?
            } else {
                &[]
            };
            if version.is_none() && options.is_empty() {
                return Err(self.syntax_error_here());
            }
            AlterForeignServerAction::Definition { version, options }
        };
        Ok(Stmt::AlterForeignServer { name, action })
    }

    pub(super) fn alter_user_mapping(&mut self) -> Result<Stmt<'a>, ParseError> {
        self.expect_ident("for")?;
        let user = self.foreign_user()?;
        self.expect_ident("server")?;
        let server = self.col_ident("foreign server name")?;
        self.expect_ident("options")?;
        Ok(Stmt::AlterUserMapping(crate::sql::ast::AlterUserMapping {
            user,
            server,
            options: self.alter_foreign_options()?,
        }))
    }

    pub(super) fn import_foreign_schema(&mut self) -> Result<Stmt<'a>, ParseError> {
        self.expect_ident("import")?;
        self.expect_ident("foreign")?;
        self.expect_ident("schema")?;
        let remote_schema = self.col_ident("remote schema name")?;
        let selection = if self.eat_ident("limit")? {
            self.expect_ident("to")?;
            ForeignSchemaSelection::LimitTo(self.column_name_list()?)
        } else if self.eat_ident("except")? {
            ForeignSchemaSelection::Except(self.column_name_list()?)
        } else {
            ForeignSchemaSelection::All
        };
        self.expect_ident("from")?;
        self.expect_ident("server")?;
        let server = self.col_ident("foreign server name")?;
        self.expect_ident("into")?;
        let local_schema = self.col_ident("local schema name")?;
        let options = if self.eat_ident("options")? {
            self.foreign_options()?
        } else {
            &[]
        };
        Ok(Stmt::ImportForeignSchema(ImportForeignSchema {
            remote_schema,
            selection,
            server,
            local_schema,
            options,
        }))
    }

    /// Dispatches CREATE: `[OR REPLACE] VIEW`, `TABLE`, `INDEX` or `SCHEMA`
    /// ("create" consumed here).
    pub(super) fn create(&mut self) -> Result<Stmt<'a>, ParseError> {
        let source_position = crate::sql::ast::SourcePosition::new(Some(self.peek_at));
        self.expect_ident("create")?;
        let or_replace = if self.eat_ident("or")? {
            self.expect_ident("replace")?;
            true
        } else {
            false
        };
        if or_replace {
            let persistence = if self.eat_ident("temporary")? || self.eat_ident("temp")? {
                RelationPersistence::Temporary
            } else {
                RelationPersistence::Permanent
            };
            if self.eat_ident("rule")? {
                if persistence != RelationPersistence::Permanent {
                    return Err(self.err_here(
                        "TEMPORARY is only supported for views after CREATE OR REPLACE",
                    ));
                }
                return self.create_rule(true);
            }
            if self.eat_ident("view")? {
                return self.create_view(true, persistence);
            }
            if persistence != RelationPersistence::Permanent {
                return Err(self.syntax_error_here());
            }
            if self.eat_ident("function")? {
                return self.create_routine(source_position, true, true);
            }
            if self.eat_ident("procedure")? {
                return self.create_routine(source_position, true, false);
            }
            if self.eat_ident("aggregate")? {
                return self.create_aggregate(true);
            }
            if self.eat_ident("trigger")? {
                return self.create_trigger(true, false);
            }
            if self.eat_ident("transform")? {
                return self.create_transform(true);
            }
            let trusted = self.eat_ident("trusted")?;
            let _procedural = self.eat_ident("procedural")?;
            if trusted || _procedural || self.eat_ident("language")? {
                if trusted || _procedural {
                    self.expect_ident("language")?;
                }
                return self.create_language(true, trusted);
            }
            return Err(self.syntax_error_here());
        }
        if self.eat_ident("unique")? {
            self.expect_ident("index")?;
            return self.create_index(true);
        }
        if self.eat_ident("default")? {
            self.expect_ident("conversion")?;
            return self.create_conversion(true);
        }
        let trusted = self.eat_ident("trusted")?;
        let procedural = self.eat_ident("procedural")?;
        if trusted || procedural || self.eat_ident("language")? {
            if trusted || procedural {
                self.expect_ident("language")?;
            }
            return self.create_language(false, trusted);
        }
        if self.eat_ident("view")? {
            return self.create_view(false, RelationPersistence::Permanent);
        }
        if self.eat_ident("rule")? {
            return self.create_rule(false);
        }
        if self.eat_ident("collation")? {
            return self.create_collation();
        }
        if self.eat_ident("text")? {
            self.expect_ident("search")?;
            return self.create_text_search();
        }
        if self.eat_ident("conversion")? {
            return self.create_conversion(false);
        }
        if self.eat_ident("foreign")? {
            if self.eat_ident("data")? {
                self.expect_ident("wrapper")?;
                return self.create_foreign_data_wrapper();
            }
            return self.create_table(true, RelationPersistence::Permanent);
        }
        if self.eat_ident("server")? {
            return self.create_foreign_server();
        }
        if self.eat_ident("user")? {
            if self.eat_ident("mapping")? {
                return self.create_user_mapping();
            }
            return self.create_role(true);
        }
        if self.eat_ident("function")? {
            return self.create_routine(source_position, false, true);
        }
        if self.eat_ident("procedure")? {
            return self.create_routine(source_position, false, false);
        }
        if self.eat_ident("aggregate")? {
            return self.create_aggregate(false);
        }
        if self.eat_ident("cast")? {
            return self.create_cast();
        }
        if self.eat_ident("transform")? {
            return self.create_transform(false);
        }
        if self.eat_ident("operator")? {
            if self.eat_ident("family")? {
                return self.create_operator_family();
            }
            if self.eat_ident("class")? {
                return self.create_operator_class();
            }
            return self.create_operator();
        }
        if self.eat_ident("extension")? {
            return self.create_extension();
        }
        if self.eat_ident("publication")? {
            return self.create_publication();
        }
        if self.eat_ident("subscription")? {
            return self.create_subscription();
        }
        if self.eat_ident("event")? {
            self.expect_ident("trigger")?;
            return self.create_event_trigger();
        }
        if self.eat_ident("trigger")? {
            return self.create_trigger(false, false);
        }
        if self.eat_ident("constraint")? {
            self.expect_ident("trigger")?;
            return self.create_trigger(false, true);
        }
        if self.eat_ident("policy")? {
            return self.create_policy();
        }
        if self.eat_ident("statistics")? {
            return self.create_statistics();
        }
        if self.eat_ident("materialized")? {
            self.expect_ident("view")?;
            return self.create_materialized_view(RelationPersistence::Permanent);
        }
        if self.eat_ident("index")? {
            return self.create_index(false);
        }
        if self.eat_ident("tablespace")? {
            return self.create_tablespace();
        }
        if self.eat_ident("access")? {
            self.expect_ident("method")?;
            return self.create_access_method();
        }
        if self.eat_ident("database")? {
            return self.create_database();
        }
        if self.eat_ident("schema")? {
            return self.create_schema();
        }
        if self.eat_ident("sequence")? {
            return self.create_sequence(RelationPersistence::Permanent);
        }
        if self.eat_ident("domain")? {
            return self.create_domain();
        }
        if self.eat_ident("type")? {
            return self.create_type();
        }
        if self.eat_ident("role")? {
            return self.create_role(false);
        }
        if self.eat_ident("group")? {
            return self.create_role(false);
        }
        let global_at = self.peek_at;
        let temporary_scope = if self.eat_ident("global")? {
            self.notice(super::ParseNotice {
                warning: true,
                sqlstate: sqlstate::WARNING,
                message: "GLOBAL is deprecated in temporary table creation",
                cursor: Some(global_at),
                raw: true,
            })?;
            Some("GLOBAL")
        } else if self.eat_ident("local")? {
            Some("LOCAL")
        } else {
            None
        };
        let persistence = if let Some(scope) = temporary_scope {
            if !(self.eat_ident("temporary")? || self.eat_ident("temp")?) {
                let _ = scope;
                return Err(self.syntax_error_here());
            }
            RelationPersistence::Temporary
        } else if self.eat_ident("unlogged")? {
            RelationPersistence::Unlogged
        } else if self.eat_ident("temporary")? || self.eat_ident("temp")? {
            RelationPersistence::Temporary
        } else {
            RelationPersistence::Permanent
        };
        if self.eat_ident("sequence")? {
            return self.create_sequence(persistence);
        }
        if persistence == RelationPersistence::Temporary && self.eat_ident("view")? {
            return self.create_view(false, persistence);
        }
        if persistence == RelationPersistence::Unlogged && self.eat_ident("materialized")? {
            self.expect_ident("view")?;
            return self.create_materialized_view(persistence);
        }
        self.create_table(false, persistence)
    }

    pub(super) fn access_method(&mut self) -> Result<IndexAccessMethod, ParseError> {
        let method = self.col_ident("index access method")?;
        if method.eq_ignore_ascii_case("btree") {
            Ok(IndexAccessMethod::Btree)
        } else {
            Err(ParseError {
                at: self.peek_at,
                message: stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "access method \"{}\" is not supported for user-defined operator objects",
                    method
                ),
                sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            })
        }
    }

    /// [`Self::unmodified_type_name`] plus PostgreSQL's `TypeNameToString`
    /// of the written name (`pg_catalog.int4` for `int`).
    fn unmodified_type_name_written(&mut self) -> Result<(&'a str, &'a str), ParseError> {
        let (name, modifier, written) = self.type_name_written()?;
        if modifier != -1 {
            return Err(self.err_here("type modifiers are not allowed in this definition"));
        }
        let text = stack_format!(
            264,
            "{}{}{}{}",
            written.schema.unwrap_or(""),
            if written.schema.is_some() { "." } else { "" },
            written.name,
            if written.array { "[]" } else { "" }
        );
        let written = self
            .arena
            .alloc_str(text.as_str())
            .map_err(|_| self.err_here("type name too long"))?;
        Ok((name, written))
    }

    pub(super) fn unmodified_type_name(&mut self) -> Result<&'a str, ParseError> {
        let (name, modifier) = self.type_name_mod()?;
        if modifier != -1 {
            return Err(self.err_here("type modifiers are not allowed in this definition"));
        }
        Ok(name)
    }

    fn optional_type_signature(&mut self) -> Result<&'a [&'a str], ParseError> {
        if !self.eat_op("(")? {
            return Ok(&[]);
        }
        let mut types = ArenaList::new(self.arena);
        if !self.eat_op(")")? {
            loop {
                let signature_type = self.unmodified_type_name()?;
                self.push(&mut types, signature_type)?;
                if self.eat_op(")")? {
                    break;
                }
                self.expect_op(",")?;
            }
        }
        Ok(types.as_slice())
    }

    pub(super) fn operator_qual_name(
        &mut self,
        what: &'static str,
    ) -> Result<QualName<'a>, ParseError> {
        let wrapped = self.eat_ident("operator")?;
        if wrapped {
            self.expect_op("(")?;
        }
        let source = super::NamespaceSource {
            start: self.peek_at,
            end: self.lexer.token_end(),
        };
        let first = self.any_op_token()?;
        let qualified = if self.eat_op(".")? {
            self.record_namespace(source)?;
            let name = self.any_op_token()?;
            QualName {
                schema: Some(first),
                name,
            }
        } else {
            if first
                .chars()
                .any(|character| character.is_alphanumeric() || character == '_')
            {
                return Err(self.err_here(what));
            }
            QualName::bare(first)
        };
        if wrapped {
            self.expect_op(")")?;
        }
        Ok(qualified)
    }

    fn operator_operand_type(&mut self) -> Result<Option<&'a str>, ParseError> {
        if self.eat_ident("none")? {
            Ok(None)
        } else {
            Ok(Some(self.unmodified_type_name()?))
        }
    }

    pub(super) fn operator_identity(&mut self) -> Result<OperatorIdentity<'a>, ParseError> {
        let name = self.operator_qual_name("operator name is invalid")?;
        self.expect_op("(")?;
        let left_type = self.operator_operand_type()?;
        self.expect_op(",")?;
        let right_type = self.operator_operand_type()?;
        self.expect_op(")")?;
        let operands = match (left_type, right_type) {
            (None, Some(right)) => OperatorOperands::Prefix(right),
            (Some(left), Some(right)) => OperatorOperands::Binary { left, right },
            (Some(_), None) => return Err(self.err_here("postfix operators are not supported")),
            (None, None) => return Err(self.err_here("operator must have at least one argument")),
        };
        Ok(OperatorIdentity { name, operands })
    }

    fn btree_strategy(&mut self) -> Result<BtreeStrategy, ParseError> {
        let Tok::Num(number) = self.peeked else {
            return Err(self.err_here("btree strategy number is required"));
        };
        self.advance()?;
        let number = number
            .parse::<u32>()
            .ok()
            .and_then(BtreeStrategy::from_number)
            .ok_or_else(|| self.err_here("btree strategy number must be between 1 and 5"))?;
        Ok(number)
    }

    fn create_cast(&mut self) -> Result<Stmt<'a>, ParseError> {
        self.expect_op("(")?;
        let source_type = self.unmodified_type_name()?;
        self.expect_ident("as")?;
        let target_type = self.unmodified_type_name()?;
        self.expect_op(")")?;
        let method = if self.eat_ident("with")? {
            if self.eat_ident("inout")? {
                CastMethod::InOut
            } else {
                self.expect_ident("function")?;
                CastMethod::Function {
                    name: self.qual_name("cast function")?,
                    argument_types: self.optional_type_signature()?,
                }
            }
        } else {
            self.expect_ident("without")?;
            self.expect_ident("function")?;
            CastMethod::Binary
        };
        let context = if self.eat_ident("as")? {
            if self.eat_ident("assignment")? {
                CastContext::Assignment
            } else {
                self.expect_ident("implicit")?;
                CastContext::Implicit
            }
        } else {
            CastContext::Explicit
        };
        Ok(Stmt::CreateCast(CreateCast {
            source_type,
            target_type,
            method,
            context,
        }))
    }

    fn transform_function(&mut self) -> Result<TransformFunction<'a>, ParseError> {
        self.expect_ident("with")?;
        self.expect_ident("function")?;
        Ok(TransformFunction {
            name: self.qual_name("transform function")?,
            argument_types: self.optional_type_signature()?,
        })
    }

    fn create_transform(&mut self, or_replace: bool) -> Result<Stmt<'a>, ParseError> {
        self.expect_ident("for")?;
        let type_name = self.unmodified_type_name()?;
        self.expect_ident("language")?;
        let language = self.col_ident("language name")?;
        self.expect_op("(")?;
        let mut from_sql = None;
        let mut to_sql = None;
        loop {
            if self.eat_ident("from")? {
                self.expect_ident("sql")?;
                if from_sql.is_some() {
                    return Err(
                        self.err_here("FROM SQL transform function specified more than once")
                    );
                }
                from_sql = Some(self.transform_function()?);
            } else if self.eat_ident("to")? {
                self.expect_ident("sql")?;
                if to_sql.is_some() {
                    return Err(self.err_here("TO SQL transform function specified more than once"));
                }
                to_sql = Some(self.transform_function()?);
            } else {
                return Err(self.syntax_error_here());
            }
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(Stmt::CreateTransform(CreateTransform {
            type_name,
            language,
            from_sql,
            to_sql,
            or_replace,
        }))
    }

    fn create_operator(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.operator_qual_name("operator name is invalid")?;
        self.expect_op("(")?;
        let mut function = None;
        let mut left_type = None;
        let mut right_type = None;
        let mut commutator = None;
        let mut negator = None;
        let mut hashes = false;
        let mut merges = false;
        loop {
            if self.eat_ident("function")? || self.eat_ident("procedure")? {
                self.expect_op("=")?;
                if function
                    .replace(self.qual_name("operator function")?)
                    .is_some()
                {
                    return Err(self.err_here("operator FUNCTION specified more than once"));
                }
            } else if self.eat_ident("leftarg")? {
                self.expect_op("=")?;
                if left_type.replace(self.unmodified_type_name()?).is_some() {
                    return Err(self.err_here("operator LEFTARG specified more than once"));
                }
            } else if self.eat_ident("rightarg")? {
                self.expect_op("=")?;
                if right_type.replace(self.unmodified_type_name()?).is_some() {
                    return Err(self.err_here("operator RIGHTARG specified more than once"));
                }
            } else if self.eat_ident("commutator")? {
                self.expect_op("=")?;
                if commutator
                    .replace(self.operator_qual_name("commutator name is invalid")?)
                    .is_some()
                {
                    return Err(self.err_here("operator COMMUTATOR specified more than once"));
                }
            } else if self.eat_ident("negator")? {
                self.expect_op("=")?;
                if negator
                    .replace(self.operator_qual_name("negator name is invalid")?)
                    .is_some()
                {
                    return Err(self.err_here("operator NEGATOR specified more than once"));
                }
            } else if self.eat_ident("hashes")? {
                if hashes {
                    return Err(self.err_here("operator HASHES specified more than once"));
                }
                hashes = true;
            } else if self.eat_ident("merges")? {
                if merges {
                    return Err(self.err_here("operator MERGES specified more than once"));
                }
                merges = true;
            } else if self.eat_ident("restrict")? || self.eat_ident("join")? {
                self.expect_op("=")?;
                let _ = self.qual_name("selectivity function")?;
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "custom selectivity functions are not supported by the bounded planner"
                    ),
                    sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            } else {
                return Err(self.err_here("invalid CREATE OPERATOR option"));
            }
            if self.eat_op(")")? {
                break;
            }
            self.expect_op(",")?;
        }
        let function = function.ok_or_else(|| self.err_here("operator FUNCTION is required"))?;
        let operands = match (left_type, right_type) {
            (None, Some(right)) => OperatorOperands::Prefix(right),
            (Some(left), Some(right)) => OperatorOperands::Binary { left, right },
            (Some(_), None) => return Err(self.err_here("postfix operators are not supported")),
            (None, None) => return Err(self.err_here("operator must have at least one argument")),
        };
        Ok(Stmt::CreateOperator(CreateOperator {
            name,
            function,
            operands,
            commutator,
            negator,
            hashes,
            merges,
        }))
    }

    fn create_operator_family(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("operator family name")?;
        self.expect_ident("using")?;
        Ok(Stmt::CreateOperatorFamily {
            name,
            method: self.access_method()?,
        })
    }

    fn create_operator_class(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("operator class name")?;
        let default = self.eat_ident("default")?;
        self.expect_ident("for")?;
        self.expect_ident("type")?;
        let input_type = self.unmodified_type_name()?;
        self.expect_ident("using")?;
        let method = self.access_method()?;
        let family = if self.eat_ident("family")? {
            Some(self.qual_name("operator family name")?)
        } else {
            None
        };
        self.expect_ident("as")?;
        let mut members = ArenaList::new(self.arena);
        loop {
            let member = if self.eat_ident("operator")? {
                let strategy = self.btree_strategy()?;
                let operator = self.operator_qual_name("operator class operator is invalid")?;
                let operand_types = if self.eat_op("(")? {
                    let left = self.unmodified_type_name()?;
                    self.expect_op(",")?;
                    let right = self.unmodified_type_name()?;
                    self.expect_op(")")?;
                    Some((left, right))
                } else {
                    None
                };
                if self.eat_ident("for")? {
                    if self.eat_ident("order")? {
                        self.expect_ident("by")?;
                        let _ = self.qual_name("sort operator family")?;
                        return Err(ParseError {
                            at: self.peek_at,
                            message: stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "btree ordering operators are not supported in a search operator class"
                            ),
                            sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                            cursor: None,
                            hint: None,
                            near: None,
                            detail: None,
                        });
                    }
                    self.expect_ident("search")?;
                }
                OperatorClassMember::Operator {
                    strategy,
                    operator,
                    operand_types,
                }
            } else if self.eat_ident("function")? {
                let Tok::Num(number) = self.peeked else {
                    return Err(self.err_here("btree support function number is required"));
                };
                if number != "1" {
                    return Err(self.err_here("btree comparison support function number must be 1"));
                }
                self.advance()?;
                let operand_types = if self.eat_op("(")? {
                    let left = self.unmodified_type_name()?;
                    let right = if self.eat_op(",")? {
                        self.unmodified_type_name()?
                    } else {
                        left
                    };
                    self.expect_op(")")?;
                    Some((left, right))
                } else {
                    None
                };
                let function = self.qual_name("btree comparison function")?;
                let argument_types = self.optional_type_signature()?;
                OperatorClassMember::CompareFunction {
                    operand_types,
                    function,
                    argument_types,
                }
            } else {
                self.expect_ident("storage")?;
                OperatorClassMember::Storage(self.unmodified_type_name()?)
            };
            self.push(&mut members, member)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok(Stmt::CreateOperatorClass(CreateOperatorClass {
            name,
            default,
            input_type,
            method,
            family,
            members: members.as_slice(),
        }))
    }

    pub(super) fn alter_operator(&mut self) -> Result<Stmt<'a>, ParseError> {
        let identity = self.operator_identity()?;
        let action = if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterOperatorAction::Owner(self.any_ident("role name")?)
        } else if self.eat_ident("set")? {
            if self.eat_ident("schema")? {
                AlterOperatorAction::SetSchema(self.col_ident("schema name")?)
            } else {
                self.expect_op("(")?;
                let mut selectivity_reset = crate::sql::ast::OperatorSelectivityReset::NONE;
                loop {
                    if self.eat_ident("commutator")? {
                        return Err(ParseError {
                            at: self.peek_at,
                            message: stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "operator attribute \"commutator\" cannot be changed"
                            ),
                            sqlstate: sqlstate::INVALID_OBJECT_DEFINITION,
                            cursor: None,
                            hint: None,
                            near: None,
                            detail: None,
                        });
                    } else if self.eat_ident("negator")? {
                        return Err(ParseError {
                            at: self.peek_at,
                            message: stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "operator attribute \"negator\" cannot be changed"
                            ),
                            sqlstate: sqlstate::INVALID_OBJECT_DEFINITION,
                            cursor: None,
                            hint: None,
                            near: None,
                            detail: None,
                        });
                    } else if self.eat_ident("hashes")? {
                        return Err(ParseError {
                            at: self.peek_at,
                            message: stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "operator attribute \"hashes\" cannot be changed"
                            ),
                            sqlstate: sqlstate::INVALID_OBJECT_DEFINITION,
                            cursor: None,
                            hint: None,
                            near: None,
                            detail: None,
                        });
                    } else if self.eat_ident("merges")? {
                        return Err(ParseError {
                            at: self.peek_at,
                            message: stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "operator attribute \"merges\" cannot be changed"
                            ),
                            sqlstate: sqlstate::INVALID_OBJECT_DEFINITION,
                            cursor: None,
                            hint: None,
                            near: None,
                            detail: None,
                        });
                    } else if self.eat_ident("restrict")? {
                        self.expect_op("=")?;
                        if selectivity_reset.restrict {
                            return Err(self.err_here("operator RESTRICT specified more than once"));
                        }
                        if !self.eat_ident("none")? {
                            let _ = self.qual_name("selectivity function")?;
                            return Err(ParseError {
                                at: self.peek_at,
                                message: stack_format!(
                                    super::PARSE_MESSAGE_BYTES,
                                    "custom selectivity functions are not supported by the bounded planner"
                                ),
                                sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                                cursor: None,
                                hint: None,
                                near: None,
                                detail: None,
                            });
                        }
                        selectivity_reset.restrict = true;
                    } else if self.eat_ident("join")? {
                        self.expect_op("=")?;
                        if selectivity_reset.join {
                            return Err(self.err_here("operator JOIN specified more than once"));
                        }
                        if !self.eat_ident("none")? {
                            let _ = self.qual_name("selectivity function")?;
                            return Err(ParseError {
                                at: self.peek_at,
                                message: stack_format!(
                                    super::PARSE_MESSAGE_BYTES,
                                    "custom selectivity functions are not supported by the bounded planner"
                                ),
                                sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                                cursor: None,
                                hint: None,
                                near: None,
                                detail: None,
                            });
                        }
                        selectivity_reset.join = true;
                    } else {
                        return Err(self.err_here("invalid ALTER OPERATOR option"));
                    }
                    if self.eat_op(")")? {
                        break;
                    }
                    self.expect_op(",")?;
                }
                AlterOperatorAction::ResetSelectivity(selectivity_reset)
            }
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterOperator { identity, action })
    }

    fn operator_family_add_member(&mut self) -> Result<OperatorFamilyMember<'a>, ParseError> {
        if self.eat_ident("operator")? {
            let strategy = self.btree_strategy()?;
            let operator = self.operator_identity()?;
            if self.eat_ident("for")? {
                if self.eat_ident("order")? {
                    self.expect_ident("by")?;
                    let _ = self.qual_name("sort operator family")?;
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "btree ordering operators are not supported in a search operator family"
                        ),
                        sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: None,
                    });
                }
                self.expect_ident("search")?;
            }
            Ok(OperatorFamilyMember::Operator { strategy, operator })
        } else {
            self.expect_ident("function")?;
            let Tok::Num(number) = self.peeked else {
                return Err(self.err_here("btree support function number is required"));
            };
            if number != "1" {
                return Err(self.err_here("btree comparison support function number must be 1"));
            }
            self.advance()?;
            self.expect_op("(")?;
            let left_type = self.unmodified_type_name()?;
            let right_type = if self.eat_op(",")? {
                self.unmodified_type_name()?
            } else {
                left_type
            };
            self.expect_op(")")?;
            let function = self.qual_name("btree comparison function")?;
            let argument_types = self.optional_type_signature()?;
            Ok(OperatorFamilyMember::CompareFunction {
                left_type,
                right_type,
                function,
                argument_types,
            })
        }
    }

    fn operator_family_drop_member(
        &mut self,
    ) -> Result<OperatorFamilyMemberIdentity<'a>, ParseError> {
        if self.eat_ident("operator")? {
            let strategy = self.btree_strategy()?;
            self.expect_op("(")?;
            let left_type = self.unmodified_type_name()?;
            let right_type = if self.eat_op(",")? {
                self.unmodified_type_name()?
            } else {
                left_type
            };
            self.expect_op(")")?;
            Ok(OperatorFamilyMemberIdentity::Operator {
                strategy,
                left_type,
                right_type,
            })
        } else {
            self.expect_ident("function")?;
            let Tok::Num(number) = self.peeked else {
                return Err(self.err_here("btree support function number is required"));
            };
            if number != "1" {
                return Err(self.err_here("btree comparison support function number must be 1"));
            }
            self.advance()?;
            self.expect_op("(")?;
            let left_type = self.unmodified_type_name()?;
            let right_type = if self.eat_op(",")? {
                self.unmodified_type_name()?
            } else {
                left_type
            };
            self.expect_op(")")?;
            Ok(OperatorFamilyMemberIdentity::CompareFunction {
                left_type,
                right_type,
            })
        }
    }

    pub(super) fn alter_operator_family(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("operator family name")?;
        self.expect_ident("using")?;
        let method = self.access_method()?;
        let action = if self.eat_ident("add")? {
            let mut members = ArenaList::new(self.arena);
            loop {
                let member = self.operator_family_add_member()?;
                self.push(&mut members, member)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
            AlterOperatorFamilyAction::Add(members.as_slice())
        } else if self.eat_ident("drop")? {
            let mut members = ArenaList::new(self.arena);
            loop {
                let member = self.operator_family_drop_member()?;
                self.push(&mut members, member)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
            AlterOperatorFamilyAction::Drop(members.as_slice())
        } else if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterOperatorFamilyAction::Rename(self.col_ident("new operator family name")?)
        } else if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterOperatorFamilyAction::Owner(self.any_ident("role name")?)
        } else {
            self.expect_ident("set")?;
            self.expect_ident("schema")?;
            AlterOperatorFamilyAction::SetSchema(self.col_ident("schema name")?)
        };
        Ok(Stmt::AlterOperatorFamily {
            name,
            method,
            action,
        })
    }

    pub(super) fn alter_operator_class(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("operator class name")?;
        self.expect_ident("using")?;
        let method = self.access_method()?;
        let action = if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterOperatorClassAction::Rename(self.col_ident("new operator class name")?)
        } else if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterOperatorClassAction::Owner(self.any_ident("role name")?)
        } else {
            self.expect_ident("set")?;
            self.expect_ident("schema")?;
            AlterOperatorClassAction::SetSchema(self.col_ident("schema name")?)
        };
        Ok(Stmt::AlterOperatorClass {
            name,
            method,
            action,
        })
    }

    fn create_language(&mut self, or_replace: bool, trusted: bool) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("language name")?;
        let mut handler = None;
        let mut inline = None;
        let mut validator = None;
        while !matches!(self.peeked, Tok::Op(";") | Tok::Eof) {
            if self.eat_ident("handler")? {
                if handler
                    .replace(self.qual_name("language handler")?)
                    .is_some()
                {
                    return Err(self.err_here("HANDLER specified more than once"));
                }
            } else if self.eat_ident("inline")? {
                if inline
                    .replace(self.qual_name("language inline handler")?)
                    .is_some()
                {
                    return Err(self.err_here("INLINE specified more than once"));
                }
            } else if self.eat_ident("validator")? {
                if validator
                    .replace(self.qual_name("language validator")?)
                    .is_some()
                {
                    return Err(self.err_here("VALIDATOR specified more than once"));
                }
            } else {
                return Err(self.syntax_error_here());
            }
        }
        Ok(Stmt::CreateLanguage(crate::sql::ast::CreateLanguage {
            name,
            or_replace,
            trusted,
            handler,
            inline,
            validator,
        }))
    }

    fn extension_version(&mut self) -> Result<&'a str, ParseError> {
        let version = match self.peeked {
            Tok::Ident(value) | Tok::Str(value) | Tok::Num(value) => value,
            _ => return Err(self.err_here("extension version is required")),
        };
        if version.is_empty()
            || version.starts_with('-')
            || version.ends_with('-')
            || version.contains("--")
        {
            return Err(ParseError {
                at: self.peek_at,
                message: stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "invalid extension version name: {}",
                    version
                ),
                sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            });
        }
        self.advance()?;
        Ok(version)
    }

    fn create_extension(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_not_exists = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.col_ident("extension name")?;
        let _ = self.eat_ident("with")?;
        let mut schema = None;
        let mut version = None;
        let mut cascade = false;
        while self.peeked != Tok::Eof && self.peeked != Tok::Op(";") {
            if self.eat_ident("schema")? {
                if schema.replace(self.col_ident("schema name")?).is_some() {
                    return Err(self.err_here("SCHEMA specified more than once"));
                }
            } else if self.eat_ident("version")? {
                let parsed = self.extension_version()?;
                if version.replace(parsed).is_some() {
                    return Err(self.err_here("VERSION specified more than once"));
                }
            } else if self.eat_ident("cascade")? {
                if cascade {
                    return Err(self.err_here("CASCADE specified more than once"));
                }
                cascade = true;
            } else {
                return Err(self.syntax_error_here());
            }
        }
        Ok(Stmt::CreateExtension {
            name,
            if_not_exists,
            schema,
            version,
            cascade,
        })
    }

    pub(super) fn routine_identity(&mut self) -> Result<RoutineIdentity<'a>, ParseError> {
        let name = self.qual_name("routine name")?;
        let mut argument_types =
            [RoutineArgumentType::EMPTY; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut count = 0usize;
        let signature_is_explicit = self.eat_op("(")?;
        if signature_is_explicit && !self.eat_op(")")? {
            loop {
                let (argument_type, input) = self.routine_identity_argument()?;
                if input {
                    if count == argument_types.len() {
                        return Err(self.limit("routine arguments", argument_types.len()));
                    }
                    argument_types[count] = argument_type;
                    count += 1;
                }
                if self.eat_op(")")? {
                    break;
                }
                self.expect_op(",")?;
            }
        }
        Ok(RoutineIdentity {
            name,
            argument_types: self.arena_slice(&argument_types[..count])?,
            signature_is_explicit,
        })
    }

    fn extension_routine_identity(
        &mut self,
        kind: RoutineTargetKind,
    ) -> Result<ExtensionMemberIdentity<'a>, ParseError> {
        Ok(ExtensionMemberIdentity::Routine {
            kind,
            identity: self.routine_identity()?,
        })
    }

    /// Parses the identity-bearing portion of one routine argument. OUT-only
    /// arguments are consumed but excluded from the declared signature; the
    /// returned type has already crossed the ordinary typed-name boundary.
    pub(super) fn routine_identity_argument(
        &mut self,
    ) -> Result<(RoutineArgumentType<'a>, bool), ParseError> {
        let input = match self.peeked {
            Tok::Ident("out") | Tok::Ident("table") => {
                self.advance()?;
                false
            }
            Tok::Ident("in") | Tok::Ident("inout") | Tok::Ident("variadic") => {
                self.advance()?;
                true
            }
            _ => true,
        };
        let mark = self.lexer.mark();
        let (saved_peeked, saved_peek_at) = (self.peeked, self.peek_at);
        let candidate_type = self.routine_identity_type()?;
        let (name, _, written) = if matches!(
            self.peeked,
            Tok::Op(",") | Tok::Op(")") | Tok::Ident("order")
        ) {
            candidate_type
        } else {
            self.lexer.reset(mark);
            self.peeked = saved_peeked;
            self.peek_at = saved_peek_at;
            let _ = self.type_function_ident("routine argument name")?;
            self.routine_identity_type()?
        };
        let spelled = if written.schema.is_none() && !written.array {
            written.name
        } else {
            self.arena
                .alloc_str_display(written)
                .map_err(|_| self.arena_full("statement too large for SQL arena"))?
        };
        Ok((
            RoutineArgumentType {
                name,
                schema: written.schema,
                written: spelled,
            },
            input,
        ))
    }

    /// A routine identity argument type. PostgreSQL accepts and ignores
    /// `SETOF` here.
    fn routine_identity_type(
        &mut self,
    ) -> Result<(&'a str, i32, super::WrittenTypeName<'a>), ParseError> {
        if self.peeked == Tok::Ident("setof") {
            let mark = self.lexer.mark();
            let (saved_peeked, saved_peek_at) = (self.peeked, self.peek_at);
            self.advance()?;
            if matches!(
                self.peeked,
                Tok::Op(",") | Tok::Op(")") | Tok::Ident("order")
            ) {
                self.lexer.reset(mark);
                self.peeked = saved_peeked;
                self.peek_at = saved_peek_at;
            }
        }
        self.type_name_written()
    }

    fn extension_member(&mut self) -> Result<ExtensionMemberIdentity<'a>, ParseError> {
        if self.eat_ident("aggregate")? {
            return Ok(ExtensionMemberIdentity::Aggregate(
                self.aggregate_identity()?,
            ));
        }
        if self.eat_ident("function")? {
            return self.extension_routine_identity(RoutineTargetKind::Function);
        }
        if self.eat_ident("procedure")? {
            return self.extension_routine_identity(RoutineTargetKind::Procedure);
        }
        if self.eat_ident("routine")? {
            return self.extension_routine_identity(RoutineTargetKind::Either);
        }
        if self.eat_ident("event")? {
            self.expect_ident("trigger")?;
            return Ok(ExtensionMemberIdentity::EventTrigger(
                self.col_ident("event trigger name")?,
            ));
        }
        if self.eat_ident("foreign")? {
            if self.eat_ident("data")? {
                self.expect_ident("wrapper")?;
                return Ok(ExtensionMemberIdentity::ForeignDataWrapper(
                    self.col_ident("foreign-data wrapper name")?,
                ));
            }
            self.expect_ident("table")?;
            return Ok(ExtensionMemberIdentity::Relation {
                kind: ExtensionRelationKind::ForeignTable,
                name: self.qual_name("extension member name")?,
            });
        }
        if self.eat_ident("server")? {
            return Ok(ExtensionMemberIdentity::ForeignServer(
                self.col_ident("foreign server name")?,
            ));
        }
        let relation = if self.eat_ident("table")? {
            Some(ExtensionRelationKind::Table)
        } else if self.eat_ident("view")? {
            Some(ExtensionRelationKind::View)
        } else if self.eat_ident("materialized")? {
            self.expect_ident("view")?;
            Some(ExtensionRelationKind::MaterializedView)
        } else if self.eat_ident("sequence")? {
            Some(ExtensionRelationKind::Sequence)
        } else {
            None
        };
        if let Some(kind) = relation {
            return Ok(ExtensionMemberIdentity::Relation {
                kind,
                name: self.qual_name("extension member name")?,
            });
        }
        if self.eat_ident("schema")? {
            return Ok(ExtensionMemberIdentity::Schema(
                self.col_ident("schema name")?,
            ));
        }
        if self.eat_ident("domain")? {
            return Ok(ExtensionMemberIdentity::Domain(
                self.qual_name("domain name")?,
            ));
        }
        if self.eat_ident("type")? {
            return Ok(ExtensionMemberIdentity::Type(self.qual_name("type name")?));
        }
        Err(ParseError {
            at: self.peek_at,
            message: stack_format!(
                super::PARSE_MESSAGE_BYTES,
                "unsupported extension member object kind"
            ),
            sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
            cursor: None,
            hint: None,
            near: None,
            detail: None,
        })
    }

    pub(super) fn alter_extension(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("extension name")?;
        let action = if self.eat_ident("update")? {
            let version = if self.eat_ident("to")? {
                Some(self.extension_version()?)
            } else {
                None
            };
            AlterExtensionAction::Update { version }
        } else if self.eat_ident("set")? {
            self.expect_ident("schema")?;
            AlterExtensionAction::SetSchema(self.col_ident("schema name")?)
        } else {
            let add = if self.eat_ident("add")? {
                true
            } else {
                self.expect_ident("drop")?;
                false
            };
            AlterExtensionAction::Member {
                add,
                object: self.extension_member()?,
            }
        };
        Ok(Stmt::AlterExtension { name, action })
    }

    fn create_statistics(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            StatisticsName::Explicit {
                name: self.qual_name("statistics name")?,
                if_not_exists: true,
            }
        } else if self.peeked == Tok::Ident("on") {
            StatisticsName::Generated
        } else {
            StatisticsName::Explicit {
                name: self.qual_name("statistics name")?,
                if_not_exists: false,
            }
        };
        let explicit_kinds = if self.eat_op("(")? {
            let mut kinds = StatisticsKinds::empty();
            loop {
                let kind = self.any_ident("statistics kind")?;
                let fresh = if kind.eq_ignore_ascii_case("ndistinct") {
                    kinds.insert_ndistinct()
                } else if kind.eq_ignore_ascii_case("dependencies") {
                    kinds.insert_dependencies()
                } else if kind.eq_ignore_ascii_case("mcv") {
                    kinds.insert_mcv()
                } else {
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "unrecognized statistics kind \"{}\"",
                            kind
                        ),
                        sqlstate: sqlstate::SYNTAX_ERROR,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: None,
                    });
                };
                if !fresh {
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "statistics kind \"{}\" specified more than once",
                            kind
                        ),
                        sqlstate: sqlstate::SYNTAX_ERROR,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: None,
                    });
                }
                if !self.eat_op(",")? {
                    break;
                }
            }
            self.expect_op(")")?;
            Some(kinds)
        } else {
            None
        };
        self.expect_ident("on")?;
        let mut keys = [StatisticsKey::Column(""); crate::storage::MAX_EXTENDED_STATISTICS_KEYS];
        let mut count = 0usize;
        loop {
            if count == keys.len() {
                return Err(self.limit("statistics expressions", keys.len()));
            }
            keys[count] = if self.eat_op("(")? {
                let start = self.peek_at;
                let expression = self.expression(0)?;
                let source =
                    index_expression_source(expression, self.text[start..self.peek_at].trim());
                self.expect_op(")")?;
                StatisticsKey::Expression(StatisticsExpression { expression, source })
            } else if matches!(self.peeked, Tok::Ident(_) | Tok::QuotedIdent(_)) && {
                // PostgreSQL's `stats_param` also takes a bare function call.
                let mut lexer = self.lexer.clone();
                matches!(
                    lexer
                        .next_token()
                        .map_err(|error| ParseError::lexical(error, self.text))?,
                    Tok::Op("(") | Tok::Op(".")
                )
            } {
                let start = self.peek_at;
                let expression = self.prefix()?;
                if !matches!(
                    expression,
                    Expr::Call {
                        kind: crate::sql::ast::CallKind::Routine,
                        ..
                    }
                ) {
                    return Err(self.syntax_error_here());
                }
                let source = self.text[start..self.peek_at].trim();
                StatisticsKey::Expression(StatisticsExpression { expression, source })
            } else {
                StatisticsKey::Column(self.col_ident("column name")?)
            };
            count += 1;
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_ident("from")?;
        let table = self.qual_name("table name")?;
        let keys = if count == 1 {
            if explicit_kinds.is_some() {
                return Err(self.err_here(
                    "when building statistics on a single expression, statistics kinds may not be specified",
                ));
            }
            match keys[0] {
                StatisticsKey::Expression(expression) => StatisticsKeys::Expression(expression),
                StatisticsKey::Column(_) => {
                    return Err(self.err_here("extended statistics require at least 2 columns"));
                }
            }
        } else {
            StatisticsKeys::Multivariate {
                kinds: explicit_kinds.unwrap_or(StatisticsKinds::ALL),
                keys: self.arena_slice(&keys[..count])?,
            }
        };
        Ok(Stmt::CreateStatistics(CreateStatistics {
            name,
            keys,
            table,
        }))
    }

    pub(super) fn alter_statistics(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("statistics name")?;
        let action = if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterStatisticsAction::Owner(self.any_ident("role name")?)
        } else if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterStatisticsAction::Rename(self.col_ident("new statistics name")?)
        } else if self.eat_ident("set")? {
            if self.eat_ident("schema")? {
                AlterStatisticsAction::SetSchema(self.col_ident("schema name")?)
            } else {
                self.expect_ident("statistics")?;
                let target = if self.eat_ident("default")? {
                    StatisticsTarget::Default
                } else {
                    let raw = self.seq_int()?;
                    if raw == -1 {
                        StatisticsTarget::Default
                    } else {
                        StatisticsTarget::Value(
                            u16::try_from(raw)
                                .ok()
                                .filter(|target| *target <= 10_000)
                                .ok_or_else(|| {
                                    self.err_here("statistics target is out of range")
                                })?,
                        )
                    }
                };
                AlterStatisticsAction::SetTarget(target)
            }
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterStatistics { name, action })
    }

    fn tablespace_cost(&mut self) -> Result<crate::sql::ast::TablespaceCost, ParseError> {
        let raw = match self.peeked {
            Tok::Num(raw) | Tok::Str(raw) => raw,
            _ => return Err(self.err_here("tablespace cost must be numeric")),
        };
        let value = raw
            .parse::<f64>()
            .ok()
            .and_then(crate::sql::ast::TablespaceCost::new)
            .ok_or_else(|| self.err_here("tablespace cost is out of range"))?;
        self.advance()?;
        Ok(value)
    }

    fn tablespace_options(&mut self) -> Result<TablespaceOptions, ParseError> {
        let mut options = TablespaceOptions::DEFAULT;
        loop {
            let option = self.any_ident("tablespace parameter")?;
            let _ = self.eat_op("=")?;
            if option.eq_ignore_ascii_case("random_page_cost") {
                if options.random_page_cost.is_some() {
                    return Err(self.err_here("tablespace parameter specified more than once"));
                }
                options.random_page_cost = Some(self.tablespace_cost()?);
            } else if option.eq_ignore_ascii_case("seq_page_cost") {
                if options.seq_page_cost.is_some() {
                    return Err(self.err_here("tablespace parameter specified more than once"));
                }
                options.seq_page_cost = Some(self.tablespace_cost()?);
            } else if option.eq_ignore_ascii_case("effective_io_concurrency")
                || option.eq_ignore_ascii_case("maintenance_io_concurrency")
            {
                let value = self.seq_int()?;
                let value = i32::try_from(value)
                    .ok()
                    .filter(|value| (0..=1000).contains(value))
                    .ok_or_else(|| self.err_here("tablespace concurrency is out of range"))?;
                let target = if option.eq_ignore_ascii_case("effective_io_concurrency") {
                    &mut options.effective_io_concurrency
                } else {
                    &mut options.maintenance_io_concurrency
                };
                if target.replace(value).is_some() {
                    return Err(self.err_here("tablespace parameter specified more than once"));
                }
            } else {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "unrecognized parameter \"{}\"",
                        option
                    ),
                    sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            }
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok(options)
    }

    fn tablespace_option_names(&mut self) -> Result<TablespaceOptionNames, ParseError> {
        let mut names = TablespaceOptionNames::EMPTY;
        loop {
            let option = self.any_ident("tablespace parameter")?;
            let target = if option.eq_ignore_ascii_case("random_page_cost") {
                &mut names.random_page_cost
            } else if option.eq_ignore_ascii_case("seq_page_cost") {
                &mut names.seq_page_cost
            } else if option.eq_ignore_ascii_case("effective_io_concurrency") {
                &mut names.effective_io_concurrency
            } else if option.eq_ignore_ascii_case("maintenance_io_concurrency") {
                &mut names.maintenance_io_concurrency
            } else {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "unrecognized parameter \"{}\"",
                        option
                    ),
                    sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            };
            if core::mem::replace(target, true) {
                return Err(self.err_here("tablespace parameter specified more than once"));
            }
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok(names)
    }

    fn create_tablespace(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.any_ident("tablespace name")?;
        let owner = if self.eat_ident("owner")? {
            Some(self.any_ident("tablespace owner")?)
        } else {
            None
        };
        self.expect_ident("location")?;
        let location = self.str_literal("tablespace location")?;
        let options = if self.eat_ident("with")? {
            self.expect_op("(")?;
            let options = self.tablespace_options()?;
            self.expect_op(")")?;
            options
        } else {
            TablespaceOptions::DEFAULT
        };
        Ok(Stmt::CreateTablespace {
            name,
            owner,
            location,
            options,
        })
    }

    fn create_access_method(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("access method name")?;
        self.expect_ident("type")?;
        let method_type = if self.eat_ident("table")? {
            crate::sql::ast::AccessMethodType::Table
        } else if self.eat_ident("index")? {
            crate::sql::ast::AccessMethodType::Index
        } else {
            return Err(self.err_here("access method type must be TABLE or INDEX"));
        };
        self.expect_ident("handler")?;
        Ok(Stmt::CreateAccessMethod {
            name,
            method_type,
            handler: self.qual_name("access method handler")?,
        })
    }

    fn database_option_value(&mut self, what: &'static str) -> Result<&'a str, ParseError> {
        match self.peeked {
            Tok::Ident(value) | Tok::QuotedIdent(value) | Tok::Str(value) | Tok::Num(value) => {
                self.advance()?;
                Ok(value)
            }
            _ => Err(self.err_here(what)),
        }
    }

    fn create_database(&mut self) -> Result<Stmt<'a>, ParseError> {
        use crate::sql::ast::{CreateDatabaseOptions, DatabaseLocaleProvider, DatabaseStrategy};
        let name = self.any_ident("database name")?;
        let _ = self.eat_ident("with")?;
        let mut options = CreateDatabaseOptions::EMPTY;
        while !matches!(self.peeked, Tok::Op(";") | Tok::Eof) {
            let option = self.any_ident("database option")?;
            let option = if option.eq_ignore_ascii_case("connection") {
                self.expect_ident("limit")?;
                "connection_limit"
            } else {
                option
            };
            let _ = self.eat_op("=")?;
            if option.eq_ignore_ascii_case("owner") {
                if options.owner.is_some() {
                    return Err(self.err_here("OWNER specified more than once"));
                }
                options.owner = Some(self.any_ident("database owner")?);
            } else if option.eq_ignore_ascii_case("template") {
                if options.template.is_some() {
                    return Err(self.err_here("TEMPLATE specified more than once"));
                }
                options.template = Some(self.any_ident("template database")?);
            } else if option.eq_ignore_ascii_case("encoding") {
                if options.encoding.is_some() {
                    return Err(self.err_here("ENCODING specified more than once"));
                }
                options.encoding = Some(self.database_option_value("invalid database encoding")?);
            } else if option.eq_ignore_ascii_case("strategy") {
                if options.strategy.is_some() {
                    return Err(self.err_here("STRATEGY specified more than once"));
                }
                let value = self.database_option_value("invalid database strategy")?;
                options.strategy = Some(if value.eq_ignore_ascii_case("wal_log") {
                    DatabaseStrategy::WalLog
                } else if value.eq_ignore_ascii_case("file_copy") {
                    DatabaseStrategy::FileCopy
                } else {
                    return Err(self.err_here("invalid database creation strategy"));
                });
            } else if option.eq_ignore_ascii_case("locale_provider") {
                if options.locale_provider.is_some() {
                    return Err(self.err_here("LOCALE_PROVIDER specified more than once"));
                }
                let value = self.database_option_value("invalid locale provider")?;
                options.locale_provider = Some(if value.eq_ignore_ascii_case("builtin") {
                    DatabaseLocaleProvider::Builtin
                } else if value.eq_ignore_ascii_case("libc") {
                    DatabaseLocaleProvider::Libc
                } else if value.eq_ignore_ascii_case("icu") {
                    DatabaseLocaleProvider::Icu
                } else {
                    return Err(self.err_here("invalid locale provider"));
                });
            } else if option.eq_ignore_ascii_case("locale") {
                if options
                    .locale
                    .replace(self.database_option_value("invalid locale")?)
                    .is_some()
                {
                    return Err(self.err_here("LOCALE specified more than once"));
                }
            } else if option.eq_ignore_ascii_case("lc_collate") {
                if options
                    .collate
                    .replace(self.database_option_value("invalid LC_COLLATE")?)
                    .is_some()
                {
                    return Err(self.err_here("LC_COLLATE specified more than once"));
                }
            } else if option.eq_ignore_ascii_case("lc_ctype") {
                if options
                    .ctype
                    .replace(self.database_option_value("invalid LC_CTYPE")?)
                    .is_some()
                {
                    return Err(self.err_here("LC_CTYPE specified more than once"));
                }
            } else if option.eq_ignore_ascii_case("builtin_locale")
                || option.eq_ignore_ascii_case("icu_locale")
                || option.eq_ignore_ascii_case("icu_rules")
            {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "database option {} is not supported",
                        option
                    ),
                    sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            } else if option.eq_ignore_ascii_case("collation_version") {
                if options
                    .collation_version
                    .replace(self.database_option_value("invalid collation version")?)
                    .is_some()
                {
                    return Err(self.err_here("COLLATION_VERSION specified more than once"));
                }
            } else if option.eq_ignore_ascii_case("tablespace") {
                if options.tablespace.is_some() {
                    return Err(self.err_here("TABLESPACE specified more than once"));
                }
                options.tablespace = Some(self.any_ident("tablespace name")?);
            } else if option.eq_ignore_ascii_case("allow_connections") {
                if options
                    .allow_connections
                    .replace(self.role_option_boolean()?)
                    .is_some()
                {
                    return Err(self.err_here("ALLOW_CONNECTIONS specified more than once"));
                }
            } else if option.eq_ignore_ascii_case("connection_limit") {
                let value = self.database_connection_limit()?;
                if options.connection_limit.replace(value).is_some() {
                    return Err(self.err_here("CONNECTION LIMIT specified more than once"));
                }
            } else if option.eq_ignore_ascii_case("is_template") {
                if options
                    .is_template
                    .replace(self.role_option_boolean()?)
                    .is_some()
                {
                    return Err(self.err_here("IS_TEMPLATE specified more than once"));
                }
            } else if option.eq_ignore_ascii_case("oid") {
                let value = i32::try_from(self.seq_int()?)
                    .map_err(|_| self.err_here("database OID is out of range"))?;
                if options.oid.replace(value).is_some() {
                    return Err(self.err_here("OID specified more than once"));
                }
            } else {
                return Err(self.err_here("unrecognized CREATE DATABASE option"));
            }
        }
        Ok(Stmt::CreateDatabase { name, options })
    }

    pub(super) fn alter_database(&mut self) -> Result<Stmt<'a>, ParseError> {
        use crate::sql::ast::{AlterDatabaseAction, RoutineConfigValue};
        let name = self.any_ident("database name")?;
        let options = self.eat_ident("with")?
            || matches!(self.peeked, Tok::Ident(option) if
                option.eq_ignore_ascii_case("allow_connections")
                || option.eq_ignore_ascii_case("connection")
                || option.eq_ignore_ascii_case("connection_limit")
                || option.eq_ignore_ascii_case("is_template"));
        let action = if options {
            let mut allow_connections = None;
            let mut connection_limit = None;
            let mut is_template = None;
            loop {
                let option = self.any_ident("database option")?;
                let option = if option.eq_ignore_ascii_case("connection") {
                    self.expect_ident("limit")?;
                    "connection_limit"
                } else {
                    option
                };
                let _ = self.eat_op("=")?;
                if option.eq_ignore_ascii_case("allow_connections") {
                    if allow_connections
                        .replace(self.role_option_boolean()?)
                        .is_some()
                    {
                        return Err(self.err_here("ALLOW_CONNECTIONS specified more than once"));
                    }
                } else if option.eq_ignore_ascii_case("connection_limit") {
                    let value = self.database_connection_limit()?;
                    if connection_limit.replace(value).is_some() {
                        return Err(self.err_here("CONNECTION LIMIT specified more than once"));
                    }
                } else if option.eq_ignore_ascii_case("is_template") {
                    if is_template.replace(self.role_option_boolean()?).is_some() {
                        return Err(self.err_here("IS_TEMPLATE specified more than once"));
                    }
                } else {
                    return Err(self.err_here("unrecognized ALTER DATABASE option"));
                }
                if matches!(self.peeked, Tok::Op(";") | Tok::Eof) {
                    break;
                }
            }
            AlterDatabaseAction::Options {
                allow_connections,
                connection_limit,
                is_template,
            }
        } else if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterDatabaseAction::Rename(self.any_ident("new database name")?)
        } else if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterDatabaseAction::SetOwner(self.any_ident("database owner")?)
        } else if self.eat_ident("set")? {
            if self.eat_ident("tablespace")? {
                AlterDatabaseAction::SetTablespace(self.any_ident("tablespace name")?)
            } else {
                let name = self.configuration_parameter_name()?;
                let value = if self.eat_ident("from")? {
                    self.expect_ident("current")?;
                    RoutineConfigValue::Current
                } else {
                    if !self.eat_op("=")? {
                        self.expect_ident("to")?;
                    }
                    self.configuration_value_list(name, true)?
                };
                AlterDatabaseAction::Set { name, value }
            }
        } else if self.eat_ident("reset")? {
            AlterDatabaseAction::Reset(if self.eat_ident("all")? {
                None
            } else {
                Some(self.configuration_parameter_name()?)
            })
        } else if self.eat_ident("refresh")? {
            self.expect_ident("collation")?;
            self.expect_ident("version")?;
            AlterDatabaseAction::RefreshCollationVersion
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterDatabase { name, action })
    }

    pub(super) fn alter_tablespace(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.any_ident("tablespace name")?;
        let action = if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterTablespaceAction::Rename(self.any_ident("new tablespace name")?)
        } else if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterTablespaceAction::SetOwner(self.any_ident("tablespace owner")?)
        } else if self.eat_ident("set")? {
            self.expect_op("(")?;
            let options = self.tablespace_options()?;
            self.expect_op(")")?;
            AlterTablespaceAction::SetOptions(options)
        } else if self.eat_ident("reset")? {
            self.expect_op("(")?;
            let options = self.tablespace_option_names()?;
            self.expect_op(")")?;
            AlterTablespaceAction::ResetOptions(options)
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterTablespace { name, action })
    }

    fn policy_expression(&mut self) -> Result<PolicyExpression<'a>, ParseError> {
        self.expect_op("(")?;
        let start = self.peek_at;
        let expression = self.expression(0)?;
        let source = self.arena_str(self.text[start..self.peek_at].trim_end())?;
        self.expect_op(")")?;
        Ok(PolicyExpression { expression, source })
    }

    fn policy_roles(&mut self) -> Result<&'a [PolicyRole<'a>], ParseError> {
        let mut roles = ArenaList::new(self.arena);
        loop {
            let role = if self.eat_ident("public")? {
                PolicyRole::Public
            } else if self.eat_ident("current_role")? {
                PolicyRole::CurrentRole
            } else if self.eat_ident("current_user")? {
                PolicyRole::CurrentUser
            } else if self.eat_ident("session_user")? {
                PolicyRole::SessionUser
            } else {
                PolicyRole::Named(self.any_ident("policy role")?)
            };
            self.push(&mut roles, role)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok(roles.as_slice())
    }

    /// CREATE POLICY's command kind decides which expression clauses can
    /// exist, so illegal INSERT/SELECT/DELETE shapes never enter the AST.
    fn create_policy(&mut self) -> Result<Stmt<'a>, ParseError> {
        #[derive(Clone, Copy)]
        enum Kind {
            All,
            Select,
            Insert,
            Update,
            Delete,
        }

        let name = self.col_ident("policy name")?;
        self.expect_ident("on")?;
        let table = self.qual_name("policy table")?;
        let permissiveness = if self.eat_ident("as")? {
            if self.eat_ident("permissive")? {
                PolicyPermissiveness::Permissive
            } else {
                self.expect_ident("restrictive")?;
                PolicyPermissiveness::Restrictive
            }
        } else {
            PolicyPermissiveness::Permissive
        };
        let kind = if self.eat_ident("for")? {
            if self.eat_ident("all")? {
                Kind::All
            } else if self.eat_ident("select")? {
                Kind::Select
            } else if self.eat_ident("insert")? {
                Kind::Insert
            } else if self.eat_ident("update")? {
                Kind::Update
            } else if self.eat_ident("delete")? {
                Kind::Delete
            } else {
                return Err(self.syntax_error_here());
            }
        } else {
            Kind::All
        };
        let roles = if self.eat_ident("to")? {
            self.policy_roles()?
        } else {
            self.arena_slice(&[PolicyRole::Public])?
        };
        let using = if self.eat_ident("using")? {
            Some(self.policy_expression()?)
        } else {
            None
        };
        let with_check = if self.eat_ident("with")? {
            self.expect_ident("check")?;
            Some(self.policy_expression()?)
        } else {
            None
        };
        let command = match kind {
            Kind::All => PolicyCommand::All { using, with_check },
            Kind::Select if with_check.is_none() => PolicyCommand::Select { using },
            Kind::Insert if using.is_none() => PolicyCommand::Insert { with_check },
            Kind::Update => PolicyCommand::Update { using, with_check },
            Kind::Delete if with_check.is_none() => PolicyCommand::Delete { using },
            Kind::Select | Kind::Delete => {
                return Err(self.err_here("WITH CHECK cannot be applied to SELECT or DELETE"));
            }
            Kind::Insert => {
                return Err(self.err_here("USING cannot be applied to INSERT"));
            }
        };
        Ok(Stmt::CreatePolicy(crate::sql::ast::CreatePolicy {
            name,
            table,
            permissiveness,
            roles,
            command,
        }))
    }

    pub(super) fn alter_policy(&mut self) -> Result<Stmt<'a>, ParseError> {
        let identity = PolicyIdentity {
            name: self.col_ident("policy name")?,
            table: {
                self.expect_ident("on")?;
                self.qual_name("policy table")?
            },
        };
        if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            return Ok(Stmt::AlterPolicy(crate::sql::ast::AlterPolicy {
                identity,
                action: crate::sql::ast::AlterPolicyAction::Rename(
                    self.col_ident("new policy name")?,
                ),
            }));
        }
        let roles = if self.eat_ident("to")? {
            Some(self.policy_roles()?)
        } else {
            None
        };
        let using = if self.eat_ident("using")? {
            Some(self.policy_expression()?)
        } else {
            None
        };
        let with_check = if self.eat_ident("with")? {
            self.expect_ident("check")?;
            Some(self.policy_expression()?)
        } else {
            None
        };
        Ok(Stmt::AlterPolicy(crate::sql::ast::AlterPolicy {
            identity,
            action: crate::sql::ast::AlterPolicyAction::Change {
                roles,
                using,
                with_check,
            },
        }))
    }

    /// CREATE TRIGGER forms with a complete durable execution model.
    fn create_trigger(
        &mut self,
        or_replace: bool,
        constraint: bool,
    ) -> Result<Stmt<'a>, ParseError> {
        if or_replace && constraint {
            return Err(ParseError {
                at: self.peek_at,
                message: stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "CREATE OR REPLACE CONSTRAINT TRIGGER is not supported"
                ),
                sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            });
        }
        let name = self.col_ident("trigger name")?;
        let timing = if self.eat_ident("before")? {
            TriggerTiming::Before
        } else if self.eat_ident("after")? {
            TriggerTiming::After
        } else if self.eat_ident("instead")? {
            self.expect_ident("of")?;
            TriggerTiming::InsteadOf
        } else {
            return Err(self.syntax_error_here());
        };
        let mut events = [TriggerEvent::Insert; 4];
        let mut event_count = 0usize;
        let mut update_columns = ArenaList::new(self.arena);
        loop {
            let event = if self.eat_ident("insert")? {
                TriggerEvent::Insert
            } else if self.eat_ident("update")? {
                if self.eat_ident("of")? {
                    loop {
                        let column = self.col_ident("UPDATE OF column")?;
                        if update_columns.as_slice().contains(&column) {
                            return Err(ParseError {
                                at: self.peek_at,
                                message: stack_format!(
                                    super::PARSE_MESSAGE_BYTES,
                                    "column \"{}\" specified more than once",
                                    column
                                ),
                                sqlstate: sqlstate::DUPLICATE_COLUMN,
                                cursor: None,
                                hint: None,
                                near: None,
                                detail: None,
                            });
                        }
                        self.push(&mut update_columns, column)?;
                        if !self.eat_op(",")? {
                            break;
                        }
                    }
                }
                TriggerEvent::Update
            } else if self.eat_ident("delete")? {
                TriggerEvent::Delete
            } else if self.eat_ident("truncate")? {
                TriggerEvent::Truncate
            } else {
                return Err(self.syntax_error_here());
            };
            if events[..event_count].contains(&event) {
                return Err(self.err_here("trigger event specified more than once"));
            }
            events[event_count] = event;
            event_count += 1;
            if !self.eat_ident("or")? {
                break;
            }
        }
        self.expect_ident("on")?;
        let table = self.qual_name("trigger table")?;
        // Only `CREATE CONSTRAINT TRIGGER`'s grammar has `FROM` and the
        // deferrability clauses; on a plain trigger they are syntax errors.
        let referenced_table = if constraint && self.eat_ident("from")? {
            Some(self.qual_name("referenced table")?)
        } else {
            None
        };
        let constraint_timing = if !constraint {
            ConstraintTiming::NotDeferrable
        } else if self.eat_ident("not")? {
            self.expect_ident("deferrable")?;
            ConstraintTiming::NotDeferrable
        } else {
            let deferrable = self.eat_ident("deferrable")?;
            let mut initially_written = false;
            let initially = if self.eat_ident("initially")? {
                initially_written = true;
                if self.eat_ident("deferred")? {
                    ConstraintMode::Deferred
                } else {
                    self.expect_ident("immediate")?;
                    ConstraintMode::Immediate
                }
            } else {
                ConstraintMode::Immediate
            };
            if deferrable || initially_written {
                ConstraintTiming::Deferrable(initially)
            } else {
                ConstraintTiming::NotDeferrable
            }
        };
        let transition_tables = if self.eat_ident("referencing")? {
            let mut old = None;
            let mut new = None;
            loop {
                if self.eat_ident("old")? {
                    self.expect_ident("table")?;
                    let _ = self.eat_ident("as")?;
                    if old.replace(self.col_ident("OLD TABLE name")?).is_some() {
                        return Err(self.err_here("OLD TABLE specified more than once"));
                    }
                } else if self.eat_ident("new")? {
                    self.expect_ident("table")?;
                    let _ = self.eat_ident("as")?;
                    if new.replace(self.col_ident("NEW TABLE name")?).is_some() {
                        return Err(self.err_here("NEW TABLE specified more than once"));
                    }
                } else {
                    break;
                }
            }
            match (old, new) {
                (Some(old), Some(new)) if old.eq_ignore_ascii_case(new) => {
                    return Err(self.err_here("OLD TABLE and NEW TABLE names must differ"));
                }
                (Some(old), Some(new)) => TriggerTransitionTables::OldNew { old, new },
                (Some(old), None) => TriggerTransitionTables::Old(old),
                (None, Some(new)) => TriggerTransitionTables::New(new),
                (None, None) => return Err(self.syntax_error_here()),
            }
        } else {
            TriggerTransitionTables::None
        };
        let level = if self.eat_ident("for")? {
            let _ = self.eat_ident("each")?;
            if self.eat_ident("statement")? {
                crate::sql::ast::TriggerLevel::Statement
            } else {
                self.expect_ident("row")?;
                crate::sql::ast::TriggerLevel::Row
            }
        } else {
            crate::sql::ast::TriggerLevel::Statement
        };
        if matches!(level, crate::sql::ast::TriggerLevel::Row)
            && events[..event_count].contains(&TriggerEvent::Truncate)
        {
            return Err(self.err_here("TRUNCATE triggers must be FOR EACH STATEMENT"));
        }
        if matches!(timing, TriggerTiming::InsteadOf) {
            if !matches!(level, crate::sql::ast::TriggerLevel::Row) {
                return Err(self.err_here("INSTEAD OF triggers must be FOR EACH ROW"));
            }
            if events[..event_count].contains(&TriggerEvent::Truncate) {
                return Err(self.err_here("INSTEAD OF triggers cannot have TRUNCATE events"));
            }
            if !update_columns.is_empty() {
                return Err(self.err_here("INSTEAD OF triggers cannot have column lists"));
            }
        }
        // Transition tables are checked once the relation is known, in
        // PostgreSQL's CreateTrigger order.
        // The condition stays a slice of the statement, so its analysis
        // errors carry their position.
        let when = self
            .eat_ident("when")?
            .then(|| {
                self.expect_op("(")?;
                let start = self.peek_at;
                let _ = self.expression(0)?;
                let text = self.text[start..self.peek_at].trim_end();
                self.expect_op(")")?;
                Ok(text)
            })
            .transpose()?;
        if when.is_some() && matches!(timing, TriggerTiming::InsteadOf) {
            return Err(self.err_here("INSTEAD OF triggers cannot have WHEN conditions"));
        }
        self.expect_ident("execute")?;
        if !self.eat_ident("function")? && !self.eat_ident("procedure")? {
            return Err(self.syntax_error_here());
        }
        let function = self.qual_name("trigger function")?;
        self.expect_op("(")?;
        let mut arguments = ArenaList::new(self.arena);
        if !self.eat_op(")")? {
            loop {
                let argument = match self.peeked {
                    crate::sql::lexer::Tok::Str(value)
                    | crate::sql::lexer::Tok::Num(value)
                    | crate::sql::lexer::Tok::Ident(value)
                    | crate::sql::lexer::Tok::QuotedIdent(value) => {
                        self.advance()?;
                        value
                    }
                    _ => return Err(self.syntax_error_here()),
                };
                self.push(&mut arguments, argument)?;
                if self.eat_op(")")? {
                    break;
                }
                self.expect_op(",")?;
            }
        }
        Ok(Stmt::CreateTrigger(CreateTrigger {
            or_replace,
            name,
            kind: if constraint {
                if !matches!(timing, TriggerTiming::After)
                    || !matches!(level, crate::sql::ast::TriggerLevel::Row)
                {
                    return Err(
                        self.err_here("constraint triggers must be AFTER FOR EACH ROW triggers")
                    );
                }
                if !matches!(transition_tables, TriggerTransitionTables::None) {
                    return Err(self.err_here("constraint triggers cannot have transition tables"));
                }
                TriggerKind::Constraint {
                    referenced_table,
                    timing: constraint_timing,
                }
            } else {
                TriggerKind::Ordinary
            },
            timing,
            level,
            events: self.arena_slice(&events[..event_count])?,
            update_columns: update_columns.as_slice(),
            table,
            transition_tables,
            when,
            function,
            arguments: arguments.as_slice(),
        }))
    }

    /// A routine parameter or result type: a type name, or PostgreSQL's
    /// `table.column%TYPE` (optionally schema-qualified), kept as its written
    /// dotted name with a `%TYPE` suffix for the catalog to resolve.
    fn routine_type_name(&mut self) -> Result<&'a str, ParseError> {
        let mark = self.lexer.mark();
        let (saved_peeked, saved_peek_at) = (self.peeked, self.peek_at);
        let start = self.peek_at;
        let mut names = [""; 4];
        let mut count = 0;
        while count < names.len()
            && let Tok::Ident(name) | Tok::QuotedIdent(name) = self.peeked
        {
            names[count] = name;
            count += 1;
            self.advance()?;
            if !self.eat_op(".")? {
                break;
            }
        }
        if count >= 2 && self.peeked == Tok::Op("%") {
            self.advance()?;
            if self.eat_ident("type")? {
                let mut composed = crate::util::StackStr::<300>::new();
                for (position, name) in names[..count].iter().enumerate() {
                    if position != 0 {
                        let _ = core::fmt::Write::write_char(&mut composed, '.');
                    }
                    let _ = core::fmt::Write::write_str(&mut composed, name);
                }
                let _ = core::fmt::Write::write_str(&mut composed, "%TYPE");
                if composed.is_truncated() {
                    return Err(self.err_here("type reference too long"));
                }
                let composed = self
                    .arena
                    .alloc_str(composed.as_str())
                    .map_err(|_| self.err_here("type reference too long"))?;
                self.note_composed_source(composed, start)?;
                return Ok(composed);
            }
        }
        self.lexer.reset(mark);
        self.peeked = saved_peeked;
        self.peek_at = saved_peek_at;
        self.type_name()
    }

    fn routine_argument(&mut self) -> Result<RoutineArgument<'a>, ParseError> {
        #[derive(Clone, Copy)]
        enum WrittenMode {
            In,
            Out,
            InOut,
            Variadic,
        }

        let written_mode = if self.eat_ident("in")? {
            WrittenMode::In
        } else if self.eat_ident("out")? {
            WrittenMode::Out
        } else if self.eat_ident("inout")? {
            WrittenMode::InOut
        } else if self.eat_ident("variadic")? {
            WrittenMode::Variadic
        } else {
            WrittenMode::In
        };

        // A parameter name and a user type name occupy the same lexical
        // category. Parse a type first and keep it only when the next token is
        // a parameter boundary; otherwise restore and parse `name type`.
        let mark = self.lexer.mark();
        let (saved_peeked, saved_peek_at) = (self.peeked, self.peek_at);
        let candidate_type = self.routine_type_name()?;
        let candidate_is_complete = matches!(
            self.peeked,
            Tok::Op("," | ")" | "=") | Tok::Ident("default")
        );
        let (name, type_name) = if candidate_is_complete {
            (None, candidate_type)
        } else {
            self.lexer.reset(mark);
            self.peeked = saved_peeked;
            self.peek_at = saved_peek_at;
            let name = self.type_function_ident("routine argument name")?;
            (Some(name), self.routine_type_name()?)
        };

        let has_default = self.eat_ident("default")? || self.eat_op("=")?;
        let default_text = if has_default {
            let start = self.peek_at;
            let _ = self.expression(0)?;
            Some(self.arena_str(self.text[start..self.peek_at].trim_end())?)
        } else {
            None
        };
        let mode = match written_mode {
            WrittenMode::In => RoutineArgumentMode::In { default_text },
            WrittenMode::Out if default_text.is_none() => RoutineArgumentMode::Out,
            WrittenMode::Out => {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "only input parameters can have default values"
                    ),
                    sqlstate: sqlstate::INVALID_FUNCTION_DEFINITION,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            }
            WrittenMode::InOut => RoutineArgumentMode::InOut { default_text },
            WrittenMode::Variadic => RoutineArgumentMode::Variadic { default_text },
        };
        Ok(RoutineArgument {
            mode,
            name,
            type_name,
        })
    }

    /// SQL-language routine definition. The parsed parameter modes separate
    /// call identity from output shape before catalog resolution.
    fn create_routine(
        &mut self,
        source_position: crate::sql::ast::SourcePosition,
        or_replace: bool,
        function: bool,
    ) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name(if function {
            "function name"
        } else {
            "procedure name"
        })?;
        self.expect_op("(")?;
        let mut arguments = [RoutineArgument {
            mode: RoutineArgumentMode::In { default_text: None },
            name: None,
            type_name: "",
        }; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut count = 0;
        let mut saw_default = false;
        let mut saw_variadic = false;
        let mut output_count = 0usize;
        if !self.eat_op(")")? {
            loop {
                if count == arguments.len() {
                    return Err(self.limit("function arguments", arguments.len()));
                }
                let argument = self.routine_argument()?;
                if saw_variadic && (!function || !matches!(argument.mode, RoutineArgumentMode::Out))
                {
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "VARIADIC parameter must be the last input parameter"
                        ),
                        sqlstate: sqlstate::INVALID_FUNCTION_DEFINITION,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: None,
                    });
                }
                if argument.mode.is_input() {
                    if argument.mode.default_text().is_some() {
                        saw_default = true;
                    } else if saw_default {
                        return Err(ParseError {
                            at: self.peek_at,
                            message: stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "input parameters after one with a default value must also have defaults"
                            ),
                            sqlstate: sqlstate::INVALID_FUNCTION_DEFINITION,
                            cursor: None,
                            hint: None,
                            near: None,
                            detail: None,
                        });
                    }
                }
                saw_variadic |= matches!(argument.mode, RoutineArgumentMode::Variadic { .. });
                output_count += usize::from(argument.mode.is_output());
                if output_count > crate::storage::MAX_COLUMNS {
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "target lists can have at most {} entries",
                            crate::storage::MAX_COLUMNS
                        ),
                        sqlstate: sqlstate::TOO_MANY_COLUMNS,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: None,
                    });
                }
                arguments[count] = argument;
                count += 1;
                if self.eat_op(")")? {
                    break;
                }
                self.expect_op(",")?;
            }
        }
        let mut missing_result = false;
        let kind = if function {
            let has_returns = self.eat_ident("returns")?;
            if has_returns && self.eat_ident("trigger")? {
                if output_count != 0 {
                    return Err(self.err_here("trigger functions cannot have OUT parameters"));
                }
                RoutineCreateKind::Trigger
            } else if has_returns && self.eat_ident("event_trigger")? {
                if output_count != 0 {
                    return Err(self.err_here("event trigger functions cannot have OUT parameters"));
                }
                RoutineCreateKind::EventTrigger
            } else if has_returns && self.eat_ident("table")? {
                if output_count != 0 {
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "OUT and INOUT arguments cannot be used with RETURNS TABLE"
                        ),
                        sqlstate: sqlstate::INVALID_FUNCTION_DEFINITION,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: None,
                    });
                }
                self.expect_op("(")?;
                let mut columns = [RoutineResultColumn {
                    name: "",
                    type_name: "",
                }; crate::storage::MAX_COLUMNS];
                let mut column_count = 0;
                loop {
                    if column_count == columns.len() {
                        return Err(ParseError {
                            at: self.peek_at,
                            message: stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "target lists can have at most {} entries",
                                columns.len()
                            ),
                            sqlstate: sqlstate::TOO_MANY_COLUMNS,
                            cursor: None,
                            hint: None,
                            near: None,
                            detail: None,
                        });
                    }
                    columns[column_count] = RoutineResultColumn {
                        name: self.type_function_ident("function result column")?,
                        type_name: self.type_name()?,
                    };
                    column_count += 1;
                    if self.eat_op(")")? {
                        break;
                    }
                    self.expect_op(",")?;
                }
                RoutineCreateKind::TableFunction {
                    columns: self.arena_slice(&columns[..column_count])?,
                }
            } else if output_count != 0 {
                let set_returning = has_returns && self.eat_ident("setof")?;
                let declared_result_type = if has_returns {
                    Some(self.routine_type_name()?)
                } else {
                    None
                };
                RoutineCreateKind::OutputFunction {
                    declared_result_type,
                    set_returning,
                }
            } else if !has_returns {
                // PostgreSQL reports this after the options parse, so a
                // syntax error there wins.
                missing_result = true;
                RoutineCreateKind::Procedure
            } else {
                RoutineCreateKind::Function {
                    set_returning: self.eat_ident("setof")?,
                    result_type: self.routine_type_name()?,
                }
            }
        } else {
            RoutineCreateKind::Procedure
        };
        let mut language = None;
        let mut body = None;
        let mut attributes = crate::sql::ast::RoutineAttributes::default();
        let mut strict_seen = false;
        let mut volatility_seen = false;
        let mut parallel_seen = false;
        let mut security_seen = false;
        let mut leakproof_seen = false;
        let mut cost_seen = false;
        let mut rows_seen = false;
        let mut configs = [crate::sql::ast::RoutineConfigClause {
            name: "",
            value: crate::sql::ast::RoutineConfigValue::Current,
        }; crate::storage::MAX_ROUTINE_CONFIGS];
        let mut config_count = 0usize;
        while !matches!(self.peeked, Tok::Op(";") | Tok::Eof) {
            let option_at = self.peek_at;
            if self.eat_ident("language")? {
                if language.is_some() {
                    return Err(self.redundant_option(option_at));
                }
                language = Some(if self.eat_ident("sql")? {
                    crate::sql::ast::RoutineLanguage::Sql
                } else if self.eat_ident("plpgsql")? {
                    crate::sql::ast::RoutineLanguage::PlPgSql
                } else if self.eat_ident("c")? {
                    crate::sql::ast::RoutineLanguage::C
                } else {
                    let unsupported = self.any_ident("routine language")?;
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "routine language \"{}\" is not supported",
                            unsupported
                        ),
                        sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: None,
                    });
                });
            } else if self.eat_ident("as")? {
                if body.is_some() {
                    return Err(self.redundant_option(option_at));
                }
                let source = self.str_literal("function body")?;
                body = Some(if self.eat_op(",")? {
                    crate::sql::ast::RoutineBody::Library {
                        file: source,
                        symbol: Some(self.str_literal("function link symbol")?),
                    }
                } else {
                    crate::sql::ast::RoutineBody::String(source)
                });
            } else if self.eat_ident("return")? {
                if body.is_some() {
                    return Err(self.redundant_option(option_at));
                }
                let start = self.peek_at;
                let _ = self.expression(0)?;
                body = Some(crate::sql::ast::RoutineBody::Return(
                    self.text[start..self.peek_at].trim(),
                ));
            } else if self.eat_ident("begin")? {
                if body.is_some() {
                    return Err(self.redundant_option(option_at));
                }
                self.expect_ident("atomic")?;
                let start = self.peek_at;
                let end = loop {
                    if self.peeked == Tok::Ident("end") {
                        let end = self.peek_at;
                        self.advance()?;
                        break end;
                    }
                    if self.peeked == Tok::Eof {
                        return Err(self.syntax_error_here());
                    }
                    // PostgreSQL's statement list allows empty statements.
                    if self.eat_op(";")? {
                        continue;
                    }
                    let _ = self.statement()?;
                    self.expect_op(";")?;
                };
                body = Some(crate::sql::ast::RoutineBody::Atomic(
                    self.text[start..end]
                        .trim_end_matches(|c: char| c.is_ascii_whitespace() || c == ';'),
                ));
            } else if self.eat_ident("strict")? {
                if strict_seen {
                    return Err(self.redundant_option(option_at));
                }
                strict_seen = true;
                attributes.strict = true;
            } else if self.eat_ident("returns")? {
                self.expect_ident("null")?;
                self.expect_ident("on")?;
                self.expect_ident("null")?;
                self.expect_ident("input")?;
                if strict_seen {
                    return Err(self.redundant_option(option_at));
                }
                strict_seen = true;
                attributes.strict = true;
            } else if self.eat_ident("called")? {
                self.expect_ident("on")?;
                self.expect_ident("null")?;
                self.expect_ident("input")?;
                if strict_seen {
                    return Err(self.redundant_option(option_at));
                }
                strict_seen = true;
                attributes.strict = false;
            } else if self.eat_ident("immutable")? {
                if volatility_seen {
                    return Err(self.redundant_option(option_at));
                }
                volatility_seen = true;
                attributes.volatility = crate::sql::ast::RoutineVolatility::Immutable;
            } else if self.eat_ident("stable")? {
                if volatility_seen {
                    return Err(self.redundant_option(option_at));
                }
                volatility_seen = true;
                attributes.volatility = crate::sql::ast::RoutineVolatility::Stable;
            } else if self.eat_ident("volatile")? {
                if volatility_seen {
                    return Err(self.redundant_option(option_at));
                }
                volatility_seen = true;
                attributes.volatility = crate::sql::ast::RoutineVolatility::Volatile;
            } else if self.eat_ident("parallel")? {
                if parallel_seen {
                    return Err(self.redundant_option(option_at));
                }
                parallel_seen = true;
                attributes.parallel = if self.eat_ident("safe")? {
                    crate::sql::ast::RoutineParallel::Safe
                } else if self.eat_ident("restricted")? {
                    crate::sql::ast::RoutineParallel::Restricted
                } else {
                    self.expect_ident("unsafe")?;
                    crate::sql::ast::RoutineParallel::Unsafe
                };
            } else if self.eat_ident("security")? {
                if security_seen {
                    return Err(self.redundant_option(option_at));
                }
                security_seen = true;
                attributes.security_definer = if self.eat_ident("definer")? {
                    true
                } else {
                    self.expect_ident("invoker")?;
                    false
                };
            } else if self.eat_ident("external")? {
                self.expect_ident("security")?;
                if security_seen {
                    return Err(self.redundant_option(option_at));
                }
                security_seen = true;
                attributes.security_definer = if self.eat_ident("definer")? {
                    true
                } else {
                    self.expect_ident("invoker")?;
                    false
                };
            } else if self.eat_ident("leakproof")? {
                if leakproof_seen {
                    return Err(self.redundant_option(option_at));
                }
                leakproof_seen = true;
                attributes.leakproof = true;
            } else if self.eat_ident("not")? {
                self.expect_ident("leakproof")?;
                if leakproof_seen {
                    return Err(self.redundant_option(option_at));
                }
                leakproof_seen = true;
                attributes.leakproof = false;
            } else if self.eat_ident("cost")? {
                if cost_seen {
                    return Err(self.redundant_option(option_at));
                }
                cost_seen = true;
                let Tok::Num(raw) = self.peeked else {
                    return Err(self.err_here("COST must be a positive number"));
                };
                attributes.cost = Some(
                    raw.parse::<f64>()
                        .ok()
                        .and_then(crate::sql::ast::RoutineEstimate::new)
                        .ok_or_else(|| self.err_here("COST must be a positive number"))?,
                );
                self.advance()?;
            } else if self.eat_ident("rows")? {
                if rows_seen {
                    return Err(self.redundant_option(option_at));
                }
                rows_seen = true;
                let Tok::Num(raw) = self.peeked else {
                    return Err(self.err_here("ROWS must be a positive number"));
                };
                attributes.rows = Some(
                    raw.parse::<f64>()
                        .ok()
                        .and_then(crate::sql::ast::RoutineEstimate::new)
                        .ok_or_else(|| self.err_here("ROWS must be a positive number"))?,
                );
                self.advance()?;
            } else if self.eat_ident("window")? {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "user-defined window functions are not supported"
                    ),
                    sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            } else if self.eat_ident("transform")? {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "routine transforms are not supported"
                    ),
                    sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            } else if self.eat_ident("support")? {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "planner support functions are not supported"
                    ),
                    sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            } else if self.eat_ident("set")? {
                let config_name = self.configuration_parameter_name()?;
                let value = if self.eat_ident("from")? {
                    self.expect_ident("current")?;
                    crate::sql::ast::RoutineConfigValue::Current
                } else {
                    if !self.eat_op("=")? {
                        self.expect_ident("to")?;
                    }
                    self.configuration_value_list(config_name, true)?
                };
                if let Some(existing) = configs[..config_count]
                    .iter_mut()
                    .find(|config| config.name.eq_ignore_ascii_case(config_name))
                {
                    existing.value = value;
                } else {
                    if config_count == configs.len() {
                        return Err(self.limit("routine configuration clauses", configs.len()));
                    }
                    configs[config_count] = crate::sql::ast::RoutineConfigClause {
                        name: config_name,
                        value,
                    };
                    config_count += 1;
                }
            } else {
                return Err(self.syntax_error_here());
            }
        }
        // PostgreSQL's CreateFunction: a SQL-standard body implies LANGUAGE SQL.
        let language = match (language, body) {
            (Some(language), _) => language,
            (None, Some(body)) if !matches!(body, crate::sql::ast::RoutineBody::String(_)) => {
                crate::sql::ast::RoutineLanguage::Sql
            }
            (None, _) => return Err(self.invalid_function_definition("no language specified")),
        };
        // PostgreSQL's interpret_AS_clause: a C routine names its object
        // file, and every other language takes one AS item.
        let body = match (language, body) {
            (
                crate::sql::ast::RoutineLanguage::C,
                Some(crate::sql::ast::RoutineBody::String(file)),
            ) => Some(crate::sql::ast::RoutineBody::Library { file, symbol: None }),
            (
                crate::sql::ast::RoutineLanguage::Sql | crate::sql::ast::RoutineLanguage::PlPgSql,
                Some(crate::sql::ast::RoutineBody::Library { .. }),
            ) => {
                return Err(self.invalid_function_definition(
                    if language == crate::sql::ast::RoutineLanguage::Sql {
                        "only one AS item needed for language \"sql\""
                    } else {
                        "only one AS item needed for language \"plpgsql\""
                    },
                ));
            }
            (_, body) => body,
        };
        if language == crate::sql::ast::RoutineLanguage::C
            && !matches!(body, Some(crate::sql::ast::RoutineBody::Library { .. }))
        {
            return Err(self.invalid_function_definition("no function body specified"));
        }
        if body.is_some_and(|body| {
            !matches!(
                body,
                crate::sql::ast::RoutineBody::String(_)
                    | crate::sql::ast::RoutineBody::Library { .. }
            ) && language != crate::sql::ast::RoutineLanguage::Sql
        }) {
            return Err(ParseError {
                at: self.peek_at,
                message: stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "SQL-standard bodies require LANGUAGE SQL"
                ),
                sqlstate: sqlstate::INVALID_FUNCTION_DEFINITION,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            });
        }
        if !function
            && (strict_seen
                || volatility_seen
                || parallel_seen
                || leakproof_seen
                || cost_seen
                || rows_seen)
        {
            return Err(self.syntax_error_here());
        }
        if missing_result {
            return Err(self.invalid_function_definition("function result type must be specified"));
        }
        if attributes.rows.is_some()
            && !matches!(
                kind,
                RoutineCreateKind::Function {
                    set_returning: true,
                    ..
                } | RoutineCreateKind::OutputFunction {
                    set_returning: true,
                    ..
                } | RoutineCreateKind::TableFunction { .. }
            )
        {
            return Err(ParseError {
                at: self.peek_at,
                message: stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "ROWS is not applicable when function does not return a set"
                ),
                sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            });
        }
        if language == crate::sql::ast::RoutineLanguage::PlPgSql
            && !matches!(
                kind,
                RoutineCreateKind::Function { .. }
                    | RoutineCreateKind::OutputFunction { .. }
                    | RoutineCreateKind::TableFunction { .. }
                    | RoutineCreateKind::Trigger
                    | RoutineCreateKind::EventTrigger
                    | RoutineCreateKind::Procedure
            )
        {
            return Err(ParseError {
                at: self.peek_at,
                message: stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "PL/pgSQL function execution is not supported"
                ),
                sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            });
        }
        Ok(Stmt::CreateRoutine(CreateRoutine {
            source_position,
            name,
            or_replace,
            arguments: self.arena_slice(&arguments[..count])?,
            kind,
            language,
            attributes,
            configs: self.arena_slice(&configs[..config_count])?,
            body: body
                .ok_or_else(|| self.invalid_function_definition("no function body specified"))?,
        }))
    }

    fn create_role(&mut self, user_spelling: bool) -> Result<Stmt<'a>, ParseError> {
        let name = self.any_ident("role name")?;
        let _ = self.eat_ident("with")?;
        let mut options = RoleOptions::EMPTY;
        let mut in_roles: &'a [&'a str] = &[];
        let mut role_members: &'a [&'a str] = &[];
        let mut admin_members: &'a [&'a str] = &[];
        loop {
            let option_at = self.peek_at;
            if self.role_option(&mut options, true)? {
                continue;
            }
            if self.eat_ident("in")? {
                if !self.eat_ident("role")? {
                    self.expect_ident("group")?;
                }
                if !in_roles.is_empty() {
                    return Err(self.redundant_option(option_at));
                }
                in_roles = self.role_name_list("role name")?;
            } else if self.eat_ident("role")? || self.eat_ident("user")? {
                if !role_members.is_empty() {
                    return Err(self.redundant_option(option_at));
                }
                role_members = self.role_name_list("member role name")?;
            } else if self.eat_ident("admin")? {
                if !admin_members.is_empty() {
                    return Err(self.redundant_option(option_at));
                }
                admin_members = self.role_name_list("member role name")?;
            } else {
                break;
            }
        }
        if options.can_login.is_none() {
            options.can_login = Some(user_spelling);
        }
        Ok(Stmt::CreateRole {
            name,
            options,
            memberships: crate::sql::ast::RoleMembershipClauses {
                in_roles,
                role_members,
                admin_members,
            },
        })
    }

    pub(super) fn alter_role(&mut self) -> Result<Stmt<'a>, ParseError> {
        let role = if self.eat_ident("all")? {
            None
        } else {
            Some(self.role_specification()?)
        };
        let database = if self.eat_ident("in")? {
            self.expect_ident("database")?;
            Some(self.any_ident("database name")?)
        } else {
            None
        };
        if self.eat_ident("set")? {
            let name = self.configuration_parameter_name()?;
            let value = if self.eat_ident("from")? {
                self.expect_ident("current")?;
                crate::sql::ast::RoutineConfigValue::Current
            } else {
                if !self.eat_op("=")? {
                    self.expect_ident("to")?;
                }
                self.configuration_value_list(name, true)?
            };
            return Ok(Stmt::AlterRoleSetting {
                role,
                database,
                action: crate::sql::ast::RoleSettingAction::Set { name, value },
            });
        }
        if self.eat_ident("reset")? {
            return Ok(Stmt::AlterRoleSetting {
                role,
                database,
                action: crate::sql::ast::RoleSettingAction::Reset(
                    (!self.eat_ident("all")?)
                        .then(|| self.configuration_parameter_name())
                        .transpose()?,
                ),
            });
        }
        let Some(role) = role else {
            return Err(self.syntax_error_here());
        };
        if database.is_some() {
            return Err(self.syntax_error_here());
        }
        if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            return Ok(Stmt::AlterRoleRename {
                role,
                new_name: self.any_ident("new role name")?,
            });
        }
        let _ = self.eat_ident("with")?;
        let options = self.role_options()?;
        if options == RoleOptions::EMPTY {
            return Err(self.syntax_error_here());
        }
        Ok(Stmt::AlterRole { role, options })
    }

    /// Parse PostgreSQL's legacy membership-only ALTER GROUP grammar into the
    /// canonical role membership statements used by execution.
    pub(super) fn alter_group(&mut self) -> Result<Stmt<'a>, ParseError> {
        let group = self.any_ident("group name")?;
        if self.eat_ident("add")? {
            self.expect_ident("user")?;
            let members = self.role_name_list("user name")?;
            let roles = self.arena_slice(&[group])?;
            return Ok(Stmt::GrantRole {
                syntax: crate::sql::ast::RoleMembershipSyntax::AlterGroup,
                roles,
                members,
                options: crate::sql::ast::RoleMembershipPatch::EMPTY,
                grantor: None,
            });
        }
        if self.eat_ident("drop")? {
            self.expect_ident("user")?;
            let members = self.role_name_list("user name")?;
            let roles = self.arena_slice(&[group])?;
            return Ok(Stmt::RevokeRole {
                syntax: crate::sql::ast::RoleMembershipSyntax::AlterGroup,
                roles,
                members,
                option: None,
                grantor: None,
                cascade: false,
            });
        }
        if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            return Ok(Stmt::AlterRoleRename {
                role: crate::sql::ast::RoleSpecification::Name(group),
                new_name: self.any_ident("new group name")?,
            });
        }
        Err(self.syntax_error_here())
    }

    /// PostgreSQL's `SignedIconst`: an `int4` integer constant with an optional
    /// sign; anything else is a syntax error at the number.
    fn signed_integer_constant(&mut self) -> Result<i32, ParseError> {
        let negative = match self.peeked {
            Tok::Op("-") => {
                self.advance()?;
                true
            }
            Tok::Op("+") => {
                self.advance()?;
                false
            }
            _ => false,
        };
        let Tok::Num(raw) = self.peeked else {
            return Err(self.syntax_error_here());
        };
        let Some(value) =
            crate::sql::eval::parse_int_literal(raw).and_then(|value| i32::try_from(value).ok())
        else {
            return Err(self.syntax_error_here());
        };
        self.advance()?;
        Ok(if negative { -value } else { value })
    }

    fn role_options(&mut self) -> Result<RoleOptions<'a>, ParseError> {
        let mut options = RoleOptions::EMPTY;
        while self.role_option(&mut options, false)? {}
        Ok(options)
    }

    fn role_option(
        &mut self,
        options: &mut RoleOptions<'a>,
        allow_sysid: bool,
    ) -> Result<bool, ParseError> {
        let option_at = self.peek_at;
        if self.eat_ident("superuser")? {
            self.set_role_option(option_at, &mut options.superuser, true)?;
        } else if self.eat_ident("nosuperuser")? {
            self.set_role_option(option_at, &mut options.superuser, false)?;
        } else if self.eat_ident("inherit")? {
            self.set_role_option(option_at, &mut options.inherit, true)?;
        } else if self.eat_ident("noinherit")? {
            self.set_role_option(option_at, &mut options.inherit, false)?;
        } else if self.eat_ident("createrole")? {
            self.set_role_option(option_at, &mut options.create_role, true)?;
        } else if self.eat_ident("nocreaterole")? {
            self.set_role_option(option_at, &mut options.create_role, false)?;
        } else if self.eat_ident("createdb")? {
            self.set_role_option(option_at, &mut options.create_database, true)?;
        } else if self.eat_ident("nocreatedb")? {
            self.set_role_option(option_at, &mut options.create_database, false)?;
        } else if self.eat_ident("login")? {
            self.set_role_option(option_at, &mut options.can_login, true)?;
        } else if self.eat_ident("nologin")? {
            self.set_role_option(option_at, &mut options.can_login, false)?;
        } else if self.eat_ident("replication")? {
            self.set_role_option(option_at, &mut options.replication, true)?;
        } else if self.eat_ident("noreplication")? {
            self.set_role_option(option_at, &mut options.replication, false)?;
        } else if self.eat_ident("bypassrls")? {
            self.set_role_option(option_at, &mut options.bypass_row_level_security, true)?;
        } else if self.eat_ident("nobypassrls")? {
            self.set_role_option(option_at, &mut options.bypass_row_level_security, false)?;
        } else if self.eat_ident("connection")? {
            self.expect_ident("limit")?;
            let limit = self.signed_integer_constant()?;
            self.set_role_option(option_at, &mut options.connection_limit, limit)?;
        } else if allow_sysid && self.eat_ident("sysid")? {
            let Tok::Num(raw) = self.peeked else {
                return Err(self.syntax_error_here());
            };
            let Some(sysid) = crate::sql::eval::parse_int_literal(raw)
                .and_then(|value| i32::try_from(value).ok())
            else {
                return Err(self.syntax_error_here());
            };
            self.advance()?;
            self.set_role_option(option_at, &mut options.sysid, sysid)?;
        } else if self.eat_ident("password")? {
            let password = self.role_password_spec()?;
            self.set_role_option(option_at, &mut options.password, password)?;
        } else if self.eat_ident("encrypted")? {
            self.expect_ident("password")?;
            let password = self.role_password_spec()?;
            self.set_role_option(option_at, &mut options.password, password)?;
        } else if self.eat_ident("unencrypted")? {
            self.expect_ident("password")?;
            return Err(ParseError {
                at: self.peek_at,
                message: crate::stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "UNENCRYPTED PASSWORD is no longer supported"
                ),
                sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                cursor: Some(option_at),
                hint: Some("Remove UNENCRYPTED to store the password in encrypted form instead."),
                near: None,
                detail: None,
            });
        } else if self.eat_ident("valid")? {
            self.expect_ident("until")?;
            let valid_until = self.str_literal("VALID UNTIL")?;
            self.set_role_option(option_at, &mut options.valid_until, valid_until)?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn set_role_option<T>(
        &self,
        option_at: usize,
        destination: &mut Option<T>,
        value: T,
    ) -> Result<(), ParseError> {
        if destination.is_some() {
            return Err(self.redundant_option(option_at));
        }
        *destination = Some(value);
        Ok(())
    }

    fn role_password_spec(
        &mut self,
    ) -> Result<Option<crate::sql::ast::RolePasswordSpec<'a>>, ParseError> {
        if self.eat_ident("null")? {
            return Ok(None);
        }
        let password = self.str_literal("password")?;
        match crate::pg::auth::ScramServer::parse_verifier(password) {
            Ok(Some(verifier)) => {
                return Ok(Some(crate::sql::ast::RolePasswordSpec::ScramVerifier(
                    verifier,
                )));
            }
            Ok(None) => {}
            Err(crate::pg::auth::ScramVerifierError::SaltTooLong) => {
                return Err(ParseError {
                    at: self.peek_at,
                    message: crate::stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "SCRAM verifier salt exceeds {} bytes",
                        crate::pg::auth::SCRAM_SALT_MAX
                    ),
                    sqlstate: sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            }
        }
        if let Some(verifier) = Self::parse_md5_verifier(password) {
            return Ok(Some(crate::sql::ast::RolePasswordSpec::Md5Verifier(
                verifier,
            )));
        }
        Ok(Some(crate::sql::ast::RolePasswordSpec::Plaintext(password)))
    }

    /// PostgreSQL MD5 verifier input is the literal md5 prefix plus its
    /// 32-byte hexadecimal catalog digest.
    fn parse_md5_verifier(password: &str) -> Option<crate::storage::Md5Verifier> {
        let bytes = password.as_bytes();
        if bytes.len() != 35 || &bytes[..3] != b"md5" {
            return None;
        }
        let mut hash = [0u8; 32];
        for (at, byte) in bytes[3..].iter().copied().enumerate() {
            if !byte.is_ascii_hexdigit() {
                return None;
            }
            hash[at] = byte;
        }
        Some(crate::storage::Md5Verifier { hash })
    }

    fn role_specification(&mut self) -> Result<crate::sql::ast::RoleSpecification<'a>, ParseError> {
        if self.eat_ident("current_role")? {
            Ok(crate::sql::ast::RoleSpecification::CurrentRole)
        } else if self.eat_ident("current_user")? {
            Ok(crate::sql::ast::RoleSpecification::CurrentUser)
        } else if self.eat_ident("session_user")? {
            Ok(crate::sql::ast::RoleSpecification::SessionUser)
        } else {
            Ok(crate::sql::ast::RoleSpecification::Name(
                self.any_ident("role name")?,
            ))
        }
    }

    /// The shared tail of `CREATE TABLE ... AS` / `CREATE MATERIALIZED VIEW`:
    /// capture the SELECT text (validated now, re-run to populate the backing
    /// table), or for a table `EXECUTE name [(arguments)]`, then an optional
    /// `WITH [NO] DATA`.
    fn create_table_as(
        &mut self,
        name: QualName<'a>,
        columns: &'a [&'a str],
        if_not_exists: bool,
        kind: crate::sql::ast::CreateTableAsKind,
        options: crate::sql::ast::TableAsOptions<'a>,
        persistence: RelationPersistence,
    ) -> Result<Stmt<'a>, ParseError> {
        let (sql, execute) = if kind == crate::sql::ast::CreateTableAsKind::Table
            && self.peeked == Tok::Ident("execute")
        {
            let Stmt::ExecutePrepared { name, args } = self.execute_prepared()? else {
                unreachable!("EXECUTE parses as an ExecutePrepared statement")
            };
            ("", Some(crate::sql::ast::TableAsExecute { name, args }))
        } else {
            let start = self.peek_at;
            let _ = self.query_select()?;
            let end = self.peek_at;
            (self.text[start..end].trim(), None)
        };
        let with_data = if self.eat_ident("with")? {
            let no = self.eat_ident("no")?;
            self.expect_ident("data")?;
            !no
        } else {
            true
        };
        Ok(Stmt::CreateTableAs {
            name,
            columns,
            sql,
            execute,
            with_data,
            if_not_exists,
            kind,
            options,
            persistence,
        })
    }

    /// Parses the relation metadata shared by CREATE TABLE AS and CREATE
    /// MATERIALIZED VIEW before their AS query. The closed output is consumed
    /// directly by the durable backing relation definition.
    fn table_as_options(&mut self) -> Result<crate::sql::ast::TableAsOptions<'a>, ParseError> {
        let mut access_method = TableAccessMethod::Unspecified;
        let mut tablespace = None;
        let mut storage_options = RelationStorageOptions::DEFAULT;
        let mut on_commit = crate::sql::ast::OnCommitAction::PreserveRows;
        let mut has_on_commit = false;
        loop {
            if self.eat_ident("using")? {
                let method = self.any_ident("table access method")?;
                access_method = if method == "heap" {
                    TableAccessMethod::Heap
                } else {
                    TableAccessMethod::Named(method)
                };
            } else if self.eat_ident("with")? {
                self.expect_op("(")?;
                storage_options = self.written_reloptions()?;
                self.expect_op(")")?;
            } else if self.eat_ident("tablespace")? {
                tablespace = Some(self.col_ident("tablespace name")?);
            } else if self.eat_ident("on")? {
                if has_on_commit {
                    return Err(self.err_here("ON COMMIT specified more than once"));
                }
                self.expect_ident("commit")?;
                on_commit = if self.eat_ident("preserve")? {
                    self.expect_ident("rows")?;
                    crate::sql::ast::OnCommitAction::PreserveRows
                } else if self.eat_ident("delete")? {
                    self.expect_ident("rows")?;
                    crate::sql::ast::OnCommitAction::DeleteRows
                } else if self.eat_ident("drop")? {
                    crate::sql::ast::OnCommitAction::Drop
                } else {
                    return Err(self.syntax_error_here());
                };
                has_on_commit = true;
            } else {
                break;
            }
        }
        Ok(crate::sql::ast::TableAsOptions {
            access_method,
            tablespace,
            storage_options,
            on_commit,
        })
    }

    /// `CREATE SEQUENCE [IF NOT EXISTS] name [options]` ("create sequence"
    /// consumed).
    fn create_sequence(
        &mut self,
        persistence: RelationPersistence,
    ) -> Result<Stmt<'a>, ParseError> {
        let if_not_exists = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.qual_name("sequence name")?;
        let options = self.seq_options(false)?;
        Ok(Stmt::CreateSequence {
            name,
            if_not_exists,
            options,
            persistence,
        })
    }

    /// `CREATE DOMAIN name [AS] basetype[(typmod)] [constraint...]` ("domain"
    /// consumed). A constraint is `[CONSTRAINT c] { NOT NULL | NULL | CHECK
    /// (expr) }` or `DEFAULT expr`.
    fn create_domain(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("domain name")?;
        let _ = self.eat_ident("as")?;
        let base_type_position = SourcePosition::new(Some(self.peek_at));
        let (base_type, base_type_mod) = self.type_name_mod()?;
        use crate::sql::ast::DomainNullability;
        let mut nullability = DomainNullability::Unspecified;
        let mut default_text = None;
        let mut collation = None;
        let mut checks = ArenaList::new(self.arena);
        loop {
            let constraint_at = self.peek_at;
            let cname = if self.eat_ident("constraint")? {
                Some(self.col_ident("constraint name")?)
            } else {
                None
            };
            if cname.is_none() && self.eat_ident("collate")? {
                if collation.is_some() {
                    return Err(ParseError {
                        cursor: Some(constraint_at),
                        ..self.err_here("multiple COLLATE clauses not allowed")
                    });
                }
                collation = Some(self.collation_name()?);
                continue;
            }
            if self.eat_ident("not")? {
                self.expect_ident("null")?;
                match nullability {
                    DomainNullability::Nullable => {
                        return Err(self.conflicting_domain_nullability(constraint_at));
                    }
                    DomainNullability::NotNull { .. } => {
                        return Err(ParseError {
                            at: self.peek_at,
                            message: stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "redundant NOT NULL constraint definition"
                            ),
                            sqlstate: sqlstate::INVALID_OBJECT_DEFINITION,
                            cursor: Some(constraint_at),
                            hint: None,
                            near: None,
                            detail: None,
                        });
                    }
                    DomainNullability::Unspecified => {}
                }
                if self.eat_ident("no")? {
                    self.expect_ident("inherit")?;
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "not-null constraints for domains cannot be marked NO INHERIT"
                        ),
                        sqlstate: sqlstate::INVALID_OBJECT_DEFINITION,
                        cursor: Some(constraint_at),
                        hint: None,
                        near: None,
                        detail: None,
                    });
                }
                nullability = DomainNullability::NotNull { name: cname };
            } else if self.eat_ident("null")? {
                if matches!(nullability, DomainNullability::NotNull { .. }) {
                    return Err(self.conflicting_domain_nullability(constraint_at));
                }
                nullability = DomainNullability::Nullable;
            } else if self.eat_ident("check")? {
                let check = DomainCheck {
                    name: cname,
                    expression: self.check_text()?,
                    validation: ConstraintValidation::EnforcedValidated,
                };
                if self.eat_ident("no")? {
                    self.expect_ident("inherit")?;
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "check constraints for domains cannot be marked NO INHERIT"
                        ),
                        sqlstate: sqlstate::INVALID_OBJECT_DEFINITION,
                        cursor: Some(constraint_at),
                        hint: None,
                        near: None,
                        detail: None,
                    });
                }
                self.push(&mut checks, check)?;
            } else if self.eat_ident("default")? {
                if default_text.is_some() {
                    return Err(ParseError {
                        cursor: Some(constraint_at),
                        ..self.err_here("multiple default expressions")
                    });
                }
                let start = self.peek_at;
                let _ = self.column_default_expression()?;
                default_text = Some(self.text[start..self.peek_at].trim_end());
            } else if cname.is_some() {
                return Err(self.syntax_error_here());
            } else {
                break;
            }
        }
        let checks = checks.as_slice();
        Ok(Stmt::CreateDomain(CreateDomain {
            name,
            base_type,
            base_type_mod,
            nullability,
            default_text,
            checks,
            collation,
            base_type_position,
        }))
    }

    /// Captures the raw source text of a `CHECK (expr)` predicate (the paren
    /// already implied by the caller having consumed `CHECK`).
    fn check_text(&mut self) -> Result<&'a str, ParseError> {
        self.expect_op("(")?;
        let start = self.peek_at;
        let _ = self.expression(0)?;
        let text = self.arena_str(self.text[start..self.peek_at].trim_end())?;
        self.expect_op(")")?;
        Ok(text)
    }

    /// `ALTER DOMAIN name <action>` ("alter domain" consumed).
    pub(super) fn alter_domain(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("domain name")?;
        if self.peeked == Tok::Ident("owner") {
            return self.alter_owner(crate::sql::ast::AlterOwnerKind::Domain, name, false);
        }
        let action = if self.eat_ident("add")? {
            let cname = if self.eat_ident("constraint")? {
                Some(self.col_ident("constraint name")?)
            } else {
                None
            };
            self.expect_ident("check")?;
            let expression = self.check_text()?;
            let validation = if self.eat_ident("not")? {
                self.expect_ident("valid")?;
                ConstraintValidation::EnforcedNotValid
            } else {
                ConstraintValidation::EnforcedValidated
            };
            AlterDomainAction::AddCheck(DomainCheck {
                name: cname,
                expression,
                validation,
            })
        } else if self.eat_ident("validate")? {
            self.expect_ident("constraint")?;
            AlterDomainAction::ValidateConstraint(self.col_ident("constraint name")?)
        } else if self.eat_ident("drop")? {
            if self.eat_ident("constraint")? {
                let if_exists = if self.eat_ident("if")? {
                    self.expect_ident("exists")?;
                    true
                } else {
                    false
                };
                let name = self.col_ident("constraint name")?;
                let cascade = if self.eat_ident("cascade")? {
                    true
                } else {
                    let _ = self.eat_ident("restrict")?;
                    false
                };
                AlterDomainAction::DropConstraint {
                    name,
                    if_exists,
                    cascade,
                }
            } else if self.eat_ident("not")? {
                self.expect_ident("null")?;
                AlterDomainAction::DropNotNull
            } else {
                self.expect_ident("default")?;
                AlterDomainAction::DropDefault
            }
        } else if self.eat_ident("set")? {
            if self.eat_ident("not")? {
                self.expect_ident("null")?;
                AlterDomainAction::SetNotNull
            } else if self.eat_ident("schema")? {
                AlterDomainAction::SetSchema(self.col_ident("schema name")?)
            } else {
                self.expect_ident("default")?;
                let start = self.peek_at;
                let _ = self.expression(0)?;
                AlterDomainAction::SetDefault(self.text[start..self.peek_at].trim_end())
            }
        } else if self.eat_ident("rename")? {
            if self.eat_ident("constraint")? {
                let from = self.col_ident("constraint name")?;
                self.expect_ident("to")?;
                AlterDomainAction::RenameConstraint {
                    from,
                    to: self.col_ident("new constraint name")?,
                }
            } else {
                self.expect_ident("to")?;
                AlterDomainAction::Rename(self.col_ident("new domain name")?)
            }
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterDomain { name, action })
    }

    /// `DROP DOMAIN [IF EXISTS] name [, ...] [CASCADE|RESTRICT]` ("domain"
    /// consumed).
    pub(super) fn drop_domain(&mut self) -> Result<Stmt<'a>, ParseError> {
        let (names, if_exists) = self.drop_targets("domain name")?;
        let cascade = if self.eat_ident("cascade")? {
            true
        } else {
            let _ = self.eat_ident("restrict")?;
            false
        };
        Ok(Stmt::DropDomain {
            names,
            if_exists,
            cascade,
        })
    }

    /// `CREATE TYPE name AS ENUM (...)` or `CREATE TYPE name AS (field type, ...)`.
    pub(super) fn create_type(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("type name")?;
        self.expect_ident("as")?;
        if self.eat_ident("enum")? {
            self.expect_op("(")?;
            let mut labels = ArenaList::new(self.arena);
            if self.peeked != Tok::Op(")") {
                loop {
                    let label = self.str_literal("enum label")?;
                    self.push(&mut labels, label)?;
                    if !self.eat_op(",")? {
                        break;
                    }
                }
            }
            self.expect_op(")")?;
            return Ok(Stmt::CreateEnum {
                name,
                labels: labels.as_slice(),
            });
        }
        self.expect_op("(")?;
        let mut fields = ArenaList::new(self.arena);
        if self.peeked != Tok::Op(")") {
            loop {
                let field_name = self.any_ident("composite field name")?;
                let (type_name, type_mod) = self.type_name_mod()?;
                let collation = if self.eat_ident("collate")? {
                    Some(self.collation_name()?)
                } else {
                    None
                };
                self.push(
                    &mut fields,
                    crate::sql::ast::CompositeField {
                        name: field_name,
                        type_name,
                        type_mod,
                        collation,
                        collation_position: SourcePosition::UNKNOWN,
                    },
                )?;
                if !self.eat_op(",")? {
                    break;
                }
            }
        }
        self.expect_op(")")?;
        Ok(Stmt::CreateComposite {
            name,
            fields: fields.as_slice(),
        })
    }

    /// `ALTER TYPE name <action>` ("alter type" consumed).
    pub(super) fn alter_type(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("type name")?;
        if self.peeked == Tok::Ident("owner") {
            return self.alter_owner(crate::sql::ast::AlterOwnerKind::Type, name, false);
        }
        let action = if self.eat_ident("add")? {
            if self.eat_ident("attribute")? {
                let field_name = self.any_ident("composite field name")?;
                let (type_name, type_mod) = self.type_name_mod()?;
                let collation_position = SourcePosition::new(Some(self.peek_at));
                let collation = if self.eat_ident("collate")? {
                    Some(self.collation_name()?)
                } else {
                    None
                };
                AlterTypeAction::AddAttribute(crate::sql::ast::CompositeField {
                    name: field_name,
                    type_name,
                    type_mod,
                    collation,
                    collation_position,
                })
            } else {
                self.expect_ident("value")?;
                let if_not_exists = if self.eat_ident("if")? {
                    self.expect_ident("not")?;
                    self.expect_ident("exists")?;
                    true
                } else {
                    false
                };
                let label = self.str_literal("enum label")?;
                let (before, after) = if self.eat_ident("before")? {
                    (Some(self.str_literal("enum label")?), None)
                } else if self.eat_ident("after")? {
                    (None, Some(self.str_literal("enum label")?))
                } else {
                    (None, None)
                };
                AlterTypeAction::AddValue {
                    label,
                    if_not_exists,
                    before,
                    after,
                }
            }
        } else if self.eat_ident("set")? {
            self.expect_ident("schema")?;
            AlterTypeAction::SetSchema(self.col_ident("schema name")?)
        } else if self.eat_ident("rename")? {
            if self.eat_ident("attribute")? {
                let from = self.any_ident("composite field name")?;
                self.expect_ident("to")?;
                AlterTypeAction::RenameAttribute {
                    from,
                    to: self.any_ident("new composite field name")?,
                }
            } else if self.eat_ident("value")? {
                let from = self.str_literal("enum label")?;
                self.expect_ident("to")?;
                let to = self.str_literal("enum label")?;
                AlterTypeAction::RenameValue { from, to }
            } else {
                self.expect_ident("to")?;
                AlterTypeAction::RenameTo(self.col_ident("new type name")?)
            }
        } else if self.eat_ident("drop")? {
            self.expect_ident("attribute")?;
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            AlterTypeAction::DropAttribute {
                name: self.any_ident("composite field name")?,
                if_exists,
            }
        } else if self.eat_ident("alter")? {
            self.expect_ident("attribute")?;
            let field = self.any_ident("composite field name")?;
            if self.eat_ident("set")? {
                self.expect_ident("data")?;
                self.expect_ident("type")?;
                let (type_name, type_mod) = self.type_name_mod()?;
                let collation_position = SourcePosition::new(Some(self.peek_at));
                let collation = if self.eat_ident("collate")? {
                    Some(self.collation_name()?)
                } else {
                    None
                };
                let cascade = if self.eat_ident("cascade")? {
                    true
                } else {
                    let _ = self.eat_ident("restrict")?;
                    false
                };
                AlterTypeAction::AlterAttributeType {
                    name: field,
                    type_name,
                    type_mod,
                    collation,
                    collation_position,
                    cascade,
                }
            } else if self.eat_ident("type")? {
                let (type_name, type_mod) = self.type_name_mod()?;
                let collation_position = SourcePosition::new(Some(self.peek_at));
                let collation = if self.eat_ident("collate")? {
                    Some(self.collation_name()?)
                } else {
                    None
                };
                let cascade = if self.eat_ident("cascade")? {
                    true
                } else {
                    let _ = self.eat_ident("restrict")?;
                    false
                };
                AlterTypeAction::AlterAttributeType {
                    name: field,
                    type_name,
                    type_mod,
                    collation,
                    collation_position,
                    cascade,
                }
            } else {
                return Err(self.syntax_error_here());
            }
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterType { name, action })
    }

    /// `DROP TYPE [IF EXISTS] name [, ...] [CASCADE|RESTRICT]` ("type" consumed).
    pub(super) fn drop_type(&mut self) -> Result<Stmt<'a>, ParseError> {
        let (names, if_exists) = self.drop_targets("type name")?;
        let cascade = if self.eat_ident("cascade")? {
            true
        } else {
            let _ = self.eat_ident("restrict")?;
            false
        };
        Ok(Stmt::DropType {
            names,
            if_exists,
            cascade,
        })
    }

    /// `ALTER SEQUENCE [IF EXISTS] name { options | RENAME TO | SET SCHEMA }`
    /// ("alter sequence" consumed).
    pub(super) fn alter_sequence(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.qual_name("sequence name")?;
        if self.peeked == Tok::Ident("owner") {
            return self.alter_owner(crate::sql::ast::AlterOwnerKind::Sequence, name, if_exists);
        }
        if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            return Ok(Stmt::AlterSequence {
                name,
                if_exists,
                action: crate::sql::ast::AlterSequenceAction::RenameTo(
                    self.col_ident("new sequence name")?,
                ),
            });
        }
        // `ALTER TABLE` subcommands: PostgreSQL's grammar takes them after
        // `ALTER SEQUENCE` and refuses every one but `SET LOGGED` and
        // `SET UNLOGGED` when it runs.
        let table_command = match self.peeked {
            Tok::Ident(
                "add" | "drop" | "alter" | "enable" | "disable" | "reset" | "cluster" | "replica"
                | "inherit" | "of" | "not" | "validate" | "force" | "attach" | "detach" | "options",
            ) => true,
            Tok::Ident("no") => matches!(self.lookahead(1)?, Tok::Ident("inherit" | "force")),
            Tok::Ident("set") => !matches!(self.lookahead(1)?, Tok::Ident("schema")),
            _ => false,
        };
        if table_command {
            let actions = self.alter_view_table_actions(name, if_exists)?;
            let action = match actions {
                [crate::sql::ast::AlterAction::SetPersistence(persistence)] => {
                    crate::sql::ast::AlterSequenceAction::SetPersistence(*persistence)
                }
                _ => crate::sql::ast::AlterSequenceAction::TableActions(actions),
            };
            return Ok(Stmt::AlterSequence {
                name,
                if_exists,
                action,
            });
        }
        if self.eat_ident("set")? {
            self.expect_ident("schema")?;
            return Ok(Stmt::AlterSequence {
                name,
                if_exists,
                action: crate::sql::ast::AlterSequenceAction::SetSchema(
                    self.col_ident("schema name")?,
                ),
            });
        }
        Ok(Stmt::AlterSequence {
            name,
            if_exists,
            action: crate::sql::ast::AlterSequenceAction::Options(self.seq_options(true)?),
        })
    }

    /// The shared CREATE/ALTER SEQUENCE option list. `allow_restart` enables the
    /// ALTER-only `RESTART [WITH n]` clause.
    pub(super) fn seq_options(
        &mut self,
        allow_restart: bool,
    ) -> Result<crate::sql::ast::SeqOptions<'a>, ParseError> {
        use crate::sql::ast::{QualName, SeqBound, SeqOptions, SeqOwner};
        let mut o = SeqOptions::EMPTY;
        loop {
            if self.eat_ident("as")? {
                o.data_type = Some(self.any_ident("sequence data type")?);
            } else if self.eat_ident("increment")? {
                let _ = self.eat_ident("by")?;
                o.increment = Some(self.seq_int()?);
            } else if self.eat_ident("minvalue")? {
                o.min_value = SeqBound::Value(self.seq_int()?);
            } else if self.eat_ident("maxvalue")? {
                o.max_value = SeqBound::Value(self.seq_int()?);
            } else if self.eat_ident("start")? {
                let _ = self.eat_ident("with")?;
                o.start = Some(self.seq_int()?);
            } else if self.eat_ident("cache")? {
                o.cache = Some(self.seq_int()?);
            } else if self.eat_ident("cycle")? {
                o.cycle = Some(true);
            } else if self.eat_ident("no")? {
                if self.eat_ident("minvalue")? {
                    o.min_value = SeqBound::NoBound;
                } else if self.eat_ident("maxvalue")? {
                    o.max_value = SeqBound::NoBound;
                } else {
                    self.expect_ident("cycle")?;
                    o.cycle = Some(false);
                }
            } else if self.eat_ident("owned")? {
                self.expect_ident("by")?;
                o.owned_by = if self.eat_ident("none")? {
                    Some(None)
                } else {
                    let first = self.col_ident("owner relation")?;
                    self.expect_op(".")?;
                    let second = self.col_ident("owner column")?;
                    if self.eat_op(".")? {
                        let third = self.col_ident("owner column")?;
                        Some(Some(SeqOwner {
                            table: QualName {
                                schema: Some(first),
                                name: second,
                            },
                            column: third,
                        }))
                    } else {
                        Some(Some(SeqOwner {
                            table: QualName {
                                schema: None,
                                name: first,
                            },
                            column: second,
                        }))
                    }
                };
            } else if allow_restart && self.eat_ident("restart")? {
                // RESTART [WITH] n, or bare RESTART (reposition to the start).
                let value = if self.eat_ident("with")?
                    || matches!(self.peeked, Tok::Num(_))
                    || self.peeked == Tok::Op("-")
                {
                    Some(self.seq_int()?)
                } else {
                    None
                };
                o.restart = Some(value);
            } else {
                break;
            }
        }
        Ok(o)
    }

    /// A sequence option value: PostgreSQL's `NumericOnly`, converted to
    /// `bigint` when the statement runs, so a bad value is an analysis error.
    pub(super) fn seq_int(&mut self) -> Result<i64, ParseError> {
        let at = self.peek_at;
        let (text, _) = self.numeric_only()?;
        match crate::sql::eval::parse_int_bounded(text, i64::MIN, i64::MAX, "bigint") {
            Ok(value) => Ok(value),
            Err(error) => {
                self.analysis_error(ParseError {
                    at,
                    message: stack_format!(super::PARSE_MESSAGE_BYTES, "{}", error.message),
                    sqlstate: if error.sqlstate == sqlstate::NUMERIC_OUT_OF_RANGE {
                        sqlstate::NUMERIC_OUT_OF_RANGE
                    } else {
                        sqlstate::INVALID_TEXT_REPRESENTATION
                    },
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                })?;
                Ok(0)
            }
        }
    }

    /// PostgreSQL's `NumericOnly`: a numeric constant with an optional sign,
    /// as text, and whether it is an integer constant (ICONST) that fits
    /// `int4`.
    pub(super) fn numeric_only(&mut self) -> Result<(&'a str, bool), ParseError> {
        let sign = match self.peeked {
            Tok::Op(sign @ ("-" | "+")) => {
                self.advance()?;
                sign
            }
            _ => "",
        };
        let Tok::Num(text) = self.peeked else {
            return Err(self.syntax_error_here());
        };
        self.advance()?;
        let integer = crate::sql::eval::parse_int_literal(text)
            .is_some_and(|value| i32::try_from(value).is_ok());
        if sign.is_empty() {
            return Ok((text, integer));
        }
        let signed = self
            .arena
            .alloc_str_display(format_args!("{sign}{text}"))
            .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
        Ok((signed, integer))
    }

    /// `CONNECTION LIMIT` of `CREATE`/`ALTER DATABASE`, checked as PostgreSQL's
    /// `defGetInt32` and connection-limit checks do when the statement runs.
    fn database_connection_limit(&mut self) -> Result<i32, ParseError> {
        let at = self.peek_at;
        let value = match self.peeked {
            Tok::Ident("default") => {
                self.advance()?;
                return Ok(-1);
            }
            Tok::Str(_) | Tok::Ident(_) | Tok::QuotedIdent(_) => {
                self.advance()?;
                None
            }
            _ => match self.numeric_only()? {
                (text, true) => crate::sql::eval::parse_int_literal(text).map(|value| value as i32),
                (_, false) => None,
            },
        };
        let error = |sqlstate, message: core::fmt::Arguments<'_>| ParseError {
            at,
            message: stack_format!(super::PARSE_MESSAGE_BYTES, "{}", message),
            sqlstate,
            cursor: None,
            hint: None,
            near: None,
            detail: None,
        };
        let failure = match value {
            None => error(
                sqlstate::SYNTAX_ERROR,
                format_args!("connection_limit requires an integer value"),
            ),
            Some(limit) if limit < -1 => error(
                sqlstate::INVALID_PARAMETER_VALUE,
                format_args!("invalid connection limit: {limit}"),
            ),
            Some(limit) => return Ok(limit),
        };
        self.analysis_error(failure)?;
        Ok(-1)
    }

    /// The tail of a `GENERATED` column clause ("generated" consumed): either
    /// `ALWAYS AS (expr) STORED` or `{ ALWAYS | BY DEFAULT } AS IDENTITY
    /// [(sequence options)]`.
    pub(super) fn generated_clause(&mut self) -> Result<crate::sql::ast::ColGen<'a>, ParseError> {
        use crate::sql::ast::{ColGen, IdentitySpec};
        let always = if self.eat_ident("always")? {
            self.expect_ident("as")?;
            if self.eat_op("(")? {
                let start = self.peek_at;
                let _ = self.expression(0)?;
                let text = self.text[start..self.peek_at].trim_end();
                self.expect_op(")")?;
                // PostgreSQL 18 makes VIRTUAL the default.
                let kind = if self.eat_ident("stored")? {
                    crate::storage::Generation::Stored
                } else {
                    let _ = self.eat_ident("virtual")?;
                    crate::storage::Generation::Virtual
                };
                return Ok(ColGen::Generated(text, kind));
            }
            true
        } else {
            self.expect_ident("by")?;
            self.expect_ident("default")?;
            self.expect_ident("as")?;
            false
        };
        self.expect_ident("identity")?;
        // Optional `(START WITH n INCREMENT BY n ...)` sequence options.
        let mut sequence_name = None;
        let mut options = crate::sql::ast::SeqOptions::EMPTY;
        if self.eat_op("(")? {
            while !self.eat_op(")")? {
                if self.eat_ident("sequence")? {
                    self.expect_ident("name")?;
                    sequence_name = Some(self.qual_name("identity sequence name")?);
                } else if self.eat_ident("start")? {
                    let _ = self.eat_ident("with")?;
                    options.start = Some(self.seq_int()?);
                } else if self.eat_ident("increment")? {
                    let _ = self.eat_ident("by")?;
                    options.increment = Some(self.seq_int()?);
                } else if self.eat_ident("minvalue")? {
                    options.min_value = crate::sql::ast::SeqBound::Value(self.seq_int()?);
                } else if self.eat_ident("maxvalue")? {
                    options.max_value = crate::sql::ast::SeqBound::Value(self.seq_int()?);
                } else if self.eat_ident("cache")? {
                    options.cache = Some(self.seq_int()?);
                } else if self.eat_ident("cycle")? {
                    options.cycle = Some(true);
                } else if self.eat_ident("no")? {
                    if self.eat_ident("minvalue")? {
                        options.min_value = crate::sql::ast::SeqBound::NoBound;
                    } else if self.eat_ident("maxvalue")? {
                        options.max_value = crate::sql::ast::SeqBound::NoBound;
                    } else {
                        self.expect_ident("cycle")?;
                        options.cycle = Some(false);
                    }
                } else {
                    return Err(self.syntax_error_here());
                }
            }
        }
        Ok(ColGen::Identity(IdentitySpec {
            always,
            sequence_name,
            options,
        }))
    }

    /// `CREATE MATERIALIZED VIEW [IF NOT EXISTS] name [(col, ...)] AS <query>
    /// [WITH [NO] DATA]` ("create materialized view" consumed). A `(` here is
    /// always a column-name list (a materialized view has no column defs).
    fn create_materialized_view(
        &mut self,
        persistence: RelationPersistence,
    ) -> Result<Stmt<'a>, ParseError> {
        let if_not_exists = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.qual_name("materialized view name")?;
        let mut columns: &'a [&'a str] = &[];
        if self.peeked == Tok::Op("(") {
            self.expect_op("(")?;
            let mut list = ArenaList::new(self.arena);
            loop {
                let column = self.col_ident("column name")?;
                self.push(&mut list, column)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
            self.expect_op(")")?;
            columns = list.as_slice();
        }
        let options = self.table_as_options()?;
        self.expect_ident("as")?;
        self.create_table_as(
            name,
            columns,
            if_not_exists,
            crate::sql::ast::CreateTableAsKind::MaterializedView,
            options,
            persistence,
        )
    }

    /// CREATE SCHEMA [IF NOT EXISTS] { name [AUTHORIZATION role] |
    /// AUTHORIZATION role } [schema_element ...] ("create schema" consumed).
    /// Schema elements are the embedded CREATE statements, run with the new
    /// schema as their creation target.
    fn create_schema(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_not_exists = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = if self.peeked == Tok::Ident("authorization") {
            None
        } else {
            Some(self.col_ident("schema name")?)
        };
        let mut authorization = None;
        let name = if self.eat_ident("authorization")? {
            let role = self.schema_authorization()?;
            authorization = Some(role);
            // PostgreSQL resolves an omitted name from the authorization role.
            match (name, role) {
                (Some(name), _) => SchemaName::Explicit(name),
                (None, _) => SchemaName::Authorization,
            }
        } else {
            let Some(n) = name else {
                return Err(self.syntax_error_here());
            };
            SchemaName::Explicit(n)
        };
        static EMPTY_SCHEMA_ELEMENT: CreateSchemaElement<'static> =
            CreateSchemaElement::Table(CreateTable {
                name: QualName {
                    schema: None,
                    name: "",
                },
                columns: &[],
                constraints: &[],
                likes: &[],
                partition: PartitionClause::None,
                membership: TableMembership::None,
                persistence: RelationPersistence::Permanent,
                on_commit: crate::sql::ast::OnCommitAction::PreserveRows,
                access_method: TableAccessMethod::Unspecified,
                tablespace: None,
                storage_options: RelationStorageOptions::DEFAULT,
                if_not_exists: false,
            });
        let mut elements: [&'a CreateSchemaElement<'a>; 16] = [&EMPTY_SCHEMA_ELEMENT; 16];
        let mut n = 0usize;
        while matches!(self.peeked, Tok::Ident("create") | Tok::Ident("grant")) {
            if n == elements.len() {
                return Err(self.limit("schema elements", elements.len()));
            }
            let element = match self.peeked {
                Tok::Ident("grant") => match self.grant_statement()? {
                    Stmt::GrantPrivileges {
                        privileges,
                        target,
                        grantees,
                        grant_option,
                        grantor,
                    } => CreateSchemaElement::Grant {
                        privileges,
                        target,
                        grantees,
                        grant_option,
                        grantor,
                    },
                    _ => {
                        return Err(
                            self.err_here("CREATE SCHEMA permits only privilege GRANT clauses")
                        );
                    }
                },
                Tok::Ident("create") => match self.create()? {
                    Stmt::CreateTable(table) => CreateSchemaElement::Table(table),
                    Stmt::CreateView {
                        name,
                        persistence,
                        columns,
                        or_replace,
                        security,
                        security_barrier,
                        check_option,
                        option_order,
                        sql,
                    } => CreateSchemaElement::View {
                        name,
                        persistence,
                        columns,
                        or_replace,
                        security,
                        security_barrier,
                        check_option,
                        option_order,
                        sql,
                    },
                    Stmt::CreateIndex {
                        name,
                        table,
                        build,
                        scope,
                        if_not_exists,
                        method,
                        columns,
                        include_columns,
                        nulls_not_distinct,
                        predicate,
                        predicate_text,
                        options,
                        tablespace,
                        unique,
                    } => CreateSchemaElement::Index {
                        name,
                        table,
                        build,
                        scope,
                        if_not_exists,
                        method,
                        columns,
                        include_columns,
                        nulls_not_distinct,
                        predicate,
                        predicate_text,
                        options,
                        tablespace,
                        unique,
                    },
                    Stmt::CreateSequence {
                        name,
                        if_not_exists,
                        options,
                        persistence: _,
                    } => CreateSchemaElement::Sequence {
                        name,
                        if_not_exists,
                        options,
                    },
                    Stmt::CreateTrigger(trigger) => CreateSchemaElement::Trigger(trigger),
                    _ => {
                        return Err(self.err_here(
                        "CREATE SCHEMA elements may be CREATE TABLE, VIEW, INDEX, SEQUENCE, TRIGGER, or GRANT",
                    ));
                    }
                },
                _ => unreachable!("CREATE SCHEMA loop admits only CREATE or GRANT"),
            };
            elements[n] = self
                .arena
                .alloc(element)
                .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
            n += 1;
        }
        if if_not_exists && n != 0 {
            return Err(ParseError {
                at: self.peek_at,
                message: stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "CREATE SCHEMA IF NOT EXISTS cannot include schema elements"
                ),
                sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            });
        }
        Ok(Stmt::CreateSchema {
            name,
            authorization,
            if_not_exists,
            elements: self.arena_slice(&elements[..n])?,
        })
    }

    fn schema_authorization(&mut self) -> Result<SchemaAuthorization<'a>, ParseError> {
        if self.eat_ident("current_role")? {
            Ok(SchemaAuthorization::CurrentRole)
        } else if self.eat_ident("current_user")? {
            Ok(SchemaAuthorization::CurrentUser)
        } else if self.eat_ident("session_user")? {
            Ok(SchemaAuthorization::SessionUser)
        } else {
            Ok(SchemaAuthorization::Name(self.col_ident("role name")?))
        }
    }

    /// CREATE INDEX after the INDEX keyword. Syntax defaults become explicit
    /// typed fields before execution sees the statement.
    fn create_index(&mut self, unique: bool) -> Result<Stmt<'a>, ParseError> {
        let build = if self.eat_ident("concurrently")? {
            IndexBuildMode::Concurrent
        } else {
            IndexBuildMode::Blocking
        };
        let if_not_exists = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = if self.peeked == Tok::Ident("on") {
            if if_not_exists {
                return Err(self.err_here("IF NOT EXISTS requires an index name"));
            }
            None
        } else {
            Some(self.col_ident("index name")?)
        };
        self.expect_ident("on")?;
        let scope = if self.eat_ident("only")? {
            IndexTargetScope::Only
        } else {
            IndexTargetScope::Recurse
        };
        let table = self.qual_name("table name")?;
        let method = if self.eat_ident("using")? {
            self.index_access_method()?
        } else {
            IndexAccessMethod::Btree
        };
        self.expect_op("(")?;
        let mut columns = ArenaList::new(self.arena);
        loop {
            let start = self.peek_at;
            let mut expression = self.expression(0)?;
            let mut source = self.text[start..self.peek_at].trim_end();
            let mut expression_collation = None;
            while let Expr::Collate {
                operand, collation, ..
            } = expression
            {
                expression_collation.get_or_insert(*collation);
                expression = operand;
                source = self.index_collation_operand_source(source)?;
            }
            let expression_text = index_expression_source(expression, source);
            let column = match expression {
                Expr::Column {
                    qualifier: None,
                    name,
                } => Some(*name),
                _ => None,
            };
            let collation = if self.eat_ident("collate")? {
                Some(self.collation_name()?)
            } else {
                expression_collation
            };
            let operator_class = match self.peeked {
                Tok::Ident(word)
                    if !word.eq_ignore_ascii_case("asc")
                        && !word.eq_ignore_ascii_case("desc")
                        && !word.eq_ignore_ascii_case("nulls") =>
                {
                    Some(self.qual_name("operator class")?)
                }
                _ => None,
            };
            let operator_class_options = if operator_class.is_some() && self.eat_op("(")? {
                let options = self.index_operator_class_options()?;
                self.expect_op(")")?;
                options
            } else {
                crate::sql::ast::IndexOperatorClassOptions::DEFAULT
            };
            let (descending, ordering_specified) = if self.eat_ident("asc")? {
                (false, true)
            } else if self.eat_ident("desc")? {
                (true, true)
            } else {
                (false, false)
            };
            let nulls_order_specified = self.eat_ident("nulls")?;
            let nulls_first = if nulls_order_specified {
                if self.eat_ident("first")? {
                    true
                } else {
                    self.expect_ident("last")?;
                    false
                }
            } else {
                descending
            };
            self.push(
                &mut columns,
                crate::sql::ast::IndexColumn {
                    column,
                    expression,
                    expression_text,
                    collation,
                    operator_class,
                    operator_class_options,
                    descending,
                    ordering_specified,
                    nulls_first,
                    nulls_order_specified,
                },
            )?;
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        let columns = columns.as_slice();
        let include_columns = if self.eat_ident("include")? {
            self.expect_op("(")?;
            let mut names = ArenaList::new(self.arena);
            loop {
                let name = self.col_ident("included column name")?;
                self.push(&mut names, name)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
            self.expect_op(")")?;
            names.as_slice()
        } else {
            &[]
        };
        let nulls_not_distinct = self.unique_nulls_not_distinct()?;
        let options = if self.eat_ident("with")? {
            self.expect_op("(")?;
            let options = self.index_storage_options()?;
            self.expect_op(")")?;
            options
        } else {
            IndexStorageOptions::DEFAULT
        };
        let tablespace = if self.eat_ident("tablespace")? {
            Some(self.any_ident("tablespace name")?)
        } else {
            None
        };
        let (predicate, predicate_text) = if self.eat_ident("where")? {
            let start = self.peek_at;
            let predicate = self.expression(0)?;
            (
                Some(predicate),
                Some(self.text[start..self.peek_at].trim_end()),
            )
        } else {
            (None, None)
        };
        Ok(Stmt::CreateIndex {
            name,
            table,
            build,
            scope,
            if_not_exists,
            method,
            columns,
            include_columns,
            nulls_not_distinct,
            predicate,
            predicate_text,
            options,
            tablespace,
            unique,
        })
    }

    fn index_operator_class_options(
        &mut self,
    ) -> Result<crate::sql::ast::IndexOperatorClassOptions<'a>, ParseError> {
        let mut options = crate::sql::ast::IndexOperatorClassOptions::DEFAULT;
        if self.peeked == Tok::Op(")") {
            return Err(self.syntax_error_here());
        }
        loop {
            let option = self.any_ident("operator class parameter")?;
            let _ = self.eat_op("=")?;
            if option.eq_ignore_ascii_case("values_per_range") {
                if options.values_per_range.is_some() {
                    return Err(
                        self.err_here("parameter \"values_per_range\" specified more than once")
                    );
                }
                let raw = match self.peeked {
                    Tok::Num(raw) | Tok::Str(raw) => raw,
                    _ => return Err(self.syntax_error_here()),
                };
                let value = raw
                    .parse::<u16>()
                    .ok()
                    .filter(|value| (8..=256).contains(value));
                self.advance()?;
                options.values_per_range = Some(value.ok_or_else(|| ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "value {} out of bounds for option \"values_per_range\"",
                        raw
                    ),
                    sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: Some("Valid values are between \"8\" and \"256\"."),
                })?);
            } else if option.eq_ignore_ascii_case("n_distinct_per_range") {
                if options.n_distinct_per_range.is_some() {
                    return Err(self
                        .err_here("parameter \"n_distinct_per_range\" specified more than once"));
                }
                let value = if let Tok::Str(raw) = self.peeked {
                    let value = raw.parse::<i64>().map_err(|_| {
                        self.err_here("invalid value for integer option \"n_distinct_per_range\"")
                    })?;
                    self.advance()?;
                    value
                } else {
                    self.seq_int()?
                };
                options.n_distinct_per_range = Some(
                    i32::try_from(value)
                        .ok()
                        .filter(|value| *value >= -1)
                        .ok_or_else(|| ParseError {
                            at: self.peek_at,
                            message: stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "value {} out of bounds for option \"n_distinct_per_range\"",
                                value
                            ),
                            sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                            cursor: None,
                            hint: None,
                            near: None,
                            detail: Some(
                                "Valid values are between \"-1.000000\" and \"2147483647.000000\".",
                            ),
                        })?,
                );
            } else if option.eq_ignore_ascii_case("false_positive_rate") {
                if options.false_positive_rate.is_some() {
                    return Err(
                        self.err_here("parameter \"false_positive_rate\" specified more than once")
                    );
                }
                let raw = match self.peeked {
                    Tok::Num(raw) | Tok::Str(raw) => raw,
                    _ => {
                        return Err(self.err_here(
                            "invalid value for floating point option \"false_positive_rate\"",
                        ));
                    }
                };
                let value = raw
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite() && (0.000_1..=0.25).contains(value));
                self.advance()?;
                if value.is_none() {
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "value {} out of bounds for option \"false_positive_rate\"",
                            raw
                        ),
                        sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: Some("Valid values are between \"0.000100\" and \"0.250000\"."),
                    });
                }
                options.false_positive_rate = Some(raw);
            } else if option.eq_ignore_ascii_case("siglen") {
                if options.siglen.is_some() {
                    return Err(self.err_here("parameter \"siglen\" specified more than once"));
                }
                let raw = match self.peeked {
                    Tok::Num(raw) | Tok::Str(raw) => raw,
                    _ => return Err(self.syntax_error_here()),
                };
                let value = raw
                    .parse::<u16>()
                    .ok()
                    .filter(|value| (1..=2024).contains(value));
                self.advance()?;
                options.siglen = Some(value.ok_or_else(|| ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "value {} out of bounds for option \"siglen\"",
                        raw
                    ),
                    sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: Some("Valid values are between \"1\" and \"2024\"."),
                })?);
            } else {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "unrecognized parameter \"{}\"",
                        option
                    ),
                    sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            }
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok(options)
    }

    fn index_storage_options(&mut self) -> Result<IndexStorageOptions, ParseError> {
        let mut options = IndexStorageOptions::DEFAULT;
        if self.peeked == Tok::Op(")") {
            return Ok(options);
        }
        loop {
            let option = self.any_ident("index storage parameter")?;
            let _ = self.eat_op("=")?;
            if option.eq_ignore_ascii_case("fillfactor") {
                if options.fillfactor.is_some() {
                    return Err(self.err_here("parameter \"fillfactor\" specified more than once"));
                }
                let value = self.integer_reloption("fillfactor", 10, 100)?;
                options.fillfactor = Some(value as u8);
            } else if option.eq_ignore_ascii_case("deduplicate_items") {
                if options.deduplicate_items.is_some() {
                    return Err(
                        self.err_here("parameter \"deduplicate_items\" specified more than once")
                    );
                }
                options.deduplicate_items = Some(self.index_storage_boolean()?);
            } else if option.eq_ignore_ascii_case("pages_per_range") {
                if options.pages_per_range.is_some() {
                    return Err(
                        self.err_here("parameter \"pages_per_range\" specified more than once")
                    );
                }
                let value = self.integer_reloption("pages_per_range", 1, 131_072)?;
                options.pages_per_range = Some(value as u32);
            } else if option.eq_ignore_ascii_case("autosummarize") {
                if options.autosummarize.is_some() {
                    return Err(
                        self.err_here("parameter \"autosummarize\" specified more than once")
                    );
                }
                options.autosummarize = Some(self.index_storage_boolean()?);
            } else if option.eq_ignore_ascii_case("buffering") {
                if options.buffering.is_some() {
                    return Err(self.err_here("parameter \"buffering\" specified more than once"));
                }
                let raw = match self.peeked {
                    Tok::Ident(raw) | Tok::Str(raw) => raw,
                    _ => return Err(self.err_here("invalid value for enum option \"buffering\"")),
                };
                options.buffering = Some(if raw.eq_ignore_ascii_case("auto") {
                    crate::sql::ast::GistBuffering::Auto
                } else if raw.eq_ignore_ascii_case("on") {
                    crate::sql::ast::GistBuffering::On
                } else if raw.eq_ignore_ascii_case("off") {
                    crate::sql::ast::GistBuffering::Off
                } else {
                    return Err(ParseError {
                        at: self.peek_at,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "invalid value for enum option \"buffering\": {}",
                            raw
                        ),
                        sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: None,
                    });
                });
                self.advance()?;
            } else if option.eq_ignore_ascii_case("fastupdate") {
                if options.fastupdate.is_some() {
                    return Err(self.err_here("parameter \"fastupdate\" specified more than once"));
                }
                options.fastupdate = Some(self.index_storage_boolean()?);
            } else if option.eq_ignore_ascii_case("gin_pending_list_limit") {
                if options.gin_pending_list_limit.is_some() {
                    return Err(self.err_here(
                        "parameter \"gin_pending_list_limit\" specified more than once",
                    ));
                }
                let value = self.integer_reloption("gin_pending_list_limit", 64, i32::MAX)?;
                options.gin_pending_list_limit = Some(value as u32);
            } else {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "unrecognized parameter \"{}\"",
                        option
                    ),
                    sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            }
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok(options)
    }

    fn index_storage_boolean(&mut self) -> Result<bool, ParseError> {
        let raw = match self.peeked {
            Tok::Ident(raw) | Tok::Str(raw) | Tok::Num(raw) => raw,
            _ => return Err(self.err_here("parameter requires a boolean value")),
        };
        let value = if ["1", "t", "tr", "tru", "true", "y", "ye", "yes", "on"]
            .iter()
            .any(|candidate| raw.eq_ignore_ascii_case(candidate))
        {
            true
        } else if [
            "0", "f", "fa", "fal", "fals", "false", "n", "no", "of", "off",
        ]
        .iter()
        .any(|candidate| raw.eq_ignore_ascii_case(candidate))
        {
            false
        } else {
            return Err(self.err_here("parameter requires a boolean value"));
        };
        self.advance()?;
        Ok(value)
    }

    fn index_storage_option_names(&mut self) -> Result<IndexStorageOptionNames, ParseError> {
        let mut names = IndexStorageOptionNames::EMPTY;
        loop {
            let option = self.any_ident("index storage parameter")?;
            let flag = if option.eq_ignore_ascii_case("fillfactor") {
                &mut names.fillfactor
            } else if option.eq_ignore_ascii_case("deduplicate_items") {
                &mut names.deduplicate_items
            } else if option.eq_ignore_ascii_case("pages_per_range") {
                &mut names.pages_per_range
            } else if option.eq_ignore_ascii_case("autosummarize") {
                &mut names.autosummarize
            } else if option.eq_ignore_ascii_case("buffering") {
                &mut names.buffering
            } else if option.eq_ignore_ascii_case("fastupdate") {
                &mut names.fastupdate
            } else if option.eq_ignore_ascii_case("gin_pending_list_limit") {
                &mut names.gin_pending_list_limit
            } else {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "unrecognized parameter \"{}\"",
                        option
                    ),
                    sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            };
            if core::mem::replace(flag, true) {
                return Err(self.err_here("index storage parameter specified more than once"));
            }
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok(names)
    }

    /// An integer storage parameter value, checked as PostgreSQL's
    /// `parse_one_reloption` checks it: `parse_int` (decimal, octal, hex or a
    /// rounded fraction), then the option's bounds.
    pub(super) fn integer_reloption(
        &mut self,
        name: &str,
        minimum: i32,
        maximum: i32,
    ) -> Result<i32, ParseError> {
        let text = self.reloption_value()?;
        let error = |message: core::fmt::Arguments<'_>, detail| ParseError {
            at: self.peek_at,
            message: stack_format!(super::PARSE_MESSAGE_BYTES, "{}", message),
            sqlstate: sqlstate::INVALID_PARAMETER_VALUE,
            cursor: None,
            hint: None,
            near: None,
            detail,
        };
        let Some(value) = crate::storage::reloptions::parse_int_option(text) else {
            return Err(error(
                format_args!("invalid value for integer option \"{name}\": {text}"),
                None,
            ));
        };
        if !(minimum..=maximum).contains(&value) {
            let detail = match name {
                "fillfactor" => "Valid values are between \"10\" and \"100\".",
                "pages_per_range" => "Valid values are between \"1\" and \"131072\".",
                _ => "Valid values are between \"64\" and \"2147483647\".",
            };
            return Err(error(
                format_args!("value {text} out of bounds for option \"{name}\""),
                Some(detail),
            ));
        }
        Ok(value)
    }

    /// PostgreSQL's `def_arg` for a storage parameter, as the text
    /// `defGetString` gives it: an integer constant that fits `int4`
    /// normalized (`070` is `70`), a signed one negated, any other number as
    /// written, a string's contents, and a name as folded.
    pub(super) fn reloption_value(&mut self) -> Result<&'a str, ParseError> {
        let sign = match self.peeked {
            Tok::Op(sign @ ("-" | "+")) if matches!(self.lookahead(1)?, Tok::Num(_)) => {
                self.advance()?;
                Some(sign)
            }
            _ => None,
        };
        let text = match self.peeked {
            Tok::Num(text) => {
                self.advance()?;
                let integral = super::is_base_prefixed(text) || !text.contains(['.', 'e', 'E']);
                let constant = integral
                    .then(|| crate::sql::eval::parse_int_literal(text))
                    .flatten()
                    .and_then(|value| i32::try_from(value).ok());
                let written = match (constant, sign) {
                    (Some(value), Some("-")) => self
                        .arena
                        .alloc_str_display(format_args!("{}", -i64::from(value))),
                    (Some(value), _) => self.arena.alloc_str_display(format_args!("{value}")),
                    (None, Some("-")) => self.arena.alloc_str_display(format_args!("-{text}")),
                    (None, _) => Ok(text),
                };
                return written.map_err(|_| self.arena_full("statement too large for SQL arena"));
            }
            Tok::Str(text) | Tok::QuotedIdent(text) => text,
            Tok::Ident(first) => {
                self.advance()?;
                // A qualified name is a type name, written with its dots.
                if self.peeked != Tok::Op(".") {
                    return Ok(keyword_type_name(first).unwrap_or(first));
                }
                let mut name =
                    crate::util::StackStr::<{ super::PARSE_MESSAGE_BYTES }>::from_str(first);
                while self.eat_op(".")? {
                    let part = self.any_ident("type name")?;
                    let _ = core::fmt::Write::write_fmt(&mut name, format_args!(".{part}"));
                }
                return self
                    .arena
                    .alloc_str(name.as_str())
                    .map_err(|_| self.arena_full("statement too large for SQL arena"));
            }
            Tok::Op(operator) if !matches!(operator, "," | ")" | "(" | ".") => operator,
            _ => return Err(self.syntax_error_here()),
        };
        self.advance()?;
        Ok(text)
    }

    /// A `WITH (...)`, `SET (...)` or `RESET (...)` list of storage
    /// parameters, before its `)`: `[namespace.]name [= value]`, checked when
    /// the statement runs.
    pub(super) fn written_reloptions(&mut self) -> Result<RelationStorageOptions<'a>, ParseError> {
        let mut written = crate::mem::arena::ArenaList::new(self.arena);
        loop {
            let first = self.any_ident("storage parameter")?;
            let (namespace, name) = if self.eat_op(".")? {
                (Some(first), self.any_ident("storage parameter")?)
            } else {
                (None, first)
            };
            let value = if self.eat_op("=")? {
                Some(self.reloption_value()?)
            } else {
                None
            };
            written
                .push(crate::sql::ast::WrittenReloption {
                    namespace,
                    name,
                    value,
                })
                .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok(RelationStorageOptions {
            written: written.as_slice(),
        })
    }

    /// CREATE VIEW name AS <select> ("create [or replace] view" consumed).
    fn create_view(
        &mut self,
        or_replace: bool,
        persistence: RelationPersistence,
    ) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("view name")?;
        let columns = if self.peeked == Tok::Op("(") {
            let mut names = [""; crate::storage::MAX_COLUMNS];
            self.expect_op("(")?;
            let mut count = 0;
            loop {
                if count == names.len() {
                    return Err(self.limit("view column list", names.len()));
                }
                names[count] = self.col_ident("view column name")?;
                count += 1;
                if !self.eat_op(",")? {
                    break;
                }
            }
            self.expect_op(")")?;
            self.arena_slice(&names[..count])?
        } else {
            &[]
        };
        let mut security = ViewSecurity::Definer;
        let mut security_barrier = ViewSecurityBarrier::Default;
        let mut check_option = None;
        let mut option_order = crate::storage::ViewOptionOrder::EMPTY;
        if self.eat_ident("with")? {
            self.expect_op("(")?;
            for option in self.view_options()? {
                option_order = option_order.with_last(option.name(), option.spelling);
                match option.value {
                    crate::sql::ast::ViewOptionValue::SecurityInvoker(enabled) => {
                        security = if enabled {
                            ViewSecurity::Invoker
                        } else {
                            ViewSecurity::Definer
                        };
                    }
                    crate::sql::ast::ViewOptionValue::CheckOption(option) => {
                        check_option = Some(option);
                    }
                    crate::sql::ast::ViewOptionValue::SecurityBarrier(enabled) => {
                        security_barrier = ViewSecurityBarrier::from_enabled(enabled);
                    }
                }
            }
        }
        self.expect_ident("as")?;
        // Capture the raw SELECT text (re-parsed at query time).
        let start = self.peek_at;
        // Validate the body parses now, so a bad view errors at CREATE time.
        let _ = self.query_select()?;
        let end = self.peek_at;
        let sql = self.text[start..end].trim();
        if self.eat_ident("with")? {
            let at = self.peek_at;
            let option = if self.eat_ident("local")? {
                crate::sql::ast::ViewCheckOption::Local
            } else {
                let _ = self.eat_ident("cascaded")?;
                crate::sql::ast::ViewCheckOption::Cascaded
            };
            // PostgreSQL lists the clause as `check_option=local` or
            // `check_option=cascaded`.
            let spelling = crate::storage::ReloptionSpelling::new(match option {
                crate::sql::ast::ViewCheckOption::Local => "local",
                crate::sql::ast::ViewCheckOption::Cascaded => "cascaded",
            })
            .expect("check option values are spellings");
            self.expect_ident("check")?;
            self.expect_ident("option")?;
            if check_option.replace(option).is_some() {
                return Err(Self::duplicate_reloption(at, "check_option"));
            }
            option_order =
                option_order.with_last(crate::sql::ast::ViewOptionName::CheckOption, spelling);
        }
        Ok(Stmt::CreateView {
            name,
            persistence,
            columns,
            or_replace,
            security,
            security_barrier,
            check_option,
            option_order,
            sql,
        })
    }

    fn create_rule(&mut self, or_replace: bool) -> Result<Stmt<'a>, ParseError> {
        let name = self.col_ident("rule name")?;
        self.expect_ident("as")?;
        self.expect_ident("on")?;
        let event = if self.eat_ident("select")? {
            RuleEvent::Select
        } else if self.eat_ident("insert")? {
            RuleEvent::Insert
        } else if self.eat_ident("update")? {
            RuleEvent::Update
        } else if self.eat_ident("delete")? {
            RuleEvent::Delete
        } else {
            return Err(self.syntax_error_here());
        };
        self.expect_ident("to")?;
        let table = self.qual_name("rule relation")?;
        let (condition, condition_sql) = if self.eat_ident("where")? {
            let start = self.peek_at;
            let condition = self.expression(0)?;
            let source = self.text[start..self.peek_at].trim();
            (Some(condition), Some(source))
        } else {
            (None, None)
        };
        self.expect_ident("do")?;
        let mode = if self.eat_ident("also")? {
            RuleMode::Also
        } else if self.eat_ident("instead")? {
            RuleMode::Instead
        } else {
            RuleMode::Also
        };
        let mut actions = ArenaList::new(self.arena);
        if !self.eat_ident("nothing")? {
            let parenthesized = self.eat_op("(")?;
            loop {
                let start = self.peek_at;
                let statement = self.statement()?;
                if !rule_action_statement(&statement) {
                    return Err(ParseError {
                        at: start,
                        message: stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "rules cannot contain {} commands",
                            rule_action_name(&statement)
                        ),
                        sqlstate: sqlstate::INVALID_OBJECT_DEFINITION,
                        cursor: None,
                        hint: None,
                        near: None,
                        detail: None,
                    });
                }
                let source = self.text[start..self.peek_at].trim();
                let statement = self
                    .arena
                    .alloc(statement)
                    .map(|statement| &*statement)
                    .map_err(|_| self.err_here("rule action is too large"))?;
                self.push(
                    &mut actions,
                    RuleAction {
                        statement,
                        sql: source,
                    },
                )?;
                if !parenthesized {
                    break;
                }
                if self.eat_op(")")? {
                    break;
                }
                self.expect_op(";")?;
                if self.eat_op(")")? {
                    break;
                }
            }
        }
        Ok(Stmt::CreateRule(CreateRule {
            name,
            or_replace,
            event,
            table,
            condition,
            condition_sql,
            mode,
            actions: actions.as_slice(),
        }))
    }

    fn create_publication(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.any_ident("publication name")?;
        let (all_tables, tables, schemas) = if self.eat_ident("for")? {
            if self.eat_ident("all")? {
                self.expect_ident("tables")?;
                (true, &[][..], &[][..])
            } else {
                let (tables, schemas) = self.publication_targets(true)?;
                (false, tables, schemas)
            }
        } else {
            // PostgreSQL permits an empty publication so tables can be added
            // transactionally later with ALTER PUBLICATION.
            (false, &[][..], &[][..])
        };
        let mut publish = None;
        let mut publish_via_partition_root = None;
        let mut publish_generated_columns = None;
        if self.eat_ident("with")? {
            self.expect_op("(")?;
            loop {
                let option_at = self.peek_at;
                if self.eat_ident("publish")? {
                    if publish.is_some() {
                        return Err(self.redundant_option(option_at));
                    }
                    self.expect_op("=")?;
                    let value = self.str_literal("publication publish option")?;
                    publish = Some(self.publication_operations(value)?);
                } else if self.eat_ident("publish_via_partition_root")? {
                    if publish_via_partition_root.is_some() {
                        return Err(self.redundant_option(option_at));
                    }
                    publish_via_partition_root =
                        Some(self.subscription_bool_option("publish_via_partition_root")?);
                } else {
                    self.expect_ident("publish_generated_columns")?;
                    if publish_generated_columns.is_some() {
                        return Err(self.redundant_option(option_at));
                    }
                    publish_generated_columns = Some(
                        match self.subscription_option_value(
                            "publish_generated_columns must be none or stored",
                        )? {
                            value if value.eq_ignore_ascii_case("none") => {
                                crate::sql::ast::PublishGeneratedColumns::None
                            }
                            value if value.eq_ignore_ascii_case("stored") => {
                                crate::sql::ast::PublishGeneratedColumns::Stored
                            }
                            _ => {
                                return Err(self
                                    .err_here("publish_generated_columns must be none or stored"));
                            }
                        },
                    );
                }
                if !self.eat_op(",")? {
                    break;
                }
            }
            self.expect_op(")")?;
        }
        let publish = match publish {
            Some(value) => value,
            None => PublicationOperations::ALL,
        };
        let publish_via_partition_root = publish_via_partition_root.unwrap_or_default();
        let publish_generated_columns =
            publish_generated_columns.unwrap_or(crate::sql::ast::PublishGeneratedColumns::None);
        Ok(Stmt::CreatePublication {
            name,
            all_tables,
            tables,
            schemas,
            publish,
            publish_via_partition_root,
            publish_generated_columns,
        })
    }

    fn create_subscription(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.any_ident("subscription name")?;
        self.expect_ident("connection")?;
        let connection = self.str_literal("subscription connection string")?;
        self.expect_ident("publication")?;
        let mut names = ArenaList::new(self.arena);
        loop {
            let publication = self.any_ident("publication name")?;
            self.push(&mut names, publication)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        let mut connect = true;
        let mut enabled = true;
        let mut create_slot = true;
        let mut copy_data = true;
        let mut slot_name = Some(SubscriptionSlotName::Default);
        let mut behavior = SubscriptionBehavior::POSTGRESQL_18_DEFAULT;
        if self.eat_ident("with")? {
            self.expect_op("(")?;
            let mut seen_connect = false;
            let mut seen_enabled = false;
            let mut seen_create_slot = false;
            let mut seen_copy_data = false;
            let mut seen_slot_name = false;
            let mut seen_binary = false;
            let mut seen_streaming = false;
            let mut seen_synchronous_commit = false;
            let mut seen_two_phase = false;
            let mut seen_disable_on_error = false;
            let mut seen_password_required = false;
            let mut seen_run_as_owner = false;
            let mut seen_origin = false;
            let mut seen_failover = false;
            loop {
                let key = self.any_ident("subscription option")?;
                if key.eq_ignore_ascii_case("connect") {
                    let value = self.subscription_bool_option(key)?;
                    if core::mem::replace(&mut seen_connect, true) {
                        return Err(self.err_here("duplicate subscription option connect"));
                    }
                    connect = value;
                } else if key.eq_ignore_ascii_case("enabled") {
                    let value = self.subscription_bool_option(key)?;
                    if core::mem::replace(&mut seen_enabled, true) {
                        return Err(self.err_here("duplicate subscription option enabled"));
                    }
                    enabled = value;
                } else if key.eq_ignore_ascii_case("create_slot") {
                    let value = self.subscription_bool_option(key)?;
                    if core::mem::replace(&mut seen_create_slot, true) {
                        return Err(self.err_here("duplicate subscription option create_slot"));
                    }
                    create_slot = value;
                } else if key.eq_ignore_ascii_case("copy_data") {
                    let value = self.subscription_bool_option(key)?;
                    if core::mem::replace(&mut seen_copy_data, true) {
                        return Err(self.err_here("duplicate subscription option copy_data"));
                    }
                    copy_data = value;
                } else if key.eq_ignore_ascii_case("slot_name") {
                    if core::mem::replace(&mut seen_slot_name, true) {
                        return Err(self.err_here("duplicate subscription option slot_name"));
                    }
                    self.expect_op("=")?;
                    slot_name = if self.eat_ident("none")? {
                        None
                    } else if let Tok::Str(value) = self.peeked {
                        self.advance()?;
                        Some(SubscriptionSlotName::Named(value))
                    } else {
                        Some(SubscriptionSlotName::Named(
                            self.any_ident("subscription slot name")?,
                        ))
                    };
                } else if key.eq_ignore_ascii_case("binary") {
                    if core::mem::replace(&mut seen_binary, true) {
                        return Err(self.err_here("duplicate subscription option binary"));
                    }
                    behavior.binary = self.subscription_bool_option(key)?;
                } else if key.eq_ignore_ascii_case("streaming") {
                    if core::mem::replace(&mut seen_streaming, true) {
                        return Err(self.err_here("duplicate subscription option streaming"));
                    }
                    behavior.streaming = self.subscription_streaming()?;
                } else if key.eq_ignore_ascii_case("synchronous_commit") {
                    if core::mem::replace(&mut seen_synchronous_commit, true) {
                        return Err(
                            self.err_here("duplicate subscription option synchronous_commit")
                        );
                    }
                    behavior.synchronous_commit = self.subscription_synchronous_commit()?;
                } else if key.eq_ignore_ascii_case("two_phase") {
                    if core::mem::replace(&mut seen_two_phase, true) {
                        return Err(self.err_here("duplicate subscription option two_phase"));
                    }
                    behavior.two_phase = self.subscription_bool_option(key)?;
                } else if key.eq_ignore_ascii_case("disable_on_error") {
                    if core::mem::replace(&mut seen_disable_on_error, true) {
                        return Err(self.err_here("duplicate subscription option disable_on_error"));
                    }
                    behavior.disable_on_error = self.subscription_bool_option(key)?;
                } else if key.eq_ignore_ascii_case("password_required") {
                    if core::mem::replace(&mut seen_password_required, true) {
                        return Err(
                            self.err_here("duplicate subscription option password_required")
                        );
                    }
                    behavior.password_required = self.subscription_bool_option(key)?;
                } else if key.eq_ignore_ascii_case("run_as_owner") {
                    if core::mem::replace(&mut seen_run_as_owner, true) {
                        return Err(self.err_here("duplicate subscription option run_as_owner"));
                    }
                    behavior.run_as_owner = self.subscription_bool_option(key)?;
                } else if key.eq_ignore_ascii_case("origin") {
                    if core::mem::replace(&mut seen_origin, true) {
                        return Err(self.err_here("duplicate subscription option origin"));
                    }
                    behavior.origin = self.subscription_origin()?;
                } else if key.eq_ignore_ascii_case("failover") {
                    if core::mem::replace(&mut seen_failover, true) {
                        return Err(self.err_here("duplicate subscription option failover"));
                    }
                    behavior.failover = self.subscription_bool_option(key)?;
                } else {
                    return Err(self.err_here("unrecognized subscription option"));
                }
                if self.eat_op(")")? {
                    break;
                }
                self.expect_op(",")?;
            }
            if !connect {
                if (seen_enabled && enabled)
                    || (seen_create_slot && create_slot)
                    || (seen_copy_data && copy_data)
                {
                    return Err(self.err_here(
                        "connect = false requires enabled, create_slot, and copy_data to be false",
                    ));
                }
                enabled = false;
                create_slot = false;
                copy_data = false;
            }
        }
        if slot_name.is_none() && (enabled || create_slot) {
            return Err(
                self.err_here("slot_name = NONE requires enabled and create_slot to be false")
            );
        }
        let slot = match (slot_name, create_slot) {
            (Some(name), true) => SubscriptionSlotPlan::Managed(name),
            (Some(name), false) => SubscriptionSlotPlan::External(name),
            (None, false) => SubscriptionSlotPlan::Absent,
            (None, true) => unreachable!("slot_name NONE was rejected with create_slot"),
        };
        let options = SubscriptionOptions {
            connect: if connect {
                SubscriptionConnect::Now
            } else {
                SubscriptionConnect::Deferred
            },
            enabled,
            copy_data,
            slot,
            behavior,
        };
        Ok(Stmt::CreateSubscription {
            name,
            connection,
            publications: names.as_slice(),
            options,
        })
    }

    pub(super) fn subscription_bool_option(&mut self, option: &str) -> Result<bool, ParseError> {
        if !self.eat_op("=")? {
            return Ok(true);
        }
        self.subscription_bool(option)
    }

    fn subscription_bool(&mut self, _option: &str) -> Result<bool, ParseError> {
        let value = match self.peeked {
            Tok::Ident("true" | "on") | Tok::Str("true" | "on" | "1") => true,
            Tok::Ident("false" | "off") | Tok::Str("false" | "off" | "0") => false,
            _ => return Err(self.err_here("option requires a boolean value")),
        };
        self.advance()?;
        Ok(value)
    }

    pub(super) fn subscription_option_value(
        &mut self,
        expected: &'static str,
    ) -> Result<&'a str, ParseError> {
        self.expect_op("=")?;
        let value = match self.peeked {
            Tok::Ident(value) | Tok::Str(value) => value,
            _ => return Err(self.err_here(expected)),
        };
        self.advance()?;
        Ok(value)
    }

    pub(super) fn subscription_streaming(&mut self) -> Result<SubscriptionStreaming, ParseError> {
        let value = self.subscription_option_value("streaming requires off, on, or parallel")?;
        if value.eq_ignore_ascii_case("off") || value == "false" || value == "0" {
            Ok(SubscriptionStreaming::Off)
        } else if value.eq_ignore_ascii_case("on") || value == "true" || value == "1" {
            Ok(SubscriptionStreaming::On)
        } else if value.eq_ignore_ascii_case("parallel") {
            Ok(SubscriptionStreaming::Parallel)
        } else {
            Err(self.err_here("streaming requires off, on, or parallel"))
        }
    }

    pub(super) fn subscription_synchronous_commit(
        &mut self,
    ) -> Result<SubscriptionSynchronousCommit, ParseError> {
        let value = self.subscription_option_value("invalid synchronous_commit value")?;
        if value.eq_ignore_ascii_case("off") {
            Ok(SubscriptionSynchronousCommit::Off)
        } else if value.eq_ignore_ascii_case("local") {
            Ok(SubscriptionSynchronousCommit::Local)
        } else if value.eq_ignore_ascii_case("remote_write") {
            Ok(SubscriptionSynchronousCommit::RemoteWrite)
        } else if value.eq_ignore_ascii_case("on") {
            Ok(SubscriptionSynchronousCommit::On)
        } else if value.eq_ignore_ascii_case("remote_apply") {
            Ok(SubscriptionSynchronousCommit::RemoteApply)
        } else {
            Err(self.err_here("invalid synchronous_commit value"))
        }
    }

    pub(super) fn subscription_origin(&mut self) -> Result<SubscriptionOrigin, ParseError> {
        let value = self.subscription_option_value("origin requires none or any")?;
        if value.eq_ignore_ascii_case("none") {
            Ok(SubscriptionOrigin::None)
        } else if value.eq_ignore_ascii_case("any") {
            Ok(SubscriptionOrigin::Any)
        } else {
            Err(self.err_here("origin requires none or any"))
        }
    }

    /// `ALTER PUBLICATION name { SET (publish = ...) | { ADD | SET | DROP }
    /// TABLE table [, ...] }`.  The AST retains the operation distinction so
    /// execution cannot accidentally turn ADD or DROP into replacement.
    pub(super) fn alter_publication(&mut self) -> Result<Stmt<'a>, ParseError> {
        let name = self.any_ident("publication name")?;
        let action = if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterPublicationAction::SetOwner(self.any_ident("role name")?)
        } else if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterPublicationAction::Rename(self.any_ident("new publication name")?)
        } else if self.eat_ident("set")? {
            if self.eat_op("(")? {
                let mut publish = None;
                let mut publish_via_partition_root = None;
                let mut publish_generated_columns = None;
                loop {
                    let option_at = self.peek_at;
                    if self.eat_ident("publish")? {
                        if publish.is_some() {
                            return Err(self.redundant_option(option_at));
                        }
                        self.expect_op("=")?;
                        let value = self.str_literal("publication publish option")?;
                        publish = Some(self.publication_operations(value)?);
                    } else if self.eat_ident("publish_via_partition_root")? {
                        if publish_via_partition_root.is_some() {
                            return Err(self.redundant_option(option_at));
                        }
                        publish_via_partition_root =
                            Some(self.subscription_bool_option("publish_via_partition_root")?);
                    } else {
                        self.expect_ident("publish_generated_columns")?;
                        if publish_generated_columns.is_some() {
                            return Err(self.redundant_option(option_at));
                        }
                        publish_generated_columns = Some(
                            match self.subscription_option_value(
                                "publish_generated_columns must be none or stored",
                            )? {
                                value if value.eq_ignore_ascii_case("none") => {
                                    crate::sql::ast::PublishGeneratedColumns::None
                                }
                                value if value.eq_ignore_ascii_case("stored") => {
                                    crate::sql::ast::PublishGeneratedColumns::Stored
                                }
                                _ => {
                                    return Err(self.err_here(
                                        "publish_generated_columns must be none or stored",
                                    ));
                                }
                            },
                        );
                    }
                    if !self.eat_op(",")? {
                        break;
                    }
                }
                self.expect_op(")")?;
                AlterPublicationAction::SetOptions {
                    publish,
                    publish_via_partition_root,
                    publish_generated_columns,
                }
            } else {
                let (tables, schemas) = self.publication_targets(true)?;
                AlterPublicationAction::SetTargets { tables, schemas }
            }
        } else if self.eat_ident("add")? {
            let (tables, schemas) = self.publication_targets(true)?;
            AlterPublicationAction::AddTargets { tables, schemas }
        } else if self.eat_ident("drop")? {
            let (tables, schemas) = self.publication_targets(false)?;
            AlterPublicationAction::DropTargets { tables, schemas }
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterPublication { name, action })
    }

    fn publication_targets(
        &mut self,
        allow_details: bool,
    ) -> Result<(&'a [PublicationTarget<'a>], &'a [&'a str]), ParseError> {
        let mut tables = ArenaList::new(self.arena);
        let mut schemas = ArenaList::new(self.arena);
        loop {
            if self.eat_ident("table")? {
                loop {
                    let descendants = if self.eat_ident("only")? {
                        PublicationDescendants::Only
                    } else {
                        PublicationDescendants::Include
                    };
                    let relation = self.qual_name("table name")?;
                    if self.eat_op("*")? && descendants == PublicationDescendants::Only {
                        return Err(self.err_here("ONLY and * cannot be specified together"));
                    }
                    let mut columns = ArenaList::new(self.arena);
                    if allow_details && self.eat_op("(")? {
                        loop {
                            let column = self.any_ident("column name")?;
                            self.push(&mut columns, column)?;
                            if !self.eat_op(",")? {
                                break;
                            }
                        }
                        self.expect_op(")")?;
                    }
                    let (filter, filter_text) = if allow_details && self.eat_ident("where")? {
                        self.expect_op("(")?;
                        let start = self.peek_at;
                        let filter = self.expression(0)?;
                        let filter_text = self.text[start..self.peek_at].trim_end();
                        self.expect_op(")")?;
                        (Some(filter), Some(filter_text))
                    } else {
                        (None, None)
                    };
                    self.push(
                        &mut tables,
                        PublicationTarget {
                            relation,
                            descendants,
                            columns: columns.as_slice(),
                            filter,
                            filter_text,
                        },
                    )?;
                    if !self.eat_op(",")? {
                        break;
                    }
                    if self.peeked == Tok::Ident("tables") {
                        break;
                    }
                }
            } else if self.eat_ident("tables")? {
                self.expect_ident("in")?;
                self.expect_ident("schema")?;
                loop {
                    let schema = if self.eat_ident("current_schema")? {
                        self.expect_op("(")?;
                        self.expect_op(")")?;
                        "public"
                    } else {
                        self.any_ident("schema name")?
                    };
                    self.push(&mut schemas, schema)?;
                    if !self.eat_op(",")? {
                        break;
                    }
                    if self.peeked == Tok::Ident("table") || self.peeked == Tok::Ident("tables") {
                        break;
                    }
                }
            } else {
                return Err(self.syntax_error_here());
            }
            if self.peeked == Tok::Ident("table") || self.peeked == Tok::Ident("tables") {
                continue;
            }
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok((tables.as_slice(), schemas.as_slice()))
    }

    fn publication_operations(&self, value: &'a str) -> Result<PublicationOperations, ParseError> {
        let mut publish = PublicationOperations {
            insert: false,
            update: false,
            delete: false,
            truncate: false,
        };
        for operation in value.split(',').map(str::trim) {
            if operation.eq_ignore_ascii_case("insert") {
                publish.insert = true;
            } else if operation.eq_ignore_ascii_case("update") {
                publish.update = true;
            } else if operation.eq_ignore_ascii_case("delete") {
                publish.delete = true;
            } else if operation.eq_ignore_ascii_case("truncate") {
                publish.truncate = true;
            } else {
                return Err(self.err_here("invalid publication publish operation"));
            }
        }
        Ok(publish)
    }

    /// Dispatches DROP: `VIEW` or `TABLE` ("drop" consumed here).
    pub(super) fn drop_stmt(&mut self) -> Result<Stmt<'a>, ParseError> {
        self.expect_ident("drop")?;
        if self.eat_ident("access")? {
            self.expect_ident("method")?;
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let mut names = ArenaList::new(self.arena);
            loop {
                let name = self.col_ident("access method name")?;
                self.push(&mut names, name)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropAccessMethod {
                names: names.as_slice(),
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("foreign")? {
            if self.eat_ident("data")? {
                self.expect_ident("wrapper")?;
                let (names, if_exists) = self.drop_bare_targets("foreign-data wrapper name")?;
                let cascade = if self.eat_ident("cascade")? {
                    true
                } else {
                    let _ = self.eat_ident("restrict")?;
                    false
                };
                return Ok(Stmt::DropForeignDataWrapper {
                    names,
                    if_exists,
                    cascade,
                });
            }
            self.expect_ident("table")?;
            let (names, if_exists) = self.drop_targets("foreign table name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropForeignTable(DropTable {
                names,
                if_exists,
                cascade,
            }));
        }
        if self.eat_ident("server")? {
            let (names, if_exists) = self.drop_bare_targets("foreign server name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropForeignServer {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("user")? {
            if self.eat_ident("mapping")? {
                let if_exists = if self.eat_ident("if")? {
                    self.expect_ident("exists")?;
                    true
                } else {
                    false
                };
                self.expect_ident("for")?;
                let user = self.foreign_user()?;
                self.expect_ident("server")?;
                return Ok(Stmt::DropUserMapping(crate::sql::ast::DropUserMapping {
                    user,
                    server: self.col_ident("foreign server name")?,
                    if_exists,
                }));
            }
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let mut names = [""; 16];
            let mut count = 0usize;
            loop {
                if count == names.len() {
                    return Err(self.limit("roles", names.len()));
                }
                names[count] = self.any_ident("role name")?;
                count += 1;
                if !self.eat_op(",")? {
                    break;
                }
            }
            return Ok(Stmt::DropRole {
                names: self.arena_slice(&names[..count])?,
                if_exists,
            });
        }
        if self.eat_ident("rule")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let name = self.col_ident("rule name")?;
            self.expect_ident("on")?;
            let table = self.qual_name("rule relation")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropRule(crate::sql::ast::DropRule {
                name,
                table,
                if_exists,
                cascade,
            }));
        }
        if self.eat_ident("owned")? {
            self.expect_ident("by")?;
            let roles = self.role_name_list("role name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropOwned { roles, cascade });
        }
        if self.eat_ident("collation")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let name = self.qual_name("collation name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropCollation {
                name,
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("text")? {
            self.expect_ident("search")?;
            let kind = if self.eat_ident("parser")? {
                TextSearchObjectKind::Parser
            } else if self.eat_ident("template")? {
                TextSearchObjectKind::Template
            } else if self.eat_ident("dictionary")? {
                TextSearchObjectKind::Dictionary
            } else if self.eat_ident("configuration")? {
                TextSearchObjectKind::Configuration
            } else {
                return Err(self.syntax_error_here());
            };
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let mut names = ArenaList::new(self.arena);
            loop {
                let name = self.any_name(kind.noun())?;
                self.push(&mut names, name)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropTextSearch {
                kind,
                names: names.as_slice(),
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("conversion")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let name = self.qual_name("conversion name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropConversion {
                name,
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("cast")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            self.expect_op("(")?;
            let (source_type, source_written) = self.unmodified_type_name_written()?;
            self.expect_ident("as")?;
            let (target_type, target_written) = self.unmodified_type_name_written()?;
            self.expect_op(")")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropCast(crate::sql::ast::DropCast {
                source_type,
                target_type,
                source_written,
                target_written,
                if_exists,
                cascade,
            }));
        }
        if self.eat_ident("transform")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            self.expect_ident("for")?;
            let type_name = self.unmodified_type_name()?;
            self.expect_ident("language")?;
            let language = self.col_ident("language name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropTransform(crate::sql::ast::DropTransform {
                type_name,
                language,
                if_exists,
                cascade,
            }));
        }
        if self.eat_ident("operator")? {
            if self.eat_ident("family")? {
                let if_exists = if self.eat_ident("if")? {
                    self.expect_ident("exists")?;
                    true
                } else {
                    false
                };
                let name = self.qual_name("operator family name")?;
                self.expect_ident("using")?;
                let method = self.access_method()?;
                let cascade = if self.eat_ident("cascade")? {
                    true
                } else {
                    let _ = self.eat_ident("restrict")?;
                    false
                };
                return Ok(Stmt::DropOperatorFamily {
                    names: self.arena_slice(&[name])?,
                    method,
                    if_exists,
                    cascade,
                });
            }
            if self.eat_ident("class")? {
                let if_exists = if self.eat_ident("if")? {
                    self.expect_ident("exists")?;
                    true
                } else {
                    false
                };
                let name = self.qual_name("operator class name")?;
                self.expect_ident("using")?;
                let method = self.access_method()?;
                let cascade = if self.eat_ident("cascade")? {
                    true
                } else {
                    let _ = self.eat_ident("restrict")?;
                    false
                };
                return Ok(Stmt::DropOperatorClass {
                    names: self.arena_slice(&[name])?,
                    method,
                    if_exists,
                    cascade,
                });
            }
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let mut identities = ArenaList::new(self.arena);
            loop {
                let identity = self.operator_identity()?;
                self.push(&mut identities, identity)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropOperator {
                identities: identities.as_slice(),
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("language")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let mut names = ArenaList::new(self.arena);
            loop {
                let name = self.col_ident("language name")?;
                self.push(&mut names, name)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropLanguage {
                names: names.as_slice(),
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("tablespace")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let name = self.any_ident("tablespace name")?;
            return Ok(Stmt::DropTablespace { name, if_exists });
        }
        if self.eat_ident("database")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let name = self.any_ident("database name")?;
            let force = if self.eat_ident("with")? {
                self.expect_op("(")?;
                self.expect_ident("force")?;
                self.expect_op(")")?;
                true
            } else {
                false
            };
            return Ok(Stmt::DropDatabase {
                name,
                if_exists,
                force,
            });
        }
        if self.eat_ident("extension")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let mut names = ArenaList::new(self.arena);
            loop {
                let name = self.col_ident("extension name")?;
                self.push(&mut names, name)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropExtension {
                names: names.as_slice(),
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("view")? {
            let (names, if_exists) = self.drop_targets("view name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropView {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("publication")? {
            let (names, if_exists) = self.drop_targets("publication name")?;
            let mut publication_names = ArenaList::new(self.arena);
            for name in names {
                if name.schema.is_some() {
                    return Err(self.err_here("publication names cannot be schema-qualified"));
                }
                self.push(&mut publication_names, name.name)?;
            }
            return Ok(Stmt::DropPublication {
                names: publication_names.as_slice(),
                if_exists,
            });
        }
        if self.eat_ident("subscription")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let name = self.col_ident("subscription name")?;
            // No object depends on a subscription, so PostgreSQL accepts
            // either behavior and both mean the same.
            if !self.eat_ident("cascade")? {
                let _ = self.eat_ident("restrict")?;
            }
            return Ok(Stmt::DropSubscription { name, if_exists });
        }
        if self.eat_ident("event")? {
            self.expect_ident("trigger")?;
            return self.drop_event_trigger();
        }
        if self.eat_ident("trigger")? {
            return self.drop_trigger();
        }
        if self.eat_ident("policy")? {
            return self.drop_policy();
        }
        if self.eat_ident("statistics")? {
            let (names, if_exists) = self.drop_targets("statistics name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropStatistics {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("materialized")? {
            self.expect_ident("view")?;
            let (names, if_exists) = self.drop_targets("materialized view name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropMaterializedView {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("index")? {
            let build = if self.eat_ident("concurrently")? {
                IndexBuildMode::Concurrent
            } else {
                IndexBuildMode::Blocking
            };
            let (names, if_exists) = self.drop_targets("index name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropIndex {
                names,
                if_exists,
                build,
                cascade,
            });
        }
        if self.eat_ident("schema")? {
            return self.drop_schema();
        }
        if self.eat_ident("sequence")? {
            let (names, if_exists) = self.drop_targets("sequence name")?;
            let cascade = if self.eat_ident("cascade")? {
                true
            } else {
                let _ = self.eat_ident("restrict")?;
                false
            };
            return Ok(Stmt::DropSequence {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_ident("domain")? {
            return self.drop_domain();
        }
        if self.eat_ident("aggregate")? {
            return self.drop_aggregate();
        }
        if self.eat_ident("function")? {
            return self.drop_routine(RoutineTargetKind::Function);
        }
        if self.eat_ident("procedure")? {
            return self.drop_routine(RoutineTargetKind::Procedure);
        }
        if self.eat_ident("routine")? {
            return self.drop_routine(RoutineTargetKind::Either);
        }
        if self.eat_ident("type")? {
            return self.drop_type();
        }
        if self.eat_ident("role")? || self.eat_ident("group")? {
            let if_exists = if self.eat_ident("if")? {
                self.expect_ident("exists")?;
                true
            } else {
                false
            };
            let mut names = [""; 16];
            let mut count = 0usize;
            loop {
                if count == names.len() {
                    return Err(self.limit("roles", names.len()));
                }
                names[count] = self.any_ident("role name")?;
                count += 1;
                if !self.eat_op(",")? {
                    break;
                }
            }
            return Ok(Stmt::DropRole {
                names: self.arena_slice(&names[..count])?,
                if_exists,
            });
        }
        self.drop_table()
    }

    /// DROP SCHEMA [IF EXISTS] name [, ...] [CASCADE | RESTRICT]
    /// ("drop schema" consumed).
    fn drop_schema(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let mut names = ArenaList::new(self.arena);
        loop {
            let name = self.col_ident("schema name")?;
            self.push(&mut names, name)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        let cascade = if self.eat_ident("cascade")? {
            true
        } else {
            let _ = self.eat_ident("restrict")?;
            false
        };
        Ok(Stmt::DropSchema {
            names: names.as_slice(),
            if_exists,
            cascade,
        })
    }

    fn drop_routine(&mut self, kind: RoutineTargetKind) -> Result<Stmt<'a>, ParseError> {
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let mut routines = ArenaList::new(self.arena);
        loop {
            let name = self.qual_name("function name")?;
            let mut argument_types =
                [RoutineArgumentType::EMPTY; crate::storage::MAX_ROUTINE_ARGUMENTS];
            let mut argument_count = 0;
            let signature_is_explicit = self.eat_op("(")?;
            if signature_is_explicit && !self.eat_op(")")? {
                loop {
                    let (argument_type, input) = self.routine_identity_argument()?;
                    if input {
                        if argument_count == argument_types.len() {
                            return Err(self.limit("function arguments", argument_types.len()));
                        }
                        argument_types[argument_count] = argument_type;
                        argument_count += 1;
                    }
                    if self.eat_op(")")? {
                        break;
                    }
                    self.expect_op(",")?;
                }
            }
            self.push(
                &mut routines,
                RoutineIdentity {
                    name,
                    argument_types: self.arena_slice(&argument_types[..argument_count])?,
                    signature_is_explicit,
                },
            )?;
            if !self.eat_op(",")? {
                break;
            }
        }
        let cascade = if self.eat_ident("cascade")? {
            true
        } else {
            let _ = self.eat_ident("restrict")?;
            false
        };
        let routines = routines.as_slice();
        match kind {
            RoutineTargetKind::Function => Ok(Stmt::DropFunction {
                functions: routines,
                if_exists,
                cascade,
            }),
            RoutineTargetKind::Procedure => Ok(Stmt::DropProcedure {
                procedures: routines,
                if_exists,
                cascade,
            }),
            RoutineTargetKind::Either => Ok(Stmt::DropRoutine {
                routines,
                if_exists,
                cascade,
            }),
            RoutineTargetKind::Aggregate => {
                unreachable!("aggregate DROP has its own typed identity parser")
            }
        }
    }

    pub(super) fn aggregate_identity(&mut self) -> Result<AggregateIdentity<'a>, ParseError> {
        let name = self.qual_name("aggregate name")?;
        self.expect_op("(")?;
        let mut arguments = [RoutineArgumentType::EMPTY; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut count = 0usize;
        let mut ordered_set = false;
        if self.eat_op("*")? {
            self.expect_op(")")?;
        } else if !self.eat_op(")")? {
            loop {
                if !ordered_set && self.eat_ident("order")? {
                    self.expect_ident("by")?;
                    ordered_set = true;
                    if self.eat_op(")")? {
                        break;
                    }
                    continue;
                }
                let (argument_type, input) = self.routine_identity_argument()?;
                if input {
                    if count == arguments.len() {
                        return Err(self.limit("aggregate arguments", arguments.len()));
                    }
                    arguments[count] = argument_type;
                    count += 1;
                }
                if self.eat_op(")")? {
                    break;
                }
                if !ordered_set && self.eat_ident("order")? {
                    self.expect_ident("by")?;
                    ordered_set = true;
                    if self.eat_op(")")? {
                        break;
                    }
                    continue;
                }
                self.expect_op(",")?;
            }
        }
        Ok(AggregateIdentity {
            name,
            argument_types: self.arena_slice(&arguments[..count])?,
        })
    }

    fn drop_aggregate(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let mut aggregates = ArenaList::new(self.arena);
        loop {
            let aggregate = self.aggregate_identity()?;
            self.push(&mut aggregates, aggregate)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        let cascade = if self.eat_ident("cascade")? {
            true
        } else {
            let _ = self.eat_ident("restrict")?;
            false
        };
        Ok(Stmt::DropAggregate {
            aggregates: aggregates.as_slice(),
            if_exists,
            cascade,
        })
    }

    pub(super) fn alter_aggregate(&mut self) -> Result<Stmt<'a>, ParseError> {
        let aggregate = self.aggregate_identity()?;
        let action = if self.eat_ident("owner")? {
            self.expect_ident("to")?;
            AlterRoutineAction::SetOwner(self.any_ident("role name")?)
        } else if self.eat_ident("rename")? {
            self.expect_ident("to")?;
            AlterRoutineAction::Rename(self.col_ident("aggregate name")?)
        } else if self.eat_ident("set")? {
            self.expect_ident("schema")?;
            AlterRoutineAction::SetSchema(self.col_ident("schema name")?)
        } else {
            return Err(self.syntax_error_here());
        };
        Ok(Stmt::AlterAggregate { aggregate, action })
    }

    pub(super) fn drop_trigger(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.col_ident("trigger name")?;
        self.expect_ident("on")?;
        let trigger = TriggerIdentity {
            name,
            table: self.qual_name("trigger table")?,
        };
        let cascade = if self.eat_ident("cascade")? {
            true
        } else {
            let _ = self.eat_ident("restrict")?;
            false
        };
        Ok(Stmt::DropTrigger {
            trigger,
            if_exists,
            cascade,
        })
    }

    fn drop_policy(&mut self) -> Result<Stmt<'a>, ParseError> {
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.col_ident("policy name")?;
        self.expect_ident("on")?;
        let table = self.qual_name("policy table")?;
        let cascade = if self.eat_ident("cascade")? {
            true
        } else {
            let _ = self.eat_ident("restrict")?;
            false
        };
        Ok(Stmt::DropPolicy {
            policy: PolicyIdentity { name, table },
            if_exists,
            cascade,
        })
    }

    pub(super) fn alter_routine(
        &mut self,
        kind: RoutineTargetKind,
    ) -> Result<Stmt<'a>, ParseError> {
        let name = self.qual_name("routine name")?;
        let mut argument_types =
            [RoutineArgumentType::EMPTY; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut count = 0;
        let signature_is_explicit = self.eat_op("(")?;
        if signature_is_explicit && !self.eat_op(")")? {
            loop {
                let (argument_type, input) = self.routine_identity_argument()?;
                if input {
                    if count == argument_types.len() {
                        return Err(self.limit("routine arguments", argument_types.len()));
                    }
                    argument_types[count] = argument_type;
                    count += 1;
                }
                if self.eat_op(")")? {
                    break;
                }
                self.expect_op(",")?;
            }
        }
        let mut actions = [AlterRoutineAction::SetStrict(false); 32];
        let mut action_count = 0usize;
        loop {
            // OWNER TO, RENAME TO, SET SCHEMA and DEPENDS ON EXTENSION are
            // whole commands in PostgreSQL's grammar, never list items.
            if action_count > 0
                && matches!(
                    self.peeked,
                    Tok::Ident("owner" | "rename" | "depends" | "no")
                )
            {
                return Err(self.syntax_error_here());
            }
            let action = if self.eat_ident("owner")? {
                self.expect_ident("to")?;
                AlterRoutineAction::SetOwner(self.any_ident("role name")?)
            } else if self.eat_ident("rename")? {
                self.expect_ident("to")?;
                AlterRoutineAction::Rename(self.col_ident("routine name")?)
            } else if self.eat_ident("set")? {
                if action_count > 0 && self.eat_ident("schema")? {
                    return Err(self.syntax_error_here());
                }
                if self.eat_ident("schema")? {
                    AlterRoutineAction::SetSchema(self.col_ident("schema name")?)
                } else {
                    let name = self.configuration_parameter_name()?;
                    let value = if self.eat_ident("from")? {
                        self.expect_ident("current")?;
                        crate::sql::ast::RoutineConfigValue::Current
                    } else {
                        if !self.eat_op("=")? {
                            self.expect_ident("to")?;
                        }
                        self.configuration_value_list(name, true)?
                    };
                    AlterRoutineAction::SetConfig { name, value }
                }
            } else if self.eat_ident("reset")? {
                AlterRoutineAction::ResetConfig(if self.eat_ident("all")? {
                    None
                } else {
                    Some(self.configuration_parameter_name()?)
                })
            } else if self.eat_ident("strict")? {
                AlterRoutineAction::SetStrict(true)
            } else if self.eat_ident("called")? {
                self.expect_ident("on")?;
                self.expect_ident("null")?;
                self.expect_ident("input")?;
                AlterRoutineAction::SetStrict(false)
            } else if self.eat_ident("returns")? {
                self.expect_ident("null")?;
                self.expect_ident("on")?;
                self.expect_ident("null")?;
                self.expect_ident("input")?;
                AlterRoutineAction::SetStrict(true)
            } else if self.eat_ident("immutable")? {
                AlterRoutineAction::SetVolatility(crate::sql::ast::RoutineVolatility::Immutable)
            } else if self.eat_ident("stable")? {
                AlterRoutineAction::SetVolatility(crate::sql::ast::RoutineVolatility::Stable)
            } else if self.eat_ident("volatile")? {
                AlterRoutineAction::SetVolatility(crate::sql::ast::RoutineVolatility::Volatile)
            } else if self.eat_ident("leakproof")? {
                AlterRoutineAction::SetLeakproof(true)
            } else if self.eat_ident("not")? {
                self.expect_ident("leakproof")?;
                AlterRoutineAction::SetLeakproof(false)
            } else if self.eat_ident("security")? {
                AlterRoutineAction::SetSecurityDefiner(if self.eat_ident("definer")? {
                    true
                } else {
                    self.expect_ident("invoker")?;
                    false
                })
            } else if self.eat_ident("external")? {
                self.expect_ident("security")?;
                AlterRoutineAction::SetSecurityDefiner(if self.eat_ident("definer")? {
                    true
                } else {
                    self.expect_ident("invoker")?;
                    false
                })
            } else if self.eat_ident("parallel")? {
                AlterRoutineAction::SetParallel(if self.eat_ident("safe")? {
                    crate::sql::ast::RoutineParallel::Safe
                } else if self.eat_ident("restricted")? {
                    crate::sql::ast::RoutineParallel::Restricted
                } else {
                    self.expect_ident("unsafe")?;
                    crate::sql::ast::RoutineParallel::Unsafe
                })
            } else if self.eat_ident("cost")? {
                let Tok::Num(raw) = self.peeked else {
                    return Err(self.err_here("routine estimate must be a positive number"));
                };
                let value = raw
                    .parse::<f64>()
                    .ok()
                    .and_then(crate::sql::ast::RoutineEstimate::new)
                    .ok_or_else(|| self.err_here("routine estimate must be a positive number"))?;
                self.advance()?;
                AlterRoutineAction::SetCost(value)
            } else if self.eat_ident("rows")? {
                let Tok::Num(raw) = self.peeked else {
                    return Err(self.err_here("routine estimate must be a positive number"));
                };
                let value = raw
                    .parse::<f64>()
                    .ok()
                    .and_then(crate::sql::ast::RoutineEstimate::new)
                    .ok_or_else(|| self.err_here("routine estimate must be a positive number"))?;
                self.advance()?;
                AlterRoutineAction::SetRows(value)
            } else if self.peeked == Tok::Ident("depends") || self.peeked == Tok::Ident("no") {
                let enabled = !self.eat_ident("no")?;
                self.expect_ident("depends")?;
                self.expect_ident("on")?;
                self.expect_ident("extension")?;
                AlterRoutineAction::ExtensionDependency {
                    extension: self.col_ident("extension name")?,
                    enabled,
                }
            } else {
                break;
            };
            if action_count == actions.len() {
                return Err(self.limit("ALTER ROUTINE actions", actions.len()));
            }
            actions[action_count] = action;
            action_count += 1;
            if matches!(
                action,
                AlterRoutineAction::SetOwner(_)
                    | AlterRoutineAction::Rename(_)
                    | AlterRoutineAction::SetSchema(_)
                    | AlterRoutineAction::ExtensionDependency { .. }
            ) {
                break;
            }
        }
        let _ = self.eat_ident("restrict")?;
        if action_count == 0 {
            return Err(self.syntax_error_here());
        }
        Ok(Stmt::AlterRoutine {
            kind,
            routine: RoutineIdentity {
                name,
                argument_types: self.arena_slice(&argument_types[..count])?,
                signature_is_explicit,
            },
            actions: self.arena_slice(&actions[..action_count])?,
        })
    }

    /// `[IF EXISTS] name [, ...]` after a DROP keyword.
    fn drop_targets(&mut self, what: &str) -> Result<(&'a [QualName<'a>], bool), ParseError> {
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let mut names: [QualName<'a>; 16] = [QualName::bare(""); 16];
        let mut n = 0usize;
        loop {
            if n == names.len() {
                return Err(self.limit("relations", names.len()));
            }
            names[n] = self.drop_target_name(what)?;
            n += 1;
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok((self.arena_slice(&names[..n])?, if_exists))
    }

    /// One dotted name of a DROP list. PostgreSQL resolves the list when the
    /// command runs, so a database other than the session's, or too many
    /// parts, is an analysis error without a cursor position.
    fn drop_target_name(&mut self, what: &str) -> Result<QualName<'a>, ParseError> {
        let at = self.peek_at;
        let mut parts = [""; 4];
        let mut n = 0usize;
        loop {
            let part = self.any_ident(what)?;
            if n < parts.len() {
                parts[n] = part;
            }
            n += 1;
            if !self.eat_op(".")? {
                break;
            }
        }
        let written = || {
            let mut written = crate::stack_format!(super::PARSE_MESSAGE_BYTES, "{}", parts[0]);
            for part in &parts[1..n.min(parts.len())] {
                let _ = core::fmt::Write::write_fmt(&mut written, format_args!(".{part}"));
            }
            written
        };
        let failure = |sqlstate: &'static str, message| ParseError {
            at,
            message,
            sqlstate,
            cursor: None,
            hint: None,
            near: None,
            detail: None,
        };
        match n {
            1 => Ok(QualName::bare(parts[0])),
            2 => Ok(QualName {
                schema: Some(parts[0]),
                name: parts[1],
            }),
            3 => {
                if !crate::sql::eval::funcs::system::is_current_database(parts[0]) {
                    self.analysis_error(failure(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        crate::stack_format!(
                            super::PARSE_MESSAGE_BYTES,
                            "cross-database references are not implemented: \"{}\"",
                            written()
                        ),
                    ))?;
                }
                Ok(QualName {
                    schema: Some(parts[1]),
                    name: parts[2],
                })
            }
            _ => {
                let kind = if matches!(
                    what,
                    "table name"
                        | "view name"
                        | "materialized view name"
                        | "index name"
                        | "sequence name"
                        | "foreign table name"
                ) {
                    "relation"
                } else {
                    "qualified"
                };
                self.analysis_error(failure(
                    sqlstate::SYNTAX_ERROR,
                    crate::stack_format!(
                        super::PARSE_MESSAGE_BYTES,
                        "improper {} name (too many dotted names): {}",
                        kind,
                        written()
                    ),
                ))?;
                Ok(QualName {
                    schema: Some(parts[n.min(parts.len()) - 2]),
                    name: parts[n.min(parts.len()) - 1],
                })
            }
        }
    }

    fn drop_bare_targets(
        &mut self,
        what: &'static str,
    ) -> Result<(&'a [&'a str], bool), ParseError> {
        let if_exists = if self.eat_ident("if")? {
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let mut names = ArenaList::new(self.arena);
        loop {
            let name = self.col_ident(what)?;
            self.push(&mut names, name)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        Ok((names.as_slice(), if_exists))
    }

    /// PostgreSQL's `OptTypedTableElementList` of a partition, after its
    /// `(`: column options, which keep an empty type name, and table
    /// constraints.
    fn partition_elements(
        &mut self,
        table: &'a str,
        foreign: bool,
    ) -> Result<(&'a [ColumnDef<'a>], &'a [TableConstraint<'a>]), ParseError> {
        let mut columns = ArenaList::new(self.arena);
        let mut cons = ArenaList::new(self.arena);
        loop {
            let at = self.peek_at;
            let constraint_name = if self.eat_ident("constraint")? {
                Some(self.col_ident("constraint name")?)
            } else {
                None
            };
            if matches!(
                self.peeked,
                Tok::Ident("primary" | "unique" | "check" | "foreign" | "exclude" | "not")
            ) {
                let constraint = self.table_constraint(
                    constraint_name,
                    SourcePosition::new(Some(at)),
                    if foreign {
                        ConstraintSite::CreateForeignTable
                    } else {
                        ConstraintSite::CreateTable
                    },
                )?;
                self.push(&mut cons, constraint)?;
            } else {
                if constraint_name.is_some() {
                    return Err(self.syntax_error_here());
                }
                let column = self.col_ident("column name")?;
                if self.eat_ident("with")? {
                    self.expect_ident("options")?;
                }
                let clauses = self.column_clauses(column, table, !foreign, &mut cons, None)?;
                self.push(
                    &mut columns,
                    ColumnDef {
                        source_position: SourcePosition::new(Some(at)),
                        name: column,
                        type_name: "",
                        type_mod: -1,
                        collation: clauses.collation.map(|(written, _)| written),
                        collation_position: clauses
                            .collation
                            .map_or(SourcePosition::UNKNOWN, |(_, at)| at),
                        foreign_options: &[],
                        storage: None,
                        compression: crate::sql::ast::ColumnCompression::Default,
                        not_null: clauses.not_null,
                        not_null_name: clauses.not_null_name,
                        not_null_inheritable: clauses.not_null_inheritable,
                        unique: clauses.unique,
                        primary: clauses.primary,
                        default: clauses.default,
                        default_text: clauses.default_text,
                        generated_text: clauses.generated_text,
                        generated_kind: clauses.generated_kind,
                        identity: clauses.identity,
                    },
                )?;
            }
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        Ok((columns.as_slice(), cons.as_slice()))
    }

    fn create_table(
        &mut self,
        foreign: bool,
        persistence: RelationPersistence,
    ) -> Result<Stmt<'a>, ParseError> {
        self.expect_ident("table")?;
        let if_not_exists = if self.eat_ident("if")? {
            self.expect_ident("not")?;
            self.expect_ident("exists")?;
            true
        } else {
            false
        };
        let name = self.qual_name("table name")?;
        let mut membership = if self.eat_ident("of")? {
            TableMembership::OfType(self.qual_name("row type name")?)
        } else {
            TableMembership::None
        };
        // A partition is a table whose column layout is inherited from its
        // parent; unlike ordinary CREATE TABLE it has no column list here.
        if self.eat_ident("partition")? {
            self.expect_ident("of")?;
            let parent = self.qual_name("partitioned table name")?;
            // `( column [WITH OPTIONS] constraints | table_constraint, ... )`:
            // options of the parent's columns, whose types it keeps, as an
            // empty type name.
            let (columns, constraints) = if self.eat_op("(")? {
                self.partition_elements(name.name, foreign)?
            } else {
                (&[][..], &[][..])
            };
            let bound = self.partition_bound()?;
            let subpartition = if self.eat_ident("partition")? {
                Some(self.partition_by_clause()?)
            } else {
                None
            };
            let access_method = if self.eat_ident("using")? {
                let method = self.any_ident("table access method")?;
                if method == "heap" {
                    TableAccessMethod::Heap
                } else {
                    TableAccessMethod::Named(method)
                }
            } else {
                TableAccessMethod::Unspecified
            };
            let storage_options = if self.eat_ident("with")? {
                self.expect_op("(")?;
                let options = self.written_reloptions()?;
                self.expect_op(")")?;
                options
            } else {
                RelationStorageOptions::DEFAULT
            };
            let tablespace = if self.eat_ident("tablespace")? {
                Some(self.col_ident("tablespace name")?)
            } else {
                None
            };
            let relation = CreateTable {
                name,
                columns,
                constraints,
                likes: &[],
                partition: PartitionClause::Of {
                    parent,
                    bound,
                    subpartition,
                },
                membership: TableMembership::None,
                persistence,
                on_commit: crate::sql::ast::OnCommitAction::PreserveRows,
                access_method,
                tablespace,
                storage_options,
                if_not_exists,
            };
            if foreign {
                self.expect_ident("server")?;
                let server = self.col_ident("foreign server name")?;
                let options = if self.eat_ident("options")? {
                    self.foreign_options()?
                } else {
                    &[]
                };
                return Ok(Stmt::CreateForeignTable(CreateForeignTable {
                    relation,
                    server,
                    options,
                }));
            }
            return Ok(Stmt::CreateTable(relation));
        }
        // `CREATE TABLE name AS <query>` — no explicit column list.
        if self.eat_ident("as")? {
            if foreign {
                return Err(self.err_here("CREATE FOREIGN TABLE AS is not supported by PostgreSQL"));
            }
            return self.create_table_as(
                name,
                &[],
                if_not_exists,
                crate::sql::ast::CreateTableAsKind::Table,
                crate::sql::ast::TableAsOptions::DEFAULT,
                persistence,
            );
        }
        if matches!(
            self.peeked,
            Tok::Ident("using" | "with" | "tablespace" | "on")
        ) {
            if foreign {
                return Err(self.err_here("CREATE FOREIGN TABLE AS is not supported by PostgreSQL"));
            }
            let options = self.table_as_options()?;
            self.expect_ident("as")?;
            return self.create_table_as(
                name,
                &[],
                if_not_exists,
                crate::sql::ast::CreateTableAsKind::Table,
                options,
                persistence,
            );
        }
        if matches!(membership, TableMembership::OfType(_)) && self.peeked != Tok::Op("(") {
            if foreign {
                return Err(self.err_here("CREATE FOREIGN TABLE OF is not supported by PostgreSQL"));
            }
            let mut access_method = TableAccessMethod::Unspecified;
            let mut tablespace = None;
            let mut storage_options = RelationStorageOptions::DEFAULT;
            loop {
                if self.eat_ident("with")? {
                    self.expect_op("(")?;
                    storage_options = self.written_reloptions()?;
                    self.expect_op(")")?;
                } else if self.eat_ident("using")? {
                    let method = self.any_ident("table access method")?;
                    access_method = if method == "heap" {
                        TableAccessMethod::Heap
                    } else {
                        TableAccessMethod::Named(method)
                    };
                } else if self.eat_ident("tablespace")? {
                    tablespace = Some(self.col_ident("tablespace name")?);
                } else {
                    break;
                }
            }
            return Ok(Stmt::CreateTable(CreateTable {
                name,
                columns: &[],
                constraints: &[],
                likes: &[],
                partition: PartitionClause::None,
                membership,
                persistence,
                on_commit: crate::sql::ast::OnCommitAction::PreserveRows,
                access_method,
                tablespace,
                storage_options,
                if_not_exists,
            }));
        }
        self.expect_op("(")?;
        // A `(` is either column definitions or — for `CREATE TABLE ... AS` — a
        // column-name list. Only a plain identifier (not LIKE, CONSTRAINT, or a
        // table-constraint keyword) can begin a name list, so peek there: a name
        // list has that identifier immediately followed by `,` or `)`; a column
        // definition has a type after it.
        let mut pending_first_col = None;
        let first_at = self.peek_at;
        if matches!(self.peeked, Tok::Ident(w)
        if !matches!(
            w,
            "like" | "constraint" | "primary" | "unique" | "check" | "foreign" | "exclude"
                | "not"
        )) {
            let first_ident = self.col_ident("column name")?;
            if matches!(self.peeked, Tok::Op(",") | Tok::Op(")")) {
                let mut list = ArenaList::new(self.arena);
                self.push(&mut list, first_ident)?;
                while self.eat_op(",")? {
                    let column = self.col_ident("column name")?;
                    self.push(&mut list, column)?;
                }
                self.expect_op(")")?;
                let options = self.table_as_options()?;
                self.expect_ident("as")?;
                if foreign {
                    return Err(
                        self.err_here("CREATE FOREIGN TABLE AS is not supported by PostgreSQL")
                    );
                }
                let cols = list.as_slice();
                return self.create_table_as(
                    name,
                    cols,
                    if_not_exists,
                    crate::sql::ast::CreateTableAsKind::Table,
                    options,
                    persistence,
                );
            }
            // Otherwise it is a column definition whose name we already read.
            pending_first_col = Some((first_at, first_ident));
        }
        let mut columns = ArenaList::new(self.arena);
        let mut cons = ArenaList::new(self.arena);
        let mut likes = ArenaList::new(self.arena);
        loop {
            if columns.is_empty()
                && cons.is_empty()
                && likes.is_empty()
                && self.peeked == Tok::Op(")")
            {
                break;
            }
            // The first column's name was pre-read to tell a definition list
            // from a `CREATE TABLE ... AS` column-name list; use it, skipping the
            // LIKE / constraint forms it cannot be.
            let (column_at, col_name) = if let Some(pre_read) = pending_first_col.take() {
                pre_read
            } else {
                // `LIKE source [INCLUDING ...]` copies another table's columns in
                // at this position; the catalog is only consulted when it runs.
                if self.eat_ident("like")? {
                    let like = self.like_clause(columns.len())?;
                    self.push(&mut likes, like)?;
                    if !self.eat_op(",")? {
                        break;
                    }
                    continue;
                }
                // An optional CONSTRAINT <name> prefixes a table- or column-level
                // constraint; it names the following constraint.
                let constraint_at = self.peek_at;
                let cons_name = if self.eat_ident("constraint")? {
                    Some(self.col_ident("constraint name")?)
                } else {
                    None
                };
                // Table-level constraints: PRIMARY KEY / UNIQUE / CHECK /
                // NOT NULL / FOREIGN KEY.
                if matches!(
                    self.peeked,
                    Tok::Ident("primary")
                        | Tok::Ident("unique")
                        | Tok::Ident("check")
                        | Tok::Ident("foreign")
                        | Tok::Ident("exclude")
                        | Tok::Ident("not")
                ) {
                    let constraint = self.table_constraint(
                        cons_name,
                        SourcePosition::new(Some(constraint_at)),
                        if foreign {
                            ConstraintSite::CreateForeignTable
                        } else {
                            ConstraintSite::CreateTable
                        },
                    )?;
                    self.push(&mut cons, constraint)?;
                    if !self.eat_op(",")? {
                        break;
                    }
                    continue;
                }
                if cons_name.is_some() {
                    return Err(self.syntax_error_here());
                }
                (constraint_at, self.col_ident("column name")?)
            };
            let warnings_before = self.warnings.len();
            let (type_name, type_mod) = self.type_name_mod()?;
            let foreign_options = if foreign && self.eat_ident("options")? {
                self.foreign_options()?
            } else {
                &[]
            };
            let storage = if self.eat_ident("storage")? {
                if foreign {
                    return Err(self.err_here("foreign columns do not support STORAGE"));
                }
                self.column_storage(true)?
            } else {
                None
            };
            let compression = if self.eat_ident("compression")? {
                if foreign {
                    return Err(self.err_here("foreign columns do not support COMPRESSION"));
                }
                self.column_compression()?
            } else {
                crate::sql::ast::ColumnCompression::Default
            };
            let collation_position = SourcePosition::new(Some(self.peek_at));
            let collation = if self.eat_ident("collate")? {
                Some(self.collation_name()?)
            } else {
                None
            };
            // PostgreSQL resolves a column definition's type twice, so a
            // precision-clamp warning is reported twice per column here where
            // a cast reports it once. Faithfully duplicated.
            for w in warnings_before..self.warnings.len() {
                let again = self.warnings.as_slice()[w];
                self.notice(again)?;
            }
            let clauses = self.column_clauses(
                col_name,
                name.name,
                !foreign,
                &mut cons,
                collation.map(|written| (written, collation_position)),
            )?;
            self.push(
                &mut columns,
                ColumnDef {
                    source_position: SourcePosition::new(Some(column_at)),
                    name: col_name,
                    type_name,
                    type_mod,
                    collation: clauses.collation.map(|(written, _)| written),
                    collation_position: clauses
                        .collation
                        .map_or(SourcePosition::UNKNOWN, |(_, at)| at),
                    foreign_options,
                    storage,
                    compression,
                    not_null: clauses.not_null,
                    not_null_name: clauses.not_null_name,
                    not_null_inheritable: clauses.not_null_inheritable,
                    unique: clauses.unique,
                    primary: clauses.primary,
                    default: clauses.default,
                    default_text: clauses.default_text,
                    generated_text: clauses.generated_text,
                    generated_kind: clauses.generated_kind,
                    identity: clauses.identity,
                },
            )?;
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        let partition = if self.eat_ident("partition")? {
            if foreign {
                return Err(
                    self.err_here("CREATE FOREIGN TABLE does not support a PARTITION BY clause")
                );
            }
            let by = self.partition_by_clause()?;
            PartitionClause::By {
                strategy: by.strategy,
                columns: by.columns,
            }
        } else {
            PartitionClause::None
        };
        let mut access_method = TableAccessMethod::Unspecified;
        let mut tablespace = None;
        let mut storage_options = RelationStorageOptions::DEFAULT;
        let mut on_commit = crate::sql::ast::OnCommitAction::PreserveRows;
        let mut has_on_commit = false;
        loop {
            if self.eat_ident("with")? {
                self.expect_op("(")?;
                storage_options = self.written_reloptions()?;
                self.expect_op(")")?;
            } else if self.eat_ident("using")? {
                let method = self.any_ident("table access method")?;
                access_method = if method == "heap" {
                    TableAccessMethod::Heap
                } else {
                    TableAccessMethod::Named(method)
                };
            } else if self.eat_ident("tablespace")? {
                tablespace = Some(self.col_ident("tablespace name")?);
            } else if self.eat_ident("inherits")? {
                if !matches!(membership, TableMembership::None) {
                    return Err(self.err_here("a typed table cannot also specify INHERITS"));
                }
                self.expect_op("(")?;
                let mut parents = ArenaList::new(self.arena);
                loop {
                    let parent = self.qual_name("parent relation name")?;
                    self.push(&mut parents, parent)?;
                    if !self.eat_op(",")? {
                        break;
                    }
                }
                self.expect_op(")")?;
                membership = TableMembership::Inherits(parents.as_slice());
            } else if self.eat_ident("on")? {
                if has_on_commit {
                    return Err(self.err_here("ON COMMIT specified more than once"));
                }
                self.expect_ident("commit")?;
                on_commit = if self.eat_ident("preserve")? {
                    self.expect_ident("rows")?;
                    crate::sql::ast::OnCommitAction::PreserveRows
                } else if self.eat_ident("delete")? {
                    self.expect_ident("rows")?;
                    crate::sql::ast::OnCommitAction::DeleteRows
                } else if self.eat_ident("drop")? {
                    crate::sql::ast::OnCommitAction::Drop
                } else {
                    return Err(self.syntax_error_here());
                };
                has_on_commit = true;
            } else {
                break;
            }
        }
        let columns = columns.as_slice();
        let constraints = cons.as_slice();
        let likes = likes.as_slice();
        let relation = CreateTable {
            name,
            columns,
            constraints,
            likes,
            partition,
            membership,
            persistence,
            on_commit,
            access_method,
            tablespace,
            storage_options,
            if_not_exists,
        };
        if foreign {
            self.expect_ident("server")?;
            let server = self.col_ident("foreign server name")?;
            let options = if self.eat_ident("options")? {
                self.foreign_options()?
            } else {
                &[]
            };
            Ok(Stmt::CreateForeignTable(CreateForeignTable {
                relation,
                server,
                options,
            }))
        } else {
            Ok(Stmt::CreateTable(relation))
        }
    }

    pub(super) fn partition_bound(&mut self) -> Result<PartitionBound<'a>, ParseError> {
        let location = SourcePosition::new(Some(self.peek_at));
        if self.eat_ident("default")? {
            return Ok(PartitionBound::Default { location });
        }
        self.expect_ident("for")?;
        self.expect_ident("values")?;
        let location = SourcePosition::new(Some(self.peek_at));
        if self.eat_ident("from")? {
            let from = self.partition_bound_values()?;
            self.expect_ident("to")?;
            let to = self.partition_bound_values()?;
            return Ok(PartitionBound::Range { from, to, location });
        }
        if self.eat_ident("in")? {
            return Ok(PartitionBound::List {
                values: self.partition_bound_values()?,
                location,
            });
        }
        let with_at = self.peek_at;
        self.expect_ident("with")?;
        self.expect_op("(")?;
        // `hash_partbound`: `NonReservedWord Iconst` elements in any order.
        let mut modulus = None;
        let mut remainder = None;
        loop {
            let at = self.peek_at;
            let (Tok::Ident(name) | Tok::QuotedIdent(name)) = self.peeked else {
                return Err(self.syntax_error_here());
            };
            self.advance()?;
            let Tok::Num(digits) = self.peeked else {
                return Err(self.syntax_error_here());
            };
            let Some(value) = digits
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| digits.parse::<i32>().ok())
                .flatten()
            else {
                return Err(self.syntax_error_here());
            };
            self.advance()?;
            let slot = match name {
                "modulus" => &mut modulus,
                "remainder" => &mut remainder,
                _ => {
                    return Err(Self::hash_bound_error(
                        at,
                        sqlstate::SYNTAX_ERROR,
                        format_args!("unrecognized hash partition bound specification \"{name}\""),
                    ));
                }
            };
            if slot.is_some() {
                return Err(Self::hash_bound_error(
                    at,
                    sqlstate::DUPLICATE_OBJECT,
                    format_args!("{name} for hash partition provided more than once"),
                ));
            }
            *slot = Some(value);
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        let Some(modulus) = modulus else {
            return Err(Self::hash_bound_error(
                with_at,
                sqlstate::SYNTAX_ERROR,
                format_args!("modulus for hash partition must be specified"),
            ));
        };
        let Some(remainder) = remainder else {
            return Err(Self::hash_bound_error(
                with_at,
                sqlstate::SYNTAX_ERROR,
                format_args!("remainder for hash partition must be specified"),
            ));
        };
        Ok(PartitionBound::Hash {
            modulus,
            remainder,
            location: SourcePosition::new(Some(with_at)),
        })
    }

    /// An error PostgreSQL's `PartitionBoundSpec` grammar action raises at
    /// byte `at`.
    fn hash_bound_error(
        at: usize,
        sqlstate: &'static str,
        message: core::fmt::Arguments<'_>,
    ) -> ParseError {
        ParseError {
            at,
            message: stack_format!(super::PARSE_MESSAGE_BYTES, "{}", message),
            sqlstate,
            cursor: Some(at),
            hint: None,
            near: None,
            detail: None,
        }
    }

    fn partition_by_clause(&mut self) -> Result<crate::sql::ast::PartitionBy<'a>, ParseError> {
        self.expect_ident("by")?;
        let strategy = if self.eat_ident("range")? {
            PartitionStrategy::Range
        } else if self.eat_ident("list")? {
            PartitionStrategy::List
        } else if self.eat_ident("hash")? {
            PartitionStrategy::Hash
        } else {
            return Err(self.syntax_error_here());
        };
        self.expect_op("(")?;
        let mut columns = ArenaList::new(self.arena);
        loop {
            // PostgreSQL accepts `(expression)` and function-call keys too;
            // pos3ql partitions only by columns and refuses the rest loudly.
            let at = self.peek_at;
            if self.peeked == Tok::Op("(") || self.peek_is_function_call()? {
                self.expression(0)?;
                let mut error =
                    ParseError::new(at, "partition keys that are expressions are not supported");
                error.sqlstate = crate::sql::eval::sqlstate::FEATURE_NOT_SUPPORTED;
                return Err(error);
            }
            let column = self.col_ident("partition key column")?;
            self.push(&mut columns, column)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(crate::sql::ast::PartitionBy {
            strategy,
            columns: columns.as_slice(),
        })
    }

    fn partition_bound_values(&mut self) -> Result<&'a [&'a Expr<'a>], ParseError> {
        self.expect_op("(")?;
        let mut values = ArenaList::new(self.arena);
        loop {
            let value = self.expression(0)?;
            self.push(&mut values, value)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(values.as_slice())
    }

    /// The rest of a `LIKE source [ { INCLUDING | EXCLUDING } option ]...`
    /// element, `LIKE` already consumed. `at` is how many columns precede it.
    fn like_clause(&mut self, at: usize) -> Result<LikeClause<'a>, ParseError> {
        let source = self.qual_name("source table name")?;
        let mut clause = LikeClause {
            at,
            source,
            defaults: false,
            constraints: false,
            indexes: false,
            identity: false,
            generated: false,
            storage: false,
            compression: false,
            comments: false,
            statistics: false,
        };
        loop {
            let including = if self.eat_ident("including")? {
                true
            } else if self.eat_ident("excluding")? {
                false
            } else {
                return Ok(clause);
            };
            match self.peeked {
                Tok::Ident("defaults") => clause.defaults = including,
                Tok::Ident("constraints") => clause.constraints = including,
                Tok::Ident("indexes") => clause.indexes = including,
                Tok::Ident("identity") => clause.identity = including,
                Tok::Ident("generated") => clause.generated = including,
                Tok::Ident("storage") => clause.storage = including,
                Tok::Ident("compression") => clause.compression = including,
                Tok::Ident("comments") => clause.comments = including,
                Tok::Ident("statistics") => clause.statistics = including,
                Tok::Ident("all") => {
                    clause.defaults = including;
                    clause.constraints = including;
                    clause.indexes = including;
                    clause.identity = including;
                    clause.generated = including;
                    clause.storage = including;
                    clause.compression = including;
                    clause.comments = including;
                    clause.statistics = including;
                }
                _ => return Err(self.syntax_error_here()),
            }
            self.advance()?;
        }
    }

    /// Parses a parenthesized, comma-separated column-name list.
    pub(super) fn column_name_list(&mut self) -> Result<&'a [&'a str], ParseError> {
        self.expect_op("(")?;
        let mut columns: [&'a str; MAX_INDEX_COLS] = [""; MAX_INDEX_COLS];
        let mut k = 0;
        loop {
            if k == MAX_INDEX_COLS {
                return Err(self.limit("constraint column list", MAX_INDEX_COLS));
            }
            columns[k] = self.col_ident("column name")?;
            k += 1;
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        self.arena_slice(&columns[..k])
    }

    /// The constraint clauses written after a column's type in CREATE TABLE
    /// and ALTER TABLE ... ADD COLUMN. CHECK and REFERENCES, and UNIQUE and
    /// PRIMARY KEY unless `compact_keys` allows the unnamed immediate form to
    /// stay a column flag, are appended to `constraints` naming `column`.
    pub(super) fn column_clauses(
        &mut self,
        column: &'a str,
        table: &str,
        compact_keys: bool,
        constraints: &mut ArenaList<'a, TableConstraint<'a>>,
        collation: Option<(crate::sql::ast::ParsedCollation<'a>, SourcePosition)>,
    ) -> Result<ColumnClauses<'a>, ParseError> {
        let mut clauses = ColumnClauses {
            collation,
            not_null: false,
            not_null_name: None,
            not_null_inheritable: true,
            unique: false,
            primary: false,
            default: None,
            default_text: None,
            generated_text: None,
            generated_kind: crate::storage::Generation::Virtual,
            identity: None,
        };
        let mut null_clause = None;
        // An attribute before any constraint has nothing to apply to.
        self.column_constraint_attributes(ColumnAttributeTarget::None)?;
        loop {
            let constraint_at = self.peek_at;
            let source_position = SourcePosition::new(Some(constraint_at));
            // Column-level constraints may carry their own CONSTRAINT name.
            let name = if self.eat_ident("constraint")? {
                Some(self.col_ident("constraint name")?)
            } else {
                None
            };
            if name.is_none() && self.eat_ident("collate")? {
                if clauses.collation.is_some() {
                    return Err(ParseError {
                        cursor: Some(constraint_at),
                        ..self.err_here("multiple COLLATE clauses not allowed")
                    });
                }
                clauses.collation = Some((self.collation_name()?, source_position));
                continue;
            }
            if self.eat_ident("not")? {
                self.expect_ident("null")?;
                if null_clause == Some(false) {
                    return Err(self.conflicting_null_declarations(constraint_at, column, table));
                }
                let inheritable = if self.eat_ident("no")? {
                    self.expect_ident("inherit")?;
                    false
                } else {
                    true
                };
                // A repeated NOT NULL must agree with the first
                // (`transformColumnDefinition`).
                if clauses.not_null {
                    if let (Some(previous), Some(name)) = (clauses.not_null_name, name)
                        && previous != name
                    {
                        let mut error = ParseError::new(constraint_at, "");
                        error.message = stack_format!(
                            PARSE_MESSAGE_BYTES,
                            "conflicting not-null constraint names \"{}\" and \"{}\"",
                            previous,
                            name
                        );
                        error.sqlstate = sqlstate::INTERNAL_ERROR;
                        return Err(error);
                    }
                    if clauses.not_null_inheritable != inheritable {
                        let mut error = ParseError::new(constraint_at, "");
                        error.message = stack_format!(
                            PARSE_MESSAGE_BYTES,
                            "conflicting NO INHERIT declarations for not-null constraints on column \"{}\"",
                            column
                        );
                        return Err(error);
                    }
                }
                null_clause = Some(true);
                clauses.not_null = true;
                clauses.not_null_inheritable = inheritable;
                if let Some(name) = name {
                    clauses.not_null_name = Some(name);
                }
            } else if self.eat_ident("null")? {
                if null_clause == Some(true) {
                    return Err(self.conflicting_null_declarations(constraint_at, column, table));
                }
                null_clause = Some(false);
                clauses.not_null = false;
            } else if self.eat_ident("default")? {
                let start = self.peek_at;
                clauses.default = Some(self.column_default_expression()?);
                clauses.default_text = Some(self.text[start..self.peek_at].trim_end());
            } else if self.eat_ident("unique")? {
                let nulls_not_distinct = self.unique_nulls_not_distinct()?;
                let (timing, _) = self.column_constraint_attributes(ColumnAttributeTarget::Key)?;
                // A named or deferrable single-column constraint needs a
                // durable key object; only the default unnamed form can use
                // the compact column flag.
                if compact_keys && name.is_none() && !timing.is_deferrable() && !nulls_not_distinct
                {
                    clauses.unique = true;
                } else {
                    let columns = self.arena_slice(&[column])?;
                    self.push(
                        constraints,
                        TableConstraint::Unique {
                            source_position,
                            name,
                            columns,
                            timing,
                            nulls_not_distinct,
                        },
                    )?;
                }
            } else if self.eat_ident("primary")? {
                self.expect_ident("key")?;
                let (timing, _) = self.column_constraint_attributes(ColumnAttributeTarget::Key)?;
                // PRIMARY KEY implies NOT NULL; attaching the key sets it,
                // but a `LIKE` copy reads the flag, so set it here.
                clauses.not_null = true;
                if compact_keys && name.is_none() && !timing.is_deferrable() {
                    clauses.primary = true;
                    clauses.unique = true;
                } else {
                    let columns = self.arena_slice(&[column])?;
                    self.push(
                        constraints,
                        TableConstraint::PrimaryKey {
                            source_position,
                            name,
                            columns,
                            timing,
                        },
                    )?;
                }
            } else if self.eat_ident("check")? {
                let constraint =
                    self.check_constraint(name, source_position, ConstraintSite::Column)?;
                self.push(constraints, constraint)?;
            } else if self.eat_ident("references")? {
                let child = self.arena_slice(&[column])?;
                let constraint =
                    self.references_tail(name, source_position, child, ConstraintSite::Column)?;
                self.push(constraints, constraint)?;
            } else if self.eat_ident("generated")? {
                match self.generated_clause()? {
                    crate::sql::ast::ColGen::Generated(text, kind) => {
                        clauses.generated_text = Some(text);
                        clauses.generated_kind = kind;
                    }
                    crate::sql::ast::ColGen::Identity(spec) => clauses.identity = Some(spec),
                }
            } else if name.is_some() {
                return Err(self.syntax_error_here());
            } else {
                return Ok(clauses);
            }
            // Attributes after a constraint that takes none are misplaced;
            // a key, CHECK or REFERENCES has consumed its own.
            self.column_constraint_attributes(ColumnAttributeTarget::None)?;
        }
    }

    /// The attribute elements PostgreSQL allows after a column constraint
    /// (`DEFERRABLE`, `INITIALLY ...`, `[NOT] ENFORCED`), applied to the
    /// constraint before them as its parse analysis does, with the same
    /// errors at the offending attribute. The grammar accepts any sequence,
    /// so these errors wait until the whole statement has parsed.
    fn column_constraint_attributes(
        &mut self,
        target: ColumnAttributeTarget,
    ) -> Result<(ConstraintTiming, ConstraintValidation), ParseError> {
        let defers = matches!(
            target,
            ColumnAttributeTarget::Key | ColumnAttributeTarget::ForeignKey
        );
        let enforces = matches!(
            target,
            ColumnAttributeTarget::Check | ColumnAttributeTarget::ForeignKey
        );
        let mut saw_deferrability = false;
        let mut deferrable = false;
        let mut saw_initially = false;
        let mut initially_deferred = false;
        let mut saw_enforced = false;
        let mut enforced = true;
        loop {
            let at = self.peek_at;
            let misplaced = |clause: &str| {
                let mut error = positioned_syntax_error(at, "");
                error.message = stack_format!(PARSE_MESSAGE_BYTES, "misplaced {} clause", clause);
                error
            };
            if self.eat_ident("deferrable")? {
                if !defers {
                    self.analysis_error(misplaced("DEFERRABLE"))?;
                }
                if saw_deferrability {
                    self.analysis_error(multiple_deferrability(at))?;
                }
                saw_deferrability = true;
                deferrable = true;
            } else if self.peeked == Tok::Ident("not")
                && matches!(self.lookahead(1)?, Tok::Ident("deferrable" | "enforced"))
            {
                self.expect_ident("not")?;
                if self.eat_ident("deferrable")? {
                    if !defers {
                        self.analysis_error(misplaced("NOT DEFERRABLE"))?;
                    }
                    if saw_deferrability {
                        self.analysis_error(multiple_deferrability(at))?;
                    }
                    saw_deferrability = true;
                    deferrable = false;
                    if saw_initially && initially_deferred {
                        self.analysis_error(deferred_not_deferrable(at))?;
                    }
                } else {
                    self.expect_ident("enforced")?;
                    if !enforces {
                        self.analysis_error(misplaced("NOT ENFORCED"))?;
                    }
                    if saw_enforced {
                        self.analysis_error(multiple_enforcement(at))?;
                    }
                    saw_enforced = true;
                    enforced = false;
                }
            } else if self.eat_ident("initially")? {
                let deferred = if self.eat_ident("deferred")? {
                    true
                } else {
                    self.expect_ident("immediate")?;
                    false
                };
                if !defers {
                    self.analysis_error(misplaced(if deferred {
                        "INITIALLY DEFERRED"
                    } else {
                        "INITIALLY IMMEDIATE"
                    }))?;
                }
                if saw_initially {
                    self.analysis_error(positioned_syntax_error(
                        at,
                        "multiple INITIALLY IMMEDIATE/DEFERRED clauses not allowed",
                    ))?;
                }
                saw_initially = true;
                initially_deferred = deferred;
                if deferred {
                    // INITIALLY DEFERRED alone implies DEFERRABLE.
                    if !saw_deferrability {
                        deferrable = true;
                    } else if !deferrable {
                        self.analysis_error(deferred_not_deferrable(at))?;
                    }
                }
            } else if self.eat_ident("enforced")? {
                if !enforces {
                    self.analysis_error(misplaced("ENFORCED"))?;
                }
                if saw_enforced {
                    self.analysis_error(multiple_enforcement(at))?;
                }
                saw_enforced = true;
                enforced = true;
            } else {
                break;
            }
        }
        let timing = if deferrable {
            ConstraintTiming::Deferrable(if initially_deferred {
                ConstraintMode::Deferred
            } else {
                ConstraintMode::Immediate
            })
        } else {
            ConstraintTiming::NotDeferrable
        };
        let validation = if enforced {
            ConstraintValidation::EnforcedValidated
        } else {
            ConstraintValidation::NotEnforced
        };
        Ok((timing, validation))
    }

    /// A table-level PRIMARY KEY / UNIQUE / CHECK / NOT NULL / FOREIGN KEY
    /// constraint.
    pub(super) fn table_constraint(
        &mut self,
        name: Option<&'a str>,
        source_position: SourcePosition,
        site: ConstraintSite,
    ) -> Result<TableConstraint<'a>, ParseError> {
        if self.eat_ident("primary")? {
            self.expect_ident("key")?;
            let columns = self.column_name_list()?;
            let timing = self.constraint_timing(ConstraintAttributeRules::PRIMARY_KEY)?;
            Ok(TableConstraint::PrimaryKey {
                source_position,
                name,
                columns,
                timing,
            })
        } else if self.eat_ident("unique")? {
            let nulls_not_distinct = self.unique_nulls_not_distinct()?;
            let columns = self.column_name_list()?;
            let timing = self.constraint_timing(ConstraintAttributeRules::UNIQUE)?;
            Ok(TableConstraint::Unique {
                source_position,
                name,
                columns,
                timing,
                nulls_not_distinct,
            })
        } else if self.eat_ident("check")? {
            self.check_constraint(name, source_position, site)
        } else if self.eat_ident("exclude")? {
            self.exclusion_constraint(name, source_position)
        } else if self.eat_ident("not")? {
            self.expect_ident("null")?;
            let column = self.col_ident("column name")?;
            let attributes = self.constraint_attributes(ConstraintAttributeRules::NOT_NULL)?;
            Ok(TableConstraint::NotNull {
                source_position,
                name,
                column,
                // Only an added constraint stays not valid.
                not_valid: site == ConstraintSite::AlterTable
                    && attributes.validation == ConstraintValidation::EnforcedNotValid,
                no_inherit: attributes.no_inherit,
            })
        } else {
            self.expect_ident("foreign")?;
            self.expect_ident("key")?;
            let columns = self.column_name_list()?;
            self.expect_ident("references")?;
            self.references_tail(name, source_position, columns, site)
        }
    }

    pub(super) fn unique_nulls_not_distinct(&mut self) -> Result<bool, ParseError> {
        if !self.eat_ident("nulls")? {
            return Ok(false);
        }
        let not_distinct = self.eat_ident("not")?;
        self.expect_ident("distinct")?;
        Ok(not_distinct)
    }

    /// An index access method name after `USING`.
    fn index_access_method(&mut self) -> Result<IndexAccessMethod, ParseError> {
        let method = self.any_ident("index access method")?;
        Ok(if method.eq_ignore_ascii_case("btree") {
            IndexAccessMethod::Btree
        } else if method.eq_ignore_ascii_case("hash") {
            IndexAccessMethod::Hash
        } else if method.eq_ignore_ascii_case("brin") {
            IndexAccessMethod::Brin
        } else if method.eq_ignore_ascii_case("gist") {
            IndexAccessMethod::Gist
        } else if method.eq_ignore_ascii_case("gin") {
            IndexAccessMethod::Gin
        } else if method.eq_ignore_ascii_case("spgist") {
            IndexAccessMethod::SpGist
        } else {
            return Err(ParseError {
                at: self.peek_at,
                message: stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "index access method \"{}\" is not supported",
                    method
                ),
                sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            });
        })
    }

    fn exclusion_constraint(
        &mut self,
        name: Option<&'a str>,
        source_position: SourcePosition,
    ) -> Result<TableConstraint<'a>, ParseError> {
        let method = if self.eat_ident("using")? {
            self.index_access_method()?
        } else {
            IndexAccessMethod::Btree
        };
        self.expect_op("(")?;
        let mut elements = ArenaList::new(self.arena);
        loop {
            let key = self.exclusion_element()?;
            self.expect_ident("with")?;
            let operator = if self.eat_ident("operator")? {
                // `OPERATOR(op)` and `OPERATOR(pg_catalog.op)` name the
                // operator explicitly.
                self.expect_op("(")?;
                if let Tok::Ident(schema) = self.peeked {
                    if !schema.eq_ignore_ascii_case("pg_catalog") {
                        let mut error = self
                            .err_here("exclusion operators outside pg_catalog are not supported");
                        error.sqlstate = sqlstate::FEATURE_NOT_SUPPORTED;
                        return Err(error);
                    }
                    self.advance()?;
                    self.expect_op(".")?;
                }
                let operator = self.any_op_token()?;
                self.expect_op(")")?;
                operator
            } else {
                self.any_op_token()?
            };
            self.push(
                &mut elements,
                crate::sql::ast::ExclusionElementSpec { key, operator },
            )?;
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        let (predicate, predicate_text) = if self.eat_ident("where")? {
            self.expect_op("(")?;
            let start = self.peek_at;
            let expression = self.expression(0)?;
            let text = self.arena_str(self.text[start..self.peek_at].trim_end())?;
            self.expect_op(")")?;
            (Some(expression), Some(text))
        } else {
            (None, None)
        };
        let timing = self.constraint_timing(ConstraintAttributeRules::EXCLUDE)?;
        Ok(TableConstraint::Exclusion {
            source_position,
            name,
            method,
            elements: elements.as_slice(),
            predicate,
            predicate_text,
            timing,
        })
    }

    /// PostgreSQL's `index_elem` inside `EXCLUDE (...)`: a column, a
    /// function call (`func_expr_windowless`) or a parenthesized expression,
    /// then the optional collation, operator class and ordering.
    fn exclusion_element(&mut self) -> Result<crate::sql::ast::IndexColumn<'a>, ParseError> {
        let start = self.peek_at;
        let (expression, expression_text) = if self.eat_op("(")? {
            let inner = self.peek_at;
            let expression = self.expression(0)?;
            let text = self.text[inner..self.peek_at].trim_end();
            self.expect_op(")")?;
            (expression, index_expression_source(expression, text))
        } else if matches!(self.lookahead(1)?, Tok::Op("(" | ".")) {
            let expression = self.prefix()?;
            if !matches!(expression, Expr::Call { .. } | Expr::Cast { .. }) {
                return Err(self.syntax_error_here());
            }
            (expression, self.text[start..self.peek_at].trim_end())
        } else {
            let name = self.col_ident("exclusion column")?;
            let expression = self.arena_expr(Expr::Column {
                qualifier: None,
                name,
            })?;
            (expression, name)
        };
        let column = match expression {
            Expr::Column {
                qualifier: None,
                name,
            } => Some(*name),
            _ => None,
        };
        let collation = if self.eat_ident("collate")? {
            Some(self.collation_name()?)
        } else {
            None
        };
        let operator_class = match self.peeked {
            Tok::Ident(word)
                if !["with", "asc", "desc", "nulls"]
                    .iter()
                    .any(|keyword| word.eq_ignore_ascii_case(keyword)) =>
            {
                Some(self.qual_name("operator class")?)
            }
            _ => None,
        };
        let (descending, ordering_specified) = if self.eat_ident("asc")? {
            (false, true)
        } else if self.eat_ident("desc")? {
            (true, true)
        } else {
            (false, false)
        };
        let nulls_order_specified = self.eat_ident("nulls")?;
        let nulls_first = if nulls_order_specified {
            if self.eat_ident("first")? {
                true
            } else {
                self.expect_ident("last")?;
                false
            }
        } else {
            descending
        };
        Ok(crate::sql::ast::IndexColumn {
            column,
            expression,
            expression_text,
            collation,
            operator_class,
            operator_class_options: crate::sql::ast::IndexOperatorClassOptions::DEFAULT,
            descending,
            ordering_specified,
            nulls_first,
            nulls_order_specified,
        })
    }

    /// A CHECK (predicate): captures the predicate's source text for durable
    /// storage alongside the parsed expression.
    fn check_constraint(
        &mut self,
        name: Option<&'a str>,
        source_position: SourcePosition,
        site: ConstraintSite,
    ) -> Result<TableConstraint<'a>, ParseError> {
        self.expect_op("(")?;
        let start = self.peek_at;
        let expression = self.expression(0)?;
        let text = self.text[start..self.peek_at].trim_end();
        let text = self.arena_str(text)?;
        self.expect_op(")")?;
        // A column CHECK takes NO INHERIT only right after its predicate; a
        // table CHECK lists it among its other attributes.
        let (validation, no_inherit) = if site == ConstraintSite::Column {
            let no_inherit = self.check_no_inherit()?;
            let validation = self
                .column_constraint_attributes(ColumnAttributeTarget::Check)?
                .1;
            (validation, no_inherit)
        } else {
            let attributes = self.constraint_attributes(ConstraintAttributeRules::CHECK)?;
            (
                site.written_validation(attributes.validation),
                attributes.no_inherit,
            )
        };
        Ok(TableConstraint::Check {
            source_position,
            name,
            expression,
            text,
            validation,
            no_inherit,
        })
    }

    /// A column CHECK's optional `NO INHERIT`.
    fn check_no_inherit(&mut self) -> Result<bool, ParseError> {
        if !self.eat_ident("no")? {
            return Ok(false);
        }
        self.expect_ident("inherit")?;
        Ok(true)
    }

    /// The part of a FOREIGN KEY after `REFERENCES`: parent table, optional
    /// parent columns, and ON DELETE / ON UPDATE actions.
    fn references_tail(
        &mut self,
        name: Option<&'a str>,
        source_position: SourcePosition,
        columns: &'a [&'a str],
        site: ConstraintSite,
    ) -> Result<TableConstraint<'a>, ParseError> {
        let parent = self.qual_name("referenced table")?;
        let parent_cols = if self.peeked == Tok::Op("(") {
            self.column_name_list()?
        } else {
            &[]
        };
        let mut on_delete = FkAction::NoAction;
        let mut on_update = FkAction::NoAction;
        let mut delete_set_columns: &'a [&'a str] = &[];
        while self.peeked == Tok::Ident("on") {
            let on_at = self.peek_at;
            self.advance()?;
            let is_delete = if self.eat_ident("delete")? {
                true
            } else {
                self.expect_ident("update")?;
                false
            };
            let (action, set_columns) = self.fk_action()?;
            if is_delete {
                on_delete = action;
                delete_set_columns = set_columns;
            } else {
                if !set_columns.is_empty() {
                    return Err(ParseError {
                        at: on_at,
                        message: crate::util::StackStr::from_str(if action == FkAction::SetNull {
                            "a column list with SET NULL is only supported for ON DELETE actions"
                        } else {
                            "a column list with SET DEFAULT is only supported for ON DELETE actions"
                        }),
                        sqlstate: sqlstate::FEATURE_NOT_SUPPORTED,
                        cursor: Some(on_at),
                        hint: None,
                        near: None,
                        detail: None,
                    });
                }
                on_update = action;
            }
        }
        let (timing, validation) = if site == ConstraintSite::Column {
            self.column_constraint_attributes(ColumnAttributeTarget::ForeignKey)?
        } else {
            let attributes = self.constraint_attributes(ConstraintAttributeRules::FOREIGN_KEY)?;
            (
                attributes.timing,
                site.written_validation(attributes.validation),
            )
        };
        Ok(TableConstraint::ForeignKey {
            source_position,
            name,
            columns,
            parent,
            parent_cols,
            on_delete,
            delete_set_columns,
            on_update,
            timing,
            validation,
        })
    }

    /// `ALTER CONSTRAINT name ConstraintAttributeSpec`, after the name: the
    /// attributes it changes, an empty list changing none. `NOT VALID` is
    /// refused at the list's start, as PostgreSQL's grammar does.
    pub(super) fn alter_constraint_attributes(
        &mut self,
    ) -> Result<crate::sql::ast::ConstraintAlteration, ParseError> {
        let (bits, at) = self.constraint_attribute_bits()?;
        let has = |bit: u8| bits & bit != 0;
        if has(CAS_NOT_VALID) {
            let mut error = ParseError::new(at, "constraints cannot be altered to be NOT VALID");
            error.sqlstate = sqlstate::FEATURE_NOT_SUPPORTED;
            error.cursor = Some(at);
            return Err(error);
        }
        let alteration = crate::sql::ast::ForeignKeyConstraintAlteration {
            deferrable: if has(CAS_DEFERRABLE) || has(CAS_INITIALLY_DEFERRED) {
                Some(true)
            } else if has(CAS_NOT_DEFERRABLE) {
                Some(false)
            } else {
                None
            },
            initially: if has(CAS_INITIALLY_DEFERRED) {
                Some(ConstraintMode::Deferred)
            } else if has(CAS_INITIALLY_IMMEDIATE) {
                Some(ConstraintMode::Immediate)
            } else {
                None
            },
            enforced: if has(CAS_NOT_ENFORCED) {
                Some(false)
            } else if has(CAS_ENFORCED) {
                Some(true)
            } else {
                None
            },
            no_inherit: has(CAS_NO_INHERIT),
        };
        Ok(
            if alteration.no_inherit
                && alteration.deferrable.is_none()
                && alteration.initially.is_none()
                && alteration.enforced.is_none()
            {
                crate::sql::ast::ConstraintAlteration::NotNullInheritance { inherit: false }
            } else {
                crate::sql::ast::ConstraintAlteration::ForeignKey(alteration)
            },
        )
    }

    /// PostgreSQL's `ConstraintAttributeSpec`: the attribute keywords after a
    /// table constraint, checked for conflicts as the grammar does. Returns
    /// the `CAS_*` bits and where the list starts.
    fn constraint_attribute_bits(&mut self) -> Result<(u8, usize), ParseError> {
        let at = self.peek_at;
        let mut bits = 0u8;
        loop {
            let element_at = self.peek_at;
            let bit = if self.eat_ident("deferrable")? {
                CAS_DEFERRABLE
            } else if self.peeked == Tok::Ident("not")
                && matches!(
                    self.lookahead(1)?,
                    Tok::Ident("deferrable" | "valid" | "enforced")
                )
            {
                self.expect_ident("not")?;
                if self.eat_ident("deferrable")? {
                    CAS_NOT_DEFERRABLE
                } else if self.eat_ident("valid")? {
                    CAS_NOT_VALID
                } else {
                    self.expect_ident("enforced")?;
                    CAS_NOT_ENFORCED
                }
            } else if self.eat_ident("initially")? {
                if self.eat_ident("deferred")? {
                    CAS_INITIALLY_DEFERRED
                } else {
                    self.expect_ident("immediate")?;
                    CAS_INITIALLY_IMMEDIATE
                }
            } else if self.eat_ident("no")? {
                // `NO` starts only `NO INHERIT` here, as in the grammar.
                self.expect_ident("inherit")?;
                CAS_NO_INHERIT
            } else if self.eat_ident("enforced")? {
                CAS_ENFORCED
            } else {
                return Ok((bits, at));
            };
            let spec = bits | bit;
            let both = |pair: u8| spec & pair == pair;
            if both(CAS_NOT_DEFERRABLE | CAS_INITIALLY_DEFERRED) {
                return Err(positioned_syntax_error(
                    element_at,
                    "constraint declared INITIALLY DEFERRED must be DEFERRABLE",
                ));
            }
            if both(CAS_NOT_DEFERRABLE | CAS_DEFERRABLE)
                || both(CAS_INITIALLY_IMMEDIATE | CAS_INITIALLY_DEFERRED)
                || both(CAS_NOT_ENFORCED | CAS_ENFORCED)
            {
                return Err(positioned_syntax_error(
                    element_at,
                    "conflicting constraint properties",
                ));
            }
            bits = spec;
        }
    }

    /// A table constraint's attribute list, resolved for its kind as
    /// PostgreSQL's `processCASbits` does: an attribute the kind cannot carry
    /// fails at the start of the list.
    pub(super) fn constraint_attributes(
        &mut self,
        rules: ConstraintAttributeRules,
    ) -> Result<ConstraintAttributes, ParseError> {
        let (bits, at) = self.constraint_attribute_bits()?;
        let refuse = |attribute: &str| {
            let mut error = ParseError::new(at, "");
            error.message = stack_format!(
                PARSE_MESSAGE_BYTES,
                "{} constraints cannot be marked {}",
                rules.kind,
                attribute
            );
            error.sqlstate = sqlstate::FEATURE_NOT_SUPPORTED;
            error.cursor = Some(at);
            error
        };
        let has = |bit: u8| bits & bit != 0;
        if has(CAS_DEFERRABLE | CAS_INITIALLY_DEFERRED) && !rules.defer {
            return Err(refuse("DEFERRABLE"));
        }
        if has(CAS_NOT_VALID) && !rules.not_valid {
            return Err(refuse("NOT VALID"));
        }
        if has(CAS_NO_INHERIT) && !rules.no_inherit {
            return Err(refuse("NO INHERIT"));
        }
        if has(CAS_NOT_ENFORCED) && !rules.enforce {
            return Err(refuse("NOT ENFORCED"));
        }
        if has(CAS_ENFORCED) && !rules.enforce {
            return Err(refuse("ENFORCED"));
        }
        let timing = if has(CAS_DEFERRABLE | CAS_INITIALLY_DEFERRED) {
            ConstraintTiming::Deferrable(if has(CAS_INITIALLY_DEFERRED) {
                ConstraintMode::Deferred
            } else {
                ConstraintMode::Immediate
            })
        } else {
            ConstraintTiming::NotDeferrable
        };
        Ok(ConstraintAttributes {
            timing,
            // NOT ENFORCED also marks the constraint not validated.
            validation: if has(CAS_NOT_ENFORCED) {
                ConstraintValidation::NotEnforced
            } else if has(CAS_NOT_VALID) {
                ConstraintValidation::EnforcedNotValid
            } else {
                ConstraintValidation::EnforcedValidated
            },
            no_inherit: has(CAS_NO_INHERIT),
        })
    }

    /// A key constraint's attributes: only its deferral.
    pub(super) fn constraint_timing(
        &mut self,
        rules: ConstraintAttributeRules,
    ) -> Result<ConstraintTiming, ParseError> {
        Ok(self.constraint_attributes(rules)?.timing)
    }

    /// A referential action, with the column list `SET NULL` and `SET
    /// DEFAULT` may name.
    fn fk_action(&mut self) -> Result<(FkAction, &'a [&'a str]), ParseError> {
        if self.eat_ident("no")? {
            self.expect_ident("action")?;
            Ok((FkAction::NoAction, &[]))
        } else if self.eat_ident("restrict")? {
            Ok((FkAction::Restrict, &[]))
        } else if self.eat_ident("cascade")? {
            Ok((FkAction::Cascade, &[]))
        } else if self.eat_ident("set")? {
            let action = if self.eat_ident("null")? {
                FkAction::SetNull
            } else {
                self.expect_ident("default")?;
                FkAction::SetDefault
            };
            let columns = if self.peeked == Tok::Op("(") {
                self.column_name_list()?
            } else {
                &[]
            };
            Ok((action, columns))
        } else {
            Err(self.syntax_error_here())
        }
    }

    fn drop_table(&mut self) -> Result<Stmt<'a>, ParseError> {
        self.expect_ident("table")?;
        let (names, if_exists) = self.drop_targets("table name")?;
        let cascade = if self.eat_ident("cascade")? {
            true
        } else {
            let _ = self.eat_ident("restrict")?;
            false
        };
        Ok(Stmt::DropTable(DropTable {
            names,
            if_exists,
            cascade,
        }))
    }
}

/// The name `TypeNameToString` gives a type spelled by a keyword, as a
/// storage parameter value written as a type name reads.
fn keyword_type_name(word: &str) -> Option<&'static str> {
    Some(match word {
        "int" | "integer" => "pg_catalog.int4",
        "smallint" => "pg_catalog.int2",
        "bigint" => "pg_catalog.int8",
        "real" => "pg_catalog.float4",
        "float" => "pg_catalog.float8",
        "dec" | "decimal" | "numeric" => "pg_catalog.numeric",
        "boolean" => "pg_catalog.bool",
        "char" | "character" | "nchar" => "pg_catalog.bpchar",
        "varchar" => "pg_catalog.varchar",
        "bit" => "pg_catalog.bit",
        "time" => "pg_catalog.time",
        "timestamp" => "pg_catalog.timestamp",
        "interval" => "pg_catalog.interval",
        _ => return None,
    })
}
