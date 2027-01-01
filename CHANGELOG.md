The changelog can be found on the [releases page](https://github.com/openai/codex/releases).

## Unreleased

- Spine: a successful `open`, `close` or `next` now reports the node it closed, the node the model is in, and the siblings closed earlier. `<spine_memory>` carries its node's goal and is a developer message, like `<spine_node>`. Existing sessions resume unchanged on disk; their first request after the upgrade misses the prompt cache from the first closed node on.
- Fix missing command lifecycle events when unified exec cannot create a process, preserving approval rejection and sandbox retry behavior. Thanks @Marvinthebored ([#44557](https://github.com/openai/codex/issues/44557)).
