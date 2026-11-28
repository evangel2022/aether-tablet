/**
 * P0-4B: readiness probe for Playwright's `webServer`.
 *
 * Playwright's built-in `url` probe issues a plain GET with no `Origin`, which
 * the Host correctly rejects with 403 (`origin_allowed(None) == false`), so the
 * built-in probe would never report ready.
 *
 * This script performs the same *real* request a browser would: it sends the
 * allowlisted `Origin` and a `Sec-Fetch-Site: same-origin`, then requires the
 * documented health body. Nothing is bypassed — if the Host rejected the real
 * browser origin this probe would fail too.
 *
 * Exit 0 when ready, non-zero otherwise (Playwright treats that as "not ready").
 */
const PORT = process.env.P04B_CORE_PORT ?? '48712';
const ORIGIN = 'http://127.0.0.1:4173';
const TIMEOUT_MS = 45_000;

const deadline = Date.now() + TIMEOUT_MS;

async function attempt() {
  const res = await fetch(`http://127.0.0.1:${PORT}/api/v1/health`, {
    headers: { Origin: ORIGIN, 'Sec-Fetch-Site': 'same-origin' },
  });
  if (!res.ok) throw new Error(`health returned ${res.status}`);
  const body = await res.json();
  if (body?.status !== 'ready') throw new Error(`unexpected health body: ${JSON.stringify(body)}`);
  return body;
}

for (;;) {
  try {
    const body = await attempt();
    console.log(`P04B host ready: ${JSON.stringify(body)}`);
    process.exit(0);
  } catch (error) {
    if (Date.now() > deadline) {
      console.error(`P04B host not ready: ${error.message}`);
      process.exit(1);
    }
    await new Promise((r) => setTimeout(r, 250));
  }
}
