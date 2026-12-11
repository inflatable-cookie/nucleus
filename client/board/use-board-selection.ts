import { useState } from "react";

/** Own the mutually exclusive board records: one task, decision, lead or papercut is open at a time. */
export function useBoardSelection() {
  const [rustTaskId, setRustTaskId] = useState<string | null>(null);
  const [selectedLeadId, setSelectedLeadId] = useState<string | null>(null);
  const [openPapercutId, setOpenPapercutId] = useState<string | null>(null);
  const [openDecisionId, setOpenDecisionId] = useState<string | null>(null);
  const [recordProject, setRecordProject] = useState<string>();
  // Opening a task, decision, lead or papercut closes whichever other record was open.
  const clearSelection = () => {
    setRecordProject(undefined);
    setRustTaskId(null);
    setSelectedLeadId(null);
    setOpenPapercutId(null);
    setOpenDecisionId(null);
  };
  const selectRustTask = (id: string) => {
    clearSelection();
    setRustTaskId(id);
  };
  const selectDecision = (id: string, project?: string) => {
    clearSelection();
    setRecordProject(project);
    setOpenDecisionId(id);
  };
  const selectLead = (id: string, project?: string) => {
    clearSelection();
    setRecordProject(project);
    setSelectedLeadId(id);
  };
  const selectPapercut = (id: string, project?: string) => {
    clearSelection();
    setRecordProject(project);
    setOpenPapercutId(id);
  };
  return {
    recordProject,
    rustTaskId,
    setRustTaskId,
    selectedLeadId,
    setSelectedLeadId,
    openPapercutId,
    setOpenPapercutId,
    openDecisionId,
    setOpenDecisionId,
    selectRustTask,
    selectDecision,
    selectLead,
    selectPapercut,
    clearSelection,
  };
}
