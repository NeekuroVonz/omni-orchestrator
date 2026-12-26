//! Stores requests and their steps. Everything read here belongs to one namespace.

use std::path::PathBuf;

use rusqlite::{OptionalExtension, Row, params};
use serde::Serialize;

use super::router::DagNode;
use crate::memory::NamespaceId;
use crate::memory::db::{Db, DbError, now_ms};
use crate::security::redactor::Redacted;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    Pending,
    Running,
    AwaitingApproval,
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
}

impl NodeStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Succeeded,
    Failed,
    Cancelled,
}

impl RunStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DagRun {
    pub id: i64,
    pub request: String,
    pub cwd: String,
    pub status: String,
    pub error: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DagRunDetail {
    pub run: DagRun,
    pub nodes: Vec<NodeDetail>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeDetail {
    pub key: String,
    pub title: String,
    pub prompt: String,
    pub depends_on: Vec<String>,
    pub writes: bool,
    pub tools: Option<String>,
    pub skill: Option<String>,
    pub agent_id: Option<String>,
    pub status: String,
    pub output: Option<String>,
    pub error: Option<String>,
    /// Set while there are file changes to undo.
    pub audit_id: Option<i64>,
    pub changes: Vec<String>,
}

pub async fn create(
    db: &Db,
    ns: NamespaceId,
    request: &Redacted,
    cwd: PathBuf,
) -> Result<i64, DbError> {
    let request = request.as_str().to_owned();
    db.call(move |conn| {
        conn.execute(
            "INSERT INTO dag_runs (namespace_id, request, cwd, status, created_at)
             VALUES (?1, ?2, ?3, 'running', ?4)",
            params![ns, request, cwd.to_string_lossy(), now_ms()],
        )?;
        Ok(conn.last_insert_rowid())
    })
    .await
}

pub async fn add_nodes(db: &Db, run_id: i64, nodes: &[DagNode]) -> Result<(), DbError> {
    let nodes = nodes.to_vec();
    db.call(move |conn| {
        let tx = conn.transaction()?;
        for node in nodes {
            tx.execute(
                "INSERT INTO dag_nodes (run_id, node_key, title, prompt, depends_on, writes, status,
                                        tools, skill)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8)",
                params![
                    run_id,
                    node.key,
                    node.title,
                    node.prompt,
                    serde_json::json!(node.depends_on).to_string(),
                    node.writes,
                    node.tools,
                    node.skill
                ],
            )?;
        }
        tx.commit()
    })
    .await
}

/// What is known about a step after a change. `None` fields are stored as such.
#[derive(Debug, Clone, Default)]
pub struct NodeUpdate {
    pub agent_id: Option<&'static str>,
    pub attempts: u32,
    pub output: Option<String>,
    pub error: Option<String>,
    pub audit_id: Option<i64>,
}

pub async fn set_node(
    db: &Db,
    run_id: i64,
    key: &str,
    status: NodeStatus,
    update: NodeUpdate,
) -> Result<(), DbError> {
    let key = key.to_owned();
    db.call(move |conn| {
        conn.execute(
            "UPDATE dag_nodes SET status = ?3, agent_id = ?4, attempts = ?5, output = ?6,
                                  error = ?7, audit_id = ?8
             WHERE run_id = ?1 AND node_key = ?2",
            params![
                run_id,
                key,
                status.as_str(),
                update.agent_id,
                update.attempts,
                update.output,
                update.error,
                update.audit_id
            ],
        )
    })
    .await?;
    Ok(())
}

/// Also closes any step that an error left open.
pub async fn finish(
    db: &Db,
    run_id: i64,
    status: RunStatus,
    error: Option<String>,
) -> Result<(), DbError> {
    db.call(move |conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE dag_nodes SET status = 'cancelled'
             WHERE run_id = ?1 AND status IN ('pending', 'running', 'awaiting_approval')",
            [run_id],
        )?;
        tx.execute(
            "UPDATE dag_runs SET status = ?2, error = ?3, finished_at = ?4 WHERE id = ?1",
            params![run_id, status.as_str(), error, now_ms()],
        )?;
        tx.commit()
    })
    .await
}

/// Closes runs that were still going when the app last quit.
pub async fn close_interrupted(db: &Db) -> Result<(), DbError> {
    db.call(|conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE dag_nodes SET status = 'cancelled'
             WHERE status IN ('pending', 'running', 'awaiting_approval')",
            [],
        )?;
        tx.execute(
            "UPDATE dag_runs SET status = 'cancelled', finished_at = ?1,
                                 error = 'The app closed before this finished.'
             WHERE status = 'running'",
            [now_ms()],
        )?;
        tx.commit()
    })
    .await
}

const RUN_COLUMNS: &str = "id, request, cwd, status, error, created_at";

fn read_run(row: &Row<'_>) -> rusqlite::Result<DagRun> {
    Ok(DagRun {
        id: row.get(0)?,
        request: row.get(1)?,
        cwd: row.get(2)?,
        status: row.get(3)?,
        error: row.get(4)?,
        created_at: row.get(5)?,
    })
}

/// Newest first. Pass the last ID seen as `before` to get the next page.
pub async fn list(
    db: &Db,
    ns: NamespaceId,
    before: Option<i64>,
    limit: u32,
) -> Result<Vec<DagRun>, DbError> {
    db.call(move |conn| {
        conn.prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM dag_runs
             WHERE namespace_id = ?1 AND (?2 IS NULL OR id < ?2) ORDER BY id DESC LIMIT ?3"
        ))?
        .query_map(params![ns, before, limit], read_run)?
        .collect()
    })
    .await
}

pub async fn get(db: &Db, ns: NamespaceId, run_id: i64) -> Result<Option<DagRunDetail>, DbError> {
    db.call(move |conn| {
        let run = conn
            .query_row(
                &format!("SELECT {RUN_COLUMNS} FROM dag_runs WHERE namespace_id = ?1 AND id = ?2"),
                params![ns, run_id],
                read_run,
            )
            .optional()?;
        let Some(run) = run else { return Ok(None) };
        let mut nodes: Vec<NodeDetail> = conn
            .prepare(
                "SELECT node_key, title, prompt, depends_on, writes, agent_id, status, output,
                        error, audit_id, tools, skill
                 FROM dag_nodes WHERE run_id = ?1 ORDER BY rowid",
            )?
            .query_map([run_id], |row| {
                Ok(NodeDetail {
                    key: row.get(0)?,
                    title: row.get(1)?,
                    prompt: row.get(2)?,
                    depends_on: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default(),
                    writes: row.get(4)?,
                    agent_id: row.get(5)?,
                    status: row.get(6)?,
                    output: row.get(7)?,
                    error: row.get(8)?,
                    audit_id: row.get(9)?,
                    tools: row.get(10)?,
                    skill: row.get(11)?,
                    changes: Vec::new(),
                })
            })?
            .collect::<Result<_, _>>()?;
        for node in &mut nodes {
            node.changes = conn
                .prepare(
                    "SELECT path FROM rollback_entries
                     WHERE audit_id = ?1 AND reverted_at IS NULL ORDER BY path",
                )?
                .query_map([node.audit_id], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            if node.changes.is_empty() {
                node.audit_id = None;
            }
        }
        Ok(Some(DagRunDetail { run, nodes }))
    })
    .await
}
