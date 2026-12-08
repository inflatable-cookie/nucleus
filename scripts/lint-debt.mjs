/** Count findings by file and rule so existing debt cannot be traded between files. */
export function countDiagnostics(diagnostics) {
  const counts = {};
  for (const diagnostic of diagnostics) {
    const key = `${diagnostic.filename}:${diagnostic.code ?? diagnostic.message}`;
    counts[key] = (counts[key] ?? 0) + 1;
  }
  return Object.fromEntries(Object.entries(counts).sort(([a], [b]) => a.localeCompare(b)));
}

/** Return increases and reductions separately; absent entries count as zero. */
export function compareDebt(baseline, counts) {
  const keys = new Set([...Object.keys(baseline), ...Object.keys(counts)]);
  const changes = [...keys].sort().flatMap((key) => {
    const before = baseline[key] ?? 0,
      after = counts[key] ?? 0;
    return before === after ? [] : [{ key, before, after }];
  });
  return {
    increased: changes.filter((change) => change.after > change.before),
    reduced: changes.filter((change) => change.after < change.before),
  };
}
