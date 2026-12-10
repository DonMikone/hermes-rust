"""Dump upstream hermes_yaml.safe_load results for YAML 1.1 scalar forms -> crates/hermes-core/tests/fixtures/yaml11_cases.json.

Each case: the document `v: <scalar>` (or a full doc), the loaded value of `v` as JSON plus its Python
type name, or the exception type + first message line. Floats inf/nan are encoded as strings.
Usage: python dump_yaml11.py <out.json>
"""
import json
import math
import os
import sys
import warnings

warnings.simplefilter("ignore")

sys.path.insert(0, os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream"))

BOOLS = "y Y yes Yes YES n N no No NO true True TRUE false False FALSE on On ON off Off OFF".split()
NULLS = ["~", "null", "Null", "NULL", "", "''", '""', "nUll"]
INTS = ["0", "42", "-17", "+5", "0o17", "0x1F", "0X1f", "0b1010", "0777", "0888", "1_000", "0x_1F", "1:20",
        "-1:20:30", "190:20:30", "012345", "00", "08"]
FLOATS = ["1.5", "-1.5", "1e3", "1.0e+3", "6.8523015e+5", "1_000.5", ".5", "1.", ".inf", "-.inf", "+.inf", ".Inf",
          ".INF", ".nan", ".NaN", ".NAN", "1:20.5", "1e-3", "0.1_0"]
STRINGS = ["yes please", "'yes'", '"on"', "ON!", "Yes.", "nope", "0x", "0b2", "1__0", "1:2:3x", "2024-01-02",
           "2024-01-02T03:04:05Z", "=", "<<", "!!str 1", "!!int '7'", "!!bool yes", "tRUE"]
DOCS = [
    "a: 1\na: 2\n",
    "a:\n  b: 1\n  b: 2\n",
    "a: 1\nA: 2\n",
    "? [a]\n: 1\n",
    "a: &x 1\nb: *x\n",
    "<<: {a: 1}\nb: 2\n",
    "%YAML 1.2\n---\nv: on\n",
    "\ufeffv: yes\n",
    "v: [y, n, ~, 0o7, 1:20]\n",
    "- {url: http://h}\n",
    "v: !!binary aGk=\n",
    "v: 2024-01-02\n",
]


def encode(v):
    if isinstance(v, float) and (math.isinf(v) or math.isnan(v)):
        return str(v)
    if isinstance(v, bytes):
        return v.decode("latin-1")
    if isinstance(v, dict):
        return {str(k): encode(x) for k, x in v.items()}
    if isinstance(v, list):
        return [encode(x) for x in v]
    if not isinstance(v, (str, int, float, bool, type(None))):
        return str(v)
    return v


def run(doc, key):
    import hermes_yaml
    try:
        data = hermes_yaml.safe_load(doc)
    except Exception as e:
        return {"error": type(e).__name__, "message": str(e).strip().splitlines()[0] if str(e).strip() else ""}
    v = data.get(key) if key and isinstance(data, dict) else data
    return {"value": encode(v), "type": type(v).__name__}


def main():
    out = os.path.abspath(sys.argv[1])
    cases = []
    for group, items in [("bool", BOOLS), ("null", NULLS), ("int", INTS), ("float", FLOATS), ("string", STRINGS)]:
        for s in items:
            doc = f"v: {s}\n"
            cases.append({"group": group, "scalar": s, "doc": doc, **run(doc, "v")})
    for doc in DOCS:
        cases.append({"group": "doc", "doc": doc, **run(doc, None)})
    with open(out, "w") as f:
        json.dump({"cases": cases}, f, indent=1, ensure_ascii=False)
        f.write("\n")
    print(f"yaml11: {len(cases)} cases -> {out}")


if __name__ == "__main__":
    main()
