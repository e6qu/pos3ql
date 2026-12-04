//! The order in which PostgreSQL's parse analysis reaches a statement's
//! expressions, which decides the first `$n` a SQL function body rejects.
//!
//! Analysis visits a query's clauses in a fixed order unrelated to where they
//! are written (`transformSelectStmt` analyses FROM before the select list,
//! `transformUpdateStmt` analyses WHERE and RETURNING before SET), and within
//! one clause from left to right, descending into a subquery where it stands.
//! The parser tracks, for each query level open at a `$n`, the rank of the
//! clause being parsed and where the nested query began; comparing those keys
//! orders parameters as analysis would.

use super::{PARSE_MESSAGE_BYTES, ParseError, Parser};
use crate::sql::eval::sqlstate;
use crate::stack_format;

/// The most query levels a statement with limited parameters nests.
pub(super) const MAX_QUERY_LEVELS: usize = 64;

/// Clause ranks of one query level, in `transformSelectStmt`'s order. A
/// query level holding a WITH clause and a set operation uses `WITH`, `FROM`
/// for its body, and the trailing clauses' ranks.
pub(super) mod rank {
    pub(in crate::sql::parser) const WITH: u8 = 0;
    pub(in crate::sql::parser) const FROM: u8 = 1;
    pub(in crate::sql::parser) const SELECT_LIST: u8 = 2;
    pub(in crate::sql::parser) const WHERE: u8 = 3;
    pub(in crate::sql::parser) const HAVING: u8 = 4;
    pub(in crate::sql::parser) const ORDER_BY: u8 = 5;
    pub(in crate::sql::parser) const GROUP_BY: u8 = 6;
    pub(in crate::sql::parser) const DISTINCT_ON: u8 = 7;
    pub(in crate::sql::parser) const OFFSET: u8 = 8;
    pub(in crate::sql::parser) const LIMIT: u8 = 9;
    pub(in crate::sql::parser) const WINDOW: u8 = 10;
    /// `transformUpdateStmt` and `transformDeleteStmt`: FROM or USING, WHERE,
    /// RETURNING, then UPDATE's SET list.
    pub(in crate::sql::parser) const DML_RETURNING: u8 = 11;
    pub(in crate::sql::parser) const UPDATE_SET: u8 = 12;
    /// `transformInsertStmt`: the source, the ON CONFLICT arbiter, its SET
    /// list and WHERE, then RETURNING.
    pub(in crate::sql::parser) const CONFLICT_ARBITER: u8 = 2;
    pub(in crate::sql::parser) const CONFLICT_SET: u8 = 3;
    pub(in crate::sql::parser) const CONFLICT_WHERE: u8 = 4;
    pub(in crate::sql::parser) const INSERT_RETURNING: u8 = 5;
}

/// One open query level: the clause being parsed, and where the query nested
/// in it last began.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Level {
    rank: u8,
    at: usize,
}

pub(super) struct AnalysisOrder {
    levels: [Level; MAX_QUERY_LEVELS],
    depth: usize,
    first: Option<(u32, usize)>,
    first_key: [Level; MAX_QUERY_LEVELS],
    first_len: usize,
}

impl AnalysisOrder {
    pub(super) const fn new() -> Self {
        Self {
            levels: [Level { rank: 0, at: 0 }; MAX_QUERY_LEVELS],
            depth: 0,
            first: None,
            first_key: [Level { rank: 0, at: 0 }; MAX_QUERY_LEVELS],
            first_len: 0,
        }
    }

    /// Starts a statement at the outermost level.
    pub(super) fn reset(&mut self) {
        self.depth = 0;
        self.levels[0] = Level::default();
    }

    pub(super) fn take_first(&mut self) -> Option<(u32, usize)> {
        self.first_len = 0;
        self.first.take()
    }
}

/// A query level to close with [`Parser::leave_query_level`].
#[must_use]
pub(super) struct QueryLevel(usize);

impl Parser<'_> {
    /// Sets the clause the current query level is parsing; returns the
    /// previous one for a clause written inside another.
    pub(super) fn analysis_clause(&mut self, rank: u8) -> u8 {
        let order = &mut self.analysis_order;
        match order.levels.get_mut(order.depth) {
            Some(level) => core::mem::replace(&mut level.rank, rank),
            None => rank,
        }
    }

    /// Opens a query nested in the current clause, starting at the next
    /// token.
    pub(super) fn enter_query_level(&mut self) -> Result<QueryLevel, ParseError> {
        let at = self.peek_at;
        if let Some(level) = self
            .analysis_order
            .levels
            .get_mut(self.analysis_order.depth)
        {
            level.at = at;
        }
        self.open_level()
    }

    /// Reopens the query level last nested in the current clause, for the
    /// ORDER BY and LIMIT written after a lone SELECT, which belong to it.
    pub(super) fn reenter_query_level(&mut self) -> Result<QueryLevel, ParseError> {
        self.open_level()
    }

    fn open_level(&mut self) -> Result<QueryLevel, ParseError> {
        let order = &mut self.analysis_order;
        let saved = QueryLevel(order.depth);
        order.depth += 1;
        match order.levels.get_mut(order.depth) {
            Some(level) => *level = Level::default(),
            None if self.parameter_limit.is_some() => {
                return Err(ParseError {
                    at: self.peek_at,
                    message: stack_format!(
                        PARSE_MESSAGE_BYTES,
                        "SQL function body nests more than {} queries",
                        MAX_QUERY_LEVELS - 1
                    ),
                    sqlstate: sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    cursor: None,
                    hint: None,
                    near: None,
                    detail: None,
                });
            }
            None => {}
        }
        Ok(saved)
    }

    /// The query level that the ORDER BY and LIMIT written after `body`
    /// belong to: a lone SELECT's own, or else the set operation's, which
    /// the caller has open.
    pub(super) fn trailing_clause_level(
        &mut self,
        body: &crate::sql::ast::SetTree<'_>,
    ) -> Result<QueryLevel, ParseError> {
        match body {
            crate::sql::ast::SetTree::Select(select) if !select.written.values => {
                self.reenter_query_level()
            }
            _ => {
                self.analysis_clause(rank::ORDER_BY);
                Ok(QueryLevel(self.analysis_order.depth))
            }
        }
    }

    pub(super) fn leave_query_level(&mut self, level: QueryLevel) {
        self.analysis_order.depth = level.0;
    }

    /// Records `$n`, written at byte `at`, above the parameter limit; keeps
    /// the one analysis reaches first.
    pub(super) fn note_undefined_parameter(&mut self, n: u32, at: usize) {
        let order = &mut self.analysis_order;
        let depth = order.depth;
        if depth >= MAX_QUERY_LEVELS {
            // Opening the level failed the statement already.
            return;
        }
        let mut key = order.levels;
        key[depth].at = at;
        let earlier = order.first.is_none()
            || key[..=depth]
                .iter()
                .lt(order.first_key[..order.first_len].iter());
        if earlier {
            order.first_key = key;
            order.first_len = depth + 1;
            order.first = Some((n, at));
        }
    }
}
