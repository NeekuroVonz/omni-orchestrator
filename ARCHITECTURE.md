# Architecture

Rules, invariants and the database schema are in [CLAUDE.md](CLAUDE.md). This file covers how the modules fit together. Signatures are the agreed shape; adjust them here first if implementation shows a better one.

## Overview

```mermaid
flowchart TB
  UI["React UI<br/>src/ipc.ts"] <-->|invoke, channels, events| CMD["commands.rs"]
  CMD --> ORC["orchestrator<br/>router, dag_engine, tool_loop, profiler"]
  CMD --> PER["perception<br/>audio, whisper, observer"]
  ORC --> MEM["memory<br/>hybrid_search, consolidator, skills"]
  ORC --> AG["agents<br/>detector, pty_adapter, mcp_client"]
  PER --> MEM
  AG --> SEC["security<br/>redactor, permission_gate"]
  MEM --> SEC
  SEC --> DB[("omni.db")]
  MEM --> DB
  AG --> EXT["Agent CLIs, MCP servers"]
```

One process. No separate daemon: closing the window hides it to the tray, and background work continues until the user quits.

**A request, end to end**

1. The UI sends the request text and the active namespace.
2. `dag_engine` fetches related notes from the namespace with `hybrid_search`, and `router` asks one ready agent to split the request into a graph. If the user chose an agent, there is no planning: the request is one node.
3. The graph is validated: no cycles, known dependencies, at most 20 nodes. If it is invalid or no agent can plan, the request becomes a single node.
4. `dag_engine` starts every node whose dependencies succeeded, up to 4 at a time.
5. Each node passes through `PermissionGate`, then `pty_adapter`. A node with a tool server or a skill with scripts goes through `tool_loop`, which asks the gate again for every use. Status and output stream to the UI.
6. Each node's redacted output is stored in `dag_nodes`. If every node succeeded, the request and its final results are added to `episodic_logs`.

## Data on disk

```
~/.omni-orchestrator/
  omni.db                All app data
  backups/<audit_id>/    Previous contents of one file, for rollback
  backups/run-<id>/      Copy of a folder during a write run; afterwards, only the files it changed
  skills/drafts/<ns>-<name>-v<n>/   Generated and edited skills, never run outside a dry run
  skills/active/<ns>-<name>-v<n>/   Approved skills
  models/                Whisper and embedding models
  recordings/<ns>-<ms>/  Audio of a meeting that is not text yet
  recordings/voice/      Audio of a spoken request, deleted as soon as it is text
  tmp/<id>/              Where a tool server runs. Deleted when it stops, and at the next start
  empty/                 Always empty. Agents that need no files run here
```

The directory is created with user-only permissions (`0700` on macOS; the profile directory's inherited ACL on Windows).

## Modules

### security (Phase 1)

```rust
// redactor.rs
pub struct Redacted(String);                 // private field: only redact() builds one
impl Redacted { pub fn as_str(&self) -> &str; }

pub struct Redaction { pub text: Redacted, pub findings: Vec<Finding> }
pub struct Finding { pub kind: SecretKind, pub count: usize }   // never holds the secret
pub fn redact(input: &str) -> Redaction;
```

Order: private key blocks, known token formats (Anthropic, OpenAI, Google, AWS, GitHub, Slack, JWT), URLs with embedded passwords, `KEY=value` and `"key": "value"` pairs with sensitive names, then high-entropy strings. The entropy pass skips UUIDs, git hashes and file paths. Matches become `[REDACTED:<kind>]`, and the original is not kept.

```rust
// permission_gate.rs
pub enum Tier { ReadOnly, WorkspaceWrite, Destructive }

pub enum Action {
    Read { path: PathBuf },
    Write { path: PathBuf },
    Delete { path: PathBuf },
    Command { program: String, args: Vec<String>, cwd: PathBuf },
    AgentRun { agent: &'static str, cwd: PathBuf, mode: AgentMode },
    SetAside { path: PathBuf },                                  // move into backups/
    DeleteNamespace { id: i64, name: String },
    External { target: String, body: Redacted },
    AddServer(ServerCommand), StartServer(ServerCommand),        // { name, command, args, env names }
    CallTool { server: String, tool: String, arguments: Redacted },
    ActivateSkill { namespace: i64, id: i64, name: String, version: i64, sha256: String, diff: Redacted },
    ForgetObservations { namespace: i64, name: String },
}

pub enum AgentMode { ReadOnly, Write { snapshot: Option<Snapshot> } }  // no snapshot: Tier 2

pub fn classify(action: &Action, dirs: &[AllowedDir]) -> Tier;    // pure, table-tested

pub struct Permit { /* private; not Clone */ }                   // holds the approved Action

impl PermissionGate {
    /// Tier 0 and 1 return at once. Tier 2 waits for resolve() or a 5-minute timeout.
    pub async fn authorize(&self, actor: &str, action: Action) -> Result<Permit, GateError>;
    /// The same, but `cancel` withdraws the question and counts as a no.
    pub async fn authorize_until(&self, actor: &str, action: Action, cancel: &CancellationToken)
        -> Result<Permit, GateError>;
    pub async fn needs_approval(&self, action: Action) -> Result<bool, GateError>;
    pub fn resolve(&self, request_id: &str, approved: bool) -> Result<(), GateError>;
    pub fn pending(&self) -> Vec<ApprovalRequest>;
}
```

Executors take the `Permit` by value and act on the `Action` inside it, so what runs is exactly what was approved. If the audit row cannot be written, the action does not run.

- A folder that contains the app's data directory, or is inside it, cannot be added. That rules out the home directory.
- Paths shown for approval have control and bidirectional characters escaped, so a name cannot disguise itself.
- `workspace.rs` makes every change undoable. `snapshot` copies a folder before a write run and is the only way to build a `Snapshot`, so a write run cannot be Tier 1 without one. `record_changes` compares the folder with the copy afterwards. `rollback` restores old contents and moves created files to `backups/`, so an undo can itself be undone.
- A folder with over 50,000 files or 1 GB, or one that cannot be read in full, gets no snapshot. The write run then needs approval, and the prompt says that there is no copy to undo from.
- Links inside a folder are neither copied nor followed.

### agents (Phases 1 and 2; MCP in Phase 4)

```rust
// detector.rs
pub struct AgentInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub status: AgentStatus,                 // Ready | NotInstalled | ConfigOnly | NotResponding | ServerStopped | NoModel
    pub binary: Option<PathBuf>,             // None: not installed
    pub version: Option<String>,
    pub model: Option<String>,               // Ollama only
    pub auth: AuthStatus,                    // SignedIn | SignedOut | ApiKey | NotRequired | Unknown
    pub capabilities: &'static [Capability],
}
pub async fn detect_all(env: &DetectEnv) -> Vec<AgentInfo>;      // env is injected for tests

// pty_adapter.rs
pub enum AgentEvent { Output { text: Redacted }, Exited { code: u32, reason: ExitReason } }  // Finished | Cancelled | TimedOut
pub fn spawn(spec: &AgentSpec, agent: &AgentInfo, env: &DetectEnv, prompt: &Redacted, permit: Permit,
             cancel: CancellationToken) -> Result<mpsc::Receiver<AgentEvent>, AgentError>;
// The mode comes from the permit. A run is stopped after 30 minutes.
```

`AgentSpec` is one row in a static table: binary name, config directory, auth probe, read-only and edit arguments, and how to read the reply from its JSON output. `ApiKey` means only that a key variable is set. The agent inherits it from the login shell's environment; the app never stores it or sends it to the UI.

**Detection rules**

- **Do not trust the process `PATH`.** A macOS app opened from Finder gets only the system directories, which miss `~/.local/bin` and Homebrew. Search `PATH`, then the login shell's (5-second limit), then known install directories. On Windows, honor `PATHEXT` and check `%APPDATA%\npm` and `%LOCALAPPDATA%\Programs`.
- **Only a binary counts as installed.** A leftover config directory is shown as "config found, not installed".
- Each probe has a 5-second limit and runs in parallel. One failure never hides the other agents.
- Probes run local status commands only. They never send a prompt.

**Known agents.** Checked on macOS on 2026-12-24. The exact arguments are in `agents/mod.rs`.

| Agent | Binary | Config | How it is kept read-only | How it edits files | Sign-in check | Tried for real |
|---|---|---|---|---|---|---|
| Claude Code 2.1.283 | `claude` | `~/.claude` | `--restricted --tools Read,Glob,Grep --strict-mcp-config`. Plan mode alone still runs the user's hooks | Adds the `Edit` and `Write` tools with `--permission-mode acceptEdits` | `claude auth status` | Started with only those tools. No reply: the sign-in had expired |
| Antigravity 1.6.4 | `agy` | `~/.gemini/antigravity-cli` | `--mode accept-edits --sandbox`, with `write_file` and `command` denied through `--settings` | The same, with only `command` denied | None found: `Unknown` | Yes, both modes |
| Gemini CLI 0.68.0 | `gemini` | `~/.gemini` | `--approval-mode plan`, no extensions or MCP servers | `--approval-mode auto_edit` | None found: `Unknown` | Starts, but Google no longer accepts this account type |
| Codex | `codex` | `~/.codex` | `exec --sandbox read-only --ignore-user-config` | `--sandbox workspace-write`: also runs commands, without network access | `codex login status` | No: not installed. Arguments come from its public source |
| Ollama 0.40.2 | `ollama` | `~/.ollama` | It has no tools | It cannot | Not required; status is whether the server accepts a connection | No: the server was off |

**Known limits**

- Antigravity's plan mode is not used, because it often answers with "I created a plan" instead of a reply. Its default mode is never used: in a test it wrote outside the folder and ran a command without asking.
- Antigravity stops without a reply when it tries something that is denied. The engine treats the empty reply as a failure and moves to the next agent.
- Only Antigravity's edit mode has been tried for real. The others come from each CLI's help and source.
- Gemini ignores plan mode in a folder it does not trust and falls back to its default mode. Its built-in policy denies file writes and shell commands there when no one can answer a prompt. The app does not pass `--skip-trust`.
- `ollama list` starts the server, so the detector opens a TCP connection to it first.

**PTY details.** Pass the prompt as an argument, not through terminal input, which cuts long lines. Prompts over 30,000 characters are refused, because Windows allows 32,767 for the whole command line. The engine shortens notes and earlier results to fit, and marks where it did. Windows sends some line breaks and runs of spaces as cursor moves, so turn those back into text, then strip the other ANSI codes before parsing. Redact whole lines, so a secret split across two reads is still caught. On Windows, npm installs agents as `.cmd` files, and `cmd.exe` would interpret characters in the prompt, so the app finds the script inside and starts it with `node.exe`. Any other script launcher is refused.

```rust
// mcp_client.rs
pub async fn add(db: &Db, gate: &PermissionGate, env: &DetectEnv, work_dir: &Path, start: ServerCommand)
    -> Result<McpServer, McpError>;                              // asks, starts it once, stores its tool names
impl Session {
    pub async fn start(permit: Permit, env: &DetectEnv, work_dir: &Path, cancel: &CancellationToken) -> Result<Self, McpError>;
    pub async fn call(&self, permit: Permit, cancel: &CancellationToken) -> Result<ToolReply, McpError>;
}
```

**Tool servers (MCP).** Local servers over stdin and stdout only. `rmcp` starts them in a process group (a job object on Windows), so everything a server started ends with it.

- The approval shows the program, its arguments and the names of the variables it receives. Starting it later compares the command with the stored one, so a changed command asks again.
- A command that contains a secret is refused, because it would be stored. The user puts the secret in an environment variable and enters the variable's name.
- The browser is Playwright MCP 0.0.88 through `npx`, with `--isolated`, so it has none of the user's sign-ins. It needs Node.js and Chrome. The version is fixed, so what runs is what was approved.
- What a tool returns is redacted and is data. A page can still try to mislead the agent, which is why every call is asked.

### memory (Phase 2; consolidator in Phase 3; skills and workflows in Phase 4)

```rust
pub struct NamespaceId(i64);

// hybrid_search.rs
pub struct Hit { pub source: HitSource, pub id: i64, pub content: String, pub created_at: i64, pub score: f64 }
pub async fn search(db: &Db, ns: NamespaceId, query: &str, embedding: Option<Box<Embedding>>, limit: usize)
    -> Result<Vec<Hit>, MemoryError>;

// embedder.rs
pub async fn embed(&self, kind: TextKind, text: &str) -> Result<Option<Box<Embedding>>, EmbedError>;  // None: no model yet

// consolidator.rs
pub async fn next_log(db: &Db, ns: NamespaceId, skip: Vec<i64>) -> Result<Option<Log>, MemoryError>;
pub async fn questions(db: &Db, embedder: &Embedder, ns: NamespaceId, log: &Log) -> Result<Vec<Question>, MemoryError>;
pub async fn store(db: &Db, ns: NamespaceId, log: &Log, replies: Vec<(Question, Reply)>) -> Result<(), MemoryError>;
```

`search` runs three queries, each filtered by `ns`: FTS5 over logs, FTS5 over facts, and vectors over facts. It merges them with reciprocal rank fusion, drops superseded facts, and adds one hop of `entity_edges`. User text is quoted before it reaches FTS5 `MATCH`. Without an `embedding`, because the user has not downloaded the model, the vector query is skipped. Every fact has some similarity to every query, so only facts within 0.04 of the closest one count as found.

The consolidator reads the oldest log that no facts have been taken from, asks an agent for facts, and stores them.

- The agent also sees up to 12 known facts and names the ones each new fact replaces. Similarity alone cannot tell a duplicate from a contradiction: "agreed" and "did not agree" score 0.946.
- The reply is data. Only facts that were in the question, in the same namespace, can be hidden. Text is redacted again, and its length and count are limited.
- Nothing is deleted. A replaced fact gets `superseded_by`, and comes back if it is stated again or if the meeting that replaced it is deleted. A fact stated again belongs to the newest log, so deleting that log deletes it.

Known limits:
- FTS5 ranking uses word statistics from the whole index, so other namespaces can slightly affect the *order* of results. They never affect which rows are returned.
- FTS5 ignores accents but treats `đ` and `d` as different letters. Vector search covers most of that gap once its model is downloaded.

### orchestrator (Phase 2; organizer in Phase 3; tools and skills in Phase 4)

```rust
// mod.rs
pub struct Candidate { pub spec: &'static AgentSpec, pub info: AgentInfo }      // ready and not signed out
pub struct Runner { /* gate, env, cwd, cancel */ }                              // runs one agent through the gate

// router.rs
pub struct Dag { pub nodes: Vec<DagNode> }                                      // in dependency order
pub struct DagNode {
    pub key: String,
    pub title: String,
    pub prompt: String,
    pub depends_on: Vec<String>,
    pub needs: Capability,
    pub writes: bool,
    pub tools: Option<String>,                                                  // name of a tool server
    pub skill: Option<String>,                                                  // name of an active skill
}
pub async fn plan(runner: &Runner, candidates: &[Candidate], request: &str, notes: &str, allow_changes: bool,
                  available: &Available)                                        // servers and skills it may name
    -> Result<Dag, StepError>;
pub fn rank(candidates: &[Candidate], needs: Capability, writes: bool) -> Vec<Candidate>;  // best first

// dag_engine.rs
impl Engine {
    pub async fn create(&self, request: &Request) -> Result<i64, DbError>;      // stores the run, returns its ID
    pub async fn run(self: Arc<Self>, id: i64, request: Request, events: mpsc::UnboundedSender<DagEvent>,
                     cancel: CancellationToken);
}

// runs.rs: stores and reads runs, always within one namespace

// organizer.rs
impl Organizer {
    pub async fn run(&self, ns: NamespaceId, agent: &Candidate, env: Arc<DetectEnv>);   // takes facts from every waiting log
    pub fn reset(&self, ns: NamespaceId);                                               // stops it
}

// tool_loop.rs
impl Tools<'_> {
    pub async fn run(&self, runner: &Runner, agent: &Candidate, mode: AgentMode, task: &Redacted, calls: &mut usize,
                     progress: impl FnMut(LoopEvent<'_>)) -> Result<String, StepError>;
}

// skills.rs
pub async fn draft(store: &SkillStore, ns: NamespaceId, runner: &Runner, candidates: &[Candidate], wish: &str)
    -> Result<i64, DraftError>;
pub async fn dry_run(store: &SkillStore, workspace: &Workspace, ns: NamespaceId, id: i64, folder: Permit)
    -> Result<DryRunReport, DryRunError>;

// profiler.rs
pub fn scan(permit: Permit) -> Result<FolderProfile, ProfilerError>;            // an Action::Read permit
pub fn recommend(profile: &FolderProfile) -> FolderReport;
```

- The planner proposes steps, dependencies and what each step needs. Rust code picks the agents and sets the tier, so a model cannot lower one. A plan's `writes` counts only if the user allowed changes for this request.
- A step that needs `local` never falls back to a cloud agent.
- **Fallback:** a start failure, non-zero exit, timeout or empty reply moves the node to its next agent. A denied approval does not. A write node is restored from its snapshot first; if that fails, the node fails instead of running twice on changed files.
- When a node fails, the nodes that depend on it are skipped and independent branches continue.
- Up to 4 nodes run at once. A write node runs alone, so its snapshot covers only its own changes.
- A node sees its own prompt, an excerpt of the whole request, the results of the nodes it depends on, and up to 4 notes from memory. Results and notes are marked as information, not instructions.
- A run continues if the window closes. Runs left open by a crash are marked as cancelled at the next start.
- **Tools:** agents do not connect to tool servers themselves, because then no one could approve each use. The agent replies with the tool it wants, the app asks the user, makes the call and gives the agent the result, until the agent answers or has made 25 calls. A denied call ends the step.
- Once a step has used a tool, no other agent repeats it, since the tool may have had effects.
- A request sent to one chosen agent is not planned, so it uses no tools or skills.
- **Organizer:** off until the user picks an agent for the namespace, because it sends that namespace's logs without asking each time. It never falls back to another agent. It runs read-only in `empty/`, every 10 minutes and after each meeting, and only starts when no request or recording is running. A log whose reply cannot be used is skipped until the app restarts.
- **Profiler:** reads folder names and file extensions only, 4 levels deep and at most 20,000 entries, and skips hidden and generated folders. `recommend` is a local rule table; nothing is sent to a model.

### perception (Phase 3; observer and permissions in Phase 4)

```rust
// mod.rs
impl Recorder {
    pub fn state(&self) -> watch::Receiver<RecorderState>;
    pub async fn start_meeting(self: &Arc<Self>, ns: NamespaceId, sources: AudioSources) -> Result<(), RecorderError>;
    pub async fn stop_meeting(&self) -> Result<Transcribed, RecorderError>;         // audio to text to episodic_logs
    pub async fn start_voice(self: &Arc<Self>) -> Result<(), RecorderError>;        // at most 2 minutes
    pub async fn stop_voice(&self) -> Result<String, RecorderError>;
    pub fn left(&self, ns: NamespaceId) -> Result<Vec<LeftRecording>, RecorderError>;   // not text yet
    pub async fn transcribe_left(&self, ns: NamespaceId, id: i64) -> Result<Transcribed, RecorderError>;
    pub async fn delete_left(&self, permit: Permit) -> Result<(), RecorderError>;
}
// audio_capture.rs
pub fn start(dir: &Path, sources: AudioSources, limit: Option<Duration>) -> Result<Recording, AudioError>;
// stt_whisper.rs
pub fn transcribe(dir: &Path, model: &Path, cancel: &CancellationToken, progress: impl Fn(u8)) -> Result<Vec<Line>, SttError>;
// os_observer.rs
pub fn start(apps: Vec<ObservedApp>, on_step: impl FnMut(Step)) -> Result<Observer, ObserverError>;  // until dropped
// permissions.rs
pub fn current() -> Permissions;                                                    // microphone, computer sound, accessibility
pub fn request(kind: PermissionKind) -> io::Result<()>;                             // the system's question or its settings page
pub fn can_observe(apps: &[ObservedApp]) -> bool;
pub fn ask_to_observe(apps: &[ObservedApp]);                                        // the system's question about these apps
```

- `cpal` captures the microphone and the computer's sound: WASAPI loopback on Windows, CoreAudio on macOS. Recording the computer's sound needs macOS 14.6, so that is the oldest version the app supports.
- Both tracks are 16 kHz mono and are written to disk while recording, so a crash loses nothing. WASAPI sends nothing during silence; the gaps are filled so the tracks stay in step. If the default device changes, recording continues on the new one.
- macOS delivers silence instead of an error when permission is missing. The recorder bar shows the level of each source and a hint after 10 seconds of silence.
- Recording always starts from a user action. A bar shows it in every view, and the tray shows it while the window is hidden. The UI reminds the user to get everyone's consent.
- Audio is deleted once the text is stored. If that fails or the user puts it off, the audio stays in `recordings/` and the Meetings view offers to try again or delete it.
- Whisper invents sentences for silence, so it only hears the parts with sound, in pieces of up to 28 seconds cut at the longest pause. The language is detected for each piece.
- Meetings prefer `large-v3-turbo`, spoken requests prefer `small`, and each uses the other if it is the only one. On an Apple GPU, 42 seconds of speech take about 5 and 2 seconds.

Known limits:
- Speakers are not told apart.
- Without headphones, the microphone hears the computer's sound as well. The text was the same in tests, but the two voices overlap.
- The same sentence twice in a row is kept once, because Whisper repeats itself on unclear sound.
- Without a GPU it is much slower: in the Windows test machine (5 cores), `large-v3-turbo` took about as long as the recording and `small` about a fifth of that.

**Observer.** Off by default. One namespace is observed at a time, only for the apps the user ticked there. The window and the tray show that it is on.

- Once a second it looks for a listed app in front. On macOS it asks only the listed apps (`AXUIElement`). On Windows it asks the system which program has the focus (UI Automation) and reads nothing else if that one is not on the list. Of a listed app it reads the kind of control that has the focus: text, button, choice, list, menu or other. It never asks for a value, a title or any text.
- Since macOS 27.3 the permission is called "System & App Protection Override" and can be given for single apps. The app asks for the ticked apps only, when the user starts the observer. It never asks for all apps. On older versions the Accessibility permission covers every app.
- A change of app or kind is stored as one row in `observed_steps`. These rows are kept for 30 days, do not appear in search and are never sent to an agent.
- A pattern is 3 to 8 steps that came in the same order at least 3 times without a pause of 10 minutes. The search for patterns runs on this computer.
- Using a pattern only fills in the text for a new skill. The user completes it and sends it.
- Known limit: work that takes less than a second is missed, and an app that does not support the system's accessibility features shows only as "other".

### Skill lifecycle (Phase 4)

```
draft ──dry run passes──> dry_run_passed ──user approves (Tier 2)──> active ──> retired
  ^                              │                                      │
  └──────── any file edit ───────┴──────────────────────────────────────┘
```

A skill is a folder with a `SKILL.md`, which starts with a `name` and a `description`, and optional `scripts/<name>.json`. A script is a list of actions, not code, so the gate sees every one:

```json
[{ "read": "invoices.csv" }, { "write": { "path": "report.md", "content": "# Report" } }, { "run": ["cargo", "test"] }]
```

- **Draft:** an agent writes it from the user's description. It is stored as data under `skills/drafts/`.
- **Dry run:** checks the files, then reads and writes on a temporary copy of a folder. Commands are only listed, because what they do cannot be confined to the copy.
- **Approval:** shows every line that differs from the active version, and is tied to the SHA-256 of the files. An edit in any app cancels it: the files are compared again each time the skill is used.
- Editing an active version makes a new draft. The active one stays in use until the new one is approved.
- Paths in scripts are relative to the folder of the request and cannot leave it. A script that writes needs the same permission for changes as any other step.
- Limits: 8,000 characters in `SKILL.md`, 10 scripts, 50 actions in each, 2,000 lines in all.

## IPC contract

Commands return `Result<T, IpcError>`, where `IpcError` is `{ code: string; message: string }`. Messages are safe to show and contain no secrets. TypeScript types live in `src/ipc.ts`; Rust types serialize as camelCase.

| Phase | Command | Arguments | Returns |
|---|---|---|---|
| 1 | `list_agents` | none | `AgentInfo[]` |
| 1 | `refresh_agents` | none | `AgentInfo[]` |
| 1 | `cancel_run` | `runId` | nothing |
| 1 | `list_allowed_dirs` | none | `AllowedDir[]` |
| 1 | `add_allowed_dir` | `access` (Rust opens the folder picker) | `AllowedDir` or `null` |
| 1 | `remove_allowed_dir` | `path` | nothing |
| 1 | `pick_folder` | none | a path or `null`; grants nothing |
| 1 | `list_pending_approvals` | none | `ApprovalRequest[]` |
| 1 | `resolve_approval` | `requestId, approved` | nothing |
| 1 | `list_audit_log` | `beforeId?, limit` | `AuditEntry[]` |
| 1 | `rollback` | `auditId` | restored paths |
| 2 | `list_namespaces`, `create_namespace`, `delete_namespace` | `name, kind` / `namespaceId` | `Namespace[]` / `Namespace` / nothing |
| 2 | `submit_request` | `namespaceId, text, cwd, agentId?, allowChanges, onEvent: Channel<DagEvent>` | `{ runId, masked }`: `masked` counts the secrets removed |
| 2 | `list_runs`, `get_run` | `namespaceId, beforeId?, limit` / `namespaceId, runId` | `DagRun[]` / `DagRunDetail` or `null` |
| 2 | `search_memory` | `namespaceId, query, limit` | `Hit[]` |
| 2 | `scan_folder` | `path` (must be inside an allowed directory) | `FolderReport` |
| 3 | `list_models` | none | `ModelInfo[]` |
| 3 | `download_model`, `cancel_download` | `modelId, onProgress: Channel<number>` (bytes done) / none | nothing |
| 3 | `recorder_state` | none | `RecorderState` |
| 3 | `start_recording`, `stop_recording` | `namespaceId, sources` / none | nothing / `Transcribed`, once the meeting is text |
| 3 | `cancel_transcription` | none | nothing; the audio is kept |
| 3 | `start_voice`, `stop_voice` | none | nothing / the text |
| 3 | `list_meetings`, `delete_meeting` | `namespaceId, beforeId?, limit` / `namespaceId, meetingId` | `Meeting[]` / nothing |
| 3 | `list_recordings`, `transcribe_recording`, `delete_recording` | `namespaceId` / `namespaceId, recordingId` | `LeftRecording[]` / `Transcribed` / nothing |
| 3 | `list_facts` | `namespaceId, beforeId?, limit` | `Fact[]` |
| 3 | `memory_status`, `set_memory_agent` | `namespaceId` / `namespaceId, agentId?` | `MemoryStatus` / nothing |
| 4 | `list_mcp_servers`, `add_mcp_server`, `remove_mcp_server` | none / `config: ServerCommand` / `serverId` | `McpServer[]` / `McpServer`, once approved and started / nothing |
| 4 | `list_skills` | `namespaceId` | `Skill[]` with their files |
| 4 | `draft_skill`, `cancel_draft` | `namespaceId, task` / none | the draft's ID / nothing |
| 4 | `save_skill` | `namespaceId, skillId, manifest` | ID of the draft, a new one if this version was in use |
| 4 | `dry_run_skill` | `namespaceId, skillId, folder?` (must be inside an allowed directory) | `DryRunReport` |
| 4 | `activate_skill`, `retire_skill` | `namespaceId, skillId` | nothing |
| 4 | `observer_status`, `set_observer` | none / `namespaceId, enabled, allowlist: ObservedApp[]` | `ObserverStatus` / nothing |
| 4 | `list_running_apps` | none | `ObservedApp[]` |
| 4 | `list_patterns`, `forget_observations` | `namespaceId` | `Observed` / nothing, once approved |
| 4 | `list_permissions`, `request_permission` | none / `kind` | `Permissions` / nothing; only the user can answer |

`DagEvent` is a tagged union on `type`. The state it reports is already stored, so `get_run` always agrees with it, except for `awaiting_approval` and partial output:

```ts
type NodeStatus =
  | "pending" | "running" | "awaiting_approval"
  | "succeeded" | "failed" | "skipped" | "cancelled";

type DagEvent =
  | { type: "planned"; nodes: { key: string; title: string; prompt: string; dependsOn: string[]; writes: boolean;
      tools: string | null; skill: string | null }[] }
  | { type: "node"; key: string; status: NodeStatus; agentId: string | null; error: string | null;
      auditId: number | null; changes: string[] }     // auditId: pass to rollback to undo the changes
  | { type: "output"; key: string; text: string }
  | { type: "finished"; status: "succeeded" | "failed" | "cancelled"; error: string | null };

type ApprovalRequest = {
  requestId: string;
  actor: string;
  action: string;      // the exact command, path or message
  expiresAt: number;
};
```

App-wide events: `approval-requested` (`ApprovalRequest`), `approval-resolved` (the request ID) `open-palette` (from the tray or the global shortcut), `recorder-changed` (`RecorderState`, about 5 times a second while recording) `memory-changed` and `observer-changed` (nothing; read again). After a reload, the UI calls `list_pending_approvals` so no request is lost.

## Dependencies

Added only in the phase that uses them.

| Phase | Crates |
|---|---|
| 0 | `tauri` 2.13 |
| 1 | `tokio`, `serde`, `serde_json`, `thiserror` 2, `regex`, `rusqlite` 0.44 (bundled), `portable-pty` 0.9, `tauri-plugin-global-shortcut`, `tauri-plugin-single-instance`, `tauri-plugin-dialog`, `dunce` (Windows paths without the `\\?\` prefix) |
| 2 | `sqlite-vec` 0.1.9, `tokio-util` |
| 3 | `cpal` 0.18, `whisper-rs` 0.16 (Metal on macOS), `tract-onnx` 0.23 and `tokenizers` 1.0 (embeddings), `reqwest` 0.13 (model downloads; Tauri already uses it), `sha2` 0.11 |
| 4 | `rmcp` 3 (official MCP SDK), `objc2-*` 0.3 and `block2` 0.6 (accessibility and permissions on macOS), `windows` 0.62 (the same on Windows; `cpal` already uses it) |

## Decisions

| # | Question | Decision | Status |
|---|---|---|---|
| 1 | How should steps *inside* an agent run reach the approval modal? | They do not need to. Write runs use a mode in which the agent can edit files but not run commands, and everything it edits can be undone. A host protocol (Agent Client Protocol, or `--permission-prompt-tool` for Claude Code) is needed only if agents should run commands one approval at a time. | Built in Phase 2 |
| 2 | Which embedding model? | `multilingual-e5-small` (384 dimensions), 8-bit, 135 MB with its tokenizer. It works offline and finds the same meaning across languages. It runs with `tract`, which is plain Rust: `fastembed` would add the ONNX Runtime library to the app. A sentence takes about 10 ms. | Built in Phase 3 |
| 3 | Who turns logs into facts? | An agent the user picks for each namespace. Off by default. Choosing Ollama keeps the logs on this computer. | Built in Phase 3 |
| 4 | How do agents use tool servers? | Through the app, one approved call at a time, not through each agent's own MCP support. It is slower, but works the same for every agent and nothing runs unseen. | Built in Phase 4 |

**Windows testing.** Copy the project into a Windows 11 virtual machine, then run the gate and the app there. The CLIs themselves are not installed in it, so agent runs on Windows were checked with a stand-in npm agent.

**Building on Windows.** Whisper needs `cmake` (Visual Studio includes one) and LLVM, with `LIBCLANG_PATH` set to its `bin` folder. On ARM, ggml does not accept the Microsoft compiler: also set `CC` and `CXX` to `clang-cl`, `CXXFLAGS` to `/EHsc` and `CMAKE_GENERATOR` to `Ninja`, and put LLVM and Ninja on the `PATH`.

## Packaging

`npm run tauri build` makes installers for the computer it runs on, in `src-tauri/target/release/bundle/`: a `.dmg` on macOS, an `.msi` and an `.exe` on Windows. The `.exe` installs for one user without administrator rights. The first Windows build downloads WiX and NSIS.

The installers contain `LICENSE.txt` and `THIRD-PARTY-LICENSES.txt`. `scripts/licenses.mjs` writes the second one before each build, from the libraries in `Cargo.lock` and `node_modules`, and fails if one has no license text. Commit it when it changes. New native code inside a package, or a new kind of license, needs a look by hand.

**Releases.** To publish a version, set it in `tauri.conf.json`, `package.json` and `Cargo.toml`, commit, then push a tag with the same number, such as `v0.1.0`. `.github/workflows/release.yml` runs the tests, builds the installers for Apple silicon, Windows x64 and Windows ARM, starts the app from each one, and publishes them only if all of that works. The text of the release is in `.github/release-notes.md`.

**Not signed yet:**

- **macOS:** the app is signed only for this computer (`signingIdentity: "-"`), so Gatekeeper blocks a downloaded copy. Sharing it needs an Apple Developer ID certificate and notarization. Until then, macOS also forgets the app's permissions with every new build.
- **Windows:** the installers are not signed, so SmartScreen warns about them.
- Each build is for one processor type. Make the Windows installers for most computers on an x64 machine.
- LTO is off, because it drops a system function that Whisper needs on macOS and linking fails.

`Info.plist` holds the texts macOS shows when it asks for the microphone and the computer's sound. `Entitlements.plist` allows the microphone, which the hardened runtime otherwise silences.

**Setup view.** It opens on the first start and stays in the menu. It shows which agents are ready, how many folders are allowed, and the state of each system permission, with a button that asks for it or opens the right settings page. macOS does not tell an app whether it may record the computer's sound, so that one says "Asked on first use".
