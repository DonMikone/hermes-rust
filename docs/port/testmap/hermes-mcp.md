# hermes-mcp test map

Fakes: `crates/hermes-mcp/tests/support/mod.rs` (stdio server = re-executed test binary; axum Streamable HTTP + legacy SSE server). Fixture: `tests/fixtures/oauth_storage.json` from `tests/fixtures/dump_oauth_storage.py` (upstream venv).

## Go port (`internal/tools/mcpclient`)

| Go test | Rust test |
|---|---|
| mcpclient_test.go TestToolsRegisterAndCall | tests/mcp_client.rs `tools_register_and_call` |
| TestFilterIncludeExclude | `filter_include_exclude` (drift: include wins over exclude) |
| TestStreamableHTTPWithHeaders | `streamable_http_with_headers` |
| TestUnreachableServerIsSkipped | `unreachable_server_is_skipped` |
| TestToolNameClamp | src/schema.rs `name_sanitization_and_clamp` |
| TestNormalizeSchema | src/schema.rs `schema_normalization_golden` |
| TestPublicMeta | src/render.rs `reserved_meta_keys` |
| TestSSETransport | `sse_transport` |
| reconnect_test.go TestReconnectAfterDrop | `reconnect::reconnect_after_drop` (drift: closed transport reconnects without backoff) |
| TestReconnectBackoffParksThenProbes | `reconnect::reconnect_backoff_parks_then_probes` (drift: 1,2,4,8 s then park 300 s; on-demand revival) |
| TestProvenSessionResetsBackoff | `reconnect::proven_session_resets_backoff` |
| TestUnprovenSessionKeepsBackoff | `reconnect::unproven_session_keeps_backoff` (drift: 6th unproven drop parks) |
| TestMidCallDropIsNotReplayed | `reconnect::mid_call_drop_is_not_replayed` (stdio) + `mid_call_drop_retries_read_only_tool` write half (HTTP) |
| TestMidCallDropRetriesReadOnlyTool | `mid_call_drop_retries_read_only_tool` (drift: HTTP session expiry; stdio never replays) |
| TestInitialConnectRetriesTransientFailures | `reconnect::initial_connect_retries_transient_failures` |
| TestInitialConnectPermanentFailureDoesNotRetry | `initial_connect_permanent_failure_does_not_retry` + src/errors.rs `failure_classification` |
| TestCloseStopsReconnect | `reconnect::close_stops_reconnect` |
| utility_test.go TestUtilitySchemas | `utility_schemas` |
| TestUtilitiesFollowCapabilitiesAndConfig | `utilities_follow_capabilities_and_config` |
| TestNativeToolWinsUtilityName | `native_tool_wins_utility_name` |
| TestUtilityHandlers | `utility_handlers` (drift: tag stripping, omitted fields, binary resource cached) |
| TestUtilityErrors | `utility_errors` |

## Upstream contract files (`tests/tools/mcp/`)

| Upstream test | Rust test |
|---|---|
| test_mcp_pure_contracts.py schema normalization / utility schemas | src/schema.rs `schema_normalization_golden`, `const_unions_collapse_to_enum`; tests/mcp_client.rs `utility_schemas` |
| content blocks rendering & truncation | src/render.rs `content_blocks_render_golden`, `structured_content_arbitration`; src/util.rs `truncation_keeps_exact_budget_and_counts` |
| tool name sanitization & 64-char limit | src/schema.rs `name_sanitization_and_clamp` |
| description injection scan & name filter | src/schema.rs `injection_scan_and_reconcile_notice`; src/config.rs `tool_filter_include_wins_and_empty_include_denies`; src/util.rs `fnmatch_matches_python_semantics` |
| url validation, redaction, liveness | src/errors.rs `url_validation`; src/util.rs `py_json_matches_python_dumps` (liveness: out, plugin system) |
| identity header & failure classification | src/config.rs `identity_header_resolution`; src/errors.rs `failure_classification` |
| retry safety fail-closed | src/policy.rs `retry_safety_is_fail_closed` |
| boolish / timeout / deprecated timing | src/config.rs `boolish_and_enabled`, `keepalive_and_lifecycle`, `deprecated_knobs_are_reported` |
| env interpolation / suspicious filter / reconcile notice | src/config.rs `env_interpolation_and_unset_refs`, `suspicious_and_bad_cost_entries_are_dropped`; src/security.rs `flags_shell_egress_and_persistence_through_wrappers` |
| cost policy structure | src/policy.rs `cost_parsing_and_wording`, `ledger_reserves_within_limit_and_refunds` |
| http error classification / node ABI | src/errors.rs `failure_classification`, `node_abi_detection`, `connect_error_for_missing_npx_names_the_fix` |
| test_mcp_trust_and_capabilities.py trust gating / read-only refusal / secret masking | tests/contract.rs `trust_gating_blocks_untrusted_write_and_masks_secrets`; src/policy.rs `secret_arguments_are_masked` |
| include/exclude on real server | tests/mcp_client.rs `filter_include_exclude` |
| lazy schema cache | tests/contract.rs `lazy_schema_cache_cold_registers_and_connects_on_first_call` |
| cost policy on real calls | tests/contract.rs `cost_policy_enforces_spend_limit_on_real_tool_calls` |
| disabled server never spawns | tests/contract.rs `disabled_server_in_config_never_spawns` |
| test_mcp_elicitation_and_events.py form validation | src/elicitation.rs `elicitation_form_validation_and_all_field_types`, `form_accept_cancel_consent_and_reask` |
| elicitation disabled / URL mode | src/elicitation.rs `url_mode_and_unattended_decline`; tests/contract.rs `elicitation_disabled_stops_without_prompting_or_retrying` |
| sampling handler config | src/elicitation.rs `sampling_rate_limit_model_gate_and_stop_reasons`; tests/contract.rs `sampling_and_elicitation_over_stdio` |
| events state/grant/cursor/route | src/events.rs `state_grant_cursor_and_route_persistence`, `callback_base_requires_https` |
| events real wire | tests/contract.rs `events_real_wire_list_subscribe_terminal_evict_and_unsubscribe` |
| test_mcp_input_required.py (all 5) | tests/contract.rs same names |
| test_mcp_keepalive_probe.py | not translated as tests: probe logic in src/server.rs `keepalive_probe` (needs ≥5 s live intervals); see note |
| test_mcp_http_lifecycle.py negotiation + legacy fallback | tests/contract.rs `http_connect_negotiation_and_legacy_fallback` |
| 404 replays read-only, refuses write | tests/mcp_client.rs `mid_call_drop_retries_read_only_tool` |
| circuit breaker | tests/contract.rs `http_errors_trip_circuit_breaker`; src/policy.rs `breaker_opens_after_three_and_cools_down` |
| 401 parks header-auth server | tests/contract.rs `http_401_parks_header_auth_server_and_reports_status` |
| SSE fallback + HTML preflight | tests/contract.rs `http_legacy_sse_fallback_and_html_preflight_rejection` |
| client cert validation | src/transport.rs `client_cert_resolution` |
| mTLS end-to-end, redirect auth stripping, oversized body, parallel headers, hot reconcile, readonly-hint refresh | not translated (need TLS/redirect fakes); behaviour implemented in transport.rs/manager.rs |
| test_mcp_oauth_and_device_flow.py storage roundtrip / issuer binding / fence | tests/contract.rs `oauth_token_storage_matches_upstream_bytes`; src/oauth.rs `storage_round_trip_issuer_binding_and_fence`, `client_info_placeholders_and_secret_coercion` |
| callback server & query parsing | src/oauth.rs `redirect_query_parsing` |
| vendor helpers / CIMD / provider defaults | src/oauth.rs `figma_defaults_and_registration_hints`, `filenames_issuers_and_resources` |
| PKCE handshake, device flow, forged iss, refresh storm | not translated (needs a fake authorization server) |
| test_mcp_oauth_configured_client.py | storage parts: src/oauth.rs `client_info_placeholders_and_secret_coercion`, fixture `configured.client.json`; flow scenarios not translated (fake AS) |

## Internal upstream files (not translated)

stdio lifecycle, races, multiplex scopes, adopter revival, parked revival internals, cached-token probe, stdin console, stdio cwd lookup: implementation details of the Python event loop / multiplex / plugin layers that the Rust port does not have.
