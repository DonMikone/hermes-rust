<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import Modal from "../components/Modal.svelte";
  import { api } from "../lib/api/client";
  import type { McpHttpAuth, McpServer, McpServerCreate, McpTestResult } from "../lib/api/types";
  import { webUrl } from "../lib/format";
  import { t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  let servers = $state<McpServer[]>([]);
  let tests = $state<Record<string, McpTestResult>>({});
  let addOpen = $state(false);
  let draft = $state(blank());
  let poll: ReturnType<typeof setInterval> | undefined;

  function blank() {
    return { name: "", transport: "http" as "http" | "stdio", url: "", auth: "none" as McpHttpAuth, bearer: "", command: "", args: "", env: "" };
  }

  async function load() {
    servers = (await api.getMcpServers().catch(fail))?.servers ?? [];
  }

  async function add(e: SubmitEvent) {
    e.preventDefault();
    const body: McpServerCreate =
      draft.transport === "http"
        ? { name: draft.name.trim(), url: draft.url.trim(), auth: draft.auth, bearer_token: draft.auth === "header" ? draft.bearer : undefined }
        : {
            name: draft.name.trim(),
            command: draft.command.trim(),
            args: draft.args.split("\n").map((a) => a.trim()).filter(Boolean),
            env: Object.fromEntries(
              draft.env
                .split("\n")
                .map((l) => l.split("="))
                .filter(([k]) => k.trim())
                .map(([k, ...v]) => [k.trim(), v.join("=")]),
            ),
          };
    if (!(await api.addMcpServer(body).catch(fail))) return;
    addOpen = false;
    draft = blank();
    load();
  }

  async function test(name: string) {
    const res = await api.testMcpServer(name).catch(fail);
    if (res) tests[name] = res;
  }

  async function toggle(name: string, enabled: boolean) {
    if (await api.setMcpServerEnabled(name, enabled).catch(fail)) load();
  }

  async function remove(name: string) {
    if (!confirm($t("mcp.confirmRemove", { name }))) return;
    if (await api.removeMcpServer(name).catch(fail)) load();
  }

  /** OAuth: open the provider's page, poll the flow until approved or failed. */
  async function authorize(name: string) {
    const flow = await api.authMcpServer(name).catch(fail);
    if (!flow) return;
    let opened = false;
    clearInterval(poll);
    poll = setInterval(async () => {
      const state = await api.getMcpOAuthFlow(flow.flow_id).catch(() => null);
      if (!state) return;
      if (state.authorization_url && !opened) {
        opened = true;
        const url = webUrl(state.authorization_url);
        if (url) window.open(url, "_blank", "noopener");
        else toast("OAuth error: authorization URL is not http(s)", "error");
      }
      if (state.status === "approved" || state.status === "error") {
        clearInterval(poll);
        toast(state.status === "approved" ? $t("mcp.authorized") : state.error || "OAuth error", state.status === "approved" ? "info" : "error");
        load();
      }
    }, 1500);
  }

  onMount(load);
  onDestroy(() => clearInterval(poll));
</script>

<header class="row spread">
  <h1>{$t("nav.mcp")}</h1>
  <button class="primary" onclick={() => (addOpen = true)}>{$t("mcp.add")}</button>
</header>

<table class="data">
  <thead>
    <tr><th>{$t("webhooks.name")}</th><th>{$t("mcp.transport")}</th><th>{$t("mcp.tools")}</th><th>{$t("common.enabled")}</th><th></th></tr>
  </thead>
  <tbody>
    {#each servers as s (s.name)}
      <tr>
        <td>
          <strong>{s.name}</strong>
          <div class="muted mono">{s.url ?? [s.command, ...s.args].join(" ")}</div>
          {#if tests[s.name]}
            {#if tests[s.name].ok}
              <div class="ok">{$t("mcp.testOk", { count: tests[s.name].tools.length })}</div>
            {:else}
              <div class="error-text">{tests[s.name].error}</div>
            {/if}
          {/if}
        </td>
        <td>{s.transport}{s.auth ? ` · ${s.auth}` : ""}</td>
        <td class="muted">{(tests[s.name]?.tools.map((x) => x.name) ?? s.tools ?? []).join(", ")}</td>
        <td>
          <input type="checkbox" checked={s.enabled} onchange={(e) => toggle(s.name, e.currentTarget.checked)} aria-label={$t("skills.enable", { name: s.name })} />
        </td>
        <td class="row">
          <button onclick={() => test(s.name)}>{$t("channels.test")}</button>
          {#if s.auth === "oauth"}<button onclick={() => authorize(s.name)}>{$t("mcp.authorize")}</button>{/if}
          <button class="danger" onclick={() => remove(s.name)}>{$t("common.delete")}</button>
        </td>
      </tr>
    {:else}
      <tr><td colspan="5" class="muted">{$t("common.none")}</td></tr>
    {/each}
  </tbody>
</table>

<Modal bind:open={addOpen} title={$t("mcp.add")}>
  <form id="mcp-form" class="stack" onsubmit={add}>
    <label>{$t("webhooks.name")}<input required pattern="[A-Za-z0-9_.-]+" bind:value={draft.name} /></label>
    <fieldset class="row">
      <legend>{$t("mcp.transport")}</legend>
      <label class="inline"><input type="radio" value="http" bind:group={draft.transport} />HTTP</label>
      <label class="inline"><input type="radio" value="stdio" bind:group={draft.transport} />stdio</label>
    </fieldset>
    {#if draft.transport === "http"}
      <label>URL<input type="url" required bind:value={draft.url} /></label>
      <label>
        {$t("mcp.auth")}
        <select bind:value={draft.auth}>
          <option value="none">none</option>
          <option value="header">Bearer header</option>
          <option value="oauth">OAuth</option>
        </select>
      </label>
      {#if draft.auth === "header"}
        <label>Bearer token<input type="password" autocomplete="off" required bind:value={draft.bearer} /></label>
      {/if}
    {:else}
      <label>{$t("mcp.command")}<input class="mono" required bind:value={draft.command} /></label>
      <label>{$t("mcp.args")}<textarea class="mono" rows="3" bind:value={draft.args}></textarea></label>
      <label>{$t("mcp.env")}<textarea class="mono" rows="3" placeholder="KEY=value" bind:value={draft.env}></textarea></label>
    {/if}
  </form>
  {#snippet actions()}
    <button onclick={() => (addOpen = false)}>{$t("common.cancel")}</button>
    <button class="primary" form="mcp-form">{$t("common.add")}</button>
  {/snippet}
</Modal>

<style>
  .ok { color: var(--ok); }
</style>
