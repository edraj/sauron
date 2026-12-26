<!--
  Conversion per step, as columns (left to right), rows (top to bottom) or a
  funnel that narrows down the page. One bar per step, or one per breakdown
  value.

  In columns and rows the filled part is who got this far. The grey part beyond
  it is who was still there one step earlier, so its length IS the drop-off.

  In the funnel the drop-off is the taper between two bands. Bands are always
  drawn as a share of everyone who entered: measured against the step before,
  they would widen again and stop being a funnel. `basis` only changes the
  rates written beside them.
-->
<script module lang="ts">
  export type FunnelLayout = 'columns' | 'rows' | 'taper';
</script>

<script lang="ts">
  import { formatNumber, t, tn } from '../i18n';
  import type { FunnelResult } from '../models';
  import { formatPercent, formatSpan } from '../utils/format';
  import ChartTip from './funnel/ChartTip.svelte';

  /** One bar per step. */
  export interface FunnelSeries {
    /** Null when the bars are everyone. */
    name: string | null;
    color: string;
    counts: number[];
  }

  interface Props {
    result: FunnelResult;
    names: string[];
    series: FunnelSeries[];
    layout: FunnelLayout;
    /** What 100% is: everyone who entered, or whoever reached the step before. */
    basis: 'overall' | 'previous';
    onpeople: (step: number, outcome: 'converted' | 'dropped') => void;
  }

  let { result, names, series, layout, basis, onpeople }: Props = $props();

  const rate = (n: number, of: number) => (of > 0 ? n / of : 0);
  const before = (s: FunnelSeries, i: number) => s.counts[Math.max(0, i - 1)];
  const base = (s: FunnelSeries, i: number) => (basis === 'overall' ? s.counts[0] : before(s, i));
  const pct = (s: FunnelSeries, i: number) => rate(s.counts[i], base(s, i));
  /** A band's width. A few people out of thousands still get a visible line. */
  const band = (s: FunnelSeries, i: number) =>
    s.counts[i] === 0 ? '0px' : `max(${rate(s.counts[i], s.counts[0]) * 100}%, 2px)`;

  let wrap: HTMLDivElement | undefined = $state();
  let tip = $state<{ s: number; i: number; x: number; y: number } | null>(null);

  function show(e: Event, s: number, i: number) {
    if (!wrap) return;
    const bar = (e.currentTarget as HTMLElement).getBoundingClientRect();
    const box = wrap.getBoundingClientRect();
    // Over the filled end, wherever that is in this layout and direction.
    const fill = (e.currentTarget as HTMLElement).querySelector('.fill')!.getBoundingClientRect();
    tip = {
      s,
      i,
      x: (layout === 'columns' ? bar.left + bar.width / 2 : fill.left + fill.width / 2) - box.left,
      y: fill.top - box.top,
    };
  }
</script>

{#snippet head(i: number)}
  <div class="fhead">
    <span class="fnum">{i + 1}</span>
    <span class="fname truncate" title={names[i]}>{names[i]}</span>
  </div>
{/snippet}

{#snippet bars(i: number)}
  <div class="bars">
    {#each series as s, k (k)}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div
        class="track"
        role="img"
        tabindex="0"
        aria-label={`${s.name === null ? '' : `${s.name}: `}${names[i]}, ${tn('common.plural.user', s.counts[i])}, ${formatPercent(pct(s, i))}`}
        onmouseenter={(e) => show(e, k, i)}
        onfocus={(e) => show(e, k, i)}
        onmouseleave={() => (tip = null)}
        onblur={() => (tip = null)}
      >
        {#if layout === 'taper'}
          <span class="fill" style:--pct={band(s, i)} style:--fill={s.color}></span>
        {:else}
          <span class="lost" style:--pct="{rate(before(s, i), base(s, i)) * 100}%"></span>
          <span class="fill" style:--pct="{pct(s, i) * 100}%" style:--fill={s.color}></span>
        {/if}
      </div>
    {/each}
  </div>
{/snippet}

{#snippet reached(i: number)}
  {@const step = result.steps[i]}
  <span class="frate">
    {formatPercent(basis === 'overall' ? step.conv_from_start : step.conv_from_prev)}
  </span>
  <button
    type="button"
    class="who"
    disabled={step.count === 0}
    onclick={() => onpeople(i, 'converted')}
  >
    {t('funnels.completedCount', { n: formatNumber(step.count) })}
  </button>
{/snippet}

{#snippet left(i: number)}
  {@const step = result.steps[i]}
  {@const lost = result.steps[i - 1].count - step.count}
  <button
    type="button"
    class="who"
    disabled={lost === 0}
    onclick={() => onpeople(i, 'dropped')}
  >
    {t('funnels.droppedCount', {
      n: formatNumber(lost),
      pct: formatPercent(rate(lost, result.steps[i - 1].count)),
    })}
  </button>
  {#if step.time_from_prev}
    <span class="ftime">
      {t('funnels.medianTime', { time: formatSpan(step.time_from_prev.median_secs) })}
    </span>
  {/if}
{/snippet}

<div class="wrap" bind:this={wrap}>
  <ol class="funnel {layout}" class:grouped={series.length > 1} style:--values={series.length}>
    {#each result.steps as _, i (i)}
      <li class="fstep">
        {#if layout === 'taper'}
          {#if i > 0}
            <div class="fstat">{@render left(i)}</div>
            <div class="bars" aria-hidden="true">
              {#each series as s, k (k)}
                <span
                  class="slope"
                  style:--from={band(s, i - 1)}
                  style:--to={band(s, i)}
                  style:--fill={s.color}
                ></span>
              {/each}
            </div>
          {:else if series[0]?.name != null}
            <!-- Each funnel's name. Its bands say it too, for a screen reader. -->
            <div class="bars values" aria-hidden="true">
              {#each series as s, k (k)}
                <span class="truncate" title={s.name}>{s.name}</span>
              {/each}
            </div>
          {/if}
          <div class="about">
            {@render head(i)}
            <div class="fstat">{@render reached(i)}</div>
          </div>
          {@render bars(i)}
        {:else}
          {@render head(i)}
          {@render bars(i)}
          <div class="fstat">
            {@render reached(i)}
            {#if i > 0}{@render left(i)}{/if}
          </div>
        {/if}
      </li>
    {/each}
  </ol>

  {#if tip && series[tip.s] && tip.i < result.steps.length}
    {@const s = series[tip.s]}
    <ChartTip x={tip.x} y={tip.y}>
      <b>{s.name ?? names[tip.i]}</b>
      {tn('common.plural.user', s.counts[tip.i])} · {formatPercent(pct(s, tip.i))}
    </ChartTip>
  {/if}
</div>

<style>
  .wrap {
    position: relative;
  }
  .funnel {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
  }
  .fhead {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
    font-size: var(--text-sm);
    font-weight: var(--weight-medium);
  }
  .fnum {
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
  .fname {
    min-width: 0;
  }
  .bars {
    display: flex;
    gap: 2px;
  }
  .track {
    position: relative;
    background: var(--surface-2);
    border-radius: var(--radius-sm);
  }
  .track:focus-visible {
    outline: 2px solid var(--focus-ring);
    outline-offset: 2px;
  }
  .lost,
  .fill {
    position: absolute;
    inset-inline-start: 0;
    bottom: 0;
    border-radius: var(--radius-sm);
  }
  .lost {
    background: var(--chart-neutral);
  }
  .fill {
    background: var(--fill);
  }
  .fstat {
    display: flex;
    font-size: var(--text-xs);
    font-variant-numeric: tabular-nums;
  }
  .frate {
    font-size: var(--text-md);
    font-weight: var(--weight-strong);
    color: var(--text);
  }
  .who {
    padding: 0;
    background: none;
    border: none;
    color: var(--text-muted);
    font-size: inherit;
    text-align: start;
    text-decoration: underline;
    text-decoration-color: var(--border-strong);
    text-underline-offset: 3px;
    cursor: pointer;
  }
  .who:hover:not(:disabled) {
    color: var(--text);
    text-decoration-color: currentColor;
  }
  .who:disabled {
    cursor: default;
    text-decoration: none;
  }
  .ftime {
    color: var(--text-faint);
  }

  /* --- left to right --- */
  .columns {
    gap: 24px;
    overflow-x: auto;
    /* Room for the focus ring, which the scroll container would clip. */
    padding: 4px;
  }
  .columns .fstep {
    flex: 1 0 128px;
    min-width: 0;
    max-width: 260px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .columns .bars {
    height: 220px;
  }
  .columns .track {
    flex: 0 1 56px;
    min-width: 8px;
    height: 100%;
  }
  .columns.grouped .track {
    flex-basis: 20px;
  }
  .columns .lost,
  .columns .fill {
    width: 100%;
    height: var(--pct);
  }
  .columns .fstat {
    flex-direction: column;
    align-items: flex-start;
    gap: 4px;
  }

  /* --- top to bottom --- */
  .rows {
    flex-direction: column;
    gap: 18px;
  }
  .rows .fstep {
    display: flex;
    flex-direction: column;
    gap: 7px;
  }
  .rows .bars {
    flex-direction: column;
  }
  .rows .track {
    width: 100%;
    height: 24px;
  }
  .rows.grouped .track {
    height: 14px;
  }
  .rows .lost,
  .rows .fill {
    height: 100%;
    width: var(--pct);
  }
  .rows .fstat {
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 14px;
  }

  /* --- funnel: words beside the shape, the drop-off beside its slope --- */
  .taper {
    flex-direction: column;
    overflow-x: auto;
    padding: 4px;
  }
  .taper .fstep {
    display: grid;
    grid-template-columns: minmax(120px, 30%) minmax(0, 1fr);
    column-gap: 20px;
    /* Five values keep a readable width each; a narrow screen scrolls. */
    min-width: calc(140px + var(--values) * 60px);
  }
  .taper .about {
    display: flex;
    flex-direction: column;
    justify-content: center;
    gap: 4px;
    min-width: 0;
    min-height: 60px;
    padding-block: 6px;
  }
  .taper .fstat {
    flex-wrap: wrap;
    align-items: baseline;
    align-content: center;
    gap: 2px 10px;
  }
  .taper .fstep > .fstat {
    padding-block: 6px;
  }
  .taper .bars {
    grid-column: 2;
  }
  .taper.grouped .bars {
    gap: 12px;
  }
  .taper .bars > * {
    flex: 1 1 0;
    min-width: 0;
  }
  .taper .values {
    padding-bottom: 8px;
    color: var(--text-muted);
    font-size: var(--text-xs);
    text-align: center;
  }
  .taper .track {
    background: none;
  }
  .taper .fill {
    inset-block: 0;
    inset-inline: 0;
    margin-inline: auto;
    width: var(--pct);
    border-radius: 0;
  }
  .slope {
    min-height: 52px;
    background: var(--fill);
    opacity: 0.3;
    clip-path: polygon(
      calc(50% - var(--from) / 2) 0,
      calc(50% + var(--from) / 2) 0,
      calc(50% + var(--to) / 2) 100%,
      calc(50% - var(--to) / 2) 100%
    );
  }
</style>
