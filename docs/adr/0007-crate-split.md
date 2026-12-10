# Workspace split into vertical crates

The port is a Cargo workspace with one crate per vertical (core, state, llm, tools, memory, mcp, agent, gateway, platforms, api, cron, stt, cli) behind a single `hermes-rs` binary. At an expected 150–250k lines a single crate would serialize compilation and make every edit rebuild everything; per-vertical crates give parallel and incremental builds and let parallel work streams own disjoint directories. Crate boundaries follow the dependency direction core → state/llm → tools/memory/mcp → agent → gateway/cron/api/platforms → cli; cycles are not allowed.
