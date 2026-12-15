"""Dump upstream agent-loop / prompt-builder strings embedded by hermes-agent -> crates/hermes-agent/src/upstream.json.

Every value is read from upstream @ pin through its own modules (constants and the few pure helpers whose
output is the string the agent sends). Usage: python dump_agent_strings.py <out.json>
"""
import json
import logging
import os
import sys

UPSTREAM = os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream")
sys.path.insert(0, UPSTREAM)
logging.disable(logging.CRITICAL)

import agent.prompt_builder as pb  # noqa: E402
import agent.background_review as br  # noqa: E402
import agent.title_generator as tg  # noqa: E402
import agent.subagents.progress as sp  # noqa: E402
import agent.conversation_loop as cl  # noqa: E402
import agent.turn_truncation as tt  # noqa: E402
import agent.turn_failure_copy as fc  # noqa: E402
import agent.chat_completion_helpers as cch  # noqa: E402
import agent.turn_iteration_prep as tip  # noqa: E402
import agent.tool_executor as te  # noqa: E402
import session_rules.turns as turns  # noqa: E402
import plugins.platforms.telegram.adapter_hint as tgh  # noqa: E402
import plugins.platforms.discord.adapter_hint as dch  # noqa: E402
import plugins.platforms.mattermost.adapter as mma  # noqa: E402
import plugins.platforms.slack.adapter_hint as slh  # noqa: E402
import agent.model_metadata as mm  # noqa: E402

out = {
    # prompt_builder
    "DEFAULT_AGENT_IDENTITY": pb.DEFAULT_AGENT_IDENTITY,
    "HERMES_AGENT_HELP_GUIDANCE": pb.HERMES_AGENT_HELP_GUIDANCE,
    "HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS": pb.HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS,
    "SESSION_SEARCH_GUIDANCE": pb.SESSION_SEARCH_GUIDANCE,
    "SKILLS_GUIDANCE": pb.SKILLS_GUIDANCE,
    "TOOL_USE_ENFORCEMENT_GUIDANCE": pb.TOOL_USE_ENFORCEMENT_GUIDANCE,
    "TOOL_USE_ENFORCEMENT_MODELS": list(pb.TOOL_USE_ENFORCEMENT_MODELS),
    "EXECUTION_GUIDANCE_MODELS": list(pb.EXECUTION_GUIDANCE_MODELS),
    "TASK_COMPLETION_GUIDANCE": pb.TASK_COMPLETION_GUIDANCE,
    "PARALLEL_TOOL_CALL_GUIDANCE": pb.PARALLEL_TOOL_CALL_GUIDANCE,
    "OPENAI_MODEL_EXECUTION_GUIDANCE": pb.OPENAI_MODEL_EXECUTION_GUIDANCE,
    "EXECUTION_GUIDANCE_LINE_TOOLS": [[k, sorted(v)] for k, v in pb._EXECUTION_GUIDANCE_LINE_TOOLS.items()],
    "GOOGLE_MODEL_OPERATIONAL_GUIDANCE": pb.GOOGLE_MODEL_OPERATIONAL_GUIDANCE,
    "STEER_CHANNEL_NOTE": pb.STEER_CHANNEL_NOTE,
    "STEER_MARKER_OPEN": turns.STEER_MARKER_OPEN,
    "STEER_MARKER_CLOSE": turns.STEER_MARKER_CLOSE,
    "DEVELOPER_ROLE_MODELS": list(pb.DEVELOPER_ROLE_MODELS),
    "PLATFORM_HINTS": pb.PLATFORM_HINTS,
    "PLUGIN_PLATFORM_HINTS": {"telegram": tgh.PLATFORM_HINT, "discord": dch.PLATFORM_HINT,
                              "mattermost": mma._PLATFORM_HINT, "slack": slh.PLATFORM_HINT},
    "PLUGIN_PLATFORM_HINT_TOOL_NOTES": {"telegram": tgh.PLATFORM_HINT_TOOL_NOTES,
                                        "discord": getattr(dch, "PLATFORM_HINT_TOOL_NOTES", {}),
                                        "mattermost": {},
                                        "slack": getattr(slh, "PLATFORM_HINT_TOOL_NOTES", {})},
    "TELEGRAM_RICH_MESSAGES_HINT": pb.TELEGRAM_RICH_MESSAGES_HINT,
    "WSL_ENVIRONMENT_HINT": pb.WSL_ENVIRONMENT_HINT,
    "WINDOWS_BASH_SHELL_HINT": pb._WINDOWS_BASH_SHELL_HINT,
    "BACKEND_FALLBACK_DESCRIPTIONS": pb._BACKEND_FALLBACK_DESCRIPTIONS,
    "DEFAULT_CONTEXT_LENGTHS": mm.DEFAULT_CONTEXT_LENGTHS,
    "DEFAULT_FALLBACK_CONTEXT": mm.DEFAULT_FALLBACK_CONTEXT,
    "MEMORY_GUIDANCE": {
        f"{int(m)}{int(u)}{int(s)}": pb.build_memory_guidance(m, u, skill_manage_available=s)
        for m in (True, False) for u in (True, False) for s in (True, False)
    },
    # loop
    "MAX_ITERATIONS_SUMMARY_REQUEST": turns.MAX_ITERATIONS_SUMMARY_REQUEST,
    "EMPTY_SUMMARY_RESPONSE": cch._EMPTY_SUMMARY_RESPONSE,
    "MAX_ITERATIONS_NO_SUMMARY": fc._SITE_COPY["max_iterations_no_summary"] if hasattr(fc, "_SITE_COPY") else fc.site_copy("max_iterations_no_summary", limit="{limit}"),
    "TRUNCATED_FINAL": tt._TRUNCATED_FINAL,
    "CEILING_NO_TEXT": tt._CEILING_NO_TEXT,
    "LENGTH_CONTINUATION_OUTPUT_LIMIT": cl._LENGTH_CONTINUATION_OUTPUT_LIMIT,
    "LENGTH_CONTINUATION_NETWORK_STUB": cl._LENGTH_CONTINUATION_NETWORK_STUB,
    "EMPTY_TOOL_RESPONSE_NUDGE": cl._EMPTY_TOOL_RESPONSE_NUDGE,
    "CODEX_INCOMPLETE_NUDGE": cl._CODEX_INCOMPLETE_NUDGE,
    "CODEX_ACK_CONTINUATION_NUDGE": cl._CODEX_ACK_CONTINUATION_NUDGE,
    "DEGENERATE_FINAL_NUDGE": cl._DEGENERATE_FINAL_NUDGE,
    "DROPPED_TOOLCALL_NUDGE_CONTENT": cl._DROPPED_TOOLCALL_NUDGE_CONTENT,
    "RUN_BUDGET_WRAPUP_NOTICE": cl.RUN_BUDGET_WRAPUP_NOTICE,
    "ITERATION_BUDGET_WARNING_TEMPLATE": tip.ITERATION_BUDGET_WARNING_TEMPLATE,
    "INTERRUPT_WAITING_FOR_MODEL_PREFIX": cl.INTERRUPT_WAITING_FOR_MODEL_PREFIX,
    "PENDING_TOOL_RESULT_FINAL": (
        "No reply: the turn stopped while a tool result was still pending. "
        "Send `continue` to let the model summarize."
    ),
    "PRE_LLM_BLOCK_WITHHELD_PROMPT": turns.PRE_LLM_BLOCK_WITHHELD_PROMPT,
    "DEFAULT_CONCURRENT_TOOL_TIMEOUT_S": te._DEFAULT_CONCURRENT_TOOL_TIMEOUT_S,
    "MAX_TOOL_WORKERS": te._MAX_TOOL_WORKERS,
    # background review
    "MEMORY_REVIEW_PROMPT": br._MEMORY_REVIEW_PROMPT,
    "SKILL_REVIEW_PROMPT": br._SKILL_REVIEW_PROMPT,
    "COMBINED_REVIEW_PROMPT": br._COMBINED_REVIEW_PROMPT,
    # titles
    "TITLE_PROMPT_TEMPLATE": tg._TITLE_PROMPT_TEMPLATE,
    "TITLE_LANGUAGE_RULE_MATCH_USER": tg._LANGUAGE_RULE_MATCH_USER,
    "TITLE_LANGUAGE_RULE_PINNED": tg._LANGUAGE_RULE_PINNED,
    "TITLE_RESPONSE_FORMAT": tg._TITLE_RESPONSE_FORMAT,
    "TITLE_MACHINE_PREFIXES": list(tg._MACHINE_PREFIXES),
    "TITLE_PROMPT_GOOD_EXAMPLES": list(tg._PROMPT_GOOD_EXAMPLES),
    "TITLE_PROMPT_VAGUE_EXAMPLE": tg._PROMPT_VAGUE_EXAMPLE,
    # subagents
    "SUBAGENT_CONTEXT_FILES_INTRO": sp._CONTEXT_FILES_INTRO,
    "SUBAGENT_COMPLETION_INSTRUCTIONS": sp._COMPLETION_INSTRUCTIONS,
    "SUBAGENT_ORCHESTRATOR_BLOCK": sp._ORCHESTRATOR_BLOCK,
    "SUBAGENT_LEAF_CHILDREN_NOTE": sp._LEAF_CHILDREN_NOTE,
    "SUBAGENT_NESTED_CHILDREN_NOTE": sp._NESTED_CHILDREN_NOTE,
}

with open(sys.argv[1], "w", encoding="utf-8") as f:
    json.dump(out, f, ensure_ascii=False, indent=1, sort_keys=True)
    f.write("\n")
