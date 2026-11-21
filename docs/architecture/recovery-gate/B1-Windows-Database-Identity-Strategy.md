# B1-2 — Windows Database Identity Strategy

Status: **PROPOSED DESIGN + FEASIBILITY EVIDENCE — no implementation**
Constraint of record: `crates/Cargo.toml` sets `unsafe_code = "forbid"`.

---

## 1. Identity vocabulary (must not be conflated)

| Term | Meaning | Source of truth |
|---|---|---|
| **Path identity** | same string/path resolves to a file | filesystem |
| **File identity** | same physical file object | `FILE_ID_INFO` (volume serial + 128-bit id) |
| **Database logical identity** | same logical Aether database lineage | Core-written marker (e.g. `database_uuid`) |
| **Integrity evidence** | contents are structurally valid and unmodified | schema version, migration history, `quick_check`, checksums |
| **Core instance identity** | which Core process/epoch owns writes | writer lease + epoch (B1-3) |

`FACT`: `application_id` and `system_id` are **NOT** security identities. The
current code uses `application_id` only as a test-database marker
(`schema.rs:15`, `sqlite.rs:2383-2394`) and `system_id` as a caller-supplied
label (`sqlite.rs:264-333`). Both are ordinary SQLite-writable values; backup,
clone and restore carry them verbatim. They are **integrity-ish evidence at
best**, and only after being compared against an out-of-band expectation.

---

## 2. Feasibility experiments executed

All artifacts under `%TEMP%\aether-b1-exp\`. Native harness compiled with the
system MSVC toolchain against the bundled `sqlite3.h`/`sqlite3.obj` from the
pinned `libsqlite3-sys 0.40.0`. **No repository file touched.**

| ID | Experiment | Command | Exit | Observation |
|---|---|---|---:|---|
| I1 | File id of a file, then delete + recreate same path | `feas.exe id idfile.dat` (twice) | 0 | `fileid=ec430700...0d00` then `ec430700...0e00`; **file id changed**, path unchanged |
| I2 | Delete and recreate while a handle is held with `SHARE_DELETE` | `feas.exe delete_held idfile.dat` | 0 | `delete_while_held=ok`, `recreated` got a **new** file id |
| I3 | Final path of an opened handle | `feas.exe id ...` | 0 | `\\?\Volume{ae494c74-...}\Users\...\idfile.dat` — reparse-resolved, GUID volume form |
| I4 | Exclusive `LockFileEx` + a second process opening the same lock file | `feas.exe lock lockfile.lock` then `feas2.exe lock_try lockfile.lock` | second = 1 | second `CreateFileW` failed `err=32` (`ERROR_SHARING_VIOLATION`) ⇒ **cross-process exclusion works** |
| I5 | Attempt to delete the lock file while the owner holds it | `del /f /q lockdel.lock` during lock | 1 | "process cannot access the file because it is being used by another process" ⇒ **lock file cannot be deleted while held** |

Also recorded from B0 (still valid):

- E4 — `sqlite3_close` with an open transaction returns OK (auto-rollback).
- E5 — `sqlite3_close` with an unfinalized statement returns `SQLITE_BUSY` (5).

---

## 3. What the current rusqlite API can and cannot prove

`FACT` — rusqlite 0.43.0:

```rust
pub fn open<P: AsRef<Path>>(path: P) -> Result<Self>          // lib.rs:448
pub fn open_with_flags<P: AsRef<Path>>(path: P, flags) -> ... // lib.rs:474
pub fn open_with_flags_and_vfs(path, flags, vfs) -> ...       // lib.rs:495
pub fn close(self) -> Result<(), (Self, Error)>               // lib.rs:834
pub unsafe fn handle(&self) -> *mut ffi::sqlite3               // lib.rs:976
```

Key findings:

1. Every open path is **path-based**. There is no safe constructor that accepts
   a pre-opened Windows `HANDLE`.
2. The only way to reach SQLite's actual handle is `unsafe fn handle()`
   (`lib.rs:976`) — **blocked by `unsafe_code = "forbid"`**.
3. `open_with_flags_and_vfs` exists, and a custom **VFS** is the only
   safe-Rust-accessible mechanism that sees the actual OS file handle (a VFS
   supplies `xOpen`/`xRead`/`xWrite` and therefore the file path it opens).

### 3.1 Consequence: the TOCTOU gap

Because SQLite opens the file by path internally, a design that separately opens
the file, obtains `FILE_ID_INFO`, and then calls `Store::open(path)` verifies
**a different handle** than the one SQLite uses. Between the identity check and
the SQLite open, the path can be replaced (experiments I1/I2 prove replacement
changes file identity while the path string is unchanged).

Therefore:

- **Independent-handle identity checking does NOT close TOCTOU.**
- It must be recorded as a residual risk, not claimed as a fix.

---

## 4. Route comparison

### Route A — third-party safe Windows wrapper (e.g. `windows`/`windows-sys` crate)

| Aspect | Assessment |
|---|---|
| API coverage | `CreateFileW`, `GetFileInformationByHandleEx`, `FILE_ID_INFO`, `GetFinalPathNameByHandleW`, `LockFileEx` all available |
| `unsafe` requirement | these are raw FFI declarations; using them is `unsafe` ⇒ **violates `unsafe_code = "forbid"`** |
| Dependency | new crate + lockfile change (forbidden today) |
| TOCTOU | does not close it (still need handle into SQLite) |
| Verdict | **BLOCKED** by lint + dependency governance |

### Route B — separate Windows adapter crate inside the workspace

| Aspect | Assessment |
|---|---|
| Isolation | `unsafe` confined to e.g. `aether-win-platform` crate with its own lint set |
| Dependency | new workspace member + Cargo changes |
| Effect on `aether-core` | none; `aether-core` keeps `unsafe_code = "forbid"` |
| TOCTOU | still does not close it unless combined with Route D |
| Verdict | **PREFERRED** for identity+locking, but requires new authorization + Cargo change |

### Route C — controlled FFI inside `aether-core` with narrow `#[allow]`

| Aspect | Assessment |
|---|---|
| Safety review surface | one module, audited |
| Lint | requires relaxing `unsafe_code = "forbid"` to `deny` + documented allow |
| Verdict | **BLOCKED** — requires explicit workspace-lint decision |

### Route D — custom SQLite VFS

| Aspect | Assessment |
|---|---|
| Mechanism | `sqlite3_vfs` implementation registered with `sqlite3_vfs_register`; `open_with_flags_and_vfs` already exists in rusqlite (`lib.rs:495`) |
| Bind to actual handle | the VFS's `xOpen` can perform `CreateFileW` itself and retain `FILE_ID_INFO` from the very handle it returns to SQLite |
| TOCTOU | **closable**: identity is taken from the exact handle used for I/O |
| `unsafe` | implementing `sqlite3_vfs` requires FFI ⇒ still `unsafe`, but confined to one audited module |
| Risk | must forward to `unix`/`win32` default VFS (`win32`) for all IO methods; errors here are catastrophic |
| Verdict | **only route that closes TOCTOU**; high implementation risk; requires lint + dependency decisions |

`FACT`: rusqlite declares `pub mod vfs` only behind a feature and does not
re-export it at `lib.rs`; `FACT` search of `rusqlite-0.43.0/src` found no
`vfs` module file present in this source snapshot's exposed API list, so VFS
work would be implemented against `libsqlite3_sys` FFI directly. This makes
Route D strictly harder than Routes A/B.

---

## 5. Recommended strategy (does not change `unsafe_code = "forbid"` today)

**Phase B4 (identity) — conditional, blocked:**

1. Create a **separate workspace crate** (`aether-win-platform`) with
   `unsafe_code = "forbid"` still applied to `aether-core`, containing audited
   FFI for:
   - `CreateFileW` with `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`,
   - `GetFileInformationByHandleEx(FileIdInfo)` → `FILE_ID_INFO`,
   - `GetFinalPathNameByHandleW`,
   - `LockFileEx` (B1-3).
2. Expose a safe API returning `FileIdentity { volume_serial, file_id_128, final_path }`.
3. Record identity as **evidence**, never as authorization.
4. Explicitly document the residual TOCTOU gap until Route D is authorized.

**TOCTOU closure is a BLOCKER** for a *production-grade* recovery gate if an
adversarial same-user process is in the threat model. Under the B0-recorded
single-user assumption it is a **documented residual risk**, not a blocker for
the first production shape — but this is a product decision, not a technical
one.

---

## 6. Required identity record (DESIGN)

```rust
pub(super) struct DatabaseIdentityEvidence {
    pub(super) volume_serial: u64,
    pub(super) file_id: [u8; 16],
    pub(super) final_path: Option<PathBuf>,   // reparse-resolved
    pub(super) captured_at_ms: u64,
    pub(super) source: IdentitySource,        // HandleFromVfs | SeparateHandle | None
}
```

Classification of each field per §1:

- `volume_serial` + `file_id` ⇒ **file identity**
- `final_path` ⇒ **path identity** (diagnostic only)
- Core-written `database_uuid` (new, schema v4) ⇒ **database logical identity**
- `system_id` ⇒ **integrity evidence (weak)** only
- `application_id` ⇒ **NOT security evidence**
- Core epoch (B1-3) ⇒ **Core instance identity**

---

## 7. Scenario analysis

| Scenario | Detection |
|---|---|
| Delete + recreate at same path | file id changes (I1) ⇒ mismatch |
| Move within volume | file id preserved ⇒ match; path-based logic would fail |
| Hard link | same file id ⇒ match (correct) |
| Symlink/junction | resolve with `GetFinalPathNameByHandleW` (I3) |
| `-wal`/`-shm` replaced | not identity evidence; ignored for identity |
| Backup | new file id by design ⇒ recovery must treat backup as a different database |
| Restore | new file id ⇒ identity mismatch expected |
| Clone (file copy) | new file id ⇒ mismatch, but **logical** contents identical: recovery must also compare `database_uuid` |
| VM snapshot rollback | may restore **same** file id with older contents ⇒ **file id insufficient**; epoch + `database_uuid` + monotonic counters required |
| TOCTOU between check and SQLite open | **not detectable today** (Route A-C); closes only with Route D |

---

## 8. Explicit non-claims

- No Windows API behavior is claimed as tested **inside** the Rust Core; the
  experiments were native C harnesses under `%TEMP%`.
- File identity is asserted as *evidence*, never as *authorization*.
- TOCTOU is **not** closed by this design.
- `application_id`/`system_id` are **not** treated as security identity.

---

## 9. Verdict

| Item | Status |
|---|---|
| Identity strategy (Routes A-D compared) | PASS (comparison complete) |
| Feasibility evidence (file id, final path, locking) | PASS — I1-I5 executed with exit codes |
| Route feasible with `unsafe_code = "forbid"` unchanged | **FAIL / BLOCKED** — all routes need FFI |
| TOCTOU closure | **BLOCKED** — requires Route D |
| Recommended route | B (adapter crate) now; D later for TOCTOU |

**B4 Database Identity Implementation Readiness: BLOCKED** pending lint +
dependency authorization.

---

## 10. B1.1 correction (supersedes the absolute claims above)

`FACT` — caller-side `unsafe` is **not** universally required for identity
evidence:

- `file-id` 0.2.3 (MIT OR Apache-2.0, rust-version 1.77, internal `windows-sys`
  FFI, safe public API) compiled under `#![forbid(unsafe_code)]` in
  `%TEMP%\aether-b1.1-exp\safe-abstractions`;
  `file_id_equal_after_recreate=false`.
- `same-file` 1.0.6 (Unlicense/MIT, safe public API) compiled under
  `#![forbid(unsafe_code)]`; `same_file_equal_after_recreate=false`.
- The database file can be identified by a caller-safe path-based identity API;
  this is **evidence**, not authorization.

Still blocked:

- `FACT` — `rusqlite::Connection::handle()` is `pub unsafe fn`
  (`rusqlite-0.43.0/src/lib.rs:976`); every open API is path-based; no safe
  VFS is exposed. Binding identity to the **actual SQLite handle** is not
  possible with the current safe API.
- TOCTOU is **not** closed by any safe path-based wrapper.

**Corrected verdict:** B4a (safe identity evidence) is **READY FOR DEPENDENCY
AUTHORIZATION**; B4b (handle-bound identity / TOCTOU) remains **BLOCKED**.
