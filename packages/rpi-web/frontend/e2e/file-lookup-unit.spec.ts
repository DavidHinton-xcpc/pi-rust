import { expect, test } from "@playwright/test";
import { type FileEntry } from "../src/api";
import { lookupProjectPath } from "../src/fileLookup";

test("basename fallback candidates do not stop the search for an exact suffix", async () => {
  const originalFetch = globalThis.fetch;
  const archives = Array.from({ length: 8 }, (_, index) => `archive-${index}`);
  const dir = (name: string, path = name): FileEntry => ({
    kind: "directory",
    name,
    path,
    size: 0,
  });
  const report = (directory: string): FileEntry => ({
    kind: "file",
    name: "report.txt",
    path: `${directory}/report.txt`,
    size: 20,
  });
  const listings: Record<string, FileEntry[]> = {
    "": [...archives.map((archive) => dir(archive)), dir("workspace")],
    workspace: [dir("src", "workspace/src")],
    "workspace/src": [report("workspace/src")],
  };
  for (const archive of archives) listings[archive] = [report(archive)];
  globalThis.fetch = async (input) => {
    const path =
      new URL(String(input), "https://fixture.invalid").searchParams.get(
        "path",
      ) ?? "";
    return Response.json({ path, entries: listings[path] });
  };
  try {
    const result = await lookupProjectPath("fixture", "src/report.txt");
    expect(result).toEqual({
      match: { path: "workspace/src/report.txt" },
      candidates: [],
    });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("fallback lookup finds a file at the root of a linked worktree", async () => {
  const originalFetch = globalThis.fetch;
  const worktree = "/fixture/worktree";
  globalThis.fetch = async (input) => {
    const root = new URL(
      String(input),
      "https://fixture.invalid",
    ).searchParams.get("root");
    return Response.json({
      path: "",
      entries:
        root === worktree
          ? [{ kind: "file", name: "report.txt", path: "report.txt", size: 20 }]
          : [],
    });
  };
  try {
    for (const file of ["report.txt", "old/folder/report.txt"]) {
      expect(
        await lookupProjectPath("fixture", file, { roots: [worktree] }),
      ).toEqual({
        match: { path: "report.txt", root: worktree },
        candidates: [],
      });
    }
  } finally {
    globalThis.fetch = originalFetch;
  }
});
