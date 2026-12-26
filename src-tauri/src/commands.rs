//! The boundary with the webview, whose input is not trusted.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agents;
use crate::agents::detector::{AgentInfo, DetectEnv, detect_all};
use crate::agents::mcp_client::{self, McpServer};
use crate::error::AppError;
use crate::memory::db::Db;
use crate::memory::embedder::{Embedder, TextKind};
use crate::memory::hybrid_search::{self, Hit};
use crate::memory::skills::{Skill, SkillStore};
use crate::memory::workflows::{self, ObservedApp, Pattern, Watch};
use crate::memory::{self, Fact, Meeting, MemoryError, Namespace, NamespaceId, NamespaceKind};
use crate::models::{self, ModelInfo, ModelStore};
use crate::orchestrator::dag_engine::{DagEvent, Engine, Request};
use crate::orchestrator::organizer::{MemoryStatus, Organizer};
use crate::orchestrator::profiler::{self, FolderReport};
use crate::orchestrator::router::MAX_REQUEST;
use crate::orchestrator::runs::{self, DagRun, DagRunDetail};
use crate::orchestrator::skills::{self, DryRunReport};
use crate::orchestrator::{Candidate, Runner};
use crate::perception::audio_capture::AudioSources;
use crate::perception::os_observer::{self, Observer};
use crate::perception::permissions::{self, PermissionKind, Permissions};
use crate::perception::{LeftRecording, Recorder, RecorderState, Transcribed};
use crate::security::permission_gate::{
    Access, Action, AllowedDir, ApprovalRequest, AuditEntry, PermissionGate, ServerCommand,
};
use crate::security::redactor::redact;
use crate::security::workspace::Workspace;

pub struct AppState {
    db: Db,
    gate: Arc<PermissionGate>,
    workspace: Arc<Workspace>,
    engine: Arc<Engine>,
    models: ModelStore,
    embedder: Arc<Embedder>,
    recorder: Arc<Recorder>,
    organizer: Arc<Organizer>,
    /// Wakes the background work early.
    organize: Notify,
    /// Stops the download in progress.
    download: Mutex<Option<CancellationToken>>,
    detected: tokio::sync::Mutex<Option<Detected>>,
    /// Requests still running, by run ID.
    running: Arc<Mutex<HashMap<i64, CancellationToken>>>,
    skills: SkillStore,
    /// Stops the skill being drafted.
    drafting: Mutex<Option<CancellationToken>>,
    /// Observes while it is there.
    observer: tokio::sync::Mutex<Option<Observer>>,
    observing: tokio::sync::watch::Sender<bool>,
    /// Where tool servers run.
    work_dir: PathBuf,
}

#[derive(Clone)]
struct Detected {
    env: DetectEnv,
    agents: Vec<AgentInfo>,
}

impl AppState {
    pub fn new(db: Db, gate: PermissionGate, workspace: Workspace, data_dir: &Path) -> Self {
        let (gate, workspace) = (Arc::new(gate), Arc::new(workspace));
        let models = ModelStore::new(data_dir);
        let embedder = Arc::new(Embedder::new(models.clone()));
        let engine = Engine::new(
            db.clone(),
            Arc::clone(&gate),
            Arc::clone(&workspace),
            Arc::clone(&embedder),
            data_dir,
        );
        let organizer = Organizer::new(db.clone(), Arc::clone(&gate), Arc::clone(&embedder));
        let recorder = Recorder::new(db.clone(), models.clone(), data_dir);
        Self {
            skills: SkillStore::new(db.clone(), data_dir),
            drafting: Mutex::default(),
            observer: Default::default(),
            observing: Default::default(),
            work_dir: data_dir.join("tmp"),
            models,
            embedder,
            recorder: Arc::new(recorder),
            organizer: Arc::new(organizer),
            organize: Notify::new(),
            download: Mutex::default(),
            db,
            gate,
            workspace,
            engine: Arc::new(engine),
            detected: Default::default(),
            running: Default::default(),
        }
    }

    async fn detected(&self, refresh: bool) -> Detected {
        let mut cached = self.detected.lock().await;
        if let Some(detected) = cached.as_ref().filter(|_| !refresh) {
            return detected.clone();
        }
        let env = DetectEnv::from_system().await;
        let agents = detect_all(&env).await;
        cached.insert(Detected { env, agents }).clone()
    }

    /// Starts or stops observing, as the user last chose.
    pub async fn observe_as_chosen(&self) -> Result<(), AppError> {
        let mut observer = self.observer.lock().await;
        // Dropped first, so a problem below leaves it off.
        *observer = None;
        let started = os_observer::start_chosen(&self.db).await;
        self.observing.send_replace(matches!(started, Ok(Some(_))));
        *observer = started?;
        Ok(())
    }

    pub fn observing(&self) -> tokio::sync::watch::Receiver<bool> {
        self.observing.subscribe()
    }

    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }

    pub fn organizer(&self) -> &Organizer {
        &self.organizer
    }

    /// Takes facts from new logs whenever the app has nothing else to do. Never returns.
    pub async fn organize_in_background(&self) {
        loop {
            tokio::select! {
                () = tokio::time::sleep(ORGANIZE_EVERY) => {}
                () = self.organize.notified() => {}
            }
            let idle = *self.recorder.state().borrow() == RecorderState::Idle
                && lock(&self.running).is_empty();
            if idle && let Err(error) = self.organize_all().await {
                eprintln!("could not organize memory: {error}");
            }
        }
    }

    async fn organize_all(&self) -> Result<(), AppError> {
        for namespace in memory::list_namespaces(&self.db).await? {
            // Facts stored before the search model was downloaded.
            memory::consolidator::embed_missing(&self.db, &self.embedder, namespace.id).await?;
            let Some(agent_id) = memory::memory_agent(&self.db, namespace.id).await? else {
                continue;
            };
            if memory::consolidator::count_waiting(&self.db, namespace.id).await? == 0 {
                continue;
            }
            let Detected { env, agents } = self.detected(false).await;
            let agents = Candidate::from_detected(&agents);
            // Never another agent instead: the user allowed only this one.
            if let Some(agent) = agents.iter().find(|agent| agent.spec.id == agent_id) {
                self.organizer.run(namespace.id, agent, Arc::new(env)).await;
            }
        }
        Ok(())
    }
}

const ORGANIZE_EVERY: Duration = Duration::from_secs(10 * 60);

#[tauri::command]
pub async fn list_agents(state: State<'_, AppState>) -> Result<Vec<AgentInfo>, AppError> {
    Ok(state.detected(false).await.agents)
}

#[tauri::command]
pub async fn refresh_agents(state: State<'_, AppState>) -> Result<Vec<AgentInfo>, AppError> {
    Ok(state.detected(true).await.agents)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunStarted {
    run_id: i64,
    /// Secrets masked in the request before it was stored or sent.
    masked: usize,
}

/// Starts the request and returns. Progress arrives on `on_event`, and the run goes on if
/// the window stops listening.
#[tauri::command]
pub async fn submit_request(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    text: String,
    cwd: PathBuf,
    agent_id: Option<String>,
    allow_changes: bool,
    on_event: Channel<DagEvent>,
) -> Result<RunStarted, AppError> {
    if text.trim().is_empty() {
        return Err(AppError::EmptyRequest);
    }
    if text.chars().count() > MAX_REQUEST {
        return Err(AppError::RequestTooLong);
    }
    let Detected { env, agents } = state.detected(false).await;
    let candidates = Candidate::from_detected(&agents);
    if candidates.is_empty() {
        return Err(AppError::NoAgent);
    }
    let redaction = redact(&text);
    let masked = redaction.findings.iter().map(|finding| finding.count).sum();
    let request = Request {
        namespace: namespace_id,
        text: redaction.text,
        cwd,
        allow_changes,
        agent_id,
        candidates,
        env,
    };
    let run_id = state.engine.create(&request).await?;

    let cancel = CancellationToken::new();
    let running = Arc::clone(&state.running);
    lock(&running).insert(run_id, cancel.clone());
    let (events, mut received) = mpsc::unbounded_channel();
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn(async move {
        engine.run(run_id, request, events, cancel).await;
        lock(&running).remove(&run_id);
    });
    tauri::async_runtime::spawn(async move {
        while let Some(event) = received.recv().await {
            if on_event.send(event).is_err() {
                break;
            }
        }
    });
    Ok(RunStarted { run_id, masked })
}

/// Cancelling a run that has already ended does nothing.
#[tauri::command]
pub fn cancel_run(state: State<'_, AppState>, run_id: i64) {
    if let Some(cancel) = lock(&state.running).get(&run_id) {
        cancel.cancel();
    }
}

#[tauri::command]
pub async fn list_runs(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    before_id: Option<i64>,
    limit: u32,
) -> Result<Vec<DagRun>, AppError> {
    Ok(runs::list(&state.db, namespace_id, before_id, limit.min(200)).await?)
}

#[tauri::command]
pub async fn get_run(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    run_id: i64,
) -> Result<Option<DagRunDetail>, AppError> {
    Ok(runs::get(&state.db, namespace_id, run_id).await?)
}

#[tauri::command]
pub async fn list_namespaces(state: State<'_, AppState>) -> Result<Vec<Namespace>, AppError> {
    Ok(memory::list_namespaces(&state.db).await?)
}

#[tauri::command]
pub async fn create_namespace(
    state: State<'_, AppState>,
    name: String,
    kind: NamespaceKind,
) -> Result<Namespace, AppError> {
    Ok(memory::create_namespace(&state.db, &name, kind).await?)
}

/// Returns once the user has answered the approval prompt.
#[tauri::command]
pub async fn delete_namespace(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
) -> Result<(), AppError> {
    let recording = || state.recorder.state().borrow().uses(namespace_id);
    if recording() {
        return Err(MemoryError::Busy.into());
    }
    let namespace = memory::check_deletable(&state.db, namespace_id).await?;
    let action = Action::DeleteNamespace {
        id: namespace.id.0,
        name: namespace.name,
    };
    let permit = state.gate.authorize("user", action).await?;
    if recording() {
        return Err(MemoryError::Busy.into());
    }
    state.organizer.reset(namespace_id);
    memory::delete_namespace(&state.db, permit).await?;
    state.skills.forget(namespace_id).await?;
    state.recorder.forget(namespace_id).await?;
    state.observe_as_chosen().await
}

#[tauri::command]
pub async fn search_memory(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    query: String,
    limit: u32,
) -> Result<Vec<Hit>, AppError> {
    let limit = limit.min(50) as usize;
    let embedding = state
        .embedder
        .embed(TextKind::Query, &query)
        .await
        .map_err(MemoryError::from)?;
    Ok(hybrid_search::search(&state.db, namespace_id, &query, embedding, limit).await?)
}

#[tauri::command]
pub async fn list_facts(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    before_id: Option<i64>,
    limit: u32,
) -> Result<Vec<Fact>, AppError> {
    Ok(memory::list_facts(&state.db, namespace_id, before_id, limit.min(200)).await?)
}

#[tauri::command]
pub async fn memory_status(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
) -> Result<MemoryStatus, AppError> {
    Ok(state.organizer.status(namespace_id).await?)
}

/// Lets one agent read this namespace's logs in the background, or none.
#[tauri::command]
pub async fn set_memory_agent(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    agent_id: Option<String>,
) -> Result<(), AppError> {
    let agent = match agent_id {
        Some(id) => Some(agents::spec(&id).ok_or(AppError::UnknownAgent)?.id),
        None => None,
    };
    memory::set_memory_agent(&state.db, namespace_id, agent).await?;
    state.organizer.reset(namespace_id);
    state.organize.notify_one();
    Ok(())
}

#[tauri::command]
pub fn list_models(state: State<'_, AppState>) -> Vec<ModelInfo> {
    state.models.list()
}

/// Returns once the model is ready. `on_progress` receives the bytes that are done.
#[tauri::command]
pub async fn download_model(
    state: State<'_, AppState>,
    model_id: String,
    on_progress: Channel<u64>,
) -> Result<(), AppError> {
    let model = models::model(&model_id)?;
    let cancel = CancellationToken::new();
    {
        let mut download = lock(&state.download);
        if download.is_some() {
            return Err(AppError::AlreadyDownloading);
        }
        *download = Some(cancel.clone());
    }
    // Chunks are small, and the UI needs only a few updates a second.
    let shown = Mutex::new(Instant::now());
    let result = state
        .models
        .download(model, &cancel, |done| {
            let mut shown = lock(&shown);
            if shown.elapsed() > Duration::from_millis(200) {
                *shown = Instant::now();
                let _ = on_progress.send(done);
            }
        })
        .await;
    *lock(&state.download) = None;
    // Facts stored before this have no vectors yet.
    state.organize.notify_one();
    Ok(result?)
}

#[tauri::command]
pub fn cancel_download(state: State<'_, AppState>) {
    if let Some(cancel) = lock(&state.download).as_ref() {
        cancel.cancel();
    }
}

#[tauri::command]
pub fn recorder_state(state: State<'_, AppState>) -> RecorderState {
    state.recorder.state().borrow().clone()
}

#[tauri::command]
pub async fn start_recording(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    sources: AudioSources,
) -> Result<(), AppError> {
    // Checked first, so an hour of audio never belongs to nothing.
    memory::memory_agent(&state.db, namespace_id).await?;
    Ok(state.recorder.start_meeting(namespace_id, sources).await?)
}

/// Returns once the meeting is text.
#[tauri::command]
pub async fn stop_recording(state: State<'_, AppState>) -> Result<Transcribed, AppError> {
    let transcribed = state.recorder.stop_meeting().await?;
    state.organize.notify_one();
    Ok(transcribed)
}

#[tauri::command]
pub fn cancel_transcription(state: State<'_, AppState>) {
    state.recorder.cancel_transcription();
}

#[tauri::command]
pub async fn start_voice(state: State<'_, AppState>) -> Result<(), AppError> {
    Ok(state.recorder.start_voice().await?)
}

#[tauri::command]
pub async fn stop_voice(state: State<'_, AppState>) -> Result<String, AppError> {
    Ok(state.recorder.stop_voice().await?)
}

#[tauri::command]
pub async fn list_meetings(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    before_id: Option<i64>,
    limit: u32,
) -> Result<Vec<Meeting>, AppError> {
    Ok(memory::list_meetings(&state.db, namespace_id, before_id, limit.min(50)).await?)
}

/// Returns once the user has answered the approval prompt.
#[tauri::command]
pub async fn delete_meeting(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    meeting_id: i64,
) -> Result<(), AppError> {
    let action = Action::DeleteMeeting {
        namespace: namespace_id.0,
        id: meeting_id,
        title: memory::meeting_title(&state.db, namespace_id, meeting_id).await?,
    };
    let permit = state.gate.authorize("user", action).await?;
    // An agent may be about to read this meeting. The other logs are read again later.
    state.organizer.reset(namespace_id);
    memory::delete_meeting(&state.db, permit).await?;
    state.organize.notify_one();
    Ok(())
}

/// Recordings that are not text yet.
#[tauri::command]
pub async fn list_recordings(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
) -> Result<Vec<LeftRecording>, AppError> {
    Ok(state.recorder.left(namespace_id)?)
}

#[tauri::command]
pub async fn transcribe_recording(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    recording_id: i64,
) -> Result<Transcribed, AppError> {
    let recorder = &state.recorder;
    let transcribed = recorder.transcribe_left(namespace_id, recording_id).await?;
    state.organize.notify_one();
    Ok(transcribed)
}

/// Returns once the user has answered the approval prompt.
#[tauri::command]
pub async fn delete_recording(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    recording_id: i64,
) -> Result<(), AppError> {
    let path = state.recorder.left_dir(namespace_id, recording_id)?;
    let permit = state
        .gate
        .authorize("user", Action::Delete { path })
        .await?;
    Ok(state.recorder.delete_left(permit).await?)
}

/// Looks at names only. The folder must already be on the allowed list.
#[tauri::command]
pub async fn scan_folder(
    state: State<'_, AppState>,
    path: PathBuf,
) -> Result<FolderReport, AppError> {
    let action = Action::Read { path };
    if state.gate.needs_approval(action.clone()).await? {
        return Err(AppError::FolderNotAllowed);
    }
    let permit = state.gate.authorize("user", action).await?;
    tauri::async_runtime::spawn_blocking(move || Ok(profiler::recommend(&profiler::scan(permit)?)))
        .await
        .map_err(|_| AppError::TaskFailed)?
}

#[tauri::command]
pub async fn list_allowed_dirs(state: State<'_, AppState>) -> Result<Vec<AllowedDir>, AppError> {
    Ok(state.gate.list_dirs().await?)
}

/// Rust opens the dialog, so the webview can ask for access but not grant it.
#[tauri::command]
pub async fn add_allowed_dir(
    app: AppHandle,
    state: State<'_, AppState>,
    access: Access,
) -> Result<Option<AllowedDir>, AppError> {
    let title = match access {
        Access::Read => "Choose a folder agents may read",
        Access::Write => "Choose a folder agents may read and change",
    };
    match choose_folder(&app, title).await {
        Some(path) => Ok(Some(state.gate.add_dir(&path, access).await?)),
        None => Ok(None),
    }
}

#[tauri::command]
pub async fn remove_allowed_dir(state: State<'_, AppState>, path: PathBuf) -> Result<(), AppError> {
    Ok(state.gate.remove_dir(&path).await?)
}

/// Picks a folder without granting access. A run there still needs approval.
#[tauri::command]
pub async fn pick_folder(app: AppHandle) -> Option<PathBuf> {
    choose_folder(&app, "Choose a folder for this request").await
}

#[tauri::command]
pub fn list_pending_approvals(state: State<'_, AppState>) -> Vec<ApprovalRequest> {
    state.gate.pending()
}

#[tauri::command]
pub fn resolve_approval(
    state: State<'_, AppState>,
    request_id: String,
    approved: bool,
) -> Result<(), AppError> {
    Ok(state.gate.resolve(&request_id, approved)?)
}

#[tauri::command]
pub async fn list_audit_log(
    state: State<'_, AppState>,
    before_id: Option<i64>,
    limit: u32,
) -> Result<Vec<AuditEntry>, AppError> {
    Ok(state.gate.audit_log(before_id, limit.min(200)).await?)
}

#[tauri::command]
pub async fn rollback(state: State<'_, AppState>, audit_id: i64) -> Result<Vec<PathBuf>, AppError> {
    Ok(state
        .workspace
        .rollback(&state.gate, "user", audit_id)
        .await?)
}

#[tauri::command]
pub async fn list_mcp_servers(state: State<'_, AppState>) -> Result<Vec<McpServer>, AppError> {
    Ok(mcp_client::list(&state.db).await?)
}

/// Returns once the user has approved the command and the server has listed its tools.
#[tauri::command]
pub async fn add_mcp_server(
    state: State<'_, AppState>,
    config: ServerCommand,
) -> Result<McpServer, AppError> {
    let env = state.detected(false).await.env;
    Ok(mcp_client::add(&state.db, &state.gate, &env, &state.work_dir, config).await?)
}

#[tauri::command]
pub async fn remove_mcp_server(state: State<'_, AppState>, server_id: i64) -> Result<(), AppError> {
    Ok(mcp_client::remove(&state.db, &state.gate, server_id).await?)
}

#[tauri::command]
pub async fn list_skills(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
) -> Result<Vec<Skill>, AppError> {
    Ok(state.skills.list(namespace_id).await?)
}

/// Has an agent write a skill for the task described. Returns the ID of the draft.
#[tauri::command]
pub async fn draft_skill(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    task: String,
) -> Result<i64, AppError> {
    if task.trim().is_empty() || task.chars().count() > MAX_REQUEST {
        return Err(AppError::NoTask);
    }
    // So no agent writes something that has nowhere to go.
    memory::memory_agent(&state.db, namespace_id).await?;
    let Detected { env, agents } = state.detected(false).await;
    let cancel = CancellationToken::new();
    {
        let mut drafting = lock(&state.drafting);
        if drafting.is_some() {
            return Err(AppError::AlreadyDrafting);
        }
        *drafting = Some(cancel.clone());
    }
    let runner = Runner {
        actor: "user",
        gate: Arc::clone(&state.gate),
        env: Arc::new(env),
        cwd: state.gate.empty_dir().to_owned(),
        cancel,
    };
    let candidates = Candidate::from_detected(&agents);
    let drafted = skills::draft(&state.skills, namespace_id, &runner, &candidates, &task).await;
    *lock(&state.drafting) = None;
    Ok(drafted?)
}

#[tauri::command]
pub fn cancel_draft(state: State<'_, AppState>) {
    if let Some(cancel) = lock(&state.drafting).as_ref() {
        cancel.cancel();
    }
}

/// Returns the ID of the draft, which is a new one if this version was in use before.
#[tauri::command]
pub async fn save_skill(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    skill_id: i64,
    manifest: String,
) -> Result<i64, AppError> {
    Ok(state.skills.save(namespace_id, skill_id, manifest).await?)
}

/// Tries the scripts on a copy of `folder`, or of an empty one.
#[tauri::command]
pub async fn dry_run_skill(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    skill_id: i64,
    folder: Option<PathBuf>,
) -> Result<DryRunReport, AppError> {
    let action = Action::Read {
        path: folder.unwrap_or_else(|| state.gate.empty_dir().to_owned()),
    };
    if state.gate.needs_approval(action.clone()).await? {
        return Err(AppError::FolderNotAllowed);
    }
    let permit = state.gate.authorize("user", action).await?;
    let (store, workspace) = (&state.skills, &state.workspace);
    Ok(skills::dry_run(store, workspace, namespace_id, skill_id, permit).await?)
}

/// Returns once the user has seen the whole difference and approved it.
#[tauri::command]
pub async fn activate_skill(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    skill_id: i64,
) -> Result<(), AppError> {
    let action = state.skills.activation(namespace_id, skill_id).await?;
    let permit = state.gate.authorize("user", action).await?;
    Ok(state.skills.activate(permit).await?)
}

#[tauri::command]
pub async fn retire_skill(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    skill_id: i64,
) -> Result<(), AppError> {
    let retired = state.skills.retire(namespace_id, skill_id).await?;
    let what = format!(
        "Retire version {} of the skill {:?}",
        retired.version, retired.name
    );
    Ok(state.gate.record_removal(&what).await?)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObserverStatus {
    /// Whether it is observing now, in `namespace_id`.
    running: bool,
    /// Whether the user turned it on. Without permission it cannot run.
    enabled: bool,
    namespace_id: Option<NamespaceId>,
    apps: Vec<ObservedApp>,
}

#[tauri::command]
pub async fn observer_status(state: State<'_, AppState>) -> Result<ObserverStatus, AppError> {
    let watch = workflows::watch(&state.db).await?;
    Ok(ObserverStatus {
        running: state.observer.lock().await.is_some(),
        enabled: watch.as_ref().is_some_and(|watch| watch.enabled),
        namespace_id: watch.as_ref().map(|watch| watch.namespace),
        apps: watch.map(|watch| watch.apps).unwrap_or_default(),
    })
}

/// One namespace is observed at a time. Turning it on here turns it off elsewhere.
#[tauri::command]
pub async fn set_observer(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
    enabled: bool,
    allowlist: Vec<ObservedApp>,
) -> Result<(), AppError> {
    if enabled && allowlist.is_empty() {
        return Err(os_observer::ObserverError::NoApps.into());
    }
    if enabled && !permissions::can_observe(&allowlist) {
        permissions::ask_to_observe(&allowlist);
        return Err(os_observer::ObserverError::NotPermitted.into());
    }
    let watch = Watch {
        namespace: namespace_id,
        enabled,
        apps: allowlist,
    };
    workflows::set_watch(&state.db, watch).await?;
    state.observe_as_chosen().await
}

#[tauri::command]
pub async fn list_running_apps() -> Result<Vec<ObservedApp>, AppError> {
    blocking(os_observer::running_apps).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Observed {
    steps: i64,
    patterns: Vec<Pattern>,
}

#[tauri::command]
pub async fn list_patterns(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
) -> Result<Observed, AppError> {
    Ok(Observed {
        steps: workflows::count(&state.db, namespace_id).await?,
        patterns: workflows::patterns(&state.db, namespace_id).await?,
    })
}

/// Returns once the user has answered the approval prompt.
#[tauri::command]
pub async fn forget_observations(
    state: State<'_, AppState>,
    namespace_id: NamespaceId,
) -> Result<(), AppError> {
    let namespaces = memory::list_namespaces(&state.db).await?;
    let namespace = namespaces
        .into_iter()
        .find(|namespace| namespace.id == namespace_id)
        .ok_or(MemoryError::UnknownNamespace)?;
    let action = Action::ForgetObservations {
        namespace: namespace.id.0,
        name: namespace.name,
    };
    let permit = state.gate.authorize("user", action).await?;
    Ok(workflows::forget(&state.db, permit).await?)
}

#[tauri::command]
pub async fn list_permissions() -> Result<Permissions, AppError> {
    blocking(permissions::current).await
}

/// Shows the system's question or its settings page. Only the user can answer there.
#[tauri::command]
pub async fn request_permission(kind: PermissionKind) -> Result<(), AppError> {
    blocking(move || permissions::request(kind))
        .await?
        .map_err(AppError::Settings)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, AppError> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|_| AppError::TaskFailed)
}

async fn choose_folder(app: &AppHandle, title: &str) -> Option<PathBuf> {
    let (chosen, choice) = oneshot::channel();
    app.dialog()
        .file()
        .set_title(title)
        .pick_folder(move |path| {
            let _ = chosen.send(path);
        });
    choice.await.ok()??.into_path().ok()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Creates the data folder, readable only by this user.
pub fn prepare_data_dir(home: &Path) -> std::io::Result<PathBuf> {
    let dir = home.join(".omni-orchestrator");
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o700))?;
    }
    Ok(dir)
}
