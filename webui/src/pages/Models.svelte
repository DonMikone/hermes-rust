<script lang="ts">
  // Main + auxiliary model assignment (POST /api/model/set) and per-model usage.
  import { onMount } from "svelte";
  import { api } from "../lib/api/client";
  import type { AuxiliaryModelsResponse, ModelAssignmentRequest, ModelInfoResponse, ModelsAnalyticsResponse } from "../lib/api/types";
  import type { ModelOptionProvider } from "../lib/gateway/contract";
  import { formatCost, formatNumber, formatRelative, formatTokens } from "../lib/format";
  import { lang, t } from "../lib/i18n";
  import { fail, toast } from "../lib/stores";

  let providers = $state<ModelOptionProvider[]>([]);
  let info = $state<ModelInfoResponse | null>(null);
  let aux = $state<AuxiliaryModelsResponse | null>(null);
  let usage = $state<ModelsAnalyticsResponse | null>(null);
  let main = $state({ provider: "", model: "" });
  let auxDraft = $state<Record<string, { provider: string; model: string }>>({});

  const modelsOf = (slug: string) => providers.find((p) => p.slug === slug)?.models ?? [];

  async function load() {
    const [opts, i, a, u] = await Promise.all([
      api.getModelOptions().catch(fail),
      api.getModelInfo().catch(() => null),
      api.getAuxiliaryModels().catch(fail),
      api.getModelsAnalytics(30).catch(() => null),
    ]);
    providers = opts?.providers ?? [];
    info = i ?? null;
    aux = a ?? null;
    usage = u;
    main = { provider: opts?.provider ?? i?.provider ?? "", model: opts?.model ?? i?.model ?? "" };
    auxDraft = Object.fromEntries((a?.tasks ?? []).map((task) => [task.task, { provider: task.provider, model: task.model }]));
  }

  async function assign(body: ModelAssignmentRequest) {
    let res = await api.setModelAssignment(body).catch(fail);
    if (res?.confirm_required) {
      if (!confirm(res.confirm_message ?? $t("models.confirmExpensive"))) return;
      res = await api.setModelAssignment({ ...body, confirm_expensive_model: true }).catch(fail);
    }
    if (res?.ok) {
      toast($t("common.saved"));
      load();
    }
  }

  onMount(load);
</script>

{#snippet picker(value: { provider: string; model: string }, id: string)}
  <label>
    <span class="hint">{$t("models.provider")}</span>
    <select id="{id}-provider" bind:value={value.provider}>
      <option value="">{$t("models.auto")}</option>
      {#each providers as p (p.slug)}
        <option value={p.slug}>{p.name}{p.authenticated === false ? ` (${$t("models.noKey")})` : ""}</option>
      {/each}
    </select>
  </label>
  <label class="grow">
    <span class="hint">{$t("models.model")}</span>
    <input list="{id}-models" bind:value={value.model} />
    <datalist id="{id}-models">
      {#each modelsOf(value.provider) as m (m)}<option value={m}></option>{/each}
    </datalist>
  </label>
{/snippet}

<h1>{$t("nav.models")}</h1>

<section class="card">
  <h2>{$t("models.main")}</h2>
  {#if info}
    <p class="muted">
      {info.provider} / {info.model} · {$t("models.context")}: {formatTokens(info.effective_context_length, $lang)}
    </p>
  {/if}
  <div class="row">
    {@render picker(main, "main")}
    <button class="primary" disabled={!main.model} onclick={() => assign({ scope: "main", ...main })}>
      {$t("common.save")}
    </button>
  </div>
</section>

{#if aux}
  <section class="card">
    <h2>{$t("models.auxiliary")}</h2>
    <table class="data">
      <thead>
        <tr><th>{$t("models.task")}</th><th>{$t("models.assignment")}</th><th></th></tr>
      </thead>
      <tbody>
        {#each aux.tasks as task (task.task)}
          <tr>
            <td>
              <strong>{task.label || task.task}</strong>
              {#if task.hint}<div class="muted">{task.hint}</div>{/if}
              {#if task.effective}<div class="muted">→ {task.effective.provider} / {task.effective.model}</div>{/if}
            </td>
            <td><div class="row">{@render picker(auxDraft[task.task], `aux-${task.task}`)}</div></td>
            <td>
              <button onclick={() => assign({ scope: "auxiliary", task: task.task, ...auxDraft[task.task] })}>
                {$t("common.save")}
              </button>
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
  </section>
{/if}

{#if usage?.models.length}
  <section class="card">
    <h2>{$t("models.usage", { days: usage.period_days })}</h2>
    <table class="data">
      <thead>
        <tr>
          <th>{$t("models.model")}</th>
          <th class="num">{$t("analytics.sessions")}</th>
          <th class="num">{$t("analytics.apiCalls")}</th>
          <th class="num">{$t("analytics.input")}</th>
          <th class="num">{$t("analytics.output")}</th>
          <th class="num">{$t("analytics.cost")}</th>
          <th>{$t("sessions.lastActive")}</th>
        </tr>
      </thead>
      <tbody>
        {#each usage.models as m (m.provider + m.model)}
          <tr>
            <td>{m.provider} / {m.model}</td>
            <td class="num">{formatNumber(m.sessions, $lang)}</td>
            <td class="num">{formatNumber(m.api_calls, $lang)}</td>
            <td class="num">{formatTokens(m.input_tokens, $lang)}</td>
            <td class="num">{formatTokens(m.output_tokens, $lang)}</td>
            <td class="num">{formatCost(m.estimated_cost, $lang)}</td>
            <td>{formatRelative(m.last_used_at, $lang)}</td>
          </tr>
        {/each}
      </tbody>
    </table>
  </section>
{/if}
