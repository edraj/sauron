import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { PolledView } from './polled-view.svelte';
import type { ViewEnvelope } from '../api/overview';
import { describeLoadError } from '../models/load-error';

type Env = ViewEnvelope<number>;
const computing: Env = { state: 'computing', computed_at: null, data: null };
const fresh = (data: number, computed_at = 't1'): Env => ({ state: 'fresh', computed_at, data });

/** Replies in order, repeating the last. */
function server(...replies: Env[]) {
  let i = 0;
  return vi.fn(async (_q: string) => replies[Math.min(i++, replies.length - 1)]);
}

describe('PolledView', () => {
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => void vi.useRealTimers());

  it('keeps asking the same question until it is answered', async () => {
    const v = new PolledView<number, string>();
    const ask = server(computing, computing, fresh(7));
    await v.ask('q', ask);
    expect([v.busy, v.data]).toEqual([true, null]);
    await vi.advanceTimersByTimeAsync(5_000);
    expect([v.busy, v.data, v.answers]).toEqual([false, 7, 'q']);
    expect(ask.mock.calls).toEqual([['q'], ['q'], ['q']]);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(ask).toHaveBeenCalledTimes(3);
  });

  it('shows an old answer at once and replaces it when the new one lands', async () => {
    const v = new PolledView<number, string>();
    await v.ask('q', server({ state: 'stale', computed_at: 't0', data: 1 }, fresh(2)));
    expect([v.busy, v.data]).toEqual([true, 1]);
    await vi.advanceTimersByTimeAsync(5_000);
    expect([v.busy, v.data]).toEqual([false, 2]);
  });

  it('waits for the new numbers after a forced refresh of a fresh answer', async () => {
    const v = new PolledView<number, string>();
    await v.ask(
      'q',
      server({ ...fresh(1, 't1'), recomputing: true }, fresh(1, 't1'), fresh(2, 't2')),
    );
    expect(v.busy).toBe(true);
    await vi.advanceTimersByTimeAsync(5_000);
    expect([v.busy, v.data]).toEqual([false, 2]);
  });

  it('a newer question wins even when the older reply arrives last', async () => {
    const v = new PolledView<number, string>();
    let answerOld!: (e: Env) => void;
    const old = v.ask('old', () => new Promise<Env>((r) => (answerOld = r)));
    await v.ask('new', server(fresh(2)));
    answerOld(fresh(1));
    await old;
    expect([v.data, v.answers, v.busy]).toEqual([2, 'new', false]);
  });

  it('keeps the last answer beside a failure, and stops', async () => {
    const v = new PolledView<number, string>();
    await v.ask('q', server(fresh(1)));
    const failing = server({ ...computing, error: 'query_timeout' });
    await v.ask('q2', failing);
    expect([v.data, v.answers, v.busy]).toEqual([1, 'q', false]);
    expect(describeLoadError(v.error).reason).toBe('common.loadError.timeout');
    await vi.advanceTimersByTimeAsync(60_000);
    expect(failing).toHaveBeenCalledTimes(1);
  });

  it('gives up on an answer that never comes', async () => {
    const v = new PolledView<number, string>();
    await v.ask('q', server(computing));
    await vi.advanceTimersByTimeAsync(6 * 60_000);
    expect(v.busy).toBe(false);
    expect(describeLoadError(v.error).reason).toBe('common.loadError.timeout');
  });

  it('cancel stops the polling', async () => {
    const v = new PolledView<number, string>();
    const ask = server(computing);
    await v.ask('q', ask);
    v.cancel();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(ask).toHaveBeenCalledTimes(1);
    expect(v.busy).toBe(false);
  });
});
