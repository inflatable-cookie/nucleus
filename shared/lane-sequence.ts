import type {
  LaneSequence,
  SequenceAuthorizationAction,
} from "./schema/lane-sequences";

export function sequenceProgress(sequence: LaneSequence) {
  const { authorization, barrier, status, steps, revision } = sequence;
  const active =
    authorization?.state === "active" && authorization.revision === revision
      ? authorization
      : null;
  const nextCheckpoint = steps
    .slice(steps.findIndex((step) => step.id === barrier))
    .find((step) => step.type === "checkpoint")?.id;
  const boundaryId = active ? active.endStepId : nextCheckpoint;
  const boundary =
    steps.find((step) => step.id === boundaryId)?.title ?? "lane end";

  let wait: string;
  if (sequence.redirectPending) wait = "Paused for revision";
  else if (status === "reached") wait = "Waiting at checkpoint";
  else if (status === "complete") wait = "Sequence complete";
  else if (status === "empty") wait = "No sequence steps";
  else if (status === "halted" && !sequence.driftPaused) wait = "Halted";
  else if (!active) wait = "Paused";
  else if (status === "active") wait = "In progress";
  else wait = "Awaiting assessment";

  let action: SequenceAuthorizationAction | null = null;
  if (active) action = { kind: "revoke", authorizationId: active.id, revision };
  else if (
    barrier &&
    status !== "reached" &&
    !sequence.redirectPending &&
    (!sequence.materialDriftWakeupId || sequence.driftPaused)
  ) {
    action = {
      kind: "authorize",
      revision,
      startStepId: barrier,
      driftWakeupId: sequence.materialDriftWakeupId,
    };
  }
  return { wait, boundary, active: Boolean(active), action };
}
