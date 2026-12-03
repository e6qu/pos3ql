//! PostgreSQL's spelling suggestion for a missing column (`errorMissingColumn`
//! in `parse_relation.c`): every FROM item of the failing query and of the
//! queries enclosing it is searched, innermost first, for the column whose
//! name is closest to the one written by Levenshtein distance.
//!
//! A FROM item whose name differs from a written qualifier adds that
//! distance as a penalty. A candidate farther than three edits, or differing
//! in more than half of the written name's bytes, is never suggested. The
//! hint names the single closest column, or two equally close ones; three or
//! more at the closest distance give no hint.

use crate::util::StackStr;

/// PostgreSQL's `MAX_FUZZY_DISTANCE`.
const MAX_FUZZY_DISTANCE: usize = 3;

/// Longest name compared, in characters; `NAMEDATALEN - 1` bytes bounds
/// every SQL identifier.
const MAX_NAME_CHARS: usize = crate::sql::lexer::MAX_IDENTIFIER_BYTES;

#[derive(Clone, Copy)]
struct Candidate {
    relation: StackStr<{ crate::sql::lexer::MAX_IDENTIFIER_BYTES }>,
    column: StackStr<{ crate::sql::lexer::MAX_IDENTIFIER_BYTES }>,
}

/// PostgreSQL's `FuzzyAttrMatchState` for one missing column reference.
#[derive(Clone, Copy)]
pub struct ColumnSuggestion<'n> {
    qualifier: Option<&'n str>,
    name: &'n str,
    distance: usize,
    first: Option<Candidate>,
    second: Option<Candidate>,
    /// The first FROM item answering the qualifier with the exact column,
    /// which exists but is out of reach; PostgreSQL then explains why
    /// instead of suggesting a spelling.
    exact: Option<StackStr<{ crate::sql::lexer::MAX_IDENTIFIER_BYTES }>>,
    /// A second FROM item has the exact column too.
    exact_again: bool,
}

/// PostgreSQL's explanation for a column that exists only out of reach.
pub(crate) enum OutOfReach<'s> {
    /// One FROM item has it.
    In(&'s str),
    /// Several do: the reference must be qualified.
    Several,
}

impl<'n> ColumnSuggestion<'n> {
    pub(crate) fn new(qualifier: Option<&'n str>, name: &'n str) -> Self {
        Self {
            qualifier,
            name,
            distance: MAX_FUZZY_DISTANCE + 1,
            first: None,
            second: None,
            exact: None,
            exact_again: false,
        }
    }

    /// Considers the columns of the FROM item named `relation`, in order.
    /// Dropped columns are passed as empty names and never match.
    pub(crate) fn relation<'c>(
        &mut self,
        relation: &str,
        columns: impl IntoIterator<Item = &'c str>,
    ) {
        let penalty = self
            .qualifier
            .map_or(0, |qualifier| levenshtein(qualifier, relation));
        for column in columns {
            if penalty > self.distance {
                return;
            }
            if column.is_empty() {
                continue;
            }
            if penalty == 0 && column == self.name {
                match self.exact {
                    None => self.exact = Some(StackStr::from_str(relation)),
                    Some(_) => self.exact_again = true,
                }
            }
            let distance = levenshtein(column, self.name);
            if distance > self.name.len() / 2 {
                continue;
            }
            let distance = distance + penalty;
            let candidate = || Candidate {
                relation: StackStr::from_str(relation),
                column: StackStr::from_str(column),
            };
            if distance < self.distance {
                self.distance = distance;
                self.first = Some(candidate());
                self.second = None;
            } else if distance == self.distance {
                if self.second.is_some() {
                    // Too many equally close: only a closer one is useful.
                    self.first = None;
                    self.second = None;
                } else if self.first.is_some() {
                    self.second = Some(candidate());
                }
            }
        }
    }

    /// PostgreSQL's hint, when one column or two equally close columns are
    /// the closest and none matches exactly.
    pub(crate) fn hint(&self) -> Option<StackStr<{ crate::sql::error_position::NOTE_BYTES }>> {
        use core::fmt::Write as _;
        if self.exact.is_some() {
            return None;
        }
        let first = self.first?;
        let mut hint = StackStr::new();
        let _ = match self.second {
            None => write!(
                hint,
                "Perhaps you meant to reference the column \"{}.{}\".",
                first.relation.as_str(),
                first.column.as_str()
            ),
            Some(second) => write!(
                hint,
                "Perhaps you meant to reference the column \"{}.{}\" or the column \"{}.{}\".",
                first.relation.as_str(),
                first.column.as_str(),
                second.relation.as_str(),
                second.column.as_str()
            ),
        };
        Some(hint)
    }

    /// Where the exact column is, when only FROM items out of reach have it.
    pub(crate) fn out_of_reach(&self) -> Option<OutOfReach<'_>> {
        let exact = self.exact.as_ref()?;
        Some(if self.exact_again {
            OutOfReach::Several
        } else {
            OutOfReach::In(exact.as_str())
        })
    }

    pub(crate) fn name(&self) -> &str {
        self.name
    }
}

/// `error` with the suggestion a single relation's columns give, for a
/// query whose only FROM item is `relation`.
pub(crate) fn from_relation(
    error: crate::sql::eval::SqlError,
    qualifier: Option<&str>,
    name: &str,
    relation: &str,
    columns: &[crate::storage::ColumnMeta],
) -> crate::sql::eval::SqlError {
    let mut suggestion = ColumnSuggestion::new(qualifier, name);
    suggestion.relation(relation, columns.iter().map(|column| column.name.as_str()));
    crate::sql::error_position::with_column_suggestion(error, &suggestion)
}

/// PostgreSQL's error for `qualifier.name` (or `name`) missing from the one
/// relation an expression can read, such as a CHECK constraint's table or
/// COPY's target: positioned at the reference during analysis, with the
/// relation's closest column as the hint.
pub(crate) fn missing_relation_column(
    qualifier: Option<&str>,
    name: &str,
    relation: &str,
    columns: &[crate::storage::ColumnMeta],
) -> crate::sql::eval::SqlError {
    use crate::sql::eval::sqlstate;
    let error = match qualifier {
        Some(qualifier) => crate::sql_err!(
            sqlstate::UNDEFINED_COLUMN,
            "column {}.{} does not exist",
            qualifier,
            name
        ),
        None => crate::sql_err!(
            sqlstate::UNDEFINED_COLUMN,
            "column \"{}\" does not exist",
            name
        ),
    };
    from_relation(
        crate::sql::error_position::at_reference(error, qualifier.unwrap_or(name)),
        qualifier,
        name,
        relation,
        columns,
    )
}

std::thread_local! {
    /// The earlier branches of the set operation whose later branch is being
    /// analysed, as `(name, columns)` pairs that outlive the analysis.
    static SET_BRANCHES: core::cell::Cell<Option<(*const SetBranch<'static>, usize)>> =
        const { core::cell::Cell::new(None) };
}

/// A set-operation branch as PostgreSQL's parent query names it in its range
/// table: `*SELECT* n` with the branch's output column names.
pub(crate) type SetBranch<'a> = (&'a str, &'a [&'a str]);

/// Runs the analysis of a set operation's later branch with the `branches`
/// before it in reach of a missing column's spelling suggestion: PostgreSQL
/// adds each analysed branch to the parent query's range table, which the
/// suggestion searches after the branch's own FROM items.
pub(crate) fn with_set_branches<R>(branches: &[SetBranch<'_>], run: impl FnOnce() -> R) -> R {
    struct Restore(Option<(*const SetBranch<'static>, usize)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SET_BRANCHES.with(|current| current.set(self.0));
        }
    }
    let installed = (
        branches.as_ptr().cast::<SetBranch<'static>>(),
        branches.len(),
    );
    let _restore = Restore(SET_BRANCHES.with(|current| current.replace(Some(installed))));
    run()
}

/// Whether a set operation's earlier branches are in reach.
pub(crate) fn set_branches_in_reach() -> bool {
    SET_BRANCHES.with(core::cell::Cell::get).is_some()
}

/// Offers the earlier set-operation branches and the hidden target in
/// reach to `suggestion`.
pub(crate) fn offer_set_branches(suggestion: &mut ColumnSuggestion<'_>) {
    if let Some((branches, count)) = SET_BRANCHES.with(core::cell::Cell::get) {
        // SAFETY: `with_set_branches` keeps the slice borrowed while installed.
        let branches = unsafe { core::slice::from_raw_parts(branches, count) };
        for (relation, columns) in branches {
            suggestion.relation(relation, columns.iter().copied());
        }
    }
    if let Some(branch) = HIDDEN_TARGET.with(core::cell::Cell::get) {
        // SAFETY: `with_hidden_target` keeps the target borrowed while installed.
        let (relation, columns) = unsafe { *branch };
        suggestion.relation(relation, columns.iter().copied());
    }
}

std::thread_local! {
    /// The INSERT target whose source query is being analysed.
    static HIDDEN_TARGET: core::cell::Cell<Option<*const SetBranch<'static>>> =
        const { core::cell::Cell::new(None) };
}

/// Runs the analysis of an `INSERT`'s source query with its `target` (its
/// exposed name and columns) in the enclosing range table, as PostgreSQL
/// adds it: out of the query's reach, but searched for a missing column's
/// spelling and for an out-of-reach column or FROM-clause entry.
pub(crate) fn with_hidden_target<R>(target: &SetBranch<'_>, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<*const SetBranch<'static>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HIDDEN_TARGET.with(|current| current.set(self.0));
        }
    }
    let installed = core::ptr::from_ref(target).cast::<SetBranch<'static>>();
    let _restore = Restore(HIDDEN_TARGET.with(|current| current.replace(Some(installed))));
    run()
}

/// [`with_hidden_target`] for an INSERT target `name` with `columns`.
pub(crate) fn with_insert_target<R>(
    name: &str,
    columns: &[crate::storage::ColumnMeta],
    run: impl FnOnce() -> R,
) -> R {
    let mut names = [""; crate::storage::MAX_COLUMNS];
    for (written, column) in names.iter_mut().zip(columns) {
        *written = column.name.as_str();
    }
    with_hidden_target(&(name, &names[..columns.len()]), run)
}

/// Whether an enclosing INSERT target out of reach is named `name`.
pub(crate) fn hidden_target_named(name: &str) -> bool {
    HIDDEN_TARGET
        .with(core::cell::Cell::get)
        .is_some_and(|target| {
            // SAFETY: `with_hidden_target` keeps the target borrowed while installed.
            unsafe { (*target).0 == name }
        })
}

/// Whether earlier set-operation branches or a hidden target are in reach.
pub(crate) fn enclosing_entries_in_reach() -> bool {
    set_branches_in_reach() || HIDDEN_TARGET.with(core::cell::Cell::get).is_some()
}

/// Levenshtein distance in characters with unit costs, as PostgreSQL's
/// `varstr_levenshtein`. Names beyond the identifier limit never match.
pub(crate) fn levenshtein(source: &str, target: &str) -> usize {
    let target_len = target.chars().count();
    if source.chars().count() > MAX_NAME_CHARS || target_len > MAX_NAME_CHARS {
        return usize::MAX / 2;
    }
    let mut previous = [0usize; MAX_NAME_CHARS + 1];
    let mut current = [0usize; MAX_NAME_CHARS + 1];
    for (index, cell) in previous.iter_mut().enumerate().take(target_len + 1) {
        *cell = index;
    }
    for (row, source_char) in source.chars().enumerate() {
        current[0] = row + 1;
        for (column, target_char) in target.chars().enumerate() {
            let substitution = previous[column] + usize::from(source_char != target_char);
            current[column + 1] = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
        }
        previous[..=target_len].copy_from_slice(&current[..=target_len]);
    }
    previous[target_len]
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    #[test]
    fn levenshtein_counts_character_edits() {
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("abc", "abc"), 0);
        assert_eq!(levenshtein("ä", "a"), 1);
    }

    #[test]
    fn suggests_the_closest_or_two_tied_columns() {
        let mut one = ColumnSuggestion::new(None, "abd");
        one.relation("t", ["abc", "xyz"]);
        assert_eq!(
            one.hint().unwrap().as_str(),
            "Perhaps you meant to reference the column \"t.abc\"."
        );
        let mut two = ColumnSuggestion::new(None, "abd");
        two.relation("t", ["abc", "abe"]);
        assert!(
            two.hint()
                .unwrap()
                .as_str()
                .contains("or the column \"t.abe\"")
        );
        let mut three = ColumnSuggestion::new(None, "abd");
        three.relation("t", ["abc", "abe", "abf"]);
        assert!(three.hint().is_none());
        let mut penalised = ColumnSuggestion::new(Some("t1"), "b");
        penalised.relation("t1", ["a"]);
        penalised.relation("t2", ["b"]);
        assert_eq!(
            penalised.hint().unwrap().as_str(),
            "Perhaps you meant to reference the column \"t2.b\"."
        );
    }
}
