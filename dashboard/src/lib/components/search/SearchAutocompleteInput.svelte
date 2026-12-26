<!--
  The query-language search box.

  Styled with the dashboard's own CSS custom properties, like every other
  control here. It previously carried Tailwind utility classes (`bg-white`,
  `bg-blue-600`, `rounded-md`, `shadow-lg`) — and this project has no Tailwind,
  so none of them resolved: the input ignored every design token and the
  suggestion list rendered with NO background at all, drawing transparent over
  the table beneath it. `SearchInput.svelte` is the house reference this now
  follows.

  The query is applied on an EXPLICIT submit — the Search button, or Enter —
  never while typing. A debounce was the wrong instrument for this box: a
  query-language fragment is invalid for most of the time it takes to type
  (`http.st`, `duration:>`, `level:[error,`), so a timer that fires mid-token
  spends requests on queries the reader never asked for and paints 400s under
  their caret while they are still writing. `value` is the text in the box;
  `onSearch` is the only thing that means "run this".
-->
<script lang="ts">
  import { t } from '../../i18n';
  import { errorMessage } from '../../api/client';
  import Icon from '../ui/Icon.svelte';
  import {
    fetchSchema,
    getAutocompleteSuggestions,
    placeholderFor,
    type SchemaDefinition,
    type Suggestion,
  } from '../../api/schema';

  interface Props {
    appId: string;
    context?: string;
    value?: string;
    /** Overrides the schema-derived default. Prefer letting it generate. */
    placeholder?: string;
    /** A query error to mark inline — fed by the page from its 400/403. */
    error?: string | null;
    /**
     * Run this query. Fired ONLY by the Search button, Enter, and the clear
     * button — never on input. The page applies the value it receives here;
     * `bind:value` alone must not drive a request.
     */
    onSearch?: (query: string) => void;
    /** What this box filters, for a screen reader, when no label names it. */
    ariaLabel?: string;
    /**
     * Also run the query when focus leaves the box. For a filter that is one
     * field of a form: there, text left behind unapplied would be lost without
     * a word. A search box above a list should NOT set this.
     */
    applyOnLeave?: boolean;
  }

  let {
    appId,
    context = 'issues',
    value = $bindable(''),
    placeholder = undefined,
    error = null,
    onSearch,
    ariaLabel = undefined,
    applyOnLeave = false,
  }: Props = $props();

  let schema = $state<SchemaDefinition | null>(null);
  let schemaError = $state<string | null>(null);
  let suggestions = $state<Suggestion[]>([]);
  let open = $state(false);
  let selectedIndex = $state(-1);
  let inputEl = $state<HTMLInputElement | null>(null);
  let listEl = $state<HTMLUListElement | null>(null);
  let rootEl = $state<HTMLDivElement | null>(null);

  /**
   * The text that was last handed to `onSearch`. Seeded from the incoming
   * `value` so a query hydrated from the URL does not open the page already
   * claiming to have unrun edits.
   */
  let lastSubmitted = $state(value);
  /** Typed text the list is not showing yet — what the Search button is for. */
  const pending = $derived(value.trim() !== lastSubmitted.trim());

  const effectivePlaceholder = $derived(placeholder ?? placeholderFor(schema));

  $effect(() => {
    // Track both, so a context switch refetches.
    const id = appId;
    const ctx = context;
    if (!id || !ctx) {
      schema = null;
      return;
    }
    let cancelled = false;
    fetchSchema(id, ctx)
      .then((s) => {
        if (!cancelled) {
          schema = s;
          schemaError = null;
        }
      })
      .catch((err: unknown) => {
        // A degraded autocomplete must never block typing a query: the input
        // stays fully usable and only the suggestions go away.
        if (!cancelled) {
          schema = null;
          schemaError = errorMessage(err, t('search.suggestionsUnavailable'));
        }
      });
    return () => {
      cancelled = true;
    };
  });

  /** The token the caret sits in — suggestions complete this, not the line. */
  function currentToken(v: string): string {
    const parts = v.split(/\s+/);
    return parts[parts.length - 1] ?? '';
  }

  function refresh() {
    if (!schema) {
      open = false;
      return;
    }
    suggestions = getAutocompleteSuggestions(schema, currentToken(value));
    open = suggestions.length > 0;
    selectedIndex = -1;
  }

  function handleInput(e: Event) {
    value = (e.target as HTMLInputElement).value;
    refresh();
  }

  /** The one path to the network. Everything else only edits the text. */
  function submit() {
    lastSubmitted = value;
    open = false;
    onSearch?.(value);
  }

  function apply(s: Suggestion) {
    const parts = value.split(/\s+/);
    parts[parts.length - 1] = s.insert;
    // A field completion ends in `:` and must NOT gain a trailing space — the
    // caret stays inside the token so the value suggestions open immediately.
    value = parts.join(' ') + (s.insert.endsWith(':') ? '' : ' ');
    inputEl?.focus();
    refresh();
  }

  function move(delta: number) {
    if (!suggestions.length) return;
    selectedIndex = (selectedIndex + delta + suggestions.length) % suggestions.length;
    // Arrowing past the visible window must follow the highlight.
    queueMicrotask(() => {
      listEl?.querySelector<HTMLElement>(`#sac-opt-${selectedIndex}`)?.scrollIntoView({
        block: 'nearest',
      });
    });
  }

  function handleKeyDown(e: KeyboardEvent) {
    if (open && suggestions.length) {
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        move(1);
        return;
      }
      if (e.key === 'ArrowUp') {
        e.preventDefault();
        move(-1);
        return;
      }
      if ((e.key === 'Enter' || e.key === 'Tab') && selectedIndex >= 0) {
        e.preventDefault();
        apply(suggestions[selectedIndex]);
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        open = false;
        return;
      }
    }
    if (e.key === 'Enter') {
      // Enter IS the submit. Nothing else reaches the network, so a page that
      // forgets `onSearch` has a search box that only ever edits a string.
      e.preventDefault();
      submit();
    }
  }

  function handleLeave(e: FocusEvent) {
    if (!applyOnLeave || !pending) return;
    if (e.relatedTarget instanceof Node && rootEl?.contains(e.relatedTarget)) return;
    // Switching to another window also takes focus, but the input stays the
    // active element: the reader has gone to look something up, not finished.
    if (document.activeElement === inputEl) return;
    submit();
  }

  function clear() {
    // Clearing applies immediately rather than waiting for another Search
    // click: an X that empties the box while the old query still filters the
    // rows below states something untrue about what is on screen.
    value = '';
    lastSubmitted = '';
    open = false;
    inputEl?.focus();
    onSearch?.('');
  }
</script>

<!--
  `pointerdown`, NOT `click`.

  On `click` this closed the menu every time a suggestion was picked. The
  handler runs after `apply()` has already replaced the suggestion list, so the
  button that was clicked is detached from the document by then and
  `rootEl.contains(target)` answers false — indistinguishable from a click on
  the page behind. `pointerdown` fires before any of that, while the target is
  still in the tree.

  Only the live drive caught this: the value list simply never appeared, and
  every unit test and type check passed.
-->
<svelte:window
  onpointerdown={(e) => {
    if (!(e.target instanceof Node)) return;
    if (rootEl && !rootEl.contains(e.target)) open = false;
  }}
/>

<div class="sac" bind:this={rootEl} onfocusout={handleLeave}>
  <div class="shell" class:invalid={!!error}>
    <span class="ic" aria-hidden="true"><Icon name="search" size={15} /></span>
    <input
      bind:this={inputEl}
      type="text"
      role="combobox"
      aria-label={ariaLabel}
      aria-expanded={open}
      aria-autocomplete="list"
      aria-controls="sac-listbox"
      aria-activedescendant={selectedIndex >= 0 ? `sac-opt-${selectedIndex}` : undefined}
      aria-invalid={!!error}
      spellcheck="false"
      autocomplete="off"
      placeholder={effectivePlaceholder}
      {value}
      oninput={handleInput}
      onkeydown={handleKeyDown}
      onfocus={refresh}
      onblur={() => setTimeout(() => (open = false), 120)}
    />
    {#if value}
      <button class="clear" type="button" aria-label={t('ui.search.clear')} onclick={clear}>
        <Icon name="x" size={14} />
      </button>
    {/if}
    <!--
      Never `disabled` when the text is unchanged. Re-running the same query is
      a legitimate thing to want, and a control that greys out the moment it
      has been used reads as broken to the next person who clicks it.
    -->
    <!--
      The pending colour says "the rows below are not showing what you
      typed"; the tooltip spells it out. This used to be a line of text under
      the box as well, which appeared on the first keystroke and pushed every
      control beside it out of line.
    -->
    <button
      class="go"
      class:pending
      type="button"
      onclick={submit}
      title={pending ? t('ui.search.pending') : t('ui.search.submit')}
    >
      {t('common.search')}
    </button>
  </div>

  {#if error}
    <p class="msg err" role="alert">{error}</p>
  {:else if schemaError}
    <p class="msg hint">{t('search.schemaErrorHint', { error: schemaError })}</p>
  {/if}

  {#if open && suggestions.length}
    <ul bind:this={listEl} id="sac-listbox" role="listbox" class="menu">
      {#each suggestions as s, idx (s.insert)}
        <li
          id="sac-opt-{idx}"
          role="option"
          aria-selected={idx === selectedIndex}
          class:sel={idx === selectedIndex}
        >
          <button type="button" onmousedown={(e) => e.preventDefault()} onclick={() => apply(s)}>
            <span class="lbl">{s.label}</span>
            {#if s.detail}<span class="det">{s.detail}</span>{/if}
          </button>
        </li>
      {/each}
    </ul>
  {/if}
</div>

<style>
  .sac {
    position: relative;
    width: 100%;
  }
  /* The same shell as `SearchInput`: `--control-h` tall, same surface, border,
     radius and focus ring. Any drift between the two is visible on the Users
     page, which renders one, next to Sessions, which renders the other. */
  .shell {
    display: flex;
    align-items: center;
    gap: 8px;
    height: var(--control-h);
    padding-inline: 10px 3px;
    background: var(--surface);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    transition: border-color 0.12s ease, box-shadow 0.12s ease;
  }
  .shell:focus-within {
    border-color: var(--primary);
    box-shadow: 0 0 0 3px var(--primary-soft);
  }
  .shell.invalid {
    border-color: var(--error);
  }
  .shell.invalid:focus-within {
    box-shadow: 0 0 0 3px var(--error-soft);
  }
  .ic {
    display: inline-flex;
    align-items: center;
    color: var(--text-faint);
    flex-shrink: 0;
  }
  input {
    flex: 1;
    min-width: 0;
    height: 100%;
    padding: 0;
    background: none;
    border: none;
    color: var(--text);
    outline: none;
    font-family: var(--font-mono);
    font-size: var(--text-sm);
  }
  input::placeholder {
    color: var(--text-faint);
    font-family: var(--font-sans);
  }
  .clear {
    display: inline-flex;
    align-items: center;
    background: none;
    border: none;
    color: var(--text-faint);
    padding: 2px;
    border-radius: var(--radius-sm);
  }
  .clear:hover {
    color: var(--text);
  }
  /* A segment inside the shell, on the same 3px inset as `SegmentedControl`
     — and identical to `SearchInput`'s, so the two boxes cannot drift. */
  .go {
    flex-shrink: 0;
    height: calc(var(--control-h) - 8px);
    padding: 0 10px;
    background: var(--surface-2);
    border: none;
    border-radius: var(--radius-sm);
    color: var(--text-muted);
    font-size: var(--text-xs);
    font-weight: var(--weight-medium);
    transition: color 0.12s ease, background-color 0.12s ease;
  }
  .go:hover {
    color: var(--text);
    background: var(--surface-3);
  }
  /* The solid fills: white text on dark-theme `--primary` is 3.26:1, and
     2.74:1 on `--primary-hover`. */
  .go.pending {
    background: var(--primary-solid);
    color: var(--primary-contrast);
  }
  .go.pending:hover {
    background: var(--primary-solid-hover);
  }
  .msg {
    margin: 6px 2px 0;
    font-size: var(--text-xs);
    line-height: 16px;
  }
  .msg.err {
    color: var(--error);
  }
  .msg.hint {
    color: var(--text-faint);
  }
  .menu {
    position: absolute;
    z-index: 30;
    top: calc(100% + 4px);
    left: 0;
    right: 0;
    margin: 0;
    padding: 4px;
    list-style: none;
    max-height: 260px;
    overflow-y: auto;
    background: var(--surface);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    box-shadow: var(--shadow-lg);
  }
  .menu li button {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    width: 100%;
    padding: 6px 8px;
    background: none;
    border: none;
    border-radius: var(--radius-sm);
    color: var(--text);
    text-align: start;
    font-size: var(--text-xs);
  }
  .menu li.sel button,
  .menu li button:hover {
    background: var(--surface-2);
  }
  .lbl {
    font-family: var(--font-mono);
  }
  .det {
    color: var(--text-faint);
    font-size: var(--text-xs);
    flex-shrink: 0;
  }
</style>
