//! Tier 1 changes to files, each with a saved copy so it can be undone.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::params;

use super::permission_gate::{Action, GateError, PermissionGate, Permit, resolve_path};
use crate::memory::db::{Db, DbError, now_ms};

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("this permission is for a different action")]
    WrongPermit,
    #[error("{0} moved after it was approved, so nothing was changed")]
    Moved(PathBuf),
    #[error("the file is too large to read")]
    TooLarge,
    #[error("there is nothing to undo")]
    NothingToUndo,
    #[error("could not change the file: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Db(#[from] DbError),
}

/// A longer file does not fit in a prompt anyway.
const MAX_READ: u64 = 200_000;

/// A folder with more than this is not copied, and the user has to approve the run.
const MAX_FILES: usize = 50_000;
const MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// A copy of a folder, taken before an agent may change it. Only [`Workspace::snapshot`]
/// makes one, so holding it proves the copy exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    root: PathBuf,
    copy: PathBuf,
}

impl Snapshot {
    /// The copy itself. A dry run works on it instead of the folder.
    pub fn copy(&self) -> &Path {
        &self.copy
    }

    pub(super) fn covers(&self, dir: &Path) -> bool {
        self.root == dir
    }

    #[cfg(test)]
    pub(super) fn for_test(root: PathBuf) -> Self {
        Self {
            root,
            copy: PathBuf::new(),
        }
    }
}

pub struct Workspace {
    db: Db,
    backups: PathBuf,
}

impl Workspace {
    pub fn new(db: Db, data_dir: &Path) -> Self {
        Self {
            db,
            backups: data_dir.join("backups"),
        }
    }

    pub async fn read_file(&self, permit: Permit) -> Result<Vec<u8>, WorkspaceError> {
        let (Action::Read { path }, _) = permit.into_parts() else {
            return Err(WorkspaceError::WrongPermit);
        };
        blocking(move || {
            check_unmoved(&path)?;
            if std::fs::metadata(&path)?.len() > MAX_READ {
                return Err(WorkspaceError::TooLarge);
            }
            Ok(std::fs::read(path)?)
        })
        .await
    }

    /// Saves the current contents, then replaces the file in one step.
    pub async fn write_file(
        &self,
        permit: Permit,
        contents: Vec<u8>,
    ) -> Result<(), WorkspaceError> {
        let (Action::Write { path }, audit_id) = permit.into_parts() else {
            return Err(WorkspaceError::WrongPermit);
        };
        let backup_dir = self.backups.join(audit_id.to_string());
        let target = path.clone();
        let backup = blocking(move || {
            check_unmoved(&target)?;
            if !target.exists() {
                return Ok(None);
            }
            std::fs::create_dir_all(&backup_dir)?;
            let backup = backup_dir.join("0");
            std::fs::copy(&target, &backup)?;
            Ok(Some(backup))
        })
        .await?;

        // Recorded before the write, so a crash in between can still be undone.
        let row = (
            path.to_string_lossy().into_owned(),
            backup.map(|b| b.to_string_lossy().into_owned()),
        );
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO rollback_entries (audit_id, path, backup_path) VALUES (?1, ?2, ?3)",
                    params![audit_id, row.0, row.1],
                )
            })
            .await?;
        blocking(move || {
            // The folder may have been deleted along with the file being restored.
            path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
            replace(&path, &contents, audit_id)
        })
        .await
    }

    /// Moves a file into the backups. One that is already gone is left alone.
    async fn set_aside(&self, permit: Permit) -> Result<(), WorkspaceError> {
        let (Action::SetAside { path }, audit_id) = permit.into_parts() else {
            return Err(WorkspaceError::WrongPermit);
        };
        let backup = self.backups.join(audit_id.to_string()).join("0");
        let row = (
            path.to_string_lossy().into_owned(),
            backup.to_string_lossy().into_owned(),
        );
        let (from, to) = (path.clone(), backup);
        let copied = blocking(move || {
            check_unmoved(&from)?;
            if !from.exists() {
                return Ok(false);
            }
            to.parent().map_or(Ok(()), std::fs::create_dir_all)?;
            std::fs::copy(&from, &to)?;
            Ok(true)
        })
        .await?;
        if !copied {
            return Ok(());
        }
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO rollback_entries (audit_id, path, backup_path) VALUES (?1, ?2, ?3)",
                    params![audit_id, row.0, row.1],
                )
            })
            .await?;
        blocking(move || Ok(std::fs::remove_file(path)?)).await
    }

    /// Copies `root`, or returns `None` if it is too large. Links are not followed.
    pub async fn snapshot(&self, root: &Path) -> Result<Option<Snapshot>, WorkspaceError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = format!("run-{}-{}", now_ms(), NEXT.fetch_add(1, Ordering::Relaxed));
        let copy = self.backups.join(id);
        let root = root.to_owned();
        blocking(move || {
            let root = resolve_path(&root)?;
            let files = files_in(&root)?;
            let mut bytes = 0;
            for file in &files {
                bytes += std::fs::metadata(root.join(file))?.len();
            }
            if files.len() > MAX_FILES || bytes > MAX_BYTES {
                return Ok(None);
            }
            std::fs::create_dir_all(&copy)?;
            let copied = files.iter().try_for_each(|file| {
                let to = copy.join(file);
                to.parent().map_or(Ok(()), std::fs::create_dir_all)?;
                std::fs::copy(root.join(file), to).map(drop)
            });
            if let Err(error) = copied {
                let _ = std::fs::remove_dir_all(&copy);
                return Err(error.into());
            }
            Ok(Some(Snapshot { root, copy }))
        })
        .await
    }

    /// Deletes a snapshot whose run never started.
    pub async fn discard(&self, snapshot: Snapshot) -> Result<(), WorkspaceError> {
        blocking(move || Ok(std::fs::remove_dir_all(snapshot.copy)?)).await
    }

    /// Compares the folder with its snapshot and records each difference under
    /// `audit_id`, so [`Self::rollback`] can undo it. Returns the changed files.
    pub async fn record_changes(
        &self,
        snapshot: Snapshot,
        audit_id: i64,
    ) -> Result<Vec<PathBuf>, WorkspaceError> {
        let changes = blocking(move || {
            let Snapshot { root, copy } = snapshot;
            let mut changes = Vec::new();
            let saved = files_in(&copy)?;
            for file in &saved {
                let (now, before) = (root.join(file), copy.join(file));
                if same_contents(&now, &before)? {
                    std::fs::remove_file(before)?;
                } else {
                    changes.push((now, Some(before)));
                }
            }
            let saved: HashSet<_> = saved.into_iter().collect();
            let created = files_in(&root)?.into_iter().filter(|f| !saved.contains(f));
            changes.extend(created.map(|file| (root.join(file), None)));
            if changes.iter().all(|(_, before)| before.is_none()) {
                std::fs::remove_dir_all(&copy)?;
            }
            Ok(changes)
        })
        .await?;

        let rows: Vec<_> = changes
            .iter()
            .map(|(path, before)| {
                (
                    path.to_string_lossy().into_owned(),
                    before.as_ref().map(|b| b.to_string_lossy().into_owned()),
                )
            })
            .collect();
        self.db
            .call(move |conn| {
                let tx = conn.transaction()?;
                for (path, before) in rows {
                    tx.execute(
                        "INSERT INTO rollback_entries (audit_id, path, backup_path) VALUES (?1, ?2, ?3)",
                        params![audit_id, path, before],
                    )?;
                }
                tx.commit()
            })
            .await?;
        Ok(changes.into_iter().map(|(path, _)| path).collect())
    }

    /// Undoes the changes made under one audit entry. The undo passes the gate too, and
    /// can itself be undone: a file that was created is moved to the backups.
    pub async fn rollback(
        &self,
        gate: &PermissionGate,
        actor: &str,
        audit_id: i64,
    ) -> Result<Vec<PathBuf>, WorkspaceError> {
        let entries: Vec<(i64, String, Option<String>)> = self
            .db
            .call(move |conn| {
                conn.prepare(
                    "SELECT id, path, backup_path FROM rollback_entries
                     WHERE audit_id = ?1 AND reverted_at IS NULL ORDER BY id DESC",
                )?
                .query_map([audit_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect()
            })
            .await?;
        if entries.is_empty() {
            return Err(WorkspaceError::NothingToUndo);
        }

        let mut restored = Vec::new();
        for (id, path, backup) in entries {
            let path = PathBuf::from(path);
            if let Some(backup) = backup {
                let saved = PathBuf::from(&backup);
                let contents = blocking(move || Ok(std::fs::read(saved)?)).await?;
                let permit = gate
                    .authorize(actor, Action::Write { path: path.clone() })
                    .await?;
                self.write_file(permit, contents).await?;
                let target = path.clone();
                blocking(move || {
                    let permissions = std::fs::metadata(backup)?.permissions();
                    Ok(std::fs::set_permissions(target, permissions)?)
                })
                .await?;
            } else {
                let permit = gate
                    .authorize(actor, Action::SetAside { path: path.clone() })
                    .await?;
                self.set_aside(permit).await?;
            }
            self.db
                .call(move |conn| {
                    conn.execute(
                        "UPDATE rollback_entries SET reverted_at = ?1 WHERE id = ?2",
                        [now_ms(), id],
                    )
                })
                .await?;
            restored.push(path);
        }
        Ok(restored)
    }
}

/// Every regular file under `root`, relative to it. Links are left out: what they point
/// at is not part of the folder.
fn files_in(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(root.join(&folder))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = folder.join(entry.file_name());
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file() {
                files.push(path);
            }
        }
    }
    Ok(files)
}

fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
    // A link put in the file's place counts as a change, whatever it points at.
    let Ok(now) = std::fs::symlink_metadata(a) else {
        return Ok(false);
    };
    if !now.is_file() || now.len() != std::fs::metadata(b)?.len() {
        return Ok(false);
    }
    let mut a = std::io::BufReader::new(std::fs::File::open(a)?).bytes();
    let mut b = std::io::BufReader::new(std::fs::File::open(b)?).bytes();
    loop {
        match (a.next().transpose()?, b.next().transpose()?) {
            (None, None) => return Ok(true),
            (x, y) if x != y => return Ok(false),
            _ => {}
        }
    }
}

/// A folder may have been swapped for a link since the path was approved.
fn check_unmoved(path: &Path) -> Result<(), WorkspaceError> {
    if resolve_path(path)? == path {
        Ok(())
    } else {
        Err(WorkspaceError::Moved(path.to_owned()))
    }
}

fn replace(path: &Path, contents: &[u8], audit_id: i64) -> Result<(), WorkspaceError> {
    check_unmoved(path)?;
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".omni-{audit_id}.tmp"));
    let temp = path.with_file_name(name);
    let write = || {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        if let Ok(existing) = std::fs::metadata(path) {
            std::fs::set_permissions(&temp, existing.permissions())?;
        }
        std::fs::rename(&temp, path)
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        error.into()
    })
}

async fn blocking<T, F>(f: F) -> Result<T, WorkspaceError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, WorkspaceError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| DbError::TaskFailed)?
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::mpsc;

    use super::super::permission_gate::{Access, AgentMode};
    use super::*;

    struct Fixture {
        gate: PermissionGate,
        workspace: Workspace,
        root: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::create_dir(root.path().join("work")).unwrap();
        let db = Db::in_memory().unwrap();
        let (tx, _) = mpsc::unbounded_channel();
        let gate = PermissionGate::new(db.clone(), &data, Duration::from_secs(5), tx)
            .await
            .unwrap();
        gate.add_dir(&root.path().join("work"), Access::Write)
            .await
            .unwrap();
        Fixture {
            gate,
            workspace: Workspace::new(db, &data),
            root,
        }
    }

    async fn write(f: &Fixture, path: &Path, text: &str) -> i64 {
        let permit = f
            .gate
            .authorize(
                "user",
                Action::Write {
                    path: path.to_owned(),
                },
            )
            .await
            .unwrap();
        f.workspace.write_file(permit, text.into()).await.unwrap();
        f.gate.audit_log(None, 1).await.unwrap()[0].id
    }

    #[tokio::test]
    async fn overwrites_can_be_undone_and_redone() {
        let f = fixture().await;
        let path = f.root.path().join("work/a.txt");
        std::fs::write(&path, "one").unwrap();
        let first = write(&f, &path, "two").await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");

        f.workspace.rollback(&f.gate, "user", first).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
        assert!(matches!(
            f.workspace.rollback(&f.gate, "user", first).await,
            Err(WorkspaceError::NothingToUndo)
        ));

        let undo = f.gate.audit_log(None, 1).await.unwrap()[0].id;
        f.workspace.rollback(&f.gate, "user", undo).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(
            std::fs::read_dir(f.root.path().join("work"))
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn undoing_a_new_file_moves_it_to_the_backups() {
        let f = fixture().await;
        let path = f.root.path().join("work/new.txt");
        let id = write(&f, &path, "hello").await;
        f.workspace.rollback(&f.gate, "user", id).await.unwrap();
        assert!(!path.exists());

        let undo = f.gate.audit_log(None, 1).await.unwrap()[0].id;
        f.workspace.rollback(&f.gate, "user", undo).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
    }

    #[tokio::test]
    async fn everything_an_agent_changed_can_be_undone() {
        let f = fixture().await;
        let work = dunce::canonicalize(f.root.path().join("work")).unwrap();
        std::fs::create_dir(work.join("sub")).unwrap();
        for (name, text) in [("same", "1"), ("edited", "1"), ("sub/deleted", "1")] {
            std::fs::write(work.join(name), text).unwrap();
        }
        let snapshot = f.workspace.snapshot(&work).await.unwrap().unwrap();
        let mode = AgentMode::Write {
            snapshot: Some(snapshot.clone()),
        };
        let run = Action::AgentRun {
            agent: "x",
            cwd: work.clone(),
            mode,
        };
        let id = f.gate.authorize("user", run).await.unwrap().audit_id();

        std::fs::write(work.join("edited"), "2").unwrap();
        std::fs::remove_dir_all(work.join("sub")).unwrap();
        std::fs::write(work.join("created"), "2").unwrap();
        let mut changed = f.workspace.record_changes(snapshot, id).await.unwrap();
        changed.sort();
        assert_eq!(
            changed,
            [
                work.join("created"),
                work.join("edited"),
                work.join("sub").join("deleted")
            ]
        );

        f.workspace.rollback(&f.gate, "system", id).await.unwrap();
        let mut left = files_in(&work).unwrap();
        left.sort();
        assert_eq!(
            left,
            [
                PathBuf::from("edited"),
                "same".into(),
                Path::new("sub").join("deleted")
            ]
        );
        for file in left {
            assert_eq!(std::fs::read_to_string(work.join(file)).unwrap(), "1");
        }
    }

    #[tokio::test]
    async fn a_permit_only_covers_its_own_action() {
        let f = fixture().await;
        let path = f.root.path().join("work/a.txt");
        std::fs::write(&path, "keep").unwrap();
        let permit = f
            .gate
            .authorize("user", Action::Read { path: path.clone() })
            .await
            .unwrap();
        assert!(matches!(
            f.workspace.write_file(permit, b"x".to_vec()).await,
            Err(WorkspaceError::WrongPermit)
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stops_if_the_folder_becomes_a_link_after_approval() {
        let f = fixture().await;
        let work = f.root.path().join("work");
        let outside = f.root.path().join("outside");
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let path = work.join("sub/a.txt");
        let permit = f
            .gate
            .authorize("user", Action::Write { path })
            .await
            .unwrap();
        std::fs::remove_dir(work.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, work.join("sub")).unwrap();
        assert!(matches!(
            f.workspace.write_file(permit, b"x".to_vec()).await,
            Err(WorkspaceError::Moved(_))
        ));
        assert!(!outside.join("a.txt").exists());
    }
}
