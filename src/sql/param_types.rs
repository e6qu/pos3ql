//! Shared SQL parameter inference for clients and durable typed constants.

use super::*;

type CapturedTypeResolver<'a> = &'a dyn Fn(&str) -> Option<i32>;

/// Types each parameter at its first use in PostgreSQL's analysis order, as
/// `variable_coerce_param_hook` fixes a parameter's type when it is first
/// coerced; later uses read that type. The analysis against resolved scopes
/// runs first; the declared shapes (target columns, explicit casts) type
/// only what it left unknown.
pub(crate) fn infer<'a>(
    storage: &Storage,
    statement: &'a Stmt<'a>,
    txid: u32,
    arena: &'a Arena,
    oids: &mut [i32],
) -> Ambiguity {
    let ambiguity = infer_resolved(storage, statement, txid, arena, oids);
    infer_declared(storage, statement, txid, oids, None, arena);
    ambiguity
}

/// Types parameter `$index` as `type_oid` unless an earlier use typed it.
fn first_use(oids: &mut [i32], expression: &Expr<'_>, type_oid: i32) {
    if let Expr::Param(index) = expression
        && *index >= 1
        && (*index as usize) <= oids.len()
        && oids[*index as usize - 1] == types::oid::UNKNOWN
    {
        oids[*index as usize - 1] = type_oid;
    }
}

/// What analysis decided beyond the parameter types: the first parameter
/// that is the untyped operand of a built-in operator PostgreSQL cannot
/// choose (`date + $1`), which stays `unknown` so analysis reports `operator
/// is not unique` at the operator; and the first use reached untyped that is
/// coerced after an earlier use typed its parameter otherwise (`42P08`).
#[derive(Default)]
#[must_use]
pub(crate) struct Ambiguity(Option<u32>, Option<SqlError>);

pub(crate) fn infer_declared(
    storage: &Storage,
    statement: &Stmt<'_>,
    txid: u32,
    oids: &mut [i32],
    captured_types: Option<CapturedTypeResolver<'_>>,
    arena: &Arena,
) {
    ParameterInference::new(storage, captured_types, arena)
        .infer_stmt_params(statement, txid, oids);
}

pub(crate) fn infer_resolved<'a>(
    storage: &Storage,
    statement: &'a Stmt<'a>,
    txid: u32,
    arena: &'a Arena,
    oids: &mut [i32],
) -> Ambiguity {
    let inference = ParameterInference::new(storage, None, arena);
    inference.infer_resolved_stmt_params(statement, txid, arena, oids);
    Ambiguity(inference.ambiguous.get(), inference.inconsistent.take())
}

/// How a query level's output list is analysed.
#[derive(Clone, Copy)]
enum Outputs<'t> {
    /// `resolveTargetListUnknowns`: an output still `unknown` at the end of
    /// its level is text. A set operation's branches and an `INSERT`'s
    /// source leave theirs to the statement reading them.
    Select { resolve_unknowns: bool },
    /// An `UPDATE`'s or `ON CONFLICT DO UPDATE`'s scope: its first outputs
    /// are the assigned values, each coerced to its target column's type
    /// after the conditions and `RETURNING` list, all analysed before any is
    /// coerced, as `transformUpdateTargetList` does.
    Modify { targets: &'t [i32] },
}

struct ParameterInference<'a> {
    storage: &'a Storage,
    captured_types: Option<CapturedTypeResolver<'a>>,
    arena: &'a Arena,
    ambiguous: core::cell::Cell<Option<u32>>,
    /// Each parameter use's type when analysis reached it, by node address:
    /// `unknown` for a use reached before any use typed its parameter.
    reached: core::cell::RefCell<crate::mem::arena::ArenaList<'a, (usize, i32)>>,
    inconsistent: core::cell::Cell<Option<SqlError>>,
}

/// The type `select_common_type` picks for `types`, skipping `unknown`
/// ones: `Some(unknown)` when every one is, `None` when two cannot be
/// matched.
fn common_type(types: impl IntoIterator<Item = i32>) -> Option<i32> {
    fn numeric_rank(oid: i32) -> Option<u8> {
        [
            types::oid::INT2,
            types::oid::INT4,
            types::oid::INT8,
            types::oid::NUMERIC,
            types::oid::FLOAT4,
            types::oid::FLOAT8,
        ]
        .iter()
        .position(|candidate| *candidate == oid)
        .map(|rank| rank as u8)
    }
    fn string(oid: i32) -> bool {
        matches!(
            oid,
            types::oid::TEXT | types::oid::VARCHAR | types::oid::BPCHAR
        )
    }
    let mut chosen = types::oid::UNKNOWN;
    for oid in types {
        if oid == types::oid::UNKNOWN || oid == chosen {
            continue;
        }
        if chosen == types::oid::UNKNOWN {
            chosen = oid;
            continue;
        }
        chosen = match (numeric_rank(chosen), numeric_rank(oid)) {
            (Some(left), Some(right)) => {
                if right > left {
                    oid
                } else {
                    chosen
                }
            }
            _ if string(chosen) && string(oid) => types::oid::TEXT,
            _ => return None,
        };
    }
    Some(chosen)
}

impl<'s> ParameterInference<'s> {
    fn new(
        storage: &'s Storage,
        captured_types: Option<CapturedTypeResolver<'s>>,
        arena: &'s Arena,
    ) -> Self {
        Self {
            storage,
            captured_types,
            arena,
            ambiguous: core::cell::Cell::new(None),
            reached: core::cell::RefCell::new(crate::mem::arena::ArenaList::new(arena)),
            inconsistent: core::cell::Cell::new(None),
        }
    }

    /// Records the use `expression` of a parameter as reached now. A use the
    /// record cannot hold reads as reached with its parameter's type then.
    fn reach(&self, expression: &Expr<'_>, oids: &[i32]) {
        let Expr::Param(index) = expression else {
            return;
        };
        let Some(&oid) = (*index as usize)
            .checked_sub(1)
            .and_then(|slot| oids.get(slot))
        else {
            return;
        };
        let address = core::ptr::from_ref(expression).addr();
        let mut reached = self.reached.borrow_mut();
        if reached.as_slice().iter().all(|(seen, _)| *seen != address) {
            let _ = reached.push((address, oid));
        }
    }

    /// The type a parameter use had when analysis reached it (its
    /// parameter's type now for one never reached).
    fn reached_type(&self, expression: &Expr<'_>, oids: &[i32]) -> Option<i32> {
        let Expr::Param(index) = expression else {
            return None;
        };
        let current = *oids.get((*index as usize).checked_sub(1)?)?;
        let address = core::ptr::from_ref(expression).addr();
        Some(
            self.reached
                .borrow()
                .as_slice()
                .iter()
                .rev()
                .find(|(seen, _)| *seen == address)
                .map_or(current, |(_, oid)| *oid),
        )
    }

    /// `variable_coerce_param_hook`: coercing a use reached untyped types
    /// its parameter, or fails when an earlier use typed the parameter
    /// otherwise; a use reached typed converts as a value of that type.
    fn coerce(&self, expression: &Expr<'_>, target: i32, oids: &mut [i32], txid: u32) {
        let Expr::Param(index) = expression else {
            return;
        };
        if target == types::oid::UNKNOWN
            || self.reached_type(expression, oids) != Some(types::oid::UNKNOWN)
        {
            return;
        }
        let slot = &mut oids[*index as usize - 1];
        if *slot == types::oid::UNKNOWN {
            *slot = target;
        } else if *slot != target && !accepts_any_type(*slot) && !accepts_any_type(target) {
            let existing = *slot;
            self.report_inconsistent(expression, *index, existing, target, txid);
        }
        // The use now reads as typed; the latest record of a use counts.
        let settled = *slot;
        let address = core::ptr::from_ref(expression).addr();
        let _ = self.reached.borrow_mut().push((address, settled));
    }

    fn report_inconsistent(
        &self,
        expression: &Expr<'_>,
        index: u32,
        existing: i32,
        target: i32,
        txid: u32,
    ) {
        let earlier = self.inconsistent.take();
        if earlier.is_some() {
            self.inconsistent.set(earlier);
            return;
        }
        let catalog = query::storage_catalog(self.storage, self.arena, txid);
        let name = |oid: i32| {
            exec::builtin_type_name_fixed(oid)
                .or_else(|| {
                    crate::sql::eval::CatalogAccess::type_name_fixed(&catalog, oid)
                        .ok()
                        .flatten()
                })
                .unwrap_or_else(|| stack_format!(260, "{}", oid))
        };
        let error = error_position::with_detail(
            sql_err!(
                sqlstate::AMBIGUOUS_PARAMETER,
                "inconsistent types deduced for parameter ${}",
                index
            ),
            format_args!("{} versus {}", name(existing), name(target)),
        );
        self.inconsistent
            .set(Some(error_position::at_expression(error, expression)));
    }

    fn infer_resolved_stmt_params<'a>(
        &'a self,
        statement: &'a Stmt<'a>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
    ) {
        match statement {
            Stmt::Select(select) => {
                let _ = self.infer_resolved_select_params(
                    select,
                    None,
                    Outputs::Select {
                        resolve_unknowns: true,
                    },
                    txid,
                    arena,
                    oids,
                );
            }
            Stmt::SetQuery(query) => {
                self.infer_resolved_ctes(query.with, None, txid, arena, oids);
                let _ = self.infer_resolved_set_tree_params(query.body, None, txid, arena, oids);
            }
            Stmt::With { ctes, statement } => {
                self.infer_resolved_ctes(ctes, None, txid, arena, oids);
                self.infer_resolved_stmt_params(statement, txid, arena, oids);
            }
            Stmt::Insert(insert) => {
                self.infer_insert_source_params(insert, txid, arena, oids);
                self.infer_dml_scope_params(statement, txid, arena, oids);
            }
            Stmt::Update(_) | Stmt::Delete(_) => {
                self.infer_dml_scope_params(statement, txid, arena, oids);
            }
            Stmt::Call {
                name,
                arguments,
                argument_names,
                variadic,
                ..
            } => {
                let mut actual = [types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
                if arguments.len() > actual.len() {
                    return;
                }
                for (index, argument) in arguments.iter().copied().enumerate() {
                    self.reach(argument, oids);
                    actual[index] =
                        exec::infer_type_catalog(argument, None, self.storage, txid, self.arena)
                            .map_or(types::oid::UNKNOWN, |inferred| inferred.0);
                }
                let qualified = match name.schema {
                    Some(schema) => stack_format!(260, "{}.{}", schema, name.name),
                    None => stack_format!(260, "{}", name.name),
                };
                if let Some(expected) = self.storage.procedure_call_parameter_oids(
                    qualified.as_str(),
                    argument_names,
                    *variadic,
                    &actual[..arguments.len()],
                    txid,
                ) {
                    for (argument, expected_oid) in arguments.iter().copied().zip(expected) {
                        self.coerce(argument, expected_oid, oids, txid);
                    }
                }
            }
            Stmt::Explain { statement, .. } => {
                self.infer_resolved_stmt_params(statement, txid, arena, oids);
            }
            _ => {}
        }
    }

    fn infer_resolved_ctes<'a>(
        &'a self,
        ctes: &'a [ast::Cte<'a>],
        outer: Option<&query::QueryScope<'a>>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
    ) {
        for cte in ctes {
            match cte.dml {
                Some(dml) => self.infer_resolved_stmt_params(dml, txid, arena, oids),
                None => {
                    let _ = self.infer_resolved_select_params(
                        cte.query,
                        outer,
                        Outputs::Select {
                            resolve_unknowns: true,
                        },
                        txid,
                        arena,
                        oids,
                    );
                }
            }
        }
    }

    /// The type of each of `insert`'s target columns, in the order its
    /// values list them; `unknown` for one it cannot resolve.
    fn insert_target_types<'a>(
        &self,
        insert: &ast::Insert<'_>,
        width: usize,
        txid: u32,
        arena: &'a Arena,
    ) -> Option<&'a [i32]> {
        let slot = match self
            .storage
            .resolve_relation(insert.table.schema, insert.table.name, txid)
        {
            Some(crate::storage::ResolvedRelation::Table(slot)) => slot,
            _ => return None,
        };
        let def = self.storage.table_def(slot, txid);
        arena
            .alloc_slice_with(width, |index| {
                let column = if insert.columns.is_empty() {
                    (index < def.n_columns).then_some(index)
                } else {
                    insert
                        .columns
                        .get(index)
                        .and_then(|name| def.column_index(name))
                };
                column.map_or(types::oid::UNKNOWN, |column| {
                    self.storage
                        .declared_column_type(&def.columns()[column], txid)
                        .expect("table column declared type is catalog-validated")
                        .parameter_oid()
                        .raw()
                })
            })
            .ok()
            .map(|types| &*types)
    }

    /// An `INSERT`'s source as `transformInsertStmt` analyses it: each
    /// `VALUES` row's values, then their coercion to the target columns
    /// (`transformInsertRow`); a query source's outputs, which its own
    /// analysis leaves untyped, coerce to the target columns alike.
    fn infer_insert_source_params<'a>(
        &'a self,
        insert: &'a ast::Insert<'a>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
    ) {
        let infer = |expression: &Expr<'a>| {
            exec::infer_type_catalog(expression, None, self.storage, txid, self.arena)
                .ok()
                .map(|inferred| inferred.0)
                .filter(|oid| *oid != types::oid::UNKNOWN)
        };
        for row in insert.rows {
            for value in *row {
                self.infer_expression_params(value, None, txid, arena, oids, &infer);
            }
            let Some(targets) = self.insert_target_types(insert, row.len(), txid, arena) else {
                continue;
            };
            for (value, target) in row.iter().zip(targets) {
                self.coerce(value, *target, oids, txid);
            }
        }
        if let Some(select) = insert.select {
            let _ = self.infer_resolved_select_params(
                select,
                None,
                Outputs::Select {
                    resolve_unknowns: false,
                },
                txid,
                arena,
                oids,
            );
            if select.set_body.is_none()
                && let Some(targets) =
                    self.insert_target_types(insert, select.items.len(), txid, arena)
            {
                for (item, target) in select.items.iter().zip(targets) {
                    if let ast::SelectItem::Expr { expression, .. } = item {
                        self.coerce(expression, *target, oids, txid);
                    }
                }
            }
        }
    }

    /// The output of a set operation's branch at `column`, when the branch is
    /// a query level that outputs a bare parameter there.
    fn branch_output<'a>(tree: &'a ast::SetTree<'a>, column: usize) -> Option<&'a Expr<'a>> {
        let ast::SetTree::Select(select) = tree else {
            return None;
        };
        if select.set_body.is_some() {
            return None;
        }
        match select.items.get(column)? {
            ast::SelectItem::Expr { expression, .. } => Some(expression),
            _ => None,
        }
    }

    /// The output types of a set operation, its branches analysed left to
    /// right. Each operation takes its columns' common type, coercing a
    /// branch's untyped parameter output to it (`transformSetOperationTree`);
    /// a `VALUES` list takes each column's common type over all its rows
    /// (`transformValuesClause`).
    fn infer_resolved_set_tree_params<'a>(
        &'a self,
        tree: &'a ast::SetTree<'a>,
        outer: Option<&query::QueryScope<'a>>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
    ) -> Option<&'a [i32]> {
        match tree {
            ast::SetTree::Select(select) => self.infer_resolved_select_params(
                select,
                outer,
                Outputs::Select {
                    resolve_unknowns: false,
                },
                txid,
                arena,
                oids,
            ),
            ast::SetTree::Op {
                syntax: ast::SetOperationSyntax::Values,
                ..
            } => {
                let mut rows = crate::mem::arena::ArenaList::new(arena);
                self.infer_values_rows(tree, outer, txid, arena, oids, &mut rows)?;
                let rows = rows.as_slice();
                let width = rows.first()?.1.len();
                let result = arena
                    .alloc_slice_with(width, |_| types::oid::UNKNOWN)
                    .ok()?;
                for (column, slot) in result.iter_mut().enumerate() {
                    let common = common_type(rows.iter().map(|(_, types)| {
                        types.get(column).copied().unwrap_or(types::oid::UNKNOWN)
                    }));
                    let Some(common) = common else {
                        continue;
                    };
                    let common = if common == types::oid::UNKNOWN {
                        types::oid::TEXT
                    } else {
                        common
                    };
                    for (row, _) in rows {
                        if let Some(value) = Self::branch_output(row, column) {
                            self.coerce(value, common, oids, txid);
                        }
                    }
                    *slot = common;
                }
                Some(result)
            }
            ast::SetTree::Op { left, right, .. } => {
                let left_types =
                    self.infer_resolved_set_tree_params(left, outer, txid, arena, oids);
                let right_types =
                    self.infer_resolved_set_tree_params(right, outer, txid, arena, oids);
                let (left_types, right_types) = (left_types?, right_types?);
                if left_types.len() != right_types.len() {
                    return None;
                }
                let result = arena.alloc_slice_copy(left_types).ok()?;
                for (column, slot) in result.iter_mut().enumerate() {
                    let Some(common) = common_type([left_types[column], right_types[column]])
                    else {
                        continue;
                    };
                    let common = if common == types::oid::UNKNOWN {
                        types::oid::TEXT
                    } else {
                        common
                    };
                    for branch in [*left, *right] {
                        if let Some(value) = Self::branch_output(branch, column) {
                            self.coerce(value, common, oids, txid);
                        }
                    }
                    *slot = common;
                }
                Some(result)
            }
        }
    }

    /// Analyses a `VALUES` list's rows in order, collecting each with its
    /// output types.
    fn infer_values_rows<'a>(
        &'a self,
        tree: &'a ast::SetTree<'a>,
        outer: Option<&query::QueryScope<'a>>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
        rows: &mut crate::mem::arena::ArenaList<'a, (&'a ast::SetTree<'a>, &'a [i32])>,
    ) -> Option<()> {
        match tree {
            ast::SetTree::Op { left, right, .. } => {
                self.infer_values_rows(left, outer, txid, arena, oids, rows)?;
                self.infer_values_rows(right, outer, txid, arena, oids, rows)
            }
            ast::SetTree::Select(_) => {
                let types = self.infer_resolved_set_tree_params(tree, outer, txid, arena, oids)?;
                rows.push((tree, types)).ok()
            }
        }
    }

    /// Parameters in a data-modifying statement's own expressions, typed
    /// against the target's columns as a query over the same scope would;
    /// assigned values coerce to their columns' types.
    fn infer_dml_scope_params<'a>(
        &'a self,
        statement: &'a Stmt<'a>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
    ) {
        let Ok(Some(select)) = query::dml_parameter_scope_query(statement, arena) else {
            return;
        };
        let (table, assignments) = match statement {
            Stmt::Update(update) => (Some(&update.table), update.assignments),
            Stmt::Insert(insert) => (
                Some(&insert.table),
                insert
                    .on_conflict
                    .and_then(|conflict| conflict.update)
                    .unwrap_or(&[]),
            ),
            _ => (None, &[][..]),
        };
        let Ok(targets) = arena.alloc_slice_with(assignments.len(), |index| {
            table
                .and_then(|table| self.parameter_type_oid(table, assignments[index].0, txid))
                .unwrap_or(types::oid::UNKNOWN)
        }) else {
            return;
        };
        let _ = self.infer_resolved_select_params(
            select,
            None,
            Outputs::Modify { targets },
            txid,
            arena,
            oids,
        );
    }

    /// `outer` is the enclosing query's scope, which a correlated subquery's
    /// columns resolve against after its own. Returns the level's output
    /// types.
    fn infer_resolved_select_params<'a>(
        &'a self,
        select: &'a ast::Select<'a>,
        outer: Option<&query::QueryScope<'a>>,
        outputs: Outputs<'_>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
    ) -> Option<&'a [i32]> {
        self.infer_resolved_ctes(select.with, outer, txid, arena, oids);
        let set_types = select
            .set_body
            .map(|tree| self.infer_resolved_set_tree_params(tree, outer, txid, arena, oids));
        // Derived tables (and LATERAL bodies) are analyzed before the query
        // that reads them, item by item, as PostgreSQL's transformFromClause
        // does, so their parameters take the types their own operators need.
        if let Some(from) = select.from {
            for table in
                core::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.table))
            {
                if let Some(subquery) = table.subquery {
                    let _ = self.infer_resolved_select_params(
                        subquery,
                        outer,
                        Outputs::Select {
                            resolve_unknowns: true,
                        },
                        txid,
                        arena,
                        oids,
                    );
                }
            }
        }

        // The derived tables are described with the parameter types their
        // analysis just chose (`SELECT x FROM (SELECT $1 + $2 AS x) s WHERE
        // x > $3`), as PostgreSQL's parse analysis sees them. A routine
        // body's `$n` are its arguments, already typed by its declaration.
        let level_types = if !exec::bound_parameter_context_active() {
            self.infer_resolved_select_scope(select, outer, outputs, txid, arena, oids)
        } else {
            let described = arena.alloc_slice_copy(oids).ok()?;
            exec::with_bound_parameter_types(described, || {
                self.infer_resolved_select_scope(select, outer, outputs, txid, arena, oids)
            })
        };
        match set_types {
            Some(types) => types,
            None => level_types,
        }
    }

    fn infer_resolved_select_scope<'a>(
        &'a self,
        select: &'a ast::Select<'a>,
        outer: Option<&query::QueryScope<'a>>,
        outputs: Outputs<'_>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
    ) -> Option<&'a [i32]> {
        let scope = match select.from.as_ref() {
            Some(from) => Some(
                query::QueryScope::resolve_schema(self.storage, from, txid, arena, None).ok()?,
            ),
            None => None,
        };
        let outer_schema = outer.map(query::ScopeSchema);
        let resolver = match (scope.as_ref(), outer) {
            (Some(scope), _) => Some(query::CatalogScopeCols {
                scope,
                outer: outer_schema
                    .as_ref()
                    .map(|schema| schema as &dyn crate::sql::eval::ColumnLookup<'_>),
                storage: self.storage,
                txid,
                arena: self.arena,
            }),
            (None, Some(outer)) => Some(query::CatalogScopeCols {
                scope: outer,
                outer: None,
                storage: self.storage,
                txid,
                arena: self.arena,
            }),
            (None, None) => None,
        };
        let nested = scope.as_ref().or(outer);
        let infer = |expression: &Expr<'a>| {
            let inferred = match &resolver {
                Some(resolver) => exec::infer_type_res(expression, resolver),
                None => exec::infer_type_catalog(expression, None, self.storage, txid, self.arena),
            }
            .ok()?
            .0;
            (inferred != types::oid::UNKNOWN).then_some(inferred)
        };
        let visit = |expression, oids: &mut [i32]| {
            self.infer_expression_params(expression, nested, txid, arena, oids, &infer)
        };
        let items = || {
            select.items.iter().filter_map(|item| match item {
                ast::SelectItem::Expr { expression, .. }
                | ast::SelectItem::RecordStar(expression) => Some(*expression),
                ast::SelectItem::Wildcard(_) | ast::SelectItem::TableWildcard(_) => None,
            })
        };
        // `transformSelectStmt`'s order: the join conditions with `FROM`,
        // then the output list, `WHERE`, `HAVING`, `ORDER BY`, `GROUP BY`,
        // `DISTINCT ON`, `OFFSET` and `LIMIT`; a data-modifying statement's
        // conditions and `RETURNING` list come before its assigned values. A
        // bare parameter as a condition is coerced to boolean, as a row
        // count to bigint.
        if let Some(from) = select.from {
            for join in from.joins {
                if let Some(on) = join.on {
                    visit(on, oids);
                    self.coerce(on, types::oid::BOOL, oids, txid);
                }
            }
        }
        let assigned = match outputs {
            Outputs::Select { .. } => {
                for expression in items() {
                    visit(expression, oids);
                }
                0
            }
            Outputs::Modify { targets } => targets.len(),
        };
        for condition in select.where_clause.into_iter().chain(select.having) {
            visit(condition, oids);
            self.coerce(condition, types::oid::BOOL, oids, txid);
        }
        for expression in select
            .order_by
            .iter()
            .map(|order| order.expression)
            .chain(select.group_by.iter().copied())
            .chain(select.distinct_on.iter().copied())
        {
            visit(expression, oids);
        }
        for count in select.offset.into_iter().chain(select.limit) {
            visit(count, oids);
            self.coerce(count, types::oid::INT8, oids, txid);
        }
        match outputs {
            Outputs::Select { resolve_unknowns } => {
                if resolve_unknowns {
                    for expression in items() {
                        self.coerce(expression, types::oid::TEXT, oids, txid);
                    }
                }
            }
            Outputs::Modify { targets } => {
                for expression in items().skip(assigned) {
                    visit(expression, oids);
                }
                for expression in items().take(assigned) {
                    visit(expression, oids);
                }
                for (expression, target) in items().zip(targets) {
                    self.coerce(expression, *target, oids, txid);
                }
            }
        }
        let width = items().count();
        arena
            .alloc_slice_with(width, |_| types::oid::UNKNOWN)
            .ok()
            .map(|output| {
                for (slot, expression) in output.iter_mut().zip(items()) {
                    *slot = self.operand_type(expression, oids, &infer);
                }
                &*output
            })
    }

    /// An operand's type for `select_common_type`: `unknown` for an untyped
    /// literal or a parameter use reached untyped.
    fn operand_type<'a>(
        &self,
        expression: &Expr<'a>,
        oids: &[i32],
        infer: &impl Fn(&Expr<'a>) -> Option<i32>,
    ) -> i32 {
        match expression {
            Expr::Str(_) | Expr::Null => types::oid::UNKNOWN,
            Expr::Param(_) => self
                .reached_type(expression, oids)
                .filter(|oid| !accepts_any_type(*oid))
                .unwrap_or(types::oid::UNKNOWN),
            _ => infer(expression).unwrap_or(types::oid::UNKNOWN),
        }
    }

    /// Coerces each of `operands` to their common type, as `CASE`,
    /// `COALESCE`, `GREATEST`, `LEAST` and `ARRAY[...]` do; one that cannot
    /// be matched stays for analysis to report.
    fn coerce_to_common<'a>(
        &self,
        operands: &[&'a Expr<'a>],
        oids: &mut [i32],
        txid: u32,
        infer: &impl Fn(&Expr<'a>) -> Option<i32>,
    ) {
        let common = common_type(
            operands
                .iter()
                .map(|operand| self.operand_type(operand, oids, infer)),
        );
        let Some(common) = common else {
            return;
        };
        let common = if common == types::oid::UNKNOWN {
            types::oid::TEXT
        } else {
            common
        };
        for operand in operands {
            self.coerce(operand, common, oids, txid);
        }
    }

    /// `ARRAY[...]` under a cast to `t[]`: each element is analysed and
    /// converted to `t` directly, as `transformArrayExpr` with the cast's
    /// type does.
    fn infer_cast_array_params<'a>(
        &'a self,
        items: &'a [&'a Expr<'a>],
        scope: Option<&query::QueryScope<'a>>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
        infer: &impl Fn(&Expr<'a>) -> Option<i32>,
    ) {
        for item in items {
            match item {
                Expr::Array(inner) => {
                    self.infer_cast_array_params(inner, scope, txid, arena, oids, infer)
                }
                _ => self.infer_expression_params(item, scope, txid, arena, oids, infer),
            }
        }
    }

    /// The comparison or operator `left operator right`: an untyped side
    /// takes the type the selected operator declares.
    fn infer_operator_params<'a>(
        &self,
        operator: ast::BinaryOp,
        left: &'a Expr<'a>,
        right: &'a Expr<'a>,
        oids: &mut [i32],
        txid: u32,
        infer: &impl Fn(&Expr<'a>) -> Option<i32>,
    ) {
        let known = |expression: &Expr<'a>, oids: &[i32]| {
            Some(self.operand_type(expression, oids, infer))
                .filter(|oid| *oid != types::oid::UNKNOWN)
        };
        let (left_oid, right_oid) = (known(left, oids), known(right, oids));
        // One untyped side takes the type the selected operator declares
        // (`$1 + now()` reads an interval), as PostgreSQL's operator
        // resolution chooses it.
        // Two untyped sides take a string-category operator's inputs when
        // one is the unique choice (`$1 = 'x'` compares text).
        let selected = match (operator.operator_name(), left_oid, right_oid) {
            (Some(name), None, None)
                if crate::sql::catalog::builtin_operator_choice(
                    name,
                    Some(types::oid::UNKNOWN),
                    Some(types::oid::UNKNOWN),
                ) == crate::sql::catalog::BuiltinOperatorChoice::NotUnique =>
            {
                None
            }
            (Some(name), Some(_), None)
            | (Some(name), None, Some(_))
            | (Some(name), None, None) => {
                let actual = [
                    left_oid.unwrap_or(types::oid::UNKNOWN),
                    right_oid.unwrap_or(types::oid::UNKNOWN),
                ];
                self.storage
                    .operator_call_parameter_oids(None, name, actual, txid)
                    .or_else(|| {
                        match self.storage.builtin_operator_input_oids(
                            name,
                            Some(actual[0]),
                            Some(actual[1]),
                            txid,
                        ) {
                            Some((Some(left), Some(right))) => Some([left, right]),
                            _ => None,
                        }
                    })
            }
            _ => None,
        };
        // An ambiguous built-in choice leaves the parameter untyped, so
        // analysis reports PostgreSQL's `operator is not unique`.
        let ambiguous = selected.is_none()
            && operator.operator_name().is_some_and(|name| {
                crate::sql::catalog::builtin_operator_choice(
                    name,
                    Some(left_oid.unwrap_or(types::oid::UNKNOWN)),
                    Some(right_oid.unwrap_or(types::oid::UNKNOWN)),
                ) == crate::sql::catalog::BuiltinOperatorChoice::NotUnique
            });
        if ambiguous
            && self.ambiguous.get().is_none()
            && let Some(Expr::Param(index)) = [left, right]
                .into_iter()
                .find(|operand| matches!(operand, Expr::Param(_)))
        {
            self.ambiguous.set(Some(*index));
        }
        if let Some([left_expected, right_expected]) = selected {
            self.coerce(left, left_expected, oids, txid);
            self.coerce(right, right_expected, oids, txid);
        } else if !ambiguous {
            match (left_oid, right_oid) {
                (None, Some(type_oid)) => self.coerce(left, type_oid, oids, txid),
                (Some(type_oid), None) => self.coerce(right, type_oid, oids, txid),
                _ => {}
            }
        }
    }

    /// Analyses `expression` as `transformExpr` does: operands first, left to
    /// right, then the node, which coerces the parameter uses among its
    /// operands to the types it needs.
    fn infer_expression_params<'a>(
        &'a self,
        expression: &'a Expr<'a>,
        scope: Option<&query::QueryScope<'a>>,
        txid: u32,
        arena: &'a Arena,
        oids: &mut [i32],
        infer: &impl Fn(&Expr<'a>) -> Option<i32>,
    ) {
        let resolved = Outputs::Select {
            resolve_unknowns: true,
        };
        match expression {
            Expr::Subquery(select) | Expr::Exists(select) | Expr::ArraySubquery(select) => {
                let _ =
                    self.infer_resolved_select_params(select, scope, resolved, txid, arena, oids);
                return;
            }
            Expr::InSubquery { select, .. } | Expr::QuantifiedSubquery { select, .. } => {
                let _ =
                    self.infer_resolved_select_params(select, scope, resolved, txid, arena, oids);
            }
            Expr::Cast {
                operand: Expr::Array(items),
                type_name,
                ..
            } => {
                self.infer_cast_array_params(items, scope, txid, arena, oids, infer);
                if let Some(type_oid) = self.cast_type_oid(type_name, txid) {
                    assign_array_elements(
                        items,
                        type_oid,
                        &|item, element, oids| self.coerce(item, element, oids, txid),
                        oids,
                    );
                }
                return;
            }
            _ => {}
        }
        query::walk_children(expression, &mut |child| {
            self.infer_expression_params(child, scope, txid, arena, oids, infer);
            Ok(())
        })
        .expect("parameter expression walk cannot fail");
        self.reach(expression, oids);
        let known = |expression: &Expr<'a>, oids: &[i32]| {
            Some(self.operand_type(expression, oids, infer))
                .filter(|oid| *oid != types::oid::UNKNOWN)
        };
        match expression {
            Expr::Call {
                name,
                args,
                argument_names,
                variadic,
                ..
            } => {
                if matches!(*name, "coalesce" | "greatest" | "least") {
                    self.coerce_to_common(args, oids, txid, infer);
                    return;
                }
                if *name == "nullif" && args.len() == 2 {
                    self.infer_operator_params(
                        ast::BinaryOp::Eq,
                        args[0],
                        args[1],
                        oids,
                        txid,
                        infer,
                    );
                    return;
                }
                let mut actual = [types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
                if args.len() > actual.len() {
                    return;
                }
                for (index, argument) in args.iter().copied().enumerate() {
                    actual[index] = known(argument, oids).unwrap_or(types::oid::UNKNOWN);
                }
                if let Some((schema, operator)) = crate::sql::ast::catalog_operator_call(name) {
                    if args.len() == 1 {
                        if let Some(expected) = self
                            .storage
                            .operator_prefix_parameter_oid(schema, operator, actual[0], txid)
                        {
                            self.coerce(args[0], expected, oids, txid);
                        }
                    } else if args.len() == 2
                        && let Some(expected) = self.storage.operator_call_parameter_oids(
                            schema,
                            operator,
                            [actual[0], actual[1]],
                            txid,
                        )
                    {
                        for (argument, expected_oid) in args.iter().copied().zip(expected) {
                            self.coerce(argument, expected_oid, oids, txid);
                        }
                    }
                } else if let Some(expected) =
                    intrinsic_uuid_parameter_oids(name, argument_names, *variadic, args.len())
                        .or_else(|| {
                            self.storage.function_call_parameter_oids(
                                name,
                                argument_names,
                                *variadic,
                                &actual[..args.len()],
                                txid,
                            )
                        })
                {
                    for (argument, expected_oid) in args.iter().copied().zip(expected) {
                        self.coerce(argument, expected_oid, oids, txid);
                    }
                }
            }
            Expr::Cast {
                operand, type_name, ..
            } => {
                if let Some(type_oid) = self.cast_type_oid(type_name, txid) {
                    self.coerce(operand, type_oid, oids, txid);
                }
            }
            Expr::BoundDefault {
                expression,
                type_oid,
            } => self.coerce(expression, *type_oid, oids, txid),
            Expr::Binary {
                operator,
                left,
                right,
                ..
            } => {
                // A row comparison compares its fields pairwise.
                let fields = |side: &'a Expr<'a>| match side {
                    Expr::Call { name, args, .. } if *name == "row" => Some(*args),
                    _ => None,
                };
                match (fields(left), fields(right)) {
                    (Some(left), Some(right)) if left.len() == right.len() => {
                        for (left, right) in left.iter().zip(right.iter()) {
                            self.infer_operator_params(*operator, left, right, oids, txid, infer);
                        }
                    }
                    _ => self.infer_operator_params(*operator, left, right, oids, txid, infer),
                }
            }
            // `transformAExprIn`: the operand and the list's values other
            // than columns take their common type; when they have none, each
            // value compares with the operand by its own `=`.
            Expr::InList { operand, list, .. } => {
                let common = common_type(
                    core::iter::once(*operand)
                        .chain(
                            list.iter()
                                .copied()
                                .filter(|item| !matches!(item, Expr::Column { .. })),
                        )
                        .map(|operand| self.operand_type(operand, oids, infer)),
                );
                match common {
                    Some(common) => {
                        let common = if common == types::oid::UNKNOWN {
                            types::oid::TEXT
                        } else {
                            common
                        };
                        self.coerce(operand, common, oids, txid);
                        for item in *list {
                            self.coerce(item, common, oids, txid);
                        }
                    }
                    None => {
                        for item in *list {
                            self.infer_operator_params(
                                ast::BinaryOp::Eq,
                                operand,
                                item,
                                oids,
                                txid,
                                infer,
                            );
                        }
                    }
                }
            }
            // `make_scalar_array_op`: an untyped operand takes the array's
            // element type.
            Expr::AnyAll { operand, array, .. } => {
                if let Some(array_oid) = known(array, oids)
                    && let Some(types::ColType::Array(element)) =
                        types::ColType::from_oid(array_oid)
                {
                    self.coerce(operand, element.to_coltype().oid(), oids, txid);
                }
            }
            Expr::Array(items) => self.coerce_to_common(items, oids, txid, infer),
            Expr::IsNull { operand, .. } => self.coerce(operand, types::oid::ANY, oids, txid),
            Expr::Like {
                operand,
                pattern,
                escape,
                ..
            } => {
                self.coerce(operand, types::oid::TEXT, oids, txid);
                self.coerce(pattern, types::oid::TEXT, oids, txid);
                if let Some(escape) = escape {
                    self.coerce(escape, types::oid::TEXT, oids, txid);
                }
            }
            Expr::Match {
                operand, pattern, ..
            } => {
                self.coerce(operand, types::oid::TEXT, oids, txid);
                self.coerce(pattern, types::oid::TEXT, oids, txid);
            }
            Expr::Unary {
                operator: ast::UnaryOp::Not,
                operand,
                ..
            } => self.coerce(operand, types::oid::BOOL, oids, txid),
            Expr::Case {
                operand,
                whens,
                otherwise,
                ..
            } => {
                // An untyped `CASE` operand is text (`transformCaseExpr`).
                if let Some(operand) = operand {
                    self.coerce(operand, types::oid::TEXT, oids, txid);
                }
                for (condition, _) in *whens {
                    match operand {
                        Some(operand) => self.infer_operator_params(
                            ast::BinaryOp::Eq,
                            operand,
                            condition,
                            oids,
                            txid,
                            infer,
                        ),
                        None => self.coerce(condition, types::oid::BOOL, oids, txid),
                    }
                }
                let mut results = crate::mem::arena::ArenaList::new(arena);
                for result in whens.iter().map(|(_, result)| *result).chain(*otherwise) {
                    if results.push(result).is_err() {
                        return;
                    }
                }
                self.coerce_to_common(results.as_slice(), oids, txid, infer);
            }
            _ => {}
        }
    }

    /// The OID of a named column of a visible table, if resolvable.
    fn parameter_type_oid(&self, table: &ast::QualName, col: &str, txid: u32) -> Option<i32> {
        let slot = match self
            .storage
            .resolve_relation(table.schema, table.name, txid)
        {
            Some(crate::storage::ResolvedRelation::Table(slot)) => slot,
            _ => return None,
        };
        let def = self.storage.table_def(slot, txid);
        let index = def.column_index(col)?;
        Some(
            self.storage
                .declared_column_type(&def.columns()[index], txid)
                .expect("table column declared type is catalog-validated")
                .parameter_oid()
                .raw(),
        )
    }

    fn infer_stmt_params(&self, statement: &Stmt, txid: u32, oids: &mut [i32]) {
        let set = |oids: &mut [i32], e: &Expr, ty: i32| first_use(oids, e, ty);
        match statement {
            Stmt::Explain { statement, .. } => {
                self.infer_stmt_params(statement, txid, oids);
            }
            Stmt::With { ctes, statement } => {
                for cte in *ctes {
                    match cte.dml {
                        Some(dml) => self.infer_stmt_params(dml, txid, oids),
                        None => self.infer_stmt_params(&Stmt::Select(*cte.query), txid, oids),
                    }
                }
                self.infer_stmt_params(statement, txid, oids);
            }
            Stmt::Insert(ins) => {
                let slot =
                    match self
                        .storage
                        .resolve_relation(ins.table.schema, ins.table.name, txid)
                    {
                        Some(crate::storage::ResolvedRelation::Table(slot)) => Some(slot),
                        _ => None,
                    };
                let def = slot.map(|s| self.storage.table_def(s, txid));
                for row in ins.rows {
                    for (i, value) in row.iter().enumerate() {
                        let ty = def.as_ref().and_then(|d| {
                            let ci = if ins.columns.is_empty() {
                                (i < d.n_columns).then_some(i)
                            } else {
                                ins.columns.get(i).and_then(|c| d.column_index(c))
                            };
                            ci.map(|ci| {
                                self.storage
                                    .declared_column_type(&d.columns()[ci], txid)
                                    .expect("table column declared type is catalog-validated")
                                    .parameter_oid()
                                    .raw()
                            })
                        });
                        if let Some(ty) = ty {
                            set(oids, value, ty);
                        }
                    }
                }
                if let Some(select) = ins.select {
                    self.infer_select_source_params(select, txid, oids);
                }
                for (column, value) in ins
                    .on_conflict
                    .and_then(|conflict| conflict.update)
                    .unwrap_or(&[])
                {
                    if let Some(ty) = self.parameter_type_oid(&ins.table, column, txid) {
                        set(oids, value, ty);
                    }
                }
            }
            Stmt::Update(u) => {
                for (col, value) in u.assignments {
                    if let Some(ty) = self.parameter_type_oid(&u.table, col, txid) {
                        set(oids, value, ty);
                    }
                }
                if let Some(w) = u.where_clause {
                    self.infer_where_params(&u.table, w, txid, oids);
                }
                if let Some(from) = u.from {
                    self.infer_from_source_params(from, txid, oids);
                }
            }
            Stmt::Delete(d) => {
                if let Some(w) = d.where_clause {
                    self.infer_where_params(&d.table, w, txid, oids);
                }
                if let Some(using) = d.using {
                    self.infer_from_source_params(using, txid, oids);
                }
            }
            Stmt::Merge(merge) => {
                Self::infer_table_sample_params(&merge.source, oids);
            }
            Stmt::Select(s) => {
                self.infer_select_source_params(s, txid, oids);
                if self.captured_types.is_none()
                    && let (Some(from), Some(w)) = (&s.from, s.where_clause)
                    && from.joins.is_empty()
                    && from.base.subquery.is_none()
                {
                    let table = ast::QualName {
                        schema: from.base.schema,
                        name: from.base.table,
                    };
                    self.infer_where_params(&table, w, txid, oids);
                }
            }
            Stmt::SetQuery(query) => {
                for cte in query.with {
                    match cte.dml {
                        Some(dml) => self.infer_stmt_params(dml, txid, oids),
                        None => self.infer_stmt_params(&Stmt::Select(*cte.query), txid, oids),
                    }
                }
                self.infer_set_tree_source_params(query.body, txid, oids);
            }
            _ => {}
        }
    }

    fn infer_select_source_params(&self, select: &ast::Select<'_>, txid: u32, oids: &mut [i32]) {
        for cte in select.with {
            match cte.dml {
                Some(dml) => self.infer_stmt_params(dml, txid, oids),
                None => self.infer_stmt_params(&Stmt::Select(*cte.query), txid, oids),
            }
        }
        if let Some(tree) = select.set_body {
            self.infer_set_tree_source_params(tree, txid, oids);
        }
        if let Some(from) = select.from {
            self.infer_from_source_params(&from, txid, oids);
        }
        // Explicit casts type their own input independently of FROM schemas.
        for item in select.items {
            if let ast::SelectItem::Expr { expression, .. }
            | ast::SelectItem::RecordStar(expression) = item
            {
                self.infer_explicit_cast_params(expression, txid, oids);
            }
        }
        for expression in select
            .where_clause
            .into_iter()
            .chain(select.having)
            .chain(select.order_by.iter().map(|order| order.expression))
            .chain(select.group_by.iter().copied())
            .chain(select.offset)
            .chain(select.limit)
        {
            self.infer_explicit_cast_params(expression, txid, oids);
        }
    }

    fn infer_from_source_params(&self, from: &ast::FromClause<'_>, txid: u32, oids: &mut [i32]) {
        for table in core::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.table)) {
            Self::infer_table_sample_params(table, oids);
            if let Some(select) = table.subquery {
                self.infer_stmt_params(&Stmt::Select(*select), txid, oids);
            }
            for expression in table.func_args.unwrap_or(&[]) {
                self.infer_explicit_cast_params(expression, txid, oids);
            }
        }
        for expression in from.joins.iter().filter_map(|join| join.on) {
            self.infer_explicit_cast_params(expression, txid, oids);
        }
    }

    fn infer_table_sample_params(table: &ast::TableRef<'_>, oids: &mut [i32]) {
        let Some(sample) = table.sample else { return };
        first_use(oids, sample.percentage, types::ColType::Float4.oid());
        if let Some(repeatable) = sample.repeatable {
            first_use(oids, repeatable, types::ColType::Float8.oid());
        }
    }

    fn infer_set_tree_source_params(&self, tree: &ast::SetTree<'_>, txid: u32, oids: &mut [i32]) {
        match tree {
            ast::SetTree::Select(select) => self.infer_select_source_params(select, txid, oids),
            ast::SetTree::Op { left, right, .. } => {
                self.infer_set_tree_source_params(left, txid, oids);
                self.infer_set_tree_source_params(right, txid, oids);
            }
        }
    }

    fn cast_type_oid(&self, name: &str, txid: u32) -> Option<i32> {
        self.captured_types
            .and_then(|resolve| resolve(name))
            .or_else(|| types::ColType::from_sql_name(name).map(types::ColType::oid))
            .or_else(|| catalog::user_type_oid(self.storage, txid, name))
    }

    /// The innermost explicit cast selects a parameter's input type, including
    /// user-defined types whose declarations are still uncommitted.
    fn infer_explicit_cast_params(&self, expression: &Expr, txid: u32, oids: &mut [i32]) {
        if let Expr::Cast {
            operand, type_name, ..
        } = expression
            && let Expr::Param(_) = operand
            && let Some(type_oid) = self.cast_type_oid(type_name, txid)
        {
            first_use(oids, operand, type_oid);
        }
        query::walk_children(expression, &mut |child| {
            self.infer_explicit_cast_params(child, txid, oids);
            Ok(())
        })
        .expect("explicit cast parameter walk cannot fail");
        if let Expr::Subquery(select)
        | Expr::Exists(select)
        | Expr::ArraySubquery(select)
        | Expr::InSubquery { select, .. }
        | Expr::QuantifiedSubquery { select, .. } = expression
        {
            self.infer_stmt_params(&Stmt::Select(**select), txid, oids);
        }
    }

    /// Walks a single-table predicate, typing a `Column OP $n` (or the mirror)
    /// parameter from the column's type.
    fn infer_where_params(
        &self,
        table: &ast::QualName,
        expression: &Expr,
        txid: u32,
        oids: &mut [i32],
    ) {
        use ast::BinaryOp::*;
        if let Expr::Binary {
            operator,
            left,
            right,
            ..
        } = expression
        {
            match operator {
                And | Or => {
                    self.infer_where_params(table, left, txid, oids);
                    self.infer_where_params(table, right, txid, oids);
                }
                Eq | NotEq | Lt | LtEq | Gt | GtEq => {
                    let mut pair = |c: &Expr, p: &Expr| {
                        if let (Expr::Column { name, .. }, Expr::Param(_)) = (c, p)
                            && let Some(ty) = self.parameter_type_oid(table, name, txid)
                        {
                            first_use(oids, p, ty);
                        }
                    };
                    pair(left, right);
                    pair(right, left);
                }
                _ => {}
            }
        }
    }
}

/// Finishes inferred parameter types as PostgreSQL's parse analysis does: a
/// referenced parameter still `unknown` resolves to `text`, while one never
/// referenced, or only passed where any type is accepted (`pg_typeof($1)`),
/// has no type and fails with `42P18`.
/// https://github.com/postgres/postgres/blob/REL_18_6/src/backend/parser/parse_param.c#L270
pub(crate) fn finish_unresolved(
    text: &str,
    arena: &Arena,
    oids: &mut [i32],
    ambiguity: Ambiguity,
) -> Result<(), SqlError> {
    let undetermined = |index: usize| {
        sql_err!(
            sqlstate::INDETERMINATE_DATATYPE,
            "could not determine data type of parameter ${}",
            index + 1
        )
    };
    if let Some(error) = ambiguity.1 {
        return Err(error);
    }
    for (index, oid) in oids.iter_mut().enumerate() {
        if accepts_any_type(*oid) {
            return Err(undetermined(index));
        }
        if *oid == types::oid::UNKNOWN {
            if ambiguity.0 == Some(index as u32 + 1) {
                continue;
            }
            if !references_parameter(text, arena, index + 1) {
                return Err(undetermined(index));
            }
            *oid = types::oid::TEXT;
        }
    }
    Ok(())
}

/// Whether `oid` is a pseudo-type an argument position accepts without
/// determining the argument's own type.
fn accepts_any_type(oid: i32) -> bool {
    matches!(
        oid,
        types::oid::ANY
            | types::oid::ANYELEMENT
            | types::oid::ANYNONARRAY
            | types::oid::ANYENUM
            | types::oid::ANYRANGE
            | types::oid::ANYMULTIRANGE
            | types::oid::ANYARRAY
            | types::oid::ANYCOMPATIBLE
            | types::oid::ANYCOMPATIBLEARRAY
            | types::oid::ANYCOMPATIBLENONARRAY
            | types::oid::ANYCOMPATIBLERANGE
            | types::oid::ANYCOMPATIBLEMULTIRANGE
    )
}

fn references_parameter(text: &str, arena: &Arena, parameter: usize) -> bool {
    let mut lexer = crate::sql::lexer::Lexer::new(text, arena);
    loop {
        match lexer.next_token() {
            Ok(crate::sql::lexer::Tok::Param(found)) if found as usize == parameter => {
                return true;
            }
            Ok(crate::sql::lexer::Tok::Eof) | Err(_) => return false,
            Ok(_) => {}
        }
    }
}

/// `ARRAY[$1, ARRAY[$2]]::t[]` converts each element, nested ones included,
/// to `t`.
fn assign_array_elements(
    items: &[&Expr<'_>],
    array_oid: i32,
    assign: &dyn Fn(&Expr<'_>, i32, &mut [i32]),
    oids: &mut [i32],
) {
    let Some(types::ColType::Array(element)) = types::ColType::from_oid(array_oid) else {
        return;
    };
    let element_oid = element.to_coltype().oid();
    for item in items {
        match item {
            Expr::Array(inner) => assign_array_elements(inner, array_oid, assign, oids),
            _ => assign(item, element_oid, oids),
        }
    }
}
