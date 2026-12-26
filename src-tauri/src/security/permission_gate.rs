//! Decides whether an action may run, asks the user when it must, and records both.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rusqlite::params;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::redactor::{Redacted, redact};
use super::workspace::Snapshot;
use crate::memory::db::{Db, DbError, now_ms};

pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, thiserror::Error)]
pub enum GateError {
    #[error("the request was denied")]
    Denied,
    #[error("no one approved the request in time")]
    Expired,
    #[error("this request is no longer waiting for an answer")]
    UnknownRequest,
    #[error("cannot use {path}: {source}")]
    Path {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("choose a more specific folder: this one contains the app's own data")]
    ContainsAppData,
    #[error(transparent)]
    Db(#[from] DbError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    ReadOnly = 0,
    WorkspaceWrite = 1,
    Destructive = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedDir {
    pub path: PathBuf,
    pub access: Access,
    pub granted_at: i64,
}

/// What starts a tool server (MCP). The user approves exactly this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerCommand {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Names of the user's environment variables it receives.
    pub env: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Read {
        path: PathBuf,
    },
    Write {
        path: PathBuf,
    },
    Delete {
        path: PathBuf,
    },
    Command {
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
    },
    AgentRun {
        agent: &'static str,
        cwd: PathBuf,
        mode: AgentMode,
    },
    /// Moves a file out of the folder into the app's backups, so nothing is lost.
    SetAside {
        path: PathBuf,
    },
    DeleteNamespace {
        id: i64,
        name: String,
    },
    DeleteMeeting {
        namespace: i64,
        id: i64,
        /// When it started.
        title: String,
    },
    External {
        target: String,
        body: Redacted,
    },
    /// Starts the server once to list its tools, and from then on whenever a step needs it.
    AddServer(ServerCommand),
    StartServer(ServerCommand),
    /// What a tool does is only known from the server's own words, so every call is asked.
    CallTool {
        server: String,
        tool: String,
        /// A JSON object.
        arguments: Redacted,
    },
    ActivateSkill {
        namespace: i64,
        id: i64,
        name: String,
        version: i64,
        /// Of the files the user is shown.
        sha256: String,
        /// Every line that differs from the active version.
        diff: Redacted,
    },
    ForgetObservations {
        namespace: i64,
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentMode {
    ReadOnly,
    /// May change files in its folder, but not run commands. The snapshot is what makes
    /// that undoable, and without one the user has to approve the run.
    Write {
        snapshot: Option<Snapshot>,
    },
}

impl Action {
    /// Replaces every path with its real location, so `..` and links cannot mislead
    /// the tier check or the person approving.
    fn resolve(self) -> Result<Self, GateError> {
        Ok(match self {
            Self::Read { path } => Self::Read {
                path: resolve_path(&path)?,
            },
            Self::Write { path } => Self::Write {
                path: resolve_path(&path)?,
            },
            Self::Delete { path } => Self::Delete {
                path: resolve_path(&path)?,
            },
            Self::Command { program, args, cwd } => Self::Command {
                program,
                args,
                cwd: resolve_path(&cwd)?,
            },
            Self::AgentRun { agent, cwd, mode } => Self::AgentRun {
                agent,
                cwd: resolve_path(&cwd)?,
                mode,
            },
            Self::SetAside { path } => Self::SetAside {
                path: resolve_path(&path)?,
            },
            other @ (Self::External { .. }
            | Self::DeleteNamespace { .. }
            | Self::DeleteMeeting { .. }
            | Self::AddServer(_)
            | Self::StartServer(_)
            | Self::CallTool { .. }
            | Self::ActivateSkill { .. }
            | Self::ForgetObservations { .. }) => other,
        })
    }

    /// Exactly what will happen, for the approval prompt.
    fn describe(&self) -> String {
        match self {
            Self::Read { path } => format!("Read {}", shown(path)),
            Self::Write { path } => format!("Write {}", shown(path)),
            Self::Delete { path } => format!("Delete {}", shown(path)),
            Self::Command { program, args, cwd } => {
                let args: String = args.iter().map(|arg| format!(" {arg:?}")).collect();
                format!("Run {program:?}{args} in {}", shown(cwd))
            }
            Self::AgentRun { agent, cwd, mode } => match mode {
                AgentMode::ReadOnly => format!("Run {agent} (read-only) in {}", shown(cwd)),
                AgentMode::Write { snapshot: Some(_) } => {
                    format!("Run {agent} (can change files) in {}", shown(cwd))
                }
                AgentMode::Write { snapshot: None } => format!(
                    "Run {agent} (can change files, with no copy to undo from) in {}",
                    shown(cwd)
                ),
            },
            Self::SetAside { path } => format!("Move {} to backups", shown(path)),
            Self::DeleteNamespace { name, .. } => {
                format!("Delete the namespace {name:?} with all its requests and memory")
            }
            Self::DeleteMeeting { title, .. } => {
                format!("Delete the meeting of {title} with everything remembered from it")
            }
            Self::External { target, body } => format!("Send to {target}: {}", body.as_str()),
            Self::AddServer(server) => format!(
                "Add the tool server {:?} and start it when a step needs it: {}",
                server.name,
                command_line(server)
            ),
            Self::StartServer(server) => {
                format!(
                    "Start the tool server {:?}: {}",
                    server.name,
                    command_line(server)
                )
            }
            Self::CallTool {
                server,
                tool,
                arguments,
            } => format!(
                "Use {tool:?} of {server:?} with {}",
                visible(arguments.as_str())
            ),
            Self::ActivateSkill {
                name,
                version,
                diff,
                ..
            } => {
                let diff: Vec<_> = diff.as_str().lines().map(visible).collect();
                format!(
                    "Let agents use version {version} of the skill {name:?}. Changes from the active version:\n{}",
                    diff.join("\n")
                )
            }
            Self::ForgetObservations { name, .. } => {
                format!("Delete everything observed in the namespace {name:?}")
            }
        }
    }
}

fn command_line(server: &ServerCommand) -> String {
    let args: String = server.args.iter().map(|arg| format!(" {arg:?}")).collect();
    let env = if server.env.is_empty() {
        String::new()
    } else {
        format!(", with {} from your environment", server.env.join(", "))
    };
    format!("{:?}{args}{env}", server.command)
}

fn shown(path: &Path) -> String {
    visible(&path.to_string_lossy())
}

/// Spells out characters that could make text look like something else.
fn visible(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let misleading = c.is_control()
                || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
            let escaped = misleading.then(|| c.escape_unicode());
            escaped.into_iter().flatten().chain((!misleading).then_some(c))
        })
        .collect()
}

/// Resolves links and `..`. What does not exist yet is resolved through the closest
/// folder that does.
pub(super) fn resolve_path(path: &Path) -> Result<PathBuf, GateError> {
    let failed = |source| GateError::Path {
        path: path.to_owned(),
        source,
    };
    match dunce::canonicalize(path) {
        Ok(real) => Ok(real),
        // A dangling link "does not exist" either, but writing to it would create its target.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) if parent != Path::new("") => {
                    Ok(resolve_path(parent)?.join(name))
                }
                _ => Err(failed(error)),
            }
        }
        Err(error) => Err(failed(error)),
    }
}

/// Commands that only read, matched on the whole command line. Everything else is Tier 2.
const READ_ONLY_COMMANDS: &[&[&str]] = &[&["pwd"], &["ls"], &["ls", "-la"]];

/// Expects resolved paths.
pub fn classify(action: &Action, dirs: &[AllowedDir]) -> Tier {
    let inside = |path: &Path| dirs.iter().any(|dir| path.starts_with(&dir.path));
    let writable = |path: &Path| {
        dirs.iter()
            .any(|dir| dir.access == Access::Write && path.starts_with(&dir.path))
    };
    match action {
        Action::Read { path } if inside(path) => Tier::ReadOnly,
        Action::AgentRun {
            cwd,
            mode: AgentMode::ReadOnly,
            ..
        } if inside(cwd) => Tier::ReadOnly,
        Action::AgentRun {
            cwd,
            mode: AgentMode::Write { snapshot: Some(s) },
            ..
        } if writable(cwd) && s.covers(cwd) => Tier::WorkspaceWrite,
        Action::Command { program, args, cwd }
            if inside(cwd)
                && READ_ONLY_COMMANDS.iter().any(|allowed| {
                    allowed
                        .iter()
                        .copied()
                        .eq(std::iter::once(program.as_str())
                            .chain(args.iter().map(String::as_str)))
                }) =>
        {
            Tier::ReadOnly
        }
        Action::Write { path } | Action::SetAside { path } if writable(path) => {
            Tier::WorkspaceWrite
        }
        _ => Tier::Destructive,
    }
}

/// Proof that one action was allowed. It cannot be cloned or built elsewhere, and
/// whoever carries out the action must take it by value.
#[derive(Debug)]
pub struct Permit {
    action: Action,
    audit_id: i64,
}

impl Permit {
    pub(crate) fn audit_id(&self) -> i64 {
        self.audit_id
    }

    pub(crate) fn into_parts(self) -> (Action, i64) {
        (self.action, self.audit_id)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub request_id: String,
    pub actor: String,
    pub action: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone)]
pub enum GateEvent {
    Requested(ApprovalRequest),
    Resolved { request_id: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub id: i64,
    pub request_id: String,
    pub at: i64,
    pub actor: String,
    pub action: String,
    pub tier: u8,
    pub decision: String,
}

struct Pending {
    request: ApprovalRequest,
    answer: oneshot::Sender<bool>,
}

pub struct PermissionGate {
    db: Db,
    data_dir: PathBuf,
    /// Always empty. Agents that need no files run here, so it counts as allowed.
    empty_dir: PathBuf,
    timeout: Duration,
    events: mpsc::UnboundedSender<GateEvent>,
    pending: Mutex<HashMap<String, Pending>>,
}

impl PermissionGate {
    /// Requests left waiting when the app last closed are recorded as expired.
    pub async fn new(
        db: Db,
        data_dir: &Path,
        timeout: Duration,
        events: mpsc::UnboundedSender<GateEvent>,
    ) -> Result<Self, GateError> {
        let data_dir = resolve_path(data_dir)?;
        let empty_dir = data_dir.join("empty");
        std::fs::create_dir_all(&empty_dir).map_err(|source| GateError::Path {
            path: empty_dir.clone(),
            source,
        })?;
        db.call(|conn| {
            conn.execute(
                "INSERT INTO audit_log (request_id, at, actor, action, tier, decision)
                 SELECT request_id, ?1, actor, action, tier, 'expired' FROM audit_log
                 GROUP BY request_id
                 HAVING sum(decision = 'pending') > 0 AND sum(decision <> 'pending') = 0",
                [now_ms()],
            )
        })
        .await?;
        Ok(Self {
            db,
            data_dir,
            empty_dir,
            timeout,
            events,
            pending: Mutex::default(),
        })
    }

    pub fn empty_dir(&self) -> &Path {
        &self.empty_dir
    }

    async fn tier(&self, action: &Action) -> Result<Tier, GateError> {
        if let Action::StartServer(server) = action {
            // Adding it was the consent, for this exact command only.
            return Ok(if self.is_added(server.clone()).await? {
                Tier::ReadOnly
            } else {
                Tier::Destructive
            });
        }
        let mut dirs = self.list_dirs().await?;
        dirs.push(AllowedDir {
            path: self.empty_dir.clone(),
            access: Access::Read,
            granted_at: 0,
        });
        Ok(classify(action, &dirs))
    }

    async fn is_added(&self, server: ServerCommand) -> Result<bool, DbError> {
        self.db
            .call(move |conn| {
                conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM mcp_servers
                     WHERE name = ?1 AND command = ?2 AND args = ?3 AND env = ?4)",
                    params![
                        server.name,
                        server.command,
                        serde_json::json!(server.args).to_string(),
                        serde_json::json!(server.env).to_string()
                    ],
                    |row| row.get(0),
                )
            })
            .await
    }

    /// Tier 0 and 1 return at once. Tier 2 waits for [`Self::resolve`] or the timeout.
    pub async fn authorize(&self, actor: &str, action: Action) -> Result<Permit, GateError> {
        self.authorize_until(actor, action, &CancellationToken::new())
            .await
    }

    /// As [`Self::authorize`], but `cancel` withdraws the question, which counts as a no.
    pub async fn authorize_until(
        &self,
        actor: &str,
        action: Action,
        cancel: &CancellationToken,
    ) -> Result<Permit, GateError> {
        let action = tokio::task::spawn_blocking(move || action.resolve())
            .await
            .map_err(|_| DbError::TaskFailed)??;
        let tier = self.tier(&action).await?;
        let request_id = new_request_id();
        let description = action.describe();

        if tier < Tier::Destructive {
            let audit_id = self
                .record(&request_id, actor, &description, tier, "auto")
                .await?;
            return Ok(Permit { action, audit_id });
        }

        self.record(&request_id, actor, &description, tier, "pending")
            .await?;
        let (answer, mut answered) = oneshot::channel();
        let request = ApprovalRequest {
            request_id: request_id.clone(),
            actor: actor.to_owned(),
            action: description.clone(),
            expires_at: now_ms() + self.timeout.as_millis() as i64,
        };
        self.lock_pending().insert(
            request_id.clone(),
            Pending {
                request: request.clone(),
                answer,
            },
        );
        self.emit(GateEvent::Requested(request));

        let unanswered = tokio::select! {
            answer = &mut answered => Err(answer.unwrap_or(false)),
            () = tokio::time::sleep(self.timeout) => Ok(None),
            () = cancel.cancelled() => Ok(Some(false)),
        };
        let approved = match unanswered {
            Err(answer) => Some(answer),
            // Whoever removes the entry decides, so a last-second answer still counts.
            Ok(default) if self.lock_pending().remove(&request_id).is_some() => default,
            Ok(_) => Some(answered.await.unwrap_or(false)),
        };
        self.emit(GateEvent::Resolved {
            request_id: request_id.clone(),
        });

        let (decision, refusal) = match approved {
            Some(true) => ("approved", None),
            Some(false) => ("denied", Some(GateError::Denied)),
            None => ("expired", Some(GateError::Expired)),
        };
        let audit_id = self
            .record(&request_id, actor, &description, tier, decision)
            .await?;
        match refusal {
            Some(error) => Err(error),
            None => Ok(Permit { action, audit_id }),
        }
    }

    pub fn resolve(&self, request_id: &str, approved: bool) -> Result<(), GateError> {
        let pending = self
            .lock_pending()
            .remove(request_id)
            .ok_or(GateError::UnknownRequest)?;
        pending
            .answer
            .send(approved)
            .map_err(|_| GateError::UnknownRequest)
    }

    pub fn pending(&self) -> Vec<ApprovalRequest> {
        let mut requests: Vec<_> = self
            .lock_pending()
            .values()
            .map(|p| p.request.clone())
            .collect();
        requests.sort_by_key(|request| request.expires_at);
        requests
    }

    /// Call only with a folder the user picked in a native dialog.
    pub async fn add_dir(&self, path: &Path, access: Access) -> Result<AllowedDir, GateError> {
        let path = resolve_path(path)?;
        if self.data_dir.starts_with(&path) || path.starts_with(&self.data_dir) {
            return Err(GateError::ContainsAppData);
        }
        let dir = AllowedDir {
            path,
            access,
            granted_at: now_ms(),
        };
        let label = access_label(access);
        self.record(
            &new_request_id(),
            "user",
            &format!("Allow {label} access to {}", dir.path.display()),
            Tier::Destructive,
            "approved",
        )
        .await?;
        let row = dir.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO allowed_dirs (path, access, granted_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT (path) DO UPDATE SET access = ?2, granted_at = ?3",
                    params![row.path.to_string_lossy(), label, row.granted_at],
                )
            })
            .await?;
        Ok(dir)
    }

    pub async fn remove_dir(&self, path: &Path) -> Result<(), GateError> {
        let stored = path.to_string_lossy().into_owned();
        self.record_removal(&format!("Remove access to {stored}"))
            .await?;
        self.db
            .call(move |conn| conn.execute("DELETE FROM allowed_dirs WHERE path = ?1", [stored]))
            .await?;
        Ok(())
    }

    /// Logs that the user took back something they had allowed.
    pub async fn record_removal(&self, what: &str) -> Result<(), GateError> {
        self.record(&new_request_id(), "user", what, Tier::ReadOnly, "auto")
            .await?;
        Ok(())
    }

    pub async fn list_dirs(&self) -> Result<Vec<AllowedDir>, GateError> {
        Ok(self
            .db
            .call(|conn| {
                conn.prepare("SELECT path, access, granted_at FROM allowed_dirs ORDER BY path")?
                    .query_map([], |row| {
                        Ok(AllowedDir {
                            path: PathBuf::from(row.get::<_, String>(0)?),
                            access: match row.get::<_, String>(1)?.as_str() {
                                "write" => Access::Write,
                                _ => Access::Read,
                            },
                            granted_at: row.get(2)?,
                        })
                    })?
                    .collect()
            })
            .await?)
    }

    /// Whether [`Self::authorize`] would stop and ask the user about this.
    pub async fn needs_approval(&self, action: Action) -> Result<bool, GateError> {
        let action = tokio::task::spawn_blocking(move || action.resolve())
            .await
            .map_err(|_| DbError::TaskFailed)??;
        Ok(self.tier(&action).await? == Tier::Destructive)
    }

    /// Newest first. Pass the last ID seen as `before` to get the next page.
    pub async fn audit_log(
        &self,
        before: Option<i64>,
        limit: u32,
    ) -> Result<Vec<AuditEntry>, GateError> {
        Ok(self
            .db
            .call(move |conn| {
                conn.prepare(
                    "SELECT id, request_id, at, actor, action, tier, decision FROM audit_log
                     WHERE ?1 IS NULL OR id < ?1 ORDER BY id DESC LIMIT ?2",
                )?
                .query_map(params![before, limit], |row| {
                    Ok(AuditEntry {
                        id: row.get(0)?,
                        request_id: row.get(1)?,
                        at: row.get(2)?,
                        actor: row.get(3)?,
                        action: row.get(4)?,
                        tier: row.get(5)?,
                        decision: row.get(6)?,
                    })
                })?
                .collect()
            })
            .await?)
    }

    async fn record(
        &self,
        request_id: &str,
        actor: &str,
        action: &str,
        tier: Tier,
        decision: &'static str,
    ) -> Result<i64, DbError> {
        let request_id = request_id.to_owned();
        let actor = actor.to_owned();
        let action = redact(action).text;
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO audit_log (request_id, at, actor, action, tier, decision)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        request_id,
                        now_ms(),
                        actor,
                        action.as_str(),
                        tier as u8,
                        decision
                    ],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .await
    }

    fn emit(&self, event: GateEvent) {
        // No listener means no one can approve, and the request then expires as denied.
        let _ = self.events.send(event);
    }

    fn lock_pending(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn access_label(access: Access) -> &'static str {
    match access {
        Access::Read => "read",
        Access::Write => "write",
    }
}

fn new_request_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("{:x}-{:x}", now_ms(), NEXT.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    struct Fixture {
        gate: Arc<PermissionGate>,
        events: mpsc::UnboundedReceiver<GateEvent>,
        root: tempfile::TempDir,
    }

    async fn fixture(timeout: Duration) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        for dir in ["data", "read", "write", "outside"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        let (tx, events) = mpsc::unbounded_channel();
        let db = Db::in_memory().unwrap();
        let gate = PermissionGate::new(db, &root.path().join("data"), timeout, tx)
            .await
            .unwrap();
        gate.add_dir(&root.path().join("read"), Access::Read)
            .await
            .unwrap();
        gate.add_dir(&root.path().join("write"), Access::Write)
            .await
            .unwrap();
        Fixture {
            gate: Arc::new(gate),
            events,
            root,
        }
    }

    async fn decisions(gate: &PermissionGate) -> Vec<String> {
        let log = gate.audit_log(None, 100).await.unwrap();
        log.into_iter()
            .rev()
            .skip(2)
            .map(|entry| entry.decision)
            .collect()
    }

    const LONG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn classifies_every_kind_of_action() {
        let f = fixture(LONG).await;
        let dirs = f.gate.list_dirs().await.unwrap();
        let root = dunce::canonicalize(f.root.path()).unwrap();
        let at = |path: &str| root.join(path);
        let command = |program: &str, args: &[&str], cwd: &str| Action::Command {
            program: program.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: at(cwd),
        };
        let agent = |cwd: &str, mode| Action::AgentRun {
            agent: "x",
            cwd: at(cwd),
            mode,
        };
        let saved = |of: &str| AgentMode::Write {
            snapshot: Some(Snapshot::for_test(at(of))),
        };
        for (action, tier) in [
            (Action::Read { path: at("read/a") }, Tier::ReadOnly),
            (
                Action::Read {
                    path: at("write/a"),
                },
                Tier::ReadOnly,
            ),
            (
                Action::Read {
                    path: at("outside/a"),
                },
                Tier::Destructive,
            ),
            (
                Action::Read {
                    path: at("reader/a"),
                },
                Tier::Destructive,
            ),
            (
                Action::Write {
                    path: at("write/a"),
                },
                Tier::WorkspaceWrite,
            ),
            (Action::Write { path: at("read/a") }, Tier::Destructive),
            (
                Action::Delete {
                    path: at("write/a"),
                },
                Tier::Destructive,
            ),
            (
                Action::SetAside {
                    path: at("write/a"),
                },
                Tier::WorkspaceWrite,
            ),
            (Action::SetAside { path: at("read/a") }, Tier::Destructive),
            (
                Action::DeleteNamespace {
                    id: 1,
                    name: "x".into(),
                },
                Tier::Destructive,
            ),
            (agent("read", AgentMode::ReadOnly), Tier::ReadOnly),
            (agent("outside", AgentMode::ReadOnly), Tier::Destructive),
            (agent("write", saved("write")), Tier::WorkspaceWrite),
            (agent("read", saved("read")), Tier::Destructive),
            (agent("write", saved("read")), Tier::Destructive),
            (
                agent("write", AgentMode::Write { snapshot: None }),
                Tier::Destructive,
            ),
            (command("ls", &["-la"], "read"), Tier::ReadOnly),
            (command("ls", &["-la"], "outside"), Tier::Destructive),
            (command("ls", &["/etc"], "read"), Tier::Destructive),
            (command("./ls", &[], "read"), Tier::Destructive),
            (command("rm", &["-rf", "."], "write"), Tier::Destructive),
            (command("sh", &["-c", "ls"], "write"), Tier::Destructive),
            (
                Action::External {
                    target: "a@b.c".into(),
                    body: redact("hi").text,
                },
                Tier::Destructive,
            ),
        ] {
            assert_eq!(classify(&action, &dirs), tier, "{action:?}");
        }
    }

    #[test]
    fn a_path_cannot_disguise_itself_in_the_prompt() {
        let action = Action::Delete {
            path: "/a\u{202e}txt.b\nRead /c/tài liệu".into(),
        };
        assert_eq!(
            action.describe(),
            r"Delete /a\u{202e}txt.b\u{a}Read /c/tài liệu"
        );
    }

    #[tokio::test]
    async fn dot_dot_cannot_leave_an_allowed_folder() {
        let mut f = fixture(LONG).await;
        let path = f.root.path().join("write/../outside/a");
        let gate = Arc::clone(&f.gate);
        let task =
            tokio::spawn(async move { gate.authorize("user", Action::Write { path }).await });
        let Some(GateEvent::Requested(request)) = f.events.recv().await else {
            panic!("expected an approval request");
        };
        assert!(!request.action.contains(".."), "{}", request.action);
        f.gate.resolve(&request.request_id, false).unwrap();
        assert!(matches!(task.await.unwrap(), Err(GateError::Denied)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_cannot_leave_an_allowed_folder() {
        use std::os::unix::fs::symlink;
        let f = fixture(Duration::from_millis(20)).await;
        let root = f.root.path();
        symlink(root.join("outside"), root.join("write/link")).unwrap();
        let through_link = Action::Write {
            path: root.join("write/link/a"),
        };
        assert!(matches!(
            f.gate.authorize("user", through_link).await,
            Err(GateError::Expired)
        ));

        symlink(root.join("outside/new"), root.join("write/dangling")).unwrap();
        let dangling = Action::Write {
            path: root.join("write/dangling"),
        };
        assert!(matches!(
            f.gate.authorize("user", dangling).await,
            Err(GateError::Path { .. })
        ));
    }

    #[tokio::test]
    async fn tier_two_blocks_until_approved() {
        let mut f = fixture(LONG).await;
        let path = f.root.path().join("write/a");
        let gate = Arc::clone(&f.gate);
        let task =
            tokio::spawn(async move { gate.authorize("agent:x", Action::Delete { path }).await });
        let Some(GateEvent::Requested(request)) = f.events.recv().await else {
            panic!("expected an approval request");
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!task.is_finished());
        assert_eq!(f.gate.pending().len(), 1);

        f.gate.resolve(&request.request_id, true).unwrap();
        task.await.unwrap().unwrap();
        assert!(matches!(
            f.events.recv().await,
            Some(GateEvent::Resolved { .. })
        ));
        assert!(f.gate.pending().is_empty());
        assert!(matches!(
            f.gate.resolve(&request.request_id, true),
            Err(GateError::UnknownRequest)
        ));
        assert_eq!(decisions(&f.gate).await, ["pending", "approved"]);
    }

    #[tokio::test]
    async fn silence_is_denial() {
        let f = fixture(Duration::from_millis(20)).await;
        let action = Action::Delete {
            path: f.root.path().join("write/a"),
        };
        assert!(matches!(
            f.gate.authorize("user", action).await,
            Err(GateError::Expired)
        ));
        assert!(f.gate.pending().is_empty());
        assert_eq!(decisions(&f.gate).await, ["pending", "expired"]);
    }

    #[tokio::test]
    async fn cancelling_withdraws_the_question() {
        let mut f = fixture(LONG).await;
        let path = f.root.path().join("write/a");
        let cancel = CancellationToken::new();
        let (gate, token) = (Arc::clone(&f.gate), cancel.clone());
        let task = tokio::spawn(async move {
            gate.authorize_until("user", Action::Delete { path }, &token)
                .await
        });
        assert!(matches!(
            f.events.recv().await,
            Some(GateEvent::Requested(_))
        ));
        cancel.cancel();
        assert!(matches!(task.await.unwrap(), Err(GateError::Denied)));
        assert!(matches!(
            f.events.recv().await,
            Some(GateEvent::Resolved { .. })
        ));
        assert!(f.gate.pending().is_empty());
        assert_eq!(decisions(&f.gate).await, ["pending", "denied"]);
    }

    #[tokio::test]
    async fn requests_left_open_at_shutdown_expire_at_startup() {
        let root = tempfile::tempdir().unwrap();
        let db = Db::in_memory().unwrap();
        let open = || {
            let (tx, _) = mpsc::unbounded_channel();
            PermissionGate::new(db.clone(), root.path(), LONG, tx)
        };
        let gate = open().await.unwrap();
        gate.record("r1", "user", "Delete x", Tier::Destructive, "pending")
            .await
            .unwrap();
        drop(gate);
        open().await.unwrap();
        let gate = open().await.unwrap();
        let log: Vec<_> = gate
            .audit_log(None, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.decision)
            .collect();
        assert_eq!(log, ["expired", "pending"]);
    }

    #[tokio::test]
    async fn audit_entries_are_redacted() {
        let f = fixture(Duration::from_millis(10)).await;
        let action = Action::Command {
            program: "mysql".into(),
            args: vec!["--password=hunter2".into()],
            cwd: f.root.path().join("read"),
        };
        let _ = f.gate.authorize("user", action).await;
        let log = f.gate.audit_log(None, 1).await.unwrap();
        assert!(!log[0].action.contains("hunter2"), "{}", log[0].action);
    }

    #[tokio::test]
    async fn refuses_folders_that_contain_app_data() {
        let f = fixture(LONG).await;
        for path in [f.root.path().to_owned(), f.root.path().join("data")] {
            assert!(matches!(
                f.gate.add_dir(&path, Access::Read).await,
                Err(GateError::ContainsAppData)
            ));
        }
    }

    #[tokio::test]
    async fn removing_a_folder_ends_its_access() {
        let f = fixture(Duration::from_millis(10)).await;
        let dir = dunce::canonicalize(f.root.path().join("read")).unwrap();
        let read = Action::Read {
            path: dir.join("a"),
        };
        f.gate.authorize("user", read.clone()).await.unwrap();
        f.gate.remove_dir(&dir).await.unwrap();
        assert!(matches!(
            f.gate.authorize("user", read).await,
            Err(GateError::Expired)
        ));
    }
}
