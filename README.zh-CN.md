# Aether Tablet

[English](README.md) | **简体中文**

> **让 AI 不只是聊天，而是真正完成任务。**
> 一个面向 Windows 的本地优先 AI Agent 桌面工作空间 —— 从对话到任务执行，再到可交付的成果文件。

Aether Tablet 是一款 Windows 桌面应用。AI Agent 会在你的机器上规划并真实执行任务，然后把结果——包括生成的文件——直接交付回发起它的那次对话。一切都在本地运行：数据存储在你磁盘上的 SQLite 数据库中，模型 Provider 的凭据由 Windows DPAPI 保护。

<!-- 截图：主界面（Hero） -->
<!-- docs/screenshots/launch/hero-1920.png — 待从真实构建中截取 -->

---

## 目录

- [为什么选择本地优先](#为什么选择本地优先)
- [截图](#截图)
- [功能](#功能)
- [系统架构](#系统架构)
- [安装](#安装)
- [快速开始](#快速开始)
- [代码结构](#代码结构)
- [环境要求](#环境要求)
- [当前支持范围](#当前支持范围)
- [已知限制](#已知限制)
- [安全与隐私](#安全与隐私)
- [路线图](#路线图)
- [如何参与贡献](#如何参与贡献)
- [许可证](#许可证)
- [变更日志](#变更日志)
- [第三方声明](#第三方声明)

---

## 为什么选择本地优先

市面上大多数 AI 工作空间是 Web 应用：你的对话、文件和上下文都存放在别人的服务器上。Aether Tablet 选择了相反的立场。

| 关注点 | Aether Tablet 的做法 |
| --- | --- |
| **我的数据在哪？** | 在 `%LOCALAPPDATA%\AetherOS\AetherTablet` 下的本地 SQLite 数据库中。不会同步到任何云端。 |
| **我的 API Key 在哪？** | 使用 **Windows DPAPI** 加密存储，作用域限定在你的 Windows 用户账户。它不会出现在命令行上，也不会写成其他进程可见的环境变量。 |
| **谁决定用哪个模型？** | 由你决定。Provider、模型标识和端点都是你自己持有和配置的。 |
| **我能审计 Agent 做了什么吗？** | 可以。每一次任务状态流转和执行步骤都会追加写入持久化事件日志，随时可读回。 |
| **我删除东西时真正发生了吗？** | 删除是真实的事务性操作。文件被加入清理队列，由后台清理 Worker 移除，队列状态跨重启持久有效。 |

Aether Tablet **不是**操作系统，**不是**云服务，也**不是**多租户平台。它是单用户桌面应用，把你的工作留在你的机器上。

---

## 截图

<!-- 以下全部为占位位置。它们将在发布拍摄环节用真实构建补全
     （见 OPEN-SOURCE-P0-VISUAL-AUDIT）。此处不使用任何原型或设计稿图片。 -->

### 主界面

<!-- 截图位置：docs/screenshots/launch/hero-1920.png -->

_占位：真实构建的主工作区。_

### AI 对话

<!-- 截图位置：docs/screenshots/launch/chat-1920.png -->

_占位：包含 Agent 结果与交付文件的对话。_

### Agent 任务执行

<!-- 截图位置：docs/screenshots/launch/execution-1920.png -->

_占位：从事件日志读回的任务执行时间线。_

### 任务管理

<!-- 截图位置：docs/screenshots/launch/tasks-1920.png -->

_占位：任务列表，包含终态任务及其删除操作。_

### 成果（Artifact）管理

<!-- 截图位置：docs/screenshots/launch/artifacts-1920.png -->

_占位：已交付文件及其元数据和下载操作。_

### 流程演示

<!-- GIF 位置：docs/screenshots/launch/workflow.gif -->

_占位：完整流程的动态录制 —— 发起请求、执行、交付文件。_

---

## 功能

### 对话

- 多轮对话在本地存储，重启后完整恢复。
- 每一轮助手回复都由独立的 Agent Run 支撑，因此一段对话是一串真实执行，而不是一次超长提示。
- 删除会话会在单个事务中移除其消息、运行记录，以及**仅由该会话拥有**的任务。

### Agent 执行

- 任务沿显式生命周期流转：`queued` → `running` → `review` → `completed`，`cancelled` 与 `failed` 为终态。
- 每次状态流转都做版本校验，过期的客户端操作会被拒绝，而不是静默覆盖更新的状态。
- 执行步骤及其耗时会追加写入持久化事件日志，随时可读回。

### 成果（Artifact）

- Agent 产出的文件写入本地 Artifact 存储，并记录摘要与大小。
- 下载时会与记录的摘要校验，损坏的载荷会被报告而不是照常下发。
- 删除任务或会话时，其文件进入清理队列，由后台清理 Worker 处理 —— 数据库与文件系统最终一致，而不是强行塞进一个原子操作。

### 任务与会话管理

- 终态任务可以在任务列表中删除；仍在执行中的任务应使用**取消**而不是删除。
- 会话可以在会话列表中删除。
- 删除是幂等的：重复请求会重放首次结果，而不是执行两次。

### 模型 Provider

Aether Tablet 内置 LLM 网关，支持三种 Provider 形态：

| Provider | 端点形态 |
| --- | --- |
| **DeepSeek** | `https://api.deepseek.com` |
| **OpenAI** | `https://api.openai.com` |
| **Ollama** | 由你自己运行的本地回环端点 |

Provider、模型和端点在**设置**中配置。API Key 由桌面壳经 DPAPI 保护存储。

> **默认不配置任何 Provider。** 在你完成配置之前，Host 使用自带的确定性执行器，并如实记录其来源 —— 它不会把模拟执行伪装成真实模型调用。

### 外观

- 浅色、深色、跟随系统三种主题。
- 中文与英文界面，可随时切换。
- 减少动效支持，并遵循系统设置。

---

## 系统架构

Aether Tablet 在一个桌面窗口背后，由三部分协作：React 渲染层、Tauri 桌面壳，以及持有你数据的 Rust Host。

```
┌──────────────────────────────────────────────────────────────┐
│  渲染层（React 19 + TypeScript）                              │
│  由 127.0.0.1:4173 上的回环静态服务器提供                      │
└───────────────────────────┬──────────────────────────────────┘
                            │ HTTP（同源、Bearer 令牌）
                            ▼
┌──────────────────────────────────────────────────────────────┐
│  Tauri 桌面壳（Rust）                                         │
│  · 在回环地址上提供 UI                                         │
│  · 启动并监督 Host 子进程                                      │
│  · 通过 Windows DPAPI 存储 Provider 凭据                       │
└───────────────────────────┬──────────────────────────────────┘
                            │ 子进程 + stdin EOF 关闭信号
                            ▼
┌──────────────────────────────────────────────────────────────┐
│  Aether Host（aether-host，Rust）                             │
│  · 回环地址上的 HTTP API，令牌认证                              │
│  · 单写者 SQLite（WAL，synchronous=FULL）                      │
│  · 运行时循环：调度器、执行器、清理 Worker                       │
│  · LLM 网关（DeepSeek / OpenAI / Ollama）                     │
└───────────────────────────┬──────────────────────────────────┘
                            │
              ┌─────────────┴─────────────┐
              ▼                           ▼
     state.sqlite3                  artifacts/
     （任务、运行、事件、             （每个交付载荷一个
       会话、成果、清理队列）           文件）
```

### 值得了解的设计约束

- **Core 没有任何文件系统能力。** `aether-core` 是 `core` 角色 crate，不具备文件与网络访问；Artifact 通过 `aether-host` 实现的 `ArtifactStore` trait 落盘。架构检查器（`npm run arch:check`）会在整个模块图上强制这一点。
- **单一写者。** 单个进程持有 SQLite 连接，由写者锁保护；运行时循环是单线程的。
- **阻塞工作永不运行在循环线程上。** 耗时的文件删除在专用 Worker 上执行，慢磁盘无法拖住命令处理或关闭流程。
- **事件日志只追加。** 删除会从状态表中移除行，但绝不改写历史。

更深入的设计材料见 [`docs/architecture/`](docs/architecture/)，可从 [`adr.md`](docs/architecture/adr.md) 与 [`module-dependencies.md`](docs/architecture/module-dependencies.md) 开始。

---

## 安装

> **本次是源码优先发布。** 安装包由 [INSTALL.md](INSTALL.md) 描述的构建流程产出，
> 目前尚未在 Release 页面提供可直接下载的二进制。今天请从源码构建以运行 Aether Tablet。

完整前置条件、构建步骤与故障排查见 **[INSTALL.md](INSTALL.md)**。

### 简要步骤

```powershell
git clone https://github.com/evangel2022/aether-tablet.git
cd aether-tablet
npm install
npm run desktop:build     # 构建 UI、Rust Host 与桌面壳
npm run desktop:start
```

---

## 快速开始

1. 启动 Aether Tablet。
2. 打开 **设置 → 模型 Provider**。
3. 选择 Provider，填写模型标识与端点，保存 API Key。
4. 回到**对话**，描述你想要的结果。
5. 观察任务执行，然后从对话中打开交付结果——包括文件。

如果你跳过第 3 步，应用依然可以运行，但任务会由本地确定性执行器完成而不是模型，且记录的来源信息会如实说明这一点。

---

## 代码结构

```text
aether-tablet/
├── crates/                      Rust workspace（Host + Core）
│   ├── aether-domain/           共享领域类型
│   ├── aether-protocol/         线协议 + JSON schema
│   ├── aether-platform-api/     平台能力 trait
│   ├── aether-platform-windows/ Windows 实现（DPAPI、路径）
│   ├── aether-core/             运行时循环、持久化、任务生命周期
│   ├── aether-agent/            Agent 执行契约
│   ├── aether-host/             HTTP API、组装根、Artifact 存储
│   └── aether-llm/              LLM 网关（DeepSeek / OpenAI / Ollama）
├── src/                         React 渲染层
├── src-tauri/                   Tauri 桌面壳
├── src-tauri/permissions/       生成的 Tauri 权限清单
├── tools/archcheck/             架构边界检查器
├── scripts/                     构建、截图与发布辅助脚本
├── docs/                        架构、协议与设计笔记
└── tests/                       端到端测试套件
```

### 验证命令

```powershell
npm run lint          # ESLint
npm run typecheck     # tsc --noEmit
npm test              # Vitest，渲染层
npm run arch:check    # 架构边界检查器
cargo test --manifest-path crates/Cargo.toml --workspace   # Rust 测试套件
```

---

## 环境要求

| 要求 | 版本 / 说明 |
| --- | --- |
| **操作系统** | Windows 11 (x64)。Windows 10 不是支持目标。 |
| **WebView2** | 常青版运行时。Windows 11 已预装；缺失时安装程序可引导安装。 |
| **Rust** | 1.100.0（由 `rust-toolchain.toml` 固定），用于 Core workspace。 |
| **Node.js** | 20 或更新版本，附带 npm。 |
| **构建工具** | MSVC 工具链（Visual Studio Build Tools，勾选"使用 C++ 的桌面开发"工作负载）。 |
| **磁盘** | Rust 构建树需要数 GB；应用数据本身很小。 |
| **LLM Provider** | 应用启动非必需；真实模型执行必需。 |

---

## 当前支持范围

今天已经实现并验证的内容：

- ✅ Windows 11 桌面应用，原生窗口
- ✅ 多轮 AI 对话与历史记录
- ✅ Agent 任务生命周期与持久化事件日志
- ✅ 任务创建、执行、取消与删除
- ✅ 会话创建与删除（含级联语义）
- ✅ 文件交付、摘要校验下载、删除后后台清理
- ✅ 本地 SQLite 持久化，重启后恢复
- ✅ DeepSeek、OpenAI、Ollama 的 Provider 配置
- ✅ DPAPI 保护的凭据存储
- ✅ 中文与英文界面
- ✅ 浅色 / 深色 / 跟随系统主题

---

## 已知限制

- **仅支持 Windows 11 x64。** 没有 macOS、Linux 或 ARM64 构建。
- **单用户、单进程。** 不支持多用户、不支持集群、不提供远程 API。
- **无云同步。** 数据只在一台机器上，不提供多设备方案。
- **无自动更新。** 新版本需要手动下载并安装。
- **暂未做代码签名。** 首次启动时 Windows SmartScreen 可能给出提示。
- **需要自备 Provider。** 不内置任何额度或免费档位。
- **模型质量由 Provider 决定。** Aether Tablet 负责编排执行，不改变模型本身的能力。
- **暂无插件生态。** Provider 与执行器扩展点已经存在，但尚未发布公开插件 API。
- **未做第三方安全审计。** 安全态势有文档说明，但没有外部认证。
- **本版本不提供「忘记密码」。** 重置忘记的密码需要有 Authenticode 签名的提权 helper，
  当前尚未配置代码签名证书，因此该入口被隐藏并替换为说明文字。**修改**密码可在设置中完成。
- **失败任务没有重试按钮。** 失败的运行需要重新发送消息；没有原地重新执行的功能。
- **Agents 页面部分内容为示例。** 该页的专家档案与活动轨迹是示例内容。真实执行记录来自 Core：
  请看该页的「需要关注的执行」面板、任务页，或原始对话。
- **安装包需要自行构建。** 本仓库不提供预编译二进制；构建与打包步骤见 [INSTALL.md](INSTALL.md)。

---

## 安全与隐私

| 方面 | 行为 |
| --- | --- |
| **网络监听** | Host 只绑定回环地址，其他机器无法访问。 |
| **认证** | 每进程一次性 Bearer 令牌，bootstrap 时签发，恒定时间比较，随进程结束失效。 |
| **来源策略** | API 只接受唯一精确来源（`http://127.0.0.1:4173`），无法证明同源的变更请求会被拒绝。 |
| **凭据** | API Key 使用 Windows DPAPI 在你的用户账户下加密。不写入明文配置文件，不通过命令行传递。 |
| **出站流量** | 仅发往你配置的 LLM Provider 端点，别无其他。 |
| **遥测** | 无。Aether Tablet 不回传任何数据。 |
| **删除数据** | 数据库内为事务性移除；文件进入清理队列，在事务提交后由 Worker 实际删除。 |

如发现安全问题，请阅读 [SECURITY.md](SECURITY.md)。

---

## 路线图

以下为**规划中、尚未实现**的内容 —— 列出以免与已发布功能混淆：

- 已签名安装包与自动更新
- 评估中的其他平台
- 更丰富的 Agent 工具面
- 会话与成果的导出 / 导入
- 面向自定义执行器与 Provider 的公开扩展 API

本列表不构成任何承诺或时间表。

---

## 如何参与贡献

仓库的贡献指南发布后，欢迎参与贡献。在此之前，较大的改动请先开 Issue 讨论。

代码库由架构边界检查器和大量测试保障；任何跨越模块边界的改动都会在评审前被 `npm run arch:check` 拒绝。

---

## 许可证

[Apache License 2.0](LICENSE) —— 完整许可证文本随本仓库分发。

---

## 致谢

Aether Tablet 建立在众多开源项目的成果之上，包括 Rust、Tauri、React 以及更广泛的 Rust 与 npm 生态。各项目的许可证在其自身分发包中予以说明。

---

## 变更日志

发布历史（含本版本全部已知限制）见 [CHANGELOG.md](CHANGELOG.md)。

---

## 第三方声明

本构建所依赖的字体、依赖库与工具链许可证记录在 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。

从源码构建的说明见 [BUILDING.md](BUILDING.md)。

