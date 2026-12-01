import { expect, test } from "@playwright/test";
import {
  MAX_SESSION_AUTO_ARCHIVE_DAYS,
  MIN_SESSION_AUTO_ARCHIVE_DAYS,
  normalizeSessionAutoArchiveDays,
  SESSION_AUTO_ARCHIVE_DAYS,
  sessionAutoArchiveOptions,
  staleSessionIds,
  type StaleSessionCandidate,
} from "../src/sessionAutoArchive";

const DAY = 86_400_000;
const now = 1_800_000_000_000;

const session = (
  sessionId: string,
  lastTurnEndedAt: number | null,
  extra: Partial<StaleSessionCandidate> = {},
): StaleSessionCandidate => ({
  sessionId,
  lastTurnEndedAt,
  updatedAt: now,
  status: "ready",
  ...extra,
});

test("auto archive days clamp to the supported 1-90 range", () => {
  expect(MIN_SESSION_AUTO_ARCHIVE_DAYS).toBe(1);
  expect(MAX_SESSION_AUTO_ARCHIVE_DAYS).toBe(90);
  expect(normalizeSessionAutoArchiveDays(0)).toBe(1);
  expect(normalizeSessionAutoArchiveDays(-5)).toBe(1);
  expect(normalizeSessionAutoArchiveDays(91)).toBe(90);
  expect(normalizeSessionAutoArchiveDays("30")).toBe(30);
  expect(normalizeSessionAutoArchiveDays("nope")).toBe(15);
  expect(normalizeSessionAutoArchiveDays(7.6)).toBe(8);
});

test("only completed turns older than the configured threshold are archived", () => {
  const sessions = [
    session("fresh", now - 14 * DAY - 1),
    session("stale", now - 15 * DAY),
    session("very-stale", now - 90 * DAY),
    session("no-turn", null),
    session("legacy-stale", null, {
      updatedAt: now - 20 * DAY,
    }),
    session("legacy-fresh", null, {
      updatedAt: now - 14 * DAY,
    }),
    session("running", now - 30 * DAY, { status: "running" }),
    session("archived", now - 30 * DAY, { archived: true }),
    session("deleting", now - 30 * DAY, { deleting: true }),
    session("protected", now - 30 * DAY),
  ];
  expect(
    staleSessionIds(sessions, {
      days: 15,
      now,
      protectedIds: ["protected"],
    }),
  ).toEqual(["stale", "very-stale", "legacy-stale"]);
  expect(
    staleSessionIds(sessions, { days: 1, now, protectedIds: ["protected"] }),
  ).toEqual(["fresh", "stale", "very-stale", "legacy-stale", "legacy-fresh"]);
});

test("the selector keeps a stored window that is not a preset", () => {
  // The sweep archives by the stored day count. A selector that rounded 15 up
  // to 30 would show a window the sweep never uses, and the other direction
  // would silently shorten it.
  expect(sessionAutoArchiveOptions(15)).toEqual([1, 7, 14, 15, 30, 90]);
  expect(sessionAutoArchiveOptions(3)).toEqual([1, 3, 7, 14, 30, 90]);
  expect(sessionAutoArchiveOptions(120)).toEqual([1, 7, 14, 30, 90]);
  for (const preset of SESSION_AUTO_ARCHIVE_DAYS)
    expect(sessionAutoArchiveOptions(preset)).toEqual([
      ...SESSION_AUTO_ARCHIVE_DAYS,
    ]);
});
