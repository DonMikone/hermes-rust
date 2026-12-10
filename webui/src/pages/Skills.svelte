<script lang="ts">
  // Local skills + toolsets. Skills Hub is out of scope (docs/PARITY.md).
  import { onMount } from "svelte";
  import Modal from "../components/Modal.svelte";
  import { api } from "../lib/api/client";
  import type { SkillInfo, ToolsetInfo } from "../lib/api/types";
  import { t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  let skills = $state<SkillInfo[]>([]);
  let toolsets = $state<ToolsetInfo[]>([]);
  let filter = $state("");
  let editorOpen = $state(false);
  let editing = $state<{ name: string; content: string; category: string; isNew: boolean }>({
    name: "",
    content: "",
    category: "",
    isNew: true,
  });

  const visible = $derived(
    skills.filter((s) => `${s.name} ${s.description} ${s.category}`.toLowerCase().includes(filter.toLowerCase())),
  );
  const categories = $derived(Object.groupBy(visible, (s) => s.category || "—"));

  async function load() {
    skills = (await api.getSkills().catch(fail)) ?? [];
    toolsets = (await api.getToolsets().catch(fail)) ?? [];
  }

  async function toggle(skill: SkillInfo) {
    if (await api.toggleSkill(skill.name, !skill.enabled).catch(fail)) skill.enabled = !skill.enabled;
  }

  async function toggleToolset(ts: ToolsetInfo) {
    const res = await api.toggleToolset(ts.name, !ts.enabled).catch(fail);
    if (res) ts.enabled = res.enabled;
  }

  async function edit(name: string) {
    const res = await api.getSkillContent(name).catch(fail);
    if (!res) return;
    editing = { name, content: res.content, category: "", isNew: false };
    editorOpen = true;
  }

  function create() {
    editing = {
      name: "",
      content: "---\nname: my-skill\ndescription: What this skill does and when to use it.\n---\n\n# My skill\n",
      category: "",
      isNew: true,
    };
    editorOpen = true;
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    const res = editing.isNew
      ? await api
          .createSkill({ name: editing.name.trim(), content: editing.content, category: editing.category.trim() || undefined })
          .catch(fail)
      : await api.updateSkillContent(editing.name, editing.content).catch(fail);
    if (!res) return;
    if (!res.success) return fail(new Error(res.error || res.message || "error"));
    editorOpen = false;
    toast($t("common.saved"));
    load();
  }

  onMount(load);
</script>

<header class="row spread">
  <h1>{$t("nav.skills")}</h1>
  <div class="row">
    <label>
      <span class="visually-hidden">{$t("common.filter")}</span>
      <input type="search" placeholder={$t("common.filter")} bind:value={filter} />
    </label>
    <button class="primary" onclick={create}>{$t("skills.new")}</button>
  </div>
</header>

{#each Object.entries(categories) as [category, list] (category)}
  <section class="card">
    <h2>{category}</h2>
    <table class="data">
      <tbody>
        {#each list ?? [] as skill (skill.name)}
          <tr>
            <td class="toggle">
              <input
                type="checkbox"
                checked={skill.enabled}
                onchange={() => toggle(skill)}
                aria-label={$t("skills.enable", { name: skill.name })}
              />
            </td>
            <td><strong>{skill.name}</strong><div class="muted">{skill.description}</div></td>
            <td class="num"><button onclick={() => edit(skill.name)}>{$t("common.edit")}</button></td>
          </tr>
        {/each}
      </tbody>
    </table>
  </section>
{:else}
  <p class="muted">{$t("common.none")}</p>
{/each}

<section class="card">
  <h2>{$t("skills.toolsets")}</h2>
  <table class="data">
    <tbody>
      {#each toolsets as ts (ts.name + ts.platform)}
        <tr>
          <td class="toggle">
            <input
              type="checkbox"
              checked={ts.enabled}
              onchange={() => toggleToolset(ts)}
              aria-label={$t("skills.enable", { name: ts.label || ts.name })}
            />
          </td>
          <td>
            <strong>{ts.label || ts.name}</strong>
            {#if !ts.configured}<span class="badge warn">{$t("skills.notConfigured")}</span>{/if}
            <div class="muted">{ts.description}</div>
          </td>
          <td class="muted">{ts.tools.join(", ")}</td>
        </tr>
      {/each}
    </tbody>
  </table>
</section>

<Modal bind:open={editorOpen} title={editing.isNew ? $t("skills.new") : editing.name}>
  <form id="skill-form" class="stack" onsubmit={save}>
    {#if editing.isNew}
      <div class="row">
        <label class="grow">{$t("skills.name")}<input bind:value={editing.name} required pattern="[a-z0-9][a-z0-9._-]*" /></label>
        <label class="grow">{$t("skills.category")}<input bind:value={editing.category} /></label>
      </div>
    {/if}
    <label>SKILL.md<textarea class="mono" rows="20" bind:value={editing.content} required></textarea></label>
  </form>
  {#snippet actions()}
    <button onclick={() => (editorOpen = false)}>{$t("common.cancel")}</button>
    <button class="primary" form="skill-form">{$t("common.save")}</button>
  {/snippet}
</Modal>

<style>
  td.toggle { width: 2rem; }
</style>
