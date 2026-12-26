<!--
  Conversion rate by when people entered.

  Dashed where the period is incomplete: those people still have time to
  convert, so the drop at the right-hand end is not a drop yet.
-->
<script lang="ts">
  import { formatNumber, t } from '../../i18n';
  import { localeStore } from '../../i18n/locale.svelte';
  import type { FunnelResult, FunnelTrendPoint } from '../../models';
  import { formatPercent } from '../../utils/format';
  import DataTable from '../DataTable.svelte';
  import EmptyState from '../ui/EmptyState.svelte';
  import ChartTip from './ChartTip.svelte';

  interface Props {
    result: FunnelResult;
  }

  let { result }: Props = $props();

  let hideIncomplete = $state(false);
  const anyIncomplete = $derived(result.trend.points.some((p) => p.incomplete));
  const points = $derived(
    hideIncomplete ? result.trend.points.filter((p) => !p.incomplete) : result.trend.points,
  );
  /** Null where nobody entered: there is no rate, which is not a rate of 0. */
  const rate = (p: FunnelTrendPoint) => (p.entered > 0 ? p.converted / p.entered : null);

  const H = 220;
  const TOP = 10;
  const LEFT = 44;
  let width = $state(700);
  /** Half a date label: the last one is centred on the right-hand edge. */
  const RIGHT = 30;
  const plotW = $derived(Math.max(1, width - LEFT - RIGHT));

  /** The axis ends at the next clean step above the highest rate. */
  const ceiling = $derived.by(() => {
    const top = Math.max(0.01, ...points.map((p) => rate(p) ?? 0));
    return [0.01, 0.02, 0.05, 0.1, 0.2, 0.25, 0.5, 0.75, 1].find((c) => c >= top) ?? 1;
  });
  const x = (i: number) => LEFT + (points.length > 1 ? (i / (points.length - 1)) * plotW : plotW / 2);
  const y = (r: number) => TOP + H - (r / ceiling) * H;

  /** Neighbouring periods that both have a rate. Anything else is a gap. */
  const segments = $derived(
    points.slice(1).flatMap((p, k) => {
      const [a, b] = [rate(points[k]), rate(p)];
      if (a === null || b === null) return [];
      return [{ i: k, a, b, dashed: p.incomplete || points[k].incomplete }];
    }),
  );

  // Buckets are UTC, so they are labelled in UTC: in New York the bucket for
  // the 3rd would otherwise read "the 2nd".
  const when = $derived(
    new Intl.DateTimeFormat(localeStore.tag, {
      timeZone: 'UTC',
      ...(result.trend.interval === 'hour'
        ? { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' }
        : { day: 'numeric', month: 'short' }),
    }),
  );
  const label = (p: FunnelTrendPoint) => {
    const d = when.format(new Date(p.start));
    return result.trend.interval === 'week' ? t('funnels.trend.weekOf', { date: d }) : d;
  };
  /** As many dates as fit without touching. */
  const every = $derived(Math.max(1, Math.ceil(points.length / Math.max(1, Math.floor(plotW / 110)))));

  let active = $state<number | null>(null);
</script>

{#if anyIncomplete}
  <label class="hide">
    <input type="checkbox" bind:checked={hideIncomplete} />
    {t('funnels.trend.hideIncomplete')}
  </label>
{/if}

{#if points.every((p) => p.entered === 0)}
  <EmptyState size="section" title={t('funnels.trend.none')} description={t('funnels.trend.noneBody')} />
{:else}
  <div class="wrap" bind:clientWidth={width}>
    <svg {width} height={TOP + H + 26} role="img" aria-label={t('funnels.trend.chart')}>
      {#each [0, 0.5, 1] as f (f)}
        <line class="grid" x1={LEFT} x2={LEFT + plotW} y1={y(f * ceiling)} y2={y(f * ceiling)} />
        <text class="tick" x={LEFT - 8} y={y(f * ceiling)} text-anchor="end" dominant-baseline="middle">
          {formatPercent(f * ceiling, ceiling < 0.1 ? 1 : 0)}
        </text>
      {/each}
      {#each points as p, i (p.start)}
        {#if i % every === 0}
          <text class="tick" x={x(i)} y={TOP + H + 20} text-anchor="middle">{when.format(new Date(p.start))}</text>
        {/if}
      {/each}
      {#each segments as s (s.i)}
        <line class="line" class:dashed={s.dashed} x1={x(s.i)} y1={y(s.a)} x2={x(s.i + 1)} y2={y(s.b)} />
      {/each}
      {#each points as p, i (p.start)}
        {@const r = rate(p)}
        {#if r !== null}
          <circle class="dot" class:open={p.incomplete} class:on={active === i} cx={x(i)} cy={y(r)} r="4" />
        {/if}
        <!-- svelte-ignore a11y_no_static_element_interactions -->
        <rect
          class="hit"
          x={x(i) - plotW / points.length / 2}
          y={TOP}
          width={plotW / points.length}
          height={H}
          onmouseenter={() => (active = i)}
          onmouseleave={() => (active = null)}
        />
      {/each}
    </svg>
    {#if active !== null && points[active]}
      {@const p = points[active]}
      <ChartTip x={x(active)} y={y(rate(p) ?? 0)}>
        <b>{label(p)}</b>
        {t('funnels.trend.tip', {
          rate: formatPercent(rate(p)),
          converted: formatNumber(p.converted),
          entered: formatNumber(p.entered),
        })}
        {#if p.incomplete}<br />{t('funnels.trend.stillConverting')}{/if}
      </ChartTip>
    {/if}
  </div>
  {#if anyIncomplete && !hideIncomplete}
    <p class="note">{t('funnels.trend.dashed')}</p>
  {/if}

  <div class="table">
    <DataTable>
      {#snippet head()}
        <tr>
          <th>{t('funnels.trend.period')}</th>
          <th class="num">{t('funnels.entered')}</th>
          <th class="num">{t('funnels.converted')}</th>
          <th class="num">{t('funnels.conversion')}</th>
        </tr>
      {/snippet}
      {#each [...points].reverse() as p (p.start)}
        <tr>
          <td>{label(p)}{#if p.incomplete}<span class="cell-muted">{` · ${t('funnels.trend.incomplete')}`}</span>{/if}</td>
          <td class="num">{formatNumber(p.entered)}</td>
          <td class="num">{formatNumber(p.converted)}</td>
          <td class="num">{formatPercent(rate(p))}</td>
        </tr>
      {/each}
    </DataTable>
  </div>
{/if}

<style>
  .hide {
    display: flex;
    align-items: center;
    gap: 8px;
    margin-bottom: 14px;
    font-size: var(--text-sm);
    color: var(--text-muted);
  }
  .wrap {
    position: relative;
  }
  svg {
    display: block;
    /* Time runs left to right here in Arabic too, as in every other chart. */
    direction: ltr;
  }
  .grid {
    stroke: var(--chart-grid);
  }
  .tick {
    fill: var(--text-faint);
    font-size: var(--text-xs);
    font-variant-numeric: tabular-nums;
  }
  .line {
    stroke: var(--chart-1);
    stroke-width: 2;
    stroke-linecap: round;
  }
  .line.dashed {
    stroke-dasharray: 5 5;
  }
  .dot {
    fill: var(--chart-1);
    stroke: var(--bg);
    stroke-width: 2;
  }
  .dot.open {
    fill: var(--bg);
    stroke: var(--chart-1);
  }
  .dot.on {
    stroke-width: 3;
  }
  .hit {
    fill: transparent;
  }
  .note {
    margin: 8px 0 0;
    font-size: var(--text-xs);
    color: var(--text-faint);
  }
  .table {
    margin-top: 20px;
    max-height: 360px;
    overflow-y: auto;
  }
</style>
