//! Expression parsing: precedence climbing over the operators, and the prefix
//! forms every expression starts from.
//!
//! `expression` takes a minimum precedence and consumes operators at or above
//! it, so each level's associativity falls out of what it recurses with;
//! `prefix` handles everything an expression can begin with — a literal, a
//! column, a parenthesized expression or row, a CASE, a subquery, an array —
//! and the postfix forms (subscripts, field access, casts) that bind to it.

use crate::mem::arena::ArenaList;
use crate::sql::eval::sqlstate;
use crate::sql::lexer::Tok;

use super::{ParseError, Parser, is_base_prefixed, is_reserved_keyword};
use crate::sql::ast::{
    BinaryOp, CallKind, CastBinding, CastContext, Expr, SourcePosition, UnaryOp,
};
use crate::sql::types::ColType;

/// The SQL/JSON function whose `RETURNING` clause is parsed.
#[derive(Clone, Copy)]
enum SqlJsonReturning {
    /// `JSON_OBJECT`, `JSON_ARRAY` and their aggregates, whose `json`
    /// result is cast to the returned type.
    Constructor,
    Query,
    Serialize,
}

// Parsing bounds recursion; array dimensionality is checked when evaluated.
const MAX_ARRAY_BRACKET_NESTING: usize = 64;

impl<'a> Parser<'a> {
    fn between_comparisons(
        &self,
        source_position: SourcePosition,
        operand: &'a Expr<'a>,
        low: &'a Expr<'a>,
        high: &'a Expr<'a>,
        negated: bool,
    ) -> Result<&'a Expr<'a>, ParseError> {
        // PostgreSQL expands BETWEEN before operator/type analysis. Separate
        // expression identities preserve repeated volatile and subquery calls.
        // https://github.com/postgres/postgres/blob/REL_18_6/src/backend/parser/parse_expr.c#L1252
        let repeated = crate::sql::ast::duplicate_expression(operand, self.arena, &[])
            .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
        let lower = self.arena_expr(Expr::Binary {
            source_position,
            operator: if negated {
                BinaryOp::Lt
            } else {
                BinaryOp::GtEq
            },
            left: operand,
            right: low,
        })?;
        let upper = self.arena_expr(Expr::Binary {
            source_position,
            operator: if negated {
                BinaryOp::Gt
            } else {
                BinaryOp::LtEq
            },
            left: repeated,
            right: high,
        })?;
        self.arena_expr(Expr::Binary {
            source_position: source_position.expanded(),
            operator: if negated { BinaryOp::Or } else { BinaryOp::And },
            left: lower,
            right: upper,
        })
    }

    /// The optional `ESCAPE c` trailing a LIKE or SIMILAR TO pattern.
    fn escape_clause(&mut self) -> Result<Option<&'a Expr<'a>>, ParseError> {
        if self.eat_ident("escape")? {
            return Ok(Some(self.expression(5)?));
        }
        Ok(None)
    }

    /// Pratt expression parser.
    pub(crate) fn expression(&mut self, min_prec: u8) -> Result<&'a Expr<'a>, ParseError> {
        let primary_at = self.peek_at;
        let mut left = self.prefix()?;
        // PostgreSQL subscripts only column references, parameters and
        // parenthesized expressions: `f(x)[1]` and `ARRAY[1][1]` are syntax
        // errors that need `(f(x))[1]`.
        let mut subscriptable = self.parenthesized_primary == Some(primary_at)
            || matches!(
                left,
                Expr::Column { .. }
                    | Expr::SchemaColumn { .. }
                    | Expr::RoutineParam { .. }
                    | Expr::Param(_)
            );
        loop {
            let subscript_allowed = core::mem::take(&mut subscriptable);
            let token_at = self.peek_at;
            let source_position = SourcePosition::new(Some(token_at));
            // Postfix `::type` binds tightest.
            if self.peeked == Tok::Op("::") {
                self.advance()?;
                let (type_name, type_mod) = self.type_name_mod()?;
                if let Some(kind) = super::CatalogLiteralKind::for_cast(type_name) {
                    self.record_catalog_literal(left, kind)?;
                }
                left = self.arena_expr(Expr::Cast {
                    source_position,
                    binding: CastBinding::Resolve,
                    context: CastContext::Explicit,
                    operand: left,
                    type_name,
                    type_mod,
                })?;
                continue;
            }
            // `IS [NOT] NULL/TRUE/FALSE/UNKNOWN/DISTINCT FROM` binds looser than
            // arithmetic and comparison (like PostgreSQL), so it applies only at
            // the comparison precedence level and below — `1 - 2 IS NOT NULL` is
            // `(1 - 2) IS NOT NULL`. The boolean tests and DISTINCT FROM desugar
            // to `CASE`/`IS NULL` so they need no dedicated AST node.
            if min_prec <= 4 && self.peeked == Tok::Ident("is") {
                self.advance()?;
                let negated = self.eat_ident("not")?;
                let normalization_form = match self.peeked {
                    Tok::Ident(form @ ("nfc" | "nfd" | "nfkc" | "nfkd")) => {
                        self.advance()?;
                        Some(form)
                    }
                    _ => None,
                };
                if normalization_form.is_some() || self.peeked == Tok::Ident("normalized") {
                    self.expect_ident("normalized")?;
                    let form = self.arena_expr(Expr::Str(normalization_form.unwrap_or("nfc")))?;
                    left = self.plain_call("pg_catalog.is_normalized", &[left, form])?;
                    if negated {
                        left = self.arena_expr(Expr::Unary {
                            source_position,
                            operator: UnaryOp::Not,
                            operand: left,
                        })?;
                    }
                    continue;
                }
                if self.eat_ident("json")? {
                    let kind = if self.eat_ident("value")? {
                        "value"
                    } else if self.eat_ident("scalar")? {
                        "scalar"
                    } else if self.eat_ident("array")? {
                        "array"
                    } else if self.eat_ident("object")? {
                        "object"
                    } else {
                        "value"
                    };
                    let unique = if self.eat_ident("with")? {
                        self.expect_ident("unique")?;
                        self.eat_ident("keys")?;
                        true
                    } else if self.eat_ident("without")? {
                        self.expect_ident("unique")?;
                        self.eat_ident("keys")?;
                        false
                    } else {
                        false
                    };
                    let name = match (kind, unique) {
                        ("scalar", false) => "__is_json_scalar",
                        ("array", false) => "__is_json_array",
                        ("object", false) => "__is_json_object",
                        ("value", false) => "__is_json_value",
                        ("scalar", true) => "__is_json_scalar_unique",
                        ("array", true) => "__is_json_array_unique",
                        ("object", true) => "__is_json_object_unique",
                        ("value", true) => "__is_json_value_unique",
                        _ => unreachable!(),
                    };
                    left = self.arena_expr(Expr::Call {
                        kind: CallKind::SqlSyntax,
                        bound_oid: None,
                        bound_strict: None,
                        source_position,
                        name,
                        args: self.arena_slice(&[left])?,
                        argument_names: &[],
                        variadic: false,
                        star: false,
                        distinct: false,
                        order_by: &[],
                        over: None,
                        filter: None,
                    })?;
                    if negated {
                        left = self.arena_expr(Expr::Unary {
                            source_position,
                            operator: UnaryOp::Not,
                            operand: left,
                        })?;
                    }
                    continue;
                }
                if self.eat_ident("unknown")? {
                    // `x IS [NOT] UNKNOWN` -> CASE WHEN x IS [NOT] NULL THEN
                    // true ELSE false, which keeps PostgreSQL's boolean test.
                    let tested = self.arena_expr(Expr::IsNull {
                        operand: left,
                        negated,
                    })?;
                    let whens = self.arena_slice(&[(tested, &Expr::Bool(true))])?;
                    left = self.arena_expr(Expr::Case {
                        operand: None,
                        whens,
                        otherwise: Some(&Expr::Bool(false)),
                        origin: crate::sql::ast::CaseOrigin::UnknownTest { negated },
                    })?;
                    continue;
                }
                if self.eat_ident("null")? {
                    left = self.arena_expr(Expr::IsNull {
                        operand: left,
                        negated,
                    })?;
                    continue;
                }
                let is_true = self.eat_ident("true")?;
                if is_true || self.eat_ident("false")? {
                    // `x IS TRUE` -> CASE WHEN x THEN true ELSE false; IS FALSE
                    // tests `NOT x`; the NOT/negated flags flip the arms.
                    let cond = if is_true {
                        left
                    } else {
                        self.arena_expr(Expr::Unary {
                            source_position,
                            operator: UnaryOp::Not,
                            operand: left,
                        })?
                    };
                    let then_v = self.arena_expr(Expr::Bool(!negated))?;
                    let else_v = self.arena_expr(Expr::Bool(negated))?;
                    let whens = self.arena_slice(&[(cond, then_v)])?;
                    left = self.arena_expr(Expr::Case {
                        operand: None,
                        whens,
                        otherwise: Some(else_v),
                        origin: crate::sql::ast::CaseOrigin::BooleanTest {
                            value: is_true,
                            negated,
                        },
                    })?;
                    continue;
                }
                if self.eat_ident("distinct")? {
                    self.expect_ident("from")?;
                    let right = self.expression(5)?;
                    left = self.build_distinct_from(source_position, left, right, negated)?;
                    continue;
                }
                return Err(self.syntax_error_here());
            }
            // Array subscript `base[index]` or slice `base[lo:hi]` (1-based,
            // either slice bound optional: `[lo:]`, `[:hi]`, `[:]`).
            if subscript_allowed && self.peeked == Tok::Op("[") {
                self.advance()?;
                let lower = if self.peeked == Tok::Op(":") {
                    None
                } else {
                    Some(self.expression(0)?)
                };
                if self.peeked == Tok::Op(":") {
                    self.advance()?;
                    let upper = if self.peeked == Tok::Op("]") {
                        None
                    } else {
                        Some(self.expression(0)?)
                    };
                    self.expect_op("]")?;
                    left = self.arena_expr(Expr::Slice {
                        base: left,
                        lower,
                        upper,
                    })?;
                } else {
                    self.expect_op("]")?;
                    let index = lower.expect("non-slice subscript has an index");
                    left = self.arena_expr(Expr::Subscript { base: left, index })?;
                }
                // PostgreSQL's indirection continues with field selections:
                // `items[1].price`, `items[1].*`.
                while self.peeked == Tok::Op(".") {
                    self.advance()?;
                    if self.peeked == Tok::Op("*") {
                        self.advance()?;
                        left = self.arena_expr(Expr::Field {
                            base: left,
                            field: "*",
                        })?;
                        break;
                    }
                    let field = self.any_ident("field name")?;
                    left = self.arena_expr(Expr::Field { base: left, field })?;
                }
                subscriptable = true;
                continue;
            }
            if self.peeked == Tok::Ident("collate") {
                if self.stop_default_at_not_null && self.nesting == self.default_nesting {
                    return Ok(left);
                }
                self.advance()?;
                let collation = self.collation_name()?;
                left = self.arena_expr(Expr::Collate {
                    source_position,
                    operand: left,
                    collation,
                })?;
                continue;
            }
            // `expression AT TIME ZONE zone` — desugar to the equivalent
            // `timezone(zone, expression)` function. The zone binds tightly
            // (parsed above binary-operator precedence).
            if self.peeked == Tok::Ident("at") {
                self.advance()?;
                if self.peeked == Tok::Ident("local") {
                    self.advance()?;
                    left = self.arena_expr(Expr::Call {
                        kind: CallKind::Routine,
                        bound_oid: None,
                        bound_strict: None,
                        source_position,
                        name: "pg_catalog.timezone",
                        args: self.arena_slice(&[left])?,
                        argument_names: &[],
                        variadic: false,
                        star: false,
                        distinct: false,
                        order_by: &[],
                        over: None,
                        filter: None,
                    })?;
                    continue;
                }
                self.expect_ident("time")?;
                self.expect_ident("zone")?;
                let zone = self.expression(8)?;
                left = self.arena_expr(Expr::Call {
                    kind: CallKind::Routine,
                    bound_oid: None,
                    bound_strict: None,
                    source_position,
                    name: "pg_catalog.timezone",
                    args: self.arena_slice(&[zone, left])?,
                    argument_names: &[],
                    variadic: false,
                    star: false,
                    distinct: false,
                    order_by: &[],
                    over: None,
                    filter: None,
                })?;
                continue;
            }
            // `left OPERATOR([schema.]operator) right`: the explicit-operator syntax
            // psql uses (e.g. `OPERATOR(pg_catalog.~)`), at comparison
            // precedence.
            if min_prec <= 4 && self.peeked == Tok::Ident("operator") {
                self.advance()?;
                self.expect_op("(")?;
                let source = super::NamespaceSource {
                    start: self.peek_at,
                    end: self.lexer.token_end(),
                };
                let first = self.any_op_token()?;
                let mut schema = None;
                let mut operator = first;
                if self.eat_op(".")? {
                    self.record_namespace(source)?;
                    schema = Some(first);
                    operator = self.any_op_token()?;
                }
                self.expect_op(")")?;
                if matches!(
                    self.peeked,
                    Tok::Ident("any") | Tok::Ident("all") | Tok::Ident("some")
                ) {
                    let quantified = schema
                        .is_none_or(|schema| schema.eq_ignore_ascii_case("pg_catalog"))
                        .then(|| quantified_operator(operator))
                        .flatten();
                    let Some(quantified) = quantified else {
                        return Err(ParseError {
                            at: self.peek_at,
                            message: crate::stack_format!(
                                super::PARSE_MESSAGE_BYTES,
                                "quantified operator {} is not supported",
                                operator
                            ),
                            sqlstate: crate::sql::eval::sqlstate::FEATURE_NOT_SUPPORTED,
                            cursor: None,
                            hint: None,
                            near: None,
                            detail: None,
                        });
                    };
                    let all = self.peeked == Tok::Ident("all");
                    self.advance()?;
                    left = self.quantified_pattern(token_at, left, quantified, false, all)?;
                    continue;
                }
                let right = self.expression(5)?;
                left = self.build_operator(source_position, schema, operator, left, right)?;
                continue;
            }
            // IN / BETWEEN / LIKE / ILIKE, optionally NOT-prefixed. They
            // bind like comparisons (precedence 4).
            if min_prec <= 4 {
                if self.stop_default_at_not_null && self.peeked == Tok::Ident("not") {
                    let mut lookahead = self.lexer.clone();
                    if lookahead
                        .next_token()
                        .map_err(|error| ParseError::lexical(error, self.text))?
                        == Tok::Ident("null")
                    {
                        return Ok(left);
                    }
                }
                // A sublink is located at its keyword, NOT included.
                let keyword_at = self.peek_at;
                let negated = if self.peeked == Tok::Ident("not") {
                    self.advance()?;
                    // Infix NOT must introduce one of these forms.
                    if !matches!(
                        self.peeked,
                        Tok::Ident("in")
                            | Tok::Ident("between")
                            | Tok::Ident("like")
                            | Tok::Ident("ilike")
                            | Tok::Ident("similar")
                    ) {
                        return Err(self.syntax_error_here());
                    }
                    true
                } else {
                    false
                };
                if self.eat_ident("in")? {
                    self.expect_op("(")?;
                    if self.subquery_follows()? {
                        let select = self.query_select()?;
                        self.expect_op(")")?;
                        let boxed = self
                            .arena
                            .alloc(select)
                            .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
                        left = self.arena_expr_at(
                            Expr::InSubquery {
                                operand: left,
                                select: boxed,
                                negated,
                            },
                            keyword_at,
                        )?;
                        continue;
                    }
                    let mut list = ArenaList::new(self.arena);
                    loop {
                        let value = self.expression(0)?;
                        self.push(&mut list, value)?;
                        if !self.eat_op(",")? {
                            break;
                        }
                    }
                    self.expect_op(")")?;
                    left = self.arena_expr(Expr::InList {
                        source_position: SourcePosition::new(Some(keyword_at)),
                        operand: left,
                        list: list.as_slice(),
                        negated,
                    })?;
                    continue;
                }
                if self.eat_ident("between")? {
                    let left_operand = left;
                    // ASYMMETRIC is the default and says so explicitly.
                    let symmetric = if self.eat_ident("asymmetric")? {
                        false
                    } else {
                        self.eat_ident("symmetric")?
                    };
                    // Operands bind tighter than AND here.
                    let low = self.expression(5)?;
                    self.expect_ident("and")?;
                    let high = self.expression(5)?;
                    left = self.between_comparisons(
                        source_position,
                        left_operand,
                        low,
                        high,
                        negated,
                    )?;
                    if symmetric {
                        // `x BETWEEN SYMMETRIC a AND b` holds when x lies between
                        // the two bounds in either order, which is the pair of
                        // asymmetric tests — AND-ed for NOT BETWEEN, as negating
                        // the disjunction requires.
                        let duplicate = |expression| {
                            crate::sql::ast::duplicate_expression(expression, self.arena, &[])
                                .map_err(|_| self.arena_full("statement too large for SQL arena"))
                        };
                        let swapped = self.between_comparisons(
                            source_position,
                            duplicate(left_operand)?,
                            duplicate(high)?,
                            duplicate(low)?,
                            negated,
                        )?;
                        left = self.arena_expr(Expr::Binary {
                            source_position: source_position.expanded(),
                            operator: if negated { BinaryOp::And } else { BinaryOp::Or },
                            left,
                            right: swapped,
                        })?;
                    }
                    continue;
                }
                let ilike = self.peeked == Tok::Ident("ilike");
                if ilike || self.peeked == Tok::Ident("like") {
                    self.advance()?;
                    // `x LIKE ANY/ALL (array)` — quantified pattern match.
                    if matches!(
                        self.peeked,
                        Tok::Ident("any") | Tok::Ident("all") | Tok::Ident("some")
                    ) {
                        let all = self.peeked == Tok::Ident("all");
                        self.advance()?;
                        let operator = if ilike {
                            BinaryOp::ILike
                        } else {
                            BinaryOp::Like
                        };
                        left = self.quantified_pattern(token_at, left, operator, negated, all)?;
                        continue;
                    }
                    let pattern = self.expression(5)?;
                    let escape = self.escape_clause()?;
                    left = self.arena_expr(Expr::Like {
                        source_position,
                        operand: left,
                        pattern,
                        negated,
                        case_insensitive: ilike,
                        escape,
                    })?;
                    continue;
                }
                // `x SIMILAR TO p` — SQL regular expression; desugared to the
                // scalar `similar_to(x, p)` (NOT wraps it in a boolean negation).
                if self.peeked == Tok::Ident("similar") {
                    self.advance()?;
                    self.expect_ident("to")?;
                    // ANY, ALL and SOME are reserved: SIMILAR TO has no
                    // quantified form.
                    if matches!(
                        self.peeked,
                        Tok::Ident("any") | Tok::Ident("all") | Tok::Ident("some")
                    ) {
                        return Err(self.syntax_error_here());
                    }
                    let pattern = self.expression(5)?;
                    // The escape character rides along as a third argument.
                    let args = match self.escape_clause()? {
                        Some(escape) => self.arena_slice(&[left, pattern, escape])?,
                        None => self.arena_slice(&[left, pattern])?,
                    };
                    let call = self.arena_expr(Expr::Call {
                        kind: CallKind::SqlSyntax,
                        bound_oid: None,
                        bound_strict: None,
                        source_position,
                        name: crate::sql::parser::SIMILAR_TO,
                        args,
                        argument_names: &[],
                        variadic: false,
                        star: false,
                        distinct: false,
                        order_by: &[],
                        over: None,
                        filter: None,
                    })?;
                    // `NOT SIMILAR TO` is one operator (`!~`), unlike a
                    // written `NOT (x SIMILAR TO p)`.
                    left = if negated {
                        self.arena_expr(Expr::Unary {
                            source_position: source_position.expanded(),
                            operator: crate::sql::ast::UnaryOp::Not,
                            operand: call,
                        })?
                    } else {
                        call
                    };
                    continue;
                }
                if negated {
                    return Err(self.syntax_error_here());
                }
            }
            // `~~`, `!~~`, `~~*` and `!~~*` are the operators `LIKE`, `NOT
            // LIKE`, `ILIKE` and `NOT ILIKE` resolve to.
            if min_prec <= 4
                && let Tok::Op(o @ ("~~" | "!~~" | "~~*" | "!~~*")) = self.peeked
            {
                self.advance()?;
                let negated = o.starts_with('!');
                let operator = if o.ends_with('*') {
                    BinaryOp::ILike
                } else {
                    BinaryOp::Like
                };
                left = if matches!(
                    self.peeked,
                    Tok::Ident("any") | Tok::Ident("all") | Tok::Ident("some")
                ) {
                    let all = self.peeked == Tok::Ident("all");
                    self.advance()?;
                    self.quantified_pattern(token_at, left, operator, negated, all)?
                } else {
                    let pattern = self.expression(5)?;
                    self.arena_expr(Expr::Like {
                        source_position,
                        operand: left,
                        pattern,
                        negated,
                        case_insensitive: operator == BinaryOp::ILike,
                        escape: None,
                    })?
                };
                continue;
            }
            // POSIX regex match operators bind like comparisons.
            if min_prec <= 4
                && let Tok::Op(o @ ("~" | "!~" | "~*" | "!~*")) = self.peeked
            {
                self.advance()?;
                if matches!(
                    self.peeked,
                    Tok::Ident("any") | Tok::Ident("all") | Tok::Ident("some")
                ) {
                    let all = self.peeked == Tok::Ident("all");
                    self.advance()?;
                    let operator = if o.ends_with('*') {
                        BinaryOp::RegexIMatch
                    } else {
                        BinaryOp::RegexMatch
                    };
                    left =
                        self.quantified_pattern(token_at, left, operator, o.starts_with('!'), all)?;
                    continue;
                }
                let pattern = self.expression(5)?;
                left = self.arena_expr(Expr::Match {
                    source_position,
                    operand: left,
                    pattern,
                    negated: o.starts_with('!'),
                    case_insensitive: o.ends_with('*'),
                })?;
                continue;
            }
            let Some(operator) = self.peek_binary_op() else {
                if min_prec <= 5
                    && let Tok::Op(operator) = self.peeked
                    && is_operator_symbol(operator)
                    && operator != "=>"
                {
                    self.advance()?;
                    let right = self.expression(6)?;
                    left =
                        self.catalog_operator_expr(source_position, None, operator, left, right)?;
                    continue;
                }
                return Ok(left);
            };
            if operator.precedence() < min_prec {
                return Ok(left);
            }
            let operator_at = self.peek_at;
            self.advance()?;
            // Quantified comparison: `operand operator ANY/ALL (array)` or
            // `... (subquery)`.
            if matches!(
                self.peeked,
                Tok::Ident("any") | Tok::Ident("all") | Tok::Ident("some")
            ) {
                let all = self.peeked == Tok::Ident("all");
                self.advance()?;
                self.expect_op("(")?;
                if self.quantified_subquery_follows()? {
                    let select = self.query_select()?;
                    self.expect_op(")")?;
                    let boxed = self
                        .arena
                        .alloc(select)
                        .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
                    // `= ANY (sub)` is IN, as PostgreSQL's parser makes it
                    // and its deparser prints it. `<> ALL (sub)` stays an
                    // `ALL` comparison, which EXPLAIN and view definitions
                    // print as written; the rest quantify over the
                    // subquery's collected result column (same truth table
                    // as the array forms, per PostgreSQL).
                    left = if operator == BinaryOp::Eq && !all {
                        self.arena_expr_at(
                            Expr::InSubquery {
                                operand: left,
                                select: boxed,
                                negated: false,
                            },
                            operator_at,
                        )?
                    } else {
                        self.arena_expr_at(
                            Expr::QuantifiedSubquery {
                                operand: left,
                                operator,
                                select: boxed,
                                all,
                            },
                            operator_at,
                        )?
                    };
                    continue;
                }
                let array = self.expression(0)?;
                self.expect_op(")")?;
                left = self.arena_expr(Expr::AnyAll {
                    source_position: SourcePosition::new(Some(operator_at)),
                    operand: left,
                    operator,
                    array,
                    all,
                })?;
                continue;
            }
            let right = self.expression(operator.precedence() + 1)?;
            let right = self.row_subquery_operand(left, operator, right, operator_at)?;
            left = self.arena_expr(Expr::Binary {
                source_position,
                operator,
                left,
                right,
            })?;
        }
    }

    /// `(a, b) op (SELECT x, y ...)` compares a row constructor with the
    /// subquery's single row field by field: the subquery becomes a row of
    /// its fields, NULL for no row, and more than one row is an error.
    fn row_subquery_operand(
        &mut self,
        left: &'a Expr<'a>,
        operator: BinaryOp,
        right: &'a Expr<'a>,
        operator_at: usize,
    ) -> Result<&'a Expr<'a>, ParseError> {
        let Expr::Subquery(select) = right else {
            return Ok(right);
        };
        let Expr::Call { args, .. } = left else {
            return Ok(right);
        };
        if !left.is_row_constructor()
            || !matches!(
                operator,
                BinaryOp::Eq
                    | BinaryOp::NotEq
                    | BinaryOp::Lt
                    | BinaryOp::LtEq
                    | BinaryOp::Gt
                    | BinaryOp::GtEq
            )
        {
            return Ok(right);
        }
        let leaf = {
            let mut leaf = *select;
            while let Some(tree) = leaf.set_body {
                let mut node = tree;
                while let crate::sql::ast::SetTree::Op { left, .. } = node {
                    node = left;
                }
                let crate::sql::ast::SetTree::Select(first) = node else {
                    unreachable!("a set tree ends in a leaf")
                };
                leaf = first;
            }
            leaf
        };
        if leaf
            .items
            .iter()
            .all(|item| matches!(item, crate::sql::ast::SelectItem::Expr { .. }))
            && leaf.items.len() != args.len()
        {
            return Err(ParseError {
                at: operator_at,
                message: crate::util::StackStr::from_str(if leaf.items.len() < args.len() {
                    "subquery has too few columns"
                } else {
                    "subquery has too many columns"
                }),
                sqlstate: sqlstate::SYNTAX_ERROR,
                cursor: Some(operator_at),
                hint: None,
                near: None,
                detail: None,
            });
        }
        let arity = u8::try_from(args.len()).map_err(|_| self.err_here("row is too wide"))?;
        let record = self.arena_expr_at(Expr::RowSubquery { select, arity }, operator_at)?;
        let mut fields = ArenaList::new(self.arena);
        for index in 0..args.len() {
            let field = self.arena_expr(Expr::RecordFieldIndex {
                base: record,
                index: index as u16,
            })?;
            self.push(&mut fields, field)?;
        }
        let mut row = *left;
        if let Expr::Call { args, .. } = &mut row {
            *args = fields.as_slice();
        }
        self.arena_expr(row)
    }

    pub(super) fn collation_name(
        &mut self,
    ) -> Result<crate::sql::ast::ParsedCollation<'a>, ParseError> {
        use crate::sql::ast::{Collation, ParsedCollation, QualName};
        let source = super::NamespaceSource {
            start: self.peek_at,
            end: self.lexer.token_end(),
        };
        let first = self.any_ident("collation name")?;
        let mut schema = None;
        let mut name = first;
        if self.eat_op(".")? {
            self.record_namespace(source)?;
            schema = Some(first);
            name = self.any_ident("collation name")?;
        }
        let catalog = schema.is_none_or(|value| value.eq_ignore_ascii_case("pg_catalog"));
        if catalog && name.eq_ignore_ascii_case("c") {
            Ok(ParsedCollation::Builtin(Collation::C))
        } else if catalog && name.eq_ignore_ascii_case("posix") {
            Ok(ParsedCollation::Builtin(Collation::Posix))
        } else if catalog && name.eq_ignore_ascii_case("default") {
            Ok(ParsedCollation::Builtin(Collation::Default))
        } else if catalog && name.eq_ignore_ascii_case("ucs_basic") {
            Ok(ParsedCollation::Builtin(Collation::UcsBasic))
        } else if catalog && name.eq_ignore_ascii_case("pg_unicode_fast") {
            Ok(ParsedCollation::Builtin(Collation::PgUnicodeFast))
        } else {
            let name = self
                .arena
                .alloc(QualName { schema, name })
                .map(|name| &*name)
                .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
            Ok(ParsedCollation::Named(name))
        }
    }

    pub(super) fn prefix(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        let tok = self.peeked;
        let namespace_source = super::NamespaceSource {
            start: self.peek_at,
            end: self.lexer.token_end(),
        };
        match tok {
            Tok::Num(text) => {
                self.advance()?;
                // Base-prefixed literals (0x/0o/0b) are always integers; a plain
                // token is integral unless it has a decimal point or exponent.
                let prefixed = is_base_prefixed(text);
                let looks_integral = prefixed || !text.contains(['.', 'e', 'E']);
                if looks_integral && let Some(v) = crate::sql::eval::parse_int_literal(text) {
                    return self.arena_expr(Expr::Int(v));
                }
                // Decimal / exponent literals are NUMERIC in PostgreSQL; keep
                // the text and parse it exactly at eval time.
                self.arena_expr(Expr::NumericLit(text))
            }
            Tok::Str(s) => {
                let source_at = self.peek_at;
                self.advance()?;
                let expression = self.string_expression(s, source_at)?;
                self.record_string_literal(expression, namespace_source)?;
                Ok(expression)
            }
            Tok::Bit(s) => {
                self.advance()?;
                self.arena_expr(Expr::BitLit(s))
            }
            Tok::Param(n) => {
                let at = self.peek_at;
                self.advance()?;
                // PostgreSQL's `PARAM opt_indirection`: `$1.field`, `$1.*`.
                let positional = super::procedural_positional(n).or_else(|| {
                    // A cursor's or data change's query captures `$n` among
                    // the routine's variables.
                    super::positional_name(n).filter(|name| {
                        self.named_parameters.iter().any(|parameter| {
                            parameter.qualifier.is_none() && parameter.name == *name
                        })
                    })
                });
                let mut base = match positional {
                    // A cursor's query reads captured variables as
                    // parameters, `$n` among them.
                    Some(name) => match self.routine_parameter(name) {
                        Some((parameter, source)) => {
                            self.max_param = self.max_param.max(parameter);
                            self.arena_expr(Expr::RoutineParam {
                                qualifier: None,
                                name,
                                index: parameter,
                                source,
                            })?
                        }
                        None => self.arena_expr(Expr::Column {
                            qualifier: None,
                            name,
                        })?,
                    },
                    None => {
                        self.max_param = self.max_param.max(n);
                        self.first_param.get_or_insert((n, at));
                        if self.parameter_limit.is_some_and(|limit| n > limit) {
                            self.note_undefined_parameter(n, at);
                        }
                        self.arena_expr(Expr::Param(n))?
                    }
                };
                while self.peeked == Tok::Op(".") {
                    self.advance()?;
                    if self.peeked == Tok::Op("*") {
                        self.advance()?;
                        return self.arena_expr(Expr::Field { base, field: "*" });
                    }
                    let field = self.any_ident("field name")?;
                    base = self.arena_expr(Expr::Field { base, field })?;
                }
                Ok(base)
            }
            Tok::Op("(") => {
                let source_position_at = self.peek_at;
                self.advance()?;
                if self.subquery_follows()? {
                    let select = self.query_select()?;
                    self.expect_op(")")?;
                    let boxed = self
                        .arena
                        .alloc(select)
                        .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
                    self.parenthesized_primary = Some(source_position_at);
                    return self.arena_expr_at(Expr::Subquery(boxed), source_position_at);
                }
                let inner = self.expression(0)?;
                // A parenthesized comma list is either an OVERLAPS period pair
                // `(start, end) OVERLAPS (start, end)` (desugared to the internal
                // `overlaps(s1, e1, s2, e2)` call) or, in every other position,
                // an implicit row constructor equivalent to `ROW(...)`.
                let mut base = inner;
                if self.peeked == Tok::Op(",") {
                    let mut items = ArenaList::new(self.arena);
                    self.push(&mut items, inner)?;
                    while self.peeked == Tok::Op(",") {
                        self.advance()?;
                        let item = self.expression(0)?;
                        self.push(&mut items, item)?;
                    }
                    self.expect_op(")")?;
                    if self.peeked == Tok::Ident("overlaps") {
                        if items.len() != 2 {
                            return Err(self.err_here("OVERLAPS requires a (start, end) pair"));
                        }
                        self.advance()?;
                        self.expect_op("(")?;
                        let other_start = self.expression(0)?;
                        self.expect_op(",")?;
                        let other_end = self.expression(0)?;
                        self.expect_op(")")?;
                        return self.plain_call(
                            crate::sql::parser::OVERLAPS_PERIODS,
                            &[
                                items.as_slice()[0],
                                items.as_slice()[1],
                                other_start,
                                other_end,
                            ],
                        );
                    }
                    base = self.plain_call("row", items.as_slice())?;
                    // A bare row constructor is not a field-access target:
                    // PostgreSQL's grammar reaches `.field` through a
                    // parenthesized expression, so `(1,2).f1` is a syntax error
                    // while `((1,2)).f1` — where the outer parens make it one —
                    // is the spelling that works.
                    if self.peeked == Tok::Op(".") {
                        return Err(self.syntax_error_here());
                    }
                } else {
                    self.expect_op(")")?;
                }
                // `(expression).field` composite field access (chained), or
                // `(expression).*` record expansion. The star is carried as a
                // `Field` with the sentinel field name `*` (no real column can
                // be named that); `select_items` turns a top-level one into a
                // `RecordStar` item and every other position rejects it.
                while self.peeked == Tok::Op(".") {
                    self.advance()?;
                    if self.peeked == Tok::Op("*") {
                        self.advance()?;
                        return self.arena_expr(Expr::Field { base, field: "*" });
                    }
                    let field = self.any_ident("field name")?;
                    // A field of a bound procedural record variable is
                    // bound like `variable.field`, with the field's type.
                    if let Expr::RoutineParam {
                        qualifier: None,
                        name,
                        source: crate::sql::ast::ParameterSource::PlpgsqlCursor(_),
                        ..
                    } = base
                        && let Some((index, source)) = self.qualified_routine_parameter(name, field)
                    {
                        self.max_param = self.max_param.max(index);
                        base = self.arena_expr(Expr::RoutineParam {
                            qualifier: Some(name),
                            name: field,
                            index,
                            source,
                        })?;
                        continue;
                    }
                    base = self.arena_expr(Expr::Field { base, field })?;
                }
                // An implicit row `(1, 2)` is not a parenthesized expression.
                if core::ptr::eq(base, inner) || matches!(base, Expr::Field { .. }) {
                    self.parenthesized_primary = Some(source_position_at);
                }
                Ok(base)
            }
            // PostgreSQL's prefix arithmetic operators are spelled as the
            // functions they name, so they parse straight into those calls.
            Tok::Op("|/") | Tok::Op("||/") | Tok::Op("@") => {
                let operator = match self.peeked {
                    Tok::Op("|/") => UnaryOp::SquareRoot,
                    Tok::Op("||/") => UnaryOp::CubeRoot,
                    _ => UnaryOp::AbsoluteValue,
                };
                self.advance()?;
                // PostgreSQL puts "any other operator" below binary + - * /,
                // so `@ -3 + 1` is `@ (-3 + 1)` and `|/ 4 * 2` is `|/ (4 * 2)`
                // — the operand takes everything that binds tighter than this
                // level, which is where `||` and the bitwise operators sit too.
                let operand = self.expression(6)?;
                self.arena_expr(Expr::Unary {
                    source_position,
                    operator,
                    operand,
                })
            }
            Tok::Op("~") => {
                self.advance()?;
                let operand = self.expression(8)?;
                self.arena_expr(Expr::Unary {
                    source_position,
                    operator: UnaryOp::BitNot,
                    operand,
                })
            }
            Tok::Op("-") => {
                self.advance()?;
                // Fold a leading minus into an integer literal, as PostgreSQL
                // does, so the negated value's magnitude picks the type:
                // `-2147483648` is int4 (INT4_MIN fits), not int8. Decimal
                // literals negate through the normal Neg path (numeric).
                if let Tok::Num(text) = self.peeked {
                    let integral = is_base_prefixed(text) || !text.contains(['.', 'e', 'E']);
                    // A following `::` binds tighter than the minus, so
                    // `-32768::int2` is `-(32768::int2)` — PostgreSQL raises
                    // "smallint out of range" there, and folding would hide it.
                    let cast_follows = self.next_is_cast()?;
                    // Negate the spelling, not the value: `-9223372036854775808`
                    // is INT8_MIN although its magnitude exceeds int8. An
                    // integer that long cannot fit, so it stays numeric.
                    if integral
                        && !cast_follows
                        && text.len() < 64
                        && let Some(v) = crate::sql::eval::parse_int_literal(
                            crate::stack_format!(64, "-{}", text).as_str(),
                        )
                    {
                        self.advance()?;
                        return self.arena_expr(Expr::Int(v));
                    }
                }
                let operand = self.expression(8)?;
                self.arena_expr(Expr::Unary {
                    source_position,
                    operator: UnaryOp::Neg,
                    operand,
                })
            }
            Tok::Op("+") => {
                self.advance()?;
                self.expression(8)
            }
            Tok::Ident("operator") => {
                self.advance()?;
                self.expect_op("(")?;
                let source = super::NamespaceSource {
                    start: self.peek_at,
                    end: self.lexer.token_end(),
                };
                let first = self.any_op_token()?;
                let mut schema = None;
                let mut operator = first;
                if self.eat_op(".")? {
                    self.record_namespace(source)?;
                    schema = Some(first);
                    operator = self.any_op_token()?;
                }
                self.expect_op(")")?;
                let operand = self.expression(6)?;
                self.catalog_prefix_operator_expr(source_position, schema, operator, operand)
            }
            Tok::Ident("not") => {
                self.advance()?;
                let operand = self.expression(3)?;
                self.arena_expr(Expr::Unary {
                    source_position,
                    operator: UnaryOp::Not,
                    operand,
                })
            }
            Tok::Ident("null") => {
                self.advance()?;
                self.arena_expr(Expr::Null)
            }
            // EXTRACT(field FROM source) — SQL-standard spelling of the
            // date_part function, kept distinct so it can return numeric.
            Tok::Ident("extract") => {
                self.advance()?;
                self.expect_op("(")?;
                let field = self.any_ident("extract field")?;
                self.expect_ident("from")?;
                let source = self.expression(0)?;
                self.expect_op(")")?;
                let field_lit = self.arena_expr(Expr::Str(field))?;
                self.arena_expr(Expr::Call {
                    kind: CallKind::Routine,
                    bound_oid: None,
                    bound_strict: None,
                    source_position,
                    name: "pg_catalog.extract",
                    args: self.arena_slice(&[field_lit, source])?,
                    argument_names: &[],
                    variadic: false,
                    star: false,
                    distinct: false,
                    filter: None,
                    order_by: &[],
                    over: None,
                })
            }
            Tok::Ident("exists") => {
                let exists_at = self.peek_at;
                self.advance()?;
                self.expect_op("(")?;
                let select = self.query_select()?;
                self.expect_op(")")?;
                let boxed = self
                    .arena
                    .alloc(select)
                    .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
                self.arena_expr_at(Expr::Exists(boxed), exists_at)
            }
            Tok::Ident("default") => {
                let at = self.peek_at;
                self.advance()?;
                self.last_default = at;
                self.misplaced_default.get_or_insert(at);
                self.arena_expr(Expr::DefaultMarker)
            }
            Tok::Ident("case") => {
                let case_at = self.peek_at;
                self.advance()?;
                let operand = if self.peeked == Tok::Ident("when") {
                    None
                } else if self.peeked == Tok::Ident("end") {
                    // END is reserved; a CASE needs at least one WHEN.
                    return Err(self.syntax_error_here());
                } else {
                    Some(self.expression(0)?)
                };
                let mut whens = ArenaList::new(self.arena);
                loop {
                    let when_at = self.peek_at;
                    if !self.eat_ident("when")? {
                        break;
                    }
                    let cond = self.expression(0)?;
                    if operand.is_some() {
                        self.record_case_when(cond, when_at)?;
                    }
                    self.expect_ident("then")?;
                    let result = self.expression(0)?;
                    self.push(&mut whens, (cond, result))?;
                }
                if whens.is_empty() {
                    return Err(self.syntax_error_here());
                }
                let otherwise = if self.eat_ident("else")? {
                    Some(self.expression(0)?)
                } else {
                    None
                };
                self.expect_ident("end")?;
                // PostgreSQL locates a `CASE` at its keyword.
                self.arena_expr_at(
                    Expr::Case {
                        operand,
                        whens: whens.as_slice(),
                        otherwise,
                        origin: crate::sql::ast::CaseOrigin::Written,
                    },
                    case_at,
                )
            }
            Tok::Ident("true") => {
                self.advance()?;
                self.arena_expr(Expr::Bool(true))
            }
            Tok::Ident("false") => {
                self.advance()?;
                self.arena_expr(Expr::Bool(false))
            }
            // `left`/`right` are JOIN keywords but also functions; in expression
            // position, followed by `(`, they are function calls.
            Tok::Ident(kw @ ("left" | "right")) => {
                self.advance()?;
                if self.peeked == Tok::Op("(") {
                    self.call(kw, true, None)
                } else {
                    Err(self.syntax_error_here())
                }
            }
            // SQL-standard `CAST(expression AS type[(mod)])`, equivalent to `expression::type`.
            Tok::Ident("cast") => {
                self.advance()?;
                self.expect_op("(")?;
                let operand = self.expression(0)?;
                self.expect_ident("as")?;
                let (type_name, type_mod) = self.type_name_mod()?;
                self.expect_op(")")?;
                if let Some(kind) = super::CatalogLiteralKind::for_cast(type_name) {
                    self.record_catalog_literal(operand, kind)?;
                }
                self.arena_expr(Expr::Cast {
                    source_position,
                    binding: CastBinding::Resolve,
                    context: CastContext::Explicit,
                    operand,
                    type_name,
                    type_mod,
                })
            }
            Tok::Ident(name) => {
                // The reserved-word test below runs after the cursor has moved,
                // so the word's own offset is kept for the error.
                let name_at = self.peek_at;
                self.advance()?;
                // `ARRAY[...]` array constructor.
                if name.eq_ignore_ascii_case("array") && self.peeked == Tok::Op("[") {
                    return self.array_bracket_constructor(0, name_at);
                }
                // `ARRAY(SELECT ...)` array-from-subquery constructor.
                if name.eq_ignore_ascii_case("array") && self.peeked == Tok::Op("(") {
                    let array_at = self.previous_token.map_or(self.peek_at, |token| token.1);
                    self.advance()?;
                    let select = self.query_select()?;
                    self.expect_op(")")?;
                    let boxed = self
                        .arena
                        .alloc(select)
                        .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
                    return self.arena_expr_at(Expr::ArraySubquery(boxed), array_at);
                }
                if name.eq_ignore_ascii_case("json") && self.peeked == Tok::Op("(") {
                    return self.sql_json_constructor();
                }
                if name.eq_ignore_ascii_case("json_array") && self.peeked == Tok::Op("(") {
                    return self.sql_json_array_constructor();
                }
                if name.eq_ignore_ascii_case("json_object") && self.peeked == Tok::Op("(") {
                    return self.sql_json_object_constructor();
                }
                if name.eq_ignore_ascii_case("json_serialize") && self.peeked == Tok::Op("(") {
                    return self.sql_json_serialize();
                }
                if name.eq_ignore_ascii_case("json_exists") && self.peeked == Tok::Op("(") {
                    return self.sql_json_exists();
                }
                if name.eq_ignore_ascii_case("json_value") && self.peeked == Tok::Op("(") {
                    return self.sql_json_value();
                }
                if name.eq_ignore_ascii_case("json_query") && self.peeked == Tok::Op("(") {
                    return self.sql_json_query();
                }
                if name.eq_ignore_ascii_case("xmlparse") && self.peeked == Tok::Op("(") {
                    return self.sql_xml_parse();
                }
                if name.eq_ignore_ascii_case("xmlserialize") && self.peeked == Tok::Op("(") {
                    return self.sql_xml_serialize();
                }
                if name.eq_ignore_ascii_case("xmlelement") && self.peeked == Tok::Op("(") {
                    return self.sql_xml_element();
                }
                if name.eq_ignore_ascii_case("xmlforest") && self.peeked == Tok::Op("(") {
                    return self.sql_xml_forest();
                }
                if name.eq_ignore_ascii_case("xmlpi") && self.peeked == Tok::Op("(") {
                    return self.sql_xml_pi();
                }
                if name.eq_ignore_ascii_case("xmlroot") && self.peeked == Tok::Op("(") {
                    return self.sql_xml_root();
                }
                if name.eq_ignore_ascii_case("xmlexists") && self.peeked == Tok::Op("(") {
                    return self.sql_xml_exists();
                }
                // Every construct this arm recognizes has now had its chance, so a
                // still-unconsumed reserved word cannot begin an expression —
                // `ARRAY` is itself reserved, which is why this cannot come
                // first. A `can be function or type name` keyword may continue:
                // it is exactly the category PostgreSQL allows to name one.
                if self.peeked == Tok::Op("(") && self.typed_literal_with_modifier_ahead(name)? {
                    return self.modified_typed_literal(name, true, name_at);
                }
                if self.peeked == Tok::Op("(")
                    && matches!(
                        name,
                        "current_timestamp" | "current_time" | "localtimestamp" | "localtime"
                    )
                {
                    self.advance()?;
                    let Tok::Num(text) = self.peeked else {
                        return Err(self.syntax_error_here());
                    };
                    let precision = parse_uint(text).ok_or_else(|| self.syntax_error_here())?;
                    self.advance()?;
                    self.expect_op(")")?;
                    let precision = self.arena_expr(Expr::Int(precision))?;
                    return self.plain_call(name, &[precision]);
                }
                if self.peeked == Tok::Op("(") {
                    // ANY, SOME and ALL are reserved; they open a quantified
                    // operand only after an operator.
                    if matches!(name, "any" | "some" | "all") {
                        return Err(self.syntax_error_near(name_at, name_at + name.len()));
                    }
                    return self.call(name, true, Some(name_at));
                }
                // The unmodified SQL-standard temporal spelling keeps its
                // `WITH[OUT] TIME ZONE` words between the type name and the
                // literal. Modifier-bearing forms take the parallel path
                // above after their closing parenthesis.
                if (name.eq_ignore_ascii_case("timestamp") || name.eq_ignore_ascii_case("time"))
                    && (self.peeked == Tok::Ident("with") || self.peeked == Tok::Ident("without"))
                {
                    let with_timezone = self.eat_ident("with")?;
                    if !with_timezone {
                        self.expect_ident("without")?;
                    }
                    self.expect_ident("time")?;
                    self.expect_ident("zone")?;
                    let Tok::Str(lit) = self.peeked else {
                        return Err(self.syntax_error_here());
                    };
                    self.advance()?;
                    let operand = self.arena_expr(Expr::Str(lit))?;
                    return self.arena_expr(Expr::Cast {
                        source_position,
                        binding: CastBinding::Resolve,
                        context: CastContext::Explicit,
                        operand,
                        type_name: if with_timezone {
                            if name.eq_ignore_ascii_case("timestamp") {
                                "timestamptz"
                            } else {
                                "timetz"
                            }
                        } else {
                            name
                        },
                        type_mod: -1,
                    });
                }
                // Typed literal, SQL-standard: `DATE '2020-01-01'` is
                // exactly `'2020-01-01'::date`. Only fires when the name is a
                // known type immediately followed by a string.
                if let Tok::Str(lit) = self.peeked
                    && crate::sql::types::ColType::from_sql_name(name).is_some()
                {
                    let literal_source = super::NamespaceSource {
                        start: self.peek_at,
                        end: self.lexer.token_end(),
                    };
                    self.advance()?;
                    // `INTERVAL '1' DAY`: the SQL-standard trailing unit
                    // qualifier interprets an otherwise-unitless value in
                    // that field, so it is folded into the literal before
                    // the cast rather than left dangling.
                    let (lit, type_mod) = if name.eq_ignore_ascii_case("interval") {
                        self.interval_with_qualifier(
                            lit,
                            Some(name_at),
                            Some(literal_source.start),
                        )?
                    } else {
                        (lit, -1)
                    };
                    let operand = self.arena_expr(Expr::Str(lit))?;
                    self.record_string_literal(operand, literal_source)?;
                    if let Some(kind) = super::CatalogLiteralKind::for_cast(name) {
                        self.record_catalog_literal(operand, kind)?;
                    }
                    return self.arena_expr(Expr::Cast {
                        source_position,
                        binding: CastBinding::Resolve,
                        context: CastContext::Explicit,
                        operand,
                        type_name: name,
                        type_mod,
                    });
                }
                if self.peeked == Tok::Op(".") {
                    self.advance()?;
                    if self.peeked == Tok::Op("*") {
                        self.advance()?;
                        return self.arena_expr(Expr::WholeRow(name));
                    }
                    let column = self.any_ident("column name")?;
                    if let Some(literal) =
                        self.qualified_builtin_type_literal(name, column, name_at)?
                    {
                        self.record_namespace(namespace_source)?;
                        return Ok(literal);
                    }
                    if self.peeked == Tok::Op("(") {
                        self.record_namespace(namespace_source)?;
                        let routine = self.composed_qualifier(name, column)?;
                        return self.call(routine, false, Some(name_at));
                    }
                    // A third part makes it `schema.table.column`.
                    if self.peeked == Tok::Op(".") {
                        self.record_namespace(namespace_source)?;
                        self.advance()?;
                        if self.peeked == Tok::Op("*") {
                            self.advance()?;
                            // `schema.table.*`: a whole-row reference under a
                            // composed qualifier, which scope resolution binds
                            // to the unaliased base table of that schema.
                            return self.arena_expr(Expr::WholeRow(
                                self.composed_qualifier(name, column)?,
                            ));
                        }
                        let third = self.any_ident("column name")?;
                        if self.peeked == Tok::Op(".") {
                            return self.catalog_qualified_column(name_at, name, column, third);
                        }
                        // `routine.parameter.field` names a field of a
                        // composite parameter unless a relation answers.
                        if self.routine_name == Some(name)
                            && let Some((index, source)) = self.routine_parameter_field(column)
                        {
                            self.max_param = self.max_param.max(index);
                            return self.arena_expr(Expr::RoutineParam {
                                qualifier: Some(self.composed_qualifier(name, column)?),
                                name: third,
                                index,
                                source,
                            });
                        }
                        return self.arena_expr(Expr::SchemaColumn {
                            schema: name,
                            table: column,
                            name: third,
                        });
                    }
                    if let Some((index, source)) = self.qualified_routine_parameter(name, column) {
                        self.max_param = self.max_param.max(index);
                        return self.arena_expr(Expr::RoutineParam {
                            qualifier: Some(name),
                            name: column,
                            index,
                            source,
                        });
                    }
                    return self.arena_expr(Expr::Column {
                        qualifier: Some(name),
                        name: column,
                    });
                }
                // SQL-standard functions written without parentheses. The
                // temporal ones also take an optional precision.
                if matches!(
                    name,
                    "current_date"
                        | "current_timestamp"
                        | "current_time"
                        | "localtimestamp"
                        | "localtime"
                        | "current_user"
                        | "current_role"
                        | "session_user"
                        | "user"
                        | "current_catalog"
                        | "current_schema"
                ) {
                    return self.arena_expr(Expr::Call {
                        kind: CallKind::SqlSyntax,
                        bound_oid: None,
                        bound_strict: None,
                        source_position,
                        name,
                        args: &[],
                        argument_names: &[],
                        variadic: false,
                        star: false,
                        distinct: false,
                        order_by: &[],
                        over: None,
                        filter: None,
                    });
                }
                if let Some((parameter, source)) = self.routine_parameter(name) {
                    self.max_param = self.max_param.max(parameter);
                    return self.arena_expr(Expr::RoutineParam {
                        qualifier: None,
                        name,
                        index: parameter,
                        source,
                    });
                }
                // Only now, every construct this arm knows having had its
                // chance: a still-unconsumed reserved word cannot begin an
                // expression. It cannot come earlier — `ARRAY` is reserved and
                // so is `current_date`, yet both are ordinary expressions.
                if is_reserved_keyword(name) {
                    // Reserved words are ASCII, so the folded name spans
                    // the same bytes the client wrote.
                    return Err(self.syntax_error_near(name_at, name_at + name.len()));
                }
                self.arena_expr(Expr::Column {
                    qualifier: None,
                    name,
                })
            }
            Tok::QuotedIdent(name) => {
                let name_at = self.peek_at;
                self.advance()?;
                if self.peeked == Tok::Op("(") {
                    return self.call(name, false, Some(name_at));
                }
                if self.peeked == Tok::Op(".") {
                    self.advance()?;
                    if self.peeked == Tok::Op("*") {
                        self.advance()?;
                        return self.arena_expr(Expr::WholeRow(name));
                    }
                    let column = self.any_ident("column name")?;
                    if let Some(literal) =
                        self.qualified_builtin_type_literal(name, column, name_at)?
                    {
                        self.record_namespace(namespace_source)?;
                        return Ok(literal);
                    }
                    if self.peeked == Tok::Op("(") {
                        self.record_namespace(namespace_source)?;
                        let routine = self.composed_qualifier(name, column)?;
                        return self.call(routine, false, Some(name_at));
                    }
                    if self.peeked == Tok::Op(".") {
                        self.record_namespace(namespace_source)?;
                        self.advance()?;
                        if self.peeked == Tok::Op("*") {
                            self.advance()?;
                            return self.arena_expr(Expr::WholeRow(
                                self.composed_qualifier(name, column)?,
                            ));
                        }
                        let third = self.any_ident("column name")?;
                        if self.peeked == Tok::Op(".") {
                            return self.catalog_qualified_column(name_at, name, column, third);
                        }
                        // `routine.parameter.field` names a field of a
                        // composite parameter unless a relation answers.
                        if self.routine_name == Some(name)
                            && let Some((index, source)) = self.routine_parameter_field(column)
                        {
                            self.max_param = self.max_param.max(index);
                            return self.arena_expr(Expr::RoutineParam {
                                qualifier: Some(self.composed_qualifier(name, column)?),
                                name: third,
                                index,
                                source,
                            });
                        }
                        return self.arena_expr(Expr::SchemaColumn {
                            schema: name,
                            table: column,
                            name: third,
                        });
                    }
                    if let Some((index, source)) = self.qualified_routine_parameter(name, column) {
                        self.max_param = self.max_param.max(index);
                        return self.arena_expr(Expr::RoutineParam {
                            qualifier: Some(name),
                            name: column,
                            index,
                            source,
                        });
                    }
                    return self.arena_expr(Expr::Column {
                        qualifier: Some(name),
                        name: column,
                    });
                }
                if let Some((parameter, source)) = self.routine_parameter(name) {
                    self.max_param = self.max_param.max(parameter);
                    return self.arena_expr(Expr::RoutineParam {
                        qualifier: None,
                        name,
                        index: parameter,
                        source,
                    });
                }
                self.arena_expr(Expr::Column {
                    qualifier: None,
                    name,
                })
            }
            Tok::Op(operator) if is_operator_symbol(operator) && operator != "=" => {
                self.advance()?;
                let operand = self.expression(6)?;
                self.catalog_prefix_operator_expr(source_position, None, operator, operand)
            }
            _ => Err(self.syntax_error_here()),
        }
    }

    fn xml_call(
        &mut self,
        name: &'a str,
        args: &[&'a Expr<'a>],
    ) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        let args = self.arena_slice(args)?;
        self.arena_expr(Expr::Call {
            kind: CallKind::SqlSyntax,
            bound_oid: None,
            bound_strict: None,
            source_position,
            name,
            args,
            argument_names: &[],
            variadic: false,
            star: false,
            distinct: false,
            order_by: &[],
            over: None,
            filter: None,
        })
    }

    fn sql_xml_parse(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        let document = if self.eat_ident("document")? {
            true
        } else {
            self.expect_ident("content")?;
            false
        };
        let value = self.expression(0)?;
        if self.eat_ident("preserve")? || self.eat_ident("strip")? {
            self.expect_ident("whitespace")?;
        }
        self.expect_op(")")?;
        self.xml_call(
            if document {
                "__xmlparse_document"
            } else {
                "__xmlparse_content"
            },
            &[value],
        )
    }

    fn sql_xml_serialize(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        let document = if self.eat_ident("document")? {
            true
        } else {
            self.expect_ident("content")?;
            false
        };
        let value = self.expression(0)?;
        self.expect_ident("as")?;
        let (target, type_mod) = self.type_name_mod()?;
        if !matches!(
            ColType::from_sql_name(target),
            Some(ColType::Text | ColType::Varchar | ColType::Bpchar)
        ) {
            return Err(self.err_here("XMLSERIALIZE target must be a character type"));
        }
        self.expect_op(")")?;
        let target = self.arena_expr(Expr::Str(target))?;
        let type_mod = self.arena_expr(Expr::Int(i64::from(type_mod)))?;
        let mode = self.arena_expr(Expr::Bool(document))?;
        self.xml_call("__xmlserialize", &[value, target, type_mod, mode])
    }

    fn sql_xml_element(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        self.expect_ident("name")?;
        let element_name = self.any_ident("XML element name")?;
        let mut args = ArenaList::new(self.arena);
        let name_expr = self.arena_expr(Expr::Str(element_name))?;
        self.push(&mut args, name_expr)?;
        // Placeholder for the attribute count, patched in once the
        // XMLATTRIBUTES clause is parsed.
        let placeholder = self.arena_expr(Expr::Int(0))?;
        self.push(&mut args, placeholder)?;
        let mut attributes = 0usize;
        if self.eat_op(",")? && self.peeked == Tok::Ident("xmlattributes") {
            self.advance()?;
            self.expect_op("(")?;
            loop {
                let value = self.expression(0)?;
                let alias = if self.eat_ident("as")? {
                    self.any_ident("XML attribute name")?
                } else if let Expr::Column { name, .. } = *value {
                    name
                } else {
                    return Err(self.err_here("XML attribute value must have an alias"));
                };
                let alias_expr = self.arena_expr(Expr::Str(alias))?;
                self.push(&mut args, alias_expr)?;
                self.push(&mut args, value)?;
                attributes += 1;
                if !self.eat_op(",")? {
                    break;
                }
            }
            self.expect_op(")")?;
            if self.eat_op(",")? {
                loop {
                    let value = self.expression(0)?;
                    self.push(&mut args, value)?;
                    if !self.eat_op(",")? {
                        break;
                    }
                }
            }
        } else if args.len() == 2 && self.peeked != Tok::Op(")") {
            loop {
                let value = self.expression(0)?;
                self.push(&mut args, value)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
        }
        let count_expr = self.arena_expr(Expr::Int(attributes as i64))?;
        args.as_mut_slice()
            .map_err(|_| self.arena_full("XML arguments exceed statement arena"))?[1] = count_expr;
        self.expect_op(")")?;
        self.xml_call("__xmlelement", args.as_slice())
    }

    fn sql_xml_forest(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        let mut args = ArenaList::new(self.arena);
        loop {
            let value = self.expression(0)?;
            let alias = if self.eat_ident("as")? {
                self.any_ident("XML element name")?
            } else if let Expr::Column { name, .. } = *value {
                name
            } else {
                return Err(self.err_here("XML forest value must have an alias"));
            };
            let alias_expr = self.arena_expr(Expr::Str(alias))?;
            self.push(&mut args, alias_expr)?;
            self.push(&mut args, value)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        self.expect_op(")")?;
        self.xml_call("__xmlforest", args.as_slice())
    }

    fn sql_xml_pi(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        self.expect_ident("name")?;
        let target = self.any_ident("XML processing instruction name")?;
        let target = self.arena_expr(Expr::Str(target))?;
        let mut args = [target, self.arena_expr(Expr::Null)?];
        let n = if self.eat_op(",")? {
            args[1] = self.expression(0)?;
            2
        } else {
            1
        };
        self.expect_op(")")?;
        self.xml_call("__xmlpi", &args[..n])
    }

    fn sql_xml_root(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        let value = self.expression(0)?;
        self.expect_op(",")?;
        self.expect_ident("version")?;
        let version = if self.eat_ident("no")? {
            self.expect_ident("value")?;
            self.arena_expr(Expr::Null)?
        } else {
            self.expression(0)?
        };
        let standalone = if self.eat_op(",")? {
            self.expect_ident("standalone")?;
            let value = if self.eat_ident("yes")? {
                1
            } else if self.eat_ident("no")? {
                if self.eat_ident("value")? { -1 } else { 0 }
            } else {
                return Err(self.syntax_error_here());
            };
            self.arena_expr(Expr::Int(value))?
        } else {
            self.arena_expr(Expr::Int(-1))?
        };
        self.expect_op(")")?;
        self.xml_call("__xmlroot", &[value, version, standalone])
    }

    fn sql_xml_exists(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        let path = self.prefix()?;
        self.expect_ident("passing")?;
        self.optional_xml_passing_mechanism()?;
        let document = self.prefix()?;
        self.optional_xml_passing_mechanism()?;
        self.expect_op(")")?;
        self.xml_call("__xmlexists", &[path, document])
    }

    /// SQL-standard `JSON(input [FORMAT JSON [ENCODING UTF8]] [WITH UNIQUE
    /// KEYS])`. It is represented as an internal ordinary call so all existing
    /// expression walkers retain the argument and its exactly-once evaluation.
    fn sql_json_constructor(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        self.expect_op("(")?;
        let input = self.expression(0)?;
        if self.eat_ident("format")? {
            self.expect_ident("json")?;
            if self.eat_ident("encoding")? {
                self.expect_ident("utf8")?;
            }
        }
        let unique = if self.eat_ident("with")? {
            self.expect_ident("unique")?;
            self.eat_ident("keys")?;
            true
        } else if self.eat_ident("without")? {
            self.expect_ident("unique")?;
            self.eat_ident("keys")?;
            false
        } else {
            false
        };
        self.expect_op(")")?;
        self.arena_expr(Expr::Call {
            kind: CallKind::SqlSyntax,
            bound_oid: None,
            bound_strict: None,
            source_position,
            name: if unique { "__json_unique" } else { "__json" },
            args: self.arena_slice(&[input])?,
            argument_names: &[],
            variadic: false,
            star: false,
            distinct: false,
            order_by: &[],
            over: None,
            filter: None,
        })
    }

    fn sql_json_format_argument(
        &mut self,
        expression: &'a Expr<'a>,
    ) -> Result<&'a Expr<'a>, ParseError> {
        if !self.eat_ident("format")? {
            return Ok(expression);
        }
        self.expect_ident("json")?;
        if self.eat_ident("encoding")? {
            self.expect_ident("utf8")?;
        }
        self.plain_call("__json_format", &[expression])
    }

    /// Parses a SQL/JSON `RETURNING` clause into the internal result family.
    /// Character typmods are retained as an outer cast after construction.
    /// A type the `function` cannot return fails as PostgreSQL's analysis
    /// fails; a type PostgreSQL accepts but pos3ql lacks is rejected.
    fn sql_json_returning(
        &mut self,
        function: SqlJsonReturning,
    ) -> Result<(&'a str, &'a str, i32), ParseError> {
        let default = match function {
            SqlJsonReturning::Serialize => ("text", "text", -1),
            SqlJsonReturning::Constructor | SqlJsonReturning::Query => ("json", "json", -1),
        };
        if !self.eat_ident("returning")? {
            return Ok(default);
        }
        let (type_name, type_mod) = self.type_name_mod()?;
        let column_type = crate::sql::types::ColType::from_sql_name(type_name);
        let result = match column_type {
            Some(crate::sql::types::ColType::Json) => Some("json"),
            Some(crate::sql::types::ColType::Jsonb) => Some("jsonb"),
            Some(crate::sql::types::ColType::Text)
            | Some(crate::sql::types::ColType::Varchar)
            | Some(crate::sql::types::ColType::Bpchar) => Some("text"),
            Some(crate::sql::types::ColType::Bytea) => Some("bytea"),
            _ => None,
        };
        if self.eat_ident("format")? {
            self.expect_ident("json")?;
        }
        if self.eat_ident("encoding")? {
            self.expect_ident("utf8")?;
        }
        let failure = |sqlstate, message: core::fmt::Arguments<'_>, hint| ParseError {
            at: self.peek_at,
            message: crate::stack_format!(super::PARSE_MESSAGE_BYTES, "{}", message),
            sqlstate,
            cursor: None,
            hint,
            near: None,
            detail: None,
        };
        // A type the catalog names (a domain, an enum) is reached by the cast
        // that follows the call, which also reports a type that does not
        // exist: JSON_QUERY and JSON_SERIALIZE convert their text through
        // its input, a constructor casts its `json` result.
        let Some(column_type) = column_type else {
            return Ok(match function {
                SqlJsonReturning::Query | SqlJsonReturning::Serialize => {
                    ("text", type_name, type_mod)
                }
                SqlJsonReturning::Constructor => ("json", type_name, type_mod),
            });
        };
        let name = column_type.name();
        match (function, result) {
            (SqlJsonReturning::Serialize, Some("text" | "bytea")) => {}
            (SqlJsonReturning::Serialize, _) => {
                self.analysis_error(failure(
                    sqlstate::DATATYPE_MISMATCH,
                    format_args!("cannot use type {name} in RETURNING clause of JSON_SERIALIZE()"),
                    Some("Try returning a string type or bytea."),
                ))?;
                return Ok(default);
            }
            (_, Some(_)) => {}
            (SqlJsonReturning::Constructor, None) => {
                self.analysis_error(failure(
                    sqlstate::CANNOT_COERCE,
                    format_args!("cannot cast type json to {name}"),
                    None,
                ))?;
                return Ok(default);
            }
            // Any other type takes the result's text through its input.
            (SqlJsonReturning::Query, None) => return Ok(("text", type_name, type_mod)),
        }
        Ok((result.expect("checked above"), type_name, type_mod))
    }

    /// PostgreSQL coerces a SQL/JSON result to its `RETURNING` type at
    /// assignment level, so a length modifier rejects an over-long result
    /// instead of truncating it as the explicit cast that follows would.
    fn sql_json_assignment_fit(
        &mut self,
        call: &'a Expr<'a>,
        type_name: &str,
        type_mod: i32,
    ) -> Result<&'a Expr<'a>, ParseError> {
        let fit = match crate::sql::types::ColType::from_sql_name(type_name) {
            Some(crate::sql::types::ColType::Varchar) => "__json_fit_varchar",
            Some(crate::sql::types::ColType::Bpchar) => "__json_fit_bpchar",
            _ => return Ok(call),
        };
        // The modifier carries PostgreSQL's four-byte header allowance.
        let Some(length) = type_mod.checked_sub(4).filter(|length| *length >= 0) else {
            return Ok(call);
        };
        let length = self.arena_expr(Expr::Int(i64::from(length)))?;
        self.plain_call(fit, &[call, length])
    }

    fn sql_json_result_call(
        &mut self,
        family: &str,
        option: bool,
        result: &str,
        type_name: &'a str,
        args: &[&'a Expr<'a>],
        type_mod: i32,
    ) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        let name = match (family, option, result) {
            ("array", true, "json") => "__json_array_absent_json",
            ("array", true, "jsonb") => "__json_array_absent_jsonb",
            ("array", true, "text") => "__json_array_absent_text",
            ("array", true, "bytea") => "__json_array_absent_bytea",
            ("array", false, "json") => "__json_array_null_json",
            ("array", false, "jsonb") => "__json_array_null_jsonb",
            ("array", false, "text") => "__json_array_null_text",
            ("array", false, "bytea") => "__json_array_null_bytea",
            ("object", true, "json") => "__json_object_unique_json",
            ("object", true, "jsonb") => "__json_object_unique_jsonb",
            ("object", true, "text") => "__json_object_unique_text",
            ("object", true, "bytea") => "__json_object_unique_bytea",
            ("object", false, "json") => "__json_object_json",
            ("object", false, "jsonb") => "__json_object_jsonb",
            ("object", false, "text") => "__json_object_text",
            ("object", false, "bytea") => "__json_object_bytea",
            _ => unreachable!(),
        };
        let call = self.plain_call(name, args)?;
        // PostgreSQL reports a refused conversion to a catalog type without
        // a cursor.
        if crate::sql::types::ColType::from_sql_name(type_name).is_none() {
            return self.arena_expr(Expr::Cast {
                source_position: SourcePosition::UNKNOWN,
                binding: CastBinding::Resolve,
                context: CastContext::Explicit,
                operand: call,
                type_name,
                type_mod,
            });
        }
        if result != "text" || (type_name.eq_ignore_ascii_case("text") && type_mod < 0) {
            return Ok(call);
        }
        let call = self.sql_json_assignment_fit(call, type_name, type_mod)?;
        self.arena_expr(Expr::Cast {
            source_position,
            binding: CastBinding::Resolve,
            context: CastContext::Explicit,
            operand: call,
            type_name,
            type_mod,
        })
    }

    /// `ARRAY[...]` written at `at` (its `ARRAY`, or a nested list's `[`).
    fn array_bracket_constructor(
        &mut self,
        depth: usize,
        at: usize,
    ) -> Result<&'a Expr<'a>, ParseError> {
        if depth == MAX_ARRAY_BRACKET_NESTING {
            return Err(self.limit("array constructor nesting", MAX_ARRAY_BRACKET_NESTING));
        }
        self.expect_op("[")?;
        let nested = self.peeked == Tok::Op("[");
        let mut items = ArenaList::new(self.arena);
        if self.peeked != Tok::Op("]") {
            loop {
                let item = if nested {
                    if self.peeked != Tok::Op("[") {
                        return Err(self.syntax_error_here());
                    }
                    self.array_bracket_constructor(depth + 1, self.peek_at)?
                } else {
                    if self.peeked == Tok::Op("[") {
                        return Err(self.syntax_error_here());
                    }
                    self.expression(0)?
                };
                self.push(&mut items, item)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
        }
        self.expect_op("]")?;
        self.arena_expr_at(Expr::Array(items.as_slice()), at)
    }

    fn sql_json_array_constructor(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        let mut values = ArenaList::new(self.arena);
        while self.peeked != Tok::Op(")")
            && self.peeked != Tok::Ident("absent")
            && self.peeked != Tok::Ident("returning")
        {
            if matches!(self.peeked, Tok::Ident("distinct" | "variadic")) {
                return Err(self.syntax_error_here());
            }
            let value = self.expression(0)?;
            let value = self.sql_json_format_argument(value)?;
            self.push(&mut values, value)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        let absent = if self.eat_ident("null")? {
            self.expect_ident("on")?;
            self.expect_ident("null")?;
            false
        } else if self.eat_ident("absent")? {
            self.expect_ident("on")?;
            self.expect_ident("null")?;
            true
        } else {
            true
        };
        let (result, type_name, type_mod) =
            self.sql_json_returning(SqlJsonReturning::Constructor)?;
        self.expect_op(")")?;
        self.sql_json_result_call(
            "array",
            absent,
            result,
            type_name,
            values.as_slice(),
            type_mod,
        )
    }

    fn sql_json_object_constructor(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        let mut values = ArenaList::new(self.arena);
        while self.peeked != Tok::Op(")")
            && self.peeked != Tok::Ident("absent")
            && self.peeked != Tok::Ident("returning")
            && self.peeked != Tok::Ident("with")
            && self.peeked != Tok::Ident("without")
        {
            let key = self.expression(0)?;
            self.push(&mut values, key)?;
            if !self.eat_ident("value")? && !self.eat_op(":")? {
                return Err(self.syntax_error_here());
            }
            let value = self.expression(0)?;
            let value = self.sql_json_format_argument(value)?;
            self.push(&mut values, value)?;
            if !self.eat_op(",")? {
                break;
            }
        }
        let absent = if self.eat_ident("null")? {
            self.expect_ident("on")?;
            self.expect_ident("null")?;
            false
        } else if self.eat_ident("absent")? {
            self.expect_ident("on")?;
            self.expect_ident("null")?;
            true
        } else {
            false
        };
        let unique = if self.eat_ident("with")? {
            self.expect_ident("unique")?;
            self.eat_ident("keys")?;
            true
        } else if self.eat_ident("without")? {
            self.expect_ident("unique")?;
            self.eat_ident("keys")?;
            false
        } else {
            false
        };
        let (result, type_name, type_mod) =
            self.sql_json_returning(SqlJsonReturning::Constructor)?;
        self.expect_op(")")?;
        // The object evaluator reads the final marker as ABSENT ON NULL while
        // the call-name option remains the uniqueness requirement.
        let absent_marker = self.arena_expr(Expr::Bool(absent))?;
        self.push(&mut values, absent_marker)?;
        self.sql_json_result_call(
            "object",
            unique,
            result,
            type_name,
            values.as_slice(),
            type_mod,
        )
    }

    fn sql_json_serialize(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        self.expect_op("(")?;
        let input = self.expression(0)?;
        if self.eat_ident("format")? {
            self.expect_ident("json")?;
            if self.eat_ident("encoding")? {
                self.expect_ident("utf8")?;
            }
        }
        let (result, type_name, type_mod) = self.sql_json_returning(SqlJsonReturning::Serialize)?;
        self.expect_op(")")?;
        let call = self.plain_call(
            if result == "bytea" {
                "__json_serialize_bytea"
            } else {
                "__json_serialize_text"
            },
            &[input],
        )?;
        if result == "text" && (!type_name.eq_ignore_ascii_case("text") || type_mod >= 0) {
            let call = self.sql_json_assignment_fit(call, type_name, type_mod)?;
            return self.arena_expr(Expr::Cast {
                source_position,
                binding: CastBinding::Resolve,
                context: CastContext::Explicit,
                operand: call,
                type_name,
                type_mod,
            });
        }
        Ok(call)
    }

    fn sql_json_exists(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        let mut args = ArenaList::new(self.arena);
        let context = self.expression(0)?;
        self.push(&mut args, context)?;
        self.expect_op(",")?;
        let path = self.expression(0)?;
        self.push(&mut args, path)?;
        if self.eat_ident("passing")? {
            loop {
                let value = self.expression(0)?;
                self.push(&mut args, value)?;
                self.expect_ident("as")?;
                let name = self.any_ident("JSON path variable name")?;
                let name_expr = self.arena_expr(Expr::Str(name))?;
                self.push(&mut args, name_expr)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
        }
        let behavior = if self.eat_ident("true")? {
            "true"
        } else if self.eat_ident("unknown")? {
            "unknown"
        } else if self.eat_ident("error")? {
            "error"
        } else {
            self.eat_ident("false")?;
            "false"
        };
        if self.eat_ident("on")? {
            self.expect_ident("error")?;
        } else if behavior != "false" {
            return Err(self.syntax_error_here());
        }
        self.expect_op(")")?;
        self.plain_call(
            match behavior {
                "true" => "__json_exists_true",
                "unknown" => "__json_exists_unknown",
                "error" => "__json_exists_error",
                _ => "__json_exists_false",
            },
            args.as_slice(),
        )
    }

    fn sql_json_value(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        self.expect_op("(")?;
        let null = self.arena_expr(Expr::Null)?;
        let mut args = ArenaList::new(self.arena);
        let context = self.expression(0)?;
        self.push(&mut args, context)?;
        self.expect_op(",")?;
        let path = self.expression(0)?;
        self.push(&mut args, path)?;
        if self.eat_ident("passing")? {
            loop {
                let value = self.expression(0)?;
                self.push(&mut args, value)?;
                self.expect_ident("as")?;
                let name = self.any_ident("JSON path variable name")?;
                let name_expr = self.arena_expr(Expr::Str(name))?;
                self.push(&mut args, name_expr)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
        }
        let (type_name, type_mod) = if self.eat_ident("returning")? {
            self.type_name_mod()?
        } else {
            ("text", -1)
        };
        let mut empty_code = "null";
        let mut error_code = "null";
        let mut empty_default = null;
        let mut error_default = null;
        for _ in 0..2 {
            let (code, default) = if self.eat_ident("default")? {
                ("default", self.expression(0)?)
            } else if self.eat_ident("error")? {
                ("error", null)
            } else if self.eat_ident("null")? {
                ("null", null)
            } else {
                break;
            };
            self.expect_ident("on")?;
            if self.eat_ident("empty")? {
                empty_code = code;
                empty_default = default;
            } else {
                self.expect_ident("error")?;
                error_code = code;
                error_default = default;
            }
        }
        self.expect_op(")")?;
        self.push(&mut args, empty_default)?;
        self.push(&mut args, error_default)?;
        let empty_code_expr = self.arena_expr(Expr::Str(empty_code))?;
        self.push(&mut args, empty_code_expr)?;
        let error_code_expr = self.arena_expr(Expr::Str(error_code))?;
        self.push(&mut args, error_code_expr)?;
        let type_name_expr = self.arena_expr(Expr::Str(type_name))?;
        self.push(&mut args, type_name_expr)?;
        let type_mod_expr = self.arena_expr(Expr::Int(i64::from(type_mod)))?;
        self.push(&mut args, type_mod_expr)?;
        let call = self.plain_call("__json_value", args.as_slice())?;
        self.arena_expr(Expr::Cast {
            source_position,
            binding: CastBinding::Resolve,
            context: CastContext::Explicit,
            operand: call,
            type_name,
            type_mod,
        })
    }

    fn sql_json_query(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        self.expect_op("(")?;
        let null = self.arena_expr(Expr::Null)?;
        let mut args = ArenaList::new(self.arena);
        let context = self.expression(0)?;
        self.push(&mut args, context)?;
        self.expect_op(",")?;
        let path = self.expression(0)?;
        self.push(&mut args, path)?;
        if self.eat_ident("passing")? {
            loop {
                let value = self.expression(0)?;
                self.push(&mut args, value)?;
                self.expect_ident("as")?;
                let name = self.any_ident("JSON path variable name")?;
                let name_expr = self.arena_expr(Expr::Str(name))?;
                self.push(&mut args, name_expr)?;
                if !self.eat_op(",")? {
                    break;
                }
            }
        }
        let (result, type_name, type_mod) = if self.peeked == Tok::Ident("returning") {
            self.sql_json_returning(SqlJsonReturning::Query)?
        } else {
            ("jsonb", "jsonb", -1)
        };
        let wrapper = if self.eat_ident("without")? {
            self.eat_ident("array")?;
            self.expect_ident("wrapper")?;
            "without"
        } else if self.eat_ident("with")? {
            let kind = if self.eat_ident("conditional")? {
                "conditional"
            } else {
                self.eat_ident("unconditional")?;
                "unconditional"
            };
            self.eat_ident("array")?;
            self.expect_ident("wrapper")?;
            kind
        } else {
            "without"
        };
        let quotes = if self.eat_ident("omit")? {
            self.eat_ident("quotes")?;
            if self.eat_ident("on")? {
                self.expect_ident("scalar")?;
                self.expect_ident("string")?;
            }
            "omit"
        } else if self.eat_ident("keep")? {
            self.eat_ident("quotes")?;
            if self.eat_ident("on")? {
                self.expect_ident("scalar")?;
                self.expect_ident("string")?;
            }
            "keep"
        } else {
            "keep"
        };
        let mut empty_code = "null";
        let mut error_code = "null";
        let mut empty_default = null;
        let mut error_default = null;
        for _ in 0..2 {
            let (code, default) = if self.eat_ident("default")? {
                ("default", self.expression(0)?)
            } else if self.eat_ident("empty")? {
                if self.eat_ident("array")? {
                    ("array", null)
                } else {
                    self.expect_ident("object")?;
                    ("object", null)
                }
            } else if self.eat_ident("error")? {
                ("error", null)
            } else if self.eat_ident("null")? {
                ("null", null)
            } else {
                break;
            };
            self.expect_ident("on")?;
            if self.eat_ident("empty")? {
                empty_code = code;
                empty_default = default;
            } else {
                self.expect_ident("error")?;
                error_code = code;
                error_default = default;
            }
        }
        self.expect_op(")")?;
        self.push(&mut args, empty_default)?;
        self.push(&mut args, error_default)?;
        let empty_code_expr = self.arena_expr(Expr::Str(empty_code))?;
        self.push(&mut args, empty_code_expr)?;
        let error_code_expr = self.arena_expr(Expr::Str(error_code))?;
        self.push(&mut args, error_code_expr)?;
        let wrapper_expr = self.arena_expr(Expr::Str(wrapper))?;
        self.push(&mut args, wrapper_expr)?;
        let quotes_expr = self.arena_expr(Expr::Str(quotes))?;
        self.push(&mut args, quotes_expr)?;
        // A text-family result converts to its RETURNING type inside the
        // call, so the conversion's failure takes the ON ERROR behavior.
        if result == "text" {
            let type_name_expr = self.arena_expr(Expr::Str(type_name))?;
            self.push(&mut args, type_name_expr)?;
            let type_mod_expr = self.arena_expr(Expr::Int(i64::from(type_mod)))?;
            self.push(&mut args, type_mod_expr)?;
        }
        let call = self.plain_call(
            match result {
                "json" => "__json_query_json",
                "jsonb" => "__json_query_jsonb",
                "text" => "__json_query_text",
                "bytea" => "__json_query_bytea",
                _ => unreachable!(),
            },
            args.as_slice(),
        )?;
        if result == "text" && (!type_name.eq_ignore_ascii_case("text") || type_mod >= 0) {
            return self.arena_expr(Expr::Cast {
                source_position,
                binding: CastBinding::Resolve,
                context: CastContext::Explicit,
                operand: call,
                type_name,
                type_mod,
            });
        }
        Ok(call)
    }

    /// Builds a simple function call `name(args)` (no star/distinct/over).
    pub(super) fn plain_call(
        &self,
        name: &'a str,
        args: &[&'a Expr<'a>],
    ) -> Result<&'a Expr<'a>, ParseError> {
        self.plain_call_at(name, args, self.peek_at)
    }

    /// [`Self::plain_call`] positioned at byte `at`.
    pub(super) fn plain_call_at(
        &self,
        name: &'a str,
        args: &[&'a Expr<'a>],
        at: usize,
    ) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(at));
        let args = self.arena_slice(args)?;
        self.arena_expr(Expr::Call {
            kind: if crate::sql::eval::sql_syntax_call_name(name) {
                CallKind::SqlSyntax
            } else {
                CallKind::Routine
            },
            bound_oid: None,
            bound_strict: None,
            source_position,
            name,
            args,
            argument_names: &[],
            variadic: false,
            star: false,
            distinct: false,
            order_by: &[],
            over: None,
            filter: None,
        })
    }

    pub(super) fn call(
        &mut self,
        name: &'a str,
        syntax: bool,
        source_position: Option<usize>,
    ) -> Result<&'a Expr<'a>, ParseError> {
        let kind = if syntax
            && matches!(
                name,
                "coalesce"
                    | "greatest"
                    | "least"
                    | "nullif"
                    | "row"
                    | "grouping"
                    | "json_scalar"
                    | "xmlconcat"
                    | "merge_action"
            ) {
            CallKind::SqlSyntax
        } else {
            CallKind::Routine
        };
        self.expect_op("(")?;
        if syntax && name.eq_ignore_ascii_case("normalize") {
            let target = self.expression(0)?;
            let form = if self.eat_op(",")? {
                let form = self.any_ident("Unicode normalization form")?;
                if !matches!(form, "nfc" | "nfd" | "nfkc" | "nfkd") {
                    return Err(self.err_here("invalid Unicode normalization form"));
                }
                form
            } else {
                "nfc"
            };
            self.expect_op(")")?;
            let form = self.arena_expr(Expr::Str(form))?;
            return self.plain_call("pg_catalog.normalize", &[target, form]);
        }
        if syntax && name.eq_ignore_ascii_case("json_arrayagg") {
            return self.sql_json_array_aggregate();
        }
        if syntax && name.eq_ignore_ascii_case("json_objectagg") {
            return self.sql_json_object_aggregate();
        }
        // SQL-standard `substring(str FROM start [FOR len])` and
        // `trim([both|leading|trailing] [chars] FROM str)` desugar to the plain
        // function forms.
        if syntax && name.eq_ignore_ascii_case("substring") {
            // Above the precedence `SIMILAR TO` binds at, so that the SIMILAR
            // in `substring(x SIMILAR p ESCAPE e)` is this form's keyword
            // rather than an infix operator applied to the target.
            let target = self.expression(5)?;
            if self.eat_ident("from")? {
                let start = self.expression(0)?;
                let mut cargs = [target, start, target];
                let mut cn = 2;
                if self.eat_ident("for")? {
                    cargs[2] = self.expression(0)?;
                    cn = 3;
                }
                self.expect_op(")")?;
                return self.plain_call("pg_catalog.substring", &cargs[..cn]);
            }
            // `substring(str SIMILAR pattern ESCAPE e)`: SQL:2003's spelling of
            // the SQL-regular-expression form that `FROM pattern FOR e` already
            // spells, so it is the same call — the extraction semantics live in
            // one place rather than being written twice for two syntaxes.
            if self.eat_ident("similar")? {
                let pattern = self.expression(0)?;
                self.expect_ident("escape")?;
                let escape = self.expression(0)?;
                self.expect_op(")")?;
                return self.plain_call("pg_catalog.substring", &[target, pattern, escape]);
            }
            // `substring(str FOR len)` — no FROM; PostgreSQL implies FROM 1.
            if self.eat_ident("for")? {
                let len = self.expression(0)?;
                let one = self.arena_expr(Expr::Int(1))?;
                self.expect_op(")")?;
                return self.plain_call("pg_catalog.substring", &[target, one, len]);
            }
            // Comma form `substring(str, start[, len])`: an ordinary call,
            // which PostgreSQL prints as one.
            let mut cargs = [target, target, target];
            let mut cn = 1;
            while self.eat_op(",")? {
                if cn == cargs.len() {
                    return Err(self.syntax_error_here());
                }
                cargs[cn] = self.expression(0)?;
                cn += 1;
            }
            self.expect_op(")")?;
            return self.plain_call(name, &cargs[..cn]);
        }
        if syntax && name.eq_ignore_ascii_case("trim") {
            let dir = if self.eat_ident("both")? {
                "pg_catalog.btrim"
            } else if self.eat_ident("leading")? {
                "pg_catalog.ltrim"
            } else if self.eat_ident("trailing")? {
                "pg_catalog.rtrim"
            } else {
                "pg_catalog.btrim"
            };
            // `trim(both from str)`: no characters expression.
            if self.eat_ident("from")? {
                let target = self.expression(0)?;
                self.expect_op(")")?;
                return self.plain_call(dir, &[target]);
            }
            // Optional characters expression, then `FROM str` — or just `str`.
            let first = self.expression(0)?;
            if self.eat_ident("from")? {
                let target = self.expression(0)?;
                self.expect_op(")")?;
                return self.plain_call(dir, &[target, first]);
            }
            self.expect_op(")")?;
            return self.plain_call(dir, &[first]);
        }
        if syntax && name.eq_ignore_ascii_case("position") {
            // SQL-standard `position(substr IN string)` -> strpos(string, substr)
            // (strpos takes the haystack first, the needle second). Parse the
            // needle above IN's precedence (4) so the IN keyword is not consumed
            // as an `x IN (...)` operator.
            let needle = self.expression(5)?;
            if self.eat_ident("in")? {
                let haystack = self.expression(0)?;
                self.expect_op(")")?;
                // Kept under its own name, not desugared to `strpos`: the two
                // compute the same thing, but PostgreSQL labels the output
                // column `position`, and the label comes from the call name.
                return self.plain_call("pg_catalog.position", &[haystack, needle]);
            }
            let mut cargs = [needle, needle];
            let mut cn = 1;
            while self.eat_op(",")? {
                if cn < cargs.len() {
                    cargs[cn] = self.expression(0)?;
                }
                cn += 1;
            }
            self.expect_op(")")?;
            return self.plain_call(name, &cargs[..cn.min(cargs.len())]);
        }
        if syntax && name.eq_ignore_ascii_case("overlay") {
            // SQL-standard `overlay(str PLACING sub FROM start [FOR len])`.
            let target = self.expression(0)?;
            self.expect_ident("placing")?;
            let sub = self.expression(0)?;
            self.expect_ident("from")?;
            let start = self.expression(0)?;
            let mut cargs = [target, sub, start, start];
            let mut cn = 3;
            if self.eat_ident("for")? {
                cargs[3] = self.expression(0)?;
                cn = 4;
            }
            self.expect_op(")")?;
            return self.plain_call("pg_catalog.overlay", &cargs[..cn]);
        }
        // `agg(DISTINCT expression)` — deduplicate argument values before aggregating.
        if kind == CallKind::SqlSyntax && self.peeked == Tok::Ident("distinct") {
            return Err(self.syntax_error_here());
        }
        // `f(ALL args)` is PostgreSQL's spelling of the default, for any
        // function; it takes no `*`.
        let all = kind != CallKind::SqlSyntax && self.peeked == Tok::Ident("all");
        if all {
            self.advance()?;
        }
        let distinct = if !all && self.peeked == Tok::Ident("distinct") {
            self.advance()?;
            true
        } else {
            false
        };
        if self.peeked == Tok::Op("*") {
            if kind == CallKind::SqlSyntax || all {
                return Err(self.syntax_error_here());
            }
            if distinct {
                return Err(self.err_here("DISTINCT cannot be used with *"));
            }
            self.advance()?;
            if self.peeked != Tok::Op(")") {
                return Err(self.syntax_error_here());
            }
            self.expect_op(")")?;
            let filter = self.parse_filter()?;
            let over = self.parse_over()?;
            return self.arena_expr(Expr::Call {
                kind,
                bound_oid: None,
                bound_strict: None,
                source_position: crate::sql::ast::SourcePosition::new(source_position),
                name,
                args: &[],
                argument_names: &[],
                variadic: false,
                star: true,
                distinct: false,
                order_by: &[],
                over,
                filter,
            });
        }
        let mut args = ArenaList::new(self.arena);
        let mut argument_names = ArenaList::new(self.arena);
        let mut saw_named = false;
        let mut variadic = false;
        if self.peeked != Tok::Op(")") {
            loop {
                if kind == CallKind::SqlSyntax
                    && (self.peeked == Tok::Ident("variadic") || name == "merge_action")
                {
                    return Err(self.syntax_error_here());
                }
                let this_variadic = self.eat_ident("variadic")?;
                let first = self.expression(0)?;
                if kind == CallKind::SqlSyntax && matches!(self.peeked, Tok::Op("=>" | ":=")) {
                    return Err(self.syntax_error_here());
                }
                if self.eat_op("=>")? || self.eat_op(":=")? {
                    let argument_name = match first {
                        Expr::Column {
                            qualifier: None,
                            name,
                        } => *name,
                        _ => {
                            return Err(
                                self.err_here("routine argument name must be an identifier")
                            );
                        }
                    };
                    self.push(&mut argument_names, Some(argument_name))?;
                    let value = self.expression(0)?;
                    self.push(&mut args, value)?;
                    saw_named = true;
                } else {
                    if saw_named {
                        return Err(
                            self.err_here("positional argument cannot follow named argument")
                        );
                    }
                    self.push(&mut argument_names, None)?;
                    self.push(&mut args, first)?;
                }
                if this_variadic {
                    variadic = true;
                    if self.peeked != Tok::Op(")") {
                        return Err(self.err_here("VARIADIC argument must be last"));
                    }
                    break;
                }
                if kind == CallKind::SqlSyntax
                    && self.peeked == Tok::Op(",")
                    && ((name == "json_scalar" && args.len() == 1)
                        || (name == "nullif" && args.len() == 2))
                {
                    return Err(self.syntax_error_here());
                }
                if !self.eat_op(",")? {
                    break;
                }
            }
        }
        // Optional aggregate `ORDER BY` (e.g. `string_agg(x, ',' ORDER BY y)`).
        if kind == CallKind::SqlSyntax && self.peeked == Tok::Ident("order") {
            return Err(self.syntax_error_here());
        }
        let order_by = if self.peeked == Tok::Ident("order") {
            self.advance()?;
            self.expect_ident("by")?;
            self.order_by_items()?
        } else {
            &[]
        };
        if self.peeked != Tok::Op(")")
            || (kind == CallKind::SqlSyntax
                && ((matches!(
                    name,
                    "coalesce" | "greatest" | "least" | "grouping" | "xmlconcat"
                ) && args.is_empty())
                    || (name == "nullif" && args.len() != 2)
                    || (name == "json_scalar" && args.len() != 1)))
        {
            return Err(self.syntax_error_here());
        }
        self.expect_op(")")?;
        if kind == CallKind::SqlSyntax
            && matches!(self.peeked, Tok::Ident("within" | "filter" | "over"))
        {
            return Err(self.syntax_error_here());
        }
        // Ordered-set aggregate: `agg(direct_args) WITHIN GROUP (ORDER BY ...)`.
        // The WITHIN GROUP ordering is the aggregated input; it is carried in the
        // same `order_by` slot.
        let order_by = if self.peeked == Tok::Ident("within") {
            self.advance()?;
            self.expect_ident("group")?;
            self.expect_op("(")?;
            self.expect_ident("order")?;
            self.expect_ident("by")?;
            let items = self.order_by_items()?;
            self.expect_op(")")?;
            items
        } else {
            order_by
        };
        let filter = self.parse_filter()?;
        let over = self.parse_over()?;
        let args = args.as_slice();
        if matches!(name, "nextval" | "currval" | "setval")
            && let Some(first) = args.first()
        {
            self.record_catalog_literal(first, super::CatalogLiteralKind::QualifiedName)?;
        }
        let argument_names = if saw_named {
            argument_names.as_slice()
        } else {
            &[]
        };
        self.arena_expr(Expr::Call {
            kind,
            bound_oid: None,
            bound_strict: None,
            source_position: crate::sql::ast::SourcePosition::new(source_position),
            name,
            args,
            argument_names,
            variadic,
            star: false,
            distinct,
            order_by,
            over,
            filter,
        })
    }

    fn sql_json_array_aggregate(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        let value = self.expression(0)?;
        let value = self.sql_json_format_argument(value)?;
        let order_by = if self.eat_ident("order")? {
            self.expect_ident("by")?;
            self.order_by_items()?
        } else {
            &[]
        };
        let absent = if self.eat_ident("null")? {
            self.expect_ident("on")?;
            self.expect_ident("null")?;
            false
        } else {
            if self.eat_ident("absent")? {
                self.expect_ident("on")?;
                self.expect_ident("null")?;
            }
            true
        };
        let (result, type_name, type_mod) =
            self.sql_json_returning(SqlJsonReturning::Constructor)?;
        self.expect_op(")")?;
        let filter = self.parse_filter()?;
        let over = self.parse_over()?;
        let aggregate = self.arena_expr(Expr::Call {
            kind: CallKind::SqlSyntax,
            bound_oid: None,
            bound_strict: None,
            source_position,
            name: match (absent, result == "jsonb") {
                (true, false) => "__json_arrayagg_absent_json",
                (false, false) => "__json_arrayagg_null_json",
                (true, true) => "__json_arrayagg_absent_jsonb",
                (false, true) => "__json_arrayagg_null_jsonb",
            },
            args: self.arena_slice(&[value])?,
            argument_names: &[],
            variadic: false,
            star: false,
            distinct: false,
            order_by,
            over,
            filter,
        })?;
        self.sql_json_aggregate_result(aggregate, result, type_name, type_mod)
    }

    fn sql_json_object_aggregate(&mut self) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        let key = self.expression(0)?;
        if !self.eat_ident("value")? && !self.eat_op(":")? {
            return Err(self.syntax_error_here());
        }
        let value = self.expression(0)?;
        let value = self.sql_json_format_argument(value)?;
        let absent = if self.eat_ident("absent")? {
            self.expect_ident("on")?;
            self.expect_ident("null")?;
            true
        } else {
            if self.eat_ident("null")? {
                self.expect_ident("on")?;
                self.expect_ident("null")?;
            }
            false
        };
        let unique = if self.eat_ident("with")? {
            self.expect_ident("unique")?;
            self.eat_ident("keys")?;
            true
        } else {
            if self.eat_ident("without")? {
                self.expect_ident("unique")?;
                self.eat_ident("keys")?;
            }
            false
        };
        let (result, type_name, type_mod) =
            self.sql_json_returning(SqlJsonReturning::Constructor)?;
        self.expect_op(")")?;
        let filter = self.parse_filter()?;
        let over = self.parse_over()?;
        let aggregate = self.arena_expr(Expr::Call {
            kind: CallKind::SqlSyntax,
            bound_oid: None,
            bound_strict: None,
            source_position,
            name: match (absent, unique, result == "jsonb") {
                (false, false, false) => "__json_objectagg_null_json",
                (true, false, false) => "__json_objectagg_absent_json",
                (false, true, false) => "__json_objectagg_null_unique_json",
                (true, true, false) => "__json_objectagg_absent_unique_json",
                (false, false, true) => "__json_objectagg_null_jsonb",
                (true, false, true) => "__json_objectagg_absent_jsonb",
                (false, true, true) => "__json_objectagg_null_unique_jsonb",
                (true, true, true) => "__json_objectagg_absent_unique_jsonb",
            },
            args: self.arena_slice(&[key, value])?,
            argument_names: &[],
            variadic: false,
            star: false,
            distinct: false,
            order_by: &[],
            over,
            filter,
        })?;
        self.sql_json_aggregate_result(aggregate, result, type_name, type_mod)
    }

    fn sql_json_aggregate_result(
        &mut self,
        aggregate: &'a Expr<'a>,
        result: &str,
        type_name: &'a str,
        type_mod: i32,
    ) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        if result == "bytea" {
            return self.plain_call("__json_serialize_bytea", &[aggregate]);
        }
        if result == "text" || crate::sql::types::ColType::from_sql_name(type_name).is_none() {
            let aggregate = self.sql_json_assignment_fit(aggregate, type_name, type_mod)?;
            return self.arena_expr(Expr::Cast {
                source_position,
                binding: CastBinding::Resolve,
                context: CastContext::Explicit,
                operand: aggregate,
                type_name,
                type_mod,
            });
        }
        Ok(aggregate)
    }

    /// Consumes an operator or identifier token, returning its text (used
    /// inside `OPERATOR(...)`, where a schema name and the symbol both appear).
    pub(super) fn any_op_token(&mut self) -> Result<&'a str, ParseError> {
        let t = self.peeked;
        match t {
            Tok::Op(o) => {
                self.advance()?;
                Ok(o)
            }
            Tok::Ident(s) => {
                self.advance()?;
                Ok(s)
            }
            _ => Err(self.syntax_error_here()),
        }
    }

    /// `x [NOT] LIKE ANY/ALL (array or subquery)` after its quantifier: a
    /// negated match is the negation of the opposite quantifier.
    fn quantified_pattern(
        &mut self,
        operator_at: usize,
        operand: &'a Expr<'a>,
        operator: BinaryOp,
        negated: bool,
        all: bool,
    ) -> Result<&'a Expr<'a>, ParseError> {
        self.expect_op("(")?;
        let operator = if negated {
            match operator {
                BinaryOp::Like => BinaryOp::NotLike,
                BinaryOp::ILike => BinaryOp::NotILike,
                BinaryOp::RegexMatch => BinaryOp::RegexNotMatch,
                BinaryOp::RegexIMatch => BinaryOp::RegexNotIMatch,
                other => other,
            }
        } else {
            operator
        };
        if self.quantified_subquery_follows()? {
            let select = self.query_select()?;
            self.expect_op(")")?;
            let select = self
                .arena
                .alloc(select)
                .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
            self.arena_expr_at(
                Expr::QuantifiedSubquery {
                    operand,
                    operator,
                    select,
                    all,
                },
                operator_at,
            )
        } else {
            let array = self.expression(0)?;
            self.expect_op(")")?;
            self.arena_expr(Expr::AnyAll {
                source_position: SourcePosition::new(Some(operator_at)),
                operand,
                operator,
                array,
                all,
            })
        }
    }

    /// Whether `op ANY (` opens a subquery rather than an array expression:
    /// a query, possibly wrapped in parentheses that close together right
    /// before ANY's own, as PostgreSQL's `select_with_parens` reads it.
    /// Whether a query opens at the peeked token, inside parentheses that
    /// would otherwise hold an expression: `SELECT`, `WITH`, `TABLE`, or
    /// `VALUES` before its first row (a column may be named `values`).
    pub(super) fn subquery_follows(&self) -> Result<bool, ParseError> {
        Ok(match self.peeked {
            Tok::Ident("select" | "with" | "table") => true,
            Tok::Ident("values") => self.lookahead(1)? == Tok::Op("("),
            _ => false,
        })
    }

    fn quantified_subquery_follows(&mut self) -> Result<bool, ParseError> {
        let starts_query =
            |token: Tok<'_>| matches!(token, Tok::Ident("select" | "with" | "values"));
        if starts_query(self.peeked) {
            return Ok(true);
        }
        if self.peeked != Tok::Op("(") {
            return Ok(false);
        }
        let mark = self.lexer.mark();
        let result = (|| {
            let mut wrappers = 1usize;
            let mut next = self.next_raw_token()?;
            while next == Tok::Op("(") {
                wrappers += 1;
                next = self.next_raw_token()?;
            }
            if !starts_query(next) {
                return Ok(false);
            }
            let mut depth = wrappers;
            loop {
                match next {
                    Tok::Eof => return Ok(false),
                    Tok::Op("(") => depth += 1,
                    // ANY's own parenthesis, with every wrapper closed.
                    Tok::Op(")") if depth == 0 => return Ok(true),
                    Tok::Op(")") => {
                        depth -= 1;
                        if depth < wrappers {
                            // A wrapper closed: what follows must close the
                            // next one or continue the query at this level.
                            wrappers = depth;
                            next = self.next_raw_token()?;
                            let continues = matches!(
                                next,
                                Tok::Op(")")
                                    | Tok::Ident(
                                        "union"
                                            | "intersect"
                                            | "except"
                                            | "order"
                                            | "limit"
                                            | "offset"
                                            | "fetch"
                                            | "for"
                                    )
                            );
                            if !continues {
                                return Ok(false);
                            }
                            continue;
                        }
                    }
                    _ => {}
                }
                next = self.next_raw_token()?;
            }
        })();
        self.lexer.reset(mark);
        result
    }

    fn next_raw_token(&mut self) -> Result<Tok<'a>, ParseError> {
        self.lexer
            .next_token()
            .map_err(|error| ParseError::lexical(error, self.text))
    }

    /// Builds an expression for an explicit `OPERATOR(operator)` symbol.
    pub(super) fn build_operator(
        &self,
        source_position: SourcePosition,
        schema: Option<&'a str>,
        operator: &'a str,
        left: &'a Expr<'a>,
        right: &'a Expr<'a>,
    ) -> Result<&'a Expr<'a>, ParseError> {
        if matches!(operator, "~" | "!~" | "~*" | "!~*")
            && schema.is_none_or(|schema| schema.eq_ignore_ascii_case("pg_catalog"))
        {
            return self.arena_expr(Expr::Match {
                source_position,
                operand: left,
                pattern: right,
                negated: operator.starts_with('!'),
                case_insensitive: operator.ends_with('*'),
            });
        }
        if schema.is_some() {
            return self.catalog_operator_expr(source_position, schema, operator, left, right);
        }
        let bop = match operator {
            "=" => BinaryOp::Eq,
            "<>" | "!=" => BinaryOp::NotEq,
            "<" => BinaryOp::Lt,
            "<=" => BinaryOp::LtEq,
            ">" => BinaryOp::Gt,
            ">=" => BinaryOp::GtEq,
            "+" => BinaryOp::Add,
            "-" => BinaryOp::Sub,
            "*" => BinaryOp::Mul,
            "/" => BinaryOp::Div,
            "%" => BinaryOp::Mod,
            "||" => BinaryOp::Concat,
            "@@" => BinaryOp::TextSearchMatch,
            "@@@" => BinaryOp::TextSearchMatchAlias,
            "<->" => BinaryOp::TextSearchPhrase,
            _ => return self.catalog_operator_expr(source_position, schema, operator, left, right),
        };
        self.arena_expr(Expr::Binary {
            source_position,
            operator: bop,
            left,
            right,
        })
    }

    fn catalog_operator_expr(
        &self,
        source_position: SourcePosition,
        schema: Option<&'a str>,
        operator: &'a str,
        left: &'a Expr<'a>,
        right: &'a Expr<'a>,
    ) -> Result<&'a Expr<'a>, ParseError> {
        let encoded = crate::stack_format!(
            260,
            "{}{}\u{1f}{}",
            crate::sql::ast::CATALOG_OPERATOR_CALL_PREFIX,
            schema.unwrap_or(""),
            operator
        );
        if encoded.is_truncated() {
            return Err(self.err_here("operator identity is too long"));
        }
        let name = self
            .arena
            .alloc_str(encoded.as_str())
            .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
        let args = self.arena_slice(&[left, right])?;
        self.arena_expr(Expr::Call {
            kind: CallKind::SqlSyntax,
            bound_oid: None,
            bound_strict: None,
            source_position,
            name,
            args,
            argument_names: &[],
            variadic: false,
            star: false,
            distinct: false,
            order_by: &[],
            over: None,
            filter: None,
        })
    }

    fn catalog_prefix_operator_expr(
        &self,
        source_position: SourcePosition,
        schema: Option<&'a str>,
        operator: &'a str,
        operand: &'a Expr<'a>,
    ) -> Result<&'a Expr<'a>, ParseError> {
        let encoded = crate::stack_format!(
            260,
            "{}{}\u{1f}{}",
            crate::sql::ast::CATALOG_OPERATOR_CALL_PREFIX,
            schema.unwrap_or(""),
            operator
        );
        if encoded.is_truncated() {
            return Err(self.err_here("operator identity is too long"));
        }
        let name = self
            .arena
            .alloc_str(encoded.as_str())
            .map_err(|_| self.arena_full("statement too large for SQL arena"))?;
        self.arena_expr(Expr::Call {
            kind: CallKind::SqlSyntax,
            bound_oid: None,
            bound_strict: None,
            source_position,
            name,
            args: self.arena_slice(&[operand])?,
            argument_names: &[],
            variadic: false,
            star: false,
            distinct: false,
            order_by: &[],
            over: None,
            filter: None,
        })
    }

    /// Parses an SQL interval qualifier into the same typed modifier used by
    /// columns and domains. Compact range input is normalized to the verbose
    /// form consumed by the interval value parser; ordinary unit-bearing input
    /// stays intact and is constrained later by the typed coercion boundary.
    /// `literal_at` is where the literal was written, which a value the
    /// qualifier rejects is reported at.
    pub(super) fn interval_with_qualifier(
        &mut self,
        lit: &'a str,
        type_at: Option<usize>,
        literal_at: Option<usize>,
    ) -> Result<(&'a str, i32), ParseError> {
        let Some((word, _)) = self.peek_interval_field() else {
            return Ok((lit, -1));
        };
        let first = crate::sql::types::IntervalField::parse(word)
            .expect("interval keyword maps to a typed field");
        self.advance()?;
        let mut precision = None;
        if self.peeked == Tok::Op("(") {
            if first != crate::sql::types::IntervalField::Second {
                return Err(self.err_here(
                    "interval precision is allowed only when SECOND is the trailing field",
                ));
            }
            precision = Some(self.interval_precision(type_at)?);
        }
        // PostgreSQL's grammar starts a range only at YEAR, DAY, HOUR or
        // MINUTE, and ends it at a finer field; anything else fails at the
        // token where the grammar stops.
        if self.peeked == Tok::Ident("to") && matches!(word, "month" | "second") {
            return Err(self.syntax_error_here());
        }
        if self.eat_ident("to")? {
            // YEAR TO MONTH carries a self-contained `Y-M` format; the clock
            // ranges (DAY/HOUR/MINUTE TO ...) carry a `D H:M:S` value truncated
            // to the trailing field. Each field pair is a valid ordering only
            // from a coarser field to a finer one.
            if word == "year" {
                if self.eat_ident("month")? {
                    let normalized = if lit.bytes().any(|byte| byte.is_ascii_alphabetic()) {
                        lit
                    } else {
                        self.year_to_month(lit, literal_at)?
                    };
                    let modifier = crate::sql::types::TypeMod::IntervalMod {
                        range: crate::sql::types::IntervalRange::YearToMonth,
                        precision: None,
                    }
                    .encode();
                    return Ok((normalized, modifier));
                }
                return Err(self.syntax_error_here());
            }
            let Some(start) = clock_field_ordinal(word) else {
                return Err(self.syntax_error_here());
            };
            let Some((end_word, _)) = self.peek_interval_field() else {
                return Err(self.syntax_error_here());
            };
            let Some(end) = clock_field_ordinal(end_word) else {
                return Err(self.syntax_error_here());
            };
            if end <= start {
                return Err(self.syntax_error_here());
            }
            self.advance()?;
            if self.peeked == Tok::Op("(") {
                if end_word != "second" {
                    return Err(self.err_here(
                        "interval precision is allowed only when SECOND is the trailing field",
                    ));
                }
                precision = Some(self.interval_precision(type_at)?);
            }
            let last = crate::sql::types::IntervalField::parse(end_word)
                .expect("interval keyword maps to a typed field");
            let range = crate::sql::types::IntervalRange::from_bounds(first, last)
                .ok_or_else(|| self.err_here("invalid interval field range"))?;
            let normalized = if lit.bytes().any(|byte| byte.is_ascii_alphabetic()) {
                lit
            } else {
                self.clock_range(lit, start, end, literal_at)?
            };
            let modifier = crate::sql::types::TypeMod::IntervalMod { range, precision }.encode();
            return Ok((normalized, modifier));
        }
        let value = lit.trim();
        let numeric = value.strip_prefix(['-', '+']).unwrap_or(value);
        let is_number = !numeric.is_empty()
            && numeric.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && numeric.bytes().filter(|&b| b == b'.').count() <= 1;
        let normalized = if is_number {
            let combined = crate::stack_format!(64, "{} {}", value, word);
            self.arena
                .alloc_str(combined.as_str())
                .map_err(|_| self.arena_full("interval literal too large for SQL arena"))?
        } else {
            lit
        };
        let range = crate::sql::types::IntervalRange::from_bounds(first, first)
            .expect("single interval field is a valid range");
        Ok((
            normalized,
            crate::sql::types::TypeMod::IntervalMod { range, precision }.encode(),
        ))
    }

    fn interval_precision(&mut self, type_at: Option<usize>) -> Result<u8, ParseError> {
        match crate::sql::types::TypeMod::decode(
            crate::sql::types::ColType::Interval,
            self.type_modifier("interval", true, type_at)?,
        ) {
            crate::sql::types::TypeMod::IntervalMod {
                precision: Some(precision),
                ..
            } => Ok(precision),
            _ => unreachable!("interval precision parser returns an interval modifier"),
        }
    }

    /// Catalog-qualified builtin literals share the ordinary type parser;
    /// schema qualification never enables SQL constructors or column aliases.
    fn qualified_builtin_type_literal(
        &mut self,
        schema: &str,
        name: &'a str,
        type_at: usize,
    ) -> Result<Option<&'a Expr<'a>>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        if schema != "pg_catalog" || crate::sql::types::ColType::from_sql_name(name).is_none() {
            return Ok(None);
        }
        let modified =
            self.peeked == Tok::Op("(") && self.typed_literal_with_modifier_ahead(name)?;
        if (modified || matches!(self.peeked, Tok::Str(_)))
            && crate::sql::catalog::builtin_type_identity(name, false).is_none()
        {
            return Err(ParseError {
                at: self.peek_at,
                message: crate::stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "type \"pg_catalog.{}\" does not exist",
                    name
                ),
                sqlstate: crate::sql::eval::sqlstate::UNDEFINED_OBJECT,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            });
        }
        if modified {
            return self.modified_typed_literal(name, false, type_at).map(Some);
        }
        let Tok::Str(literal) = self.peeked else {
            return Ok(None);
        };
        let source = super::NamespaceSource {
            start: self.peek_at,
            end: self.lexer.token_end(),
        };
        self.advance()?;
        let operand = self.arena_expr(Expr::Str(literal))?;
        self.record_string_literal(operand, source)?;
        if let Some(kind) = super::CatalogLiteralKind::for_cast(name) {
            self.record_catalog_literal(operand, kind)?;
        }
        self.arena_expr(Expr::Cast {
            source_position,
            binding: CastBinding::Resolve,
            context: CastContext::Explicit,
            operand,
            type_name: name,
            type_mod: -1,
        })
        .map(Some)
    }

    /// A modifier-bearing typed constant and a function call share the same
    /// `name (` prefix. PostgreSQL resolves the former only when a string
    /// follows the complete modifier (and the optional temporal zone words),
    /// so bounded lexical lookahead keeps the two grammar paths disjoint.
    fn typed_literal_with_modifier_ahead(&self, name: &str) -> Result<bool, ParseError> {
        if crate::sql::types::ColType::from_sql_name(name).is_none() {
            return Ok(false);
        }
        let mut lookahead = self.lexer.clone();
        let mut depth = 1_usize;
        let mut token = lookahead
            .next_token()
            .map_err(|error| ParseError::lexical(error, self.text))?;
        loop {
            match token {
                Tok::Op("(") => depth += 1,
                Tok::Op(")") => {
                    depth -= 1;
                    if depth == 0 {
                        token = lookahead
                            .next_token()
                            .map_err(|error| ParseError::lexical(error, self.text))?;
                        break;
                    }
                }
                Tok::Eof => return Ok(false),
                _ => {}
            }
            token = lookahead
                .next_token()
                .map_err(|error| ParseError::lexical(error, self.text))?;
        }
        if (name.eq_ignore_ascii_case("timestamp") || name.eq_ignore_ascii_case("time"))
            && (token == Tok::Ident("with") || token == Tok::Ident("without"))
        {
            if lookahead
                .next_token()
                .map_err(|error| ParseError::lexical(error, self.text))?
                != Tok::Ident("time")
                || lookahead
                    .next_token()
                    .map_err(|error| ParseError::lexical(error, self.text))?
                    != Tok::Ident("zone")
            {
                return Ok(false);
            }
            token = lookahead
                .next_token()
                .map_err(|error| ParseError::lexical(error, self.text))?;
        }
        Ok(matches!(token, Tok::Str(_)))
    }

    /// `name(modifiers) 'literal'`, with `name` starting at `type_at`; a
    /// keyword spelling (`varchar(3) 'x'`) takes PostgreSQL's keyword grammar.
    fn modified_typed_literal(
        &mut self,
        mut name: &'a str,
        keyword_spelling: bool,
        type_at: usize,
    ) -> Result<&'a Expr<'a>, ParseError> {
        let source_position = SourcePosition::new(Some(self.peek_at));
        let float = keyword_spelling && name.eq_ignore_ascii_case("float");
        let typmods = if float {
            name = self.float_precision_type()?;
            None
        } else {
            Some(self.written_typmods(
                keyword_spelling
                    && matches!(
                        name,
                        "varchar" | "char" | "character" | "timestamp" | "time" | "interval"
                    ),
            )?)
        };
        if keyword_spelling && matches!(name, "timestamp" | "time") {
            if self.eat_ident("with")? {
                self.expect_ident("time")?;
                self.expect_ident("zone")?;
                name = if name == "timestamp" {
                    "timestamptz"
                } else {
                    "timetz"
                };
            } else if self.eat_ident("without")? {
                self.expect_ident("time")?;
                self.expect_ident("zone")?;
            }
        }
        let type_mod = match typmods {
            Some(typmods) => {
                self.checked_typmod(name, typmods, Some(type_at), format_args!("{name}"))?
            }
            None => -1,
        };
        let Tok::Str(literal) = self.peeked else {
            return Err(self.syntax_error_here());
        };
        self.advance()?;
        // PostgreSQL's `INTERVAL (p) 'literal'` takes no trailing field.
        if name == "interval" && self.peek_interval_field().is_some() {
            return Err(self.syntax_error_here());
        }
        let operand = self.arena_expr(Expr::Str(literal))?;
        self.arena_expr(Expr::Cast {
            source_position,
            binding: CastBinding::Resolve,
            context: CastContext::Explicit,
            operand,
            type_name: name,
            type_mod,
        })
    }

    /// `INTERVAL '1-2' YEAR TO MONTH`: the `Y-M` value is years and months, a
    /// bare number is months (the trailing field), and the leading sign applies
    /// to both. The month part must be 0..11, since twelve months is a year;
    /// PostgreSQL rejects `1-13` as out of range. The value is rewritten to the
    /// `N year M month` form the interval parser already understands.
    fn year_to_month(
        &mut self,
        lit: &'a str,
        literal_at: Option<usize>,
    ) -> Result<&'a str, ParseError> {
        let out_of_range = || ParseError {
            at: self.peek_at,
            message: crate::stack_format!(
                super::PARSE_MESSAGE_BYTES,
                "interval field value out of range: \"{}\"",
                lit
            ),
            sqlstate: sqlstate::INTERVAL_FIELD_OVERFLOW,
            cursor: literal_at,
            hint: None,
            near: None,
            detail: None,
        };
        // A part that is not a number at all is malformed input (22007); a
        // number that is simply too large for its field is out of range (22015).
        let bad_syntax = || ParseError {
            at: self.peek_at,
            message: crate::stack_format!(
                super::PARSE_MESSAGE_BYTES,
                "invalid input syntax for type interval: \"{}\"",
                lit
            ),
            sqlstate: sqlstate::INVALID_DATETIME_FORMAT,
            cursor: literal_at,
            hint: None,
            near: None,
            detail: None,
        };
        let value = lit.trim();
        let (sign, rest) = match value.strip_prefix('-') {
            Some(r) => ("-", r),
            None => ("", value.strip_prefix('+').unwrap_or(value)),
        };
        let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let combined = match rest.split_once('-') {
            Some((years, months)) => {
                if !all_digits(years) || !all_digits(months) {
                    return Err(bad_syntax());
                }
                // Twelve or more months would carry into the year field, which
                // the two-field form does not permit.
                if months.parse::<u32>().map_err(|_| out_of_range())? > 11 {
                    return Err(out_of_range());
                }
                crate::stack_format!(
                    48,
                    "{s}{y} year {s}{m} month",
                    s = sign,
                    y = years,
                    m = months
                )
            }
            None => {
                if !all_digits(rest) {
                    return Err(bad_syntax());
                }
                crate::stack_format!(48, "{s}{m} month", s = sign, m = rest)
            }
        };
        self.arena
            .alloc_str(combined.as_str())
            .map_err(|_| self.arena_full("interval literal too large for SQL arena"))
    }

    /// A clock `TO`-range qualifier — `INTERVAL '1 2:03:04' DAY TO SECOND` and
    /// its kin. The value is a day count (only when the range starts at DAY)
    /// followed by an `H:M:S` clock, truncated to the trailing field. Rather
    /// than teach the interval parser the colon rules — a two-part clock is
    /// `H:M` or `M:S` depending on the leading field, a three-part clock is
    /// always `H:M:S`, and a bare number takes the trailing field — the value
    /// is decoded here into components and re-emitted as the unambiguous
    /// `N day N hour N minute N second` form the parser already sums. Day and
    /// clock carry independent signs, as PostgreSQL keeps them.
    fn clock_range(
        &mut self,
        lit: &'a str,
        start: u8,
        end: u8,
        literal_at: Option<usize>,
    ) -> Result<&'a str, ParseError> {
        let bad = || ParseError {
            at: self.peek_at,
            message: crate::stack_format!(
                super::PARSE_MESSAGE_BYTES,
                "invalid input syntax for type interval: \"{}\"",
                lit
            ),
            sqlstate: sqlstate::INVALID_DATETIME_FORMAT,
            cursor: literal_at,
            hint: None,
            near: None,
            detail: None,
        };
        let value = lit.trim();

        // A single scalar with no day separator and no clock takes the trailing
        // field: `'5' DAY TO HOUR` is five hours, `'100' MINUTE TO SECOND` a
        // hundred seconds.
        if !value.contains([' ', ':']) {
            return self.scalar_in_field(lit, value, end);
        }

        // Components in the order the parser will read them back.
        let mut days = 0i64;
        let mut hours = 0i64;
        let mut minutes = 0i64;
        let mut sec_whole = 0i64;
        let mut sec_frac: &str = "";

        // The clock, and the day count when the range starts at DAY.
        let clock = if start == FIELD_DAY {
            let (day_str, clock) = value.split_once(' ').ok_or_else(bad)?;
            days = parse_signed_int(day_str.trim()).ok_or_else(bad)?;
            clock.trim()
        } else {
            value
        };

        // The clock's own sign, independent of the day's.
        let (clock_neg, clock) = match clock.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, clock.strip_prefix('+').unwrap_or(clock)),
        };
        // The field a two-part clock begins at: HOUR after a day or when the
        // range starts at DAY/HOUR, MINUTE when the range starts at MINUTE.
        let clock_start = if start == FIELD_MINUTE {
            FIELD_MINUTE
        } else {
            FIELD_HOUR
        };
        let mut parts = clock.split(':');
        let a = parts.next().unwrap_or("");
        let b = parts.next();
        let c = parts.next();
        if parts.next().is_some() {
            return Err(bad());
        }
        match (b, c) {
            // Three parts are always hours:minutes:seconds.
            (Some(bb), Some(cc)) => {
                hours = parse_uint(a).ok_or_else(bad)?;
                minutes = parse_uint(bb).ok_or_else(bad)?;
                let (w, f) = split_seconds(cc).ok_or_else(bad)?;
                sec_whole = w;
                sec_frac = f;
            }
            // Two parts start at the clock's leading field.
            (Some(bb), None) => {
                if clock_start == FIELD_HOUR {
                    hours = parse_uint(a).ok_or_else(bad)?;
                    minutes = parse_uint(bb).ok_or_else(bad)?;
                } else {
                    minutes = parse_uint(a).ok_or_else(bad)?;
                    let (w, f) = split_seconds(bb).ok_or_else(bad)?;
                    sec_whole = w;
                    sec_frac = f;
                }
            }
            // One part after a day is the field just below DAY, i.e. hours.
            (None, None) => {
                hours = parse_uint(a).ok_or_else(bad)?;
            }
            (None, Some(_)) => unreachable!("split yields no third part without a second"),
        }
        if clock_neg {
            hours = -hours;
            minutes = -minutes;
        }

        // Truncate to the trailing field by zeroing everything finer.
        if end < FIELD_HOUR {
            hours = 0;
        }
        if end < FIELD_MINUTE {
            minutes = 0;
        }
        if end < FIELD_SECOND {
            sec_whole = 0;
            sec_frac = "";
        }

        // Seconds carry the clock's sign on the whole `S.f` value together, so a
        // fractional-only negative second (`-0.5`) keeps its sign.
        let sec_sign = if clock_neg { "-" } else { "" };
        let combined = crate::stack_format!(
            super::PARSE_MESSAGE_BYTES,
            "{} day {} hour {} minute {}{}.{} second",
            days,
            hours,
            minutes,
            sec_sign,
            sec_whole,
            if sec_frac.is_empty() { "0" } else { sec_frac }
        );
        self.arena
            .alloc_str(combined.as_str())
            .map_err(|_| self.arena_full("interval literal too large for SQL arena"))
    }

    /// A bare number interpreted in a single field for a range qualifier — the
    /// trailing field of a `TO` range. Truncates toward zero for every field
    /// but SECOND, as the single-field qualifier does.
    fn scalar_in_field(
        &mut self,
        lit: &'a str,
        value: &str,
        field: u8,
    ) -> Result<&'a str, ParseError> {
        let numeric = value.strip_prefix(['-', '+']).unwrap_or(value);
        let is_number = !numeric.is_empty()
            && numeric.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && numeric.bytes().filter(|&b| b == b'.').count() <= 1;
        if !is_number {
            return Err(ParseError {
                at: self.peek_at,
                message: crate::stack_format!(
                    super::PARSE_MESSAGE_BYTES,
                    "invalid input syntax for type interval: \"{}\"",
                    lit
                ),
                sqlstate: sqlstate::INVALID_DATETIME_FORMAT,
                cursor: None,
                hint: None,
                near: None,
                detail: None,
            });
        }
        let (word, keep_fraction) = clock_field_word(field);
        let magnitude = if keep_fraction {
            value
        } else {
            value.split_once('.').map_or(value, |(head, _)| head)
        };
        let combined = crate::stack_format!(64, "{} {}", magnitude, word);
        self.arena
            .alloc_str(combined.as_str())
            .map_err(|_| self.arena_full("interval literal too large for SQL arena"))
    }

    /// The interval field keyword under the cursor, as `(unit word, keeps a
    /// fractional part)`. SECOND keeps its fraction; the coarser fields do not.
    fn peek_interval_field(&self) -> Option<(&'static str, bool)> {
        let Tok::Ident(word) = self.peeked else {
            return None;
        };
        Some(match word {
            "year" => ("year", false),
            "month" => ("month", false),
            "day" => ("day", false),
            "hour" => ("hour", false),
            "minute" => ("minute", false),
            "second" => ("second", true),
            _ => return None,
        })
    }

    /// `left IS [NOT] DISTINCT FROM right`, located at its `IS`.
    pub(super) fn build_distinct_from(
        &self,
        source_position: SourcePosition,
        left: &'a Expr<'a>,
        right: &'a Expr<'a>,
        negated: bool,
    ) -> Result<&'a Expr<'a>, ParseError> {
        if left.is_row_constructor() && right.is_row_constructor() {
            // Row constructors are never NULL themselves; their fields are
            // compared pairwise, so NULL fields make neither side unknown.
            let same = self.plain_call(crate::sql::parser::ROWS_NOT_DISTINCT, &[left, right])?;
            return if negated {
                Ok(same)
            } else {
                // One construct: PostgreSQL's pairwise `IS DISTINCT FROM`s.
                self.arena_expr(Expr::Unary {
                    source_position: source_position.expanded(),
                    operator: UnaryOp::Not,
                    operand: same,
                })
            };
        }
        let l_null = self.arena_expr(Expr::IsNull {
            operand: left,
            negated: false,
        })?;
        let r_null = self.arena_expr(Expr::IsNull {
            operand: right,
            negated: false,
        })?;
        let both = self.arena_expr(Expr::Binary {
            source_position,
            operator: BinaryOp::And,
            left: l_null,
            right: r_null,
        })?;
        let either = self.arena_expr(Expr::Binary {
            source_position,
            operator: BinaryOp::Or,
            left: l_null,
            right: r_null,
        })?;
        // PostgreSQL's DistinctExpr calls the `=` operator's function and
        // negates its result; it never looks up `<>`.
        let equal = self.arena_expr(Expr::Binary {
            source_position,
            operator: BinaryOp::Eq,
            left,
            right,
        })?;
        let cmp = if negated {
            equal
        } else {
            self.arena_expr(Expr::Unary {
                source_position,
                operator: UnaryOp::Not,
                operand: equal,
            })?
        };
        let both_val = self.arena_expr(Expr::Bool(negated))?;
        let either_val = self.arena_expr(Expr::Bool(!negated))?;
        let whens = self.arena_slice(&[(both, both_val), (either, either_val)])?;
        self.arena_expr(Expr::Case {
            operand: None,
            whens,
            otherwise: Some(cmp),
            origin: crate::sql::ast::CaseOrigin::DistinctFrom { negated },
        })
    }

    pub(super) fn peek_binary_op(&self) -> Option<BinaryOp> {
        match self.peeked {
            Tok::Op("+") => Some(BinaryOp::Add),
            Tok::Op("-") => Some(BinaryOp::Sub),
            Tok::Op("*") => Some(BinaryOp::Mul),
            Tok::Op("/") => Some(BinaryOp::Div),
            Tok::Op("%") => Some(BinaryOp::Mod),
            Tok::Op("=") => Some(BinaryOp::Eq),
            Tok::Op("<>") | Tok::Op("!=") => Some(BinaryOp::NotEq),
            Tok::Op("<") => Some(BinaryOp::Lt),
            Tok::Op("<=") => Some(BinaryOp::LtEq),
            Tok::Op(">") => Some(BinaryOp::Gt),
            Tok::Op(">=") => Some(BinaryOp::GtEq),
            Tok::Op("~<~") => Some(BinaryOp::PatternLt),
            Tok::Op("~<=~") => Some(BinaryOp::PatternLtEq),
            Tok::Op("~>~") => Some(BinaryOp::PatternGt),
            Tok::Op("~>=~") => Some(BinaryOp::PatternGtEq),
            Tok::Op("||") => Some(BinaryOp::Concat),
            Tok::Op("@@") => Some(BinaryOp::TextSearchMatch),
            Tok::Op("@@@") => Some(BinaryOp::TextSearchMatchAlias),
            Tok::Op("<->") => Some(BinaryOp::TextSearchPhrase),
            Tok::Op("->") => Some(BinaryOp::JsonGet),
            Tok::Op("->>") => Some(BinaryOp::JsonGetText),
            Tok::Op("#>") => Some(BinaryOp::JsonPath),
            Tok::Op("#>>") => Some(BinaryOp::JsonPathText),
            Tok::Op("#-") => Some(BinaryOp::JsonDeletePath),
            Tok::Op("?") => Some(BinaryOp::JsonExists),
            Tok::Op("?|") => Some(BinaryOp::JsonExistsAny),
            Tok::Op("?&") => Some(BinaryOp::JsonExistsAll),
            Tok::Op("@?") => Some(BinaryOp::JsonPathExists),
            Tok::Op("^@") => Some(BinaryOp::StartsWith),
            Tok::Op("&") => Some(BinaryOp::BitAnd),
            Tok::Op("|") => Some(BinaryOp::BitOr),
            Tok::Op("#") => Some(BinaryOp::BitXor),
            Tok::Op("<<") => Some(BinaryOp::Shl),
            Tok::Op(">>") => Some(BinaryOp::Shr),
            Tok::Op("<<=") => Some(BinaryOp::NetContainedEq),
            Tok::Op(">>=") => Some(BinaryOp::NetContainsEq),
            Tok::Op("^") => Some(BinaryOp::Pow),
            Tok::Op("@>") => Some(BinaryOp::Contains),
            Tok::Op("<@") => Some(BinaryOp::ContainedBy),
            Tok::Op("&&") => Some(BinaryOp::Overlaps),
            Tok::Op("&<") => Some(BinaryOp::NotRightOf),
            Tok::Op("&>") => Some(BinaryOp::NotLeftOf),
            Tok::Op("-|-") => Some(BinaryOp::Adjacent),
            Tok::Op("~=") => Some(BinaryOp::Same),
            Tok::Op("<<|") => Some(BinaryOp::Below),
            Tok::Op("|>>") => Some(BinaryOp::Above),
            Tok::Op("&<|") => Some(BinaryOp::NotAbove),
            Tok::Op("|&>") => Some(BinaryOp::NotBelow),
            Tok::Op("<^") => Some(BinaryOp::BelowPoint),
            Tok::Op(">^") => Some(BinaryOp::AbovePoint),
            Tok::Ident("and") => Some(BinaryOp::And),
            Tok::Ident("or") => Some(BinaryOp::Or),
            _ => None,
        }
    }
}

/// Whether a token is spelled only from PostgreSQL's operator characters, so it
/// can name an operator. Punctuation such as `(`, `::`, `:=` and the PL/pgSQL
/// range `..` cannot.
fn is_operator_symbol(token: &str) -> bool {
    token
        .bytes()
        .all(|byte| b"+-*/<>=~!@#%^&|`?".contains(&byte))
}

/// Ordinals for the clock interval fields, coarse to fine. YEAR and MONTH are
/// not here — their range form is handled separately.
const FIELD_DAY: u8 = 0;
const FIELD_HOUR: u8 = 1;
const FIELD_MINUTE: u8 = 2;
const FIELD_SECOND: u8 = 3;

/// The clock field an interval keyword names, or `None` for YEAR/MONTH and
/// anything that is not a field.
fn clock_field_ordinal(word: &str) -> Option<u8> {
    Some(match word {
        "day" => FIELD_DAY,
        "hour" => FIELD_HOUR,
        "minute" => FIELD_MINUTE,
        "second" => FIELD_SECOND,
        _ => return None,
    })
}

/// The unit word for a clock field ordinal, and whether it keeps a fraction.
fn clock_field_word(field: u8) -> (&'static str, bool) {
    match field {
        FIELD_DAY => ("day", false),
        FIELD_HOUR => ("hour", false),
        FIELD_MINUTE => ("minute", false),
        _ => ("second", true),
    }
}

/// A non-negative integer, or `None` for anything else.
fn parse_uint(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// A signed integer (optional leading `+`/`-`), or `None`.
fn parse_signed_int(s: &str) -> Option<i64> {
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let v: i64 = parse_uint(rest)?;
    Some(if neg { -v } else { v })
}

/// Splits a seconds field into `(whole, fraction-digits)`; the fraction is the
/// text after the decimal point, empty when there is none.
fn split_seconds(s: &str) -> Option<(i64, &str)> {
    match s.split_once('.') {
        Some((w, f)) => {
            if !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((parse_uint(w)?, f))
        }
        None => Some((parse_uint(s)?, "")),
    }
}

/// The built-in operator an explicit `OPERATOR(name) ANY/ALL (...)` names.
fn quantified_operator(name: &str) -> Option<BinaryOp> {
    Some(match name {
        "~" => BinaryOp::RegexMatch,
        "~*" => BinaryOp::RegexIMatch,
        "!~" => BinaryOp::RegexNotMatch,
        "!~*" => BinaryOp::RegexNotIMatch,
        "~~" => BinaryOp::Like,
        "~~*" => BinaryOp::ILike,
        "!~~" => BinaryOp::NotLike,
        "!~~*" => BinaryOp::NotILike,
        _ => BinaryOp::from_operator_name(name)?,
    })
}
