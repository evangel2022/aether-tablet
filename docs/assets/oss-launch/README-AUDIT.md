# OSS launch asset audit

Audit performed for the Aether Tablet 0.1.0 source release.

## Scope

Six new files under `docs/assets/oss-launch/`, captured 2026-12-05 from a running 0.1.0 build. These
have not been published before.

## Per-file findings

| File | What is visible | Verdict |
| --- | --- | --- |
| `screenshots/02-chat-interface.png` | A conversation with the test prompt *"Reply with exactly this sentence and nothing else: auto delivery verified"* and the model's reply. | **Publishable.** The prompt is an engineering test string, not personal data. No credentials, paths or names. |
| `screenshots/04-task-management.png` | Task list with five completed test tasks (CSV/essay generation prompts). Rows show an agent name, revision, timestamp and a **`deepseek`** provider label. | **Publishable.** The prompts are test strings. The provider label discloses which vendor was used for the captures — public information (it is the documented default), not a secret. |
| `screenshots/05-artifacts.png` | A conversation delivering `sales.csv` (30 B, CSV, download button) plus an unrelated second prompt. | **Publishable.** The prompt is a test string. The artifact content is a three-line synthetic CSV. |
| `github-social-preview.png` | Brand card: product name, tagline, four capability bullets, an inset of the chat screenshot, and the repository URL. | **Publishable.** Project-owned artwork. |
| `aether-agent-workflow.gif` | Six-frame animation: empty conversation list, typed request, send, answer. | **Publishable.** Shows three "未命名对话" (untitled) entries, i.e. empty conversations. |
| `README.md` | Asset index describing the captures and stating what they do not show. | Publishable. |

## Checks performed

| Check | Result |
| --- | --- |
| Third-party UI / trademarks | None. Only Aether Tablet's own interface. |
| Third-party imagery / icons / fonts | Icons from `lucide-react` (ISC); Inter font (OFL-1.1); project-owned SVG mark. No stock imagery. |
| Personal information | None. No names, emails or avatars of real people. Conversations are titled "未命名对话". |
| API keys / tokens / passwords | None visible. The settings screen is not captured. |
| Local file paths | None. |
| User data / real filenames | Test content only: `sales.csv` (synthetic, three rows), `report.md`, essay/CSV prompts written for verification. |
| Unlicensed third-party material | None identified. |

## Decision

**All six are approved for publication.** They are new files added by this release and are listed in
`SOURCE-RELEASE-FILE-MANIFEST.md`.