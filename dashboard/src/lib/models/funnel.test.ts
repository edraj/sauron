import { describe, expect, it } from 'vitest';
import {
  addStep,
  changeOptions,
  changeStep,
  defaultOptions,
  definitionKey,
  duplicateStep,
  fromStored,
  moveStep,
  problem,
  removeStep,
  savedKey,
  stepName,
  toQuestion,
  toRequest,
  type FunnelDefinition,
} from './funnel';
import funnelDefRs from '../../../../backend/crates/sauron-db/src/funnel/def.rs?raw';

const abc = (): FunnelDefinition => fromStored(['a', 'b', 'c'], {});
const names = (d: FunnelDefinition) => d.steps.map(stepName);

describe('stored funnels', () => {
  it('reads a list of event names, which is how funnels used to be saved', () => {
    expect(toRequest(fromStored(['a', 'b'], {}))).toEqual({
      steps: [{ events: ['a'] }, { events: ['b'] }],
      options: defaultOptions(),
    });
  });

  it('keeps the rules a newer one was saved with', () => {
    const d = fromStored([{ events: ['a', 'b'], label: 'Either' }, 'c'], { order: 'any' });
    expect(names(d)).toEqual(['Either', 'c']);
    expect(d.options.order).toBe('any');
    expect(d.options.window).toEqual({ value: 14, unit: 'day' });
  });
});

describe('editing steps', () => {
  it('adds, duplicates, moves and removes', () => {
    expect(names(addStep(abc(), 'd'))).toEqual(['a', 'b', 'c', 'd']);
    expect(names(duplicateStep(abc(), 1))).toEqual(['a', 'b', 'b', 'c']);
    expect(names(moveStep(abc(), 0, 1))).toEqual(['b', 'a', 'c']);
    expect(names(moveStep(abc(), 0, -1))).toEqual(['a', 'b', 'c']);
    expect(names(removeStep(abc(), 1))).toEqual(['a', 'c']);
  });

  it('a duplicate is its own step', () => {
    const d = changeStep(duplicateStep(abc(), 0), 1, { events: ['x'] });
    expect(names(d)).toEqual(['a', 'x', 'b', 'c']);
    expect(new Set(d.steps.map((s) => s.uid)).size).toBe(4);
  });

  it('never leaves a rule pointing at a step that is gone', () => {
    const d = changeOptions(abc(), {
      exclusions: [
        { event: 'x', from: 0, to: 2 },
        { event: 'y', from: 1, to: 2 },
      ],
      breakdown: { kind: 'release', key: '', attribution: 'step', step: 2 },
    });
    const { options } = removeStep(d, 0);
    expect(options.exclusions).toEqual([{ event: 'x', from: 0, to: 1 }]);
    expect(options.breakdown?.step).toBe(1);
  });
});

describe('what is sent', () => {
  it('leaves out the parts of the form that are not filled in', () => {
    const d = changeOptions(changeStep(abc(), 0, { filter: '  ', label: '' }), {
      filter: ' ',
      exclusions: [{ event: '', from: 0, to: 1 }],
      breakdown: { kind: 'event_property', key: '', attribution: 'first_touch', step: 0 },
    });
    expect(toRequest(d)).toEqual(toRequest(abc()));
    expect(definitionKey(d)).toBe(definitionKey(abc()));
  });

  it('spreads an exclusion over the whole funnel when steps come in any order', () => {
    const d = changeOptions(abc(), { order: 'any', exclusions: [{ event: 'x', from: 1, to: 2 }] });
    expect(toRequest(d).options.exclusions).toEqual([{ event: 'x', from: 0, to: 2 }]);
    // Its two steps are not on the form then, so removing one must not remove it.
    expect(toRequest(removeStep(d, 2)).options.exclusions).toEqual([{ event: 'x', from: 0, to: 1 }]);
    expect(removeStep(changeOptions(d, { order: 'strict' }), 2).options.exclusions).toEqual([]);
  });

  it('never asks for the value on "step 2" when steps have no order', () => {
    const d = changeOptions(abc(), {
      order: 'any',
      breakdown: { kind: 'release', key: '', attribution: 'step', step: 1 },
    });
    expect(toRequest(d).options.breakdown?.attribution).toBe('first_touch');
  });
});

describe('telling funnels apart', () => {
  const full = (): FunnelDefinition =>
    changeOptions(changeStep(abc(), 0, { label: 'Start' }), {
      filter: 'properties.plan:pro',
      exclusions: [{ event: 'x', from: 0, to: 1 }],
      breakdown: { kind: 'tag', key: 'region', attribution: 'step', step: 1 },
    });

  it('a stored funnel is unedited whatever order its fields come back in', () => {
    const reversed = (v: unknown): unknown => {
      if (Array.isArray(v)) return v.map(reversed);
      if (!v || typeof v !== 'object') return v;
      return Object.fromEntries(
        Object.entries(v)
          .reverse()
          .map(([k, x]) => [k, reversed(x)]),
      );
    };
    const { steps, options } = reversed(toRequest(full())) as FunnelDefinition;
    expect(savedKey(fromStored(steps, options))).toBe(savedKey(full()));
  });

  it('a new label is an edit to save, but the same numbers', () => {
    const renamed = changeStep(full(), 0, { label: 'Begin' });
    expect(savedKey(renamed)).not.toBe(savedKey(full()));
    expect(definitionKey(renamed)).toBe(definitionKey(full()));
    expect(toQuestion(full()).steps[0]).toEqual({ events: ['a'] });
  });
});

describe('problems', () => {
  it('names what is missing', () => {
    expect(problem(abc())).toBeNull();
    expect(problem(fromStored(['a'], {}))).toBe('funnels.needTwoSteps');
    expect(problem(fromStored(['a', ''], {}))).toBe('funnels.problem.emptyStep');
    const excluded = changeOptions(abc(), { exclusions: [{ event: 'b', from: 0, to: 1 }] });
    expect(problem(excluded)).toBe('funnels.problem.excludedStep');
  });

  it('refuses a window the server would refuse', () => {
    const w = (value: number, unit: 'day' | 'month' | 'week') =>
      problem(changeOptions(abc(), { window: { value, unit } }));
    expect(w(365, 'day')).toBeNull();
    expect(w(366, 'day')).toBe('funnels.problem.window');
    expect(w(13, 'month')).toBe('funnels.problem.window');
    expect(w(0, 'day')).toBe('funnels.problem.window');
    expect(w(1.5, 'week')).toBe('funnels.problem.window');
    expect(w(NaN, 'day')).toBe('funnels.problem.window');
  });
});

/** The limits exist twice. Reading the server's keeps the form from offering
 *  something it will refuse, or refusing something it would take. */
describe('limits match the server', () => {
  it.each([
    ['MIN_STEPS', 2],
    ['MAX_STEPS', 10],
    ['MAX_EVENTS_PER_STEP', 10],
    ['MAX_EXCLUSIONS', 5],
    ['MAX_WINDOW_DAYS', 365],
  ])('%s', async (name, value) => {
    expect(funnelDefRs).toMatch(new RegExp(`pub const ${name}: \\w+ = ${value};`));
    const here = (await import('./funnel')) as unknown as Record<string, number>;
    if (name in here) expect(here[name]).toBe(value);
  });
});
