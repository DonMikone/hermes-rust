# Owner model and coexistence with Python Hermes

hermes-rs reads and writes the same Hermes Home in place and uses upstream's owner model (gateway lock, PID file, control socket, `hermes-gateway-v1`): the first process becomes the Owner and is the only writer of `state.db`, cron state and the delivery ledger; every other process is a Client. If a Python Hermes gateway owns the profile, hermes-rs refuses to start (exit 3) instead of joining as a client, because the two implementations' internal state machines are not guaranteed to agree.

## Considered Options

- Separate home (`hermes-rs/` subdirectory, as the Go port does): safe but loses the user's sessions and memory, which defeats "drop-in".
- Rust as client of a Python owner: would need the full private protocol surface of upstream to match exactly; rejected for v0.1.
