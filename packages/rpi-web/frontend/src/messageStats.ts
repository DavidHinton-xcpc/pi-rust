import { roleOf, type ContextUsage, type RuntimeState } from "./api";

function usageNumber(value: unknown, keys: string[]): number {
  if (!value || typeof value !== "object") return 0;
  const record = value as Record<string, unknown>;
  for (const key of keys) {
    const candidate = record[key];
    if (typeof candidate === "number" && Number.isFinite(candidate)) {
      return candidate;
    }
  }
  return 0;
}

/** Native message usage keeps cache reads/writes separate from uncached input. */
export function latestMessageStats(
  messages: unknown[],
): RuntimeState["stats"] | null {
  for (const message of [...messages].reverse()) {
    if (!message || typeof message !== "object") continue;
    if (roleOf(message) !== "assistant") continue;
    const usage = (message as Record<string, unknown>).usage;
    const input = usageNumber(usage, ["input", "inputTokens", "promptTokens"]);
    const output = usageNumber(usage, [
      "output",
      "outputTokens",
      "completionTokens",
    ]);
    const cached = usageNumber(usage, ["cacheRead", "cachedTokens"]);
    const written = usageNumber(usage, ["cacheWrite"]);
    const total =
      usageNumber(usage, ["totalTokens"]) || input + output + cached + written;
    if (total <= 0) continue;
    const cost = (usage as Record<string, unknown>).cost;
    return {
      messageCount: 1,
      inputTokens: input + cached + written,
      outputTokens: output,
      cachedTokens: cached,
      uncachedTokens: input + written,
      totalTokens: total,
      cacheHitRatio: null,
      costTotal: typeof cost === "number" ? cost : usageNumber(cost, ["total"]),
    };
  }
  return null;
}

/**
 * Hosts without a native context estimate still expose per-message usage, so
 * the footer reads the last assistant message instead of showing "—".
 * `totalTokens` is the context size the provider actually served
 * (mirrors calculateContextTokens); a per-message estimate cannot know the
 * compaction configuration, so the readout is flagged as estimated and only a
 * known window yields a percent.
 */
export function messageContext(
  stats: RuntimeState["stats"] | null,
  window: number | null,
): ContextUsage | null {
  if (!stats) return null;
  const tokens = typeof stats.totalTokens === "number" ? stats.totalTokens : 0;
  if (tokens <= 0) return null;
  if (!window || window <= 0) return null;
  return {
    tokens,
    window,
    // The fallback engages only when compaction is unknown; threshold tracks
    // the window so the bar never renders the "full" compaction state.
    threshold: window,
    percent: Math.min(100, Math.round((tokens / window) * 100)),
    reserveTokens: 0,
    keepRecentTokens: 0,
    compactionEnabled: false,
    estimated: true,
    trailingTokens: 0,
  };
}
