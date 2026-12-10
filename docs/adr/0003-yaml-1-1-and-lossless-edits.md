# YAML 1.1 semantics with lossless edits

`config.yaml` is read with YAML 1.1 scalar resolution (`on`/`off`/`yes`/`no` are booleans, `0777` is octal, duplicate keys are errors) because upstream loads it with PyYAML, and a 1.2 parser would silently read `memory_enabled: off` as the string "off". Writes edit the document losslessly (comments, order, `${VAR}` templates kept) because users hand-edit this file; a parse-and-reemit writer would destroy their comments on every `config set`.

## Consequences

Two YAML components: an event-level 1.1 resolver for reading and a CST editor for writing. Structural edits the editor cannot express fall back to re-emitting with a warning.
