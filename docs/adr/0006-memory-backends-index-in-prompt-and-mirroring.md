# Memory backends: index in the prompt, mirrored flat files

Besides upstream's flat `MEMORY.md`/`USER.md`, hermes-rs offers OKF-bundle and SQLite backends with unbounded storage. Only a bounded index of Memory articles (and as many User facts as fit) goes into the system prompt; full articles are read through the `memory` tool. After every write the index and user facts are mirrored back into `MEMORY.md`/`USER.md`, and edits Python made to those files are imported before re-mirroring, so Python Hermes on the same home keeps working with a useful (if truncated) memory.

## Considered Options

- Put whole articles in the prompt: unbounded prompt growth and cache churn.
- No mirroring: Python Hermes on the same home would see empty memory.
