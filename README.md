<div align="center">

# Aether Tablet

### Your Local AI Workspace.

**A Windows desktop where an AI agent plans and executes real tasks on your machine — then hands the results, files included, back into the conversation that asked for them.**

[![Version](https://img.shields.io/badge/version-0.1.0-4f6bff?style=flat-square&labelColor=0b1020)](CHANGELOG.md)
[![Platform](https://img.shields.io/badge/platform-Windows%2011%20x64-4f6bff?style=flat-square&labelColor=0b1020)](#system-requirements)
[![License](https://img.shields.io/badge/license-Apache--2.0-4f6bff?style=flat-square&labelColor=0b1020)](LICENSE)
[![Release](https://img.shields.io/badge/release-source--only-4f6bff?style=flat-square&labelColor=0b1020)](#getting-started)

[English](README.md) · [简体中文](README.zh-CN.md)

</div>

---

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/01-home-1920.png" alt="Aether Tablet home screen" width="100%">
</p>

<p align="center">
  <em>One window for everything: recent tasks, the agents working on them, and a prompt box that starts the next one.</em>
</p>

---

## Table of Contents

- [See Aether Tablet in Action](#see-aether-tablet-in-action)
- [Core Capabilities](#core-capabilities)
- [Agent Workflow](#agent-workflow)
- [Architecture & Technology](#architecture--technology)
- [Getting Started](#getting-started)
- [Security & Privacy](#security--privacy)
- [Known Limitations](#known-limitations)
- [License & Credits](#license--credits)

---

## See Aether Tablet in Action

Every capture below comes from a real 0.1.0 build running against DeepSeek. No mockups, no
prototype imagery, no fabricated interface.

### AI Conversation with File Delivery

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/02-chat-delivery-1920.png" alt="A conversation with a delivered Markdown file" width="100%">
</p>

A request goes in; a real model call comes back, and the file the agent produced —
`product-positioning.md` — arrives **in the same conversation** with its size, type, and open /
download actions. The conversation is the delivery surface, not a task list somewhere else.

### Task Management

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/03-tasks-1920.png" alt="Task list backed by real executions" width="100%">
</p>

Each request becomes a task backed by its own agent run. Completion state here is read from the
Core — nothing is simulated, and the filter counts (`completed`, `cancelled`, `failed`) are real.

### Files Produced by Agents

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/04-files-1920.png" alt="Files produced by real conversations" width="100%">
</p>

Everything an agent produced, grouped by the conversation that asked for it. Each entry is a real
file on disk, recorded with its digest and size, downloadable directly from here or from the
conversation.

### Agents

<p align="center">
  <img src="docs/assets/oss-launch/screenshots-v2/05-agents-1920.png" alt="Agent view" width="100%">
</p>

The agent surface, and where runs that need a human decision are surfaced.

---

## Core Capabilities

<table>
<tr><td width="33%" valign="top">

### AI Conversation

Multi-turn conversations stored locally and restored on restart. Each assistant turn is a real
execution, not one long prompt.

</td><td width="33%" valign="top">

### Agent Execution

Tasks move through an explicit lifecycle with a durable event journal. Every transition is
revision-checked, so a stale action is rejected rather than silently overwriting newer state.

</td><td width="33%" valign="top">

### Artifact Delivery

Files produced by an agent are stored with their digest and size, and delivered back into the
conversation that requested them. Downloads are verified against the recorded digest.

</td></tr>
<tr><td width="33%" valign="top">

### Local-first Architecture

A Rust Host owns your data behind a loopback-only, token-authenticated HTTP API. Nothing is sent
anywhere except to the model provider you configure.

</td><td width="33%" valign="top">

### Provider Configuration

DeepSeek, OpenAI and Ollama endpoint shapes. Choose provider, model and endpoint in Settings; the
key goes into Windows DPAPI storage, never into a file or a command line.

</td><td width="33%" valign="top">

### Windows Desktop Experience

Light, dark and system themes. English and Simplified Chinese. Reduced-motion support that respects
the OS setting.

</td></tr>
</table>

---

## Agent Workflow

<p align="center">
  <img src="docs/assets/oss-launch/aether-agent-workflow.gif" alt="One real session: an empty conversation, the request, and the answer appearing in place" width="80%">
</p>

One real session, start to finish: an empty conversation, the request being typed, and the answer
appearing in place. The capture is a sequence of frames from a single run — nothing is composited.

The full chain, as implemented in 0.1.0:

```text
Your message
   └─> Task created
         └─> Agent run created and bound to that message
               └─> Model call through your configured provider
                     └─> Result (and any produced files) written to the artifact store
                           └─> Delivered back into the original conversation
```

---

## Architecture & Technology

Aether Tablet is three cooperating processes' worth of design in one desktop window: a React
renderer, a Tauri desktop shell, and a Rust Host that owns your data.

```text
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

- **The Core has no filesystem capability.** `aether-core` is a `core`-role crate with no file or
  network access; artifacts reach the disk through an `ArtifactStore` trait implemented in
  `aether-host`. An architecture checker (`npm run arch:check`) enforces this over the whole module
  graph.
- **One writer.** A single process owns the SQLite connection, guarded by a writer lock; the runtime
  loop is single-threaded.
- **Blocking work never runs on the loop thread.** Long filesystem removals happen on a dedicated
  worker so a slow disk cannot stall command handling or shutdown.
- **The event journal is append-only.** Deletion removes rows from the state tables but never
  rewrites history.

Deeper design material lives in [`docs/architecture/`](docs/architecture/), starting with
[`adr.md`](docs/architecture/adr.md) and
[`module-dependencies.md`](docs/architecture/module-dependencies.md).

### Codebase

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

---

## Getting Started

> **This is a source-first release.** No prebuilt installer ships with 0.1.0. Build it yourself with
> the steps below; full prerequisites and troubleshooting are in [BUILDING.md](BUILDING.md).

### System requirements

| Requirement | Version / Notes |
| --- | --- |
| **Operating system** | Windows 11 (x64). Windows 10 is not a supported target. |
| **WebView2** | Evergreen runtime. Preinstalled on Windows 11; the installer can bootstrap it if missing. |
| **Rust** | 1.100.0, pinned by `rust-toolchain.toml`. |
| **Node.js** | 20 or newer, with npm. |
| **Build tools** | MSVC toolchain (Visual Studio Build Tools with the "Desktop development with C++" workload). |
| **An LLM provider** | Optional to start the app, required for real model execution. |

### Build

```powershell
git clone https://github.com/evangel2022/aether-tablet.git
cd aether-tablet
npm ci
npm run desktop:build     # builds the UI, the Rust Host and the desktop shell
```

To produce an installer:

```powershell
npx tauri bundle --bundles nsis
```

The installer lands in `src-tauri/target/release/bundle/nsis/`.

> **Use `npm run p04b:build` or `npm run desktop:build` — never `npm run build` on its own.** A
> production bundle must select the Core backend at build time, and `vite.config.ts` refuses to
> build without it. `desktop:build` sets that up for you.

### Run

```powershell
npm run desktop:start
```

### First launch

1. Aether Tablet opens and asks you to **create a local user** — display name, avatar tone and a
   password. You type the password; it is hashed with Argon2id and never stored in plaintext.
2. Open **Settings → Model provider**, choose DeepSeek / OpenAI / Ollama, set the model and endpoint,
   and enter your API key.
3. Return to **Chat** and describe what you want. A file-producing request comes back with the file
   attached to that conversation and downloadable from there.

If you skip step 2, the application still runs, but tasks are executed by the deterministic local
executor rather than a model — and the recorded provenance says so.

### Verification commands

```powershell
npm run lint          # ESLint
npm run typecheck     # tsc --noEmit
npm test              # Vitest, renderer
npm run arch:check    # Architecture boundary checker
cargo test --manifest-path crates/Cargo.toml --workspace   # Rust suite
```

---

## Security & Privacy

| Aspect | Behaviour |
| --- | --- |
| **Network listener** | The Host binds to loopback only. It is not reachable from other machines. |
| **Authentication** | A per-process bearer token, issued at bootstrap and compared in constant time. It dies with the process. |
| **Local identity** | Accounts are local. Passwords are hashed with Argon2id (m=64 MiB, t=3, p=4) and verified by the Host on every request. |
| **Origin policy** | The API accepts one exact origin (`http://127.0.0.1:4173`) and refuses mutations that cannot prove same-origin Fetch Metadata. |
| **Credentials** | API keys are encrypted with Windows DPAPI under your user account. They are never written to a config file in plaintext and never passed on a command line. |
| **Outbound traffic** | Only to the LLM provider endpoint you configure — nothing else. |
| **Telemetry** | None. Aether Tablet does not phone home. |
| **Deleted data** | Removal is transactional in the database; files are queued to a cleanup worker and removed after commit. |

The security posture is documented, not externally certified. Aether Tablet has not undergone a
third-party security audit.

---

## Known Limitations

Disclosed so they are not mistaken for omissions:

1. **The installer is not code-signed.** Windows SmartScreen may warn on first launch. No
   Authenticode certificate is provisioned for 0.1.0.
2. **Forgot-password is unavailable in release builds.** The elevated helper must carry a valid
   Authenticode signature, so with no certificate the entry point is hidden and replaced with an
   explanatory note. **Changing** the password from Settings works.
3. **No retry button for failed tasks.** A failed run is re-submitted by sending the message again;
   nothing re-runs it in place.
4. **Some Agents-page content is illustrative.** Expert profiles and activity trails on the Agents
   page are example content. Real runs are read from the Core and shown in the "Needs attention"
   panel, the Tasks page, or the original conversation.
5. **Windows 11 x64 only.** No macOS, Linux or ARM64 build.
6. **No auto-update.** A new version is downloaded and installed manually.
7. **No third-party security audit.** The security posture is documented, not externally certified.
8. **This release ships source only.** No prebuilt installer or binary is attached to the release.

### Other scope notes

- **Single user, single process.** No multi-user support, no clustering, no remote API.
- **No cloud sync.** Data lives on one machine.
- **Bring your own provider.** There is no bundled quota or free tier.
- **Model quality is the provider's.** Aether Tablet orchestrates execution; it does not change what
  the model can do.
- **No plugin ecosystem.** The provider and executor seams exist for extension, but no public plugin
  API is shipped.

---

## License & Credits

Aether Tablet is licensed under the **Apache License 2.0** — see [LICENSE](LICENSE).
Copyright © 2026 Lei Meng.

The build depends on 116 Rust crates and 344 npm packages, every one permissively licensed. No GPL,
LGPL or AGPL component is linked. The bundled Inter font is under the SIL Open Font License 1.1.
Full attribution is in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

### Release history

See [CHANGELOG.md](CHANGELOG.md) for the 0.1.0 feature list and its known limitations.

---

<div align="center">

**[English](README.md)** · **[简体中文](README.zh-CN.md)**

</div>
