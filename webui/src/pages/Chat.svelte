<script lang="ts">
  // Native chat over the owner's canonical hermes-gateway-v1 socket (webui/ROUTES.md § WebSocket).
  import { onDestroy, onMount, tick } from "svelte";
  import Modal from "../components/Modal.svelte";
  import { api } from "../lib/api/client";
  import { auth } from "../lib/api/http";
  import type { SessionInfo } from "../lib/api/types";
  import { applyEvent, assistantText, emptyState, fromSnapshot, withUserMessage, type ChatState } from "../lib/gateway/chat";
  import { GatewayClient, gatewayTarget } from "../lib/gateway/client";
  import type { CanonicalPendingPrompt, CanonicalSnapshot } from "../lib/gateway/contract";
  import { formatDuration, formatRelative } from "../lib/format";
  import { hasMessage, lang, t } from "../lib/i18n";
  import { fail, href, parseHash, route } from "../lib/stores";

  let { params }: { params: string[] } = $props();

  let chat = $state.raw<ChatState>(emptyState());
  let storedId = $state("");
  let conn = $state<"connecting" | "open" | "closed">("connecting");
  let input = $state("");
  let recent = $state<SessionInfo[]>([]);
  let clarifyAnswer = $state("");
  let clarifyPicked = $state<string[]>([]);
  let log: HTMLElement | undefined = $state();
  let client: GatewayClient | null = null;
  let leaving = false;

  const pending = $derived<CanonicalPendingPrompt | undefined>(chat.prompts[0]);

  function choiceLabel(choice: string): string {
    const key = `chat.choice.${choice}`;
    return hasMessage(key) ? $t(key) : choice;
  }

  function adopt(snap: CanonicalSnapshot) {
    chat = fromSnapshot(snap);
    storedId = snap.stored_session_id;
    if (params[0] !== storedId) {
      // Bookmarkable URL without a hashchange round-trip (which would re-open the session).
      history.replaceState(null, "", href("chat", storedId));
      route.set(parseHash(window.location.hash));
    }
    loadRecent();
  }

  async function connect() {
    conn = "connecting";
    client = new GatewayClient({
      target: async () =>
        gatewayTarget(
          window.location,
          auth.basePath,
          auth.authRequired ? { ticket: (await api.getWsTicket()).ticket } : { token: auth.token },
        ),
    });
    client.onEvent((ev) => {
      if (ev.type === "gateway.ready") return;
      chat = applyEvent(chat, ev);
      if (chat.needsResync && storedId) {
        chat = { ...chat, needsResync: false };
        open(storedId);
      }
    });
    client.onClose(() => {
      conn = "closed";
      client = null;
      if (!leaving) chat = { ...chat, running: false };
    });
    try {
      await client.connect();
      conn = "open";
      const wanted = params[0] || storedId;
      if (wanted) await open(wanted);
    } catch (err) {
      conn = "closed";
      fail(err);
    }
  }

  /** Every chat verb is profile-routable on a multiplexed owner (gateway/session_controls.py:124). */
  function rpc<R>(method: string, params: Record<string, unknown>): Promise<R> {
    if (!client) return Promise.reject(new Error("gateway not connected"));
    return client.request<R>(method, auth.profile ? { ...params, profile: auth.profile } : params);
  }

  async function open(sessionId: string) {
    try {
      adopt(await rpc<CanonicalSnapshot>("session.resume", { session_id: sessionId }));
    } catch (err) {
      fail(err);
    }
  }

  async function newChat() {
    try {
      adopt(await rpc<CanonicalSnapshot>("session.create", { source: "gui" }));
    } catch (err) {
      fail(err);
    }
  }

  async function send(e?: SubmitEvent) {
    e?.preventDefault();
    const text = input.trim();
    if (!text || !client) return;
    if (!chat.sessionId) await newChat();
    if (!chat.sessionId) return;
    input = "";
    chat = withUserMessage(chat, text);
    rpc("prompt.submit", { session_id: chat.sessionId, text, submission_id: crypto.randomUUID() }).catch(fail);
  }

  function interrupt() {
    rpc("session.interrupt", { session_id: chat.sessionId, execution_generation: chat.generation }).catch(fail);
  }

  function respond(p: CanonicalPendingPrompt, value: string) {
    const base = { session_id: chat.sessionId, execution_generation: p.execution_generation, prompt_id: p.prompt_id };
    const method = p.kind === "approval" ? "approval.respond" : "clarify.respond";
    rpc(method, p.kind === "approval" ? { ...base, choice: value } : { ...base, answer: value })
      .then(() => {
        chat = { ...chat, prompts: chat.prompts.filter((x) => x.prompt_id !== p.prompt_id) };
        clarifyAnswer = "";
        clarifyPicked = [];
      })
      .catch(fail);
  }

  function onKey(e: KeyboardEvent) {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      send();
    }
  }

  async function loadRecent() {
    recent = (await api.getSessions({ limit: 20, order: "recent" }).catch(() => null))?.sessions ?? [];
  }

  $effect(() => {
    // Route param changed from the sidebar or a "Resume in chat" link.
    const wanted = params[0];
    if (wanted && wanted !== storedId && conn === "open") open(wanted);
  });

  $effect(() => {
    void chat.items;
    tick().then(() => log?.scrollTo({ top: log.scrollHeight }));
  });

  onMount(() => {
    connect();
    loadRecent();
  });
  onDestroy(() => {
    leaving = true;
    client?.close();
  });
</script>

<div class="chat">
  <aside aria-label={$t("chat.recent")}>
    <button class="primary" onclick={newChat} disabled={conn !== "open"}>{$t("chat.new")}</button>
    <ul>
      {#each recent as s (s.id)}
        <li>
          <a href={href("chat", s.id)} aria-current={s.id === storedId ? "page" : undefined}>
            {s.title || s.preview || s.id}
            <span class="muted">{formatRelative(s.last_active, $lang)}</span>
          </a>
        </li>
      {/each}
    </ul>
  </aside>

  <section class="main">
    <header class="row spread">
      <h1>{chat.title || $t("nav.chat")}</h1>
      <div class="row">
        {#if chat.model}<span class="badge">{chat.model}</span>{/if}
        <span class="badge" class:ok={conn === "open"} class:err={conn === "closed"}>{$t(`chat.conn.${conn}`)}</span>
        {#if conn === "closed"}<button onclick={connect}>{$t("chat.reconnect")}</button>{/if}
      </div>
    </header>

    <div class="log" bind:this={log} role="log" aria-live="polite" aria-label={$t("chat.transcript")}>
      {#if !chat.items.length}
        <p class="muted">{$t("chat.empty")}</p>
      {/if}
      {#each chat.items as item, i (i)}
        {#if item.kind === "user"}
          <div class="msg user"><pre>{item.text}</pre></div>
        {:else if item.kind === "notice"}
          <div class="msg notice" class:error-text={item.level === "error"}>{item.text}</div>
        {:else}
          <div class="msg assistant" aria-busy={item.streaming}>
            {#if item.reasoning}
              <details class="reasoning">
                <summary>{$t("chat.reasoning")}</summary>
                <pre>{item.reasoning}</pre>
              </details>
            {/if}
            {#each item.parts as part, j (j)}
              {#if part.type === "text"}
                {#if part.text}<pre>{part.text}</pre>{/if}
              {:else}
                <details class="tool" class:running={!part.tool.done}>
                  <summary>
                    <code>{part.tool.name}</code>
                    {part.tool.context ?? part.tool.preview ?? ""}
                    {#if !part.tool.done}<span class="muted">{part.tool.progress || $t("chat.toolRunning")}</span>{/if}
                    {#if part.tool.durationS !== undefined}<span class="muted">{formatDuration(part.tool.durationS)}</span>{/if}
                  </summary>
                  {#if part.tool.summary}<p>{part.tool.summary}</p>{/if}
                  {#if part.tool.result}<pre class="mono">{part.tool.result}</pre>{/if}
                </details>
              {/if}
            {/each}
            {#if item.error}<p class="error-text">{item.error}</p>{/if}
            {#if item.status && item.status !== "complete"}<span class="badge warn">{item.status}</span>{/if}
            {#if !item.streaming && assistantText(item)}
              <button class="link copy" onclick={() => navigator.clipboard.writeText(assistantText(item))}>
                {$t("chat.copy")}
              </button>
            {/if}
          </div>
        {/if}
      {/each}
      {#if chat.status}<p class="muted">{chat.status}</p>{/if}
    </div>

    <form class="composer" onsubmit={send}>
      <label class="grow">
        <span class="visually-hidden">{$t("chat.message")}</span>
        <textarea
          rows="3"
          bind:value={input}
          onkeydown={onKey}
          placeholder={$t("chat.placeholder")}
          disabled={conn !== "open"}
        ></textarea>
      </label>
      <div class="stack">
        <button class="primary" disabled={conn !== "open" || !input.trim()}>{$t("chat.send")}</button>
        {#if chat.running}<button type="button" class="danger" onclick={interrupt}>{$t("chat.stop")}</button>{/if}
      </div>
    </form>
  </section>
</div>

{#if pending}
  {@const p = pending}
  {#if p.kind === "approval"}
    <Modal open title={$t("chat.approvalTitle")}>
      {#if p.description}<p>{p.description}</p>{/if}
      {#if p.command}<pre class="mono cmd">{p.command}</pre>{/if}
      {#snippet actions()}
        {#each p.choices as choice (choice)}
          <button class:primary={choice === "once"} class:danger={choice === "deny"} onclick={() => respond(p, choice)}>
            {choiceLabel(choice)}
          </button>
        {/each}
      {/snippet}
    </Modal>
  {:else}
    <Modal open title={$t("chat.clarifyTitle")}>
      <p>{p.question}</p>
      {#if p.choices.length && p.multi_select}
        <fieldset class="stack">
          {#each p.choices as choice (choice)}
            <label class="inline"><input type="checkbox" value={choice} bind:group={clarifyPicked} />{choice}</label>
          {/each}
        </fieldset>
      {:else if p.choices.length}
        <div class="stack">
          {#each p.choices as choice (choice)}
            <button onclick={() => respond(p, choice)}>{choice}</button>
          {/each}
        </div>
      {/if}
      <label>
        {$t("chat.clarifyOther")}
        <textarea rows="2" bind:value={clarifyAnswer}></textarea>
      </label>
      {#snippet actions()}
        <button onclick={() => respond(p, "")}>{$t("chat.skip")}</button>
        <button
          class="primary"
          onclick={() => respond(p, clarifyAnswer.trim() || clarifyPicked.join(", "))}
          disabled={!clarifyAnswer.trim() && !clarifyPicked.length}
        >
          {$t("chat.answer")}
        </button>
      {/snippet}
    </Modal>
  {/if}
{/if}

<style>
  .chat { display: grid; grid-template-columns: 15rem 1fr; gap: 1rem; height: calc(100vh - 2rem); }
  aside { display: flex; flex-direction: column; gap: 0.5rem; overflow: auto; }
  aside ul { list-style: none; padding: 0; margin: 0; }
  aside a { display: flex; flex-direction: column; padding: 0.3rem 0.4rem; border-radius: var(--radius); color: var(--text); text-decoration: none; }
  aside a:hover, aside a[aria-current="page"] { background: var(--surface-2); }
  .main { display: flex; flex-direction: column; min-width: 0; min-height: 0; }
  .log { flex: 1; overflow: auto; display: flex; flex-direction: column; gap: 0.6rem; padding: 0.5rem 0; }
  .msg { padding: 0.5rem 0.7rem; border-radius: var(--radius); border: 1px solid var(--border); background: var(--surface); }
  .msg.user { align-self: flex-end; background: var(--surface-2); max-width: 80%; }
  .msg.notice { border-style: dashed; font-size: 0.9em; }
  .msg pre { font-family: inherit; font-size: inherit; }
  .reasoning, .tool { margin: 0.3rem 0; color: var(--muted); }
  .tool summary code { color: var(--text); }
  .tool.running summary { color: var(--warn); }
  .tool pre.mono { max-height: 18rem; overflow: auto; background: var(--surface-2); padding: 0.4rem; border-radius: var(--radius); color: var(--text); }
  .composer { display: flex; gap: 0.5rem; align-items: flex-end; border-top: 1px solid var(--border); padding-top: 0.5rem; }
  .copy { font-size: 0.85em; margin-top: 0.3rem; }
  .cmd { background: var(--surface-2); padding: 0.5rem; border-radius: var(--radius); }
  .ok { color: var(--ok); border-color: var(--ok); }
  .err { color: var(--danger); border-color: var(--danger); }
  @media (max-width: 720px) { .chat { grid-template-columns: 1fr; height: auto; } }
</style>
