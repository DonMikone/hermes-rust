<script lang="ts">
  import { onMount } from "svelte";
  import { api } from "../lib/api/client";
  import type { ConfigSchema } from "../lib/api/types";
  import { fieldText, getPath, parseFieldValue, setPath } from "../lib/config";
  import { t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  let mode = $state<"form" | "raw">("form");
  let schema = $state<ConfigSchema | null>(null);
  let config = $state.raw<Record<string, unknown>>({});
  let defaults = $state.raw<Record<string, unknown>>({});
  let edits = $state<Record<string, string | boolean>>({});
  let filter = $state("");
  let category = $state("");
  let raw = $state("");
  let rawPath = $state("");
  let busy = $state(false);

  const categories = $derived.by(() => {
    if (!schema) return [];
    const present = new Set(Object.values(schema.fields).map((f) => f.category));
    return [...schema.category_order.filter((c) => present.has(c)), ...[...present].filter((c) => !schema!.category_order.includes(c))];
  });
  const fields = $derived.by(() => {
    if (!schema) return [];
    const needle = filter.toLowerCase();
    return Object.entries(schema.fields).filter(([key, f]) =>
      needle ? `${key} ${f.description}`.toLowerCase().includes(needle) : f.category === (category || categories[0]),
    );
  });
  const dirty = $derived(Object.keys(edits).length > 0);

  async function load() {
    try {
      [schema, config, defaults] = await Promise.all([api.getSchema(), api.getConfig(), api.getDefaults()]);
      const r = await api.getConfigRaw();
      raw = r.yaml;
      rawPath = r.path ?? "";
      edits = {};
    } catch (err) {
      fail(err);
    }
  }

  function value(key: string): string | boolean {
    if (key in edits) return edits[key];
    const v = getPath(config, key);
    return schema?.fields[key]?.type === "boolean" ? v === true : fieldText(v);
  }

  async function saveForm() {
    if (!schema) return;
    let next = config;
    for (const [key, text] of Object.entries(edits)) next = setPath(next, key, parseFieldValue(schema.fields[key], text));
    busy = true;
    const ok = await api.saveConfig(next).catch(fail);
    busy = false;
    if (ok) {
      toast($t("common.saved"));
      load();
    }
  }

  function resetSection() {
    if (!schema || !confirm($t("config.confirmReset"))) return;
    for (const [key] of fields) edits[key] = schema.fields[key].type === "boolean" ? getPath(defaults, key) === true : fieldText(getPath(defaults, key));
  }

  async function saveRaw() {
    busy = true;
    const ok = await api.saveConfigRaw(raw).catch(fail);
    busy = false;
    if (ok) {
      toast($t("common.saved"));
      load();
    }
  }

  onMount(load);
</script>

<header class="row spread">
  <h1>{$t("nav.config")}</h1>
  <div class="row" role="tablist">
    <button role="tab" aria-selected={mode === "form"} class:primary={mode === "form"} onclick={() => (mode = "form")}>
      {$t("config.form")}
    </button>
    <button role="tab" aria-selected={mode === "raw"} class:primary={mode === "raw"} onclick={() => (mode = "raw")}>
      {$t("config.raw")}
    </button>
  </div>
</header>

{#if mode === "raw"}
  <section class="stack">
    {#if rawPath}<p class="muted mono">{rawPath}</p>{/if}
    <label>
      <span class="visually-hidden">config.yaml</span>
      <textarea class="mono" rows="32" spellcheck="false" bind:value={raw}></textarea>
    </label>
    <div class="row">
      <button class="primary" disabled={busy} onclick={saveRaw}>{$t("common.save")}</button>
      <button onclick={load}>{$t("common.revert")}</button>
    </div>
  </section>
{:else if schema}
  <div class="config">
    <nav aria-label={$t("config.categories")}>
      <input type="search" placeholder={$t("common.filter")} bind:value={filter} aria-label={$t("common.filter")} />
      <ul>
        {#each categories as c (c)}
          <li>
            <button class="link" aria-current={!filter && (category || categories[0]) === c ? "true" : undefined} onclick={() => ((category = c), (filter = ""))}>
              {c}
            </button>
          </li>
        {/each}
      </ul>
    </nav>
    <section class="stack">
      {#each fields as [key, field] (key)}
        <div class="field">
          {#if field.type === "boolean"}
            <label class="inline">
              <input type="checkbox" checked={value(key) === true} onchange={(e) => (edits[key] = e.currentTarget.checked)} />
              <span><code>{key}</code> <span class="muted">{field.description}</span></span>
            </label>
          {:else}
            <label>
              <span><code>{key}</code> <span class="muted">{field.description}</span></span>
              {#if field.type === "select" && field.options}
                <select value={value(key)} onchange={(e) => (edits[key] = e.currentTarget.value)}>
                  {#each field.options as option (option)}<option value={option}>{option}</option>{/each}
                </select>
              {:else if field.type === "list" || field.type === "text"}
                <textarea rows="3" class="mono" value={String(value(key))} oninput={(e) => (edits[key] = e.currentTarget.value)}></textarea>
              {:else}
                <input
                  type={field.type === "number" ? "number" : "text"}
                  step="any"
                  value={String(value(key))}
                  oninput={(e) => (edits[key] = e.currentTarget.value)}
                />
              {/if}
            </label>
          {/if}
        </div>
      {:else}
        <p class="muted">{$t("common.none")}</p>
      {/each}
      <div class="row sticky">
        <button class="primary" disabled={!dirty || busy} onclick={saveForm}>{$t("common.save")}</button>
        <button disabled={!dirty} onclick={() => (edits = {})}>{$t("common.revert")}</button>
        <button onclick={resetSection}>{$t("config.resetSection")}</button>
      </div>
    </section>
  </div>
{/if}

<style>
  .config { display: grid; grid-template-columns: 13rem 1fr; gap: 1rem; }
  .config nav ul { list-style: none; padding: 0; margin: 0.5rem 0 0; }
  .config nav button[aria-current="true"] { font-weight: 700; }
  .field { border-bottom: 1px solid var(--border); padding-bottom: 0.5rem; }
  .sticky { position: sticky; bottom: 0; background: var(--bg); padding: 0.5rem 0; }
</style>
