<script lang="ts">
  // Gated mode sign-in: POST /auth/password-login sets the session cookies (dashboard_auth/routes.py:568).
  import { onMount } from "svelte";
  import { api } from "../lib/api/client";
  import type { AuthProvider } from "../lib/api/types";
  import { t } from "../lib/i18n";

  let { onLoggedIn }: { onLoggedIn: () => void } = $props();
  let providers = $state<AuthProvider[]>([]);
  let provider = $state("basic");
  let username = $state("");
  let password = $state("");
  let error = $state("");
  let busy = $state(false);

  onMount(async () => {
    const list = await api.getAuthProviders().catch(() => null);
    providers = (list?.providers ?? []).filter((p) => p.supports_password);
    if (providers.length) provider = providers[0].name;
  });

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    busy = true;
    error = "";
    try {
      await api.passwordLogin({ provider, username, password, next: "/" });
      onLoggedIn();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }
</script>

<main class="login card">
  <h1>{$t("login.title")}</h1>
  <form class="stack" onsubmit={submit}>
    {#if providers.length > 1}
      <label>
        {$t("login.provider")}
        <select bind:value={provider}>
          {#each providers as p (p.name)}<option value={p.name}>{p.display_name}</option>{/each}
        </select>
      </label>
    {/if}
    <label>{$t("login.username")}<input autocomplete="username" required bind:value={username} /></label>
    <label>
      {$t("login.password")}
      <input type="password" autocomplete="current-password" required bind:value={password} />
    </label>
    {#if error}<p class="error-text" role="alert">{error}</p>{/if}
    <button class="primary" disabled={busy}>{$t("login.submit")}</button>
  </form>
</main>

<style>
  .login { max-width: 22rem; margin: 5rem auto; }
</style>
