//! Product funnels: how many people got through an ordered list of steps.
//!
//! [`def`] says what a funnel is, `fetch` streams each person's matching events
//! out of Postgres, and [`eval`] walks them. The walking is in Rust rather than
//! SQL because the rules are a small state machine — a conversion window per
//! attempt, step order, exclusions, per-step breakdown values — and one pass
//! over ordered events answers all of it. As chained joins each rule would be
//! its own query, and the counts, times, trend and people lists would each be
//! computed by different SQL that could disagree.

pub mod def;
pub mod eval;
pub mod fetch;
pub mod lookup;
