<h1 align="center"><img src="./.github/assets/spinecodex-tree.svg" width="52" alt="SpineCodex mark" /> SpineCodex</h1>

<p align="center"><em>OpenAI Codex powered by Spine &mdash; compile subtask trees into structured context for long-horizon coding.</em></p>

<p align="center">
  <a href="https://arxiv.org/abs/2610.37224"><img src="https://img.shields.io/badge/arXiv-2610.37224-b31b1b.svg" alt="arXiv 2610.37224" /></a>
  &middot;
  <a href="https://www.npmjs.com/package/@spinejit/spine-codex"><img src="https://img.shields.io/npm/v/%40spinejit%2Fspine-codex?label=npm" alt="npm version" /></a>
  &middot;
  <a href="https://www.npmjs.com/package/@spinejit/spine-codex"><img src="https://img.shields.io/npm/dt/%40spinejit%2Fspine-codex?label=downloads" alt="npm downloads" /></a>
  &middot;
  <a href="./LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="Apache-2.0 license" /></a>
</p>

<p align="center">English &middot; <a href="./README.zh-CN.md">&#x7B80;&#x4F53;&#x4E2D;&#x6587;</a></p>

<p align="center">
  <img src="./.github/assets/spinecodex-tui.gif" width="800" alt="SpineCodex v0.5.1 terminal demonstration" />
</p>

## Overview

In long-horizon coding runs, agents need full details while a subtask is running, but only its conclusion once it is done. Flat-history harnesses hit three core challenges:

1. **Structural mismatch**: Real coding tasks are recursive trees of nested subtasks, while LLMs read one flat linear tape&mdash;keeping everything bloats context, and editing the middle breaks prompt/KV caching.
2. **Unmanaged implicit boundaries**: Agents already mark local scope in prose (*"First, I'll write a repro test to isolate the bug"*), but harnesses do not track or manage those boundaries&mdash;and compaction slices right across them.
3. **Context length vs. task lifecycle**: Global compaction fires on a fixed token threshold instead of local task state and lifecycle&mdash;dropping live facts an active parent task still needs and causing drift (while spawning subagents for sequential steps adds heavy cross-session context-resending overhead).

**SpineCodex** makes a persistent subtask tree (**`SpineTree`**) the source of truth and compiles it into minimal effective LLM context before every call&mdash;folding finished subtasks into concise conclusions while keeping active parent context intact and prefix-cache hits warm.

## Quick Start

Install globally and run directly&mdash;SpineCodex inherits your existing `~/.codex` configuration, credentials, and skills out of the box:

```bash
npm install -g @spinejit/spine-codex@latest
spine-codex
```

- **SpineCodex `v0.7.1`** tracks OpenAI Codex `0.177.4`.
- **Optional local memory view**: Run `/experimental` in the TUI to enable `Spinetree memory projection` (exports closed-node memory under `.codex/spinetree/` for inspection).

## How Spine Works

<p align="center">
  <img src="./.github/assets/spine-workflow.png" width="820" alt="Spine architecture overview" />
</p>

Spine addresses each challenge by compiling `SpineTree` into LLM context before every turn:

- **Managed boundaries (`Open` / `Close` / `Next` / `Spawn`)**: Lightweight model-driven primitives turn local intent into explicit runtime tree nodes outside chat. Sequential subtasks open and close locally without subagent overhead, while independent branches scale out in parallel via `Spawn` into the same tree.
- **Lifecycle-driven folding**: The instant a subtask closes, its noisy exploration trace folds into a concise returned conclusion while active parent tasks remain full and verbatim&mdash;and raw logs stay archived losslessly on the tree.
- **Prefix-cache safe by construction**: DFS compiles the tree as a LIFO stack, so folding happens strictly at the active right edge of the compiled prompt. Everything earlier stays byte-identical and KV caching stays warm.

For formal definitions, compilation rules, and ablation studies, see the paper: [*Spine: Compiling Subtask Trees into Structured Context for Long-Horizon Coding Agents*](https://arxiv.org/abs/2610.37224).

## Benchmark Highlights

Evaluated across three long-horizon software engineering benchmarks ([arXiv:2610.37224](https://arxiv.org/abs/2610.37224)):

| Benchmark | Setting | SpineCodex vs. Baseline |
| :--- | :--- | :--- |
| **[SWE-Milestone](https://github.com/DeepCommit-ai/SWE-Milestone)** | `GPT-5.6 Sol` (98 milestones) | **42.6% vs. 38.1% Score (+11.8%)**, **19 vs. 14** resolved, **-45%** avg. input tokens/req, **-32.4% total cost** vs. native Codex |
| **SWE-Milestone** | `Grok 4.6` (98 milestones) | **40.4% vs. 35.5% Score (+13.8%)**, **-37.9% total cost** vs. native Codex |
| **SWE-Milestone** | Context-management baselines (`GPT-5.6 Sol`) | **-73.7% total cost** vs. recursive subagent delegation (`19 vs. 17` resolved); **+14.8%&ndash;16.7% Score** & **-22.7%&ndash;58.1% cost** vs. history compression/folding |
| **[ProgramBench](https://programbench.com)** | `GPT-5.6 Sol` / `Grok 4.6` (50 tasks) | **73.35% vs. 62.55% (+17.3% rel.)** avg. pass rate & **7/50 vs. 2/50** tasks &ge;95% (`GPT-5.6 Sol`); **+10.2%** avg. pass rate & **-13.3% cost** (`Grok 4.6`) |
| **[FrontierSWE](https://www.frontierswe.com)** | 10 open-ended tasks (5 trials/task) | Improves Mean@5 on **8/10** tasks (`GPT-5.6 Sol`, **-6.7% cost**) and **6/10** tasks (`Grok 4.6`, **-19.2% cost**) |

<details>
<summary>Recent Releases</summary>

- **v0.7.1** &mdash; Guides parent tasks to use completed child work and preserves the active Spine branch after interrupted local compaction. [Release notes](codex-rs/docs/releases-0.7.1.md)
- **v0.7.0** &mdash; Updates OpenAI Codex to `0.177.4` and preserves Spine session history across the upgrade. [Release notes](codex-rs/docs/releases-0.7.0.md)
- **v0.6.0** &mdash; Updates the upstream OpenAI Codex baseline to `0.170.0`. [Release notes](codex-rs/docs/releases-0.6.0.md)
- **v0.5.1 / v0.5.0** &mdash; Updates upstream OpenAI Codex baseline to `0.164.0` with full `GPT-6.1-Sol` / `GPT-6-Astra` support, embedded app-server startup isolation, prompt-cache preservation in spawned children, and Spine lineage preservation across compacted sessions.
- **v0.4.0** &mdash; Updates upstream baseline to `0.153.4` and removes legacy 4096-item source-ledger and 1 MiB synthetic context-plan caps for ultra-long sessions.
- **v0.3.0** &mdash; Introduces the SpineSDK sampling-boundary runtime with unified `Open` / `Close` / `Next` / `Spawn` primitives.

Full release notes: [GitHub Releases](https://github.com/GhabiX/SpineCodex/releases).
</details>

## Spine Ecosystem

- **SpineCodex** (this repository) &mdash; Standalone Codex CLI distribution with Spine built in (`@spinejit/spine-codex`).
- **[Spine for Pi & DeepSeek Harness](https://github.com/GhabiX/spine-plugin)** &mdash; Official Spine plugins for [Pi](https://github.com/badlogic/pi-mono) (`@spinejit/pi-spinejit`) and DeepSeek Harness (`@spinejit/dsh-spinejit`), plus companion TUI extensions including [`@spinejit/pi-compact-tree`](https://github.com/GhabiX/pi-compact-tree).

## Citation

If you find Spine or SpineCodex useful in your research or engineering workflow, please cite our paper:

```bibtex
@misc{xiang2026spine,
  title         = {Spine: Compiling Subtask Trees into Structured Context for Long-Horizon Coding Agents},
  author        = {Jiahong Xiang and Kunqiu Chen and Lingming Zhang and Yuqun Zhang},
  year          = {2026},
  eprint        = {2610.37224},
  archivePrefix = {arXiv},
  primaryClass  = {cs.SE},
  url           = {https://arxiv.org/abs/2610.37224}
}
```

## License & Contributing

SpineCodex is maintained by [Jiahong Xiang](https://ghabix.github.io) and [Kunqiu Chen](https://camsyn.github.io) under the [Apache-2.0 License](LICENSE). Upstream [OpenAI Codex](https://github.com/openai/codex) and derived components retain their attribution in [NOTICE](NOTICE). Bug reports and feature discussions are welcome in [GitHub Issues](https://github.com/GhabiX/SpineCodex/issues).
