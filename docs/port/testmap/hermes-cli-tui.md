# Testmap: hermes-cli TUI (`crates/hermes-cli/src/tui`, `src/skin.rs`)

The upstream TUI is the Ink app (`ui-tui/`, TypeScript/vitest); hermes-rs ships its own ratatui
TUI as a client of the owner (`hermes-gateway-v1`). Vitest suites are not translated 1:1; the
behaviours below are ported where the Rust TUI implements them. Wire-level TUI contract tests
(`tests/tui_gateway/*`) belong to the hermes-gateway testmap.

| Source | Rust test | Notes |
|---|---|---|
| Go `cmd/hermes-go/tui_test.go::TestTUIServesTheUpstreamWire` | — | superseded: Go launched the Ink client against its own WS server; hermes-rs is a native client of the owner (wire covered by hermes-gateway `ws`/`client` tests) |
| Go `tui_test.go::TestTUIRejectsAMissingClientBuild` | — | superseded: no Ink build to locate |
| `ui-tui/src/__tests__/approvalAction.test.ts` | `tui_keys::approval_number_keys_esc_and_enter`, `approval_reduced_choice_sets` | Esc/Ctrl+C deny, 1..n quick pick, out-of-range no-op, Enter, clamped arrows, reduced/Smart-DENY sets, gateway `choices` as contract |
| `approvalTell.test.ts`, `approvalTellRender.test.tsx` | `tui_render::approval_dialog_renders_choices_and_answers_by_number`, `tui_keys::approval_tell_escape_returns_to_choices` | steer then plain deny; Esc returns to the choices |
| `approvalPromptPaging.test.tsx` | `tui_keys::approval_long_command_pages_with_v` | 10-line pages, `v` wraps |
| `prompt.test.ts` / `clarifyTranscript.test.ts` (clarify parts) | `tui_render::clarify_dialog_offers_choices_plus_other`, `tui_keys::clarify_multi_select_answers_json_list_and_esc_cancels` | "Other" row, JSON list for multi-select, Esc leaves typing then cancels with `""` |
| `useCompletion.test.ts` | `tui_render::slash_autocomplete_popup_and_tab_completion` | candidates come from the shared `slash::complete` (REPL testmap covers the matcher) |
| `statusRule.test.ts` (context collapse) | `tui_keys::status_line_collapses_context_on_narrow_terminals` | width-budgeted cwd/battery/latency segments not ported (ponytail: not shown) |
| `activeSessionSwitcher.test.ts` | `tui_keys::session_switcher_filters_and_resumes` | filter + resume |
| `streamingMarkdown.test.ts` | `tui_render::streaming_message_renders_markdown_with_cursor_then_settles` | markdown itself: REPL testmap (`markdown.rs`) |
| `theme.test.ts`, `themeBoot.test.ts` | `tui_render::user_skin_colors_status_bar_and_prompt_symbol`, `skin::tests::*` | skin engine = `hermes_cli/skin_engine.py` (user YAML over default, invalid sections ignored, palette `@` fallbacks) |
| `useInputHandlers.test.ts`, `textInput*.test.ts` | `tui_keys::ctrl_c_clears_then_interrupts_or_quits`, `multiline_input_and_history_navigation`, `composer::tests::editing_respects_char_boundaries_and_lines` | Ctrl+C clear → interrupt → exit, Ctrl+D on empty, trailing `\`, Alt+Enter, history with draft restore |
| event handling (`useSessionLifecycle*`, `inkIdleSessionInfoStamp`, `canonicalSessionControls`) | `tui_state::*` (7 tests) | deltas + segment boundary, complete without stream, seq/epoch dedupe, foreign session, tool lifecycle + failure, approval settle/cancel, replay gap, usage/title/subagents, snapshot projection |
| tool panel rendering | `tui_render::tool_panel_shows_running_then_result` | |
| remaining `ui-tui/src/__tests__/*` | — | skipped: Ink/React internals, desktop/billing/voice/pets/connectors/kanban/rooms surfaces (out of scope), IME, mouse selection/clipboard (ponytail: no mouse capture) |
