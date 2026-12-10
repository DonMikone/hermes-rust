<script lang="ts">
  import { onMount, type Component } from "svelte";
  import { api } from "./lib/api/client";
  import { auth, setUnauthorizedHandler } from "./lib/api/http";
  import type { ProfileInfo } from "./lib/api/types";
  import { bootstrap, dropLaunchSession, type BootState } from "./lib/auth";
  import { lang, setLang, t, type Lang, type MessageKey } from "./lib/i18n";
  import { href, profile, route, status, toasts } from "./lib/stores";
  import Analytics from "./pages/Analytics.svelte";
  import Channels from "./pages/Channels.svelte";
  import Chat from "./pages/Chat.svelte";
  import Config from "./pages/Config.svelte";
  import Cron from "./pages/Cron.svelte";
  import Keys from "./pages/Keys.svelte";
  import Login from "./pages/Login.svelte";
  import Logs from "./pages/Logs.svelte";
  import Mcp from "./pages/Mcp.svelte";
  import Models from "./pages/Models.svelte";
  import Pairing from "./pages/Pairing.svelte";
  import Profiles from "./pages/Profiles.svelte";
  import Sessions from "./pages/Sessions.svelte";
  import Skills from "./pages/Skills.svelte";
  import System from "./pages/System.svelte";
  import Webhooks from "./pages/Webhooks.svelte";

  // Nav order and paths follow upstream web/src/App.tsx:139-221 (minus out-of-scope pages).
  // Chat and Sessions take route params and are rendered explicitly (component null here).
  const pages: Array<[string, MessageKey, Component | null]> = [
    ["chat", "nav.chat", null],
    ["sessions", "nav.sessions", null],
    ["analytics", "nav.analytics", Analytics],
    ["models", "nav.models", Models],
    ["logs", "nav.logs", Logs],
    ["cron", "nav.cron", Cron],
    ["skills", "nav.skills", Skills],
    ["mcp", "nav.mcp", Mcp],
    ["channels", "nav.channels", Channels],
    ["webhooks", "nav.webhooks", Webhooks],
    ["pairing", "nav.pairing", Pairing],
    ["profiles", "nav.profiles", Profiles],
    ["config", "nav.config", Config],
    ["env", "nav.keys", Keys],
    ["system", "nav.system", System],
  ];

  let boot = $state<BootState | "loading">("loading");
  let profiles = $state<ProfileInfo[]>([]);
  const current = $derived(pages.find(([name]) => name === $route.page) ?? pages[1]);

  async function refreshStatus() {
    status.set(await api.getStatus().catch(() => null));
  }

  async function loadProfiles() {
    const [list, active] = await Promise.all([api.getProfiles(), api.getActiveProfile()]).catch(() => [null, null]);
    profiles = list?.profiles ?? [];
    if (active && !$profile) profile.set(active.current);
  }

  onMount(() => {
    document.documentElement.lang = $lang;
    setUnauthorizedHandler((gated) => {
      if (gated) boot = "login";
      else {
        dropLaunchSession();
        boot = "relaunch";
      }
    });
    let timer: ReturnType<typeof setInterval> | undefined;
    bootstrap().then((state) => {
      boot = state;
      if (state !== "ready") return;
      refreshStatus();
      loadProfiles();
      timer = setInterval(refreshStatus, 15_000);
    });
    return () => clearInterval(timer);
  });

  async function logout() {
    await api.logout().catch(() => undefined);
    boot = "login";
  }
</script>

{#if boot === "loading"}
  <p class="center muted" aria-live="polite">{$t("app.loading")}</p>
{:else if boot === "login"}
  <Login onLoggedIn={() => window.location.reload()} />
{:else if boot === "relaunch"}
  <main class="center card narrow">
    <h1>{$t("app.relaunchTitle")}</h1>
    <p>{$t("app.relaunchBody")}</p>
    <pre>hermes-rs dashboard</pre>
  </main>
{:else}
  <a class="skip-link" href="#main">{$t("app.skip")}</a>
  <div class="shell">
    <nav aria-label={$t("app.navigation")}>
      <div class="brand">Hermes</div>
      <ul>
        {#each pages as [name, label] (name)}
          <li>
            <a href={href(name)} aria-current={current[0] === name ? "page" : undefined}>{$t(label)}</a>
          </li>
        {/each}
      </ul>
      <div class="nav-foot stack">
        {#if profiles.length > 1}
          <label>
            <span class="hint">{$t("app.profile")}</span>
            <select value={$profile} onchange={(e) => profile.set(e.currentTarget.value)}>
              {#each profiles as p (p.name)}
                <option value={p.name}>{p.display_name || p.name}</option>
              {/each}
            </select>
          </label>
        {/if}
        <label>
          <span class="hint">{$t("app.language")}</span>
          <select value={$lang} onchange={(e) => setLang(e.currentTarget.value as Lang)}>
            <option value="en">English</option>
            <option value="de">Deutsch</option>
          </select>
        </label>
        {#if auth.authRequired}
          <button onclick={logout}>{$t("app.logout")}</button>
        {/if}
        {#if $status}
          <p class="muted status-line">
            hermes-rs {$status.version}<br />
            <span class={$status.gateway_running ? "ok" : "err"}>
              {$status.gateway_running ? $t("app.gatewayRunning") : $t("app.gatewayStopped")}
            </span>
          </p>
        {/if}
      </div>
    </nav>
    <main id="main" tabindex="-1">
      {#key `${current[0]}|${$profile}`}
        {@const Page = current[2]}
        {#if Page}
          <Page />
        {:else if current[0] === "chat"}
          <Chat params={$route.params} />
        {:else}
          <Sessions params={$route.params} />
        {/if}
      {/key}
    </main>
  </div>
{/if}

<div class="toasts" role="status" aria-live="polite">
  {#each $toasts as toast (toast.id)}
    <div class="toast" class:error={toast.level === "error"}>{toast.text}</div>
  {/each}
</div>

<style>
  .shell { display: grid; grid-template-columns: 12.5rem 1fr; min-height: 100vh; }
  nav { background: var(--surface); border-right: 1px solid var(--border); padding: 0.75rem; display: flex; flex-direction: column; gap: 0.75rem; }
  .brand { font-weight: 700; font-size: 1.1rem; }
  nav ul { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 1px; }
  nav a { display: block; padding: 0.3rem 0.5rem; border-radius: var(--radius); color: var(--text); text-decoration: none; }
  nav a:hover { background: var(--surface-2); }
  nav a[aria-current="page"] { background: var(--accent); color: var(--accent-text); }
  .nav-foot { margin-top: auto; }
  .status-line { margin: 0; }
  .ok { color: var(--ok); }
  .err { color: var(--danger); }
  main { padding: 1rem 1.25rem; min-width: 0; }
  .center { margin: 4rem auto; text-align: center; }
  .narrow { max-width: 32rem; }
  .toasts { position: fixed; right: 1rem; bottom: 1rem; display: flex; flex-direction: column; gap: 0.4rem; z-index: 20; }
  .toast { background: var(--surface); border: 1px solid var(--border); border-left: 4px solid var(--accent); padding: 0.5rem 0.75rem; border-radius: var(--radius); max-width: 28rem; }
  .toast.error { border-left-color: var(--danger); }
  @media (max-width: 720px) {
    .shell { grid-template-columns: 1fr; }
    nav ul { flex-direction: row; flex-wrap: wrap; }
  }
</style>
