<script lang="ts">
  import { api } from "../lib/api/client";
  import type { AnalyticsResponse } from "../lib/api/types";
  import { formatCost, formatNumber, formatTokens } from "../lib/format";
  import { lang, t } from "../lib/i18n";
  import { fail } from "../lib/stores";

  const PERIODS = [7, 30, 90];
  let days = $state(30);
  let data = $state<AnalyticsResponse | null>(null);

  $effect(() => {
    api.getAnalytics(days).then((res) => (data = res), fail);
  });

  const peak = $derived(Math.max(1, ...(data?.daily ?? []).map((d) => d.input_tokens + d.output_tokens)));
</script>

<header class="row spread">
  <h1>{$t("nav.analytics")}</h1>
  <label class="inline">
    {$t("analytics.period")}
    <select bind:value={days}>
      {#each PERIODS as p (p)}<option value={p}>{$t("analytics.days", { days: p })}</option>{/each}
    </select>
  </label>
</header>

{#if data}
  <div class="grid">
    <div class="card"><div class="muted">{$t("analytics.tokens")}</div><strong>{formatTokens(data.totals.total_input + data.totals.total_output, $lang)}</strong></div>
    <div class="card"><div class="muted">{$t("analytics.sessions")}</div><strong>{formatNumber(data.totals.total_sessions, $lang)}</strong></div>
    <div class="card"><div class="muted">{$t("analytics.apiCalls")}</div><strong>{formatNumber(data.totals.total_api_calls, $lang)}</strong></div>
    <div class="card"><div class="muted">{$t("analytics.cost")}</div><strong>{formatCost(data.totals.total_actual_cost || data.totals.total_estimated_cost, $lang)}</strong></div>
  </div>

  <section class="card">
    <h2>{$t("analytics.daily")}</h2>
    <table class="data">
      <thead>
        <tr>
          <th>{$t("analytics.day")}</th>
          <th class="bar-col"><span class="visually-hidden">{$t("analytics.tokens")}</span></th>
          <th class="num">{$t("analytics.input")}</th>
          <th class="num">{$t("analytics.output")}</th>
          <th class="num">{$t("analytics.sessions")}</th>
          <th class="num">{$t("analytics.cost")}</th>
        </tr>
      </thead>
      <tbody>
        {#each data.daily as d (d.day)}
          <tr>
            <td>{d.day}</td>
            <td class="bar-col" aria-hidden="true">
              <div class="bar" style:width="{((d.input_tokens + d.output_tokens) / peak) * 100}%"></div>
            </td>
            <td class="num">{formatTokens(d.input_tokens, $lang)}</td>
            <td class="num">{formatTokens(d.output_tokens, $lang)}</td>
            <td class="num">{d.sessions}</td>
            <td class="num">{formatCost(d.actual_cost || d.estimated_cost, $lang)}</td>
          </tr>
        {:else}
          <tr><td colspan="6" class="muted">{$t("common.none")}</td></tr>
        {/each}
      </tbody>
    </table>
  </section>

  <div class="grid two">
    <section class="card">
      <h2>{$t("analytics.byModel")}</h2>
      <table class="data">
        <tbody>
          {#each data.by_model as m (m.model)}
            <tr>
              <td>{m.model}</td>
              <td class="num">{formatTokens(m.input_tokens + m.output_tokens, $lang)}</td>
              <td class="num">{formatCost(m.estimated_cost, $lang)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </section>
    <section class="card">
      <h2>{$t("analytics.topSkills")}</h2>
      <table class="data">
        <tbody>
          {#each data.skills.top_skills as s (s.skill)}
            <tr>
              <td>{s.skill}</td>
              <td class="num">{s.total_count}</td>
              <td class="num">{s.percentage.toFixed(1)}%</td>
            </tr>
          {:else}
            <tr><td class="muted">{$t("common.none")}</td></tr>
          {/each}
        </tbody>
      </table>
    </section>
  </div>
{/if}

<style>
  .grid strong { font-size: 1.4rem; }
  .grid.two { grid-template-columns: repeat(auto-fill, minmax(22rem, 1fr)); }
  .bar-col { width: 30%; }
  .bar { height: 0.6rem; background: var(--accent); border-radius: 2px; min-width: 1px; }
</style>
