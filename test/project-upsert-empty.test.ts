import { test } from "node:test";
import assert from "node:assert/strict";
import { projectSchema, projectUpsertInputSchema } from "../shared/schema/projects";

// nucleus#2114: an active project with no repositories is a native shape. The Settings editor and
// the board chooser both send it without a primary, and the stored record carries `primary: null`.

const repo = (name: string) => ({ origin: `acme/${name}`, path: "" });

void test("2114: an empty active project saves a rename without a primary", () => {
  // The chooser's rename payload (client/project-selector-actions.ts) for a project with no repositories.
  const rename = { key: "suite", name: "Suite renamed", repositories: [] };
  const parsed = projectUpsertInputSchema.safeParse(rename);
  assert.equal(parsed.success, true, parsed.success ? "" : JSON.stringify(parsed.error.issues));
});

void test("2114: the Settings editor's save for an empty project parses without a primary", () => {
  // project-editor.tsx projectInput(): no primary for fewer than two repositories, and the flags it sends.
  const save = {
    key: "suite",
    name: "Suite",
    repositories: [],
    requireUpToDateBase: true,
    preMergeCheck: null,
  };
  assert.equal(projectUpsertInputSchema.safeParse(save).success, true);
});

void test("2114: the stored empty project round-trips with primary null", () => {
  const stored = {
    key: "suite",
    name: "Suite renamed",
    version: 4,
    repositories: [],
    primary: null,
    testTemp: "ram",
  };
  assert.equal(projectSchema.safeParse(stored).success, true);
});

void test("2114: one repository still saves without a primary, as the chooser and editor omit it", () => {
  const input = { key: "alder", name: "Alder", repositories: [repo("alder")] };
  assert.equal(projectUpsertInputSchema.safeParse(input).success, true);
});

void test("2114: several repositories still need a primary", () => {
  const input = {
    key: "suite",
    name: "Suite",
    repositories: [repo("suite"), repo("suite-web")],
  };
  assert.equal(projectUpsertInputSchema.safeParse(input).success, false);
  const withPrimary = { ...input, primary: repo("suite") };
  assert.equal(projectUpsertInputSchema.safeParse(withPrimary).success, true);
});

void test("2114: a project with no repositories cannot name a primary", () => {
  const input = { key: "suite", name: "Suite", repositories: [], primary: repo("suite") };
  assert.equal(projectUpsertInputSchema.safeParse(input).success, false);
});
