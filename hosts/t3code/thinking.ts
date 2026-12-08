import { z } from "zod";
import {
  canonicalThinkingValue,
  isThinkingLevel,
  type ProviderTranslation,
  type ThinkingLevel,
} from "../../shared/profile-vocabulary";
import { optionDescriptor, type RuntimeMode } from "./config";
import { t3codeVocabulary } from "./vocabulary";

/** T3 thinking carriers in the board's normalized provider catalog. */
export type Descriptor = z.infer<typeof optionDescriptor>;
type SelectDescriptor = Extract<Descriptor, { type: "select" }>;
export type ConfigModel = {
  slug: string;
  name: string;
  capabilities: { optionDescriptors: Descriptor[] };
};
export type ConfigProvider = {
  instanceId: string;
  enabled: boolean;
  status: string;
  supportedRuntimeModes: RuntimeMode[];
  models: ConfigModel[];
};

/**
 * Whether a descriptor is a provider's own thought-level control: a select with
 * `role: "reasoning"`, or one of the option ids T3's own client reads a level
 * from. The id list is the host table's (`vocabulary.thinkingSelects`), so the
 * catalog, the editor and the fence agree on which option carries the level.
 */
const isReasoningDescriptor = (descriptor: Descriptor): descriptor is SelectDescriptor =>
  descriptor.type === "select" &&
  (descriptor.role === "reasoning" ||
    (t3codeVocabulary.thinkingSelects ?? []).includes(descriptor.id));

/** The model's own descriptors, as the nightly reports them (absent or null is none). */
export const modelDescriptors = (model: ConfigModel): readonly Descriptor[] =>
  model.capabilities.optionDescriptors;

/** Whether this provider instance reports any model option at all. */
const providerReportsOptions = (provider: ConfigProvider): boolean =>
  provider.models.some((model) => modelDescriptors(model).length > 0);

export type ModelThinking =
  | { state: "carrier"; carrier: SelectDescriptor }
  | { state: "unsettled" }
  | { state: "absent" };

/** The canonical level and native value the table reads from one carrier choice. */
const levelOf = (
  translation: ProviderTranslation | undefined,
  value: string,
): ThinkingLevel | null =>
  translation ? canonicalThinkingValue(translation, value) : isThinkingLevel(value) ? value : null;

/**
 * This provider's thinking carrier for one model. The table's own `thinkingOption`
 * wins when the model reports it (Pi's `thinking`, Claude's and FX's `effort`);
 * every other provider rides T3's own reasoning select.
 */
export function t3ModelThinking(
  provider: ConfigProvider,
  model: ConfigModel,
  translation: ProviderTranslation | undefined,
): ModelThinking {
  const descriptors = modelDescriptors(model);
  const carrier =
    (translation?.thinkingOption
      ? descriptors.find(
          (descriptor) =>
            descriptor.id === translation.thinkingOption && descriptor.type === "select",
        )
      : undefined) ??
    descriptors.find(
      (descriptor) =>
        isReasoningDescriptor(descriptor) &&
        (descriptor.role === "reasoning" ||
          descriptor.options.some((choice) => levelOf(translation, choice.id) !== null)),
    );
  if (carrier && carrier.type === "select")
    return {
      state: "carrier",
      carrier,
    };
  // No carrier in this model's own list. A provider that is not ready, or that
  // reports no options on any model, is mid-probe: T3's initial snapshots report
  // `status: "warning"` with no descriptors until the provider answers.
  if (provider.status !== "ready" || !providerReportsOptions(provider))
    return { state: "unsettled" };
  return { state: "absent" };
}
