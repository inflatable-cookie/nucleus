import { z } from "zod";

export const briefDigestSchema = z.string().regex(/^sha256:[a-f0-9]{64}$/);

/** The Rust planning store bounds lane edits by UTF-8 bytes. */
const LANE_DOCUMENT_MAX = 4_000_000;
export const laneDocumentEditText = z
  .string()
  .refine(
    (text) => new TextEncoder().encode(text).byteLength <= LANE_DOCUMENT_MAX,
    "Lane document exceeds 4,000,000 UTF-8 bytes.",
  );
