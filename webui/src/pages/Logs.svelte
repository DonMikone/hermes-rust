<script lang="ts">
  import { untrack } from "svelte";
  import { api } from "../lib/api/client";
  import { classifyLogLine } from "../lib/format";
  import { t } from "../lib/i18n";
  import { fail } from "../lib/stores";

  // hermes_cli/logs.py:35 LOG_FILES (desktop/gui logs belong to out-of-scope surfaces).
  const FILES = ["agent", "errors", "gateway"];
  const LEVELS = ["ALL", "DEBUG", "INFO", "WARNING", "ERROR"];

  let file = $state("agent");
  let level = $state("ALL");
  let lines = $state(200);
  let search = $state("");
  let auto = $state(false);
  let output = $state<string[]>([]);

  async function load() {
    output = (await api.getLogs({ file, lines, level, search: search.trim() || undefined }).catch(fail))?.lines ?? [];
  }

  $effect(() => {
    if (!auto) return;
    const id = setInterval(load, 5000);
    return () => clearInterval(id);
  });

  $effect(() => {
    // Re-read when the file or level changes (and on mount); other inputs apply on submit.
    void file;
    void level;
    untrack(load);
  });
</script>

<h1>{$t("nav.logs")}</h1>
<form class="row card" onsubmit={(e) => (e.preventDefault(), load())}>
  <label>
    {$t("logs.file")}
    <select bind:value={file}>
      {#each FILES as f (f)}<option value={f}>{f}.log</option>{/each}
    </select>
  </label>
  <label>
    {$t("logs.level")}
    <select bind:value={level}>
      {#each LEVELS as l (l)}<option value={l}>{l}</option>{/each}
    </select>
  </label>
  <label>
    {$t("logs.lines")}
    <input type="number" min="10" max="500" step="10" bind:value={lines} />
  </label>
  <label class="grow">{$t("common.search")}<input type="search" bind:value={search} /></label>
  <label class="inline"><input type="checkbox" bind:checked={auto} />{$t("logs.auto")}</label>
  <button class="primary">{$t("logs.refresh")}</button>
</form>

<div class="log card mono" role="log" aria-label={$t("nav.logs")}>
  {#each output as line, i (i)}
    <div class="log-{classifyLogLine(line)}">{line}</div>
  {:else}
    <p class="muted">{$t("logs.empty")}</p>
  {/each}
</div>

<style>
  .log { white-space: pre-wrap; word-break: break-all; max-height: 70vh; overflow: auto; }
</style>
