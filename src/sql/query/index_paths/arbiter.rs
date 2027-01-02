//! Predicate proof for partial unique index inference. These are statement
//! expressions, so inference never substitutes selectivity estimates for
//! constants or uses the row proposed by INSERT.

use crate::mem::arena::{Arena, ArenaFull, ArenaList};
use crate::sql::ast::{BinaryOp, CallKind, Collation, Expr, UnaryOp, rewrite_expression};
use crate::sql::eval::{self, CatalogAccess, RoutineCallTarget, SqlError, sqlstate};
use crate::sql::exec::{CatalogCols, RowCtx, infer_routine_argument_oid, infer_type_res};
use crate::sql::types::{ArrElem, BtreeOperatorClass, ColType, Datum};
use crate::sql_err;
use crate::storage::RelationDefinition;

use super::Comparison;
use super::predicate::{self, ProofNode};

/// Gives target calls the same routine identities as the stored index
/// expressions. Resolve each call in the statement's typed relation scope.
pub(crate) fn bind_target_expression<'a>(
    expression: &'a Expr<'a>,
    scope: &CatalogCols<'_>,
    predicate: bool,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    use crate::sql::error_position;

    if let Some(subquery) = expression.first_subquery() {
        let context = if predicate {
            "index predicate"
        } else {
            "index expression"
        };
        return Err(error_position::at_node(
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "cannot use subquery in {}",
                context
            ),
            subquery,
        ));
    }
    let context = if predicate {
        "index predicates"
    } else {
        "index expressions"
    };

    struct BindError(SqlError);
    impl From<ArenaFull> for BindError {
        fn from(_: ArenaFull) -> Self {
            Self(eval::arena_full())
        }
    }

    fn bind<'a>(
        node: &'a Expr<'a>,
        scope: &CatalogCols<'_>,
        catalog: &dyn CatalogAccess,
        context: &str,
        arena: &'a Arena,
    ) -> Result<Option<&'a Expr<'a>>, BindError> {
        let Expr::Call {
            kind,
            bound_oid,
            name,
            args,
            argument_names,
            variadic,
            over,
            ..
        } = *node
        else {
            return Ok(None);
        };
        let illegal = |code, kind| {
            BindError(error_position::at_expression(
                sql_err!(code, "{} are not allowed in {}", kind, context),
                node,
            ))
        };
        if over.is_some() {
            return Err(illegal(sqlstate::WINDOWING_ERROR, "window functions"));
        }
        if kind != CallKind::Routine {
            if node.is_aggregate_use() {
                return Err(illegal(sqlstate::GROUPING_ERROR, "aggregate functions"));
            }
            return Ok(None);
        }
        let mut types = [0; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let Some(types) = types.get_mut(..args.len()) else {
            return Ok(None);
        };
        for (output, arg) in types.iter_mut().zip(args) {
            *output = infer_routine_argument_oid(arg, scope).map_err(BindError)?;
        }
        let resolved = catalog
            .resolve_routine_call(
                name,
                CallKind::Routine,
                bound_oid,
                argument_names,
                variadic,
                types,
            )
            .map_err(BindError)?;
        let (oid, aggregate, set_returning) = match resolved {
            Some(RoutineCallTarget::Builtin { oid, .. }) => {
                let signature = crate::sql::catalog::builtin_callable_by_oid(oid)
                    .expect("resolved builtin routine has a signature");
                (None, signature.kind == b'a', signature.returns_set)
            }
            Some(RoutineCallTarget::Stored { oid, .. }) => {
                let slot = scope
                    .storage
                    .routine_slot_by_oid(oid, scope.txid)
                    .expect("resolved user routine is visible");
                let kind = scope.storage.routine_for(slot, scope.txid).kind;
                (
                    Some(oid),
                    matches!(kind, crate::storage::RoutineKind::Aggregate(_)),
                    kind.is_set_returning(),
                )
            }
            _ => return Ok(None),
        };
        if aggregate {
            return Err(illegal(sqlstate::GROUPING_ERROR, "aggregate functions"));
        }
        if set_returning {
            return Err(illegal(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "set-returning functions",
            ));
        }
        if oid == bound_oid {
            return Ok(None);
        }
        let args = crate::sql::ast::rewrite_expressions(
            args,
            arena,
            &mut |child| bind(child, scope, catalog, context, arena),
            &mut false,
        )?;
        let mut call = *node;
        if let Expr::Call {
            args: inputs,
            bound_oid,
            ..
        } = &mut call
        {
            *inputs = args;
            *bound_oid = oid;
        }
        Ok(Some(arena.alloc(call)?))
    }

    let catalog = super::super::storage_catalog(scope.storage, arena, scope.txid);
    rewrite_expression(expression, arena, &mut |node| {
        bind(node, scope, &catalog, context, arena)
    })
    .map_err(|BindError(error)| error)
}

pub(crate) fn same_expression(
    stored: &Expr<'_>,
    target: &Expr<'_>,
    definition: RelationDefinition<'_>,
) -> bool {
    let mut resolve = |expression: &Expr<'_>| match expression {
        Expr::Column { name, .. } | Expr::SchemaColumn { name, .. } => {
            definition.column_index(name)
        }
        _ => None,
    };
    super::super::scan::index_expression_matches_with_call_names(
        stored,
        target,
        definition,
        &mut resolve,
        |left, right| {
            // User routines have OIDs here. Catalog routines can be spelled
            // with or without the explicit pg_catalog qualifier.
            left.strip_prefix("pg_catalog.").unwrap_or(left)
                == right.strip_prefix("pg_catalog.").unwrap_or(right)
        },
    )
}

#[derive(Clone, Copy)]
enum Condition<'a> {
    True,
    Never,
    Unknown(i32),
    Atom(&'a Expr<'a>),
    NullTest {
        key: &'a Expr<'a>,
        negated: bool,
    },
    Comparison {
        key: &'a Expr<'a>,
        key_type: ColType,
        operator: Comparison,
        value: Datum<'a>,
        collation: Collation,
    },
    And(&'a [Condition<'a>]),
    Or(&'a [Condition<'a>]),
}

impl Condition<'_> {
    fn scalar_qualification(self) -> Self {
        match self {
            Self::Comparison {
                value: Datum::Null, ..
            } => Self::Unknown(crate::sql::types::oid::BOOL),
            other => other,
        }
    }
}

impl<'a> ProofNode<'a> for Condition<'a> {
    fn parts(&self, _: &'a Arena) -> Result<Option<(bool, &'a [Self])>, SqlError> {
        Ok(match *self {
            Self::And(parts) => Some((true, parts)),
            Self::Or(parts) => Some((false, parts)),
            _ => None,
        })
    }
}

/// The clause is classified once, even when it matches several indexes.
#[derive(Clone, Copy)]
pub(crate) struct InferencePredicate<'a> {
    condition: Condition<'a>,
}

impl<'a> InferencePredicate<'a> {
    pub(crate) fn prepare(
        expression: Option<&'a Expr<'a>>,
        scope: &CatalogCols<'_>,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let condition = match expression {
            None => Condition::True,
            Some(expression) => {
                let catalog = super::super::storage_catalog(scope.storage, arena, scope.txid);
                let expression = eval::fold_constants_in_scope(expression, arena, &catalog, scope)?;
                Conditions { scope, arena }.read(expression)?
            }
        };
        Ok(Self { condition })
    }

    pub(crate) fn prepare_stored(
        expression: &'a Expr<'a>,
        scope: &CatalogCols<'_>,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let mut predicate = Self::prepare(Some(expression), scope, arena)?;
        // CREATE INDEX coerces its predicate to boolean. ON CONFLICT's
        // inference expression can still contain an untyped NULL.
        if matches!(predicate.condition, Condition::Unknown(_)) {
            predicate.condition = Condition::Unknown(crate::sql::types::oid::BOOL);
        }
        Ok(predicate)
    }

    pub(crate) fn implies(
        self,
        required: Self,
        scope: &CatalogCols<'_>,
        arena: &'a Arena,
    ) -> Result<bool, SqlError> {
        if matches!(required.condition, Condition::True) {
            return Ok(true);
        }
        let conditions = Conditions { scope, arena };
        predicate::prove(
            &required.condition,
            &self.condition,
            &|predicate, clause| conditions.atom_proves(*predicate, *clause),
            arena,
        )
    }
}

struct Conditions<'a, 'scope> {
    scope: &'scope CatalogCols<'scope>,
    arena: &'a Arena,
}

impl<'a> Conditions<'a, '_> {
    fn expression_type(&self, expression: &Expr<'_>) -> Result<Option<ColType>, SqlError> {
        let (oid, _) = infer_type_res(expression, self.scope)?;
        Ok(ColType::from_oid(oid).or_else(|| {
            self.scope
                .storage
                .domain_base_type_for_oid(oid, self.scope.txid)
        }))
    }

    fn constant(&self, expression: &'a Expr<'a>) -> Result<Option<Datum<'a>>, SqlError> {
        // Planning has already folded immutable expressions. A remaining
        // cast or call may use session state, so read only literal values
        // here.
        match expression {
            Expr::Collate { operand, .. } => return self.constant(operand),
            Expr::Cast {
                operand: Expr::Null,
                ..
            } => return Ok(Some(Datum::Null)),
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. }
            | Expr::Unary {
                operator: UnaryOp::Neg,
                operand: Expr::Int(_) | Expr::Float(_) | Expr::NumericLit(_),
                ..
            } => {}
            _ => return Ok(None),
        }
        let catalog =
            super::super::storage_catalog(self.scope.storage, self.arena, self.scope.txid);
        let value = eval::eval_full(
            expression,
            self.arena,
            eval::NO_PARAMS,
            &eval::NoColumns,
            &eval::EvalHooks {
                catalog: Some(&catalog),
                ..eval::NO_HOOKS
            },
        )?;
        Ok(Some(value))
    }

    fn read(&self, expression: &'a Expr<'a>) -> Result<Condition<'a>, SqlError> {
        let opaque = Condition::Atom(expression);
        match *expression {
            Expr::Binary {
                operator: operator @ (BinaryOp::And | BinaryOp::Or),
                ..
            } => {
                let mut parts = ArenaList::new(self.arena);
                self.collect(expression, operator, &mut parts)?;
                let parts = parts.as_slice();
                if operator == BinaryOp::And
                    && parts
                        .iter()
                        .any(|part| matches!(part, Condition::Never | Condition::Unknown(_)))
                {
                    return Ok(Condition::Never);
                }
                if operator == BinaryOp::Or
                    && parts.iter().any(|part| matches!(part, Condition::True))
                {
                    return Ok(Condition::True);
                }
                Ok(match parts {
                    [] if operator == BinaryOp::And => Condition::True,
                    [] => Condition::Never,
                    [condition] => *condition,
                    parts if operator == BinaryOp::And => Condition::And(parts),
                    parts => Condition::Or(parts),
                })
            }
            Expr::Binary {
                operator,
                left,
                right,
                ..
            } => {
                let Some(comparison) = Comparison::of(operator, true) else {
                    return Ok(opaque);
                };
                if let Some(value) = self.constant(right)? {
                    return Ok(self
                        .compare(left, operator, comparison, right, value)?
                        .map_or(opaque, Condition::scalar_qualification));
                }
                if let Some(value) = self.constant(left)? {
                    return Ok(self
                        .compare(right, operator, comparison.commuted(), left, value)?
                        .map_or(opaque, Condition::scalar_qualification));
                }
                Ok(opaque)
            }
            Expr::IsNull { operand, negated } => Ok(Condition::NullTest {
                key: operand,
                negated,
            }),
            Expr::InList {
                operand,
                list,
                negated,
                ..
            } if list.len() <= predicate::MAX_ARRAY => {
                let operator = if negated {
                    BinaryOp::NotEq
                } else {
                    BinaryOp::Eq
                };
                let comparison = if negated {
                    Comparison::Ne
                } else {
                    Comparison::Eq
                };
                if let [element] = list {
                    return match self.constant(element)? {
                        Some(value) => self
                            .compare(operand, operator, comparison, element, value)
                            .map(|condition| {
                                condition.map_or(opaque, Condition::scalar_qualification)
                            }),
                        None => Ok(opaque),
                    };
                }
                let Some(key_type) = self.expression_type(operand)? else {
                    return Ok(opaque);
                };
                let mut input_oids = [crate::sql::types::oid::UNKNOWN; predicate::MAX_ARRAY + 1];
                input_oids[0] = infer_type_res(operand, self.scope)?.0;
                for (oid, expression) in input_oids[1..].iter_mut().zip(list) {
                    if !matches!(expression, Expr::Str(_) | Expr::Null) {
                        *oid = infer_type_res(expression, self.scope)?.0;
                    }
                }
                let Ok(input_oid) = self
                    .scope
                    .storage
                    .select_common_type(&input_oids[..=list.len()], self.scope.txid)
                else {
                    return Ok(opaque);
                };
                let Some(input_type) = ColType::from_oid(input_oid) else {
                    return Ok(opaque);
                };
                let parts = self
                    .arena
                    .alloc_slice_with(list.len(), |_| Condition::Never)
                    .map_err(|_| eval::arena_full())?;
                for (part, expression) in parts.iter_mut().zip(list) {
                    let Some(value) = self.constant(expression)? else {
                        return Ok(opaque);
                    };
                    let value = eval::cast_to(value, input_type, self.arena)?;
                    let Some((key_type, value)) =
                        self.comparison_value(key_type, Some(input_type), value)?
                    else {
                        return Ok(opaque);
                    };
                    *part = Condition::Comparison {
                        key: self.comparison_key(operand, key_type)?,
                        key_type,
                        operator: comparison,
                        value,
                        collation: self.collation(operand, expression)?,
                    };
                }
                Ok(Self::list(parts, negated))
            }
            Expr::AnyAll {
                operand,
                operator,
                array,
                all,
                ..
            } => {
                let Some(comparison) = Comparison::of(operator, true) else {
                    return Ok(opaque);
                };
                let Some(key_type) = self.expression_type(operand)? else {
                    return Ok(opaque);
                };
                let Some(value) = self.constant(array)? else {
                    return Ok(opaque);
                };
                let value = if matches!(array, Expr::Str(_))
                    && let Some(element) = ArrElem::from_coltype(key_type)
                {
                    eval::cast_to(value, ColType::Array(element), self.arena)?
                } else {
                    value
                };
                let Datum::Array { element, raw } = value else {
                    return Ok(if value.is_null() {
                        Condition::Unknown(crate::sql::types::oid::BOOL)
                    } else {
                        opaque
                    });
                };
                let count = crate::sql::array::elements(raw, element).count();
                if count > predicate::MAX_ARRAY {
                    return Ok(opaque);
                }
                let collation = self.collation(operand, array)?;
                let parts = self
                    .arena
                    .alloc_slice_with(count, |_| Condition::Never)
                    .map_err(|_| eval::arena_full())?;
                for (part, value) in parts
                    .iter_mut()
                    .zip(crate::sql::array::elements(raw, element))
                {
                    let Some((key_type, value)) =
                        self.comparison_value(key_type, Some(element.to_coltype()), value)?
                    else {
                        return Ok(opaque);
                    };
                    *part = Condition::Comparison {
                        key: self.comparison_key(operand, key_type)?,
                        key_type,
                        operator: comparison,
                        value,
                        collation,
                    };
                }
                Ok(Self::list(parts, all))
            }
            Expr::Unary {
                operator: UnaryOp::Not,
                operand,
                ..
            } => match self.read(operand)? {
                Condition::NullTest { key, negated } => Ok(Condition::NullTest {
                    key,
                    negated: !negated,
                }),
                Condition::Comparison {
                    key,
                    key_type,
                    operator: Comparison::Eq,
                    value: Datum::Bool(value),
                    collation,
                } => Ok(Condition::Comparison {
                    key,
                    key_type,
                    operator: Comparison::Eq,
                    value: Datum::Bool(!value),
                    collation,
                }),
                Condition::Comparison {
                    key,
                    key_type,
                    operator,
                    value,
                    collation,
                } => Ok(Condition::Comparison {
                    key,
                    key_type,
                    operator: operator.negated(),
                    value,
                    collation,
                }),
                Condition::True => Ok(Condition::Never),
                Condition::Never => Ok(Condition::True),
                Condition::Unknown(_) => Ok(Condition::Unknown(crate::sql::types::oid::BOOL)),
                _ => Ok(opaque),
            },
            _ => Ok(match self.constant(expression)? {
                Some(Datum::Bool(true)) => Condition::True,
                Some(Datum::Bool(false)) => Condition::Never,
                Some(Datum::Null) => Condition::Unknown(if matches!(expression, Expr::Null) {
                    crate::sql::types::oid::UNKNOWN
                } else {
                    infer_type_res(expression, self.scope)?.0
                }),
                _ if self.expression_type(expression)? == Some(ColType::Bool) => {
                    Condition::Comparison {
                        key: expression,
                        key_type: ColType::Bool,
                        operator: Comparison::Eq,
                        value: Datum::Bool(true),
                        collation: Collation::None,
                    }
                }
                _ => opaque,
            }),
        }
    }

    fn list(parts: &'a [Condition<'a>], all: bool) -> Condition<'a> {
        match parts {
            [] if all => Condition::True,
            [] => Condition::Or(parts),
            [only] => *only,
            _ if all => Condition::And(parts),
            _ => Condition::Or(parts),
        }
    }

    fn collect(
        &self,
        expression: &'a Expr<'a>,
        operation: BinaryOp,
        parts: &mut ArenaList<'a, Condition<'a>>,
    ) -> Result<(), SqlError> {
        if let Expr::Binary {
            operator,
            left,
            right,
            ..
        } = *expression
            && operator == operation
        {
            self.collect(left, operation, parts)?;
            return self.collect(right, operation, parts);
        }
        let condition = self.read(expression)?;
        // Non-true constants cannot qualify an OR arm. True is the
        // identity of AND.
        if !matches!(
            (operation, condition),
            (BinaryOp::Or, Condition::Never | Condition::Unknown(_))
                | (BinaryOp::And, Condition::True)
        ) {
            parts.push(condition).map_err(|_| eval::arena_full())?;
        }
        Ok(())
    }

    fn compare(
        &self,
        key: &'a Expr<'a>,
        operator: BinaryOp,
        comparison: Comparison,
        expression: &'a Expr<'a>,
        value: Datum<'a>,
    ) -> Result<Option<Condition<'a>>, SqlError> {
        let Some(key_type) = self.expression_type(key)? else {
            return Ok(None);
        };
        let input_type = if matches!(expression, Expr::Str(_) | Expr::Null) {
            None
        } else {
            let Some(input_type) = self.expression_type(expression)? else {
                return Ok(None);
            };
            Some(input_type)
        };
        let Some((key_type, value)) = self.comparison_value(key_type, input_type, value)? else {
            return Ok(None);
        };
        // PostgreSQL folds comparisons of a boolean expression to its
        // truth value or its negation.
        if let Datum::Bool(value) = value
            && matches!(operator, BinaryOp::Eq | BinaryOp::NotEq)
        {
            return Ok(Some(Condition::Comparison {
                key,
                key_type,
                operator: Comparison::Eq,
                value: Datum::Bool(value == (operator == BinaryOp::Eq)),
                collation: Collation::None,
            }));
        }
        Ok(Some(Condition::Comparison {
            key: self.comparison_key(key, key_type)?,
            key_type,
            operator: comparison,
            value,
            collation: self.collation(key, expression)?,
        }))
    }

    /// A lossless widening of an integer key to numeric is represented by
    /// its input expression and numeric comparison type, regardless of
    /// whether the cast was written or inserted by analysis.
    fn comparison_key(
        &self,
        key: &'a Expr<'a>,
        key_type: ColType,
    ) -> Result<&'a Expr<'a>, SqlError> {
        if key_type == ColType::Numeric
            && let Expr::Cast {
                operand,
                type_mod: -1,
                ..
            } = key
            && self.expression_type(key)? == Some(ColType::Numeric)
            && matches!(
                self.expression_type(operand)?,
                Some(ColType::Int2 | ColType::Int4 | ColType::Int8)
            )
        {
            return Ok(operand);
        }
        Ok(key)
    }

    fn comparison_value(
        &self,
        key: ColType,
        input: Option<ColType>,
        value: Datum<'a>,
    ) -> Result<Option<(ColType, Datum<'a>)>, SqlError> {
        use ColType::{Date, Float4, Float8, Int2, Int4, Int8, Numeric, Text, Timestamp, Varchar};
        if BtreeOperatorClass::for_type(key).is_none() {
            return Ok(None);
        }
        let integer = |ctype| matches!(ctype, Int2 | Int4 | Int8);
        let text = |ctype| matches!(ctype, Text | Varchar);
        let (key, normalized) = match input {
            None if value.is_null() => (key, value),
            None => {
                let value = eval::cast_to(value, key, self.arena)?;
                return self.comparison_value(key, Some(key), value);
            }
            Some(input) if integer(key) && integer(input) => {
                (key, eval::cast_to(value, Int8, self.arena)?)
            }
            Some(Numeric) if integer(key) => (Numeric, value),
            Some(input) if key == Numeric && integer(input) => {
                (key, eval::cast_to(value, Numeric, self.arena)?)
            }
            Some(input)
                if matches!(key, Float4 | Float8)
                    && (matches!(input, Float4 | Float8 | Numeric) || integer(input)) =>
            {
                (key, eval::cast_to(value, Float8, self.arena)?)
            }
            Some(input)
                if input == key
                    || (text(key) && text(input))
                    || matches!((key, input), (Date, Timestamp) | (Timestamp, Date)) =>
            {
                (key, value)
            }
            // These operators do not share a comparison of the same key.
            Some(_) => return Ok(None),
        };
        Ok(Some((key, normalized)))
    }

    fn collation(&self, left: &'a Expr<'a>, right: &'a Expr<'a>) -> Result<Collation, SqlError> {
        let definition = self.scope.definition.unwrap_or(RelationDefinition::EMPTY);
        let row = RowCtx {
            def: definition,
            values: &[],
            alias: self.scope.alias,
            table_oid: None,
        };
        let catalog =
            super::super::storage_catalog(self.scope.storage, self.arena, self.scope.txid);
        eval::resolve_comparison_collation(left, right, &row, Some(&catalog))
    }

    fn same(&self, left: &Expr<'_>, right: &Expr<'_>) -> bool {
        let definition = self.scope.definition.unwrap_or(RelationDefinition::EMPTY);
        same_expression(left, right, definition)
    }

    fn atom_proves(
        &self,
        predicate: Condition<'a>,
        clause: Condition<'a>,
    ) -> Result<bool, SqlError> {
        Ok(match (predicate, clause) {
            (Condition::True, _) | (Condition::Never, Condition::Never) => true,
            (Condition::Unknown(left), Condition::Unknown(right)) => left == right,
            (Condition::Atom(left), Condition::Atom(right)) => self.same(left, right),
            (
                Condition::NullTest { key, negated },
                Condition::NullTest {
                    key: other,
                    negated: other_negated,
                },
            ) => negated == other_negated && self.same(key, other),
            (
                Condition::NullTest { key, negated: true },
                Condition::Comparison { key: other, .. },
            ) => self.same(key, other),
            (
                Condition::Comparison {
                    key,
                    key_type,
                    operator,
                    value,
                    collation,
                },
                Condition::Comparison {
                    key: other,
                    key_type: given_type,
                    operator: given,
                    value: given_value,
                    collation: given_collation,
                },
            ) if key_type == given_type
                && collation == given_collation
                && self.same(key, other) =>
            {
                // A strict comparison to a NULL array element cannot be
                // true. PostgreSQL uses that fact when both atoms compare
                // the same expression.
                if given_value.is_null() {
                    return Ok(true);
                }
                if value.is_null() {
                    return Ok(false);
                }
                let Some(test) = predicate::implication_test(given, operator) else {
                    return Ok(false);
                };
                test.holds(eval::compare_datums_collated(
                    self.scope.storage,
                    self.scope.txid,
                    collation,
                    &value,
                    &given_value,
                )?)
            }
            (
                Condition::NullTest { key, negated: true },
                Condition::Atom(Expr::Binary {
                    operator,
                    left,
                    right,
                    ..
                }),
            ) if Comparison::of(*operator, true).is_some() => {
                self.same(key, left) || self.same(key, right)
            }
            _ => false,
        })
    }
}
