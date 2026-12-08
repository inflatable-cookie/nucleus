import { z } from "zod";

export const briefDigestSchema = z.string().regex(/^sha256:[a-f0-9]{64}$/);

const draftCheckSchema = z
  .object({
    ok: z.boolean(),
    message: z.string(),
    checkedAt: z.string(),
    planningCommit: z.string().nullable(),
  })
  .strict();

/** Lead branch input is a portable ASCII subset of git refs; planning rechecks with git itself. */
export const gitBranchNameSchema = z
  .string()
  .regex(/^[A-Za-z0-9][A-Za-z0-9._/-]*$/)
  .refine(
    (value) =>
      !value.endsWith("/") &&
      !value.includes("..") &&
      value
        .split("/")
        .every(
          (part) =>
            part.length > 0 &&
            !part.startsWith(".") &&
            !part.endsWith(".") &&
            !part.endsWith(".lock"),
        ),
    "Invalid Git branch name",
  );

export const leadCheckSchema = draftCheckSchema.extend({
  baseBranch: gitBranchNameSchema.optional(),
});

export const draftApprovalSchema = z
  .object({
    version: z.number().int().positive(),
    digest: briefDigestSchema,
    approver: z.string().min(1),
    approvedAt: z.string(),
    note: z.string(),
    relayed: z.boolean(),
    baseBranch: gitBranchNameSchema.optional(),
    planningCommit: z
      .string()
      .regex(/^[a-f0-9]{40}$/)
      .optional(),
  })
  .strict();

/** The Rust planning store bounds lane edits by UTF-8 bytes. */
const LANE_DOCUMENT_MAX = 4_000_000;
export const laneDocumentEditText = z
  .string()
  .refine(
    (text) => new TextEncoder().encode(text).byteLength <= LANE_DOCUMENT_MAX,
    "Lane document exceeds 4,000,000 UTF-8 bytes.",
  );
