//! Compiled-in provider registry: upstream `hermes_cli/auth.py` registry rows (priority order) merged
//! with every `plugins/model-providers/*` profile. Request-time hooks live in `wire::chat` keyed by name.
//!
//! ponytail: profiles are static, no `$HERMES_HOME/plugins/model-providers/` loading; custom endpoints
//! go through `providers:` config (plan "Out": local provider-profile plugins).

/// Static client-level header set a profile declares (`ProviderProfile.default_headers`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Headers {
    None,
    /// `HTTP-Referer` + `X-Title`.
    Attribution,
    /// Attribution plus `User-Agent: HermesAgent/<ver>`.
    AttributionUa,
    /// Kimi: attribution + UA + `Accept-Encoding: gzip`.
    Kimi,
    /// `User-Agent: HermesAgent/<ver>`.
    UaHermesAgent,
    /// `User-Agent: Hermes-Agent/<ver>`.
    UaHermesDashAgent,
}

/// One provider: registry row + profile fields that affect resolution and the wire.
#[derive(Debug, Clone, Copy)]
pub struct Profile {
    pub name: &'static str,
    pub display_name: &'static str,
    /// Wire: `chat_completions` | `anthropic_messages` | `codex_responses` | `bedrock_converse`.
    pub api_mode: &'static str,
    pub aliases: &'static [&'static str],
    /// API-key env vars, priority order.
    pub key_env: &'static [&'static str],
    pub base_url: &'static str,
    /// Env var overriding the base URL (`""` = none).
    pub base_url_env: &'static str,
    /// `api_key` | `oauth_device_code` | `oauth_external` | `oauth_minimax` | `aws_sdk` | `vertex`.
    pub auth_type: &'static str,
    /// Part of `PROVIDER_REGISTRY` (openrouter/custom are handled by their own rungs).
    pub registry: bool,
    /// A `providers/` profile exists (request hooks apply); `false` = registry row only.
    pub profile: bool,
    pub headers: Headers,
    /// `fixed_temperature = OMIT_TEMPERATURE`.
    pub omit_temperature: bool,
    pub default_max_tokens: Option<u64>,
    pub default_aux_model: &'static str,
    pub prompt_cache_max_ttl: Option<&'static str>,
    pub prompt_cache_markers_from_catalog: bool,
    pub supports_vision: bool,
    pub supports_vision_tool_messages: bool,
    pub fallback_models: &'static [&'static str],
    /// Endpoint documents `prompt_cache_key` (opt-in; no built-in profile sets it).
    pub supports_prompt_cache_key: bool,
}

/// Defaults of a bare `ProviderProfile`.
pub const BASE: Profile = Profile {
    name: "",
    display_name: "",
    api_mode: "chat_completions",
    aliases: &[],
    key_env: &[],
    base_url: "",
    base_url_env: "",
    auth_type: "api_key",
    registry: true,
    profile: true,
    headers: Headers::None,
    omit_temperature: false,
    default_max_tokens: None,
    default_aux_model: "",
    prompt_cache_max_ttl: None,
    prompt_cache_markers_from_catalog: false,
    supports_vision: false,
    supports_vision_tool_messages: true,
    fallback_models: &[],
    supports_prompt_cache_key: false,
};

macro_rules! p {
    ($($k:ident : $v:expr),* $(,)?) => { Profile { $($k: $v,)* ..BASE } };
}

pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

/// Every provider, registry rows first in upstream priority order, then openrouter and custom.
pub static PROVIDERS: &[Profile] = &[
    p!(name: "nous", display_name: "Nous Portal", aliases: &["nous-portal", "nousresearch"],
       key_env: &[], base_url: "https://inference-api.nousresearch.com/v1", auth_type: "oauth_device_code",
       prompt_cache_max_ttl: Some("1h"), prompt_cache_markers_from_catalog: true,
       fallback_models: &["hermes-3-405b", "hermes-3-70b"]),
    p!(name: "openai-codex", display_name: "OpenAI Codex", api_mode: "codex_responses",
       aliases: &["codex", "openai_codex"], base_url: "https://chatgpt.com/backend-api/codex",
       auth_type: "oauth_external"),
    p!(name: "openai-api", display_name: "OpenAI API", api_mode: "codex_responses", profile: false,
       key_env: &["OPENAI_API_KEY"], base_url: "https://api.openai.com/v1", base_url_env: "OPENAI_BASE_URL"),
    p!(name: "xai-oauth", display_name: "xAI Grok OAuth (SuperGrok / Premium+)", api_mode: "codex_responses",
       profile: false, base_url: "https://cli-chat-proxy.grok.com/v1", auth_type: "oauth_external"),
    p!(name: "qwen-oauth", display_name: "Qwen OAuth", aliases: &["qwen", "qwen-portal", "qwen-cli"],
       base_url: "https://portal.qwen.ai/v1", auth_type: "oauth_external", default_max_tokens: Some(65536)),
    p!(name: "lmstudio", display_name: "LM Studio", key_env: &["LM_API_KEY"],
       base_url: "http://127.0.0.1:1234/v1", base_url_env: "LM_BASE_URL"),
    p!(name: "zai", display_name: "Z.AI / GLM", aliases: &["glm", "z-ai", "z.ai", "zhipu"],
       key_env: &["GLM_API_KEY", "ZAI_API_KEY", "Z_AI_API_KEY"], base_url: "https://api.z.ai/api/paas/v4",
       base_url_env: "GLM_BASE_URL", default_aux_model: "glm-4.5-flash",
       fallback_models: &["glm-5.2", "glm-5", "glm-4-9b"]),
    p!(name: "kimi-coding", display_name: "Kimi / Moonshot", aliases: &["kimi", "moonshot", "kimi-for-coding"],
       key_env: &["KIMI_API_KEY", "KIMI_CODING_API_KEY"], base_url: "https://api.moonshot.ai/v1",
       base_url_env: "KIMI_BASE_URL", headers: Headers::Kimi, omit_temperature: true,
       default_max_tokens: Some(32000), default_aux_model: "kimi-k2-turbo-preview"),
    p!(name: "kimi-coding-cn", display_name: "Kimi / Moonshot (China)", aliases: &["kimi-cn", "moonshot-cn"],
       key_env: &["KIMI_CN_API_KEY"], base_url: "https://api.moonshot.cn/v1", headers: Headers::Kimi,
       omit_temperature: true, default_max_tokens: Some(32000), default_aux_model: "kimi-k2-turbo-preview"),
    p!(name: "stepfun", display_name: "StepFun Step Plan", aliases: &["step", "stepfun-coding-plan"],
       key_env: &["STEPFUN_API_KEY"], base_url: "https://api.stepfun.ai/step_plan/v1",
       base_url_env: "STEPFUN_BASE_URL", default_aux_model: "step-3.5-flash"),
    p!(name: "arcee", display_name: "Arcee AI", aliases: &["arcee-ai", "arceeai"], key_env: &["ARCEEAI_API_KEY"],
       base_url: "https://api.arcee.ai/api/v1", base_url_env: "ARCEE_BASE_URL"),
    p!(name: "gmi", display_name: "GMI Cloud", aliases: &["gmi-cloud", "gmicloud"], key_env: &["GMI_API_KEY"],
       base_url: "https://api.gmi-serving.com/v1", base_url_env: "GMI_BASE_URL", headers: Headers::UaHermesAgent,
       default_aux_model: "google/gemini-3.1-flash-lite-preview",
       fallback_models: &["zai-org/GLM-5.1-FP8", "deepseek-ai/DeepSeek-V3.2", "moonshotai/Kimi-K2.5",
           "google/gemini-3.1-flash-lite-preview", "anthropic/claude-sonnet-5", "anthropic/claude-sonnet-4.6",
           "openai/gpt-5.4"]),
    p!(name: "actual", display_name: "Actual Computer", aliases: &["actual-computer", "actualcomputer", "aci"],
       key_env: &["ACTUAL_API_KEY"], base_url: "https://api.actual.inc/v1", base_url_env: "ACTUAL_BASE_URL"),
    p!(name: "minimax", display_name: "MiniMax", api_mode: "anthropic_messages", aliases: &["mini-max"],
       key_env: &["MINIMAX_API_KEY"], base_url: "https://api.minimax.io/anthropic", base_url_env: "MINIMAX_BASE_URL",
       default_aux_model: "MiniMax-M3"),
    p!(name: "minimax-oauth", display_name: "MiniMax (OAuth \u{b7} minimax.io)", api_mode: "anthropic_messages",
       aliases: &["minimax_oauth", "minimax-portal", "minimax-global", "minimax-oauth-io"],
       base_url: "https://api.minimax.io/anthropic", auth_type: "oauth_minimax", default_aux_model: "MiniMax-M2.7"),
    p!(name: "anthropic", display_name: "Anthropic", api_mode: "anthropic_messages",
       aliases: &["claude", "claude-oauth", "claude-code"],
       key_env: &["ANTHROPIC_API_KEY", "ANTHROPIC_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"], base_url: ANTHROPIC_BASE_URL,
       base_url_env: "ANTHROPIC_BASE_URL", default_aux_model: "claude-haiku-4-5-20251001"),
    p!(name: "alibaba", display_name: "Qwen Cloud", aliases: &["dashscope", "alibaba-cloud", "qwen-dashscope", "aliyun"],
       key_env: &["DASHSCOPE_API_KEY"], base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
       base_url_env: "DASHSCOPE_BASE_URL"),
    p!(name: "alibaba-coding-plan", display_name: "Alibaba Cloud (Coding Plan)",
       aliases: &["alibaba_coding", "alibaba-coding", "dashscope-coding"],
       key_env: &["ALIBABA_CODING_PLAN_API_KEY", "DASHSCOPE_API_KEY"],
       base_url: "https://coding-intl.dashscope.aliyuncs.com/v1", base_url_env: "ALIBABA_CODING_PLAN_BASE_URL"),
    p!(name: "minimax-cn", display_name: "MiniMax (China)", api_mode: "anthropic_messages",
       aliases: &["minimax-china", "minimax_cn"], key_env: &["MINIMAX_CN_API_KEY"],
       base_url: "https://api.minimaxi.com/anthropic", base_url_env: "MINIMAX_CN_BASE_URL",
       default_aux_model: "MiniMax-M3"),
    p!(name: "deepseek", display_name: "DeepSeek", aliases: &["deepseek-chat", "deep-seek"],
       key_env: &["DEEPSEEK_API_KEY"], base_url: "https://api.deepseek.com/v1", base_url_env: "DEEPSEEK_BASE_URL",
       default_aux_model: "deepseek-flash", fallback_models: &["deepseek-v4-pro", "deepseek-flash"]),
    p!(name: "xai", display_name: "xAI", api_mode: "codex_responses", aliases: &["grok", "x-ai", "x.ai"],
       key_env: &["XAI_API_KEY"], base_url: "https://api.x.ai/v1", base_url_env: "XAI_BASE_URL",
       headers: Headers::UaHermesDashAgent),
    p!(name: "nvidia", display_name: "NVIDIA NIM", aliases: &["nvidia-nim", "nim", "build-nvidia", "nemotron"],
       key_env: &["NVIDIA_API_KEY"], base_url: "https://integrate.api.nvidia.com/v1", base_url_env: "NVIDIA_BASE_URL",
       default_max_tokens: Some(16384),
       fallback_models: &["nvidia/llama-3.1-nemotron-70b-instruct", "nvidia/llama-3.3-70b-instruct"]),
    p!(name: "ai-gateway", display_name: "Vercel AI Gateway",
       aliases: &["vercel", "vercel-ai-gateway", "ai_gateway", "aigateway"], key_env: &["AI_GATEWAY_API_KEY"],
       base_url: "https://ai-gateway.vercel.sh/v1", base_url_env: "AI_GATEWAY_BASE_URL", headers: Headers::Attribution,
       default_aux_model: "google/gemini-3-flash"),
    p!(name: "opencode-zen", display_name: "OpenCode Zen", aliases: &["opencode", "opencode_zen", "zen"],
       key_env: &["OPENCODE_ZEN_API_KEY"], base_url: "https://opencode.ai/zen/v1", base_url_env: "OPENCODE_ZEN_BASE_URL",
       headers: Headers::AttributionUa, default_aux_model: "gemini-3-flash"),
    p!(name: "opencode-go", display_name: "OpenCode Go", aliases: &["opencode_go", "go", "opencode-go-sub"],
       key_env: &["OPENCODE_GO_API_KEY"], base_url: "https://opencode.ai/zen/go/v1",
       base_url_env: "OPENCODE_GO_BASE_URL", headers: Headers::AttributionUa, default_aux_model: "glm-5",
       supports_vision_tool_messages: false),
    p!(name: "kilocode", display_name: "Kilo Code", aliases: &["kilo-code", "kilo", "kilo-gateway"],
       key_env: &["KILOCODE_API_KEY"], base_url: "https://api.kilo.ai/api/gateway", base_url_env: "KILOCODE_BASE_URL",
       default_aux_model: "google/gemini-3.6-flash"),
    p!(name: "huggingface", display_name: "Hugging Face", aliases: &["hf", "hugging-face", "huggingface-hub"],
       key_env: &["HF_TOKEN"], base_url: "https://router.huggingface.co/v1", base_url_env: "HF_BASE_URL",
       fallback_models: &["Qwen/Qwen3.5-72B-Instruct", "deepseek-ai/DeepSeek-V3.2"]),
    p!(name: "xiaomi", display_name: "Xiaomi MiMo", aliases: &["mimo", "xiaomi-mimo"], key_env: &["XIAOMI_API_KEY"],
       base_url: "https://api.xiaomimimo.com/v1", base_url_env: "XIAOMI_BASE_URL", supports_vision: true,
       supports_vision_tool_messages: false),
    p!(name: "tencent-tokenhub", display_name: "Tencent TokenHub", key_env: &["TOKENHUB_API_KEY"],
       base_url: "https://tokenhub.tencentmaas.com/v1", base_url_env: "TOKENHUB_BASE_URL"),
    p!(name: "tencent-tokenplan", display_name: "Tencent TokenPlan", api_mode: "anthropic_messages", profile: false,
       key_env: &["TOKENPLAN_API_KEY"], base_url: "https://api.lkeap.cloud.tencent.com/plan/anthropic",
       base_url_env: "TOKENPLAN_BASE_URL"),
    p!(name: "ollama-cloud", display_name: "Ollama Cloud", aliases: &["ollama_cloud"], key_env: &["OLLAMA_API_KEY"],
       base_url: "https://ollama.com/v1", base_url_env: "OLLAMA_BASE_URL", default_aux_model: "nemotron-3-nano:30b"),
    p!(name: "bedrock", display_name: "AWS Bedrock", api_mode: "bedrock_converse",
       aliases: &["aws", "aws-bedrock", "amazon-bedrock", "amazon"],
       base_url: "https://bedrock-runtime.us-east-1.amazonaws.com", base_url_env: "BEDROCK_BASE_URL",
       auth_type: "aws_sdk"),
    p!(name: "vertex", display_name: "Google Vertex AI",
       aliases: &["google-vertex", "vertex-ai", "gcp-vertex", "vertexai"], auth_type: "vertex",
       default_aux_model: "google/gemini-3.6-flash"),
    p!(name: "azure-foundry", display_name: "Azure Foundry", aliases: &["azure", "azure-ai-foundry", "azure-ai"],
       key_env: &["AZURE_FOUNDRY_API_KEY"], base_url_env: "AZURE_FOUNDRY_BASE_URL"),
    p!(name: "alibaba-cn", display_name: "Alibaba Cloud DashScope (China)", aliases: &["dashscope-cn", "alibaba-cloud-cn"],
       key_env: &["DASHSCOPE_API_KEY"], base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
       base_url_env: "DASHSCOPE_CN_BASE_URL"),
    p!(name: "alibaba-token-plan", display_name: "Alibaba Cloud (Token Plan)", aliases: &["dashscope-token-plan"],
       key_env: &["ALIBABA_TOKEN_PLAN_API_KEY"],
       base_url: "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
       base_url_env: "ALIBABA_TOKEN_PLAN_BASE_URL"),
    p!(name: "alibaba-token-plan-cn", display_name: "Alibaba Cloud (Token Plan, China)",
       aliases: &["dashscope-token-plan-cn"], key_env: &["ALIBABA_TOKEN_PLAN_CN_API_KEY", "ALIBABA_TOKEN_PLAN_API_KEY"],
       base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
       base_url_env: "ALIBABA_TOKEN_PLAN_CN_BASE_URL"),
    p!(name: "alibaba-coding-plan-cn", display_name: "Alibaba Cloud (Coding Plan, China)",
       aliases: &["alibaba-coding-cn", "dashscope-coding-cn"],
       key_env: &["ALIBABA_CODING_PLAN_CN_API_KEY", "ALIBABA_CODING_PLAN_API_KEY", "DASHSCOPE_API_KEY"],
       base_url: "https://coding.dashscope.aliyuncs.com/v1", base_url_env: "ALIBABA_CODING_PLAN_CN_BASE_URL"),
    p!(name: "commandcode", display_name: "CommandCode", aliases: &["commandcode-chat"],
       key_env: &["COMMANDCODE_API_KEY"], base_url: "https://api.commandcode.ai/provider/v1",
       base_url_env: "COMMANDCODE_BASE_URL", default_aux_model: "deepseek/deepseek-v4-flash",
       fallback_models: &["deepseek/deepseek-v4-pro", "deepseek/deepseek-v4-flash", "Qwen/Qwen3.7-Max",
           "Qwen/Qwen3.6-Plus", "moonshotai/Kimi-K2.6", "zai-org/GLM-5.1", "MiniMaxAI/MiniMax-M2.7",
           "stepfun/Step-3.5-Flash", "xiaomi/mimo-v2.5-pro", "google/gemini-3.5-flash", "gpt-5.5"]),
    p!(name: "commandcode-anthropic", display_name: "CommandCode (Anthropic)", api_mode: "anthropic_messages",
       aliases: &["commandcode-claude"], key_env: &["COMMANDCODE_API_KEY"],
       base_url: "https://api.commandcode.ai/provider/v1", base_url_env: "COMMANDCODE_ANTHROPIC_BASE_URL",
       default_aux_model: "claude-haiku-4-5-20251001",
       fallback_models: &["claude-sonnet-4-6", "claude-opus-4-7", "claude-haiku-4-5-20251001"]),
    p!(name: "deepinfra", display_name: "DeepInfra", aliases: &["deep-infra", "deepinfra-ai"],
       key_env: &["DEEPINFRA_API_KEY"], base_url: "https://api.deepinfra.com/v1/openai",
       base_url_env: "DEEPINFRA_BASE_URL", default_aux_model: "deepseek-ai/DeepSeek-V4-Flash"),
    p!(name: "fireworks", display_name: "Fireworks AI", aliases: &["fireworks-ai", "fw"],
       key_env: &["FIREWORKS_API_KEY"], base_url: "https://api.fireworks.ai/inference/v1",
       headers: Headers::AttributionUa, default_aux_model: "accounts/fireworks/models/glm-5p2",
       fallback_models: &["accounts/fireworks/models/kimi-k2p6", "accounts/fireworks/models/glm-5p2",
           "accounts/fireworks/models/kimi-k2p7-code"]),
    p!(name: "meta-ai", display_name: "Meta Model API", api_mode: "codex_responses",
       aliases: &["meta", "muse", "muse-spark", "model-api", "msl"],
       key_env: &["MODEL_API_KEY", "META_API_KEY", "META_MODEL_API_KEY"], base_url: "https://api.meta.ai/v1",
       base_url_env: "META_BASE_URL", default_max_tokens: Some(16384), default_aux_model: "muse-spark-1.2-contributor",
       supports_vision: true, supports_vision_tool_messages: false, fallback_models: &["muse-spark-1.2"]),
    p!(name: "nebius-token-factory", display_name: "Nebius Token Factory",
       aliases: &["nebius", "nebius-tokenfactory", "nebius-tf", "token-factory", "tokenfactory"],
       key_env: &["NEBIUS_API_KEY", "NEBIUS_TOKEN_FACTORY_API_KEY"], base_url: "https://api.tokenfactory.nebius.com/v1",
       base_url_env: "NEBIUS_BASE_URL", default_aux_model: "nvidia/NVIDIA-Nemotron-3-Nano-30B-A3B",
       fallback_models: &["Qwen/Qwen3.5-397B-A17B-fast", "deepseek-ai/DeepSeek-V4-Pro", "zai-org/GLM-5.1",
           "moonshotai/Kimi-K2.5-fast", "MiniMaxAI/MiniMax-M2.5-fast", "deepseek-ai/DeepSeek-V3.2-fast",
           "NousResearch/Hermes-4-70B", "openai/gpt-oss-120b-fast", "meta-llama/Llama-3.3-70B-Instruct"]),
    p!(name: "novita", display_name: "NovitaAI", aliases: &["novita-ai", "novitaai"], key_env: &["NOVITA_API_KEY"],
       base_url: "https://api.novita.ai/openai/v1", base_url_env: "NOVITA_BASE_URL",
       default_aux_model: "deepseek/deepseek-v3-0324",
       fallback_models: &["moonshotai/kimi-k2.5", "minimax/minimax-m2.7", "zai-org/glm-5", "deepseek/deepseek-v3-0324",
           "deepseek/deepseek-r1-0528", "qwen/qwen3-235b-a22b-fp8"]),
    p!(name: "router", display_name: "Ramp Router", api_mode: "codex_responses",
       aliases: &["ramp-router", "ramp", "router.com"], key_env: &["RAMP_ROUTER_API_KEY", "ROUTER_API_KEY"],
       base_url: "https://api.router.com/v1", base_url_env: "RAMP_ROUTER_BASE_URL",
       headers: Headers::UaHermesDashAgent, default_aux_model: "gpt-5.4-mini", supports_vision: true),
    p!(name: "upstage", display_name: "Upstage Solar", aliases: &["solar"], key_env: &["UPSTAGE_API_KEY"],
       base_url: "https://api.upstage.ai/v1", base_url_env: "UPSTAGE_BASE_URL", fallback_models: &["solar-pro3"]),
    p!(name: "openrouter", display_name: "OpenRouter", aliases: &["or"], key_env: &["OPENROUTER_API_KEY"],
       base_url: OPENROUTER_BASE_URL, registry: false,
       fallback_models: &["anthropic/claude-sonnet-4.6", "openai/gpt-5.4", "deepseek/deepseek-chat",
           "google/gemini-3.8-flash", "google/gemini-3.7-flash", "qwen/qwen3-plus"]),
    p!(name: "custom", display_name: "Custom endpoint",
       aliases: &["ollama", "local", "vllm", "llamacpp", "llama.cpp", "llama-cpp"], registry: false),
];

/// Upstream `_PROVIDER_ALIASES` (`auth.py:1409-1443`); authoritative over profile aliases.
pub static ALIASES: &[(&str, &str)] = &[
    ("glm", "zai"),
    ("z-ai", "zai"),
    ("z.ai", "zai"),
    ("zhipu", "zai"),
    ("google", "gemini"),
    ("google-gemini", "gemini"),
    ("google-ai-studio", "gemini"),
    ("x-ai", "xai"),
    ("x.ai", "xai"),
    ("grok", "xai"),
    ("xai-oauth", "xai-oauth"),
    ("x-ai-oauth", "xai-oauth"),
    ("grok-oauth", "xai-oauth"),
    ("xai-grok-oauth", "xai-oauth"),
    ("kimi", "kimi-coding"),
    ("kimi-for-coding", "kimi-coding"),
    ("moonshot", "kimi-coding"),
    ("kimi-cn", "kimi-coding-cn"),
    ("moonshot-cn", "kimi-coding-cn"),
    ("step", "stepfun"),
    ("stepfun-coding-plan", "stepfun"),
    ("arcee-ai", "arcee"),
    ("arceeai", "arcee"),
    ("gmi-cloud", "gmi"),
    ("gmicloud", "gmi"),
    ("actual-computer", "actual"),
    ("actualcomputer", "actual"),
    ("aci", "actual"),
    ("minimax-china", "minimax-cn"),
    ("minimax_cn", "minimax-cn"),
    ("minimax-portal", "minimax-oauth"),
    ("minimax-global", "minimax-oauth"),
    ("minimax_oauth", "minimax-oauth"),
    ("alibaba_coding", "alibaba-coding-plan"),
    ("alibaba-coding", "alibaba-coding-plan"),
    ("alibaba_coding_plan", "alibaba-coding-plan"),
    ("claude", "anthropic"),
    ("claude-code", "anthropic"),
    ("aigateway", "ai-gateway"),
    ("vercel", "ai-gateway"),
    ("vercel-ai-gateway", "ai-gateway"),
    ("opencode", "opencode-zen"),
    ("zen", "opencode-zen"),
    ("qwen-portal", "qwen-oauth"),
    ("qwen-cli", "qwen-oauth"),
    ("qwen-oauth", "qwen-oauth"),
    ("hf", "huggingface"),
    ("hugging-face", "huggingface"),
    ("huggingface-hub", "huggingface"),
    ("mimo", "xiaomi"),
    ("xiaomi-mimo", "xiaomi"),
    ("tencent", "tencent-tokenhub"),
    ("tokenhub", "tencent-tokenhub"),
    ("tencent-cloud", "tencent-tokenhub"),
    ("tencentmaas", "tencent-tokenhub"),
    ("tokenplan", "tencent-tokenplan"),
    ("tencent-lkeap", "tencent-tokenplan"),
    ("aws", "bedrock"),
    ("aws-bedrock", "bedrock"),
    ("amazon-bedrock", "bedrock"),
    ("amazon", "bedrock"),
    ("go", "opencode-go"),
    ("opencode-go-sub", "opencode-go"),
    ("kilo", "kilocode"),
    ("kilo-code", "kilocode"),
    ("kilo-gateway", "kilocode"),
    ("lmstudio", "lmstudio"),
    ("lm-studio", "lmstudio"),
    ("lm_studio", "lmstudio"),
    ("chatgpt", "openai-codex"),
    ("chatgpt-codex", "openai-codex"),
    ("local", "custom"),
    ("ollama", "custom"),
    ("ollama_cloud", "ollama-cloud"),
    ("vllm", "custom"),
    ("llamacpp", "custom"),
    ("llama.cpp", "custom"),
    ("llama-cpp", "custom"),
];

/// Profile by canonical name or alias (`providers.get_provider_profile`).
pub fn get(name: &str) -> Option<&'static Profile> {
    let n = name.trim().to_ascii_lowercase();
    if n.is_empty() {
        return None;
    }
    PROVIDERS
        .iter()
        .find(|p| p.profile && (p.name == n || p.aliases.contains(&n.as_str())))
}

/// Registry/profile row by canonical name only (no alias), including profile-less rows.
pub fn row(name: &str) -> Option<&'static Profile> {
    PROVIDERS.iter().find(|p| p.name == name)
}

/// Canonical provider id for a user spelling (`_plugin_aliases().get(x, x)`).
pub fn normalize(name: &str) -> String {
    let n = name.trim().to_ascii_lowercase();
    if let Some((_, to)) = ALIASES.iter().find(|(a, _)| *a == n) {
        return (*to).to_string();
    }
    PROVIDERS
        .iter()
        .find(|p| p.aliases.contains(&n.as_str()))
        .map(|p| p.name.to_string())
        .unwrap_or(n)
}

/// Registry row (`PROVIDER_REGISTRY` lookup, aliases resolved).
pub fn registry(name: &str) -> Option<&'static Profile> {
    let n = normalize(name);
    PROVIDERS.iter().find(|p| p.registry && p.name == n)
}

const VENDOR_PREFIXES: &[(&str, &str)] = &[
    ("claude", "anthropic"),
    ("gpt", "openai"),
    ("o1", "openai"),
    ("o3", "openai"),
    ("o4", "openai"),
    ("gemini", "google"),
    ("gemma", "google"),
    ("deepseek", "deepseek"),
    ("glm", "z-ai"),
    ("kimi", "moonshotai"),
    ("minimax", "minimax"),
    ("grok", "x-ai"),
    ("qwen", "qwen"),
    ("mimo", "xiaomi"),
    ("trinity", "arcee-ai"),
    ("nemotron", "nvidia"),
    ("llama", "meta-llama"),
    ("step", "stepfun"),
];
/// Providers whose APIs consume `vendor/model` slugs.
pub const AGGREGATORS: &[&str] = &["openrouter", "nous", "ai-gateway", "kilocode"];
const MATCHING_PREFIX_STRIP: &[&str] = &[
    "zai",
    "kimi-coding",
    "kimi-coding-cn",
    "minimax",
    "minimax-oauth",
    "minimax-cn",
    "alibaba",
    "qwen-oauth",
    "xiaomi",
    "arcee",
    "ollama-cloud",
    "nebius-token-factory",
    "custom",
    "gemini",
    "xai",
];
// ponytail: static copy of `static_catalog("nvidia")` @ pin; refresh with the pin.
const NVIDIA_CATALOG: &[&str] = &[
    "nvidia/nemotron-3.5-super-vl-120b-a12b",
    "nvidia/nemotron-3-ultra-550b-a55b",
    "nvidia/nemotron-3-super-120b-a12b",
    "nvidia/nemotron-3.5-lightning-30b-a3b",
    "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning",
    "z-ai/glm-5.3",
    "z-ai/glm-5.2",
    "moonshotai/kimi-k2.6",
    "minimaxai/minimax-m3",
];

/// `opencode_provider_family`.
pub fn opencode_family(provider: &str) -> Option<&'static str> {
    let raw = provider.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return None;
    }
    let c = normalize(&raw);
    ["opencode-go", "opencode-zen"]
        .into_iter()
        .find(|f| c == *f)
        .or_else(|| {
            ["opencode-go", "opencode-zen"]
                .into_iter()
                .find(|f| raw.starts_with(f))
        })
}

/// `detect_vendor`.
pub fn detect_vendor(model: &str) -> Option<String> {
    let name = model.trim();
    if name.is_empty() {
        return None;
    }
    if let Some((v, _)) = name.split_once('/') {
        return (!v.is_empty()).then(|| v.to_ascii_lowercase());
    }
    let lower = name.to_ascii_lowercase();
    let first = lower.split('-').next().unwrap_or("");
    VENDOR_PREFIXES
        .iter()
        .find(|(p, _)| *p == first)
        .or_else(|| VENDOR_PREFIXES.iter().find(|(p, _)| lower.starts_with(p)))
        .map(|(_, v)| v.to_string())
}

fn strip_matching_prefix(model: &str, target: &str) -> String {
    let cut = [model.find('/'), model.find(':')]
        .into_iter()
        .flatten()
        .min();
    let Some(cut) = cut else { return model.into() };
    let (prefix, rest) = (&model[..cut], &model[cut + 1..]);
    if prefix.trim().is_empty() || rest.trim().is_empty() {
        return model.into();
    }
    let t = normalize(target);
    let matches = if t == "custom" {
        prefix.trim().eq_ignore_ascii_case("custom")
    } else {
        normalize(prefix) == t
    };
    if matches {
        rest.trim().into()
    } else {
        model.into()
    }
}

/// `normalize_model_for_provider`: the model id the provider's API expects.
pub fn normalize_model_for_provider(model: &str, provider: &str) -> String {
    let name = model.trim();
    if name.is_empty() {
        return String::new();
    }
    let p = normalize(provider);
    if AGGREGATORS.contains(&p.as_str()) {
        return match detect_vendor(name) {
            Some(v) if !name.contains('/') => format!("{v}/{name}"),
            _ => name.into(),
        };
    }
    if let Some(fam) = opencode_family(&p) {
        let n = match name.split_once('/') {
            Some((_, r)) if !r.trim().is_empty() => r.trim(),
            _ => name,
        };
        return if fam == "opencode-zen" && n.to_ascii_lowercase().starts_with("claude-") {
            n.replace('.', "-")
        } else {
            n.into()
        };
    }
    match p.as_str() {
        "anthropic" => {
            let bare = strip_matching_prefix(name, &p);
            if bare.contains('/') {
                bare
            } else {
                bare.replace('.', "-")
            }
        }
        "openai-codex" => {
            let s = strip_matching_prefix(name, &p);
            if s == name && (name.starts_with("openai/") || name.starts_with("openai:")) {
                name[7..].into()
            } else {
                s
            }
        }
        "deepseek" => {
            let bare = strip_matching_prefix(name, &p);
            if bare.contains('/') {
                return bare;
            }
            let b = bare.to_ascii_lowercase();
            if b == "deepseek-chat" || b == "deepseek-reasoner" {
                "deepseek-flash".into()
            } else {
                b
            }
        }
        "nvidia" if !name.contains('/') => {
            let needle = name.to_ascii_lowercase();
            let hits: Vec<&&str> = NVIDIA_CATALOG
                .iter()
                .filter(|e| {
                    e.split_once('/')
                        .is_some_and(|(_, r)| r.to_ascii_lowercase() == needle)
                })
                .collect();
            if hits.len() == 1 {
                hits[0].to_string()
            } else {
                name.into()
            }
        }
        _ if MATCHING_PREFIX_STRIP.contains(&p.as_str()) => {
            let r = strip_matching_prefix(name, &p);
            if p == "xiaomi" {
                r.to_ascii_lowercase()
            } else {
                r
            }
        }
        _ => name.into(),
    }
}

/// `hermes_user_agent(product)`.
pub fn user_agent(product: &str) -> String {
    format!("{product}/{}", env!("CARGO_PKG_VERSION"))
}

/// Resolved `default_headers` for a profile.
pub fn default_headers(h: Headers) -> Vec<(&'static str, String)> {
    const REF: (&str, &str) = ("HTTP-Referer", "https://hermes-agent.nousresearch.com");
    const TITLE: (&str, &str) = ("X-Title", "Hermes Agent");
    let s = |(k, v): (&'static str, &str)| (k, v.to_string());
    match h {
        Headers::None => vec![],
        Headers::Attribution => vec![s(REF), s(TITLE)],
        Headers::AttributionUa => vec![s(REF), s(TITLE), ("User-Agent", user_agent("HermesAgent"))],
        Headers::Kimi => vec![
            s(REF),
            s(TITLE),
            ("User-Agent", user_agent("HermesAgent")),
            ("Accept-Encoding", "gzip".into()),
        ],
        Headers::UaHermesAgent => vec![("User-Agent", user_agent("HermesAgent"))],
        Headers::UaHermesDashAgent => vec![("User-Agent", user_agent("Hermes-Agent"))],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_resolve_hardcoded_first() {
        assert_eq!(normalize("Claude"), "anthropic");
        assert_eq!(normalize("ollama"), "custom");
        assert_eq!(normalize("solar"), "upstage");
        assert_eq!(normalize("nebius"), "nebius-token-factory");
        assert_eq!(normalize("unknown-x"), "unknown-x");
        assert_eq!(get("dashscope-cn").map(|p| p.name), Some("alibaba-cn"));
        assert!(get("tencent-tokenplan").is_none(), "registry row only");
        assert!(registry("openrouter").is_none());
    }

    #[test]
    fn names_are_unique() {
        let mut names: Vec<_> = PROVIDERS.iter().map(|p| p.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), PROVIDERS.len());
    }
}
