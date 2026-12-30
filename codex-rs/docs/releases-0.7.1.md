# SpineCodex 0.7.1

- When a child branch closes, the default prompt guides the parent to use the
  returned results, check any gaps, and finish once the request is satisfied.
- If local compaction stops before it saves a checkpoint, resuming a Spine
  session keeps the original conversation and active branch. The uncommitted
  output stays in the session log without using space in the model context.
  A retry needs a fresh summary. An empty response or a progress update leaves
  the conversation intact and reports a compaction error.

This recovery applies to readable session histories. It does not repair
damaged session files. The Codex compatibility version reported by
`spine-codex --version` remains `0.177.4`.

Thanks to [ren2019](https://github.com/ren2019) for the parent prompt in
[#18](https://github.com/GhabiX/SpineCodex/pull/18) and the interrupted
compaction fix in [#19](https://github.com/GhabiX/SpineCodex/pull/19).
