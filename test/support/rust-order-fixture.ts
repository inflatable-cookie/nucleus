import { readFileSync } from "node:fs";
import { z } from "zod";

/** Ordering scenarios derived from the engine's list response, not wire captures. */
export function rustOrderRows() {
  const list = z.array(
    z.looseObject({
      identity: z.looseObject({ id: z.string(), reference: z.string(), repository: z.string() }),
      lifecycle: z.looseObject({ steps: z.array(z.looseObject({})) }),
    }),
  );
  const [base] = list.parse(
    JSON.parse(readFileSync(new URL("../fixtures/rust-list.json", import.meta.url), "utf8")),
  );
  if (!base) throw new Error("Rust list fixture is empty");
  const scenarios = [
    ["needs", "Needs task", "queued", "Queued · permission"],
    ["queue", "Queued task", "queued", "Queued"],
    ["heldQueue", "Held queued task", "queued", "Queued"],
    ["working", "Working task", "working", "Working"],
    ["review", "Review task", "reviewing", "Reviewing"],
    ["merging", "Merging task", "merging", "Merging"],
    ["closing", "Closing task", "closing", "Closing"],
    ["history", "History task", "done", "Done"],
  ] as const;
  return scenarios.map(([id, title, phase, stateLabel], index) => {
    const reference = `example#${index + 1}`;
    const position = index < 3 ? 0 : index - 2;
    return {
      ...base,
      identity: {
        ...base.identity,
        id: `captured-${id}`,
        reference,
        repository: "example/board-fixture",
      },
      number: index + 1,
      reference,
      title,
      phase,
      wait: index === 0 ? "permission" : index === 2 ? "hold" : null,
      attention: index === 0 ? "attention" : index === 7 ? "finished" : "waiting",
      stateLabel,
      stateSinceMs: index === 2 || index === 7 ? 1_795_742_391_420 + index : null,
      nextCheckAt: index === 2 ? 1_795_742_391_434 : null,
      queuePriority: index === 2 ? "promoted" : "normal",
      hold: index === 2 ? { by: "operator", reason: "Held for fixture" } : null,
      lifecycle: {
        ...base.lifecycle,
        reviewRound: index === 4 ? 1 : null,
        steps: base.lifecycle.steps.map((step, i) => ({
          ...step,
          state: i < position ? "done" : i === position ? "current" : "todo",
          tone:
            i < position
              ? "success"
              : i === position
                ? index === 0 || index === 2
                  ? "warning"
                  : "accent"
                : "muted",
          note: i === 0 && (index === 0 || index === 2) ? stateLabel : null,
          roundLabel: i === 2 && index === 4 ? "Round 1" : null,
        })),
      },
    };
  });
}
