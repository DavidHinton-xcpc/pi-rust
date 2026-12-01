import { expect, test } from "@playwright/test";
import {
  FOOTER_METRICS,
  FOOTER_METRICS_STORAGE_KEY,
  normalizeFooterMetrics,
} from "../src/footerMetrics";

// Pure helpers: the browser-local preference that decides which composer
// readouts are shown. Native values stay untouched.

test("only known readouts survive, in canonical order and without duplicates", () => {
  expect(normalizeFooterMetrics(["work", "cache"])).toEqual(["cache", "work"]);
  expect(normalizeFooterMetrics(["work", "work"])).toEqual(["work"]);
  // An unknown or legacy value cannot add a readout the footer cannot render.
  expect(normalizeFooterMetrics(["cache", "tokens"])).toEqual(["cache"]);
  // Hiding every readout is a real choice, not a reset to the default.
  expect(normalizeFooterMetrics([])).toEqual([]);
  // A malformed record falls back to the full default row.
  expect(normalizeFooterMetrics("cache")).toEqual([...FOOTER_METRICS]);
  expect(normalizeFooterMetrics(null)).toEqual([...FOOTER_METRICS]);
});

test("a stored record cannot add an unknown readout or lose the canonical order", () => {
  // A record written by an older build may name a readout this build cannot
  // render; it must be dropped instead of reaching the footer as a blank span.
  expect(normalizeFooterMetrics(["work", "context", "cache"])).toEqual([
    "cache",
    "context",
    "work",
  ]);
  expect(normalizeFooterMetrics(["context", "cost"])).toEqual(["context"]);
  // Non-string members are ignored rather than coerced.
  expect(normalizeFooterMetrics([1, null, "cache"])).toEqual(["cache"]);
});

test("the storage key is the one the composer reads", () => {
  // The UI test asserts the persisted record by key; keep them one constant.
  expect(FOOTER_METRICS_STORAGE_KEY).toBe("rpi-web-footer-metrics");
});
