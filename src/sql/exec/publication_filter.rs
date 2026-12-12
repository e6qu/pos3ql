//! A publication row filter (`FOR TABLE t WHERE (...)`), analysed as
//! PostgreSQL's `TransformPubWhereClauses` does: the condition is analysed
//! on its table and coerced to boolean, then `check_simple_rowfilter_expr`
//! allows only columns, constants, built-in operators, types and
//! collations, and immutable built-in functions. Every refusal is
//! `invalid publication WHERE expression` with a detail naming the rule,
//! positioned at the first offending node in PostgreSQL's walk order.

use super::*;

/// The system columns PostgreSQL resolves on every table.
const SYSTEM_COLUMNS: [&str; 6] = ["tableoid", "cmax", "xmax", "cmin", "xmin", "ctid"];

const SYSTEM_COLUMN: &str = "System columns are not allowed.";
const UNSUPPORTED_NODE: &str = "Only columns, constants, built-in operators, built-in data types, built-in collations, and immutable built-in functions are allowed.";
const USER_OPERATOR: &str = "User-defined operators are not allowed.";
const USER_TYPE: &str = "User-defined types are not allowed.";
const MUTABLE_FUNCTION: &str = "User-defined or built-in mutable functions are not allowed.";
const USER_COLLATION: &str = "User-defined collations are not allowed.";

/// Analyses `filter`, written as `text`, on `definition`, the table it is
/// published with. Returns the text the publication keeps: PostgreSQL
/// stores an untyped literal condition as the boolean it became.
pub(crate) fn analyse_publication_filter<'a, 't>(
    filter: &'a Expr<'a>,
    text: &'t str,
    slot: usize,
    definition: &TableDef,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'t str, SqlError> {
    crate::sql::error_position::with_analysis(|| {
        let mark = arena.mark();
        let analysed = analyse(filter, slot, definition, storage, txid, arena);
        // Only the verdict leaves; analysis scratch is discarded.
        unsafe { arena.rewind_to(mark) };
        analysed
    })?;
    Ok(ddl::constant_condition_text(filter).unwrap_or(text))
}

fn analyse<'a>(
    filter: &'a Expr<'a>,
    slot: usize,
    definition: &TableDef,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let relation = crate::storage::RelationDefinition::from_definition(definition);
    let columns = CatalogCols {
        remote_ctid: false,
        definition: Some(relation),
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    let row = describe::DefCols(relation);
    if let Some(parameter) = first_node(filter, &|node| matches!(node, Expr::Param(_))) {
        let Expr::Param(index) = parameter else {
            unreachable!("the first parameter is a parameter")
        };
        return Err(crate::sql::error_position::at_expression(
            sql_err!(
                sqlstate::UNDEFINED_PARAMETER,
                "there is no parameter ${}",
                index
            ),
            parameter,
        ));
    }
    if let Some(window) = first_node(filter, &|node| {
        matches!(node, Expr::Call { over: Some(_), .. })
    }) {
        return Err(crate::sql::error_position::at_expression(
            sql_err!(
                sqlstate::WINDOWING_ERROR,
                "window functions are not allowed in WHERE"
            ),
            window,
        ));
    }
    let returns_set =
        |node: &Expr<'_>| crate::sql::query::expression_has_project_set(node, storage, txid);
    if let Some(call) = first_node(filter, &|node| {
        let Expr::Call { args, .. } = node else {
            return false;
        };
        returns_set(node) && !args.iter().any(|argument| returns_set(argument))
    }) {
        return Err(crate::sql::error_position::at_expression(
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "set-returning functions are not allowed in WHERE"
            ),
            call,
        ));
    }
    // A system column analyses as one; only the walk below refuses it.
    if first_system_column(filter, definition).is_none() {
        crate::sql::query::analyse_sublinks(filter, storage, txid, arena, &row)?;
        let (type_oid, _) = infer_type_res(filter, &columns)
            .map_err(|error| crate::sql::error_position::type_miss_within(error, filter))?;
        crate::sql::query::check_literal_operands_typed(
            filter,
            &|other| {
                infer_type_res(other, &columns)
                    .ok()
                    .and_then(|(oid, _)| ColType::from_oid(oid))
            },
            storage,
            txid,
            arena,
        )?;
        if let Some(aggregate) =
            crate::sql::query::first_aggregate(filter, storage, txid, &columns, arena)?
        {
            return Err(crate::sql::error_position::at_expression(
                sql_err!(
                    sqlstate::GROUPING_ERROR,
                    "aggregate functions are not allowed in WHERE"
                ),
                aggregate,
            ));
        }
        ddl::require_boolean_condition(filter, type_oid, "PUBLICATION WHERE", storage, txid)?;
    }
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    let walk = Walk {
        slot,
        definition,
        columns: &columns,
        row: &row,
        catalog: &catalog,
        storage,
        txid,
        arena,
    };
    walk.check(filter)
}

/// The first node of `filter`, in PostgreSQL's walk order, that `wanted`
/// picks.
fn first_node<'a>(
    filter: &'a Expr<'a>,
    wanted: &dyn Fn(&Expr<'_>) -> bool,
) -> Option<&'a Expr<'a>> {
    if wanted(filter) {
        return Some(filter);
    }
    let mut found = None;
    let _ = crate::sql::query::walk_children(filter, &mut |child| {
        if found.is_none() {
            found = first_node(child, wanted);
        }
        Ok(())
    });
    found
}

/// The first reference to a system column, which the table's own columns
/// do not shadow.
fn first_system_column<'a>(filter: &'a Expr<'a>, definition: &TableDef) -> Option<&'a Expr<'a>> {
    if let Expr::Column { qualifier, name } = filter
        && qualifier.is_none_or(|qualifier| qualifier == definition.name.as_str())
        && definition.column_index(name).is_none()
        && SYSTEM_COLUMNS.contains(name)
    {
        return Some(filter);
    }
    let mut found = None;
    let _ = crate::sql::query::walk_children(filter, &mut |child| {
        if found.is_none() {
            found = first_system_column(child, definition);
        }
        Ok(())
    });
    found
}

/// What one analysed node is in PostgreSQL's expression tree.
enum Node {
    /// A node of a kind the filter may hold.
    Allowed,
    /// An operator application, which must use a built-in operator.
    Operator,
    SystemColumn,
    /// A node kind outside the filter's language: a sublink, an I/O or
    /// domain coercion, a field or subscript, an SQL value function.
    Unsupported,
}

struct Walk<'w, 'a> {
    slot: usize,
    definition: &'w TableDef,
    columns: &'w CatalogCols<'w>,
    row: &'w describe::DefCols<'w>,
    catalog: &'w dyn crate::sql::eval::CatalogAccess,
    storage: &'w Storage,
    txid: u32,
    arena: &'a Arena,
}

impl<'a> Walk<'_, 'a> {
    /// `check_simple_rowfilter_expr_walker`: each node before its children.
    fn check(&self, expression: &'a Expr<'a>) -> Result<(), SqlError> {
        let violation = match self.violation(expression) {
            Ok(violation) => violation,
            // This analysis cannot type a node over a system column; the
            // walk reaches the column and refuses it.
            Err(_) if first_system_column(expression, self.definition).is_some() => None,
            Err(error) => return Err(error),
        };
        if let Some(detail) = violation {
            let error = sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "invalid publication WHERE expression"
            );
            let error = match expression {
                Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) => {
                    crate::sql::error_position::at_node(error, expression)
                }
                // An infix operator's node starts at its left operand.
                Expr::Call {
                    kind: crate::sql::ast::CallKind::SqlSyntax,
                    name,
                    args: [left, _],
                    ..
                } if crate::sql::ast::catalog_operator_call(name).is_some() => {
                    crate::sql::error_position::at_expression(error, left)
                }
                _ => crate::sql::error_position::at_expression(error, expression),
            };
            return Err(crate::sql::error_position::with_detail(
                error,
                format_args!("{detail}"),
            ));
        }
        // A sublink was refused above; nothing below one is walked.
        crate::sql::query::walk_children(expression, &mut |child| self.check(child))
    }

    fn violation(&self, expression: &'a Expr<'a>) -> Result<Option<&'static str>, SqlError> {
        let (node, input_collation) = self.classify(expression)?;
        match node {
            Node::SystemColumn => return Ok(Some(SYSTEM_COLUMN)),
            Node::Unsupported => return Ok(Some(UNSUPPORTED_NODE)),
            Node::Allowed | Node::Operator => {}
        }
        let routines = crate::sql::planner_inputs::inline::node_routines(
            expression,
            self.columns,
            self.storage,
            self.txid,
            self.arena,
        )?;
        if matches!(node, Node::Operator) && routines.user_operator {
            return Ok(Some(USER_OPERATOR));
        }
        if user_object(self.type_oid(expression)?) {
            return Ok(Some(USER_TYPE));
        }
        if routines.mutable_or_user_function {
            return Ok(Some(MUTABLE_FUNCTION));
        }
        let (output, input) =
            crate::sql::eval::node_collations(expression, self.row, Some(self.catalog))?;
        if user_object(output.oid()) || (input_collation && user_object(input.oid())) {
            return Ok(Some(USER_COLLATION));
        }
        Ok(None)
    }

    /// `exprType`: a column keeps its declared type, a domain or enum
    /// included, and a whole row is the table's row type.
    fn type_oid(&self, expression: &'a Expr<'a>) -> Result<i32, SqlError> {
        let name = match expression {
            Expr::WholeRow(_) => {
                return Ok(crate::sql::catalog::table_row_type_oid(
                    self.storage,
                    self.slot,
                    false,
                ));
            }
            Expr::Column { name, .. } | Expr::SchemaColumn { name, .. } => *name,
            _ => return Ok(infer_type_res(expression, self.columns)?.0),
        };
        let Some(column) = self.definition.column_index(name) else {
            return Ok(crate::sql::catalog::table_row_type_oid(
                self.storage,
                self.slot,
                false,
            ));
        };
        let column = &self.definition.columns()[column];
        self.storage
            .routine_type_oid(column.ctype, column.user_type, self.txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "type of column \"{}\" is unavailable",
                    name
                )
            })
    }

    /// The node PostgreSQL's analysis makes of `expression`, and whether
    /// that node has an input collation (`exprInputCollation`).
    fn classify(&self, expression: &'a Expr<'a>) -> Result<(Node, bool), SqlError> {
        Ok(match expression {
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. }
            | Expr::BoundDefault { .. }
            | Expr::SchemaColumn { .. }
            | Expr::WholeRow(_)
            | Expr::Collate { .. }
            | Expr::IsNull { .. }
            | Expr::Array(_) => (Node::Allowed, false),
            Expr::Column { .. } if first_system_column(expression, self.definition).is_some() => {
                (Node::SystemColumn, false)
            }
            Expr::Column { .. } => (Node::Allowed, false),
            // The grammar folds a negated number into one constant.
            Expr::Unary {
                operator: crate::sql::ast::UnaryOp::Neg,
                operand: Expr::Int(_) | Expr::Float(_) | Expr::NumericLit(_),
                ..
            }
            | Expr::Unary {
                operator: crate::sql::ast::UnaryOp::Not,
                ..
            }
            | Expr::Binary {
                operator: crate::sql::ast::BinaryOp::And | crate::sql::ast::BinaryOp::Or,
                ..
            } => (Node::Allowed, false),
            Expr::Unary { .. }
            | Expr::Binary { .. }
            | Expr::InList { .. }
            | Expr::Like { .. }
            | Expr::Match { .. }
            | Expr::AnyAll { .. } => (Node::Operator, true),
            Expr::Case { origin, .. } => match origin {
                crate::sql::ast::CaseOrigin::DistinctFrom { .. } => (Node::Operator, true),
                crate::sql::ast::CaseOrigin::Written
                | crate::sql::ast::CaseOrigin::BooleanTest { .. }
                | crate::sql::ast::CaseOrigin::UnknownTest { .. } => (Node::Allowed, false),
            },
            Expr::Cast { operand, .. } => (self.cast_node(expression, operand)?, true),
            Expr::Call { kind, name, .. } => match kind {
                crate::sql::ast::CallKind::Routine => (Node::Allowed, true),
                crate::sql::ast::CallKind::SqlSyntax
                    if crate::sql::ast::catalog_operator_call(name).is_some() =>
                {
                    (Node::Operator, true)
                }
                crate::sql::ast::CallKind::SqlSyntax => match *name {
                    "nullif" => (Node::Operator, true),
                    "greatest" | "least" | "similar to" | "overlaps periods" => {
                        (Node::Allowed, true)
                    }
                    "coalesce" | "row" | "rows not distinct" => (Node::Allowed, false),
                    name if name == "xmlconcat" || name.starts_with("__xml") => {
                        (Node::Allowed, false)
                    }
                    _ => (Node::Unsupported, false),
                },
            },
            Expr::Param(_)
            | Expr::RoutineParam { .. }
            | Expr::OuterAggregate { .. }
            | Expr::DefaultMarker
            | Expr::Subquery(_)
            | Expr::RowSubquery { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. }
            | Expr::Exists(_)
            | Expr::HashedExists { .. }
            | Expr::ArraySubquery(_)
            | Expr::Subscript { .. }
            | Expr::Slice { .. }
            | Expr::Field { .. }
            | Expr::RecordFieldIndex { .. }
            | Expr::RecursiveState { .. } => (Node::Unsupported, false),
        })
    }

    /// The node a cast becomes: a constant for an untyped literal, nothing
    /// for a value of the target type, a relabelling for a binary-coercible
    /// type, a function call for a function cast, and otherwise an I/O,
    /// array or domain coercion, which a filter may not hold.
    fn cast_node(&self, cast: &'a Expr<'a>, operand: &'a Expr<'a>) -> Result<Node, SqlError> {
        let (target, _) = infer_type_res(cast, self.columns)?;
        let domain = self
            .storage
            .domain_base_type_for_oid(target, self.txid)
            .is_some();
        if matches!(operand, Expr::Str(_) | Expr::Null) {
            return Ok(if domain {
                Node::Unsupported
            } else {
                Node::Allowed
            });
        }
        let (source, _) = infer_type_res(operand, self.columns)?;
        if source == target {
            return Ok(Node::Allowed);
        }
        if domain {
            return Ok(Node::Unsupported);
        }
        let source = self
            .storage
            .domain_base_type_for_oid(source, self.txid)
            .map_or(source, ColType::oid);
        if source == target {
            return Ok(Node::Allowed);
        }
        if let Some((_, cast)) =
            crate::sql::catalog::defined_cast_path(self.storage, self.txid, source, target)
        {
            return Ok(match cast.method {
                crate::storage::CastMethod::Function(_) | crate::storage::CastMethod::Binary => {
                    Node::Allowed
                }
                crate::storage::CastMethod::InOut => Node::Unsupported,
            });
        }
        if crate::sql::catalog::builtin_binary_cast(source, target)
            || crate::sql::catalog::builtin_function_cast_procedure(source, target).is_some()
        {
            return Ok(Node::Allowed);
        }
        Ok(Node::Unsupported)
    }
}

/// Whether `oid` names an object a user created (`FirstNormalObjectId`).
const fn user_object(oid: i32) -> bool {
    oid >= 16384
}
