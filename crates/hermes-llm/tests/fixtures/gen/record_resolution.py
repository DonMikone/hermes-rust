"""Record upstream runtime-provider resolution, fallback-chain and auxiliary-config verdicts.

Run from the upstream checkout with its venv (Python 3.14):
  cd /tmp/hermes-upstream && /tmp/hermes-py/bin/python \
    <repo>/crates/hermes-llm/tests/fixtures/gen/record_resolution.py > <repo>/crates/hermes-llm/tests/fixtures/resolution_upstream.json

Each scenario runs in a fresh subprocess with a fresh HOME/HERMES_HOME and an environment holding
only the scenario's variables, so no developer credential or cache leaks into the expectations.
"""
import json
import os
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

SCENARIOS = [
    # name, config.yaml, env, kind, args
    ("config provider alias claude", "model: {default: claude-opus-5-5, provider: claude}\n",
     {"ANTHROPIC_API_KEY": "ak-1234"}, "resolve", {}),
    ("auto prefers openrouter key", "model: anthropic/claude-opus-5-5\n",
     {"OPENROUTER_API_KEY": "sk-or-v1-abc", "ANTHROPIC_API_KEY": "ak-1234"}, "resolve", {}),
    ("sk-or key in OPENAI_API_KEY means openrouter", "model: m\n", {"OPENAI_API_KEY": "sk-or-123"}, "resolve", {}),
    ("auto falls through to first key in registry order", "model: deepseek-chat\n",
     {"DEEPSEEK_API_KEY": "dk-1234"}, "resolve", {}),
    ("auto registry order zai before deepseek", "model: x\n",
     {"DEEPSEEK_API_KEY": "dk-1234", "GLM_API_KEY": "glm-1234"}, "resolve", {}),
    ("named providers entry with key_env",
     "model: {default: llama3, provider: home}\nproviders:\n  home:\n    base_url: http://localhost:11434/v1\n    key_env: HOME_KEY\n",
     {"HOME_KEY": "hk-1234"}, "resolve", {}),
    ("named entry default model and transport",
     "model: {provider: proxy}\nproviders:\n  proxy:\n    base_url: https://p.example\n    api_key: k-1234\n    transport: anthropic\n    default_model: c\n",
     {}, "resolve", {}),
    ("named entry extras",
     "model: {default: m1, provider: gw}\nproviders:\n  gw:\n    base_url: https://gw.example/v1\n    api_key: gk-1234\n"
     "    extra_headers: {X-Org: acme}\n    extra_body: {user: me}\n    capabilities: {prompt_caching: true}\n"
     "    models: {m1: {prompt_caching: false}}\n", {}, "resolve", {}),
    ("named entry custom prefix spelling",
     "model: {default: m, provider: 'custom:gw'}\nproviders:\n  gw:\n    base_url: https://gw.example/v1\n    api_key: gk-1234\n",
     {}, "resolve", {}),
    ("legacy custom_providers list",
     "model: {default: m, provider: 'My Box'}\ncustom_providers:\n  - {name: My Box, base_url: 'http://10.0.0.5:8000/v1', api_key: bk-1234, model: q}\n",
     {}, "resolve", {}),
    ("named entry key_cmd",
     "model: {default: m, provider: cmdp}\nproviders:\n  cmdp:\n    base_url: https://c.example/v1\n    key_cmd: echo tok-from-cmd\n",
     {}, "resolve", {}),
    ("custom alias with model.base_url and no key",
     "model: {default: qwen, provider: ollama, base_url: 'http://127.0.0.1:11434/v1'}\n", {}, "resolve", {}),
    ("ollama alias without endpoint", "model: {default: qwen, provider: ollama}\n",
     {"OPENROUTER_API_KEY": "sk-or-v1-abc"}, "resolve", {}),
    ("auto with local model.base_url bypasses env keys",
     "model: {default: qwen, base_url: 'http://localhost:8080/v1'}\n", {"ANTHROPIC_API_KEY": "ak-1234"}, "resolve", {}),
    ("explicit base url with auto", "model: m\n", {}, "resolve", {"explicit_base_url": "http://x/v1"}),
    ("cli overrides win", "model: {default: a, provider: deepseek}\n",
     {"DEEPSEEK_API_KEY": "dk-1234", "ANTHROPIC_API_KEY": "ak-1234"}, "resolve",
     {"requested": "anthropic", "explicit_api_key": "flag-1234", "target_model": "b"}),
    ("lmstudio base url env", "model: {default: m, provider: lmstudio}\n",
     {"LM_BASE_URL": "http://box:1234/api/v1"}, "resolve", {}),
    ("nothing configured", "model: m\n", {}, "resolve", {}),
    ("unknown provider", "model: {default: m, provider: nope}\n", {}, "resolve", {}),
    ("missing key anthropic", "model: {default: m, provider: anthropic}\n", {}, "resolve", {}),
    ("missing key deepseek", "model: {default: m, provider: deepseek}\n", {"DEEPSEEK_API_KEY": "your_api_key_here"},
     "resolve", {}),
    ("custom without base url", "model: {default: m, provider: custom}\n", {}, "resolve", {}),
    ("disabled provider", "model: {default: m, provider: deepseek}\nproviders:\n  deepseek: {enabled: false}\n",
     {"DEEPSEEK_API_KEY": "dk-1234"}, "resolve", {}),
    ("provider tuning block keeps builtin",
     "model: {default: m, provider: deepseek}\nproviders:\n  deepseek: {request_timeout_seconds: 9}\n",
     {"DEEPSEEK_API_KEY": "dk-1234"}, "resolve", {}),
    ("providers entry named like builtin with base_url",
     "model: {default: m, provider: deepseek}\nproviders:\n  deepseek: {base_url: 'https://relay.example/v1', api_key: rk-1234}\n",
     {"DEEPSEEK_API_KEY": "dk-1234"}, "resolve", {}),
    ("openai direct alias", "model: {default: gpt-5, provider: openai}\n", {"OPENAI_API_KEY": "sk-proj-abcdef"},
     "resolve", {}),
    ("auto with real openai key", "model: gpt-5\n", {"OPENAI_API_KEY": "sk-proj-abcdef"}, "resolve", {}),
    ("kimi coding key routes to kimi code", "model: {default: k3, provider: kimi}\n",
     {"KIMI_API_KEY": "sk-kimi-abcdef"}, "resolve", {}),
    ("kimi moonshot key", "model: {default: kimi-k2, provider: kimi-coding}\n", {"KIMI_API_KEY": "sk-abcdef1234"},
     "resolve", {}),
    ("opencode go claude model", "model: {default: claude-sonnet-5, provider: opencode-go}\n",
     {"OPENCODE_GO_API_KEY": "oc-1234"}, "resolve", {}),
    ("opencode zen glm model", "model: {default: glm-5, provider: opencode-zen}\n",
     {"OPENCODE_ZEN_API_KEY": "oc-1234"}, "resolve", {}),
    ("minimax openai-compatible override", "model: {default: MiniMax-M3, provider: minimax, base_url: 'https://api.minimax.io/v1'}\n",
     {"MINIMAX_API_KEY": "mm-1234"}, "resolve", {}),
    ("minimax default", "model: {default: MiniMax-M3, provider: minimax}\n", {"MINIMAX_API_KEY": "mm-1234"}, "resolve", {}),
    ("zai config base url", "model: {default: glm-5, provider: zai, base_url: 'https://open.bigmodel.cn/api/paas/v4/'}\n",
     {"GLM_API_KEY": "glm-1234"}, "resolve", {}),
    ("xai responses", "model: {default: grok-4, provider: xai}\n", {"XAI_API_KEY": "xai-1234"}, "resolve", {}),
    ("model api_mode on custom", "model: {default: c, provider: custom, base_url: 'http://127.0.0.1:4000', api_mode: anthropic}\n",
     {}, "resolve", {}),
    ("custom base url env", "model: {default: c, provider: custom}\n", {"CUSTOM_BASE_URL": "http://127.0.0.1:9000/v1"},
     "resolve", {}),
    ("custom model api_key literal", "model: {default: c, provider: custom, base_url: 'http://127.0.0.1:4000/v1', api_key: lk-1234}\n",
     {}, "resolve", {}),
    ("custom model key_env", "model: {default: c, provider: custom, base_url: 'http://127.0.0.1:4000/v1', key_env: MY_KEY}\n",
     {"MY_KEY": "mk-1234"}, "resolve", {}),
    ("openrouter mirror", "model: {default: m, provider: openrouter, base_url: 'https://or-mirror.example/api/v1'}\n",
     {"OPENROUTER_API_KEY": "sk-or-v1-abc"}, "resolve", {}),
    ("openrouter explicit provider no key", "model: {default: m, provider: openrouter}\n", {}, "resolve", {}),
    ("env inference provider", "model: m\n", {"HERMES_INFERENCE_PROVIDER": "deepseek", "DEEPSEEK_API_KEY": "dk-1234"},
     "resolve", {}),
    ("anthropic stale foreign base url", "model: {default: c, provider: anthropic, base_url: 'https://openrouter.ai/api/v1'}\n",
     {"ANTHROPIC_API_KEY": "ak-1234"}, "resolve", {}),
    ("anthropic proxy base url", "model: {default: c, provider: anthropic, base_url: 'https://gw.example/anthropic'}\n",
     {"ANTHROPIC_API_KEY": "ak-1234"}, "resolve", {}),
    ("alibaba coding plan shared key", "model: {default: qwen3-coder, provider: alibaba-coding-plan}\n",
     {"DASHSCOPE_API_KEY": "ds-1234"}, "resolve", {}),
    ("model.key_env for registry provider", "model: {default: m, provider: deepseek, key_env: MY_DS}\n",
     {"MY_DS": "mine-1234", "DEEPSEEK_API_KEY": "dk-1234"}, "resolve", {}),
    ("explicit deepseek base url", "model: {default: m, provider: deepseek}\n", {"DEEPSEEK_API_KEY": "dk-1234"},
     "resolve", {"explicit_base_url": "https://ds-proxy.example/v1/"}),
    ("explicit custom base url direct alias", "model: m\n", {"OLLAMA_API_KEY": "ol-1234"}, "resolve",
     {"requested": "custom", "explicit_base_url": "https://ollama.com/v1"}),
    ("nous not logged in", "model: {default: m, provider: nous}\n", {}, "resolve", {}),
    ("codex not logged in", "model: {default: m, provider: openai-codex}\n", {}, "resolve", {}),
    ("actual local", "model: {default: m, provider: actual, base_url: 'http://127.0.0.1:7777'}\n", {}, "resolve", {}),
    # resolve_runtime_with_fallback
    ("with fallback primary missing key", "model: {default: m, provider: deepseek}\n"
     "fallback_providers:\n  - {provider: zai, model: glm-5}\n  - {provider: anthropic, model: claude-x}\n",
     {"ANTHROPIC_API_KEY": "ak-1234"}, "with_fallback", {}),
    ("with fallback named entry identity", "model: {default: m, provider: deepseek}\n"
     "providers:\n  box: {base_url: 'http://10.1.1.1:8000/v1', api_key: bx-1234}\n"
     "fallback_providers:\n  - {provider: box, model: q}\n", {}, "with_fallback", {}),
    ("with fallback all fail keeps primary error", "model: {default: m, provider: deepseek}\n"
     "fallback_providers:\n  - {provider: zai, model: glm-5}\n", {}, "with_fallback", {}),
    ("with fallback unknown primary propagates", "model: {default: m, provider: nope}\n"
     "fallback_providers:\n  - {provider: anthropic, model: c}\n", {"ANTHROPIC_API_KEY": "ak-1234"}, "with_fallback", {}),
    # fallback chain normalization
    ("chain", "fallback_providers:\n  - {provider: anthropic, model: claude-x}\n  - {provider: Claude, model: CLAUDE-X}\n"
     "  - {provider: zen, model: m}\n  - {provider: opencode-zen, model: M}\n  - {provider: x}\n  - openrouter\n"
     "  - {provider: c, model: l, base_url: 'http://h/v1/'}\n  - {provider: c, model: l, base_url: 'http://H/v1'}\n"
     "fallback_model: {provider: anthropic, model: claude-x}\n", {}, "chain", {}),
    ("chain single dict", "fallback_providers: {provider: a, model: b}\nfallback_model: [{provider: c, model: d}, '']\n",
     {}, "chain", {}),
    # auxiliary task config
    ("aux default compression", "model: {default: m, provider: deepseek}\n", {}, "aux", {"task": "compression"}),
    ("aux compression timeout above floor", "auxiliary: {compression: {timeout: 900}}\n", {}, "aux", {"task": "compression"}),
    ("aux explicit provider and model", "auxiliary: {title_generation: {provider: openrouter, model: 'google/x', timeout: 12}}\n",
     {}, "aux", {"task": "title_generation"}),
    ("aux model auto is unset", "auxiliary: {approval: {provider: auto, model: auto}}\n", {}, "aux", {"task": "approval"}),
    ("aux bare base_url is custom", "auxiliary: {approval: {base_url: 'http://127.0.0.1:9/v1', model: tiny, key_env: AUX_KEY}}\n",
     {"AUX_KEY": "xk-1234"}, "aux", {"task": "approval"}),
    ("aux base_url with provider keeps provider", "auxiliary: {approval: {provider: deepseek, base_url: 'https://p.example/v1'}}\n",
     {}, "aux", {"task": "approval"}),
    ("aux openai alias", "auxiliary: {session_search: {provider: openai, model: gpt-5-mini}}\n", {}, "aux", {"task": "session_search"}),
    ("aux local alias with base url and key", "auxiliary: {web_extract: {provider: ollama, base_url: 'http://h:11434/v1', api_key: k-1234}}\n",
     {}, "aux", {"task": "web_extract"}),
    ("aux reasoning effort folds", "auxiliary: {compression: {reasoning_effort: high, extra_body: {x: 1}}}\n", {}, "aux",
     {"task": "compression"}),
    ("aux reasoning effort none", "auxiliary: {title_generation: {reasoning_effort: none}}\n", {}, "aux",
     {"task": "title_generation"}),
    ("aux explicit reasoning wins", "auxiliary: {compression: {reasoning_effort: high, extra_body: {reasoning: {effort: low}}}}\n",
     {}, "aux", {"task": "compression"}),
    ("aux invalid reasoning effort", "auxiliary: {compression: {reasoning_effort: turbo}}\n", {}, "aux", {"task": "compression"}),
    ("aux api_mode alias", "auxiliary: {mcp: {provider: custom, base_url: 'http://h/v1', api_key: kk-1234, api_mode: responses}}\n",
     {}, "aux", {"task": "mcp"}),
    ("aux transient retries clamp", "auxiliary: {transient_retries: 99}\n", {}, "aux", {"task": "background_review"}),
    ("aux transient retries zero", "auxiliary: {transient_retries: 0}\n", {}, "aux", {"task": "memory_query_rewrite"}),
    ("aux unknown task default timeout", "", {}, "aux", {"task": "skills_review"}),
]

CHILD = r'''
import json, sys
kind, args = sys.argv[1], json.loads(sys.argv[2])
def dump(rt):
    out = {}
    for k in ("provider", "api_mode", "base_url", "requested_provider", "model"):
        if rt.get(k) is not None:
            out[k] = rt[k]
    key = rt.get("api_key")
    out["api_key"] = key() if callable(key) else key
    if rt.get("extra_headers"):
        out["extra_headers"] = rt["extra_headers"]
    eb = (rt.get("request_overrides") or {}).get("extra_body")
    if eb:
        out["extra_body"] = eb
    if rt.get("capabilities"):
        out["capabilities"] = rt["capabilities"]
    return out
def err(e):
    from hermes_cli.auth import AuthError
    return {"error": {"auth": isinstance(e, AuthError), "code": getattr(e, "code", None), "message": str(e)}}
try:
    if kind == "resolve":
        from hermes_cli.runtime_provider import resolve_runtime_provider
        res = dump(resolve_runtime_provider(**args))
    elif kind == "with_fallback":
        from hermes_cli.config import load_config
        from hermes_cli.runtime_provider import resolve_runtime_with_fallback
        rt, entry = resolve_runtime_with_fallback(load_config(), **args)
        res = {**dump(rt), "fallback_entry": entry}
    elif kind == "chain":
        from hermes_cli.config import load_config
        from hermes_cli.fallback_config import get_fallback_chain, describe_dropped_fallback_entries
        cfg = load_config()
        res = {"chain": get_fallback_chain(cfg), "dropped": describe_dropped_fallback_entries(cfg)}
    else:
        import agent.auxiliary_client as ac
        t = args["task"]
        p, m, b, k, mode = ac._resolve_task_provider_model(t)
        res = {"provider": p, "model": m, "base_url": b, "api_key": k, "api_mode": mode,
               "timeout": ac._effective_aux_timeout(t, None), "extra_body": ac._get_task_extra_body(t),
               "transient_retries": ac._transient_retry_count()}
except Exception as e:
    res = err(e)
print(json.dumps(res, default=str))
'''


def run(scenario):
    name, config, env, kind, args = scenario
    with tempfile.TemporaryDirectory() as tmp:
        home = os.path.join(tmp, ".hermes")
        os.makedirs(home)
        with open(os.path.join(home, "config.yaml"), "w") as f:
            f.write(config)
        child_env = {"PATH": os.environ["PATH"], "HOME": tmp, "HERMES_HOME": home, **env}
        out = subprocess.run([sys.executable, "-c", CHILD, kind, json.dumps(args)], env=child_env,
                             capture_output=True, text=True, timeout=300, cwd=os.getcwd())
        line = out.stdout.strip().splitlines()[-1] if out.stdout.strip() else ""
        try:
            expect = json.loads(line)
        except Exception:
            raise SystemExit(f"{name}: {out.stdout}\n{out.stderr}")
    return {"name": name, "config": config, "env": env, "kind": kind, "args": args, "expect": expect}


with ThreadPoolExecutor(8) as pool:
    records = list(pool.map(run, SCENARIOS))
json.dump(records, sys.stdout, indent=1, ensure_ascii=False)
print()
