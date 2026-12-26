import type { ViewEnvelope } from '../api/overview';

/** A recompute may take two minutes and queue behind others; past this it is lost. */
const GIVE_UP_MS = 5 * 60_000;
const FIRST_DELAY_MS = 300;
const MAX_DELAY_MS = 1_500;

/** Shaped like a failed `CachedView`, so `ErrorState` picks the same words. */
interface ServerFailure {
  error: string;
  errorStatus: number;
  errorCode: string;
}

/**
 * One answer from an endpoint that computes in the background: ask, show what
 * comes back, and keep asking until it is up to date.
 *
 * For answers to a question the user is still editing. `CachedView` is the tool
 * for a page's own data; it holds results by key and would keep every
 * half-typed question.
 *
 * The previous answer stays in `data` until a new one arrives, so a chart does
 * not blink out on each edit. `answers` says which question it belongs to.
 */
export class PolledView<T, Q = unknown> {
  data = $state.raw<T | null>(null);
  /** The question `data` answers. */
  answers = $state.raw<Q | null>(null);
  busy = $state(false);
  /** Set when the last attempt failed. Can be set beside older `data`. */
  error = $state.raw<unknown>(null);

  #turn = 0;
  #timer: ReturnType<typeof setTimeout> | undefined;

  /** Forget everything, including a request in flight. */
  reset(): void {
    this.cancel();
    this.data = null;
    this.answers = null;
    this.error = null;
  }

  /** Stop asking. A reply already on its way is ignored. */
  cancel(): void {
    this.#turn++;
    clearTimeout(this.#timer);
    this.busy = false;
  }

  /**
   * Ask `question`, replacing whatever was being asked before. Resolves after
   * the FIRST reply, so a caller can tell the request went out without waiting
   * for the computation.
   */
  async ask(question: Q, request: (q: Q) => Promise<ViewEnvelope<T>>): Promise<void> {
    this.cancel();
    const turn = this.#turn;
    this.busy = true;
    this.error = null;
    const startedAt = Date.now();
    /** Set by a forced refresh: the answer being replaced, by its timestamp. */
    let replacing: string | null = null;
    let delay = FIRST_DELAY_MS;

    const attempt = async (): Promise<void> => {
      let env: ViewEnvelope<T>;
      try {
        env = await request(question);
      } catch (err) {
        if (turn === this.#turn) this.#fail(err);
        return;
      }
      if (turn !== this.#turn) return;
      if (env.data !== null) {
        this.data = env.data;
        this.answers = question;
      }
      if (env.error) {
        this.#fail({
          error: env.error,
          errorStatus: 500,
          errorCode: env.error,
        } satisfies ServerFailure);
        return;
      }
      // A forced read of a fresh entry answers `fresh` straight away, with the
      // old numbers and `recomputing` set. Later polls are not forced and see
      // only `fresh`, so the timestamp is what tells old from new.
      if (env.recomputing && env.state === 'fresh') replacing = env.computed_at;
      const settled = env.state === 'fresh' && env.computed_at !== replacing;
      if (settled) {
        this.busy = false;
        return;
      }
      if (Date.now() - startedAt > GIVE_UP_MS) {
        this.#fail({ error: 'timeout', errorStatus: 504, errorCode: 'timeout' } satisfies ServerFailure);
        return;
      }
      this.#timer = setTimeout(() => void attempt(), delay);
      delay = Math.min(MAX_DELAY_MS, delay * 1.6);
    };
    await attempt();
  }

  #fail(err: unknown): void {
    this.busy = false;
    this.error = err;
  }
}
