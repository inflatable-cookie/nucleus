import { z } from "zod";

const hostThinkingOptionSchema = z
  .object({
    id: z.string(),
    label: z.string(),
    isDefault: z.boolean().optional(),
  })
  .strict();

const hostModeSchema = z
  .object({
    id: z.string(),
    label: z.string(),
    description: z.string().optional(),
  })
  .strict();

const hostFeatureToggleSchema = z
  .object({
    type: z.literal("toggle"),
    id: z.string(),
    label: z.string(),
    description: z.string().optional(),
    value: z.boolean(),
  })
  .strict();
const hostFeatureSelectSchema = z
  .object({
    type: z.literal("select"),
    id: z.string(),
    label: z.string(),
    description: z.string().optional(),
    value: z.string().nullable(),
    options: z.array(
      z
        .object({
          id: z.string(),
          label: z.string(),
          description: z.string().optional(),
          isDefault: z.boolean().optional(),
        })
        .strict(),
    ),
  })
  .strict();
const hostFeatureSchema = z.discriminatedUnion("type", [
  hostFeatureToggleSchema,
  hostFeatureSelectSchema,
]);
export type HostFeature = z.infer<typeof hostFeatureSchema>;

const hostModelSchema = z
  .object({
    id: z.string(),
    label: z.string(),
    aliases: z.array(z.string()).default([]),
    thinkingOptions: z.array(hostThinkingOptionSchema).default([]),
    defaultThinkingOptionId: z.string().nullable().default(null),
    modes: z.array(hostModeSchema).default([]),
    features: z.array(hostFeatureSchema).default([]),
    /**
     * The host has not settled this model's options yet (a provider mid-probe), so
     * its thinking levels are the table's, not a report of absence. Selection keeps
     * a profile the launch fence waits for instead of parking it as unsupported
     * (nucleus#1375). Absent means a settled report.
     */
    unsettled: z.boolean().optional(),
  })
  .strict();
export type HostModel = z.infer<typeof hostModelSchema>;

const hostProviderSchema = z
  .object({
    /** The host's own provider key, before the Nucleus provider map normalises it. */
    key: z.string(),
    label: z.string().default(""),
    available: z.boolean(),
    /** Why the host reports the provider as unusable; empty when available. */
    problem: z.string().default(""),
    models: z.array(hostModelSchema).default([]),
  })
  .strict();
export type HostProvider = z.infer<typeof hostProviderSchema>;

export const hostCatalogSchema = z
  .object({
    providers: z.array(hostProviderSchema),
    /**
     * This read carries no feature answer: the host resolves feature values per
     * project context and the caller supplied none. Availability must not judge
     * feature values against it — unknown, never negative (nucleus#1139 review).
     */
    featuresDeferred: z.boolean().optional(),
  })
  .strict();
export type HostCatalog = z.infer<typeof hostCatalogSchema>;

/**
 * `host.catalog`'s answer: the host catalog Nucleus last stored for this host and
 * directory, with the time it was read from the host (nucleus#970).
 */
export const storedHostCatalogSchema = hostCatalogSchema
  .extend({
    readAt: z.string(),
    cacheStatus: z.enum(["pending", "current", "stale"]).optional(),
  })
  .strict();
export type StoredHostCatalog = z.infer<typeof storedHostCatalogSchema>;
