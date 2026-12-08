import type { BoardTaskSummary } from "../../client/board/text";

/**
 * Board rows in the shape the board's own card list reads. Numbered in admission
 * order within each test, so a card's short number is stable.
 */
export function boardRows() {
  let number = 0;
  return (id: string, patch: Partial<BoardTaskSummary> = {}): BoardTaskSummary => ({
    id,
    title: id,
    repoPath: "/app",
    number: ++number,
    reference: null,
    entrypoint: "worker",
    phase: "queued",
    reason: "Waiting for dispatch",
    held: false,
    resolution: {},
    ...patch,
  });
}
