import { Channel, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type AgentInfo = {
  id: string;
  name: string;
  status:
    | "ready"
    | "not_installed"
    | "config_only"
    | "not_responding"
    | "server_stopped"
    | "no_model";
  auth: "signed_in" | "signed_out" | "api_key" | "not_required" | "unknown";
  version: string | null;
  binary: string | null;
  model: string | null;
  capabilities: ("code" | "web_search" | "local")[];
};

export type Namespace = { id: number; name: string; kind: "project" | "business" | "personal" };

export type RunStatus = "running" | "succeeded" | "failed" | "cancelled";
export type DagRun = {
  id: number;
  request: string;
  cwd: string;
  status: RunStatus;
  error: string | null;
  createdAt: number;
};
export type NodeStatus =
  | "pending"
  | "running"
  | "awaiting_approval"
  | "succeeded"
  | "failed"
  | "skipped"
  | "cancelled";
type PlannedNode = {
  key: string;
  title: string;
  prompt: string;
  dependsOn: string[];
  writes: boolean;
  /** Names of the tool server and the skill it works with. */
  tools: string | null;
  skill: string | null;
};
type NodeChange = {
  status: NodeStatus;
  agentId: string | null;
  error: string | null;
  /** Set while there are file changes to undo. */
  auditId: number | null;
  changes: string[];
};
export type DagNode = PlannedNode & NodeChange & { output: string | null };
export type DagRunDetail = { run: DagRun; nodes: DagNode[] };

export type DagEvent =
  | { type: "planned"; nodes: PlannedNode[] }
  | ({ type: "node"; key: string } & NodeChange)
  | { type: "output"; key: string; text: string }
  | { type: "finished"; status: RunStatus; error: string | null };

export type RunStarted = { runId: number; masked: number };

export type AudioSources = { microphone: boolean; computer: boolean };
/** Without a namespace, it is a spoken request. */
export type RecorderState =
  | { state: "idle" }
  | {
      state: "recording";
      namespaceId: number | null;
      startedAt: number;
      sources: AudioSources;
      /** Microphone, then computer, from 0 to 1. */
      levels: [number, number];
      problem: string | null;
    }
  | { state: "transcribing"; namespaceId: number | null; percent: number };

/** A recording that is not text yet. Its ID is also when it started. */
export type LeftRecording = { id: number; seconds: number };
export type Transcribed = { logId: number; masked: number };
export type Fact = {
  id: number;
  kind: "fact" | "summary" | "action_item";
  content: string;
  createdAt: number;
};
export type Meeting = {
  id: number;
  startedAt: number;
  transcript: string;
  organized: boolean;
  facts: Fact[];
};
export type MemoryStatus = {
  agentId: string | null;
  waiting: number;
  working: boolean;
  problem: string | null;
};
export type ModelInfo = {
  id: "speech-large" | "speech-small" | "search";
  name: string;
  bytes: number;
  ready: boolean;
};

export type Hit = { source: "log" | "fact"; id: number; content: string; createdAt: number };

export type FolderReport = {
  complete: boolean;
  fields: {
    name: string;
    evidence: string[];
    suggestions: { name: string; agentId: string | null; reason: string }[];
  }[];
};

export type ServerCommand = {
  name: string;
  command: string;
  args: string[];
  /** Names of environment variables, never values. */
  env: string[];
};
export type McpServer = ServerCommand & { id: number; tools: string[] };

export type Skill = {
  id: number;
  name: string;
  description: string;
  version: number;
  status: "draft" | "dry_run_passed" | "active" | "retired";
  path: string;
  manifest: string;
  /** JSON, by script name. */
  scripts: Record<string, string>;
  problem: string | null;
};
export type DryRunReport = {
  passed: boolean;
  steps: {
    script: string;
    action: string;
    outcome: "done" | "would_ask" | "failed";
    detail: string | null;
  }[];
};

export type ObservedApp = { id: string; name: string };
export type ObserverStatus = {
  running: boolean;
  enabled: boolean;
  namespaceId: number | null;
  apps: ObservedApp[];
};
export type Observed = {
  steps: number;
  patterns: {
    steps: { app: string; kind: "text" | "button" | "choice" | "list" | "menu" | "other" }[];
    times: number;
  }[];
};

export type Permission = "granted" | "denied" | "not_asked" | "unknown" | "not_needed";
export type PermissionKind = "microphone" | "computerSound" | "accessibility";
export type Permissions = Record<PermissionKind, Permission>;

export type AllowedDir = { path: string; access: "read" | "write"; grantedAt: number };

export type ApprovalRequest = {
  requestId: string;
  actor: string;
  action: string;
  expiresAt: number;
};

export type AuditEntry = {
  id: number;
  requestId: string;
  at: number;
  actor: string;
  action: string;
  tier: 0 | 1 | 2;
  decision: "auto" | "pending" | "approved" | "denied" | "expired";
};

export type IpcError = { code: string; message: string };

export function errorMessage(error: unknown): string {
  const text =
    typeof error === "object" && error !== null && "message" in error
      ? String(error.message)
      : String(error);
  return text.charAt(0).toUpperCase() + text.slice(1);
}

export function errorCode(error: unknown): string | null {
  return typeof error === "object" && error !== null && "code" in error ? String(error.code) : null;
}

export const listAgents = () => invoke<AgentInfo[]>("list_agents");
export const refreshAgents = () => invoke<AgentInfo[]>("refresh_agents");

export const listNamespaces = () => invoke<Namespace[]>("list_namespaces");
export const createNamespace = (name: string, kind: Namespace["kind"]) =>
  invoke<Namespace>("create_namespace", { name, kind });
export const deleteNamespace = (namespaceId: number) =>
  invoke<void>("delete_namespace", { namespaceId });

export type NewRequest = {
  namespaceId: number;
  text: string;
  cwd: string;
  /** null: split the request into steps and pick an agent for each. */
  agentId: string | null;
  allowChanges: boolean;
};
export const submitRequest = (request: NewRequest, onEvent: (event: DagEvent) => void) =>
  invoke<RunStarted>("submit_request", { ...request, onEvent: new Channel(onEvent) });
export const cancelRun = (runId: number) => invoke<void>("cancel_run", { runId });
export const listRuns = (namespaceId: number, beforeId: number | null, limit: number) =>
  invoke<DagRun[]>("list_runs", { namespaceId, beforeId, limit });
export const getRun = (namespaceId: number, runId: number) =>
  invoke<DagRunDetail | null>("get_run", { namespaceId, runId });
export const rollback = (auditId: number) => invoke<string[]>("rollback", { auditId });

export const searchMemory = (namespaceId: number, query: string, limit: number) =>
  invoke<Hit[]>("search_memory", { namespaceId, query, limit });
export const listFacts = (namespaceId: number, beforeId: number | null, limit: number) =>
  invoke<Fact[]>("list_facts", { namespaceId, beforeId, limit });
export const memoryStatus = (namespaceId: number) =>
  invoke<MemoryStatus>("memory_status", { namespaceId });
export const setMemoryAgent = (namespaceId: number, agentId: string | null) =>
  invoke<void>("set_memory_agent", { namespaceId, agentId });

export const listModels = () => invoke<ModelInfo[]>("list_models");
export const downloadModel = (modelId: string, onProgress: (bytes: number) => void) =>
  invoke<void>("download_model", { modelId, onProgress: new Channel(onProgress) });
export const cancelDownload = () => invoke<void>("cancel_download");

export const recorderState = () => invoke<RecorderState>("recorder_state");
export const startRecording = (namespaceId: number, sources: AudioSources) =>
  invoke<void>("start_recording", { namespaceId, sources });
export const stopRecording = () => invoke<Transcribed>("stop_recording");
export const cancelTranscription = () => invoke<void>("cancel_transcription");
export const startVoice = () => invoke<void>("start_voice");
export const stopVoice = () => invoke<string>("stop_voice");
export const listMeetings = (namespaceId: number, beforeId: number | null, limit: number) =>
  invoke<Meeting[]>("list_meetings", { namespaceId, beforeId, limit });
export const deleteMeeting = (namespaceId: number, meetingId: number) =>
  invoke<void>("delete_meeting", { namespaceId, meetingId });
export const listRecordings = (namespaceId: number) =>
  invoke<LeftRecording[]>("list_recordings", { namespaceId });
export const transcribeRecording = (namespaceId: number, recordingId: number) =>
  invoke<Transcribed>("transcribe_recording", { namespaceId, recordingId });
export const deleteRecording = (namespaceId: number, recordingId: number) =>
  invoke<void>("delete_recording", { namespaceId, recordingId });

export const scanFolder = (path: string) => invoke<FolderReport>("scan_folder", { path });

export const listAllowedDirs = () => invoke<AllowedDir[]>("list_allowed_dirs");
export const addAllowedDir = (access: AllowedDir["access"]) =>
  invoke<AllowedDir | null>("add_allowed_dir", { access });
export const removeAllowedDir = (path: string) => invoke<void>("remove_allowed_dir", { path });
export const pickFolder = () => invoke<string | null>("pick_folder");

export const listMcpServers = () => invoke<McpServer[]>("list_mcp_servers");
export const addMcpServer = (config: ServerCommand) =>
  invoke<McpServer>("add_mcp_server", { config });
export const removeMcpServer = (serverId: number) =>
  invoke<void>("remove_mcp_server", { serverId });

export const listSkills = (namespaceId: number) => invoke<Skill[]>("list_skills", { namespaceId });
export const draftSkill = (namespaceId: number, task: string) =>
  invoke<number>("draft_skill", { namespaceId, task });
export const cancelDraft = () => invoke<void>("cancel_draft");
export const saveSkill = (namespaceId: number, skillId: number, manifest: string) =>
  invoke<number>("save_skill", { namespaceId, skillId, manifest });
/** Without a folder, the scripts are tried in an empty one. */
export const dryRunSkill = (namespaceId: number, skillId: number, folder: string | null) =>
  invoke<DryRunReport>("dry_run_skill", { namespaceId, skillId, folder });
export const activateSkill = (namespaceId: number, skillId: number) =>
  invoke<void>("activate_skill", { namespaceId, skillId });
export const retireSkill = (namespaceId: number, skillId: number) =>
  invoke<void>("retire_skill", { namespaceId, skillId });

export const observerStatus = () => invoke<ObserverStatus>("observer_status");
export const setObserver = (namespaceId: number, enabled: boolean, allowlist: ObservedApp[]) =>
  invoke<void>("set_observer", { namespaceId, enabled, allowlist });
export const listRunningApps = () => invoke<ObservedApp[]>("list_running_apps");
export const listPatterns = (namespaceId: number) =>
  invoke<Observed>("list_patterns", { namespaceId });
export const forgetObservations = (namespaceId: number) =>
  invoke<void>("forget_observations", { namespaceId });

export const listPermissions = () => invoke<Permissions>("list_permissions");
export const requestPermission = (kind: PermissionKind) =>
  invoke<void>("request_permission", { kind });

export const listPendingApprovals = () => invoke<ApprovalRequest[]>("list_pending_approvals");
export const resolveApproval = (requestId: string, approved: boolean) =>
  invoke<void>("resolve_approval", { requestId, approved });

export const listAuditLog = (beforeId: number | null, limit: number) =>
  invoke<AuditEntry[]>("list_audit_log", { beforeId, limit });

export const onApprovalRequested = (handler: (request: ApprovalRequest) => void) =>
  listen<ApprovalRequest>("approval-requested", (event) => handler(event.payload));
export const onApprovalResolved = (handler: (requestId: string) => void) =>
  listen<string>("approval-resolved", (event) => handler(event.payload));
export const onRecorderChanged = (handler: (state: RecorderState) => void) =>
  listen<RecorderState>("recorder-changed", (event) => handler(event.payload));
export const onObserverChanged = (handler: () => void) => listen("observer-changed", handler);
export const onMemoryChanged = (handler: () => void): Promise<UnlistenFn> =>
  listen("memory-changed", handler);
export const onOpenPalette = (handler: () => void): Promise<UnlistenFn> =>
  listen("open-palette", handler);
