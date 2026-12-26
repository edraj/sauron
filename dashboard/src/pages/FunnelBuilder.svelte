<script lang="ts">
  import { formatNumber, t, tn } from '../lib/i18n';
  import { onDestroy, untrack } from 'svelte';
  import Card from '../lib/components/ui/Card.svelte';
  import Button from '../lib/components/ui/Button.svelte';
  import Skeleton from '../lib/components/ui/Skeleton.svelte';
  import Spinner from '../lib/components/ui/Spinner.svelte';
  import EmptyState from '../lib/components/ui/EmptyState.svelte';
  import ErrorState from '../lib/components/ui/ErrorState.svelte';
  import InlineNotice from '../lib/components/ui/InlineNotice.svelte';
  import SegmentedControl from '../lib/components/ui/SegmentedControl.svelte';
  import PageHeader from '../lib/components/layout/PageHeader.svelte';
  import StatTiles from '../lib/components/StatTiles.svelte';
  import StatTile from '../lib/components/StatTile.svelte';
  import Icon from '../lib/components/ui/Icon.svelte';
  import Input from '../lib/components/ui/Input.svelte';
  import Textarea from '../lib/components/ui/Textarea.svelte';
  import Modal from '../lib/components/ui/Modal.svelte';
  import ConfirmDialog from '../lib/components/ui/ConfirmDialog.svelte';
  import SearchInput from '../lib/components/SearchInput.svelte';
  import DateRange from '../lib/components/DateRange.svelte';
  import { rangeStore } from '../lib/stores/range.svelte';
  import { rangeKey, type DateRangeValue } from '../lib/models/date-range';
  import RefreshButton from '../lib/components/ui/RefreshButton.svelte';
  import { pageRefresher } from '../lib/stores/page-refresh.svelte';
  import FunnelChart, { type FunnelLayout, type FunnelSeries } from '../lib/components/FunnelChart.svelte';
  import FunnelEditor from '../lib/components/funnel/FunnelEditor.svelte';
  import FunnelPeopleModal from '../lib/components/funnel/FunnelPeopleModal.svelte';
  import FunnelTable from '../lib/components/funnel/FunnelTable.svelte';
  import FunnelTimes from '../lib/components/funnel/FunnelTimes.svelte';
  import FunnelTrend from '../lib/components/funnel/FunnelTrend.svelte';
  import { sessionStore } from '../lib/stores/session.svelte';
  import { CachedView } from '../lib/stores/cached-view.svelte';
  import { PolledView } from '../lib/stores/polled-view.svelte';
  import { currentRoute } from '../lib/stores/current-route';
  import { refreshRegistry } from '../lib/stores/refresh-registry';
  import { viewKey } from '../lib/stores/view-cache';
  import { loadErrorText } from '../lib/models/load-error';
  import { lockedBy } from '../lib/models/page-access';
  import { lockTip } from '../lib/actions/lock-tip';
  import { toastStore } from '../lib/stores/toast.svelte';
  import { topEvents } from '../lib/api/events';
  import {
    computeFunnel,
    deleteFunnel,
    funnelProperties,
    listSavedFunnels,
    saveFunnel,
    updateFunnel,
    type FunnelPeopleQuestion,
    type FunnelQuestion,
  } from '../lib/api/funnels';
  import { errorMessage } from '../lib/api/client';
  import {
    definitionKey,
    fromStored,
    problem,
    savedKey,
    stepName,
    toRequest,
    type FunnelDefinition,
  } from '../lib/models/funnel';
  import { formatDateTime, formatPercent, formatSpan } from '../lib/utils/format';
  import type {
    FunnelBreakdownRow,
    FunnelProperties,
    FunnelResult,
    SavedFunnel,
    TopEvent,
  } from '../lib/models';

  // The shared selection, falling back to this page's own 30 days.
  let range = $state<DateRangeValue>(rangeStore.effective(30));

  // -------------------------------------------------------------------------
  // What there is to choose from
  // -------------------------------------------------------------------------

  const catalogView = new CachedView<TopEvent[]>();
  const propertiesView = new CachedView<FunnelProperties>();
  const events = $derived((catalogView.data ?? []).map((e) => e.name));
  const properties = $derived(propertiesView.data ?? { event: [], person: [], tag: [] });

  // -------------------------------------------------------------------------
  // The funnel being edited, and its answer
  // -------------------------------------------------------------------------

  let def = $state.raw<FunnelDefinition>(fromStored([], {}));
  /** Counts the times `def` was replaced rather than edited: the search boxes
   *  in the editor hold typed text, and have to start over with it. */
  let replaced = $state(0);

  function replaceDef(next: FunnelDefinition) {
    def = next;
    replaced++;
  }

  const view = new PolledView<FunnelResult, FunnelQuestion>();
  onDestroy(() => view.cancel());

  const issue = $derived(problem(def));

  function ask(): Promise<void> {
    const aid = sessionStore.currentAppId;
    if (!aid || problem(def)) return Promise.resolve();
    refreshRegistry.register(section, currentRoute());
    return view.ask({ definition: def, win: range }, (q) => computeFunnel(aid, q));
  }

  /** How the top bar's Refresh reaches the results. They follow their own
   *  recompute, so there is nothing for that button to wait for. */
  const section = { reload: ask, pending: false, lastKey: null };

  /** The question on the form, as a value that only moves when the numbers would. */
  const asking = $derived(
    issue ? null : `${sessionStore.currentEnvId ?? ''} ${rangeKey(range)} ${definitionKey(def)}`,
  );

  // Compute as the funnel is edited, once the edits pause. This tracks
  // `currentEnvId` rather than `scopeKey` because an app switch is not an edit:
  // the effect below empties the form first, which leaves nothing to ask until
  // the new app's events are in.
  $effect(() => {
    if (asking === null) {
      untrack(() => view.cancel());
      return;
    }
    const pause = untrack(() => (view.data ? 400 : 0));
    const id = setTimeout(() => void ask(), pause);
    return () => clearTimeout(id);
  });

  // -------------------------------------------------------------------------
  // Loading
  // -------------------------------------------------------------------------

  let saved = $state.raw<SavedFunnel[]>([]);
  let loadedId = $state<string | null>(null);
  const loaded = $derived(saved.find((f) => f.id === loadedId) ?? null);
  const edited = $derived(
    !!loaded && savedKey(def) !== savedKey(fromStored(loaded.steps, loaded.options)),
  );

  async function loadSaved(aid: string) {
    try {
      const list = await listSavedFunnels(aid);
      if (aid === sessionStore.currentAppId) saved = list;
    } catch {
      // The list on screen is still the best there is. Emptying it would also
      // detach the open funnel, and Update would save a second copy.
      if (aid === sessionStore.currentAppId) toastStore.error(t('funnels.error.saved'));
    }
  }

  async function loadChoices(aid: string, force = false) {
    const scope = sessionStore.scopeKey;
    // A fixed 90 days, NOT the picker's window: this is the catalogue of names
    // to build a funnel from, and narrowing it to the reporting window would
    // hide steps the user wants to measure.
    const catalogue = catalogView.load(
      viewKey('funnel.catalogue', aid, scope),
      () => topEvents(aid, { since_days: '90', limit: 200 }),
      force,
    );
    // Suggestions only: the breakdown takes a typed name when this fails.
    void propertiesView.load(
      viewKey('funnel.properties', aid, scope),
      () => funnelProperties(aid),
      force,
    );
    await catalogue;
    if (scope !== sessionStore.scopeKey || def.steps.length > 0 || events.length < 2) return;
    // Something to look at on arrival: the three most common events.
    replaceDef(fromStored(events.slice(0, 3), {}));
  }

  let shownFor: string | null = null;
  $effect(() => {
    const aid = sessionStore.currentAppId;
    // The interceptor supplies the environment; reading the key is what makes
    // this run again when it changes.
    sessionStore.scopeKey;
    if (!aid) return;
    untrack(() => {
      // Another environment is the same funnel with other numbers. Another app
      // has other events, so its funnel starts over.
      view.reset();
      people = null;
      if (aid !== shownFor) {
        shownFor = aid;
        loadedId = null;
        saved = [];
        replaceDef(fromStored([], {}));
        void loadSaved(aid);
      }
      void loadChoices(aid);
    });
  });

  async function refresh() {
    const aid = sessionStore.currentAppId;
    if (aid) await Promise.all([loadChoices(aid, true), loadSaved(aid), ask()]);
  }
  /** Also what Retry runs: only a forced request gets past the minute in which
   *  the server repeats a failure instead of trying again. */
  const refresher = pageRefresher(refresh);

  // -------------------------------------------------------------------------
  // Results
  // -------------------------------------------------------------------------

  type Tab = 'steps' | 'time' | 'trend';
  let tab = $state<Tab>('steps');
  let layout = $state<FunnelLayout>('taper');
  let basis = $state<'overall' | 'previous'>('overall');

  const result = $derived(view.data);
  /** The funnel the numbers on screen belong to, which the form can be ahead of. */
  const shown = $derived(
    view.answers && definitionKey(view.answers.definition) !== definitionKey(def)
      ? view.answers.definition
      : def,
  );
  /** An answer can also be out of date without the funnel having changed. */
  const behind = $derived(
    !!view.answers && (shown !== def || rangeKey(view.answers.win) !== rangeKey(range)),
  );
  const names = $derived(toRequest(shown).steps.map(stepName));

  /** Five colours, so five values. The table lists every one. */
  const COLORS = ['--chart-1', '--chart-2', '--chart-3', '--chart-4', '--chart-5'];
  const rowLabel = (row: FunnelBreakdownRow) =>
    row.other ? t('funnels.breakdown.other') : (row.value ?? t('funnels.breakdown.noValue'));
  const charted = $derived(
    (result?.breakdown ?? [])
      .map((row, at) => ({ row, at }))
      .filter(({ row }) => !row.other)
      .slice(0, COLORS.length),
  );
  const colorOf = (at: number): string | null => {
    const k = charted.findIndex((c) => c.at === at);
    return k === -1 ? null : `var(${COLORS[k]})`;
  };
  const series = $derived.by((): FunnelSeries[] => {
    if (!result) return [];
    if (charted.length === 0) {
      return [{ name: null, color: 'var(--chart-1)', counts: result.steps.map((s) => s.count) }];
    }
    return charted.map(({ row, at }) => ({
      name: rowLabel(row),
      color: colorOf(at)!,
      counts: row.counts,
    }));
  });

  let people = $state.raw<{ question: FunnelPeopleQuestion; title: string } | null>(null);
  function openPeople(
    step: number,
    outcome: 'converted' | 'dropped',
    row?: FunnelBreakdownRow,
  ) {
    if (!view.answers) return;
    const title =
      outcome === 'converted'
        ? t('funnels.people.converted', { step: names[step] })
        : t('funnels.people.dropped', { from: names[step - 1], to: names[step] });
    people = {
      // The question that was answered, not the form: the count that was
      // clicked came from it.
      question: { ...view.answers, step, outcome, segment: row && { value: row.value } },
      title: row ? `${title} · ${rowLabel(row)}` : title,
    };
  }

  // -------------------------------------------------------------------------
  // Saved funnels
  // -------------------------------------------------------------------------

  // The routes authorize at the app.
  const writeLock = $derived(
    lockedBy('funnel:write', { app: sessionStore.currentAppId, level: 'app' }),
  );

  // Save / edit dialog
  let showDetailsDialog = $state(false);
  let dialogMode = $state<'create' | 'edit'>('create');
  let dialogName = $state('');
  let dialogDesc = $state('');
  let savingDialog = $state(false);

  // Delete confirmation
  let showDeleteConfirm = $state(false);
  let pendingDelete = $state<SavedFunnel | null>(null);
  let deleting = $state(false);

  let funnelSearch = $state('');
  const filteredFunnels = $derived.by(() => {
    const q = funnelSearch.trim().toLowerCase();
    if (!q) return saved;
    return saved.filter((f) => f.name.toLowerCase().includes(q));
  });

  function openSaveDialog() {
    dialogMode = 'create';
    dialogName = '';
    dialogDesc = '';
    showDetailsDialog = true;
  }

  function openUpdateDialog() {
    dialogMode = 'edit';
    dialogName = loaded?.name ?? '';
    dialogDesc = loaded?.description ?? '';
    showDetailsDialog = true;
  }

  function closeDialog() {
    showDetailsDialog = false;
  }

  async function submitDialog() {
    const aid = sessionStore.currentAppId;
    const name = dialogName.trim();
    if (!aid || !name || issue) return;
    savingDialog = true;
    const body = {
      name,
      description: dialogDesc.trim() || undefined,
      ...toRequest(def),
    };
    try {
      if (dialogMode === 'edit' && loadedId) {
        await updateFunnel(aid, loadedId, body);
        toastStore.success(t('funnels.toast.updated'));
      } else {
        const created = await saveFunnel(aid, body);
        loadedId = created.id;
        toastStore.success(t('funnels.toast.saved'));
      }
      showDetailsDialog = false;
      await loadSaved(aid);
    } catch (err) {
      toastStore.error(errorMessage(err));
    } finally {
      savingDialog = false;
    }
  }

  function loadFunnel(f: SavedFunnel) {
    replaceDef(fromStored(f.steps, f.options));
    loadedId = f.id;
  }

  async function duplicateFunnel(f: SavedFunnel) {
    const aid = sessionStore.currentAppId;
    if (!aid) return;
    try {
      await saveFunnel(aid, {
        name: t('funnels.copyOf', { name: f.name }),
        description: f.description ?? undefined,
        ...toRequest(fromStored(f.steps, f.options)),
      });
      await loadSaved(aid);
      toastStore.success(t('funnels.toast.duplicated'));
    } catch (err) {
      toastStore.error(errorMessage(err));
    }
  }

  function openDeleteConfirm(f: SavedFunnel) {
    pendingDelete = f;
    showDeleteConfirm = true;
  }

  function cancelDelete() {
    showDeleteConfirm = false;
    pendingDelete = null;
  }

  async function confirmDelete() {
    const aid = sessionStore.currentAppId;
    const f = pendingDelete;
    if (!aid || !f) return;
    deleting = true;
    try {
      await deleteFunnel(aid, f.id);
      if (loadedId === f.id) loadedId = null;
      await loadSaved(aid);
      toastStore.success(t('funnels.toast.deleted'));
      showDeleteConfirm = false;
      pendingDelete = null;
    } catch (err) {
      toastStore.error(errorMessage(err));
    } finally {
      deleting = false;
    }
  }
</script>

  <PageHeader title={t('funnels.title')} subtitle={t('funnels.subtitle')}>
    {#snippet refresh()}
      <RefreshButton onclick={refresher.run} loading={refresher.busy || view.busy} />
    {/snippet}
  </PageHeader>

  <div class="page">
    <div class="filters">
      <DateRange
        value={range}
        onchange={(v) => {
          range = v;
          rangeStore.set(v);
        }}
      />
    </div>

  {#if catalogView.loading}
    <Skeleton rows={4} />
  {:else if catalogView.error && events.length === 0}
    <ErrorState title={t('funnels.error.events')} error={catalogView} onretry={refresh} />
  {:else if events.length === 0}
    <!-- The catalogue is a fixed 90 days, not the picker's window — so this is
         the one empty state on the page that may say "yet". -->
    <EmptyState
      title={t('funnels.empty.title')}
      description={t('funnels.empty.body')}
      icon="chart-column"
    />
  {:else}
    {#if saved.length > 0}
      <Card title={t('funnels.card.saved')}>
        <div class="saved-search">
          <SearchInput bind:value={funnelSearch} placeholder={t('funnels.search')} width="280px" />
        </div>
        {#if filteredFunnels.length === 0}
          <EmptyState
            size="section"
            title={t('common.empty.match', { things: t('funnels.noun') })}
            description={t('common.empty.matchHint')}
          />
        {:else}
          <ul class="saved-list">
            {#each filteredFunnels as f (f.id)}
              <li class="saved-item" class:active={f.id === loadedId}>
                <button class="load" type="button" onclick={() => loadFunnel(f)} title={t('funnels.loadThis')}>
                  <span class="sf-name truncate">{f.name}</span>
                  <span class="sf-meta">{t('funnels.stepCount', { n: formatNumber(f.steps.length) })}{#if f.created_by_name} · {f.created_by_name}{/if}</span>
                </button>
                <div class="sf-actions">
                  <button
                    type="button"
                    title={t('funnels.duplicate')}
                    aria-label={t('funnels.duplicateNamed', { name: f.name })}
                    use:lockTip={writeLock}
                    onclick={() => duplicateFunnel(f)}
                  >
                    <Icon name={writeLock ? 'lock' : 'copy'} size={14} />
                  </button>
                  <button
                    type="button"
                    title={t('common.delete')}
                    aria-label={t('funnels.deleteNamed', { name: f.name })}
                    use:lockTip={writeLock}
                    onclick={() => openDeleteConfirm(f)}
                  >
                    <Icon name={writeLock ? 'lock' : 'x'} size={14} />
                  </button>
                </div>
              </li>
            {/each}
          </ul>
        {/if}
      </Card>
    {/if}

    <div class="grid">
      <Card title={loaded ? loaded.name : t('funnels.card.builder')}>
        {#key replaced}
          <FunnelEditor
            appId={sessionStore.currentAppId ?? ''}
            {def}
            {events}
            {properties}
            onchange={(next) => (def = next)}
          />
        {/key}
        <div class="save-row">
          {#if loaded}
            <Button
              variant={edited ? 'primary' : 'secondary'}
              size="sm"
              onclick={openUpdateDialog}
              disabled={!!issue}
              lockedReason={writeLock}>{t('funnels.update')}</Button>
            <Button variant="secondary" size="sm" onclick={openSaveDialog} disabled={!!issue} lockedReason={writeLock}>{t('funnels.saveAsNew')}</Button>
            {#if edited}<span class="faint hint">{t('funnels.unsaved')}</span>{/if}
          {:else}
            <Button variant="secondary" size="sm" onclick={openSaveDialog} disabled={!!issue} lockedReason={writeLock}>{t('funnels.save')}</Button>
          {/if}
        </div>
      </Card>

      <Card title={t('funnels.card.results')}>
        {#snippet actions()}
          {#if view.busy && result}
            <span class="updating-tag"><Spinner size={13} /> {t('funnels.updating')}</span>
          {/if}
        {/snippet}
        {#if issue}
          <div class="notice"><InlineNotice tone="info">{t(issue)}</InlineNotice></div>
        {:else if view.error && result}
          <div class="notice">
            <InlineNotice tone="error">
              {t(behind ? 'funnels.error.older' : 'funnels.error.update')} {loadErrorText(view.error)}
              {#snippet action()}
                <Button variant="secondary" size="sm" onclick={refresher.run}>{t('common.retry')}</Button>
              {/snippet}
            </InlineNotice>
          </div>
        {/if}
        {#if result && view.answers}
          <div class="results" class:updating={view.busy || !!issue}>
            {#if result.archived_before}
              <InlineNotice tone="warning">
                {t('funnels.archived', { date: formatDateTime(result.archived_before) })}
              </InlineNotice>
            {/if}
            {#if result.total_entered === 0}
              <EmptyState
                size="section"
                title={t('funnels.empty.nobody')}
                description={t('funnels.empty.nobodyBody', { step: names[0] })}
              />
            {:else}
              <div>
                <StatTiles min={140}>
                  <StatTile label={t('funnels.entered')} value={formatNumber(result.total_entered)} />
                  <StatTile
                    label={t('funnels.converted')}
                    value={formatNumber(result.steps[result.steps.length - 1].count)}
                  />
                  <StatTile
                    label={t('funnels.overallConversion')}
                    value={formatPercent(result.steps[result.steps.length - 1].conv_from_start)}
                  />
                  <StatTile
                    label={t('funnels.medianToConvert')}
                    value={formatSpan(result.time_to_convert?.median_secs)}
                  />
                </StatTiles>
                {#if result.excluded > 0}
                  <p class="faint hint excluded">
                    {t('funnels.excluded', { people: tn('common.plural.user', result.excluded) })}
                  </p>
                {/if}
              </div>
              <div class="views">
                <SegmentedControl
                  size="sm"
                  ariaLabel={t('funnels.view')}
                  value={tab}
                  options={[
                    { value: 'steps', label: t('funnels.view.steps') },
                    { value: 'time', label: t('funnels.view.time') },
                    { value: 'trend', label: t('funnels.view.trend') },
                  ]}
                  onchange={(v) => (tab = v as Tab)}
                />
                {#if tab === 'steps'}
                  <SegmentedControl
                    size="sm"
                    ariaLabel={t('funnels.basis')}
                    value={basis}
                    options={[
                      { value: 'overall', label: t('funnels.basis.overall') },
                      { value: 'previous', label: t('funnels.basis.previous') },
                    ]}
                    onchange={(v) => (basis = v as typeof basis)}
                  />
                  <SegmentedControl
                    size="sm"
                    ariaLabel={t('funnels.layout')}
                    value={layout}
                    options={[
                      { value: 'columns', label: t('funnels.layout.columns') },
                      { value: 'rows', label: t('funnels.layout.rows') },
                      { value: 'taper', label: t('funnels.layout.taper') },
                    ]}
                    onchange={(v) => (layout = v as FunnelLayout)}
                  />
                {/if}
              </div>
              {#if tab === 'steps'}
                <!-- The funnels carry their names; bars only their colour. -->
                {#if series.length > 1 && layout !== 'taper'}
                  <ul class="legend">
                    {#each series as s, k (k)}
                      <li><span class="swatch" style:--c={s.color}></span>{s.name}</li>
                    {/each}
                  </ul>
                {/if}
                <FunnelChart {result} {names} {series} {layout} {basis} onpeople={openPeople} />
                {#if result.breakdown && result.breakdown.length > charted.length}
                  <p class="faint hint">{t('funnels.breakdown.charted', { n: charted.length })}</p>
                {/if}
                <FunnelTable {result} {names} {colorOf} labelOf={rowLabel} onpeople={openPeople} />
              {:else if tab === 'time'}
                <FunnelTimes {result} {names} />
              {:else}
                <FunnelTrend {result} />
              {/if}
            {/if}
          </div>
        {:else if view.error}
          <ErrorState title={t('funnels.error.compute')} error={view.error} onretry={refresher.run} size="section" />
        {:else if !issue}
          <Skeleton rows={6} />
        {/if}
      </Card>
    </div>
  {/if}
  </div>

  {#if people && sessionStore.currentAppId}
    <FunnelPeopleModal
      appId={sessionStore.currentAppId}
      question={people.question}
      title={people.title}
      onclose={() => (people = null)}
    />
  {/if}

  <Modal
    bind:open={showDetailsDialog}
    title={dialogMode === 'edit' ? t('funnels.dialog.editTitle') : t('funnels.dialog.saveTitle')}
    onclose={closeDialog}
  >
    <div class="dialog-form">
      <Input label={t('common.name')} bind:value={dialogName} placeholder={t('funnels.placeholder.name')} required />
      <Textarea
        id="funnel-desc"
        label={t('funnels.description')}
        labelNote={t('funnels.optional')}
        bind:value={dialogDesc}
        placeholder={t('funnels.placeholder.description')}
      />
    </div>
    {#snippet footer()}
      <Button variant="secondary" onclick={closeDialog} disabled={savingDialog}>{t('common.cancel')}</Button>
      <Button
        variant="primary"
        onclick={submitDialog}
        disabled={!dialogName.trim() || !!issue}
        loading={savingDialog}
      >
        {dialogMode === 'edit' ? t('funnels.dialog.saveChanges') : t('funnels.save')}
      </Button>
    {/snippet}
  </Modal>

  <ConfirmDialog
    bind:open={showDeleteConfirm}
    title={t('funnels.deleteTitle')}
    message={pendingDelete ? t('funnels.deleteMessage', { name: pendingDelete.name }) : ''}
    confirmLabel={t('common.delete')}
    danger
    loading={deleting}
    onconfirm={confirmDelete}
    oncancel={cancelDelete}
  />

<style>
  .page {
    display: flex;
    flex-direction: column;
    gap: var(--page-gap);
  }
  .filters {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .grid {
    display: grid;
    grid-template-columns: minmax(300px, 360px) minmax(0, 1fr);
    gap: var(--page-gap) 28px;
    align-items: start;
  }

  .save-row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    margin-top: 14px;
    padding-top: 14px;
    border-top: 1px solid var(--border);
  }
  .hint {
    margin: 0;
    font-size: var(--text-xs);
  }

  .notice {
    margin-bottom: 14px;
  }
  .results {
    display: flex;
    flex-direction: column;
    gap: 20px;
    transition: opacity 0.12s ease;
  }
  .results.updating {
    opacity: 0.6;
  }
  .excluded {
    margin-top: 8px;
  }
  .views {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
  }
  .legend {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-wrap: wrap;
    gap: 6px 16px;
    font-size: var(--text-xs);
    color: var(--text-muted);
  }
  .legend li {
    display: flex;
    align-items: center;
    gap: 6px;
    overflow-wrap: anywhere;
  }
  .swatch {
    width: 10px;
    height: 10px;
    border-radius: 2px;
    background: var(--c);
    flex-shrink: 0;
  }
  .updating-tag {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: var(--text-xs);
    color: var(--text-muted);
  }

  @media (max-width: 900px) {
    .grid {
      grid-template-columns: minmax(0, 1fr);
    }
  }

  .saved-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  .saved-item {
    display: flex;
    align-items: center;
    gap: 4px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--surface-2);
  }
  .saved-item.active {
    border-color: var(--primary-border);
  }
  .saved-item .load {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 2px;
    padding: 7px 10px;
    background: none;
    border: none;
    cursor: pointer;
    text-align: start;
  }
  .sf-name {
    font-size: var(--text-sm);
    color: var(--text);
    font-weight: var(--weight-medium);
    max-width: 220px;
  }
  .sf-meta {
    font-size: var(--text-xs);
    color: var(--text-faint);
  }
  .sf-actions {
    display: flex;
    gap: 2px;
    padding-inline-end: 6px;
  }
  .sf-actions button {
    background: none;
    border: none;
    color: var(--text-faint);
    padding: 4px;
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .sf-actions button:hover {
    color: var(--text);
    background: var(--surface-3);
  }

  .saved-search {
    margin-bottom: 12px;
  }

  .dialog-form {
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
</style>
