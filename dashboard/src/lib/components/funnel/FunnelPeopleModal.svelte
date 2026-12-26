<!-- Who is behind one bar. Mounted while it is open, so closing it stops the polling. -->
<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { formatNumber, t, tn } from '../../i18n';
  import { funnelPeople, type FunnelPeopleQuestion } from '../../api/funnels';
  import { personTrait } from '../../models/funnel';
  import { rowHref } from '../../models/row-nav';
  import type { FunnelPeople } from '../../models';
  import { pageRefresher } from '../../stores/page-refresh.svelte';
  import { PolledView } from '../../stores/polled-view.svelte';
  import { formatTimestamp } from '../../utils/format';
  import DataTable from '../DataTable.svelte';
  import EmptyState from '../ui/EmptyState.svelte';
  import ErrorState from '../ui/ErrorState.svelte';
  import Modal from '../ui/Modal.svelte';
  import Skeleton from '../ui/Skeleton.svelte';

  interface Props {
    appId: string;
    question: FunnelPeopleQuestion;
    title: string;
    onclose: () => void;
  }

  let { appId, question, title, onclose }: Props = $props();

  const view = new PolledView<FunnelPeople>();
  const load = () => view.ask(question, () => funnelPeople(appId, question));
  untrack(() => void load());
  onDestroy(() => view.cancel());
  // Forced: the server answers an ordinary request with the same failure for a
  // minute, which would make Retry a button that does nothing.
  const retry = pageRefresher(load);
</script>

<Modal open {title} size="lg" {onclose}>
  {#if view.data}
    {@const { total, people } = view.data}
    {#if people.length === 0}
      <EmptyState size="section" title={t('funnels.people.none')} />
    {:else}
      <p class="note">
        {people.length < total
          ? t('funnels.people.latest', { n: formatNumber(people.length), total: formatNumber(total) })
          : tn('common.plural.user', total)}
      </p>
      <DataTable>
        {#snippet head()}
          <tr>
            <th>{t('funnels.people.person')}</th>
            <th class="num">{t('funnels.people.entered')}</th>
            <th class="num">{t('funnels.people.lastStep')}</th>
          </tr>
        {/snippet}
        {#each people as p (p.distinct_id)}
          {@const trait = personTrait(p.properties)}
          <tr>
            <td>
              <a class="row-link who" href={rowHref(`/persons/${encodeURIComponent(p.distinct_id)}`)}>
                <span class="cell-mono truncate" title={p.distinct_id}>{p.distinct_id}</span>
                {#if trait}<span class="cell-muted truncate">{trait}</span>{/if}
              </a>
            </td>
            <td class="num">{formatTimestamp(p.entered_at)}</td>
            <td class="num">{formatTimestamp(p.last_step_at)}</td>
          </tr>
        {/each}
      </DataTable>
    {/if}
  {:else if view.error}
    <ErrorState title={t('funnels.people.error')} error={view.error} onretry={retry.run} size="section" />
  {:else}
    <Skeleton rows={6} />
  {/if}
</Modal>

<style>
  .note {
    margin: 0 0 10px;
    font-size: var(--text-xs);
    color: var(--text-faint);
  }
  .who {
    display: flex;
    flex-direction: column;
    gap: 2px;
    max-width: 320px;
  }
  .who:hover {
    text-decoration: underline;
  }
</style>
