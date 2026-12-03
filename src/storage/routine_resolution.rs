//! Typed overload selection across stored and virtual catalog namespaces.

use super::{
    MAX_ROUTINE_ARGUMENTS, PolymorphicBinding, PolymorphicType, RoutineArgumentDef,
    RoutineCallKind, RoutineCallSelection, RoutineDef, RoutineKind, RoutineParameterDef,
    RoutineParameterMode, SqlName, Storage, current_database, routine_oid,
};
use crate::sql::catalog::{BuiltinCallableSignature, builtin_callable_signatures};
use crate::sql::types::{ColType, oid, type_category};

struct Candidate {
    selected: RoutineCallSelection,
    rank: usize,
    argument_oids: [i32; MAX_ROUTINE_ARGUMENTS],
    names: CandidateNames,
    defaulted: [bool; MAX_ROUTINE_ARGUMENTS],
    count: usize,
    variadic_element: Option<i32>,
    is_procedure: bool,
}

/// Where a candidate's parameter names are read when a call names its
/// arguments. Resolution moves candidates many times per call, so they do
/// not carry the names themselves.
#[derive(Clone, Copy)]
enum CandidateNames {
    Builtin(&'static [&'static str]),
    Stored { slot: usize, include_outputs: bool },
}

/// The parameter names of the stored routine in `slot`, in candidate order.
fn stored_parameter_names(
    storage: &Storage,
    slot: usize,
    transaction: u32,
    include_outputs: bool,
) -> Option<[SqlName; MAX_ROUTINE_ARGUMENTS]> {
    let catalog = storage
        .routines
        .lock()
        .expect("routine catalog lock poisoned");
    let routine = catalog.get(slot)?;
    let mut names = [SqlName::EMPTY; MAX_ROUTINE_ARGUMENTS];
    for (name, parameter) in
        names
            .iter_mut()
            .zip(candidate_parameters(routine, transaction, include_outputs))
    {
        *name = parameter.name;
    }
    Some(names)
}

/// A stored routine's parameters in candidate order: every parameter when
/// output parameters take part, otherwise its inputs.
fn candidate_parameters(
    routine: &RoutineDef,
    transaction: u32,
    include_outputs: bool,
) -> impl Iterator<Item = &RoutineParameterDef> {
    routine
        .parameters_for(transaction)
        .iter()
        .filter(move |parameter| include_outputs || parameter.mode.is_input())
}

/// The declared argument of a candidate parameter.
fn parameter_argument(parameter: &RoutineParameterDef) -> RoutineArgumentDef {
    RoutineArgumentDef {
        name: parameter.name,
        ctype: parameter.ctype,
        user_type: parameter.user_type,
    }
}

pub(super) fn map_parameter_positions<'parameter>(
    formal_count: usize,
    variadic_index: Option<usize>,
    parameter: impl Fn(usize) -> Option<(&'parameter str, bool)>,
    names: &[Option<&str>],
    count: usize,
    explicit_variadic: bool,
) -> Option<[u8; MAX_ROUTINE_ARGUMENTS]> {
    if count > MAX_ROUTINE_ARGUMENTS || (!names.is_empty() && names.len() != count) {
        return None;
    }
    // VARIADIC disables tail expansion; fixed signatures also accept it.
    let variadic = variadic_index;
    if formal_count > MAX_ROUTINE_ARGUMENTS
        || !explicit_variadic && variadic.is_some() && names.iter().any(Option::is_some)
    {
        return None;
    }
    let mut mapping = [u8::MAX; MAX_ROUTINE_ARGUMENTS];
    let mut supplied = [false; MAX_ROUTINE_ARGUMENTS];
    let mut named = false;
    for (actual, target) in mapping.iter_mut().take(count).enumerate() {
        let name = names.get(actual).copied().flatten();
        let input = if let Some(name) = name {
            named = true;
            let input = (0..formal_count)
                .find(|index| parameter(*index).is_some_and(|(formal, _)| formal == name))?;
            if variadic == Some(input) && !explicit_variadic {
                return None;
            }
            input
        } else {
            if named {
                return None;
            }
            if actual < formal_count {
                actual
            } else if !explicit_variadic {
                variadic?
            } else {
                return None;
            }
        };
        let expanded_tail = !explicit_variadic && !named && variadic == Some(input);
        if supplied[input] && !expanded_tail {
            return None;
        }
        supplied[input] = true;
        *target = input as u8;
    }
    if explicit_variadic
        && (count == 0 || variadic.is_some_and(|input| usize::from(mapping[count - 1]) != input))
    {
        return None;
    }
    for (input, supplied) in supplied.iter().enumerate().take(formal_count) {
        if !supplied && !parameter(input)?.1 {
            return None;
        }
    }
    Some(mapping)
}

impl Candidate {
    /// A stored routine's candidate, read in place under the routine catalog
    /// lock, so resolution copies no input signature (each holds a hundred
    /// parameters with their defaults). Built-in and polymorphic parameter
    /// types resolve here without a catalog read; the returned mask names the
    /// parameters of catalog types, which [`Self::resolve_catalog_types`]
    /// resolves once the lock is released.
    fn stored_in_place(
        storage: &Storage,
        transaction: u32,
        slot: usize,
        routine: &RoutineDef,
        include_outputs: bool,
    ) -> Option<(Self, u128)> {
        let mut candidate = Self {
            selected: RoutineCallSelection::Stored(slot),
            rank: 0,
            argument_oids: [0; MAX_ROUTINE_ARGUMENTS],
            names: CandidateNames::Stored {
                slot,
                include_outputs,
            },
            defaulted: [false; MAX_ROUTINE_ARGUMENTS],
            count: if include_outputs {
                routine.parameters_for(transaction).len()
            } else {
                routine.arguments_for(transaction).len()
            },
            variadic_element: None,
            is_procedure: matches!(routine.kind_for(transaction), RoutineKind::Procedure),
        };
        let mut catalog_types = 0u128;
        let mut parameters = candidate_parameters(routine, transaction, include_outputs);
        for index in 0..candidate.count {
            let parameter = parameters.next()?;
            let argument = parameter_argument(parameter);
            if argument.user_type.is_some() && argument.polymorphic_type().is_none() {
                catalog_types |= 1 << index;
            } else {
                candidate.argument_oids[index] =
                    storage.routine_argument_oid(&argument, transaction)?;
            }
            candidate.defaulted[index] = parameter.mode.has_default();
            if matches!(parameter.mode, RoutineParameterMode::Variadic { .. }) {
                candidate.variadic_element = Some(match argument.polymorphic_type() {
                    Some(PolymorphicType::Array) => oid::ANYELEMENT,
                    Some(PolymorphicType::CompatibleArray) => oid::ANYCOMPATIBLE,
                    _ => match argument.ctype {
                        ColType::Array(element) => element.element_oid(),
                        _ => return None,
                    },
                });
            }
        }
        Some((candidate, catalog_types))
    }

    /// Resolves the parameters [`Self::stored_in_place`] left naming catalog
    /// types, reading each again from routine `oid` outside the catalog lock.
    fn resolve_catalog_types(
        &mut self,
        storage: &Storage,
        transaction: u32,
        oid: i32,
        mut catalog_types: u128,
    ) -> Option<()> {
        let CandidateNames::Stored {
            slot,
            include_outputs,
        } = self.names
        else {
            return Some(());
        };
        while catalog_types != 0 {
            let index = catalog_types.trailing_zeros() as usize;
            catalog_types &= catalog_types - 1;
            let argument = {
                let catalog = storage
                    .routines
                    .lock()
                    .expect("routine catalog lock poisoned");
                let routine = catalog
                    .get(slot)
                    .filter(|routine| routine_oid(routine) == oid)?;
                parameter_argument(
                    candidate_parameters(routine, transaction, include_outputs).nth(index)?,
                )
            };
            self.argument_oids[index] = storage.routine_argument_oid(&argument, transaction)?;
        }
        Some(())
    }

    fn builtin(rank: usize, signature: &BuiltinCallableSignature, include_outputs: bool) -> Self {
        let include_outputs = include_outputs && !signature.catalog.all_arguments.is_empty();
        let arguments = if include_outputs {
            signature.catalog.all_arguments
        } else {
            signature.arguments
        };
        let names = if include_outputs {
            signature.catalog.all_argument_names
        } else {
            signature.argument_names
        };
        let mut candidate = Self {
            selected: RoutineCallSelection::Builtin {
                oid: signature.oid,
                schema: signature.schema,
            },
            rank,
            argument_oids: [0; MAX_ROUTINE_ARGUMENTS],
            names: CandidateNames::Builtin(names),
            defaulted: [false; MAX_ROUTINE_ARGUMENTS],
            count: arguments.len(),
            variadic_element: signature.variadic_element,
            is_procedure: signature.kind == b'p',
        };
        candidate.argument_oids[..candidate.count].copy_from_slice(arguments);
        if include_outputs {
            let mut input = 0;
            for (index, mode) in signature.catalog.modes.iter().enumerate() {
                if matches!(*mode, b'i' | b'b' | b'v') {
                    candidate.defaulted[index] = input >= signature.required_arguments;
                    input += 1;
                }
            }
        } else {
            candidate.defaulted[signature.required_arguments..candidate.count].fill(true);
        }
        candidate
    }

    fn selected(&self) -> RoutineCallSelection {
        self.selected
    }
    fn rank(&self) -> usize {
        self.rank
    }
    fn argument_count(&self) -> usize {
        self.count
    }
    fn has_default(&self, index: usize) -> bool {
        self.defaulted[index]
    }
    fn variadic_index(&self) -> Option<usize> {
        self.variadic_element
            .and_then(|_| self.count.checked_sub(1))
    }

    fn parameter_oid(&self, index: usize, expanded: bool) -> i32 {
        if expanded && self.variadic_index() == Some(index) {
            self.variadic_element.expect("expanded variadic parameter")
        } else {
            self.argument_oids[index]
        }
    }

    fn mapping(
        &self,
        storage: &Storage,
        transaction: u32,
        names: &[Option<&str>],
        count: usize,
        explicit_variadic: bool,
    ) -> Option<[u8; MAX_ROUTINE_ARGUMENTS]> {
        match self.names {
            CandidateNames::Builtin(written) => self.map_names(
                &|index| written.get(index).copied().unwrap_or(""),
                names,
                count,
                explicit_variadic,
            ),
            // Only a call that names its arguments reads parameter names.
            CandidateNames::Stored { .. } if names.iter().all(Option::is_none) => {
                self.map_names(&|_| "", names, count, explicit_variadic)
            }
            CandidateNames::Stored {
                slot,
                include_outputs,
            } => {
                let stored = stored_parameter_names(storage, slot, transaction, include_outputs)?;
                self.map_names(
                    &|index| stored[index].as_str(),
                    names,
                    count,
                    explicit_variadic,
                )
            }
        }
    }

    fn map_names<'name>(
        &self,
        name: &dyn Fn(usize) -> &'name str,
        names: &[Option<&str>],
        count: usize,
        explicit_variadic: bool,
    ) -> Option<[u8; MAX_ROUTINE_ARGUMENTS]> {
        map_parameter_positions(
            self.argument_count(),
            self.variadic_index(),
            |index| Some((name(index), self.has_default(index))),
            names,
            count,
            explicit_variadic,
        )
    }

    fn accepts(
        &self,
        storage: &Storage,
        transaction: u32,
        names: &[Option<&str>],
        actual: &[i32],
        explicit_variadic: bool,
    ) -> bool {
        let Some(mapping) =
            self.mapping(storage, transaction, names, actual.len(), explicit_variadic)
        else {
            return false;
        };
        let mut binding = PolymorphicBinding::EMPTY;
        for (actual, input) in actual.iter().zip(mapping) {
            let expected = self.parameter_oid(usize::from(input), !explicit_variadic);
            if *actual == expected || expected == oid::ANY {
                continue;
            }
            if let Some(kind) = polymorphic(expected) {
                if *actual != oid::UNKNOWN
                    && binding
                        .bind(kind, base_oid(storage, transaction, *actual))
                        .is_none()
                {
                    return false;
                }
            } else if !storage.routine_implicit_cast(*actual, expected, transaction) {
                return false;
            }
        }
        binding.resolve(storage, transaction).is_some()
    }

    fn score(
        &self,
        storage: &Storage,
        transaction: u32,
        names: &[Option<&str>],
        actual: &[i32],
        explicit_variadic: bool,
    ) -> (usize, usize, usize) {
        let mapping = self
            .mapping(storage, transaction, names, actual.len(), explicit_variadic)
            .expect("admitted input mapping");
        let mut exact = 0;
        let mut preferred = 0;
        let mut declared_exact = true;
        for (actual, input) in actual.iter().zip(mapping) {
            let expected = self.parameter_oid(usize::from(input), !explicit_variadic);
            declared_exact &= *actual != oid::UNKNOWN && *actual == expected;
            let actual = base_oid(storage, transaction, *actual);
            exact += usize::from(actual != oid::UNKNOWN && actual == expected);
            preferred += usize::from(
                actual != oid::UNKNOWN
                    && actual != expected
                    && category(storage, transaction, actual)
                        == category(storage, transaction, expected)
                    && preferred_type(expected),
            );
        }
        (usize::from(declared_exact), exact, preferred)
    }

    fn same_expanded_signature(
        &self,
        storage: &Storage,
        transaction: u32,
        other: &Self,
        names: &[Option<&str>],
        count: usize,
        explicit_variadic: bool,
    ) -> bool {
        let Some(left) = self.mapping(storage, transaction, names, count, explicit_variadic) else {
            return false;
        };
        let Some(right) = other.mapping(storage, transaction, names, count, explicit_variadic)
        else {
            return false;
        };
        left[..count]
            .iter()
            .zip(&right[..count])
            .all(|(left, right)| {
                self.parameter_oid(usize::from(*left), !explicit_variadic)
                    == other.parameter_oid(usize::from(*right), !explicit_variadic)
            })
    }
}

fn polymorphic(type_oid: i32) -> Option<PolymorphicType> {
    PolymorphicType::from_oid(type_oid)
}

fn base_oid(storage: &Storage, transaction: u32, type_oid: i32) -> i32 {
    storage
        .domain_base_type_for_oid(type_oid, transaction)
        .map_or(type_oid, ColType::oid)
}

fn category(storage: &Storage, transaction: u32, type_oid: i32) -> &'static str {
    if polymorphic(type_oid).is_some() || type_oid == oid::ANY {
        return "P";
    }
    storage
        .routine_result_for_oid(type_oid, transaction)
        .map_or("P", |result| type_category(result.ctype))
}

fn preferred_type(type_oid: i32) -> bool {
    crate::sql::types::preferred_type_oid(type_oid)
}

fn compatible_binding(
    inputs: &[(bool, i32)],
    base: impl Fn(i32) -> i32,
) -> Option<PolymorphicBinding> {
    let mut binding = PolymorphicBinding::EMPTY;
    for (array, type_oid) in inputs {
        if *type_oid == oid::UNKNOWN {
            continue;
        }
        let kind = if *array {
            PolymorphicType::CompatibleArray
        } else {
            PolymorphicType::Compatible
        };
        binding.bind(kind, base(*type_oid))?;
    }
    Some(binding)
}

/// [`Storage::compatible_element_oid`] for built-in types only, where no
/// catalog cast or domain can take part.
pub(crate) fn builtin_compatible_element_oid(inputs: &[(bool, i32)]) -> Option<i32> {
    let builtin =
        |oid: i32| ColType::from_oid(oid).filter(|_| super::NamedTypeKind::from_oid(oid).is_none());
    compatible_binding(inputs, |oid| oid)?
        .resolve_with(
            |oid| oid,
            |oid| builtin(oid).map(type_category),
            |from, to| {
                from == to
                    || builtin(from).zip(builtin(to)).is_some_and(|(from, to)| {
                        crate::sql::types::builtin_implicit_cast(from, to)
                    })
            },
        )?
        .concrete_oid(PolymorphicType::Compatible)
}

impl Storage {
    fn callable_candidates<'a>(
        &'a self,
        written: &'a str,
        transaction: u32,
        include_outputs: bool,
    ) -> impl Iterator<Item = Candidate> + 'a {
        let (qualifier, name) = written
            .split_once('.')
            .map_or((None, written), |(schema, name)| (Some(schema), name));
        let mut next_slot = 0;
        let stored = std::iter::from_fn(move || {
            loop {
                let selected = {
                    let catalog = self.routines.lock().expect("routine catalog lock poisoned");
                    let mut selected = None;
                    while let Some(routine) = catalog.get(next_slot) {
                        let slot = next_slot;
                        next_slot += 1;
                        if routine.database != current_database()
                            || !routine.visible_to(transaction)
                            || routine.name_for(transaction).as_str() != name
                        {
                            continue;
                        }
                        selected = Some((
                            slot,
                            routine.schema_for(transaction),
                            routine_oid(routine),
                            Candidate::stored_in_place(
                                self,
                                transaction,
                                slot,
                                routine,
                                include_outputs,
                            ),
                        ));
                        break;
                    }
                    selected
                };
                let (_, schema, oid, prepared) = selected?;
                let rank = if let Some(qualifier) = qualifier {
                    if qualifier != schema.as_str() {
                        continue;
                    }
                    0
                } else {
                    let Some(rank) = self.path_namespace_rank(schema.as_str(), transaction) else {
                        continue;
                    };
                    rank
                };
                let Some((mut candidate, catalog_types)) = prepared else {
                    continue;
                };
                if candidate
                    .resolve_catalog_types(self, transaction, oid, catalog_types)
                    .is_some()
                {
                    candidate.rank = rank;
                    return Some(candidate);
                }
            }
        });
        let builtin = builtin_callable_signatures(name).filter_map(move |signature| {
            // A catalog-owned SQL implementation retains its executable body.
            // The virtual declaration is the same identity, not an overload.
            if self
                .routine_slot_by_oid(signature.oid, transaction)
                .is_some()
            {
                return None;
            }
            let rank = if let Some(qualifier) = qualifier {
                if qualifier != signature.schema {
                    return None;
                }
                0
            } else {
                self.path_namespace_rank(signature.schema, transaction)?
            };
            Some(Candidate::builtin(rank, signature, include_outputs))
        });
        stored.chain(builtin)
    }

    pub(crate) fn builtin_call_mapping(
        routine_oid: i32,
        argument_names: &[Option<&str>],
        written_count: usize,
        explicit_variadic: bool,
    ) -> Option<[u8; MAX_ROUTINE_ARGUMENTS]> {
        let signature = crate::sql::catalog::builtin_callable_by_oid(routine_oid)?;
        let written = signature.argument_names;
        Candidate::builtin(0, signature, false).map_names(
            &|index| written.get(index).copied().unwrap_or(""),
            argument_names,
            written_count,
            explicit_variadic,
        )
    }

    pub(crate) fn builtin_call_input_oids(
        &self,
        routine_oid: i32,
        argument_names: &[Option<&str>],
        actual_oids: &[i32],
        explicit_variadic: bool,
        txid: u32,
    ) -> Option<[i32; MAX_ROUTINE_ARGUMENTS]> {
        self.builtin_call_parameter_oids(
            routine_oid,
            argument_names,
            actual_oids,
            explicit_variadic,
            txid,
        )
        .map(|mut expected| {
            for oid in &mut expected {
                if *oid == oid::ANY {
                    *oid = oid::UNKNOWN;
                }
            }
            expected
        })
    }

    /// The input types a built-in call imposes on its arguments; an unknown
    /// argument of pseudo-type `"any"` stays `"any"`, which leaves a parameter
    /// in that position undetermined, as in PostgreSQL (`pg_typeof($1)`).
    pub(crate) fn builtin_call_parameter_oids(
        &self,
        routine_oid: i32,
        argument_names: &[Option<&str>],
        actual_oids: &[i32],
        explicit_variadic: bool,
        txid: u32,
    ) -> Option<[i32; MAX_ROUTINE_ARGUMENTS]> {
        let signature = crate::sql::catalog::builtin_callable_by_oid(routine_oid)?;
        let candidate = Candidate::builtin(0, signature, false);
        if !candidate.accepts(self, txid, argument_names, actual_oids, explicit_variadic) {
            return None;
        }
        let mapping = candidate.mapping(
            self,
            txid,
            argument_names,
            actual_oids.len(),
            explicit_variadic,
        )?;
        let mut declared = [oid::UNKNOWN; MAX_ROUTINE_ARGUMENTS];
        for (input, mapped) in declared.iter_mut().zip(mapping).take(actual_oids.len()) {
            *input = candidate.parameter_oid(usize::from(mapped), !explicit_variadic);
        }
        self.bind_builtin_input_types(&declared[..actual_oids.len()], actual_oids, txid)
    }

    fn bind_builtin_input_types(
        &self,
        declared: &[i32],
        actual: &[i32],
        txid: u32,
    ) -> Option<[i32; MAX_ROUTINE_ARGUMENTS]> {
        if declared.len() != actual.len() || actual.len() > MAX_ROUTINE_ARGUMENTS {
            return None;
        }
        let mut binding = PolymorphicBinding::EMPTY;
        for (&declared, &actual) in declared.iter().zip(actual) {
            if let Some(kind) = polymorphic(declared)
                && actual != oid::UNKNOWN
            {
                binding.bind(kind, base_oid(self, txid, actual))?;
            }
        }
        let binding = binding.resolve(self, txid)?;
        let mut expected = [oid::UNKNOWN; MAX_ROUTINE_ARGUMENTS];
        for ((output, &declared), &actual) in expected.iter_mut().zip(declared).zip(actual) {
            *output = if declared == oid::ANY {
                if actual == oid::UNKNOWN {
                    oid::ANY
                } else {
                    actual
                }
            } else if let Some(kind) = polymorphic(declared) {
                binding.concrete_oid(kind)?
            } else {
                declared
            };
        }
        Some(expected)
    }

    pub(crate) fn builtin_operator_input_oids(
        &self,
        name: &str,
        left: Option<i32>,
        right: Option<i32>,
        txid: u32,
    ) -> Option<(Option<i32>, Option<i32>)> {
        let (expected_left, expected_right) =
            crate::sql::catalog::builtin_operator_input_oids(name, left, right)?;
        let mut declared = [oid::UNKNOWN; 2];
        let mut actual = [oid::UNKNOWN; 2];
        let mut positions = [None; 2];
        let mut count = 0;
        for (position, (source, target)) in positions
            .iter_mut()
            .zip([(left, expected_left), (right, expected_right)])
        {
            match (source, target) {
                (Some(source), Some(target)) => {
                    declared[count] = target;
                    actual[count] = source;
                    *position = Some(count);
                    count += 1;
                }
                (None, None) => {}
                _ => return None,
            }
        }
        let bound = self.bind_builtin_input_types(&declared[..count], &actual[..count], txid)?;
        let input = |index: usize| match bound[index] {
            oid::ANY => oid::UNKNOWN,
            bound => bound,
        };
        Some((positions[0].map(input), positions[1].map(input)))
    }

    /// The common element type that PostgreSQL selects for one call's
    /// `anycompatible` inputs. Each input is `(is_array, type_oid)`; unknown
    /// inputs are skipped as in parse analysis. `None` means no common type.
    pub(crate) fn compatible_element_oid(&self, inputs: &[(bool, i32)], txid: u32) -> Option<i32> {
        compatible_binding(inputs, |oid| base_oid(self, txid, oid))?
            .resolve(self, txid)?
            .concrete_oid(PolymorphicType::Compatible)
    }

    pub(crate) fn builtin_call_result_oid(
        &self,
        routine_oid: i32,
        argument_names: &[Option<&str>],
        argument_oids: &[i32],
        explicit_variadic: bool,
        transaction: u32,
    ) -> Option<i32> {
        let signature = crate::sql::catalog::builtin_callable_by_oid(routine_oid)?;
        let Some(result_kind) = polymorphic(signature.result_oid) else {
            return Some(signature.result_oid);
        };
        let candidate = Candidate::builtin(0, signature, false);
        let mapping = candidate.mapping(
            self,
            transaction,
            argument_names,
            argument_oids.len(),
            explicit_variadic,
        )?;
        let mut binding = PolymorphicBinding::EMPTY;
        for (actual, input) in argument_oids.iter().zip(mapping) {
            let expected = candidate.parameter_oid(usize::from(input), !explicit_variadic);
            if let Some(kind) = polymorphic(expected)
                && *actual != oid::UNKNOWN
            {
                binding.bind(kind, base_oid(self, transaction, *actual))?;
            }
        }
        binding
            .resolve(self, transaction)?
            .concrete_oid(result_kind)
    }

    pub(crate) fn procedure_call_parameter_oids(
        &self,
        name: &str,
        argument_names: &[Option<&str>],
        explicit_variadic: bool,
        actual_oids: &[i32],
        txid: u32,
    ) -> Option<[i32; MAX_ROUTINE_ARGUMENTS]> {
        let RoutineCallSelection::Stored(slot) = self.select_routine_call(
            name,
            argument_names,
            actual_oids,
            explicit_variadic,
            txid,
            RoutineCallKind::Procedure,
        ) else {
            return None;
        };
        let (prepared, oid) = {
            let catalog = self.routines.lock().expect("routine catalog lock poisoned");
            let routine = catalog.get(slot)?;
            (
                Candidate::stored_in_place(self, txid, slot, routine, true),
                routine_oid(routine),
            )
        };
        let (mut candidate, catalog_types) = prepared?;
        candidate.resolve_catalog_types(self, txid, oid, catalog_types)?;
        let mapping = candidate.mapping(
            self,
            txid,
            argument_names,
            actual_oids.len(),
            explicit_variadic,
        )?;
        let mut expected = [oid::UNKNOWN; MAX_ROUTINE_ARGUMENTS];
        for (index, actual) in actual_oids.iter().enumerate() {
            let declared = candidate.parameter_oid(usize::from(mapping[index]), !explicit_variadic);
            expected[index] = if polymorphic(declared).is_some() {
                *actual
            } else {
                declared
            };
        }
        Some(expected)
    }

    pub(crate) fn select_routine_call(
        &self,
        name: &str,
        argument_names: &[Option<&str>],
        argument_oids: &[i32],
        explicit_variadic: bool,
        transaction: u32,
        kind: RoutineCallKind,
    ) -> RoutineCallSelection {
        if argument_oids.len() > MAX_ROUTINE_ARGUMENTS
            || (!argument_names.is_empty() && argument_names.len() != argument_oids.len())
        {
            return RoutineCallSelection::Absent;
        }
        let candidates = || {
            self.callable_candidates(
                name,
                transaction,
                matches!(kind, RoutineCallKind::Procedure),
            )
        };
        let admitted = |candidate: &Candidate| {
            candidate.accepts(
                self,
                transaction,
                argument_names,
                argument_oids,
                explicit_variadic,
            )
        };
        let visible = |candidate: &Candidate| {
            !candidates().any(|other| {
                admitted(&other)
                    && other.selected() != candidate.selected()
                    && (other.rank() < candidate.rank()
                        || other.rank() == candidate.rank()
                            && !explicit_variadic
                            && other.variadic_index().is_none()
                            && candidate.variadic_index().is_some())
                    && candidate.same_expanded_signature(
                        self,
                        transaction,
                        &other,
                        argument_names,
                        argument_oids.len(),
                        explicit_variadic,
                    )
            })
        };
        let best = candidates()
            .filter(|candidate| admitted(candidate) && visible(candidate))
            .map(|candidate| {
                candidate.score(
                    self,
                    transaction,
                    argument_names,
                    argument_oids,
                    explicit_variadic,
                )
            })
            .max();
        let Some(best) = best else {
            return RoutineCallSelection::Absent;
        };
        let competitive = |candidate: &Candidate| {
            admitted(candidate)
                && visible(candidate)
                && candidate.score(
                    self,
                    transaction,
                    argument_names,
                    argument_oids,
                    explicit_variadic,
                ) == best
        };
        let mut unknown_categories = [None; MAX_ROUTINE_ARGUMENTS];
        let mut unknown_preferred = [false; MAX_ROUTINE_ARGUMENTS];
        for (index, actual) in argument_oids.iter().enumerate() {
            if *actual != oid::UNKNOWN {
                continue;
            }
            let mut selected = None;
            let mut mixed = false;
            let mut string = false;
            for candidate in candidates().filter(|candidate| competitive(candidate)) {
                let mapping = candidate
                    .mapping(
                        self,
                        transaction,
                        argument_names,
                        argument_oids.len(),
                        explicit_variadic,
                    )
                    .expect("admitted input mapping");
                let expected =
                    candidate.parameter_oid(usize::from(mapping[index]), !explicit_variadic);
                let current = category(self, transaction, expected);
                mixed |= selected.is_some_and(|prior| prior != current);
                selected = Some(current);
                string |= current == "S";
            }
            let chosen = if string {
                Some("S")
            } else if !mixed {
                selected
            } else {
                None
            };
            unknown_categories[index] = chosen;
            if let Some(chosen) = chosen {
                unknown_preferred[index] = candidates()
                    .filter(|candidate| competitive(candidate))
                    .any(|candidate| {
                        let mapping = candidate
                            .mapping(
                                self,
                                transaction,
                                argument_names,
                                argument_oids.len(),
                                explicit_variadic,
                            )
                            .expect("admitted input mapping");
                        let expected = candidate
                            .parameter_oid(usize::from(mapping[index]), !explicit_variadic);
                        category(self, transaction, expected) == chosen && preferred_type(expected)
                    });
            }
        }
        // `func_select_candidate`: when every unknown input resolved to one
        // category, keep the candidates that match it; when none match, or
        // a conflict left some input unresolved, all candidates stay.
        let resolved = argument_oids
            .iter()
            .enumerate()
            .all(|(index, actual)| *actual != oid::UNKNOWN || unknown_categories[index].is_some());
        let matches_unknowns = |candidate: &Candidate| {
            let mapping = candidate
                .mapping(
                    self,
                    transaction,
                    argument_names,
                    argument_oids.len(),
                    explicit_variadic,
                )
                .expect("admitted input mapping");
            !argument_oids.iter().enumerate().any(|(index, actual)| {
                if *actual != oid::UNKNOWN {
                    return false;
                }
                let expected =
                    candidate.parameter_oid(usize::from(mapping[index]), !explicit_variadic);
                unknown_categories[index]
                    .is_some_and(|chosen| category(self, transaction, expected) != chosen)
                    || unknown_preferred[index] && !preferred_type(expected)
            })
        };
        let filtered = resolved
            && candidates()
                .any(|candidate| competitive(&candidate) && matches_unknowns(&candidate));
        let remaining = |candidate: &Candidate| {
            competitive(candidate) && (!filtered || matches_unknowns(candidate))
        };
        let mut remaining_candidates = candidates().filter(|candidate| remaining(candidate));
        let mut chosen = remaining_candidates.next();
        if chosen.is_some() && remaining_candidates.next().is_some() {
            chosen = None;
            // Last gasp: with known and unknown inputs whose known types all
            // agree, treat the unknowns as that type and accept a unique
            // implicitly coercible candidate.
            let mut known = argument_oids
                .iter()
                .copied()
                .filter(|actual| *actual != oid::UNKNOWN);
            if let Some(known_type) = known.next()
                && known.all(|actual| actual == known_type)
                && argument_oids.contains(&oid::UNKNOWN)
            {
                let assumed = [known_type; MAX_ROUTINE_ARGUMENTS];
                let assumed = &assumed[..argument_oids.len()];
                let mut coercible = candidates().filter(|candidate| {
                    remaining(candidate)
                        && candidate.accepts(
                            self,
                            transaction,
                            argument_names,
                            assumed,
                            explicit_variadic,
                        )
                });
                chosen = coercible.next().filter(|_| coercible.next().is_none());
            }
            if chosen.is_none() {
                return RoutineCallSelection::Ambiguous;
            }
        }
        let (selected, selected_procedure) = chosen
            .map_or((RoutineCallSelection::Absent, false), |candidate| {
                (candidate.selected(), candidate.is_procedure)
            });
        if selected != RoutineCallSelection::Absent
            && matches!(kind, RoutineCallKind::Procedure) != selected_procedure
        {
            RoutineCallSelection::WrongKind {
                is_procedure: selected_procedure,
            }
        } else {
            selected
        }
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    #[test]
    fn explicit_variadic_preserves_fixed_signature_mapping() {
        crate::mem::guard::forbid_alloc(|| {
            let parameters = [("marker", false), ("value", false)];
            let mapping = map_parameter_positions(
                2,
                None,
                |index| parameters.get(index).copied(),
                &[Some("value"), Some("marker")],
                2,
                true,
            )
            .unwrap();
            assert_eq!(&mapping[..2], &[1, 0]);
            assert!(
                map_parameter_positions(
                    2,
                    None,
                    |index| parameters.get(index).copied(),
                    &[],
                    1,
                    true
                )
                .is_none()
            );
            let single = |index| (index == 0).then_some(("value", false));
            assert!(map_parameter_positions(1, Some(0), single, &[], 2, true).is_none());
            assert!(map_parameter_positions(1, Some(0), single, &[], 1, true).is_some());
        });
    }

    #[test]
    fn builtin_signatures_keep_named_defaults_variadic_and_catalog_identity() {
        let interval = crate::sql::catalog::builtin_callable_by_oid(3464).unwrap();
        assert_eq!(interval.name, "make_interval");
        let mapping =
            Storage::builtin_call_mapping(interval.oid, &[Some("secs"), Some("years")], 2, false)
                .unwrap();
        assert_eq!(&mapping[..2], &[6, 0]);
        assert!(interval.defaults.is_some());
        assert!(
            Storage::builtin_call_mapping(interval.oid, &[Some("unknown")], 1, false).is_none()
        );
        assert!(
            Storage::builtin_call_mapping(interval.oid, &[Some("years"), Some("years")], 2, false)
                .is_none()
        );
        let concat = builtin_callable_signatures("concat").next().unwrap();
        assert!(Storage::builtin_call_mapping(concat.oid, &[], 0, false).is_none());
        for name in ["count", "sum", "row_number", "unnest", "_pg_expandarray"] {
            assert!(builtin_callable_signatures(name).next().is_some(), "{name}");
        }
        assert_eq!(
            crate::sql::catalog::builtin_callable_schema("_pg_expandarray"),
            Some("information_schema")
        );
        assert_eq!(
            crate::sql::catalog::builtin_callable_schema("unnest"),
            Some("pg_catalog")
        );
        assert_eq!(
            crate::sql::catalog::builtin_callable_schema("not_a_builtin"),
            None
        );
    }
    #[test]
    fn array_polymorphism_preserves_vector_identity_and_rejects_mixed_containers() {
        crate::mem::guard::forbid_alloc(|| {
            for vector in [ColType::Int2Vector, ColType::OidVector] {
                let mut binding = PolymorphicBinding::EMPTY;
                binding.bind(PolymorphicType::Array, vector.oid()).unwrap();
                let mut mixed = binding;
                let binding = binding
                    .resolve_with(|oid| oid, |_| None, |_, _| false)
                    .unwrap();
                assert_eq!(
                    binding.concrete_oid(PolymorphicType::Array),
                    Some(vector.oid())
                );
                let element = if vector == ColType::Int2Vector {
                    oid::INT2
                } else {
                    oid::OID
                };
                assert_eq!(
                    binding.concrete_oid(PolymorphicType::Element),
                    Some(element)
                );
                let ordinary = super::super::array_oid_for_element(element).unwrap();
                assert!(mixed.bind(PolymorphicType::Array, ordinary).is_none());
                assert!(
                    super::super::polymorphic_element_oid(PolymorphicType::NonArray, vector.oid())
                        .is_none()
                );
            }
            let mut compatible = PolymorphicBinding::EMPTY;
            compatible
                .bind(PolymorphicType::CompatibleArray, ColType::Int2Vector.oid())
                .unwrap();
            let compatible = compatible
                .resolve_with(|oid| oid, |_| None, |_, _| false)
                .unwrap();
            assert_eq!(
                compatible.concrete_oid(PolymorphicType::CompatibleArray),
                Some(crate::sql::types::ArrElem::Int2.array_oid())
            );
        });
    }
}
