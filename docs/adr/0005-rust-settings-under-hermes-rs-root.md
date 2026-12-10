# Rust-only settings live under `hermes_rs:`

Settings that only hermes-rs understands (web UI toggle, memory backend, concise mode) live under a single top-level `hermes_rs:` key in the shared `config.yaml`. Python Hermes then sees one unknown root (a harmless "not a recognized config key" warning) instead of unknown keys scattered inside its own sections, where a future upstream key could collide with ours.
