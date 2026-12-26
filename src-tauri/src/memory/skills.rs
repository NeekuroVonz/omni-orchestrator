//! Procedural memory: playbooks agents may follow. Each is a folder with a `SKILL.md` and
//! optional scripts, which only list actions, so the permission gate sees every one.
//!
//! draft -> dry_run_passed -> active -> retired. An approval covers one exact version: every
//! use compares the files with the SHA-256 that was approved.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::NamespaceId;
use super::db::{Db, DbError, now_ms};
use crate::security::permission_gate::{Action, Permit};
use crate::security::redactor::redact;

/// Has to fit in a prompt beside the step it helps with.
pub const MAX_MANIFEST: usize = 8_000;
const MAX_SCRIPT: usize = 50_000;
const MAX_SCRIPTS: usize = 10;
const MAX_STEPS: usize = 50;
/// In all files together. Comparing two versions takes memory for lines x lines.
const MAX_LINES: usize = 2_000;

#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("this skill no longer exists")]
    Unknown,
    #[error("{0}")]
    Invalid(String),
    #[error("the skill contains a password or key: remove it first")]
    Secret,
    #[error("run the dry run first: the files changed or have not passed one")]
    NotReady,
    #[error("the files changed after you were asked, so the skill was not activated")]
    Changed,
    #[error("this permission is for a different action")]
    WrongPermit,
    #[error("could not use the skill's files: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Db(#[from] DbError),
}

fn invalid<T>(why: impl Into<String>) -> Result<T, SkillError> {
    Err(SkillError::Invalid(why.into()))
}

/// Exactly what is in a skill's folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillFiles {
    pub manifest: String,
    /// JSON lists of actions, by script name.
    pub scripts: BTreeMap<String, String>,
}

/// One thing a script does, always inside the folder of the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum ScriptStep {
    Read(String),
    Write {
        path: String,
        content: String,
    },
    /// A program and its arguments. No shell is involved.
    Run(Vec<String>),
}

/// The files, understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playbook {
    pub name: String,
    pub description: String,
    pub manifest: String,
    pub scripts: BTreeMap<String, Vec<ScriptStep>>,
}

impl SkillFiles {
    pub fn new(
        name: &str,
        description: &str,
        instructions: &str,
        scripts: BTreeMap<String, String>,
    ) -> Self {
        // One line each, so neither can add a field.
        let line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        Self {
            manifest: format!(
                "---\nname: {}\ndescription: {}\n---\n\n{}\n",
                line(name),
                line(description),
                instructions.trim()
            ),
            scripts,
        }
    }

    fn read(dir: &Path) -> Result<Self, SkillError> {
        let mut scripts = BTreeMap::new();
        let mut manifest = None;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            // `file_type` does not follow links.
            let (kind, name) = (entry.file_type()?, entry.file_name());
            if name == ".DS_Store" {
                continue;
            } else if name == "SKILL.md" && kind.is_file() {
                manifest = Some(read_text(&entry.path(), MAX_MANIFEST * 4)?);
            } else if name == "scripts" && kind.is_dir() {
                for script in std::fs::read_dir(entry.path())? {
                    let script = script?;
                    let file = script.file_name().to_string_lossy().into_owned();
                    if file == ".DS_Store" {
                        continue;
                    }
                    let Some(name) = file
                        .strip_suffix(".json")
                        .filter(|_| script.file_type().is_ok_and(|kind| kind.is_file()))
                    else {
                        return invalid(format!("scripts/{file:?} is not a .json file"));
                    };
                    scripts.insert(name.to_owned(), read_text(&script.path(), MAX_SCRIPT)?);
                }
            } else {
                return invalid(format!("{name:?} does not belong in a skill"));
            }
        }
        match manifest {
            Some(manifest) => Ok(Self { manifest, scripts }),
            None => invalid("SKILL.md is missing"),
        }
    }

    /// Replaces the folder.
    fn write(&self, dir: &Path) -> std::io::Result<()> {
        remove(dir)?;
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join("SKILL.md"), &self.manifest)?;
        if !self.scripts.is_empty() {
            std::fs::create_dir(dir.join("scripts"))?;
        }
        for (name, script) in &self.scripts {
            std::fs::write(dir.join("scripts").join(format!("{name}.json")), script)?;
        }
        Ok(())
    }

    fn sha256(&self) -> String {
        let mut hash = Sha256::new();
        let mut add = |text: &str| {
            // The length keeps one file from running into the next.
            hash.update((text.len() as u64).to_le_bytes());
            hash.update(text);
        };
        add(&self.manifest);
        for (name, script) in &self.scripts {
            add(name);
            add(script);
        }
        hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn parse(&self) -> Result<Playbook, SkillError> {
        if self.manifest.chars().count() > MAX_MANIFEST {
            return invalid(format!("SKILL.md is longer than {MAX_MANIFEST} characters"));
        }
        if self.as_text().lines().count() > MAX_LINES {
            return invalid(format!("a skill can have up to {MAX_LINES} lines"));
        }
        let mut lines = self.manifest.lines();
        let (mut name, mut description) = (None, None);
        if lines.next().map(str::trim_end) != Some("---") {
            return invalid("SKILL.md must start with a line of three dashes");
        }
        loop {
            match lines.next().map(str::trim_end) {
                Some("---") => break,
                Some(line) => match line.split_once(':') {
                    Some(("name", value)) => name = Some(unquoted(value)),
                    Some(("description", value)) => description = Some(unquoted(value)),
                    _ => {}
                },
                None => return invalid("SKILL.md has no closing line of three dashes"),
            }
        }
        let name = name.unwrap_or_default();
        if !is_slug(&name) {
            return invalid(
                "the name in SKILL.md must be up to 50 lowercase letters, digits and dashes",
            );
        }
        let description = description.unwrap_or_default();
        if !(1..=300).contains(&description.chars().count())
            || description.chars().any(char::is_control)
        {
            return invalid("the description in SKILL.md must have 1 to 300 characters");
        }
        if lines.all(|line| line.trim().is_empty()) {
            return invalid("SKILL.md has no instructions");
        }
        if self.scripts.len() > MAX_SCRIPTS {
            return invalid(format!("a skill can have up to {MAX_SCRIPTS} scripts"));
        }
        let scripts = self
            .scripts
            .iter()
            .map(|(name, text)| Ok((name.clone(), parse_script(name, text)?)))
            .collect::<Result<_, SkillError>>()?;
        Ok(Playbook {
            name,
            description,
            manifest: self.manifest.clone(),
            scripts,
        })
    }

    fn has_secret(&self) -> bool {
        std::iter::once(&self.manifest)
            .chain(self.scripts.values())
            .any(|text| !redact(text).findings.is_empty())
    }

    /// All files as one text, for the comparison the user approves.
    fn as_text(&self) -> String {
        let mut text = format!("SKILL.md\n{}", self.manifest);
        for (name, script) in &self.scripts {
            text.push_str(&format!("\nscripts/{name}.json\n{script}"));
        }
        text
    }
}

fn read_text(path: &Path, max: usize) -> Result<String, SkillError> {
    if std::fs::metadata(path)?.len() > max as u64 {
        return invalid(format!("{} is too large", path.display()));
    }
    Ok(std::fs::read_to_string(path)?)
}

fn unquoted(value: &str) -> String {
    value.trim().trim_matches(['"', '\'']).to_owned()
}

fn is_slug(name: &str) -> bool {
    (1..=50).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn parse_script(name: &str, text: &str) -> Result<Vec<ScriptStep>, SkillError> {
    if !is_slug(name) {
        return invalid(format!(
            "the script name {name:?} must be lowercase letters, digits and dashes"
        ));
    }
    let steps: Vec<ScriptStep> = serde_json::from_str(text)
        .or_else(|error| invalid(format!("scripts/{name}.json: {error}")))?;
    if steps.is_empty() || steps.len() > MAX_STEPS {
        return invalid(format!("scripts/{name}.json needs 1 to {MAX_STEPS} steps"));
    }
    for step in &steps {
        let fits = match step {
            ScriptStep::Read(path) | ScriptStep::Write { path, .. } => stays_inside(path),
            ScriptStep::Run(command) => command
                .first()
                .is_some_and(|program| !program.is_empty() && !program.contains(['/', '\\', ':'])),
        };
        if !fits {
            return invalid(format!(
                "scripts/{name}.json: paths must stay inside the folder, and programs are given by name: {}",
                describe(step)
            ));
        }
    }
    Ok(steps)
}

/// The same answer on Windows and macOS, since a skill may be used on both.
fn stays_inside(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

pub fn describe(step: &ScriptStep) -> String {
    match step {
        ScriptStep::Read(path) => format!("Read {path:?}"),
        ScriptStep::Write { path, .. } => format!("Write {path:?}"),
        ScriptStep::Run(command) => {
            let words: Vec<_> = command.iter().map(|word| format!("{word:?}")).collect();
            format!("Run {}", words.join(" "))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillStatus {
    Draft,
    DryRunPassed,
    Active,
    Retired,
}

impl SkillStatus {
    fn from_db(text: &str) -> Self {
        match text {
            "dry_run_passed" => Self::DryRunPassed,
            "active" => Self::Active,
            "retired" => Self::Retired,
            _ => Self::Draft,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub version: i64,
    pub status: SkillStatus,
    pub path: PathBuf,
    /// `SKILL.md`, or nothing if it cannot be read.
    pub manifest: String,
    pub scripts: BTreeMap<String, String>,
    /// Why the files cannot be used as they are.
    pub problem: Option<String>,
}

struct Row {
    id: i64,
    name: String,
    description: String,
    version: i64,
    status: SkillStatus,
    path: PathBuf,
    sha256: String,
}

/// Skills of one data folder.
#[derive(Clone)]
pub struct SkillStore {
    db: Db,
    root: PathBuf,
}

impl SkillStore {
    pub fn new(db: Db, data_dir: &Path) -> Self {
        Self {
            db,
            root: data_dir.join("skills"),
        }
    }

    /// The folder of one version. Names alone could be ones Windows reserves, such as `con`.
    fn dir(&self, stage: &str, ns: NamespaceId, name: &str, version: i64) -> PathBuf {
        let folder = format!("{}-{name}-v{version}", ns.0);
        self.root.join(stage).join(folder)
    }

    /// Newest version first within each name. Also notices files changed outside the app.
    pub async fn list(&self, ns: NamespaceId) -> Result<Vec<Skill>, SkillError> {
        let mut skills = Vec::new();
        for mut row in self.rows(ns).await? {
            let files = self.current_files(ns, &mut row).await?;
            let problem = match &files {
                Ok(files) => files.parse().err().map(|error| error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            let (manifest, scripts) = files.map_or_else(
                |_| Default::default(),
                |files| (files.manifest, files.scripts),
            );
            skills.push(Skill {
                id: row.id,
                name: row.name,
                description: row.description,
                version: row.version,
                status: row.status,
                path: row.path,
                manifest,
                scripts,
                problem,
            });
        }
        Ok(skills)
    }

    /// The skills agents may use now, straight from files that match their approval.
    pub async fn active(&self, ns: NamespaceId) -> Result<Vec<Playbook>, SkillError> {
        let mut active = Vec::new();
        for mut row in self.rows(ns).await? {
            if row.status != SkillStatus::Active {
                continue;
            }
            let files = self.current_files(ns, &mut row).await?;
            if row.status == SkillStatus::Active
                && let Ok(files) = files
            {
                active.push(files.parse()?);
            }
        }
        Ok(active)
    }

    /// Stores a new version of the skill the files name.
    pub async fn add_draft(&self, ns: NamespaceId, files: SkillFiles) -> Result<i64, SkillError> {
        let playbook = files.parse()?;
        if files.has_secret() {
            return Err(SkillError::Secret);
        }
        let (name, sha256) = (playbook.name.clone(), files.sha256());
        let store = self.clone();
        self.db
            .call(move |conn| {
                let tx = conn.transaction()?;
                let version: i64 = tx.query_row(
                    "SELECT coalesce(max(version), 0) + 1 FROM skills
                     WHERE namespace_id = ?1 AND name = ?2",
                    params![ns, name],
                    |row| row.get(0),
                )?;
                let dir = store.dir("drafts", ns, &name, version);
                tx.execute(
                    "INSERT INTO skills (namespace_id, name, description, version, status, path,
                                         sha256, created_at)
                     VALUES (?1, ?2, ?3, ?4, 'draft', ?5, ?6, ?7)",
                    params![
                        ns,
                        name,
                        playbook.description,
                        version,
                        dir.to_string_lossy(),
                        sha256,
                        now_ms()
                    ],
                )?;
                let id = tx.last_insert_rowid();
                if let Err(error) = files.write(&dir) {
                    return Ok(Err(error));
                }
                tx.commit()?;
                Ok(Ok(id))
            })
            .await?
            .map_err(SkillError::from)
    }

    /// Replaces `SKILL.md`. A version that was ever active is kept, and a new draft starts
    /// from it. Returns the ID of the draft.
    pub async fn save(
        &self,
        ns: NamespaceId,
        id: i64,
        manifest: String,
    ) -> Result<i64, SkillError> {
        let mut row = self.row(ns, id).await?;
        let mut files = self.current_files(ns, &mut row).await??;
        files.manifest = manifest;
        let playbook = files.parse()?;
        if files.has_secret() {
            return Err(SkillError::Secret);
        }
        let is_draft = matches!(row.status, SkillStatus::Draft | SkillStatus::DryRunPassed);
        if !is_draft || playbook.name != row.name {
            return self.add_draft(ns, files).await;
        }
        let (sha256, dir) = (files.sha256(), row.path);
        blocking(move || Ok(files.write(&dir)?)).await?;
        self.db
            .call(move |conn| {
                conn.execute(
                    "UPDATE skills SET status = 'draft', sha256 = ?2, description = ?3 WHERE id = ?1",
                    params![id, sha256, playbook.description],
                )
            })
            .await?;
        Ok(id)
    }

    /// What a dry run should check, and the hash its result will belong to.
    pub async fn load(&self, ns: NamespaceId, id: i64) -> Result<(Playbook, String), SkillError> {
        let mut row = self.row(ns, id).await?;
        let files = self.current_files(ns, &mut row).await??;
        Ok((files.parse()?, files.sha256()))
    }

    pub async fn mark_passed(
        &self,
        ns: NamespaceId,
        id: i64,
        sha256: String,
    ) -> Result<(), SkillError> {
        self.db
            .call(move |conn| {
                conn.execute(
                    "UPDATE skills SET status = 'dry_run_passed'
                     WHERE id = ?1 AND namespace_id = ?2 AND sha256 = ?3 AND status = 'draft'",
                    params![id, ns, sha256],
                )
            })
            .await?;
        Ok(())
    }

    /// What to ask the user before this version is used.
    pub async fn activation(&self, ns: NamespaceId, id: i64) -> Result<Action, SkillError> {
        let mut row = self.row(ns, id).await?;
        let files = self.current_files(ns, &mut row).await??;
        if row.status != SkillStatus::DryRunPassed {
            return Err(SkillError::NotReady);
        }
        if files.has_secret() {
            return Err(SkillError::Secret);
        }
        let mut before = String::new();
        for mut other in self.rows(ns).await? {
            if other.name == row.name && other.status == SkillStatus::Active {
                let text = self.current_files(ns, &mut other).await?;
                // Unless it was edited on disk, and so is not active after all.
                if other.status == SkillStatus::Active {
                    before = text?.as_text();
                }
            }
        }
        Ok(Action::ActivateSkill {
            namespace: ns.0,
            id,
            name: row.name,
            version: row.version,
            sha256: files.sha256(),
            diff: redact(&diff(&before, &files.as_text())).text,
        })
    }

    /// Makes the approved version the one agents use, instead of any other.
    pub async fn activate(&self, permit: Permit) -> Result<(), SkillError> {
        let (
            Action::ActivateSkill {
                namespace,
                id,
                sha256,
                ..
            },
            _,
        ) = permit.into_parts()
        else {
            return Err(SkillError::WrongPermit);
        };
        let ns = NamespaceId(namespace);
        let mut row = self.row(ns, id).await?;
        let files = self.current_files(ns, &mut row).await??;
        if files.sha256() != sha256 || row.status != SkillStatus::DryRunPassed {
            return Err(SkillError::Changed);
        }
        let dir = self.dir("active", ns, &row.name, row.version);
        let path = dir.to_string_lossy().into_owned();
        // Written from memory, so what becomes active is what was just compared.
        blocking(move || Ok(files.write(&dir)?)).await?;
        for other in self.rows(ns).await? {
            if other.name == row.name && other.status == SkillStatus::Active {
                self.retire(ns, other.id).await?;
            }
        }
        self.db
            .call(move |conn| {
                conn.execute(
                    "UPDATE skills SET status = 'active', path = ?2 WHERE id = ?1",
                    params![id, path],
                )
            })
            .await?;
        Ok(())
    }

    /// Stops agents from using it. Its files stay among the drafts.
    pub async fn retire(&self, ns: NamespaceId, id: i64) -> Result<Retired, SkillError> {
        let row = self.row(ns, id).await?;
        let draft = self.dir("drafts", ns, &row.name, row.version);
        let path = draft.to_string_lossy().into_owned();
        self.db
            .call(move |conn| {
                conn.execute(
                    "UPDATE skills SET status = 'retired', path = ?2 WHERE id = ?1",
                    params![id, path],
                )
            })
            .await?;
        if row.status == SkillStatus::Active {
            blocking(move || Ok(remove(&row.path)?)).await?;
        }
        Ok(Retired {
            name: row.name,
            version: row.version,
        })
    }

    /// Deletes the files of a namespace that was just deleted.
    pub async fn forget(&self, ns: NamespaceId) -> Result<(), SkillError> {
        let root = self.root.clone();
        blocking(move || {
            let prefix = format!("{}-", ns.0);
            for stage in ["drafts", "active"] {
                let Ok(entries) = std::fs::read_dir(root.join(stage)) else {
                    continue;
                };
                for entry in entries {
                    let entry = entry?;
                    if entry.file_name().to_string_lossy().starts_with(&prefix) {
                        remove(&entry.path())?;
                    }
                }
            }
            Ok(())
        })
        .await
    }

    async fn rows(&self, ns: NamespaceId) -> Result<Vec<Row>, SkillError> {
        Ok(self
            .db
            .call(move |conn| {
                conn.prepare(&format!(
                    "{SELECT} WHERE namespace_id = ?1 ORDER BY name, version DESC"
                ))?
                .query_map([ns], read_row)?
                .collect()
            })
            .await?)
    }

    async fn row(&self, ns: NamespaceId, id: i64) -> Result<Row, SkillError> {
        self.db
            .call(move |conn| {
                conn.query_row(
                    &format!("{SELECT} WHERE namespace_id = ?1 AND id = ?2"),
                    params![ns, id],
                    read_row,
                )
                .optional()
            })
            .await?
            .ok_or(SkillError::Unknown)
    }

    /// Reads the files as they are now. If they differ from what was recorded, the skill is
    /// a draft again. The outer error means the app could not check, the inner one that the
    /// files cannot be read.
    async fn current_files(
        &self,
        ns: NamespaceId,
        row: &mut Row,
    ) -> Result<Result<SkillFiles, SkillError>, SkillError> {
        let dir = row.path.clone();
        let files = blocking(move || SkillFiles::read(&dir)).await;
        let sha256 = files.as_ref().map(SkillFiles::sha256).unwrap_or_default();
        if sha256 == row.sha256 || row.status == SkillStatus::Retired {
            return Ok(files);
        }
        if row.status == SkillStatus::Active {
            // Keep the edit, but where drafts live.
            let draft = self.dir("drafts", ns, &row.name, row.version);
            let (from, to) = (row.path.clone(), draft.clone());
            blocking(move || {
                remove(&to)?;
                match std::fs::rename(from, to) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
                    _ => Ok(()),
                }
            })
            .await?;
            row.path = draft;
        }
        row.status = SkillStatus::Draft;
        row.sha256 = sha256;
        if let Ok(playbook) = files
            .as_ref()
            .map_err(|_| ())
            .and_then(|f| f.parse().map_err(|_| ()))
        {
            row.description = playbook.description;
        }
        let (id, sha256) = (row.id, row.sha256.clone());
        let (path, description) = (
            row.path.to_string_lossy().into_owned(),
            row.description.clone(),
        );
        self.db
            .call(move |conn| {
                conn.execute(
                    "UPDATE skills SET status = 'draft', sha256 = ?2, path = ?3, description = ?4
                     WHERE id = ?1",
                    params![id, sha256, path, description],
                )
            })
            .await?;
        Ok(files)
    }
}

/// Which version was retired.
pub struct Retired {
    pub name: String,
    pub version: i64,
}

const SELECT: &str = "SELECT id, name, description, version, status, path, sha256 FROM skills";

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        version: row.get(3)?,
        status: SkillStatus::from_db(&row.get::<_, String>(4)?),
        path: PathBuf::from(row.get::<_, String>(5)?),
        sha256: row.get(6)?,
    })
}

fn remove(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, SkillError> + Send + 'static,
) -> Result<T, SkillError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| DbError::TaskFailed)?
}

/// Every line of both texts: `+` added, `-` removed, unmarked when unchanged.
fn diff(before: &str, after: &str) -> String {
    let (old, new): (Vec<_>, Vec<_>) = (before.lines().collect(), after.lines().collect());
    // common[i][j]: how many lines old[i..] and new[j..] share, in order.
    let mut common = vec![vec![0u32; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i][j] = if old[i] == new[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            out.push(format!("  {}", old[i]));
            (i, j) = (i + 1, j + 1);
        } else if i < old.len() && (j == new.len() || common[i + 1][j] >= common[i][j + 1]) {
            out.push(format!("- {}", old[i]));
            i += 1;
        } else {
            out.push(format!("+ {}", new[j]));
            j += 1;
        }
    }
    out.join("\n")
}
