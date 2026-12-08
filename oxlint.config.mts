import cloudflare from "@cloudflare/oxlint-config";
import { defineConfig } from "oxlint";

export default defineConfig({
  ...cloudflare,
  // Scoped debt hides some existing ESLint directives; the full ratchet checks their use.
  options: {
    ...cloudflare.options,
    reportUnusedDisableDirectives: process.env.NUCLEUS_LINT_DEBT ? "error" : "off",
  },
  overrides: [
    ...(cloudflare.overrides ?? []),
    ...(process.env.NUCLEUS_LINT_DEBT
      ? []
      : [
          // Existing @nkzw/no-instanceof findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**", "test/**"], rules: { "@nkzw/no-instanceof": "off" } },
          // Existing eqeqeq findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**", "shared/**"], rules: { eqeqeq: "off" } },
          // Existing import/no-namespace findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**", "test/**"], rules: { "import/no-namespace": "off" } },
          // Existing no-console findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**", "scripts/**", "test/**"], rules: { "no-console": "off" } },
          // Existing no-control-regex findings in these paths are deferred and counted by the ratchet.
          { files: ["scripts/**", "shared/**"], rules: { "no-control-regex": "off" } },
          // Existing no-empty findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "no-empty": "off" } },
          // Existing no-promise-executor-return findings in these paths are deferred and counted by the ratchet.
          { files: ["scripts/**", "test/**"], rules: { "no-promise-executor-return": "off" } },
          // Existing no-regex-spaces findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "no-regex-spaces": "off" } },
          // Existing no-unsafe-optional-chaining findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "no-unsafe-optional-chaining": "off" } },
          // Existing no-unused-vars findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "no-unused-vars": "off" } },
          // Existing no-useless-assignment findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**"], rules: { "no-useless-assignment": "off" } },
          // Existing no-useless-escape findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "no-useless-escape": "off" } },
          // Existing object-shorthand findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "object-shorthand": "off" } },
          // Existing oxc/no-accumulating-spread findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "oxc/no-accumulating-spread": "off" } },
          // Existing prefer-const findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "prefer-const": "off" } },
          // Existing quality/no-array-filter-map findings in these paths are deferred and counted by the ratchet.
          {
            files: ["client/**", "shared/**", "test/**"],
            rules: { "quality/no-array-filter-map": "off" },
          },
          // Existing quality/no-chained-type-assertions findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "quality/no-chained-type-assertions": "off" } },
          // Existing quality/no-conditional-empty-object-spread findings in these paths are deferred and counted by the ratchet.
          {
            files: ["client/**", "hosts/**", "scripts/**", "shared/**", "test/**"],
            rules: { "quality/no-conditional-empty-object-spread": "off" },
          },
          // Existing quality/no-known-value-widening findings in these paths are deferred and counted by the ratchet.
          {
            files: ["client/**", "scripts/**", "shared/**", "test/**"],
            rules: { "quality/no-known-value-widening": "off" },
          },
          // Existing quality/no-object-parameters findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**", "test/**"], rules: { "quality/no-object-parameters": "off" } },
          // Existing quality/no-reflect-get findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "quality/no-reflect-get": "off" } },
          // Existing quality/no-unknown-returns findings in these paths are deferred and counted by the ratchet.
          {
            files: ["client/**", "shared/**", "test/**"],
            rules: { "quality/no-unknown-returns": "off" },
          },
          // Existing quality/no-unsafe-dictionary-type findings in these paths are deferred and counted by the ratchet.
          {
            files: ["client/**", "scripts/**", "shared/**", "test/**"],
            rules: { "quality/no-unsafe-dictionary-type": "off" },
          },
          // Existing react-hooks/exhaustive-deps findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**"], rules: { "react-hooks/exhaustive-deps": "off" } },
          // Existing react-hooks/rules-of-hooks findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "react-hooks/rules-of-hooks": "off" } },
          // Existing react/immutability findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**"], rules: { "react/immutability": "off" } },
          // Existing react/no-children-prop findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "react/no-children-prop": "off" } },
          // Existing react/no-unescaped-entities findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**"], rules: { "react/no-unescaped-entities": "off" } },
          // Existing react/purity findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**"], rules: { "react/purity": "off" } },
          // Existing react/set-state-in-effect findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**"], rules: { "react/set-state-in-effect": "off" } },
          // Existing require-yield findings in these paths are deferred and counted by the ratchet.
          { files: ["scripts/**"], rules: { "require-yield": "off" } },
          // Existing typescript/no-explicit-any findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "typescript/no-explicit-any": "off" } },
          // Existing typescript/no-floating-promises findings in these paths are deferred and counted by the ratchet.
          { files: ["scripts/**", "test/**"], rules: { "typescript/no-floating-promises": "off" } },
          // Existing typescript/no-import-type-side-effects findings in these paths are deferred and counted by the ratchet.
          {
            files: ["client/**", "test/**"],
            rules: { "typescript/no-import-type-side-effects": "off" },
          },
          // Existing typescript/no-misused-promises findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**", "test/**"], rules: { "typescript/no-misused-promises": "off" } },
          // Existing typescript/no-misused-spread findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "typescript/no-misused-spread": "off" } },
          // Existing typescript/no-non-null-assertion findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "typescript/no-non-null-assertion": "off" } },
          // Existing typescript/no-unnecessary-type-assertion findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "typescript/no-unnecessary-type-assertion": "off" } },
          // Existing typescript/no-unsafe-argument findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "typescript/no-unsafe-argument": "off" } },
          // Existing typescript/no-unsafe-assignment findings in these paths are deferred and counted by the ratchet.
          { files: ["shared/**", "test/**"], rules: { "typescript/no-unsafe-assignment": "off" } },
          // Existing typescript/no-unsafe-call findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**", "test/**"], rules: { "typescript/no-unsafe-call": "off" } },
          // Existing typescript/no-unsafe-member-access findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "typescript/no-unsafe-member-access": "off" } },
          // Existing typescript/no-unsafe-return findings in these paths are deferred and counted by the ratchet.
          { files: ["shared/**", "test/**"], rules: { "typescript/no-unsafe-return": "off" } },
          // Existing typescript/no-unsafe-type-assertion findings in these paths are deferred and counted by the ratchet.
          { files: ["test/**"], rules: { "typescript/no-unsafe-type-assertion": "off" } },
          // Existing typescript/require-array-sort-compare findings in these paths are deferred and counted by the ratchet.
          {
            files: ["scripts/**", "test/**"],
            rules: { "typescript/require-array-sort-compare": "off" },
          },
          // Existing typescript/switch-exhaustiveness-check findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**"], rules: { "typescript/switch-exhaustiveness-check": "off" } },
          // Existing typescript/unbound-method findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**", "test/**"], rules: { "typescript/unbound-method": "off" } },
          // Existing typescript/use-unknown-in-catch-callback-variable findings in these paths are deferred and counted by the ratchet.
          {
            files: ["client/**", "test/**"],
            rules: { "typescript/use-unknown-in-catch-callback-variable": "off" },
          },
          // Existing unicorn/consistent-function-scoping findings in these paths are deferred and counted by the ratchet.
          {
            files: ["client/**", "hosts/**", "scripts/**", "shared/**", "test/**"],
            rules: { "unicorn/consistent-function-scoping": "off" },
          },
          // Existing unicorn/no-hex-escape findings in these paths are deferred and counted by the ratchet.
          { files: ["scripts/**", "shared/**"], rules: { "unicorn/no-hex-escape": "off" } },
          // Existing unicorn/no-useless-spread findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**", "test/**"], rules: { "unicorn/no-useless-spread": "off" } },
          // Existing unicorn/prefer-top-level-await findings in these paths are deferred and counted by the ratchet.
          { files: ["client/**"], rules: { "unicorn/prefer-top-level-await": "off" } },
        ]),
  ],
  rules: {
    ...cloudflare.rules,
    // Formatting is owned by the upcoming formatter migration.
    curly: "off",
    // Preserve existing array type spelling until the formatter migration.
    "typescript/array-type": "off",
    // Preserve existing import formatting until the formatter migration.
    "import/consistent-type-specifier-style": "off",
    // Preserve existing import formatting until the formatter migration.
    "typescript/consistent-type-imports": "off",
    // Preserve numeric literal formatting until the formatter migration.
    "unicorn/numeric-separators-style": "off",
  },
});
