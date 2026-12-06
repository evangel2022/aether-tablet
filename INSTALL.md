# Installing & Building Aether Tablet

This guide covers two things:

1. **[Build from source](#build-from-source)** — how to compile and run Aether Tablet on your machine. This is the supported path today.
2. **[Packaged installer](#packaged-installer)** — how the project produces an `.exe` setup, and what to expect from it once published.

> **Aether Tablet is a Windows 11 application.** The build has not been verified on Windows 10 or on ARM64, and the Tauri shell targets Windows only.

---

## Table of Contents

- [Prerequisites](#prerequisites)
- [Clone the Repository](#clone-the-repository)
- [Install Dependencies](#install-dependencies)
- [Configure Environment](#configure-environment)
- [Development Mode](#development-mode)
- [Production Build](#production-build)
- [Packaged Installer](#packaged-installer)
- [Where Your Data Lives](#where-your-data-lives)
- [Security Notes](#security-notes)
- [Troubleshooting](#troubleshooting)

---

## Prerequisites

Everything below is required for a source build. Each version was taken from the repository itself — `rust-toolchain.toml`, `package.json`, and the Tauri configuration — not from memory.

| Tool | Required version | Where it comes from |
| --- | --- | --- |
| **Windows** | 11 (x64) | Supported target only |
| **Rust** | **1.100.0** | Pinned by [`rust-toolchain.toml`](rust-toolchain.toml) (`channel = "1.100.0"`). `rustup` reads this file automatically. |
| **Node.js + npm** | **20 or newer** | `package.json` engines and the Vite 7 requirement |
| **MSVC build tools** | Latest VS 2022 Build Tools | Required by the `x86_64-pc-windows-msvc` Rust target — the Tauri shell links natively |
| **WebView2 runtime** | Evergreen | Preinstalled on Windows 11; the Tauri NSIS bundle can bootstrap it if missing |
| **Git** | Any recent version | To clone the repository |

### Checking your toolchain

```powershell
rustup --version
rustc --version          # should report 1.100.0 after the repo's toolchain is installed
node --version           # 20+
npm --version
git --version
```

If `rustc --version` reports a different version, run `rustup toolchain install 1.100.0` and let `rust-toolchain.toml` select it inside the repository.

### MSVC toolchain

The Rust build needs the MSVC linker. Install **Visual Studio Build Tools 2022** and select the **"Desktop development with C++"** workload. Verify with:

```powershell
where.exe link.exe
where.exe cl.exe
```

Both should resolve inside your Visual Studio installation.

---

## Clone the Repository

```powershell
git clone https://github.com/evangel2022/aether-tablet.git
cd aether-tablet
```

---

## Install Dependencies

```powershell
npm install
```

This installs the renderer, the Tauri CLI and the build tooling. Rust dependencies are fetched by Cargo on the first build; there is no separate `cargo fetch` step required.

---

## Configure Environment

**You do not need to set any environment variables to build or run Aether Tablet.**

A few variables are recognised by the Host binary and by the desktop shell. They are optional and exist for isolated testing and operator relocation:

| Variable | Read by | Purpose |
| --- | --- | --- |
| `AETHER_DATA_DIR` | `aether-core` (Host) | Override the Host data directory. Normally set by the desktop shell to the product data directory. |
| `AETHER_ARTIFACT_DIR` | `aether-core` (Host) | Override where delivered files are stored. |
| `AETHER_HTTP_PORT` | `aether-core` (Host) | Pin the Host's HTTP port instead of picking a free one. |
| `AETHER_LLM_PROVIDER` | `aether-core` (Host) | Provider selection, normally supplied by the desktop shell from Settings. |
| `AETHER_LLM_MODEL` | `aether-core` (Host) | Model identifier, normally supplied by the desktop shell from Settings. |
| `AETHER_LLM_ENDPOINT` | `aether-core` (Host) | Provider endpoint, normally supplied by the desktop shell from Settings. |
| `AETHER_UI_DIST` | desktop shell | Point the shell at a built UI directory. Used by the launcher script. |

> **Do not put an API key in an environment variable.** Aether Tablet stores provider credentials through the desktop shell into Windows DPAPI-protected storage under your user account. A key in an environment block is readable by other processes of the same user, which is exactly what the DPAPI store exists to avoid. Configure the key through **Settings → Model provider** in the running application.

---

## Development Mode

Two workflows are available.

### Renderer-only (fast UI iteration)

```powershell
npm run dev
```

Opens the Vite dev server. This serves the UI **without a Host process**, so any action that needs the Host will report a network failure — which is the honest result, not a fallback to demo data.

### Full application (UI + Host + desktop shell)

```powershell
npm run desktop:build
npm run desktop:start
```

`desktop:build` compiles the UI, the Rust Host (`aether-core`) and the Tauri desktop shell. `desktop:start` launches the shell, which serves the UI on `127.0.0.1:4173` and spawns the Host beside it.

To stop:

```powershell
npm run desktop:stop
```

---

## Production Build

### Build everything

```powershell
npm run desktop:build
```

This runs [`scripts/desktop/build-desktop.ps1`](scripts/desktop/build-desktop.ps1), which produces:

| Output | Path |
| --- | --- |
| Renderer | `dist/` |
| Rust Host | `crates/target/release/aether-core.exe` |
| Desktop shell | `src-tauri/target/release/aether-tablet-desktop.exe` |

### Build a distributable folder

```powershell
powershell -NoProfile -ExecutionPolicy Bypass `
  -File scripts/desktop/build-distribution.ps1 `
  -OutDir C:\path\to\output
```

This assembles a self-contained folder:

```
<output>\
├── AetherTablet.exe            the desktop shell, renamed
├── aether-core.exe             the Rust Host, shipped beside it
├── ui\                         the production React build
├── Start Aether Tablet.cmd     double-click entry point
├── Stop Aether Tablet.cmd      fallback stop
└── View Logs.cmd               opens the log folder
```

The desktop shell resolves the Host and UI **relative to its own executable first**, so the folder can be copied, zipped or installed anywhere.

> ⚠️ `build-distribution.ps1` **deletes and recreates** the `-OutDir` you pass. Always point it at a dedicated output folder, never at a directory holding anything you want to keep.

### Verification commands

```powershell
npm run lint                                   # ESLint
npm run typecheck                              # tsc --noEmit
npm test                                       # renderer test suite (Vitest)
npm run arch:check                             # architecture boundary checker
cargo test --manifest-path crates/Cargo.toml --workspace   # Rust test suite
```

---

## Packaged Installer

The Tauri configuration declares an **NSIS** installer target:

```powershell
npx tauri build --bundles nsis
```

The resulting setup executable is written under `src-tauri/target/release/bundle/nsis/`.

To keep a packaged build away from an existing one, build into a separate target directory:

```powershell
npx tauri build --target x86_64-pc-windows-msvc --bundles nsis
```

which writes to `src-tauri/target/x86_64-pc-windows-msvc/release/bundle/nsis/`.

### Status

> **No signed installer is published yet.** The build pipeline produces one, but it has not been certified or attached to a release page. Until it is, the source build above is the supported way to run Aether Tablet.
>
> The installer is not code-signed, so Windows SmartScreen may warn on first launch. Aether Tablet will not ask you to disable any security feature.

---

## Where Your Data Lives

| Data | Location |
| --- | --- |
| SQLite database, credentials, provider settings, logs | `%LOCALAPPDATA%\AetherOS\AetherTablet\` |
| Delivered files (artifacts) | `%LOCALAPPDATA%\AetherOS\Core\artifacts\` |

Both paths are per Windows user. There is no shared or machine-wide store.

To relocate everything for an isolated run, point the Host at another directory:

```powershell
$env:AETHER_DATA_DIR = 'C:\temp\aether-data'
$env:AETHER_ARTIFACT_DIR = 'C:\temp\aether-artifacts'
```

> The desktop shell sets `AETHER_DATA_DIR` itself from `%LOCALAPPDATA%`. To isolate the whole application, redirect `%LOCALAPPDATA%` for that process rather than editing the shell's configuration.

**Deleting the data directory resets the application.** There is no cloud copy and no recycle bin: whatever is in those folders is the only copy.

---

## Security Notes

- The Host binds to **loopback only**. It is not reachable from other machines, and it is not intended to be.
- The API is authenticated with a **per-process bearer token** issued at bootstrap. It changes every time the Host starts.
- The API accepts exactly one origin (`http://127.0.0.1:4173`) and refuses mutating requests that cannot prove same-origin Fetch Metadata.
- API keys are **DPAPI-encrypted** under your Windows user account. Never commit a key, never pass one on a command line, never put one in an environment variable.
- Outbound traffic goes only to the LLM provider endpoint you configured.

If you are packaging or redistributing Aether Tablet, keep the desktop shell and the Host binary together: the shell locates the Host relative to itself, and a mismatched pair will fail to start rather than fall back to anything.

---

## Troubleshooting

### `aether-core.exe not found`

The desktop shell looks for the Host in this order:

1. `<folder containing AetherTablet.exe>\aether-core.exe` — the distributed layout
2. the repository's `crates/target/release/aether-core.exe` — the developer layout

Run `npm run desktop:build` first, and make sure both executables live in the same folder if you copied a distribution.

### `cannot bind 127.0.0.1:4173` (or "port already in use")

The desktop shell always serves the UI on port 4173, because the Host's origin allowlist is exactly that origin. Another process holding 4173 will prevent startup.

```powershell
Get-NetTCPConnection -LocalPort 4173 -State Listen
```

Close whatever is listening, then start again.

### The UI loads but every action fails with a network error

The renderer is running but the Host is not. This happens with `npm run dev`, which serves only the UI. Use `npm run desktop:start` for a full application, or check `View Logs.cmd` for Host startup errors.

### `error: linker 'link.exe' not found`

The MSVC build tools are missing or not on the path expected by the linker. Install Visual Studio Build Tools with the "Desktop development with C++" workload and reopen your shell.

### Rust builds against the wrong toolchain

The repository pins 1.100.0 in `rust-toolchain.toml`. If `rustup` is not picking it up, install it explicitly:

```powershell
rustup toolchain install 1.100.0
rustup show            # inside the repo, should report 1.100.0
```

### `npm run build` fails while writing temporary files

The project wraps the production build in [`scripts/build.mjs`](scripts/build.mjs), which points child-process temp files at the gitignored `.tmp/` folder. If you invoke `vite build` directly instead of `npm run build`, you bypass that wrapper.

### Where are the logs?

`%LOCALAPPDATA%\AetherOS\AetherTablet\logs\` — `View Logs.cmd` in a distribution opens this folder.

---

## Getting Help

- Open an issue for build problems: include your `rustc --version`, `node --version`, and the failing command's output.
- For security issues, follow [SECURITY.md](SECURITY.md) instead of opening a public issue.
