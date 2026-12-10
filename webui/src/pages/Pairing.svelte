<script lang="ts">
  import { onMount } from "svelte";
  import { api } from "../lib/api/client";
  import type { PairingResponse, PairingUser } from "../lib/api/types";
  import { t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  let data = $state<PairingResponse>({ pending: [], approved: [] });

  async function load() {
    data = (await api.getPairing().catch(fail)) ?? { pending: [], approved: [] };
  }

  async function approve(u: PairingUser) {
    if (u.request_id && (await api.approvePairing(u.platform, u.request_id).catch(fail))) load();
  }

  async function revoke(u: PairingUser) {
    if (!confirm($t("pairing.confirmRevoke", { name: u.user_name || u.user_id }))) return;
    if (await api.revokePairing(u.platform, u.user_id).catch(fail)) load();
  }

  async function clearPending() {
    const res = await api.clearPendingPairing().catch(fail);
    if (res) toast($t("pairing.cleared", { count: res.cleared }));
    load();
  }

  onMount(load);
</script>

<header class="row spread">
  <h1>{$t("nav.pairing")}</h1>
  <button onclick={load}>{$t("logs.refresh")}</button>
</header>

<section class="card">
  <div class="row spread">
    <h2>{$t("pairing.pending")}</h2>
    <button disabled={!data.pending.length} onclick={clearPending}>{$t("pairing.clearPending")}</button>
  </div>
  <table class="data">
    <tbody>
      {#each data.pending as u (u.platform + u.user_id + (u.request_id ?? ""))}
        <tr>
          <td><span class="badge">{u.platform}</span></td>
          <td>{u.user_name || u.user_id} <span class="muted mono">{u.user_id}</span></td>
          <td class="muted">{u.age_minutes !== undefined ? $t("pairing.age", { minutes: u.age_minutes }) : ""}</td>
          <td class="num"><button class="primary" onclick={() => approve(u)}>{$t("pairing.approve")}</button></td>
        </tr>
      {:else}
        <tr><td class="muted">{$t("common.none")}</td></tr>
      {/each}
    </tbody>
  </table>
</section>

<section class="card">
  <h2>{$t("pairing.approved")}</h2>
  <table class="data">
    <tbody>
      {#each data.approved as u (u.platform + u.user_id)}
        <tr>
          <td><span class="badge">{u.platform}</span></td>
          <td>{u.user_name || u.user_id} <span class="muted mono">{u.user_id}</span></td>
          <td class="num"><button class="danger" onclick={() => revoke(u)}>{$t("pairing.revoke")}</button></td>
        </tr>
      {:else}
        <tr><td class="muted">{$t("common.none")}</td></tr>
      {/each}
    </tbody>
  </table>
</section>
