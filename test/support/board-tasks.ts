import { taskSchema } from "../../shared/schema/tasks";
import type { Task } from "../../shared/schema/tasks";
/** Numbered board rows, in admission order within each test. */
export function boardTasks() {
  let number = 0;
  return (id: string, patch: Partial<Task>): Task => {
    const now = new Date().toISOString();
    return taskSchema.parse({
      id,
      submissionId: id,
      title: id,
      number: ++number,
      repoPath: "/app",
      planningCommit: "a".repeat(40),
      planningBase: "a".repeat(40),
      handoffPath: `${id}.md`,
      handoffText: "handoff",
      originAgentId: "0b355fd4",
      notificationAgentId: "56e9c969",
      hostId: "host",
      version: 1,
      createdAt: now,
      updatedAt: now,
      phase: "queued",
      reason: "Waiting for dispatch",
      held: false,
      branch: `task-${id}`,
      workspaceId: null,
      directory: null,
      agentId: null,
      runId: null,
      profile: null,
      workspaceIntent: false,
      agentIntent: false,
      lastAgentStatus: null,
      idleSince: null,
      completion: null,
      agentActive: null,
      lastObservedAt: null,
      prUrl: null,
      prHead: null,
      coordinatorGeneration: 1,
      resolution: { attention: false, mergedCommit: null },
      ...patch,
    });
  };
}
