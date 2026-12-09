import { existsSync } from "node:fs";
import { isAbsolute } from "node:path";

// Check the test worker's temporary root before product imports.
if (process.env.NODE_TEST_CONTEXT && /\.test\.(?:[cm]?[jt]s|[jt]sx)$/.test(process.argv[1] ?? "")) {
  const scratch = process.env.TMPDIR;
  if (!scratch || !isAbsolute(scratch) || !existsSync(scratch))
    throw Error("Tests require an existing absolute TMPDIR for isolated runtime state");
}
