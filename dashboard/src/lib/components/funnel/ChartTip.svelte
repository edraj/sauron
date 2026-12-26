<!--
  The box beside a hovered or focused mark. Placed inside a `position: relative`
  parent at `x`/`y` pixels from its top left, above the point, and kept off both
  edges by the clamp.
-->
<script lang="ts">
  import type { Snippet } from 'svelte';

  interface Props {
    x: number;
    y: number;
    children: Snippet;
  }

  let { x, y, children }: Props = $props();
</script>

<!-- A picture of what the mark's own accessible name already says. -->
<div class="tip" aria-hidden="true" style="left: clamp(100px, {x}px, calc(100% - 100px)); top: {y}px">
  {@render children()}
</div>

<style>
  .tip {
    position: absolute;
    z-index: 5;
    transform: translate(-50%, calc(-100% - 8px));
    max-width: 200px;
    width: max-content;
    padding: 6px 9px;
    pointer-events: none;
    background: var(--surface-2);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
    font-size: var(--text-xs);
    color: var(--text-muted);
    overflow-wrap: anywhere;
  }
  .tip :global(b) {
    display: block;
    font-weight: var(--weight-medium);
    color: var(--text);
  }
</style>
