//! Namespaces and the logs inside them. Every query takes a [`NamespaceId`], so nothing
//! can read across namespaces.

pub mod consolidator;
pub mod db;
pub mod embedder;
pub mod hybrid_search;
pub mod skills;
pub mod workflows;

use rusqlite::types::{Assign, ToSql};
use rusqlite::{ErrorCode, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::security::permission_gate::{Action, GateError, Permit};
use crate::security::redactor::Redacted;
use db::{Db, DbError, now_ms};

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("give the namespace a name of up to {MAX_NAME} characters")]
    InvalidName,
    #[error("there is already a namespace with this name")]
    NameTaken,
    #[error("this namespace no longer exists")]
    UnknownNamespace,
    #[error("keep at least one namespace")]
    LastNamespace,
    #[error("a request or recording is still running in this namespace: stop it first")]
    Busy,
    #[error("this meeting no longer exists")]
    UnknownMeeting,
    #[error("this permission is for a different action")]
    WrongPermit,
    #[error(transparent)]
    Embed(#[from] embedder::EmbedError),
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Db(#[from] DbError),
}

const MAX_NAME: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NamespaceId(pub i64);

impl ToSql for NamespaceId {
    fn to_sql(&self, assign: Assign<'_>) -> rusqlite::Result<()> {
        self.0.to_sql(assign)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NamespaceKind {
    Project,
    Business,
    Personal,
}

impl NamespaceKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Business => "business",
            Self::Personal => "personal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Namespace {
    pub id: NamespaceId,
    pub name: String,
    pub kind: NamespaceKind,
}

pub async fn list_namespaces(db: &Db) -> Result<Vec<Namespace>, MemoryError> {
    Ok(db
        .call(|conn| {
            conn.prepare("SELECT id, name, kind FROM namespaces ORDER BY name COLLATE NOCASE")?
                .query_map([], |row| {
                    Ok(Namespace {
                        id: NamespaceId(row.get(0)?),
                        name: row.get(1)?,
                        kind: match row.get::<_, String>(2)?.as_str() {
                            "project" => NamespaceKind::Project,
                            "business" => NamespaceKind::Business,
                            _ => NamespaceKind::Personal,
                        },
                    })
                })?
                .collect()
        })
        .await?)
}

pub async fn create_namespace(
    db: &Db,
    name: &str,
    kind: NamespaceKind,
) -> Result<Namespace, MemoryError> {
    let name = name.trim().to_owned();
    // The name appears in the approval prompt, so it must not be able to fake one.
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(MemoryError::InvalidName);
    }
    let stored = name.clone();
    let id = db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO namespaces (name, kind, created_at) VALUES (?1, ?2, ?3)",
                params![stored, kind.as_str(), now_ms()],
            )?;
            Ok(NamespaceId(conn.last_insert_rowid()))
        })
        .await
        .map_err(|error| match error {
            DbError::Sqlite(e) if e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                MemoryError::NameTaken
            }
            other => other.into(),
        })?;
    Ok(Namespace { id, name, kind })
}

/// Deletes the namespace the permit names, with everything stored in it.
pub async fn delete_namespace(db: &Db, permit: Permit) -> Result<(), MemoryError> {
    let (Action::DeleteNamespace { id, .. }, _) = permit.into_parts() else {
        return Err(MemoryError::WrongPermit);
    };
    // Checked again in one step with the delete, since approval can take minutes.
    let deleted = db
        .call(move |conn| {
            conn.execute(
                "DELETE FROM namespaces WHERE id = ?1
                 AND (SELECT count(*) FROM namespaces) > 1
                 AND NOT EXISTS (SELECT 1 FROM dag_runs WHERE namespace_id = ?1 AND status = 'running')",
                [id],
            )
        })
        .await?;
    if deleted == 1 {
        return Ok(());
    }
    Err(why_kept(db, NamespaceId(id)).await?)
}

/// Fails if the namespace cannot be deleted now, so the user is not asked for nothing.
pub async fn check_deletable(db: &Db, id: NamespaceId) -> Result<Namespace, MemoryError> {
    let all = list_namespaces(db).await?;
    let count = all.len();
    let found = all
        .into_iter()
        .find(|namespace| namespace.id == id)
        .ok_or(MemoryError::UnknownNamespace)?;
    if count == 1 {
        return Err(MemoryError::LastNamespace);
    }
    let busy: bool = db
        .call(move |conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM dag_runs WHERE namespace_id = ?1 AND status = 'running')",
                [id],
                |row| row.get(0),
            )
        })
        .await?;
    if busy {
        Err(MemoryError::Busy)
    } else {
        Ok(found)
    }
}

async fn why_kept(db: &Db, id: NamespaceId) -> Result<MemoryError, MemoryError> {
    match check_deletable(db, id).await {
        Err(reason) => Ok(reason),
        // It became deletable in between. Trying again will work.
        Ok(_) => Ok(MemoryError::Busy),
    }
}

/// Adds one finished task to the namespace's chronological log.
pub async fn log_task(db: &Db, ns: NamespaceId, content: Redacted) -> Result<i64, MemoryError> {
    add_log(db, ns, "task", content, now_ms()).await
}

/// Adds a meeting's transcript, dated when the meeting started.
pub async fn log_meeting(
    db: &Db,
    ns: NamespaceId,
    content: Redacted,
    started_at: i64,
) -> Result<i64, MemoryError> {
    add_log(db, ns, "meeting", content, started_at).await
}

async fn add_log(
    db: &Db,
    ns: NamespaceId,
    kind: &'static str,
    content: Redacted,
    at: i64,
) -> Result<i64, MemoryError> {
    Ok(db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO episodic_logs (namespace_id, kind, content, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![ns, kind, content.as_str(), at],
            )?;
            Ok(conn.last_insert_rowid())
        })
        .await?)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Meeting {
    pub id: i64,
    pub started_at: i64,
    pub transcript: String,
    /// Whether facts have been taken from it.
    pub organized: bool,
    pub facts: Vec<Fact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Fact {
    pub id: i64,
    pub kind: String,
    pub content: String,
    pub created_at: i64,
}

/// Newest first. Pass the last meeting seen as `before` to get the next page.
pub async fn list_meetings(
    db: &Db,
    ns: NamespaceId,
    before: Option<i64>,
    limit: u32,
) -> Result<Vec<Meeting>, MemoryError> {
    Ok(db
        .call(move |conn| {
            let mut meetings: Vec<Meeting> = conn
                .prepare(
                    "SELECT id, created_at, content, consolidated_at IS NOT NULL FROM episodic_logs
                     WHERE namespace_id = ?1 AND kind = 'meeting'
                       AND (?2 IS NULL OR (created_at, id) <
                            (SELECT created_at, id FROM episodic_logs WHERE id = ?2 AND namespace_id = ?1))
                     ORDER BY created_at DESC, id DESC LIMIT ?3",
                )?
                .query_map(params![ns, before, limit], |row| {
                    Ok(Meeting {
                        id: row.get(0)?,
                        started_at: row.get(1)?,
                        transcript: row.get(2)?,
                        organized: row.get(3)?,
                        facts: Vec::new(),
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut facts = conn.prepare(
                "SELECT id, kind, content, created_at FROM semantic_facts
                 WHERE namespace_id = ?1 AND source_log_id = ?2 AND superseded_by IS NULL ORDER BY id",
            )?;
            for meeting in &mut meetings {
                meeting.facts = facts
                    .query_map(params![ns, meeting.id], read_fact)?
                    .collect::<rusqlite::Result<_>>()?;
            }
            Ok(meetings)
        })
        .await?)
}

/// What is known in the namespace, newest first, without what has been replaced.
pub async fn list_facts(
    db: &Db,
    ns: NamespaceId,
    before: Option<i64>,
    limit: u32,
) -> Result<Vec<Fact>, MemoryError> {
    Ok(db
        .call(move |conn| {
            conn.prepare(
                "SELECT id, kind, content, created_at FROM semantic_facts
                 WHERE namespace_id = ?1 AND superseded_by IS NULL AND (?2 IS NULL OR id < ?2)
                 ORDER BY id DESC LIMIT ?3",
            )?
            .query_map(params![ns, before, limit], read_fact)?
            .collect()
        })
        .await?)
}

fn read_fact(row: &rusqlite::Row<'_>) -> rusqlite::Result<Fact> {
    Ok(Fact {
        id: row.get(0)?,
        kind: row.get(1)?,
        content: row.get(2)?,
        created_at: row.get(3)?,
    })
}

/// What the approval prompt calls the meeting: when it started, in local time.
pub async fn meeting_title(db: &Db, ns: NamespaceId, id: i64) -> Result<String, MemoryError> {
    db.call(move |conn| {
        conn.query_row(
            "SELECT strftime('%Y-%m-%d %H:%M', created_at / 1000, 'unixepoch', 'localtime')
             FROM episodic_logs WHERE id = ?1 AND namespace_id = ?2 AND kind = 'meeting'",
            params![id, ns],
            |row| row.get(0),
        )
        .optional()
    })
    .await?
    .ok_or(MemoryError::UnknownMeeting)
}

/// Deletes the meeting the permit names, with the facts taken from it.
pub async fn delete_meeting(db: &Db, permit: Permit) -> Result<(), MemoryError> {
    let (Action::DeleteMeeting { namespace, id, .. }, _) = permit.into_parts() else {
        return Err(MemoryError::WrongPermit);
    };
    let deleted = db
        .call(move |conn| {
            let tx = conn.transaction()?;
            // Otherwise the facts these replaced, from other logs, would go with them.
            tx.execute(
                "UPDATE semantic_facts SET superseded_by = NULL
                 WHERE namespace_id = ?1 AND superseded_by IN
                   (SELECT id FROM semantic_facts WHERE namespace_id = ?1 AND source_log_id = ?2)",
                [namespace, id],
            )?;
            let deleted = tx.execute(
                "DELETE FROM episodic_logs WHERE namespace_id = ?1 AND id = ?2 AND kind = 'meeting'",
                [namespace, id],
            )?;
            tx.commit()?;
            Ok(deleted)
        })
        .await?;
    if deleted == 1 {
        Ok(())
    } else {
        Err(MemoryError::UnknownMeeting)
    }
}

/// The agent the user lets read this namespace's logs in the background, if any.
pub async fn memory_agent(db: &Db, ns: NamespaceId) -> Result<Option<String>, MemoryError> {
    db.call(move |conn| {
        conn.query_row(
            "SELECT memory_agent FROM namespaces WHERE id = ?1",
            [ns],
            |row| row.get(0),
        )
        .optional()
    })
    .await?
    .ok_or(MemoryError::UnknownNamespace)
}

pub async fn set_memory_agent(
    db: &Db,
    ns: NamespaceId,
    agent_id: Option<&'static str>,
) -> Result<(), MemoryError> {
    let changed = db
        .call(move |conn| {
            conn.execute(
                "UPDATE namespaces SET memory_agent = ?2 WHERE id = ?1",
                params![ns, agent_id],
            )
        })
        .await?;
    if changed == 1 {
        Ok(())
    } else {
        Err(MemoryError::UnknownNamespace)
    }
}
