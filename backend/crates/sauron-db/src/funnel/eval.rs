//! Walking one person's events through a funnel, and adding people up.
//!
//! Pure: no database, no clock, no I/O. `fetch` hands over one person at a
//! time, events in time order, so memory is one person's events plus the
//! running totals — never the whole window.
//!
//! # The rules, in one place
//!
//! * A person counts ONCE, at the furthest step they reached.
//! * The conversion window runs from the first step of an attempt. A person who
//!   starts again gets a fresh window.
//! * One event satisfies one step. A funnel of `view, view` needs two views.
//! * Events with the same timestamp are taken in step order: SDKs batch, so two
//!   events in the same millisecond carry no order of their own.
//! * An exclusion removes a person from the whole funnel if it happens after
//!   they reach its `from` step, before they first reach its `to` step, and
//!   inside the conversion window.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use super::def::{Attribution, StepOrder, MAX_STEPS};

/// "This event has no breakdown value."
pub const NO_VALUE: u32 = u32::MAX;
const US_PER_SEC: i64 = 1_000_000;

/// One event, as the walk needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ev {
    /// Microseconds since the epoch.
    pub at: i64,
    /// Bit `i` set: this event matches step `i`.
    pub steps: u16,
    /// Bit `k` set: this event matches exclusion `k`.
    pub excl: u16,
    /// Interned breakdown value, or [`NO_VALUE`].
    pub value: u32,
}

/// The steps one attempt completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chain {
    /// How many steps were completed. At least 1.
    pub len: usize,
    at: [i64; MAX_STEPS],
    value: [u32; MAX_STEPS],
}

impl Chain {
    fn start(e: &Ev) -> Self {
        let mut c = Chain {
            len: 1,
            at: [0; MAX_STEPS],
            value: [NO_VALUE; MAX_STEPS],
        };
        c.at[0] = e.at;
        c.value[0] = e.value;
        c
    }

    fn then(mut self, e: &Ev) -> Self {
        self.at[self.len] = e.at;
        self.value[self.len] = e.value;
        self.len += 1;
        self
    }

    pub fn times(&self) -> &[i64] {
        &self.at[..self.len]
    }

    fn values(&self) -> &[u32] {
        &self.value[..self.len]
    }

    fn open_at(&self, at: i64, window_us: i64) -> bool {
        at - self.at[0] <= window_us
    }
}

#[derive(Debug, Clone)]
pub struct Rules {
    pub steps: usize,
    pub order: StepOrder,
    pub window_us: i64,
    /// `(from, to)` step indices; position is the bit in [`Ev::excl`].
    pub exclusions: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    NeverEntered,
    Excluded,
    Reached(Chain),
}

impl Rules {
    /// Whether this event can begin an attempt.
    fn enters(&self, e: &Ev) -> bool {
        match self.order {
            StepOrder::Any => e.steps != 0,
            _ => e.steps & 1 != 0,
        }
    }

    /// Walk one person's events, which must have been through [`order_ties`].
    ///
    /// `entry` limits which events may START an attempt (half-open, in
    /// microseconds); later steps are never limited by it. That is what makes a
    /// trend bucket mean "people who entered in this period".
    pub fn walk(&self, events: &[Ev], entry: Option<(i64, i64)>) -> Verdict {
        let may_start = |e: &Ev| entry.is_none_or(|(lo, hi)| e.at >= lo && e.at < hi);
        match self.order {
            StepOrder::Any => self.walk_any(events, may_start),
            _ => self.walk_ordered(events, may_start),
        }
    }

    /// `slots[i]` is the newest attempt that has completed step `i`. Newest is
    /// always the best one to continue, because it has the most window left.
    fn walk_ordered(&self, events: &[Ev], may_start: impl Fn(&Ev) -> bool) -> Verdict {
        let mut slots: [Option<Chain>; MAX_STEPS] = [None; MAX_STEPS];
        let mut best: Option<Chain> = None;
        for e in events {
            if e.excl != 0 {
                for (k, &(from, to)) in self.exclusions.iter().enumerate() {
                    let past = best.is_some_and(|b| b.len > to);
                    if e.excl & (1 << k) != 0
                        && !past
                        && slots[from..to]
                            .iter()
                            .flatten()
                            .any(|c| c.open_at(e.at, self.window_us))
                    {
                        return Verdict::Excluded;
                    }
                }
            }
            // Last step first, so an event that matches two steps in a row
            // cannot use the slot it is itself about to fill.
            for i in (0..self.steps).rev() {
                let next = if e.steps & (1 << i) == 0 {
                    None
                } else if i == 0 {
                    may_start(e).then(|| Chain::start(e))
                } else {
                    slots[i - 1]
                        .filter(|c| c.open_at(e.at, self.window_us))
                        .map(|c| c.then(e))
                };
                match next {
                    Some(c) => {
                        slots[i] = Some(c);
                        if best.is_none_or(|b| c.len > b.len) {
                            best = Some(c);
                        }
                    }
                    // Strict: anything but the next step ends the attempt.
                    None if self.order == StepOrder::Strict => slots[i] = None,
                    None => {}
                }
            }
            if best.is_some_and(|b| b.len == self.steps) {
                break;
            }
        }
        best.map_or(Verdict::NeverEntered, Verdict::Reached)
    }

    /// Any order: the most steps completed inside one window, over every event
    /// that could start it. Step `i` of the result is the `i+1`-th step the
    /// person completed, whichever one that was.
    fn walk_any(&self, events: &[Ev], may_start: impl Fn(&Ev) -> bool) -> Verdict {
        let Some(best) = self.best_window(events, may_start) else {
            return Verdict::NeverEntered;
        };
        if !self.exclusions.is_empty() {
            let done_at = (best.len == self.steps).then(|| best.at[best.len - 1]);
            let mut last_step: Option<i64> = None;
            for e in events {
                if e.excl != 0
                    && done_at.is_none_or(|d| e.at < d)
                    && last_step.is_some_and(|t| e.at - t <= self.window_us)
                {
                    return Verdict::Excluded;
                }
                if e.steps != 0 {
                    last_step = Some(e.at);
                }
            }
        }
        Verdict::Reached(best)
    }

    /// The window that completes the most steps, over every event that could
    /// start one. An event can match several steps (`view, view, buy`), so
    /// occurrences are shared out between steps: a small bipartite matching,
    /// grown one event at a time.
    ///
    /// Linear in events. Walking backwards keeps the nearest occurrences of
    /// each KIND of event (which steps it matches) at hand, and a kind that
    /// matches `n` steps can never use more than `n` of them — so a start looks
    /// at a handful of events, not at everything a busy person did afterwards.
    fn best_window(&self, events: &[Ev], may_start: impl Fn(&Ev) -> bool) -> Option<Chain> {
        let mut ahead: Vec<(u16, Vec<usize>)> = Vec::new();
        let mut near: Vec<usize> = Vec::new();
        let mut hits: Vec<usize> = Vec::with_capacity(self.steps);
        let mut best: Option<Chain> = None;
        for (j, e) in events.iter().enumerate().rev() {
            if e.steps == 0 {
                continue;
            }
            let k = ahead
                .iter()
                .position(|&(kind, _)| kind == e.steps)
                .unwrap_or_else(|| {
                    ahead.push((e.steps, Vec::new()));
                    ahead.len() - 1
                });
            ahead[k].1.insert(0, j);
            ahead[k].1.truncate(e.steps.count_ones() as usize);
            if !may_start(e) {
                continue;
            }
            near.clear();
            near.extend(
                ahead
                    .iter()
                    .flat_map(|(_, next)| next)
                    .copied()
                    .filter(|&x| events[x].at - e.at <= self.window_us),
            );
            near.sort_unstable();
            hits.clear();
            let mut owner = [usize::MAX; MAX_STEPS];
            for &x in &near {
                if hits.len() == self.steps {
                    break;
                }
                if self.assign(events, x, &mut owner, &mut 0) {
                    hits.push(x);
                }
            }
            // `>=` while walking backwards: the earliest of equal windows wins.
            if best.is_none_or(|b| hits.len() >= b.len) {
                best = Some(chain_of(events, &hits));
            }
        }
        best
    }

    /// Give event `x` a step of its own, moving earlier events to another step
    /// they also match if that is what it takes.
    fn assign(
        &self,
        events: &[Ev],
        x: usize,
        owner: &mut [usize; MAX_STEPS],
        tried: &mut u16,
    ) -> bool {
        for i in 0..self.steps {
            let bit = 1 << i;
            if events[x].steps & bit == 0 || *tried & bit != 0 {
                continue;
            }
            *tried |= bit;
            let held_by = owner[i];
            if held_by == usize::MAX || self.assign(events, held_by, owner, tried) {
                owner[i] = x;
                return true;
            }
        }
        false
    }
}

fn chain_of(events: &[Ev], hits: &[usize]) -> Chain {
    let mut c = Chain::start(&events[hits[0]]);
    for &x in &hits[1..] {
        c = c.then(&events[x]);
    }
    c
}

/// Put events that share a timestamp in step order, exclusions last.
///
/// The input is already sorted by time; only runs of equal timestamps move.
pub fn order_ties(events: &mut [Ev]) {
    let mut i = 0;
    while i < events.len() {
        let mut j = i + 1;
        while j < events.len() && events[j].at == events[i].at {
            j += 1;
        }
        if j - i > 1 {
            // `trailing_zeros` of 0 is 16: an event matching no step sorts last.
            events[i..j].sort_by_key(|e| e.steps.trailing_zeros());
        }
        i = j;
    }
}

// ---------------------------------------------------------------------------
// Adding people up
// ---------------------------------------------------------------------------

/// Equal-width periods covering the window, for the trend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buckets {
    pub origin_us: i64,
    pub width_us: i64,
    pub count: usize,
}

impl Buckets {
    fn index(&self, at: i64) -> Option<usize> {
        let i = (at - self.origin_us).div_euclid(self.width_us);
        usize::try_from(i).ok().filter(|&i| i < self.count)
    }

    pub fn start(&self, i: usize) -> i64 {
        self.origin_us + self.width_us * i as i64
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrendPoint {
    pub entered: i64,
    pub converted: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Completed this step.
    Converted,
    /// Completed the step before, but not this one.
    Dropped,
}

/// Which people to list, for the drill-down behind a bar.
#[derive(Debug, Clone)]
pub struct PeopleQuery {
    pub step: usize,
    pub outcome: Outcome,
    /// Only people filed under this breakdown value.
    pub value: Option<u32>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct FoundPerson {
    pub entered_us: i64,
    pub distinct_id: String,
    pub last_step_us: i64,
    pub steps_completed: usize,
}

pub type StepCounts = [i64; MAX_STEPS];

/// Running totals over everyone seen so far.
pub struct Totals {
    rules: Rules,
    attribution: Option<(Attribution, usize)>,
    buckets: Option<Buckets>,
    want: Option<PeopleQuery>,
    /// People removed by an exclusion.
    pub excluded: i64,
    pub counts: StepCounts,
    /// `gaps[i]`: how long each person took from step `i` to step `i+1`, in
    /// tenths of a second. Exact values rather than a sketch: four bytes per
    /// conversion is affordable, and a median nobody can reproduce is not.
    pub gaps: Vec<Vec<u32>>,
    /// First step to last, same unit.
    pub whole: Vec<u32>,
    pub trend: Vec<TrendPoint>,
    pub by_value: HashMap<u32, StepCounts>,
    /// The most recent entrants matching `want`, oldest on top.
    found: BinaryHeap<Reverse<FoundPerson>>,
    pub found_total: i64,
}

impl Totals {
    /// Totals for the funnel itself.
    pub fn new(rules: Rules, attribution: Option<(Attribution, usize)>, buckets: Buckets) -> Self {
        let mut t = Self::empty(rules, attribution);
        t.trend = vec![TrendPoint::default(); buckets.count];
        t.buckets = Some(buckets);
        t
    }

    /// Only the list of people behind one bar.
    pub fn people(
        rules: Rules,
        attribution: Option<(Attribution, usize)>,
        want: PeopleQuery,
    ) -> Self {
        let mut t = Self::empty(rules, attribution);
        t.want = Some(want);
        t
    }

    fn empty(rules: Rules, attribution: Option<(Attribution, usize)>) -> Self {
        Self {
            gaps: vec![Vec::new(); rules.steps - 1],
            rules,
            attribution,
            buckets: None,
            want: None,
            excluded: 0,
            counts: [0; MAX_STEPS],
            whole: Vec::new(),
            trend: Vec::new(),
            by_value: HashMap::new(),
            found: BinaryHeap::new(),
            found_total: 0,
        }
    }

    /// Add one person. `events` is everything of theirs that was fetched, in
    /// time order.
    pub fn add(&mut self, distinct_id: &str, events: &mut [Ev]) {
        order_ties(events);
        let chain = match self.rules.walk(events, None) {
            Verdict::NeverEntered => return,
            Verdict::Excluded => {
                self.excluded += 1;
                return;
            }
            Verdict::Reached(c) => c,
        };
        if let Some(want) = self.want.clone() {
            self.collect(&want, distinct_id, &chain, events);
            return;
        }
        bump(&mut self.counts, chain.len);
        let t = chain.times();
        for (gap, pair) in self.gaps.iter_mut().zip(t.windows(2)) {
            gap.push(tenths(pair[1] - pair[0]));
        }
        if chain.len == self.rules.steps {
            self.whole.push(tenths(t[chain.len - 1] - t[0]));
        }
        for (value, len) in self.filed_under(&chain, events) {
            bump(self.by_value.entry(value).or_default(), len);
        }
        self.add_to_trend(&chain, events);
    }

    /// The breakdown values this person counts under, and how far they got
    /// under each.
    fn filed_under(&self, chain: &Chain, events: &[Ev]) -> Vec<(u32, usize)> {
        let Some((attribution, step)) = self.attribution else {
            return Vec::new();
        };
        let present = |v: &&u32| **v != NO_VALUE;
        match attribution {
            Attribution::FirstTouch => {
                let v = chain.values().iter().find(present).copied();
                vec![(v.unwrap_or(NO_VALUE), chain.len)]
            }
            Attribution::LastTouch => {
                let v = chain.values().iter().rev().find(present).copied();
                vec![(v.unwrap_or(NO_VALUE), chain.len)]
            }
            Attribution::Step => match chain.values().get(step) {
                Some(&v) if v != NO_VALUE => vec![(v, chain.len)],
                _ => Vec::new(),
            },
            Attribution::AllSteps => {
                // Grouped by value once, so the cost is this person's events
                // and not events times values: a value can be a request id.
                let mut by_value: Vec<usize> = (0..events.len())
                    .filter(|&i| events[i].steps != 0)
                    .collect();
                by_value.sort_unstable_by_key(|&i| (events[i].value, i));
                let mut own: Vec<Ev> = Vec::new();
                by_value
                    .chunk_by(|&a, &b| events[a].value == events[b].value)
                    .filter_map(|group| {
                        own.clear();
                        for (n, &i) in group.iter().enumerate() {
                            // One blank event stands for whatever came between:
                            // strict order has to see that something did.
                            if n > 0 && group[n - 1] + 1 != i {
                                own.push(Ev {
                                    steps: 0,
                                    excl: 0,
                                    ..events[i]
                                });
                            }
                            // Exclusions already had their say on the whole
                            // person, and an exclusion event carries its own
                            // value, so they do not apply again here.
                            own.push(Ev {
                                excl: 0,
                                ..events[i]
                            });
                        }
                        match self.rules.walk(&own, None) {
                            Verdict::Reached(c) => Some((events[group[0]].value, c.len)),
                            _ => None,
                        }
                    })
                    .collect()
            }
        }
    }

    /// Someone who entered in three different periods counts in all three, each
    /// judged only by the attempts that began in it.
    fn add_to_trend(&mut self, chain: &Chain, events: &[Ev]) {
        let Some(b) = self.buckets else { return };
        let mut entered: Vec<usize> = events
            .iter()
            .filter(|e| self.rules.enters(e))
            .filter_map(|e| b.index(e.at))
            .collect();
        entered.dedup();
        let one_period = entered.len() == 1;
        for i in entered {
            let len = if one_period {
                Some(chain.len)
            } else {
                match self.rules.walk(events, Some((b.start(i), b.start(i + 1)))) {
                    Verdict::Reached(c) => Some(c.len),
                    _ => None,
                }
            };
            if let Some(len) = len {
                self.trend[i].entered += 1;
                self.trend[i].converted += i64::from(len == self.rules.steps);
            }
        }
    }

    fn collect(&mut self, want: &PeopleQuery, distinct_id: &str, chain: &Chain, events: &[Ev]) {
        let len = match want.value {
            None => Some(chain.len),
            Some(v) => self
                .filed_under(chain, events)
                .into_iter()
                .find_map(|(value, len)| (value == v).then_some(len)),
        };
        let hit = match (want.outcome, len) {
            (_, None) => false,
            (Outcome::Converted, Some(len)) => len > want.step,
            (Outcome::Dropped, Some(len)) => len == want.step,
        };
        if !hit {
            return;
        }
        self.found_total += 1;
        let t = chain.times();
        self.found.push(Reverse(FoundPerson {
            entered_us: t[0],
            distinct_id: distinct_id.to_string(),
            last_step_us: t[chain.len - 1],
            steps_completed: len.unwrap_or(chain.len),
        }));
        if self.found.len() > want.limit {
            self.found.pop();
        }
    }

    /// The people collected, most recent entry first.
    pub fn into_people(self) -> (Vec<FoundPerson>, i64) {
        let mut out: Vec<FoundPerson> = self.found.into_iter().map(|Reverse(p)| p).collect();
        out.sort_by(|a, b| b.cmp(a));
        (out, self.found_total)
    }
}

fn bump(counts: &mut StepCounts, len: usize) {
    for c in &mut counts[..len] {
        *c += 1;
    }
}

fn tenths(us: i64) -> u32 {
    u32::try_from(us / (US_PER_SEC / 10)).unwrap_or(u32::MAX)
}

// ---------------------------------------------------------------------------
// Time to convert
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct TimeBin {
    pub from_secs: f64,
    pub to_secs: f64,
    pub count: i64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct TimeSummary {
    pub people: i64,
    pub avg_secs: f64,
    pub median_secs: f64,
    pub bins: Vec<TimeBin>,
}

/// Average, median and an equal-width histogram. `None` when nobody converted.
///
/// The number of bars grows with the cube root of the sample, so forty people
/// are not smeared over sixty bars of one.
pub fn summarize(mut tenths: Vec<u32>) -> Option<TimeSummary> {
    let n = tenths.len();
    if n == 0 {
        return None;
    }
    tenths.sort_unstable();
    let secs = |t: u32| f64::from(t) / 10.0;
    let median = (secs(tenths[(n - 1) / 2]) + secs(tenths[n / 2])) / 2.0;
    let avg = tenths.iter().map(|&t| secs(t)).sum::<f64>() / n as f64;
    let (lo, hi) = (secs(tenths[0]), secs(tenths[n - 1]));
    let bars = if hi > lo {
        ((n as f64).cbrt().ceil() as usize).clamp(1, 60)
    } else {
        1
    };
    let width = if hi > lo {
        (hi - lo) / bars as f64
    } else {
        1.0
    };
    let mut bins: Vec<TimeBin> = (0..bars)
        .map(|i| TimeBin {
            from_secs: lo + width * i as f64,
            to_secs: lo + width * (i + 1) as f64,
            count: 0,
        })
        .collect();
    for &t in &tenths {
        // The largest value sits exactly on the last edge.
        let i = (((secs(t) - lo) / width) as usize).min(bars - 1);
        bins[i].count += 1;
    }
    Some(TimeSummary {
        people: n as i64,
        avg_secs: avg,
        median_secs: median,
        bins,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400 * US_PER_SEC;
    const A: u16 = 1;
    const B: u16 = 2;
    const C: u16 = 4;

    fn rules(order: StepOrder, steps: usize) -> Rules {
        Rules {
            steps,
            order,
            window_us: 14 * DAY,
            exclusions: Vec::new(),
        }
    }

    fn ev(at_secs: i64, steps: u16) -> Ev {
        Ev {
            at: at_secs * US_PER_SEC,
            steps,
            excl: 0,
            value: NO_VALUE,
        }
    }

    fn x(at_secs: i64) -> Ev {
        Ev {
            excl: 1,
            ..ev(at_secs, 0)
        }
    }

    fn reached(r: &Rules, events: &[Ev]) -> usize {
        let mut events = events.to_vec();
        order_ties(&mut events);
        match r.walk(&events, None) {
            Verdict::Reached(c) => c.len,
            Verdict::NeverEntered => 0,
            Verdict::Excluded => panic!("excluded"),
        }
    }

    fn excluded(r: &Rules, events: &[Ev]) -> bool {
        let mut events = events.to_vec();
        order_ties(&mut events);
        r.walk(&events, None) == Verdict::Excluded
    }

    // --- sequential ---------------------------------------------------------

    #[test]
    fn steps_count_in_order_with_anything_between() {
        let r = rules(StepOrder::Sequential, 3);
        assert_eq!(reached(&r, &[ev(1, A), ev(2, 0), ev(3, B), ev(4, C)]), 3);
        assert_eq!(reached(&r, &[ev(1, B), ev(2, A), ev(3, C)]), 1);
        assert_eq!(reached(&r, &[ev(1, B), ev(2, C)]), 0, "never entered");
        assert_eq!(reached(&r, &[ev(1, A), ev(2, C), ev(3, B)]), 2);
    }

    /// The old query matched step 2 at-or-after step 1's own time, so one event
    /// satisfied both and `view, view` always converted at 100%.
    #[test]
    fn a_repeated_event_needs_two_occurrences() {
        let r = rules(StepOrder::Sequential, 2);
        assert_eq!(reached(&r, &[ev(1, A | B)]), 1);
        assert_eq!(reached(&r, &[ev(1, A | B), ev(2, A | B)]), 2);
        let any = rules(StepOrder::Any, 2);
        assert_eq!(reached(&any, &[ev(1, A | B)]), 1);
        assert_eq!(reached(&any, &[ev(1, A | B), ev(2, A | B)]), 2);
    }

    #[test]
    fn the_window_runs_from_the_first_step() {
        let mut r = rules(StepOrder::Sequential, 3);
        r.window_us = 10 * US_PER_SEC;
        assert_eq!(
            reached(&r, &[ev(0, A), ev(9, B), ev(10, C)]),
            3,
            "inclusive"
        );
        // B is within 10s of A and C within 10s of B, but not C of A.
        assert_eq!(reached(&r, &[ev(0, A), ev(9, B), ev(11, C)]), 2);
    }

    /// Taking only the earliest first step would report this person as dropped.
    #[test]
    fn a_second_attempt_gets_a_fresh_window() {
        let mut r = rules(StepOrder::Sequential, 2);
        r.window_us = 10 * US_PER_SEC;
        assert_eq!(reached(&r, &[ev(0, A), ev(100, A), ev(105, B)]), 2);
    }

    #[test]
    fn a_restart_does_not_lose_progress_already_made() {
        let r = rules(StepOrder::Sequential, 3);
        assert_eq!(reached(&r, &[ev(1, A), ev(2, B), ev(3, A), ev(4, C)]), 3);
    }

    #[test]
    fn same_timestamp_events_are_taken_in_step_order() {
        let r = rules(StepOrder::Sequential, 3);
        assert_eq!(reached(&r, &[ev(1, C), ev(1, B), ev(1, A)]), 3);
    }

    // --- strict -------------------------------------------------------------

    #[test]
    fn strict_allows_nothing_between() {
        let r = rules(StepOrder::Strict, 3);
        assert_eq!(reached(&r, &[ev(1, A), ev(2, B), ev(3, C)]), 3);
        assert_eq!(reached(&r, &[ev(1, A), ev(2, 0), ev(3, B)]), 1);
        assert_eq!(reached(&r, &[ev(1, A), ev(2, B), ev(3, 0), ev(4, C)]), 2);
        assert_eq!(reached(&r, &[ev(1, A), ev(2, A), ev(3, B)]), 2, "retry");
    }

    // --- any order ----------------------------------------------------------

    #[test]
    fn any_order_counts_steps_however_they_come() {
        let r = rules(StepOrder::Any, 3);
        assert_eq!(reached(&r, &[ev(1, C), ev(2, A), ev(3, B)]), 3);
        assert_eq!(reached(&r, &[ev(1, C), ev(2, C)]), 1);
    }

    #[test]
    fn any_order_uses_the_best_window() {
        let mut r = rules(StepOrder::Any, 3);
        r.window_us = 10 * US_PER_SEC;
        // No window starting at the first event holds all three.
        assert_eq!(reached(&r, &[ev(0, A), ev(20, B), ev(25, C), ev(29, A)]), 3);
        assert_eq!(reached(&r, &[ev(0, A), ev(20, B), ev(40, C)]), 1);
    }

    /// A greedy assignment gives the first event step A and strands the second,
    /// which matches nothing else.
    #[test]
    fn any_order_shares_out_events_that_match_two_steps() {
        let r = rules(StepOrder::Any, 2);
        assert_eq!(reached(&r, &[ev(1, A | B), ev(2, A)]), 2);
    }

    // --- exclusions ---------------------------------------------------------

    #[test]
    fn an_exclusion_between_its_steps_removes_the_person() {
        let mut r = rules(StepOrder::Sequential, 3);
        r.exclusions = vec![(0, 1)];
        assert!(excluded(&r, &[ev(1, A), x(2), ev(3, B)]));
        assert!(
            excluded(&r, &[ev(1, A), x(2)]),
            "even without the next step"
        );
        assert_eq!(reached(&r, &[x(0), ev(1, A), ev(3, B)]), 2, "before");
        assert_eq!(
            reached(&r, &[ev(1, A), ev(2, B), x(3), ev(4, C)]),
            3,
            "after"
        );
        assert_eq!(
            reached(&r, &[ev(1, A), ev(2, B), ev(3, A), x(4), ev(5, C)]),
            3,
            "already past the gap, so starting over does not reopen it"
        );
    }

    #[test]
    fn an_exclusion_outside_the_window_does_not_count() {
        let mut r = rules(StepOrder::Sequential, 2);
        r.window_us = 10 * US_PER_SEC;
        r.exclusions = vec![(0, 1)];
        assert_eq!(reached(&r, &[ev(0, A), x(11)]), 1);
    }

    #[test]
    fn exclusions_apply_in_any_order_until_the_funnel_is_done() {
        let mut r = rules(StepOrder::Any, 2);
        r.exclusions = vec![(0, 1)];
        assert!(excluded(&r, &[ev(1, B), x(2), ev(3, A)]));
        assert_eq!(reached(&r, &[ev(1, B), ev(2, A), x(3)]), 2);
    }

    // --- against an exhaustive search ---------------------------------------

    /// The furthest a person could get, by trying every event for every step.
    /// Slow and obviously right, which is what the real walk is held to.
    fn exhaustive(r: &Rules, ev: &[Ev], used: &mut Vec<usize>, done: u16) -> usize {
        let mut best = used.len();
        for x in 0..ev.len() {
            let first = used.first().map_or(ev[x].at, |&f| ev[f].at);
            let after = used.last().is_none_or(|&l| match r.order {
                StepOrder::Strict => x == l + 1,
                StepOrder::Sequential => x > l,
                StepOrder::Any => x > l,
            });
            if !after || ev[x].at - first > r.window_us {
                continue;
            }
            for i in 0..r.steps {
                let bit = 1 << i;
                let in_turn = r.order == StepOrder::Any || i == used.len();
                if in_turn && done & bit == 0 && ev[x].steps & bit != 0 {
                    used.push(x);
                    best = best.max(exhaustive(r, ev, used, done | bit));
                    used.pop();
                }
            }
        }
        best
    }

    #[test]
    fn the_walk_agrees_with_an_exhaustive_search() {
        // A fixed linear congruential generator: varied, and the same every run.
        let mut seed = 0x5eed_u64;
        let mut rand = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut furthest = [0usize; 4];
        for case in 0..6_000 {
            let mut r = rules(
                [StepOrder::Sequential, StepOrder::Strict, StepOrder::Any][case % 3],
                2 + rand(2) as usize,
            );
            r.window_us = (1 + rand(12) as i64) * US_PER_SEC;
            // Overlapping steps in half the cases: one event, several steps.
            let overlap = rand(2) == 0;
            let mut at = 0;
            let events: Vec<Ev> = (0..rand(8))
                .map(|_| {
                    // Distinct times: ties are ordered by `order_ties`, and
                    // have their own test.
                    at += 1 + rand(5) as i64;
                    let steps = if overlap {
                        rand(1 << r.steps) as u16
                    } else {
                        ((1u64 << rand(r.steps as u64 + 1)) & ((1 << r.steps) - 1)) as u16
                    };
                    ev(at, steps)
                })
                .collect();
            let want = exhaustive(&r, &events, &mut Vec::new(), 0);
            assert_eq!(reached(&r, &events), want, "{r:?}\n{events:?}");
            furthest[want] += 1;
        }
        assert!(
            furthest.iter().all(|&n| n > 300),
            "the cases must cover every outcome to mean anything: {furthest:?}"
        );
    }

    // --- totals -------------------------------------------------------------

    /// One person can be a bot, or a shared id, with an event a second for
    /// weeks. The work has to grow with their events, not with the square.
    #[test]
    fn a_very_busy_person_is_still_quick() {
        let n = 200_000;
        let started = std::time::Instant::now();
        // `view, view, buy` and nobody ever buys: no window is ever complete.
        let views: Vec<Ev> = (0..n).map(|i| ev(i, A | B)).collect();
        assert_eq!(reached(&rules(StepOrder::Any, 3), &views), 2);
        // Every event has a value of its own.
        let mut own_values: Vec<Ev> = (0..n)
            .map(|i| Ev {
                value: i as u32,
                ..ev(i, if i % 2 == 0 { A } else { B })
            })
            .collect();
        let mut t = Totals::new(
            rules(StepOrder::Sequential, 2),
            Some((Attribution::AllSteps, 0)),
            buckets(),
        );
        t.add("bot", &mut own_values);
        assert_eq!(t.by_value.len(), n as usize / 2, "only the `A`s enter");
        // The quadratic version took minutes; this takes well under a second.
        assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
    }

    /// Splitting a person by value must not hide what came between two steps.
    #[test]
    fn strict_order_still_sees_other_values_between_steps() {
        let split = |events: &[Ev]| {
            let mut t = Totals::new(
                rules(StepOrder::Strict, 2),
                Some((Attribution::AllSteps, 0)),
                buckets(),
            );
            t.add("p", &mut events.to_vec());
            t.by_value.get(&1).map(|c| [c[0], c[1]])
        };
        let (a, b) = (valued(1, A, 1), valued(3, B, 1));
        assert_eq!(split(&[a, b]), Some([1, 1]));
        assert_eq!(split(&[a, valued(2, A, 2), b]), Some([1, 0]));
        assert_eq!(split(&[a, valued(2, 0, 1), b]), Some([1, 0]));
    }

    fn buckets() -> Buckets {
        Buckets {
            origin_us: 0,
            width_us: DAY,
            count: 5,
        }
    }

    fn day(d: i64, steps: u16) -> Ev {
        ev(d * 86_400 + 60, steps)
    }

    #[test]
    fn people_count_once_at_the_furthest_step() {
        let mut t = Totals::new(rules(StepOrder::Sequential, 3), None, buckets());
        t.add("p1", &mut [ev(0, A), ev(10, B), ev(40, C), ev(50, A)]);
        t.add("p2", &mut [ev(0, A), ev(20, B)]);
        t.add("p3", &mut [ev(0, B)]);
        assert_eq!(t.counts[..3], [2, 2, 1]);
        assert_eq!(t.gaps[0], [100, 200]);
        assert_eq!(t.whole, [400]);
    }

    #[test]
    fn the_trend_judges_each_period_by_its_own_attempts() {
        let mut r = rules(StepOrder::Sequential, 2);
        r.window_us = DAY;
        let mut t = Totals::new(r, None, buckets());
        // Entered on day 0 and gave up; came back on day 3 and converted.
        t.add("p", &mut [day(0, A), day(3, A), ev(3 * 86_400 + 90, B)]);
        let got: Vec<(i64, i64)> = t.trend.iter().map(|p| (p.entered, p.converted)).collect();
        assert_eq!(got, [(1, 0), (0, 0), (0, 0), (1, 1), (0, 0)]);
        assert_eq!(t.counts[..2], [1, 1], "still one person overall");
    }

    fn valued(at: i64, steps: u16, value: u32) -> Ev {
        Ev {
            value,
            ..ev(at, steps)
        }
    }

    fn broken_down(a: Attribution, step: usize, events: &[Ev]) -> Vec<(u32, [i64; 2])> {
        let mut t = Totals::new(rules(StepOrder::Sequential, 2), Some((a, step)), buckets());
        t.add("p", &mut events.to_vec());
        let mut v: Vec<_> = t.by_value.iter().map(|(k, c)| (*k, [c[0], c[1]])).collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn attribution_decides_which_value_a_person_files_under() {
        let changed = [valued(1, A, 7), valued(2, B, 9)];
        assert_eq!(
            broken_down(Attribution::FirstTouch, 0, &changed),
            [(7, [1, 1])]
        );
        assert_eq!(
            broken_down(Attribution::LastTouch, 0, &changed),
            [(9, [1, 1])]
        );
        assert_eq!(broken_down(Attribution::Step, 1, &changed), [(9, [1, 1])]);
        // Nobody completed both steps with the SAME value.
        assert_eq!(
            broken_down(Attribution::AllSteps, 0, &changed),
            [(7, [1, 0])]
        );

        let missing_first = [valued(1, A, NO_VALUE), valued(2, B, 9)];
        assert_eq!(
            broken_down(Attribution::FirstTouch, 0, &missing_first),
            [(9, [1, 1])],
            "the first value SEEN, not the first step's"
        );
        assert_eq!(broken_down(Attribution::Step, 0, &missing_first), []);
        assert_eq!(
            broken_down(Attribution::FirstTouch, 0, &[valued(1, A, NO_VALUE)]),
            [(NO_VALUE, [1, 0])]
        );
    }

    #[test]
    fn people_lists_match_the_bars() {
        let find = |step, outcome, limit| {
            let mut t = Totals::people(
                rules(StepOrder::Sequential, 3),
                None,
                PeopleQuery {
                    step,
                    outcome,
                    value: None,
                    limit,
                },
            );
            t.add("full", &mut [ev(1, A), ev(2, B), ev(3, C)]);
            t.add("half", &mut [ev(5, A), ev(6, B)]);
            t.add("new", &mut [ev(9, A)]);
            let (people, total) = t.into_people();
            (
                people
                    .into_iter()
                    .map(|p| p.distinct_id)
                    .collect::<Vec<_>>(),
                total,
            )
        };
        let list = |v: &[&str], n| (v.iter().map(|s| s.to_string()).collect::<Vec<_>>(), n);
        assert_eq!(find(1, Outcome::Converted, 10), list(&["half", "full"], 2));
        assert_eq!(find(1, Outcome::Dropped, 10), list(&["new"], 1));
        assert_eq!(find(2, Outcome::Dropped, 10), list(&["half"], 1));
        assert_eq!(
            find(0, Outcome::Converted, 2),
            list(&["new", "half"], 3),
            "the limit keeps the latest and the total still counts everyone"
        );
    }

    #[test]
    fn time_summary_covers_every_person() {
        let s = summarize(vec![100, 200, 300, 1000]).unwrap();
        assert_eq!((s.people, s.median_secs, s.avg_secs), (4, 25.0, 40.0));
        assert_eq!(s.bins.iter().map(|b| b.count).sum::<i64>(), 4);
        assert_eq!(s.bins.last().unwrap().to_secs, 100.0);
        assert_eq!(summarize(vec![50, 50]).unwrap().bins.len(), 1);
        assert!(summarize(vec![]).is_none());
    }
}
