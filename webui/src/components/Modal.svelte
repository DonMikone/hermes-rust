<script lang="ts">
  import type { Snippet } from "svelte";

  // Native <dialog>: focus trap, Esc to close and inert background come from the platform.
  let {
    open = $bindable(false),
    title,
    children,
    actions,
  }: { open?: boolean; title: string; children: Snippet; actions?: Snippet } = $props();
  const id = $props.id();
  let dialog: HTMLDialogElement;

  $effect(() => {
    if (open && !dialog.open) dialog.showModal();
    else if (!open && dialog.open) dialog.close();
  });
</script>

<dialog bind:this={dialog} aria-labelledby="{id}-title" onclose={() => (open = false)}>
  <h2 id="{id}-title">{title}</h2>
  {@render children()}
  {#if actions}
    <div class="actions">{@render actions()}</div>
  {/if}
</dialog>
