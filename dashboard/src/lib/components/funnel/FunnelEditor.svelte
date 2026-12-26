<!--
  The form that describes a funnel. Holds no state of its own beyond a property
  name being typed: every change goes up as a whole new definition.
-->
<script lang="ts">
  import { t, type MessageKey } from '../../i18n';
  import type { FunnelProperties } from '../../models';
  import {
    addStep,
    changeOptions,
    changeStep,
    duplicateStep,
    MAX_EVENTS_PER_STEP,
    MAX_EXCLUSIONS,
    MAX_STEPS,
    moveStep,
    needsKey,
    newBreakdown,
    removeStep,
    stepName,
    type Attribution,
    type BreakdownKind,
    type FunnelDefinition,
    type FunnelExclusion,
    type StepOrder,
    type WindowUnit,
  } from '../../models/funnel';
  import SearchAutocompleteInput from '../search/SearchAutocompleteInput.svelte';
  import Button from '../ui/Button.svelte';
  import Icon from '../ui/Icon.svelte';
  import Input from '../ui/Input.svelte';
  import RowActionsMenu from '../ui/RowActionsMenu.svelte';
  import Select from '../ui/Select.svelte';

  interface Props {
    appId: string;
    def: FunnelDefinition;
    /** Event names to choose from. */
    events: string[];
    properties: FunnelProperties;
    onchange: (def: FunnelDefinition) => void;
  }

  let { appId, def, events, properties, onchange }: Props = $props();

  const options = $derived(def.options);
  const last = $derived(def.steps.length - 1);

  /**
   * The names on offer, plus `own`: a saved funnel can use an event nobody has
   * sent lately, and a select without that option would show another event's
   * name in its place.
   */
  function eventOptions(own: string, taken: string[] = []) {
    const names = own && !events.includes(own) ? [own, ...events] : events;
    return [
      ...(own ? [] : [{ value: '', label: t('funnels.edit.chooseEvent') }]),
      ...names.map((name) => ({
        value: name,
        label: name,
        disabled: name !== own && taken.includes(name),
      })),
    ];
  }

  const setEvent = (i: number, at: number, name: string) =>
    onchange(changeStep(def, i, { events: def.steps[i].events.map((e, k) => (k === at ? name : e)) }));
  const dropEvent = (i: number, at: number) =>
    onchange(changeStep(def, i, { events: def.steps[i].events.filter((_, k) => k !== at) }));

  const orders: { value: StepOrder; label: MessageKey; hint: MessageKey }[] = [
    { value: 'sequential', label: 'funnels.order.sequential', hint: 'funnels.order.sequentialHint' },
    { value: 'strict', label: 'funnels.order.strict', hint: 'funnels.order.strictHint' },
    { value: 'any', label: 'funnels.order.any', hint: 'funnels.order.anyHint' },
  ];
  const units: { value: WindowUnit; label: MessageKey }[] = [
    { value: 'second', label: 'funnels.unit.second' },
    { value: 'minute', label: 'funnels.unit.minute' },
    { value: 'hour', label: 'funnels.unit.hour' },
    { value: 'day', label: 'funnels.unit.day' },
    { value: 'week', label: 'funnels.unit.week' },
    { value: 'month', label: 'funnels.unit.month' },
  ];

  const stepOptions = (from: number, to: number) =>
    def.steps.slice(from, to + 1).map((s, k) => ({
      value: String(from + k),
      label: `${from + k + 1}. ${stepName(s) || t('funnels.edit.chooseEvent')}`,
    }));

  function setExclusion(at: number, patch: Partial<FunnelExclusion>) {
    onchange(
      changeOptions(def, {
        exclusions: options.exclusions.map((x, k) => {
          if (k !== at) return x;
          const next = { ...x, ...patch };
          // Moving the start past the end takes the end along.
          return { ...next, to: Math.max(next.to, next.from + 1) };
        }),
      }),
    );
  }

  // --- breakdown -----------------------------------------------------------

  const KINDS: { kind: BreakdownKind; label: MessageKey; keys: keyof FunnelProperties }[] = [
    { kind: 'event_property', label: 'funnels.breakdown.eventProperty', keys: 'event' },
    { kind: 'person_property', label: 'funnels.breakdown.personProperty', keys: 'person' },
    { kind: 'tag', label: 'funnels.breakdown.tag', keys: 'tag' },
  ];
  const TYPED = 'typed';

  const breakdown = $derived(options.breakdown);
  const listed = $derived(
    KINDS.flatMap(({ kind, label, keys }) =>
      properties[keys].map((key) => ({ value: `${kind}:${key}`, label: `${t(label)}: ${key}` })),
    ),
  );
  const current = $derived(
    !breakdown ? '' : needsKey(breakdown.kind) ? `${breakdown.kind}:${breakdown.key}` : breakdown.kind,
  );
  /** A name that is not on the list is shown in the fields for typing one. */
  const typing = $derived(!!breakdown && needsKey(breakdown.kind) && !listed.some((o) => o.value === current));
  let typedKey = $state('');
  $effect.pre(() => {
    if (typing) typedKey = breakdown?.key ?? '';
  });

  function pickBreakdown(value: string) {
    if (value === '') return onchange(changeOptions(def, { breakdown: undefined }));
    // Changing the property keeps the attribution that was chosen.
    const keep = breakdown && { attribution: breakdown.attribution, step: breakdown.step };
    const at = value.indexOf(':');
    const next =
      value === TYPED
        ? newBreakdown('event_property')
        : at === -1
          ? newBreakdown(value as BreakdownKind)
          : newBreakdown(value.slice(0, at) as BreakdownKind, value.slice(at + 1));
    onchange(changeOptions(def, { breakdown: { ...next, ...keep } }));
  }

  const attribution = $derived.by(() => {
    if (!breakdown) return '';
    if (breakdown.attribution !== 'step') return breakdown.attribution;
    return options.order === 'any' ? 'first_touch' : `step:${breakdown.step}`;
  });
  const attributions = $derived([
    { value: 'first_touch', label: t('funnels.attribution.first') },
    { value: 'last_touch', label: t('funnels.attribution.last') },
    { value: 'all_steps', label: t('funnels.attribution.all') },
    ...(options.order === 'any'
      ? []
      : def.steps.map((_, i) => ({
          value: `step:${i}`,
          label: t('funnels.attribution.step', { n: i + 1 }),
        }))),
  ]);
  function setAttribution(value: string) {
    if (!breakdown) return;
    const [kind, at] = value.split(':');
    onchange(
      changeOptions(def, {
        breakdown: { ...breakdown, attribution: kind as Attribution, step: Number(at ?? 0) },
      }),
    );
  }
</script>

{#snippet removeButton(label: string, onclick: () => void)}
  <button type="button" class="x" aria-label={label} title={label} {onclick}>
    <Icon name="x" size={14} />
  </button>
{/snippet}

<div class="editor">
  <ol class="steps">
    {#each def.steps as s, i (s.uid)}
      <li class="step">
        <div class="line">
          <span class="snum">{i + 1}</span>
          <div class="grow">
            <Select
              size="sm"
              value={s.events[0] ?? ''}
              options={eventOptions(s.events[0] ?? '', s.events)}
              ariaLabel={t('funnels.edit.stepEvent', { n: i + 1 })}
              onchange={(v) => setEvent(i, 0, v)}
            />
          </div>
          <RowActionsMenu label={t('funnels.edit.stepActions', { n: i + 1 })}>
            {#snippet children(close)}
              {#snippet item(label: string, run: () => void, disabled = false, danger = false)}
                <button
                  type="button"
                  role="menuitem"
                  class="ram-item"
                  class:danger
                  {disabled}
                  onclick={() => {
                    close();
                    run();
                  }}
                >
                  {label}
                </button>
              {/snippet}
              {@render item(
                t('funnels.edit.orEvent'),
                () => onchange(changeStep(def, i, { events: [...s.events, ''] })),
                s.events.length >= MAX_EVENTS_PER_STEP,
              )}
              {#if s.filter === undefined}
                {@render item(t('funnels.edit.addFilter'), () => onchange(changeStep(def, i, { filter: '' })))}
              {/if}
              {#if s.label === undefined}
                {@render item(t('funnels.edit.rename'), () => onchange(changeStep(def, i, { label: '' })))}
              {/if}
              {@render item(
                t('funnels.duplicate'),
                () => onchange(duplicateStep(def, i)),
                def.steps.length >= MAX_STEPS,
              )}
              {@render item(t('funnels.edit.moveUp'), () => onchange(moveStep(def, i, -1)), i === 0)}
              {@render item(t('funnels.edit.moveDown'), () => onchange(moveStep(def, i, 1)), i === last)}
              {@render item(t('funnels.removeStep'), () => onchange(removeStep(def, i)), false, true)}
            {/snippet}
          </RowActionsMenu>
        </div>
        {#each s.events.slice(1) as name, k (k)}
          <div class="line">
            <span class="or">{t('funnels.edit.or')}</span>
            <div class="grow">
              <Select
                size="sm"
                value={name}
                options={eventOptions(name, s.events)}
                ariaLabel={t('funnels.edit.stepOrEvent', { n: i + 1 })}
                onchange={(v) => setEvent(i, k + 1, v)}
              />
            </div>
            {@render removeButton(t('funnels.edit.removeEvent'), () => dropEvent(i, k + 1))}
          </div>
        {/each}
        {#if s.label !== undefined}
          <div class="line sub">
            <div class="grow">
              <Input
                label={t('funnels.edit.stepName')}
                value={s.label}
                placeholder={stepName({ events: s.events })}
                oninput={(e) => onchange(changeStep(def, i, { label: (e.currentTarget as HTMLInputElement).value }))}
              />
            </div>
            {@render removeButton(t('funnels.edit.removeName'), () => onchange(changeStep(def, i, { label: undefined })))}
          </div>
        {/if}
        {#if s.filter !== undefined}
          <div class="line sub">
            <div class="grow">
              <SearchAutocompleteInput
                {appId}
                context="events"
                value={s.filter}
                ariaLabel={t('funnels.edit.stepFilter', { n: i + 1 })}
                applyOnLeave
                onSearch={(q) => onchange(changeStep(def, i, { filter: q }))}
              />
            </div>
            {@render removeButton(t('funnels.edit.removeFilter'), () => onchange(changeStep(def, i, { filter: undefined })))}
          </div>
        {/if}
      </li>
    {/each}
  </ol>
  <div>
    <Button
      variant="secondary"
      size="sm"
      disabled={def.steps.length >= MAX_STEPS}
      onclick={() => onchange(addStep(def))}
    >
      {t('funnels.addStep')}
    </Button>
  </div>

  <div class="group">
    <Select
      label={t('funnels.order')}
      hint={t(orders.find((o) => o.value === options.order)!.hint)}
      value={options.order}
      options={orders.map((o) => ({ value: o.value, label: t(o.label) }))}
      onchange={(v) => onchange(changeOptions(def, { order: v as StepOrder }))}
    />
    <div class="window">
      <Input
        label={t('funnels.window')}
        type="number"
        inputmode="numeric"
        value={Number.isNaN(options.window.value) ? '' : String(options.window.value)}
        oninput={(e) =>
          onchange(
            changeOptions(def, {
              window: { ...options.window, value: (e.currentTarget as HTMLInputElement).valueAsNumber },
            }),
          )}
      />
      <Select
        ariaLabel={t('funnels.window.unit')}
        value={options.window.unit}
        options={units.map((u) => ({ value: u.value, label: t(u.label) }))}
        onchange={(v) =>
          onchange(changeOptions(def, { window: { ...options.window, unit: v as WindowUnit } }))}
      />
    </div>
  </div>

  <div class="group">
    <div>
      <span class="lbl">{t('funnels.filterAll')}</span>
      <SearchAutocompleteInput
        {appId}
        context="events"
        value={options.filter ?? ''}
        ariaLabel={t('funnels.filterAll')}
        applyOnLeave
        onSearch={(q) => onchange(changeOptions(def, { filter: q }))}
      />
    </div>

    <div>
      <span class="lbl">{t('funnels.exclusions')}</span>
      {#each options.exclusions as x, k (k)}
        <div class="exclusion">
          <div class="line">
            <div class="grow">
              <Select
                size="sm"
                value={x.event}
                options={eventOptions(x.event, def.steps.flatMap((s) => s.events))}
                ariaLabel={t('funnels.exclusions.event')}
                onchange={(v) => setExclusion(k, { event: v })}
              />
            </div>
            {@render removeButton(t('funnels.exclusions.remove'), () =>
              onchange(changeOptions(def, { exclusions: options.exclusions.filter((_, at) => at !== k) })),
            )}
          </div>
          {#if options.order === 'any'}
            <p class="hint">{t('funnels.exclusions.anywhere')}</p>
          {:else if last >= 1}
            <div class="between">
              <Select
                size="sm"
                value={String(x.from)}
                options={stepOptions(0, last - 1)}
                ariaLabel={t('funnels.exclusions.from')}
                onchange={(v) => setExclusion(k, { from: Number(v) })}
              />
              <span class="or">{t('funnels.exclusions.and')}</span>
              <Select
                size="sm"
                value={String(x.to)}
                options={stepOptions(x.from + 1, last)}
                ariaLabel={t('funnels.exclusions.to')}
                onchange={(v) => setExclusion(k, { to: Number(v) })}
              />
            </div>
          {/if}
        </div>
      {/each}
      <Button
        variant="secondary"
        size="sm"
        disabled={options.exclusions.length >= MAX_EXCLUSIONS || last < 1}
        onclick={() =>
          onchange(
            changeOptions(def, { exclusions: [...options.exclusions, { event: '', from: 0, to: last }] }),
          )}
      >
        {t('funnels.exclusions.add')}
      </Button>
    </div>

    <Select
      label={t('funnels.breakdown')}
      value={typing ? TYPED : current}
      options={[
        { value: '', label: t('funnels.breakdown.none') },
        { value: 'release', label: t('funnels.breakdown.release') },
        { value: 'screen', label: t('funnels.breakdown.screen') },
        ...listed,
        { value: TYPED, label: t('funnels.breakdown.typed') },
      ]}
      onchange={pickBreakdown}
    />
    {#if breakdown && typing}
      <!-- Applied on Enter or on leaving the field, not per letter: each new
           name is a funnel for the server to compute. -->
      <form
        class="typed"
        onsubmit={(e) => {
          e.preventDefault();
          onchange(changeOptions(def, { breakdown: { ...breakdown, key: typedKey.trim() } }));
        }}
        onchange={(e) => {
          if (e.target instanceof HTMLInputElement) e.currentTarget.requestSubmit();
        }}
      >
        <Select
          ariaLabel={t('funnels.breakdown.kind')}
          value={breakdown.kind}
          options={KINDS.map((k) => ({ value: k.kind, label: t(k.label) }))}
          onchange={(v) =>
            onchange(changeOptions(def, { breakdown: { ...breakdown, kind: v as BreakdownKind, key: typedKey.trim() } }))}
        />
        <Input bind:value={typedKey} placeholder={t('funnels.breakdown.keyPlaceholder')} />
      </form>
    {/if}
    <!-- A person has one value of their own, so there is nothing to choose. -->
    {#if breakdown && breakdown.kind !== 'person_property'}
      <Select
        label={t('funnels.attribution')}
        value={attribution}
        options={attributions}
        onchange={setAttribution}
      />
    {/if}
  </div>
</div>

<style>
  .editor {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  .steps {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .step {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .line {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .line.sub {
    align-items: flex-end;
    padding-inline-start: 28px;
  }
  /* A grid, so the control inside fills the width. */
  .grow {
    flex: 1;
    min-width: 0;
    display: grid;
  }
  .snum {
    display: grid;
    place-items: center;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    background: var(--surface-2);
    color: var(--text-muted);
    font-size: var(--text-xs);
    font-weight: var(--weight-strong);
    flex-shrink: 0;
  }
  .or {
    min-width: 20px;
    text-align: center;
    font-size: var(--text-xs);
    color: var(--text-faint);
    flex-shrink: 0;
  }
  .x {
    display: inline-flex;
    padding: 6px;
    background: none;
    border: none;
    border-radius: var(--radius-sm);
    color: var(--text-faint);
    cursor: pointer;
    flex-shrink: 0;
  }
  .x:hover {
    color: var(--error);
    background: var(--error-soft);
  }
  .group {
    display: flex;
    flex-direction: column;
    gap: 14px;
    padding-top: 14px;
    border-top: 1px solid var(--border);
  }
  .lbl {
    display: block;
    margin-bottom: 6px;
    font-size: var(--text-xs);
    font-weight: var(--weight-medium);
    color: var(--text-muted);
  }
  .window,
  .typed {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 8px;
    align-items: end;
  }
  .exclusion {
    display: flex;
    flex-direction: column;
    gap: 6px;
    margin-bottom: 10px;
  }
  .between {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto minmax(0, 1fr);
    align-items: center;
    gap: 6px;
    /* Under the select, clear of the remove button beside it. */
    padding-inline-end: 34px;
  }
  .hint {
    margin: 0;
    font-size: var(--text-xs);
    color: var(--text-faint);
  }
</style>
