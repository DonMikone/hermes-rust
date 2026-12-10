"""Dump upstream DEFAULT_CONFIG -> crates/hermes-core/tests/fixtures/config_defaults.json.

Key order follows upstream (it is the order `config show`/save emit); `_config_version` is also lifted
to the top level for convenience.
Usage: python dump_config.py <out.json>
"""
import json
import os
import sys

sys.path.insert(0, os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream"))


def main():
    out = os.path.abspath(sys.argv[1])
    from hermes_cli.config_defaults import DEFAULT_CONFIG
    with open(out, "w") as f:
        json.dump({"_config_version": DEFAULT_CONFIG["_config_version"], "defaults": DEFAULT_CONFIG},
                  f, indent=1, ensure_ascii=False)
        f.write("\n")
    print(f"config: {len(DEFAULT_CONFIG)} top-level keys -> {out}")


if __name__ == "__main__":
    main()
