"""pytest plugin: record every classify_api_error call made by upstream's own classifier tests.

Run from the upstream checkout (see gen/README):
  HERMES_LLM_RECORD=<out.json> python -m pytest -p record_classifier tests/agent/test_error_classifier*.py
Each record holds the classifier inputs (status/body/str(error)/type/headers + routing kwargs) and
upstream's verdict, so the Rust classifier is checked against exactly what upstream's tests exercise.
"""
import atexit
import json
import os
import time

import agent.error_classifier as ec

_OUT = os.environ["HERMES_LLM_RECORD"]
_RECORDS = []
_orig = ec.classify_api_error


def _headers(error):
    h = ec._from_cause_chain(error, ec._headers_of, None)
    try:
        return [[str(k), str(v)] for k, v in dict(h).items()] if h else []
    except Exception:
        return []


def _wrapped(error, **kw):
    result = _orig(error, **kw)
    try:
        ctx = dict(result.error_context or {})
        reset = ctx.pop("reset_at", None)
        _RECORDS.append({
            # status attribute only; a status carried in the body is derived by the classifier itself
            "status": ec._from_cause_chain(error, ec._status_of, None),
            "native_details": getattr(error, "details", None) is not None,
            "body": ec._extract_error_body(error),
            "text": str(error),
            "error_type": type(error).__name__,
            "os_error": isinstance(error, (TimeoutError, ConnectionError, OSError)),
            "has_cause": error.__cause__ is not None or error.__context__ is not None,
            "headers": _headers(error),
            "anonymous": kw.get("api_key") is not None,
            "provider": kw.get("provider", ""), "model": kw.get("model", ""), "base_url": kw.get("base_url", ""),
            "approx_tokens": kw.get("approx_tokens", 0), "context_length": kw.get("context_length", 200000),
            "num_messages": kw.get("num_messages", 0),
            "expect": {
                "reason": result.reason.value, "status_code": result.status_code, "message": result.message,
                "retryable": result.retryable, "should_compress": result.should_compress,
                "should_rotate_credential": result.should_rotate_credential, "should_fallback": result.should_fallback,
                "error_context": json.loads(json.dumps(ctx, default=str)),
                "reset_in": None if not isinstance(reset, (int, float)) else round(reset - time.time()),
            },
        })
    except Exception:
        pass
    return result


ec.classify_api_error = _wrapped


@atexit.register
def _dump():
    with open(_OUT, "w", encoding="utf-8") as f:
        json.dump(_RECORDS, f, indent=1, sort_keys=True, ensure_ascii=False, default=str)
