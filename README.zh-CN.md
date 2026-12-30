<h1 align="center"><img src="./.github/assets/spinecodex-tree.svg" width="52" alt="SpineCodex 标志" /> SpineCodex</h1>

<p align="center"><em>内置 Spine 的开源 Codex 发行版 —— 将持久化子任务树即时编译为结构化上下文。</em></p>

<p align="center">
  <a href="https://arxiv.org/abs/2610.37224"><img src="https://img.shields.io/badge/arXiv-2610.37224-b31b1b.svg" alt="arXiv 2610.37224" /></a>
  ·
  <a href="https://www.npmjs.com/package/@spinejit/spine-codex"><img src="https://img.shields.io/npm/v/%40spinejit%2Fspine-codex?label=npm" alt="npm 版本" /></a>
  ·
  <a href="https://www.npmjs.com/package/@spinejit/spine-codex"><img src="https://img.shields.io/npm/dt/%40spinejit%2Fspine-codex?label=downloads" alt="npm 下载量" /></a>
  ·
  <a href="./LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="Apache-2.0 许可证" /></a>
</p>

<p align="center"><a href="./README.md">English</a> · 简体中文</p>

<p align="center">
  <img src="./.github/assets/spinecodex-tui.gif" width="800" alt="SpineCodex v0.5.1 终端实机演示" />
</p>

## 简介

在跨模块重构、版本迁移与整仓构建等长程开发任务中，智能体在子任务进行时需要完整细节，但子任务完成后只需要结论。以扁平历史管理上下文的现有框架面临三个核心挑战：

1. **结构失配**：真实编码任务是嵌套子任务的递归树，而大模型只能读取一维线性序列——全量保留会让上下文持续膨胀，修改中间历史又会破坏前缀缓存（KV cache）。
2. **隐式边界失管**：智能体原本就会在思考过程里自然划定局部范围（例如“我先写个复现测试定位 bug”），但框架既不追踪也不管理这些边界，一旦触发压缩就会横切任务边界。
3. **上下文长度与任务生命周期脱节**：全局压缩只在固定 token 阈值触发，与局部任务的真实状态和生命周期无关——容易裁掉父任务仍在依赖的活信息并导致跑偏；而为串行步骤频繁派生子智能体又会带来沉重的跨会话上下文重传开销。

**SpineCodex** 以一棵持久化子任务树（**`SpineTree`**）作为唯一真相源，在每次调用模型前将其即时编译为最小有效上下文——子任务一完成即折叠为简洁结论，外层活跃任务保持原样完整，同时前序前缀逐字节不变以持续命中 KV cache。

## 快速开始

全局安装后直接启动，自动继承现有的 `~/.codex` 配置、登录态与技能，开箱即用：

```bash
npm install -g @spinejit/spine-codex@latest
spine-codex
```

- **SpineCodex `v0.7.1`** 对应 OpenAI Codex `0.177.4`。
- **可选本地记忆导出**：在终端运行 `/experimental` 可开启 `Spinetree memory projection`（将已闭合节点记忆导出至 `.codex/spinetree/` 便于本地查阅）。

## 核心机制

<p align="center">
  <img src="./.github/assets/spine-workflow.png" width="820" alt="Spine 架构总览" />
</p>

Spine 在每次模型调用前将 `SpineTree` 编译为线性上下文，逐一对应上述三个挑战：

- **显式受管边界（`Open` / `Close` / `Next` / `Spawn`）**：智能体通过轻量原语将局部任务意图转化为对话流之外的运行时树节点。串行局部步骤直接在当前会话内轻量开合、无需子智能体开销，需要并行分治时再通过 `Spawn` 委派到同一棵树中。
- **生命周期驱动即时折叠**：子任务一闭合，其冗长的中间试错轨迹立刻折叠为简洁的返回结论，外层活跃任务保持完整原文；全部原始日志无损归档在树上，可随时回查。
- **结构上天然保前缀缓存**：深度优先（DFS）按后进先出栈顺序编译任务树，折叠只发生在当前上下文最右侧的活跃末端，更早的前序前缀保持逐字节不变，KV cache 持续命中。

完整形式化定义、编译规则与消融实验详见论文：[*Spine: Compiling Subtask Trees into Structured Context for Long-Horizon Coding Agents*](https://arxiv.org/abs/2610.37224)。

## 实验结果速览

在三类互补的长程软件工程基准上的系统评估结果（[arXiv:2610.37224](https://arxiv.org/abs/2610.37224)）：

| 评测基准 | 模型与设定 | SpineCodex 对比基线核心结果 |
| :--- | :--- | :--- |
| **[SWE-Milestone](https://github.com/DeepCommit-ai/SWE-Milestone)** | `GPT-5.6 Sol`（98 个里程碑） | **得分 42.6% vs. 38.1%（+11.8%）**，解决 **19 vs. 14** 个里程碑，单次平均输入减少 **45%**，对比原生 Codex **总成本降低 32.4%** |
| **SWE-Milestone** | `Grok 4.6`（98 个里程碑） | **得分 40.4% vs. 35.5%（+13.8%）**，对比原生 Codex **总成本降低 37.9%** |
| **SWE-Milestone** | 上下文管理基线对比（`GPT-5.6 Sol`） | 对比递归子智能体委派**总成本降低 73.7%**（解决 `19 vs. 17`）；对比历史压缩与单层折叠方法**得分提升 14.8%–16.7%**、**成本降低 22.7%–58.1%** |
| **[ProgramBench](https://programbench.com)** | `GPT-5.6 Sol` / `Grok 4.6`（50 个整仓重建任务） | `GPT-5.6 Sol` 平均测试通过率 **73.35% vs. 62.55%（相对 +17.3%）**，高分任务（≥95%）**7/50 vs. 2/50**；`Grok 4.6` 平均通过率 **+10.2%**、**成本 -13.3%** |
| **[FrontierSWE](https://www.frontierswe.com)** | 10 个开放复杂工程任务（每任务 5 次独立运行） | `GPT-5.6 Sol` 在 **8/10** 个任务上提升 Mean@5（**成本 -6.7%**）；`Grok 4.6` 在 **6/10** 个任务上双指标提升（**成本 -19.2%**） |

<details>
<summary>近期版本更新</summary>

- **v0.7.1** — 引导父节点利用子节点返回的结果，减少重复验证。本地压缩中断后，恢复会话时保留原有的 Spine 分支。[发布说明](codex-rs/docs/releases-0.7.1.md)
- **v0.7.0** — 同步上游 OpenAI Codex 至 `0.177.4`，升级后可继续使用原有的 Spine 会话记录。[发布说明](codex-rs/docs/releases-0.7.0.md)
- **v0.6.0** — 将上游 OpenAI Codex 基线更新至 `0.170.0`。[发布说明](codex-rs/docs/releases-0.6.0.md)
- **v0.5.1 / v0.5.0** — 同步上游 OpenAI Codex 基线至 `0.164.0`，支持 `GPT-6.1-Sol` / `GPT-6-Astra`，隔离官方 Codex 守护进程启动路径，并在派生子会话与压缩恢复中完整保持提示词缓存键与 Spine 谱系。
- **v0.4.0** — 同步上游基线至 `0.153.4`，解除超长会话下 4096 条历史账本上限与 1 MiB 合成计划字节上限。
- **v0.3.0** — 引入基于 SpineSDK 采样边界的统一运行时与 `Open / Close / Next / Spawn` 原语。

完整更新记录见 [GitHub Releases](https://github.com/GhabiX/SpineCodex/releases)。
</details>

## 开源生态

- **SpineCodex**（本仓库）—— 内置 Spine 的独立 Codex 发行版（`@spinejit/spine-codex`）。
- **[Spine for Pi & DeepSeek Harness](https://github.com/GhabiX/spine-plugin)** —— 面向开源框架 [Pi](https://github.com/badlogic/pi-mono)（`@spinejit/pi-spinejit`）与 DeepSeek Harness（`@spinejit/dsh-spinejit`）的官方插件，以及配套终端紧凑过程树插件 [`@spinejit/pi-compact-tree`](https://github.com/GhabiX/pi-compact-tree)。

## 引用

如果 Spine 或 SpineCodex 对你的研究或工程工作有帮助，欢迎引用我们的论文：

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

## 许可证与贡献

SpineCodex 由 [香佳宏 (Jiahong Xiang)](https://ghabix.github.io) 与 [陈昆秋 (Kunqiu Chen)](https://camsyn.github.io) 维护，采用 [Apache-2.0 许可证](LICENSE)。上游 [OpenAI Codex](https://github.com/openai/codex) 及相关派生组件署名保留在 [NOTICE](NOTICE) 中。欢迎通过 [GitHub Issues](https://github.com/GhabiX/SpineCodex/issues) 反馈问题与交流想法。
