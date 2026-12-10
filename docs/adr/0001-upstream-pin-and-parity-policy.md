# Upstream pin and parity policy

hermes-rs follows Hermes Agent at one fixed commit (`b071c23b08aaf0a03b78b010df03ebee072cc793`), not at moving `main`, and not the Go port it borrows its structure from. Upstream code at the pin is the specification for every in-scope feature; a feature is either ported in full, listed as `skipped: <reason>`, or `out` in `docs/PARITY.md`. Tracking `main` would make "compatible" unfalsifiable, and copying the Go port's restrictions would ship its gaps.

## Consequences

Moving the pin is an explicit project: regenerate fixtures from the new pin, diff the inventories, update PARITY.md.
