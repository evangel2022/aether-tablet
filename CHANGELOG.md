# Changelog

All notable changes to Aether Tablet are recorded here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [0.1.0] — 2026-12-06

First public release. Aether Tablet is a Windows desktop AI workspace: conversations, agent
execution, task tracking and file delivery in one local application.

### Added

#### Local identity

- **First-run account creation.** On first launch the app asks for a display name, an avatar tone
  and a password; the password is typed by the person, never by the app.
- **Sign-in, sign-out and password change.** Sessions are held by the desktop shell, verified by the
  Host on every request, and expire after 30 minutes of idleness.
- **Password storage** uses Argon2id (m = 64 MiB, t = 3, p = 4) with a per-password random salt, in
  the standard PHC string format. Minimum length is 8 UTF-8 bytes; input is not trimmed.
- **Login throttling** so repeated failures cannot be used to probe the store.
- **Sign-out from the user menu** in the top bar.

#### Persistence

- **Schema v12** with migration `0012_local_identity`, adding `local_user_profile`,
  `local_user_credential` and `local_identity_state`.
- Automatic **pre-migration backup** written beside the database before any schema change.
- Migration verifies its own checksum, so a tampered or truncated migration is refused rather than
  applied.

#### Conversations and artifacts

- Multi-turn conversations stored locally and restored on restart.
- Each assistant turn is backed by its own **agent run**, so a conversation is a sequence of real
  executions rather than one long prompt.
- Files produced by an agent are written to a local **artifact store**, recorded with digest and
  size, and delivered back into **the conversation that asked for them** — with name, media type,
  size and a download entry.
- Downloads are served with `Content-Disposition: attachment` and verified against the recorded
  digest.

#### Providers

- LLM gateway supporting **DeepSeek**, **OpenAI** and **Ollama** endpoint shapes.
- Provider, model and endpoint are configured in Settings; the API key is stored through the desktop
  shell into **DPAPI-protected** storage and never appears in a message, an event or an artifact.
- With no provider configured the Host keeps its own deterministic executor and says so, rather than
  presenting simulated work as a model call.

#### Desktop

- Light / dark / system themes; English and Simplified Chinese.
- Reduced-motion support that respects the OS setting.
- NSIS installer with `currentUser` install mode, English and Simplified Chinese.

### Known limitations

Recorded here so they are not mistaken for omissions:

- **Installer is not code-signed.** Windows SmartScreen may warn on first launch.
- **Forgot-password is unavailable in release builds.** The elevated helper must carry a valid
  Authenticode signature, and no certificate is provisioned for 0.1.0, so the entry point is hidden
  and replaced with an explanatory note. Changing the password from Settings works.
- **No retry button for failed tasks.** A failed run is re-submitted by sending the message again.
- **Some Agents-page content is illustrative.** Expert profiles and activity trails are example
  content; real runs are read from the Core and shown in the "Needs attention" panel, the Tasks
  page, or the original conversation.
- **Windows 11 x64 only.** No macOS, Linux or ARM64 build.
- **No auto-update.** A new version is downloaded and installed manually.

### Notes for builders

- Rust is pinned to 1.100.0 by `rust-toolchain.toml`. See [BUILDING.md](BUILDING.md).
- The installer is produced by you, from source. This release ships no prebuilt binary.
- Third-party licences are recorded in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

---

## Version history before 0.1.0

Development snapshots before the first public release were not versioned and are not described
here. The first public tag is `v0.1.0`.
