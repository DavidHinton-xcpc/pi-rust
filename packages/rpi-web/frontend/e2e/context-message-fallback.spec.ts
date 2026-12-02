import { expect, test, type Page } from "@playwright/test";

// Hosts without a native context estimate (no `context` in get_state) still
// expose per-message usage; the footer must read the last assistant message
// instead of showing "—". The CH readout asserts the same per-message fallback
// already existed, so a context regression cannot hide behind a dead fixture.

const sessionId = "session-context";
const usage = {
  input: 20_000,
  output: 5_000,
  cacheRead: 0,
  cacheWrite: 0,
  totalTokens: 25_000,
  cost: { total: 0.05 },
};

async function mockHostWithoutContext(page: Page) {
  await page.route("**/api/v1/**", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const json = (data: unknown) => route.fulfill({ json: data });
    if (path === "/api/v1/auth")
      return json({ required: false, authenticated: true });
    if (path === "/api/v1/capabilities")
      return json({
        protocol: "rpi",
        version: "9.9.9",
        piCompatibilityTarget: "1.2.0",
        supportedCommands: [
          "get_state",
          "get_messages",
          "get_stats",
          "get_available_models",
          "get_available_thinking_levels",
        ],
        supportedActions: [],
        parityComplete: false,
      });
    if (path === "/api/v1/projects")
      return json({
        projects: [
          { id: "project-a", name: "pi-rust", path: "/workspace/pi-rust" },
        ],
        defaultProjectId: "project-a",
        projectsRoot: "/workspace/projects",
      });
    if (path === "/api/v1/sessions" && request.method() === "GET")
      return json({
        sessions: [
          {
            sessionId,
            projectId: "project-a",
            title: "Context session",
            tags: [],
            status: "ready",
            createdAt: 1_800_000_000_000,
            updatedAt: 1_800_000_000_000,
            lastSeq: 2,
            error: null,
            relation: null,
            parentSessionId: null,
            forkEntryId: null,
            latestSettlement: null,
          },
        ],
      });
    if (/^\/api\/v1\/sessions\/[^/]+\/snapshot$/.test(path))
      return json({
        sessionId,
        status: "ready",
        messages: [
          {
            role: "user",
            entryId: `${sessionId}-question`,
            content: "Question with a per-message usage estimate",
          },
          {
            role: "assistant",
            entryId: `${sessionId}-answer`,
            content: "Answer estimated from message usage",
            usage,
          },
        ],
        events: [],
        total: 2,
        truncated: false,
        lastSeq: 2,
        firstId: `${sessionId}-question`,
        lastId: `${sessionId}-answer`,
        leafId: `${sessionId}-answer`,
        pendingResume: false,
        pendingDialogs: [],
      });
    if (/^\/api\/v1\/sessions\/[^/]+\/events$/.test(path))
      return route.fulfill({
        contentType: "text/event-stream",
        body: 'event: ready\ndata: {"type":"ready"}\n\n',
      });
    if (/^\/api\/v1\/sessions\/[^/]+\/commands$/.test(path)) {
      const body = request.postDataJSON() as Record<string, unknown>;
      const command = String(body.type ?? "unknown");
      if (command === "get_state")
        return json({
          type: "response",
          command,
          success: true,
          // Deliberately omits `context`: this is the host shape the fallback
          // exists for. Stats stay zero so the per-message path engages.
          data: {
            sessionId,
            modelId: "ctx-model",
            provider: "offline",
            leafId: `${sessionId}-answer`,
            stats: {
              messageCount: 0,
              cachedTokens: 0,
              uncachedTokens: 0,
              totalTokens: 0,
              costTotal: 0,
            },
            queue: { steeringCount: 0, followUpCount: 0 },
          },
        });
      if (command === "get_available_models")
        return json({
          type: "response",
          command,
          success: true,
          data: {
            models: [
              {
                id: "ctx-model",
                name: "Context Model",
                provider: "offline",
                contextWindow: 128_000,
              },
            ],
          },
        });
      if (command === "get_stats")
        return json({
          type: "response",
          command,
          success: true,
          data: {
            messageCount: 0,
            cachedTokens: 0,
            uncachedTokens: 0,
            totalTokens: 0,
            costTotal: 0,
          },
        });
      return json({ type: "response", command, success: true, data: {} });
    }
    return json({});
  });
}

test("footer context falls back to the last assistant message usage", async ({
  page,
}) => {
  await mockHostWithoutContext(page);
  await page.goto(`/?session=${sessionId}`);

  const contextMetric = page
    .locator(".composer-metrics")
    .getByRole("strong")
    .filter({ hasText: /k$/ });
  await expect(contextMetric.first()).toBeVisible();
  // Per-message totalTokens (25k) over the model window (128k): 20%.
  await expect(contextMetric.first()).toHaveText("25k / 128k");
  await expect(contextMetric.first()).toBeVisible();
  const metric = page.locator(".composer-metric", { hasText: "25k / 128k" });
  await expect(metric).toHaveAttribute("title", expect.stringContaining("20%"));
  // The per-message fallback already covered CH; keep it asserted so the
  // context readout cannot regress while CH silently stops engaging.
  await expect(
    page.locator(".composer-metric", { hasText: "0%" }),
  ).toBeVisible();
});
