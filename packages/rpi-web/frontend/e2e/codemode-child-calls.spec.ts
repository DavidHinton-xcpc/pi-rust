import { expect, test, type Page } from "@playwright/test";

// `codemode` is the official Code Mode extension's registered tool name, but
// the workspace only offered child inspection for a tool literally called
// `program`, so the feature could never appear. The core child query is mocked
// as unsupported on purpose: the affordance must exist before any read happens.
const sessionId = "session-codemode";

async function mockProgram(page: Page, toolName: string) {
  await page.addInitScript(() =>
    localStorage.setItem("rpi-web-language", "en"),
  );
  await page.route("**/api/v1/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    const json = (data: unknown) => route.fulfill({ json: data });
    const response = (data: unknown, command = "mock") =>
      json({ type: "response", command, success: true, data });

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
          "get_queue",
          "get_tool_program_children",
          "get_tool_program_child_phases",
          "get_tool_program_child_body",
        ],
        supportedActions: [],
        parityComplete: false,
      });
    if (path === "/api/v1/projects")
      return json({
        projects: [{ id: "p", name: "code", path: "/workspace/code" }],
        defaultProjectId: "p",
        projectsRoot: "/workspace",
      });
    if (path === "/api/v1/sessions" && request.method() === "GET")
      return json({
        sessions: [
          {
            sessionId,
            projectId: "p",
            title: "Code Mode",
            tags: [],
            status: "ready",
            createdAt: 1_800_000_000_000,
            updatedAt: 1_800_000_000_000,
            lastSeq: 9,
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
        lastSeq: 9,
        events: [],
        messages: [
          {
            role: "assistant",
            content: [
              {
                type: "toolCall",
                id: "code-1",
                name: toolName,
                arguments: { code: "return tools.read({})" },
              },
            ],
          },
          {
            role: "toolResult",
            toolCallId: "code-1",
            toolName,
            content: [{ type: "text", text: "read result" }],
          },
        ],
      });
    if (/^\/api\/v1\/sessions\/[^/]+\/events/.test(path))
      return route.fulfill({
        contentType: "text/event-stream",
        body: 'event: ready\ndata: {"type":"ready"}\n\n',
      });
    if (/^\/api\/v1\/sessions\/[^/]+\/commands$/.test(path)) {
      const body = request.postDataJSON() as Record<string, any>;
      if (body.type === "get_state")
        return response(
          {
            sessionId,
            leafId: "leaf",
            queue: { steeringCount: 0, followUpCount: 0 },
            stats: {
              messageCount: 0,
              cachedTokens: 0,
              uncancelledTokens: 0,
              totalTokens: 0,
              costTotal: 0,
            },
          },
          "get_state",
        );
      return response({}, String(body.type ?? "unknown"));
    }
    if (path.includes("/tool-program/"))
      return route.fulfill({
        status: 501,
        json: { error: "tool program queries unsupported" },
      });
    return json({});
  });
}

for (const toolName of ["codemode", "program"]) {
  test(`${toolName} advertises child inspection without running anything`, async ({
    page,
  }) => {
    await mockProgram(page, toolName);
    await page.goto(`/?session=${sessionId}`);
    const section = page.locator('[data-parent-tool-call-id="code-1"]');
    await expect(section).toBeVisible();
    await expect(
      section.getByRole("button", { name: "Inspect child calls" }),
    ).toBeVisible();
  });
}

test("an ordinary tool never advertises child inspection", async ({ page }) => {
  await mockProgram(page, "read");
  await page.goto(`/?session=${sessionId}`);
  await expect(
    page.getByRole("button", { name: "Inspect child calls" }),
  ).toHaveCount(0);
});
