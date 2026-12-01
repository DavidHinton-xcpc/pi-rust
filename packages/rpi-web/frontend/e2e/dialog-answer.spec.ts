import { expect, test, type Page } from "@playwright/test";

// Dialog answers are a native contract, not a display detail: the permission
// gate, ask_user and the ACP/MCP bridges all read `answer.values` and match an
// option by its title. Rendering here is covered by dev-web.spec.ts; this file
// pins the exact payload sent to the host for the plugin-emitted shapes.
const sessionId = "session-dialog-answer";

type Fixture = { pendingDialog: unknown };

async function mockHost(page: Page, fixture: Fixture) {
  const commands: Array<Record<string, any>> = [];
  await page.addInitScript(() => {
    localStorage.setItem("rpi-web-language", "en");
  });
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
          "ui_dialog_response",
        ],
        supportedActions: [],
        parityComplete: false,
      });
    if (path === "/api/v1/projects")
      return json({
        projects: [{ id: "p", name: "dialogs", path: "/workspace/dialogs" }],
        defaultProjectId: "p",
        projectsRoot: "/workspace",
      });
    if (path === "/api/v1/sessions" && request.method() === "GET")
      return json({
        sessions: [
          {
            sessionId,
            projectId: "p",
            title: "Dialogs",
            tags: [],
            status: "awaiting_input",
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
        status: "awaiting_input",
        lastSeq: 9,
        events: [],
        messages: [],
        pendingDialog: fixture.pendingDialog,
      });
    if (/^\/api\/v1\/sessions\/[^/]+\/events/.test(path))
      return route.fulfill({
        contentType: "text/event-stream",
        body: 'event: ready\ndata: {"type":"ready"}\n\n',
      });
    if (/^\/api\/v1\/sessions\/[^/]+\/commands$/.test(path)) {
      const body = request.postDataJSON() as Record<string, any>;
      commands.push(body);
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
    return json({});
  });
  return commands;
}

const answerOf = (commands: Array<Record<string, any>>) =>
  commands.find((command) => command.type === "ui_dialog_response");

// A real `rpi-permission-gate` request: the command summary travels in
// `message`, the choices declare their permission decision.
const permissionGate = {
  requestId: "perm-1",
  toolCallId: "call-bash",
  ui: {
    kind: "confirm",
    purpose: "permission",
    id: "permission-gate",
    question: "Allow bash?",
    message: "rm -rf /tmp/extension-audit",
    options: [
      { title: "Yes", permission: "allow_once" },
      { title: "No", permission: "reject_once" },
    ],
  },
};

test("permission-gate answers with the option title and shows the command", async ({
  page,
}) => {
  const commands = await mockHost(page, { pendingDialog: permissionGate });
  await page.goto(`/?session=${sessionId}`);

  const card = page.getByRole("dialog", { name: "Allow bash?" });
  await expect(card).toBeVisible();
  // The gate's `message` is the only place the actual command appears.
  await expect(card.locator(".dialog-context")).toContainText(
    "rm -rf /tmp/extension-audit",
  );

  await card.getByRole("button", { name: "Yes", exact: true }).click();
  await expect
    .poll(() => answerOf(commands))
    // The native answer contract is {values:[title]}; a bare permission id is
    // ignored by rpi-permission-gate and denies the call.
    .toEqual({
      type: "ui_dialog_response",
      requestId: "perm-1",
      answer: { values: ["Yes"] },
    });
});

test("a question-kind confirm dialog answers with values too", async ({
  page,
}) => {
  const commands = await mockHost(page, {
    pendingDialog: {
      requestId: "confirm-1",
      ui: {
        kind: "confirm",
        question: "Restart the service?",
        options: [{ title: "Yes" }, { title: "No" }],
      },
    },
  });
  await page.goto(`/?session=${sessionId}`);
  await page.getByRole("button", { name: "Yes", exact: true }).click();
  await expect
    .poll(() => answerOf(commands))
    .toEqual({
      type: "ui_dialog_response",
      requestId: "confirm-1",
      answer: { values: ["Yes"] },
    });
});

test("a rejection sends the same title-shaped answer", async ({ page }) => {
  const commands = await mockHost(page, { pendingDialog: permissionGate });
  await page.goto(`/?session=${sessionId}`);
  await page.getByRole("button", { name: "No", exact: true }).click();
  await expect
    .poll(() => answerOf(commands))
    .toEqual({
      type: "ui_dialog_response",
      requestId: "perm-1",
      answer: { values: ["No"] },
    });
});
