# Aether Tablet

**English** | [简体中文](README.zh-CN.md)

> **Your Local-First AI Agent Workspace** — From conversations to task execution and deliverable artifacts.

Aether Tablet is a Windows desktop application where an AI agent plans and executes real tasks on your machine, then hands back the results — files included — inside the conversation that asked for them. Everything runs locally: your data lives in a SQLite database on your disk, and your model provider credentials are protected by Windows DPAPI.

<!-- SCREENSHOT: main application window (hero) -->
<!-- docs/screenshots/launch/hero-1920.png — pending capture from a real build -->

---

## Table of Contents

- [Why Local-First](#why-local-first)
- [Screenshots](#screenshots)
- [Features](#features)
- [Architecture](#architecture)
- [Install](#install)
- [Quick Start](#quick-start)
- [Codebase](#codebase)
- [System Requirements](#system-requirements)
- [Current Support Scope](#current-support-scope)
- [Known Limitations](#known-limitations)
- [Security & Privacy](#security--privacy)
- [Roadmap](#roadmap)
- [Contributing](#contributing)
- [License](#license)
- [Changelog](#changelog)
- [Third-Party Notices](#third-party-notices)

---

## Why Local-First

Most AI workspaces are web applications: your conversations, your files and your context live on someone else's server. Aether Tablet takes the opposite position.

| Concern | How Aether Tablet handles it |
| --- | --- |
| **Where is my data?** | In a local SQLite database under `%LOCALAPPDATA%\AetherOS\AetherTablet`. Nothing is synchronized to a cloud. |
| **Where is my API key?** | Encrypted at rest with **Windows DPAPI**, scoped to your Windows user account. It is never placed on a command line or in an environment variable visible to other processes. |
| **Who decides which model runs?** | You do. The provider, model identifier and endpoint are configuration you own. |
| **Can I audit what the agent did?** | Yes. Every task transition and execution step is appended to a durable event journal you can read back. |
| **What happens when I delete something?** | Deletion is a real, transactional operation. Files are queued and removed by a background cleanup worker, and the queue's state is durable across restarts. |

Aether Tablet is **not** an operating system, a cloud service, or a multi-tenant platform. It is a single-user desktop application that keeps your work on your machine.

---

## Screenshots

<!-- All screenshot slots below are placeholders. They will be filled from a real
     build once the release capture pass runs (see OPEN-SOURCE-P0-VISUAL-AUDIT).
     No prototype or mockup imagery is used here. -->

### Main Application UI

<!-- SCREENSHOT SLOT: docs/screenshots/launch/hero-1920.png -->

_Placeholder: main workspace, captured from a real build._

### AI Conversation

<!-- SCREENSHOT SLOT: docs/screenshots/launch/chat-1920.png -->

_Placeholder: a conversation with agent results and delivered artifacts._

### Agent Task Execution

<!-- SCREENSHOT SLOT: docs/screenshots/launch/execution-1920.png -->

_Placeholder: the execution timeline of a task, read back from the event journal._

### Task Management

<!-- SCREENSHOT SLOT: docs/screenshots/launch/tasks-1920.png -->

_Placeholder: the task list, including terminal tasks with their delete action._

### Artifact Management

<!-- SCREENSHOT SLOT: docs/screenshots/launch/artifacts-1920.png -->

_Placeholder: delivered files with their metadata and download action._

### Workflow Demo

<!-- GIF SLOT: docs/screenshots/launch/workflow.gif -->

_Placeholder: an animated recording of the full flow — prompt, execution, delivered file._

---

## Features

### Conversations

- Multi-turn conversations stored locally and restored on restart.
- Each assistant turn is backed by its own agent run, so a conversation is a sequence of real executions rather than one long prompt.
- Conversation deletion removes the messages, the runs, and the tasks that **only** that conversation owns, inside a single transaction.

### Agent Execution

- Tasks move through an explicit lifecycle: `queued` → `running` → `review` → `completed`, with `cancelled` and `failed` as terminal outcomes.
- Every transition is revision-checked, so a stale client action is rejected rather than silently overwriting newer state.
- Execution steps and their timings are appended to a durable event journal and can be read back at any time.

### Artifacts

- Files produced by an agent are written to a local artifact store and recorded with their digest and size.
- Downloads are verified against the recorded digest, so a corrupted payload is reported rather than served.
- When a task or conversation is deleted, its files are queued for a background cleanup worker instead of being removed inline — the database and the filesystem converge rather than being forced into one atomic step.

### Task & Conversation Management

- Terminal tasks can be deleted from the task list; active tasks are stopped with **cancel** rather than deleted.
- Conversations can be deleted from the conversation list.
- Deletion is idempotent: a repeated request replays its original result rather than acting twice.

### Model Providers

Aether Tablet ships with an LLM gateway that supports three provider shapes:

| Provider | Endpoint shape |
| --- | --- |
| **DeepSeek** | `https://api.deepseek.com` |
| **OpenAI** | `https://api.openai.com` |
| **Ollama** | A local loopback endpoint you run yourself |

Provider, model and endpoint are configured in **Settings**. The API key is stored through the desktop shell into DPAPI-protected storage.

> **No provider is configured by default.** Until you configure one, the Host uses its own deterministic executor and records that provenance honestly — it never presents simulated work as a real model call.

### Appearance

- Light, dark and system themes.
- English and Simplified Chinese, switchable at any time.
- Reduced-motion support that respects the OS setting.

---

## Architecture

Aether Tablet is three cooperating processes' worth of design in one desktop window: a React renderer, a Tauri desktop shell, and a Rust Host that owns your data.

```
┌──────────────────────────────────────────────────────────────┐
│  Renderer (React 19 + TypeScript)                            │
│  Loaded from a loopback static server on 127.0.0.1:4173      │
└───────────────────────────┬──────────────────────────────────┘
                            │ HTTP (same-origin, bearer token)
                            ▼
┌──────────────────────────────────────────────────────────────┐
│  Tauri desktop shell (Rust)                                  │
│  · serves the UI on loopback                                 │
│  · spawns and supervises the Host child process              │
│  · stores provider credentials via Windows DPAPI             │
└───────────────────────────┬──────────────────────────────────┘
                            │ child process + stdin EOF shutdown
                            ▼
┌──────────────────────────────────────────────────────────────┐
│  Aether Host (aether-host, Rust)                             │
│  · HTTP API on loopback, token-authenticated                 │
│  · single-writer SQLite (WAL, synchronous=FULL)              │
│  · runtime loop: scheduler, executor, cleanup worker         │
│  · LLM gateway (DeepSeek / OpenAI / Ollama)                  │
└───────────────────────────┬──────────────────────────────────┘
                            │
              ┌─────────────┴─────────────┐
              ▼                           ▼
     state.sqlite3                  artifacts/
     (tasks, runs, events,          (one file per
      conversations, artifacts,      delivered payload)
      cleanup queue)
```

### Design constraints worth knowing

- **The Core has no filesystem capability.** `aether-core` is a `core`-role crate with no file or network access; artifacts reach the disk through an `ArtifactStore` trait implemented in `aether-host`. An architecture checker (`npm run arch:check`) enforces this over the whole module graph.
- **One writer.** A single process owns the SQLite connection, guarded by a writer lock; the runtime loop is single-threaded.
- **Blocking work never runs on the loop thread.** Long filesystem removals happen on a dedicated worker so a slow disk cannot stall command handling or shutdown.
- **The event journal is append-only.** Deletion removes rows from the state tables but never rewrites history.

Deeper design material lives in [`docs/architecture/`](docs/architecture/), starting with [`adr.md`](docs/architecture/adr.md) and [`module-dependencies.md`](docs/architecture/module-dependencies.md).

---

## Install

> **This is a source-first release.** A packaged installer is produced by the build
> pipeline described in [INSTALL.md](INSTALL.md); it is not yet published as a
> downloadable binary on a release page. Build from source to run Aether Tablet today.

For full prerequisites, build steps and troubleshooting, see **[INSTALL.md](INSTALL.md)**.

### Short version

```powershell
git clone https://github.com/evangel2022/aether-tablet.git
cd aether-tablet
npm install
npm run desktop:build     # builds UI, Rust Host and the desktop shell
npm run desktop:start
```

---

## Quick Start

1. Launch Aether Tablet.
2. Open **Settings → Model provider**.
3. Choose a provider, enter the model identifier and endpoint, and save your API key.
4. Return to **Chat** and describe what you want.
5. Watch the task execute, then open the delivered result — files included — from the conversation.

If you skip step 3, the application still runs, but tasks are executed by the deterministic local executor rather than a model, and the recorded provenance says so.

---

## Codebase

```text
aether-tablet/
├── crates/                      Rust workspace (the Host + Core)
│   ├── aether-domain/           Shared domain types
│   ├── aether-protocol/         Wire protocol + JSON schema
│   ├── aether-platform-api/     Platform capability traits
│   ├── aether-platform-windows/ Windows implementations (DPAPI, paths)
│   ├── aether-core/             Runtime loop, persistence, task lifecycle
│   ├── aether-agent/            Agent execution contracts
│   ├── aether-host/             HTTP API, composition root, artifact store
│   └── aether-llm/              LLM gateway (DeepSeek / OpenAI / Ollama)
├── src/                         React renderer
├── src-tauri/                   Tauri desktop shell
├── src-tauri/permissions/       Generated Tauri permission manifests
├── tools/archcheck/             Architecture boundary checker
├── scripts/                     Build, capture and release helpers
├── docs/                        Architecture, protocol and design notes
└── tests/                       End-to-end suites
```

### Verification commands

```powershell
npm run lint          # ESLint
npm run typecheck     # tsc --noEmit
npm test              # Vitest, renderer
npm run arch:check    # Architecture boundary checker
cargo test --manifest-path crates/Cargo.toml --workspace   # Rust suite
```

---

## System Requirements

| Requirement | Version / Notes |
| --- | --- |
| **Operating system** | Windows 11 (x64). Windows 10 is not a supported target. |
| **WebView2** | Evergreen runtime. Preinstalled on Windows 11; the installer can bootstrap it if missing. |
| **Rust** | 1.100.0 (pinned by `rust-toolchain.toml`) for the Core workspace. |
| **Node.js** | 20 or newer, with npm. |
| **Build tools** | MSVC toolchain (Visual Studio Build Tools with the "Desktop development with C++" workload). |
| **Disk** | Several GB for the Rust build tree; the application data itself is small. |
| **An LLM provider** | Optional for the app to start, required for real model execution. |

---

## Current Support Scope

What is implemented and verified today:

- ✅ Windows 11 desktop application with a native window
- ✅ AI conversation with multi-turn history
- ✅ Agent task lifecycle with a durable event journal
- ✅ Task creation, execution, cancellation and deletion
- ✅ Conversation creation and deletion with cascade semantics
- ✅ File delivery, digest-verified download, and background cleanup after deletion
- ✅ Local SQLite persistence that survives restarts
- ✅ Provider configuration for DeepSeek, OpenAI and Ollama
- ✅ DPAPI-protected credential storage
- ✅ English and Simplified Chinese interface
- ✅ Light / dark / system themes

---

## Known Limitations

- **Windows 11 x64 only.** No macOS, Linux or ARM64 build.
- **Single user, single process.** There is no multi-user support, no clustering and no remote API.
- **No cloud sync.** Data lives on one machine; there is no multi-device story.
- **No auto-update.** A new version must be downloaded and installed manually.
- **No code signing yet.** Windows SmartScreen may warn on first launch.
- **Bring your own provider.** There is no bundled quota or free tier.
- **Model quality is the provider's.** Aether Tablet orchestrates execution; it does not change what the model can do.
- **No plugin ecosystem.** The provider and executor seams exist for extension, but no public plugin API is shipped.
- **No third-party security audit.** The security posture is documented, not externally certified.
- **Forgot-password is not available in this build.** Resetting a forgotten password requires an
  Authenticode-signed elevated helper, and no code-signing certificate is provisioned yet, so the
  entry point is hidden and replaced with a note. **Changing** the password from Settings works.
- **No retry button for failed tasks.** A failed run can be re-submitted by sending the message
  again; nothing re-runs it in place.
- **Some Agents-page content is illustrative.** The expert profiles and activity trails on the
  Agents page are example content. Real executions are read from the Core: see the "Needs
  attention" panel on that page, the Tasks page, or the original conversation.
- **The installer is built by you.** This repository does not ship prebuilt binaries; see
  [INSTALL.md](INSTALL.md) for the build and packaging steps.

---

## Security & Privacy

| Aspect | Behaviour |
| --- | --- |
| **Network listener** | The Host binds to loopback only. It is not reachable from other machines. |
| **Authentication** | A per-process bearer token, issued at bootstrap and compared in constant time. It dies with the process. |
| **Origin policy** | The API accepts one exact origin (`http://127.0.0.1:4173`) and refuses mutations that cannot prove same-origin Fetch Metadata. |
| **Credentials** | API keys are encrypted with Windows DPAPI under your user account. They are never written to a config file in plaintext and never passed on a command line. |
| **Outbound traffic** | Only to the LLM provider endpoint you configure — nothing else. |
| **Telemetry** | None. Aether Tablet does not phone home. |
| **Deleted data** | Removal is transactional in the database; files are queued to a cleanup worker and removed after commit. |

If you find a security issue, please read [SECURITY.md](SECURITY.md).

---

## Roadmap

Planned, **not yet implemented** — listed here so it is not mistaken for shipped functionality:

- Packaged, signed installers with automatic updates
- Additional platforms under evaluation
- Richer agent tool surface
- Export and import of conversations and artifacts
- Public extension API for custom executors and providers

Nothing in this list is a commitment or a schedule.

---

## Contributing

Contributions are welcome once the repository's contribution guide is published. Until then, please open an issue to discuss substantial changes before writing code.

The codebase is verified by an architecture boundary checker and a large test suite; a change that crosses a module boundary will be rejected by `npm run arch:check` before review.

---

## License

[Apache License 2.0](LICENSE) — the full license text ships with this repository.

---

## Acknowledgements

Aether Tablet is built on the work of many open-source projects, including Rust, Tauri, React and the wider Rust and npm ecosystems. Their respective licenses are acknowledged in their own distributions.

---

## Changelog

Release history, including every known limitation of this version, is in [CHANGELOG.md](CHANGELOG.md).

---

## Third-Party Notices

The font, dependency and toolchain licences this build relies on are recorded in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

Building from source is documented in [BUILDING.md](BUILDING.md).

