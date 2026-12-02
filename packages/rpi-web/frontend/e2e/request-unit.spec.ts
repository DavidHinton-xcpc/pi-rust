import { expect, test } from "@playwright/test";
import { api } from "../src/api";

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
