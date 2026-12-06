# Screenshot publication audit

Audit performed for the Aether Tablet 0.1.0 source release.

## Scope

80 PNG files under `docs/screenshots/` (plus one `capture-metrics.json`), captured 2026-11-20 from
UI 1.2. They are already tracked in `HEAD` and therefore already public. This audit records what
they contain, not a decision to publish them.

## Findings

Every image was reviewed. Results by group:

| Group | Files | What is visible | Verdict |
| --- | ---: | --- | --- |
| `ui-1.2/zh/page-*.png`, `ui-1.2/en/page-*.png` | 32 | Demo-data UI: page titles, demo task names, demo file names, appearance settings | **No sensitive content.** Demo fixtures only — the app labelled everything "演示数据" / "demo data". |
| `ui-1.2/*/overlay-*.png` | 6 | Command centre, notifications, user menu overlays | **No sensitive content.** The user menu shows "本地用户" (local user), no personal name. |
| `ui-1.2/*/window-*.png` | 16 | Notes, weather, files, command windows | **No sensitive content.** |
| `ui-1.2/*/command-*.png` | 5 | Command plan, task-added state | **No sensitive content.** |
| `ui-1.2/*/windows-desktop-*.png` | 5 | Desktop surface | **No sensitive content.** Wallpaper is a generated gradient, not a user's photo. |
| `ui-1.1/{,after/,before/}` | 14 | Before/after UI comparisons | **No sensitive content.** |
| Root (`command-center`, `home-full-hd`, `windows-dark`) | 3 | Early UI captures | **No sensitive content.** |
| `ui-1.2/capture-metrics.json` | 1 | Capture metadata: `baseUrl` is `http://127.0.0.1:5173/`, viewport sizes, layout metrics | **No sensitive content.** A loopback dev URL, not a user path. |

## Checks performed

| Check | Result |
| --- | --- |
| Third-party UI / trademarks | None. Every pixel is Aether Tablet's own interface. |
| Third-party imagery, icons, fonts | Icons are rendered from `lucide-react` (ISC) and project-owned SVG. The only font is Inter (OFL-1.1), see `THIRD-PARTY-NOTICES.md`. No stock photography. |
| Personal information | None found. No names, emails, avatars of real people. |
| API keys / tokens / passwords | None. The settings screenshot shows only appearance options, no provider section. |
| Local file paths | None. No `C:\Users\...` or `D:\...` appears in any capture. |
| User data / real filenames | None. File names shown are demo fixtures ("调研", "路线图.md", "Q4 规划笔记.md"). |
| Unlicensed third-party material | None identified. |

## Caveat

These captures predate the 0.1.0 feature set (local identity, real artifacts). They show the
demo-data UI and are **not** a depiction of what 0.1.0 does. They are kept because they are already
published and because the documented UI structure is largely unchanged; the current-release captures
live in `docs/assets/oss-launch/screenshots/` and are described in
`docs/assets/oss-launch/README-AUDIT.md`.

## Decision

**All 80 remain published.** Nothing is excluded, nothing is deleted from disk.

If you would rather retire the demo-era captures, that is a `git rm` operation requiring separate
authorization — the same one that covers the 91 internal architecture reports.