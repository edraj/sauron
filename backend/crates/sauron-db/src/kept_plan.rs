//! One statement whose plan is kept between calls.
//!
//! diesel prepares a raw `sql_query` anew on every call, so Postgres plans it
//! anew too. That is normally the right trade: planning is cheap and sees the
//! tables as they are now. It is the wrong one for a lookup that cannot name
//! its partition, because planning then costs more for every partition there
//! is, and here that was most of what an ingest batch cost.
//!
//! A kept plan is only as good as the moment it was made. Postgres remakes it
//! when a table it reads is analyzed or changed, not when one simply grows, so
//! it must not cover a partition that is still filling: planned while that was
//! empty, it may walk every row there later on.

use diesel::pg::Pg;
use diesel::query_builder::{AstPass, Query, QueryFragment, QueryId};
use diesel::QueryResult;

/// Run before a [`KeptPlan`], inside a transaction. Left to choose, Postgres
/// compares a plan for this call's few rows with one for a guessed ten, finds
/// the first cheaper, and plans every time after all.
pub(crate) const KEEP_PLAN: &str = "SET LOCAL plan_cache_mode = force_generic_plan";

/// Run after it, so the rest of the transaction is planned as usual.
pub(crate) const PLAN_AS_USUAL: &str = "SET LOCAL plan_cache_mode TO DEFAULT";

/// A raw query that stays prepared for the life of its connection.
///
/// Only for SQL whose text never varies: each distinct text is another
/// statement held on the server, and nothing evicts it.
pub(crate) struct KeptPlan<Q>(pub(crate) Q);

impl<Q: QueryFragment<Pg>> QueryFragment<Pg> for KeptPlan<Q> {
    fn walk_ast<'b>(&'b self, pass: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        self.0.walk_ast(pass)
    }

    fn is_safe_to_cache_prepared(&self, _backend: &Pg) -> QueryResult<bool> {
        Ok(true)
    }
}

// No static id: the statement is looked up by its text.
impl<Q> QueryId for KeptPlan<Q> {
    type QueryId = ();
    const HAS_STATIC_QUERY_ID: bool = false;
}

impl<Q: Query> Query for KeptPlan<Q> {
    type SqlType = Q::SqlType;
}
