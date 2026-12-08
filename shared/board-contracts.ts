// Contracts used by the board, owned by the shared domain modules.
export type { HostKind } from "./host-kind";
export { HOST_KIND_LABELS, hostKindOf } from "./host-kind";
export { decisionAnswer, decisionGet, decisionList } from "./rpc/decisions";
export { hostList, hostRemove } from "./rpc/hosts";
export type { ClosedItem, ItemAck, ItemDetail, ItemHistoryEntry } from "./rpc/items";
export {
  itemAssess,
  itemClosed,
  itemDrop,
  itemEdit,
  itemGet,
  itemPark,
  itemReopen,
} from "./rpc/items";
export { laneDocumentEdit, laneDocumentGet, laneStatus } from "./rpc/lanes";
export { leadBoard } from "./rpc/leads";
export { planGet, planSet, plans } from "./rpc/plans";
export { projectManage, projectManagementPreview, projectMerge } from "./rpc/project-management";
export { projectSettings } from "./rpc/project-settings";
export { projectGet, projectSetPlanner, projectUpsert, repositories } from "./rpc/projects";
export type { ProfileCompatibilityHost, ProfileCompatibilityRow } from "./rpc/settings";
export {
  availabilityControl,
  capacityState,
  configureCapacity,
  configurePool,
  configureProfile,
  configureProjectDispatchLimit,
  configureUsage,
  createNucleusProfile,
  listNucleusProfiles,
  queueControl,
  readProfileCompatibility,
  readProfileVocabulary,
  removeNucleusProfile,
  stopThreads,
  updateNucleusProfile,
} from "./rpc/settings";
export { uiSnapshot } from "./rpc/state";
export { saveWorkStorage, workStorage } from "./rpc/work-storage";
export { BACKUP_STALE_AFTER_MS } from "./schema/backup";
export type { DecisionView } from "./schema/decisions";
export { decisionViewSchema } from "./schema/decisions";
export type { LaneDocumentVersion, LaneView } from "./schema/lanes";
export { laneViewSchema } from "./schema/lanes";
export type { BoardLead, BoardLeadLink, LeadListFacts } from "./schema/leads";
export { RESERVED_LEAD_TAGS, boardLeadSchema } from "./schema/leads";
export type { Milestone } from "./schema/milestones";
export { milestoneSchema } from "./schema/milestones";
export type { PlanningPlanSnapshot, ProjectPlan, ProjectPlanWithMilestones } from "./schema/plans";
export { planEntrySchema, planningPlanSnapshotSchema } from "./schema/plans";
export type {
  ProjectManageInput,
  ProjectManagementPreview,
  ProjectMergeInput,
  ProjectMergeResult,
} from "./schema/project-management";
export type {
  ProjectArchiveAudit,
  ProjectSettings,
  ProjectSettingsRow,
} from "./schema/project-settings";
export type {
  Project,
  ProjectTestTemp,
  ProjectTombstone,
  ProjectUpsertInput,
  RepositorySettings,
} from "./schema/projects";
export { projectSchema } from "./schema/projects";
export type { ProfileWeight, UsageLevel } from "./schema/settings/capability";
export {
  DEFAULT_PROFILE_WEIGHT,
  profileCapabilityLevels,
  profileWeightLevels,
  usageLevels,
} from "./schema/settings/capability";
export type {
  CapacityAuthorityState,
  CapacityAuthorityValues,
  CapacityInput,
  PlannerModel,
} from "./schema/settings/capacity";
export { MAX_GLOBAL_SLOTS } from "./schema/settings/capacity";
export type { PoolEntry, Profile } from "./schema/settings/pool";
export { poolSchema, profileSchema } from "./schema/settings/pool";
export type {
  AssignmentRole,
  PlanningRevisions,
  UiBoard,
  UiQueueState,
  UnchangedBoard,
} from "./schema/state";
export type { HoldKind } from "./schema/task-primitives";
export type { HeavyRunView, TaskSummary } from "./schema/task-view";
export type { Task, TaskDetail } from "./schema/tasks";
export { isUnchangedBoard, taskNumberLabel } from "./task-view";
