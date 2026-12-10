<script lang="ts">
  import { onMount } from "svelte";
  import Modal from "../components/Modal.svelte";
  import { api } from "../lib/api/client";
  import { auth } from "../lib/api/http";
  import type { CronDeliveryTarget, CronJob, CronJobMutation } from "../lib/api/types";
  import { formatDateTime, formatRelative } from "../lib/format";
  import { lang, t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  let jobs = $state<CronJob[]>([]);
  let targets = $state<CronDeliveryTarget[]>([]);
  let editing = $state<CronJob | null>(null);
  let formOpen = $state(false);
  let form = $state(blank());

  function blank() {
    return { name: "", prompt: "", schedule: "", deliver: "local", skills: "", model: "", workdir: "", script: "", no_agent: false };
  }

  const jobProfile = (job: CronJob | null) => job?.profile || auth.profile || "default";

  async function load() {
    jobs = (await api.getCronJobs("all").catch(fail)) ?? [];
    targets = (await api.getCronDeliveryTargets(auth.profile || "default").catch(() => null))?.targets ?? [];
  }

  function openForm(job: CronJob | null) {
    editing = job;
    form = job
      ? {
          name: job.name ?? "",
          prompt: job.prompt ?? "",
          schedule: job.schedule?.expr ?? job.schedule?.run_at ?? job.schedule_display ?? "",
          deliver: job.deliver ?? "local",
          skills: (job.skills ?? []).join(", "),
          model: job.model ?? "",
          workdir: job.workdir ?? "",
          script: job.script ?? "",
          no_agent: !!job.no_agent,
        }
      : blank();
    formOpen = true;
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    const body: CronJobMutation = {
      name: form.name.trim() || undefined,
      prompt: form.prompt,
      schedule: form.schedule.trim(),
      deliver: form.deliver,
      skills: form.skills.split(",").map((s) => s.trim()).filter(Boolean),
      model: form.model.trim() || null,
      workdir: form.workdir.trim() || null,
      script: form.script.trim() || null,
      no_agent: form.no_agent,
    };
    const res = editing
      ? await api.updateCronJob(editing.id, body, jobProfile(editing)).catch(fail)
      : await api.createCronJob(body, jobProfile(null)).catch(fail);
    if (!res) return;
    formOpen = false;
    toast($t("common.saved"));
    load();
  }

  const actionDone = { pause: "cron.pausedToast", resume: "cron.resumedToast", trigger: "cron.triggeredToast" } as const;

  async function act(job: CronJob, action: "pause" | "resume" | "trigger") {
    if (await api.cronAction(job.id, action, jobProfile(job)).catch(fail)) {
      toast($t(actionDone[action]));
      load();
    }
  }

  async function remove(job: CronJob) {
    if (!confirm($t("cron.confirmDelete", { name: job.name || job.id }))) return;
    if (await api.deleteCronJob(job.id, jobProfile(job)).catch(fail)) load();
  }

  onMount(load);
</script>

<header class="row spread">
  <h1>{$t("nav.cron")}</h1>
  <button class="primary" onclick={() => openForm(null)}>{$t("cron.new")}</button>
</header>

<table class="data">
  <thead>
    <tr>
      <th>{$t("cron.name")}</th>
      <th>{$t("cron.schedule")}</th>
      <th>{$t("cron.deliver")}</th>
      <th>{$t("cron.lastRun")}</th>
      <th>{$t("cron.nextRun")}</th>
      <th>{$t("common.actions")}</th>
    </tr>
  </thead>
  <tbody>
    {#each jobs as job (job.id + (job.profile ?? ""))}
      <tr>
        <td>
          <strong>{job.name || job.id}</strong>
          {#if job.profile && job.profile !== "default"}<span class="badge">{job.profile_name || job.profile}</span>{/if}
          {#if !job.enabled}<span class="badge warn">{$t("cron.paused")}</span>{/if}
          <div class="muted clip">{job.prompt || job.script || ""}</div>
        </td>
        <td>{job.schedule_display || job.schedule?.display || job.schedule?.expr || ""}</td>
        <td>{job.deliver ?? ""}</td>
        <td>
          {formatRelative(job.last_run_at, $lang)}
          {#if job.last_status}
            <span class="badge" class:ok={job.last_status === "ok"} class:err={job.last_status !== "ok"}>{job.last_status}</span>
          {/if}
          {#if job.last_error || job.last_delivery_error}
            <div class="error-text">{job.last_error || job.last_delivery_error}</div>
          {/if}
        </td>
        <td title={formatDateTime(job.next_run_at, $lang)}>{formatRelative(job.next_run_at, $lang)}</td>
        <td class="row">
          <button onclick={() => openForm(job)}>{$t("common.edit")}</button>
          {#if job.enabled}
            <button onclick={() => act(job, "pause")}>{$t("cron.pause")}</button>
          {:else}
            <button onclick={() => act(job, "resume")}>{$t("cron.resume")}</button>
          {/if}
          <button onclick={() => act(job, "trigger")}>{$t("cron.trigger")}</button>
          <button class="danger" onclick={() => remove(job)}>{$t("common.delete")}</button>
        </td>
      </tr>
    {:else}
      <tr><td colspan="6" class="muted">{$t("common.none")}</td></tr>
    {/each}
  </tbody>
</table>

<Modal bind:open={formOpen} title={editing ? $t("cron.edit") : $t("cron.new")}>
  <form id="cron-form" class="stack" onsubmit={save}>
    <label>{$t("cron.name")}<input bind:value={form.name} /></label>
    <label>
      {$t("cron.schedule")}
      <input bind:value={form.schedule} required placeholder="every 30m · 0 9 * * * · 2026-01-01T09:00" />
      <span class="hint">{$t("cron.scheduleHint")}</span>
    </label>
    <label class="inline"><input type="checkbox" bind:checked={form.no_agent} />{$t("cron.noAgent")}</label>
    {#if !form.no_agent}
      <label>{$t("cron.prompt")}<textarea rows="5" bind:value={form.prompt} required></textarea></label>
    {/if}
    <label>{$t("cron.script")}<input class="mono" bind:value={form.script} /></label>
    <label>
      {$t("cron.deliver")}
      <select bind:value={form.deliver}>
        {#if form.deliver && !targets.some((x) => x.id === form.deliver)}
          <option value={form.deliver}>{form.deliver}</option>
        {/if}
        {#each targets as target (target.id)}
          <option value={target.id}>{target.name}{target.home_target_set ? "" : ` (${$t("cron.noHome")})`}</option>
        {/each}
      </select>
    </label>
    <label>{$t("cron.skills")}<input bind:value={form.skills} placeholder="skill-a, skill-b" /></label>
    <label>{$t("cron.model")}<input bind:value={form.model} /></label>
    <label>{$t("cron.workdir")}<input class="mono" bind:value={form.workdir} /></label>
  </form>
  {#snippet actions()}
    <button onclick={() => (formOpen = false)}>{$t("common.cancel")}</button>
    <button class="primary" form="cron-form">{$t("common.save")}</button>
  {/snippet}
</Modal>

<style>
  .clip { max-width: 28rem; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .ok { color: var(--ok); }
  .err { color: var(--danger); }
</style>
