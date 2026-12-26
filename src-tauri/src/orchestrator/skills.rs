//! Has an agent draft skills, tries drafts out on a copy, and runs the scripts of active ones.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use rmcp::transport::child_process::process_wrap::tokio::CommandWrap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::{Candidate, Runner, StepError, find_json, router};
use crate::agents::Capability;
use crate::agents::detector::{DetectEnv, find_binary};
use crate::agents::pty_adapter::launcher;
use crate::memory::NamespaceId;
use crate::memory::skills::{
    MAX_MANIFEST, Playbook, ScriptStep, SkillError, SkillFiles, SkillStore, describe,
};
use crate::security::permission_gate::{Action, AgentMode, GateError, PermissionGate, Permit};
use crate::security::redactor::redact;
use crate::security::workspace::{Workspace, WorkspaceError};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Kept from each of a command's two outputs.
const MAX_OUTPUT: u64 = 100_000;

#[derive(Debug, thiserror::Error)]
pub enum DraftError {
    #[error("no agent that is ready can write a skill")]
    NoAgent,
    #[error("the agent's reply is not a skill: {0}")]
    Unusable(String),
    #[error(transparent)]
    Step(#[from] StepError),
    #[error(transparent)]
    Skill(#[from] SkillError),
}

#[derive(Deserialize)]
struct Drafted {
    name: String,
    description: String,
    instructions: String,
    #[serde(default)]
    scripts: BTreeMap<String, Vec<ScriptStep>>,
}

/// Has the first agent that answers write a skill, and stores it as a draft.
pub async fn draft(
    store: &SkillStore,
    ns: NamespaceId,
    runner: &Runner,
    candidates: &[Candidate],
    wish: &str,
) -> Result<i64, DraftError> {
    let prompt = redact(&draft_prompt(wish)).text;
    let mut problem = DraftError::NoAgent;
    for agent in router::rank(candidates, Capability::Code, false) {
        let reply = runner
            .run(&agent, AgentMode::ReadOnly, prompt.clone(), |_| {})
            .await;
        match reply {
            Ok(reply) => {
                let drafted = find_json::<Drafted>(&reply).ok_or_else(|| {
                    DraftError::Unusable("it does not have the parts that were asked for".into())
                })?;
                let scripts = drafted
                    .scripts
                    .into_iter()
                    .filter_map(|(name, steps)| {
                        Some((name, serde_json::to_string_pretty(&steps).ok()?))
                    })
                    .collect();
                let files = SkillFiles::new(
                    &drafted.name,
                    &drafted.description,
                    &drafted.instructions,
                    scripts,
                );
                return match store.add_draft(ns, files).await {
                    Err(SkillError::Invalid(why)) => Err(DraftError::Unusable(why)),
                    result => Ok(result?),
                };
            }
            Err(error @ StepError::Failed(_)) => problem = error.into(),
            Err(stop) => return Err(stop.into()),
        }
    }
    Err(problem)
}

fn draft_prompt(wish: &str) -> String {
    format!(
        r#"Write a skill: a short playbook that an AI agent follows whenever a task like the one below comes up. Do not carry out the task. Reply with only this JSON object and no other text:
{{"name":"short-name","description":"When to use it, in one sentence","instructions":"The steps, in Markdown","scripts":{{}}}}

Rules:
- "name" has only lowercase letters, digits and dashes.
- "instructions" says what to do, in order, and how to check the result. Stay under {} characters. Write in the language of the task.
- The task may be a list of apps and controls someone used repeatedly. Work out what it is for, and describe that work so an agent can do it without those apps where possible.
- "scripts" is usually empty. Add one only if the same files or commands are needed every time. It maps a script name to its steps, each one of:
  {{"read":"notes/today.md"}}
  {{"write":{{"path":"notes/today.md","content":"text"}}}}
  {{"run":["git","status"]}}
  Paths are relative, use / and stay inside the current folder. "run" starts one program without a shell, so there are no pipes, variables or wildcards.
- Never include passwords, keys or personal data.

<task>
{wish}
</task>"#,
        MAX_MANIFEST - 1_000
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DryRunReport {
    pub passed: bool,
    pub steps: Vec<DryRunStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DryRunStep {
    pub script: String,
    pub action: String,
    pub outcome: Outcome,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Worked on the copy.
    Done,
    /// Not run: in real use it stops and asks the user.
    WouldAsk,
    Failed,
}

/// Tries every script on a copy of the folder. Commands are only listed, since what they do
/// cannot be confined to the copy.
pub async fn dry_run(
    store: &SkillStore,
    workspace: &Workspace,
    ns: NamespaceId,
    id: i64,
    folder: Permit,
) -> Result<DryRunReport, DryRunError> {
    let (Action::Read { path }, _) = folder.into_parts() else {
        return Err(WorkspaceError::WrongPermit.into());
    };
    let (playbook, sha256) = store.load(ns, id).await?;
    let mut steps = Vec::new();
    if !playbook.scripts.is_empty() {
        let copy = workspace
            .snapshot(&path)
            .await?
            .ok_or(DryRunError::TooLarge)?;
        let root = copy.copy().to_owned();
        let tried = tokio::task::spawn_blocking(move || try_scripts(&playbook, &root)).await;
        workspace.discard(copy).await?;
        steps = tried.map_err(|error| DryRunError::Stopped(error.to_string()))?;
    }
    let passed = steps.iter().all(|step| step.outcome != Outcome::Failed);
    if passed {
        store.mark_passed(ns, id, sha256).await?;
    }
    Ok(DryRunReport { passed, steps })
}

#[derive(Debug, thiserror::Error)]
pub enum DryRunError {
    #[error("this folder is too large to copy: choose a smaller one")]
    TooLarge,
    #[error("the dry run stopped unexpectedly: {0}")]
    Stopped(String),
    #[error(transparent)]
    Skill(#[from] SkillError),
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
}

/// The copy has no links and script paths have no `..`, so nothing here can leave it.
fn try_scripts(playbook: &Playbook, root: &Path) -> Vec<DryRunStep> {
    let mut report = Vec::new();
    for (script, steps) in &playbook.scripts {
        for step in steps {
            let result = match step {
                ScriptStep::Read(path) => std::fs::read(root.join(path)).map(drop),
                ScriptStep::Write { path, content } => {
                    let path = root.join(path);
                    path.parent()
                        .map_or(Ok(()), std::fs::create_dir_all)
                        .and_then(|()| std::fs::write(path, content))
                }
                ScriptStep::Run(_) => Ok(()),
            };
            report.push(DryRunStep {
                script: script.clone(),
                action: describe(step),
                outcome: match (&result, step) {
                    (Err(_), _) => Outcome::Failed,
                    (Ok(()), ScriptStep::Run(_)) => Outcome::WouldAsk,
                    (Ok(()), _) => Outcome::Done,
                },
                detail: result.err().map(|error| error.to_string()),
            });
        }
    }
    report
}

pub fn changes_things(steps: &[ScriptStep]) -> bool {
    steps
        .iter()
        .any(|step| !matches!(step, ScriptStep::Read(_)))
}

pub struct ScriptRunner<'a> {
    pub gate: &'a PermissionGate,
    pub workspace: &'a Workspace,
    pub env: &'a DetectEnv,
    pub cwd: &'a Path,
    pub actor: &'static str,
    pub cancel: &'a CancellationToken,
}

impl ScriptRunner<'_> {
    /// Runs the steps in order until one fails. Each passes the gate on its own.
    /// `asking` is told when the user has to answer, and again when they have.
    pub async fn run(
        &self,
        steps: &[ScriptStep],
        mut asking: impl FnMut(bool),
    ) -> Result<String, StepError> {
        let mut report = String::new();
        for step in steps {
            let action = match step {
                ScriptStep::Read(path) => Action::Read {
                    path: self.cwd.join(path),
                },
                ScriptStep::Write { path, .. } => Action::Write {
                    path: self.cwd.join(path),
                },
                ScriptStep::Run(command) => Action::Command {
                    program: command.first().cloned().unwrap_or_default(),
                    args: command.iter().skip(1).cloned().collect(),
                    cwd: self.cwd.to_owned(),
                },
            };
            let permit = ask(self.gate, self.actor, action, self.cancel, &mut asking).await?;
            let result = match step {
                ScriptStep::Read(_) => self
                    .workspace
                    .read_file(permit)
                    .await
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .map_err(|error| error.to_string()),
                ScriptStep::Write { content, .. } => self
                    .workspace
                    .write_file(permit, content.clone().into_bytes())
                    .await
                    .map(|()| "done".to_owned())
                    .map_err(|error| error.to_string()),
                ScriptStep::Run(_) => run_command(permit, self.env, self.cancel).await?,
            };
            report.push_str(&format!("{}:\n", describe(step)));
            match result {
                Ok(text) => report.push_str(&format!("{text}\n")),
                Err(why) => {
                    report.push_str(&format!("failed: {why}\nThe steps after it did not run."));
                    break;
                }
            }
        }
        Ok(redact(&report).text.as_str().to_owned())
    }
}

/// Asks the gate, and tells `asking` when that means waiting for the user.
pub(super) async fn ask(
    gate: &PermissionGate,
    actor: &str,
    action: Action,
    cancel: &CancellationToken,
    asking: &mut impl FnMut(bool),
) -> Result<Permit, StepError> {
    let waits = gate.needs_approval(action.clone()).await?;
    if waits {
        asking(true);
    }
    let permit = gate.authorize_until(actor, action, cancel).await;
    if waits {
        asking(false);
    }
    match permit {
        Err(_) if cancel.is_cancelled() => Err(StepError::Cancelled),
        permit => Ok(permit?),
    }
}

/// Runs the command the permit covers. The inner error is one the agent can learn from.
async fn run_command(
    permit: Permit,
    env: &DetectEnv,
    cancel: &CancellationToken,
) -> Result<Result<String, String>, StepError> {
    let (Action::Command { program, args, cwd }, _) = permit.into_parts() else {
        return Err(GateError::Denied.into());
    };
    let Some(binary) = find_binary(env, &program) else {
        return Ok(Err(format!("{program} is not installed")));
    };
    let (binary, first_args) = match launcher(&binary, env) {
        Ok(found) => found,
        Err(error) => return Ok(Err(error.to_string())),
    };
    let mut command = Command::new(binary);
    command
        .args(first_args)
        .args(args)
        .env_clear()
        .envs(&env.vars)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut command = CommandWrap::from(command);
    // Stopping has to reach what the command itself started.
    #[cfg(unix)]
    command.wrap(rmcp::transport::child_process::process_wrap::tokio::ProcessGroup::leader());
    #[cfg(windows)]
    command
        .wrap(
            rmcp::transport::child_process::process_wrap::tokio::CreationFlags(
                0x0800_0000, // CREATE_NO_WINDOW: no console flashes on screen
            ),
        )
        .wrap(rmcp::transport::child_process::process_wrap::tokio::JobObject);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return Ok(Err(error.to_string())),
    };
    let (out, err) = (child.stdout().take(), child.stderr().take());
    let finished = async {
        let (out, err, status) = tokio::join!(collect(out), collect(err), child.wait());
        (out, err, status)
    };
    let done = tokio::select! {
        done = finished => Some(done),
        () = tokio::time::sleep(COMMAND_TIMEOUT) => None,
        () = cancel.cancelled() => None,
    };
    let Some((out, err, status)) = done else {
        let _ = Box::into_pin(child.kill()).await;
        return if cancel.is_cancelled() {
            Err(StepError::Cancelled)
        } else {
            Ok(Err("stopped after 10 minutes".into()))
        };
    };
    let text = format!("{out}{err}");
    Ok(match status {
        Ok(status) if status.success() => Ok(text),
        Ok(status) => Err(format!("{status}\n{text}")),
        Err(error) => Err(error.to_string()),
    })
}

/// Reads to the end, so the command never waits for us, but keeps only the start.
async fn collect(output: Option<impl AsyncRead + Unpin>) -> String {
    let Some(mut output) = output else {
        return String::new();
    };
    let mut kept = Vec::new();
    let _ = (&mut output).take(MAX_OUTPUT).read_to_end(&mut kept).await;
    let _ = tokio::io::copy(&mut output, &mut tokio::io::sink()).await;
    String::from_utf8_lossy(&kept).into_owned()
}
