//! Bounded reverse type dependencies used by ALTER DOMAIN validation.

use super::relation_row_types::RowTypeRelation;
use super::type_identities::TypeCreation;
use super::type_names::NamedTypeSlot;
use super::type_references::{CatalogOrigin, TypeIdentity};
use super::{ColType, SqlName, Storage, TableDef, TypeCatalog, TypeReference, UserTypeName};
use crate::mem::arena::Arena;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql_err;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Usage {
    Unrelated,
    Value,
    Container,
}

#[derive(Clone, Copy)]
enum SourceKey {
    /// A domain or composite type, with the definition version the graph saw.
    Catalog {
        identity: TypeIdentity,
        version: u64,
        base: ColType,
    },
    /// A table's or view's row type, which its relation owns. It only ever
    /// holds the domain inside its fields.
    Relation,
}

#[derive(Clone, Copy)]
struct Source {
    key: SourceKey,
    usage: Usage,
}

#[derive(Clone, Copy)]
struct Edge {
    dependent: usize,
    container: bool,
    next: Option<usize>,
}

/// A relation field whose type is a named type, gathered before the type
/// catalog is locked: reading a view's columns resolves their types.
#[derive(Clone, Copy)]
struct RelationField {
    relation: usize,
    parent: UserTypeName,
    declared: ColType,
}

/// The type whose stored uses the graph classifies.
#[derive(Clone, Copy)]
pub(crate) enum TypeUseRoot {
    /// A domain gaining a constraint: columns holding its values directly are
    /// validated, and any other stored use refuses the change.
    Domain(usize),
    /// A composite type changing an attribute's type: any stored use refuses
    /// the change.
    Composite(usize),
}

pub(crate) struct DomainValidationDependencies<'arena> {
    origin: CatalogOrigin,
    database: super::DatabaseOid,
    name: SqlName,
    root: TypeUseRoot,
    nodes: Nodes<'arena>,
    sources: &'arena [Option<Source>],
}

fn not_visible_target() -> SqlError {
    sql_err!(sqlstate::UNDEFINED_OBJECT, "type use target is not visible")
}

fn full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "domain dependency graph exceeds the statement arena"
    )
}

/// Graph positions: domains, then composite types, then relation row types.
#[derive(Clone, Copy)]
struct Nodes<'arena> {
    domains: usize,
    composites: usize,
    relations: &'arena [Option<TypeCreation>],
}

impl Nodes<'_> {
    fn count(self) -> Option<usize> {
        self.domains
            .checked_add(self.composites)?
            .checked_add(self.relations.len())
    }

    fn catalog_slot(self, position: usize) -> NamedTypeSlot {
        if position < self.domains {
            NamedTypeSlot::Domain(position)
        } else {
            NamedTypeSlot::Composite(position - self.domains)
        }
    }

    /// The node `name` is bound to with its source, or `None` when no domain
    /// is reached through the type: a base type, enum or `information_schema`
    /// domain.
    fn resolve<'s>(
        self,
        catalog: &TypeCatalog,
        sources: &'s [Option<Source>],
        name: UserTypeName,
        transaction: u32,
    ) -> Result<Option<(usize, &'s Source)>, SqlError> {
        let not_visible = || {
            sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "domain dependency source is not visible"
            )
        };
        if let Some(creation) = name.relation_row_type_creation() {
            let relation = self
                .relations
                .iter()
                .position(|candidate| *candidate == Some(creation))
                .ok_or_else(not_visible)?;
            let position = self.domains + self.composites + relation;
            return Ok(Some((
                position,
                sources[position].as_ref().ok_or_else(not_visible)?,
            )));
        }
        let Some(reference) = TypeReference::catalog_source(name)? else {
            return Ok(None);
        };
        let source = catalog
            .resolve_source_reference(reference, super::current_database(), transaction)?
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "domain dependency source no longer exists"
                )
            })?;
        let position = match source.identity.slot() {
            NamedTypeSlot::Domain(slot) => slot,
            NamedTypeSlot::Composite(slot) => self.domains + slot,
            NamedTypeSlot::Enum(_) => return Ok(None),
        };
        let selected = sources
            .get(position)
            .and_then(Option::as_ref)
            .ok_or_else(not_visible)?;
        let SourceKey::Catalog {
            identity, version, ..
        } = selected.key
        else {
            return Err(not_visible());
        };
        if identity != source.identity {
            return Err(sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "domain dependency source has been replaced"
            ));
        }
        if version != catalog.type_definition_version(source.identity.slot(), transaction) {
            return Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "type definition changed while preparing domain validation"
            ));
        }
        Ok(Some((position, selected)))
    }
}

struct Builder<'catalog, 'scratch> {
    catalog: &'catalog TypeCatalog,
    transaction: u32,
    nodes: Nodes<'scratch>,
    sources: &'scratch [Option<Source>],
    heads: &'scratch mut [Option<usize>],
    edges: &'scratch mut [Option<Edge>],
    used: usize,
}

impl Builder<'_, '_> {
    fn link(
        &mut self,
        parent: UserTypeName,
        dependent: usize,
        declared: ColType,
        field: bool,
    ) -> Result<(), SqlError> {
        let Some((parent, selected)) =
            self.nodes
                .resolve(self.catalog, self.sources, parent, self.transaction)?
        else {
            return Ok(());
        };
        let container = field
            || match selected.key {
                SourceKey::Catalog { base, .. } => declared != base,
                SourceKey::Relation => true,
            };
        let edge = self.edges.get_mut(self.used).ok_or_else(full)?;
        *edge = Some(Edge {
            dependent,
            container,
            next: self.heads[parent],
        });
        self.heads[parent] = Some(self.used);
        self.used += 1;
        Ok(())
    }
}

impl Storage {
    /// Calls `visit` with each field of `relation`'s row type whose type is a
    /// named type.
    fn visit_relation_fields(
        &self,
        relation: RowTypeRelation,
        transaction: u32,
        mut visit: impl FnMut(UserTypeName, ColType) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        match relation {
            RowTypeRelation::Table(slot) => {
                for column in self.table_def(slot, transaction).columns() {
                    if let Some(parent) = column.user_type {
                        visit(parent, column.ctype)?;
                    }
                }
            }
            RowTypeRelation::View(slot) => {
                let (_, count) = self.view_column_shape(slot, transaction);
                for position in 0..count {
                    let Some(declared) =
                        self.view_column(slot, transaction, position)
                            .and_then(|(_, column)| {
                                self.routine_result_for_oid(column.oid(), transaction)
                            })
                    else {
                        continue;
                    };
                    if let Some(parent) = declared.user_type {
                        visit(parent, declared.ctype)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn domain_validation_dependencies<'arena>(
        &self,
        root: TypeUseRoot,
        transaction: u32,
        arena: &'arena Arena,
    ) -> Result<DomainValidationDependencies<'arena>, SqlError> {
        let tables = self.table_count();
        let relations = arena
            .alloc_slice_with(tables + self.view_count(), |position| {
                let relation = if position < tables {
                    self.table_slot_visible_to(position, transaction)
                        .then_some(RowTypeRelation::Table(position))
                } else {
                    self.view_slot_visible_to(position - tables, transaction)
                        .then_some(RowTypeRelation::View(position - tables))
                };
                relation.map(|relation| self.relation_row_type_creation(relation))
            })
            .map_err(|_| full())?;
        let relation_at = |position: usize| {
            if position < tables {
                RowTypeRelation::Table(position)
            } else {
                RowTypeRelation::View(position - tables)
            }
        };
        let mut field_count = 0usize;
        for (position, creation) in relations.iter().enumerate() {
            if creation.is_some() {
                self.visit_relation_fields(relation_at(position), transaction, |_, _| {
                    field_count = field_count.checked_add(1).ok_or_else(full)?;
                    Ok(())
                })?;
            }
        }
        let catalog = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        let nodes = Nodes {
            domains: catalog.domains.len(),
            composites: catalog.composites.len(),
            relations,
        };
        let count = nodes.count().ok_or_else(full)?;
        let sources = arena
            .alloc_slice_with(count, |_| None)
            .map_err(|_| full())?;
        let scratch = arena.mark();
        let heads = arena
            .alloc_slice_with(count, |_| None)
            .map_err(|_| full())?;
        let fields = arena
            .alloc_slice_with(field_count, |_| None)
            .map_err(|_| full())?;
        let mut gathered = 0usize;
        drop(catalog);
        for (position, creation) in relations.iter().enumerate() {
            if creation.is_none() {
                continue;
            }
            self.visit_relation_fields(relation_at(position), transaction, |parent, declared| {
                *fields.get_mut(gathered).ok_or_else(|| {
                    sql_err!(
                        sqlstate::SERIALIZATION_FAILURE,
                        "relation definitions changed while preparing domain validation"
                    )
                })? = Some(RelationField {
                    relation: nodes.domains + nodes.composites + position,
                    parent,
                    declared,
                });
                gathered += 1;
                Ok(())
            })?;
        }
        let catalog = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        if catalog.domains.len() != nodes.domains || catalog.composites.len() != nodes.composites {
            return Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "type catalog changed while preparing domain validation"
            ));
        }
        let mut edges_needed = gathered;
        for (position, selected) in sources.iter_mut().enumerate() {
            if position
                .checked_sub(nodes.domains + nodes.composites)
                .is_some_and(|relation| relations[relation].is_some())
            {
                *selected = Some(Source {
                    key: SourceKey::Relation,
                    usage: Usage::Unrelated,
                });
                continue;
            }
            if position >= nodes.domains + nodes.composites {
                continue;
            }
            let slot = nodes.catalog_slot(position);
            let Some(source) = catalog
                .type_snapshot(slot, transaction)?
                .filter(|source| source.identity.database() == super::current_database())
            else {
                continue;
            };
            *selected = Some(Source {
                key: SourceKey::Catalog {
                    identity: source.identity,
                    version: catalog.type_definition_version(slot, transaction),
                    base: source.base,
                },
                usage: Usage::Unrelated,
            });
            let edges = match slot {
                NamedTypeSlot::Domain(slot) => {
                    let definition = catalog.domains[slot].definition_for(transaction);
                    usize::from(definition.base_domain.is_some())
                        + usize::from(definition.base_user_type.is_some())
                }
                NamedTypeSlot::Composite(slot) => catalog.composites[slot]
                    .definition_for(transaction)
                    .active_fields()
                    .filter(|field| field.user_type.is_some())
                    .count(),
                NamedTypeSlot::Enum(_) => unreachable!(),
            };
            edges_needed = edges_needed.checked_add(edges).ok_or_else(full)?;
        }
        let edges = arena
            .alloc_slice_with(edges_needed, |_| None)
            .map_err(|_| full())?;
        // Discovery and a possible Value-to-Container upgrade bound each source to two queue entries.
        let queue = arena
            .alloc_slice_with(count.checked_mul(2).ok_or_else(full)?, |_| 0usize)
            .map_err(|_| full())?;
        {
            let mut builder = Builder {
                catalog: &catalog,
                transaction,
                nodes,
                sources,
                heads,
                edges,
                used: 0,
            };
            for (slot, source) in sources.iter().enumerate().take(nodes.domains) {
                if source.is_none() {
                    continue;
                }
                let definition = catalog.domains[slot].definition_for(transaction);
                for parent in [definition.base_domain, definition.base_user_type]
                    .into_iter()
                    .flatten()
                {
                    builder.link(parent, slot, definition.base, false)?;
                }
            }
            for (slot, source) in sources
                .iter()
                .enumerate()
                .take(nodes.domains + nodes.composites)
                .skip(nodes.domains)
            {
                if source.is_none() {
                    continue;
                }
                let definition =
                    catalog.composites[slot - nodes.domains].definition_for(transaction);
                for field in definition.active_fields() {
                    if let Some(parent) = field.user_type {
                        builder.link(parent, slot, field.ctype, true)?;
                    }
                }
            }
            for field in fields[..gathered].iter().flatten() {
                builder.link(field.parent, field.relation, field.declared, true)?;
            }
        }
        let (position, name) = match root {
            TypeUseRoot::Domain(slot) if slot < nodes.domains => {
                (slot, catalog.domains[slot].definition_for(transaction).name)
            }
            TypeUseRoot::Composite(slot) if slot < nodes.composites => (
                nodes.domains + slot,
                catalog.composites[slot].definition_for(transaction).name,
            ),
            _ => return Err(not_visible_target()),
        };
        sources[position]
            .as_mut()
            .ok_or_else(not_visible_target)?
            .usage = Usage::Value;
        let mut pending = 1;
        let mut next = 0;
        queue[0] = position;
        while next < pending {
            let source = queue[next];
            next += 1;
            let usage = sources[source].expect("queued type source").usage;
            let mut edge = heads[source];
            while let Some(position) = edge {
                let dependency = edges[position].expect("linked type dependency");
                let wanted = if dependency.container || usage == Usage::Container {
                    Usage::Container
                } else {
                    Usage::Value
                };
                let dependent = sources[dependency.dependent]
                    .as_mut()
                    .expect("visible dependent source");
                if dependent.usage == Usage::Unrelated
                    || (dependent.usage == Usage::Value && wanted == Usage::Container)
                {
                    dependent.usage = wanted;
                    *queue.get_mut(pending).ok_or_else(full)? = dependency.dependent;
                    pending += 1;
                }
                edge = dependency.next;
            }
        }
        // SAFETY: only sources and the relation stamps escape; both precede
        // the mark. The adjacency lists, gathered fields and work queue are no
        // longer read after classification.
        unsafe { arena.rewind_to(scratch) };
        Ok(DomainValidationDependencies {
            origin: self.catalog_sources.origin(),
            database: super::current_database(),
            name,
            root,
            nodes,
            sources,
        })
    }
}

impl DomainValidationDependencies<'_> {
    pub(crate) fn columns(
        &self,
        storage: &Storage,
        definition: &TableDef,
        transaction: u32,
    ) -> Result<[bool; super::MAX_COLUMNS], SqlError> {
        if storage.catalog_sources.origin() != self.origin
            || super::current_database() != self.database
        {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "domain dependency graph belongs to different storage or database"
            ));
        }
        let catalog = storage
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        let mut affected = [false; super::MAX_COLUMNS];
        for (column, definition_column) in definition.columns().iter().enumerate() {
            let Some(name) = definition_column.user_type else {
                continue;
            };
            let Some((_, selected)) =
                self.nodes
                    .resolve(&catalog, self.sources, name, transaction)?
            else {
                continue;
            };
            let contained = match (self.root, selected.key) {
                (TypeUseRoot::Domain(_), SourceKey::Catalog { base, .. }) => {
                    selected.usage == Usage::Container
                        || (selected.usage == Usage::Value && definition_column.ctype != base)
                }
                (TypeUseRoot::Composite(_), _) | (_, SourceKey::Relation) => {
                    selected.usage != Usage::Unrelated
                }
            };
            if contained {
                return Err(sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "cannot alter type \"{}\" because column \"{}.{}\" uses it",
                    self.name.as_str(),
                    definition.name.as_str(),
                    definition_column.name.as_str()
                ));
            }
            affected[column] = selected.usage == Usage::Value;
        }
        Ok(affected)
    }
}
