import cloudflare from '@cloudflare/oxlint-config';
import { defineConfig } from 'oxlint';

export default defineConfig({
  ...cloudflare,
  rules: {
    ...cloudflare.rules,
    // Formatting is owned by the upcoming formatter migration.
    curly: 'off',
    // Preserve existing array type spelling until the formatter migration.
    'typescript/array-type': 'off',
    // Preserve existing import formatting until the formatter migration.
    'import/consistent-type-specifier-style': 'off',
    // Preserve existing import formatting until the formatter migration.
    'typescript/consistent-type-imports': 'off',
    // Preserve numeric literal formatting until the formatter migration.
    'unicorn/numeric-separators-style': 'off',
  },
});
