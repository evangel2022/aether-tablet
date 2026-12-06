# Aether Tablet — OSS Launch Assets

Real product screenshots captured from the running desktop application.
No mockups, no stock imagery, no fabricated UI.

## Screenshots

| File | What it shows |
| --- | --- |
| `screenshots/02-chat-interface.png` | The chat surface after a real DeepSeek request. The answer arrived on its own — the client never called a delivery endpoint. |
| `screenshots/04-task-management.png` | The task list with five real executions, all completed. |
| `screenshots/05-artifacts.png` | A file the agent produced (`sales.csv`, 30 bytes) sitting in the conversation with open and download actions. |

## Animated workflow

`aether-agent-workflow.gif` — 960×606, 6 frames, 19.2 s.

The frames are consecutive captures of one real session: an empty chat, a typed
request, the send, and the answer appearing in place. Nothing is composited;
the only edit is that each captured state is held for 3.2 s, because the real
exchange finishes in about 1.5 s — too fast to read at native speed.

## Social preview

`github-social-preview.png` — 1200×630, GitHub's recommended size for a
repository's link preview.

## What these assets do *not* show

Two delivery states have verified data paths but no verified GUI capture yet, so
they are intentionally absent rather than illustrated:

- **Failed execution** — the failure message is written to the chat, but steering
  the running desktop app at a failing provider is not currently possible.
- **Truncated (partial) answer** — the truncation notice is written to the chat,
  but the sampled prompts never hit the model's output cap.

## Regenerating

The screenshots were captured from a build whose chat surface renders real Host
data. A build with placeholder content will not reproduce them.
