"""Dump formatter parity fixtures from upstream hermes-agent @ b071c23b.

Run from the upstream checkout with its venv:
    cd /tmp/hermes-upstream-pin && SLACK_APP_TOKEN=xapp-test /tmp/hermes-py-pin/bin/python \
        crates/hermes-platforms/tests/fixtures/dump_upstream.py \
        > crates/hermes-platforms/tests/fixtures/upstream_format.json
"""
import json
import os

os.environ.setdefault("SLACK_APP_TOKEN", "xapp-test")

from gateway.config import PlatformConfig
from gateway.platforms.base import BasePlatformAdapter, utf16_len
from gateway.platforms.helpers import convert_table_to_bullets
from plugins.platforms.telegram.telegram_chunking import open_mdv2_entities, split_formatted_mdv2
from plugins.platforms.telegram.telegram_markdown import to_markdown_v2
from plugins.platforms.slack.adapter import SlackAdapter
from plugins.platforms.slack.block_kit import render_blocks
from plugins.platforms.telegram.telegram_split import _strip_mdv2

vectors = json.load(open("tests/conformance/vectors/telegram.json"))["vectors"]
inputs = [v["input"] for v in vectors]
inputs += [
    "", "plain", "a_b_c snake_case", "**bold** and *it* and ***both***", "**a *i* b**", "***a* b**",
    "****x****", "**Use \\*args**", "**2*3 = 6**", "**rm -rf *.tmp**", "* bullet\n* list",
    "- dash item\n- another", "1. one\n2. two", "# H1\n## **H2 bold**\n### h3", "Price: $5 (approx) {x}",
    "[link](https://example.com/a_(b)) and [bad](Title) and [mail](mailto:a@b.c)",
    "see https://example.com/path_with_underscores?a=1&b=2. Next", "*Open https://x/a*;b*c now*",
    "**https://x/a**,next", "~~strike~~ ||spoiler|| ~~a https://x/~~ b",
    "> quote line\n> second\nafter", "**> expandable quote\n> more||", "**> no close",
    "```python\nprint('a_b')\n```\nafter `inline_code` and ``dbl ` tick``",
    "Here is code: ```bash\necho \\\\ `x`\n```", "    indented ```\n```\nfence\n```",
    "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |", "| | A | B |\n|---|---|---|\n| x | 1 | 2 |",
    "A \\rightarrow B and $x \\leq y$ and `\\to code`", "path C:\\in and a/\\to and \\alpha\\beta\\data",
    "$5 \\to $ 10", "emoji 😀 **bold 😀** _x_", "Ünïcödé *kursiv* — dash", "a\\*b\\_c",
    "trailing \\", "(paren) [bracket] {brace} #hash +plus -minus =eq |pipe .dot !bang",
    "**bold\nsame paragraph**", "**bold\n\nnew paragraph**", "*it\nnewline*",
    "nested **bold _under_ x**", "URL in code `https://x/*y*`", "http://a.b/c)d) e",
    "`unclosed", "``` unclosed fence\ncode", "**", "*", "***", "a ** b ** c", "x * y * z",
]
cases = [{"input": s, "mdv2": to_markdown_v2(s), "strip": _strip_mdv2(s), "tables": convert_table_to_bullets(s)} for s in inputs]

split_inputs = [
    "a" * 4106,
    ("word " * 1200).strip(),
    "**" + ("bold text " * 600) + "**",
    "```python\n" + ("x = 1\n" * 900) + "```\ntail",
    "😀" * 2100 + " end",
    ("line with *ital* and ||spoil|| and . dots\n" * 150),
]
splits = []
for s in split_inputs:
    formatted = to_markdown_v2(s)
    chunks = split_formatted_mdv2(formatted, 4096, BasePlatformAdapter.truncate_message, utf16_len)
    splits.append({"input": s, "chunks": chunks})

entities = [{"input": s, "open": open_mdv2_entities(s)} for s in
            ["*a", "*a*", "_x __u", "||s", "`*code*` *b", "**> q||", "[x](y*) *", "\\*a", "~~a~"]]

slack = SlackAdapter(PlatformConfig(enabled=True, token="xoxb-test", extra={}))
slack_inputs = inputs + [
    "| 名前 | 値 |\n|:--|--:|\n| 漢字 | 1 |\n| ab | 22 |", "x | y\n--- | ---\nshort", "```\n| a | b |\n|---|---|\n```",
    "<!here> hi <!channel|ch> <!EVERYONE> <@U123> <#C9|gen> <https://x.y|lbl> a & b < c > d &amp; &lt;",
    "# **Title**\ntext ~~gone~~ ***both*** **end!**", "```py\ncode\n```\nmid ```js\nx```",
    "> q1\n> *q2*\n\n---\n\n- a\n  - b\n\n1. one\n\n2. two\n   cont", "***\n# ***\n#   \n~~~\nt\n~~~",
    "[a](<https://x.y/z>) ![img](https://x/i.png) `a*b*` _u_ __bb__ *i <@U1|n> x*",
    "| | |\n|---|---|\n| `c` | [l](https://e.x) |", "# " + "h" * 200, ("para line\n" * 400).strip(),
    "```\n" + ("code line\n" * 400) + "```", "\n\n".join(f"p{i}" for i in range(60)),
]
slack_format = [{"input": s, "out": slack.format_message(s)} for s in slack_inputs]
slack_blocks = [{"input": s, "blocks": render_blocks(s, mrkdwn_fn=slack.format_message)} for s in slack_inputs]

print(json.dumps({"format": cases, "splits": splits, "open_entities": entities,
                  "slack_format": slack_format, "slack_blocks": slack_blocks}, ensure_ascii=False, indent=1))
