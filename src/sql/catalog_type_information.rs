//! Type reports over the same selected catalogs as the other information schema views.
//! Source: https://github.com/postgres/postgres/blob/REL_18_6/src/backend/catalog/information_schema.sql

use super::information::{self, ScalarMetadata};
use super::view_rows::{CatalogRow, Index, NamespaceJoin, Output};
use super::views::{Base, Read};
use super::{Arena, Datum, SqlError, Storage, SynthTable, routines, text};
use crate::sql::eval::{CatalogAccess, sqlstate};
use crate::sql::types::{ColType, TypeMod, oid};
use crate::{sql_err, stack_format};

struct TypeCatalog<'a> {
    namespaces: Index<'a>,
    types: Index<'a>,
}

#[derive(Clone, Copy)]
enum DomainVisibility {
    DomainUsage,
    BaseOwner,
}

impl<'a> TypeCatalog<'a> {
    fn new(
        storage: &Storage,
        transaction: u32,
        read: Read,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        Ok(Self {
            namespaces: Index::oid(
                read.base(storage, Base::Namespace, transaction, arena)?,
                arena,
            )?,
            types: Index::oid(read.base(storage, Base::Type, transaction, arena)?, arena)?,
        })
    }

    fn types_with_namespaces(&self) -> Result<NamespaceJoin<'_, 'a>, SqlError> {
        NamespaceJoin::new(&self.types, &self.namespaces, "typnamespace")
    }

    fn visible_domains(
        &self,
        storage: &Storage,
        transaction: u32,
        visibility: DomainVisibility,
        arena: &'a Arena,
        mut visit: impl FnMut(
            CatalogRow<'a>,
            CatalogRow<'a>,
            CatalogRow<'a>,
            CatalogRow<'a>,
        ) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        let types = self.types_with_namespaces()?;
        let catalog = crate::sql::query::storage_catalog(storage, arena, transaction);
        for values in self.types.table.rows {
            let domain = CatalogRow {
                definition: self.types.table.def,
                values,
            };
            if domain.character("typtype")? != b'd' {
                continue;
            }
            if matches!(visibility, DomainVisibility::DomainUsage)
                && !information::type_is_visible(
                    storage,
                    transaction,
                    &catalog,
                    domain.integer("typowner")?,
                    domain.integer("oid")?,
                )?
            {
                continue;
            }
            for namespace in self
                .namespaces
                .matching((domain.integer("typnamespace")? as u32, 0))
            {
                let namespace = CatalogRow {
                    definition: self.namespaces.table.def,
                    values: namespace,
                };
                for (base, base_namespace) in
                    types.joined(Some((domain.integer("typbasetype")? as u32, 0)))
                {
                    if matches!(visibility, DomainVisibility::BaseOwner)
                        && !information::owner_is_enabled(
                            storage,
                            transaction,
                            base.integer("typowner")?,
                        )
                    {
                        continue;
                    }
                    visit(domain, namespace, base, base_namespace)?;
                }
            }
        }
        Ok(())
    }
}

fn collation_fields<'a>(
    collation: Option<(CatalogRow<'a>, CatalogRow<'a>)>,
    database: Datum<'a>,
) -> Result<[Datum<'a>; 3], SqlError> {
    match collation {
        Some((collation, namespace)) => Ok([
            database,
            namespace.get("nspname")?,
            collation.get("collname")?,
        ]),
        None => Ok([Datum::Null; 3]),
    }
}

fn named_collations<'join, 'a>(
    collations: &'join NamespaceJoin<'_, 'a>,
    oid: i32,
) -> impl Iterator<Item = Option<(CatalogRow<'a>, CatalogRow<'a>)>> + 'join {
    collations.left(Some((oid as u32, 0)), |collation, namespace| {
        !matches!(
            (namespace.get("nspname"), collation.get("collname")),
            (Ok(Datum::Text("pg_catalog")), Ok(Datum::Text("default")))
        )
    })
}

fn scalar<'a>(
    storage: &Storage,
    transaction: u32,
    oid: i32,
    modifier: i32,
    arena: &'a Arena,
) -> Result<([Datum<'a>; 2], [Datum<'a>; 5]), SqlError> {
    let metadata = ScalarMetadata::new(
        oid,
        modifier,
        storage
            .current_database_encoding(transaction)
            .maximum_character_bytes(),
    )?;
    let interval = if oid == oid::INTERVAL {
        super::information_schema_interval_type(TypeMod::decode(ColType::Interval, modifier))
            .map(|value| text(value.as_str(), arena))
            .transpose()?
            .unwrap_or(Datum::Null)
    } else {
        Datum::Null
    };
    Ok((
        [metadata.character_length, metadata.octet_length]
            .map(|value| value.map_or(Datum::Null, Datum::Int4)),
        [
            metadata.precision.map_or(Datum::Null, Datum::Int4),
            metadata.radix.map_or(Datum::Null, Datum::Int4),
            metadata.scale.map_or(Datum::Null, Datum::Int4),
            metadata.datetime_precision.map_or(Datum::Null, Datum::Int4),
            interval,
        ],
    ))
}

fn ordinal<'a>(number: i32, arena: &'a Arena) -> Result<Datum<'a>, SqlError> {
    text(stack_format!(16, "{}", number).as_str(), arena)
}

pub(super) fn character_sets<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let databases = read.base(storage, Base::Database, transaction, arena)?;
    let namespaces = Index::oid(
        read.base(storage, Base::Namespace, transaction, arena)?,
        arena,
    )?;
    let collations = read.base(storage, Base::Collation, transaction, arena)?;
    let current = storage.current_database_name(transaction);
    let encoding = storage.current_database_encoding(transaction).name();
    let mut selected = None;
    for values in databases.rows {
        let database = CatalogRow {
            definition: databases.def,
            values,
        };
        if database.string("datname")? != current.as_str() {
            continue;
        }
        selected.get_or_insert((None, None));
        for values in collations.rows {
            let collation = CatalogRow {
                definition: collations.def,
                values,
            };
            if collation.get("collcollate")?.is_null()
                || collation.get("collctype")?.is_null()
                || collation.get("collcollate")? != database.get("datcollate")?
                || collation.get("collctype")? != database.get("datctype")?
            {
                continue;
            }
            let name = collation.string("collname")?;
            for values in namespaces.matching((collation.integer("collnamespace")? as u32, 0)) {
                let namespace = CatalogRow {
                    definition: namespaces.table.def,
                    values,
                };
                let preferred = |previous: &str| {
                    (core::cmp::Reverse(name.chars().count()), name)
                        < (core::cmp::Reverse(previous.chars().count()), previous)
                };
                if selected.and_then(|(name, _)| name).is_none_or(preferred) {
                    selected = Some((Some(name), Some(namespace.get("nspname")?)));
                }
            }
        }
    }
    let mut output = Output::new(arena);
    if let Some((name, namespace)) = selected {
        output.push(&[
            Datum::Null,
            Datum::Null,
            text(encoding, arena)?,
            text(if encoding == "UTF8" { "UCS" } else { encoding }, arena)?,
            text(encoding, arena)?,
            text(current.as_str(), arena)?,
            namespace.unwrap_or(Datum::Null),
            name.map_or(Datum::Null, Datum::Text),
        ])?;
    }
    output.finish("character_sets", true)
}

fn visible_attributes<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    types: &TypeCatalog<'a>,
    composite_only: bool,
    arena: &'a Arena,
    mut visit: impl FnMut(CatalogRow<'a>, CatalogRow<'a>, CatalogRow<'a>, i32) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let attributes = read.base(storage, Base::Attribute, transaction, arena)?;
    let classes = Index::oid(read.base(storage, Base::Class, transaction, arena)?, arena)?;
    let catalog = crate::sql::query::storage_catalog(storage, arena, transaction);
    for values in attributes.rows {
        let attribute = CatalogRow {
            definition: attributes.def,
            values,
        };
        let number = attribute.integer("attnum")?;
        if number <= 0 || attribute.boolean("attisdropped")? {
            continue;
        }
        for values in classes.matching((attribute.integer("attrelid")? as u32, 0)) {
            let class = CatalogRow {
                definition: classes.table.def,
                values,
            };
            let kind = class.character("relkind")?;
            let visible = match kind {
                b'c' => information::type_is_visible(
                    storage,
                    transaction,
                    &catalog,
                    class.integer("relowner")?,
                    class.integer("reltype")?,
                )?,
                b'r' | b'v' | b'f' | b'p' if !composite_only => {
                    information::table_column_is_visible(
                        storage,
                        transaction,
                        &catalog,
                        class,
                        i16::try_from(number).map_err(|_| {
                            sql_err!(
                                sqlstate::INTERNAL_ERROR,
                                "catalog attribute number is out of range"
                            )
                        })?,
                    )?
                }
                _ => false,
            };
            if !visible {
                continue;
            }
            let namespace_oid = class.integer("relnamespace")?;
            if kind != b'c' && catalog.is_other_temporary_namespace(namespace_oid) {
                continue;
            }
            for values in types.namespaces.matching((namespace_oid as u32, 0)) {
                let namespace = CatalogRow {
                    definition: types.namespaces.table.def,
                    values,
                };
                visit(attribute, class, namespace, number)?;
            }
        }
    }
    Ok(())
}

pub(super) fn attributes<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let catalog = TypeCatalog::new(storage, transaction, read, arena)?;
    let types = catalog.types_with_namespaces()?;
    let collation_catalog = Index::oid(
        read.base(storage, Base::Collation, transaction, arena)?,
        arena,
    )?;
    let collations = NamespaceJoin::new(&collation_catalog, &catalog.namespaces, "collnamespace")?;
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    visible_attributes(
        storage,
        transaction,
        read,
        &catalog,
        true,
        arena,
        |attribute, class, namespace, number| {
            let attribute_type = attribute.integer("atttypid")?;
            for (ty, type_namespace) in types.joined(Some((attribute_type as u32, 0))) {
                let domain = ty.character("typtype")? == b'd';
                let (base, modifier) = if domain {
                    (ty.integer("typbasetype")?, ty.integer("typtypmod")?)
                } else {
                    (attribute_type, attribute.integer("atttypmod")?)
                };
                let (character, scalar) = scalar(storage, transaction, base, modifier, arena)?;
                let nullable =
                    !(attribute.boolean("attnotnull")? || (domain && ty.boolean("typnotnull")?));
                for collation in named_collations(&collations, attribute.integer("attcollation")?) {
                    let collation = collation_fields(collation, database)?;
                    output.push(&[
                        database,
                        namespace.get("nspname")?,
                        class.get("relname")?,
                        attribute.get("attname")?,
                        Datum::Int4(number),
                        Datum::Null, // Standalone composite attributes have no default expressions.
                        text(if nullable { "YES" } else { "NO" }, arena)?,
                        information::data_type(ty, type_namespace, arena)?,
                        character[0],
                        character[1],
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        collation[0],
                        collation[1],
                        collation[2],
                        scalar[0],
                        scalar[1],
                        scalar[2],
                        scalar[3],
                        scalar[4],
                        Datum::Null,
                        database,
                        type_namespace.get("nspname")?,
                        ty.get("typname")?,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        ordinal(number, arena)?,
                        text("NO", arena)?,
                    ])?;
                }
            }
            Ok(())
        },
    )?;
    output.finish("attributes", true)
}

pub(super) fn user_defined_types<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let classes = read.base(storage, Base::Class, transaction, arena)?;
    let catalog = TypeCatalog::new(storage, transaction, read, arena)?;
    let privileges = crate::sql::query::storage_catalog(storage, arena, transaction);
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    for values in classes.rows {
        let class = CatalogRow {
            definition: classes.def,
            values,
        };
        if class.character("relkind")? != b'c' {
            continue;
        }
        let oid = class.integer("reltype")?;
        for values in catalog.types.matching((oid as u32, 0)) {
            let ty = CatalogRow {
                definition: catalog.types.table.def,
                values,
            };
            if !information::type_is_visible(
                storage,
                transaction,
                &privileges,
                ty.integer("typowner")?,
                oid,
            )? {
                continue;
            }
            for namespace in catalog
                .namespaces
                .matching((class.integer("relnamespace")? as u32, 0))
            {
                let namespace = CatalogRow {
                    definition: catalog.namespaces.table.def,
                    values: namespace,
                };
                let mut fields = [Datum::Null; 29];
                fields[..5].copy_from_slice(&[
                    database,
                    namespace.get("nspname")?,
                    class.get("relname")?,
                    text("STRUCTURED", arena)?,
                    text("YES", arena)?,
                ]);
                output.push(&fields)?;
            }
        }
    }
    output.finish("user_defined_types", true)
}

pub(super) fn domains<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let catalog = TypeCatalog::new(storage, transaction, read, arena)?;
    let collation_catalog = Index::oid(
        read.base(storage, Base::Collation, transaction, arena)?,
        arena,
    )?;
    let collations = NamespaceJoin::new(&collation_catalog, &catalog.namespaces, "collnamespace")?;
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    catalog.visible_domains(
        storage,
        transaction,
        DomainVisibility::DomainUsage,
        arena,
        |domain, namespace, base, base_namespace| {
            let data_type = if domain.integer("typelem")? != 0 && domain.integer("typlen")? == -1 {
                text("ARRAY", arena)?
            } else {
                type_name(base, base_namespace, arena)?
            };
            let (character, scalar) = scalar(
                storage,
                transaction,
                base.integer("oid")?,
                domain.integer("typtypmod")?,
                arena,
            )?;
            for collation in named_collations(&collations, domain.integer("typcollation")?) {
                let collation = collation_fields(collation, database)?;
                output.push(&[
                    database,
                    namespace.get("nspname")?,
                    domain.get("typname")?,
                    data_type,
                    character[0],
                    character[1],
                    Datum::Null,
                    Datum::Null,
                    Datum::Null,
                    collation[0],
                    collation[1],
                    collation[2],
                    scalar[0],
                    scalar[1],
                    scalar[2],
                    scalar[3],
                    scalar[4],
                    Datum::Null,
                    domain.get("typdefault")?,
                    database,
                    base_namespace.get("nspname")?,
                    base.get("typname")?,
                    Datum::Null,
                    Datum::Null,
                    Datum::Null,
                    Datum::Null,
                    text("1", arena)?,
                ])?;
            }
            Ok(())
        },
    )?;
    output.finish("domains", true)
}

pub(super) fn domain_udt_usage<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let catalog = TypeCatalog::new(storage, transaction, read, arena)?;
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    catalog.visible_domains(
        storage,
        transaction,
        DomainVisibility::BaseOwner,
        arena,
        |domain, namespace, base, base_namespace| {
            output.push(&[
                database,
                base_namespace.get("nspname")?,
                base.get("typname")?,
                database,
                namespace.get("nspname")?,
                domain.get("typname")?,
            ])
        },
    )?;
    output.finish("domain_udt_usage", true)
}

fn type_name<'a>(
    ty: CatalogRow<'a>,
    namespace: CatalogRow<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if namespace.string("nspname")? != "pg_catalog" {
        return text("USER-DEFINED", arena);
    }
    match crate::sql::exec::builtin_type_name_fixed(ty.integer("oid")?) {
        Some(name) => text(name.as_str(), arena),
        None => ty.get("typname"),
    }
}

#[derive(Clone, Copy)]
struct Descriptor<'a> {
    schema: Datum<'a>,
    name: Datum<'a>,
    kind: &'static str,
    number: Option<i32>,
    oid: i32,
    collation: i32,
}

fn visible_descriptors<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    catalog: &TypeCatalog<'a>,
    arena: &'a Arena,
    mut visit: impl FnMut(Descriptor<'a>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let types = catalog.types_with_namespaces()?;
    visible_attributes(
        storage,
        transaction,
        read,
        catalog,
        false,
        arena,
        |attribute, class, namespace, number| {
            let composite = class.character("relkind")? == b'c';
            let oid = attribute.integer("atttypid")?;
            if types.joined(Some((oid as u32, 0))).next().is_some() {
                visit(Descriptor {
                    schema: namespace.get("nspname")?,
                    name: class.get("relname")?,
                    kind: if composite {
                        "USER-DEFINED TYPE"
                    } else {
                        "TABLE"
                    },
                    number: Some(number),
                    oid,
                    collation: attribute.integer("attcollation")?,
                })?;
            }
            Ok(())
        },
    )?;
    catalog.visible_domains(
        storage,
        transaction,
        DomainVisibility::DomainUsage,
        arena,
        |domain, namespace, base, _| {
            visit(Descriptor {
                schema: namespace.get("nspname")?,
                name: domain.get("typname")?,
                kind: "DOMAIN",
                number: Some(1),
                oid: base.integer("oid")?,
                collation: domain.integer("typcollation")?,
            })
        },
    )?;
    let procedures = read.base(storage, Base::Procedure, transaction, arena)?;
    let languages = Index::oid(
        read.base(storage, Base::Language, transaction, arena)?,
        arena,
    )?;
    for values in procedures.rows {
        let procedure = CatalogRow {
            definition: procedures.def,
            values,
        };
        if !routines::accessible(storage, transaction, procedure, arena)? {
            continue;
        }
        for namespace in catalog
            .namespaces
            .matching((procedure.integer("pronamespace")? as u32, 0))
        {
            let namespace = CatalogRow {
                definition: catalog.namespaces.table.def,
                values: namespace,
            };
            let is_function = procedure.character("prokind")? != b'p';
            let signature = Descriptor {
                schema: namespace.get("nspname")?,
                name: routines::specific_name(procedure, arena)?,
                kind: "ROUTINE",
                number: is_function.then_some(0),
                oid: procedure.integer("prorettype")?,
                collation: 0,
            };
            for _ in languages.matching((procedure.integer("prolang")? as u32, 0)) {
                visit(signature)?;
            }
            for (index, &oid) in routines::argument_types(procedure, arena)?
                .iter()
                .enumerate()
            {
                if types.joined(Some((oid as u32, 0))).next().is_some() {
                    visit(Descriptor {
                        number: Some((index + 1) as i32),
                        oid,
                        ..signature
                    })?;
                }
            }
        }
    }
    Ok(())
}

pub(super) fn data_type_privileges<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let catalog = TypeCatalog::new(storage, transaction, read, arena)?;
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    visible_descriptors(storage, transaction, read, &catalog, arena, |descriptor| {
        output.push(&[
            database,
            descriptor.schema,
            descriptor.name,
            text(descriptor.kind, arena)?,
            descriptor
                .number
                .map(|number| ordinal(number, arena))
                .transpose()?
                .unwrap_or(Datum::Null),
        ])
    })?;
    output.finish("data_type_privileges", true)
}

pub(super) fn element_types<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let catalog = TypeCatalog::new(storage, transaction, read, arena)?;
    let types = catalog.types_with_namespaces()?;
    let collation_catalog = Index::oid(
        read.base(storage, Base::Collation, transaction, arena)?,
        arena,
    )?;
    let collations = NamespaceJoin::new(&collation_catalog, &catalog.namespaces, "collnamespace")?;
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    visible_descriptors(storage, transaction, read, &catalog, arena, |descriptor| {
        let Some(number) = descriptor.number else {
            return Ok(());
        };
        for array in catalog.types.matching((descriptor.oid as u32, 0)) {
            let array = CatalogRow {
                definition: catalog.types.table.def,
                values: array,
            };
            let element = array.integer("typelem")?;
            if element == 0 || array.integer("typlen")? != -1 {
                continue;
            }
            for (element, namespace) in types.joined(Some((element as u32, 0))) {
                for collation in named_collations(&collations, descriptor.collation) {
                    let collation = collation_fields(collation, database)?;
                    output.push(&[
                        database,
                        descriptor.schema,
                        descriptor.name,
                        text(descriptor.kind, arena)?,
                        ordinal(number, arena)?,
                        type_name(element, namespace, arena)?,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        collation[0],
                        collation[1],
                        collation[2],
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        database,
                        namespace.get("nspname")?,
                        element.get("typname")?,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        Datum::Null,
                        text(stack_format!(16, "a{}", number).as_str(), arena)?,
                    ])?;
                }
            }
        }
        Ok(())
    })?;
    output.finish("element_types", true)
}
