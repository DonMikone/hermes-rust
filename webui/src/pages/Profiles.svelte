<script lang="ts">
  import { onMount } from "svelte";
  import Modal from "../components/Modal.svelte";
  import { api } from "../lib/api/client";
  import type { ActiveProfileInfo, ProfileInfo } from "../lib/api/types";
  import { t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  let profiles = $state<ProfileInfo[]>([]);
  let active = $state<ActiveProfileInfo | null>(null);
  let createOpen = $state(false);
  let draft = $state({ name: "", clone_from: "", description: "" });
  let soulOpen = $state(false);
  let soul = $state({ name: "", content: "" });
  let editOpen = $state(false);
  let edit = $state({ name: "", newName: "", description: "", provider: "", model: "", command: "" });

  async function load() {
    profiles = (await api.getProfiles().catch(fail))?.profiles ?? [];
    active = await api.getActiveProfile().catch(() => null);
  }

  async function create(e: SubmitEvent) {
    e.preventDefault();
    const res = await api
      .createProfile({
        name: draft.name.trim(),
        clone_from: draft.clone_from || null,
        description: draft.description.trim() || undefined,
      })
      .catch(fail);
    if (!res) return;
    for (const w of res.warnings ?? []) toast(w, "error");
    createOpen = false;
    draft = { name: "", clone_from: "", description: "" };
    load();
  }

  async function setActive(name: string) {
    if (await api.setActiveProfile(name).catch(fail)) load();
  }

  async function remove(p: ProfileInfo) {
    if (!confirm($t("profiles.confirmDelete", { name: p.name }))) return;
    if (await api.deleteProfile(p.name).catch(fail)) load();
  }

  async function openSoul(name: string) {
    const res = await api.getProfileSoul(name).catch(fail);
    if (!res) return;
    soul = { name, content: res.content };
    soulOpen = true;
  }

  async function saveSoul(e: SubmitEvent) {
    e.preventDefault();
    if (await api.updateProfileSoul(soul.name, soul.content).catch(fail)) {
      soulOpen = false;
      toast($t("common.saved"));
    }
  }

  async function openEdit(p: ProfileInfo) {
    edit = { name: p.name, newName: p.name, description: p.description, provider: p.provider ?? "", model: p.model ?? "", command: "" };
    editOpen = true;
    edit.command = (await api.getProfileSetupCommand(p.name).catch(() => null))?.command ?? "";
  }

  async function autoDescribe() {
    const res = await api.describeProfileAuto(edit.name).catch(fail);
    if (res?.description) edit.description = res.description;
    else if (res) toast(res.reason, "error");
  }

  async function saveEdit(e: SubmitEvent) {
    e.preventDefault();
    const original = profiles.find((p) => p.name === edit.name);
    let name = edit.name;
    try {
      if (edit.description !== original?.description) await api.updateProfileDescription(name, edit.description);
      if (edit.model && (edit.model !== original?.model || edit.provider !== original?.provider)) {
        await api.setProfileModel(name, edit.provider, edit.model);
      }
      if (edit.newName.trim() && edit.newName.trim() !== name) {
        name = (await api.renameProfile(name, edit.newName.trim())).name;
      }
    } catch (err) {
      return fail(err);
    }
    editOpen = false;
    toast($t("common.saved"));
    load();
  }

  onMount(load);
</script>

<header class="row spread">
  <h1>{$t("nav.profiles")}</h1>
  <button class="primary" onclick={() => (createOpen = true)}>{$t("profiles.new")}</button>
</header>

<div class="grid">
  {#each profiles as p (p.name)}
    <article class="card stack">
      <div class="row spread">
        <h2>{p.display_name || p.name}</h2>
        <div class="row">
          {#if p.is_default}<span class="badge">{$t("profiles.default")}</span>{/if}
          {#if active?.active === p.name}<span class="badge ok">{$t("profiles.active")}</span>{/if}
          {#if p.gateway_running}<span class="badge ok">{$t("app.gatewayRunning")}</span>{/if}
        </div>
      </div>
      <p class="muted">{p.description || $t("profiles.noDescription")}</p>
      <dl>
        <dt>{$t("profiles.model")}</dt>
        <dd>{p.provider ?? "—"} / {p.model ?? "—"}</dd>
        <dt>{$t("nav.skills")}</dt>
        <dd>{p.skill_count}</dd>
        <dt>{$t("profiles.path")}</dt>
        <dd class="mono">{p.path}</dd>
      </dl>
      <div class="row">
        <button onclick={() => openSoul(p.name)}>SOUL.md</button>
        <button onclick={() => openEdit(p)}>{$t("common.edit")}</button>
        {#if active?.active !== p.name}
          <button onclick={() => setActive(p.name)}>{$t("profiles.makeActive")}</button>
        {/if}
        {#if !p.is_default}<button class="danger" onclick={() => remove(p)}>{$t("common.delete")}</button>{/if}
      </div>
    </article>
  {/each}
</div>

<Modal bind:open={createOpen} title={$t("profiles.new")}>
  <form id="profile-create" class="stack" onsubmit={create}>
    <label>{$t("profiles.name")}<input bind:value={draft.name} required pattern="[a-z0-9][a-z0-9_-]*" /></label>
    <label>
      {$t("profiles.cloneFrom")}
      <select bind:value={draft.clone_from}>
        <option value="">{$t("profiles.cloneNone")}</option>
        {#each profiles as p (p.name)}<option value={p.name}>{p.name}</option>{/each}
      </select>
    </label>
    <label>{$t("profiles.description")}<input bind:value={draft.description} /></label>
  </form>
  {#snippet actions()}
    <button onclick={() => (createOpen = false)}>{$t("common.cancel")}</button>
    <button class="primary" form="profile-create">{$t("common.create")}</button>
  {/snippet}
</Modal>

<Modal bind:open={soulOpen} title="SOUL.md · {soul.name}">
  <form id="soul-form" onsubmit={saveSoul}>
    <label>
      <span class="visually-hidden">SOUL.md</span>
      <textarea class="mono" rows="20" bind:value={soul.content}></textarea>
    </label>
  </form>
  {#snippet actions()}
    <button onclick={() => (soulOpen = false)}>{$t("common.cancel")}</button>
    <button class="primary" form="soul-form">{$t("common.save")}</button>
  {/snippet}
</Modal>

<Modal bind:open={editOpen} title={edit.name}>
  <form id="profile-edit" class="stack" onsubmit={saveEdit}>
    <label>{$t("profiles.name")}<input bind:value={edit.newName} required pattern="[a-z0-9][a-z0-9_-]*" /></label>
    <label>
      {$t("profiles.description")}
      <textarea rows="3" bind:value={edit.description}></textarea>
    </label>
    <button type="button" class="link" onclick={autoDescribe}>{$t("profiles.autoDescribe")}</button>
    <div class="row">
      <label class="grow">{$t("models.provider")}<input bind:value={edit.provider} /></label>
      <label class="grow">{$t("profiles.model")}<input bind:value={edit.model} /></label>
    </div>
    {#if edit.command}
      <label>{$t("profiles.setupCommand")}<input class="mono" readonly value={edit.command} /></label>
    {/if}
  </form>
  {#snippet actions()}
    <button onclick={() => (editOpen = false)}>{$t("common.cancel")}</button>
    <button class="primary" form="profile-edit">{$t("common.save")}</button>
  {/snippet}
</Modal>

<style>
  dl { display: grid; grid-template-columns: auto 1fr; gap: 0.2rem 0.75rem; margin: 0; }
  dt { color: var(--muted); }
  dd { margin: 0; overflow-wrap: anywhere; }
</style>
