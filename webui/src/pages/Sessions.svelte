<script lang="ts">
  import { onMount } from "svelte";
  import Modal from "../components/Modal.svelte";
  import { api } from "../lib/api/client";
  import type { SessionInfo, SessionMessage, SessionSearchResult, SessionStoreStats } from "../lib/api/types";
  import { formatDateTime, formatNumber, formatRelative, formatTokens } from "../lib/format";
  import { lang, t } from "../lib/i18n";
  import { fail, href, toast } from "../lib/stores";

  let { params }: { params: string[] } = $props();

  const PAGE_SIZE = 25;
  let page = $state(0);
  let list = $state<SessionInfo[]>([]);
  let total = $state(0);
  let query = $state("");
  let results = $state<SessionSearchResult[] | null>(null);
  let selected = $state<string[]>([]);
  let stats = $state<SessionStoreStats | null>(null);
  let emptyCount = $state(0);
  let pruneDays = $state(90);
  let pruneOpen = $state(false);

  let detail = $state<SessionInfo | null>(null);
  let messages = $state<SessionMessage[]>([]);
  let renameOpen = $state(false);
  let renameTo = $state("");

  async function load() {
    const res = await api.getSessions({ limit: PAGE_SIZE, offset: page * PAGE_SIZE }).catch(fail);
    if (res) {
      list = res.sessions;
      total = res.total;
    }
    stats = (await api.getSessionStats().catch(() => null)) ?? stats;
    emptyCount = (await api.getEmptySessionsCount().catch(() => null))?.count ?? 0;
  }

  async function loadDetail(id: string) {
    detail = null;
    messages = [];
    const [info, msgs] = await Promise.all([api.getSessionDetail(id), api.getSessionMessages(id)]).catch((e) => {
      fail(e);
      return [null, null];
    });
    detail = info;
    messages = msgs?.messages ?? [];
  }

  async function search(e: SubmitEvent) {
    e.preventDefault();
    results = query.trim() ? ((await api.searchSessions(query.trim()).catch(fail))?.results ?? []) : null;
  }

  async function remove(ids: string[]) {
    if (!ids.length || !confirm($t("sessions.confirmDelete", { count: ids.length }))) return;
    const res =
      ids.length === 1
        ? await api.deleteSession(ids[0]).then(() => ({ deleted: 1, skipped_active: [] as string[] })).catch(fail)
        : await api.bulkDeleteSessions(ids).catch(fail);
    if (!res) return;
    toast($t("sessions.deleted", { count: res.deleted }));
    if (res.skipped_active?.length) toast($t("sessions.skippedActive", { count: res.skipped_active.length }), "error");
    selected = [];
    if (params[0]) location.hash = href("sessions");
    else load();
  }

  async function deleteEmpty() {
    if (!confirm($t("sessions.confirmDeleteEmpty", { count: emptyCount }))) return;
    const res = await api.deleteEmptySessions().catch(fail);
    if (res) toast($t("sessions.deleted", { count: res.deleted }));
    load();
  }

  async function prune() {
    const res = await api.pruneSessions(pruneDays).catch(fail);
    pruneOpen = false;
    if (res) toast($t("sessions.pruned", { count: res.removed }));
    load();
  }

  async function rename(e: SubmitEvent) {
    e.preventDefault();
    if (!detail) return;
    const res = await api.renameSession(detail.id, renameTo.trim()).catch(fail);
    renameOpen = false;
    if (res) detail = { ...detail, title: res.title };
  }

  async function exportSession(id: string) {
    const res = await api.exportSession(id).catch(fail);
    if (!res) return;
    if (!res.ok) return fail(new Error(`HTTP ${res.status}`));
    const url = URL.createObjectURL(await res.blob());
    const a = document.createElement("a");
    a.href = url;
    a.download = `session-${id}.json`;
    a.click();
    URL.revokeObjectURL(url);
  }

  async function importFile(e: Event & { currentTarget: HTMLInputElement }) {
    const file = e.currentTarget.files?.[0];
    e.currentTarget.value = "";
    if (!file) return;
    let parsed: unknown;
    try {
      parsed = JSON.parse(await file.text());
    } catch {
      return fail(new Error($t("sessions.importInvalid")));
    }
    // Accepts a single export ({...session, messages}) or a list / {sessions: [...]}.
    const sessions = Array.isArray(parsed)
      ? parsed
      : parsed && typeof parsed === "object" && "sessions" in parsed && Array.isArray(parsed.sessions)
        ? parsed.sessions
        : [parsed];
    const res = await api.importSessions(sessions).catch(fail);
    if (res) toast($t("sessions.imported", { imported: res.imported, skipped: res.skipped }));
    load();
  }

  function messageText(m: SessionMessage): string {
    if (m.content) return m.content;
    return (m.tool_calls ?? []).map((c) => `${c.function.name}(${c.function.arguments})`).join("\n");
  }

  $effect(() => {
    if (params[0]) loadDetail(params[0]);
  });

  onMount(load);
</script>

{#if params[0]}
  <p><a href={href("sessions")}>← {$t("nav.sessions")}</a></p>
  {#if detail}
    <header class="row spread">
      <h1>{detail.title || detail.id}</h1>
      <div class="row">
        <a class="btn" href={href("chat", detail.id)}>{$t("sessions.resume")}</a>
        <button onclick={() => ((renameTo = detail?.title ?? ""), (renameOpen = true))}>{$t("common.rename")}</button>
        <button onclick={() => exportSession(params[0])}>{$t("sessions.export")}</button>
        <button class="danger" onclick={() => remove([params[0]])}>{$t("common.delete")}</button>
      </div>
    </header>
    <p class="muted">
      {detail.source ?? ""} · {detail.model ?? ""} · {formatDateTime(detail.started_at, $lang)} ·
      {$t("sessions.messages", { count: detail.message_count })} ·
      {formatTokens(detail.input_tokens + detail.output_tokens, $lang)} tokens
    </p>
    <ol class="transcript">
      {#each messages as m, i (i)}
        <li class="card msg-{m.role}">
          <div class="row spread">
            <strong>{m.role}{m.tool_name ? ` · ${m.tool_name}` : ""}</strong>
            {#if m.timestamp}<span class="muted">{formatDateTime(m.timestamp, $lang)}</span>{/if}
          </div>
          {#if m.reasoning}
            <details><summary>{$t("chat.reasoning")}</summary><pre class="muted">{m.reasoning}</pre></details>
          {/if}
          <pre class:mono={m.role === "tool" || !m.content}>{messageText(m)}</pre>
        </li>
      {/each}
    </ol>
  {:else}
    <p class="muted">{$t("app.loading")}</p>
  {/if}
{:else}
  <header class="row spread">
    <h1>{$t("nav.sessions")}</h1>
    <div class="row">
      <label class="btn">
        {$t("sessions.import")}
        <input class="visually-hidden" type="file" accept="application/json,.json" onchange={importFile} />
      </label>
      <button onclick={deleteEmpty} disabled={!emptyCount}>{$t("sessions.deleteEmpty", { count: emptyCount })}</button>
      <button onclick={() => (pruneOpen = true)}>{$t("sessions.prune")}</button>
      <button class="danger" disabled={!selected.length} onclick={() => remove(selected)}>
        {$t("sessions.deleteSelected", { count: selected.length })}
      </button>
    </div>
  </header>

  {#if stats}
    <p class="muted">
      {$t("sessions.stats", {
        total: formatNumber(stats.total, $lang),
        archived: formatNumber(stats.archived, $lang),
        messages: formatNumber(stats.messages, $lang),
      })}
      {#each Object.entries(stats.by_source) as [source, count] (source)}
        <span class="badge">{source}: {count}</span>
      {/each}
    </p>
  {/if}

  <form class="row" role="search" onsubmit={search}>
    <label class="grow">
      <span class="visually-hidden">{$t("common.search")}</span>
      <input type="search" bind:value={query} placeholder={$t("sessions.searchPlaceholder")} />
    </label>
    <button>{$t("common.search")}</button>
    {#if results}<button type="button" onclick={() => ((results = null), (query = ""))}>{$t("common.clear")}</button>{/if}
  </form>

  {#if results}
    <ul class="stack results">
      {#each results as r (r.session_id + r.snippet)}
        <li class="card">
          <a href={href("sessions", r.session_id)}>{r.title || r.session_id}</a>
          <span class="muted">{r.role ?? ""} · {formatRelative(r.session_started ?? r.started_at, $lang)}</span>
          <pre class="muted">{r.snippet}</pre>
        </li>
      {:else}
        <li class="muted">{$t("common.none")}</li>
      {/each}
    </ul>
  {:else}
    <table class="data">
      <thead>
        <tr>
          <th><span class="visually-hidden">{$t("common.select")}</span></th>
          <th>{$t("sessions.title")}</th>
          <th>{$t("sessions.source")}</th>
          <th>{$t("sessions.model")}</th>
          <th class="num">{$t("sessions.messagesCol")}</th>
          <th class="num">Tokens</th>
          <th>{$t("sessions.lastActive")}</th>
        </tr>
      </thead>
      <tbody>
        {#each list as s (s.id)}
          <tr>
            <td>
              <input type="checkbox" value={s.id} bind:group={selected} aria-label={$t("common.selectItem", { name: s.title || s.id })} />
            </td>
            <td>
              <a href={href("sessions", s.id)}>{s.title || s.preview || s.id}</a>
              {#if s.is_active}<span class="badge ok">{$t("sessions.active")}</span>{/if}
            </td>
            <td>{s.source ?? ""}</td>
            <td>{s.model ?? ""}</td>
            <td class="num">{s.message_count}</td>
            <td class="num">{formatTokens(s.input_tokens + s.output_tokens, $lang)}</td>
            <td>{formatRelative(s.last_active, $lang)}</td>
          </tr>
        {:else}
          <tr><td colspan="7" class="muted">{$t("common.none")}</td></tr>
        {/each}
      </tbody>
    </table>
    <nav class="row" aria-label={$t("common.pagination")}>
      <button disabled={page === 0} onclick={() => (page--, load())}>{$t("common.prev")}</button>
      <span class="muted">{page * PAGE_SIZE + 1}–{Math.min((page + 1) * PAGE_SIZE, total)} / {total}</span>
      <button disabled={(page + 1) * PAGE_SIZE >= total} onclick={() => (page++, load())}>{$t("common.next")}</button>
    </nav>
  {/if}
{/if}

<Modal bind:open={renameOpen} title={$t("common.rename")}>
  <form id="rename-form" onsubmit={rename}>
    <label>{$t("sessions.title")}<input bind:value={renameTo} required /></label>
  </form>
  {#snippet actions()}
    <button onclick={() => (renameOpen = false)}>{$t("common.cancel")}</button>
    <button class="primary" form="rename-form">{$t("common.save")}</button>
  {/snippet}
</Modal>

<Modal bind:open={pruneOpen} title={$t("sessions.prune")}>
  <label>
    {$t("sessions.pruneDays")}
    <input type="number" min="1" bind:value={pruneDays} />
  </label>
  {#snippet actions()}
    <button onclick={() => (pruneOpen = false)}>{$t("common.cancel")}</button>
    <button class="danger" onclick={prune}>{$t("sessions.prune")}</button>
  {/snippet}
</Modal>

<style>
  .transcript { list-style: none; padding: 0; }
  .msg-user { border-left: 3px solid var(--accent); }
  .msg-tool { border-left: 3px solid var(--muted); }
  .results { list-style: none; padding: 0; }
</style>
