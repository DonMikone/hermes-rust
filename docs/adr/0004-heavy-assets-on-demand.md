# Heavy assets are downloaded on demand

The Svelte web UI and local speech-to-text (transcribe.cpp shared libraries plus a 528 MB model) are not compiled into the binary. They are fetched from pinned URLs, verified by SHA-256, and cached under `<home>/cache/` only when the user enables them. This keeps the single binary small and its RSS low for the common headless/gateway use, at the cost of a first-use download and a network dependency for those features.
