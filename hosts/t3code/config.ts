import { z } from "zod";

/** Fields read from the engine's cached T3 catalog. */
const id = z.string().min(1);
/** A model's option choice: one selectable value of one option descriptor (nightly `ProviderOptionChoice`). */
const optionChoice = z.object({
  id,
  label: z.string(),
  description: z.string().optional(),
  isDefault: z.boolean().optional(),
});
/**
 * One configurable option of a model (nightly `ProviderOptionDescriptor`):
 * a select with its choices or a boolean toggle, `currentValue` when the provider reports one.
 * `role: "reasoning"` is the nightly's marker for a provider's own thought-level control;
 * every stock driver names its reasoning select `reasoningEffort`.
 */
export const optionDescriptor = z.discriminatedUnion("type", [
  z.object({
    id,
    label: z.string(),
    description: z.string().optional(),
    type: z.literal("select"),
    options: z.array(optionChoice),
    currentValue: z.string().optional(),
    role: z.string().optional(),
  }),
  z.object({
    id,
    label: z.string(),
    description: z.string().optional(),
    type: z.literal("boolean"),
    currentValue: z.boolean().optional(),
  }),
]);
/**
 * The nightly's runtime-mode contract (`packages/contracts/src/providerPolicy.ts`
 * in the source, `RuntimeMode` in the installed bundle): four thread-wide modes,
 * narrowest first, with `full-access` as the default a thread is launched with.
 * A provider reports the subset it offers as `supportedRuntimeModes`; omitting
 * the field means it offers all four, and a request outside the reported subset
 * silently runs as `approval-required` (`providerRuntimeMode`). The adapter never
 * relies on that downgrade: the catalog reports this list per provider and the
 * launch fence refuses a mode the provider does not offer.
 */
export const runtimeModes = [
  "approval-required",
  "auto-accept-edits",
  "auto",
  "full-access",
] as const;
export const runtimeMode = z.enum(runtimeModes);
export type RuntimeMode = z.infer<typeof runtimeMode>;
