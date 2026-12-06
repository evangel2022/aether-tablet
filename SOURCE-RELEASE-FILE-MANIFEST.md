# Source Release File Manifest — Aether Tablet 0.1.0

**Status: staged, awaiting final write authorization.**

This manifest is the authoritative list of files that constitute the 0.1.0 source release.
Every changed file was classified individually — **not** with `git add -A`.

---

## Release tree

The tree identifier is not recorded here: this file lives in the tree it describes, so any
number written into it would be stale the moment it is updated. The tree SHA for a given
proposal is reported alongside it instead.

| Item | Value |
| --- | --- |
| Files in release tree | **780** |

| Staged change | Count |
| --- | ---: |
| Added (`A`) | 60 |
| Modified (`M`) | 97 |
| Removed from index (`D`) | 91 |
| **Total staged entries** | **248** |

The counts above split two different things that are easy to confuse:

- **Files in release tree (780)** — how many files the tree contains after the commit.
- **Staged entries (248)** — how many paths the `git diff --cached` shows. This is fewer than
  780 because most of the tree is unchanged and therefore does not appear in the diff, and it
  counts the 91 removals, which are not files in the final tree.

Of the 248 staged entries, 91 are index removals and 157 are real content changes
(60 additions + 97 modifications).

---

## Architecture documentation scope

`docs/architecture/` in the release tree contains **79 documents**: the design,
contract, ADR, semantics and planning material that describes the runtime architecture.

**91 internal work records were removed from the public tree** — the phase-by-phase
Report / Verification / Audit / Closure documents produced while building the Core:

| Kind | Count |
| --- | ---: |
| Report | 46 |
| Closure | 21 |
| Verification | 18 |
| Audit | 6 |
| **Total removed** | **91** |

Removal used `git rm --cached`: **the files are still present in the author working tree**.
They remain reachable in repository history up to this commit; this change stops shipping
them going forward. Their individual paths are deliberately not reproduced here — the point
of removing them is not to republish their index.

`docs/architecture/README.md` was rewritten so it links only to documents that are in the
release tree (17 links, all verified). Sections that only described a removed report were
dropped rather than rewritten into a summary of it.

### Guard against accidental re-inclusion

`.gitignore` carries **91 exact-path rules** that keep the removed records out of any future
`git add -A`. The rules are anchored to the repository root and name one file each:

```gitignore
/docs/architecture/<exact-file-name>.md
```

**A directory-wide rule was deliberately not used.** Both `docs/architecture/` and
`docs/architecture/recovery-gate/` still hold published documents, so ignoring either directory
would silently drop part of the release tree:

| Directory | Removed | Published |
| --- | ---: | ---: |
| `docs/architecture/` | 59 | 47 |
| `docs/architecture/recovery-gate/` | 32 | 32 |

The rules match no published file: cross-checked against the 79 documents in the release tree,
overlap is zero. The 91 records themselves are unchanged on disk — they are ignored, not deleted.

---

## Screenshot publication decision

| Group | Count | Captured | Status |
| --- | ---: | --- | --- |
| `docs/screenshots/` (ui-1.1, ui-1.2) | 80 | 2026-11-20 | **Already public.** Reviewed: demo-era UI, no credentials, no local paths, no personal data. Unchanged. See `docs/screenshots/README-AUDIT.md`. |
| `docs/assets/oss-launch/` | 6 | 2026-12-05 | **New for 0.1.0.** Real product captures containing engineering test prompts and a `deepseek` provider label — no credentials, no paths, no personal data. Approved. See `docs/assets/oss-launch/README-AUDIT.md`. |

No screenshot was excluded; none was deleted from disk.

---

## Excluded — never published

| Path / pattern | Reason |
| --- | --- |
| `credentials.bin` | DPAPI-encrypted API key store. Lives in the data directory. |
| `state.sqlite3`, `*.sqlite3-wal`, `*.sqlite3-shm` | User databases. |
| `backups/` | Pre-migration database backups. |
| `logs/`, `*.log` | Runtime logs; may contain local paths. |
| `.env`, `.env.*` | Local environment overrides. |
| `*.pem`, `*.key`, `*.pfx`, `*.p12` | Private keys and certificates. |
| `crates/target/`, `src-tauri/target/`, `target/` | Build output. |
| `node_modules/`, `dist/`, `dist-desktop/` | Installed dependencies and build output. |
| `src-tauri/gen/` | Generated Tauri artifacts. |
| `.tmp/`, `.uat/`, `test-results/`, `coverage/` | Scratch and test output. |
| Installer binaries (`*.exe`) | Not part of the source release. |
| `%TEMP%\AetherTablet-*` | Batch reports and isolated build copies (outside the repo). |
| 91 internal architecture work records | Removed from the index; retained on disk and kept out of `git add -A` by 91 exact-path `.gitignore` rules. |

---

## Added files (60)

- `BUILDING.md`
- `CHANGELOG.md`
- `crates/aether-core/migrations/0012_local_identity.sql`
- `crates/aether-core/src/core_loop/persistence/b31_cancel_recovery_tests.rs`
- `crates/aether-core/src/core_loop/persistence/b41_delivery_recovery_tests.rs`
- `crates/aether-core/src/core_loop/persistence/backup_verification_tests.rs`
- `crates/aether-core/src/core_loop/persistence/local_identity.rs`
- `crates/aether-core/src/core_loop/persistence/pre_migration_backup_tests.rs`
- `crates/aether-host/src/bin/aether-reset-helper.rs`
- `crates/aether-host/src/http_api/auth_routes.rs`
- `crates/aether-host/src/local_identity_host.rs`
- `crates/aether-host/src/local_password.rs`
- `crates/aether-host/src/local_reset.rs`
- `crates/aether-host/src/local_session.rs`
- `crates/aether-host/src/login_throttle.rs`
- `crates/aether-host/src/reset_pipe.rs`
- `crates/aether-host/tests/fixtures/reset-impostor.rs`
- `crates/aether-host/tests/r2_impostor_attack.rs`
- `crates/aether-host/tests/r2_session_expiry.rs`
- `crates/aether-platform-windows/src/authenticode.rs`
- `crates/aether-platform-windows/src/process_identity.rs`
- `crates/aether-platform-windows/src/uac_reset.rs`
- `docs/architecture/RELEASE-SCOPE.md`
- `docs/assets/oss-launch/aether-agent-workflow.gif`
- `docs/assets/oss-launch/github-social-preview.png`
- `docs/assets/oss-launch/README.md`
- `docs/assets/oss-launch/README-AUDIT.md`
- `docs/assets/oss-launch/screenshots/02-chat-interface.png`
- `docs/assets/oss-launch/screenshots/04-task-management.png`
- `docs/assets/oss-launch/screenshots/05-artifacts.png`
- `docs/screenshots/README-AUDIT.md`
- `INSTALL.md`
- `LICENSE`
- `README.zh-CN.md`
- `SOURCE-RELEASE-FILE-MANIFEST.md`
- `src/components/auth/AuthGate.tsx`
- `src/components/auth/AuthResetScreen.tsx`
- `src/components/chat/DeleteConversationDialog.tsx`
- `src/components/settings/PasswordSection.tsx`
- `src/components/settings/ProfileSection.test.tsx`
- `src/components/settings/ProfileSection.tsx`
- `src/components/tasks/DeleteTaskDialog.tsx`
- `src/i18n/messages/en/auth.ts`
- `src/i18n/messages/en/auth_reset.ts`
- `src/i18n/messages/zh/auth.ts`
- `src/i18n/messages/zh/auth_reset.ts`
- `src/pages/ChatPage.delete.test.tsx`
- `src/pages/TasksPage.delete.test.tsx`
- `src/state/auth.ts`
- `src-tauri/permissions/autogenerated/auth_change_password.toml`
- `src-tauri/permissions/autogenerated/auth_get_session.toml`
- `src-tauri/permissions/autogenerated/auth_get_state.toml`
- `src-tauri/permissions/autogenerated/auth_initialize.toml`
- `src-tauri/permissions/autogenerated/auth_login.toml`
- `src-tauri/permissions/autogenerated/auth_logout.toml`
- `src-tauri/permissions/autogenerated/auth_reset_begin.toml`
- `src-tauri/permissions/autogenerated/auth_reset_complete.toml`
- `src-tauri/permissions/autogenerated/save_ui_locale.toml`
- `src-tauri/src/auth_ipc.rs`
- `THIRD-PARTY-NOTICES.md`

---

## Modified files (97)

- `.gitignore`
- `crates/aether-core/src/core_loop/mod.rs`
- `crates/aether-core/src/core_loop/persistence/migrations.rs`
- `crates/aether-core/src/core_loop/persistence/mod.rs`
- `crates/aether-core/src/core_loop/persistence/p12eb2r1_migration_tests.rs`
- `crates/aether-core/src/core_loop/persistence/p181_cleanup_queue_tests.rs`
- `crates/aether-core/src/core_loop/persistence/p182_task_delete_tests.rs`
- `crates/aether-core/src/core_loop/persistence/schema.rs`
- `crates/aether-core/src/core_loop/persistence/sqlite.rs`
- `crates/aether-core/src/core_loop/runtime_loop.rs`
- `crates/aether-core/src/core_loop/runtime_owner.rs`
- `crates/aether-core/src/core_loop/task_command.rs`
- `crates/aether-core/src/lib.rs`
- `crates/aether-core/src/persistent_core.rs`
- `crates/aether-host/Cargo.toml`
- `crates/aether-host/src/http_api/mod.rs`
- `crates/aether-host/src/http_api/routes.rs`
- `crates/aether-host/src/http_host.rs`
- `crates/aether-host/src/lib.rs`
- `crates/aether-host/src/main.rs`
- `crates/aether-host/tests/cp2b2_http.rs`
- `crates/aether-host/tests/p12c_agent_run_api.rs`
- `crates/aether-host/tests/p12d_agent_run_submit.rs`
- `crates/aether-host/tests/p12e_b27_recovery_history.rs`
- `crates/aether-host/tests/p12eb4b_recovery_api.rs`
- `crates/aether-host/tests/p13a3b2_agent_result_api.rs`
- `crates/aether-host/tests/p13a40_crash_recovery.rs`
- `crates/aether-host/tests/p15_conversation_api.rs`
- `crates/aether-host/tests/p184_delete_routes.rs`
- `crates/aether-host/tests/p185_cleanup_worker_e2e.rs`
- `crates/aether-llm/src/executor.rs`
- `crates/aether-llm/src/transport.rs`
- `crates/aether-platform-windows/Cargo.toml`
- `crates/aether-platform-windows/src/lib.rs`
- `crates/Cargo.lock`
- `crates/Cargo.toml`
- `docs/architecture/P2.0.3-SQLite-Commit-Semantics.md`
- `docs/architecture/README.md`
- `package.json`
- `README.md`
- `scripts/check-architecture-boundaries.mjs`
- `src/App.tsx`
- `src/components/home/RecentTasks.tsx`
- `src/components/layout/CommandPalette.tsx`
- `src/components/layout/SideNav.tsx`
- `src/components/layout/TopBar.tsx`
- `src/components/layout/UserMenu.tsx`
- `src/components/settings/settings-options.ts`
- `src/components/tasks/TaskRow.tsx`
- `src/core/backend/backend.test.ts`
- `src/core/backend/index.ts`
- `src/core/backend/rust-core-backend.ts`
- `src/core/backend/types.ts`
- `src/cp1.demo-flow.test.tsx`
- `src/data/navigation.ts`
- `src/i18n/i18n.test.ts`
- `src/i18n/messages/en/agents.ts`
- `src/i18n/messages/en/assistant.ts`
- `src/i18n/messages/en/chat.ts`
- `src/i18n/messages/en/files.ts`
- `src/i18n/messages/en/home.ts`
- `src/i18n/messages/en/index.ts`
- `src/i18n/messages/en/settings.ts`
- `src/i18n/messages/en/shell.ts`
- `src/i18n/messages/en/tasks.ts`
- `src/i18n/messages/zh/agents.ts`
- `src/i18n/messages/zh/assistant.ts`
- `src/i18n/messages/zh/chat.ts`
- `src/i18n/messages/zh/files.ts`
- `src/i18n/messages/zh/home.ts`
- `src/i18n/messages/zh/index.ts`
- `src/i18n/messages/zh/settings.ts`
- `src/i18n/messages/zh/shell.ts`
- `src/i18n/messages/zh/tasks.ts`
- `src/pages/AgentsPage.tsx`
- `src/pages/AssistantPage.test.tsx`
- `src/pages/AssistantPage.tsx`
- `src/pages/chat/ConversationList.tsx`
- `src/pages/ChatPage.tsx`
- `src/pages/FilesPage.tsx`
- `src/pages/HomePage.tsx`
- `src/pages/SettingsPage.tsx`
- `src/pages/TasksPage.tsx`
- `src/state/desktop.tsx`
- `src/state/settings.tsx`
- `src/state/task-engine.runtime.test.tsx`
- `src/state/task-engine.tsx`
- `src/state/use-chat.ts`
- `src-tauri/build.rs`
- `src-tauri/capabilities/default.json`
- `src-tauri/Cargo.lock`
- `src-tauri/Cargo.toml`
- `src-tauri/src/commands.rs`
- `src-tauri/src/lib.rs`
- `src-tauri/src/settings_store.rs`
- `src-tauri/tauri.conf.json`
- `tools/archcheck/policy/platform-windows-dependencies.json`

---

## Removed from the public tree (91 from under `docs/architecture/`)

Paths intentionally not enumerated; see the scope section above for what they were and why
they were removed.

---

## Regenerating this list

```powershell
git diff --cached --name-status              # A / M / D
git write-tree; git ls-tree -r --name-only <tree>
```
