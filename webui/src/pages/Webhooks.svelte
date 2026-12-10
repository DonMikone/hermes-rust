<script lang="ts">
  import { onMount } from "svelte";
  import Modal from "../components/Modal.svelte";
  import { api } from "../lib/api/client";
  import type { WebhookCreate, WebhookSignature, WebhooksResponse } from "../lib/api/types";
  import { t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  const SIGNATURES: WebhookSignature[] = ["generic", "github", "gitlab", "linear"];

  let data = $state<WebhooksResponse | null>(null);
  let createOpen = $state(false);
  let draft = $state(blank());
  let secret = $state({ secret: "", url: "" });
  let secretOpen = $state(false);

  function blank() {
    return { name: "", description: "", events: "", prompt: "", skills: "", deliver: "log", deliver_chat_id: "", signature: "generic" as WebhookSignature };
  }

  async function load() {
    data = await api.getWebhooks().catch(fail) ?? null;
  }

  async function enable() {
    const res = await api.enableWebhooks().catch(fail);
    if (!res) return;
    if (res.restart_error) toast(res.restart_error, "error");
    else if (res.needs_restart && !res.restart_started) toast($t("webhooks.restartNeeded"));
    load();
  }

  async function create(e: SubmitEvent) {
    e.preventDefault();
    const list = (s: string) => s.split(",").map((x) => x.trim()).filter(Boolean);
    const body: WebhookCreate = {
      name: draft.name.trim(),
      description: draft.description.trim() || undefined,
      events: list(draft.events),
      prompt: draft.prompt,
      skills: list(draft.skills),
      deliver: draft.deliver.trim() || undefined,
      deliver_chat_id: draft.deliver_chat_id.trim() || undefined,
      signature: draft.signature,
    };
    const res = await api.createWebhook(body).catch(fail);
    if (!res) return;
    createOpen = false;
    draft = blank();
    secret = { secret: res.secret, url: res.url };
    secretOpen = true;
    load();
  }

  async function toggle(name: string, enabled: boolean) {
    if (await api.setWebhookEnabled(name, enabled).catch(fail)) load();
  }

  async function remove(name: string) {
    if (!confirm($t("webhooks.confirmDelete", { name }))) return;
    if (await api.deleteWebhook(name).catch(fail)) load();
  }

  onMount(load);
</script>

<header class="row spread">
  <h1>{$t("nav.webhooks")}</h1>
  {#if data?.enabled}
    <button class="primary" onclick={() => (createOpen = true)}>{$t("webhooks.new")}</button>
  {/if}
</header>

{#if data && !data.enabled}
  <section class="card">
    <p>{$t("webhooks.disabled")}</p>
    <button class="primary" onclick={enable}>{$t("webhooks.enable")}</button>
  </section>
{:else if data}
  <p class="muted">{$t("webhooks.baseUrl")}: <code>{data.base_url}</code></p>
  <table class="data">
    <thead>
      <tr>
        <th>{$t("webhooks.name")}</th>
        <th>{$t("webhooks.events")}</th>
        <th>{$t("webhooks.deliver")}</th>
        <th>{$t("webhooks.signature")}</th>
        <th>{$t("common.enabled")}</th>
        <th></th>
      </tr>
    </thead>
    <tbody>
      {#each data.subscriptions as hook (hook.name)}
        <tr>
          <td>
            <strong>{hook.name}</strong>
            <div class="muted">{hook.description}</div>
            <code class="url">{hook.url}</code>
          </td>
          <td>{hook.events.join(", ") || "*"}</td>
          <td>{hook.deliver}{hook.deliver_only ? ` (${$t("webhooks.deliverOnly")})` : ""}</td>
          <td>{hook.signature ?? "generic"}</td>
          <td>
            <input
              type="checkbox"
              checked={hook.enabled}
              onchange={(e) => toggle(hook.name, e.currentTarget.checked)}
              aria-label={$t("skills.enable", { name: hook.name })}
            />
          </td>
          <td class="num"><button class="danger" onclick={() => remove(hook.name)}>{$t("common.delete")}</button></td>
        </tr>
      {:else}
        <tr><td colspan="6" class="muted">{$t("common.none")}</td></tr>
      {/each}
    </tbody>
  </table>
{/if}

<Modal bind:open={createOpen} title={$t("webhooks.new")}>
  <form id="webhook-form" class="stack" onsubmit={create}>
    <label>{$t("webhooks.name")}<input required pattern="[A-Za-z0-9_-]+" bind:value={draft.name} /></label>
    <label>{$t("profiles.description")}<input bind:value={draft.description} /></label>
    <label>{$t("webhooks.events")}<input placeholder="push, pull_request" bind:value={draft.events} /></label>
    <label>
      {$t("cron.prompt")}
      <textarea rows="4" bind:value={draft.prompt} placeholder={"New event: {payload}"}></textarea>
    </label>
    <label>{$t("cron.skills")}<input bind:value={draft.skills} /></label>
    <div class="row">
      <label class="grow">{$t("webhooks.deliver")}<input bind:value={draft.deliver} /></label>
      <label class="grow">{$t("webhooks.chatId")}<input bind:value={draft.deliver_chat_id} /></label>
    </div>
    <label>
      {$t("webhooks.signature")}
      <select bind:value={draft.signature}>
        {#each SIGNATURES as s (s)}<option value={s}>{s}</option>{/each}
      </select>
    </label>
  </form>
  {#snippet actions()}
    <button onclick={() => (createOpen = false)}>{$t("common.cancel")}</button>
    <button class="primary" form="webhook-form">{$t("common.create")}</button>
  {/snippet}
</Modal>

<Modal bind:open={secretOpen} title={$t("webhooks.secretTitle")}>
  <p>{$t("webhooks.secretOnce")}</p>
  <label>URL<input class="mono" readonly value={secret.url} /></label>
  <label>{$t("webhooks.secret")}<input class="mono" readonly value={secret.secret} /></label>
  {#snippet actions()}
    <button class="primary" onclick={() => (secretOpen = false)}>{$t("common.done")}</button>
  {/snippet}
</Modal>

<style>
  .url { font-size: 0.8em; overflow-wrap: anywhere; }
</style>
