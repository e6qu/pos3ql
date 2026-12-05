//! Captured references identify a type's lifetime independently of its name.

use super::type_identities::TypeCreation;
use super::type_names::NamedTypeSlot;
use super::{
    ArrElem, ColType, DatabaseOid, PolymorphicType, RoutineResult, SqlName, TypeCatalog,
    UserTypeName,
};
use crate::mem::budget::BudgetError;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql_err;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug)]
pub(crate) enum StorageSetupError {
    Budget(BudgetError),
    Configuration(crate::config::ConfigError),
    LeasePool(crate::mem::lease_pool::LeaseSetupError),
    ValueIndex(crate::mem::value_index::ValueIndexSetupError),
    PendingKeys(super::pending_keys::PendingKeySetupError),
    Metadata(SqlError),
    CatalogIdentitySpaceExhausted,
}

impl From<BudgetError> for StorageSetupError {
    fn from(error: BudgetError) -> Self {
        Self::Budget(error)
    }
}

impl From<crate::config::ConfigError> for StorageSetupError {
    fn from(error: crate::config::ConfigError) -> Self {
        Self::Configuration(error)
    }
}

impl From<crate::mem::lease_pool::LeaseSetupError> for StorageSetupError {
    fn from(error: crate::mem::lease_pool::LeaseSetupError) -> Self {
        match error {
            crate::mem::lease_pool::LeaseSetupError::Budget(error) => Self::Budget(error),
            error => Self::LeasePool(error),
        }
    }
}

impl From<crate::mem::value_index::ValueIndexSetupError> for StorageSetupError {
    fn from(error: crate::mem::value_index::ValueIndexSetupError) -> Self {
        match error {
            crate::mem::value_index::ValueIndexSetupError::Budget(error) => Self::Budget(error),
            error => Self::ValueIndex(error),
        }
    }
}

impl From<super::pending_keys::PendingKeySetupError> for StorageSetupError {
    fn from(error: super::pending_keys::PendingKeySetupError) -> Self {
        match error {
            super::pending_keys::PendingKeySetupError::Budget(error) => Self::Budget(error),
            error => Self::PendingKeys(error),
        }
    }
}

impl std::fmt::Display for StorageSetupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget(error) => write!(formatter, "{error}"),
            Self::Configuration(error) => write!(formatter, "{error}"),
            Self::LeasePool(error) => write!(formatter, "{error}"),
            Self::ValueIndex(error) => write!(formatter, "{error}"),
            Self::PendingKeys(error) => write!(formatter, "{error}"),
            Self::Metadata(error) => write!(formatter, "{}", error.message.as_str()),
            Self::CatalogIdentitySpaceExhausted => {
                formatter.write_str("catalog reference identity space exhausted")
            }
        }
    }
}

impl std::error::Error for StorageSetupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Budget(error) => Some(error),
            Self::Configuration(error) => Some(error),
            Self::LeasePool(error) => Some(error),
            Self::ValueIndex(error) => Some(error),
            Self::PendingKeys(error) => Some(error),
            Self::Metadata(_) => None,
            Self::CatalogIdentitySpaceExhausted => None,
        }
    }
}

impl TypeCatalog {
    pub(super) fn definition_publication_owner(&self, source: NamedTypeSlot) -> Option<u32> {
        self.publication_claims
            .iter()
            .flatten()
            .find(|claim| claim.source.slot() == source)
            .map(|claim| claim.transaction)
    }

    pub(super) fn require_definition_publication_access(
        &self,
        storage: &super::Storage,
        source: TypeIdentity,
        transaction: u32,
    ) -> Result<(), SqlError> {
        if let Some(owner) = self.definition_publication_owner(source.slot())
            && owner != transaction
        {
            return Err(storage.catalog_ddl_wait_error(transaction, owner, "type metadata"));
        }
        Ok(())
    }

    pub(super) fn claim_definition_publication(
        &mut self,
        storage: &super::Storage,
        transaction: u32,
        changes: impl Iterator<Item = super::TypeCommitChange> + Clone,
    ) -> Result<(), SqlError> {
        let mut needed = 0usize;
        for (index, change) in changes.clone().enumerate() {
            let source = change.source();
            if change.transaction() != transaction || !self.contains_type_source(source) {
                return Err(sql_err!(
                    sqlstate::SERIALIZATION_FAILURE,
                    "type publication source no longer belongs to its transaction"
                ));
            }
            self.require_definition_publication_access(storage, source, transaction)?;
            if self.definition_publication_owner(source.slot()).is_none()
                && !changes
                    .clone()
                    .take(index)
                    .any(|prior| prior.source() == source)
            {
                needed = needed.checked_add(1).ok_or_else(|| {
                    sql_err!(
                        sqlstate::PROGRAM_LIMIT_EXCEEDED,
                        "type publication claim count overflow"
                    )
                })?;
            }
        }
        let active = self.publication_claims.iter().flatten().count();
        if needed > self.publication_claims.capacity() - active {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "type publication claims exhausted (capacity {})",
                self.publication_claims.capacity()
            ));
        }
        // Admission above covers the complete source set before any claim changes.
        for change in changes {
            let source = change.source();
            if self.definition_publication_owner(source.slot()).is_some() {
                continue;
            }
            let claim = Some(super::TypePublicationClaim {
                source,
                transaction,
            });
            if let Some(index) = self.publication_claims.iter().position(Option::is_none) {
                self.publication_claims[index] = claim;
            } else {
                self.publication_claims
                    .push(claim)
                    .expect("complete claim admission reserved a slot");
            }
        }
        Ok(())
    }

    pub(super) fn release_definition_publication(&mut self, transaction: u32) {
        for claim in self.publication_claims.iter_mut() {
            if claim.is_some_and(|claim| claim.transaction == transaction) {
                *claim = None;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CatalogOrigin(u64);

impl CatalogOrigin {
    pub(super) fn new() -> Result<Self, StorageSetupError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self::reserve(&NEXT)
    }

    fn reserve(sequence: &AtomicU64) -> Result<Self, StorageSetupError> {
        let mut current = sequence.load(Ordering::Relaxed);
        loop {
            let next = current
                .checked_add(1)
                .ok_or(StorageSetupError::CatalogIdentitySpaceExhausted)?;
            match sequence.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(value) => return Ok(Self(value)),
                Err(observed) => current = observed,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum CapturedTypeSlot {
    Domain([u8; 2]),
    Enum([u8; 2]),
    Composite([u8; 2]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TypeIdentity {
    // Byte arrays preserve the full identity without padding every copied
    // column or routine parameter to eight-byte alignment.
    origin: [u8; 8],
    database: [u8; 4],
    created_at: TypeCreation,
    source: CapturedTypeSlot,
}

impl TypeIdentity {
    pub(super) fn new(
        origin: CatalogOrigin,
        database: DatabaseOid,
        slot: NamedTypeSlot,
        created_at: u64,
    ) -> Self {
        // Configuration caps positions to the stored reference width.
        let index = u16::try_from(slot.index())
            .expect("configured type slot is representable")
            .to_le_bytes();
        let source = match slot {
            NamedTypeSlot::Domain(_) => CapturedTypeSlot::Domain(index),
            NamedTypeSlot::Enum(_) => CapturedTypeSlot::Enum(index),
            NamedTypeSlot::Composite(_) => CapturedTypeSlot::Composite(index),
        };
        Self {
            origin: origin.0.to_le_bytes(),
            database: database.get().to_le_bytes(),
            created_at: TypeCreation::parse(created_at).expect("named type birth was admitted"),
            source,
        }
    }

    fn origin(self) -> CatalogOrigin {
        CatalogOrigin(u64::from_le_bytes(self.origin))
    }

    pub(super) fn database(self) -> DatabaseOid {
        DatabaseOid::parse(i32::from_le_bytes(self.database)).expect("captured database identity")
    }

    pub(super) fn created_at(self) -> u64 {
        self.created_at.created_at()
    }

    pub(super) fn slot(self) -> NamedTypeSlot {
        match self.source {
            CapturedTypeSlot::Domain(index) => {
                NamedTypeSlot::Domain(usize::from(u16::from_le_bytes(index)))
            }
            CapturedTypeSlot::Enum(index) => {
                NamedTypeSlot::Enum(usize::from(u16::from_le_bytes(index)))
            }
            CapturedTypeSlot::Composite(index) => {
                NamedTypeSlot::Composite(usize::from(u16::from_le_bytes(index)))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StoredTypeIdentity {
    source: CapturedTypeSlot,
    created_at: TypeCreation,
}

impl StoredTypeIdentity {
    pub(super) fn created_at(self) -> u64 {
        self.created_at.created_at()
    }

    pub(super) fn slot(self) -> NamedTypeSlot {
        match self.source {
            CapturedTypeSlot::Domain(index) => {
                NamedTypeSlot::Domain(usize::from(u16::from_le_bytes(index)))
            }
            CapturedTypeSlot::Enum(index) => {
                NamedTypeSlot::Enum(usize::from(u16::from_le_bytes(index)))
            }
            CapturedTypeSlot::Composite(index) => {
                NamedTypeSlot::Composite(usize::from(u16::from_le_bytes(index)))
            }
        }
    }

    fn from_parts(kind: &str, slot: u16, created_at: u64) -> Result<Self, SqlError> {
        let source = match kind {
            "d" if usize::from(slot) < super::MAX_DOMAIN_CATALOG_SLOTS => {
                CapturedTypeSlot::Domain(slot.to_le_bytes())
            }
            "e" if usize::from(slot) < super::MAX_ENUM_CATALOG_SLOTS => {
                CapturedTypeSlot::Enum(slot.to_le_bytes())
            }
            "c" if usize::from(slot) < super::MAX_COMPOSITE_CATALOG_SLOTS => {
                CapturedTypeSlot::Composite(slot.to_le_bytes())
            }
            _ => {
                return Err(sql_err!(
                    sqlstate::PROTOCOL_VIOLATION,
                    "invalid stored type identity"
                ));
            }
        };
        let created_at = TypeCreation::parse(created_at).ok_or_else(|| {
            sql_err!(sqlstate::PROTOCOL_VIOLATION, "invalid stored type identity")
        })?;
        Ok(Self { source, created_at })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReferenceIdentity {
    Captured(TypeIdentity),
    Stored(StoredTypeIdentity),
}

/// A named source lifetime without a duplicate cache of its SQL spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeReference(ReferenceIdentity);

impl TypeReference {
    pub(crate) fn creation(self) -> TypeCreation {
        self.stored().created_at
    }

    pub(crate) fn kind(self) -> super::NamedTypeKind {
        self.slot().kind()
    }

    pub(crate) fn catalog_slot(self) -> u16 {
        u16::try_from(self.slot().index()).expect("captured type catalog slot fits")
    }

    pub(super) fn refers_to(self, source: TypeIdentity, database: DatabaseOid) -> bool {
        source.database() == database
            && match self.0 {
                ReferenceIdentity::Captured(key) => key == source,
                ReferenceIdentity::Stored(key) => {
                    key.slot() == source.slot() && key.created_at() == source.created_at()
                }
            }
    }

    pub(crate) fn from_bound_name(name: UserTypeName) -> Result<Self, SqlError> {
        match name.binding {
            TypeBinding::Captured(key) if key.created_at() != 0 => {
                Ok(Self(ReferenceIdentity::Captured(key)))
            }
            TypeBinding::Stored(key) => Ok(Self(ReferenceIdentity::Stored(key))),
            _ => Err(sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "type reference has no captured source"
            )),
        }
    }

    /// The type-catalog source a column's or field's type is bound to: `None`
    /// for a relation's row type, which its relation owns, and for an
    /// `information_schema` domain, which is built in.
    pub(crate) fn catalog_source(name: UserTypeName) -> Result<Option<Self>, SqlError> {
        match name.binding {
            TypeBinding::Relation(_) | TypeBinding::InformationSchema(_) => Ok(None),
            _ => Self::from_bound_name(name).map(Some),
        }
    }

    pub(super) fn slot(self) -> NamedTypeSlot {
        match self.0 {
            ReferenceIdentity::Captured(key) => key.slot(),
            ReferenceIdentity::Stored(key) => key.slot(),
        }
    }

    pub(crate) fn composite_slot(self) -> Option<usize> {
        match self.slot() {
            NamedTypeSlot::Composite(slot) => Some(slot),
            _ => None,
        }
    }

    fn stored(self) -> StoredTypeIdentity {
        match self.0 {
            ReferenceIdentity::Captured(key) => StoredTypeIdentity {
                source: key.source,
                created_at: key.created_at,
            },
            ReferenceIdentity::Stored(key) => key,
        }
    }

    pub(crate) fn storage_key(self) -> crate::util::StackStr<48> {
        use core::fmt::Write;
        let key = self.stored();
        let (kind, slot) = match key.source {
            CapturedTypeSlot::Domain(slot) => ('d', u16::from_le_bytes(slot)),
            CapturedTypeSlot::Enum(slot) => ('e', u16::from_le_bytes(slot)),
            CapturedTypeSlot::Composite(slot) => ('c', u16::from_le_bytes(slot)),
        };
        let mut text = crate::util::StackStr::new();
        write!(text, "{kind}:{slot}:{}", key.created_at()).expect("bounded type source key");
        text
    }

    pub(crate) fn from_storage(encoded: &str) -> Result<Self, SqlError> {
        let invalid = || sql_err!(sqlstate::PROTOCOL_VIOLATION, "invalid stored type identity");
        let mut fields = encoded.split(':');
        let kind = fields.next().ok_or_else(invalid)?;
        let slot = fields
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        let created_at = fields
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        if fields.next().is_some() {
            return Err(invalid());
        }
        Ok(Self(ReferenceIdentity::Stored(
            StoredTypeIdentity::from_parts(kind, slot, created_at)?,
        )))
    }
}

fn redeclare_template_reference(
    name: &mut Option<UserTypeName>,
    origin: CatalogOrigin,
    source: DatabaseOid,
) -> Result<(), SqlError> {
    let Some(identity) = name else {
        return Ok(());
    };
    match identity.binding {
        TypeBinding::Captured(key) if key.origin() == origin && key.database() == source => {
            *identity = UserTypeName::declaration(identity.schema, identity.name);
            Ok(())
        }
        TypeBinding::Polymorphic(_) => Ok(()),
        _ => Err(sql_err!(
            sqlstate::UNDEFINED_OBJECT,
            "template type reference has no source in the selected catalog"
        )),
    }
}

impl UserTypeName {
    /// One encoding is shared by WAL, manifests and aggregate type fields.
    /// Prefixing every name makes quoted SQL names containing ':' unambiguous.
    pub(crate) fn storage_name(self) -> crate::util::StackStr<128> {
        use core::fmt::Write;
        let mut output = crate::util::StackStr::new();
        let stored = match self.binding {
            TypeBinding::Captured(key) => Some(StoredTypeIdentity {
                source: key.source,
                created_at: key.created_at,
            }),
            TypeBinding::Stored(key) => Some(key),
            TypeBinding::Relation(creation) => {
                write!(output, "t:{}:{}", creation.created_at(), self.name.as_str())
                    .expect("bounded stored type name");
                return output;
            }
            TypeBinding::InformationSchema(domain) => {
                write!(output, "i:{}", domain.name()).expect("bounded stored type name");
                return output;
            }
            TypeBinding::Declaration | TypeBinding::Polymorphic(_) => None,
        };
        if let Some(key) = stored {
            let (kind, slot) = match key.source {
                CapturedTypeSlot::Domain(slot) => ('d', u16::from_le_bytes(slot)),
                CapturedTypeSlot::Enum(slot) => ('e', u16::from_le_bytes(slot)),
                CapturedTypeSlot::Composite(slot) => ('c', u16::from_le_bytes(slot)),
            };
            write!(
                output,
                "r:{kind}:{slot}:{}:{}",
                key.created_at(),
                self.name.as_str()
            )
            .expect("bounded stored type name");
        } else {
            let prefix = if matches!(self.binding, TypeBinding::Polymorphic(_)) {
                'p'
            } else {
                'n'
            };
            write!(output, "{prefix}:{}", self.name.as_str()).expect("bounded stored type name");
        }
        output
    }

    pub(crate) fn from_storage(schema: SqlName, encoded: &str) -> Result<Self, SqlError> {
        let invalid = || sql_err!(sqlstate::PROTOCOL_VIOLATION, "invalid stored type identity");
        if let Some(name) = encoded.strip_prefix("n:") {
            return Ok(Self::declaration(schema, SqlName::parse(name)?));
        }
        if let Some(name) = encoded.strip_prefix("p:") {
            if schema.as_str() != "pg_catalog" {
                return Err(invalid());
            }
            return PolymorphicType::from_name(name)
                .map(Self::polymorphic)
                .ok_or_else(invalid);
        }
        if let Some(name) = encoded.strip_prefix("i:") {
            if schema.as_str() != "information_schema" {
                return Err(invalid());
            }
            return crate::sql::information_schema_domains::InformationSchemaDomain::ALL
                .into_iter()
                .find(|domain| domain.name() == name)
                .map(Self::information_schema_domain)
                .ok_or_else(invalid);
        }
        if let Some(relation) = encoded.strip_prefix("t:") {
            let (created_at, name) = relation.split_once(':').ok_or_else(invalid)?;
            let creation = created_at
                .parse()
                .ok()
                .filter(|_| !created_at.starts_with('0'))
                .and_then(TypeCreation::parse)
                .ok_or_else(invalid)?;
            return Ok(Self::relation_row_type(
                schema,
                SqlName::parse(name)?,
                creation,
            ));
        }
        let mut fields = encoded
            .strip_prefix("r:")
            .ok_or_else(invalid)?
            .splitn(4, ':');
        let kind = fields.next().ok_or_else(invalid)?;
        let slot: u16 = fields
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        let created_at: u64 = fields
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        let name = SqlName::parse(fields.next().ok_or_else(invalid)?)?;
        let key = StoredTypeIdentity::from_parts(kind, slot, created_at)?;
        Ok(Self {
            schema,
            name,
            binding: TypeBinding::Stored(key),
        })
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    #[test]
    fn captured_type_reference_layout_keeps_slots_in_their_oid_width() {
        use core::mem::size_of;
        assert_eq!(size_of::<CapturedTypeSlot>(), 3);
        assert_eq!(size_of::<TypeIdentity>(), 18);
        assert!(size_of::<TypeBinding>() <= 19);
        assert!(size_of::<TypeReference>() <= 19);
        assert!(size_of::<Option<UserTypeName>>() <= 147);
        for source in [
            NamedTypeSlot::Domain(0),
            NamedTypeSlot::Enum(65535),
            NamedTypeSlot::Composite(1600),
        ] {
            let origin = CatalogOrigin(u64::MAX);
            let database = DatabaseOid::parse(i32::MAX).unwrap();
            let identity = TypeIdentity::new(
                origin,
                database,
                source,
                super::super::type_identities::MAX_TYPE_CREATION,
            );
            assert_eq!(identity.slot(), source);
            assert_eq!(identity.origin(), origin);
            assert_eq!(identity.database(), database);
            assert_eq!(
                identity.created_at(),
                super::super::type_identities::MAX_TYPE_CREATION
            );
        }
    }

    #[test]
    fn source_reference_codec_preserves_lifetimes_without_names() {
        crate::mem::guard::forbid_alloc(|| {
            for encoded in ["d:0:1", "e:0:9999999", "c:1600:41"] {
                let reference = TypeReference::from_storage(encoded).unwrap();
                assert_eq!(reference.storage_key().as_str(), encoded);
            }
            for encoded in [
                "",
                "c:0",
                "c:0:0",
                "e:0:10000000",
                "e:0:18446744073709551615",
                "c:0:1:extra",
                "x:0:1",
                "d:65536:1",
                "c:-1:1",
            ] {
                assert!(TypeReference::from_storage(encoded).is_err(), "{encoded}");
            }
            assert!(
                TypeReference::from_bound_name(UserTypeName::declaration(
                    SqlName::parse("public").unwrap(),
                    SqlName::parse("unbound").unwrap(),
                ))
                .is_err()
            );
        });
    }

    #[test]
    fn stored_type_names_preserve_sql_prefixes_and_reject_invalid_keys() {
        let schema = SqlName::parse("public").unwrap();
        crate::mem::guard::forbid_alloc(|| {
            for name in ["n:plain", "r:d:0:1:quoted:name", "p:anyelement", "é:名"] {
                let original = UserTypeName::declaration(schema, SqlName::parse(name).unwrap());
                let encoded = original.storage_name();
                assert_eq!(
                    UserTypeName::from_storage(schema, encoded.as_str()).unwrap(),
                    original
                );
            }
            for encoded in [
                "plain",
                "r:z:0:1:x",
                "r:d:65536:1:x",
                "r:d:0:0:x",
                "r:d:0:1",
                "p:anyelement",
            ] {
                assert!(
                    UserTypeName::from_storage(schema, encoded).is_err(),
                    "{encoded}"
                );
            }
        });
    }

    #[test]
    fn bound_type_origin_never_reuses_an_exhausted_identifier() {
        let sequence = AtomicU64::new(u64::MAX - 1);
        assert_eq!(
            CatalogOrigin::reserve(&sequence).unwrap(),
            CatalogOrigin(u64::MAX - 1)
        );
        for _ in 0..2 {
            assert!(matches!(
                CatalogOrigin::reserve(&sequence),
                Err(StorageSetupError::CatalogIdentitySpaceExhausted)
            ));
            assert_eq!(sequence.load(Ordering::Relaxed), u64::MAX);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TypeBinding {
    Declaration,
    Captured(TypeIdentity),
    Stored(StoredTypeIdentity),
    Polymorphic(PolymorphicType),
    /// The row type of the relation created at this stamp. The relation owns
    /// the type's lifetime, so no type-catalog slot is captured.
    Relation(TypeCreation),
    /// One of PostgreSQL's built-in `information_schema` domains.
    InformationSchema(crate::sql::information_schema_domains::InformationSchemaDomain),
}

impl UserTypeName {
    pub(crate) fn relation_row_type(
        schema: SqlName,
        name: SqlName,
        creation: TypeCreation,
    ) -> Self {
        Self {
            schema,
            name,
            binding: TypeBinding::Relation(creation),
        }
    }

    pub(crate) fn information_schema_domain(
        domain: crate::sql::information_schema_domains::InformationSchemaDomain,
    ) -> Self {
        Self {
            schema: SqlName::parse("information_schema").expect("static schema name"),
            name: SqlName::parse(domain.name()).expect("static domain name"),
            binding: TypeBinding::InformationSchema(domain),
        }
    }

    /// The built-in domain this names, if it is an `information_schema` domain.
    pub(crate) fn information_schema_domain_binding(
        self,
    ) -> Option<crate::sql::information_schema_domains::InformationSchemaDomain> {
        match self.binding {
            TypeBinding::InformationSchema(domain) => Some(domain),
            _ => None,
        }
    }

    /// The relation creation stamp when this names a relation's row type.
    pub(crate) fn relation_row_type_creation(self) -> Option<TypeCreation> {
        match self.binding {
            TypeBinding::Relation(creation) => Some(creation),
            _ => None,
        }
    }

    pub(crate) fn is_named(self, schema: SqlName, name: SqlName) -> bool {
        self.schema == schema && self.name == name
    }

    pub(crate) fn polymorphic(kind: PolymorphicType) -> Self {
        Self {
            schema: SqlName::parse("pg_catalog").expect("static schema name"),
            name: SqlName::parse(kind.name()).expect("static polymorphic name"),
            binding: TypeBinding::Polymorphic(kind),
        }
    }

    fn captured(identity: TypeIdentity, schema: SqlName, name: SqlName) -> Self {
        Self {
            schema,
            name,
            binding: TypeBinding::Captured(identity),
        }
    }
}

impl PartialEq for UserTypeName {
    fn eq(&self, other: &Self) -> bool {
        match (self.binding, other.binding) {
            (TypeBinding::Captured(left), TypeBinding::Captured(right)) => left == right,
            (TypeBinding::Polymorphic(left), TypeBinding::Polymorphic(right)) => left == right,
            (TypeBinding::Stored(left), TypeBinding::Stored(right)) => left == right,
            (TypeBinding::Relation(left), TypeBinding::Relation(right)) => left == right,
            (TypeBinding::InformationSchema(left), TypeBinding::InformationSchema(right)) => {
                left == right
            }
            (TypeBinding::Declaration, TypeBinding::Declaration) => {
                self.schema == other.schema && self.name == other.name
            }
            _ => false,
        }
    }
}

impl Eq for UserTypeName {}

pub(super) struct TypeSnapshot {
    pub(super) identity: TypeIdentity,
    pub(super) name: UserTypeName,
    pub(super) base: ColType,
}

impl TypeSnapshot {
    pub(super) fn oid(&self, array: bool) -> i32 {
        use crate::sql::types::oid;
        let slot = self.identity.created_at;
        match (self.identity.slot(), array) {
            (NamedTypeSlot::Domain(_), false) => oid::domain_oid(slot),
            (NamedTypeSlot::Domain(_), true) => oid::domain_array_oid(slot),
            (NamedTypeSlot::Enum(_), false) => oid::enum_oid(slot),
            (NamedTypeSlot::Enum(_), true) => oid::enum_array_oid(slot),
            (NamedTypeSlot::Composite(_), false) => oid::composite_oid(slot),
            (NamedTypeSlot::Composite(_), true) => oid::composite_array_oid(slot),
        }
    }

    pub(super) fn declared_type(&self, bound: ColType) -> super::DeclaredColumnType {
        let array = match self.identity.slot() {
            NamedTypeSlot::Domain(_) => {
                matches!(bound, ColType::Array(ArrElem::Domain { .. }))
                    && !matches!(self.base, ColType::Array(ArrElem::Domain { .. }))
            }
            _ => matches!(bound, ColType::Array(_)),
        };
        let oid = self.oid(array);
        if array {
            super::DeclaredColumnType::Builtin { oid }
        } else {
            super::DeclaredColumnType::UserDefined {
                oid,
                schema: self.name.schema,
                name: self.name.name,
            }
        }
    }

    pub(super) fn representation(&self, declared: ColType) -> Result<ColType, SqlError> {
        match self.identity.slot() {
            NamedTypeSlot::Domain(_)
                if matches!(declared, ColType::Array(ArrElem::Domain { .. }))
                    && !matches!(self.base, ColType::Array(ArrElem::Domain { .. })) =>
            {
                ArrElem::domain(self.identity.created_at, self.base)
                    .map(ColType::Array)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "arrays of domain {} require a supported element base type",
                            self.name.name.as_str()
                        )
                    })
            }
            NamedTypeSlot::Domain(_) => Ok(self.base),
            NamedTypeSlot::Enum(_) | NamedTypeSlot::Composite(_) => match (declared, self.base) {
                (ColType::Array(_), ColType::Enum(slot)) => Ok(ColType::Array(ArrElem::Enum(slot))),
                (ColType::Array(_), ColType::Composite(slot)) => {
                    Ok(ColType::Array(ArrElem::Composite(slot)))
                }
                _ => Ok(self.base),
            },
        }
    }
}

impl TypeCatalog {
    pub(super) fn bind_query_type_dependency(
        &self,
        dependency: &mut super::StoredQueryDependency,
        transaction: u32,
    ) -> Result<(), SqlError> {
        let super::StoredDependencyIdentity::Type(reference) = dependency.identity else {
            return Err(sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "type dependency has no source lifetime"
            ));
        };
        if !dependency.identity.valid_for(dependency.class) {
            return Err(sql_err!(
                sqlstate::WRONG_OBJECT_TYPE,
                "type dependency source kind is invalid"
            ));
        }
        let snapshot = self
            .resolve_source_reference(reference, super::current_database(), transaction)?
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "stored-query type source no longer exists"
                )
            })?;
        dependency.slot = snapshot.identity.slot().index() as u16;
        dependency.schema = snapshot.name.schema;
        dependency.name = snapshot.name.name;
        dependency.identity =
            super::StoredDependencyIdentity::Type(TypeReference::from_bound_name(snapshot.name)?);
        Ok(())
    }

    pub(super) fn clone_query_type_dependency(
        &self,
        dependency: &mut super::StoredQueryDependency,
        source_database: DatabaseOid,
        transaction: u32,
    ) -> Result<(), SqlError> {
        let super::StoredDependencyIdentity::Type(reference) = dependency.identity else {
            return Ok(());
        };
        let source = self
            .resolve_source_reference(reference, source_database, 0)?
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "template query type source no longer exists"
                )
            })?;
        let target = self
            .lookup_reference_name(
                UserTypeName::declaration(source.name.schema, source.name.name),
                super::current_database(),
                transaction,
            )?
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "template query type source was not cloned"
                )
            })?;
        dependency.identity =
            super::StoredDependencyIdentity::Type(TypeReference::from_bound_name(target.name)?);
        self.bind_query_type_dependency(dependency, transaction)
    }

    /// Moves copied expression dependencies' types from the template
    /// `source` database to their copies in the current one.
    pub(super) fn rebind_template_expression_dependencies(
        &self,
        entries: &mut [super::ExpressionDependency],
        source: DatabaseOid,
        transaction: u32,
    ) -> Result<(), SqlError> {
        for entry in entries {
            let mut dependency = entry.dependency();
            self.clone_query_type_dependency(&mut dependency, source, transaction)?;
            *entry = super::ExpressionDependency::new(entry.owner, &dependency);
        }
        Ok(())
    }

    pub(super) fn bind_domain_spec(
        &self,
        storage: &super::Storage,
        spec: &mut super::DomainSpec,
        transaction: u32,
    ) -> Result<(), SqlError> {
        for identity in [&mut spec.base_domain, &mut spec.base_user_type] {
            if let Some(name) = *identity {
                let result = self.bind_type_reference(
                    RoutineResult {
                        ctype: spec.base,
                        user_type: Some(name),
                    },
                    super::current_database(),
                    transaction,
                )?;
                storage.require_type_dependency_access(self, result, transaction)?;
                spec.base = result.ctype;
                *identity = result.user_type;
            }
        }
        Ok(())
    }

    pub(super) fn bind_composite_fields(
        &self,
        storage: &super::Storage,
        fields: &mut [super::CompositeFieldDef],
        transaction: u32,
    ) -> Result<(), SqlError> {
        for field in fields.iter_mut().filter(|field| !field.dropped) {
            let result = self.bind_type_reference(
                RoutineResult {
                    ctype: field.ctype,
                    user_type: field.user_type,
                },
                super::current_database(),
                transaction,
            )?;
            storage.require_type_dependency_access(self, result, transaction)?;
            field.ctype = result.ctype;
            field.user_type = result.user_type;
        }
        Ok(())
    }

    pub(super) fn bind_table_definition(
        &self,
        definition: &mut super::TableDefBuilder,
        transaction: u32,
    ) -> Result<(), SqlError> {
        for column in definition.columns.iter_mut().take(definition.n_columns) {
            let result = self.bind_type_reference(
                RoutineResult {
                    ctype: column.ctype,
                    user_type: column.user_type,
                },
                super::current_database(),
                transaction,
            )?;
            if let Some(kind) = result.polymorphic_type() {
                return Err(sql_err!(
                    sqlstate::INVALID_TABLE_DEFINITION,
                    "column \"{}\" has pseudo-type {}",
                    column.name.as_str(),
                    kind.name()
                ));
            }
            column.ctype = result.ctype;
            column.user_type = result.user_type;
        }
        if let super::TableTypeMembership::Composite(reference) = definition.type_membership {
            let source = self
                .resolve_source_reference(reference, super::current_database(), transaction)?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "typed table source no longer exists"
                    )
                })?;
            let NamedTypeSlot::Composite(slot) = source.identity.slot() else {
                return Err(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "typed table source is not a composite type"
                ));
            };
            let composite = &self.composites[slot];
            let mut fields = composite.active_fields_for(transaction);
            let matches = definition.columns().iter().all(|column| {
                fields.next().is_some_and(|field| {
                    column.name == field.name
                        && column.ctype == field.ctype
                        && column.type_mod == field.type_mod
                        && column.collation == field.collation
                        && column.user_type == field.user_type
                })
            }) && fields.next().is_none();
            if !matches {
                return Err(sql_err!(
                    sqlstate::DATATYPE_MISMATCH,
                    "typed table definition does not match its composite source"
                ));
            }
            definition.type_membership =
                super::TableTypeMembership::Composite(TypeReference::from_bound_name(source.name)?);
        }
        Ok(())
    }

    pub(super) fn source_reference_by_creation(
        &self,
        kind: super::NamedTypeKind,
        creation: TypeCreation,
        database: DatabaseOid,
    ) -> Option<TypeReference> {
        let slot = self.identities.lookup(database, creation.created_at())?;
        if slot.kind() != kind {
            return None;
        }
        Some(TypeReference(ReferenceIdentity::Captured(
            TypeIdentity::new(self.origin, database, slot, creation.created_at()),
        )))
    }

    pub(super) fn resolve_source_reference(
        &self,
        reference: TypeReference,
        database: DatabaseOid,
        transaction: u32,
    ) -> Result<Option<TypeSnapshot>, SqlError> {
        if let ReferenceIdentity::Captured(key) = reference.0
            && (key.origin() != self.origin || key.database() != database)
        {
            return Err(sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "captured type reference belongs to a different catalog"
            ));
        }
        let key = reference.stored();
        let Some(bound) = self
            .source_reference_by_creation(key.slot().kind(), key.created_at, database)
            .filter(|bound| bound.slot() == key.slot())
        else {
            return Ok(None);
        };
        Ok(self
            .type_snapshot(bound.slot(), transaction)?
            .filter(|snapshot| reference.refers_to(snapshot.identity, database)))
    }

    pub(super) fn resolve_type_reference(
        &self,
        identity: UserTypeName,
        database: DatabaseOid,
        transaction: u32,
    ) -> Result<Option<TypeSnapshot>, SqlError> {
        match identity.binding {
            TypeBinding::Captured(key) => self.resolve_source_reference(
                TypeReference(ReferenceIdentity::Captured(key)),
                database,
                transaction,
            ),
            TypeBinding::Stored(key) => self.resolve_source_reference(
                TypeReference(ReferenceIdentity::Stored(key)),
                database,
                transaction,
            ),
            TypeBinding::Declaration => self.lookup_reference_name(identity, database, transaction),
            TypeBinding::Polymorphic(_)
            | TypeBinding::Relation(_)
            | TypeBinding::InformationSchema(_) => Ok(None),
        }
    }
    pub(super) fn type_snapshot(
        &self,
        slot: NamedTypeSlot,
        transaction: u32,
    ) -> Result<Option<TypeSnapshot>, SqlError> {
        let (database, created_at, schema, name, base) = match slot {
            NamedTypeSlot::Domain(index) => {
                let Some(definition) = self
                    .domains
                    .get(index)
                    .filter(|definition| definition.visible_to(transaction))
                else {
                    return Ok(None);
                };
                let pending = definition
                    .pending_definition
                    .as_ref()
                    .filter(|pending| pending.txid == transaction);
                let (schema, name) = pending
                    .and_then(|pending| pending.identity)
                    .map_or((definition.schema, definition.name), |identity| {
                        (identity.schema, identity.name)
                    });
                (
                    definition.database,
                    definition.created_at,
                    schema,
                    name,
                    pending.map_or(definition.base, |pending| pending.spec.base),
                )
            }
            NamedTypeSlot::Enum(index) => {
                let Some(definition) = self
                    .enums
                    .get(index)
                    .filter(|definition| definition.visible_to(transaction))
                else {
                    return Ok(None);
                };
                let pending = definition
                    .pending_definition
                    .as_ref()
                    .filter(|pending| pending.txid == transaction);
                let (schema, name) = pending
                    .map_or((definition.schema, definition.name), |pending| {
                        (pending.schema, pending.name)
                    });
                let creation = TypeCreation::parse(definition.created_at)
                    .expect("catalog type creation was admitted");
                (
                    definition.database,
                    definition.created_at,
                    schema,
                    name,
                    ColType::Enum(Some(creation)),
                )
            }
            NamedTypeSlot::Composite(index) => {
                let Some(definition) = self
                    .composites
                    .get(index)
                    .filter(|definition| definition.visible_to(transaction))
                else {
                    return Ok(None);
                };
                let pending = definition
                    .pending_definition
                    .as_ref()
                    .filter(|pending| pending.txid == transaction);
                let (schema, name) = pending
                    .map_or((definition.schema, definition.name), |pending| {
                        (pending.schema, pending.name)
                    });
                let creation = TypeCreation::parse(definition.created_at)
                    .expect("catalog type creation was admitted");
                (
                    definition.database,
                    definition.created_at,
                    schema,
                    name,
                    ColType::Composite(Some(creation)),
                )
            }
        };
        let identity = TypeIdentity::new(self.origin, database, slot, created_at);
        Ok(Some(TypeSnapshot {
            identity,
            name: UserTypeName::captured(identity, schema, name),
            base,
        }))
    }

    pub(super) fn lookup_reference_name(
        &self,
        identity: UserTypeName,
        database: DatabaseOid,
        transaction: u32,
    ) -> Result<Option<TypeSnapshot>, SqlError> {
        let slot = self.name_reservations().find_map(|entry| {
            if entry.database != database || !entry.state.visible_to(transaction) {
                return None;
            }
            let visible = entry
                .pending
                .filter(|(owner, _)| *owner == transaction)
                .map_or(entry.current, |(_, name)| name);
            let matches =
                |name: UserTypeName| name.schema == identity.schema && name.name == identity.name;
            (matches(visible) || matches(entry.current)).then_some(entry.slot)
        });
        match slot {
            Some(slot) => self.type_snapshot(slot, transaction),
            None => Ok(None),
        }
    }

    pub(super) fn bind_type_reference(
        &self,
        result: RoutineResult,
        database: DatabaseOid,
        transaction: u32,
    ) -> Result<RoutineResult, SqlError> {
        let Some(identity) = result.user_type else {
            if matches!(result.ctype, ColType::Enum(_) | ColType::Composite(_))
                || matches!(result.ctype, ColType::Array(element) if element.is_named())
            {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "user-defined type reference has no identity"
                ));
            }
            return Ok(result);
        };
        if let Some(kind) = super::polymorphic_type(result.ctype, Some(identity)) {
            return Ok(RoutineResult {
                ctype: result.ctype,
                user_type: Some(UserTypeName::polymorphic(kind)),
            });
        }
        if matches!(identity.binding, TypeBinding::Polymorphic(_)) {
            return Err(sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "polymorphic type reference has an invalid representation"
            ));
        }
        if let TypeBinding::InformationSchema(domain) = identity.binding {
            let ctype = match result.ctype {
                ColType::Array(_) => ColType::Array(
                    ArrElem::from_coltype(domain.base()).expect("domain base has an array type"),
                ),
                _ => domain.base(),
            };
            return Ok(RoutineResult {
                ctype,
                user_type: Some(identity),
            });
        }
        // The relation, not the type catalog, owns a row type's lifetime; the
        // binding alone restores its representation.
        if let TypeBinding::Relation(creation) = identity.binding {
            let ctype = match result.ctype {
                ColType::Composite(_) => ColType::Composite(Some(creation)),
                ColType::Array(ArrElem::Composite(_)) => {
                    ColType::Array(ArrElem::Composite(Some(creation)))
                }
                _ => {
                    return Err(sql_err!(
                        sqlstate::DATATYPE_MISMATCH,
                        "relation row type reference has an invalid representation"
                    ));
                }
            };
            return Ok(RoutineResult {
                ctype,
                user_type: Some(identity),
            });
        }
        let snapshot = self
            .resolve_type_reference(identity, database, transaction)?
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "declared type \"{}.{}\" does not exist",
                    identity.schema.as_str(),
                    identity.name.as_str()
                )
            })?;
        let ctype = snapshot.representation(result.ctype)?;
        if matches!(identity.binding, TypeBinding::Stored(_)) && ctype.code() != result.ctype.code()
        {
            return Err(sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "stored type reference has an invalid representation"
            ));
        }
        if matches!(identity.binding, TypeBinding::Captured(_)) && ctype != result.ctype {
            return Err(sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "captured type reference has an invalid representation"
            ));
        }
        Ok(RoutineResult {
            ctype,
            user_type: Some(snapshot.name),
        })
    }
}

impl<B: super::DefinitionBacking> super::TableDefinition<B> {
    pub(super) fn requires_type_catalog(&self) -> bool {
        !self.type_inputs.as_ref().bytes().is_empty()
            || self.type_membership != super::TableTypeMembership::None
            || self.columns().iter().any(|column| {
                RoutineResult {
                    ctype: column.ctype,
                    user_type: column.user_type,
                }
                .requires_type_catalog()
            })
    }
}

impl super::Storage {
    pub(crate) fn capture_type_dependency(
        &self,
        class: super::DependencyClass,
        slot: usize,
        transaction: u32,
    ) -> Result<super::StoredDependencyIdentity, SqlError> {
        let source = match class {
            super::DependencyClass::Domain => NamedTypeSlot::Domain(slot),
            super::DependencyClass::Enum => NamedTypeSlot::Enum(slot),
            super::DependencyClass::Composite => NamedTypeSlot::Composite(slot),
            _ => {
                return Err(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "dependency is not a named type"
                ));
            }
        };
        let catalog = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        let snapshot = catalog
            .type_snapshot(source, transaction)?
            .filter(|snapshot| snapshot.identity.database() == super::current_database())
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "type dependency source no longer exists"
                )
            })?;
        Ok(super::StoredDependencyIdentity::Type(
            TypeReference::from_bound_name(snapshot.name)?,
        ))
    }

    pub(crate) fn composite_source(
        &self,
        qualifier: Option<&str>,
        name: &str,
        transaction: u32,
    ) -> Result<Option<(super::CompositeDef, TypeReference)>, SqlError> {
        let name = SqlName::parse(name)?;
        if let Some(schema) = qualifier {
            return self.composite_source_in_schema(SqlName::parse(schema)?, name, transaction);
        }
        for entry in self.path().entries() {
            let slot = match entry {
                super::PathEntry::Schema(slot) => slot,
                super::PathEntry::InformationSchema | super::PathEntry::Toast => continue,
                super::PathEntry::Catalog => {
                    if let Some(builtin) = ColType::from_sql_name(name.as_str()) {
                        return Err(sql_err!(
                            sqlstate::WRONG_OBJECT_TYPE,
                            "type {} is not a composite type",
                            builtin.name()
                        ));
                    }
                    continue;
                }
            };
            let schema = self.schema_def(usize::from(*slot)).name;
            if let Some(source) = self.composite_source_in_schema(schema, name, transaction)? {
                return Ok(Some(source));
            }
        }
        Ok(None)
    }

    fn composite_source_in_schema(
        &self,
        schema: SqlName,
        name: SqlName,
        transaction: u32,
    ) -> Result<Option<(super::CompositeDef, TypeReference)>, SqlError> {
        let catalog = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        let slot = catalog.name_reservations().find_map(|entry| {
            if entry.database != super::current_database() || !entry.state.visible_to(transaction) {
                return None;
            }
            let identity = entry
                .pending
                .filter(|(owner, _)| *owner == transaction)
                .map_or(entry.current, |(_, identity)| identity);
            (identity.schema == schema && identity.name == name).then_some(entry.slot)
        });
        let Some(slot) = slot else {
            drop(catalog);
            if schema.as_str() == "pg_catalog"
                && let Some(builtin) = ColType::from_sql_name(name.as_str())
            {
                return Err(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "type {} is not a composite type",
                    builtin.name()
                ));
            }
            if self
                .find_visible(schema.as_str(), name.as_str(), transaction)
                .is_some()
                || self
                    .view_slot(schema.as_str(), name.as_str(), transaction)
                    .is_some()
                || self
                    .matview_slot(schema.as_str(), name.as_str(), transaction)
                    .is_some()
            {
                return Err(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "type {} is the row type of another table",
                    name.as_str()
                ));
            }
            return Ok(None);
        };
        let NamedTypeSlot::Composite(slot) = slot else {
            return Err(sql_err!(
                sqlstate::WRONG_OBJECT_TYPE,
                "type {} is not a composite type",
                name.as_str()
            ));
        };
        let snapshot = catalog
            .type_snapshot(NamedTypeSlot::Composite(slot), transaction)?
            .expect("selected composite source remains owned");
        Ok(Some((
            catalog.composites[slot].definition_for(transaction),
            TypeReference::from_bound_name(snapshot.name)?,
        )))
    }

    /// A template copy creates new type objects in another database. Redeclare
    /// copied links deliberately, then bind them after the whole copy exists.
    pub(super) fn redeclare_template_source_types(
        &self,
        source: DatabaseOid,
        target: DatabaseOid,
    ) -> Result<(), SqlError> {
        let origin = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned")
            .origin;
        let redeclare =
            |name: &mut Option<UserTypeName>| redeclare_template_reference(name, origin, source);
        let mut catalog = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        for domain in catalog.domains.iter_mut().filter(|domain| {
            domain.database == target && domain.ddl_state != super::CatalogDdlState::Absent
        }) {
            redeclare(&mut domain.base_domain)?;
            redeclare(&mut domain.base_user_type)?;
        }
        for composite in catalog.composites.iter_mut().filter(|definition| {
            definition.database == target && definition.ddl_state != super::CatalogDdlState::Absent
        }) {
            for field in composite.fields.iter_mut().take(composite.n_fields) {
                redeclare(&mut field.user_type)?;
            }
        }
        drop(catalog);
        Ok(())
    }

    pub(super) fn rebind_template_table_types(
        &self,
        definition: &mut super::TableDefBuilder,
        source: DatabaseOid,
        target: DatabaseOid,
        transaction: u32,
    ) -> Result<(), SqlError> {
        if target != super::current_database() {
            return Err(sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "template table target does not match the publication database"
            ));
        }
        let catalog = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        for column in definition.columns.iter_mut().take(definition.n_columns) {
            redeclare_template_reference(&mut column.user_type, catalog.origin, source)?;
        }
        if let super::TableTypeMembership::Composite(reference) = definition.type_membership {
            let prior = catalog
                .resolve_source_reference(reference, source, 0)?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "template composite source no longer exists"
                    )
                })?;
            let copied = catalog
                .lookup_reference_name(
                    UserTypeName::declaration(prior.name.schema, prior.name.name),
                    target,
                    transaction,
                )?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "template composite source was not cloned"
                    )
                })?;
            definition.type_membership =
                super::TableTypeMembership::Composite(TypeReference::from_bound_name(copied.name)?);
        }
        let count = definition.n_expression_dependencies;
        catalog.rebind_template_expression_dependencies(
            &mut definition.expression_dependencies[..count],
            source,
            transaction,
        )?;
        catalog.bind_table_definition(definition, transaction)
    }

    /// Rebinds a copied index's expression dependencies to the copy's types.
    pub(super) fn rebind_template_index_types(
        &self,
        definition: &mut super::IndexDef,
        source: DatabaseOid,
        transaction: u32,
    ) -> Result<(), SqlError> {
        let count = usize::from(definition.n_expression_dependencies);
        self.type_catalog
            .lock()
            .expect("type catalog lock poisoned")
            .rebind_template_expression_dependencies(
                &mut definition.expression_dependencies[..count],
                source,
                transaction,
            )
    }

    pub(super) fn redeclare_template_contract_types(
        &self,
        source: DatabaseOid,
        target: DatabaseOid,
    ) -> Result<(), SqlError> {
        let origin = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned")
            .origin;
        let redeclare =
            |name: &mut Option<UserTypeName>| redeclare_template_reference(name, origin, source);
        for routine in self
            .routines
            .lock()
            .expect("routine catalog lock poisoned")
            .iter_mut()
            .filter(|routine| {
                routine.database == target && routine.ddl_state != super::CatalogDdlState::Absent
            })
        {
            super::type_contracts::CatalogTypes::Routine(routine)
                .try_for_each(|result| redeclare(&mut result.user_type))?;
        }
        for cast in self
            .casts
            .lock()
            .expect("cast catalog lock poisoned")
            .iter_mut()
            .filter(|cast| {
                cast.database == target && cast.ddl_state != super::CatalogDdlState::Absent
            })
        {
            super::type_contracts::CatalogTypes::Cast(cast)
                .try_for_each(|result| redeclare(&mut result.user_type))?;
        }
        let mut operators = self
            .operator_catalog
            .lock()
            .expect("operator catalog lock poisoned");
        for operator in operators.operators.iter_mut().filter(|operator| {
            operator.database == target && operator.ddl_state != super::CatalogDdlState::Absent
        }) {
            super::type_contracts::CatalogTypes::Operator(&mut operator.definition)
                .try_for_each(|result| redeclare(&mut result.user_type))?;
        }
        for family in operators.families.iter_mut().filter(|family| {
            family.database == target && family.ddl_state != super::CatalogDdlState::Absent
        }) {
            super::type_contracts::CatalogTypes::Family(&mut family.definition)
                .try_for_each(|result| redeclare(&mut result.user_type))?;
        }
        for class in operators.classes.iter_mut().filter(|class| {
            class.database == target && class.ddl_state != super::CatalogDdlState::Absent
        }) {
            super::type_contracts::CatalogTypes::Class(&mut class.definition)
                .try_for_each(|result| redeclare(&mut result.user_type))?;
        }
        Ok(())
    }

    pub(super) fn rebind_cast_and_operator_types(&self, transaction: u32) -> Result<(), SqlError> {
        let catalog = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        let bind = |result: &mut RoutineResult| -> Result<(), SqlError> {
            *result =
                catalog.bind_type_reference(*result, super::current_database(), transaction)?;
            Ok(())
        };
        for cast in self
            .casts
            .lock()
            .expect("cast catalog lock poisoned")
            .iter_mut()
            .filter(|cast| {
                cast.database == super::current_database() && cast.visible_to(transaction)
            })
        {
            super::type_contracts::CatalogTypes::Cast(cast).try_for_each(bind)?;
        }
        let mut operators = self
            .operator_catalog
            .lock()
            .expect("operator catalog lock poisoned");
        for operator in operators.operators.iter_mut().filter(|operator| {
            operator.database == super::current_database() && operator.visible_to(transaction)
        }) {
            super::type_contracts::CatalogTypes::Operator(&mut operator.definition)
                .try_for_each(bind)?;
        }
        for family in operators.families.iter_mut().filter(|family| {
            family.database == super::current_database() && family.visible_to(transaction)
        }) {
            super::type_contracts::CatalogTypes::Family(&mut family.definition)
                .try_for_each(bind)?;
        }
        for class in operators.classes.iter_mut().filter(|class| {
            class.database == super::current_database() && class.visible_to(transaction)
        }) {
            super::type_contracts::CatalogTypes::Class(&mut class.definition).try_for_each(bind)?;
        }
        Ok(())
    }
}

impl super::Storage {
    pub(crate) fn catalog_identity_sequence(&self) -> u64 {
        self.catalog_sequence.current()
    }

    pub(crate) fn restore_catalog_identity_sequence(&self, value: u64) {
        self.catalog_sequence.observe(value);
    }

    /// Recovery creates a complete object under exclusive access, then installs
    /// its recorded slot and lifetime before any dependent declaration binds.
    pub(crate) fn restore_type_identity(
        &self,
        allocated: NamedTypeSlot,
        target: NamedTypeSlot,
        created_at: u64,
    ) -> Result<(), SqlError> {
        if TypeCreation::parse(created_at).is_none() {
            return Err(sql_err!(
                sqlstate::DATA_EXCEPTION,
                "stored type creation identity is invalid"
            ));
        }
        let invalid = || {
            sql_err!(
                sqlstate::DATA_EXCEPTION,
                "stored type catalog slot is unavailable"
            )
        };
        let mut catalog = self
            .type_catalog
            .lock()
            .expect("type catalog lock poisoned");
        let old = allocated.index();
        let new = target.index();
        let (database, old_creation, state) = match (allocated, target) {
            (NamedTypeSlot::Domain(_), NamedTypeSlot::Domain(_)) => {
                if new >= catalog.domains.len()
                    || old >= catalog.domains.len()
                    || old != new
                        && catalog.domains[new].ddl_state != super::CatalogDdlState::Absent
                {
                    return Err(invalid());
                }
                (
                    catalog.domains[old].database,
                    catalog.domains[old].created_at,
                    catalog.domains[old].ddl_state,
                )
            }
            (NamedTypeSlot::Enum(_), NamedTypeSlot::Enum(_)) => {
                if new >= catalog.enums.len()
                    || old >= catalog.enums.len()
                    || old != new && catalog.enums[new].ddl_state != super::CatalogDdlState::Absent
                {
                    return Err(invalid());
                }
                (
                    catalog.enums[old].database,
                    catalog.enums[old].created_at,
                    catalog.enums[old].ddl_state,
                )
            }
            (NamedTypeSlot::Composite(_), NamedTypeSlot::Composite(_)) => {
                if new >= catalog.composites.len()
                    || old >= catalog.composites.len()
                    || old != new
                        && catalog.composites[new].ddl_state != super::CatalogDdlState::Absent
                {
                    return Err(invalid());
                }
                (
                    catalog.composites[old].database,
                    catalog.composites[old].created_at,
                    catalog.composites[old].ddl_state,
                )
            }
            _ => return Err(invalid()),
        };
        if database != super::current_database()
            || state != super::CatalogDdlState::Present
            || catalog.identities.lookup(database, old_creation) != Some(allocated)
        {
            return Err(sql_err!(
                sqlstate::DATA_EXCEPTION,
                "stored type source is not a committed identity in the selected database"
            ));
        }
        if (self.type_definition_images.retains(allocated)
            || self.type_definition_images.retains(target))
            && (old != new || old_creation != created_at)
        {
            return Err(sql_err!(
                sqlstate::OBJECT_IN_USE,
                "stored type catalog slot is retained by an executing statement"
            ));
        }
        if old_creation != created_at {
            return Err(sql_err!(
                sqlstate::DATA_EXCEPTION,
                "stored type creation does not match its admitted source"
            ));
        }
        catalog
            .identities
            .relocate(allocated, target, database, created_at)?;
        catalog.versions.swap(allocated, target);
        match target {
            NamedTypeSlot::Domain(_) => {
                catalog.domains.swap(old, new);
            }
            NamedTypeSlot::Enum(_) => {
                catalog.enums.swap(old, new);
            }
            NamedTypeSlot::Composite(_) => {
                catalog.composites.swap(old, new);
            }
        }
        self.catalog_sequence.observe(created_at);
        Ok(())
    }
}

impl super::Storage {
    pub(crate) fn finish_recovered_type_sources(&self) -> Result<(), SqlError> {
        let selected = self.current_database_oid();
        let result = (|| {
            for slot in 0..self.database_count() {
                let database = self.database(slot);
                if !database.visible_to(0) {
                    continue;
                }
                self.select_database_for_recovery(database.oid)?;
                self.rebind_domain_base_types()?;
                self.rebind_user_type_declarations()?;
            }
            Ok(())
        })();
        self.select_database_for_recovery(selected)?;
        result
    }
}
