import { expect, test } from "@playwright/test";
import {
  fingerprint,
  MAX_ERRORS_PER_SESSION,
  MAX_SESSIONS,
  rememberConnectionError,
} from "../src/connectionErrors";

// `connectionErrors.ts` only touches `localStorage` and `location.origin` when
// a function runs, so a minimal in-memory store stands in for the browser.

class MemoryStorage {
  private values = new Map<string, string>();
  get length() {
    return this.values.size;
  }
  key(index: number) {
    return [...this.values.keys()][index] ?? null;
  }
  getItem(key: string) {
    return this.values.get(key) ?? null;
  }
  setItem(key: string, value: string) {
    this.values.set(key, String(value));
  }
  removeItem(key: string) {
    this.values.delete(key);
  }
  clear() {
    this.values.clear();
  }
}

const store = new MemoryStorage();
const globals = globalThis as {
  localStorage?: unknown;
  location?: unknown;
};

test.beforeEach(() => {
  store.clear();
  globals.localStorage = store;
  globals.location = { origin: "http://127.0.0.1:4191" };
});

const keys = () =>
  Array.from(
    { length: store.length },
    (_, index) => store.key(index) ?? "",
  ).filter((key) => key.startsWith("rpi-web-connection-error:"));

test("a repeated error is reported once per session and never stores its text", () => {
  expect(
    rememberConnectionError("session-a", "Host startup failed: /home/me/work"),
  ).toBe(true);
  expect(
    rememberConnectionError("session-a", "Host startup failed: /home/me/work"),
  ).toBe(false);
  // The text decides identity, so a distinct message is still reportable.
  expect(rememberConnectionError("session-a", "Host startup failed")).toBe(
    true,
  );
  expect(rememberConnectionError("session-b", "Host startup failed")).toBe(
    true,
  );

  const stored = JSON.stringify([...keys()].map((key) => store.getItem(key)));
  expect(stored).not.toContain("/home/me/work");
  expect(stored).not.toContain("Host startup failed");
});

test("each session keeps only its newest errors", () => {
  for (let index = 0; index < MAX_ERRORS_PER_SESSION + 5; index++)
    expect(rememberConnectionError("session-a", `failure ${index}`)).toBe(true);
  // The oldest fingerprints were evicted, so those messages report again.
  expect(rememberConnectionError("session-a", "failure 0")).toBe(true);
  // The newest one is still recorded.
  expect(
    rememberConnectionError(
      "session-a",
      `failure ${MAX_ERRORS_PER_SESSION + 4}`,
    ),
  ).toBe(false);
});

test("the number of remembered sessions stays bounded", () => {
  for (let index = 0; index < MAX_SESSIONS + 10; index++)
    rememberConnectionError(`session-${index}`, "failure", 1_000 + index);
  expect(keys().length).toBeLessThanOrEqual(MAX_SESSIONS);
});

test("a storage failure still reports the error once in memory", () => {
  globals.localStorage = {
    get length() {
      return 0;
    },
    key: () => null,
    getItem: () => null,
    setItem: () => {
      throw new Error("quota");
    },
    removeItem: () => undefined,
    clear: () => undefined,
  };
  // Persistence is optional; the caller must still see the message.
  expect(rememberConnectionError("session-a", "failure")).toBe(true);
});

test("fingerprints separate similar messages", () => {
  const digests = [
    "Host startup failed",
    "Host startup failed ",
    "host startup failed",
    "Host startup failed: 1",
  ].map(fingerprint);
  expect(new Set(digests).size).toBe(digests.length);
});
