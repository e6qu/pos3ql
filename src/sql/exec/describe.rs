//! Static type analysis: what a query's result columns are, before a row of it
//! exists.
//!
//! The extended-query protocol makes a client ask for a statement's shape at
//! Describe time, so every expression's type and every column's name have to be
//! derivable from the statement and the catalog alone. That is what this does —
//! the same rules PostgreSQL's parse analysis applies, including which operand
//! combinations have no operator at all, so a query that cannot work is refused
//! here rather than part-way through a scan.

use crate::sql::MAX_PROJ;
use crate::sql::ast::{Expr, SelectItem};
use crate::sql::datetime;
use crate::sql::eval::{ColumnLookup, SqlError, described_expression_collation, sqlstate};
use crate::sql::types::{ArrElem, ColDesc, ColType, CollationDerivation, Datum, oid};
use crate::sql_err;
use crate::storage::{ColumnMeta, MAX_ROUTINE_ARGUMENTS, RoutineArgumentDef, TableDef};
use core::cell::Cell;

/// SQL records retain declared type identities; protocol descriptions expose
/// the representation expected by PostgreSQL clients.
#[derive(Clone, Copy)]
pub enum DescriptionTarget {
    Sql,
    Wire,
}

impl DescriptionTarget {
    pub(crate) fn finish(
        self,
        columns: &mut [ColDesc<'_>],
        storage: Option<&crate::storage::Storage>,
        txid: u32,
    ) -> Result<(), SqlError> {
        for column in columns {
            if let Self::Wire = self
                && let Some(storage) = storage
            {
                *column = wire_column_description(*column, storage, txid)?;
            }
        }
        Ok(())
    }
}

/// The atttypmod RowDescription reports for an output expression: a bare table
/// column carries its declared modifier, a cast its target's, and every other
/// expression `-1` — matching what PostgreSQL sends (`upper(v)` has none even
/// when `v` does).
fn output_type_mod(expression: &Expr<'_>, column_mod: impl Fn(&str) -> i32) -> i32 {
    match expression {
        Expr::Column { name, .. } => column_mod(name),
        Expr::Cast { type_mod, .. } | Expr::BoundLiteral { type_mod, .. } => *type_mod,
        Expr::Collate { operand, .. } => output_type_mod(operand, column_mod),
        _ => -1,
    }
}

/// Catalog names escape into the statement arena before their reader is released.
fn describe_column<'a>(
    column: &ColumnMeta,
    storage: Option<&crate::storage::Storage>,
    txid: u32,
    arena: &'a crate::mem::arena::Arena,
) -> Result<ColDesc<'a>, SqlError> {
    let name = arena.alloc_str(column.name.as_str()).map_err(|_| {
        sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "column description exceeds the statement arena"
        )
    })?;
    let type_oid = match storage {
        Some(storage) => storage.routine_type_oid(column.ctype, column.user_type, txid),
        None if column.user_type.is_none() => Some(column.ctype.oid()),
        None => None,
    }
    .ok_or_else(|| {
        sql_err!(
            sqlstate::UNDEFINED_OBJECT,
            "output column's declared type is unavailable"
        )
    })?;
    Ok(ColDesc::new(name, type_oid, column.ctype.typlen())
        .with_type_mod(column.type_mod)
        .with_collation(column.collation))
}

/// RowDescription exposes a scalar domain's base representation. Expression
/// inference keeps the domain OID so operators and pg_typeof see its identity.
pub(crate) fn wire_column_description<'a>(
    mut description: ColDesc<'a>,
    storage: &crate::storage::Storage,
    txid: u32,
) -> Result<ColDesc<'a>, SqlError> {
    if let Some((domain, false)) =
        crate::sql::information_schema_domains::InformationSchemaDomain::from_oid(
            description.type_oid,
        )
    {
        description.type_oid = domain.base().oid();
        description.typlen = domain.base().typlen();
        description.type_mod = domain.base_type_mod();
        return Ok(description);
    }
    let Some((crate::storage::NamedTypeKind::Domain, creation, false)) =
        crate::storage::NamedTypeKind::from_oid(description.type_oid)
    else {
        return Ok(description);
    };
    let target = crate::storage::TypeDefinitionTarget::by_creation(
        storage,
        crate::storage::NamedTypeKind::Domain,
        creation,
    )?;
    let domain = storage
        .read_domain_definition(target, txid)?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "output domain type no longer exists"
            )
        })?;
    description.type_oid = domain.base.oid();
    description.typlen = domain.base.typlen();
    description.type_mod = domain.base_type_mod;
    Ok(description)
}

#[expect(
    clippy::too_many_arguments,
    reason = "description explicitly selects SQL identities or protocol types"
)]
pub fn describe_items<'q>(
    items: &[SelectItem<'q>],
    def: Option<crate::storage::RelationDefinition<'_>>,
    table_alias: Option<&str>,
    storage: Option<&'q crate::storage::Storage>,
    txid: u32,
    arena: &'q crate::mem::arena::Arena,
    out: &mut [ColDesc<'q>],
    description_target: crate::sql::exec::DescriptionTarget,
) -> Result<usize, SqlError> {
    let count = describe_items_with_output_aliases(
        items,
        DescribeContext {
            def,
            table_alias,
            output_aliases: &[],
            storage,
            txid,
            arena,
            remote_ctid: false,
        },
        out,
    )?;
    description_target.finish(&mut out[..count], storage, txid)?;
    Ok(count)
}

#[derive(Clone, Copy)]
struct DescribeContext<'q, 'scope> {
    def: Option<crate::storage::RelationDefinition<'scope>>,
    table_alias: Option<&'scope str>,
    output_aliases: &'scope [&'scope str],
    storage: Option<&'q crate::storage::Storage>,
    txid: u32,
    arena: &'q crate::mem::arena::Arena,
    /// The target is a foreign table, whose `RETURNING` list may read the
    /// remote row's `ctid`.
    remote_ctid: bool,
}

/// Single-target descriptor with names that exist only in a DML `RETURNING`
/// output scope (`old`/`new`, or aliases supplied by `WITH`).
fn describe_items_with_output_aliases<'q>(
    items: &[SelectItem<'q>],
    context: DescribeContext<'q, '_>,
    out: &mut [ColDesc<'q>],
) -> Result<usize, SqlError> {
    let DescribeContext {
        def,
        table_alias,
        output_aliases,
        storage,
        txid,
        ..
    } = context;
    let describe_catalog =
        storage.map(|storage| super::super::query::storage_catalog(storage, context.arena, txid));
    let catalog_access = describe_catalog
        .as_ref()
        .map(|catalog| catalog as &dyn super::super::eval::CatalogAccess);
    let mut n = 0;
    for item in items {
        let mut push = |desc: ColDesc<'q>| -> Result<(), SqlError> {
            if n == out.len() {
                return Err(sql_err!(
                    sqlstate::TOO_MANY_COLUMNS,
                    "target lists can have at most 1664 entries"
                ));
            }
            out[n] = desc;
            n += 1;
            Ok(())
        };
        match item {
            SelectItem::Wildcard(_) => {
                let Some(def) = def else {
                    return Err(sql_err!(
                        sqlstate::SYNTAX_ERROR,
                        "SELECT * with no tables specified is not valid"
                    ));
                };
                for c in def.columns() {
                    push(describe_column(c, storage, txid, context.arena)?)?;
                }
            }
            SelectItem::TableWildcard(q) => {
                let matches = output_aliases.contains(q)
                    || def.is_some_and(|d| {
                        crate::sql::eval::qualifier_answers_target(d, table_alias, q)
                    });
                if !matches {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_TABLE,
                        "missing FROM-clause entry for table \"{}\"",
                        q
                    ));
                }
                for c in def.expect("matched").columns() {
                    push(describe_column(c, storage, txid, context.arena)?)?;
                }
            }
            SelectItem::RecordStar(base) => {
                describe_record_star(base, context, &mut push)?;
            }
            SelectItem::Expr { expression, alias } => {
                let catalog_resolver;
                let resolver: &dyn ColTypeResolver = match storage {
                    Some(storage) => {
                        catalog_resolver = CatalogCols {
                            remote_ctid: context.remote_ctid,
                            definition: def,
                            alias: table_alias,
                            output_aliases,
                            storage,
                            txid,
                            arena: context.arena,
                        };
                        &catalog_resolver
                    }
                    None => match def {
                        Some(definition) => &AliasedDefCols {
                            definition,
                            alias: table_alias,
                            output_aliases,
                            remote_ctid: context.remote_ctid,
                        },
                        None => &NoCols,
                    },
                };
                let (mut type_oid, mut typlen) = infer_type_res(expression, resolver)?;
                // A bare unknown (string literal / param) resolves to text
                // for output, as PostgreSQL does.
                if type_oid == oid::UNKNOWN {
                    type_oid = oid::TEXT;
                    typlen = -1;
                }
                let name = alias.unwrap_or(derived_name(expression));
                let field_meta = match expression {
                    Expr::Field { base, field } => {
                        Some(record_field_metadata(base, field, resolver)?)
                    }
                    _ => None,
                };
                if let Some(meta) = field_meta {
                    type_oid = meta.type_oid;
                    typlen = meta.ctype.typlen();
                } else if let Some(meta) = routine_result_metadata(expression, resolver) {
                    type_oid = meta.type_oid;
                    typlen = meta.ctype.typlen();
                }
                let type_mod = field_meta.map_or_else(
                    || {
                        output_type_mod(expression, |column| {
                            def.and_then(|d| d.columns().iter().find(|c| c.name.as_str() == column))
                                .map_or(-1, |c| c.type_mod)
                        })
                    },
                    |meta| meta.type_mod,
                );
                let mut description = ColDesc::new(name, type_oid, typlen).with_type_mod(type_mod);
                let collatable = coltype_of_oid(type_oid)
                    .or_else(|| resolver.domain_base_type(type_oid))
                    .is_some_and(ColType::is_collatable);
                if collatable {
                    let metadata = match def {
                        Some(definition) => described_expression_collation(
                            expression,
                            &AliasedDefCols {
                                definition,
                                alias: table_alias,
                                output_aliases,
                                remote_ctid: context.remote_ctid,
                            },
                            catalog_access,
                        )?,
                        None => described_expression_collation(
                            expression,
                            &NoColumnLookup,
                            catalog_access,
                        )?,
                    };
                    (description.collation, description.collation_derivation) = metadata;
                } else if let Some(meta) = field_meta {
                    description.collation = meta.collation;
                }
                if collatable && description.collation_derivation == CollationDerivation::None {
                    description.collation = crate::sql::ast::Collation::Default;
                    description.collation_derivation = CollationDerivation::Implicit;
                }
                push(description)?;
            }
        }
    }
    Ok(n)
}

/// Analyze RETURNING without executing its statement or retaining catalog guards.
pub(crate) fn describe_data_modification_columns<'a>(
    storage: &'a crate::storage::Storage,
    statement: &'a crate::sql::ast::Stmt<'a>,
    arena: &'a crate::mem::arena::Arena,
    txid: u32,
    columns: &mut [ColDesc<'a>],
    description_target: crate::sql::exec::DescriptionTarget,
) -> Result<usize, SqlError> {
    use crate::sql::ast::Stmt;
    // A write after `WITH` returns its main statement's rows.
    if let Stmt::With { statement, .. } = statement {
        return describe_data_modification_columns(
            storage,
            statement,
            arena,
            txid,
            columns,
            description_target,
        );
    }
    if let Stmt::Merge(merge) = statement {
        if merge.returning.is_empty() {
            return Ok(0);
        }
        return crate::sql::exec::describe_merge_returning(
            storage,
            txid,
            merge,
            arena,
            columns,
            description_target,
        );
    }
    let (target, returning, target_alias, from) = match statement {
        Stmt::Insert(insert) => {
            let insert = *insert;
            (insert.table, insert.returning, insert.alias, None)
        }
        Stmt::Update(update) => {
            let update = *update;
            (update.table, update.returning, update.alias, update.from)
        }
        Stmt::Delete(delete) => {
            let delete = *delete;
            (delete.table, delete.returning, delete.alias, delete.using)
        }
        _ => return Ok(0),
    };
    if returning.is_empty() {
        return Ok(0);
    }
    let (target, returning, target_alias, from) = match crate::sql::query::resolve_view_for_dml(
        storage,
        target,
        txid,
        arena,
        match statement {
            Stmt::Insert(_) => crate::sql::query::ViewWrite::Insert,
            Stmt::Update(_) => crate::sql::query::ViewWrite::Update,
            _ => crate::sql::query::ViewWrite::Delete,
        },
    ) {
        Ok(Some(view)) => {
            let rewritten = crate::sql::query::rewrite_view_dml(
                statement,
                target.name,
                &view,
                storage,
                txid,
                arena,
            )?
            .statement;
            let (returning, target_alias, from) = match rewritten {
                Stmt::Insert(insert) => (insert.returning, insert.alias, None),
                Stmt::Update(update) => (update.returning, update.alias, update.from),
                Stmt::Delete(delete) => (delete.returning, delete.alias, delete.using),
                _ => unreachable!("view rewrite keeps its statement kind"),
            };
            (view.base, returning, target_alias, from)
        }
        Ok(None) => (target, returning, target_alias, from),
        Err(error) => return Err(error),
    };
    if let Some(from) = from {
        return crate::sql::exec::describe_dml_from_returning(
            storage,
            txid,
            target,
            target_alias,
            from,
            returning,
            arena,
            columns,
            description_target,
        );
    }
    let table_index = crate::sql::exec::write_target_table(
        storage,
        &target,
        txid,
        match statement {
            Stmt::Insert(_) => crate::sql::exec::WriteStatement::Insert,
            Stmt::Update(_) => crate::sql::exec::WriteStatement::Update,
            _ => crate::sql::exec::WriteStatement::Delete,
        },
    )?;
    storage.with_retained_table_definition(table_index, txid, |definition| {
        crate::sql::exec::describe_returning_items(
            returning,
            Some(definition),
            target_alias,
            Some(storage),
            txid,
            arena,
            columns,
            description_target,
        )
    })
}

/// Describe a single DML target's `RETURNING` list, including the names that
/// PostgreSQL adds only to the output scope.
#[expect(
    clippy::too_many_arguments,
    reason = "description explicitly selects SQL identities or protocol types"
)]
pub(crate) fn describe_returning_items<'q, 'storage: 'q, B: crate::storage::DefinitionBacking>(
    returning: crate::sql::ast::Returning<'q>,
    definition: Option<&crate::storage::TableDefinition<B>>,
    target_alias: Option<&'q str>,
    storage: Option<&'storage crate::storage::Storage>,
    txid: u32,
    arena: &'q crate::mem::arena::Arena,
    out: &mut [ColDesc<'q>],
    description_target: crate::sql::exec::DescriptionTarget,
) -> Result<usize, SqlError> {
    let output_aliases = [returning.old_name(), returning.new_name()];
    let remote_ctid =
        definition.is_some_and(|definition| definition.kind == crate::storage::TableKind::Foreign);
    let count = describe_items_with_output_aliases(
        returning.items,
        DescribeContext {
            def: definition.map(crate::storage::RelationDefinition::from_definition),
            table_alias: target_alias,
            output_aliases: &output_aliases,
            storage,
            txid,
            arena,
            remote_ctid,
        },
        out,
    )?;
    if !returning.items.iter().any(|item| {
        matches!(
            item,
            SelectItem::Expr {
                expression: Expr::Subquery(_) | Expr::ArraySubquery(_),
                ..
            }
        )
    }) {
        description_target.finish(&mut out[..count], storage, txid)?;
        return Ok(count);
    }
    let Some(storage) = storage else {
        return Ok(count);
    };
    let mut scope = None;
    let mut column = 0;
    for item in returning.items {
        match item {
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => {
                column += definition.map_or(0, |definition| definition.n_columns);
            }
            SelectItem::RecordStar(base) => {
                let mut width = 0;
                describe_record_star(
                    base,
                    DescribeContext {
                        def: definition.map(crate::storage::RelationDefinition::from_definition),
                        table_alias: target_alias,
                        output_aliases: &output_aliases,
                        storage: Some(storage),
                        txid,
                        arena,
                        remote_ctid,
                    },
                    &mut |_| {
                        width += 1;
                        Ok(())
                    },
                )?;
                column += width;
            }
            SelectItem::Expr { expression, .. } => {
                if matches!(expression, Expr::Subquery(_) | Expr::ArraySubquery(_)) {
                    if scope.is_none()
                        && let Some(definition) = definition
                    {
                        scope = Some(super::super::query::QueryScope::for_returning(
                            storage,
                            crate::storage::RelationDefinition::from_definition(definition),
                            target_alias,
                            &output_aliases,
                            txid,
                            arena,
                        )?);
                    }
                    if let Some(description) = super::super::query::subquery_result_type(
                        expression,
                        scope
                            .as_ref()
                            .map(super::super::query::ScopeSchema)
                            .as_ref()
                            .map(|schema| schema as &dyn ColumnLookup<'_>),
                        storage,
                        txid,
                        arena,
                    )? {
                        out[column] = ColDesc::new(
                            out[column].name,
                            description.type_oid,
                            description.typlen,
                        )
                        .with_type_mod(description.type_mod);
                    }
                }
                column += 1;
            }
        }
    }
    description_target.finish(&mut out[..count], Some(storage), txid)?;
    Ok(count)
}

pub(crate) struct CatalogCols<'a> {
    pub(crate) definition: Option<crate::storage::RelationDefinition<'a>>,
    pub(crate) alias: Option<&'a str>,
    pub(crate) output_aliases: &'a [&'a str],
    pub(crate) storage: &'a crate::storage::Storage,
    pub(crate) txid: u32,
    pub(crate) arena: &'a crate::mem::arena::Arena,
    /// The target is a foreign table whose `RETURNING` list may read the
    /// remote row's `ctid`.
    pub(crate) remote_ctid: bool,
}

pub(crate) fn static_meta_for_column(
    storage: &crate::storage::Storage,
    column: &ColumnMeta,
    txid: u32,
) -> Option<StaticTypeMeta> {
    Some(StaticTypeMeta {
        ctype: column.ctype,
        type_oid: storage.routine_type_oid(column.ctype, column.user_type, txid)?,
        type_mod: column.type_mod,
        collation: column.collation,
    })
}

/// Visits a row type's copied fields without retaining catalog or scratch owners.
pub(crate) fn visit_catalog_rowtype_fields(
    storage: &crate::storage::Storage,
    txid: u32,
    type_name: &str,
    arena: &crate::mem::arena::Arena,
    visit: &mut dyn FnMut(&str, StaticTypeMeta),
) -> Result<Option<usize>, SqlError> {
    let (qualifier, bare) = type_name
        .split_once('.')
        .map_or((None, type_name), |(schema, name)| (Some(schema), name));
    match storage.resolve_relation(qualifier, bare, txid) {
        Some(crate::storage::ResolvedRelation::Table(slot)) => {
            let count = storage.table_def(slot, txid).n_columns;
            for index in 0..count {
                let column = storage.table_def(slot, txid).columns()[index];
                let metadata = static_meta_for_column(storage, &column, txid).ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "rowtype field type identity is unavailable"
                    )
                })?;
                visit(column.name.as_str(), metadata);
            }
            return Ok(Some(count));
        }
        Some(crate::storage::ResolvedRelation::View(slot)) => {
            let mut fields = [None; crate::storage::MAX_COLUMNS];
            let mark = arena.mark();
            let result: Result<usize, SqlError> = (|| {
                let view = storage.view(slot);
                let columns = arena
                    .alloc_slice_with(view.columns_for(txid).names().len(), |_| {
                        ColDesc::new("", 0, 0)
                    })
                    .map_err(|_| {
                        sql_err!(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "view description exceeds the statement arena"
                        )
                    })?;
                let count = crate::sql::catalog::describe_view(&view, txid, arena, columns)?;
                for (out, column) in fields.iter_mut().zip(&columns[..count]) {
                    let (ctype, _) =
                        crate::sql::exec::catalog_column_type(storage, txid, column.type_oid)
                            .ok_or_else(|| {
                                sql_err!(
                                    sqlstate::FEATURE_NOT_SUPPORTED,
                                    "view rowtype field has unsupported type OID {}",
                                    column.type_oid
                                )
                            })?;
                    *out = Some((
                        crate::storage::SqlName::parse(column.name)?,
                        StaticTypeMeta {
                            ctype,
                            type_oid: column.type_oid,
                            type_mod: column.type_mod,
                            collation: column.collation,
                        },
                    ));
                }
                Ok(count)
            })();
            // Copy the complete shape before callbacks can allocate retained output.
            unsafe { arena.rewind_to(mark) };
            let count = result?;
            for field in &fields[..count] {
                let (name, metadata) = field.expect("described view field was copied");
                visit(name.as_str(), metadata);
            }
            return Ok(Some(count));
        }
        _ => {}
    }
    let Some(slot) = storage.resolve_composite_slot(type_name, txid) else {
        return Ok(None);
    };
    let definition = storage.composite_for(slot, txid);
    let mut count = 0;
    for field in definition.active_fields() {
        let type_oid = storage
            .routine_type_oid(field.ctype, field.user_type, txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "composite field type identity is unavailable"
                )
            })?;
        visit(
            field.name.as_str(),
            StaticTypeMeta {
                ctype: field.ctype,
                type_oid,
                type_mod: field.type_mod,
                collation: field.collation,
            },
        );
        count += 1;
    }
    Ok(Some(count))
}

impl ColTypeResolver for CatalogCols<'_> {
    fn schema_exists(&self, name: &str) -> Option<bool> {
        Some(crate::sql::catalog::explicit_namespace_exists(
            self.storage,
            self.txid,
            name,
        ))
    }

    fn missing_type(&self, type_name: &str) -> Option<SqlError> {
        Some(
            crate::sql::type_name_miss::TypeNameMiss::in_storage(
                self.storage,
                self.txid,
                type_name,
            )
            .error(),
        )
    }

    fn validate_enum_input_literal(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        crate::sql::catalog::validate_enum_input_literal(
            self.storage,
            self.txid,
            text,
            target_oid,
            self.arena,
        )
    }

    fn validate_literal_input(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        crate::sql::catalog::validate_literal_input(
            self.storage,
            self.txid,
            text,
            target_oid,
            self.arena,
        )
    }

    fn validate_call_literal_inputs(
        &self,
        selection: crate::sql::eval::RoutineCallSelection,
        args: &[&crate::sql::ast::Expr<'_>],
        argument_names: &[Option<&str>],
        variadic: bool,
    ) -> Result<(), SqlError> {
        crate::sql::catalog::validate_call_literal_inputs(
            self.storage,
            self.txid,
            selection,
            args,
            argument_names,
            variadic,
            self.arena,
        )
    }

    fn is_empty_scope(&self) -> bool {
        self.definition.is_none()
    }

    fn type_name_fixed(
        &self,
        type_oid: i32,
    ) -> Result<Option<crate::util::StackStr<260>>, SqlError> {
        Ok(
            crate::sql::catalog::user_type_name_fixed(self.storage, self.txid, type_oid)?
                .or_else(|| builtin_type_name_fixed(type_oid)),
        )
    }

    fn subquery_type(&self, expression: &Expr<'_>) -> Result<Option<(i32, i16)>, SqlError> {
        let scope = self
            .definition
            .map(|definition| {
                super::super::query::QueryScope::for_returning(
                    self.storage,
                    definition,
                    self.alias,
                    self.output_aliases,
                    self.txid,
                    self.arena,
                )
            })
            .transpose()?;
        let schema = scope.as_ref().map(super::super::query::ScopeSchema);
        let empty = super::super::eval::NoColumns;
        let outer: &dyn super::super::eval::ColumnLookup<'_> = match &schema {
            Some(schema) => schema,
            None => &empty,
        };
        super::super::query::subquery_expression_type(
            expression,
            self.storage,
            self.txid,
            self.arena,
            outer,
        )
        .map(|oid| oid.map(|oid| (oid, ColType::from_oid(oid).map_or(-1, ColType::typlen))))
    }

    fn resolve(&self, qualifier: Option<&str>, name: &str) -> Result<ColType, SqlError> {
        match self.definition {
            Some(definition) => AliasedDefCols {
                definition,
                alias: self.alias,
                output_aliases: self.output_aliases,
                remote_ctid: self.remote_ctid,
            }
            .resolve(qualifier, name),
            None => NoCols.resolve(qualifier, name),
        }
    }

    fn column_meta(&self, qualifier: Option<&str>, name: &str) -> Option<StaticTypeMeta> {
        let definition = self.definition?;
        if let Some(qualifier) = qualifier
            && !self.output_aliases.contains(&qualifier)
            && !crate::sql::eval::qualifier_answers_target(definition, self.alias, qualifier)
        {
            return None;
        }
        let column = definition.columns().get(definition.column_index(name)?)?;
        static_meta_for_column(self.storage, column, self.txid)
    }

    fn validate_explicit_cast(
        &self,
        source_oid: i32,
        target_oid: i32,
        target: ColType,
    ) -> Result<(), SqlError> {
        crate::sql::catalog::validate_explicit_cast(
            self.storage,
            self.txid,
            source_oid,
            target_oid,
            target,
        )
    }

    fn domain_base_type(&self, type_oid: i32) -> Option<ColType> {
        self.storage.domain_base_type_for_oid(type_oid, self.txid)
    }

    fn select_common_type(&self, inputs: &[i32]) -> Result<i32, crate::storage::CommonTypeFailure> {
        self.storage.select_common_type(inputs, self.txid)
    }

    fn named_type_oid(&self, type_name: &str) -> Option<i32> {
        crate::sql::catalog::user_type_oid(self.storage, self.txid, type_name)
            .or_else(|| ColType::from_sql_name(type_name).map(ColType::oid))
    }

    fn routine_call_selection(
        &self,
        name: &str,
        kind: crate::sql::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
    ) -> Option<crate::storage::RoutineCallSelection> {
        Some(if kind == crate::sql::ast::CallKind::SqlSyntax {
            crate::storage::RoutineCallSelection::Absent
        } else if let Some(oid) = bound_oid {
            self.storage.routine_slot_by_oid(oid, self.txid).map_or(
                crate::storage::RoutineCallSelection::Absent,
                crate::storage::RoutineCallSelection::Stored,
            )
        } else {
            self.storage.select_routine_call(
                name,
                argument_names,
                arguments,
                variadic,
                self.txid,
                crate::storage::RoutineCallKind::Function,
            )
        })
    }

    fn routine_result(
        &self,
        name: &str,
        kind: crate::sql::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
    ) -> Option<StaticTypeMeta> {
        if kind == crate::sql::ast::CallKind::SqlSyntax
            && let Some((schema, operator)) = crate::sql::ast::catalog_operator_call(name)
        {
            if !(1..=2).contains(&arguments.len()) {
                return None;
            }
            if let Some(ctype) =
                crate::sql::query::builtin_operator_call_result(schema, operator, arguments)
            {
                return Some(StaticTypeMeta {
                    type_oid: ctype.oid(),
                    ctype,
                    type_mod: -1,
                    collation: if ctype.is_collatable() {
                        crate::sql::ast::Collation::Default
                    } else {
                        crate::sql::ast::Collation::None
                    },
                });
            }
            let (left, right) = if arguments.len() == 1 {
                (None, Some(arguments[0]))
            } else {
                (Some(arguments[0]), Some(arguments[1]))
            };
            let slot = self
                .storage
                .operator_slot_for_oids(schema, operator, left, right, self.txid)
                .ok()??;
            let result = self
                .storage
                .operator_for(slot, self.txid)
                .implementation
                .result()?;
            let ctype = result.ctype;
            return Some(StaticTypeMeta {
                type_oid: self
                    .storage
                    .routine_type_oid(ctype, result.user_type, self.txid)?,
                ctype,
                type_mod: -1,
                collation: if ctype.is_collatable() {
                    crate::sql::ast::Collation::Default
                } else {
                    crate::sql::ast::Collation::None
                },
            });
        }
        if kind == crate::sql::ast::CallKind::SqlSyntax {
            return None;
        }
        if let Some(crate::storage::RoutineCallSelection::Builtin { oid, .. }) =
            self.routine_call_selection(name, kind, bound_oid, argument_names, variadic, arguments)
        {
            return catalog_builtin_call_result_metadata(
                self.storage,
                self.txid,
                oid,
                argument_names,
                arguments,
                variadic,
            );
        }
        let result = user_routine_call_result(
            self.storage,
            self.txid,
            name,
            bound_oid,
            argument_names,
            arguments,
            variadic,
        )?;
        let ctype = result.ctype;
        Some(StaticTypeMeta {
            type_oid: self
                .storage
                .routine_type_oid(result.ctype, result.user_type, self.txid)?,
            ctype,
            type_mod: -1,
            collation: if ctype.is_collatable() {
                crate::sql::ast::Collation::Default
            } else {
                crate::sql::ast::Collation::None
            },
        })
    }

    fn operator_result(&self, name: &str, left_oid: i32, right_oid: i32) -> Option<StaticTypeMeta> {
        let slot = self
            .storage
            .operator_slot_for_oids(None, name, Some(left_oid), Some(right_oid), self.txid)
            .ok()??;
        let result = self
            .storage
            .operator_for(slot, self.txid)
            .implementation
            .result()?;
        let ctype = result.ctype;
        Some(StaticTypeMeta {
            type_oid: self
                .storage
                .routine_type_oid(ctype, result.user_type, self.txid)?,
            ctype,
            type_mod: -1,
            collation: if ctype.is_collatable() {
                crate::sql::ast::Collation::Default
            } else {
                crate::sql::ast::Collation::None
            },
        })
    }

    fn operator_first_argument_type(
        &self,
        name: &str,
        left: i32,
        right: i32,
    ) -> Result<Option<StaticTypeMeta>, SqlError> {
        catalog_operator_first_argument_type(self.storage, self.txid, name, left, right)
    }

    fn routine_record_field(
        &self,
        name: &str,
        kind: crate::sql::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, StaticTypeMeta)> {
        if kind == crate::sql::ast::CallKind::SqlSyntax {
            return None;
        }
        if matches!(
            self.routine_call_selection(name, kind, bound_oid, argument_names, variadic, arguments),
            Some(crate::storage::RoutineCallSelection::Builtin { .. })
        ) && let Some(field) = intrinsic_record_field_meta(name, arguments, index)
        {
            return Some(field);
        }
        let slot = if let Some(oid) = bound_oid {
            self.storage.routine_slot_by_oid(oid, self.txid)?
        } else if argument_names.is_empty() {
            if variadic {
                self.storage
                    .routine_slot_for_function_call_syntax_oids(name, arguments, true, self.txid)?
            } else {
                self.storage
                    .routine_slot_for_function_call_oids(name, arguments, self.txid)?
            }
        } else {
            self.storage.routine_slot_for_named_function_call_oids(
                name,
                argument_names,
                arguments,
                variadic,
                self.txid,
            )?
        };
        catalog_routine_record_field(
            self.storage,
            self.txid,
            slot,
            argument_names,
            variadic,
            arguments,
            index,
        )
    }

    fn is_whole_row(&self, name: &str) -> bool {
        self.output_aliases.contains(&name)
            || self.definition.is_some_and(|definition| {
                crate::sql::eval::qualifier_answers_target(definition, self.alias, name)
            })
    }

    /// The target relation's own row type, found by the definition's
    /// qualified name; an unnamed definition stays an anonymous record.
    fn whole_row_composite_type(&self, name: &str) -> Option<ColType> {
        let definition = self.definition?;
        if !crate::sql::eval::qualifier_answers_target(definition, self.alias, name) {
            return None;
        }
        let slot = self.storage.find_visible(
            definition.schema.as_str(),
            definition.name.as_str(),
            self.txid,
        )?;
        Some(ColType::Composite(Some(
            self.storage
                .relation_row_type_creation(crate::storage::RowTypeRelation::Table(slot)),
        )))
    }

    fn table_columns(&self, name: &str) -> Option<&[ColumnMeta]> {
        let definition = self.definition?;
        (self.output_aliases.contains(&name)
            || crate::sql::eval::qualifier_answers_target(definition, self.alias, name))
        .then(|| definition.columns())
    }

    fn record_column_handle(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        let definition = self.definition?;
        AliasedDefCols {
            definition,
            alias: self.alias,
            output_aliases: self.output_aliases,
            remote_ctid: false,
        }
        .record_column_handle(qualifier, name)
    }

    fn composite_field(
        &self,
        slot: Option<crate::storage::TypeCreation>,
        field: &str,
    ) -> Option<StaticTypeMeta> {
        catalog_composite_field(self.storage, self.txid, slot, field)
    }

    fn visit_composite_fields(
        &self,
        slot: Option<crate::storage::TypeCreation>,
        visit: &mut dyn FnMut(&str, StaticTypeMeta),
    ) -> Option<usize> {
        visit_catalog_composite_fields(self.storage, self.txid, slot, visit)
    }

    fn visit_named_composite_fields(
        &self,
        type_name: &str,
        visit: &mut dyn FnMut(&str, crate::sql::exec::StaticTypeMeta),
    ) -> Result<Option<usize>, SqlError> {
        crate::sql::exec::visit_catalog_rowtype_fields(
            self.storage,
            self.txid,
            type_name,
            self.arena,
            visit,
        )
    }
}

/// Emits one `ColDesc` per field of a `(record).*` expansion, resolving field
/// names and types at the caller's `'q` lifetime (single-table describe path).
/// PostgreSQL expands `(expression).*` only for a composite or record value;
/// any other type is rejected by name before its fields are looked up.
pub(crate) fn reject_scalar_expansion(
    base: &Expr<'_>,
    columns: &dyn ColTypeResolver,
    storage: &crate::storage::Storage,
    txid: u32,
) -> Result<(), SqlError> {
    if let Ok((type_oid, _)) = infer_type_res(base, columns)
        && type_oid != oid::UNKNOWN
        && ColType::from_oid(type_oid)
            .is_some_and(|ctype| !matches!(ctype, ColType::Record | ColType::Composite(_)))
    {
        return Err(sql_err!(
            sqlstate::WRONG_OBJECT_TYPE,
            "type {} is not composite",
            crate::sql::catalog::format_type_name(storage, txid, type_oid)?.as_str()
        ));
    }
    Ok(())
}

fn describe_record_star<'q>(
    base: &Expr<'q>,
    context: DescribeContext<'q, '_>,
    push: &mut impl FnMut(ColDesc<'q>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let DescribeContext {
        def,
        table_alias,
        output_aliases,
        storage,
        txid,
        arena,
        remote_ctid,
    } = context;
    let catalog_columns = storage.map(|storage| CatalogCols {
        remote_ctid,
        definition: def,
        alias: table_alias,
        output_aliases,
        storage,
        txid,
        arena,
    });
    let definition_columns = def.map(|definition| AliasedDefCols {
        definition,
        alias: table_alias,
        output_aliases,
        remote_ctid,
    });
    let columns: &dyn ColTypeResolver = if let Some(columns) = &catalog_columns {
        columns
    } else if let Some(columns) = &definition_columns {
        columns
    } else {
        &NoCols
    };
    if let Some(storage) = storage {
        reject_scalar_expansion(base, columns, storage, txid)?;
    }
    match base {
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.eq_ignore_ascii_case("row") => {
            let catalog_resolver;
            let aliased_resolver;
            let resolver: &dyn ColTypeResolver = match (def, storage) {
                (definition, Some(storage)) => {
                    catalog_resolver = CatalogCols {
                        remote_ctid: false,
                        definition,
                        alias: table_alias,
                        output_aliases,
                        storage,
                        txid,
                        arena,
                    };
                    &catalog_resolver
                }
                (Some(definition), None) => {
                    aliased_resolver = AliasedDefCols {
                        definition,
                        alias: table_alias,
                        output_aliases,
                        remote_ctid: false,
                    };
                    &aliased_resolver
                }
                (None, None) => &NoCols,
            };
            check_row_field_types(base, resolver)?;
            let mut error = None;
            let mut index = 0usize;
            record_shape_metadata(base, resolver, |_, meta| {
                if error.is_none() {
                    error = push(
                        ColDesc::new(
                            RECORD_FIELD_NAMES[index],
                            meta.type_oid,
                            meta.ctype.typlen(),
                        )
                        .with_type_mod(meta.type_mod)
                        .with_collation(meta.collation),
                    )
                    .err();
                }
                index += 1;
            })?
            .ok_or_else(|| could_not_identify("*"))?;
            if let Some(error) = error {
                return Err(error);
            }
            Ok(())
        }
        Expr::Call { name, .. } if builtin_record_srf_call(base, columns)? => {
            let mut index = 0;
            while let Some((field, ctype)) = builtin_record_srf_field(name, index) {
                push(ColDesc::of_type(field, ctype))?;
                index += 1;
            }
            Ok(())
        }
        Expr::Call { name, args, .. }
            if builtin_call(base, columns)?
                && args.len() <= crate::storage::MAX_ROUTINE_ARGUMENTS
                && crate::sql::catalog::intrinsic_record_field(
                    name,
                    &[oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS][..args.len()],
                    0,
                )
                .is_some() =>
        {
            let unknown = [oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
            let mut index = 0;
            while let Some((field, _, ctype)) =
                crate::sql::catalog::intrinsic_record_field(name, &unknown[..args.len()], index)
            {
                push(ColDesc::of_type(field, ctype))?;
                index += 1;
            }
            Ok(())
        }
        Expr::Call { name, args, .. }
            if builtin_call(base, columns)?
                && matches!(
                    *name,
                    "json_populate_record"
                        | "jsonb_populate_record"
                        | "json_populate_recordset"
                        | "jsonb_populate_recordset"
                ) =>
        {
            describe_record_star(
                args.first().copied().ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "populate_record argument count"
                    )
                })?,
                context,
                push,
            )
        }
        Expr::Call { .. } if storage.is_some() => {
            let resolver = CatalogCols {
                remote_ctid: false,
                definition: def,
                alias: table_alias,
                output_aliases,
                storage: storage.expect("matched"),
                txid,
                arena,
            };
            let mut error = None;
            let width = record_shape_metadata(base, &resolver, |field, meta| {
                if error.is_some() {
                    return;
                }
                error = arena
                    .alloc_str(field)
                    .map_err(|_| {
                        sql_err!(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "record description exceeds the statement arena"
                        )
                    })
                    .and_then(|field| {
                        push(
                            ColDesc::new(field, meta.type_oid, meta.ctype.typlen())
                                .with_type_mod(meta.type_mod)
                                .with_collation(meta.collation),
                        )
                    })
                    .err();
            })?;
            if let Some(error) = error {
                return Err(error);
            }
            width.ok_or_else(|| row_expansion_error(base, &resolver))?;
            Ok(())
        }
        Expr::WholeRow(table)
        | Expr::Column {
            qualifier: None,
            name: table,
        } if (matches!(base, Expr::WholeRow(_))
            || def.is_some_and(|definition| definition.column_index(table).is_none()))
            && (output_aliases.contains(table)
                || def.is_some_and(|d| {
                    crate::sql::eval::qualifier_answers_target(d, table_alias, table)
                })) =>
        {
            for c in def.expect("matched").columns() {
                push(describe_column(c, storage, txid, arena)?)?;
            }
            Ok(())
        }
        _ if storage.is_some() => {
            if let Expr::Cast { type_name, .. } = base {
                let mut error = None;
                let fields = visit_catalog_rowtype_fields(
                    storage.expect("checked"),
                    txid,
                    type_name,
                    arena,
                    &mut |name, metadata| {
                        if error.is_some() {
                            return;
                        }
                        error = arena
                            .alloc_str(name)
                            .map_err(|_| {
                                sql_err!(
                                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                                    "record description exceeds the statement arena"
                                )
                            })
                            .and_then(|name| {
                                push(
                                    ColDesc::new(name, metadata.type_oid, metadata.ctype.typlen())
                                        .with_type_mod(metadata.type_mod)
                                        .with_collation(metadata.collation),
                                )
                            })
                            .err();
                    },
                )?;
                if fields.is_some() {
                    return error.map_or(Ok(()), Err);
                }
            }

            let resolver: &dyn ColTypeResolver = match def {
                Some(definition) => &AliasedDefCols {
                    definition,
                    alias: table_alias,
                    output_aliases,
                    remote_ctid: false,
                },
                None => &NoCols,
            };
            if let Some(slot) = expanded_row_type(base, columns, storage.expect("checked"), txid)? {
                let storage = storage.expect("checked");

                let composite = storage.row_type_definition(slot, txid)?.ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "composite type no longer exists"
                    )
                })?;
                for field in composite.active_fields_for(txid) {
                    let name = arena.alloc_str(field.name.as_str()).map_err(|_| {
                        sql_err!(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "record description exceeds the statement arena"
                        )
                    })?;
                    push(
                        ColDesc::new(
                            name,
                            storage
                                .routine_type_oid(field.ctype, field.user_type, txid)
                                .ok_or_else(|| {
                                    sql_err!(
                                        sqlstate::UNDEFINED_OBJECT,
                                        "output column's declared type is unavailable"
                                    )
                                })?,
                            field.ctype.typlen(),
                        )
                        .with_type_mod(field.type_mod)
                        .with_collation(field.collation),
                    )?;
                }
                return Ok(());
            }
            let Some(handle) = expr_record_handle(base, resolver) else {
                // Name the value's type through the catalog, as PostgreSQL does.
                let catalog = CatalogCols {
                    remote_ctid: false,
                    definition: def,
                    alias: table_alias,
                    output_aliases,
                    storage: storage.expect("checked"),
                    txid,
                    arena,
                };
                return Err(row_expansion_error(base, &catalog));
            };
            let mut push_err = None;
            visit_record_shape_metadata(handle, |field_name, meta| {
                if push_err.is_some() {
                    return;
                }
                let leased = RECORD_FIELD_NAMES
                    .iter()
                    .chain(["key", "value"].iter())
                    .find(|n| n.eq_ignore_ascii_case(field_name))
                    .copied();
                match leased {
                    Some(name) => {
                        if let Err(error) = push(
                            ColDesc::new(name, meta.type_oid, meta.ctype.typlen())
                                .with_type_mod(meta.type_mod)
                                .with_collation(meta.collation),
                        ) {
                            push_err = Some(error);
                        }
                    }
                    None => {
                        push_err = Some(sql_err!(
                            sqlstate::WRONG_OBJECT_TYPE,
                            "row expansion is not supported on this expression"
                        ))
                    }
                }
            });
            push_err.map_or(Ok(()), Err)
        }
        // A record-typed column (or nested record field) with a registered
        // shape expands to its fields. Names come from static leases (fN,
        // key/value); a shape whose names this cannot cover refuses loudly.
        _ => {
            let resolver: &dyn ColTypeResolver = match def {
                Some(definition) => &AliasedDefCols {
                    definition,
                    alias: table_alias,
                    output_aliases,
                    remote_ctid: false,
                },
                None => &NoCols,
            };
            let Some(handle) = expr_record_handle(base, resolver) else {
                return Err(row_expansion_error(base, resolver));
            };
            let mut push_err = None;
            visit_record_shape_metadata(handle, |field_name, meta| {
                if push_err.is_some() {
                    return;
                }
                let leased = RECORD_FIELD_NAMES
                    .iter()
                    .chain(["key", "value"].iter())
                    .find(|n| n.eq_ignore_ascii_case(field_name))
                    .copied();
                match leased {
                    Some(name) => {
                        if let Err(e) = push(
                            ColDesc::new(name, meta.type_oid, meta.ctype.typlen())
                                .with_type_mod(meta.type_mod)
                                .with_collation(meta.collation),
                        ) {
                            push_err = Some(e);
                        }
                    }
                    None => {
                        push_err = Some(sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "row expansion of this record's field names is not supported here"
                        ))
                    }
                }
            });
            match push_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    }
}

/// Maps a type OID back to its modeled column type. The canonical decoder owns
/// scalar, range, and array identities; this boundary adds only PostgreSQL's
/// internal `"char"` catalog type.
pub(crate) fn coltype_of_oid(o: i32) -> Option<ColType> {
    ColType::from_oid(o)
}

/// Unifies two types by PostgreSQL's numeric preference (int4<int8<numeric<
/// float8); non-numeric or equal types keep the first.
/// The result type (oid, typlen) of an array function that promotes an array's
/// element type to also hold a new scalar element (`array_append`/`prepend`/
/// `replace`). An unknown element adopts the array argument's contextual type.
fn array_promoted(array_oid: Option<i32>, elem_oid: Option<i32>) -> (i32, i16) {
    let contextual = (array_oid.unwrap_or(oid::TEXT), -1i16);
    let (Some(ao), Some(eo)) = (array_oid, elem_oid) else {
        return contextual;
    };
    let (Some(ColType::Array(ae)), Some(et)) = (coltype_of_oid(ao), coltype_of_oid(eo)) else {
        return contextual;
    };
    let unified = unify_numeric_tower(ae.to_coltype(), et);
    match crate::sql::types::ArrElem::from_coltype(unified) {
        Some(e) => (ColType::Array(e).oid(), -1),
        None => contextual,
    }
}

pub(crate) fn unify_numeric_tower(a: ColType, b: ColType) -> ColType {
    use ColType::*;
    let rank = |t: ColType| match t {
        Int2 => 1,
        Int4 => 2,
        Int8 => 3,
        Numeric => 4,
        Float4 => 5,
        Float8 => 6,
        _ => 0,
    };
    let (ra, rb) = (rank(a), rank(b));
    if ra > 0 && rb > 0 {
        if ra >= rb { a } else { b }
    } else {
        a
    }
}

/// PostgreSQL's error when an aggregate has no signature for the argument
/// type (e.g. sum(text), max(boolean)).
fn agg_undefined(name: &str, arg_oid: i32) -> SqlError {
    let table_name = coltype_of_oid(arg_oid)
        .map(|t| t.name())
        .unwrap_or("unknown");
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "function {}({}) does not exist",
        name,
        table_name
    )
}

/// A specific output name for an expression, if it has one (parse_target.c
/// FigureColnameInternal): a column ref, a function call, a cast (the type
/// name), or a CASE whose ELSE yields a name. `None` for anything unnamed.
fn name_of<'a>(expression: &Expr<'a>) -> Option<&'a str> {
    match expression {
        Expr::OuterAggregate { call, .. } => name_of(call),
        // A PL/pgSQL `$n` is a parameter reference, which has no name.
        Expr::Column { name, .. } | Expr::RoutineParam { name, .. }
            if crate::sql::parser::is_positional_reference(name) =>
        {
            None
        }
        Expr::Column { name, .. }
        | Expr::RoutineParam { name, .. }
        | Expr::SchemaColumn { name, .. } => Some(name),
        Expr::WholeRow(table) => Some(table),
        // The desugarings of syntax-only constructs must not be labelled with
        // the internal name they carry: `SIMILAR TO` is an operator, so its
        // column is anonymous, while PostgreSQL does label OVERLAPS.
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: crate::sql::parser::SIMILAR_TO | crate::sql::parser::ROWS_NOT_DISTINCT,
            ..
        } => None,
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: crate::sql::parser::OVERLAPS_PERIODS,
            ..
        } => Some("overlaps"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if crate::sql::ast::catalog_operator_call(name).is_some()
            || name.starts_with("__is_json_") =>
        {
            None
        }
        // A SQL/JSON result's length check is named as its constructor.
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__json_fit_varchar" | "__json_fit_bpchar",
            args: [constructor, ..],
            ..
        } => name_of(constructor),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__json" | "__json_unique",
            ..
        } => Some("json"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.starts_with("__json_array_") => Some("json_array"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.starts_with("__json_object_") => Some("json_object"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.starts_with("__json_serialize_") => Some("json_serialize"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.starts_with("__json_exists_") => Some("json_exists"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__json_value",
            ..
        } => Some("json_value"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.starts_with("__json_query_") => Some("json_query"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.starts_with("__json_arrayagg_") => Some("json_arrayagg"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.starts_with("__json_objectagg_") => Some("json_objectagg"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__xmlparse_content" | "__xmlparse_document",
            ..
        } => Some("xmlparse"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__xmlserialize",
            ..
        } => Some("xmlserialize"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__xmlelement",
            ..
        } => Some("xmlelement"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__xmlforest",
            ..
        } => Some("xmlforest"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__xmlpi",
            ..
        } => Some("xmlpi"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__xmlroot",
            ..
        } => Some("xmlroot"),
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__xmlexists",
            ..
        } => Some("xmlexists"),
        Expr::Call { name, .. } => Some(name.rsplit('.').next().unwrap_or(name)),
        // A cast keeps its operand's name when the operand is a column or
        // function call (`count(*)::int` → `count`); otherwise it takes the
        // target type's name (`'x'::int` → `int4`), matching PostgreSQL.
        // A cast chain keeps a name originating in a column or function, but
        // a name manufactured by an inner cast does not propagate outward.
        Expr::Cast {
            operand, type_name, ..
        } => match operand.written() {
            Expr::Column { .. }
            | Expr::RoutineParam { .. }
            | Expr::SchemaColumn { .. }
            | Expr::Subscript { .. }
            | Expr::Slice { .. }
            | Expr::Field { .. }
            | Expr::WholeRow(_)
            | Expr::Call { .. }
            | Expr::Array(_)
            | Expr::ArraySubquery(_)
            | Expr::Case {
                origin: crate::sql::ast::CaseOrigin::Written,
                ..
            } => name_of(operand),
            Expr::Cast { operand, .. } => {
                cast_source_name(operand).or_else(|| cast_target_name(type_name))
            }
            _ => cast_target_name(type_name),
        },
        Expr::BoundLiteral { source, .. } => name_of(source),
        Expr::BoundDefault {
            expression: operand,
            ..
        }
        | Expr::Collate { operand, .. } => name_of(operand),
        // A desugared CASE (`IS TRUE`, `IS DISTINCT FROM`) is anonymous, as
        // PostgreSQL labels those `?column?`; a real CASE forwards to its ELSE.
        Expr::Case {
            origin:
                crate::sql::ast::CaseOrigin::BooleanTest { .. }
                | crate::sql::ast::CaseOrigin::DistinctFrom { .. }
                | crate::sql::ast::CaseOrigin::UnknownTest { .. },
            ..
        } => None,
        Expr::Case {
            otherwise: Some(e), ..
        } => name_of(e),
        Expr::Array(_) | Expr::ArraySubquery(_) => Some("array"),
        // An array subscript or slice keeps the base column's name (`m[1]` → `m`,
        // `m[1:2]` → `m`; a slice of an `ARRAY[...]` constructor is `array`).
        Expr::Subscript { base, .. } | Expr::Slice { base, .. } => name_of(base),
        // `(record).field` is named after the field.
        Expr::Field { field, .. } => Some(field),
        _ => None,
    }
}

fn cast_source_name<'a>(expression: &Expr<'a>) -> Option<&'a str> {
    match expression {
        Expr::Column { .. }
        | Expr::RoutineParam { .. }
        | Expr::SchemaColumn { .. }
        | Expr::Subscript { .. }
        | Expr::Slice { .. }
        | Expr::Field { .. }
        | Expr::WholeRow(_)
        | Expr::Call { .. }
        | Expr::Array(_)
        | Expr::ArraySubquery(_) => name_of(expression),
        Expr::BoundLiteral { source, .. } => cast_source_name(source),
        Expr::Cast { operand, .. }
        | Expr::BoundDefault {
            expression: operand,
            ..
        }
        | Expr::Collate { operand, .. } => cast_source_name(operand),
        _ => None,
    }
}

fn cast_target_name(type_name: &str) -> Option<&str> {
    if matches!(
        ColType::from_sql_name(type_name),
        Some(ColType::Regtype)
            | Some(ColType::Regproc)
            | Some(ColType::Regprocedure)
            | Some(ColType::Regoper)
            | Some(ColType::Regoperator)
            | Some(ColType::Regclass)
            | Some(ColType::Regnamespace)
            | Some(ColType::Regrole)
    ) {
        return ColType::from_sql_name(type_name).map(ColType::name);
    }
    if type_name.eq_ignore_ascii_case("oid") {
        return Some("oid");
    }
    if type_name.ends_with("[]") {
        return ColType::from_sql_name(type_name.trim_end_matches("[]"))
            .map(ColType::internal_name)
            .or_else(|| {
                Some(
                    crate::sql::type_name_miss::split_type_name(type_name.trim_end_matches("[]")).1,
                )
            });
    }
    // An array type written by its `pg_type` name (`_int4`) keeps that name.
    if let Some(ColType::Array(_)) = ColType::from_sql_name(type_name) {
        return type_name.rsplit('.').next();
    }
    ColType::from_sql_name(type_name)
        .map(ColType::internal_name)
        .or_else(|| Some(crate::sql::type_name_miss::split_type_name(type_name).1))
}

/// PostgreSQL's output-column name for a SELECT-list expression: `name_of`
/// followed by the mandated per-node default ("case" for CASE, otherwise
/// "?column?").
pub fn derived_name<'a>(expression: &Expr<'a>) -> &'a str {
    // A constant the planner folded is named as written.
    let expression = expression.written();
    if let Some(n) = name_of(expression) {
        return n;
    }
    match expression {
        Expr::Case {
            origin: crate::sql::ast::CaseOrigin::Written,
            ..
        } => "case",
        Expr::WholeRow(t) => t,
        Expr::Exists(_) | Expr::HashedExists { .. } => "exists",
        Expr::ArraySubquery(_) | Expr::Array(_) => "array",
        // A subscripted scalar subquery keeps the subquery's name, as
        // PostgreSQL names any indirection after its argument.
        Expr::Subscript { .. } | Expr::Slice { .. } => {
            let mut base = expression;
            while let Expr::Subscript { base: inner, .. } | Expr::Slice { base: inner, .. } = base {
                base = inner;
            }
            match base {
                Expr::Subquery(_) => derived_name(base),
                _ => "?column?",
            }
        }
        // A scalar subquery is named by its single output column.
        Expr::Subquery(select) => first_output_name(select).unwrap_or("?column?"),
        _ => "?column?",
    }
}

/// The name of a query's first output column, as PostgreSQL names a scalar
/// subquery after it. A star takes the first column of the relation it
/// expands; a stored table's columns are not known here.
fn first_output_name<'a>(select: &crate::sql::ast::Select<'a>) -> Option<&'a str> {
    let mut select = select;
    while let Some(tree) = select.set_body {
        let mut left = tree;
        loop {
            match left {
                crate::sql::ast::SetTree::Select(leaf) => {
                    select = leaf;
                    break;
                }
                crate::sql::ast::SetTree::Op { left: branch, .. } => left = branch,
            }
        }
    }
    let relation_name = |table: &crate::sql::ast::TableRef<'a>| -> Option<&'a str> {
        if let Some(name) = table.col_alias.and_then(|aliases| aliases.first()) {
            return Some(name);
        }
        if let Some(subquery) = table.subquery {
            return first_output_name(subquery);
        }
        table
            .cte
            .and_then(|materialized| materialized.column_names.first().copied())
    };
    match select.items.first()? {
        SelectItem::Expr {
            alias: Some(alias), ..
        } => Some(alias),
        SelectItem::Expr {
            expression,
            alias: None,
        } => Some(derived_name(expression)),
        SelectItem::Wildcard(_) => relation_name(&select.from?.base),
        SelectItem::TableWildcard(qualifier) => {
            let from = select.from?;
            core::iter::once(&from.base)
                .chain(from.joins.iter().map(|join| &join.table))
                .find(|table| table.alias.unwrap_or(table.table) == *qualifier)
                .and_then(relation_name)
        }
        SelectItem::RecordStar(_) => None,
    }
}

#[derive(Clone, Copy)]
pub struct StaticTypeMeta {
    pub ctype: ColType,
    pub type_oid: i32,
    pub type_mod: i32,
    pub collation: crate::sql::ast::Collation,
}

impl StaticTypeMeta {
    fn of(ctype: ColType) -> Self {
        Self {
            ctype,
            type_oid: ctype.oid(),
            type_mod: -1,
            collation: crate::sql::ast::Collation::None,
        }
    }
}

pub(crate) fn catalog_builtin_call_result_metadata(
    storage: &crate::storage::Storage,
    txid: u32,
    oid: i32,
    names: &[Option<&str>],
    arguments: &[i32],
    variadic: bool,
) -> Option<StaticTypeMeta> {
    let type_oid = storage.builtin_call_result_oid(oid, names, arguments, variadic, txid)?;
    let ctype =
        coltype_of_oid(type_oid).or_else(|| storage.domain_base_type_for_oid(type_oid, txid))?;
    Some(StaticTypeMeta {
        type_oid,
        ctype,
        type_mod: -1,
        collation: if ctype.is_collatable() {
            crate::sql::ast::Collation::Default
        } else {
            crate::sql::ast::Collation::None
        },
    })
}

pub(crate) fn intrinsic_record_field_meta(
    name: &str,
    arguments: &[i32],
    index: usize,
) -> Option<(crate::util::StackStr<64>, StaticTypeMeta)> {
    let (field, type_oid, ctype) =
        crate::sql::catalog::intrinsic_record_field(name, arguments, index)?;
    Some((
        crate::util::StackStr::from_str(field),
        StaticTypeMeta {
            type_oid,
            ctype,
            type_mod: -1,
            collation: if ctype.is_collatable() {
                crate::sql::ast::Collation::Default
            } else {
                crate::sql::ast::Collation::None
            },
        },
    ))
}

/// Resolves a column reference's type during static analysis. Returns an
/// error for an unknown column (or absent FROM clause).
pub(crate) fn catalog_operator_first_argument_type(
    storage: &crate::storage::Storage,
    txid: u32,
    name: &str,
    left: i32,
    right: i32,
) -> Result<Option<StaticTypeMeta>, SqlError> {
    let Some(slot) = storage.operator_slot_for_oids(None, name, Some(left), Some(right), txid)?
    else {
        return Ok(None);
    };
    let operator = storage.operator_for(slot, txid);
    let result = operator.implementation.result().ok_or_else(|| {
        sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "selected NULLIF equality operator has no implementation"
        )
    })?;
    if name == "="
        && storage.routine_type_oid(result.ctype, result.user_type, txid) != Some(oid::BOOL)
    {
        return Err(sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "NULLIF requires = operator to yield boolean"
        ));
    }
    let input = operator.signature.left.ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "selected binary operator has no left input"
        )
    })?;
    let type_oid = storage
        .routine_type_oid(input.ctype, input.user_type, txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "selected operator input type is unavailable"
            )
        })?;
    Ok(Some(StaticTypeMeta {
        ctype: input.ctype,
        type_oid,
        type_mod: -1,
        collation: if input.ctype.is_collatable() {
            crate::sql::ast::Collation::Default
        } else {
            crate::sql::ast::Collation::None
        },
    }))
}

pub(crate) fn builtin_type_name_fixed(type_oid: i32) -> Option<crate::util::StackStr<260>> {
    if crate::storage::NamedTypeKind::from_oid(type_oid).is_some() {
        return None;
    }
    let name = if type_oid == oid::UNKNOWN {
        "unknown"
    } else {
        ColType::from_oid(type_oid)?.name()
    };
    Some(crate::util::StackStr::from_str(name))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FunctionLookupFailure {
    Missing,
    Ambiguous,
    /// `CALL` selected a function: `f(integer) is not a procedure`.
    NotProcedure,
    /// A function call selected a procedure: `p(integer) is a procedure`.
    IsProcedure,
}

pub(crate) fn function_lookup_error(
    name: &str,
    argument_oids: &[i32],
    argument_names: &[Option<&str>],
    failure: FunctionLookupFailure,
    columns: &dyn ColTypeResolver,
) -> SqlError {
    routine_lookup_error(
        "function ",
        name,
        argument_oids,
        argument_names,
        failure,
        columns,
    )
}

/// `CALL` lookup failures name the procedure and its argument types, as
/// PostgreSQL's `ParseFuncOrColumn` does.
pub(crate) fn procedure_lookup_error(
    name: &str,
    argument_oids: &[i32],
    argument_names: &[Option<&str>],
    failure: FunctionLookupFailure,
    columns: &dyn ColTypeResolver,
) -> SqlError {
    routine_lookup_error(
        "procedure ",
        name,
        argument_oids,
        argument_names,
        failure,
        columns,
    )
}

fn routine_lookup_error(
    noun: &str,
    name: &str,
    argument_oids: &[i32],
    argument_names: &[Option<&str>],
    failure: FunctionLookupFailure,
    columns: &dyn ColTypeResolver,
) -> SqlError {
    if argument_names.len() > argument_oids.len() {
        return sql_err!(
            sqlstate::INTERNAL_ERROR,
            "function diagnostic argument mapping changed"
        );
    }
    let (state, noun) = match failure {
        FunctionLookupFailure::Missing => (sqlstate::UNDEFINED_FUNCTION, noun),
        FunctionLookupFailure::Ambiguous => (sqlstate::AMBIGUOUS_FUNCTION, noun),
        FunctionLookupFailure::NotProcedure | FunctionLookupFailure::IsProcedure => {
            (sqlstate::WRONG_OBJECT_TYPE, "")
        }
    };
    // `ParseFuncOrColumn`'s hints for a `CALL`; a function call's come with
    // its position from `expression_error`.
    let hint = match (failure, noun) {
        (FunctionLookupFailure::Missing, "procedure ") => Some(
            "No procedure matches the given name and argument types. You might need to add explicit type casts.",
        ),
        (FunctionLookupFailure::Ambiguous, "procedure ") => Some(
            "Could not choose a best candidate procedure. You might need to add explicit type casts.",
        ),
        (FunctionLookupFailure::NotProcedure, _) => Some("To call a function, use SELECT."),
        (FunctionLookupFailure::IsProcedure, _) => Some("To call a procedure, use CALL."),
        _ => None,
    };
    let error = routine_signature_error(
        state,
        noun,
        name,
        argument_oids,
        argument_names,
        failure,
        columns,
    );
    match hint {
        Some(hint) => crate::sql::error_position::with_hint(error, hint),
        None => error,
    }
}

fn routine_signature_error(
    state: &'static str,
    noun: &str,
    name: &str,
    argument_oids: &[i32],
    argument_names: &[Option<&str>],
    failure: FunctionLookupFailure,
    columns: &dyn ColTypeResolver,
) -> SqlError {
    crate::sql::error_position::full_message_error(state, |message| {
        let _ = write!(message, "{}{}(", noun, name);
        for (index, type_oid) in argument_oids.iter().copied().enumerate() {
            if index != 0 {
                let _ = message.write_str(", ");
            }
            if let Some(Some(name)) = argument_names.get(index) {
                let _ = write!(message, "{} => ", name);
            }
            let type_name = columns.type_name_fixed(type_oid)?.ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "function argument type with OID {} is unavailable",
                    type_oid
                )
            })?;
            let _ = message.write_str(type_name.as_str());
        }
        let _ = message.write_str(match failure {
            FunctionLookupFailure::Missing => ") does not exist",
            FunctionLookupFailure::Ambiguous => ") is not unique",
            FunctionLookupFailure::NotProcedure => ") is not a procedure",
            FunctionLookupFailure::IsProcedure => ") is a procedure",
        });
        Ok(())
    })
}

pub trait ColTypeResolver {
    fn validate_enum_input_literal(&self, _text: &str, _target_oid: i32) -> Result<(), SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "enum input validation requires a catalog"
        ))
    }

    /// Runs a built-in type's input routine on an UNKNOWN literal
    /// during analysis. A scope without a catalog leaves the check to the
    /// evaluation that converts the literal.
    fn validate_literal_input(&self, _text: &str, _target_oid: i32) -> Result<(), SqlError> {
        Ok(())
    }

    /// [`Self::validate_literal_input`] for the UNKNOWN literals
    /// a selected routine call passes.
    fn validate_call_literal_inputs(
        &self,
        _selection: crate::sql::eval::RoutineCallSelection,
        _args: &[&Expr<'_>],
        _argument_names: &[Option<&str>],
        _variadic: bool,
    ) -> Result<(), SqlError> {
        Ok(())
    }

    /// True only when no relation scope can answer a column reference.
    fn is_empty_scope(&self) -> bool {
        false
    }

    /// The error for a cast's type name no type of this scope's catalog
    /// has; `None` when the scope has no catalog to tell.
    fn missing_type(&self, _type_name: &str) -> Option<SqlError> {
        None
    }

    fn type_name_fixed(
        &self,
        type_oid: i32,
    ) -> Result<Option<crate::util::StackStr<260>>, SqlError> {
        Ok(builtin_type_name_fixed(type_oid))
    }

    fn operator_first_argument_type(
        &self,
        _name: &str,
        _left: i32,
        _right: i32,
    ) -> Result<Option<StaticTypeMeta>, SqlError> {
        Ok(None)
    }

    fn resolve(&self, qualifier: Option<&str>, name: &str) -> Result<ColType, SqlError>;

    fn column_meta(&self, qualifier: Option<&str>, name: &str) -> Option<StaticTypeMeta> {
        self.resolve(qualifier, name).ok().map(StaticTypeMeta::of)
    }

    fn validate_explicit_cast(
        &self,
        source_oid: i32,
        _target_oid: i32,
        target: ColType,
    ) -> Result<(), SqlError> {
        super::super::eval::validate_catalog_reference_cast(source_oid, target)
    }

    fn domain_base_type(&self, _type_oid: i32) -> Option<ColType> {
        None
    }

    /// PostgreSQL's `select_common_type` over input type OIDs.
    fn select_common_type(&self, inputs: &[i32]) -> Result<i32, crate::storage::CommonTypeFailure> {
        crate::storage::builtin_select_common_type(inputs)
    }

    fn subquery_type(&self, _expression: &Expr<'_>) -> Result<Option<(i32, i16)>, SqlError> {
        Ok(None)
    }

    fn named_type_oid(&self, type_name: &str) -> Option<i32> {
        ColType::from_sql_name(type_name).map(ColType::oid)
    }

    /// Whether the schema `name` exists, for a resolver that sees the
    /// catalog and resolves the user-defined operators of every schema.
    fn schema_exists(&self, _name: &str) -> Option<bool> {
        None
    }

    /// None denotes a catalog-free resolver; a catalog lookup always returns
    /// its explicit choice, including missing and ambiguous calls.
    fn routine_call_selection(
        &self,
        _name: &str,
        _kind: crate::sql::ast::CallKind,
        _bound_oid: Option<i32>,
        _argument_names: &[Option<&str>],
        _variadic: bool,
        _arguments: &[i32],
    ) -> Option<crate::storage::RoutineCallSelection> {
        None
    }

    /// SQL-routine result type resolved from already-inferred argument type
    /// identities. OIDs retain a domain identity that its runtime value does
    /// not carry.
    /// Plain column resolvers have no catalog and therefore expose none.
    fn routine_result(
        &self,
        _name: &str,
        _kind: crate::sql::ast::CallKind,
        _bound_oid: Option<i32>,
        _argument_names: &[Option<&str>],
        _variadic: bool,
        _arguments: &[i32],
    ) -> Option<StaticTypeMeta> {
        None
    }

    /// Result type of a visible user-defined binary operator. Returning none
    /// leaves resolution to the built-in PostgreSQL operator table.
    fn operator_result(
        &self,
        _name: &str,
        _left_oid: i32,
        _right_oid: i32,
    ) -> Option<StaticTypeMeta> {
        None
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "record fields require the explicit bound call contract and field index"
    )]
    fn routine_record_field(
        &self,
        name: &str,
        kind: crate::sql::ast::CallKind,
        bound_oid: Option<i32>,
        _argument_names: &[Option<&str>],
        _variadic: bool,
        arguments: &[i32],
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, StaticTypeMeta)> {
        if bound_oid.is_some() || kind == crate::sql::ast::CallKind::SqlSyntax {
            return None;
        }
        let (field, type_oid, ctype) =
            crate::sql::catalog::intrinsic_record_field(name, arguments, index)?;
        Some((
            crate::util::StackStr::from_str(field),
            StaticTypeMeta {
                type_oid,
                ctype,
                type_mod: -1,
                collation: if ctype.is_collatable() {
                    crate::sql::ast::Collation::Default
                } else {
                    crate::sql::ast::Collation::None
                },
            },
        ))
    }

    /// Whether an unqualified `name` names a FROM item (so a bare reference to
    /// it is a whole-row/record value). Defaults to false.
    fn is_whole_row(&self, _name: &str) -> bool {
        false
    }

    /// If a whole-row reference to `name` is actually a scalar (a
    /// set-returning-function scan's single output column), that column's type.
    /// Defaults to None, meaning the whole-row reference is an anonymous record.
    fn whole_row_scalar_type(&self, _name: &str) -> Option<ColType> {
        None
    }

    /// The declared row type of a whole-row reference that is neither a scalar
    /// nor an anonymous record: a relation source's own row type.
    fn whole_row_composite_type(&self, _name: &str) -> Option<ColType> {
        None
    }

    /// The columns of the FROM item exposed as `name`, for resolving a
    /// whole-row record's field shape (`(t).c`, `(t).*`). Defaults to None.
    fn table_columns(&self, _name: &str) -> Option<&[ColumnMeta]> {
        None
    }

    /// One field of a whole-row qualifier. Unlike `table_columns`, this also
    /// represents synthetic row qualifiers such as `USING (...) AS alias`.
    fn whole_row_field(
        &self,
        name: &str,
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, StaticTypeMeta)> {
        let column = self.table_columns(name)?.get(index)?;
        Some((
            crate::util::StackStr::from_str(column.name.as_str()),
            self.column_meta(Some(name), column.name.as_str())?,
        ))
    }

    /// The registered shape handle of a record-typed *column* (a derived
    /// table's `type_mod` carries it), or None when the column is not a
    /// record or has no shape.
    fn record_column_handle(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        let column = self.column_meta(qualifier, name)?;
        (column.ctype == ColType::Record && column.type_mod >= 0).then_some(column.type_mod)
    }

    /// One field of a named composite already resolved to its catalog slot.
    /// Catalog-free resolvers may still use the statement-scoped shape copy.
    fn composite_field(
        &self,
        slot: Option<crate::storage::TypeCreation>,
        field: &str,
    ) -> Option<StaticTypeMeta> {
        let mut found = None;
        self.visit_composite_fields(slot, &mut |name, metadata| {
            if name.eq_ignore_ascii_case(field) {
                found = Some(metadata);
            }
        });
        found
    }

    fn visit_composite_fields(
        &self,
        slot: Option<crate::storage::TypeCreation>,
        visit: &mut dyn FnMut(&str, StaticTypeMeta),
    ) -> Option<usize> {
        visit_registered_composite_fields(slot, visit)
    }

    /// Visits all declared fields of a table, view or named composite row type.
    fn visit_named_composite_fields(
        &self,
        _type_name: &str,
        _visit: &mut dyn FnMut(&str, StaticTypeMeta),
    ) -> Result<Option<usize>, SqlError> {
        Ok(None)
    }
}

/// Declared formal-parameter types for the SQL routine currently undergoing
/// static analysis.  Routine bodies re-enter normal query planning for CTEs,
/// derived tables, and set-operation leaves; keeping the declaration at this
/// shared inference boundary prevents any one of those paths from silently
/// degrading `$n` to `unknown`.
#[derive(Clone, Copy)]
struct RoutineParameterTypes {
    types: [Option<StaticTypeMeta>; MAX_ROUTINE_ARGUMENTS],
}

#[derive(Clone, Copy)]
enum ParameterContext {
    Bound,
    Routine,
}

impl RoutineParameterTypes {
    const EMPTY: Self = Self {
        types: [None; MAX_ROUTINE_ARGUMENTS],
    };
}

std::thread_local! {
    static ROUTINE_PARAMETER_TYPES: Cell<RoutineParameterTypes> =
        const { Cell::new(RoutineParameterTypes::EMPTY) };
    static BOUND_PARAMETER_TYPES: Cell<BoundParameterTypes> =
        const { Cell::new(BoundParameterTypes::EMPTY) };
    static PARAMETER_CONTEXT: Cell<ParameterContext> = const { Cell::new(ParameterContext::Bound) };
    static ROUTINE_PARAMETER_DEPTH: Cell<usize> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
struct BoundParameterTypes {
    oids: *const i32,
    len: usize,
}

impl BoundParameterTypes {
    const EMPTY: Self = Self {
        oids: core::ptr::null(),
        len: 0,
    };
}

struct BoundParameterScope(BoundParameterTypes, ParameterContext);

impl Drop for BoundParameterScope {
    fn drop(&mut self) {
        BOUND_PARAMETER_TYPES.with(|slot| slot.set(self.0));
        PARAMETER_CONTEXT.with(|slot| slot.set(self.1));
    }
}

/// The closure boundary keeps the borrowed type slice live and prevents a
/// caller from leaking or dropping the restoration guard out of order.
pub(crate) fn with_bound_parameter_types<R>(oids: &[i32], run: impl FnOnce() -> R) -> R {
    let current = BoundParameterTypes {
        oids: oids.as_ptr(),
        len: oids.len(),
    };
    let _scope = BoundParameterScope(
        BOUND_PARAMETER_TYPES.with(|slot| slot.replace(current)),
        PARAMETER_CONTEXT.with(|slot| slot.replace(ParameterContext::Bound)),
    );
    let _claim = crate::sql::eval::claim_custom_plan((current.oids.addr(), current.len));
    run()
}

/// The bound parameter types of the statement running now, by address and
/// length; none inside a routine body, whose `$n` are its arguments.
pub(crate) fn bound_parameter_statement() -> Option<(usize, usize)> {
    if !matches!(PARAMETER_CONTEXT.with(Cell::get), ParameterContext::Bound) {
        return None;
    }
    let current = BOUND_PARAMETER_TYPES.with(Cell::get);
    (!current.oids.is_null()).then_some((current.oids.addr(), current.len))
}

pub(crate) fn bound_parameter_type_oid(index: u32) -> Option<i32> {
    if matches!(PARAMETER_CONTEXT.with(Cell::get), ParameterContext::Routine) {
        return routine_parameter_type(index).map(|metadata| metadata.0);
    }
    let index = index.checked_sub(1)? as usize;
    BOUND_PARAMETER_TYPES.with(|types| {
        let current = types.get();
        if index >= current.len {
            return None;
        }
        // with_bound_parameter_types owns the only installation path. Its
        // private guard restores the prior slice before the caller can free it.
        let oid = unsafe { *current.oids.add(index) };
        (oid != 0).then_some(oid)
    })
}

/// Whether statement parameter `$index` is bound (its type may be unknown).
pub(crate) fn bound_parameter_exists(index: u32) -> bool {
    index >= 1 && BOUND_PARAMETER_TYPES.with(|types| (index as usize) <= types.get().len)
}

pub(crate) fn bound_parameter_context_active() -> bool {
    matches!(PARAMETER_CONTEXT.with(Cell::get), ParameterContext::Bound)
}

pub(crate) fn routine_parameter_depth() -> usize {
    ROUTINE_PARAMETER_DEPTH.with(Cell::get)
}

/// Restores the enclosing routine's declaration when nested SQL routines
/// return.  A parameter type is execution context, not a process-wide default.
pub(crate) struct RoutineParameterScope(RoutineParameterTypes, ParameterContext, usize);

pub(crate) fn enter_routine_parameter_types(
    arguments: &[RoutineArgumentDef],
    catalog: Option<&dyn crate::sql::eval::CatalogAccess>,
    input_collation: crate::sql::ast::Collation,
) -> Result<RoutineParameterScope, SqlError> {
    let mut current = RoutineParameterTypes::EMPTY;
    if arguments.len() > current.types.len() {
        return Err(sql_err!(
            sqlstate::TOO_MANY_ARGUMENTS,
            "functions cannot have more than 100 arguments"
        ));
    }
    for (slot, argument) in arguments.iter().enumerate() {
        let type_oid = match argument.user_type {
            Some(identity) => catalog
                .and_then(|catalog| catalog.declared_user_type_oid(argument.ctype, identity))
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "routine parameter type no longer exists"
                    )
                })?,
            None => argument.ctype.oid(),
        };
        current.types[slot] = Some(StaticTypeMeta {
            ctype: argument.ctype,
            type_oid,
            type_mod: -1,
            collation: if argument.ctype.is_collatable() {
                match input_collation {
                    crate::sql::ast::Collation::None => crate::sql::ast::Collation::Default,
                    collation => collation,
                }
            } else {
                crate::sql::ast::Collation::None
            },
        });
    }
    let prior_depth = routine_parameter_depth();
    let depth = prior_depth.checked_add(1).ok_or_else(|| {
        sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "routine parameter scope depth exhausted"
        )
    })?;
    ROUTINE_PARAMETER_DEPTH.with(|slot| slot.set(depth));
    let prior = ROUTINE_PARAMETER_TYPES.with(|slot| slot.replace(current));
    Ok(RoutineParameterScope(
        prior,
        PARAMETER_CONTEXT.with(|slot| slot.replace(ParameterContext::Routine)),
        prior_depth,
    ))
}

pub(crate) fn routine_parameter_collation(index: u32) -> Option<crate::sql::ast::Collation> {
    if !matches!(PARAMETER_CONTEXT.with(Cell::get), ParameterContext::Routine) {
        return None;
    }
    routine_parameter_metadata(index).map(|metadata| metadata.collation)
}

impl Drop for RoutineParameterScope {
    fn drop(&mut self) {
        ROUTINE_PARAMETER_TYPES.with(|slot| slot.set(self.0));
        PARAMETER_CONTEXT.with(|slot| slot.set(self.1));
        ROUTINE_PARAMETER_DEPTH.with(|slot| slot.set(self.2));
    }
}

fn routine_parameter_type(index: u32) -> Option<(i32, i16)> {
    routine_parameter_metadata(index).map(|metadata| (metadata.type_oid, metadata.ctype.typlen()))
}

/// A statement parameter bound to a named composite or relation row type
/// (`PREPARE q(t)`, or a Parse type OID), typed through its catalog identity.
fn bound_composite_parameter(index: u32) -> Option<StaticTypeMeta> {
    if !bound_parameter_context_active() {
        return None;
    }
    let type_oid = bound_parameter_type_oid(index)?;
    match crate::storage::NamedTypeKind::from_oid(type_oid)? {
        (crate::storage::NamedTypeKind::Composite, creation, false) => Some(StaticTypeMeta {
            type_oid,
            ..StaticTypeMeta::of(ColType::Composite(Some(creation)))
        }),
        _ => None,
    }
}

fn routine_parameter_metadata(index: u32) -> Option<StaticTypeMeta> {
    index.checked_sub(1).and_then(|index| {
        ROUTINE_PARAMETER_TYPES
            .with(|types| types.get().types.get(index as usize).copied().flatten())
    })
}

/// One field of a registered record shape (see [`register_record_shape`]).
#[derive(Clone, Copy)]
pub(crate) struct RecordShapeField {
    pub name: crate::util::StackStr<64>,
    pub ctype: ColType,
    pub type_oid: i32,
    pub type_mod: i32,
    pub collation: crate::sql::ast::Collation,
    /// Registry handle of a record-typed field's own shape, or -1.
    pub nested: i32,
}

impl RecordShapeField {
    fn metadata(self) -> StaticTypeMeta {
        StaticTypeMeta {
            ctype: self.ctype,
            type_oid: self.type_oid,
            type_mod: self.type_mod,
            collation: self.collation,
        }
    }
}

// A transient record and a named composite share the table-column boundary;
// accepting a wider durable shape only to make it unusable in expressions
// would violate the SQL boundary.
const MAX_SHAPE_FIELDS: usize = crate::storage::MAX_COLUMNS;
// A projection can contain one independent anonymous record per accepted
// expression, so static description must share the projection boundary.
const MAX_TRANSIENT_SHAPES: usize = super::MAX_PROJ;

const EMPTY_RECORD_SHAPE_FIELD: RecordShapeField = RecordShapeField {
    name: crate::util::StackStr::new(),
    ctype: ColType::Record,
    type_oid: oid::RECORD,
    type_mod: -1,
    collation: crate::sql::ast::Collation::None,
    nested: -1,
};

#[derive(Clone, Copy)]
struct NamedRecordShape {
    fields: [RecordShapeField; MAX_SHAPE_FIELDS],
    name: crate::util::StackStr<64>,
    len: u16,
    slot: Option<crate::storage::TypeCreation>,
}

static EMPTY_NAMED_RECORD_SHAPE: NamedRecordShape = NamedRecordShape {
    fields: [EMPTY_RECORD_SHAPE_FIELD; MAX_SHAPE_FIELDS],
    name: crate::util::StackStr::new(),
    len: 0,
    slot: None,
};

#[derive(Clone, Copy)]
struct TransientRecordShape {
    fields: *const RecordShapeField,
    len: u16,
}

const EMPTY_TRANSIENT_RECORD_SHAPE: TransientRecordShape = TransientRecordShape {
    fields: core::ptr::null(),
    len: 0,
};

impl TransientRecordShape {
    fn fields(self) -> &'static [RecordShapeField] {
        if self.len == 0 {
            return &[];
        }
        // The statement arena owns this slice. The registry resets at the next
        // statement boundary before any shape can be observed again.
        unsafe { core::slice::from_raw_parts(self.fields, usize::from(self.len)) }
    }
}

struct ShapePool {
    transient: [TransientRecordShape; MAX_TRANSIENT_SHAPES],
    n: usize,
    named: Box<[NamedRecordShape]>,
    named_n: usize,
}

std::thread_local! {
    /// Record-typed derived columns use `type_mod` as a statement-local shape
    /// handle for field lookup. Keep thread-local storage pointer-sized:
    /// [`init_record_shapes`] allocates the registry before the allocator
    /// freezes, and each statement resets its handles.
    static RECORD_SHAPES: core::cell::RefCell<Option<Box<ShapePool>>> =
        const { core::cell::RefCell::new(None) };
}

/// One query workspace's record shape registry. A step installs the
/// registry of the workspace it holds on its thread
/// ([`swap_record_shapes`]), so a statement's shapes stay with its
/// workspace whichever worker runs it.
pub(crate) struct RecordShapes(Option<Box<ShapePool>>);

// SAFETY: a transient shape points at fields its statement copied into an
// arena that outlives the statement; the registry is reset when the next
// statement starts. A registry not installed on a thread is used by no
// thread, and installing it on one hands the pointed-at memory to that
// thread alone.
unsafe impl Send for RecordShapes {}

impl RecordShapes {
    /// Startup only: allocates the registry.
    pub(crate) fn new(named_capacity: usize) -> Self {
        Self(Some(empty_shape_pool(named_capacity)))
    }
}

/// Exchanges the calling thread's registry with `shapes`. Calling it again
/// with the same value restores the thread's own.
pub(crate) fn swap_record_shapes(shapes: &mut RecordShapes) {
    RECORD_SHAPES.with(|slot| core::mem::swap(&mut *slot.borrow_mut(), &mut shapes.0));
}

fn empty_shape_pool(named_capacity: usize) -> Box<ShapePool> {
    Box::new(ShapePool {
        transient: [EMPTY_TRANSIENT_RECORD_SHAPE; MAX_TRANSIENT_SHAPES],
        n: 0,
        named: vec![EMPTY_NAMED_RECORD_SHAPE; named_capacity].into_boxed_slice(),
        named_n: 0,
    })
}

/// Heap bytes reserved by the statement-local record-shape registry.
pub(crate) const fn record_shape_pool_bytes(named_capacity: usize) -> usize {
    core::mem::size_of::<ShapePool>()
        .saturating_add(named_capacity.saturating_mul(core::mem::size_of::<NamedRecordShape>()))
}

/// Allocates the shape pool; the server calls this at startup, before the
/// allocator freezes. (Tests allocate lazily on first registration instead —
/// their allocator never freezes.)
pub fn init_record_shapes(named_capacity: usize) {
    RECORD_SHAPES.with(|p| {
        let mut p = p.borrow_mut();
        if p.as_ref()
            .is_none_or(|pool| pool.named.len() != named_capacity)
        {
            *p = Some(empty_shape_pool(named_capacity));
        }
    });
}

/// Clears the shape registry; the engine calls this per statement.
pub fn reset_record_shapes() {
    RECORD_SHAPES.with(|p| {
        if let Some(pool) = p.borrow_mut().as_mut() {
            pool.n = 0;
            pool.named_n = 0;
        }
    });
}

/// Metadata probes may register temporary shapes, but must preserve handles
/// already owned by the enclosing statement. The caller also scopes its arena.
pub(crate) fn with_temporary_record_shapes<R>(run: impl FnOnce() -> R) -> R {
    struct Restore {
        transient: usize,
        named: usize,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            RECORD_SHAPES.with(|slot| {
                if let Some(pool) = slot.borrow_mut().as_mut() {
                    pool.n = self.transient;
                    pool.named_n = self.named;
                }
            });
        }
    }
    // Cleanup can borrow the registry only after this read borrow has ended.
    let (transient, named) = RECORD_SHAPES.with(|slot| {
        slot.borrow()
            .as_ref()
            .map_or((0, 0), |pool| (pool.n, pool.named_n))
    });
    let _restore = Restore { transient, named };
    run()
}

/// Publishes the durable fields of one named composite for this statement.
/// Both the name and fields are copied into fixed storage, making planner
/// access independent of runtime values and without post-startup allocation.
pub fn register_named_composite_shape(
    slot: Option<crate::storage::TypeCreation>,
    name: &str,
    fields: &[crate::storage::CompositeFieldDef],
    storage: &crate::storage::Storage,
    txid: u32,
) -> Result<(), SqlError> {
    RECORD_SHAPES.with(|p| -> Result<(), SqlError> {
        let mut p = p.borrow_mut();
        let pool = p.get_or_insert_with(|| empty_shape_pool(32));
        if pool.named_n == pool.named.len() || fields.len() > MAX_SHAPE_FIELDS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "record shape capacity exceeded"
            ));
        }
        let at = pool.named_n;
        pool.named[at].name = crate::util::StackStr::from_str(name);
        pool.named[at].slot = slot;
        pool.named[at].len = fields.len() as u16;
        for (out, field) in pool.named[at].fields.iter_mut().zip(fields) {
            out.name = crate::util::StackStr::from_str(field.name.as_str());
            out.ctype = field.ctype;
            out.type_oid = if field.dropped {
                0
            } else {
                storage
                    .routine_type_oid(field.ctype, field.user_type, txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "composite field type is absent from the catalog"
                        )
                    })?
            };
            out.type_mod = field.type_mod;
            out.collation = field.collation;
            out.nested = -1;
        }
        pool.named_n += 1;
        Ok(())
    })
}

fn composite_field_metadata(
    storage: &crate::storage::Storage,
    txid: u32,
    field: &crate::storage::CompositeFieldDef,
) -> Option<StaticTypeMeta> {
    Some(StaticTypeMeta {
        ctype: field.ctype,
        type_oid: storage.routine_type_oid(field.ctype, field.user_type, txid)?,
        type_mod: field.type_mod,
        collation: field.collation,
    })
}

pub(crate) fn catalog_composite_field(
    storage: &crate::storage::Storage,
    txid: u32,
    slot: Option<crate::storage::TypeCreation>,
    name: &str,
) -> Option<StaticTypeMeta> {
    let definition = storage.row_type_definition(slot?, txid).ok()??;
    let field = definition
        .active_fields()
        .find(|field| field.name.as_str().eq_ignore_ascii_case(name))?;
    composite_field_metadata(storage, txid, &field)
}

pub(crate) fn visit_catalog_composite_fields(
    storage: &crate::storage::Storage,
    txid: u32,
    slot: Option<crate::storage::TypeCreation>,
    visit: &mut dyn FnMut(&str, StaticTypeMeta),
) -> Option<usize> {
    let definition = storage.row_type_definition(slot?, txid).ok()??;
    let mut count = 0;
    for field in definition.active_fields() {
        visit(
            field.name.as_str(),
            composite_field_metadata(storage, txid, &field)?,
        );
        count += 1;
    }
    Some(count)
}

pub(crate) fn catalog_routine_record_field(
    storage: &crate::storage::Storage,
    txid: u32,
    slot: usize,
    argument_names: &[Option<&str>],
    variadic: bool,
    arguments: &[i32],
    index: usize,
) -> Option<(crate::util::StackStr<64>, StaticTypeMeta)> {
    let (oid, _) =
        storage.routine_call_mapping(slot, argument_names, arguments.len(), variadic, txid)?;
    let routine =
        storage.function_for_captured_call(oid, argument_names, arguments, variadic, txid)?;
    if let Some(columns) = routine.record_result_columns() {
        let column = columns.get(index)?;
        return Some((
            crate::util::StackStr::from_str(column.name.as_str()),
            StaticTypeMeta {
                ctype: column.ctype,
                type_oid: storage.routine_type_oid(column.ctype, column.user_type, txid)?,
                type_mod: -1,
                collation: if column.ctype.is_collatable() {
                    crate::sql::ast::Collation::Default
                } else {
                    crate::sql::ast::Collation::None
                },
            },
        ));
    }
    let ColType::Composite(creation) = routine.kind.function_result()? else {
        return None;
    };
    let mut selected = None;
    let mut at = 0usize;
    visit_catalog_composite_fields(storage, txid, creation, &mut |name, meta| {
        if at == index {
            selected = Some((crate::util::StackStr::from_str(name), meta));
        }
        at += 1;
    })?;
    selected
}

fn visit_registered_composite_fields(
    slot: Option<crate::storage::TypeCreation>,
    visit: &mut dyn FnMut(&str, StaticTypeMeta),
) -> Option<usize> {
    RECORD_SHAPES.with(|p| {
        let p = p.borrow();
        let pool = p.as_ref()?;
        let shape = pool.named[..pool.named_n]
            .iter()
            .find(|candidate| candidate.slot == slot)?;
        for field in &shape.fields[..usize::from(shape.len)] {
            visit(field.name.as_str(), field.metadata());
        }
        Some(usize::from(shape.len))
    })
}

/// Registers a record shape, returning its handle, or None when the
/// statement's pool is exhausted (the caller then leaves the column without
/// a shape and field access fails loudly, never wrongly).
pub(crate) fn register_record_shape(
    fields: &[RecordShapeField],
    arena: &crate::mem::arena::Arena,
) -> Option<i32> {
    RECORD_SHAPES.with(|p| {
        let mut p = p.borrow_mut();
        let pool = p.get_or_insert_with(|| empty_shape_pool(32));
        if pool.n == MAX_TRANSIENT_SHAPES || fields.len() > MAX_SHAPE_FIELDS {
            return None;
        }
        let stored = arena
            .alloc_persistent_slice_with(fields.len(), |index| fields[index])
            .ok()?;
        let at = pool.n;
        pool.transient[at] = TransientRecordShape {
            fields: stored.as_ptr(),
            len: fields.len() as u16,
        };
        pool.n += 1;
        Some(at as i32)
    })
}

/// Looks up one field of a registered shape by (case-insensitive) name.
pub(crate) fn record_shape_field(handle: i32, field: &str) -> Option<(ColType, i32)> {
    record_shape_field_metadata(handle, field).map(|(meta, nested)| (meta.ctype, nested))
}

pub(crate) fn record_shape_field_metadata(
    handle: i32,
    field: &str,
) -> Option<(StaticTypeMeta, i32)> {
    RECORD_SHAPES.with(|p| {
        let p = p.borrow();
        let pool = p.as_ref()?;
        let at = usize::try_from(handle).ok()?;
        if at >= pool.n {
            return None;
        }
        pool.transient[at]
            .fields()
            .iter()
            .find(|f| f.name.as_str().eq_ignore_ascii_case(field))
            .map(|f| (f.metadata(), f.nested))
    })
}

/// Visits every (name, type) of a registered shape.
pub fn visit_record_shape(handle: i32, mut visit: impl FnMut(&str, ColType)) -> Option<usize> {
    visit_record_shape_metadata(handle, |name, meta| visit(name, meta.ctype))
}

pub fn visit_record_shape_metadata(
    handle: i32,
    mut visit: impl FnMut(&str, StaticTypeMeta),
) -> Option<usize> {
    RECORD_SHAPES.with(|p| {
        let p = p.borrow();
        let pool = p.as_ref()?;
        let at = usize::try_from(handle).ok()?;
        if at >= pool.n {
            return None;
        }
        let fields = pool.transient[at].fields();
        for f in fields {
            visit(f.name.as_str(), f.metadata());
        }
        Some(fields.len())
    })
}

/// The shape handle of a record-valued expression, when one is registered: a
/// record-typed column carries it in its type modifier, and a field of such a
/// column may itself be a nested record.
pub fn expr_record_handle(base: &Expr, columns: &dyn ColTypeResolver) -> Option<i32> {
    match base {
        Expr::Column { qualifier, name } => {
            let handle = columns.record_column_handle(*qualifier, name)?;
            (handle >= 0).then_some(handle)
        }
        Expr::Field { base: inner, field } => {
            if let Some(parent) = expr_record_handle(inner, columns) {
                let (ctype, nested) = record_shape_field(parent, field)?;
                return (ctype == ColType::Record && nested >= 0).then_some(nested);
            }
            // A record-typed column reached through its table's whole row
            // (`(v).r` where `r` is a record column of `v`).
            let table = match inner {
                Expr::WholeRow(table) => table,
                Expr::Column {
                    qualifier: None,
                    name,
                } if columns.is_whole_row(name) => name,
                _ => return None,
            };
            let column = columns.column_meta(Some(table), field)?;
            (column.ctype == ColType::Record && column.type_mod >= 0).then_some(column.type_mod)
        }
        _ => None,
    }
}

fn record_field_index_metadata(
    base: &Expr<'_>,
    index: usize,
    columns: &dyn ColTypeResolver,
) -> Result<Option<StaticTypeMeta>, SqlError> {
    if let Expr::Call {
        kind,
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        ..
    } = base
        && args.len() <= MAX_ROUTINE_ARGUMENTS
    {
        let mut arguments = [oid::UNKNOWN; MAX_ROUTINE_ARGUMENTS];
        for (output, argument) in arguments.iter_mut().zip(*args) {
            *output = infer_routine_argument_oid(argument, columns)?;
        }
        if let Some((_, metadata)) = columns.routine_record_field(
            name,
            *kind,
            *bound_oid,
            argument_names,
            *variadic,
            &arguments[..args.len()],
            index,
        ) {
            return Ok(Some(metadata));
        }
    }
    let mut selected = None;
    let mut at = 0usize;
    record_shape_metadata(base, columns, |_, metadata| {
        if at == index {
            selected = Some(metadata);
        }
        at += 1;
    })?;
    Ok(selected)
}

pub(crate) fn expression_static_metadata(
    expression: &Expr,
    columns: &dyn ColTypeResolver,
) -> Option<StaticTypeMeta> {
    match expression {
        Expr::BoundLiteral {
            type_oid,
            type_mod,
            collation,
            ..
        } => {
            let ctype = crate::sql::eval::constructor_type_from_oid(*type_oid, &|oid| {
                columns.domain_base_type(oid)
            })?;
            Some(StaticTypeMeta {
                ctype,
                type_oid: *type_oid,
                type_mod: *type_mod,
                collation: collation.unwrap_or(crate::sql::ast::Collation::None),
            })
        }
        Expr::Column { qualifier, name } if !columns.is_whole_row(name) => {
            columns.column_meta(*qualifier, name)
        }
        Expr::Field { base, field } => record_field_metadata(base, field, columns).ok(),
        Expr::RecordFieldIndex { base, index } => {
            record_field_index_metadata(base, usize::from(*index), columns)
                .ok()
                .flatten()
        }
        Expr::Cast {
            operand, type_mod, ..
        } => {
            let (type_oid, _) = infer_type_res(expression, columns).ok()?;
            let ctype = coltype_of_oid(type_oid).or_else(|| columns.domain_base_type(type_oid))?;
            let collation = if ctype.is_collatable() {
                expression_static_metadata(operand, columns)
                    .map(|meta| meta.collation)
                    .filter(|collation| *collation != crate::sql::ast::Collation::None)
                    .unwrap_or(crate::sql::ast::Collation::Default)
            } else {
                crate::sql::ast::Collation::None
            };
            Some(StaticTypeMeta {
                ctype,
                type_oid,
                type_mod: *type_mod,
                collation,
            })
        }
        Expr::Collate {
            operand, collation, ..
        } => {
            let mut meta = expression_static_metadata(operand, columns)?;
            meta.collation = collation.builtin()?;
            Some(meta)
        }
        _ => {
            let (type_oid, _) = infer_type_res(expression, columns).ok()?;
            let ctype = if type_oid == oid::UNKNOWN {
                ColType::Text
            } else {
                coltype_of_oid(type_oid).or_else(|| columns.domain_base_type(type_oid))?
            };
            Some(StaticTypeMeta {
                ctype,
                type_oid,
                type_mod: -1,
                collation: if ctype.is_collatable() {
                    crate::sql::ast::Collation::Default
                } else {
                    crate::sql::ast::Collation::None
                },
            })
        }
    }
}

/// Registers the shape of a record-valued select item, so a derived table's
/// record column can carry it (in `type_mod`) for later field access. A
/// record column propagates its existing handle; a `ROW(...)` derives one
/// from its arguments (nested rows recursively); a whole-row reference takes
/// its table's columns; the `json_each` family its declared pair. None when
/// no static shape exists (field access then fails loudly, never wrongly).
pub fn register_shape_for(
    expr: &Expr,
    columns: &dyn ColTypeResolver,
    arena: &crate::mem::arena::Arena,
) -> Result<Option<i32>, SqlError> {
    if let Some(handle) = expr_record_handle(expr, columns) {
        return Ok(Some(handle));
    }
    let mut fields = [RecordShapeField {
        name: crate::util::StackStr::new(),
        ctype: ColType::Record,
        type_oid: oid::RECORD,
        type_mod: -1,
        collation: crate::sql::ast::Collation::None,
        nested: -1,
    }; MAX_SHAPE_FIELDS];
    let mut n = 0usize;
    match expr {
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.eq_ignore_ascii_case("row") => {
            let count = record_shape_metadata(expr, columns, |name, meta| {
                if n < MAX_SHAPE_FIELDS {
                    fields[n] = RecordShapeField {
                        name: crate::util::StackStr::from_str(name),
                        ctype: meta.ctype,
                        type_oid: meta.type_oid,
                        type_mod: meta.type_mod,
                        collation: meta.collation,
                        nested: -1,
                    };
                    n += 1;
                }
            })?
            .ok_or_else(|| could_not_identify("*"))?;
            if count > MAX_SHAPE_FIELDS {
                // The value is representable without a cached anonymous shape.
                // Never publish a descriptor containing only its first fields.
                return Ok(None);
            }
        }
        Expr::Call { args, .. } if builtin_expand_array_call(expr, columns)? => {
            let Some(element) = expand_array_element_metadata(args, columns) else {
                return Ok(None);
            };
            for (index, (name, meta)) in [("x", element), ("n", StaticTypeMeta::of(ColType::Int4))]
                .into_iter()
                .enumerate()
            {
                let mut field_name = crate::util::StackStr::new();
                let _ = core::fmt::Write::write_str(&mut field_name, name);
                fields[index] = RecordShapeField {
                    name: field_name,
                    ctype: meta.ctype,
                    type_oid: meta.type_oid,
                    type_mod: meta.type_mod,
                    collation: meta.collation,
                    nested: -1,
                };
                n += 1;
            }
        }
        Expr::Call { name, .. } if builtin_record_srf_call(expr, columns)? => {
            while let Some((field, ctype)) = builtin_record_srf_field(name, n) {
                let mut field_name = crate::util::StackStr::new();
                let _ = core::fmt::Write::write_str(&mut field_name, field);
                fields[n] = RecordShapeField {
                    name: field_name,
                    ctype,
                    type_oid: ctype.oid(),
                    type_mod: -1,
                    collation: if ctype.is_collatable() {
                        crate::sql::ast::Collation::Default
                    } else {
                        crate::sql::ast::Collation::None
                    },
                    nested: -1,
                };
                n += 1;
            }
        }
        Expr::WholeRow(table) => {
            while let Some((name, meta)) = columns.whole_row_field(table, n) {
                if n == MAX_SHAPE_FIELDS {
                    return Ok(None);
                }
                fields[n] = RecordShapeField {
                    name,
                    ctype: meta.ctype,
                    type_oid: meta.type_oid,
                    type_mod: meta.type_mod,
                    collation: meta.collation,
                    nested: -1,
                };
                n += 1;
            }
            if n == 0 {
                return Ok(None);
            }
        }
        Expr::Column {
            qualifier: None,
            name,
        } if columns.is_whole_row(name) => {
            while let Some((field_name, meta)) = columns.whole_row_field(name, n) {
                if n == MAX_SHAPE_FIELDS {
                    return Ok(None);
                }
                fields[n] = RecordShapeField {
                    name: field_name,
                    ctype: meta.ctype,
                    type_oid: meta.type_oid,
                    type_mod: meta.type_mod,
                    collation: meta.collation,
                    nested: -1,
                };
                n += 1;
            }
            if n == 0 {
                return Ok(None);
            }
        }
        _ => return Ok(None),
    }
    Ok(register_record_shape(&fields[..n], arena))
}

/// Static field names PostgreSQL assigns an anonymous record (`ROW(...)`):
/// `f1`, `f2`, … Indexed 1-based by the caller.
static RECORD_FIELD_NAME_BYTES: [[u8; 6]; MAX_PROJ] = {
    assert!(MAX_PROJ < 10_000);
    let mut names = [[0; 6]; MAX_PROJ];
    let mut index = 0;
    while index < MAX_PROJ {
        let mut value = index + 1;
        let mut digits = 1;
        let mut remaining = value;
        while remaining >= 10 {
            digits += 1;
            remaining /= 10;
        }
        names[index][0] = b'f';
        names[index][5] = (digits + 1) as u8;
        let mut at = digits;
        while at > 0 {
            names[index][at] = b'0' + (value % 10) as u8;
            value /= 10;
            at -= 1;
        }
        index += 1;
    }
    names
};

pub static RECORD_FIELD_NAMES: [&str; MAX_PROJ] = {
    let mut names = [""; MAX_PROJ];
    let mut index = 0;
    while index < MAX_PROJ {
        let bytes = &RECORD_FIELD_NAME_BYTES[index];
        names[index] = match core::str::from_utf8(bytes.split_at(bytes[5] as usize).0) {
            Ok(name) => name,
            Err(_) => panic!("generated record field names are ASCII"),
        };
        index += 1;
    }
    names
};

/// The value type of `json_each`-family output's `value` column.
fn json_each_value_type(name: &str) -> Option<ColType> {
    if name.eq_ignore_ascii_case("json_each") {
        Some(ColType::Json)
    } else if name.eq_ignore_ascii_case("jsonb_each") {
        Some(ColType::Jsonb)
    } else if name.eq_ignore_ascii_case("json_each_text")
        || name.eq_ignore_ascii_case("jsonb_each_text")
    {
        Some(ColType::Text)
    } else {
        None
    }
}

fn builtin_record_srf_field(name: &str, index: usize) -> Option<(&'static str, ColType)> {
    let name = crate::sql::query::builtin_set_routine_name(name)?;
    if name.eq_ignore_ascii_case("pg_input_error_info") {
        return ["message", "detail", "hint", "sql_error_code"]
            .get(index)
            .map(|name| (*name, ColType::Text));
    }
    if let Some(value_type) = json_each_value_type(name) {
        return match index {
            0 => Some(("key", ColType::Text)),
            1 => Some(("value", value_type)),
            _ => None,
        };
    }
    if name.eq_ignore_ascii_case("pg_available_extensions")
        || name.eq_ignore_ascii_case("pg_available_extension_versions")
    {
        return crate::sql::catalog::available_extension_function_columns(
            name.eq_ignore_ascii_case("pg_available_extension_versions"),
        )
        .get(index)
        .copied();
    }
    if name.eq_ignore_ascii_case("pg_options_to_table") {
        return match index {
            0 => Some(("option_name", ColType::Text)),
            1 => Some(("option_value", ColType::Text)),
            _ => None,
        };
    }
    if name.eq_ignore_ascii_case("aclexplode") {
        return match index {
            0 => Some(("grantor", ColType::Oid)),
            1 => Some(("grantee", ColType::Oid)),
            2 => Some(("privilege_type", ColType::Text)),
            3 => Some(("is_grantable", ColType::Bool)),
            _ => None,
        };
    }
    if name.eq_ignore_ascii_case("pg_get_sequence_data") {
        return match index {
            0 => Some(("last_value", ColType::Int8)),
            1 => Some(("is_called", ColType::Bool)),
            _ => None,
        };
    }
    if name.eq_ignore_ascii_case("pg_get_publication_tables") {
        return match index {
            0 => Some(("pubid", ColType::Oid)),
            1 => Some(("relid", ColType::Oid)),
            2 => Some(("attrs", ColType::Int2Vector)),
            3 => Some(("qual", ColType::PgNodeTree)),
            _ => None,
        };
    }
    None
}

fn selected_call(
    expression: &Expr<'_>,
    columns: &dyn ColTypeResolver,
) -> Result<Option<crate::storage::RoutineCallSelection>, SqlError> {
    let Expr::Call {
        name,
        kind,
        bound_oid,
        args,
        argument_names,
        variadic,
        order_by,
        star,
        ..
    } = expression
    else {
        return Ok(None);
    };
    if *kind == crate::sql::ast::CallKind::SqlSyntax {
        return Ok(None);
    }
    let mut arguments = [oid::UNKNOWN; MAX_ROUTINE_ARGUMENTS];
    let mut count = if *star { 0 } else { args.len() };
    if count > arguments.len() {
        return Err(sql_err!(
            sqlstate::TOO_MANY_ARGUMENTS,
            "function has too many arguments"
        ));
    }
    for (output, argument) in arguments.iter_mut().zip(args.iter().copied()) {
        *output = infer_routine_argument_oid(argument, columns)?;
    }
    let mut selection = columns.routine_call_selection(
        name,
        *kind,
        *bound_oid,
        argument_names,
        *variadic,
        &arguments[..count],
    );
    if selection == Some(crate::storage::RoutineCallSelection::Absent) && !order_by.is_empty() {
        let complete = count
            .checked_add(order_by.len())
            .filter(|complete| *complete <= arguments.len())
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::TOO_MANY_ARGUMENTS,
                    "function has too many arguments"
                )
            })?;
        for (output, order) in arguments[count..complete].iter_mut().zip(*order_by) {
            *output = infer_routine_argument_oid(order.expression, columns)?;
        }
        selection = columns.routine_call_selection(
            name,
            *kind,
            *bound_oid,
            argument_names,
            *variadic,
            &arguments[..complete],
        );
        count = complete;
    }
    match selection {
        Some(crate::storage::RoutineCallSelection::Absent) => Err(function_lookup_error(
            name,
            &arguments[..count],
            argument_names,
            FunctionLookupFailure::Missing,
            columns,
        )),
        Some(crate::storage::RoutineCallSelection::Ambiguous) => Err(function_lookup_error(
            name,
            &arguments[..count],
            argument_names,
            FunctionLookupFailure::Ambiguous,
            columns,
        )),
        Some(crate::storage::RoutineCallSelection::WrongKind { .. }) => Err(function_lookup_error(
            name,
            &arguments[..count],
            argument_names,
            FunctionLookupFailure::IsProcedure,
            columns,
        )),
        _ => Ok(selection),
    }
}

fn builtin_expand_array_call(
    expression: &Expr<'_>,
    columns: &dyn ColTypeResolver,
) -> Result<bool, SqlError> {
    let Expr::Call {
        name,
        kind,
        bound_oid: None,
        ..
    } = expression
    else {
        return Ok(false);
    };
    if *kind != crate::sql::ast::CallKind::Routine {
        return Ok(false);
    }
    Ok(match selected_call(expression, columns)? {
        Some(crate::storage::RoutineCallSelection::Builtin { oid, .. }) => {
            crate::sql::catalog::builtin_callable_by_oid(oid).is_some_and(|signature| {
                signature.schema == "information_schema" && signature.name == "_pg_expandarray"
            })
        }
        None => crate::sql::query::builtin_set_routine_name(name) == Some("_pg_expandarray"),
        _ => false,
    })
}

pub(crate) fn builtin_call(
    expression: &Expr<'_>,
    columns: &dyn ColTypeResolver,
) -> Result<bool, SqlError> {
    Ok(!crate::sql::eval::is_sql_syntax_call(expression)
        && matches!(
            selected_call(expression, columns)?,
            None | Some(crate::storage::RoutineCallSelection::Builtin { .. })
        ))
}

pub(crate) fn builtin_record_srf_call(
    expression: &Expr<'_>,
    columns: &dyn ColTypeResolver,
) -> Result<bool, SqlError> {
    let Expr::Call { name, kind, .. } = expression else {
        return Ok(false);
    };
    if *kind != crate::sql::ast::CallKind::Routine || builtin_record_srf_field(name, 0).is_none() {
        return Ok(false);
    }
    Ok(matches!(
        selected_call(expression, columns)?,
        None | Some(crate::storage::RoutineCallSelection::Builtin { .. })
    ))
}

fn expand_array_element_metadata(
    args: &[&Expr<'_>],
    columns: &dyn ColTypeResolver,
) -> Option<StaticTypeMeta> {
    let argument = *args.first()?;
    let array = expression_static_metadata(argument, columns)?;
    let (ctype, type_oid) = match array.ctype {
        ColType::Array(element) => (element.to_coltype(), element.element_oid()),
        ColType::Int2Vector => (ColType::Int2, oid::INT2),
        ColType::OidVector => (ColType::Oid, oid::OID),
        _ => return None,
    };
    Some(StaticTypeMeta {
        ctype,
        type_oid,
        type_mod: array.type_mod,
        collation: if ctype.is_collatable() {
            array.collation
        } else {
            crate::sql::ast::Collation::None
        },
    })
}

pub(crate) fn builtin_record_srf_field_pub(
    name: &str,
    index: usize,
) -> Option<(&'static str, ColType)> {
    builtin_record_srf_field(name, index)
}

/// Visits each `(field_name, type)` of a record-valued expression's shape,
/// returning the field count, or None when `base` is not a record whose shape
/// is statically known. Handles `ROW(...)`, a whole-row reference to a FROM
/// table, and the `json_each` family. The visited names borrow only for the
/// call, so callers copy them (into the arena, or into a `ColDesc`).
pub fn record_shape(
    base: &Expr,
    columns: &dyn ColTypeResolver,
    mut visit: impl FnMut(&str, ColType),
) -> Result<Option<usize>, SqlError> {
    record_shape_metadata(base, columns, |name, meta| visit(name, meta.ctype))
}

pub(crate) fn record_shape_metadata(
    base: &Expr,
    columns: &dyn ColTypeResolver,
    mut visit: impl FnMut(&str, StaticTypeMeta),
) -> Result<Option<usize>, SqlError> {
    record_shape_metadata_dyn(base, columns, &mut visit)
}

pub(crate) fn resolved_set_call(
    expression: &Expr<'_>,
    columns: &dyn ColTypeResolver,
    storage: &crate::storage::Storage,
    txid: u32,
) -> Result<bool, SqlError> {
    let Expr::Call {
        kind: crate::sql::ast::CallKind::Routine,
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        ..
    } = expression
    else {
        return Ok(false);
    };
    let mut arguments = [oid::UNKNOWN; MAX_ROUTINE_ARGUMENTS];
    if args.len() > arguments.len() {
        return Err(sql_err!(
            sqlstate::TOO_MANY_ARGUMENTS,
            "function has too many arguments"
        ));
    }
    for (output, argument) in arguments.iter_mut().zip(*args) {
        *output = infer_routine_argument_oid(argument, columns)?;
    }
    let selected = if let Some(oid) = bound_oid {
        storage.routine_slot_by_oid(*oid, txid).map_or(
            crate::storage::RoutineCallSelection::Absent,
            crate::storage::RoutineCallSelection::Stored,
        )
    } else {
        storage.select_routine_call(
            name,
            argument_names,
            &arguments[..args.len()],
            *variadic,
            txid,
            crate::storage::RoutineCallKind::Function,
        )
    };
    match selected {
        crate::storage::RoutineCallSelection::Stored(slot) => {
            Ok(storage.routine_for(slot, txid).kind.is_set_returning())
        }
        crate::storage::RoutineCallSelection::Builtin { oid, .. } => {
            Ok(crate::sql::catalog::builtin_callable_by_oid(oid)
                .is_some_and(|signature| signature.returns_set))
        }
        crate::storage::RoutineCallSelection::Ambiguous => Err(function_lookup_error(
            name,
            &arguments[..args.len()],
            argument_names,
            FunctionLookupFailure::Ambiguous,
            columns,
        )),
        crate::storage::RoutineCallSelection::WrongKind { .. } => Err(function_lookup_error(
            name,
            &arguments[..args.len()],
            argument_names,
            FunctionLookupFailure::IsProcedure,
            columns,
        )),
        crate::storage::RoutineCallSelection::Absent => {
            if bound_oid.is_some()
                || crate::sql::query::is_builtin_set_routine(name)
                || storage.has_set_routine_candidate(name, args.len(), txid)
            {
                Err(function_lookup_error(
                    name,
                    &arguments[..args.len()],
                    argument_names,
                    FunctionLookupFailure::Missing,
                    columns,
                ))
            } else {
                Ok(false)
            }
        }
    }
}

/// PostgreSQL expands a record-valued call into independent field expressions
/// before planning its arguments and set-returning producers.
pub(crate) fn expand_record_call_items<'a>(
    items: &'a [SelectItem<'a>],
    columns: &dyn ColTypeResolver,
    storage: &crate::storage::Storage,
    txid: u32,
    arena: &'a crate::mem::arena::Arena,
) -> Result<&'a [SelectItem<'a>], SqlError> {
    let expands = |item: &SelectItem<'_>| {
        matches!(item, SelectItem::RecordStar(Expr::Call { name, .. })
            if !name.eq_ignore_ascii_case("row"))
    };
    if !items.iter().any(expands) {
        return Ok(items);
    }
    fn collect_shared<'a>(
        expression: &'a Expr<'a>,
        columns: &dyn ColTypeResolver,
        storage: &crate::storage::Storage,
        txid: u32,
        shared: &mut crate::mem::arena::ArenaList<'a, &'a Expr<'a>>,
    ) -> Result<(), SqlError> {
        if resolved_set_call(expression, columns, storage, txid)? {
            return shared
                .push(expression)
                .map_err(|_| crate::sql::eval::arena_full());
        }
        crate::sql::query::walk_children(expression, &mut |child| {
            collect_shared(child, columns, storage, txid, shared)
        })
    }
    let mut expanded = crate::mem::arena::ArenaList::new(arena);
    for item in items {
        if expanded.len() == MAX_PROJ {
            return Err(sql_err!(
                sqlstate::TOO_MANY_COLUMNS,
                "target lists can have at most 1664 entries"
            ));
        }
        if !expands(item) {
            expanded
                .push(*item)
                .map_err(|_| crate::sql::eval::arena_full())?;
            continue;
        }
        let SelectItem::RecordStar(base) = item else {
            unreachable!()
        };
        reject_scalar_expansion(base, columns, storage, txid)?;
        let mut shared = crate::mem::arena::ArenaList::new(arena);
        collect_shared(base, columns, storage, txid, &mut shared)?;
        let mut failure = None;
        let mut ordinal = 0u16;
        let width = record_shape_metadata(base, columns, |field, _| {
            if failure.is_some() {
                return;
            }
            let append = (|| -> Result<(), SqlError> {
                if expanded.len() == MAX_PROJ {
                    return Err(sql_err!(
                        sqlstate::TOO_MANY_COLUMNS,
                        "target lists can have at most 1664 entries"
                    ));
                }
                let field = arena
                    .alloc_str(field)
                    .map_err(|_| crate::sql::eval::arena_full())?;
                let base = crate::sql::ast::duplicate_expression(base, arena, shared.as_slice())
                    .map_err(|_| crate::sql::eval::arena_full())?;
                let expression = arena
                    .alloc(Expr::RecordFieldIndex {
                        base,
                        index: ordinal,
                    })
                    .map_err(|_| crate::sql::eval::arena_full())?;
                expanded
                    .push(SelectItem::Expr {
                        expression,
                        alias: Some(field),
                    })
                    .map_err(|_| crate::sql::eval::arena_full())?;
                ordinal += 1;
                Ok(())
            })();
            if let Err(error) = append {
                failure = Some(error);
            }
        })?;
        if let Some(error) = failure {
            return Err(error);
        }
        if width.is_none() {
            return Err(row_expansion_error(base, columns));
        }
    }
    Ok(expanded.as_slice())
}

fn record_shape_metadata_dyn(
    base: &Expr,
    columns: &dyn ColTypeResolver,
    visit: &mut dyn FnMut(&str, StaticTypeMeta),
) -> Result<Option<usize>, SqlError> {
    let parameter = match base {
        Expr::Param(index)
            if matches!(PARAMETER_CONTEXT.with(Cell::get), ParameterContext::Routine) =>
        {
            routine_parameter_metadata(*index)
        }
        Expr::Param(index) => bound_composite_parameter(*index),
        Expr::RoutineParam {
            qualifier,
            name,
            index,
            source: crate::sql::ast::ParameterSource::SqlRoutine,
        } => match columns.resolve(*qualifier, name) {
            Ok(_) => None,
            Err(error)
                if error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    || error.sqlstate == sqlstate::UNDEFINED_TABLE =>
            {
                routine_parameter_metadata(*index)
            }
            Err(error) => return Err(error),
        },
        _ => None,
    };
    if let Some(StaticTypeMeta {
        ctype: ColType::Composite(slot),
        ..
    }) = parameter
    {
        return Ok(columns.visit_composite_fields(slot, visit));
    }
    match base {
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            args,
            ..
        } if name.eq_ignore_ascii_case("row") => {
            // Reported at the `ROW` the entries overflow.
            let too_many = || {
                crate::sql::error_position::at_expression(
                    sql_err!(
                        sqlstate::TOO_MANY_COLUMNS,
                        "ROW expressions can have at most 1664 entries"
                    ),
                    base,
                )
            };
            let mut count = 0usize;
            for arg in *args {
                let expansion = match arg {
                    Expr::WholeRow(_) => Some(*arg),
                    Expr::Field { base, field: "*" } => Some(*base),
                    _ => None,
                };
                if let Some(base) = expansion {
                    let mut overflow = false;
                    let mut append = |_: &str, meta| {
                        if count < RECORD_FIELD_NAMES.len() {
                            visit(RECORD_FIELD_NAMES[count], meta);
                            count += 1;
                        } else {
                            overflow = true;
                        }
                    };
                    if record_shape_metadata_dyn(base, columns, &mut append)?.is_none() {
                        return Ok(None);
                    }
                    if overflow {
                        return Err(too_many());
                    }
                } else {
                    if count == RECORD_FIELD_NAMES.len() {
                        return Err(too_many());
                    }
                    let Some(metadata) = expression_static_metadata(arg, columns) else {
                        return Ok(None);
                    };
                    visit(RECORD_FIELD_NAMES[count], metadata);
                    count += 1;
                }
            }
            Ok(Some(count))
        }
        Expr::Call { args, .. } if builtin_expand_array_call(base, columns)? => {
            let Some(element) = expand_array_element_metadata(args, columns) else {
                return Ok(None);
            };
            visit("x", element);
            visit("n", StaticTypeMeta::of(ColType::Int4));
            Ok(Some(2))
        }
        Expr::Call { name, .. } if builtin_record_srf_call(base, columns)? => {
            let mut count = 0;
            while let Some((field, ctype)) = builtin_record_srf_field(name, count) {
                visit(field, StaticTypeMeta::of(ctype));
                count += 1;
            }
            Ok(Some(count))
        }
        Expr::Call { name, args, .. }
            if builtin_call(base, columns)?
                && args.len() <= crate::storage::MAX_ROUTINE_ARGUMENTS
                && crate::sql::catalog::intrinsic_record_field(
                    name,
                    &[oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS][..args.len()],
                    0,
                )
                .is_some() =>
        {
            let unknown = [oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
            let mut count = 0usize;
            while let Some((field, type_oid, ctype)) =
                crate::sql::catalog::intrinsic_record_field(name, &unknown[..args.len()], count)
            {
                visit(
                    field,
                    StaticTypeMeta {
                        type_oid,
                        ctype,
                        type_mod: -1,
                        collation: if ctype.is_collatable() {
                            crate::sql::ast::Collation::Default
                        } else {
                            crate::sql::ast::Collation::None
                        },
                    },
                );
                count += 1;
            }
            Ok(Some(count))
        }
        Expr::Call { name, args, .. }
            if builtin_call(base, columns)?
                && matches!(
                    *name,
                    "json_populate_record"
                        | "jsonb_populate_record"
                        | "json_populate_recordset"
                        | "jsonb_populate_recordset"
                ) =>
        {
            let Some(argument) = args.first() else {
                return Ok(None);
            };
            record_shape_metadata_dyn(argument, columns, visit)
        }
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            args,
            ..
        } if row_preserving_syntax(name)
            && let Some(typed) = first_typed_argument(args) =>
        {
            record_shape_metadata_dyn(typed, columns, visit)
        }
        Expr::Call {
            kind,
            name,
            bound_oid,
            args,
            argument_names,
            variadic,
            ..
        } => {
            let mut argument_oids = [oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
            if args.len() > argument_oids.len() {
                return Ok(None);
            }
            for (index, argument) in args.iter().enumerate() {
                argument_oids[index] = infer_routine_argument_oid(argument, columns)?;
            }
            let mut count = 0usize;
            while let Some((field_name, meta)) = columns.routine_record_field(
                name,
                *kind,
                *bound_oid,
                argument_names,
                *variadic,
                &argument_oids[..args.len()],
                count,
            ) {
                visit(field_name.as_str(), meta);
                count += 1;
            }
            Ok((count != 0).then_some(count))
        }
        Expr::WholeRow(table) => Ok(shape_from_columns_metadata(table, columns, visit)),
        Expr::Cast { type_name, .. } => {
            match columns.visit_named_composite_fields(type_name, visit)? {
                Some(count) => Ok(Some(count)),
                // A domain over a row type.
                None => static_row_type_fields(base, columns, visit),
            }
        }
        Expr::Column { qualifier, name } => match columns.resolve(*qualifier, name) {
            Ok(ColType::Composite(slot)) => Ok(columns.visit_composite_fields(slot, visit)),
            Ok(ColType::Record) => match expr_record_handle(base, columns) {
                Some(handle) => Ok(visit_record_shape_metadata(handle, visit)),
                None if qualifier.is_none() && columns.is_whole_row(name) => {
                    Ok(shape_from_columns_metadata(name, columns, visit))
                }
                None => Ok(None),
            },
            Ok(_) => Ok(None),
            Err(error)
                if qualifier.is_none()
                    && error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    && columns.is_whole_row(name) =>
            {
                Ok(shape_from_columns_metadata(name, columns, visit))
            }
            Err(error) => Err(error),
        },
        Expr::Field { base, field }
            if matches!(
                record_field_type(base, field, columns),
                Ok(ColType::Composite(_))
            ) =>
        {
            let Ok(ColType::Composite(slot)) = record_field_type(base, field, columns) else {
                unreachable!()
            };
            Ok(columns.visit_composite_fields(slot, visit))
        }
        Expr::Subscript { base: array, .. } => {
            let array_type = match &**array {
                Expr::Column { qualifier, name } => Some(columns.resolve(*qualifier, name)?),
                Expr::Field { base, field } => Some(record_field_type(base, field, columns)?),
                _ => crate::sql::eval::constructor_type_from_oid(
                    infer_type_res(array, columns)?.0,
                    &|oid| columns.domain_base_type(oid),
                ),
            };
            let element = array_type.and_then(|ctype| match ctype {
                ColType::Array(element) => Some(element.to_coltype()),
                ColType::Int2Vector => Some(ColType::Int2),
                ColType::OidVector => Some(ColType::Oid),
                _ => None,
            });
            let Some(ColType::Composite(slot)) = element else {
                return Ok(None);
            };
            Ok(columns.visit_composite_fields(slot, visit))
        }
        // A record-typed column (or a record field of one) with a registered
        // shape exposes its fields for selection and star expansion.
        Expr::Field { .. } if expr_record_handle(base, columns).is_some() => {
            Ok(visit_record_shape_metadata(
                expr_record_handle(base, columns).expect("record shape was selected"),
                visit,
            ))
        }
        _ => static_row_type_fields(base, columns, visit),
    }
}

/// The named row type `(base).*` expands to: a row-typed column or field,
/// a cast to a row type, or any value whose type is a named row type or a
/// domain over one.
pub(crate) fn expanded_row_type(
    base: &Expr,
    columns: &dyn ColTypeResolver,
    storage: &crate::storage::Storage,
    txid: u32,
) -> Result<Option<crate::storage::TypeCreation>, SqlError> {
    Ok(match base {
        Expr::Column { qualifier, name } => match columns.resolve(*qualifier, name)? {
            ColType::Composite(slot) => slot,
            _ => None,
        },
        Expr::Field { base, field } => match record_field_type(base, field, columns)? {
            ColType::Composite(slot) => slot,
            _ => None,
        },
        Expr::Cast { type_name, .. }
            if let Some(slot) = storage.resolve_composite_slot(type_name, txid) =>
        {
            Some(storage.composite_for(slot, txid).creation())
        }
        _ => infer_type_res(base, columns)
            .ok()
            .and_then(|(type_oid, _)| {
                match crate::sql::eval::constructor_type_from_oid(type_oid, &|oid| {
                    columns.domain_base_type(oid)
                }) {
                    Some(ColType::Composite(slot)) => slot,
                    _ => None,
                }
            }),
    })
}

/// The fields of a value whose type is a named row type, or a domain over
/// one, however it is computed (`(CASE ... END).f`, `(v::row_domain).f`).
/// `None` when its type is none of those or cannot be inferred here.
fn static_row_type_fields(
    base: &Expr,
    columns: &dyn ColTypeResolver,
    visit: &mut dyn FnMut(&str, StaticTypeMeta),
) -> Result<Option<usize>, SqlError> {
    let Ok((type_oid, _)) = infer_type_res(base, columns) else {
        return Ok(None);
    };
    match crate::sql::eval::constructor_type_from_oid(type_oid, &|oid| {
        columns.domain_base_type(oid)
    }) {
        Some(ColType::Composite(slot @ Some(_))) => Ok(columns.visit_composite_fields(slot, visit)),
        _ => Ok(None),
    }
}

fn shape_from_columns_metadata(
    table: &str,
    columns: &dyn ColTypeResolver,
    mut visit: impl FnMut(&str, StaticTypeMeta),
) -> Option<usize> {
    let mut count = 0usize;
    while let Some((name, meta)) = columns.whole_row_field(table, count) {
        visit(name.as_str(), meta);
        count += 1;
    }
    (count != 0).then_some(count)
}

/// Star expansion exposes every row field as a projection. PostgreSQL cannot
/// resolve an unknown field projection to text as it can a bare literal;
/// explicit field casts make the expansion well typed.
pub fn check_row_field_types(base: &Expr, columns: &dyn ColTypeResolver) -> Result<(), SqlError> {
    if let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name,
        ..
    } = base
        && name.eq_ignore_ascii_case("row")
    {
        let mut unknown = false;
        record_shape_metadata(base, columns, |_, metadata| {
            unknown |= metadata.type_oid == oid::UNKNOWN;
        })?
        .ok_or_else(|| could_not_identify("*"))?;
        if unknown {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "failed to find conversion function from unknown to text"
            ));
        }
    }
    Ok(())
}

/// The type of a record's field `field` (for `(base).field`), or an error if
/// `base` is not a record whose shape is known or the field does not exist.
pub fn record_field_metadata(
    base: &Expr,
    field: &str,
    columns: &dyn ColTypeResolver,
) -> Result<StaticTypeMeta, SqlError> {
    if field == "*" {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "row expansion via \"*\" is not supported here"
        ));
    }
    // A cast to `record` keeps the row's type, whose fields it selects.
    if let Expr::Cast {
        operand, type_name, ..
    } = base
        && ColType::from_sql_name(type_name) == Some(ColType::Record)
        && infer_type_res(operand, columns).is_ok_and(|(type_oid, _)| type_oid != oid::RECORD)
    {
        return record_field_metadata(operand, field, columns);
    }
    // Outside a routine, the parameters are the ones bound to the statement;
    // a simple query has none (`SELECT ($1).a`).
    if let Expr::Param(index) = base
        && bound_parameter_context_active()
        && !bound_parameter_exists(*index)
    {
        return Err(crate::sql::error_position::at_expression(
            sql_err!(
                sqlstate::UNDEFINED_PARAMETER,
                "there is no parameter ${}",
                index
            ),
            base,
        ));
    }
    if let Expr::Param(index) = base
        && let Some(parameter) = bound_composite_parameter(*index)
        && let ColType::Composite(slot) = parameter.ctype
    {
        return columns.composite_field(slot, field).ok_or_else(|| {
            match columns.type_name_fixed(parameter.type_oid) {
                Ok(Some(name)) => sql_err!(
                    sqlstate::UNDEFINED_COLUMN,
                    "column \"{}\" not found in data type {}",
                    field,
                    name.as_str()
                ),
                Ok(None) => could_not_identify(field),
                Err(error) => error,
            }
        });
    }
    // A bare unknown literal cannot be coerced out of a ROW(...) — but only
    // selecting *that* field (star expansion checks every field elsewhere)
    // hits the failure; a typed sibling selects fine.
    if let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name,
        ..
    } = base
        && name.eq_ignore_ascii_case("row")
    {
        let mut selected = None;
        record_shape_metadata(base, columns, |name, metadata| {
            if name.eq_ignore_ascii_case(field) {
                selected = Some(metadata);
            }
        })?;
        let metadata = selected.ok_or_else(|| could_not_identify(field))?;
        if metadata.type_oid == oid::UNKNOWN {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "failed to find conversion function from unknown to text"
            ));
        }
        return Ok(metadata);
    }
    let precise = match base {
        Expr::Call { args, .. } if builtin_expand_array_call(base, columns)? => {
            if field.eq_ignore_ascii_case("x") {
                expand_array_element_metadata(args, columns)
            } else if field.eq_ignore_ascii_case("n") {
                Some(StaticTypeMeta::of(ColType::Int4))
            } else {
                None
            }
        }
        Expr::Call { name, .. } if builtin_record_srf_call(base, columns)? => {
            let mut index = 0usize;
            let mut found = None;
            while let Some((name, ctype)) = builtin_record_srf_field(name, index) {
                if name.eq_ignore_ascii_case(field) {
                    found = Some(StaticTypeMeta::of(ctype));
                    break;
                }
                index += 1;
            }
            found
        }
        Expr::Call { name, args, .. }
            if builtin_call(base, columns)?
                && matches!(
                    *name,
                    "json_populate_record"
                        | "jsonb_populate_record"
                        | "json_populate_recordset"
                        | "jsonb_populate_recordset"
                ) =>
        {
            return record_field_metadata(
                args.first().copied().ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "populate_record argument count"
                    )
                })?,
                field,
                columns,
            );
        }
        Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name,
            args,
            ..
        } if row_preserving_syntax(name)
            && let Some(typed) = first_typed_argument(args) =>
        {
            return record_field_metadata(typed, field, columns).map_err(|error| {
                if error.sqlstate != sqlstate::UNDEFINED_COLUMN {
                    return error;
                }
                // PostgreSQL names the common row type, not the argument.
                match infer_type_res(typed, columns).and_then(|(type_oid, _)| {
                    if type_oid == oid::RECORD {
                        Ok(None)
                    } else {
                        columns.type_name_fixed(type_oid)
                    }
                }) {
                    Ok(Some(type_name)) => sql_err!(
                        sqlstate::UNDEFINED_COLUMN,
                        "column \"{}\" not found in data type {}",
                        field,
                        type_name.as_str()
                    ),
                    Ok(None) => error,
                    Err(error) => error,
                }
            });
        }
        Expr::Call {
            kind,
            name,
            bound_oid,
            args,
            argument_names,
            variadic,
            ..
        } => {
            let mut argument_oids = [oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
            if args.len() > argument_oids.len() {
                None
            } else {
                for (index, argument) in args.iter().enumerate() {
                    argument_oids[index] = infer_routine_argument_oid(argument, columns)?;
                }
                let mut index = 0usize;
                let mut found = None;
                while let Some((name, meta)) = columns.routine_record_field(
                    name,
                    *kind,
                    *bound_oid,
                    argument_names,
                    *variadic,
                    &argument_oids[..args.len()],
                    index,
                ) {
                    if name.as_str().eq_ignore_ascii_case(field) {
                        found = Some(meta);
                        break;
                    }
                    index += 1;
                }
                found
            }
        }
        Expr::WholeRow(table) => columns.column_meta(Some(table), field),
        Expr::Column { qualifier, name } => match columns.resolve(*qualifier, name) {
            Ok(ColType::Composite(slot)) => {
                // A named type uses the selected catalog definition, including
                // edits made after statement-local anonymous shapes were built.
                return columns
                    .composite_field(slot, field)
                    .ok_or_else(|| could_not_identify(field));
            }
            Ok(ColType::Record) => match expr_record_handle(base, columns) {
                Some(handle) => record_shape_field_metadata(handle, field).map(|value| value.0),
                // A whole row, or a PL/pgSQL record variable holding a row,
                // names its fields as `name.field`.
                None if qualifier.is_none() => columns.column_meta(Some(name), field),
                None => None,
            },
            Ok(_) => None,
            Err(error)
                if qualifier.is_none()
                    && error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    && columns.is_whole_row(name) =>
            {
                columns.column_meta(Some(name), field)
            }
            Err(error) => return Err(error),
        },
        Expr::Field {
            base: inner,
            field: inner_field,
        } => match record_field_type(inner, inner_field, columns).ok() {
            Some(ColType::Composite(slot)) => {
                return columns
                    .composite_field(slot, field)
                    .ok_or_else(|| could_not_identify(field));
            }
            _ => expr_record_handle(base, columns)
                .and_then(|handle| record_shape_field_metadata(handle, field).map(|value| value.0)),
        },
        Expr::Param(index) => match bound_parameter_type_oid(*index).and_then(coltype_of_oid) {
            Some(ColType::Composite(slot)) => {
                return columns
                    .composite_field(slot, field)
                    .ok_or_else(|| could_not_identify(field));
            }
            _ => None,
        },
        Expr::Cast { type_name, .. } => {
            let mut found = None;
            columns.visit_named_composite_fields(type_name, &mut |name, metadata| {
                if name.eq_ignore_ascii_case(field) {
                    found = Some(metadata);
                }
            })?;
            found
        }
        _ => None,
    };
    if let Some(meta) = precise {
        return Ok(meta);
    }
    let mut found = None;
    let shape = record_shape_metadata(base, columns, |name, meta| {
        if found.is_none() && name.eq_ignore_ascii_case(field) {
            found = Some(meta);
        }
    })?;
    let base_oid = infer_type_res(base, columns).ok().map(|(oid, _)| oid);
    if shape.is_none() {
        // Not a record at all: PostgreSQL names the non-composite type.
        if let Some(oid) = base_oid
            && oid != oid::RECORD
            && let Some(name) = columns.type_name_fixed(oid)?
        {
            return Err(not_composite(field, name.as_str()));
        }
        let type_name = base_oid
            .and_then(coltype_of_oid)
            .map(|t| t.name())
            .unwrap_or("record");
        if type_name == "record" {
            return Err(could_not_identify(field));
        }
        return Err(not_composite(field, type_name));
    }
    if found.is_none()
        && !matches!(base, Expr::WholeRow(_))
        && !matches!(base, Expr::Column { qualifier: None, name } if columns.is_whole_row(name))
        && let Some(oid) = base_oid.filter(|&oid| {
            matches!(
                crate::sql::eval::constructor_type_from_oid(oid, &|oid| columns
                    .domain_base_type(oid)),
                Some(ColType::Composite(Some(_)))
            )
        })
        && let Some(name) = columns.type_name_fixed(oid)?
    {
        return Err(sql_err!(
            sqlstate::UNDEFINED_COLUMN,
            "column \"{}\" not found in data type {}",
            field,
            name.as_str()
        ));
    }
    found.ok_or_else(|| match base {
        // A whole-row reference names the missing column with its table; a
        // record-typed *column* keeps the anonymous-record wording.
        Expr::WholeRow(table) => sql_err!(
            sqlstate::UNDEFINED_COLUMN,
            "column {}.{} does not exist",
            table,
            field
        ),
        Expr::Column {
            qualifier: None,
            name: table,
        } if columns.is_whole_row(table) => {
            sql_err!(
                sqlstate::UNDEFINED_COLUMN,
                "column {}.{} does not exist",
                table,
                field
            )
        }
        _ => could_not_identify(field),
    })
}

/// `COALESCE`, `NULLIF`, `GREATEST` and `LEAST` return their arguments'
/// common type, so a row result keeps the first argument's fields and their
/// declared types: `(coalesce(NEW, OLD)).label` has the column's domain.
fn row_preserving_syntax(name: &str) -> bool {
    matches!(name, "coalesce" | "nullif" | "greatest" | "least")
}

/// The first argument that is not an untyped `NULL`, which decides the
/// common type when the others are.
fn first_typed_argument<'e, 'a>(arguments: &'e [&'e Expr<'a>]) -> Option<&'e Expr<'a>> {
    arguments
        .iter()
        .copied()
        .find(|argument| !matches!(argument, Expr::Null))
}

pub fn record_field_type(
    base: &Expr,
    field: &str,
    columns: &dyn ColTypeResolver,
) -> Result<ColType, SqlError> {
    record_field_metadata(base, field, columns).map(|meta| meta.ctype)
}

/// PostgreSQL's 42703 for a field of an anonymous record.
pub fn could_not_identify(field: &str) -> SqlError {
    sql_err!(
        sqlstate::UNDEFINED_COLUMN,
        "could not identify column \"{}\" in record data type",
        field
    )
}

/// PostgreSQL's 42809 for `(value).*`: a value of a known non-row type names
/// that type; a row whose fields pos3ql cannot list says so instead.
pub(crate) fn row_expansion_error(base: &Expr, columns: &dyn ColTypeResolver) -> SqlError {
    let scalar = |ctype: ColType| !matches!(ctype, ColType::Record | ColType::Composite(_));
    let type_oid = match base {
        Expr::Null | Expr::Str(_) => Some(oid::UNKNOWN),
        // A domain names itself; one over a row type expands elsewhere.
        Expr::Cast { type_name, .. }
            if let Some(named) = columns.named_type_oid(type_name)
                && let Some(base_type) = columns.domain_base_type(named) =>
        {
            scalar(base_type).then_some(named)
        }
        _ => infer_type_res(base, columns)
            .ok()
            .map(|(type_oid, _)| type_oid)
            .filter(|type_oid| ColType::from_oid(*type_oid).is_some_and(scalar)),
    };
    let scalar_name =
        type_oid.and_then(|type_oid| columns.type_name_fixed(type_oid).ok().flatten());
    match scalar_name {
        Some(name) => sql_err!(
            sqlstate::WRONG_OBJECT_TYPE,
            "type {} is not composite",
            name.as_str()
        ),
        None => sql_err!(
            sqlstate::WRONG_OBJECT_TYPE,
            "row expansion is not supported on this expression"
        ),
    }
}

/// PostgreSQL's 42809 for column notation on a non-composite value.
pub fn not_composite(field: &str, type_name: &str) -> SqlError {
    sql_err!(
        sqlstate::WRONG_OBJECT_TYPE,
        "column notation .{} applied to type {}, which is not a composite type",
        field,
        type_name
    )
}

/// No FROM clause: any column reference is an error.
pub struct NoCols;
impl ColTypeResolver for NoCols {
    fn is_empty_scope(&self) -> bool {
        true
    }

    fn resolve(&self, qualifier: Option<&str>, name: &str) -> Result<ColType, SqlError> {
        Err(crate::sql::eval::empty_scope_column_error(qualifier, name))
    }
}

struct NoColumnLookup;

impl<'a> ColumnLookup<'a> for NoColumnLookup {
    fn is_empty_scope(&self) -> bool {
        true
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        Err(crate::sql::eval::empty_scope_column_error(qualifier, name))
    }
}

/// A single table's columns.
pub struct DefCols<'d>(pub crate::storage::RelationDefinition<'d>);
impl ColTypeResolver for DefCols<'_> {
    fn resolve(&self, q: Option<&str>, name: &str) -> Result<ColType, SqlError> {
        if let Some(q) = q
            && !crate::sql::eval::qualifier_answers_single(self.0, q)
        {
            return Err(sql_err!(
                sqlstate::UNDEFINED_TABLE,
                "missing FROM-clause entry for table \"{}\"",
                q
            ));
        }
        match self.0.column_index(name) {
            Some(i) => Ok(self.0.columns()[i].ctype),
            None => Err(crate::sql::column_suggestion::from_relation(
                sql_err!(
                    sqlstate::UNDEFINED_COLUMN,
                    "column \"{}\" does not exist",
                    name
                ),
                q,
                name,
                self.0.name.as_str(),
                &self.0.columns()[..self.0.n_columns],
            )),
        }
    }

    fn record_column_handle(&self, _qualifier: Option<&str>, name: &str) -> Option<i32> {
        let i = self.0.column_index(name)?;
        let column = &self.0.columns()[i];
        (column.ctype == ColType::Record).then_some(column.type_mod)
    }

    fn column_meta(&self, qualifier: Option<&str>, name: &str) -> Option<StaticTypeMeta> {
        self.resolve(qualifier, name).ok()?;
        let column = self.0.columns().get(self.0.column_index(name)?)?;
        Some(StaticTypeMeta {
            ctype: column.ctype,
            type_oid: column.ctype.oid(),
            type_mod: column.type_mod,
            collation: column.collation,
        })
    }

    fn is_whole_row(&self, name: &str) -> bool {
        name == self.0.name.as_str()
    }

    fn table_columns(&self, name: &str) -> Option<&[ColumnMeta]> {
        (name == self.0.name.as_str()).then(|| self.0.columns())
    }
}

impl<'a> ColumnLookup<'a> for DefCols<'_> {
    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn crate::sql::eval::CatalogAccess>,
    ) -> Option<(crate::util::StackStr<64>, StaticTypeMeta)> {
        ColTypeResolver::is_whole_row(self, table).then_some(())?;
        crate::sql::eval::stored_row_field_metadata(self.0.columns().get(index)?, catalog)
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        self.column_meta(qualifier, name)
            .map_or(-1, |column| column.type_mod)
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        match ColTypeResolver::resolve(self, qualifier, name) {
            Err(error) if qualifier.is_none() && error.sqlstate == sqlstate::UNDEFINED_COLUMN => {
                self.whole_row_type(name).ok_or(error)
            }
            result => result,
        }
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        ColTypeResolver::is_whole_row(self, table).then_some(ColType::Record)
    }
    fn whole_row_relation(&self, table: &str) -> Option<(&str, &str)> {
        ColTypeResolver::is_whole_row(self, table)
            .then(|| (self.0.schema.as_str(), self.0.name.as_str()))
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        self.resolve(qualifier, name)?;
        Ok(Datum::Null)
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        self.resolve(qualifier, name).ok()
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> crate::sql::ast::Collation {
        self.resolve(qualifier, name)
            .ok()
            .and_then(|_| self.0.column_index(name))
            .map(|index| self.0.columns()[index].collation)
            .unwrap_or(crate::sql::ast::Collation::None)
    }
}

/// A single DML target's columns, with its optional PostgreSQL correlation name.
pub(crate) struct AliasedDefCols<'d, 'a> {
    pub definition: crate::storage::RelationDefinition<'d>,
    pub alias: Option<&'a str>,
    pub output_aliases: &'a [&'a str],
    /// Whether the relation is a foreign table, whose rows carry the remote
    /// heap address a `RETURNING` list reads as `ctid`.
    pub remote_ctid: bool,
}
impl ColTypeResolver for AliasedDefCols<'_, '_> {
    fn resolve(&self, qualifier: Option<&str>, name: &str) -> Result<ColType, SqlError> {
        if let Some(qualifier) = qualifier
            && !self.output_aliases.contains(&qualifier)
            && !crate::sql::eval::qualifier_answers_target(self.definition, self.alias, qualifier)
        {
            return Err(crate::sql::eval::unknown_target_qualifier(
                self.definition,
                self.alias,
                qualifier,
            ));
        }
        match self.definition.column_index(name) {
            Some(index) => Ok(self.definition.columns()[index].ctype),
            // The written row's `tableoid` system column, also of its `old`
            // and `new` images.
            None if name == "tableoid" => Ok(ColType::Oid),
            None if name == "ctid" && self.remote_ctid => Ok(ColType::Tid),
            None => {
                let error = match qualifier {
                    Some(qualifier) => sql_err!(
                        sqlstate::UNDEFINED_COLUMN,
                        "column {}.{} does not exist",
                        qualifier,
                        name
                    ),
                    None => sql_err!(
                        sqlstate::UNDEFINED_COLUMN,
                        "column \"{}\" does not exist",
                        name
                    ),
                };
                Err(crate::sql::column_suggestion::from_relation(
                    error,
                    qualifier,
                    name,
                    self.alias.unwrap_or(self.definition.name.as_str()),
                    &self.definition.columns()[..self.definition.n_columns],
                ))
            }
        }
    }
    fn record_column_handle(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        self.resolve(qualifier, name).ok()?;
        let index = self.definition.column_index(name)?;
        let column = &self.definition.columns()[index];
        (column.ctype == ColType::Record).then_some(column.type_mod)
    }
    fn column_meta(&self, qualifier: Option<&str>, name: &str) -> Option<StaticTypeMeta> {
        self.resolve(qualifier, name).ok()?;
        let column = self
            .definition
            .columns()
            .get(self.definition.column_index(name)?)?;
        Some(StaticTypeMeta {
            ctype: column.ctype,
            type_oid: column.ctype.oid(),
            type_mod: column.type_mod,
            collation: column.collation,
        })
    }
    fn is_whole_row(&self, name: &str) -> bool {
        self.output_aliases.contains(&name)
            || crate::sql::eval::qualifier_answers_target(self.definition, self.alias, name)
    }
    fn table_columns(&self, name: &str) -> Option<&[ColumnMeta]> {
        (self.output_aliases.contains(&name)
            || crate::sql::eval::qualifier_answers_target(self.definition, self.alias, name))
        .then(|| self.definition.columns())
    }
}

impl<'a> ColumnLookup<'a> for AliasedDefCols<'_, '_> {
    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn crate::sql::eval::CatalogAccess>,
    ) -> Option<(crate::util::StackStr<64>, StaticTypeMeta)> {
        ColTypeResolver::is_whole_row(self, table).then_some(())?;
        crate::sql::eval::stored_row_field_metadata(self.definition.columns().get(index)?, catalog)
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        self.column_meta(qualifier, name)
            .map_or(-1, |column| column.type_mod)
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        match ColTypeResolver::resolve(self, qualifier, name) {
            Err(error) if qualifier.is_none() && error.sqlstate == sqlstate::UNDEFINED_COLUMN => {
                self.whole_row_type(name).ok_or(error)
            }
            result => result,
        }
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        ColTypeResolver::is_whole_row(self, table).then_some(ColType::Record)
    }
    fn whole_row_relation(&self, table: &str) -> Option<(&str, &str)> {
        ColTypeResolver::is_whole_row(self, table).then(|| {
            (
                self.definition.schema.as_str(),
                self.definition.name.as_str(),
            )
        })
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        self.resolve(qualifier, name)?;
        Ok(Datum::Null)
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        self.resolve(qualifier, name).ok()
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> crate::sql::ast::Collation {
        self.resolve(qualifier, name)
            .ok()
            .and_then(|_| self.definition.column_index(name))
            .map(|index| self.definition.columns()[index].collation)
            .unwrap_or(crate::sql::ast::Collation::None)
    }
}

/// Whether two concrete types have a comparison operator, per PostgreSQL:
/// same type, both numeric-tower, or both in the date/time family.
/// Whether an OID names a range type (so range operators apply).
fn is_range_oid(oid: i32) -> bool {
    matches!(coltype_of_oid(oid), Some(ColType::Range(_)))
}

fn is_multirange_oid(oid: i32) -> bool {
    matches!(coltype_of_oid(oid), Some(ColType::Multirange(_)))
}

fn is_network_oid(oid: i32) -> bool {
    matches!(
        oid,
        crate::sql::types::oid::INET | crate::sql::types::oid::CIDR
    )
}

fn is_mac_oid(oid: i32) -> bool {
    matches!(
        oid,
        crate::sql::types::oid::MACADDR | crate::sql::types::oid::MACADDR8
    )
}

fn comparable(a: ColType, b: ColType) -> bool {
    use ColType::*;
    // `json` has no equality operator in PostgreSQL — two documents that differ
    // only in whitespace or key order are the same value but not the same text,
    // so it declines to say. `jsonb`, which is canonicalized, does compare.
    // PostgreSQL's array comparison operators accept every array type; an
    // element type without equality or ordering fails when they run.
    if a == b && matches!(a, ColType::Array(_)) {
        return true;
    }
    if !a.has_builtin_equality() || !b.has_builtin_equality() {
        return false;
    }
    if a == b {
        return true;
    }
    if matches!(a, ColType::Record | ColType::Composite(_))
        && matches!(b, ColType::Record | ColType::Composite(_))
    {
        return true;
    }
    let numeric = |t: ColType| matches!(t, Int2 | Int4 | Oid | Int8 | Numeric | Float8 | Float4);
    let datetime = |t: ColType| matches!(t, Date | Timestamp | Timestamptz);
    let timeofday = |t: ColType| matches!(t, Time | Timetz);
    let bit = |t: ColType| matches!(t, Bit { .. });
    // pg_node_tree compares through its implicit binary cast to text.
    let stringy = |t: ColType| matches!(t, Text | Varchar | Bpchar | Name | Char | PgNodeTree);
    let catalog_object = |t: ColType| t == ColType::Regtype || t.is_reg_object();
    let oid_integer = |t: ColType| matches!(t, Int2 | Int4 | Oid | Int8);
    (numeric(a) && numeric(b))
        || (catalog_object(a) && catalog_object(b))
        || (catalog_object(a) && oid_integer(b))
        || (oid_integer(a) && catalog_object(b))
        || (datetime(a) && datetime(b))
        || (timeofday(a) && timeofday(b))
        || (bit(a) && bit(b))
        || (stringy(a) && stringy(b))
}

/// An untyped literal compared with a type that has no comparison operators
/// (`json`, `refcursor`, `cstring`) finds no operator to adopt a type from:
/// PostgreSQL reports `json = unknown`.
/// Resolves a quantified comparison's operator (`x op ANY/ALL (array)`, or
/// against a subquery's column) from the declared types, as PostgreSQL does
/// before reading any element.
fn validate_quantified_comparison(
    operator: crate::sql::ast::BinaryOp,
    operand: &Expr<'_>,
    left_oid: i32,
    element_oid: i32,
    columns: &dyn ColTypeResolver,
) -> Result<(), SqlError> {
    // A visible user-defined operator answers for its own operand types.
    if let Some(name) = operator.operator_name()
        && columns
            .operator_result(name, left_oid, element_oid)
            .is_some()
    {
        return Ok(());
    }
    let left = coltype_of_oid(left_oid);
    let right = (element_oid != oid::UNKNOWN)
        .then(|| coltype_of_oid(element_oid))
        .flatten();
    if element_oid != oid::UNKNOWN
        && let Some(error) = untyped_comparison_undefined(
            left_oid,
            operator.operator_name().unwrap_or("?"),
            element_oid,
        )
    {
        return Err(error);
    }
    validate_declared_enum_comparison(
        operator,
        infer_routine_argument_oid(operand, columns)?,
        element_oid,
        columns,
    )?;
    if let (Some(left), Some(right)) = (left, right) {
        use crate::sql::ast::BinaryOp::{Eq, Gt, GtEq, Lt, LtEq, NotEq};
        let invalid = match operator {
            Eq | NotEq => !comparable(left, right),
            Lt | LtEq | Gt | GtEq => {
                !comparable(left, right)
                    || !left.has_builtin_ordering()
                    || !right.has_builtin_ordering()
            }
            _ => false,
        };
        if invalid {
            return Err(operator_undefined(
                left,
                operator.operator_name().unwrap_or("?"),
                right,
            ));
        }
    }
    Ok(())
}

fn untyped_comparison_undefined(left: i32, operator: &str, right: i32) -> Option<SqlError> {
    let typed = match (left, right) {
        (oid::UNKNOWN, oid::UNKNOWN) => return None,
        (oid::UNKNOWN, typed) | (typed, oid::UNKNOWN) => coltype_of_oid(typed)?,
        _ => return None,
    };
    if matches!(typed, ColType::Array(_)) || typed.has_builtin_equality() {
        return None;
    }
    let unknown = ColType::Pseudo(crate::sql::types::PseudoType::Unknown);
    Some(if left == oid::UNKNOWN {
        operator_undefined(unknown, operator, typed)
    } else {
        operator_undefined(typed, operator, unknown)
    })
}

/// [`builtin_binary_type`], naming the operand types in a missing-operator
/// error as the catalog does: a named composite array is `t[]`, not
/// `record[]`.
fn builtin_binary_type_named(
    operator: &crate::sql::ast::BinaryOp,
    lo: i32,
    ro: i32,
    columns: &dyn ColTypeResolver,
) -> Result<(i32, i16), SqlError> {
    // An unknown operand takes the type of the built-in operator PostgreSQL's
    // candidate selection chooses for it, or the choice is ambiguous.
    let (lo, ro) = match operator.operator_name() {
        Some(name) if lo == oid::UNKNOWN || ro == oid::UNKNOWN => {
            match crate::sql::catalog::builtin_operator_choice(name, Some(lo), Some(ro)) {
                crate::sql::catalog::BuiltinOperatorChoice::NotUnique => {
                    let named = |type_oid: i32| {
                        if type_oid == oid::UNKNOWN {
                            Some(crate::util::StackStr::<260>::from_str("unknown"))
                        } else {
                            builtin_type_name_fixed(type_oid)
                                .or_else(|| columns.type_name_fixed(type_oid).ok().flatten())
                        }
                    };
                    if let (Some(left), Some(right)) = (named(lo), named(ro)) {
                        return Err(sql_err!(
                            sqlstate::AMBIGUOUS_FUNCTION,
                            "operator is not unique: {} {} {}",
                            left.as_str(),
                            name,
                            right.as_str()
                        ));
                    }
                    (lo, ro)
                }
                crate::sql::catalog::BuiltinOperatorChoice::Unique(_) => {
                    match crate::sql::catalog::builtin_operator_input_oids(name, Some(lo), Some(ro))
                    {
                        Some((Some(left), Some(right))) => {
                            let concrete = |actual: i32, declared: i32| {
                                if actual == oid::UNKNOWN
                                    && !crate::sql::catalog::is_polymorphic_pseudo_type(declared)
                                    && coltype_of_oid(declared).is_some()
                                {
                                    declared
                                } else {
                                    actual
                                }
                            };
                            (concrete(lo, left), concrete(ro, right))
                        }
                        _ => (lo, ro),
                    }
                }
                crate::sql::catalog::BuiltinOperatorChoice::Missing => (lo, ro),
            }
        }
        _ => (lo, ro),
    };
    concatenation_candidate(operator, lo, ro)?;
    builtin_binary_type(operator, lo, ro).map_err(|error| {
        let user = |oid: i32| builtin_type_name_fixed(oid).is_none();
        if error.sqlstate != sqlstate::UNDEFINED_FUNCTION
            || !error
                .message
                .as_str()
                .starts_with("operator does not exist: ")
            || !(user(lo) || user(ro))
        {
            return error;
        }
        let name = |oid: i32| columns.type_name_fixed(oid).ok().flatten();
        match (name(lo), name(ro), operator.operator_name()) {
            (Some(left), Some(right), Some(symbol)) => sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "operator does not exist: {} {} {}",
                left.as_str(),
                symbol,
                right.as_str()
            ),
            _ => error,
        }
    })
}

/// Resolves `||` between two typed built-in scalars as PostgreSQL's operator
/// candidate selection does, before any row runs: `text || "char"` fits
/// `textcat` and `textanycat` equally well and is ambiguous (`42725`), and
/// `integer || integer` fits none (`42883`). Arrays have their own branch.
fn concatenation_candidate(
    operator: &crate::sql::ast::BinaryOp,
    lo: i32,
    ro: i32,
) -> Result<(), SqlError> {
    let scalar = |type_oid: i32| {
        type_oid != oid::UNKNOWN
            && builtin_type_name_fixed(type_oid).is_some()
            && !crate::sql::catalog::is_polymorphic_pseudo_type(type_oid)
            && coltype_of_oid(type_oid).is_some_and(|ctype| !matches!(ctype, ColType::Array(_)))
    };
    if !matches!(operator, crate::sql::ast::BinaryOp::Concat) || !scalar(lo) || !scalar(ro) {
        return Ok(());
    }
    let named = |type_oid| builtin_type_name_fixed(type_oid).expect("built-in type");
    match crate::sql::catalog::builtin_operator_choice("||", Some(lo), Some(ro)) {
        crate::sql::catalog::BuiltinOperatorChoice::Unique(_) => Ok(()),
        crate::sql::catalog::BuiltinOperatorChoice::NotUnique => Err(sql_err!(
            sqlstate::AMBIGUOUS_FUNCTION,
            "operator is not unique: {} || {}",
            named(lo).as_str(),
            named(ro).as_str()
        )),
        crate::sql::catalog::BuiltinOperatorChoice::Missing => Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {} || {}",
            named(lo).as_str(),
            named(ro).as_str()
        )),
    }
}

/// `error`, naming a binary operator written with `schema` that takes no
/// such operands, with the operator as it was written.
fn qualified_operator_error(error: SqlError, schema: &str, symbol: &str) -> SqlError {
    if error.sqlstate != sqlstate::UNDEFINED_FUNCTION {
        return error;
    }
    let separator = crate::stack_format!(260, " {} ", symbol);
    let Some((left, right)) = error
        .message
        .as_str()
        .strip_prefix("operator does not exist: ")
        .and_then(|signature| signature.split_once(separator.as_str()))
    else {
        return error;
    };
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator does not exist: {} {}.{} {}",
        left,
        schema,
        symbol,
        right
    )
}

fn operator_undefined(l: ColType, operator: &str, r: ColType) -> SqlError {
    use core::fmt::Write;
    let mut left = crate::util::StackStr::<64>::new();
    let mut right = crate::util::StackStr::<64>::new();
    for (ctype, output) in [(l, &mut left), (r, &mut right)] {
        match ctype {
            ColType::Array(element) => {
                let _ = write!(output, "{}[]", element.to_coltype().name());
            }
            _ => {
                let _ = output.write_str(ctype.name());
            }
        }
    }
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator does not exist: {} {} {}",
        left.as_str(),
        operator,
        right.as_str()
    )
}

fn unary_operator_undefined(operator: &str, operand: ColType) -> SqlError {
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator does not exist: {} {}",
        operator,
        operand.name()
    )
}

pub fn infer_type_pub(expression: &Expr, def: Option<&TableDef>) -> Result<(i32, i16), SqlError> {
    match def {
        Some(d) => infer_type_res(
            expression,
            &DefCols(crate::storage::RelationDefinition::from_definition(d)),
        ),
        None => infer_type_res(expression, &NoCols),
    }
}

pub(crate) fn infer_type_catalog(
    expression: &Expr,
    definition: Option<&TableDef>,
    storage: &crate::storage::Storage,
    txid: u32,
    arena: &crate::mem::arena::Arena,
) -> Result<(i32, i16), SqlError> {
    infer_type_res(
        expression,
        &CatalogCols {
            remote_ctid: false,
            definition: definition.map(crate::storage::RelationDefinition::from_definition),
            alias: None,
            output_aliases: &[],
            storage,
            txid,
            arena,
        },
    )
}

/// Visits contextual ARRAY conversions in evaluation order without computing
/// any value. Runtime planning and expression admission share these types.
pub(crate) fn visit_array_constructor_conversions(
    expression: &Expr<'_>,
    target: ArrElem,
    columns: &dyn ColTypeResolver,
    visit: &mut dyn FnMut(i32, i32) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let Expr::Array(items) = expression else {
        return Ok(());
    };
    let plan = crate::sql::eval::array_constructor_type(
        items,
        Some(target),
        &|item| infer_routine_argument_oid(item, columns),
        &|oid| columns.domain_base_type(oid),
    )?;
    let target_oid = if plan.multidimensional {
        target.array_oid()
    } else {
        target.element_oid()
    };
    for item in *items {
        if matches!(item, Expr::Array(_)) {
            visit_array_constructor_conversions(item, target, columns, visit)?;
        } else {
            if let Expr::Str(text) = item
                && matches!(target.to_coltype(), ColType::Enum(_))
            {
                columns
                    .validate_enum_input_literal(text, target_oid)
                    .map_err(|error| crate::sql::error_position::at_subject(error, text))?;
            }
            if let Expr::Str(text) = item {
                columns
                    .validate_literal_input(text, target_oid)
                    .map_err(|error| crate::sql::error_position::at_subject(error, text))?;
            }
            visit(infer_routine_argument_oid(item, columns)?, target_oid)?;
        }
    }
    Ok(())
}

/// Retain a call argument's declared identity through static type validation.
pub(crate) fn infer_routine_argument_oid(
    expression: &Expr,
    columns: &dyn ColTypeResolver,
) -> Result<i32, SqlError> {
    if matches!(
        expression,
        Expr::RoutineParam {
            source: crate::sql::ast::ParameterSource::PlpgsqlCursor(_),
            ..
        }
    ) {
        return infer_type_res(expression, columns).map(|result| result.0);
    }
    match expression {
        Expr::Collate { operand, .. } => infer_routine_argument_oid(operand, columns),
        Expr::Column { qualifier, name }
        | Expr::RoutineParam {
            qualifier, name, ..
        } => match columns.column_meta(*qualifier, name) {
            Some(meta) => Ok(meta.type_oid),
            None => Ok(infer_type_res(expression, columns)?.0),
        },
        Expr::SchemaColumn {
            schema,
            table,
            name,
        } => {
            let mut composed = crate::util::StackStr::<130>::new();
            let _ = core::fmt::Write::write_fmt(&mut composed, format_args!("{schema}.{table}"));
            match columns.column_meta(Some(composed.as_str()), name) {
                Some(meta) => Ok(meta.type_oid),
                None => Ok(infer_type_res(expression, columns)?.0),
            }
        }
        _ => Ok(infer_type_res(expression, columns)?.0),
    }
}

/// The result contract of a call to a user-defined function or aggregate.
/// A stored query binds the call to its OID; otherwise the call's name and
/// argument types select it.
pub(crate) fn user_routine_call_result(
    storage: &crate::storage::Storage,
    txid: u32,
    name: &str,
    bound_oid: Option<i32>,
    argument_names: &[Option<&str>],
    arguments: &[i32],
    variadic: bool,
) -> Option<crate::storage::RoutineResult> {
    let routine = if let Some(oid) = bound_oid {
        storage.function_for_captured_call(oid, argument_names, arguments, variadic, txid)
    } else if argument_names.is_empty() {
        storage.function_for_call_syntax_oids(name, arguments, variadic, txid)
    } else {
        storage.function_for_named_call_oids(name, argument_names, arguments, variadic, txid)
    };
    routine
        .and_then(|routine| routine.function_result_contract())
        .or_else(|| {
            // PostgreSQL resolves a call to a trigger function, typed
            // `trigger` or `event_trigger`; running it fails.
            if bound_oid.is_none() && arguments.is_empty() && argument_names.is_empty() {
                for (kind, pseudo) in [
                    (
                        crate::storage::RoutineCallKind::Trigger,
                        crate::sql::types::PseudoType::Trigger,
                    ),
                    (
                        crate::storage::RoutineCallKind::EventTrigger,
                        crate::sql::types::PseudoType::EventTrigger,
                    ),
                ] {
                    // Selection ranks every non-procedure routine; only a
                    // routine of the probed kind has this pseudo-type result.
                    if let crate::storage::RoutineCallSelection::Stored(slot) =
                        storage.select_routine_call(name, &[], &[], false, txid, kind)
                        && kind.accepts(storage.routine_for(slot, txid).kind)
                    {
                        return Some(crate::storage::RoutineResult {
                            ctype: ColType::Pseudo(pseudo),
                            user_type: None,
                        });
                    }
                }
            }
            // A stored query binds an aggregate call to its OID.
            if let Some(oid) = bound_oid {
                // Its declared result is exact unless polymorphic.
                let slot = storage.routine_slot_by_oid(oid, txid)?;
                let crate::storage::RoutineKind::Aggregate(declared) =
                    storage.routine_for(slot, txid).kind
                else {
                    return None;
                };
                if declared.result_type.polymorphic_type().is_none() {
                    return Some(declared.result_type);
                }
                let routine = storage.routine_for_bound_call(slot, arguments, txid)?;
                let crate::storage::RoutineKind::Aggregate(aggregate) = routine.kind else {
                    return None;
                };
                return Some(aggregate.result_type);
            }
            storage
                .aggregate_for_call_oids(name, arguments, txid)
                .map(|(_, _, aggregate)| aggregate.result_type)
        })
}

/// The operand types of an operator call when each is a built-in type, so
/// the built-in operators decide whether one accepts them.
fn builtin_operand_oids(
    args: &[&Expr],
    columns: &dyn ColTypeResolver,
) -> Result<Option<[i32; 2]>, SqlError> {
    let mut operands = [oid::UNKNOWN; 2];
    for (operand, argument) in operands.iter_mut().zip(args) {
        *operand = infer_routine_argument_oid(argument, columns)?;
        if ColType::from_oid(*operand).is_none() && *operand != oid::UNKNOWN {
            return Ok(None);
        }
    }
    Ok(Some(operands))
}

pub(crate) fn routine_result_metadata(
    expression: &Expr,
    columns: &dyn ColTypeResolver,
) -> Option<StaticTypeMeta> {
    let Expr::Call {
        kind,
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        order_by,
        ..
    } = expression
    else {
        return None;
    };
    if *kind == crate::sql::ast::CallKind::SqlSyntax
        && crate::sql::ast::catalog_operator_call(name).is_none()
    {
        return None;
    }
    let mut argument_type_oids = [oid::UNKNOWN; MAX_ROUTINE_ARGUMENTS];
    if args.len() > argument_type_oids.len() {
        return None;
    }
    for (index, argument) in args.iter().enumerate() {
        argument_type_oids[index] = infer_routine_argument_oid(argument, columns).ok()?;
    }
    if let Some(result) = columns.routine_result(
        name,
        *kind,
        *bound_oid,
        argument_names,
        *variadic,
        &argument_type_oids[..args.len()],
    ) {
        return Some(result);
    }
    if args.len() + order_by.len() > argument_type_oids.len() {
        return None;
    }
    for (index, ordering) in order_by.iter().enumerate() {
        argument_type_oids[args.len() + index] =
            infer_routine_argument_oid(ordering.expression, columns).ok()?;
    }
    columns.routine_result(
        name,
        *kind,
        *bound_oid,
        argument_names,
        *variadic,
        &argument_type_oids[..args.len() + order_by.len()],
    )
}

fn validate_declared_enum_comparison(
    operator: crate::sql::ast::BinaryOp,
    left_oid: i32,
    right_oid: i32,
    columns: &dyn ColTypeResolver,
) -> Result<Option<StaticTypeMeta>, SqlError> {
    if [left_oid, right_oid]
        .iter()
        .any(|oid| matches!(columns.domain_base_type(*oid), Some(ColType::Enum(_))))
    {
        if let Some(result) = operator
            .operator_name()
            .and_then(|name| columns.operator_result(name, left_oid, right_oid))
        {
            return Ok(Some(result));
        }
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist for enum domain arguments: {}",
            operator.operator_name().unwrap_or("?")
        ));
    }
    Ok(None)
}

pub(crate) fn numeric_log_type(left: i32, right: i32) -> Result<ColType, SqlError> {
    let numeric = |oid| {
        matches!(
            oid,
            oid::UNKNOWN | oid::INT2 | oid::INT4 | oid::INT8 | oid::NUMERIC
        )
    };
    if numeric(left) && numeric(right) {
        return Ok(ColType::Numeric);
    }
    Err(sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "function log({}, {}) does not exist",
        coltype_of_oid(left).map_or("unknown", ColType::name),
        coltype_of_oid(right).map_or("unknown", ColType::name)
    ))
}

pub(crate) fn builtin_binary_type(
    operator: &crate::sql::ast::BinaryOp,
    lo: i32,
    ro: i32,
) -> Result<(i32, i16), SqlError> {
    use crate::sql::ast::BinaryOp::*;
    let of = |t: ColType| (t.oid(), t.typlen());
    let is_bit = |o: i32| matches!(o, oid::BIT | oid::VARBIT);
    Ok(match operator {
        Eq | NotEq | Lt | LtEq | Gt | GtEq => {
            if let Some(error) =
                untyped_comparison_undefined(lo, operator.operator_name().unwrap_or("?"), ro)
            {
                return Err(error);
            }
            // Unknown coerces; two concrete types must be comparable.
            if lo != oid::UNKNOWN
                && ro != oid::UNKNOWN
                && let (Some(a), Some(b)) = (coltype_of_oid(lo), coltype_of_oid(ro))
                && (!comparable(a, b)
                    || (a == ColType::Cid && b == ColType::Cid && *operator != Eq))
            {
                let sym = match operator {
                    Eq => "=",
                    NotEq => "<>",
                    Lt => "<",
                    LtEq => "<=",
                    Gt => ">",
                    _ => ">=",
                };
                return Err(operator_undefined(a, sym, b));
            }
            of(ColType::Bool)
        }
        PatternLt | PatternLtEq | PatternGt | PatternGtEq | StartsWith => {
            let text_like = |oid| matches!(oid, oid::UNKNOWN | oid::TEXT | oid::VARCHAR);
            if !text_like(lo) || !text_like(ro) {
                let left = coltype_of_oid(lo).unwrap_or(ColType::Text);
                let right = coltype_of_oid(ro).unwrap_or(ColType::Text);
                return Err(operator_undefined(
                    left,
                    operator.operator_name().unwrap(),
                    right,
                ));
            }
            of(ColType::Bool)
        }
        And | Or | Like | ILike | RegexMatch | RegexIMatch | NotLike | NotILike | RegexNotMatch
        | RegexNotIMatch => of(ColType::Bool),
        TextSearchMatch | TextSearchMatchAlias => of(ColType::Bool),
        TextSearchPhrase => of(ColType::TsQuery),
        Overlaps if lo == oid::TSQUERY || ro == oid::TSQUERY => of(ColType::TsQuery),
        Contains | ContainedBy | Overlaps | NotRightOf | NotLeftOf | Adjacent => of(ColType::Bool),
        Same | Below | Above | NotAbove | NotBelow | BelowPoint | AbovePoint => of(ColType::Bool),
        // Network containment predicates.
        NetContainedEq | NetContainsEq => of(ColType::Bool),
        Shl | Shr if is_network_oid(lo) || is_network_oid(ro) => of(ColType::Bool),
        // `inet & inet` / `inet | inet` return inet.
        BitAnd | BitOr if is_network_oid(lo) || is_network_oid(ro) => (oid::INET, -1),
        // MAC bitwise operators preserve their concrete width.
        BitAnd | BitOr if is_mac_oid(lo) || is_mac_oid(ro) => {
            if lo != ro {
                let left = coltype_of_oid(lo).unwrap_or(ColType::Text);
                let right = coltype_of_oid(ro).unwrap_or(ColType::Text);
                return Err(operator_undefined(
                    left,
                    operator.operator_name().unwrap(),
                    right,
                ));
            }
            (lo, coltype_of_oid(lo).map_or(-1, ColType::typlen))
        }
        // `inet - inet` is int8; `inet ± integer` is inet.
        Sub if is_network_oid(lo) && is_network_oid(ro) => of(ColType::Int8),
        Add | Sub if is_network_oid(lo) || is_network_oid(ro) => (oid::INET, -1),
        // Multirange set operators (`+`/`-`/`*`) return a multirange of
        // the same subtype.
        Add | Sub | Mul if is_multirange_oid(lo) || is_multirange_oid(ro) => {
            (if is_multirange_oid(lo) { lo } else { ro }, -1)
        }
        // Range set operators (`+`/`-`/`*` on ranges) return a range of
        // the same type; shifts on ranges (`<<`/`>>`) return boolean.
        Add | Sub | Mul if is_range_oid(lo) || is_range_oid(ro) => {
            (if is_range_oid(lo) { lo } else { ro }, -1)
        }
        Shl | Shr if is_range_oid(lo) || is_range_oid(ro) => of(ColType::Bool),
        // `jsonb - key/keys/index` deletes and returns jsonb.
        Sub if lo == oid::JSONB => (oid::JSONB, -1),
        Concat
            if [lo, ro]
                .iter()
                .any(|oid| matches!(coltype_of_oid(*oid), Some(ColType::Array(_)))) =>
        {
            let left = coltype_of_oid(lo);
            let right = coltype_of_oid(ro);
            let (array, other) = match (left, right) {
                (Some(ColType::Array(element)), other) => (element, other),
                (other, Some(ColType::Array(element))) => (element, other),
                _ => unreachable!("one operand is an array"),
            };
            let element = match other {
                None => Ok(array),
                Some(ColType::Array(element)) => {
                    crate::sql::types::common_array_element(array, element)
                }
                Some(scalar) => crate::sql::types::ArrElem::from_coltype(scalar)
                    .ok_or(crate::sql::types::CommonTypeError::Conversion {
                        from: scalar,
                        to: array.to_coltype(),
                    })
                    .and_then(|element| crate::sql::types::common_array_element(array, element)),
            };
            of(ColType::Array(element.map_err(|_| {
                operator_undefined(
                    left.unwrap_or(ColType::Text),
                    "||",
                    right.unwrap_or(ColType::Text),
                )
            })?))
        }
        // `^` stays numeric when an operand is numeric (and none is a
        // float); otherwise it is double precision.
        Pow => {
            if (lo == oid::NUMERIC || ro == oid::NUMERIC)
                && lo != oid::FLOAT8
                && ro != oid::FLOAT8
                && lo != oid::FLOAT4
                && ro != oid::FLOAT4
            {
                of(ColType::Numeric)
            } else {
                of(ColType::Float8)
            }
        }
        // Bit-string concatenation yields varbit; otherwise text.
        Concat => {
            if lo == oid::TSQUERY || ro == oid::TSQUERY {
                of(ColType::TsQuery)
            } else if lo == oid::TSVECTOR || ro == oid::TSVECTOR {
                of(ColType::TsVector)
            } else if lo == oid::JSONB || ro == oid::JSONB {
                (oid::JSONB, -1)
            } else if is_bit(lo) || is_bit(ro) {
                (oid::VARBIT, -1)
            } else if lo == oid::BYTEA && ro == oid::BYTEA {
                (oid::BYTEA, -1)
            } else {
                (oid::TEXT, -1)
            }
        }
        // `json -> k` keeps the json/jsonb type; `->>` yields text.
        JsonGet | JsonPath => (
            if lo == oid::JSONB {
                oid::JSONB
            } else {
                oid::JSON
            },
            -1,
        ),
        JsonGetText | JsonPathText => (oid::TEXT, -1),
        JsonDeletePath => (oid::JSONB, -1),
        JsonExists | JsonExistsAny | JsonExistsAll | JsonPathExists => of(ColType::Bool),
        // On bit strings the bitwise/shift operators return a bit
        // string; on integers they keep the wider integer width.
        BitAnd | BitOr | BitXor | Shl | Shr => {
            if is_bit(lo) || is_bit(ro) {
                (
                    if lo == oid::VARBIT || ro == oid::VARBIT {
                        oid::VARBIT
                    } else {
                        oid::BIT
                    },
                    -1,
                )
            } else if matches!(operator, Shl | Shr) {
                // A shift keeps its left operand's type.
                match lo {
                    oid::INT2 => of(ColType::Int2),
                    oid::INT8 => of(ColType::Int8),
                    _ => of(ColType::Int4),
                }
            } else if lo == oid::INT8 || ro == oid::INT8 {
                of(ColType::Int8)
            } else if lo == oid::INT2 && ro == oid::INT2 {
                of(ColType::Int2)
            } else {
                of(ColType::Int4)
            }
        }
        Add | Sub | Mul | Div | Mod => {
            // An untyped operand takes the other operand's type, except that
            // `+` beside a timestamp or time can only add an interval.
            let resolve = |unknown: i32, known: i32| {
                if unknown != oid::UNKNOWN || known == oid::UNKNOWN {
                    unknown
                } else if *operator == Add
                    && matches!(known, oid::TIMESTAMP | oid::TIMESTAMPTZ | oid::TIME)
                {
                    oid::INTERVAL
                } else {
                    known
                }
            };
            if *operator == Add {
                for (left, unknown, known) in [(true, lo, ro), (false, ro, lo)] {
                    let name = match known {
                        oid::DATE => "date",
                        oid::TIMETZ => "time with time zone",
                        _ => continue,
                    };
                    if unknown == oid::UNKNOWN {
                        return Err(sql_err!(
                            sqlstate::AMBIGUOUS_FUNCTION,
                            "operator is not unique: {}",
                            if left {
                                crate::stack_format!(64, "unknown + {}", name)
                            } else {
                                crate::stack_format!(64, "{} + unknown", name)
                            }
                        ));
                    }
                }
            }
            let (lo, ro) = (resolve(lo, ro), resolve(ro, lo));
            if matches!(operator, Add | Sub) && lo == oid::ACLITEM_ARRAY && ro == oid::ACLITEM {
                return Ok((oid::ACLITEM_ARRAY, -1));
            }
            let numeric = |o: i32| {
                matches!(
                    o,
                    oid::INT2 | oid::INT4 | oid::INT8 | oid::NUMERIC | oid::FLOAT4 | oid::FLOAT8
                )
            };
            let int_like = |o: i32| matches!(o, oid::INT2 | oid::INT4 | oid::INT8 | oid::UNKNOWN);
            let lsn_offset = |o: i32| matches!(o, oid::INT2 | oid::INT4 | oid::INT8 | oid::NUMERIC);
            if matches!(operator, Sub) && lo == oid::PG_LSN && ro == oid::PG_LSN {
                return Ok(of(ColType::Numeric));
            }
            if matches!(operator, Add | Sub) && lo == oid::PG_LSN && lsn_offset(ro)
                || matches!(operator, Add) && lsn_offset(lo) && ro == oid::PG_LSN
            {
                return Ok(of(ColType::PgLsn));
            }
            if lo == oid::MONEY || ro == oid::MONEY {
                let result = match (operator, lo, ro) {
                    (Add | Sub, oid::MONEY, oid::MONEY) => Some(ColType::Money),
                    (Div, oid::MONEY, oid::MONEY) => Some(ColType::Float8),
                    (Mul | Div, oid::MONEY, oid::INT2 | oid::INT4 | oid::INT8)
                    | (Mul | Div, oid::MONEY, oid::FLOAT4 | oid::FLOAT8)
                    | (Mul, oid::INT2 | oid::INT4 | oid::INT8, oid::MONEY)
                    | (Mul, oid::FLOAT4 | oid::FLOAT8, oid::MONEY) => Some(ColType::Money),
                    _ => None,
                };
                return result.map(of).ok_or_else(|| {
                    operator_undefined(
                        coltype_of_oid(lo).unwrap_or(ColType::Money),
                        match operator {
                            Add => "+",
                            Sub => "-",
                            Mul => "*",
                            Div => "/",
                            _ => "%",
                        },
                        coltype_of_oid(ro).unwrap_or(ColType::Money),
                    )
                });
            }
            // Date arithmetic: date - date -> int4; date +/- int -> date;
            // int + date -> date.
            if lo == oid::DATE && ro == oid::DATE && matches!(operator, Sub) {
                return Ok(of(ColType::Int4));
            }
            // timestamp - timestamp -> interval.
            if matches!(operator, Sub)
                && (lo == oid::TIMESTAMP && ro == oid::TIMESTAMP
                    || lo == oid::TIMESTAMPTZ && ro == oid::TIMESTAMPTZ)
            {
                return Ok(of(ColType::Interval));
            }
            if lo == oid::DATE && matches!(operator, Add | Sub) && int_like(ro) {
                return Ok(of(ColType::Date));
            }
            if ro == oid::DATE && matches!(operator, Add) && int_like(lo) {
                return Ok(of(ColType::Date));
            }
            if matches!(operator, Sub) && lo == oid::TIME && ro == oid::TIME {
                return Ok(of(ColType::Interval));
            }
            if matches!(operator, Add)
                && ((lo == oid::DATE && ro == oid::TIME) || (lo == oid::TIME && ro == oid::DATE))
            {
                return Ok(of(ColType::Timestamp));
            }
            if matches!(operator, Add)
                && ((lo == oid::DATE && ro == oid::TIMETZ)
                    || (lo == oid::TIMETZ && ro == oid::DATE))
            {
                return Ok(of(ColType::Timestamptz));
            }
            // Interval arithmetic: date/timestamp ± interval -> the
            // timestamp type; interval ± interval -> interval.
            let is_dt = |o: i32| matches!(o, oid::DATE | oid::TIMESTAMP | oid::TIMESTAMPTZ);
            if matches!(operator, Add | Sub) {
                if lo == oid::INTERVAL && ro == oid::INTERVAL {
                    return Ok(of(ColType::Interval));
                }
                if is_dt(lo) && ro == oid::INTERVAL {
                    return Ok(of(if lo == oid::TIMESTAMPTZ {
                        ColType::Timestamptz
                    } else {
                        ColType::Timestamp
                    }));
                }
                if matches!(operator, Add) && lo == oid::INTERVAL && is_dt(ro) {
                    return Ok(of(if ro == oid::TIMESTAMPTZ {
                        ColType::Timestamptz
                    } else {
                        ColType::Timestamp
                    }));
                }
                // A time of day keeps its own type, and its zone; the
                // result wraps within the day.
                let time_of_day = |o: i32| matches!(o, oid::TIME | oid::TIMETZ);
                if time_of_day(lo) && ro == oid::INTERVAL {
                    return Ok(of(if lo == oid::TIMETZ {
                        ColType::Timetz
                    } else {
                        ColType::Time
                    }));
                }
                if matches!(operator, Add) && lo == oid::INTERVAL && time_of_day(ro) {
                    return Ok(of(if ro == oid::TIMETZ {
                        ColType::Timetz
                    } else {
                        ColType::Time
                    }));
                }
            }
            // interval * number / number * interval / interval / number.
            if (matches!(operator, Mul) && lo == oid::INTERVAL && numeric(ro))
                || (matches!(operator, Mul) && numeric(lo) && ro == oid::INTERVAL)
                || (matches!(operator, Div) && lo == oid::INTERVAL && numeric(ro))
            {
                return Ok(of(ColType::Interval));
            }
            let l_ok = lo == oid::UNKNOWN || numeric(lo);
            let r_ok = ro == oid::UNKNOWN || numeric(ro);
            // PostgreSQL defines no modulo for the floating types, so
            // `real % …` and `float8 % …` are undefined even between two
            // otherwise-numeric operands.
            let is_float = |o: i32| matches!(o, oid::FLOAT4 | oid::FLOAT8);
            let mod_on_float = matches!(operator, Mod) && (is_float(lo) || is_float(ro));
            if (!l_ok || !r_ok || mod_on_float)
                && let (Some(a), Some(b)) = (coltype_of_oid(lo), coltype_of_oid(ro))
            {
                let sym = match operator {
                    Add => "+",
                    Sub => "-",
                    Mul => "*",
                    Div => "/",
                    _ => "%",
                };
                return Err(operator_undefined(a, sym, b));
            }
            // Promotion: float8 > real > numeric > int8 > int4; unknown
            // is absorbed by the concrete side. real op real stays real;
            // real mixed with int/numeric widens to double precision.
            if lo == oid::FLOAT8 || ro == oid::FLOAT8 {
                of(ColType::Float8)
            } else if lo == oid::FLOAT4 && ro == oid::FLOAT4 {
                of(ColType::Float4)
            } else if lo == oid::FLOAT4 || ro == oid::FLOAT4 {
                of(ColType::Float8)
            } else if lo == oid::NUMERIC || ro == oid::NUMERIC {
                of(ColType::Numeric)
            } else if lo == oid::INT8 || ro == oid::INT8 {
                of(ColType::Int8)
            } else if lo == oid::UNKNOWN && ro == oid::UNKNOWN {
                of(ColType::Numeric)
            } else if lo == oid::UNKNOWN {
                (ro, coltype_of_oid(ro).map(|t| t.typlen()).unwrap_or(-1))
            } else if ro == oid::UNKNOWN {
                (lo, coltype_of_oid(lo).map(|t| t.typlen()).unwrap_or(-1))
            } else if lo == oid::INT2 && ro == oid::INT2 {
                // smallint op smallint stays smallint.
                of(ColType::Int2)
            } else {
                of(ColType::Int4)
            }
        }
    })
}

/// PostgreSQL's `transformContainerSubscripts` error for a container whose
/// type has no subscripting handler, positioned at the container.
fn not_subscriptable(container: &Expr, type_oid: i32, columns: &dyn ColTypeResolver) -> SqlError {
    let error = match columns.type_name_fixed(type_oid) {
        Ok(name) => sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "cannot subscript type {} because it does not support subscripting",
            name.as_ref().map_or_else(
                || coltype_of_oid(type_oid).map_or("unknown", ColType::name),
                |name| name.as_str()
            )
        ),
        Err(error) => error,
    };
    crate::sql::error_position::at_expression(error, container)
}

/// The type of a subscript list holding a slice: the container's own type.
/// Only variable-length arrays have slices.
fn sliced_container_type(
    subscripted: &Expr,
    columns: &dyn ColTypeResolver,
) -> Result<(i32, i16), SqlError> {
    let mut container = subscripted;
    let mut first_slice = None;
    while let Expr::Subscript { base, .. } | Expr::Slice { base, .. } = container {
        if let Expr::Slice { lower, upper, .. } = container {
            first_slice = Some(upper.or(*lower));
        }
        container = base;
    }
    let (type_oid, length) = infer_type_res(container, columns)?;
    let domain_base = columns.domain_base_type(type_oid);
    let base_oid = domain_base.map_or(type_oid, ColType::oid);
    match coltype_of_oid(type_oid).or(domain_base) {
        Some(ColType::Array(_) | ColType::Int2Vector | ColType::OidVector) | None => {
            Ok((type_oid, length))
        }
        Some(ColType::Jsonb) => {
            let error = sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "jsonb subscript does not support slices"
            );
            Err(match first_slice.flatten() {
                Some(bound) => crate::sql::error_position::at_expression(error, bound),
                None => error,
            })
        }
        Some(
            ColType::Name
            | ColType::Geometry(
                crate::sql::types::GeometryKind::Point
                | crate::sql::types::GeometryKind::Line
                | crate::sql::types::GeometryKind::Box
                | crate::sql::types::GeometryKind::Lseg,
            ),
        ) => Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "slices of fixed-length arrays not implemented"
        )),
        Some(_) => Err(not_subscriptable(container, base_oid, columns)),
    }
}

/// The result type of `COALESCE`, `GREATEST` or `LEAST`: PostgreSQL's
/// common type of all arguments, an error positioned at the argument that
/// has none.
fn common_argument_result(
    name: &str,
    args: &[&Expr],
    columns: &dyn ColTypeResolver,
) -> Result<(i32, i16), SqlError> {
    const MAX_ARGUMENTS: usize = 1024;
    let context = match name {
        "coalesce" => "COALESCE",
        "greatest" => "GREATEST",
        _ => "LEAST",
    };
    if args.len() > MAX_ARGUMENTS {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "{} has more than {} arguments",
            context,
            MAX_ARGUMENTS
        ));
    }
    let mut inputs = [oid::UNKNOWN; MAX_ARGUMENTS];
    for (input, argument) in inputs.iter_mut().zip(args) {
        *input = infer_routine_argument_oid(argument, columns)?;
    }
    let type_name = |type_oid| {
        columns
            .type_name_fixed(type_oid)
            .ok()
            .flatten()
            .unwrap_or_else(|| crate::util::StackStr::from_str("???"))
    };
    match columns.select_common_type(&inputs[..args.len()]) {
        Ok(common) => {
            let typlen = coltype_of_oid(common)
                .or_else(|| columns.domain_base_type(common))
                .map_or(-1, ColType::typlen);
            Ok((common, typlen))
        }
        Err(crate::storage::CommonTypeFailure::Category {
            selected,
            input,
            index,
        }) => Err(crate::sql::error_position::at_expression(
            sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "{} types {} and {} cannot be matched",
                context,
                type_name(selected).as_str(),
                type_name(input).as_str()
            ),
            args[index],
        )),
        Err(crate::storage::CommonTypeFailure::Conversion {
            input,
            selected,
            index,
        }) => Err(crate::sql::error_position::at_expression(
            sql_err!(
                sqlstate::CANNOT_COERCE,
                "{} could not convert type {} to {}",
                context,
                type_name(input).as_str(),
                type_name(selected).as_str()
            ),
            args[index],
        )),
    }
}

pub fn infer_type_res(
    expression: &Expr,
    columns: &dyn ColTypeResolver,
) -> Result<(i32, i16), SqlError> {
    infer_type_unpositioned(expression, columns).map_err(|error| {
        crate::sql::error_position::type_miss_within(
            crate::sql::error_position::expression_error(error, expression),
            expression,
        )
    })
}

fn infer_type_unpositioned(
    expression: &Expr,
    columns: &dyn ColTypeResolver,
) -> Result<(i32, i16), SqlError> {
    if let Expr::OuterAggregate { call, .. } = expression {
        return infer_type_unpositioned(call, columns);
    }
    let of = |t: ColType| (t.oid(), t.typlen());
    let selected = selected_call(expression, columns)?;
    if let Some(selection) = selected
        && let Expr::Call {
            args,
            argument_names,
            variadic,
            ..
        } = expression
    {
        columns.validate_call_literal_inputs(selection, args, argument_names, *variadic)?;
    }
    if let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name,
        args,
        ..
    } = expression
        && let Some((Some("pg_catalog"), symbol)) = crate::sql::ast::catalog_operator_call(name)
        && let [left, right] = *args
        && let Some(operator) = crate::sql::ast::BinaryOp::from_operator_name(symbol)
    {
        return builtin_binary_type_named(
            &operator,
            infer_type_res(left, columns)?.0,
            infer_type_res(right, columns)?.0,
            columns,
        )
        .map_err(|error| qualified_operator_error(error, "pg_catalog", symbol));
    }
    // A built-in prefix operator's result needs no catalog.
    if let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name,
        args: [operand],
        ..
    } = expression
        && let Some((schema, symbol)) = crate::sql::ast::catalog_operator_call(name)
        && let Some(ctype) = crate::sql::query::builtin_operator_call_result(
            schema,
            symbol,
            &[infer_type_res(operand, columns)?.0],
        )
    {
        return Ok((ctype.oid(), ctype.typlen()));
    }
    if let Some(result) = routine_result_metadata(expression, columns) {
        return Ok((result.type_oid, result.ctype.typlen()));
    }
    // An operator symbol no built-in operator has and no user-defined one
    // takes these operand types fails while the expression is analysed. A
    // schema the operator is qualified with is looked up first, and only
    // `pg_catalog` holds built-in operators.
    if let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name,
        args,
        ..
    } = expression
        && let Some((schema, symbol)) = crate::sql::ast::catalog_operator_call(name)
        && (1..=2).contains(&args.len())
    {
        let builtin_schema = schema.is_none_or(|schema| schema == "pg_catalog");
        if !builtin_schema
            && let Some(schema) = schema
            && columns.schema_exists(schema) == Some(false)
        {
            return Err(crate::sql::catalog::missing_namespace(schema));
        }
        let checked =
            builtin_schema || schema.is_some_and(|schema| columns.schema_exists(schema).is_some());
        if checked
            && let Some(operands) = builtin_operand_oids(args, columns)?
            && !(builtin_schema
                && crate::sql::catalog::builtin_operator_accepts(symbol, &operands[..args.len()]))
        {
            let mut names = [None, None];
            for (name, oid) in names.iter_mut().zip(&operands[..args.len()]) {
                *name = columns.type_name_fixed(*oid)?;
            }
            let written = crate::sql::eval::written_operator(schema, symbol);
            let symbol = written.as_str();
            return Err(match (args.len(), names) {
                (2, [Some(left), Some(right)]) => sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: {} {} {}",
                    left.as_str(),
                    symbol,
                    right.as_str()
                ),
                (1, [Some(operand), _]) => sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: {} {}",
                    symbol,
                    operand.as_str()
                ),
                _ => sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: {}",
                    symbol
                ),
            });
        }
    }
    if matches!(
        selected,
        Some(crate::storage::RoutineCallSelection::Stored(_))
    ) {
        return Err(sql_err!(
            sqlstate::UNDEFINED_OBJECT,
            "selected routine result type is unavailable"
        ));
    }
    if let Expr::Call {
        name,
        args,
        argument_names,
        ..
    } = expression
        && name.rsplit('.').next() == Some("_pg_expandarray")
        && crate::sql::query::builtin_set_routine_name(name).is_none()
    {
        let mut arguments = [oid::UNKNOWN; MAX_ROUTINE_ARGUMENTS];
        if args.len() > arguments.len() {
            return Err(sql_err!(
                sqlstate::TOO_MANY_ARGUMENTS,
                "function has too many arguments"
            ));
        }
        for (output, argument) in arguments.iter_mut().zip(*args) {
            *output = infer_routine_argument_oid(argument, columns)?;
        }
        return Err(function_lookup_error(
            name,
            &arguments[..args.len()],
            argument_names,
            FunctionLookupFailure::Missing,
            columns,
        ));
    }
    // Resolve stored targets with their original qualification first. The
    // remaining builtin descriptions use the runtime dispatcher's spelling.
    let mut builtin = *expression;
    if let Expr::Call { name, .. } = &mut builtin {
        let written = *name;
        *name = crate::sql::query::builtin_set_routine_name(written)
            .unwrap_or_else(|| written.strip_prefix("pg_catalog.").unwrap_or(written));
    }
    let expression = &builtin;
    if let Expr::Call {
        name, args, star, ..
    } = expression
        && let Some(result) = crate::sql::eval::funcs::hashing::describe(name, args, *star, columns)
    {
        return result;
    }
    if let Expr::Call {
        name,
        args,
        star,
        variadic,
        argument_names,
        ..
    } = expression
        && let Some(result) = crate::sql::eval::funcs::array::describe_comparison(
            name,
            args,
            *star,
            *variadic,
            argument_names,
            columns,
        )
    {
        return result;
    }
    if let Expr::Call { name, args, .. } = expression
        && let Some(result) = crate::sql::engine_intrinsic_result_type(name, args.len())
    {
        return Ok(result);
    }
    Ok(match expression {
        Expr::BoundDefault { type_oid, .. } | Expr::BoundLiteral { type_oid, .. } => (
            *type_oid,
            coltype_of_oid(*type_oid)
                .or_else(|| columns.domain_base_type(*type_oid))
                .map_or(-1, ColType::typlen),
        ),
        Expr::RecursiveState { ctype, .. } => of(*ctype),
        Expr::Null | Expr::Str(_) => (oid::UNKNOWN, -2),
        Expr::OuterAggregate { .. } => unreachable!("outer aggregates take their call's type"),
        Expr::Param(index) => bound_parameter_type_oid(*index)
            .map(|oid| (oid, coltype_of_oid(oid).map_or(-1, ColType::typlen)))
            .or_else(|| routine_parameter_type(*index))
            .unwrap_or((oid::UNKNOWN, -2)),
        Expr::RoutineParam {
            qualifier,
            name,
            index,
            source,
        } => match match source.collision() {
            crate::sql::ast::ParameterCollision::Parameter => {
                Err(crate::sql::eval::parameter_wins())
            }
            _ => columns.resolve(*qualifier, name),
        } {
            Ok(_) if source.collision() == crate::sql::ast::ParameterCollision::Ambiguous => {
                return Err(crate::sql::eval::ambiguous_procedural_reference(
                    *qualifier, name,
                ));
            }
            Ok(column) => of(column),
            Err(error)
                if error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    || error.sqlstate == sqlstate::UNDEFINED_TABLE =>
            {
                match source {
                    crate::sql::ast::ParameterSource::SqlRoutine => routine_parameter_type(*index),
                    // A field the parameter's type lacks leaves the column
                    // reference unresolved, as in PostgreSQL.
                    crate::sql::ast::ParameterSource::SqlRoutineField => {
                        let meta = record_field_metadata(&Expr::Param(*index), name, columns)
                            .map_err(|_| error)?;
                        Some((meta.type_oid, meta.ctype.typlen()))
                    }
                    crate::sql::ast::ParameterSource::PlpgsqlCursor(_) => {
                        bound_parameter_type_oid(*index)
                            .map(|oid| (oid, coltype_of_oid(oid).map_or(-1, ColType::typlen)))
                    }
                }
                .unwrap_or((oid::UNKNOWN, -2))
            }
            Err(error) => return Err(error),
        },
        // A whole-row reference is an anonymous record — unless it is a function
        // scan's whole row, which is its single scalar column.
        Expr::WholeRow(t) => match columns
            .whole_row_scalar_type(t)
            .or_else(|| columns.whole_row_composite_type(t))
        {
            Some(ty) => of(ty),
            None => (oid::RECORD, -1),
        },
        Expr::SchemaColumn {
            schema,
            table,
            name,
        } => {
            // PostgreSQL positions a three-part reference at its start.
            let positioned =
                |error| crate::sql::error_position::column_reference(error, Some(schema), name);
            if columns.is_empty_scope() {
                return Err(positioned(crate::sql::eval::empty_scope_column_error(
                    Some(table),
                    name,
                )));
            }
            // Composed-qualifier resolution, as the evaluator binds it: only
            // an unaliased base table of that schema answers.
            let mut composed = crate::util::StackStr::<130>::new();
            let _ = core::fmt::Write::write_fmt(&mut composed, format_args!("{schema}.{table}"));
            of(columns
                .resolve(Some(composed.as_str()), name)
                .map_err(positioned)?)
        }
        Expr::BitLit(_) => (oid::BIT, -1),
        Expr::Bool(_) => of(ColType::Bool),
        Expr::Int(v) => {
            if i32::try_from(*v).is_ok() {
                of(ColType::Int4)
            } else {
                of(ColType::Int8)
            }
        }
        Expr::Float(_) => of(ColType::Float8),
        Expr::NumericLit(_) => of(ColType::Numeric),
        Expr::Column { qualifier, name } if columns.is_empty_scope() => {
            return Err(crate::sql::eval::empty_scope_column_error(*qualifier, name));
        }
        Expr::Column { qualifier, name } => match columns.resolve(*qualifier, name) {
            Ok(t) => of(t),
            // A bare name that is not a column but names a FROM item is a
            // whole-row/record value — except a function scan's whole row,
            // which is its single scalar column.
            Err(e) if qualifier.is_none() && columns.is_whole_row(name) => {
                let _ = e;
                match columns
                    .whole_row_scalar_type(name)
                    .or_else(|| columns.whole_row_composite_type(name))
                {
                    Some(t) => of(t),
                    None => (oid::RECORD, -1),
                }
            }
            Err(e) => return Err(e),
        },
        Expr::Unary {
            operator, operand, ..
        } => match operator {
            crate::sql::ast::UnaryOp::Not => of(ColType::Bool),
            crate::sql::ast::UnaryOp::Neg => {
                let inferred = infer_type_res(operand, columns)?;
                // A domain operand uses its base type's operator.
                let inferred = match columns.domain_base_type(inferred.0) {
                    Some(base) => (base.oid(), base.typlen()),
                    None => inferred,
                };
                let ctype = coltype_of_oid(inferred.0).unwrap_or(ColType::Text);
                if !matches!(
                    ctype,
                    ColType::Int2
                        | ColType::Int4
                        | ColType::Int8
                        | ColType::Float4
                        | ColType::Float8
                        | ColType::Numeric
                ) {
                    return Err(unary_operator_undefined("-", ctype));
                }
                inferred
            }
            crate::sql::ast::UnaryOp::BitNot => {
                let inferred = infer_type_res(operand, columns)?;
                let ctype = coltype_of_oid(inferred.0).unwrap_or(ColType::Text);
                if !matches!(
                    ctype,
                    ColType::Int2
                        | ColType::Int4
                        | ColType::Int8
                        | ColType::Bit { .. }
                        | ColType::Inet
                        | ColType::Cidr
                        | ColType::Macaddr
                        | ColType::Macaddr8
                ) {
                    return Err(unary_operator_undefined("~", ctype));
                }
                inferred
            }
            crate::sql::ast::UnaryOp::SquareRoot | crate::sql::ast::UnaryOp::CubeRoot => {
                of(ColType::Float8)
            }
            crate::sql::ast::UnaryOp::AbsoluteValue => infer_type_res(operand, columns)?,
            crate::sql::ast::UnaryOp::TextSearchNot => of(ColType::TsQuery),
        },
        Expr::Binary {
            operator,
            left,
            right,
            ..
        } => {
            use crate::sql::ast::BinaryOp::*;
            let lo = infer_type_res(left, columns)?.0;
            let ro = infer_type_res(right, columns)?.0;
            // PostgreSQL compares two row constructors field by field, each
            // pair through its own operator.
            if matches!(operator, Eq | NotEq | Lt | LtEq | Gt | GtEq)
                && let (Some(left_fields), Some(right_fields)) = (
                    crate::sql::eval::row_constructor_fields(left),
                    crate::sql::eval::row_constructor_fields(right),
                )
                && left_fields.len() == right_fields.len()
            {
                for (left, right) in left_fields.iter().zip(right_fields.iter()) {
                    builtin_binary_type(
                        operator,
                        infer_type_res(left, columns)?.0,
                        infer_type_res(right, columns)?.0,
                    )?;
                }
            }
            if let Some(result) = operator.operator_name().and_then(|name| {
                crate::sql::eval::funcs::geometry::operator_result(name, &[lo, ro])
            }) {
                return Ok((result.oid(), result.typlen()));
            }
            if let Some(result) = operator
                .operator_name()
                .and_then(|name| columns.operator_result(name, lo, ro))
            {
                return Ok((result.type_oid, result.ctype.typlen()));
            }
            if matches!(operator, Eq | NotEq | Lt | LtEq | Gt | GtEq)
                && let Some(result) = validate_declared_enum_comparison(
                    *operator,
                    infer_routine_argument_oid(left, columns)?,
                    infer_routine_argument_oid(right, columns)?,
                    columns,
                )?
            {
                return Ok((result.type_oid, result.ctype.typlen()));
            }
            builtin_binary_type_named(operator, lo, ro, columns)?
        }
        Expr::Collate { operand, .. } => infer_type_res(operand, columns)?,
        // A cast to `"any"` converts nothing: the value keeps its type.
        Expr::Cast {
            operand, type_name, ..
        } if ColType::from_sql_name(type_name)
            == Some(ColType::Pseudo(crate::sql::types::PseudoType::Any)) =>
        {
            infer_type_res(operand, columns)?
        }
        // So does a cast to `anyelement` and its kin; an untyped literal
        // stays `unknown`.
        Expr::Cast {
            operand, type_name, ..
        } if let Some(nonarray) = crate::sql::types::unchanged_polymorphic_cast(type_name) => {
            let (type_oid, len) = infer_type_res(operand, columns)?;
            if nonarray && matches!(coltype_of_oid(type_oid), Some(ColType::Array(_))) {
                return Err(sql_err!(
                    sqlstate::CANNOT_COERCE,
                    "cannot cast type {} to {}",
                    coltype_of_oid(type_oid).map_or("record", ColType::name),
                    type_name
                ));
            }
            (type_oid, len)
        }
        Expr::Cast {
            operand, type_name, ..
        } => {
            // Explicit array casts supply element types even to ARRAY[]. Other
            // casts must still validate their source expression first.
            let target_oid = columns
                .named_type_oid(type_name)
                .or_else(|| ColType::from_sql_name(type_name).map(ColType::oid));
            let target = target_oid
                .and_then(|oid| {
                    super::super::eval::constructor_type_from_oid(oid, &|oid| {
                        columns.domain_base_type(oid)
                    })
                })
                .or_else(|| ColType::from_sql_name(type_name));
            if let (Expr::Array(items), Some(ColType::Array(element))) = (*operand, target) {
                super::super::eval::array_constructor_type(
                    items,
                    Some(element),
                    &|item| infer_routine_argument_oid(item, columns),
                    &|oid| columns.domain_base_type(oid),
                )?;
                visit_array_constructor_conversions(
                    operand,
                    element,
                    columns,
                    &mut |source, target_oid| {
                        if let Some(target) =
                            crate::sql::eval::constructor_type_from_oid(target_oid, &|oid| {
                                columns.domain_base_type(oid)
                            })
                        {
                            columns.validate_explicit_cast(source, target_oid, target)?;
                        }
                        Ok(())
                    },
                )?;
            } else if !(matches!(operand, Expr::Array(_)) && target.is_none()) {
                // PostgreSQL resolves an array constructor's target type
                // before the constructor, so a missing type is reported
                // first; the cast's evaluation reports it.
                infer_type_res(operand, columns)?;
            }
            if let (Some(target), Some(target_oid)) = (target, target_oid) {
                if let Expr::Str(text) = operand
                    && (matches!(target, ColType::Enum(_))
                        || matches!(target, ColType::Array(element) if matches!(element.to_coltype(), ColType::Enum(_))))
                {
                    columns
                        .validate_enum_input_literal(text, target_oid)
                        .map_err(|error| crate::sql::error_position::at_subject(error, text))?;
                }
                if let Expr::Str(text) = operand {
                    columns
                        .validate_literal_input(text, target_oid)
                        .map_err(|error| crate::sql::error_position::at_subject(error, text))?;
                }
                let source_oid =
                    if matches!(*operand, Expr::Array(_)) && matches!(target, ColType::Array(_)) {
                        target_oid
                    } else {
                        infer_routine_argument_oid(operand, columns)?
                    };
                columns.validate_explicit_cast(source_oid, target_oid, target)?;
            }
            if let Some(type_oid) = target_oid {
                if matches!(coltype_of_oid(type_oid), Some(ColType::Composite(_)))
                    && infer_type_res(operand, columns)?.0 == oid::RECORD
                    && !matches!(operand, Expr::WholeRow(_))
                    && !matches!(operand, Expr::Call { kind: crate::sql::ast::CallKind::SqlSyntax, name, .. } if name.eq_ignore_ascii_case("row"))
                {
                    return Err(sql_err!(
                        sqlstate::CANNOT_COERCE,
                        "cannot cast type record to {}",
                        type_name
                    ));
                }
                return Ok((
                    type_oid,
                    coltype_of_oid(type_oid).map_or(-1, ColType::typlen),
                ));
            }
            match ColType::from_sql_name(type_name) {
                Some(t) => of(t),
                None => match columns.missing_type(type_name) {
                    Some(error) => {
                        return Err(crate::sql::error_position::at_reference(error, type_name));
                    }
                    // A resolver without a catalog cannot identify a user type.
                    None => (oid::UNKNOWN, -2),
                },
            }
        }
        Expr::IsNull { operand, .. } => {
            infer_type_res(operand, columns)?;
            of(ColType::Bool)
        }
        Expr::InList { operand, list, .. } => {
            let left_oid = infer_type_res(operand, columns)?.0;
            let left = coltype_of_oid(left_oid);
            for item in *list {
                validate_declared_enum_comparison(
                    crate::sql::ast::BinaryOp::Eq,
                    infer_routine_argument_oid(operand, columns)?,
                    infer_routine_argument_oid(item, columns)?,
                    columns,
                )?;
                let right_oid = infer_type_res(item, columns)?.0;
                // One item is a plain `=`; a longer list first takes one
                // common type, which an untyped item adopts.
                let right_oid = if list.len() > 1 && right_oid == oid::UNKNOWN {
                    left_oid
                } else {
                    right_oid
                };
                if let Some(error) = untyped_comparison_undefined(left_oid, "=", right_oid) {
                    return Err(error);
                }
                let right = coltype_of_oid(right_oid);
                if let (Some(left), Some(right)) = (left, right)
                    && !comparable(left, right)
                {
                    return Err(operator_undefined(left, "=", right));
                }
            }
            of(ColType::Bool)
        }
        Expr::Like { .. } | Expr::Match { .. } => of(ColType::Bool),
        Expr::Case {
            operand,
            whens,
            otherwise,
            ..
        } => {
            if let Some(operand) = operand {
                let left_oid = infer_type_res(operand, columns)?.0;
                let left = coltype_of_oid(left_oid);
                for (when, _) in *whens {
                    validate_declared_enum_comparison(
                        crate::sql::ast::BinaryOp::Eq,
                        infer_routine_argument_oid(operand, columns)?,
                        infer_routine_argument_oid(when, columns)?,
                        columns,
                    )
                    .map_err(|error| {
                        crate::sql::error_position::operator_at_case_when(error, when)
                    })?;
                    let right_oid = infer_type_res(when, columns)?.0;
                    if let Some(error) = untyped_comparison_undefined(left_oid, "=", right_oid) {
                        return Err(error);
                    }
                    let right = coltype_of_oid(right_oid);
                    if let (Some(left), Some(right)) = (left, right)
                        && !comparable(left, right)
                    {
                        return Err(crate::sql::error_position::operator_at_case_when(
                            operator_undefined(left, "=", right),
                            when,
                        ));
                    }
                }
            }
            if let Some((tested, test)) = expression.boolean_test_argument() {
                let tested_oid = infer_type_res(tested, columns)?.0;
                if !matches!(tested_oid, oid::BOOL | oid::UNKNOWN) {
                    let type_name =
                        ColType::from_oid(tested_oid).map_or("unknown", |ctype| ctype.name());
                    return Err(crate::sql::error_position::at_expression(
                        sql_err!(
                            sqlstate::DATATYPE_MISMATCH,
                            "argument of {} must be type boolean, not type {}",
                            test,
                            type_name
                        ),
                        tested,
                    ));
                }
            } else if operand.is_none() {
                for (condition, _) in *whens {
                    let condition_oid = infer_type_res(condition, columns)?.0;
                    if !matches!(condition_oid, oid::BOOL | oid::UNKNOWN) {
                        let type_name = ColType::from_oid(condition_oid)
                            .map_or("unknown", |ctype| ctype.name());
                        return Err(crate::sql::error_position::at_expression(
                            sql_err!(
                                sqlstate::DATATYPE_MISMATCH,
                                "argument of CASE/WHEN must be type boolean, not type {}",
                                type_name
                            ),
                            condition,
                        ));
                    }
                }
            }
            let mut acc: Option<ColType> = None;
            let mut first_oid = None;
            let mut identical = true;
            let mut needs_validation = false;
            let mut consider = |e: &Expr| -> Result<(), SqlError> {
                let type_oid = infer_routine_argument_oid(e, columns)?;
                if let Some(first) = first_oid {
                    identical &= first == type_oid;
                } else {
                    first_oid = Some(type_oid);
                }
                if type_oid != oid::UNKNOWN {
                    let t = super::super::eval::constructor_type_from_oid(type_oid, &|oid| {
                        columns.domain_base_type(oid)
                    })
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "CASE result type with OID {} is not supported",
                            type_oid
                        )
                    })?;
                    acc = Some(match acc {
                        None => t,
                        Some(prev) => {
                            let next = crate::sql::types::common_builtin_candidate(prev, t)
                                .map_err(|error| {
                                    crate::sql::error_position::at_expression(
                                        super::super::eval::common_type_error(error, "CASE"),
                                        e,
                                    )
                                })?;
                            needs_validation |=
                                !crate::sql::types::builtin_implicit_cast(prev, next)
                                    || !crate::sql::types::builtin_implicit_cast(t, next);
                            next
                        }
                    });
                }
                Ok(())
            };
            if let Some(e) = otherwise {
                consider(e)?;
            } else {
                consider(&Expr::Null)?;
            }
            for (_, result) in whens.iter() {
                consider(result)?;
            }
            let ctype = acc.unwrap_or(ColType::Text);
            if needs_validation {
                for result in otherwise
                    .iter()
                    .copied()
                    .chain(whens.iter().map(|(_, result)| *result))
                {
                    let type_oid = infer_routine_argument_oid(result, columns)?;
                    if type_oid != oid::UNKNOWN {
                        let from =
                            super::super::eval::constructor_type_from_oid(type_oid, &|oid| {
                                columns.domain_base_type(oid)
                            })
                            .expect("validated CASE declaration");
                        if !crate::sql::types::builtin_implicit_cast(from, ctype) {
                            return Err(crate::sql::error_position::at_expression(
                                super::super::eval::common_type_error(
                                    crate::sql::types::CommonTypeError::Conversion {
                                        from,
                                        to: ctype,
                                    },
                                    "CASE",
                                ),
                                result,
                            ));
                        }
                    }
                }
            }
            if identical && let Some(type_oid) = first_oid.filter(|oid| *oid != oid::UNKNOWN) {
                (type_oid, ctype.typlen())
            } else {
                of(ctype)
            }
        }
        Expr::DefaultMarker => (oid::UNKNOWN, -2),
        Expr::Subquery(_) | Expr::ArraySubquery(_) => columns
            .subquery_type(expression)?
            .unwrap_or((oid::UNKNOWN, -2)),
        Expr::RowSubquery { .. } => (oid::UNKNOWN, -2),
        Expr::RecordFieldIndex {
            base: Expr::RowSubquery { .. },
            ..
        } => columns
            .subquery_type(expression)?
            .unwrap_or((oid::UNKNOWN, -2)),
        Expr::RecordFieldIndex { base, index } => {
            record_field_index_metadata(base, usize::from(*index), columns)?
                .map_or((oid::UNKNOWN, -2), |metadata| {
                    (metadata.type_oid, metadata.ctype.typlen())
                })
        }
        Expr::Exists(_) | Expr::HashedExists { .. } => of(ColType::Bool),
        // `x IN (subquery)` and `x op ANY (subquery)` resolve their operator
        // from the subquery's declared column type before reading any row. A
        // row operand compares field by field when the subquery runs.
        Expr::InSubquery {
            operand, select, ..
        }
        | Expr::QuantifiedSubquery {
            operand, select, ..
        } => {
            let operator = match expression {
                Expr::QuantifiedSubquery { operator, .. } => *operator,
                _ => crate::sql::ast::BinaryOp::Eq,
            };
            crate::sql::query::check_sublink_columns(expression, operand, select)?;
            if crate::sql::eval::row_constructor_fields(operand).is_none()
                && let Some((column_oid, _)) = columns.subquery_type(&Expr::Subquery(select))?
            {
                let left_oid = infer_type_res(operand, columns)?.0;
                validate_quantified_comparison(operator, operand, left_oid, column_oid, columns)?;
            }
            of(ColType::Bool)
        }
        Expr::AnyAll {
            operand,
            operator,
            array,
            ..
        } => {
            let left_oid = infer_type_res(operand, columns)?.0;
            let element_oid = coltype_of_oid(infer_type_res(array, columns)?.0)
                .and_then(|ctype| match ctype {
                    ColType::Array(element) => Some(element.element_oid()),
                    _ => None,
                })
                .unwrap_or(oid::UNKNOWN);
            validate_quantified_comparison(*operator, operand, left_oid, element_oid, columns)?;
            of(ColType::Bool)
        }
        Expr::Array(items) => of(ColType::Array(
            super::super::eval::array_constructor_type(
                items,
                None,
                &|item| infer_routine_argument_oid(item, columns),
                &|oid| columns.domain_base_type(oid),
            )?
            .element,
        )),
        Expr::Subscript { base, .. }
            if {
                // A subscript list holding a slice is a slice throughout.
                let mut node = &**base;
                let mut sliced = false;
                while let Expr::Subscript { base, .. } | Expr::Slice { base, .. } = node {
                    sliced |= matches!(node, Expr::Slice { .. });
                    node = base;
                }
                sliced
            } =>
        {
            sliced_container_type(expression, columns)?
        }
        Expr::Subscript { base, .. } => {
            // A catalog-backed column retains its array element identity here:
            // a domain element has a structural base `ColType`, but its Result
            // OID and `pg_typeof` identity are the domain itself.
            let direct_element = match &**base {
                Expr::Column { qualifier, name } => columns
                    .resolve(*qualifier, name)
                    .ok()
                    .and_then(|ctype| match ctype {
                        ColType::Array(element) => Some(element),
                        _ => None,
                    }),
                Expr::Field { base, field } => record_field_type(base, field, columns)
                    .ok()
                    .and_then(|ctype| match ctype {
                        ColType::Array(element) => Some(element),
                        _ => None,
                    }),
                _ => None,
            };
            if let Some(element) = direct_element {
                let ctype = element.to_coltype();
                (element.element_oid(), ctype.typlen())
            } else {
                let mut base_oid = infer_type_res(base, columns)?.0;
                // A domain is subscripted as its base type.
                let container = coltype_of_oid(base_oid).or_else(|| {
                    let domain_base = columns.domain_base_type(base_oid)?;
                    base_oid = domain_base.oid();
                    Some(domain_base)
                });
                match container {
                    Some(ColType::Array(e)) => of(e.to_coltype()),
                    Some(ColType::Int2Vector) => of(ColType::Int2),
                    Some(ColType::OidVector) => of(ColType::Oid),
                    Some(ColType::Name) => of(ColType::Bpchar),
                    Some(ColType::Jsonb) => of(ColType::Jsonb),
                    Some(ColType::Geometry(
                        crate::sql::types::GeometryKind::Point
                        | crate::sql::types::GeometryKind::Line,
                    )) => of(ColType::Float8),
                    Some(ColType::Geometry(
                        crate::sql::types::GeometryKind::Box
                        | crate::sql::types::GeometryKind::Lseg,
                    )) => of(ColType::Geometry(crate::sql::types::GeometryKind::Point)),
                    Some(ctype) if matches!(base, Expr::Subscript { .. }) => of(ctype),
                    Some(_) => return Err(not_subscriptable(base, base_oid, columns)),
                    _ => (oid::UNKNOWN, -2),
                }
            }
        }
        // An array slice keeps the array type (unlike a subscript, which yields
        // the element type).
        Expr::Slice { .. } => sliced_container_type(expression, columns)?,
        // `(record).field`: the field's type from the record's shape.
        Expr::Field { base, field } => match record_field_metadata(base, field, columns) {
            Ok(meta) => (meta.type_oid, meta.ctype.typlen()),
            // The subquery executor preserves the element's named-composite
            // identity, but this catalog-free inference boundary cannot
            // resolve an inner FROM item. Query description refines this
            // explicit unresolved type before exposing it to a client.
            Err(e)
                if e.sqlstate == "42703"
                    && matches!(
                        &**base,
                        Expr::Subscript {
                            base: array,
                            ..
                        } if matches!(&**array, Expr::ArraySubquery(_))
                    ) =>
            {
                (oid::UNKNOWN, -2)
            }
            Err(e) => return Err(e),
        },
        Expr::Call {
            name,
            args,
            order_by,
            ..
        } => match *name {
            "merge_action" => of(ColType::Text),
            "to_tsvector" | "json_to_tsvector" | "jsonb_to_tsvector" | "strip" | "setweight"
            | "ts_delete" | "ts_filter" | "array_to_tsvector" => of(ColType::TsVector),
            "to_tsquery"
            | "plainto_tsquery"
            | "phraseto_tsquery"
            | "websearch_to_tsquery"
            | "tsquery_phrase"
            | "ts_rewrite" => of(ColType::TsQuery),
            "numnode" => of(ColType::Int4),
            "ts_rank" | "ts_rank_cd" => of(ColType::Float4),
            "querytree" => of(ColType::Text),
            "ts_headline" => {
                let document = match args.len() {
                    2 => 0,
                    4 => 1,
                    3 if infer_type_res(args[1], columns)?.0 == oid::TSQUERY => 0,
                    3 => 1,
                    _ => return Ok((oid::UNKNOWN, -2)),
                };
                match infer_type_res(args[document], columns)?.0 {
                    oid::JSON => of(ColType::Json),
                    oid::JSONB => of(ColType::Jsonb),
                    _ => of(ColType::Text),
                }
            }
            "tsvector_to_array" => of(ColType::Array(crate::sql::types::ArrElem::Text)),
            "ts_lexize" => of(ColType::Array(crate::sql::types::ArrElem::Text)),
            "get_current_ts_config" => of(ColType::Regconfig),
            // Catalog-introspection helpers (for psql \d).
            "pg_get_userbyid" => of(ColType::Name),
            "format_type"
            | "pg_get_expr"
            | "pg_get_indexdef"
            | "pg_get_constraintdef"
            | "pg_get_partkeydef"
            | "pg_get_partition_constraintdef"
            | "pg_get_functiondef"
            | "pg_get_triggerdef"
            | "pg_get_function_arguments"
            | "pg_get_function_identity_arguments"
            | "pg_get_function_result"
            | "pg_get_function_sqlbody"
            | "pg_get_viewdef"
            | "col_description"
            | "obj_description"
            | "shobj_description"
            | "pg_encoding_to_char"
            | "array_to_string"
            | "pg_get_statisticsobjdef"
            | "pg_get_statisticsobjdef_columns" => (oid::TEXT, -1),
            "pg_get_statisticsobjdef_expressions" => {
                (crate::sql::types::ArrElem::Text.array_oid(), -1)
            }
            "pg_typeof" => (oid::REGTYPE, 4),
            "pg_column_size" => of(ColType::Int4),
            "pg_current_xact_id"
            | "pg_current_xact_id_if_assigned"
            | "pg_snapshot_xmin"
            | "pg_snapshot_xmax" => of(ColType::Xid8),
            "txid_current"
            | "txid_current_if_assigned"
            | "txid_snapshot_xmin"
            | "txid_snapshot_xmax"
            | "txid_snapshot_xip" => of(ColType::Int8),
            "pg_current_snapshot" => of(ColType::PgSnapshot),
            "txid_current_snapshot" => of(ColType::TxidSnapshot),
            "pg_snapshot_xip" => of(ColType::Xid8),
            "pg_visible_in_snapshot" | "txid_visible_in_snapshot" => of(ColType::Bool),
            "pg_xact_status" | "txid_status" => of(ColType::Text),
            "pg_backend_pid" => of(ColType::Int4),
            "brin_summarize_new_values" | "brin_summarize_range" => of(ColType::Int4),
            "brin_desummarize_range" => of(ColType::Void),
            "pg_cancel_backend" | "pg_terminate_backend" | "pg_log_backend_memory_contexts" => {
                of(ColType::Bool)
            }
            "pg_listening_channels" => of(ColType::Text),
            "pg_notification_queue_usage" => of(ColType::Float8),
            "pg_blocking_pids" => of(ColType::Array(crate::sql::types::ArrElem::Int4)),
            "pg_try_advisory_lock"
            | "pg_try_advisory_lock_shared"
            | "pg_advisory_unlock"
            | "pg_advisory_unlock_shared"
            | "pg_try_advisory_xact_lock"
            | "pg_try_advisory_xact_lock_shared" => of(ColType::Bool),
            "pg_advisory_lock"
            | "pg_advisory_lock_shared"
            | "pg_advisory_unlock_all"
            | "pg_advisory_xact_lock"
            | "pg_advisory_xact_lock_shared" => of(ColType::Void),
            "gen_random_uuid"
            | "uuidv4"
            | "uuidv7"
            | "pg_catalog.gen_random_uuid"
            | "pg_catalog.uuidv4"
            | "pg_catalog.uuidv7" => of(ColType::Uuid),
            "uuid_extract_timestamp" | "pg_catalog.uuid_extract_timestamp" => {
                of(ColType::Timestamptz)
            }
            "uuid_extract_version" | "pg_catalog.uuid_extract_version" => of(ColType::Int2),
            "to_regclass" => (oid::REGCLASS, 4),
            "to_regproc" => (oid::REGPROC, 4),
            "to_regprocedure" => (oid::REGPROCEDURE, 4),
            "to_regoper" => (oid::REGOPER, 4),
            "to_regoperator" => (oid::REGOPERATOR, 4),
            "to_regtype" => (oid::REGTYPE, 4),
            "to_regnamespace" => (oid::REGNAMESPACE, 4),
            "to_regrole" => (oid::REGROLE, 4),
            "to_regcollation" => (oid::REGCOLLATION, 4),
            "to_regtypemod" => (oid::INT4, 4),
            "pg_event_trigger_table_rewrite_oid" => (oid::OID, 4),
            "pg_my_temp_schema" => (oid::OID, 4),
            "pg_event_trigger_table_rewrite_reason" => of(ColType::Int4),
            "pg_extension_config_dump" => (oid::VOID, 4),
            "version" | "getdatabaseencoding" | "pg_tablespace_location" => of(ColType::Text),
            name if super::super::eval::funcs::system::catalog_predicate_kind(name).is_some() => {
                of(ColType::Bool)
            }
            "pg_input_is_valid" | "booleq" | "boolne" => of(ColType::Bool),
            "pg_get_replica_identity_index" => of(ColType::Regclass),
            "pg_is_other_temp_schema" => of(ColType::Bool),
            "array_length" | "cardinality" | "array_upper" | "array_lower" | "array_ndims" => {
                of(ColType::Int4)
            }
            "point" | "center" => of(ColType::Geometry(crate::sql::types::GeometryKind::Point)),
            "lseg" | "diagonal" => of(ColType::Geometry(crate::sql::types::GeometryKind::Lseg)),
            "path" | "pclose" | "popen" => {
                of(ColType::Geometry(crate::sql::types::GeometryKind::Path))
            }
            "box" => of(ColType::Geometry(crate::sql::types::GeometryKind::Box)),
            "polygon" => of(ColType::Geometry(crate::sql::types::GeometryKind::Polygon)),
            "line" => of(ColType::Geometry(crate::sql::types::GeometryKind::Line)),
            "circle" => of(ColType::Geometry(crate::sql::types::GeometryKind::Circle)),
            "x" | "y" | "radius" | "diameter" | "area" | "height" | "width" | "slope" => {
                of(ColType::Float8)
            }
            "bound_box" => of(ColType::Geometry(crate::sql::types::GeometryKind::Box)),
            "length" => match args
                .first()
                .map(|arg| infer_type_res(arg, columns))
                .transpose()?
            {
                Some((oid::LSEG | oid::PATH, _)) => of(ColType::Float8),
                _ => of(ColType::Int4),
            },
            "npoints" => of(ColType::Int4),
            "isclosed" | "isopen" | "ishorizontal" | "isvertical" | "isparallel" | "isperp" => {
                of(ColType::Bool)
            }
            // Network address functions.
            "family" | "masklen" => of(ColType::Int4),
            "host" | "abbrev" | "text" | "inet_out" | "cidr_out" | "macaddr_out"
            | "macaddr8_out" => of(ColType::Text),
            "set_masklen" => {
                if let Some(argument) = args.first()
                    && {
                        let oid = infer_type_res(argument, columns)?.0;
                        columns.domain_base_type(oid).map_or(oid, ColType::oid) == oid::CIDR
                    }
                {
                    of(ColType::Cidr)
                } else {
                    of(ColType::Inet)
                }
            }
            "broadcast" | "netmask" | "hostmask" | "inet_in" | "network_larger"
            | "network_smaller" | "inetnot" | "inetand" | "inetor" | "inetpl" | "int8pl_inet"
            | "inetmi_int8" => of(ColType::Inet),
            "inet_send" | "cidr_send" | "macaddr_send" | "macaddr8_send" => of(ColType::Bytea),
            "network" | "inet_merge" => of(ColType::Cidr),
            "cidr_in" | "cidr" => of(ColType::Cidr),
            "inet_same_family" | "network_eq" | "network_ne" | "network_lt" | "network_le"
            | "network_gt" | "network_ge" | "network_sub" | "network_subeq" | "network_sup"
            | "network_supeq" | "network_overlap" | "macaddr_eq" | "macaddr_ne" | "macaddr_lt"
            | "macaddr_le" | "macaddr_gt" | "macaddr_ge" | "macaddr8_eq" | "macaddr8_ne"
            | "macaddr8_lt" | "macaddr8_le" | "macaddr8_gt" | "macaddr8_ge" => of(ColType::Bool),
            "network_cmp" | "macaddr_cmp" | "macaddr8_cmp" | "hashinet" | "hashmacaddr"
            | "hashmacaddr8" => of(ColType::Int4),
            "inetmi" | "hashinetextended" | "hashmacaddrextended" | "hashmacaddr8extended" => {
                of(ColType::Int8)
            }
            "macaddr_in" | "macaddr" | "macaddr_not" | "macaddr_and" | "macaddr_or" => {
                of(ColType::Macaddr)
            }
            "macaddr8_in" | "macaddr8" | "macaddr8_set7bit" | "macaddr8_not" | "macaddr8_and"
            | "macaddr8_or" => of(ColType::Macaddr8),
            "array_dims" => of(ColType::Text),
            "current_schemas" => of(ColType::Array(crate::sql::types::ArrElem::Name)),
            "pg_settings_get_flags" => of(ColType::Array(crate::sql::types::ArrElem::Text)),
            "array_to_json" => of(ColType::Json),
            "json_populate_record"
            | "jsonb_populate_record"
            | "json_populate_recordset"
            | "jsonb_populate_recordset" => args
                .first()
                .map(|argument| infer_type_res(argument, columns))
                .transpose()?
                .unwrap_or((oid::UNKNOWN, -2)),
            "jsonb_populate_record_valid" => of(ColType::Bool),
            "__json" | "__json_unique" | "json_scalar" | "__json_format" => of(ColType::Json),
            name if name.starts_with("__json_array_") || name.starts_with("__json_object_") => {
                if name.ends_with("_jsonb") {
                    of(ColType::Jsonb)
                } else if name.ends_with("_text") {
                    of(ColType::Text)
                } else if name.ends_with("_bytea") {
                    of(ColType::Bytea)
                } else {
                    of(ColType::Json)
                }
            }
            "__json_serialize_text" | "__json_fit_varchar" | "__json_fit_bpchar" => {
                of(ColType::Text)
            }
            "__json_serialize_bytea" => of(ColType::Bytea),
            name if name.starts_with("__json_exists_") => of(ColType::Bool),
            "__json_value" => of(ColType::Text),
            // A path assignment yields its base's type; an INSERT base starts
            // as a NULL whose type the third argument names.
            "__assign_path" => match args {
                [Expr::Null, _, Expr::Int(type_oid), ..] => (*type_oid as i32, -1),
                [base, ..] => infer_type_res(base, columns)?,
                [] => of(ColType::Text),
            },
            "__jsonb_subscript_set" | "__array_subscript_set" => {
                let base = args
                    .first()
                    .map(|base| infer_type_res(base, columns))
                    .transpose()?;
                // An INSERT target starts from NULL: the array of the
                // assigned element, or the assigned slice's array type.
                if matches!(args.first(), Some(Expr::Null)) {
                    let (value_oid, value_length) = args
                        .get(1)
                        .map(|value| infer_type_res(value, columns))
                        .transpose()?
                        .unwrap_or_else(|| of(ColType::Text));
                    let value_type = ColType::from_oid(value_oid);
                    if *name == "__array_subscript_set"
                        || matches!(value_type, Some(ColType::Array(_)))
                    {
                        (value_oid, value_length)
                    } else {
                        let element = value_type
                            .and_then(crate::sql::types::ArrElem::from_coltype)
                            .unwrap_or(crate::sql::types::ArrElem::Text);
                        (element.array_oid(), -1)
                    }
                } else {
                    base.unwrap_or_else(|| of(ColType::Jsonb))
                }
            }
            name if name.starts_with("__json_query_") => {
                if name.ends_with("_jsonb") {
                    of(ColType::Jsonb)
                } else if name.ends_with("_json") {
                    of(ColType::Json)
                } else if name.ends_with("_bytea") {
                    of(ColType::Bytea)
                } else {
                    of(ColType::Text)
                }
            }
            name if name.starts_with("__json_arrayagg_")
                || name.starts_with("__json_objectagg_") =>
            {
                if name.ends_with("_jsonb") {
                    of(ColType::Jsonb)
                } else {
                    of(ColType::Json)
                }
            }
            "jsonb_set" | "jsonb_set_lax" | "jsonb_insert" | "jsonb_strip_nulls" => {
                of(ColType::Jsonb)
            }
            "jsonb_path_query_array"
            | "jsonb_path_query_array_tz"
            | "jsonb_path_query_first"
            | "jsonb_path_query_first_tz" => of(ColType::Jsonb),
            "jsonb_path_exists"
            | "jsonb_path_exists_tz"
            | "jsonb_path_match"
            | "jsonb_path_match_tz" => of(ColType::Bool),
            name if name.starts_with("__is_json_") => of(ColType::Bool),
            "json_strip_nulls" => of(ColType::Json),
            "jsonb_pretty" => of(ColType::Text),
            "pg_char_to_encoding" => of(ColType::Int4),
            "pg_table_size"
            | "pg_relation_size"
            | "pg_total_relation_size"
            | "pg_indexes_size"
            | "pg_database_size"
            | "pg_tablespace_size" => of(ColType::Int8),
            // Array-manipulation functions keep the array argument's type, but
            // promote its element type to hold a wider new/replacement element
            // (PostgreSQL's polymorphic anyarray/anyelement resolution).
            "array_append" => {
                let array_oid = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                let elem_oid = args
                    .get(1)
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                array_promoted(array_oid, elem_oid)
            }
            "array_prepend" => {
                let elem_oid = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                let array_oid = args
                    .get(1)
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                array_promoted(array_oid, elem_oid)
            }
            "array_replace" => {
                let array_oid = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                let to_oid = args
                    .get(2)
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                array_promoted(array_oid, to_oid)
            }
            "array_cat" => {
                let a_oid = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                let b_oid = args
                    .get(1)
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                // Element-type promotion across the two arrays.
                match (
                    a_oid.and_then(coltype_of_oid),
                    b_oid.and_then(coltype_of_oid),
                ) {
                    (Some(ColType::Array(ae)), Some(ColType::Array(be))) => {
                        let e = unify_numeric_tower(ae.to_coltype(), be.to_coltype());
                        of(ColType::Array(
                            crate::sql::types::ArrElem::from_coltype(e).unwrap_or(ae),
                        ))
                    }
                    _ => (a_oid.unwrap_or(oid::TEXT), -1),
                }
            }
            "array_remove" | "trim_array" => args
                .first()
                .map(|a| infer_type_res(a, columns))
                .transpose()?
                .unwrap_or((oid::TEXT, -1)),
            "pg_partition_ancestors" | "pg_partition_root" => of(ColType::Regclass),
            // Window-only functions.
            "row_number" | "rank" | "dense_rank" | "ntile" => of(ColType::Int8),
            "percent_rank" | "cume_dist" => of(ColType::Float8),
            "lag" | "lead" | "first_value" | "last_value" | "nth_value" => args
                .first()
                .map(|a| infer_type_res(a, columns))
                .transpose()?
                .unwrap_or_else(|| of(ColType::Int8)),
            "count" => of(ColType::Int8),
            "row_to_json" | "to_json" | "json_build_object" | "json_build_array" => {
                of(ColType::Json)
            }
            "to_jsonb" | "jsonb_build_object" | "jsonb_build_array" => of(ColType::Jsonb),
            "row" => {
                record_shape_metadata(expression, columns, |_, _| {})?;
                (oid::RECORD, -1)
            }
            "sum" | "avg" => {
                let a = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                match a {
                    Some(oid::MONEY) if *name == "sum" => of(ColType::Money),
                    Some(oid::INT2 | oid::INT4) if *name == "sum" => of(ColType::Int8),
                    Some(oid::INT2 | oid::INT4 | oid::INT8 | oid::NUMERIC) => of(ColType::Numeric),
                    // sum(real) stays real; avg(real) widens to double precision.
                    Some(oid::FLOAT4) if *name == "sum" => of(ColType::Float4),
                    Some(oid::FLOAT4) => of(ColType::Float8),
                    Some(oid::FLOAT8) => of(ColType::Float8),
                    Some(oid::INTERVAL) => of(ColType::Interval),
                    Some(oid::UNKNOWN) | None => of(ColType::Numeric),
                    Some(other) => return Err(agg_undefined(name, other)),
                }
            }
            "min" | "max" => {
                // PostgreSQL defines min/max only where a total order is part
                // of the type's contract: the numeric tower, strings, the
                // temporal types, bytea and arrays. It has none for boolean,
                // uuid, json or jsonb, bit strings, ranges or multiranges —
                // this engine can order most of those internally, but ordering
                // them is not the same as PostgreSQL offering the aggregate.
                let t = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?;
                if let Some((o, _)) = t {
                    let unordered = o == oid::BOOL
                        || o == oid::UUID
                        || o == oid::CID
                        || matches!(
                            coltype_of_oid(o),
                            Some(
                                ColType::Json
                                    | ColType::Jsonb
                                    | ColType::Bit { .. }
                                    | ColType::Range(_)
                                    | ColType::Multirange(_)
                            )
                        );
                    if unordered {
                        return Err(agg_undefined(name, o));
                    }
                }
                t.unwrap_or_else(|| of(ColType::Int8))
            }
            name if crate::sql::eval::funcs::lsn::result_type(name).is_some() => {
                of(crate::sql::eval::funcs::lsn::result_type(name)
                    .expect("guarded pg_lsn function"))
            }
            name if crate::sql::eval::funcs::acl::result_type(name).is_some() => {
                of(crate::sql::eval::funcs::acl::result_type(name)
                    .expect("guarded aclitem function"))
            }
            "cash_in" | "money" | "cash_pl" | "cash_mi" | "cash_mul_int2" | "cash_mul_int4"
            | "cash_mul_int8" | "int2_mul_cash" | "int4_mul_cash" | "int8_mul_cash"
            | "cash_div_int2" | "cash_div_int4" | "cash_div_int8" | "cash_mul_flt4"
            | "cash_mul_flt8" | "flt4_mul_cash" | "flt8_mul_cash" | "cash_div_flt4"
            | "cash_div_flt8" | "cashlarger" | "cashsmaller" => of(ColType::Money),
            "cash_cmp" => of(ColType::Int4),
            "cash_eq" | "cash_ne" | "cash_lt" | "cash_le" | "cash_gt" | "cash_ge" => {
                of(ColType::Bool)
            }
            "cash_div_cash" => of(ColType::Float8),
            "cash_out" | "cash_words" => of(ColType::Text),
            "cash_send" => of(ColType::Bytea),
            "tidin" | "tidrecv" | "tidlarger" | "tidsmaller" => of(ColType::Tid),
            "tidout" | "cidout" => of(ColType::Text),
            "tidsend" | "cidsend" => of(ColType::Bytea),
            "tideq" | "tidne" | "tidlt" | "tidle" | "tidgt" | "tidge" | "cideq" => {
                of(ColType::Bool)
            }
            "bttidcmp" | "hashtid" | "hashcid" => of(ColType::Int4),
            "hashtidextended" | "hashcidextended" => of(ColType::Int8),
            "cidin" | "cidrecv" => of(ColType::Cid),
            "greatest" | "least" => common_argument_result(name, args, columns)?,
            "nullif" => {
                if args.len() != 2 {
                    return Err(super::super::eval::arity_err(name, args.len()));
                }
                let left = infer_routine_argument_oid(args[0], columns)?;
                let right = infer_routine_argument_oid(args[1], columns)?;
                if let Some(input) = columns.operator_first_argument_type("=", left, right)? {
                    (input.type_oid, input.ctype.typlen())
                } else {
                    let left_base = columns.domain_base_type(left).map_or(left, ColType::oid);
                    let right_base = columns.domain_base_type(right).map_or(right, ColType::oid);
                    let (input, _) =
                        super::super::catalog::builtin_nullif_input_oids(left_base, right_base)?;
                    (input, coltype_of_oid(input).map_or(-1, ColType::typlen))
                }
            }
            "coalesce" => common_argument_result(name, args, columns)?,
            "abs" => match args.first() {
                Some(argument) => infer_type_res(argument, columns)?,
                None => of(ColType::Int8),
            },
            "char_length" | "character_length" | "octet_length" | "strpos" | "position"
            | "ascii" => of(ColType::Int4),
            // Math: sqrt/exp/ln/power stay numeric for a numeric argument (and
            // no float argument outranking it), else double; floor/ceil/trunc/
            // round/sign are numeric for a numeric argument and double
            // otherwise; mod returns the integer type of its arguments.
            "log" if args.len() == 2 => {
                let base_oid = |argument| -> Result<i32, SqlError> {
                    let oid = infer_type_res(argument, columns)?.0;
                    Ok(columns.domain_base_type(oid).map_or(oid, ColType::oid))
                };
                of(numeric_log_type(base_oid(args[0])?, base_oid(args[1])?)?)
            }
            "sqrt" | "exp" | "ln" | "power" | "pow" | "log" | "log10" => {
                let mut numeric = false;
                let mut float = false;
                for a in args.iter() {
                    match infer_type_res(a, columns)?.0 {
                        oid::NUMERIC => numeric = true,
                        oid::FLOAT8 | oid::FLOAT4 => float = true,
                        _ => {}
                    }
                }
                if numeric && !float {
                    of(ColType::Numeric)
                } else {
                    of(ColType::Float8)
                }
            }
            "div" | "trim_scale" | "to_number" => of(ColType::Numeric),
            "scale" | "min_scale" | "width_bucket" | "regexp_count" | "regexp_instr"
            | "array_position" | "jsonb_array_length" | "json_array_length" | "num_nonnulls"
            | "num_nulls" => of(ColType::Int4),
            "array_positions" => of(ColType::Array(crate::sql::types::ArrElem::Int4)),
            // array_fill returns an array of its value argument's element type.
            "array_fill" => {
                let elem = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .and_then(|(oid, _)| coltype_of_oid(oid))
                    .and_then(crate::sql::types::ArrElem::from_coltype)
                    .unwrap_or(crate::sql::types::ArrElem::Int4);
                of(ColType::Array(elem))
            }
            "jsonb_typeof"
            | "json_typeof"
            | "json_extract_path_text"
            | "jsonb_extract_path_text" => of(ColType::Text),
            "json_extract_path" => of(ColType::Json),
            "jsonb_extract_path" => of(ColType::Jsonb),
            "__xmlparse_content"
            | "__xmlparse_document"
            | "__xmlelement"
            | "__xmlforest"
            | "xmlconcat"
            | "xmlcomment"
            | "__xmlpi"
            | "__xmlroot" => of(ColType::Xml),
            "__xmlserialize" => args
                .get(1)
                .and_then(|argument| match **argument {
                    Expr::Str(name) => ColType::from_sql_name(name),
                    _ => None,
                })
                .map_or(of(ColType::Text), of),
            "xpath" => of(ColType::Array(crate::sql::types::ArrElem::Xml)),
            "__xmlexists"
            | "xpath_exists"
            | "xml_is_well_formed"
            | "xml_is_well_formed_document"
            | "xml_is_well_formed_content"
            | "is_normalized"
            | "unicode_assigned" => of(ColType::Bool),
            "regexp_substr" => of(ColType::Text),
            "regexp_like" | "nameregexeq" | "nameregexne" | "nameicregexeq" | "nameicregexne"
            | "textregexeq" | "textregexne" | "texticregexeq" | "texticregexne" => {
                of(ColType::Bool)
            }
            "regexp_match" | "regexp_split_to_array" | "string_to_array" => {
                of(ColType::Array(crate::sql::types::ArrElem::Text))
            }
            "format" | "regexp_replace" | "similar_to_escape" | "normalize" | "unicode_version"
            | "unistr" | "casefold" | "to_ascii" | "pg_collation_for" => of(ColType::Text),
            "overlay" | "substr" | "substring" | "reverse" | "btrim" | "ltrim" | "rtrim" => {
                match args
                    .first()
                    .map(|argument| infer_type_res(argument, columns))
                    .transpose()?
                    .map(|resolved| resolved.0)
                {
                    Some(oid::BYTEA) => of(ColType::Bytea),
                    Some(oid::BIT | oid::VARBIT)
                        if matches!(*name, "overlay" | "substr" | "substring") =>
                    {
                        of(ColType::Bit { varying: false })
                    }
                    _ => of(ColType::Text),
                }
            }
            "floor" | "ceil" | "ceiling" | "sign" => {
                let a = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                if a == Some(oid::NUMERIC) {
                    of(ColType::Numeric)
                } else {
                    of(ColType::Float8)
                }
            }
            "round" | "trunc" => {
                if args.len() == 2 {
                    of(ColType::Numeric)
                } else {
                    let a = args
                        .first()
                        .map(|a| infer_type_res(a, columns))
                        .transpose()?
                        .map(|t| t.0);
                    match a {
                        // trunc(macaddr)/trunc(macaddr8) keep their type.
                        Some(oid::MACADDR) if *name == "trunc" => of(ColType::Macaddr),
                        Some(oid::MACADDR8) if *name == "trunc" => of(ColType::Macaddr8),
                        Some(oid::NUMERIC) => of(ColType::Numeric),
                        _ => of(ColType::Float8),
                    }
                }
            }
            "mod" | "gcd" | "lcm" => {
                let a = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| columns.domain_base_type(t.0).map_or(t.0, ColType::oid));
                let b = args
                    .get(1)
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| columns.domain_base_type(t.0).map_or(t.0, ColType::oid));
                // `mod` keeps a numeric operand's type; gcd/lcm are integer-only.
                if *name == "mod" && (a == Some(oid::NUMERIC) || b == Some(oid::NUMERIC)) {
                    of(ColType::Numeric)
                } else if a == Some(oid::INT8) || b == Some(oid::INT8) {
                    of(ColType::Int8)
                } else if *name == "mod" && a == Some(oid::INT2) && b == Some(oid::INT2) {
                    of(ColType::Int2)
                } else {
                    of(ColType::Int4)
                }
            }
            "to_hex" | "to_bin" | "to_oct" | "md5" | "to_char" | "pg_size_pretty" => {
                of(ColType::Text)
            }
            "factorial" => of(ColType::Numeric),
            "bit_length" => of(ColType::Int4),
            "starts_with" => of(ColType::Bool),
            "random" => {
                if args.is_empty() {
                    of(ColType::Float8)
                } else {
                    let mut numeric = false;
                    let mut int8 = false;
                    for arg in args.iter().take(2) {
                        match infer_type_res(arg, columns)?.0 {
                            oid::NUMERIC => numeric = true,
                            oid::INT8 => int8 = true,
                            _ => {}
                        }
                    }
                    if numeric {
                        of(ColType::Numeric)
                    } else if int8 {
                        of(ColType::Int8)
                    } else {
                        of(ColType::Int4)
                    }
                }
            }
            "cbrt" | "sin" | "cos" | "tan" | "cot" | "asin" | "acos" | "atan" | "atan2"
            | "sinh" | "cosh" | "tanh" | "asinh" | "acosh" | "atanh" | "degrees" | "radians"
            | "asind" | "acosd" | "atand" | "atan2d" | "sind" | "cosd" | "tand" | "cotd"
            | "erf" | "erfc" | "gamma" | "lgamma" | "random_normal" | "pi" => of(ColType::Float8),
            "setseed" => of(ColType::Void),
            "bool_and" | "bool_or" | "every" => of(ColType::Bool),
            // PostgreSQL's bit aggregate overload returns bit, including
            // varbit inputs; integer overloads retain their integer width.
            "bit_and" | "bit_or" | "bit_xor" => {
                let input = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .unwrap_or(of(ColType::Int4));
                if matches!(input.0, oid::BIT | oid::VARBIT) {
                    of(ColType::Bit { varying: false })
                } else {
                    input
                }
            }
            // Single-argument variance/stddev mirror the input class: numeric for
            // integer/numeric inputs, double precision for float8 (PostgreSQL's
            // aggregate signatures).
            "var_pop" | "var_samp" | "variance" | "stddev_pop" | "stddev_samp" | "stddev" => {
                let a = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                match a {
                    Some(oid::FLOAT8) | Some(oid::FLOAT4) => of(ColType::Float8),
                    _ => of(ColType::Numeric),
                }
            }
            // The two-argument regression/covariance/correlation aggregates take
            // and return double precision; regr_count returns bigint.
            "corr" | "covar_pop" | "covar_samp" | "regr_slope" | "regr_intercept" | "regr_r2"
            | "regr_avgx" | "regr_avgy" | "regr_sxx" | "regr_syy" | "regr_sxy" => {
                of(ColType::Float8)
            }
            "regr_count" => of(ColType::Int8),
            "string_agg" => {
                if args
                    .first()
                    .map(|argument| infer_type_res(argument, columns))
                    .transpose()?
                    .is_some_and(|resolved| resolved.0 == oid::BYTEA)
                {
                    of(ColType::Bytea)
                } else {
                    of(ColType::Text)
                }
            }
            "xmlagg" => of(ColType::Xml),
            "json_agg"
            | "json_agg_strict"
            | "json_object_agg"
            | "json_object_agg_strict"
            | "json_object_agg_unique"
            | "json_object_agg_unique_strict"
            | "__json_arrayagg_absent_json"
            | "__json_arrayagg_null_json" => of(ColType::Json),
            "jsonb_agg"
            | "jsonb_agg_strict"
            | "jsonb_object_agg"
            | "jsonb_object_agg_strict"
            | "jsonb_object_agg_unique"
            | "jsonb_object_agg_unique_strict"
            | "__json_arrayagg_absent_jsonb"
            | "__json_arrayagg_null_jsonb" => of(ColType::Jsonb),
            "array_agg" => {
                // Element type from the argument; the result is elem[].
                let elem = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .and_then(|(oid, _)| coltype_of_oid(oid))
                    .and_then(crate::sql::types::ArrElem::from_coltype)
                    .unwrap_or(crate::sql::types::ArrElem::Int4);
                of(ColType::Array(elem))
            }
            // Continuous percentiles select float8 or interval; discrete
            // percentiles preserve the ordering input's type.
            "percentile_cont" | "percentile_disc" | "mode" => {
                let input = order_by
                    .first()
                    .map(|order| infer_type_res(order.expression, columns))
                    .transpose()?
                    .and_then(|(oid, _)| coltype_of_oid(oid));
                let result = if *name == "percentile_cont" {
                    Some(if input == Some(ColType::Interval) {
                        ColType::Interval
                    } else {
                        ColType::Float8
                    })
                } else {
                    input
                };
                let array_fraction = args
                    .first()
                    .map(|fraction| infer_type_res(fraction, columns))
                    .transpose()?
                    .and_then(|(oid, _)| coltype_of_oid(oid))
                    .is_some_and(|ctype| matches!(ctype, ColType::Array(_)));
                match result {
                    Some(result) if array_fraction => {
                        crate::sql::types::ArrElem::from_coltype(result)
                            .map(|element| of(ColType::Array(element)))
                            .unwrap_or((oid::UNKNOWN, -2))
                    }
                    Some(result) => of(result),
                    None => (oid::UNKNOWN, -2),
                }
            }
            "extract" => of(ColType::Numeric),
            "date_part" => of(ColType::Float8),
            // Paren-less temporal functions carry a proper type so date/time
            // arithmetic (e.g. `current_date - 1`) type-checks correctly.
            "to_date" => of(ColType::Date),
            "to_timestamp" => of(ColType::Timestamptz),
            "generate_series" => {
                let start = args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .and_then(|(type_oid, _)| coltype_of_oid(type_oid));
                let has_numeric = args.iter().any(|argument| {
                    infer_type_res(argument, columns)
                        .ok()
                        .and_then(|(type_oid, _)| coltype_of_oid(type_oid))
                        == Some(ColType::Numeric)
                });
                let has_int8 = args.iter().any(|argument| {
                    infer_type_res(argument, columns)
                        .ok()
                        .and_then(|(type_oid, _)| coltype_of_oid(type_oid))
                        == Some(ColType::Int8)
                });
                of(crate::sql::eval::generate_series_result_type(
                    start,
                    has_numeric,
                    has_int8,
                ))
            }
            "unnest" => {
                // The element type of the array argument.
                match args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0)
                {
                    Some(o) => match coltype_of_oid(o) {
                        Some(ColType::Array(element)) => of(element.to_coltype()),
                        Some(ColType::Int2Vector) => of(ColType::Int2),
                        Some(ColType::OidVector) => of(ColType::Oid),
                        Some(ColType::Multirange(kind)) => of(ColType::Range(kind)),
                        _ => of(ColType::Text),
                    },
                    None => of(ColType::Text),
                }
            }
            // regexp_matches returns each match's capture groups as text[].
            "regexp_matches" => of(ColType::Array(crate::sql::types::ArrElem::Text)),
            "regexp_split_to_table" | "string_to_table" => of(ColType::Text),
            "generate_subscripts" => of(ColType::Int4),
            "jsonb_object_keys"
            | "json_object_keys"
            | "jsonb_array_elements_text"
            | "json_array_elements_text" => of(ColType::Text),
            "jsonb_array_elements" | "jsonb_path_query" | "jsonb_path_query_tz" => {
                of(ColType::Jsonb)
            }
            "json_array_elements" => of(ColType::Json),
            // The `each` family yields a `(key, value)` composite per member.
            "json_each"
            | "jsonb_each"
            | "json_each_text"
            | "jsonb_each_text"
            | "pg_options_to_table"
            | "aclexplode"
            | "pg_get_sequence_data"
            | "pg_get_publication_tables"
            | "pg_input_error_info"
            | "pg_available_extensions"
            | "pg_available_extension_versions"
            | "_pg_expandarray" => (oid::RECORD, -1),
            "grouping" => of(ColType::Int4),
            "make_date" => of(ColType::Date),
            "make_time" => of(ColType::Time),
            "make_timestamp" => of(ColType::Timestamp),
            "make_timestamptz" => of(ColType::Timestamptz),
            "date" => of(ColType::Date),
            "timestamp" => of(ColType::Timestamp),
            "timestamptz" | "date_add" | "date_subtract" => of(ColType::Timestamptz),
            "time" => of(ColType::Time),
            "timetz" => of(ColType::Timetz),
            "interval" => of(ColType::Interval),
            "isfinite" => of(ColType::Bool),
            name if datetime::is_comparison_function(name) => of(ColType::Bool),
            "date_cmp"
            | "date_cmp_timestamp"
            | "date_cmp_timestamptz"
            | "time_cmp"
            | "timetz_cmp"
            | "timestamp_cmp"
            | "timestamp_cmp_date"
            | "timestamp_cmp_timestamptz"
            | "timestamptz_cmp"
            | "timestamptz_cmp_date"
            | "timestamptz_cmp_timestamp"
            | "interval_cmp"
            | "hashdate"
            | "time_hash"
            | "timetz_hash"
            | "timestamp_hash"
            | "timestamptz_hash"
            | "interval_hash" => of(ColType::Int4),
            "hashdateextended"
            | "time_hash_extended"
            | "timetz_hash_extended"
            | "timestamp_hash_extended"
            | "timestamptz_hash_extended"
            | "interval_hash_extended" => of(ColType::Int8),
            "date_larger" | "date_smaller" | "date_pli" | "date_mii" | "integer_pl_date" => {
                of(ColType::Date)
            }
            "time_larger" | "time_smaller" | "time_pl_interval" | "time_mi_interval"
            | "interval_pl_time" => of(ColType::Time),
            "timetz_larger" | "timetz_smaller" | "timetz_pl_interval" | "timetz_mi_interval"
            | "interval_pl_timetz" => of(ColType::Timetz),
            "timestamp_larger"
            | "timestamp_smaller"
            | "date_pl_interval"
            | "date_mi_interval"
            | "timestamp_pl_interval"
            | "timestamp_mi_interval"
            | "interval_pl_date"
            | "interval_pl_timestamp"
            | "datetime_pl"
            | "timedate_pl" => of(ColType::Timestamp),
            "timestamptz_larger"
            | "timestamptz_smaller"
            | "timestamptz_pl_interval"
            | "timestamptz_mi_interval"
            | "interval_pl_timestamptz"
            | "datetimetz_pl"
            | "timetzdate_pl" => of(ColType::Timestamptz),
            "interval_larger" | "interval_smaller" | "time_mi_time" | "timestamp_mi"
            | "timestamptz_mi" | "interval_um" | "interval_pl" | "interval_mi" | "interval_mul"
            | "mul_d_interval" | "interval_div" => of(ColType::Interval),
            "date_mi" => of(ColType::Int4),
            // Encoding / hashing / bytea manipulation.
            "sha224" | "sha256" | "sha384" | "sha512" | "decode" | "set_byte" | "convert_to"
            | "convert" | "byteain" | "byteasend" | "float8send" | "byteacat" | "bytea_larger"
            | "bytea_smaller" | "bit_send" | "varbit_send" | "bytea" => of(ColType::Bytea),
            "set_bit" => match args
                .first()
                .map(|argument| infer_type_res(argument, columns))
                .transpose()?
                .map(|resolved| resolved.0)
            {
                Some(oid::BIT | oid::VARBIT) => of(ColType::Bit { varying: false }),
                _ => of(ColType::Bytea),
            },
            "encode" | "convert_from" | "byteaout" | "bit_out" | "varbit_out" | "quote_ident"
            | "quote_literal" | "quote_nullable" => of(ColType::Text),
            "get_byte" | "get_bit" | "byteacmp" | "bitcmp" | "varbitcmp" | "hashbytea" | "int4" => {
                of(ColType::Int4)
            }
            "int2" => of(ColType::Int2),
            "int8" | "crc32" | "crc32c" | "hashbyteaextended" => of(ColType::Int8),
            "float8" => of(ColType::Float8),
            "byteaeq" | "byteane" | "bytealt" | "byteale" | "byteagt" | "byteage" | "bytealike"
            | "byteanlike" | "biteq" | "bitne" | "bitlt" | "bitle" | "bitgt" | "bitge"
            | "varbiteq" | "varbitne" | "varbitlt" | "varbitle" | "varbitgt" | "varbitge" => {
                of(ColType::Bool)
            }
            "bit_in" | "bitand" | "bitor" | "bitxor" | "bitnot" | "bitshiftleft"
            | "bitshiftright" => of(ColType::Bit { varying: false }),
            "varbit_in" | "bitcat" => of(ColType::Bit { varying: true }),
            crate::sql::parser::OVERLAPS_PERIODS => of(ColType::Bool),
            "bit_count" => of(ColType::Int8),
            "parse_ident" => of(ColType::Array(crate::sql::types::ArrElem::Text)),
            // date_bin returns the type of its source timestamp (arg 1).
            "date_bin" => {
                let src = args
                    .get(1)
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                if src == Some(oid::TIMESTAMPTZ) {
                    of(ColType::Timestamptz)
                } else {
                    of(ColType::Timestamp)
                }
            }
            "age" if args.len() == 1 && infer_type_res(args[0], columns)?.0 == oid::XID => {
                of(ColType::Int4)
            }
            "age" | "justify_hours" | "justify_days" | "justify_interval" | "make_interval" => {
                of(ColType::Interval)
            }
            // timezone(zone, value) and AT LOCAL preserve timetz, and switch
            // between timestamp with/without time zone for timestamp inputs.
            "timezone" => {
                let arg = args
                    .get(if args.len() == 1 { 0 } else { 1 })
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                match arg {
                    Some(oid::TIMESTAMPTZ) => of(ColType::Timestamp),
                    Some(oid::TIMETZ) => of(ColType::Timetz),
                    _ => of(ColType::Timestamptz),
                }
            }
            "int4range" | "int8range" | "numrange" | "daterange" | "tsrange" | "tstzrange" => of(
                ColType::Range(crate::sql::types::RangeKind::from_name(name).expect("range name")),
            ),
            "int4multirange" | "int8multirange" | "nummultirange" | "datemultirange"
            | "tsmultirange" | "tstzmultirange" => of(ColType::Multirange(
                crate::sql::types::RangeKind::from_multirange_name(name).expect("multirange name"),
            )),
            crate::sql::parser::SIMILAR_TO
            | crate::sql::parser::ROWS_NOT_DISTINCT
            | "isempty"
            | "lower_inc"
            | "upper_inc"
            | "lower_inf"
            | "upper_inf"
            | "range_eq"
            | "range_ne"
            | "range_lt"
            | "range_le"
            | "range_ge"
            | "range_gt"
            | "range_overlaps"
            | "range_contains_elem"
            | "range_contains"
            | "elem_contained_by_range"
            | "range_contained_by"
            | "range_adjacent"
            | "range_before"
            | "range_after"
            | "range_overleft"
            | "range_overright"
            | "multirange_eq"
            | "multirange_ne"
            | "multirange_lt"
            | "multirange_le"
            | "multirange_ge"
            | "multirange_gt"
            | "multirange_overlaps_range"
            | "range_overlaps_multirange"
            | "multirange_overlaps_multirange"
            | "multirange_contains_elem"
            | "multirange_contains_range"
            | "multirange_contains_multirange"
            | "elem_contained_by_multirange"
            | "range_contained_by_multirange"
            | "multirange_contained_by_multirange"
            | "range_contains_multirange"
            | "multirange_contained_by_range"
            | "range_adjacent_multirange"
            | "multirange_adjacent_range"
            | "multirange_adjacent_multirange"
            | "range_before_multirange"
            | "multirange_before_range"
            | "multirange_before_multirange"
            | "range_after_multirange"
            | "multirange_after_range"
            | "multirange_after_multirange"
            | "range_overleft_multirange"
            | "multirange_overleft_range"
            | "multirange_overleft_multirange"
            | "range_overright_multirange"
            | "multirange_overright_range"
            | "multirange_overright_multirange" => of(ColType::Bool),
            "range_cmp" | "multirange_cmp" | "hash_range" | "hash_multirange" => of(ColType::Int4),
            "hash_range_extended" | "hash_multirange_extended" => of(ColType::Int8),
            "int4range_subdiff" | "int8range_subdiff" | "numrange_subdiff"
            | "daterange_subdiff" | "tsrange_subdiff" | "tstzrange_subdiff" => of(ColType::Float8),
            "range_union"
            | "range_intersect"
            | "range_minus"
            | "int4range_canonical"
            | "int8range_canonical"
            | "daterange_canonical" => args
                .first()
                .map(|arg| infer_type_res(arg, columns))
                .transpose()?
                .unwrap_or((oid::UNKNOWN, -1)),
            "multirange_union" | "multirange_intersect" | "multirange_minus" | "multirange" => {
                match args
                    .first()
                    .map(|arg| infer_type_res(arg, columns))
                    .transpose()?
                    .and_then(|resolved| coltype_of_oid(resolved.0))
                {
                    Some(ColType::Range(kind)) => of(ColType::Multirange(kind)),
                    Some(ColType::Multirange(kind)) => of(ColType::Multirange(kind)),
                    _ => (oid::UNKNOWN, -1),
                }
            }
            "range_merge" => {
                // Same range type as its arguments.
                match args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0)
                {
                    Some(o) if is_range_oid(o) => (o, -1),
                    Some(o) => match coltype_of_oid(o) {
                        Some(ColType::Multirange(kind)) => (ColType::Range(kind).oid(), -1),
                        _ => (oid::TEXT, -1),
                    },
                    _ => (oid::TEXT, -1),
                }
            }
            "range_agg" | "range_intersect_agg" => match args
                .first()
                .map(|a| infer_type_res(a, columns))
                .transpose()?
                .and_then(|t| coltype_of_oid(t.0))
            {
                Some(ColType::Range(kind)) if *name == "range_agg" => of(ColType::Multirange(kind)),
                Some(ColType::Range(kind)) => of(ColType::Range(kind)),
                Some(ColType::Multirange(kind)) => of(ColType::Multirange(kind)),
                _ => (oid::UNKNOWN, -1),
            },
            "lower" | "upper" => {
                // A range argument yields its element type; otherwise text.
                match args
                    .first()
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0)
                {
                    Some(o) => match coltype_of_oid(o) {
                        Some(ColType::Range(kind)) | Some(ColType::Multirange(kind)) => {
                            of(kind.elem_type())
                        }
                        _ => (oid::TEXT, -1),
                    },
                    None => (oid::TEXT, -1),
                }
            }
            "current_date" => of(ColType::Date),
            "pg_is_in_recovery" | "pg_jit_available" | "pg_reload_conf" => of(ColType::Bool),
            // The identifier-returning functions are `name`-typed in PostgreSQL.
            "current_user" | "session_user" | "user" | "current_role" | "current_schema"
            | "current_database" | "current_catalog" => of(ColType::Name),
            // current_setting(name [, missing_ok]) returns the value as text.
            "current_setting" | "set_config" => of(ColType::Text),
            "acldefault" | "pg_get_acl" => of(ColType::Array(crate::sql::types::ArrElem::AclItem)),
            "current_time" => of(ColType::Timetz),
            "localtime" => of(ColType::Time),
            "localtimestamp" => of(ColType::Timestamp),
            "now"
            | "current_timestamp"
            | "transaction_timestamp"
            | "statement_timestamp"
            | "clock_timestamp" => of(ColType::Timestamptz),
            // Sequence functions return bigint.
            "nextval" | "currval" | "lastval" | "setval" => of(ColType::Int8),
            "date_trunc" => {
                // A date resolves through PostgreSQL's preferred timestamptz
                // overload; timestamp and interval keep their own families.
                let a = args
                    .get(1)
                    .map(|a| infer_type_res(a, columns))
                    .transpose()?
                    .map(|t| t.0);
                match a {
                    Some(oid::DATE | oid::TIMESTAMPTZ) => of(ColType::Timestamptz),
                    Some(oid::INTERVAL) => of(ColType::Interval),
                    _ => of(ColType::Timestamp),
                }
            }
            // The remaining implemented functions (trim family, substr, replace,
            // repeat, reverse, left, right, concat[_ws], initcap, chr, ...) and
            // any not-yet-modeled function default to text.
            _ => (oid::TEXT, -1),
        },
    })
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod temporary_shape_tests {
    use super::*;

    #[test]
    fn repeated_metadata_probes_reclaim_shapes_without_invalidating_outer_handles() {
        init_record_shapes(1);
        reset_record_shapes();
        let mut budget = crate::mem::budget::Budget::new(512 << 10);
        let arena =
            crate::mem::arena::Arena::new(&mut budget, "metadata shapes", 512 << 10).unwrap();
        let field = RecordShapeField {
            name: crate::util::StackStr::from_str("preserved"),
            ctype: ColType::Int4,
            type_oid: oid::INT4,
            type_mod: -1,
            collation: crate::sql::ast::Collation::None,
            nested: -1,
        };
        let outer = register_record_shape(&[field], &arena).unwrap();
        let before = arena.used();
        crate::mem::guard::forbid_alloc(|| {
            for attempt in 0..512 {
                let result = arena
                    .with_remaining_region(|scratch| {
                        with_temporary_record_shapes(|| {
                            for _ in 1..MAX_TRANSIENT_SHAPES {
                                assert!(register_record_shape(&[field], scratch).is_some());
                            }
                            assert!(register_record_shape(&[field], scratch).is_none());
                            if attempt % 2 == 0 { Ok(()) } else { Err(()) }
                        })
                    })
                    .unwrap();
                assert_eq!(result.is_ok(), attempt % 2 == 0);
                assert_eq!(arena.used(), before);
                assert_eq!(
                    record_shape_field(outer, "preserved"),
                    Some((ColType::Int4, -1))
                );
                assert!(record_shape_field(outer + 1, "preserved").is_none());
            }
        });
    }
}
