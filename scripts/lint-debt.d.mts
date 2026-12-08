export type LintDiagnostic = { filename: string; code?: string; message: string };
export type DebtCounts = Record<string, number>;
export type DebtChange = { key: string; before: number; after: number };
export function countDiagnostics(diagnostics: LintDiagnostic[]): DebtCounts;
export function compareDebt(
  baseline: DebtCounts,
  counts: DebtCounts,
): { increased: DebtChange[]; reduced: DebtChange[] };
