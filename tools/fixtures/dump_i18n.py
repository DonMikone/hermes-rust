"""Dump resolved upstream i18n strings -> crates/hermes-core/tests/fixtures/i18n.json.

Sample = every 20th key of the flattened en core catalog, every de-missing key (English fallback),
an unknown key, a formatted key; plus language-id normalization and a TUI-surface sample.
Usage: python dump_i18n.py <out.json>
"""
import json
import os
import sys
import tempfile

sys.path.insert(0, os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream"))


def main():
    out = os.path.abspath(sys.argv[1])
    home = tempfile.mkdtemp()
    os.environ.update(HERMES_HOME=home, HOME=home)
    os.environ.pop("HERMES_LANGUAGE", None)
    from agent import i18n

    en = i18n._load_catalog("en")
    de = i18n._load_catalog("de")
    keys = sorted(en)
    sample = keys[::20] + sorted(k for k in en if k not in de) + ["no.such.key"]
    strings = {k: {"en": i18n.t(k, lang="en"), "de": i18n.t(k, lang="de")} for k in sample}
    fmt_key = next(k for k in keys if "{" in en[k] and "{{" not in en[k])
    tui_de = i18n.surface_catalog("de", "tui")
    tui_sample = {k: tui_de[k] for k in sorted(tui_de)[::40]}
    langs = ["en", "de", "DE", "de-DE", "de_DE", "zh-TW", "zh-hant", "zh-Hans", "pt-BR", "xx", ""]
    with open(out, "w") as f:
        json.dump({"default_language": i18n.DEFAULT_LANGUAGE,
                   "supported_languages": list(i18n.supported_languages()),
                   "en_key_count": len(en), "de_key_count": len(de),
                   "normalize": {l: i18n._normalize_lang(l) for l in langs},
                   "strings": strings,
                   "format": {"key": fmt_key, "raw": en[fmt_key],
                              "missing_kwarg": i18n.t(fmt_key, lang="en", __unused__=1)},
                   "tui_de_sample": tui_sample}, f, indent=1, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    print(f"i18n: {len(strings)} keys -> {out}")


if __name__ == "__main__":
    main()
