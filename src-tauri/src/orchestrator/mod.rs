//! Turns a request into steps and has agents carry them out.

pub mod dag_engine;
pub mod organizer;
pub mod profiler;
pub mod router;
pub mod runs;
pub mod skills;
mod tool_loop;

use std::path::PathBuf;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use crate::agents::AgentSpec;
use crate::agents::detector::{AgentInfo, AgentStatus, AuthStatus, DetectEnv};
use crate::agents::pty_adapter::{self, AgentEvent, ExitReason};
use crate::security::permission_gate::{Action, AgentMode, GateError, PermissionGate};
use crate::security::redactor::Redacted;

/// An agent that is installed, signed in as far as we know, and ready for work.
#[derive(Clone)]
pub struct Candidate {
    pub spec: &'static AgentSpec,
    pub info: AgentInfo,
}

impl Candidate {
    pub fn from_detected(agents: &[AgentInfo]) -> Vec<Self> {
        agents
            .iter()
            .filter(|a| a.status == AgentStatus::Ready && a.auth != AuthStatus::SignedOut)
            .filter_map(|a| {
                Some(Self {
                    spec: crate::agents::spec(a.id)?,
                    info: a.clone(),
                })
            })
            .collect()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StepError {
    #[error("stopped")]
    Cancelled,
    /// The user or a rule said no. Another agent must not be tried instead.
    #[error(transparent)]
    Refused(#[from] GateError),
    /// Something other than the agent went wrong, so another one would not help.
    #[error("{0}")]
    Impossible(String),
    /// The agent did not do the work. Another one might.
    #[error("{0}")]
    Failed(String),
}

/// Runs single agents for one request.
#[derive(Clone)]
pub struct Runner {
    /// Who asked, for the audit log: `user`, or `system` for background work.
    pub actor: &'static str,
    pub gate: Arc<PermissionGate>,
    pub env: Arc<DetectEnv>,
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
}

pub enum Progress<'a> {
    AwaitingApproval,
    /// Allowed, under this audit entry.
    Started(i64),
    Line(&'a Redacted),
}

impl Runner {
    /// Asks the gate, runs the agent and returns its whole reply.
    pub async fn run(
        &self,
        agent: &Candidate,
        mode: AgentMode,
        prompt: Redacted,
        mut progress: impl FnMut(Progress<'_>),
    ) -> Result<String, StepError> {
        if self.cancel.is_cancelled() {
            return Err(StepError::Cancelled);
        }
        let action = Action::AgentRun {
            agent: agent.spec.name,
            cwd: self.cwd.clone(),
            mode,
        };
        if self.gate.needs_approval(action.clone()).await? {
            progress(Progress::AwaitingApproval);
        }
        let permit = match self
            .gate
            .authorize_until(self.actor, action, &self.cancel)
            .await
        {
            Err(_) if self.cancel.is_cancelled() => return Err(StepError::Cancelled),
            permit => permit?,
        };
        progress(Progress::Started(permit.audit_id()));

        let (spec, info) = (agent.spec, agent.info.clone());
        let (env, cancel) = (Arc::clone(&self.env), self.cancel.clone());
        let mut events = tokio::task::spawn_blocking(move || {
            pty_adapter::spawn(spec, &info, &env, &prompt, permit, cancel)
        })
        .await
        .map_err(|error| StepError::Failed(error.to_string()))?
        .map_err(|error| StepError::Failed(error.to_string()))?;

        let mut lines: Vec<String> = Vec::new();
        while let Some(event) = events.recv().await {
            match event {
                AgentEvent::Output { text } => {
                    progress(Progress::Line(&text));
                    lines.push(text.as_str().to_owned());
                }
                AgentEvent::Exited { code, reason } => {
                    let reply = lines.join("\n");
                    return match reason {
                        ExitReason::Cancelled => Err(StepError::Cancelled),
                        ExitReason::TimedOut => {
                            Err(StepError::Failed("stopped after 30 minutes".into()))
                        }
                        ExitReason::Finished if code != 0 => Err(StepError::Failed(
                            why_it_failed(&lines)
                                .unwrap_or_else(|| format!("exited with code {code}")),
                        )),
                        ExitReason::Finished if reply.trim().is_empty() => {
                            Err(StepError::Failed("returned an empty reply".into()))
                        }
                        ExitReason::Finished => Ok(reply),
                    };
                }
            }
        }
        Err(StepError::Failed("ended without a result".into()))
    }
}

/// The line that names an error, or else the last one with words in it.
fn why_it_failed(lines: &[String]) -> Option<String> {
    lines
        .iter()
        .find(|line| line.to_lowercase().contains("error"))
        .or_else(|| {
            lines
                .iter()
                .rev()
                .find(|line| line.contains(char::is_alphanumeric))
        })
        .map(|line| clip(line.trim(), 300))
}

/// Agents often wrap JSON in prose or a code fence, so take the first object that fits.
fn find_json<T: DeserializeOwned>(reply: &str) -> Option<T> {
    reply.match_indices('{').find_map(|(at, _)| {
        serde_json::Deserializer::from_str(&reply[at..])
            .into_iter::<T>()
            .next()?
            .ok()
    })
}

/// Shortens text to `max` characters and says so, so an agent knows what is missing.
pub fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((end, _)) => {
            let left_out = text[end..].chars().count();
            format!("{} [… {left_out} more characters left out]", &text[..end])
        }
    }
}
