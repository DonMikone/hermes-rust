//! Provider error classification (`agent/error_classifier.py`): every failure maps to a
//! [`FailoverReason`] plus recovery hints (retry, compress, rotate credential, fall back).
//!
//! ponytail: no plugin/MoA stages, no Nous anonymous welcome-tier stage (Portal login is out of
//! scope) and no Gemini-native prompt-block marker; those stages never fire for hermes-rs routes.

use crate::retry;
use crate::transport::LlmError;
use crate::url;
use fancy_regex::Regex as FRegex;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

/// Why an API call failed, and therefore how to recover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum FailoverReason {
    Auth,
    AuthPermanent,
    Billing,
    RateLimit,
    UpstreamRateLimit,
    UpstreamBlocked,
    RegionBlocked,
    Overloaded,
    ServerError,
    Timeout,
    SslCertVerification,
    ContextOverflow,
    PayloadTooLarge,
    ImageTooLarge,
    ImageCorrupt,
    ModelNotFound,
    ProviderPolicyBlocked,
    DataPolicyDenied,
    ContentPolicyBlocked,
    GuardrailBlocked,
    ModelEntitlement,
    IncompleteResponse,
    FormatError,
    RoleAlternation,
    InvalidEncryptedContent,
    MultimodalToolContentUnsupported,
    ReasoningMandatory,
    ReasoningConfiguration,
    ThinkingSignature,
    LongContextTier,
    OauthLongContextBetaForbidden,
    LlamaCppGrammarPattern,
    Unknown,
}

impl FailoverReason {
    /// Upstream enum value (snake_case).
    pub fn as_str(self) -> &'static str {
        use FailoverReason::*;
        match self {
            Auth => "auth",
            AuthPermanent => "auth_permanent",
            Billing => "billing",
            RateLimit => "rate_limit",
            UpstreamRateLimit => "upstream_rate_limit",
            UpstreamBlocked => "upstream_blocked",
            RegionBlocked => "region_blocked",
            Overloaded => "overloaded",
            ServerError => "server_error",
            Timeout => "timeout",
            SslCertVerification => "ssl_cert_verification",
            ContextOverflow => "context_overflow",
            PayloadTooLarge => "payload_too_large",
            ImageTooLarge => "image_too_large",
            ImageCorrupt => "image_corrupt",
            ModelNotFound => "model_not_found",
            ProviderPolicyBlocked => "provider_policy_blocked",
            DataPolicyDenied => "data_policy_denied",
            ContentPolicyBlocked => "content_policy_blocked",
            GuardrailBlocked => "guardrail_blocked",
            ModelEntitlement => "model_entitlement",
            IncompleteResponse => "incomplete_response",
            FormatError => "format_error",
            RoleAlternation => "role_alternation",
            InvalidEncryptedContent => "invalid_encrypted_content",
            MultimodalToolContentUnsupported => "multimodal_tool_content_unsupported",
            ReasoningMandatory => "reasoning_mandatory",
            ReasoningConfiguration => "reasoning_configuration",
            ThinkingSignature => "thinking_signature",
            LongContextTier => "long_context_tier",
            OauthLongContextBetaForbidden => "oauth_long_context_beta_forbidden",
            LlamaCppGrammarPattern => "llama_cpp_grammar_pattern",
            Unknown => "unknown",
        }
    }

    /// Parse the upstream value.
    pub fn parse(s: &str) -> Option<Self> {
        use FailoverReason::*;
        [
            Auth,
            AuthPermanent,
            Billing,
            RateLimit,
            UpstreamRateLimit,
            UpstreamBlocked,
            RegionBlocked,
            Overloaded,
            ServerError,
            Timeout,
            SslCertVerification,
            ContextOverflow,
            PayloadTooLarge,
            ImageTooLarge,
            ImageCorrupt,
            ModelNotFound,
            ProviderPolicyBlocked,
            DataPolicyDenied,
            ContentPolicyBlocked,
            GuardrailBlocked,
            ModelEntitlement,
            IncompleteResponse,
            FormatError,
            RoleAlternation,
            InvalidEncryptedContent,
            MultimodalToolContentUnsupported,
            ReasoningMandatory,
            ReasoningConfiguration,
            ThinkingSignature,
            LongContextTier,
            OauthLongContextBetaForbidden,
            LlamaCppGrammarPattern,
            Unknown,
        ]
        .into_iter()
        .find(|r| r.as_str() == s.trim().to_ascii_lowercase())
    }

    /// `TRANSIENT_REASONS`.
    pub fn is_transient(self) -> bool {
        matches!(self, Self::Timeout | Self::Overloaded | Self::ServerError)
    }

    /// `CONTEXT_PRESSURE_REASONS`.
    pub fn is_context_pressure(self) -> bool {
        matches!(
            self,
            Self::ContextOverflow | Self::PayloadTooLarge | Self::LongContextTier
        )
    }

    /// `RETRYABLE_CLIENT_REASONS`.
    pub fn is_retryable_client(self) -> bool {
        self.is_context_pressure()
            || matches!(
                self,
                Self::RateLimit
                    | Self::UpstreamRateLimit
                    | Self::Overloaded
                    | Self::ThinkingSignature
            )
    }

    /// `POLICY_REFUSAL_REASONS`.
    pub fn is_policy_refusal(self) -> bool {
        matches!(
            self,
            Self::DataPolicyDenied | Self::ContentPolicyBlocked | Self::GuardrailBlocked
        )
    }
}

/// `ClassifiedError`.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassifiedError {
    pub reason: FailoverReason,
    pub status_code: Option<u16>,
    pub provider: String,
    pub model: String,
    pub message: String,
    /// Extra context (`reset_at` epoch seconds, `quota_exhausted`, `transport`, …).
    pub error_context: Map<String, Value>,
    pub retryable: bool,
    pub should_compress: bool,
    pub should_rotate_credential: bool,
    pub should_fallback: bool,
}

impl ClassifiedError {
    /// Auth failure (transient or permanent).
    pub fn is_auth(&self) -> bool {
        matches!(
            self.reason,
            FailoverReason::Auth | FailoverReason::AuthPermanent
        )
    }

    /// Billing verdict from a pattern that may be a disguised content filter.
    pub fn billing_unverified(&self) -> bool {
        self.error_context
            .get("billing_unverified")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

/// A provider failure as seen by the classifier.
#[derive(Debug, Clone, Default)]
pub struct ApiError {
    pub status: Option<u16>,
    /// Parsed JSON error body (`{}` when none).
    pub body: Map<String, Value>,
    /// `str(error)`; for HTTP errors `Error code: <status> - <body>`.
    pub text: String,
    /// Python exception type name equivalent (`APITimeoutError`, `ReadTimeout`, …); `""` for HTTP errors.
    pub error_type: String,
    pub headers: Vec<(String, String)>,
    /// A builtin `TimeoutError`/`ConnectionError`/`OSError`.
    pub os_error: bool,
}

impl ApiError {
    /// Classifier view of an [`LlmError`].
    pub fn from_llm(e: &LlmError) -> Self {
        let parse = |b: &str| {
            serde_json::from_str::<Value>(b)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()
        };
        match e {
            LlmError::Http {
                status,
                body,
                headers,
                ..
            } => ApiError {
                status: Some(*status),
                body: parse(body),
                text: format!("Error code: {status} - {body}"),
                headers: headers.clone(),
                ..Default::default()
            },
            LlmError::ProviderStream { status, body } => {
                let b = parse(body);
                ApiError {
                    status: *status,
                    text: if b.is_empty() {
                        body.clone()
                    } else {
                        String::new()
                    },
                    body: b,
                    error_type: "ProviderStreamError".into(),
                    ..Default::default()
                }
            }
            LlmError::Transport(m) => {
                let t = if m.to_ascii_lowercase().contains("timed out") {
                    "APITimeoutError"
                } else {
                    "APIConnectionError"
                };
                ApiError {
                    text: m.clone(),
                    error_type: t.into(),
                    ..Default::default()
                }
            }
            LlmError::EmptyStream(m) => ApiError {
                text: m.clone(),
                error_type: "EmptyStreamError".into(),
                ..Default::default()
            },
            LlmError::Request(m) => ApiError {
                text: m.clone(),
                error_type: "ValueError".into(),
                ..Default::default()
            },
        }
    }
}

/// Routing facts the classifier needs besides the error.
#[derive(Debug, Clone)]
pub struct ClassifyCtx<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub base_url: &'a str,
    pub approx_tokens: u64,
    pub context_length: u64,
    pub num_messages: usize,
}

impl Default for ClassifyCtx<'_> {
    fn default() -> Self {
        ClassifyCtx {
            provider: "",
            model: "",
            base_url: "",
            approx_tokens: 0,
            context_length: 200_000,
            num_messages: 0,
        }
    }
}

// ── Pattern tables ──────────────────────────────────────────────────────

const BILLING: &[&str] = &[
    "insufficient credits",
    "insufficient_quota",
    "insufficient balance",
    "credit balance",
    "credits exhausted",
    "credits have been exhausted",
    "requires available credits",
    "account balance is too low",
    "no usable credits",
    "top up your credits",
    "payment required",
    "billing hard limit",
    "exceeded your current quota",
    "account is deactivated",
    "plan does not include",
    "out of extra usage",
    "out of funds",
    "run out of funds",
    "balance_depleted",
    "insufficient funds",
    "can only afford",
    "budget limit exceeded",
    "model_not_supported_on_free_tier",
    "not available on the free tier",
    "isn't available on the free tier",
    "hard billing limit",
];
const LONG_QUOTA_WINDOW: &[&str] = &[
    "tokens per day",
    "daily limit",
    "daily quota",
    "weekly usage limit",
    "weekly limit",
    "reached your session usage limit",
];
const QUOTA_WINDOW_EXTRA: &[&str] = &[
    "quota exceeded",
    "quota_exceeded",
    "upgrade for higher limits",
];
const ACCOUNT_WALL_EXTRA: &[&str] = &[
    "key limit exceeded",
    "spending limit",
    "budget limit",
    "requires a subscription",
    "upgrade for access",
];
const WALL_WORDS_EXTRA: &[&str] = &["quota", "billing", "free tier", "free-tier"];
const RESOURCE_EXHAUSTED: &[&str] = &[
    "resource exhausted",
    "resource_exhausted",
    "resource-exhausted",
    "resourceexhausted",
];
const UNVERIFIED_BILLING: &[&str] = &["out of extra usage"];
const XAI_SPENDING_LIMIT: &str = "personal-team-blocked:spending-limit";
const NOUS_USAGE_WINDOW_402: &str = "usage_window_and_credits_exhausted";
const BILLING_CODES: &[&str] = &[
    "insufficient_quota",
    "billing_not_active",
    "payment_required",
    "insufficient_credits",
    "no_usable_credits",
    "balance_depleted",
    "model_not_supported_on_free_tier",
    "member_spend_cap_exceeded",
    "terminal_quota_exhausted",
    XAI_SPENDING_LIMIT,
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
    "project_spend_limit_exceeded",
    "insufficient_credits_for_paid_model",
];
const RATE_LIMIT: &[&str] = &[
    "rate limit",
    "rate_limit",
    "too many requests",
    "throttled",
    "requests per minute",
    "tokens per minute",
    "requests per day",
    "try again in",
    "please retry after",
    "resource exhausted",
    "resource_exhausted",
    "resource-exhausted",
    "resourceexhausted",
    "rate increased too quickly",
    "throttlingexception",
    "too many concurrent requests",
    "servicequotaexceededexception",
    "throttling",
];
const OVERLOADED: &[&str] = &[
    "overloaded",
    "temporarily overloaded",
    "service is temporarily overloaded",
    "service may be temporarily overloaded",
    "server is overloaded",
    "server overloaded",
    "server overload",
    "server_overload",
    "service overloaded",
    "service is overloaded",
    "upstream overloaded",
    "currently overloaded",
    "upstream model provider is temporarily unavailable. please try again in a moment.",
    "at capacity",
    "over capacity",
];
const USAGE_LIMIT: &[&str] = &[
    "usage limit",
    "quota",
    "limit exceeded",
    "key limit exceeded",
];
const USAGE_LIMIT_TRANSIENT: &[&str] = &[
    "try again",
    "retry",
    "resets at",
    "reset in",
    "resets in",
    "reset after",
    "available in",
    "wait",
    "requests remaining",
    "periodic",
    "window",
    "per minute",
    "per second",
];
const PAYLOAD_TOO_LARGE: &[&str] = &[
    "request entity too large",
    "payload too large",
    "error code: 413",
    "request_too_large",
    "request exceeds the maximum size",
];
const IMAGE_TOO_LARGE: &[&str] = &[
    "image exceeds",
    "image too large",
    "image_too_large",
    "image size exceeds",
    "image dimensions exceed",
    "dimensions exceed max allowed size",
    "max allowed size: 8000",
    "media exceeds",
    "media too large",
    "patches after processing",
    "make sure your payload is below",
    "streamreadconstraints.getmaxstringlength",
];
const IMAGE_CORRUPT: &[&str] = &[
    "invalid png image",
    "invalid jpeg image",
    "base64 string of provided image cannot be decoded",
    "downloaded response does not contain a valid jpg, png, webp, or ico image",
];
const MULTIMODAL_TOOL: &[&str] = &[
    "text is not set",
    "tool message content must be a string",
    "tool content must be a string",
    "tool message must be a string",
    "expected string, got list",
    "expected string, got array",
    "tool_call.content must be string",
    "tool.content.str",
    "input should be a valid string",
    "chatcompletionrequesttoolmessagecontent",
];
const MEMORY_CEILING: &[&str] = &[
    "memory guard",
    "memory limit exceeded",
    "memory_guard_tier",
    "dynamic ceiling",
    "memory ceiling",
    "available memory",
    "out of memory",
    "insufficient memory",
    "prefill would require",
    "predicted peak would",
    "prefill safety cap",
    "metal_cap",
];
const CONTEXT_OVERFLOW_CODES: &[&str] = &["context_length_exceeded", "context_window_exceeded"];
const MEMORY_CEILING_CODES: &[&str] = &[
    "prefill_memory_exceeded",
    "prefill_memory_aborted",
    "omlx_prefill_memory_exceeded",
];
const TGI_OVERFLOW: &[&str] = &[
    "`inputs` tokens + `max_new_tokens`",
    "`inputs` must have less than",
];
const CONTEXT_OVERFLOW: &[&str] = &[
    "context length",
    "context size",
    "maximum context",
    "token limit",
    "too many tokens",
    "reduce the length",
    "exceeds the limit",
    "context window",
    "prompt is too long",
    "prompt exceeds max length",
    "max_tokens",
    "maximum number of tokens",
    "exceeds the max_model_len",
    "max_model_len",
    "prompt length",
    "input is too long",
    "maximum model length",
    "context length exceeded",
    "truncating input",
    "slot context",
    "n_ctx_slot",
    "超过最大长度",
    "上下文长度",
    "tokens in request more than max tokens allowed",
    "input is too long",
    "max input token",
    "input token",
    "exceeds the maximum number of input tokens",
    "maximum allowed input length",
    "exceeds maximum input length",
    "`inputs` tokens + `max_new_tokens`",
    "`inputs` must have less than",
    "range of input length should be",
    "must be less than max_seq_len",
];
const AUTH_400: &[&str] = &[
    "incorrect api key provided",
    "api key not valid",
    "api_key_invalid",
    "no connected db",
    "no api key passed in",
];
/// Codex says this ChatGPT account cannot use the model.
pub const CODEX_ACCOUNT_MODEL_ENTITLEMENT_MARKER: &str =
    "model is not supported when using codex with a chatgpt account";
const ROUTE_MODEL_REJECTION: &[&str] = &[
    "model is not supported",
    "model_not_supported",
    "does not support this model",
    "is not supported when using",
    "not supported with this",
    "not supported for this account",
];
const MODEL_NOT_FOUND: &[&str] = &[
    "is not a valid model",
    "invalid model",
    "model not found",
    "model_not_found",
    "does not exist",
    "no such model",
    "unknown model",
    "unsupported model",
    "no endpoints found that support tool use",
    "openrouter catalog",
    "is no longer free",
];
const NO_USER_QUERY: &str = "no user query found";
const INVALID_MESSAGE_BODY: &[&str] = &[
    "must have non-empty content",
    "messages must have non-empty",
    "invalid_request_body",
    "text content blocks must be non-empty",
    "content field is required",
    "messages: at least one message is required",
    NO_USER_QUERY,
];
const ROLE_ALTERNATION: &[&str] = &[
    "roles must alternate",
    "role must alternate",
    "must alternate between",
    "consecutive user messages",
    "consecutive messages with the same role",
    "consecutive messages of the same role",
    "same role in a row",
    "multiple user messages in a row",
    "adjacent messages with the same role",
];
const MALFORMED_TOOL_ARGS: &[&str] = &[
    "invalid tool call arguments",
    "invalid tool_call arguments",
    "invalid tool_calls arguments",
    "invalid function call arguments",
    "invalid function_call arguments",
    "tool call arguments are invalid",
    "tool_call arguments are invalid",
    "function call arguments are invalid",
    "function_call arguments are invalid",
];
const REQUEST_VALIDATION: &[&str] = &[
    "unknown parameter",
    "unsupported parameter",
    "unrecognized request argument",
    "invalid_request_error",
    "unknown_parameter",
    "unsupported_parameter",
];
const PARAM_REJECTION_WORDS: &[&str] = &["not supported", "unsupported", "unknown", "unrecognized"];
const THINKING_MUTATION: &[&str] = &[
    "signature",
    "cannot be modified",
    "must remain as they were",
];
const PROVIDER_POLICY_BLOCKED: &[&str] = &[
    "no endpoints available matching your guardrail",
    "no endpoints available matching your data policy",
    "no endpoints found matching your data policy",
];
const ACCOUNT_POLICY_BLOCK: &[&str] = &["blocked for a previous policy violation"];
const CONTENT_POLICY_BLOCKED: &[&str] = &[
    "flagged for possible cybersecurity risk",
    "trusted access for cyber",
    "violates our usage policies",
    "violates openai's usage policies",
    "your request was flagged by",
    "prompt was flagged by our safety",
    "responses cannot be generated due to safety",
    "content_filter",
    "responsibleaipolicyviolation",
    "new_sensitive",
    "content exists risk",
    "data may contain inappropriate content",
    "data_inspection_failed",
];
const PROMPT_INJECTION_GUARDRAIL: &[&str] = &["prompt injection patterns detected"];
const AUTH: &[&str] = &[
    "invalid api key",
    "invalid_api_key",
    "gateway_auth_failed",
    "authentication",
    "unauthorized",
    "error code: 401",
    "forbidden",
    "invalid token",
    "token expired",
    "token revoked",
    "access denied",
    "access token has been revoked",
    "failed to extract accountid from token",
];
const EMPTY_PROVIDER_RESPONSE: &[&str] = &[
    "returned an empty response",
    "empty response despite retries",
    "provider returned an empty response",
    "model returning empty responses",
    "empty response stream",
];
const TIMEOUT_MESSAGE: &[&str] = &[
    "timed out",
    "turn timed out",
    "request timed out",
    "deadline exceeded",
    "operation timed out",
    "upstream timed out",
];
const CONNECTION_MESSAGE: &[&str] = &[
    "connection refused",
    "econnrefused",
    "no route to host",
    "network is unreachable",
    "network unreachable",
    "name or service not known",
    "temporary failure in name resolution",
    "nodename nor servname provided",
    "getaddrinfo failed",
    "getaddrinfo enotfound",
    "eai_again",
    "fetch failed",
    "failed to fetch",
    "upstream connect error",
];
const TRANSPORT_ERROR_TYPES: &[&str] = &[
    "ReadTimeout",
    "ConnectTimeout",
    "PoolTimeout",
    "ConnectError",
    "RemoteProtocolError",
    "ConnectionError",
    "ConnectionResetError",
    "ConnectionAbortedError",
    "BrokenPipeError",
    "TimeoutError",
    "ReadError",
    "ServerDisconnectedError",
    "SSLError",
    "SSLZeroReturnError",
    "SSLWantReadError",
    "SSLWantWriteError",
    "SSLEOFError",
    "SSLSyscallError",
    "APIConnectionError",
    "APITimeoutError",
];
const TRANSPORT_TYPE_MARKERS: &[&str] = &["Connection", "Timeout", "DNS", "SSL"];
const SERVER_DISCONNECT: &[&str] = &[
    "server disconnected",
    "peer closed connection",
    "connection reset by peer",
    "connection was closed",
    "network connection lost",
    "unexpected eof",
    "incomplete chunked read",
];
const PREMATURE_CLOSE: &[&str] = &[
    "connection reset",
    "response ended prematurely",
    "remoteprotocolerror",
    "localprotocolerror",
];
const SSL_CERT_VERIFY: &[&str] = &[
    "certificate verify failed",
    "certificate_verify_failed",
    "unable to get local issuer certificate",
    "self-signed certificate",
    "self signed certificate",
    "certificate has expired",
    "hostname mismatch, certificate is not valid",
    "unable to verify the first certificate",
];
const SSL_TRANSIENT: &[&str] = &[
    "bad record mac",
    "ssl alert",
    "tls alert",
    "ssl handshake failure",
    "tlsv1 alert",
    "sslv3 alert",
    "bad_record_mac",
    "ssl_alert",
    "tls_alert",
    "tls_alert_internal_error",
    "[ssl:",
];
const UPSTREAM_BLOCKED: &[&str] = &[
    "your request was blocked",
    "request blocked",
    "sorry, you have been blocked",
    "enable javascript and cookies to continue",
    "cdn-cgi/challenge-platform",
    "cf-browser-verification",
    "challenge-error-text",
    "__cf_chl",
    "cf-error-details",
    "attention required! | cloudflare",
    "unable to load site",
    "cloudflare ray id",
];
const REGION_BLOCKED: &[&str] = &[
    "unsupported_country_region_territory",
    "country, region, or territory not supported",
    "not available in your country",
    "not available in your region",
    "not supported in your region",
    "user location is not supported",
    "region is not supported",
];
const STREAM_RENDER_ERROR: &[&str] = &[
    "error rendering",
    "rendering prompt",
    "jinja template",
    "jinja render",
];
const REASONING_MANDATORY_PATTERN: &str = "reasoning is mandatory";
/// Phrases a provider uses to reject a request parameter.
pub const UNSUPPORTED_PARAM_MARKERS: &[&str] = &[
    "unsupported parameter",
    "unsupported_parameter",
    "not supported",
    "does not support",
    "doesn't support",
    "is deprecated for this model",
    "unknown parameter",
    "unrecognized request argument",
    "unrecognized parameter",
    "invalid parameter",
    "extra inputs are not permitted",
    "invalid option: expected one of",
];
const REASONING_REQUIRED: &[&str] = &[
    "mandatory",
    "cannot be disabled",
    "can't be disabled",
    "must be enabled",
    "is required",
    "always enabled",
    "cannot be turned off",
];
const REASONING_LEVEL_REJECTION: &[&str] = &["must be one of", "invalid value for"];
const REASONING_CONFLICT: &[&str] = &[
    "conflicting values",
    "both provided",
    "mutually exclusive",
    "cannot be used together",
];
const CONNECT_REFUSAL: &[&str] = &[
    "all connection attempts failed",
    "connection refused",
    "connectionrefused",
    "econnrefused",
    "connection aborted",
    "connection reset by peer",
    "no route to host",
    "network is unreachable",
    "network unreachable",
];
const RESET_FIELDS: &[&str] = &["resets_in_seconds", "resets_at", "reset_at", "retry_after"];
const RESET_HEADERS: &[&str] = &["retry-after", "x-ratelimit-reset"];
const CODEX_MASKED_REPLAY: &str = "request blocked.";
const CODEX_UNSUPPORTED_CONTENT: &str = "unsupported content type";

static BYTE_SIZE_SUBJECT: LazyLock<FRegex> = LazyLock::new(|| {
    FRegex::new(
        r"(?<!response )\b(?:(?:request ?size|(?:request )?(?:body|payload) size)(?: is)? (?:exceed|too large|too big)|request body(?: is)? too large|(?:request )?payload(?: is)? too large|\b(?:decoded|request) body exceeds \d+ bytes)",
    )
    .unwrap()
});
static BYTE_SIZE_OVERFLOW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"exceed|too large|too big").unwrap());
static TOKEN_COUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\btokens?\b").unwrap());
static REASONING_FIELD_TOKEN: LazyLock<FRegex> = LazyLock::new(|| {
    FRegex::new(r"(?<![\w\-/])(?:reasoning_effort|thinking_config|thinking_budget|enable_thinking|thinkingconfig|thinkingbudget|reasoning|thinking|think)(?![\w\-/])(?!\s+models?\b)").unwrap()
});
static REASONING_PARAM_REJECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"['"]param['"]\s*:\s*['"](?:reasoning(?:[._]effort)?|thinking(?:_config|_budget)?|enable_thinking)['"]|invalid_reasoning_effort"#).unwrap()
});
static ACCOUNT_GATING_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"is not supported (?:when using|for) this account").unwrap());
const MODEL_ID: &str = r#"(?=[^\s,]{0,64}[\d\-:/.'"`])(?>[^\s,]{1,96})(?<!:)"#;
static ACCOUNT_GATED_MODEL: LazyLock<[FRegex; 2]> = LazyLock::new(|| {
    let body = format!(
        r"(?:(?:the|this|your|requested)\s+(?:{MODEL_ID}\s+)?model(?:\s+{MODEL_ID})?|model\s+{MODEL_ID}|{MODEL_ID}\s+model)\s+$"
    );
    // [window at string start (`^` may match), window mid-string (`^` may not)]
    [
        FRegex::new(&format!(r"(?:^|[^\w\s,]\s*){body}")).unwrap(),
        FRegex::new(&format!(r"(?:[^\w\s,]\s*){body}")).unwrap(),
    ]
});
static CONNECT_TO_UPSTREAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:cannot|can't|could not|couldn't|unable to|failed to) connect to (?:the )?(?:upstream|backend|host|server|origin|endpoint|deployment)\b").unwrap()
});

fn any(msg: &str, pats: &[&str]) -> bool {
    pats.iter().any(|p| msg.contains(p))
}

fn wall(msg: &str) -> bool {
    any(msg, BILLING)
        || any(msg, LONG_QUOTA_WINDOW)
        || any(msg, QUOTA_WINDOW_EXTRA)
        || any(msg, ACCOUNT_WALL_EXTRA)
}

fn quota_window(msg: &str) -> bool {
    any(msg, LONG_QUOTA_WINDOW) || any(msg, QUOTA_WINDOW_EXTRA)
}

fn wall_words(msg: &str) -> bool {
    wall(msg) || any(msg, WALL_WORDS_EXTRA)
}

fn wall_403_404(msg: &str) -> bool {
    wall(msg) || any(msg, RESOURCE_EXHAUSTED)
}

fn floor_byte(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn window(s: &str, start: usize, end: usize) -> &str {
    &s[floor_byte(s, start)..floor_byte(s, end)]
}

fn fsearch(re: &FRegex, s: &str) -> Option<(usize, usize)> {
    re.find(s).ok().flatten().map(|m| (m.start(), m.end()))
}

/// `is_workspace_reasoning_rejection`.
pub fn is_workspace_reasoning_rejection(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("reasoning_effort_not_allowed")
        || m.contains("reasoning level isn't available for the selected model in your workspace")
}

/// `is_reasoning_level_rejection`.
pub fn is_reasoning_level_rejection(msg: &str) -> bool {
    let m = msg.to_lowercase();
    let Some((s, e)) = fsearch(&REASONING_FIELD_TOKEN, &m) else {
        return false;
    };
    any(
        window(&m, s.saturating_sub(48), e + 96),
        REASONING_LEVEL_REJECTION,
    )
}

/// `is_reasoning_required_rejection`.
pub fn is_reasoning_required_rejection(msg: &str) -> bool {
    let m = msg.to_lowercase();
    let Some((s, e)) = fsearch(&REASONING_FIELD_TOKEN, &m) else {
        return false;
    };
    any(window(&m, s.saturating_sub(48), e + 96), REASONING_REQUIRED)
        || is_reasoning_level_rejection(&m)
}

/// `is_reasoning_field_rejection`: the route refused a reasoning/thinking request field.
pub fn is_reasoning_field_rejection(msg: &str) -> bool {
    let m = msg.to_lowercase();
    if REASONING_PARAM_REJECTION.is_match(&m) {
        return true;
    }
    let Some((s, e)) = fsearch(&REASONING_FIELD_TOKEN, &m) else {
        return false;
    };
    if window(&m, s.saturating_sub(32), e + 32).contains("unsupported")
        || any(&m, UNSUPPORTED_PARAM_MARKERS)
    {
        return true;
    }
    REASONING_FIELD_TOKEN
        .find_iter(&m)
        .filter_map(Result::ok)
        .any(|mt| {
            any(
                window(&m, mt.start().saturating_sub(64), mt.end() + 96),
                REASONING_CONFLICT,
            )
        })
}

/// `names_quota_exhaustion`.
pub fn names_quota_exhaustion(text: &str) -> bool {
    let m = text.to_lowercase();
    if m.is_empty() || any(&m, OVERLOADED) {
        return false;
    }
    if m.contains("usage_limit_reached") || wall(&m) {
        return true;
    }
    any(&m, USAGE_LIMIT) && !any(&m, RATE_LIMIT)
}

fn is_byte_size_limit(msg: &str) -> bool {
    if !BYTE_SIZE_OVERFLOW.is_match(msg) || TOKEN_COUNT.is_match(msg) {
        return false;
    }
    if BYTE_SIZE_SUBJECT.is_match(msg).unwrap_or(false) {
        return true;
    }
    let cl = msg.contains("content length") || msg.contains("content-length");
    cl && msg
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
        .any(|w| ["request", "requestsize", "byte", "bytes"].contains(&w))
}

fn account_gates_model(msg: &str) -> bool {
    for tail in ACCOUNT_GATING_TAIL.find_iter(msg).take(4) {
        let start = floor_byte(msg, tail.start().saturating_sub(160));
        let hay = &msg[start..tail.start()];
        let re = &ACCOUNT_GATED_MODEL[usize::from(start > 0)];
        if re.is_match(hay).unwrap_or(false) {
            return !wall_words(msg);
        }
    }
    false
}

fn reasoning_stale_floor(model: &str) -> Option<f64> {
    const FLOORS: &[(f64, &[&str])] = &[
        (
            600.0,
            &[
                "nemotron-3-ultra",
                "nemotron-3-super",
                "nemotron-3.5-super-vl",
                "deepseek-r1",
                "deepseek-reasoner",
                "deepseek-flash",
                "deepseek-v4-flash",
                "deepseek-v4.1-flash",
                "deepseek-v4-pro",
                "o1",
                "o1-mini",
                "o1-pro",
                "o1-preview",
                "o3",
                "o3-pro",
                "gpt-5.6",
                "gpt-6",
                "claude-fable",
                "claude-mythos",
                "gemini-4",
            ],
        ),
        (
            300.0,
            &[
                "nemotron-3-nano",
                "nemotron-3.5-lightning",
                "qwq-32b",
                "o3-mini",
                "o4-mini",
                "grok-4-fast-reasoning",
                "grok-4.20-reasoning",
                "grok-4.5",
                "grok-4.6",
                "ox-alpha",
                "x-preview-f-free",
                "inkling",
                "minimax-m2",
            ],
        ),
        (240.0, &["claude-opus-4", "claude-opus-5"]),
        (
            180.0,
            &[
                "qwen3",
                "claude-sonnet-5",
                "claude-sonnet-4.5",
                "claude-sonnet-4.6",
                "grok-4-fast-non-reasoning",
            ],
        ),
    ];
    let name = model.trim().to_lowercase();
    let name = name.rsplit('/').next().unwrap_or("");
    let mut slugs: Vec<(&str, f64)> = FLOORS
        .iter()
        .flat_map(|(f, s)| s.iter().map(move |x| (*x, *f)))
        .collect();
    slugs.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
    slugs
        .into_iter()
        .find(|(s, _)| {
            name.strip_prefix(s)
                .is_some_and(|r| r.is_empty() || r.starts_with(['-', '.', '_', ':']))
        })
        .map(|(_, f)| f)
}

/// Public: `get_reasoning_stale_timeout_floor`.
pub fn reasoning_stale_timeout_floor(model: &str) -> Option<f64> {
    reasoning_stale_floor(model)
}

// ── Verdicts ────────────────────────────────────────────────────────────

#[derive(Clone)]
struct Verdict {
    reason: FailoverReason,
    retryable: bool,
    compress: bool,
    rotate: bool,
    fallback: bool,
    ctx: Map<String, Value>,
}

fn v(reason: FailoverReason) -> Verdict {
    Verdict {
        reason,
        retryable: true,
        compress: false,
        rotate: false,
        fallback: false,
        ctx: Map::new(),
    }
}

use FailoverReason as R;

fn rotate_fallback(mut x: Verdict) -> Verdict {
    x.rotate = true;
    x.fallback = true;
    x
}
fn abort_fallback(mut x: Verdict) -> Verdict {
    x.retryable = false;
    x.fallback = true;
    x
}
fn billing() -> Verdict {
    let mut x = rotate_fallback(v(R::Billing));
    x.retryable = false;
    x
}
fn rate_limit() -> Verdict {
    rotate_fallback(v(R::RateLimit))
}
fn auth_rotate() -> Verdict {
    let mut x = rotate_fallback(v(R::Auth));
    x.retryable = false;
    x
}
fn model_entitlement() -> Verdict {
    let mut x = rotate_fallback(v(R::ModelEntitlement));
    x.retryable = false;
    x
}
fn compress(r: FailoverReason) -> Verdict {
    let mut x = v(r);
    x.compress = true;
    x
}
fn with_ctx(mut x: Verdict, k: &str, val: Value) -> Verdict {
    x.ctx.insert(k.into(), val);
    x
}
fn billing_hints(msg: &str) -> Verdict {
    let mut b = billing();
    if any(msg, UNVERIFIED_BILLING) {
        b.ctx.insert("billing_unverified".into(), json!(true));
        b.ctx.insert("possible_content_filter".into(), json!(true));
    }
    b
}
fn malformed_tool_args() -> Verdict {
    let mut x = v(R::FormatError);
    x.retryable = false;
    x
}
fn reasoning_configuration() -> Verdict {
    let mut x = v(R::ReasoningConfiguration);
    x.retryable = false;
    x
}

fn image_tool_rules(msg: &str) -> Option<Verdict> {
    if any(msg, MULTIMODAL_TOOL) {
        Some(v(R::MultimodalToolContentUnsupported))
    } else if any(msg, IMAGE_CORRUPT) {
        Some(v(R::ImageCorrupt))
    } else if any(msg, IMAGE_TOO_LARGE) {
        Some(v(R::ImageTooLarge))
    } else {
        None
    }
}

fn overflow_as_5xx(msg: &str) -> Option<Verdict> {
    if any(msg, EMPTY_PROVIDER_RESPONSE) {
        Some(v(R::ServerError))
    } else if any(msg, MEMORY_CEILING) {
        Some(v(R::Overloaded))
    } else if any(msg, CONTEXT_OVERFLOW) {
        Some(compress(R::ContextOverflow))
    } else {
        None
    }
}

struct Ctx<'a> {
    status: Option<u16>,
    body: &'a Map<String, Value>,
    msg: String,
    error_type: &'a str,
    os_error: bool,
    headers: &'a [(String, String)],
    code: String,
    provider: String,
    model: String,
    base_url: &'a str,
    approx_tokens: u64,
    context_length: u64,
    num_messages: usize,
}

impl Ctx<'_> {
    fn large_session(&self, frac: f64, tokens: u64, messages: usize) -> bool {
        self.approx_tokens as f64 > self.context_length as f64 * frac
            || (self.context_length <= 256_000
                && (self.approx_tokens > tokens || self.num_messages > messages))
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn error_obj(body: &Map<String, Value>) -> Option<&Map<String, Value>> {
    body.get("error").and_then(Value::as_object)
}

fn error_payload(body: &Map<String, Value>) -> &Map<String, Value> {
    error_obj(body).unwrap_or(body)
}

fn str_of(v: Option<&Value>) -> String {
    v.map(crate::effort::py_str).unwrap_or_default()
}

fn code_from_payload(payload: &Map<String, Value>, top_keys: &[&str], peek: bool) -> String {
    if let Some(eo) = payload.get("error").and_then(Value::as_object) {
        let mut code = eo
            .get("code")
            .filter(|v| truthy(v))
            .or_else(|| eo.get("type").filter(|v| truthy(v)))
            .cloned()
            .unwrap_or(json!(""));
        if !code.is_string() {
            code = eo
                .get("status")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(code);
        }
        if let Some(s) = code
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "400")
        {
            return s.to_string();
        }
        if peek
            && let Some(m) = eo.get("message").and_then(Value::as_str)
            && m.trim().starts_with('{')
            && let Some(inner) = serde_json::from_str::<Value>(m)
                .ok()
                .and_then(|v| v.as_object().cloned())
        {
            let nested = code_from_payload(&inner, &["code", "error_code"], false);
            if !nested.is_empty() {
                return nested;
            }
        }
    }
    let code = top_keys
        .iter()
        .find_map(|k| payload.get(*k).filter(|v| truthy(v)));
    let text = match code {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    if text == "400" { String::new() } else { text }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn openrouter_wrapped_message(eo: &Map<String, Value>) -> String {
    eo.get("metadata")
        .and_then(|m| m.get("raw"))
        .and_then(Value::as_str)
        .and_then(|r| serde_json::from_str::<Value>(r).ok())
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .map(|m| crate::effort::py_str(m).to_lowercase())
        })
        .unwrap_or_default()
}

fn build_error_msg(text: &str, body: &Map<String, Value>) -> String {
    let raw = text.to_lowercase();
    let (mut body_msg, mut meta) = (String::new(), String::new());
    if !body.is_empty() {
        let eo = error_obj(body);
        body_msg = eo
            .map(|e| str_of(e.get("message").filter(|m| truthy(m))).to_lowercase())
            .unwrap_or_default();
        if body_msg.is_empty() {
            body_msg = str_of(body.get("message").filter(|m| truthy(m))).to_lowercase();
        }
        meta = eo.map(openrouter_wrapped_message).unwrap_or_default();
    }
    let mut parts = vec![raw.clone()];
    if !body_msg.is_empty() && !raw.contains(&body_msg) {
        parts.push(body_msg.clone());
    }
    if !meta.is_empty() && !raw.contains(&meta) && !body_msg.contains(&meta) {
        parts.push(meta);
    }
    parts.join(" ")
}

fn body_message_candidates(body: &Map<String, Value>) -> Vec<Option<&Value>> {
    let detail = body.get("detail");
    vec![
        error_obj(body).and_then(|e| e.get("message")),
        body.get("message"),
        body.get("errorMessage"),
        body.get("errorArgs").and_then(|a| a.get("reason")),
        match detail {
            Some(Value::Object(d)) => d.get("message"),
            Some(s @ Value::String(_)) => Some(s),
            _ => None,
        },
    ]
}

fn status_code_from_body(body: &Map<String, Value>) -> Option<u16> {
    let eo = error_obj(body);
    let ok = |v: Option<&Value>| {
        v.and_then(Value::as_u64)
            .filter(|c| (400..600).contains(c))
            .map(|c| c as u16)
    };
    ["status_code", "status", "http_status", "code"]
        .iter()
        .find_map(|k| ok(eo.and_then(|e| e.get(*k))))
        .or_else(|| ok(body.get("code")))
}

fn is_openrouter_upstream_error(body: &Map<String, Value>, provider: &str) -> bool {
    let Some(eo) = error_obj(body) else {
        return false;
    };
    if str_of(eo.get("message")).trim().to_lowercase() != "provider returned error" {
        return false;
    }
    provider.trim().eq_ignore_ascii_case("openrouter")
        || eo
            .get("metadata")
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key("raw") || m.contains_key("provider_name"))
}

fn has_usage_limit_transient_signal(c: &Ctx) -> bool {
    if any(&c.msg, USAGE_LIMIT_TRANSIENT) {
        return true;
    }
    let payloads = std::iter::once(c.body).chain(error_obj(c.body));
    for p in payloads {
        if RESET_FIELDS
            .iter()
            .any(|f| p.get(*f).is_some_and(|v| !v.is_null() && v != ""))
        {
            return true;
        }
    }
    RESET_HEADERS
        .iter()
        .any(|h| c.header(h).is_some_and(|v| !v.is_empty()))
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn rate_limit_reset_seconds(c: &Ctx) -> Option<f64> {
    for p in std::iter::once(c.body).chain(error_obj(c.body)) {
        for name in RESET_FIELDS {
            let Some(val) = p.get(*name).filter(|v| !v.is_null() && *v != "") else {
                continue;
            };
            if name.ends_with("_at")
                && let Some(n) = val.as_f64()
            {
                return Some((n - now()).max(0.0));
            }
            let s = match val {
                Value::Number(n) => n.as_f64().map(|f| f.max(0.0)),
                Value::String(s) => retry::parse_retry_after(s),
                _ => None,
            };
            if s.is_some() {
                return s;
            }
        }
    }
    if let Some(s) = retry::retry_after_from_headers(c.headers) {
        return Some(s);
    }
    retry::reset_delay_from_message(&c.msg)
}

fn classify_402(msg: &str, code: &str, body: &Map<String, Value>) -> Verdict {
    if code == NOUS_USAGE_WINDOW_402 {
        let mut b = billing();
        b.fallback = false;
        b.ctx.insert("usage_window".into(), json!(true));
        let display = [Some(body), error_obj(body)]
            .into_iter()
            .flatten()
            .find_map(|h| {
                h.get("display_message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if let Some(d) = display {
            b.ctx.insert(
                "display_message".into(),
                json!(d.chars().take(500).collect::<String>()),
            );
        }
        return b;
    }
    if any(msg, USAGE_LIMIT) && any(msg, USAGE_LIMIT_TRANSIENT) {
        rate_limit()
    } else {
        billing()
    }
}

type Rule<'a> = (&'a dyn Fn(&str) -> bool, &'a dyn Fn(&str) -> Verdict);

fn first_match(msg: &str, rules: &[Rule]) -> Option<Verdict> {
    rules.iter().find(|(m, _)| m(msg)).map(|(_, f)| f(msg))
}

fn message_tail(msg: &str) -> Option<Verdict> {
    first_match(
        msg,
        &[
            (&|m| any(m, OVERLOADED), &|_| v(R::Overloaded)),
            (&|m| wall(m), &billing_hints),
            (&|m| any(m, RATE_LIMIT), &|_| rate_limit()),
            (&|m| any(m, EMPTY_PROVIDER_RESPONSE), &|_| v(R::ServerError)),
            (&|m| any(m, CONTEXT_OVERFLOW), &|_| {
                compress(R::ContextOverflow)
            }),
            (&|m| any(m, AUTH), &|_| auth_rotate()),
            (&|m| any(m, PROVIDER_POLICY_BLOCKED), &|_| {
                abort_fallback(v(R::ProviderPolicyBlocked))
            }),
            (&|m| any(m, MODEL_NOT_FOUND), &|_| {
                abort_fallback(v(R::ModelNotFound))
            }),
            (&|m| any(m, TIMEOUT_MESSAGE), &|_| v(R::Timeout)),
            (&|m| any(m, CONNECTION_MESSAGE), &|_| v(R::Timeout)),
        ],
    )
}

fn tail_400(msg: &str) -> Option<Verdict> {
    overflow_as_5xx(msg).or_else(|| {
        first_match(
            msg,
            &[
                (&|m| any(m, PROVIDER_POLICY_BLOCKED), &|_| {
                    abort_fallback(v(R::ProviderPolicyBlocked))
                }),
                (&|m| any(m, MODEL_NOT_FOUND), &|_| {
                    abort_fallback(v(R::ModelNotFound))
                }),
                (&|m| any(m, RATE_LIMIT), &|_| rate_limit()),
                (&|m| any(m, BILLING), &billing_hints),
            ],
        )
    })
}

fn is_server_injected_param_rejection(msg: &str, provider: &str) -> bool {
    let p = provider.trim().to_lowercase();
    if !msg.is_empty() && msg.contains("prompt_cache_retention") && any(msg, PARAM_REJECTION_WORDS)
    {
        return !["meta", "muse", "msl", "model-api", "bedrock", "mantle"]
            .iter()
            .any(|s| p.contains(s));
    }
    false
}

fn is_codex_masked_replay_rejection(c: &Ctx) -> bool {
    if c.provider != "openai-codex" || !matches!(c.status, None | Some(400)) {
        return false;
    }
    if str_of(c.body.get("detail")).trim().to_lowercase() == CODEX_UNSUPPORTED_CONTENT
        || (c.body.is_empty()
            && c.msg.contains(CODEX_UNSUPPORTED_CONTENT)
            && c.msg.contains("detail"))
    {
        return true;
    }
    let body_msg = body_message_candidates(c.body)
        .into_iter()
        .flatten()
        .map(|m| crate::effort::py_str(m).trim().to_lowercase())
        .find(|m| !m.is_empty() && m != "none")
        .unwrap_or_default();
    (c.code == "invalid_prompt" && body_msg == CODEX_MASKED_REPLAY)
        || c.msg.trim() == format!("invalid_prompt: {CODEX_MASKED_REPLAY}")
}

fn provider_special_cases(c: &Ctx) -> Option<Verdict> {
    let (msg, status) = (c.msg.as_str(), c.status);
    if c.code == "data_policy_denied" {
        let mut x = v(R::DataPolicyDenied);
        x.retryable = false;
        return Some(x);
    }
    if any(msg, CONTENT_POLICY_BLOCKED) {
        return Some(abort_fallback(v(R::ContentPolicyBlocked)));
    }
    if any(msg, PROMPT_INJECTION_GUARDRAIL) {
        return Some(abort_fallback(v(R::GuardrailBlocked)));
    }
    if msg.contains("bad-credentials")
        && (matches!(status, Some(403) | None) || msg.contains("unauthenticated"))
    {
        return Some(auth_rotate());
    }
    if any(msg, ACCOUNT_POLICY_BLOCK) {
        return Some(abort_fallback(v(R::ProviderPolicyBlocked)));
    }
    if is_codex_masked_replay_rejection(c) {
        return Some(abort_fallback(v(R::InvalidEncryptedContent)));
    }
    if status == Some(400)
        && (c.code == "thinking_signature_invalid" || msg.contains("thinking_signature_invalid"))
    {
        return Some(v(R::InvalidEncryptedContent));
    }
    if status == Some(400)
        && msg.contains("thinking")
        && (any(msg, THINKING_MUTATION)
            || (msg.contains("redacted_thinking") && msg.contains("invalid")))
    {
        return Some(v(R::ThinkingSignature));
    }
    if status == Some(429) && msg.contains("extra usage") && msg.contains("long context") {
        return Some(compress(R::LongContextTier));
    }
    if status == Some(400) && msg.contains("long context beta") && msg.contains("not yet available")
    {
        return Some(v(R::OauthLongContextBetaForbidden));
    }
    let grammar = msg.contains("error parsing grammar")
        || msg.contains("json-schema-to-grammar")
        || (msg.contains("unable to generate parser") && msg.contains("template"))
        || (msg.contains("invalid json schema")
            && msg.contains("regex lookaround")
            && msg.contains("not supported"));
    if status == Some(400) && grammar && !msg.contains(NO_USER_QUERY) {
        return Some(v(R::LlamaCppGrammarPattern));
    }
    if msg.contains("do not have an active grok subscription")
        || (msg.contains("out of available resources") && msg.contains("grok"))
    {
        return Some(abort_fallback(v(R::Auth)));
    }
    None
}

/// Provider-profile `classify_api_error` hooks (compiled in).
fn profile_verdict(c: &Ctx) -> Option<Verdict> {
    if c.provider == "opencode-go"
        && c.status == Some(429)
        && c.msg.contains("upstream request failed")
    {
        let mut x = v(R::UpstreamRateLimit);
        x.fallback = true;
        return Some(x);
    }
    None
}

fn status_400(c: &Ctx) -> Verdict {
    let (msg, code) = (c.msg.as_str(), c.code.as_str());
    if oversized_message_content(c.body) {
        return v(R::ImageTooLarge);
    }
    if let Some(x) = image_tool_rules(msg) {
        return x;
    }
    if msg.contains(CODEX_ACCOUNT_MODEL_ENTITLEMENT_MARKER) {
        return model_entitlement();
    }
    if code == "invalid_encrypted_content"
        || msg.contains("invalid_encrypted_content")
        || (msg.contains("encrypted content for item") && msg.contains("could not be verified"))
        || msg.contains("could not decrypt the provided encrypted_content")
        || msg.contains("encrypted content could not be decrypted or parsed")
        || (msg.contains("encrypted_content") && msg.contains("was not issued to this caller"))
        || msg.contains("conflicting authenticated continuation identities")
    {
        return v(R::InvalidEncryptedContent);
    }
    if is_workspace_reasoning_rejection(code) || is_workspace_reasoning_rejection(msg) {
        return reasoning_configuration();
    }
    if msg.contains(REASONING_MANDATORY_PATTERN)
        || is_reasoning_field_rejection(msg)
        || is_reasoning_level_rejection(msg)
    {
        return v(R::ReasoningMandatory);
    }
    if is_server_injected_param_rejection(msg, &c.provider) {
        return v(R::ServerError);
    }
    if any(msg, MALFORMED_TOOL_ARGS) {
        return malformed_tool_args();
    }
    if any(msg, ROLE_ALTERNATION) {
        return abort_fallback(v(R::RoleAlternation));
    }
    if is_byte_size_limit(msg) {
        return compress(R::PayloadTooLarge);
    }
    let error_info_auth = error_obj(c.body)
        .and_then(|e| e.get("details"))
        .and_then(Value::as_array)
        .is_some_and(|d| {
            d.iter()
                .any(|x| x.get("reason").and_then(Value::as_str) == Some("API_KEY_INVALID"))
        });
    if (any(msg, AUTH_400) || error_info_auth) && !is_openrouter_upstream_error(c.body, &c.provider)
    {
        return auth_rotate();
    }
    if REQUEST_VALIDATION
        .iter()
        .filter(|p| **p != "invalid_request_error")
        .any(|p| msg.contains(p))
        || ["unknown_parameter", "unsupported_parameter"].contains(&code)
    {
        return abort_fallback(v(R::FormatError));
    }
    if CONTEXT_OVERFLOW_CODES.contains(&code) {
        return compress(R::ContextOverflow);
    }
    if any(msg, INVALID_MESSAGE_BODY) || code == "invalid_request_body" {
        tracing::warn!(
            "Malformed message array 400 (invalid request body) classified as format_error, NOT context overflow; num_messages={} approx_tokens={}",
            c.num_messages,
            c.approx_tokens
        );
        return abort_fallback(v(R::FormatError));
    }
    if MEMORY_CEILING_CODES.contains(&code) {
        return v(R::Overloaded);
    }
    if account_gates_model(msg) {
        return model_entitlement();
    }
    if let Some(x) = tail_400(msg) {
        return x;
    }
    let body_msg = body_message_candidates(c.body)
        .into_iter()
        .map(|m| {
            m.filter(|v| truthy(v))
                .map(crate::effort::py_str)
                .unwrap_or_default()
                .trim()
                .to_lowercase()
        })
        .find(|m| !m.is_empty())
        .unwrap_or_default();
    if (body_msg.chars().count() < 30 || body_msg == "error") && c.large_session(0.4, 80_000, 80) {
        return compress(R::ContextOverflow);
    }
    abort_fallback(v(R::FormatError))
}

fn oversized_message_content(body: &Map<String, Value>) -> bool {
    const SHRINK_TARGET: usize = 4 * 1024 * 1024;
    let Some(details) = body.get("detail").and_then(Value::as_array) else {
        return false;
    };
    details.iter().any(|d| {
        let Some(loc) = d
            .get("loc")
            .and_then(Value::as_array)
            .filter(|l| l.len() >= 2)
        else {
            return false;
        };
        if d.get("type").and_then(Value::as_str) != Some("string_type") {
            return false;
        }
        let parts: Vec<String> = loc
            .iter()
            .map(|x| crate::effort::py_str(x).to_lowercase())
            .collect();
        let n = parts.len();
        parts[..2] == ["body", "messages"]
            && parts[n - 2..] == ["content", "str"]
            && !parts.iter().any(|p| p.starts_with("tool"))
            && d.get("input")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts.iter().any(|p| {
                        let img = p.get("image_url");
                        let u = img
                            .and_then(|i| i.get("url"))
                            .or(img)
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        u.starts_with("data:image/") && u.len() > SHRINK_TARGET
                    })
                })
    })
}

fn status_403(c: &Ctx) -> Verdict {
    let xai_spend = c.provider == "xai-oauth" && c.code == XAI_SPENDING_LIMIT;
    let region = || {
        (c.code == "unsupported_country_region_territory" || any(&c.msg, REGION_BLOCKED))
            .then(|| abort_fallback(v(R::RegionBlocked)))
    };
    let reasoning = || {
        (is_workspace_reasoning_rejection(&c.code) || is_workspace_reasoning_rejection(&c.msg))
            .then(reasoning_configuration)
    };
    if !xai_spend {
        let err = error_payload(c.body);
        let t = str_of(err.get("type").filter(|v| truthy(v)))
            .trim()
            .to_lowercase();
        if ["permission_error", "permission_denied"].contains(&t.as_str())
            && !wall_403_404(&str_of(err.get("message").filter(|v| truthy(v))).to_lowercase())
        {
            return region()
                .or_else(reasoning)
                .unwrap_or_else(|| abort_fallback(v(R::ProviderPolicyBlocked)));
        }
    }
    if xai_spend || wall_403_404(&c.msg) {
        return billing();
    }
    if let Some(r) = region() {
        return r;
    }
    if any(&c.msg, UPSTREAM_BLOCKED) {
        return abort_fallback(v(R::UpstreamBlocked));
    }
    if let Some(r) = reasoning() {
        return r;
    }
    if let Some(reset) = retry::reset_delay_from_message(&c.msg).filter(|r| *r > 0.0) {
        return with_ctx(rate_limit(), "reset_at", json!(now() + reset));
    }
    if c.code == "upstream_unavailable" {
        return v(R::Overloaded);
    }
    let explicit = str_of(error_payload(c.body).get("code"))
        .trim()
        .to_lowercase();
    if explicit == "server_error" && c.msg.contains("upstream request failed: [server_error]") {
        return v(R::Overloaded);
    }
    if ["nous", "nous-portal", "nousresearch"].contains(&c.provider.as_str()) {
        abort_fallback(v(R::ProviderPolicyBlocked))
    } else {
        abort_fallback(v(R::Auth))
    }
}

fn status_404(c: &Ctx) -> Verdict {
    if BILLING_CODES.contains(&c.code.as_str()) {
        return billing();
    }
    if wall_403_404(&c.msg) {
        return billing();
    }
    if any(&c.msg, PROVIDER_POLICY_BLOCKED) {
        return abort_fallback(v(R::ProviderPolicyBlocked));
    }
    if any(&c.msg, MODEL_NOT_FOUND) {
        return abort_fallback(v(R::ModelNotFound));
    }
    let name = c.model.trim();
    let missing_prefix = !name.is_empty() && !name.contains('/') && {
        let fixed = crate::profiles::normalize_model_for_provider(name, &c.provider);
        fixed != name && fixed.contains('/')
    };
    if missing_prefix {
        abort_fallback(v(R::ModelNotFound))
    } else {
        v(R::Unknown)
    }
}

fn status_429(c: &Ctx) -> Verdict {
    if BILLING_CODES.contains(&c.code.as_str()) {
        return billing();
    }
    if any(&c.msg, OVERLOADED) {
        return v(R::Overloaded);
    }
    if is_openrouter_upstream_error(c.body, &c.provider) {
        let mut x = v(R::UpstreamRateLimit);
        x.fallback = true;
        if let Some(n) = error_obj(c.body)
            .and_then(|e| e.get("metadata"))
            .and_then(|m| m.get("provider_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            x.ctx.insert("upstream_provider".into(), json!(n));
        }
        return x;
    }
    let transient = has_usage_limit_transient_signal(c);
    if !transient && any(&c.msg, LONG_QUOTA_WINDOW) {
        return billing();
    }
    let quota_wall = c.code == "usage_limit_reached"
        || c.msg.contains("usage_limit_reached")
        || any(&c.msg, USAGE_LIMIT)
        || wall(&c.msg);
    if quota_wall && !any(&c.msg, RATE_LIMIT) && !transient {
        return billing();
    }
    if let Some(reset) = rate_limit_reset_seconds(c).filter(|r| *r > 0.0) {
        return with_ctx(rate_limit(), "reset_at", json!(now() + reset));
    }
    rate_limit()
}

fn status_5xx(c: &Ctx) -> Verdict {
    let validation = any(&c.msg, REQUEST_VALIDATION)
        || [
            "unknown_parameter",
            "unsupported_parameter",
            "invalid_request_error",
        ]
        .contains(&c.code.as_str());
    if validation && !is_server_injected_param_rejection(&c.msg, &c.provider) {
        return abort_fallback(v(R::FormatError));
    }
    overflow_as_5xx(&c.msg).unwrap_or_else(|| v(R::ServerError))
}

// Specific statuses first, then the 4xx/5xx family defaults (arm order is the precedence).
#[allow(clippy::match_overlapping_arm)]
fn by_status(c: &Ctx) -> Option<Verdict> {
    let s = c.status?;
    Some(match s {
        400 => status_400(c),
        401 => {
            if any(&c.msg, CONNECT_REFUSAL) || CONNECT_TO_UPSTREAM.is_match(&c.msg) {
                v(R::Timeout)
            } else {
                auth_rotate()
            }
        }
        402 => {
            let nous = c.provider.trim().eq_ignore_ascii_case("nous")
                || (!c.base_url.is_empty() && url::host_matches(c.base_url, "nousresearch.com"));
            classify_402(&c.msg, if nous { &c.code } else { "" }, c.body)
        }
        403 => status_403(c),
        404 => status_404(c),
        408 => v(R::Timeout),
        413 => compress(R::PayloadTooLarge),
        422 => {
            if oversized_message_content(c.body) {
                v(R::ImageTooLarge)
            } else if any(&c.msg, TGI_OVERFLOW) {
                compress(R::ContextOverflow)
            } else {
                image_tool_rules(&c.msg).unwrap_or_else(|| abort_fallback(v(R::FormatError)))
            }
        }
        429 => status_429(c),
        500 | 502 => status_5xx(c),
        503 | 529 => overflow_as_5xx(&c.msg).unwrap_or_else(|| v(R::Overloaded)),
        400..=499 => abort_fallback(v(R::FormatError)),
        500..=599 => v(R::ServerError),
        _ => return None,
    })
}

fn by_error_code(c: &Ctx) -> Option<Verdict> {
    if c.code == "provider_stream_non_json_data" && c.msg.contains("request validation failed:") {
        return Some(abort_fallback(v(R::FormatError)));
    }
    let code = c.code.as_str();
    let x = match code {
        "resource_exhausted" | "throttled" | "rate_limit_exceeded" => {
            let mut x = v(R::RateLimit);
            x.rotate = true;
            x
        }
        _ if BILLING_CODES.contains(&code) => billing(),
        "model_not_found" | "model_not_available" | "invalid_model" => {
            abort_fallback(v(R::ModelNotFound))
        }
        "context_length_exceeded" | "context_window_exceeded" | "max_tokens_exceeded" => {
            compress(R::ContextOverflow)
        }
        _ if MEMORY_CEILING_CODES.contains(&code) => v(R::Overloaded),
        "invalid_encrypted_content" => v(R::InvalidEncryptedContent),
        _ => {
            let family = match c.provider.as_str() {
                "openai-codex" => "openai",
                "google" | "google-gemini" | "google-ai-studio" | "vertex" | "google-vertex" => {
                    "gemini"
                }
                p => p,
            };
            match (family, code) {
                ("openai", "server_error")
                | ("gemini", "internal")
                | ("anthropic", "api_error") => v(R::ServerError),
                ("gemini", "unavailable") => v(R::Overloaded),
                ("gemini", "deadline_exceeded") => v(R::Timeout),
                ("anthropic", "rate_limit_error") => rate_limit(),
                _ => return None,
            }
        }
    };
    Some(x)
}

fn by_message(c: &Ctx) -> Option<Verdict> {
    let msg = c.msg.as_str();
    let head = first_match(
        msg,
        &[
            (&|m| any(m, MEMORY_CEILING), &|_| v(R::Overloaded)),
            (&|m| any(m, PAYLOAD_TOO_LARGE), &|_| {
                compress(R::PayloadTooLarge)
            }),
            (&|m| any(m, ROLE_ALTERNATION), &|_| {
                abort_fallback(v(R::RoleAlternation))
            }),
            (&|m| any(m, STREAM_RENDER_ERROR), &|_| {
                abort_fallback(v(R::FormatError))
            }),
        ],
    )
    .or_else(|| image_tool_rules(msg));
    if head.is_some() {
        return head;
    }
    if is_byte_size_limit(msg) {
        return Some(compress(R::PayloadTooLarge));
    }
    if any(msg, LONG_QUOTA_WINDOW) {
        return Some(if has_usage_limit_transient_signal(c) {
            rate_limit()
        } else {
            billing()
        });
    }
    if account_gates_model(msg) {
        return Some(model_entitlement());
    }
    if any(msg, USAGE_LIMIT) {
        Some(classify_402(msg, "", &Map::new()))
    } else {
        message_tail(msg)
    }
}

fn by_transport(c: &Ctx) -> Option<Verdict> {
    let msg = c.msg.as_str();
    if any(msg, SSL_CERT_VERIFY) {
        return Some(abort_fallback(v(R::SslCertVerification)));
    }
    if any(msg, SSL_TRANSIENT) {
        return Some(v(R::Timeout));
    }
    if any(msg, SERVER_DISCONNECT) && c.status.is_none() {
        if reasoning_stale_floor(&c.model).is_some() {
            return Some(v(R::Timeout));
        }
        return Some(if c.large_session(0.6, 120_000, 200) {
            compress(R::ContextOverflow)
        } else {
            v(R::Timeout)
        });
    }
    if any(msg, PREMATURE_CLOSE) && c.status.is_none() {
        return Some(v(R::Timeout));
    }
    if c.error_type == "RuntimeError"
        && msg.contains("consecutive stale attempts")
        && msg.contains("aborting this call")
    {
        return Some(abort_fallback(v(R::Timeout)));
    }
    let transport = TRANSPORT_ERROR_TYPES.contains(&c.error_type)
        || TRANSPORT_TYPE_MARKERS
            .iter()
            .any(|m| c.error_type.contains(m))
        || c.os_error;
    transport.then(|| v(R::Timeout))
}

/// `classify_api_error`.
pub fn classify(err: &ApiError, cx: &ClassifyCtx) -> ClassifiedError {
    let status =
        err.status
            .or_else(|| status_code_from_body(&err.body))
            .or(match err.error_type.as_str() {
                "RateLimitError" => Some(429),
                t if t.to_lowercase().contains("authenticationerror") => Some(401),
                _ => None,
            });
    let error_code = if err.body.is_empty() {
        String::new()
    } else {
        code_from_payload(&err.body, &["code", "error_code", "errorCode"], true)
    };
    let c = Ctx {
        status,
        body: &err.body,
        msg: build_error_msg(&err.text, &err.body),
        error_type: &err.error_type,
        os_error: err.os_error,
        headers: &err.headers,
        code: error_code.to_lowercase(),
        provider: cx.provider.trim().to_lowercase(),
        model: cx.model.trim().to_lowercase(),
        base_url: cx.base_url,
        approx_tokens: cx.approx_tokens,
        context_length: cx.context_length,
        num_messages: cx.num_messages,
    };
    let hooked = profile_verdict(&c);
    let was_hooked = hooked.is_some();
    let verdict = hooked
        .or_else(|| provider_special_cases(&c))
        .or_else(|| by_status(&c))
        .or_else(|| by_error_code(&c))
        .or_else(|| by_message(&c))
        .or_else(|| by_transport(&c))
        .unwrap_or_else(|| v(R::Unknown));
    let mut ctx = verdict.ctx.clone();
    shape_context(&c, &verdict, was_hooked, err, &mut ctx);
    let mut message = body_message_candidates(&err.body)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| err.text.clone());
    message = message.chars().take(500).collect();
    if matches!(verdict.reason, R::Auth | R::AuthPermanent) {
        let host = url::hostname(cx.base_url);
        let owned = crate::profiles::get(&c.provider)
            .is_some_and(|p| !p.base_url.is_empty() && url::hostname(p.base_url) == host);
        if !host.is_empty() && !owned {
            message = format!("{message} (endpoint: {host})");
        }
    }
    ClassifiedError {
        reason: verdict.reason,
        status_code: status,
        provider: cx.provider.to_string(),
        model: cx.model.to_string(),
        message,
        error_context: ctx,
        retryable: verdict.retryable,
        should_compress: verdict.compress,
        should_rotate_credential: verdict.rotate,
        should_fallback: verdict.fallback,
    }
}

/// Convenience: classify an [`LlmError`].
pub fn classify_llm(e: &LlmError, cx: &ClassifyCtx) -> ClassifiedError {
    classify(&ApiError::from_llm(e), cx)
}

fn shape_context(
    c: &Ctx,
    verdict: &Verdict,
    hooked: bool,
    err: &ApiError,
    extra: &mut Map<String, Value>,
) {
    let reason = verdict.reason;
    if c.error_type.contains("Timeout")
        || c.msg.contains("timed out")
        || (c.os_error && c.error_type == "TimeoutError")
    {
        extra.insert("transport".into(), json!("timeout"));
    } else if (reason == R::Timeout && c.status.is_none())
        || any(&c.msg, SERVER_DISCONNECT)
        || any(&c.msg, PREMATURE_CLOSE)
        || any(&c.msg, CONNECTION_MESSAGE)
    {
        extra.insert("transport".into(), json!("connection"));
    }
    if err.status.is_none() && !err.body.is_empty() {
        let e = err.body.get("error").unwrap_or(&Value::Null);
        let structured = match e {
            Value::String(s) => !s.trim().is_empty(),
            Value::Object(o) => ["type", "code", "message"]
                .iter()
                .any(|k| o.get(*k).is_some_and(truthy)),
            _ => false,
        };
        let structured = if err.body.contains_key("error") {
            structured
        } else {
            ["type", "code", "message"]
                .iter()
                .any(|k| err.body.get(*k).is_some_and(truthy))
        };
        if structured {
            extra.insert("statusless_structured".into(), json!(true));
        }
    }
    if hooked {
        // The only compiled hook (opencode-go) sets should_fallback and leaves rotation unset.
        return;
    }
    if matches!(c.status, None | Some(402 | 403 | 404 | 429))
        && reason != R::UpstreamRateLimit
        && !reason.is_policy_refusal()
        && quota_window(&c.msg)
    {
        extra.insert("quota_exhausted".into(), json!(true));
    }
    if matches!(c.status, None | Some(400))
        && matches!(reason, R::FormatError | R::Unknown)
        && any(&c.msg, ROUTE_MODEL_REJECTION)
        && !wall_words(&c.msg)
    {
        extra.insert("route_rejects_model".into(), json!(true));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: u16, body: Value) -> ApiError {
        ApiError::from_llm(&LlmError::Http {
            status,
            body: body.to_string(),
            retry_after: None,
            headers: vec![],
        })
    }

    fn reason(e: &ApiError) -> FailoverReason {
        classify(e, &ClassifyCtx::default()).reason
    }

    #[test]
    fn status_families() {
        assert_eq!(
            reason(&http(401, json!({"error": {"message": "bad key"}}))),
            R::Auth
        );
        assert_eq!(
            reason(&http(
                402,
                json!({"error": {"message": "insufficient credits"}})
            )),
            R::Billing
        );
        assert_eq!(
            reason(&http(
                429,
                json!({"error": {"message": "Rate limit exceeded"}})
            )),
            R::RateLimit
        );
        assert_eq!(reason(&http(503, json!({}))), R::Overloaded);
        assert_eq!(reason(&http(500, json!({}))), R::ServerError);
        assert_eq!(reason(&http(413, json!({}))), R::PayloadTooLarge);
        assert_eq!(
            reason(&http(
                400,
                json!({"error": {"message": "This model's maximum context length is 8192 tokens"}})
            )),
            R::ContextOverflow
        );
        assert_eq!(
            reason(&http(404, json!({"error": {"message": "model not found"}}))),
            R::ModelNotFound
        );
    }

    #[test]
    fn transport_and_stream_errors() {
        let t = classify_llm(
            &LlmError::Transport("operation timed out".into()),
            &ClassifyCtx::default(),
        );
        assert_eq!(t.reason, R::Timeout);
        assert_eq!(t.error_context["transport"], "timeout");
        assert_eq!(
            reason(&ApiError {
                text: "Connection reset by peer".into(),
                error_type: "RemoteProtocolError".into(),
                ..Default::default()
            }),
            R::Timeout
        );
    }

    #[test]
    fn reasoning_rejections() {
        assert!(is_reasoning_field_rejection(
            "Unsupported parameter: 'reasoning_effort'"
        ));
        assert!(is_reasoning_field_rejection(
            "{'param': 'reasoning.effort'}"
        ));
        assert!(!is_reasoning_field_rejection("thinking models are great"));
        assert!(is_reasoning_level_rejection(
            "reasoning_effort must be one of low, high"
        ));
        assert_eq!(
            reason(&http(
                400,
                json!({"error": {"message": "Reasoning is mandatory for this endpoint"}})
            )),
            R::ReasoningMandatory
        );
    }

    #[test]
    fn rate_limit_reset_from_body() {
        let c = classify(
            &http(
                429,
                json!({"error": {"message": "slow down", "resets_in_seconds": 60}}),
            ),
            &ClassifyCtx::default(),
        );
        let wait = c.error_context["reset_at"].as_f64().unwrap() - now();
        assert!((55.0..=61.0).contains(&wait));
    }

    #[test]
    fn account_gated_model() {
        assert!(account_gates_model(
            "the gpt-5.5 model is not supported for this account"
        ));
        assert!(!account_gates_model(
            "this is not supported for this account"
        ));
    }

    #[test]
    fn stale_floors() {
        assert_eq!(
            reasoning_stale_timeout_floor("openrouter/qwen3-235b"),
            Some(180.0)
        );
        assert_eq!(reasoning_stale_timeout_floor("olmo-1"), None);
        assert_eq!(reasoning_stale_timeout_floor("o3-mini"), Some(300.0));
    }
}
