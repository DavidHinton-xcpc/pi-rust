// Which session connection errors this browser has already reported.
//
// A native error text can carry local paths and host details, so only a digest
// is stored. The record is per session and bounded: a long-lived browser must
// not accumulate one storage key per observed error.

const PREFIX = "rpi-web-connection-error:";
/** Errors remembered per session. The newest are kept. */
export const MAX_ERRORS_PER_SESSION = 20;
/** Sessions remembered at once; the least recently touched are evicted. */
export const MAX_SESSIONS = 50;

interface Record {
  /** Message digests, oldest first. */
  fingerprints: string[];
  updatedAt: number;
}

// localStorage is origin-scoped; include the origin so a memory fallback
// cannot answer for a different service on another port.
const storageKey = (sessionId: string) =>
  `${PREFIX}${encodeURIComponent(location.origin)}:${encodeURIComponent(sessionId)}`;

/**
 * 32-bit FNV-1a. `crypto.subtle` is unavailable on plain-HTTP LAN origins, and
 * this only needs to tell messages apart within one session record.
 */
export function fingerprint(message: string): string {
  let hash = 0x811c9dc5;
  for (let index = 0; index < message.length; index++) {
    hash ^= message.charCodeAt(index);
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return hash.toString(16).padStart(8, "0");
}

function read(sessionId: string): Record | null {
  try {
    const value = JSON.parse(
      localStorage.getItem(storageKey(sessionId)) ?? "null",
    ) as Partial<Record> | null;
    if (!value || !Array.isArray(value.fingerprints)) return null;
    const fingerprints = value.fingerprints
      .filter((item): item is string => typeof item === "string")
      .slice(-MAX_ERRORS_PER_SESSION);
    return {
      fingerprints,
      updatedAt: typeof value.updatedAt === "number" ? value.updatedAt : 0,
    };
  } catch {
    return null;
  }
}

/** Evict the least recently touched session records beyond the cap. */
function prune(current: string) {
  const entries: { key: string; updatedAt: number }[] = [];
  try {
    for (let index = 0; index < localStorage.length; index++) {
      const key = localStorage.key(index);
      if (!key?.startsWith(PREFIX) || key === current) continue;
      let updatedAt = 0;
      try {
        const value = JSON.parse(localStorage.getItem(key) ?? "{}") as {
          updatedAt?: number;
        };
        updatedAt = typeof value.updatedAt === "number" ? value.updatedAt : 0;
      } catch {
        /* unparsable records sort oldest and are evicted first */
      }
      entries.push({ key, updatedAt });
    }
  } catch {
    return;
  }
  if (entries.length < MAX_SESSIONS) return;
  entries.sort((left, right) => left.updatedAt - right.updatedAt);
  for (const stale of entries.slice(0, entries.length - MAX_SESSIONS + 1))
    localStorage.removeItem(stale.key);
}

/**
 * Record one displayed error. Returns `false` when this session already
 * reported the same message, so the caller keeps the retry action without
 * repeating the text. A failed write returns `true`: better a duplicate
 * message than a silently missing one.
 */
export function rememberConnectionError(
  sessionId: string,
  message: string,
  now = Date.now(),
): boolean {
  const print = fingerprint(message);
  const current = read(sessionId);
  if (current?.fingerprints.includes(print)) return false;
  const next: Record = {
    fingerprints: [...(current?.fingerprints ?? []), print].slice(
      -MAX_ERRORS_PER_SESSION,
    ),
    updatedAt: now,
  };
  const key = storageKey(sessionId);
  try {
    prune(key);
    localStorage.setItem(key, JSON.stringify(next));
  } catch {
    /* Optional persistence: the in-memory record still covers this page. */
  }
  return true;
}
