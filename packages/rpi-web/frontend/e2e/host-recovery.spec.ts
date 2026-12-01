import { test as base, expect, type Page, type Request, type Route } from "@playwright/test";

// The bridge retires an idle native host but keeps its registry entry, so a
// session can still be listed while every `/commands` call answers 404 until it
// is reopened. These tests pin the client's recovery contract with no real host.
const A = "reaped-a";
type Json = Record<string, unknown>;
type Call = { id: string; kind: string; ordinal: number; request: Request };

function snapshot(id: string): Json {
  return {
    sessionId: id,
    status: "ready",
    lastSeq: 3,
    messages: [{ role: "user", entryId: `${id}-question`, content: "Hello" }],
    events: [],
    total: 1,
    truncated: false,
    hasMore: false,
    firstId: `${id}-question`,
    lastId: `${id}-question`,
    leafId: `${id}-leaf`,
    pendingResume: false,
    pendingDialogs: [],
  };
}

function state(id: string): Json {
  return {
    sessionId: id,
    modelId: `${id}-model`,
    provider: "offline",
    thinkingLevel: "off",
    activeOperation: null,
    activeTools: [],
    queue: { steeringCount: 0, followUpCount: 0 },
  };
}

const commands = [
  "get_state",
  "get_messages",
  "get_queue",
  "get_stats",
  "get_history",
  "get_auth_status",
  "get_available_models",
  "get_available_thinking_levels",
  "set_model",
  "prompt",
];

/** Models a host that has been reaped: commands 404 until `/open` revives it. */
class ReapedHost {
  calls: Call[] = [];
  streamClosers: Array<() => void> = [];
  live = false;
  eventEpoch?: string;
  replaceOnSubscribe?: string;
  terminalOnSubscribe = false;
  terminalGapOnSubscribe = false;
  terminalWhileReading = false;
  releaseSnapshot?: () => void;
  /** Fail the first `open` too, to prove a deleted session is not resurrected. */
  openFails = false;

  count(kind: string) {
    return this.calls.filter((call) => call.kind === kind).length;
  }

  kinds() {
    return this.calls.map((call) => call.kind);
  }

  async install(page: Page) {
    await page.addInitScript(() => localStorage.setItem("rpi-web-language", "en"));
    await page.route("**/api/v1/**", async (route: Route) => {
      const request = route.request();
      const path = new URL(request.url()).pathname;
      const session = {
        sessionId: A,
        projectId: "reaped-project",
        title: "Reaped session",
        status: this.live ? "ready" : "offline",
        createdAt: 1_800_000_000_000,
        updatedAt: 1_800_000_000_100,
        lastSeq: 3,
        error: null,
        latestSettlement: null,
        pinned: false,
        archived: false,
      };
      if (path === "/api/v1/auth")
        return route.fulfill({ json: { required: false, authenticated: true } });
      if (path === "/api/v1/capabilities")
        return route.fulfill({
          json: {
            protocol: "rpi",
            supportedCommands: commands,
            supportedActions: [
              "projects",
              "session_metadata",
              "history",
              "queue",
              "stats",
              "provider_auth",
            ],
            parityComplete: false,
          },
        });
      if (path === "/api/v1/projects")
        return route.fulfill({
          json: {
            projects: [
              {
                id: "reaped-project",
                name: "Reaped project",
                path: "/mock/reaped",
                archived: false,
              },
            ],
            defaultProjectId: "reaped-project",
            projectsRoot: "/mock",
          },
        });
      if (path === "/api/v1/sessions" && request.method() === "GET")
        return route.fulfill({ json: { sessions: [session] } });

      const match = path.match(/^\/api\/v1\/sessions\/([^/]+)\/(open|snapshot|commands|events)$/);
      if (!match) return route.fulfill({ status: 404, json: { error: "unexpected" } });
      const kind = match[2] === "commands"
        ? String((request.postDataJSON() as Json).type)
        : match[2];
      this.calls.push({ id: A, kind, ordinal: this.count(kind) + 1, request });

      if (kind === "open") {
        if (this.openFails)
          return route.fulfill({
            status: 404,
            json: { error: "unknown session", code: "session_not_found" },
          });
        this.live = true;
        return route.fulfill({ json: session });
      }
      if (kind === "events") {
        if (this.replaceOnSubscribe) {
          this.eventEpoch = this.replaceOnSubscribe;
          this.replaceOnSubscribe = undefined;
        }
        const epoch = new URL(request.url()).searchParams.get("eventEpoch");
        if (epoch && epoch !== this.eventEpoch) {
          return route.fulfill({
            contentType: "text/event-stream",
            body: 'event: resync_required\ndata: {"type":"resync_required"}\n\n',
          });
        }
        if (this.terminalWhileReading) {
          return route.fulfill({
            contentType: "text/event-stream",
            body: 'retry: 60000\nevent: agent_start\nid: 4\ndata: {"type":"agent_start"}\n\n',
          });
        }
        if (this.terminalGapOnSubscribe) {
          this.terminalGapOnSubscribe = false;
          return route.fulfill({
            contentType: "text/event-stream",
            body: 'event: resync_required\ndata: {"type":"resync_required","terminal":true}\n\nevent: host_closed\nid: 6\ndata: {"type":"host_closed"}\n\n',
          });
        }
        if (this.terminalOnSubscribe) {
          return route.fulfill({
            contentType: "text/event-stream",
            body: 'event: host_closed\nid: 4\ndata: {"type":"host_closed"}\n\n',
          });
        }
        // Hold the stream open like a real host. Closing it here would make
        // EventSource reconnect immediately and mask the recovery behaviour.
        // Keep the response pending so EventSource stays connected, exactly like
        // a live host that has nothing to replay yet.
        await new Promise<void>((resolve) => {
          const close = () => resolve();
          this.streamClosers.push(close);
          route.request().frame()?.page()?.once("close", close);
          setTimeout(close, 25_000);
        });
        return route.fulfill({
          contentType: "text/event-stream",
          body: "retry: 60000\n\n",
        }).catch(() => undefined);
      }
      if (!this.live)
        return route.fulfill({ status: 404, json: { error: "session not found" } });
      if (kind === "snapshot") {
        if (this.terminalWhileReading && this.count("snapshot") > 1) {
          await new Promise<void>((resolve) => {
            this.releaseSnapshot = resolve;
          });
          return route.fulfill({ status: 503, json: { error: "host closed" } })
            .catch(() => undefined);
        }
        return route.fulfill({
          json: { ...snapshot(A), eventEpoch: this.eventEpoch },
        });
      }
      const data: Record<string, unknown> = {
        get_state: state(A),
        get_queue: { items: [], count: 0 },
        get_stats: { messageCount: 1, totalTokens: 1, cachedTokens: 0, uncachedTokens: 1, costTotal: 0 },
        get_history: { records: [], total: 0, limit: 40, hasMore: false, openOperations: [] },
        get_auth_status: { providers: [] },
        get_available_models: { models: [{ id: `${A}-model`, name: "Catalog", provider: "offline" }] },
        get_available_thinking_levels: { levels: ["off", "high"] },
        prompt: { accepted: true },
      };
      return route.fulfill({
        json: { type: "response", command: kind, success: true, data: data[kind] },
      });
    });
  }
}

const test = base.extend<{ host: ReapedHost }>({
  // eslint-disable-next-line no-empty-pattern
  host: async ({}, use) => {
    await use(new ReapedHost());
  },
  page: async ({ page, host }, use) => {
    await host.install(page);
    await use(page);
  },
});

test("a replacement host with the same sequence triggers a fresh snapshot", async ({
  page,
  host,
}) => {
  const original = "11111111-1111-4111-8111-111111111111";
  const replacement = "22222222-2222-4222-8222-222222222222";
  host.eventEpoch = original;
  host.replaceOnSubscribe = replacement;

  await page.goto("/");
  await expect
    .poll(() =>
      host.calls
        .filter((call) => call.kind === "events")
        .slice(0, 2)
        .map((call) => {
          const query = new URL(call.request.url()).searchParams;
          return [query.get("after"), query.get("eventEpoch")];
        }),
    )
    .toEqual([
      ["3", original],
      ["3", replacement],
    ]);
  await expect.poll(() => host.count("snapshot")).toBeGreaterThanOrEqual(2);
});

test("a terminal native event closes the browser EventSource", async ({
  page,
  host,
}) => {
  host.terminalOnSubscribe = true;
  await page.addInitScript(() => {
    class TrackedEventSource extends EventSource {
      private terminal = false;
      constructor(url: string | URL, init?: EventSourceInit) {
        super(url, init);
        this.addEventListener("host_closed", () => {
          this.terminal = true;
        });
      }
      close() {
        if (this.terminal)
          document.documentElement.dataset.terminalEventSourceClosed = "true";
        super.close();
      }
    }
    globalThis.EventSource = TrackedEventSource;
  });
  await page.goto("/");
  await expect(page.locator("html")).toHaveAttribute(
    "data-terminal-event-source-closed",
    "true",
  );
  expect(host.count("events")).toBe(1);
});

test("a replay gap on a terminal host does not reopen it", async ({
  page,
  host,
}) => {
  host.terminalGapOnSubscribe = true;
  await page.goto("/");
  await expect
    .poll(async () => ({
      status: (await page.locator(".connection").textContent())?.trim(),
      opens: host.count("open"),
      streams: host.count("events"),
    }))
    .toEqual({ status: "closed", opens: 1, streams: 1 });
});

test("a terminal frame stops an in-flight snapshot from reopening the host", async ({
  page,
  host,
}) => {
  host.terminalWhileReading = true;
  await page.addInitScript(() => {
    class RecoveryEventSource extends EventSource {
      constructor(url: string | URL, init?: EventSourceInit) {
        super(url, init);
        document.addEventListener("test-close-native-host", () => {
          this.dispatchEvent(
            new MessageEvent("host_closed", {
              data: JSON.stringify({ type: "host_closed" }),
              lastEventId: "5",
            }),
          );
        }, { once: true });
      }
    }
    globalThis.EventSource = RecoveryEventSource;
  });

  try {
    await page.goto("/");
    await expect.poll(() => Boolean(host.releaseSnapshot)).toBe(true);
    await page.evaluate(() =>
      document.dispatchEvent(new Event("test-close-native-host")),
    );
    await expect(page.locator(".connection")).toHaveText("closed");
    expect(host.count("open")).toBe(1);
  } finally {
    host.releaseSnapshot?.();
  }
});

test("a directory read reopens the retired host instead of failing", async ({ page, host }) => {
  await page.goto("/");
  await expect(page.getByText("Reaped session").first()).toBeVisible();
  // The initial open revives the host, which is the pre-existing behaviour.
  await expect.poll(() => host.count("open")).toBeGreaterThan(0);
  await expect.poll(() => host.count("get_state")).toBeGreaterThan(0);
});

test("prompt is never replayed on a retired host", async ({ page, host }) => {
  await page.goto("/");
  await expect.poll(() => host.count("get_state")).toBeGreaterThan(0);
  host.live = false;
  host.calls.length = 0;

  const composer = page.locator(".composer textarea");
  await composer.fill("do not duplicate me");
  await composer.press("Enter");

  // The client reopens the retired host and delivers the message exactly once.
  // Replaying `prompt` would append a duplicate, so the count is the contract.
  await expect
    .poll(() => host.calls.filter((call) => call.kind === "prompt").length, { timeout: 15_000 })
    .toBe(1);
  await expect.poll(() => host.live).toBeTruthy();
});

test("a stream that keeps failing stops retrying and reports the session", async ({ page, host }) => {
  await page.goto("/");
  await expect.poll(() => host.count("get_state")).toBeGreaterThan(0);
  // A deleted session cannot be reopened: `/open` answers 404 every time.
  host.live = false;
  host.openFails = true;
  host.calls.length = 0;

  const composer = page.locator(".composer textarea");
  await composer.fill("this session is gone");
  await composer.press("Enter");

  // Recovery stays bounded instead of spinning open/snapshot/events forever,
  // and the surface reports the real reason the message was not delivered.
  await expect
    .poll(() => host.count("open"), { timeout: 20_000 })
    .toBeLessThanOrEqual(6);
  await expect(page.getByText("session not found")).toBeVisible();
});

const missingProject = "session project is no longer configured";

test("each connection error is shown once across retries, recovery, and reload", async ({
  page,
  host,
}) => {
  let failure = missingProject;
  let retired = false;
  let failedOpens = 0;
  await page.route(`**/api/v1/sessions/${A}/open`, (route) => {
    if (!failure) return route.fallback();
    failedOpens++;
    return route.fulfill({ status: 400, json: { error: failure } });
  });
  await page.route(`**/api/v1/sessions/${A}`, (route) =>
    route.fulfill({ json: { status: retired ? "offline" : "ready" } }),
  );
  // A deep link can explicitly open a session whose project is missing.
  await page.route("**/api/v1/projects", (route) =>
    route.fulfill({ json: { projects: [], defaultProjectId: "" } }),
  );
  await page.goto(`/?session=${A}`);

  const banner = page.locator(".error-banner");
  const detail = banner.getByRole("alert");
  const retry = page.getByRole("button", { name: "Retry connection" });
  await expect(detail).toHaveText(missingProject);
  await retry.click();
  await expect.poll(() => failedOpens).toBe(2);
  await expect(banner).toContainText("Connection failed");
  await expect(detail).toHaveCount(0);

  failure = "Host startup failed";
  await retry.click();
  await expect(detail).toHaveText(failure);
  await banner.getByRole("button", { name: "Dismiss" }).click();
  await expect(detail).toHaveCount(0);
  await expect(retry).toBeVisible();
  await retry.click();
  await expect.poll(() => failedOpens).toBe(4);
  await expect(banner).toContainText("Connection failed");
  await expect(detail).toHaveCount(0);

  failure = "";
  await retry.click();
  await expect(banner).toHaveCount(0);
  await expect.poll(() => host.streamClosers.length).toBe(1);

  retired = true;
  failure = missingProject;
  host.streamClosers[0]();
  await expect.poll(() => failedOpens).toBe(5);
  await expect(banner).toContainText("Connection failed");
  await expect(detail).toHaveCount(0);

  await page.reload();
  await expect.poll(() => failedOpens).toBe(6);
  await expect(banner).toContainText("Connection failed");
  await expect(detail).toHaveCount(0);
  await expect(retry).toBeVisible();
});

test("each session shows the same connection error once in an open page", async ({
  page,
}) => {
  const B = "reaped-b";
  const sessionFields = {
    createdAt: 1_800_000_000_000,
    updatedAt: 1_800_000_000_100,
    lastSeq: 0,
    error: null,
    latestSettlement: null,
    pinned: false,
    archived: false,
    projectId: "reaped-project",
    status: "offline",
  };
  await page.route("**/api/v1/sessions", (route) =>
    route.fulfill({
      json: {
        sessions: [
          { ...sessionFields, sessionId: A, title: "First fixture session" },
          { ...sessionFields, sessionId: B, title: "Second fixture session" },
        ],
      },
    }),
  );

  const failed: string[] = [];
  for (const id of [A, B]) {
    await page.route(`**/api/v1/sessions/${id}/open`, (route) => {
      failed.push(id);
      return route.fulfill({ status: 400, json: { error: missingProject } });
    });
    await page.route(`**/api/v1/sessions/${id}`, (route) =>
      route.fulfill({ json: { status: "offline" } }),
    );
  }
  await page.goto(`/?session=${A}`);
  const detail = page.locator(".error-banner").getByRole("alert");
  await expect(detail).toHaveText(missingProject);
  await page.getByText("Second fixture session", { exact: true }).first().click();
  await expect.poll(() => failed).toEqual([A, B]);
  await expect(detail).toHaveText(missingProject);
});
