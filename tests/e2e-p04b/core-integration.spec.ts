/**
 * P0-4B-R1: real-browser Core integration E2E.
 *
 * Everything here is a real user path in a real Edge browser against a real
 * Rust Host process over real HTTP:
 *
 *   page (http://127.0.0.1:4173)
 *     -> same-origin /api/*  (Vite preview proxy; Host header rewritten only)
 *     -> Rust Host (127.0.0.1:48712)  [Origin / Fetch Metadata / Bearer all live]
 *     -> SQLite in an isolated temp dir
 *
 * What is NOT faked:
 * - No route interception, no `page.route`, no mock backend.
 * - No injected business headers: the browser produces its own `Origin` (POST),
 *   its own absence of `Origin` (same-origin GET/HEAD), and `Sec-Fetch-Site`;
 *   the proxy forwards them untouched.
 * - Only page *state* is seeded (`localStorage`), because Core mode is a
 *   build-time selection (`VITE_TASK_BACKEND=core` when `dist` is built) and the
 *   demo store must be empty so no demo task can be mistaken for a Core task.
 *
 * Why the flows share one `test`:
 * The Host rate-limits `/api/v1/bootstrap` to 5 per minute for the whole
 * process (`crates/aether-host/src/http_api/security.rs`). The app bootstraps
 * once per page load, so a fresh page per assertion would exhaust that budget
 * and measure the limiter instead of the product. Each step is a real,
 * separately-asserted UI interaction; they simply run in one page session, which
 * is also how a user actually works. The limit is left in force.
 */
import { expect, test, type Page } from '@playwright/test';

const PAGE_ORIGIN = 'http://127.0.0.1:4173';

interface ContractTask {
  task_id: string;
  run_id: string;
  agent_id: string;
  title: string;
  status: string;
  revision: number;
  provenance: { kind: string; provider_id: string };
  created_at_ms: number;
  updated_at_ms: number;
}

interface TaskListPage {
  items: ContractTask[];
  total: number;
  has_more: boolean;
  system_revision: number;
}

/** Remove the demo task store so only Host data can be displayed. */
async function seedEmptyDemoStore(page: Page) {
  await page.addInitScript(() => {
    window.localStorage.removeItem('aether.demo.tasks.v1');
  });
}

test.describe.configure({ mode: 'serial' });

test('P0-4B-R1 Core flows: load, bootstrap, create, list, detail, refresh', async ({ page }) => {
  const consoleErrors: string[] = [];
  page.on('console', (message) => {
    if (message.type() === 'error') consoleErrors.push(message.text());
  });
  page.on('pageerror', (error) => consoleErrors.push(`pageerror: ${error.message}`));

  // Record the real request/response pairs the app produces.
  const api: Array<{ method: string; path: string; status: number; body: string }> = [];
  page.on('response', async (response) => {
    const url = new URL(response.url());
    if (!url.pathname.startsWith('/api/')) return;
    let body = '';
    try {
      body = await response.text();
    } catch {
      /* body unavailable */
    }
    api.push({
      method: response.request().method(),
      path: url.pathname,
      status: response.status(),
      body,
    });
  });

  await seedEmptyDemoStore(page);

  /* ---------------- E2E-01: page loads in Core mode ---------------- */
  await page.goto(`${PAGE_ORIGIN}/`, { waitUntil: 'domcontentloaded' });
  await expect(page.getByTestId('tasks-page')).toBeHidden(); // shell starts on Home
  await page.getByTestId('nav-tasks').click();
  await expect(page.getByTestId('tasks-page')).toBeVisible();
  expect(new URL(page.url()).origin).toBe(PAGE_ORIGIN);
  expect(consoleErrors, `console errors: ${consoleErrors.join(' | ')}`).toEqual([]);

  /* ---------------- E2E-02: bootstrap authenticates ---------------- */
  await page.getByTestId('tasks-refresh').click();
  await expect.poll(() => api.some((r) => r.path === '/api/v1/bootstrap')).toBe(true);
  const bootstrap = api.find((r) => r.path === '/api/v1/bootstrap')!;
  expect(bootstrap.status).toBe(200);
  const bootstrapBody = JSON.parse(bootstrap.body) as {
    session_token: string;
    token_type: string;
    api_version: number;
  };
  expect(bootstrapBody.token_type).toBe('Bearer');
  expect(bootstrapBody.session_token.length).toBeGreaterThan(20);

  // The token is never in the address bar and never in a URL.
  expect(page.url()).not.toContain(bootstrapBody.session_token);
  expect(api.every((r) => !r.path.includes(bootstrapBody.session_token))).toBe(true);

  /* ---------------- E2E-04a: list reads from the Host ---------------- */
  await expect.poll(() => api.filter((r) => r.path === '/api/v1/tasks' && r.method === 'GET').length)
    .toBeGreaterThan(0);
  const listResponse = api.filter((r) => r.path === '/api/v1/tasks' && r.method === 'GET').at(-1)!;
  expect(listResponse.status).toBe(200);
  const listBefore = JSON.parse(listResponse.body) as TaskListPage;
  expect(Array.isArray(listBefore.items)).toBe(true);
  // No backend error banner: the read really succeeded.
  await expect(page.getByTestId('tasks-backend-error')).toHaveCount(0);

  /* ---------------- E2E-03: create through the real dialog ---------------- */
  const uniqueTitle = `P0-4B-R1 task ${Date.now()}`;
  await page.getByTestId('tasks-new-plan').click();
  await expect(page.getByTestId('task-create-dialog')).toBeVisible();
  await page.getByTestId('task-create-title').fill(uniqueTitle);
  await page.getByTestId('task-create-agent').selectOption({ index: 1 });
  await page.getByTestId('task-create-submit').click();
  await expect(page.getByTestId('task-create-dialog')).toBeHidden({ timeout: 20_000 });

  await expect.poll(() => api.filter((r) => r.path === '/api/v1/tasks' && r.method === 'POST').length)
    .toBeGreaterThan(0);
  const createResponse = api.filter((r) => r.path === '/api/v1/tasks' && r.method === 'POST').at(-1)!;
  expect(createResponse.status).toBe(201);
  const envelope = JSON.parse(createResponse.body) as {
    outcome: string;
    final_result_known: boolean;
    replayed: boolean;
    task: ContractTask;
  };
  expect(envelope.outcome).toBe('committed');
  expect(envelope.task.title).toBe(uniqueTitle);
  expect(envelope.task.revision).toBe(1);
  const created = envelope.task;

  // The row rendered in the UI is the server task, by its server id.
  await expect(page.getByTestId(`task-row-${created.task_id}`)).toBeVisible();

  /* ---------------- E2E-04b: list contains the created task ---------------- */
  await page.getByTestId('tasks-refresh').click();
  await expect
    .poll(() => {
      const latest = api.filter((r) => r.path === '/api/v1/tasks' && r.method === 'GET').at(-1);
      if (!latest) return false;
      const page_ = JSON.parse(latest.body) as TaskListPage;
      return page_.items.some((item) => item.task_id === created.task_id);
    })
    .toBe(true);
  const listAfter = JSON.parse(
    api.filter((r) => r.path === '/api/v1/tasks' && r.method === 'GET').at(-1)!.body,
  ) as TaskListPage;
  const listed = listAfter.items.find((item) => item.task_id === created.task_id)!;
  expect(listed.title).toBe(created.title);
  expect(listed.status).toBe(created.status);
  expect(listed.revision).toBe(created.revision);

  // The UI renders exactly the Host's rows (no demo rows added).
  await expect(page.locator('[data-testid^="task-row-"]')).toHaveCount(listAfter.items.length);

  /* ---------------- E2E-05: detail is fetched from the Host ---------------- */
  const beforeDetail = api.length;
  await page.getByTestId(`task-row-${created.task_id}`).click();
  await expect(page.getByTestId('task-detail-sheet')).toBeVisible();
  await expect
    .poll(() => api.slice(beforeDetail).some((r) => r.path === `/api/v1/tasks/${created.task_id}`))
    .toBe(true);

  const detailResponse = api.find((r) => r.path === `/api/v1/tasks/${created.task_id}`)!;
  expect(detailResponse.status).toBe(200);
  const detail = JSON.parse(detailResponse.body) as ContractTask;

  // Contract fields match the create response exactly.
  expect(detail.task_id).toBe(created.task_id);
  expect(detail.revision).toBe(created.revision);
  expect(detail.status).toBe(created.status);
  expect(detail.provenance).toEqual(created.provenance);
  expect(detail.agent_id).toBe(created.agent_id);
  expect(detail.run_id).toBe(created.run_id);

  // The sheet displays the server's provenance and revision.
  const sheet = page.getByTestId('task-detail-sheet');
  await expect(sheet).toContainText(detail.provenance.provider_id);
  await expect(sheet).toContainText(`rev ${detail.revision}`);
  // Core mode shows no simulated-execution note.
  await expect(page.getByTestId('task-simulated-note')).toHaveCount(0);

  await page.getByTestId('task-close').click();
  await expect(page.getByTestId('task-detail-sheet')).toBeHidden();

  /* ---------------- E2E-06: refresh re-reads Host, no invented progress ---------------- */
  const beforeRefreshCount = api.filter(
    (r) => r.path === '/api/v1/tasks' && r.method === 'GET',
  ).length;
  await page.getByTestId('tasks-refresh').click();
  await expect
    .poll(() => api.filter((r) => r.path === '/api/v1/tasks' && r.method === 'GET').length)
    .toBeGreaterThan(beforeRefreshCount);

  const refreshed = JSON.parse(
    api.filter((r) => r.path === '/api/v1/tasks' && r.method === 'GET').at(-1)!.body,
  ) as TaskListPage;
  const refreshedTask = refreshed.items.find((item) => item.task_id === created.task_id)!;

  // Nothing advanced execution, so the Host state is unchanged.
  expect(refreshedTask.status).toBe(created.status);
  expect(refreshedTask.revision).toBe(created.revision);

  // No task was moved to running/completed by the UI.
  const allowedStatuses = new Set(refreshed.items.map((item) => item.status));
  expect(allowedStatuses.has('running')).toBe(false);
  expect(allowedStatuses.has('completed')).toBe(false);

  /* ---------------- E2E-07: no demo execution happened ---------------- */
  // Core mode refuses to drive execution: start is not offered as a working
  // action. If a start control exists, pressing it must not fabricate `running`.
  const startButton = page.getByTestId(`task-start-${created.task_id}`);
  if (await startButton.count()) {
    await startButton.click();
    const afterStart = JSON.parse(
      (
        await page.evaluate(async (id) => {
          const res = await fetch(`/api/v1/tasks/${id}`, { headers: { Accept: 'application/json' } });
          return JSON.stringify({ status: res.status });
        }, created.task_id)
      ),
    ) as { status: number };
    // The unauthenticated probe above is only used to confirm the Host is reachable;
    // the authoritative check is that the UI did not change the row's status.
    expect(afterStart.status).toBe(401);

    const rowText = (await page.getByTestId(`task-row-${created.task_id}`).innerText()).toLowerCase();
    expect(rowText).not.toContain('running');
  }

  // A demo task would carry the demo provider id; none may appear.
  for (const item of refreshed.items) {
    expect(item.provenance.provider_id).not.toBe('aether.tablet.demo');
  }
});
