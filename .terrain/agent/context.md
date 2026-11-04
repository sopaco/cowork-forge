---
type: agent_context
project: cowork-forge
title: Agent Architecture Context
source: .
---

## 项目概览

Cowork Forge 是一个 AI 原生的多 Agent 软件开发平台：内部 PM、架构师、项目经理、工程师等专业 Agent 通过 7 阶段流水线协作，将原始想法自动转化为可交付的软件产物。

- **用户**：独立开发者、产品经理、技术负责人，面向从想法到交付的端到端交付场景
- **核心**：想法捕捉 → PRD → 设计 → 计划 → 编码 → 检查 → 交付，关键节点支持人工确认（HITL）
- **约束**：LLM 调用全局信号量 concurrency=1 并限流（约 2s 间隔）；所有文件操作受工作区边界校验；交互必须经 `InteractiveBackend` 抽象；领域层保持零外部依赖

## 架构设计

采用六边形架构：领域核心居中，适配器实现外部端口，配置驱动阶段与 Agent 行为。

| 层次 | 职责 | 主要依赖 |
|---|---|---|
| 领域层（Domain） | 项目、迭代、想法、记忆等聚合根与实体，不依赖任何外部设施 | `serde`、`anyhow` |
| 流水线编排层 | 7 阶段调度、Actor-Critic 循环、Stage Executor、重试与门控 | 领域层 + Agent 封装 + 工具 |
| Agent 层 | 对 `adk-rust` 的封装：迭代助手、研究助手、遗留分析器、外部编码 Agent（ACP） | `adk-rust`（`LoopAgent`、`LlmAgentBuilder`、`Tool`、`Session`） |
| 工具层 | 40+ 工具：文件、产物加载、知识、记忆、验证、规划、交付等 | 领域层、持久化、文件系统 |
| 基础设施层 | JSON 持久化、LLM 限流/超时、技能管理、导入器、集成 Hooks | `tokio`、`async-trait` |
| 适配层（CLI） | 命令解析与交互式终端，调用 `InteractiveBackend` | `clap`、`dialoguer` |
| 适配层（GUI） | Tauri 桌面：Rust 后端命令/事件 + React 前端 | Tauri、React、Ant Design |

关键依赖关系：`cowork-cli` / `cowork-gui/src-tauri` → `cowork-core`（领域+流水线）→ `adk-rust`（Agent 运行时）→ 外部 LLM API（OpenAI 兼容端点）；`cowork-core` 不依赖 CLI/GUI 具体实现，交互细节全部委托给 `InteractiveBackend`。

## 模块地图

| 模块 | 职责 | 主要路径 |
|---|---|---|
| 流水线编排 | 7 阶段执行、Stage Executor、会话/空间管理、知识持久化 | `crates/cowork-core/src/pipeline/`、`crates/cowork-core/src/pipeline/stages/`、`crates/cowork-core/src/pipeline/executor/` |
| 领域模型 | 项目、迭代、想法、记忆聚合与业务规则 | `crates/cowork-core/src/domain/` |
| Agent 工具系统 | 文件、产物、知识、记忆、验证、HITL、跳转等工具集合 | `crates/cowork-core/src/tools/` |
| Agent 封装 | 迭代助手、研究助手、遗留分析器、外部编码 Agent | `crates/cowork-core/src/agents/` |
| 配置定义 | Agent/阶段/Flow 的数据驱动定义、注册表与校验、内置默认配置 | `crates/cowork-core/src/config_definition/`、`crates/cowork-core/src/config_definition/default_configs/` |
| 持久化 | JSON 存储：项目、迭代、记忆、想法、阶段数据、Schema | `crates/cowork-core/src/persistence/` |
| 自主模式 | 预算、控制器、循环、守卫、研究、状态、自迭代记忆沉淀 | `crates/cowork-core/src/autonomy/` |
| 交互抽象 | CLI/GUI 统一交互端口、CLI 适配实现 | `crates/cowork-core/src/interaction/`、`crates/cowork-cli/src/` |
| LLM 基础设施 | 全局限流器、超时控制、统一模型调用出口 | `crates/cowork-core/src/llm/` |
| GUI 后端 | Tauri 命令、迭代/项目/记忆/自主/Runner 等命令与事件 | `crates/cowork-gui/src-tauri/src/commands/`、`crates/cowork-gui/src-tauri/src/` |
| GUI 前端 | 页面面板、状态 Store、Hooks、类型与样式 | `crates/cowork-gui/src/`（`components/`、`stores/`、`hooks/`、`types/`） |
| 支撑模块 | 技能管理、ACP 客户端、集成 Hooks、遗留导入器、指令模板、数据模型 | `crates/cowork-core/src/skills/`、`crates/cowork-core/src/acp/`、`crates/cowork-core/src/integration/`、`crates/cowork-core/src/importer/`、`crates/cowork-core/src/instructions/` |

## 核心流程

### 1. 七阶段开发流水线（Genesis 首次交付）

1. 用户通过 CLI 或 GUI 提交想法 → `PipelineExecutor` 启动对应阶段（`prd`/`design`/`plan`/`coding`/`check`/`delivery`）
2. 每个关键阶段经 `LoopAgent` 执行 Actor-Critic 循环：Actor 产生产物，Critic 审查产物（`IncludeContents::None`，通过工具从磁盘加载产物以节省 Token；Actor 使用 `Default` 接收 Critic 文字反馈）
3. Critic 通过则调用 `exit_loop`（设置 `EventActions.escalate=true`）；发现大问题则调用 `provide_feedback` 持久化反馈并触发 Stage 级别重试，未达上限则继续迭代
4. 阶段产物落盘至持久化存储，最终进入质量检查与交付报告，关键决策点等待人工确认

### 2. Evolution 迭代（增量演进）

1. 在已有项目上创建新迭代，指定继承模式：None / Full / Partial
2. 流水线复用前序产物的代码与制品进行增量开发，必要时加载 Artifacts 进行上下文重建
3. 完成后自动提取关键决策与模式至跨迭代记忆，形成记忆累积循环

### 3. 遗留项目导入（反向工程）

1. 用户导入已有代码库 → `importer/` 分析项目结构并检测技术栈
2. `runtime_analyzer` / `tech_stack` 提取运行与技术特征，`artifact_generator` 反向生成 PRD/设计等制品
3. 导入结果进入 `ProjectStore`，后续可按 Genesis/Evolution 方式参与流水线迭代

### 4. 自主模式（无人值守循环）

1. `autonomy/controller` + `cycle` 在预算 `budget` 与守卫 `guard` 约束内循环推进任务
2. 循环内根据 `state` 调用研究/规划/执行工具，异常时由 Guard 中断或回滚
3. 周期结果持久化至 `autonomy_store`，供 GUI 的自主面板与记忆系统回放

## 技术选型

- **语言**：Rust（edition 2024，稳定工具链）
- **异步运行时**：Tokio（full 特性）
- **Agent 编排**：`adk-rust`（`Agent`、`LlmAgentBuilder`、`LoopAgent`、`Tool`、`ToolContext`、`EventActions`、`IncludeContents`、`Session`）
- **错误处理**：`anyhow::Result`，禁止生产代码 `unwrap()`
- **序列化**：`serde`（派生宏）
- **异步 Trait**：`async-trait`
- **GUI 后端**：Tauri（commands + events，`src-tauri`）
- **GUI 前端**：React + TypeScript + Ant Design + Vite（组件化，Hooks 状态管理）
- **CLI**：`clap` + `dialoguer`（交互委托 `InteractiveBackend`）
- **持久化**：JSON 文件存储（Schema 集中定义）
- **外部集成**：OpenAI 兼容 LLM 端点、ACP 协议（外部编码 Agent）、集成 Hooks

## 系统边界

| 边界 | 说明 |
|---|---|
| 外部 LLM API | OpenAI 兼容端点为唯一大模型出口；全局限流（concurrency=1）与超时控制，禁止绕过 |
| 外部编码 Agent | 通过 ACP 协议集成 OpenCode / Gemini CLI / Claude CLI 等，编码阶段按 Runner 能力调用 |
| 文件系统 | 全部文件操作经 `validate_path()` 校验，禁止访问工作区外路径 |
| 命令执行 | 命令白名单与危险命令拦截（`rm -rf`、`sudo` 等），禁止绕过 |
| GUI 信任边界 | 前端经 Tauri commands/events 与后端通信，`path_utils` 统一做路径校验 |
| 密钥与配置 | API Key 仅从 `config.toml` 或环境变量加载，禁止硬编码；用户配置目录按平台区分 |

## 代码映射索引

| 概念 | 位置（路径） | 备注 |
|---|---|---|
| 7 阶段流水线入口 | `crates/cowork-core/src/pipeline/stage_executor.rs`、`crates/cowork-core/src/pipeline/mod.rs` | 阶段调度与重试门控 |
| 阶段实现 | `crates/cowork-core/src/pipeline/stages/prd.rs`、`crates/cowork-core/src/pipeline/stages/coding.rs` 等 | `idea`/`prd`/`design`/`plan`/`coding`/`check`/`delivery` |
| 阶段工作空间与会话 | `crates/cowork-core/src/pipeline/executor/workspace.rs`、`crates/cowork-core/src/pipeline/stage_session.rs` | 工作区隔离与会话跟踪 |
| 交互抽象 | `crates/cowork-core/src/interaction/mod.rs`、`crates/cowork-core/src/interaction/cli.rs` | 核心端口，禁止直调 `dialoguer` |
| Agent 工具集合 | `crates/cowork-core/src/tools/mod.rs`、`crates/cowork-core/src/tools/file_tools.rs` 等 | 文件、知识、记忆、验证、控制类工具 |
| Actor-Critic 控制工具 | `crates/cowork-core/src/tools/control_tools.rs`、`crates/cowork-core/src/tools/goto_stage_tool.rs` | `exit_loop`/`provide_feedback`/`goto_stage` |
| Agent 定义与注册 | `crates/cowork-core/src/config_definition/agent_definition.rs`、`crates/cowork-core/src/config_definition/registry.rs` | 数据驱动 Agent 配置 |
| 指令模板库 | `crates/cowork-core/src/instructions/mod.rs` | PRD、编码、检查等角色指令 |
| LLM 限流与超时 | `crates/cowork-core/src/llm/rate_limiter.rs`、`crates/cowork-core/src/llm/timeout.rs` | 全局信号量 + 超时控制 |
| 自主控制器 | `crates/cowork-core/src/autonomy/controller.rs`、`crates/cowork-core/src/autonomy/cycle.rs` | 自主循环与预算守卫 |
| CLI 命令入口 | `crates/cowork-cli/src/main.rs`、`crates/cowork-cli/src/commands/mod.rs` | init/iter/continue/status 等命令 |
| GUI 命令与事件 | `crates/cowork-gui/src-tauri/src/commands/mod.rs`、`crates/cowork-gui/src/constants/events.ts` | Tauri 命令与前端事件常量 |