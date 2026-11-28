/**
 * P0-4B-R1: security checks against the REAL Host, from a real browser.
 *
 * IMPORTANT BOUNDARY (measured, not assumed):
 * `Origin` and `Sec-Fetch-Site` are *forbidden request headers* in the Fetch
 * spec. A page cannot set or remove them — the browser silently drops the
 * attempt and sends its own values:
 *
 *   page tried:  Origin: http://evil.example   Sec-Fetch-Site: cross-site
 *   Host saw :  Origin: <absent>               Sec-Fetch-Site: same-origin
 *
 * A browser test can therefore only exercise the shapes a browser actually
 * produces. The rejection branches for forged / absent / cross-site values are
 * covered at the HTTP level in `crates/aether-host/tests/cp2b2_http.rs`
 * (`s1_*`, `b2_*`), where arbitrary raw requests can be written.
 *
 * One session, many checks: the Host rate-limits `/api/v1/bootstrap` to 5 per
 * minute process-wide. The token is obtained once and reused; the limit stays
 * in force and is never bypassed.
 */
import { expect, test } from '@playwright/test';

const PAGE_ORIGIN = 'http://127.0.0.1:4173';

test.describe.configure({ mode: 'serial' });

test('P0-4B-R1 security: auth, origin gate, and token hygiene', async ({ page }) => {
  await page.addInitScript(() => {
    window.localStorage.removeItem('aether.demo.tasks.v1');
  });
  await page.goto(`${PAGE_ORIGIN}/`, { waitUntil: 'domcontentloaded' });

  /* ---- R1-SEC-01: unauthenticated GET is rejected ---- */
  const anonGet = await page.evaluate(async () => {
    const res = await fetch('/api/v1/tasks');
    return { status: res.status, body: await res.text() };
  });
  expect(anonGet.status).toBe(401);
  expect(anonGet.body).toContain('UNAUTHORIZED');

  /* ---- R1-SEC-02: unauthenticated HEAD is rejected ---- */
  const anonHead = await page.evaluate(async () => {
    const res = await fetch('/api/v1/tasks', { method: 'HEAD' });
    return { status: res.status };
  });
  expect(anonHead.status).toBe(401);

  /* ---- R1-SEC-08: a write without a token is rejected ---- */
  // Proves "Origin gate passed" is not "authenticated".
  const anonPost = await page.evaluate(async () => {
    const res = await fetch('/api/v1/tasks', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        task_id: 'sec-should-not-exist',
        run_id: 'run-sec',
        agent_id: 'agent-sec',
        title: 'must not be created',
        idempotency_key: 'sec-k1',
        request_id: 'sec-req1',
      }),
    });
    return { status: res.status, body: await res.text() };
  });
  expect(anonPost.status).toBe(401);
  expect(anonPost.body).toContain('UNAUTHORIZED');

  /* ---- Obtain the session token once ---- */
  const bootstrap = await page.evaluate(async () => {
    const res = await fetch('/api/v1/bootstrap', { method: 'POST' });
    const body = (await res.json()) as { session_token?: string };
    return { status: res.status, token: body.session_token ?? '' };
  });
  expect(bootstrap.status).toBe(200);
  const token = bootstrap.token;
  expect(token.length).toBeGreaterThan(20);

  /* ---- R1-SEC-07: the token never appears in the URL ---- */
  expect(page.url()).not.toContain(token);
  expect(page.url()).toContain(PAGE_ORIGIN);

  /* ---- R1-SEC-03: authenticated same-origin GET is admitted ---- */
  // The browser sends NO Origin on a same-origin GET; before P0-4B-S1 the Host
  // rejected that shape outright, so no browser read was possible.
  const authedGet = await page.evaluate(async (authToken) => {
    const res = await fetch('/api/v1/tasks', {
      headers: { Authorization: `Bearer ${authToken}` },
    });
    return { status: res.status, body: await res.text() };
  }, token);
  expect(authedGet.status).toBe(200);
  expect(authedGet.body).toContain('items');

  /* ---- R1-SEC-04: authenticated same-origin HEAD is admitted (not 403) ---- */
  const authedHead = await page.evaluate(async (authToken) => {
    const res = await fetch('/api/v1/tasks', {
      method: 'HEAD',
      headers: { Authorization: `Bearer ${authToken}` },
    });
    return { status: res.status };
  }, token);
  // HEAD has no route, so the router answers 404. What matters is that the
  // Origin gate admitted it rather than rejecting with 403.
  expect(authedHead.status).not.toBe(403);

  /* ---- R1-SEC-06: forged headers are dropped by the browser ---- */
  // The attempt to send a cross-site signal never reaches the Host, so the
  // genuine same-origin request succeeds. This is not a Host weakness: the Host
  // never saw a forged header. The rejection path is tested at HTTP level.
  const forged = await page.evaluate(async (authToken) => {
    const res = await fetch('/api/v1/tasks', {
      headers: {
        Authorization: `Bearer ${authToken}`,
        'Sec-Fetch-Site': 'cross-site',
        Origin: 'http://evil.example',
      },
    });
    return { status: res.status };
  }, token);
  expect(forged.status).toBe(200);
});
