The changelog can be found on the [releases page](https://github.com/openai/codex/releases).

## Unreleased

- Spine: once an `open`, `close` or `next` has taken effect, the model no longer sees the call, its receipt or the reasoning of that reply; other tool calls and messages in the reply stay. `<spine_node>` now says in plain words which task the model is in, and a new one after `close` says where it returned to, so each conclusion is sent once. `prompt.node` is optional and follows that text. `<spine_memory>` carries its node's goal and is a developer message. The rollout, the tree and what the tools return are unchanged on disk; an existing session's first request after the upgrade misses the prompt cache from its first node on.
- Fix missing command lifecycle events when unified exec cannot create a process, preserving approval rejection and sandbox retry behavior. Thanks @Marvinthebored ([#44557](https://github.com/openai/codex/issues/44557)).
