/**
 * A funnel's definition as the builder edits it, and the few rules the page
 * needs before asking the server anything.
 *
 * Every edit returns a new definition. The page compares definitions by value
 * (`definitionKey`) to decide whether the numbers on screen still answer the
 * question being asked.
 */
import type { MessageKey } from '../i18n';

export type StepOrder = 'sequential' | 'strict' | 'any';
export type WindowUnit = 'second' | 'minute' | 'hour' | 'day' | 'week' | 'month';
export type BreakdownKind = 'event_property' | 'person_property' | 'tag' | 'release' | 'screen';
export type Attribution = 'first_touch' | 'last_touch' | 'all_steps' | 'step';

export interface FunnelStepDef {
  /** Any of these. */
  events: string[];
  /** A query in the Events search language. */
  filter?: string;
  label?: string;
  /** Identity for the form's rows while steps move around. Never sent. */
  uid?: number;
}

export interface FunnelExclusion {
  event: string;
  /** Zero-based step indices. */
  from: number;
  to: number;
}

export interface FunnelBreakdown {
  kind: BreakdownKind;
  key: string;
  attribution: Attribution;
  /** Only read when `attribution` is `step`. */
  step: number;
}

export interface FunnelOptions {
  order: StepOrder;
  window: { value: number; unit: WindowUnit };
  exclusions: FunnelExclusion[];
  filter?: string;
  breakdown?: FunnelBreakdown;
}

export interface FunnelDefinition {
  steps: FunnelStepDef[];
  options: FunnelOptions;
}

export const MIN_STEPS = 2;
export const MAX_STEPS = 10;
export const MAX_EVENTS_PER_STEP = 10;
export const MAX_EXCLUSIONS = 5;
const MAX_WINDOW_DAYS = 365;
const UNIT_DAYS: Record<WindowUnit, number> = {
  second: 1 / 86_400,
  minute: 1 / 1_440,
  hour: 1 / 24,
  day: 1,
  week: 7,
  month: 30,
};

/** What the server assumes for anything left out. Mirrors `FunnelOptions::default`. */
export function defaultOptions(): FunnelOptions {
  return { order: 'sequential', window: { value: 14, unit: 'day' }, exclusions: [] };
}

let nextUid = 0;

export const step = (event: string): FunnelStepDef => ({ events: [event], uid: ++nextUid });

/**
 * A stored definition, whichever way it was stored: funnels saved before steps
 * had options are a list of event names with an empty options object.
 */
export function fromStored(
  steps: (string | FunnelStepDef)[],
  options: Partial<FunnelOptions> | null | undefined,
): FunnelDefinition {
  const breakdown = options?.breakdown;
  return {
    steps: steps.map((s) => (typeof s === 'string' ? step(s) : { ...s, uid: ++nextUid })),
    options: {
      ...defaultOptions(),
      ...options,
      ...(breakdown && { breakdown: { ...newBreakdown(breakdown.kind), ...breakdown } }),
    },
  };
}

export function newBreakdown(kind: BreakdownKind, key = ''): FunnelBreakdown {
  return { kind, key, attribution: 'first_touch', step: 0 };
}

/** Release and screen are one column each; the rest need a property name. */
export const needsKey = (kind: BreakdownKind): boolean => kind !== 'release' && kind !== 'screen';

export function stepName(s: FunnelStepDef): string {
  return s.label?.trim() || s.events.filter(Boolean).join(' / ');
}

/**
 * The definition as it goes to the server: half-finished parts of the form left
 * out, so picking "break down by…" and not yet choosing a property is still a
 * funnel, just not a broken-down one.
 *
 * Every object is rebuilt field by field, because these are compared as JSON
 * and a stored funnel comes back with its fields in another order.
 */
export function toRequest(def: FunnelDefinition): FunnelDefinition {
  const { order, window, exclusions, filter, breakdown } = def.options;
  const last = def.steps.length - 1;
  const text = (s?: string) => s?.trim() || undefined;
  const steps = def.steps.map((s) => {
    const out: FunnelStepDef = { events: s.events.filter(Boolean) };
    if (text(s.filter)) out.filter = text(s.filter);
    if (text(s.label)) out.label = text(s.label);
    return out;
  });
  const options: FunnelOptions = {
    order,
    window: { value: window.value, unit: window.unit },
    exclusions: exclusions
      .filter((x) => x.event)
      // With no fixed order there is no "between" two steps, only the whole funnel.
      .map(({ event, from, to }) =>
        order === 'any' ? { event, from: 0, to: last } : { event, from, to },
      ),
  };
  if (text(filter)) options.filter = text(filter);
  if (breakdown && (!needsKey(breakdown.kind) || text(breakdown.key))) {
    const { kind, key, attribution, step } = breakdown;
    // Without an order there is no "step 2" whose value could be used.
    const byStep = attribution === 'step' && order !== 'any';
    options.breakdown = {
      kind,
      key: needsKey(kind) ? key.trim() : '',
      attribution: attribution === 'step' && !byStep ? 'first_touch' : attribution,
      step: byStep ? step : 0,
    };
  }
  return { steps, options };
}

/** Everything that is saved, for telling an edited funnel from the stored one. */
export function savedKey(def: FunnelDefinition): string {
  return JSON.stringify(toRequest(def));
}

/**
 * What is computed: the definition without its labels, so renaming a step
 * neither re-runs the funnel nor misses the server's cache.
 */
export function toQuestion(def: FunnelDefinition): FunnelDefinition {
  const { steps, options } = toRequest(def);
  return { steps: steps.map(({ label: _, ...s }) => s), options };
}

export function definitionKey(def: FunnelDefinition): string {
  return JSON.stringify(toQuestion(def));
}

/** Why this cannot be computed yet, or `null` when it can. */
export function problem(def: FunnelDefinition): MessageKey | null {
  const { steps, options } = def;
  if (steps.length < MIN_STEPS) return 'funnels.needTwoSteps';
  if (steps.some((s) => !s.events.some(Boolean))) return 'funnels.problem.emptyStep';
  const days = options.window.value * UNIT_DAYS[options.window.unit];
  if (!Number.isInteger(options.window.value) || options.window.value < 1 || days > MAX_WINDOW_DAYS) {
    return 'funnels.problem.window';
  }
  if (options.exclusions.some((x) => steps.some((s) => x.event && s.events.includes(x.event)))) {
    return 'funnels.problem.excludedStep';
  }
  return null;
}

/**
 * Replace the steps, keeping every reference to a step POSITION real.
 *
 * Positions, not steps: "between step 1 and step 2" is what the form says, so
 * reordering leaves it alone and only a shorter funnel can break it.
 */
function withSteps(def: FunnelDefinition, steps: FunnelStepDef[]): FunnelDefinition {
  const last = steps.length - 1;
  const { order, exclusions, breakdown } = def.options;
  return {
    steps,
    options: {
      ...def.options,
      exclusions: exclusions
        .map((x) => ({ ...x, to: Math.min(x.to, last) }))
        // In any order an exclusion covers the whole funnel and its two steps
        // are not on the form, so losing one of them must not lose it.
        .map((x) => (order === 'any' && x.from >= x.to ? { ...x, from: 0, to: Math.max(1, last) } : x))
        .filter((x) => x.from < x.to),
      ...(breakdown && {
        breakdown: { ...breakdown, step: Math.max(0, Math.min(breakdown.step, last)) },
      }),
    },
  };
}

export function addStep(def: FunnelDefinition, event = ''): FunnelDefinition {
  return withSteps(def, [...def.steps, step(event)]);
}

export function changeStep(
  def: FunnelDefinition,
  i: number,
  patch: Partial<FunnelStepDef>,
): FunnelDefinition {
  return withSteps(
    def,
    def.steps.map((s, at) => (at === i ? { ...s, ...patch } : s)),
  );
}

export function removeStep(def: FunnelDefinition, i: number): FunnelDefinition {
  return withSteps(
    def,
    def.steps.filter((_, at) => at !== i),
  );
}

export function duplicateStep(def: FunnelDefinition, i: number): FunnelDefinition {
  const copy = { ...def.steps[i], uid: ++nextUid };
  return withSteps(def, [...def.steps.slice(0, i + 1), copy, ...def.steps.slice(i + 1)]);
}

export function moveStep(def: FunnelDefinition, i: number, by: -1 | 1): FunnelDefinition {
  const to = i + by;
  if (to < 0 || to >= def.steps.length) return def;
  const steps = [...def.steps];
  [steps[i], steps[to]] = [steps[to], steps[i]];
  return withSteps(def, steps);
}

/** A person's name for a list: what identifies them best, or null. */
export function personTrait(properties: Record<string, unknown>): string | null {
  for (const key of ['email', 'name']) {
    const v = properties[key];
    if (typeof v === 'string' && v.trim()) return v;
  }
  return null;
}

export function changeOptions(
  def: FunnelDefinition,
  patch: Partial<FunnelOptions>,
): FunnelDefinition {
  return { ...def, options: { ...def.options, ...patch } };
}
