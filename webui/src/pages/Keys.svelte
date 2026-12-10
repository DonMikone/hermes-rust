<script lang="ts">
  // `.env` keys (GET/PUT/DELETE /api/env, POST /api/env/reveal). Provider OAuth logins are out of scope.
  import { onMount } from "svelte";
  import { api } from "../lib/api/client";
  import type { EnvVarInfo } from "../lib/api/types";
  import { t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  let vars = $state<Record<string, EnvVarInfo>>({});
  let filter = $state("");
  let showAdvanced = $state(false);
  let drafts = $state<Record<string, string>>({});
  let revealed = $state<Record<string, string>>({});
  let custom = $state({ key: "", value: "" });

  const grouped = $derived(
    Object.groupBy(
      Object.entries(vars).filter(
        ([key, info]) =>
          (showAdvanced || !info.advanced || info.is_set) &&
          `${key} ${info.description}`.toLowerCase().includes(filter.toLowerCase()),
      ),
      ([, info]) => info.category || "other",
    ),
  );

  async function load() {
    vars = (await api.getEnvVars().catch(fail)) ?? {};
  }

  async function save(key: string, value: string) {
    if (!value) return;
    if (await api.setEnvVar(key, value).catch(fail)) {
      delete drafts[key];
      delete revealed[key];
      toast($t("keys.savedKey", { key }));
      load();
    }
  }

  async function clear(key: string) {
    if (!confirm($t("keys.confirmClear", { key }))) return;
    if (await api.deleteEnvVar(key).catch(fail)) load();
  }

  async function reveal(key: string) {
    if (key in revealed) return void delete revealed[key];
    const res = await api.revealEnvVar(key).catch(fail);
    if (res) revealed[key] = res.value;
  }

  async function addCustom(e: SubmitEvent) {
    e.preventDefault();
    await save(custom.key.trim().toUpperCase(), custom.value);
    custom = { key: "", value: "" };
  }

  onMount(load);
</script>

<header class="row spread">
  <h1>{$t("nav.keys")}</h1>
  <div class="row">
    <input type="search" placeholder={$t("common.filter")} aria-label={$t("common.filter")} bind:value={filter} />
    <label class="inline"><input type="checkbox" bind:checked={showAdvanced} />{$t("keys.advanced")}</label>
  </div>
</header>

{#each Object.entries(grouped) as [category, entries] (category)}
  <section class="card">
    <h2>{category}</h2>
    <table class="data">
      <tbody>
        {#each entries ?? [] as [key, info] (key)}
          <tr>
            <td class="key">
              <code>{key}</code>
              {#if info.is_set}<span class="badge ok">{$t("keys.set")}</span>{/if}
              <div class="muted">
                {info.description}
                {#if info.url}<a href={info.url} target="_blank" rel="noreferrer noopener">{$t("keys.getKey")}</a>{/if}
              </div>
            </td>
            <td>
              <form class="row" onsubmit={(e) => (e.preventDefault(), save(key, drafts[key] ?? ""))}>
                <label class="grow">
                  <span class="visually-hidden">{key}</span>
                  {#if key in revealed}
                    <input class="mono" readonly value={revealed[key]} />
                  {:else}
                    <input
                      class="mono"
                      type={info.is_password ? "password" : "text"}
                      autocomplete="off"
                      placeholder={info.redacted_value ?? ""}
                      bind:value={drafts[key]}
                    />
                  {/if}
                </label>
                <button class="primary" disabled={!drafts[key]}>{$t("common.save")}</button>
                {#if info.is_set}
                  <button type="button" onclick={() => reveal(key)}>{key in revealed ? $t("keys.hide") : $t("keys.reveal")}</button>
                  <button type="button" class="danger" onclick={() => clear(key)}>{$t("common.clear")}</button>
                {/if}
              </form>
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
  </section>
{/each}

<section class="card">
  <h2>{$t("keys.custom")}</h2>
  <form class="row" onsubmit={addCustom}>
    <label>{$t("keys.name")}<input class="mono" required pattern="[A-Za-z_][A-Za-z0-9_]*" bind:value={custom.key} /></label>
    <label class="grow">{$t("keys.value")}<input class="mono" type="password" autocomplete="off" required bind:value={custom.value} /></label>
    <button class="primary">{$t("common.add")}</button>
  </form>
</section>

<style>
  td.key { width: 40%; }
</style>
