# Building Aether Tablet on Windows

This guide builds Aether Tablet **0.1.0** from source on Windows x64 and packages it as an NSIS
installer. Every command below is the command this repository actually uses; if a step is not
listed here, the build does not run it.

If you only want to *use* Aether Tablet, see [INSTALL.md](INSTALL.md).

---

## 1. What you get

| Output | Path | Produced by |
| --- | --- | --- |
| Front end bundle | `dist/` | `npm run p04b:build` |
| Rust Host | `crates/target/release/aether-core.exe` | `cargo build --release -p aether-host --bin aether-core` |
| Reset helper | `crates/target/release/aether-reset-helper.exe` | same command (see §6.4) |
| Desktop shell | `src-tauri/target/release/aether-tablet-desktop.exe` | `cargo build --release --manifest-path src-tauri/Cargo.toml` |
| NSIS installer | `src-tauri/target/release/bundle/nsis/Aether Tablet_0.1.0_x64-setup.exe` | `npx tauri bundle --bundles nsis` |

---

## 2. Supported environment

| Item | Requirement |
| --- | --- |
| **Operating system** | **Windows 11 x64**. Windows 10 1809+ is expected to work but is not tested for 0.1.0. No ARM64 build exists. |
| **Architecture** | x64 (`x86_64-pc-windows-msvc`) |
| **WebView2** | The Microsoft Edge WebView2 **Evergreen Runtime**. Preinstalled on current Windows 11; on older machines install it from Microsoft. The app will not start without it. |

---

## 3. Toolchain

Versions are pinned where the repository can pin them. `rust-toolchain.toml` is committed and is
authoritative for Rust.

| Tool | Version used for 0.1.0 | Pinned by |
| --- | --- | --- |
| **Rust** | **1.100.0** | `rust-toolchain.toml` (`channel = "1.100.0"`, `profile = "minimal"`, components `clippy`, `rustfmt`) |
| **Node.js** | **26.13.0** | not pinned — any current LTS ≥ 20 should work; 26.x is what was tested |
| **npm** | **11.20.0** | `package-lock.json` (lockfileVersion 3) |
| **MSVC build tools** | Visual Studio 2022 Build Tools, "Desktop development with C++" | required by the `msvc` Rust target |
| **Tauri CLI** | **2.12.6** | `devDependencies` (`@tauri-apps/cli: ^2.12.6`) — run it with `npx`, do not install globally |
| **NSIS** | 3.x | **downloaded automatically** by `tauri build`/`tauri bundle` the first time |

### 3.1 Verify the toolchain

```powershell
node --version           # v26.13.0 (or another supported version)
npm --version            # 11.x
rustup show active-toolchain
rustc --version          # rustc 1.100.0
cargo --version          # cargo 1.100.0
npx tauri --version      # tauri-cli 2.12.6
```

`rust-toolchain.toml` makes `rustup` select 1.100.0 automatically inside the repository, so an
older default toolchain on your machine does not break the build.

### 3.2 MSVC toolchain

The Rust target is `x86_64-pc-windows-msvc`, so `link.exe` must be reachable. Install **Visual
Studio 2022 Build Tools** and select the *Desktop development with C++* workload. If you build from
a plain PowerShell window rather than a *Developer PowerShell*, cargo locates the toolchain through
`vswhere`; if it cannot, open the *Developer PowerShell for VS 2022* and build from there.

Symptom of a missing toolchain: `error: linker 'link.exe' not found`.

---

## 4. Get the source

```powershell
git clone https://github.com/evangel2022/aether-tablet.git
cd aether-tablet
```

---

## 5. Install dependencies

```powershell
npm ci
```

`npm ci` (not `npm install`) installs exactly what `package-lock.json` pins. It requires no network
access if your npm cache is populated; otherwise it downloads the 344 locked packages.

Rust dependencies are fetched by cargo from `crates/Cargo.lock` and `src-tauri/Cargo.lock` on the
first build. To do it ahead of time, and offline afterwards:

```powershell
cargo fetch --manifest-path crates/Cargo.toml --locked
cargo fetch --manifest-path src-tauri/Cargo.toml --locked
```

---

## 6. Build

### 6.1 One command (recommended)

```powershell
npm run desktop:build
```

This is `scripts/desktop/build-desktop.ps1`. It builds the UI, the Host and the desktop shell, and
exits non-zero if any step fails. It never downloads or runs remote scripts and never elevates.

Add `-- -Debug` for a debug build:

```powershell
npm run desktop:build -- -Debug
```

### 6.2 Step by step

```powershell
# 1. Front end (type-check + Vite production build) -> dist/
npm run p04b:build

# 2. Rust Host (also builds aether-reset-helper.exe, see §6.4)
cargo build --release --manifest-path crates/Cargo.toml -p aether-host --bin aether-core

# 3. Desktop shell
cargo build --release --manifest-path src-tauri/Cargo.toml
```

**Use `npm run p04b:build`, not `npm run build`.** A production bundle must select the Core backend
at build time, and `vite.config.ts` refuses to build without it:

```
[P1-3A-11] Production build refused.
  VITE_TASK_BACKEND is not set. A production build has no default backend and must be built with VITE_TASK_BACKEND=core.
```

`scripts/p04b/build-core.mjs` sets `VITE_TASK_BACKEND=core` and `VITE_CORE_ORIGIN=http://127.0.0.1:4173`
and then calls `scripts/build.mjs`, which type-checks with `tsc --noEmit` and runs `vite build`,
redirecting child-process temp files into the git-ignored `.tmp/` directory. `npm run build` alone is
only useful for a type-check; it will fail at the Vite step.

If you must drive Vite yourself:

```powershell
$env:VITE_TASK_BACKEND = 'core'
$env:VITE_CORE_ORIGIN  = 'http://127.0.0.1:4173'
npm run build
```

`VITE_TASK_BACKEND=demo` is explicitly refused in a production build — the demo backend exists for
tests and `vite dev` only.

### 6.3 The Tauri shell expects the Host binary beside it

`src-tauri/tauri.conf.json` bundles `../crates/target/release/aether-core.exe` and
`../crates/target/release/aether-reset-helper.exe` as resources. Build the Rust Host **before**
packaging, or the bundle step will fail with a missing-resource error. Step 6.2 does this in the
right order; so does `npm run desktop:build`.

### 6.4 The reset helper

`crates/aether-host/Cargo.toml` defines three binaries:

| Binary | Purpose |
| --- | --- |
| `aether-core` | the Host |
| `aether-reset-helper` | the elevated helper used by the forgot-password flow |
| `reset-impostor` | **test fixture only** — a stand-in used by the reset-pipe tests. Never ship it. |

Release builds verify that `aether-reset-helper.exe` carries a valid Authenticode signature before
allowing the reset flow to run. **No code-signing certificate is provisioned for 0.1.0**, so the
forgot-password entry point is hidden in release builds. It is present in debug builds. That is the
designed behaviour, not a build failure.

---

## 7. Package the installer

With the UI, the Host and the shell built (§6.2), produce the NSIS installer:

```powershell
npx tauri bundle --bundles nsis
```

Output:

```
src-tauri/target/release/bundle/nsis/Aether Tablet_0.1.0_x64-setup.exe
```

The bundler downloads NSIS into its own cache the first time it runs; this requires network access
once. Pass `--verbose` if the bundler fails and you need to see which NSIS step failed.

`npx tauri build` performs the bundling step as part of a full build, but Aether Tablet has its own
Host build stage, so the two-step sequence above (§6.2 then §7) is what this repository documents
and tests.

---

## 8. Verify the build

Run these before you trust a build. They are the same checks CI would run.

Do **not** export `VITE_TASK_BACKEND` for the test run. With it set to `core`, the task-engine
tests take the Core-mode branch (which never writes the demo task store) and 27 of them fail.
Clear it first:

```powershell
Remove-Item Env:VITE_TASK_BACKEND -ErrorAction SilentlyContinue
Remove-Item Env:VITE_CORE_ORIGIN  -ErrorAction SilentlyContinue
```

```powershell
# Front end
npm run typecheck          # tsc --noEmit
npm test                   # vitest run

# Rust
cargo test --manifest-path crates/Cargo.toml -p aether-core --lib
cargo test --manifest-path crates/Cargo.toml -p aether-platform-windows
cargo test --manifest-path crates/Cargo.toml -p aether-host
cargo test --release --lib --manifest-path src-tauri/Cargo.toml

# Architecture and generated-code guards
npm run arch:check
npm run protocol:check
```

Expected result on a clean checkout of 0.1.0: every command exits 0.

---

## 9. Environment variables

**None are required to build.** Every variable below affects runtime behaviour and is optional.

| Variable | Effect | Default |
| --- | --- | --- |
| `AETHER_DATA_DIR` | Overrides the data directory the **Host** uses | `%LOCALAPPDATA%\AetherOS\Core` |
| `AETHER_LLM_PROVIDER` | Provider selection (`deepseek`, `openai`, `ollama`) | unset → deterministic executor |
| `AETHER_LLM_MODEL` | Model identifier | unset |
| `AETHER_LLM_ENDPOINT` | Provider base URL (https, or loopback for Ollama) | unset |
| `AETHER_HTTP_PORT` | Fixed Host loopback port | auto-selected from 48712–48739, then 48800–48809 |
| `AETHER_ARTIFACT_DIR` | Artifact root | `%LOCALAPPDATA%\AetherOS\Core\artifacts` |

The desktop shell passes `AETHER_DATA_DIR` to the Host itself (it uses
`%LOCALAPPDATA%\AetherOS\AetherTablet`). For provider selection the **settings file written by the
Settings screen wins**; if it holds no valid selection, the three `AETHER_LLM_*` variables are used
instead.

### 9.1 API key — do not put it in the source tree

The API key is **never** read from the repository, an environment variable or a command line. It is
stored through the desktop shell with Windows DPAPI into `credentials.bin` inside the data
directory. To configure it, launch the app and use **Settings → Model provider**. No key belongs in
this repository, in `.env`, or in a commit.

---

## 10. Run what you built

```powershell
npm run desktop:start
```

That is `scripts/desktop/start-aether-tablet.ps1`, which starts the desktop shell; the shell starts
the Host itself. Stop it with `npm run desktop:stop`.

---

## 11. Common failures

| Symptom | Cause | Fix |
| --- | --- | --- |
| `error: linker 'link.exe' not found` | MSVC build tools not installed or not on PATH | Install VS 2022 Build Tools with C++ workload; build from Developer PowerShell |
| `aether-core.exe not found` during bundling | Rust Host not built before `tauri bundle` | Run step 6.2 first |
| `cannot bind 127.0.0.1:4173` | Another instance (or another app) is on the UI port | Stop the running instance: `npm run desktop:stop` |
| UI loads but every action fails with a network error | Host did not start (wrong binary path, or it crashed at startup) | Check the log under the data directory: `logs/desktop.log` |
| `rustup` picks the wrong toolchain | A global override | `rust-toolchain.toml` should win inside the repo; verify with `rustup show active-toolchain` |
| `[P1-3A-11] Production build refused` | `VITE_TASK_BACKEND` is not `core` | Use `npm run p04b:build`, which sets it. `npm run build` alone does not. |
| `npm run build` fails writing temporary files | Host restricts the OS temp directory | `npm run p04b:build` already redirects to `.tmp/`; use it rather than calling `vite build` directly |
| Bundler fails with a `makensis` error | NSIS download failed (no network, or a proxy) | Re-run with `npx tauri bundle --bundles nsis --verbose`; allow the bundler network access |
| Release build says the reset helper is unsigned | Expected: no certificate is provisioned | Not a build failure. Forgot-password is hidden in release builds. |

---

## 12. Where the app stores data

See [INSTALL.md § Where Your Data Lives](INSTALL.md). In short: `%LOCALAPPDATA%\AetherOS\AetherTablet`
(shell data, settings, credentials, host database) and `%LOCALAPPDATA%\AetherOS\Core` (artifacts).
Neither directory is inside the repository.

---

## 13. Third-party notices

See [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) for the font, dependency and toolchain licences
this build relies on.
