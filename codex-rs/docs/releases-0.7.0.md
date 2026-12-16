# SpineCodex 0.7.0

SpineCodex 0.7.0 moves from OpenAI Codex 0.170.0 to
[0.177.4](https://github.com/openai/codex/releases/tag/rust-v0.177.4).
You can resume sessions saved with SpineCodex 0.6.0, including sessions with
nested tasks, spawned agents, and compacted history.

- Returning to a retained conversation restores its latest Spine tree and
  keeps child progress with the conversation that started the work.
- If the model rejects an audio recording, retries keep the active Spine task
  and preserve the edit when the session is resumed or forked.
- The terminal compares the background service against the Codex compatibility
  version when you switch back to a conversation.

Upgrade with `npm install -g @spinejit/spine-codex@latest`. The npm package and
the terminal header show `0.7.0`. Running `spine-codex --version` reports the
Codex compatibility version, `0.177.4`.

Thanks to [ren2019](https://github.com/ren2019) for the migration and regression
tests in [#15](https://github.com/GhabiX/SpineCodex/pull/15),
[#16](https://github.com/GhabiX/SpineCodex/pull/16), and
[#17](https://github.com/GhabiX/SpineCodex/pull/17).
