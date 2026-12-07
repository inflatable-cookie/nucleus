import type {
  Project,
  ProjectMergeInput,
  ProjectMergeResult,
  ProjectSettingsRow,
  ProjectUpsertInput,
} from "../../shared/board-contracts";

export type ProjectEditActions = {
  saveProject: (input: ProjectUpsertInput) => Promise<Project>;
  setPlanner: (input: {
    key: string;
    agentId: string | null;
  }) => Promise<Project>;
  /** Add repository from another project: one server step (`project.merge`). */
  merge: (input: ProjectMergeInput) => Promise<ProjectMergeResult>;
  /** Re-read `project.settings` (and the board) after a batch of writes. */
  refresh: () => Promise<unknown>;
  /** The opened project's live state (`project.settings` with its key); absent until it is read. */
  focus?: {
    row: ProjectSettingsRow | undefined;
    error: unknown;
    isPending: boolean;
  };
};
export type SaveOp = { run: () => Promise<unknown>; revert?: () => void };
