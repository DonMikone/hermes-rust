<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import Modal from "../components/Modal.svelte";
  import { api } from "../lib/api/client";
  import type { ActionStatusResponse, HooksResponse, MemoryStatus, SystemStats } from "../lib/api/types";
  import { formatBytes, formatDateTime, formatDuration } from "../lib/format";
  import { lang, t } from "../lib/i18n";
  import { fail, status, toast } from "../lib/stores";

  let stats = $state<SystemStats | null>(null);
  let memory = $state<MemoryStatus | null>(null);
  let hooks = $state<HooksResponse | null>(null);
  let doctor = $state<ActionStatusResponse | null>(null);
  let resetTarget = $state<"all" | "memory" | "user">("memory");
  let hookOpen = $state(false);
  let hook = $state({ event: "", command: "", matcher: "", timeout: 60, approve: true });
  let poll: ReturnType<typeof setInterval> | undefined;

  async function load() {
    const [s, m, h, st] = await Promise.all([
      api.getSystemStats().catch(() => null),
      api.getMemory().catch(fail),
      api.getHooks().catch(fail),
      api.getStatus().catch(() => null),
    ]);
    stats = s;
    memory = m ?? null;
    hooks = h ?? null;
    if (hooks && !hook.event) hook.event = hooks.valid_events[0] ?? "";
    if (st) status.set(st);
  }

  async function gateway(action: "start" | "stop" | "restart") {
    const res = await api.gatewayAction(action).catch(fail);
    if (!res) return;
    toast(res.ok ? $t("system.actionStarted", { name: res.name }) : res.error || res.message || "", res.ok ? "info" : "error");
    setTimeout(load, 2000);
  }

  async function resetMemory() {
    if (!confirm($t("system.confirmReset", { target: resetTarget }))) return;
    const res = await api.resetMemory(resetTarget).catch(fail);
    if (res) toast($t("system.memoryReset", { files: res.deleted.join(", ") || "—" }));
    load();
  }

  async function runDoctor() {
    const res = await api.runDoctor().catch(fail);
    if (!res) return;
    if (!res.ok) return fail(new Error(res.error || res.message || "doctor failed"));
    clearInterval(poll);
    poll = setInterval(async () => {
      doctor = await api.getActionStatus(res.name).catch(() => doctor);
      if (doctor && !doctor.running) clearInterval(poll);
    }, 1000);
  }

  async function addHook(e: SubmitEvent) {
    e.preventDefault();
    const res = await api
      .createHook({
        event: hook.event,
        command: hook.command.trim(),
        matcher: hook.matcher.trim() || undefined,
        timeout: hook.timeout || undefined,
        approve: hook.approve,
      })
      .catch(fail);
    if (!res) return;
    hookOpen = false;
    hook = { ...hook, command: "", matcher: "" };
    load();
  }

  async function removeHook(event: string, command: string) {
    if (!confirm($t("system.confirmHookDelete", { command }))) return;
    if (await api.deleteHook(event, command).catch(fail)) load();
  }

  onMount(load);
  onDestroy(() => clearInterval(poll));
</script>

<h1>{$t("nav.system")}</h1>

<div class="grid">
  <section class="card stack">
    <h2>{$t("system.gateway")}</h2>
    {#if $status}
      <p>
        <span class="badge" class:ok={$status.gateway_running} class:err={!$status.gateway_running}>
          {$status.gateway_state ?? ($status.gateway_running ? $t("app.gatewayRunning") : $t("app.gatewayStopped"))}
        </span>
        {#if $status.gateway_pid}<span class="muted">PID {$status.gateway_pid}</span>{/if}
      </p>
      {#if $status.gateway_exit_reason}<p class="error-text">{$status.gateway_exit_reason}</p>{/if}
      <ul class="plain">
        {#each Object.entries($status.gateway_platforms) as [name, p] (name)}
          <li><strong>{name}</strong>: {p.state}{p.error_message ? ` — ${p.error_message}` : ""}</li>
        {/each}
      </ul>
    {/if}
    <div class="row">
      <button onclick={() => gateway("start")}>{$t("system.start")}</button>
      <button onclick={() => gateway("stop")}>{$t("system.stop")}</button>
      <button onclick={() => gateway("restart")}>{$t("system.restart")}</button>
    </div>
  </section>

  <section class="card">
    <h2>{$t("system.info")}</h2>
    <dl>
      {#if $status}
        <dt>{$t("system.version")}</dt><dd>{$status.version} ({$status.release_date})</dd>
        <dt>HERMES_HOME</dt><dd class="mono">{$status.hermes_home}</dd>
        <dt>config.yaml</dt><dd>v{$status.config_version} / v{$status.latest_config_version}</dd>
        <dt>{$t("system.activeSessions")}</dt><dd>{$status.active_sessions}</dd>
      {/if}
      {#if stats}
        <dt>{$t("system.host")}</dt><dd>{stats.hostname} · {stats.os} {stats.os_release} · {stats.arch}</dd>
        {#if stats.cpu_count}<dt>CPU</dt><dd>{stats.cpu_count}{stats.cpu_percent !== undefined ? ` · ${stats.cpu_percent}%` : ""}</dd>{/if}
        {#if stats.memory}<dt>RAM</dt><dd>{formatBytes(stats.memory.used, $lang)} / {formatBytes(stats.memory.total, $lang)}</dd>{/if}
        {#if stats.disk}<dt>{$t("system.disk")}</dt><dd>{formatBytes(stats.disk.used, $lang)} / {formatBytes(stats.disk.total, $lang)}</dd>{/if}
        {#if stats.process}<dt>RSS</dt><dd>{formatBytes(stats.process.rss, $lang)}</dd>{/if}
        {#if stats.uptime_seconds}<dt>{$t("system.uptime")}</dt><dd>{formatDuration(stats.uptime_seconds)}</dd>{/if}
      {/if}
    </dl>
  </section>

  <section class="card stack">
    <h2>{$t("system.memory")}</h2>
    {#if memory}
      <p>{$t("system.memoryBackend")}: <strong>{memory.active || "builtin"}</strong></p>
      <p class="muted">
        MEMORY.md {formatBytes(memory.builtin_files.memory, $lang)} · USER.md {formatBytes(memory.builtin_files.user, $lang)}
      </p>
    {/if}
    <div class="row">
      <label>
        <span class="visually-hidden">{$t("system.resetTarget")}</span>
        <select bind:value={resetTarget}>
          <option value="memory">MEMORY.md</option>
          <option value="user">USER.md</option>
          <option value="all">{$t("system.both")}</option>
        </select>
      </label>
      <button class="danger" onclick={resetMemory}>{$t("system.reset")}</button>
    </div>
  </section>
</div>

<section class="card stack">
  <div class="row spread">
    <h2>{$t("system.doctor")}</h2>
    <button onclick={runDoctor} disabled={doctor?.running}>{$t("system.runDoctor")}</button>
  </div>
  {#if doctor}
    <pre class="mono doctor" aria-live="polite">{doctor.lines.join("\n")}</pre>
    {#if !doctor.running}<p class="muted">exit {doctor.exit_code}</p>{/if}
  {/if}
</section>

<section class="card">
  <div class="row spread">
    <h2>{$t("system.hooks")}</h2>
    <button onclick={() => (hookOpen = true)}>{$t("common.add")}</button>
  </div>
  <table class="data">
    <thead>
      <tr><th>{$t("system.event")}</th><th>{$t("system.matcher")}</th><th>{$t("mcp.command")}</th><th>{$t("system.allowed")}</th><th></th></tr>
    </thead>
    <tbody>
      {#each hooks?.hooks ?? [] as h, i (i)}
        <tr>
          <td>{h.event}</td>
          <td class="mono">{h.matcher ?? ""}</td>
          <td class="mono">{h.command ?? ""}{h.timeout ? ` (${h.timeout}s)` : ""}</td>
          <td>
            {#if h.allowed}
              <span class="badge ok" title={formatDateTime(h.approved_at, $lang)}>{$t("system.approved")}</span>
            {:else}
              <span class="badge warn">{$t("system.notApproved")}</span>
            {/if}
          </td>
          <td class="num">
            {#if h.command}<button class="danger" onclick={() => removeHook(h.event, h.command!)}>{$t("common.delete")}</button>{/if}
          </td>
        </tr>
      {:else}
        <tr><td colspan="5" class="muted">{$t("common.none")}</td></tr>
      {/each}
    </tbody>
  </table>
</section>

<Modal bind:open={hookOpen} title={$t("system.addHook")}>
  <form id="hook-form" class="stack" onsubmit={addHook}>
    <label>
      {$t("system.event")}
      <select bind:value={hook.event} required>
        {#each hooks?.valid_events ?? [] as ev (ev)}<option value={ev}>{ev}</option>{/each}
      </select>
    </label>
    <label>{$t("mcp.command")}<input class="mono" required bind:value={hook.command} /></label>
    <label>{$t("system.matcher")}<input class="mono" bind:value={hook.matcher} placeholder="terminal|write_file" /></label>
    <label>{$t("system.timeout")}<input type="number" min="1" bind:value={hook.timeout} /></label>
    <label class="inline"><input type="checkbox" bind:checked={hook.approve} />{$t("system.approveNow")}</label>
  </form>
  {#snippet actions()}
    <button onclick={() => (hookOpen = false)}>{$t("common.cancel")}</button>
    <button class="primary" form="hook-form">{$t("common.add")}</button>
  {/snippet}
</Modal>

<style>
  dl { display: grid; grid-template-columns: auto 1fr; gap: 0.2rem 0.75rem; margin: 0; }
  dt { color: var(--muted); }
  dd { margin: 0; overflow-wrap: anywhere; }
  .plain { list-style: none; padding: 0; margin: 0; }
  .doctor { max-height: 24rem; overflow: auto; background: var(--surface-2); padding: 0.5rem; border-radius: var(--radius); }
  .ok { color: var(--ok); border-color: var(--ok); }
  .err { color: var(--danger); border-color: var(--danger); }
</style>
