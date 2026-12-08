import { defineRpc } from "../rpc";
import {
  projectManageInputSchema,
  projectManagementPreviewSchema,
  projectMergeInputSchema,
  projectMergeOutputSchema,
} from "../schema/project-management";
import { z } from "zod";
import { projectSchema, projectTombstoneSchema } from "../schema/projects";

export const projectManagementPreview = defineRpc({
  name: "project.management-preview",
  input: z
    .object({ key: projectSchema.shape.key, target: projectSchema.shape.key.optional() })
    .strict(),
  output: projectManagementPreviewSchema,
});

export const projectManage = defineRpc({
  name: "project.manage-remove",
  input: projectManageInputSchema,
  output: projectTombstoneSchema,
});

export const projectMerge = defineRpc({
  name: "project.merge",
  input: projectMergeInputSchema,
  output: projectMergeOutputSchema,
});
