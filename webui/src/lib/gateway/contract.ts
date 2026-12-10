// Subset of upstream apps/shared/src/gateway-contract.generated.ts as rendered by
// scripts/gen_gateway_contracts.py from tui_gateway/contracts @ b071c23b (hermes-gateway-v1).
// Field names and optionality are upstream's; types the web UI never reads are opaque records.

export type PlanUsage = Record<string, unknown>
export interface SessionLiveInfo {
  model?: string
  provider?: string
  reasoning_effort?: string
  reasoning_effort_wire?: string
  service_tier?: string
  fast?: boolean
  yolo?: boolean
  approval_mode?: string
  tools?: Record<string, string[]>
  skills?: Record<string, string[]>
  cwd?: string
  branch?: string | null
  project?: ProjectRef | null
  terminal_backend?: string
  personality?: string
  running?: boolean
  turn_started_at?: number | null
  title?: string
  stored_session_id?: string
  desktop_contract?: number | string | null
  version?: string
  release_date?: string
  update_behind?: unknown | null
  update_command?: string
  usage?: Usage | null
  profile_name?: string | null
  mcp_servers?: McpServerStatus[]
  system_prompt?: string | null
  credential_warning?: string | null
  lazy?: boolean | null
  [key: string]: unknown
}
export type ProjectRef = Record<string, unknown>
export interface Usage {
  model?: string
  input?: number
  output?: number
  reasoning?: number
  prompt?: number
  completion?: number
  total?: number
  calls?: number
  compressions?: number | null
  context_used?: number | null
  context_max?: number | null
  context_percent?: number | null
  context_source?: string | null
  context_estimated?: boolean | null
  cache_hit_pct?: number | null
  cache_read?: number | null
  cache_write?: number | null
  avg_latency_s?: number | null
  avg_tps?: number | null
  active_subagents?: number | null
  dev_credits_spent_micros?: number | null
  cost_usd?: number | null
  cost_status?: string | null
  plan_gauge?: PlanGauge | null
  cache_warm_until?: number | null
  [key: string]: unknown
}
export type PlanGauge = Record<string, unknown>
export type McpServerStatus = Record<string, unknown>
export interface ModelOptionsResult {
  providers: ModelOptionProvider[]
  model?: string
  provider?: string
}
export interface ModelOptionProvider {
  slug: string
  name: string
  models?: string[]
  total_models?: number | null
  is_current?: boolean | null
  is_user_defined?: boolean | null
  source?: string | null
  aliases?: string[] | null
  api_url?: string | null
  auth_type?: string | null
  authenticated?: boolean | null
  key_env?: string | null
  warning?: string | null
  featured_models?: string[] | null
  capabilities?: Record<string, ModelCapabilities> | null
  pricing?: Record<string, ModelPricing> | null
  pricing_pending?: boolean | null
  free_tier?: boolean | null
  free_tier_pending?: boolean | null
  free_tier_row?: boolean | null
  unavailable_models?: string[] | null
  plan_usage?: PlanUsage | null
  usage_multipliers?: Record<string, number> | null
  usage_basis?: string | null
  usage_basis_name?: string | null
  usage_free_models?: string[] | null
  limit?: ProviderLimit | null
  usage?: ProviderUsage | null
  [key: string]: unknown
}
export interface ModelCapabilities {
  fast: boolean
  ultrafast?: boolean
  daybreak?: boolean
  context_window?: number | null
  reasoning: boolean
  can_disable_reasoning?: boolean | null
  reasoning_efforts?: string[] | null
}
export type ModelPricing = Record<string, unknown>
export type ProviderLimit = Record<string, unknown>
export type ProviderUsage = Record<string, unknown>
export type CanonicalClientIdentity = Record<string, unknown>
export interface TranscriptMessage {
  role: string
  text?: string | null
  content?: unknown | null
  tool_call_id?: string | null
  timestamp?: number | null
  row_id?: number | null
  display_kind?: string | null
  display_metadata?: unknown | null
  name?: string | null
  context?: string | null
  args?: Record<string, unknown> | null
  labels?: ToolLabel[] | null
  reasoning?: string | null
  [key: string]: unknown
}
export type ToolLabel = Record<string, unknown>
export type OpenRequestEntry = Record<string, unknown>
export type ConnectionRequestPayload = Record<string, unknown>
export type TodoState = Record<string, unknown>
export interface CanonicalSessionRef {
  profile_id: string
  session_id: string
}
export interface AdmissionStatus {
  admission_id: string
  ref: CanonicalSessionRef
  sequence: number
  status: 'queued' | 'started' | 'unknown' | 'terminal'
  outcome: string | null
  authority_epoch: number
  execution_generation: number | null
}
export type CanonicalClientLabel = Record<string, unknown>
export type SkinPayload = Record<string, unknown>
export interface ClarifyRespondParams {
  session_id: string
  execution_generation: number
  prompt_id: string
  answer: string
}
export interface PromptResponseResult {
  status: 'resolved' | 'already_resolved'
  prompt_id: string
}
export interface CanonicalCreateParams {
  profile?: string | null
  request_id?: string | null
  source?: 'cli' | 'tui' | 'gui' | 'acp' | 'tool' | 'oneshot'
  cwd?: string | null
  row_cwd?: string | null
  project_id?: string | null
  model?: string | null
  provider?: string | null
  base_url?: string | null
  api_key?: string | null
  toolsets?: string[] | null
  reasoning?: string | null
  max_turns?: number | string | null
  ignore_rules?: boolean
  yolo?: boolean
  safe_mode?: boolean
  ignore_user_config?: boolean
  skills?: string[] | null
  checkpoints?: boolean
  accept_hooks?: boolean
  pass_session_id?: boolean
  editor?: Record<string, unknown> | null
  title?: string | null
  hidden?: boolean
  follow_profile_config?: boolean | null
  service_tier?: string | null
  cwd_explicit?: boolean | null
  run_budget?: number | null
  verbose?: boolean
  client_env?: Record<string, string> | null
  client?: CanonicalClientIdentity | null
}
export interface CanonicalSnapshot {
  session_id: string
  stored_session_id: string
  messages: TranscriptMessage[]
  messages_omitted?: boolean | null
  display_messages?: TranscriptMessage[] | null
  message_count: number
  running: boolean
  authority_epoch: number
  replay_epoch: string
  last_sequence: number
  subscription_id: string
  revision: number
  execution_generation: number
  pending: CanonicalPendingAdmission[]
  queue_held?: boolean | null
  prompts: CanonicalPendingPrompt[]
  info: CanonicalSnapshotInfo
  pending_connection?: ConnectionRequestPayload | null
  todo_state?: TodoState | null
  open_requests?: OpenRequestEntry[] | null
}
export interface CanonicalPendingAdmission {
  admission_id: string
  ref: CanonicalSessionRef
  sequence: number
  status: 'queued' | 'started' | 'unknown' | 'terminal'
  outcome: string | null
  authority_epoch: number
  execution_generation: number | null
  input_id: string
  text: string
  controls?: ('steer' | 'replace')[] | null
  steering?: boolean | null
  client?: CanonicalClientLabel | null
  automation?: boolean | null
  display_kind?: 'hidden' | null
}
export interface CanonicalPendingPrompt {
  kind: 'approval' | 'clarify'
  prompt_id: string
  execution_generation: number
  choices: string[]
  command?: string | null
  description?: string | null
  edit?: Record<string, unknown> | null
  question?: string | null
  multi_select?: boolean | null
  timeout_s?: number | null
}
export interface CanonicalSnapshotInfo {
  provider?: string | null
  tools?: Record<string, string[]> | null
  skills?: Record<string, string[]> | null
  mcp_servers?: McpServerStatus[] | null
  version?: string | null
  release_date?: string | null
  update_behind?: unknown | null
  update_command?: string | null
  branch?: string | null
  project?: ProjectRef | null
  system_prompt?: string | null
  context_length?: number | null
  enabled_toolsets?: string[] | null
  tool_availability?: Record<string, unknown> | null
  tool_availability_warnings?: string[] | null
  unknown_toolsets?: string[] | null
  usage?: Usage | null
  desktop_protocol: 'hermes-gateway-v1'
  source?: string | null
  model?: string | null
  lazy?: boolean | null
  profile_id?: string | null
  profile_name?: string | null
  cwd?: string | null
  terminal_backend?: string | null
  edit_approval_policy?: 'ask' | 'workspace_session' | 'session' | null
  launch_request?: Record<string, unknown> | null
  client?: CanonicalClientLabel | null
  reasoning_effort?: string | null
  reasoning_effort_wire?: string | null
  service_tier?: string | null
  fast?: boolean | null
  title?: string | null
  archived?: boolean | null
  started_at?: number | null
  last_active_at?: number | null
  yolo?: boolean | null
  approval_mode?: string | null
  api_mode?: string | null
  tool_count?: number | null
  credential_hint?: string | null
  config_warning?: string | null
}
export interface CanonicalResumeParams {
  profile?: string | null
  session_id?: string
  title?: string | null
  latest?: 'cli' | 'tui' | null
  workspace?: string | null
  source?: string | null
  editor?: Record<string, unknown> | null
  api_key?: string | null
  defer_history?: boolean
  omit_messages?: boolean
  cols?: number | null
  display_projection?: boolean
}
export interface CanonicalInterruptParams {
  profile?: string | null
  session_id: string
  execution_generation: number
  hold_queue?: boolean | null
}
export interface CanonicalSessionHandle {
  ref: CanonicalSessionRef
  instance_id: string
  authority_epoch: number
  revision: number
  execution_generation: number
  execution_state: 'idle' | 'running' | 'waiting' | 'unknown' | 'terminal'
}
export type CanonicalVoiceStopped = Record<string, unknown>
export interface CanonicalReplayEvent {
  type: string
  session_id: string
  payload: Record<string, unknown>
  replay_epoch: string
  seq: number
  authority_epoch?: number | null
  execution_generation?: number | null
  admission_id?: string | null
}
export interface CanonicalSubmitParams {
  profile?: string | null
  session_id: string
  text: string
  submission_id?: string | null
  input_id?: string | null
  queued?: boolean
  attachments?: CanonicalAttachment[] | null
  finite?: boolean
  unattended?: boolean
  hermes_launched?: boolean
  surface?: string | null
  voice_context?: string | null
  interrupted?: boolean
  voice_turn?: boolean
  display_kind?: 'hidden' | null
  title_preview?: string | null
  turn_author?: CanonicalTurnAuthor | null
  api_text?: string | null
  model_override?: CanonicalModelOverride | null
  clarify_batch?: boolean
}
export interface CanonicalAttachment {
  path: string
  mime: string
}
export type CanonicalTurnAuthor = Record<string, unknown>
export type CanonicalModelOverride = Record<string, unknown>
export type CanonicalSubmitResult = AdmissionStatus | CanonicalVoiceStopped
export interface CanonicalApprovalParams {
  profile?: string | null
  session_id: string
  execution_generation: number
  prompt_id: string
  choice: string
}
export interface RequestCancelPayload {
  id: string
  method: string
  reason: string
}
export interface GatewayReadyPayload {
  skin: SkinPayload
  change_events: boolean
  replay_epoch: string
  heartbeat?: boolean | null
  session_authority?: boolean | null
  skin_etag?: string
  skin_profile?: string | null
  profile_skins?: Record<string, SkinPayload> | null
  resumed_handshake?: boolean | null
}
export interface ErrorPayload {
  message: string
  code?: string | null
  error_surface?: ErrorSurface | null
}
export type ErrorSurface = Record<string, unknown>
export interface NoticePayload {
  message: string
}
export interface MessageStartPayload {
  display_kind?: string | null
  display_text?: string | null
  notification_category?: string | null
  text?: string | null
  turn_id?: string | null
}
export interface MessageDeltaPayload {
  text: string | null
  rendered?: string | null
  verbose?: boolean | null
  turn_id?: string | null
  segment?: number | null
  offset?: number | null
}
export interface StreamDeltaPayload {
  text: string
  rendered?: string | null
  verbose?: boolean | null
}
export interface MessageInterimPayload {
  text: string
  already_streamed: boolean
  turn_id?: string | null
  segment?: number | null
}
export interface MessageCompletePayload {
  text?: string | unknown
  usage?: Usage | null
  status?: TurnStatus | null
  reasoning?: string | null
  warning?: string | null
  response_previewed?: boolean | null
  response_reused?: boolean | null
  response_transformed?: boolean | null
  billing?: BillingBlock | null
  failure_reason?: string | null
  rendered?: string | null
  error?: string | null
  recoverable?: boolean | null
  error_surface?: ErrorSurface | null
  partial?: boolean | null
  persisted_turn?: PersistedTurn | null
  paused?: boolean | null
}
export type TurnStatus = 'complete' | 'error' | 'interrupted'
export type BillingBlock = Record<string, unknown>
export type PersistedTurn = Record<string, unknown>
export interface StatusUpdatePayload {
  kind: string
  text: string
}
export interface SessionTitlePayload {
  session_id: string
  title: string
}
export interface ToolStartPayload {
  tool_id: string
  name: string
  context?: string | null
  args?: Record<string, unknown> | null
  args_text?: string | null
  preview?: string | null
  labels?: ToolLabel[] | null
}
export interface ToolCompletePayload {
  tool_id: string
  name: string
  args?: Record<string, unknown> | null
  duration_s?: number | null
  result?: unknown
  summary?: string | null
  result_text?: string | null
  inline_diff?: string | null
  todos?: unknown[] | null
  revision?: number | null
  labels?: ToolLabel[] | null
  image_path?: string | null
}
export interface ToolGeneratingPayload {
  name: string
}
export interface ToolProgressPayload {
  tool_id: string
  name: string
  progress: number
  total?: number | null
  percent?: number | null
  message?: string | null
}
export interface ApprovalCancelledPayload {
  session_id: string
  stored_session_id: string
  reason: string
  cancelled_count: number
  request_ids: string[]
}
