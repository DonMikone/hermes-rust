<script lang="ts">
  // Messaging platforms in scope for hermes-rs: Telegram, Discord, Webhook (docs/PARITY.md).
  import { onMount } from "svelte";
  import { api } from "../lib/api/client";
  import type { MessagingPlatform, MessagingPlatformUpdate } from "../lib/api/types";
  import { t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  const IN_SCOPE = new Set(["telegram", "discord", "webhook"]);

  let platforms = $state<MessagingPlatform[]>([]);
  let startCommand = $state("");
  let drafts = $state<Record<string, Record<string, string>>>({});

  async function load() {
    const res = await api.getMessagingPlatforms().catch(fail);
    platforms = (res?.platforms ?? []).filter((p) => IN_SCOPE.has(p.id));
    startCommand = res?.gateway_start_command ?? "";
    drafts = Object.fromEntries(platforms.map((p) => [p.id, {}]));
  }

  async function update(p: MessagingPlatform, body: MessagingPlatformUpdate) {
    if (await api.updateMessagingPlatform(p.id, body).catch(fail)) {
      toast($t("common.saved"));
      load();
    }
  }

  function saveEnv(e: SubmitEvent, p: MessagingPlatform) {
    e.preventDefault();
    const env = Object.fromEntries(Object.entries(drafts[p.id]).filter(([, v]) => v.trim()));
    if (Object.keys(env).length) update(p, { env });
  }

  async function test(p: MessagingPlatform) {
    const res = await api.testMessagingPlatform(p.id).catch(fail);
    if (res) toast(res.message || res.state, res.ok ? "info" : "error");
  }

  async function restart() {
    const res = await api.gatewayAction("restart").catch(fail);
    if (res) toast(res.ok ? $t("system.restarting") : res.error || res.message || "", res.ok ? "info" : "error");
  }

  onMount(load);
</script>

<header class="row spread">
  <h1>{$t("nav.channels")}</h1>
  <button onclick={restart}>{$t("system.restartGateway")}</button>
</header>
{#if startCommand}<p class="muted">{$t("channels.startHint")} <code>{startCommand}</code></p>{/if}

{#each platforms as p (p.id)}
  <section class="card stack">
    <div class="row spread">
      <h2>{p.name}</h2>
      <div class="row">
        <span class="badge" class:ok={p.state === "connected" || p.state === "running"} class:err={!!p.error_code}>
          {p.state}
        </span>
        <label class="inline">
          <input type="checkbox" checked={p.enabled} onchange={(e) => update(p, { enabled: e.currentTarget.checked })} />
          {$t("common.enabled")}
        </label>
        <button onclick={() => test(p)} disabled={!p.configured}>{$t("channels.test")}</button>
      </div>
    </div>
    <p class="muted">
      {p.description}
      {#if p.docs_url}<a href={p.docs_url} target="_blank" rel="noreferrer noopener">{$t("channels.docs")}</a>{/if}
    </p>
    {#if p.error_message}<p class="error-text">{p.error_message}</p>{/if}
    {#if p.home_channel}
      <p class="muted">{$t("channels.home")}: {p.home_channel.name} <code>{p.home_channel.chat_id}</code></p>
    {/if}
    {#if p.ingress_url}<p class="muted">URL: <code>{p.ingress_url}</code></p>{/if}
    <form class="stack" onsubmit={(e) => saveEnv(e, p)}>
      {#each p.env_vars as v (v.key)}
        <div class="row">
          <label class="grow">
            <span><code>{v.key}</code>{v.required ? " *" : ""} <span class="muted">{v.prompt || v.description}</span></span>
            <input
              class="mono"
              type={v.is_password ? "password" : "text"}
              autocomplete="off"
              placeholder={v.redacted_value ?? v.value ?? ""}
              bind:value={drafts[p.id][v.key]}
            />
            {#if v.help}<span class="hint">{v.help}</span>{/if}
          </label>
          {#if v.is_set}
            <button type="button" class="danger" onclick={() => update(p, { clear_env: [v.key] })}>{$t("common.clear")}</button>
          {/if}
        </div>
      {/each}
      <div><button class="primary">{$t("common.save")}</button></div>
    </form>
  </section>
{:else}
  <p class="muted">{$t("common.none")}</p>
{/each}

<style>
  .ok { color: var(--ok); border-color: var(--ok); }
  .err { color: var(--danger); border-color: var(--danger); }
</style>
