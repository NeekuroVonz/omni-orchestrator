//! Has an agent take facts from a namespace's logs, in the background.
//!
//! It runs only in namespaces where the user chose an agent for this, because it sends
//! the logs, meetings included, without asking each time.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Serialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{Candidate, Runner, StepError, find_json};
use crate::agents::detector::DetectEnv;
use crate::memory::consolidator::{self, Reply};
use crate::memory::db::Db;
use crate::memory::embedder::Embedder;
use crate::memory::{self, MemoryError, NamespaceId};
use crate::security::permission_gate::{AgentMode, PermissionGate};
use crate::security::redactor::redact;

pub struct Organizer {
    db: Db,
    gate: Arc<PermissionGate>,
    embedder: Arc<Embedder>,
    current: Mutex<Option<(NamespaceId, CancellationToken)>>,
    trouble: Mutex<HashMap<NamespaceId, Trouble>>,
    /// Counts up whenever something here changes.
    changes: watch::Sender<u64>,
}

#[derive(Default)]
struct Trouble {
    /// Logs whose reply could not be used. Skipped until the app restarts, so one bad log
    /// does not use up the agent's quota.
    skip: Vec<i64>,
    last: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryStatus {
    pub agent_id: Option<String>,
    /// Logs that no facts have been taken from.
    pub waiting: u32,
    pub working: bool,
    /// Why the last attempt did not finish.
    pub problem: Option<String>,
}

impl Organizer {
    pub fn new(db: Db, gate: Arc<PermissionGate>, embedder: Arc<Embedder>) -> Self {
        Self {
            db,
            gate,
            embedder,
            current: Mutex::default(),
            trouble: Mutex::default(),
            changes: watch::Sender::default(),
        }
    }

    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub async fn status(&self, ns: NamespaceId) -> Result<MemoryStatus, MemoryError> {
        Ok(MemoryStatus {
            agent_id: memory::memory_agent(&self.db, ns).await?,
            waiting: consolidator::count_waiting(&self.db, ns).await?,
            working: lock(&self.current)
                .as_ref()
                .is_some_and(|(at, _)| *at == ns),
            problem: lock(&self.trouble).get(&ns).and_then(|t| t.last.clone()),
        })
    }

    /// Stops work in this namespace and forgets earlier trouble. Call when the user turns
    /// this off or picks another agent.
    pub fn reset(&self, ns: NamespaceId) {
        if let Some((_, cancel)) = lock(&self.current).as_ref().filter(|(at, _)| *at == ns) {
            cancel.cancel();
        }
        lock(&self.trouble).remove(&ns);
        self.changed();
    }

    /// Goes through the logs that are waiting, oldest first. Call it for one namespace at
    /// a time.
    pub async fn run(&self, ns: NamespaceId, agent: &Candidate, env: Arc<DetectEnv>) {
        let cancel = CancellationToken::new();
        *lock(&self.current) = Some((ns, cancel.clone()));
        self.changed();
        let runner = Runner {
            actor: "system",
            gate: Arc::clone(&self.gate),
            env,
            cwd: self.gate.empty_dir().to_owned(),
            cancel: cancel.clone(),
        };
        let result = self.work(ns, agent, &runner).await;
        *lock(&self.current) = None;
        // After a reset, what this run found out no longer matters.
        if !cancel.is_cancelled() {
            let mut trouble = lock(&self.trouble);
            let trouble = trouble.entry(ns).or_default();
            match result {
                Err(error) => trouble.last = Some(format!("{}: {error}", agent.spec.name)),
                Ok(()) if trouble.skip.is_empty() => trouble.last = None,
                Ok(()) => {}
            }
        }
        self.changed();
    }

    async fn work(
        &self,
        ns: NamespaceId,
        agent: &Candidate,
        runner: &Runner,
    ) -> Result<(), StepError> {
        loop {
            let skip = lock(&self.trouble)
                .get(&ns)
                .map(|t| t.skip.clone())
                .unwrap_or_default();
            let next = consolidator::next_log(&self.db, ns, skip).await;
            let Some(log) = next.map_err(failed)? else {
                return Ok(());
            };
            let questions = consolidator::questions(&self.db, &self.embedder, ns, &log)
                .await
                .map_err(failed)?;
            let expected = questions.len();
            let mut replies = Vec::new();
            for question in questions {
                let prompt = redact(&question.prompt).text;
                let reply = runner
                    .run(agent, AgentMode::ReadOnly, prompt, |_| {})
                    .await?;
                match find_json::<Reply>(&reply) {
                    Some(reply) => replies.push((question, reply)),
                    None => break,
                }
            }
            // The user may have turned this off while the agent was answering.
            if runner.cancel.is_cancelled() {
                return Err(StepError::Cancelled);
            }
            if replies.len() < expected {
                let mut trouble = lock(&self.trouble);
                let trouble = trouble.entry(ns).or_default();
                trouble.skip.push(log.id);
                let name = agent.spec.name;
                trouble.last = Some(format!("{name} gave a reply that could not be used"));
                continue;
            }
            consolidator::store(&self.db, ns, &log, replies)
                .await
                .map_err(failed)?;
            consolidator::embed_missing(&self.db, &self.embedder, ns)
                .await
                .map_err(failed)?;
            self.changed();
        }
    }

    fn changed(&self) {
        self.changes.send_modify(|count| *count += 1);
    }
}

fn failed(error: MemoryError) -> StepError {
    StepError::Failed(error.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
