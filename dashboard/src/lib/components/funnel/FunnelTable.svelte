<!--
  The numbers behind the bars: a row per step, or a row per breakdown value.
  Every count opens the people it counts.
-->
<script lang="ts">
  import { formatNumber, t } from '../../i18n';
  import type { FunnelBreakdownRow, FunnelResult } from '../../models';
  import { formatPercent, formatSpan } from '../../utils/format';
  import DataTable from '../DataTable.svelte';

  interface Props {
    result: FunnelResult;
    names: string[];
    /** Colour of a breakdown row's bars, or null when it is not in the chart. */
    colorOf: (row: number) => string | null;
    labelOf: (row: FunnelBreakdownRow) => string;
    onpeople: (step: number, outcome: 'converted' | 'dropped', row?: FunnelBreakdownRow) => void;
  }

  let { result, names, colorOf, labelOf, onpeople }: Props = $props();

  const rate = (n: number, of: number) => (of > 0 ? n / of : null);
</script>

{#snippet count(n: number, open: (() => void) | null)}
  {#if n > 0 && open}
    <button type="button" class="n" onclick={open}>{formatNumber(n)}</button>
  {:else}
    {formatNumber(n)}
  {/if}
{/snippet}

{#if result.breakdown}
  <DataTable>
    {#snippet head()}
      <tr>
        <th>{t('funnels.table.value')}</th>
        {#each names as name, i (i)}
          <th class="num" title={name}><span class="col truncate">{i + 1}. {name}</span></th>
        {/each}
        <th class="num">{t('funnels.conversion')}</th>
      </tr>
    {/snippet}
    {#each result.breakdown as row, r (r)}
      {@const color = colorOf(r)}
      <tr>
        <td>
          <span class="value">
            <span class="swatch" class:off={!color} style:--c={color}></span>
            <span class="truncate" class:cell-muted={row.other || row.value === null} title={labelOf(row)}>
              {labelOf(row)}
            </span>
          </span>
        </td>
        {#each row.counts as n, i (i)}
          <td class="num">
            <!-- "Other" is a sum of values; there is no list to ask for. -->
            {@render count(n, row.other ? null : () => onpeople(i, 'converted', row))}
            {#if i > 0}<span class="cell-muted"> {formatPercent(rate(n, row.counts[0]))}</span>{/if}
          </td>
        {/each}
        <td class="num">{formatPercent(rate(row.counts[row.counts.length - 1], row.counts[0]))}</td>
      </tr>
    {/each}
  </DataTable>
{:else}
  <DataTable>
    {#snippet head()}
      <tr>
        <th>{t('funnels.table.step')}</th>
        <th class="num">{t('funnels.table.completed')}</th>
        <th class="num">{t('funnels.table.fromStart')}</th>
        <th class="num">{t('funnels.table.fromPrevious')}</th>
        <th class="num">{t('funnels.table.dropped')}</th>
        <th class="num">{t('funnels.time.median')}</th>
        <th class="num">{t('funnels.time.average')}</th>
      </tr>
    {/snippet}
    {#each result.steps as s, i (i)}
      <tr>
        <td><span class="col wide truncate" title={names[i]}>{i + 1}. {names[i]}</span></td>
        <td class="num">{@render count(s.count, () => onpeople(i, 'converted'))}</td>
        <td class="num">{formatPercent(s.conv_from_start)}</td>
        <td class="num">{i === 0 ? '—' : formatPercent(s.conv_from_prev)}</td>
        <td class="num">
          {#if i === 0}—{:else}
            {@render count(result.steps[i - 1].count - s.count, () => onpeople(i, 'dropped'))}
          {/if}
        </td>
        <td class="num">{formatSpan(s.time_from_prev?.median_secs)}</td>
        <td class="num">{formatSpan(s.time_from_prev?.avg_secs)}</td>
      </tr>
    {/each}
  </DataTable>
{/if}

<style>
  .col {
    display: inline-block;
    max-width: 140px;
    vertical-align: bottom;
  }
  .col.wide {
    max-width: 260px;
  }
  .value {
    display: flex;
    align-items: center;
    gap: 8px;
    max-width: 260px;
  }
  .swatch {
    width: 10px;
    height: 10px;
    border-radius: 2px;
    background: var(--c);
    flex-shrink: 0;
  }
  .swatch.off {
    background: none;
  }
  .n {
    padding: 0;
    background: none;
    border: none;
    color: inherit;
    font: inherit;
    font-variant-numeric: tabular-nums;
    text-decoration: underline;
    text-decoration-color: var(--border-strong);
    text-underline-offset: 3px;
    cursor: pointer;
  }
  .n:hover {
    text-decoration-color: currentColor;
  }
</style>
