<div align="center">

# Aether Tablet

### 属于你的本地 AI 工作空间。

**一个 Windows 桌面应用：AI Agent 在你的机器上规划并真实执行任务，然后把结果——包括生成的文件——直接交付回发起它的那次对话。**

[![Version](https://img.shields.io/badge/version-0.1.0-4f6bff?style=flat-square&labelColor=0b1020)](CHANGELOG.md)
[![Platform](https://img.shields.io/badge/platform-Windows%2011%20x64-4f6bff?style=flat-square&labelColor=0b1020)](#系统要求)
[![License](https://img.shields.io/badge/license-Apache--2.0-4f6bff?style=flat-square&labelColor=0b1020)](LICENSE)
[![Release](https://img.shields.io/badge/release-source--only-4f6bff?style=flat-square&labelColor=0b1020)](#快速开始)

[English](README.md) · [简体中文](README.zh-CN.md)

</div>

---

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/01-home-1920.png" alt="Aether Tablet 首页" width="100%">
</p>

<p align="center">
  <em>一个窗口装下全部：最近的任务、正在推进的智能体，还有一个帮你开启下一件事的输入框。</em>
</p>

---

## 目录

- [产品实际界面](#产品实际界面)
- [核心能力](#核心能力)
- [Agent 工作流](#agent-工作流)
- [架构与技术](#架构与技术)
- [快速开始](#快速开始)
- [安全与隐私](#安全与隐私)
- [已知限制](#已知限制)
- [许可证与致谢](#许可证与致谢)

---

## 产品实际界面

以下截图全部来自真实的 0.1.0 构建，运行在 DeepSeek 上。没有 mockup，没有设计稿，没有伪造的界面。

### AI 对话与文件交付

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/02-chat-delivery-1920.png" alt="带文件交付的对话界面" width="100%">
</p>

请求发进去，真实模型响应回来，Agent 生成的文件——`product-positioning.md`——**回到同一条对话**
里，带着大小、类型和打开 / 下载操作。对话本身就是交付界面，不需要去别的地方找任务结果。

### 任务管理

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/03-tasks-1920.png" alt="由真实执行支撑的任务列表" width="100%">
</p>

每个请求都会成为一个任务，并由它自己的 Agent 运行支撑。这里的状态读自 Core——没有任何模拟，
筛选栏的计数（已完成、已取消、已失败）都是真实的。

### Agent 产出的文件

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/04-files-1920.png" alt="真实对话产生的文件" width="100%">
</p>

所有 Agent 产出的文件，按发起它的对话分组。每条都是磁盘上的真实文件，记录了摘要和大小，可以
在这里直接下载，也可以回到对话里下载。

### 智能体

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/05-agents-1920.png" alt="智能体界面" width="100%">
</p>

智能体界面，以及需要人工判定的运行会在这里浮出。

---

## 核心能力

<table>
<tr><td width="33%" valign="top">

### AI 对话

多轮对话保存在本地，重启后恢复。每一轮助手回复都是一次真实执行，而不是一段超长 prompt。

</td><td width="33%" valign="top">

### Agent 执行

任务沿明确的生命周期流转，并有持久化的事件日志。每次状态转换都做 revision 校验，过期的操作会被
拒绝，而不是静默覆盖更新的状态。

</td><td width="33%" valign="top">

### 成果交付

Agent 生成的文件带着摘要和大小存入 artifact store，并交付回发起请求的那条对话。下载时会按记录的
摘要校验。

</td></tr>
<tr><td width="33%" valign="top">

### 本地优先架构

Rust Host 在仅绑定 loopback 的、带令牌鉴权的 HTTP API 后面管理你的数据。除了你配置的模型
Provider，不会向任何地方发送内容。

</td><td width="33%" valign="top">

### Provider 配置

支持 DeepSeek、OpenAI 与 Ollama 三种 endpoint 形态。在设置里选择 Provider、模型与 endpoint；
密钥进入 Windows DPAPI 存储，不写入文件、不出现在命令行。

</td><td width="33%" valign="top">

### Windows 桌面体验

浅色、深色与跟随系统三套主题。英文与简体中文。减少动效设置会尊重操作系统偏好。

</td></tr>
</table>

---

## Agent 工作流

<p align="center">
  <img src="docs/assets/oss-launch/aether-agent-workflow.gif" alt="一次真实会话：空对话、输入请求、答案就地出现" width="80%">
</p>

一次真实会话的完整过程：空对话、请求被输入、答案就地出现。这段录制是单次运行的连续帧，没有任何
合成。

0.1.0 实际实现的完整链路：

```text
你的消息
   └─> 创建 Task
         └─> 创建 AgentRun 并绑定到这条消息
               └─> 通过你配置的 Provider 发起模型调用
                     └─> 结果（及产生的文件）写入 artifact store
                           └─> 交付回原始对话
```

---

## 架构与技术

Aether Tablet 在一个桌面窗口里，用三个协作的进程实现整套设计：React 渲染层、Tauri 桌面外壳，
以及拥有你数据的 Rust Host。

```text
┌──────────────────────────────────────────────────────────────┐
│  渲染层 (React 19 + TypeScript)                              │
│  由 127.0.0.1:4173 上的 loopback 静态服务加载               │
└───────────────────────────┬──────────────────────────────────┘
                            │ HTTP（同源，bearer token）
                            ▼
┌──────────────────────────────────────────────────────────────┐
│  Tauri 桌面外壳 (Rust)                                       │
│  · 在 loopback 上提供 UI                                     │
│  · 启动并监管 Host 子进程                                    │
│  · 通过 Windows DPAPI 存储 Provider 凭据                     │
└───────────────────────────┬──────────────────────────────────┘
                            │ 子进程 + stdin EOF 关闭
                            ▼
┌──────────────────────────────────────────────────────────────┐
│  Aether Host (aether-host, Rust)                             │
│  · loopback 上的 HTTP API，令牌鉴权                          │
│  · 单写者 SQLite (WAL, synchronous=FULL)                     │
│  · 运行时循环：调度器、执行器、清理 worker                   │
│  · LLM 网关 (DeepSeek / OpenAI / Ollama)                     │
└───────────────────────────┬──────────────────────────────────┘
                            │
              ┌─────────────┴─────────────┐
              ▼                           ▼
     state.sqlite3                  artifacts/
     (任务、运行、事件、             (每个交付载荷
      对话、产物、清理队列)           一个文件)
```

### 值得了解的设计约束

- **Core 没有文件系统能力。** `aether-core` 是 `core` 角色的 crate，不访问文件与网络；产物通过
  `aether-host` 中实现的 `ArtifactStore` trait 落盘。架构检查器（`npm run arch:check`）在整个
  模块图上强制这条约束。
- **单写者。** 一个进程独占 SQLite 连接，由 writer lock 保护；运行时循环是单线程的。
- **阻塞工作绝不在循环线程上执行。** 长时间的文件删除发生在专用 worker 上，慢磁盘不会卡住命令
  处理或关闭流程。
- **事件日志只追加。** 删除会移除状态表中的行，但从不重写历史。

更深的设计材料在 [`docs/architecture/`](docs/architecture/)，可从
[`adr.md`](docs/architecture/adr.md) 和
[`module-dependencies.md`](docs/architecture/module-dependencies.md) 开始阅读。

### 代码结构

```text
aether-tablet/
├── crates/                      Rust workspace（Host + Core）
│   ├── aether-domain/           共享领域类型
│   ├── aether-protocol/         线协议 + JSON schema
│   ├── aether-platform-api/     平台能力 trait
│   ├── aether-platform-windows/ Windows 实现（DPAPI、路径）
│   ├── aether-core/             运行时循环、持久化、任务生命周期
│   ├── aether-agent/            Agent 执行契约
│   ├── aether-host/             HTTP API、组合根、artifact store
│   └── aether-llm/              LLM 网关（DeepSeek / OpenAI / Ollama）
├── src/                         React 渲染层
├── src-tauri/                   Tauri 桌面外壳
├── src-tauri/permissions/       生成的 Tauri 权限清单
├── tools/archcheck/             架构边界检查器
├── scripts/                     构建、截图与发布辅助脚本
├── docs/                        架构、协议与设计说明
└── tests/                       端到端测试套件
```

---

## 快速开始

> **本次为源码优先发布。** 0.1.0 不附带预编译安装包。请按下面的步骤自行构建；完整前置条件与故障
> 排查见 [BUILDING.md](BUILDING.md)。

### 系统要求

| 要求 | 版本 / 说明 |
| --- | --- |
| **操作系统** | Windows 11 (x64)。Windows 10 不是受支持目标。 |
| **WebView2** | Evergreen 运行时。Windows 11 已预装；缺失时安装程序可代为引导。 |
| **Rust** | 1.100.0，由 `rust-toolchain.toml` 锁定。 |
| **Node.js** | 20 或更新，带 npm。 |
| **构建工具** | MSVC 工具链（Visual Studio Build Tools，"使用 C++ 的桌面开发"工作负载）。 |
| **LLM Provider** | 应用启动非必需，真实模型执行必需。 |

### 构建

```powershell
git clone https://github.com/evangel2022/aether-tablet.git
cd aether-tablet
npm ci
npm run desktop:build     # 构建 UI、Rust Host 与桌面外壳
```

生成安装包：

```powershell
npx tauri bundle --bundles nsis
```

安装包输出到 `src-tauri/target/release/bundle/nsis/`。

> **请使用 `npm run p04b:build` 或 `npm run desktop:build`，不要单独运行 `npm run build`。**
> 生产构建必须在编译期选定 Core 后端，`vite.config.ts` 在未选定时会拒绝构建。
> `desktop:build` 已经替你配置好了。

### 运行

```powershell
npm run desktop:start
```

### 首次启动

1. Aether Tablet 打开后请你**创建本地用户**——显示名称、头像颜色和密码。密码由你输入，使用
   Argon2id 哈希，绝不存明文。
2. 打开 **设置 → 模型 Provider**，选择 DeepSeek / OpenAI / Ollama，设置模型与 endpoint，并输入
   API Key。
3. 回到**对话**，描述你想要的结果。涉及文件的请求会带着文件回到那条对话，可直接下载。

若跳过第 2 步，应用仍可运行，但任务由确定性的本地执行器完成而非模型，并且记录的来源会如实
说明这一点。

### 验证命令

```powershell
npm run lint          # ESLint
npm run typecheck     # tsc --noEmit
npm test              # Vitest，渲染层
npm run arch:check    # 架构边界检查器
cargo test --manifest-path crates/Cargo.toml --workspace   # Rust 测试套件
```

---

## 安全与隐私

| 方面 | 行为 |
| --- | --- |
| **网络监听** | Host 仅绑定 loopback，其他机器无法访问。 |
| **鉴权** | 每进程一枚 bearer token，启动时签发，恒定时间比较，随进程消亡。 |
| **本地身份** | 账号是本地的。密码使用 Argon2id（m=64 MiB, t=3, p=4）哈希，Host 在每次请求时校验。 |
| **来源策略** | API 只接受一个确切的来源（`http://127.0.0.1:4173`），拒绝无法证明同源 Fetch Metadata 的写操作。 |
| **凭据** | API Key 在你的用户账户下由 Windows DPAPI 加密。从不以明文写入配置文件，也从不放在命令行上。 |
| **出站流量** | 仅发往你配置的 LLM Provider endpoint，没有其他。 |
| **遥测** | 无。Aether Tablet 不会回传任何数据。 |
| **删除数据** | 数据库中的删除是事务性的；文件进入清理队列，在提交后移除。 |

安全态势有文档说明，但未经外部认证。Aether Tablet 尚未经过第三方安全审计。

---

## 已知限制

如实披露，以免被误认为疏漏：

1. **安装包未做代码签名。** 首次启动时 Windows SmartScreen 可能给出提示。0.1.0 未配置
   Authenticode 证书。
2. **Release 构建中「忘记密码」不可用。** 提权 helper 必须携带有效的 Authenticode 签名，无证书时
   该入口被隐藏并替换为说明文字。在设置中**修改**密码可以正常工作。
3. **失败任务没有重试按钮。** 重新发送消息即可重新提交；没有原地重新执行的功能。
4. **Agents 页面部分内容为示例。** 该页的专家档案与活动轨迹是示例内容。真实的运行读自 Core，
   显示在该页的「需要关注的执行」面板、任务页，或原始对话中。
5. **仅支持 Windows 11 x64。** 没有 macOS、Linux 或 ARM64 构建。
6. **无自动更新。** 新版本需要手动下载并安装。
7. **未做第三方安全审计。** 安全态势有文档说明，但没有外部认证。
8. **本次发布仅含源码。** 发布页不附带预编译安装包或二进制文件。

### 其他范围说明

- **单用户、单进程。** 不支持多用户、不支持集群、不提供远程 API。
- **无云同步。** 数据只在一台机器上。
- **需要自备 Provider。** 不内置任何额度或免费档位。
- **模型质量取决于 Provider。** Aether Tablet 负责编排执行，不改变模型本身的能力。
- **暂无插件生态。** Provider 与执行器扩展点已经存在，但尚未发布公开插件 API。

---

## 许可证与致谢

Aether Tablet 以 **Apache License 2.0** 授权，详见 [LICENSE](LICENSE)。
Copyright © 2026 Lei Meng。

构建依赖 116 个 Rust crate 与 344 个 npm 包，全部为宽松许可。没有链接任何 GPL、LGPL 或 AGPL
组件。内置的 Inter 字体使用 SIL Open Font License 1.1。完整署名见
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。

### 发布历史

0.1.0 的功能清单与已知限制见 [CHANGELOG.md](CHANGELOG.md)。

---

<div align="center">

**[English](README.md)** · **[简体中文](README.zh-CN.md)**

</div>
