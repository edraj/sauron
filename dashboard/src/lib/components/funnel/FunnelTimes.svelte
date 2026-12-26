<!--
  How long people took: for the whole funnel, or from one step to the next.
-->
<script lang="ts">
  import { formatNumber, t, tn } from '../../i18n';
  import type { FunnelResult } from '../../models';
  import { formatPercent, formatSpan } from '../../utils/format';
  import EmptyState from '../ui/EmptyState.svelte';
  import Select from '../ui/Select.svelte';
  import StatTile from '../StatTile.svelte';
  import StatTiles from '../StatTiles.svelte';
  import ChartTip from './ChartTip.svelte';

  interface Props {
    result: FunnelResult;
    names: string[];
  }

  let { result, names }: Props = $props();

  /** `all`, or the index of the step people arrived at. */
  let part = $state('all');
  const options = $derived([
    { value: 'all', label: t('funnels.time.whole') },
    ...names.slice(1).map((name, i) => ({
      value: String(i + 1),
      label: t('funnels.time.between', { from: names[i], to: name }),
    })),
  ]);
  // A funnel edited down to fewer steps can lose the one selected.
  const chosen = $derived(options.some((o) => o.value === part) ? part : 'all');
  const summary = $derived(
    chosen === 'all' ? result.time_to_convert : result.steps[Number(chosen)].time_from_prev,
  );
  const most = $derived(Math.max(1, ...(summary?.bins.map((b) => b.count) ?? [])));

  let wrap: HTMLDivElement | undefined = $state();
  let tip = $state<{ i: number; x: number; y: number } | null>(null);

  function show(e: Event, i: number) {
    if (!wrap) return;
    const bar = (e.currentTarget as HTMLElement).firstElementChild!.getBoundingClientRect();
    const box = wrap.getBoundingClientRect();
    tip = { i, x: bar.left + bar.width / 2 - box.left, y: bar.top - box.top };
  }
  const span = (b: { from_secs: number; to_secs: number }) =>
    `${formatSpan(b.from_secs)} – ${formatSpan(b.to_secs)}`;
</script>

<div class="times">
  <div class="pick">
    <Select
      value={chosen}
      {options}
      size="sm"
      ariaLabel={t('funnels.time.which')}
      onchange={(v) => (part = v)}
    />
  </div>
  {#if summary}
    <StatTiles min={140}>
      <StatTile label={t('funnels.time.median')} value={formatSpan(summary.median_secs)} />
      <StatTile label={t('funnels.time.average')} value={formatSpan(summary.avg_secs)} />
      <StatTile label={t('funnels.time.people')} value={formatNumber(summary.people)} />
    </StatTiles>
    <div class="wrap" bind:this={wrap}>
      <div class="plot">
        {#each summary.bins as b, i (i)}
          <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
          <div
            class="col"
            role="img"
            tabindex="0"
            aria-label={`${span(b)}: ${tn('common.plural.user', b.count)}`}
            onmouseenter={(e) => show(e, i)}
            onfocus={(e) => show(e, i)}
            onmouseleave={() => (tip = null)}
            onblur={() => (tip = null)}
          >
            <span class="bar" style="height: {(b.count / most) * 100}%"></span>
          </div>
        {/each}
      </div>
      <div class="axis">
        <span>{formatSpan(summary.bins[0].from_secs)}</span>
        <span>{formatSpan(summary.bins[summary.bins.length - 1].to_secs)}</span>
      </div>
      {#if tip && summary.bins[tip.i]}
        {@const b = summary.bins[tip.i]}
        <ChartTip x={tip.x} y={tip.y}>
          <b>{span(b)}</b>
          {tn('common.plural.user', b.count)} · {formatPercent(b.count / summary.people)}
        </ChartTip>
      {/if}
    </div>
  {:else}
    <EmptyState size="section" title={t('funnels.time.none')} description={t('funnels.time.noneBody')} />
  {/if}
</div>

<style>
  .times {
    display: flex;
    flex-direction: column;
    gap: 18px;
  }
  .pick {
    max-width: 340px;
  }
  .wrap {
    position: relative;
    /* Where the tallest bar's tip goes. */
    padding-top: 32px;
  }
  /* Short to long reads left to right in Arabic too, as every chart here. */
  .plot,
  .axis {
    direction: ltr;
  }
  .plot {
    display: flex;
    height: 200px;
    border-bottom: 1px solid var(--chart-grid);
  }
  /* The whole column answers the pointer, not only the bar in it. */
  .col {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: flex-end;
    justify-content: center;
    padding: 0 1px;
  }
  .col:focus-visible {
    outline: 2px solid var(--focus-ring);
  }
  .bar {
    width: 100%;
    background: var(--chart-1);
    border-radius: 4px 4px 0 0;
  }
  .axis {
    display: flex;
    justify-content: space-between;
    margin-top: 6px;
    font-size: var(--text-xs);
    color: var(--text-faint);
    font-variant-numeric: tabular-nums;
  }
</style>
