//! What a funnel IS: its steps and the rules for walking them.
//!
//! One type for the compute request, the cache fingerprint and the saved row,
//! so the three cannot drift into describing different funnels.

use serde::{Deserialize, Serialize};

/// Fewest and most steps a funnel may have.
pub const MIN_STEPS: usize = 2;
pub const MAX_STEPS: usize = 10;
/// Most events one step may match ("any of these").
pub const MAX_EVENTS_PER_STEP: usize = 10;
pub const MAX_EXCLUSIONS: usize = 5;
/// Longest accepted event name. Names are matched against
/// `analytics_events.name`, so a longer value can never match anything real.
pub const MAX_EVENT_NAME_LEN: usize = 200;
/// Longest accepted step label, filter query and breakdown key.
pub const MAX_LABEL_LEN: usize = 120;
pub const MAX_FILTER_LEN: usize = 1000;
pub const MAX_KEY_LEN: usize = 200;
/// Longest accepted conversion window. The date range is capped at a year and
/// every step must fall inside it, so a longer window could never matter.
pub const MAX_WINDOW_DAYS: i64 = 365;

/// Whether other events may come between two steps, and whether their order
/// matters at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepOrder {
    /// Step B happens after step A, with anything in between.
    #[default]
    Sequential,
    /// Step B is the very next event after step A.
    Strict,
    /// The steps happen in any order.
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WindowUnit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    /// Thirty days.
    Month,
}

impl WindowUnit {
    fn secs(self) -> i64 {
        match self {
            WindowUnit::Second => 1,
            WindowUnit::Minute => 60,
            WindowUnit::Hour => 3_600,
            WindowUnit::Day => 86_400,
            WindowUnit::Week => 7 * 86_400,
            WindowUnit::Month => 30 * 86_400,
        }
    }
}

/// How long a person has, counted from their FIRST step, to finish the funnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ConversionWindow {
    pub value: i64,
    pub unit: WindowUnit,
}

impl Default for ConversionWindow {
    fn default() -> Self {
        Self {
            value: 14,
            unit: WindowUnit::Day,
        }
    }
}

impl ConversionWindow {
    /// Saturating, so an absurd `value` is reported by [`FunnelDef::validate`]
    /// rather than wrapping into a small, plausible window.
    pub fn secs(&self) -> i64 {
        self.value.saturating_mul(self.unit.secs())
    }
}

/// One step: any of `events`, optionally narrowed by a search query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(from = "StepWire", into = "StepWire")]
pub struct StepDef {
    /// Matches an event with ANY of these names.
    pub events: Vec<String>,
    /// A query in the Events search language, e.g. `properties.plan:pro`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// What to call the step on screen. Defaults to its event names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// The two spellings a step arrives in. A bare string is the original format:
/// every funnel saved before steps had options is stored that way, and it stays
/// the short form for a step that is just one event. It is also WRITTEN that
/// way, so a plain funnel saved today still opens in a client from before.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StepWire {
    Name(String),
    Full {
        events: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filter: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

impl From<StepDef> for StepWire {
    fn from(s: StepDef) -> Self {
        match s {
            StepDef {
                mut events,
                filter: None,
                label: None,
            } if events.len() == 1 => StepWire::Name(events.remove(0)),
            StepDef {
                events,
                filter,
                label,
            } => StepWire::Full {
                events,
                filter,
                label,
            },
        }
    }
}

impl From<StepWire> for StepDef {
    fn from(w: StepWire) -> Self {
        // Blank optional text means "none", so an emptied input box and an
        // absent field are the same funnel (and the same cache entry).
        let some = |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        match w {
            StepWire::Name(name) => StepDef {
                events: vec![name],
                filter: None,
                label: None,
            },
            StepWire::Full {
                events,
                filter,
                label,
            } => StepDef {
                events,
                filter: some(filter),
                label: some(label),
            },
        }
    }
}

impl StepDef {
    pub fn display_name(&self) -> String {
        self.label
            .clone()
            .unwrap_or_else(|| self.events.join(" / "))
    }
}

/// Remove everyone who did this after reaching step `from` and before reaching
/// step `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExclusionDef {
    pub event: String,
    /// Zero-based step index.
    pub from: usize,
    /// Zero-based step index, greater than `from`.
    pub to: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BreakdownKind {
    /// A key of the event's `properties`.
    EventProperty,
    /// A key of the person's properties.
    PersonProperty,
    /// A key of the event's tags.
    Tag,
    Release,
    Screen,
}

impl BreakdownKind {
    fn needs_key(self) -> bool {
        matches!(
            self,
            BreakdownKind::EventProperty | BreakdownKind::PersonProperty | BreakdownKind::Tag
        )
    }
}

/// Which step's value a person is filed under when their events disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Attribution {
    /// The first value seen across the steps they completed.
    #[default]
    FirstTouch,
    /// The last value seen across the steps they completed.
    LastTouch,
    /// Every step must carry the same value, so one person can count under
    /// several values.
    AllSteps,
    /// The value on one chosen step; people without one are left out.
    Step,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct BreakdownDef {
    pub kind: BreakdownKind,
    /// The property or tag name. Unused for `release` and `screen`.
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub attribution: Attribution,
    /// Zero-based step index, for the `step` attribution only.
    #[serde(default)]
    pub step: usize,
}

/// Everything about a funnel except its steps. Stored beside them on a saved
/// funnel; a funnel saved before these existed has an empty object here, which
/// is every default.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub struct FunnelOptions {
    pub order: StepOrder,
    pub window: ConversionWindow,
    pub exclusions: Vec<ExclusionDef>,
    /// A search query every event in the funnel has to match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<BreakdownDef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunnelDef {
    pub steps: Vec<StepDef>,
    pub options: FunnelOptions,
}

impl FunnelDef {
    pub fn new(steps: Vec<StepDef>, mut options: FunnelOptions) -> Self {
        options.filter = options
            .filter
            .map(|f| f.trim().to_string())
            .filter(|f| !f.is_empty());
        Self { steps, options }
    }

    /// Every rule that can be checked without a database. The message is shown
    /// to the person building the funnel.
    pub fn validate(&self) -> Result<(), String> {
        let n = self.steps.len();
        if n < MIN_STEPS {
            return Err("a funnel needs at least 2 steps".into());
        }
        if n > MAX_STEPS {
            return Err(format!("at most {MAX_STEPS} steps"));
        }
        for (i, s) in self.steps.iter().enumerate() {
            let at = i + 1;
            if s.events.is_empty() || s.events.iter().any(|e| e.trim().is_empty()) {
                return Err(format!("step {at} needs an event"));
            }
            if s.events.len() > MAX_EVENTS_PER_STEP {
                return Err(format!(
                    "step {at} may match at most {MAX_EVENTS_PER_STEP} events"
                ));
            }
            if s.events.iter().any(|e| e.len() > MAX_EVENT_NAME_LEN) {
                return Err(format!(
                    "an event name may be at most {MAX_EVENT_NAME_LEN} characters"
                ));
            }
            if s.label.as_ref().is_some_and(|l| l.len() > MAX_LABEL_LEN) {
                return Err(format!(
                    "a step label may be at most {MAX_LABEL_LEN} characters"
                ));
            }
            check_filter(s.filter.as_deref())?;
        }
        check_filter(self.options.filter.as_deref())?;

        let w = self.options.window;
        if w.value < 1 {
            return Err("the conversion window must be at least 1".into());
        }
        if w.secs() > MAX_WINDOW_DAYS * 86_400 {
            return Err(format!(
                "the conversion window may be at most {MAX_WINDOW_DAYS} days"
            ));
        }

        if self.options.exclusions.len() > MAX_EXCLUSIONS {
            return Err(format!("at most {MAX_EXCLUSIONS} exclusions"));
        }
        for x in &self.options.exclusions {
            if x.event.trim().is_empty() {
                return Err("an exclusion needs an event".into());
            }
            if x.event.len() > MAX_EVENT_NAME_LEN {
                return Err(format!(
                    "an event name may be at most {MAX_EVENT_NAME_LEN} characters"
                ));
            }
            if x.from >= x.to || x.to >= n {
                return Err("an exclusion must run from one step to a later one".into());
            }
            // With no fixed order there is no "between step 2 and step 3".
            if self.options.order == StepOrder::Any && (x.from != 0 || x.to != n - 1) {
                return Err(
                    "with steps in any order, an exclusion has to cover the whole funnel".into(),
                );
            }
            // An event that is both a step and an exclusion would remove the
            // very people it advances.
            if self.steps.iter().any(|s| s.events.contains(&x.event)) {
                return Err(format!(
                    "\"{}\" is a step in this funnel, so it cannot also be excluded",
                    x.event
                ));
            }
        }

        if let Some(b) = &self.options.breakdown {
            if b.kind.needs_key() && b.key.trim().is_empty() {
                return Err("choose a property to break down by".into());
            }
            if b.key.len() > MAX_KEY_LEN {
                return Err(format!(
                    "a property name may be at most {MAX_KEY_LEN} characters"
                ));
            }
            if b.attribution == Attribution::Step && b.step >= n {
                return Err("the breakdown names a step this funnel does not have".into());
            }
            // Completed-second is not step 2 when the steps have no order.
            if b.attribution == Attribution::Step && self.options.order == StepOrder::Any {
                return Err("with steps in any order, there is no single step to take the breakdown value from".into());
            }
        }
        Ok(())
    }
}

fn check_filter(f: Option<&str>) -> Result<(), String> {
    match f {
        Some(f) if f.len() > MAX_FILTER_LEN => Err(format!(
            "a filter may be at most {MAX_FILTER_LEN} characters"
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn def(steps: serde_json::Value, options: serde_json::Value) -> FunnelDef {
        FunnelDef::new(
            serde_json::from_value(steps).unwrap(),
            serde_json::from_value(options).unwrap(),
        )
    }

    /// Every funnel saved before steps had options is an array of strings.
    #[test]
    fn a_bare_string_is_still_a_step() {
        let d = def(
            json!(["open", { "events": ["buy", "subscribe"] }]),
            json!({}),
        );
        assert_eq!(d.steps[0].events, ["open"]);
        assert_eq!(d.steps[1].display_name(), "buy / subscribe");
        assert_eq!(d.options, FunnelOptions::default());
        assert_eq!(d.options.window.secs(), 14 * 86_400);
        assert!(d.validate().is_ok());
    }

    /// A client from before steps had options reads an array of strings.
    #[test]
    fn a_plain_step_is_written_as_a_bare_string() {
        let steps =
            json!(["open", { "events": ["buy"], "label": "Bought" }, { "events": ["a", "b"] }]);
        assert_eq!(json!(def(steps.clone(), json!({})).steps), steps);
        assert_eq!(
            json!(def(json!([{ "events": ["a"] }, "b"]), json!({})).steps),
            json!(["a", "b"])
        );
    }

    #[test]
    fn blank_text_is_the_same_funnel_as_absent_text() {
        let blank = def(
            json!([{ "events": ["a"], "filter": "  ", "label": "" }, "b"]),
            json!({ "filter": " " }),
        );
        assert_eq!(blank, def(json!(["a", "b"]), json!({})));
    }

    #[test]
    fn step_counts_and_names_are_bounded() {
        assert!(def(json!(["a"]), json!({})).validate().is_err());
        let eleven: Vec<String> = (0..11).map(|i| i.to_string()).collect();
        assert!(def(json!(eleven), json!({})).validate().is_err());
        assert!(def(json!(["a", " "]), json!({})).validate().is_err());
        assert!(def(json!(["a", { "events": [] }]), json!({}))
            .validate()
            .is_err());
        assert!(def(json!(["a", "x".repeat(201)]), json!({}))
            .validate()
            .is_err());
    }

    #[test]
    fn an_absurd_window_is_refused_not_wrapped() {
        for (value, ok) in [
            (0, false),
            (-3, false),
            (1, true),
            (365, true),
            (366, false),
        ] {
            let d = def(
                json!(["a", "b"]),
                json!({ "window": { "value": value, "unit": "day" } }),
            );
            assert_eq!(d.validate().is_ok(), ok, "{value} days");
        }
        let huge = def(
            json!(["a", "b"]),
            json!({ "window": { "value": i64::MAX, "unit": "month" } }),
        );
        assert!(huge.validate().is_err());
    }

    #[test]
    fn exclusions_must_name_a_real_gap() {
        let with = |order: &str, event: &str, from: usize, to: usize| {
            def(
                json!(["a", "b", "c"]),
                json!({ "order": order, "exclusions": [{ "event": event, "from": from, "to": to }] }),
            )
            .validate()
        };
        assert!(with("sequential", "x", 0, 1).is_ok());
        assert!(with("sequential", "x", 1, 1).is_err());
        assert!(with("sequential", "x", 0, 3).is_err());
        assert!(
            with("sequential", "b", 0, 1).is_err(),
            "a step cannot be excluded"
        );
        assert!(with("any", "x", 0, 1).is_err());
        assert!(with("any", "x", 0, 2).is_ok());
    }

    #[test]
    fn a_breakdown_needs_its_key_and_a_real_step() {
        let with =
            |b: serde_json::Value| def(json!(["a", "b"]), json!({ "breakdown": b })).validate();
        assert!(with(json!({ "kind": "event_property" })).is_err());
        assert!(with(json!({ "kind": "event_property", "key": "plan" })).is_ok());
        assert!(with(json!({ "kind": "release" })).is_ok());
        let on_step = json!({ "kind": "release", "attribution": "step", "step": 1 });
        assert!(with(on_step.clone()).is_ok());
        assert!(with(json!({ "kind": "release", "attribution": "step", "step": 2 })).is_err());
        let any = json!({ "order": "any", "breakdown": on_step });
        assert!(def(json!(["a", "b"]), any).validate().is_err());
    }
}
