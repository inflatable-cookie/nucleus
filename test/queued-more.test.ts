import { test } from "node:test";
import assert from "node:assert/strict";
import { hiddenQueuedByProject } from "../shared/queued-more";

const queued = (repoPath: string, n: number) =>
  Array.from({ length: n }, () => ({ repoPath, phase: "queued" }));

test("each project reports what the board holds back, and a fully shown project reports nothing", () => {
  const tasks = [
    ...queued("/a", 5),
    ...queued("/b", 3),
    { repoPath: "/a", phase: "working" },
  ];
  assert.deepEqual(
    hiddenQueuedByProject(
      [
        { repoPath: "/a", count: 119 },
        { repoPath: "/b", count: 3 },
      ],
      tasks,
    ),
    [{ repoPath: "/a", hidden: 114 }],
  );
});
