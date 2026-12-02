import { expect, test } from "@playwright/test";
import { api, sendCommand } from "../src/api";

test("canceling a JSON request after response headers aborts the body", async () => {
  const originalFetch = globalThis.fetch;
  const controller = new AbortController();
  const requests: Array<AbortSignal | null | undefined> = [];
  let finishBody!: () => void;
  const body = new ReadableStream<Uint8Array>({
    start(stream) {
      const encoder = new TextEncoder();
      stream.enqueue(encoder.encode('{"path":"notes.md","content":"'));
      finishBody = () => {
        stream.enqueue(encoder.encode('notes"}'));
        stream.close();
      };
    },
  });
  globalThis.fetch = async (_input, init) => {
    const signal = init?.signal;
    requests.push(signal);
    return new Response(
      body.pipeThrough(
        new TransformStream<Uint8Array, Uint8Array>({
          start(stream) {
            signal?.addEventListener(
              "abort",
              () => stream.error(signal.reason),
              { once: true },
            );
          },
        }),
      ),
      { headers: { "content-type": "application/json" } },
    );
  };
  try {
    const result = api.file("fixture", "notes.md", {
      signal: controller.signal,
    });
    const rejected = result.catch((error: unknown) => error);
    await new Promise<void>((resolve) => setImmediate(resolve));
    controller.abort();
    finishBody();
    expect(await rejected).toMatchObject({ name: "AbortError" });
    expect(requests).toHaveLength(1);
    expect(requests[0]?.aborted).toBe(true);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

function interruptedJson(status: number): Response {
  return new Response(
    new ReadableStream<Uint8Array>({
      start(stream) {
        stream.enqueue(new TextEncoder().encode('{"path":"unfinished'));
      },
      pull(stream) {
        stream.error(new TypeError("connection reset during response body"));
      },
    }),
    { status, headers: { "content-type": "application/json" } },
  );
}

test("an interrupted successful GET retries while a known HTTP error is preserved", async () => {
  const originalFetch = globalThis.fetch;
  const queries: string[] = [];
  globalThis.fetch = async (input) => {
    const query =
      new URL(String(input), "https://fixture.invalid").searchParams.get(
        "path",
      ) ?? "";
    queries.push(query);
    if (query === "missing.md") return interruptedJson(404);
    if (queries.length === 1) return interruptedJson(200);
    return Response.json({ path: query, content: "complete" });
  };
  try {
    await expect(api.file("fixture", "notes.md")).resolves.toEqual({
      path: "notes.md",
      content: "complete",
    });
    await expect(api.file("fixture", "missing.md")).rejects.toMatchObject({
      status: 404,
    });
    expect(queries).toEqual(["notes.md", "notes.md", "missing.md"]);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("an interrupted mutation body rejects without resending the command", async () => {
  const originalFetch = globalThis.fetch;
  const methods: Array<string | undefined> = [];
  globalThis.fetch = async (_input, init) => {
    methods.push(init?.method);
    return interruptedJson(200);
  };
  try {
    await expect(
      sendCommand("fixture", "prompt", { message: "hello" }),
    ).rejects.toThrow("connection reset during response body");
    expect(methods).toEqual(["POST"]);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("invalid JSON is a response error and 204 is a successful empty response", async () => {
  const originalFetch = globalThis.fetch;
  const methods: Array<string | undefined> = [];
  globalThis.fetch = async (_input, init) => {
    methods.push(init?.method);
    return init?.method === "DELETE"
      ? new Response(null, { status: 204 })
      : new Response('{"path":', {
          headers: { "content-type": "application/json" },
        });
  };
  try {
    await expect(api.file("fixture", "notes.md")).rejects.toThrow(
      "Invalid JSON response",
    );
    await expect(api.deleteSession("fixture")).resolves.toBeUndefined();
    expect(methods).toEqual([undefined, "DELETE"]);
  } finally {
    globalThis.fetch = originalFetch;
  }
});
