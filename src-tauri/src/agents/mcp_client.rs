//! Keeps the list of tool servers (MCP) the user approved, starts them and calls their tools.
//!
//! What a server says about its tools is data: it is shown to an agent, and never decides
//! whether a call needs approval.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, ContentBlock, JsonObject};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::child_process::TokioChildProcess;
use rusqlite::{ErrorCode, params};
use serde::Serialize;
use tokio::process::Command;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::detector::{DetectEnv, find_binary};
use super::pty_adapter::{AgentError, launcher};
use crate::memory::db::{Db, DbError, now_ms};
use crate::security::permission_gate::{Action, GateError, PermissionGate, Permit, ServerCommand};
use crate::security::redactor::{Redacted, redact};

/// Long, because the first start of a server may download it.
const START_TIMEOUT: Duration = Duration::from_secs(120);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Longer replies are cut before they are searched for secrets.
const MAX_REPLY: usize = 200_000;
const MAX_NAME: usize = 40;
const MAX_ARGS: usize = 50;

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("give the server a name of up to {MAX_NAME} letters, digits, spaces, - and _")]
    InvalidName,
    #[error("there is already a server with this name")]
    NameTaken,
    #[error("enter the command that starts the server, without line breaks")]
    InvalidCommand,
    #[error("an environment variable name can have only letters, digits and _")]
    InvalidVariable,
    #[error(
        "the command contains a password or key, which this app does not store: put it in an environment variable and enter the variable's name"
    )]
    SecretInCommand,
    #[error("could not find the program {0:?}")]
    NotFound(String),
    #[error("the environment variable {0} is not set")]
    MissingVariable(String),
    #[error("could not start the server: {0}")]
    Start(String),
    #[error("the server did not answer in time")]
    TimedOut,
    #[error("the tool call failed: {0}")]
    Call(String),
    #[error("stopped")]
    Cancelled,
    #[error("this permission is for a different action")]
    WrongPermit,
    #[error(transparent)]
    Launcher(#[from] AgentError),
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Db(#[from] DbError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServer {
    pub id: i64,
    #[serde(flatten)]
    pub start: ServerCommand,
    /// What it offered when it was added.
    pub tools: Vec<String>,
}

pub async fn list(db: &Db) -> Result<Vec<McpServer>, McpError> {
    let json = |row: &rusqlite::Row<'_>, column| {
        let text: String = row.get(column)?;
        Ok::<Vec<String>, rusqlite::Error>(serde_json::from_str(&text).unwrap_or_default())
    };
    Ok(db
        .call(move |conn| {
            conn.prepare(
                "SELECT id, name, command, args, env, tools FROM mcp_servers
                 ORDER BY name COLLATE NOCASE",
            )?
            .query_map([], |row| {
                Ok(McpServer {
                    id: row.get(0)?,
                    start: ServerCommand {
                        name: row.get(1)?,
                        command: row.get(2)?,
                        args: json(row, 3)?,
                        env: json(row, 4)?,
                    },
                    tools: json(row, 5)?,
                })
            })?
            .collect()
        })
        .await?)
}

/// Asks the user, starts the server once to see that it works, and stores it.
pub async fn add(
    db: &Db,
    gate: &PermissionGate,
    env: &DetectEnv,
    work_dir: &Path,
    mut start: ServerCommand,
) -> Result<McpServer, McpError> {
    start.name = start.name.trim().to_owned();
    start.command = start.command.trim().to_owned();
    check(&start)?;
    if list(db).await?.iter().any(|s| s.start.name == start.name) {
        return Err(McpError::NameTaken);
    }
    // Before asking, so the user does not approve something that cannot start.
    program(&start, env)?;
    variables(&start, env)?;
    let permit = gate
        .authorize("user", Action::AddServer(start.clone()))
        .await?;
    let session = Session::start(permit, env, work_dir, &CancellationToken::new()).await?;
    let tools: Vec<String> = session.tools.iter().map(|tool| tool.name.clone()).collect();
    session.close().await;

    let (row, names) = (start.clone(), serde_json::json!(tools).to_string());
    let id = db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO mcp_servers (name, command, args, env, tools, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    row.name,
                    row.command,
                    serde_json::json!(row.args).to_string(),
                    serde_json::json!(row.env).to_string(),
                    names,
                    now_ms()
                ],
            )?;
            Ok(conn.last_insert_rowid())
        })
        .await
        .map_err(|error| match error {
            DbError::Sqlite(e) if e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                McpError::NameTaken
            }
            other => other.into(),
        })?;
    Ok(McpServer { id, start, tools })
}

pub async fn remove(db: &Db, gate: &PermissionGate, id: i64) -> Result<(), McpError> {
    if let Some(server) = list(db).await?.into_iter().find(|server| server.id == id) {
        gate.record_removal(&format!("Remove the tool server {:?}", server.start.name))
            .await?;
        db.call(move |conn| conn.execute("DELETE FROM mcp_servers WHERE id = ?1", [id]))
            .await?;
    }
    Ok(())
}

fn check(start: &ServerCommand) -> Result<(), McpError> {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_');
    if start.name.is_empty() || start.name.len() > MAX_NAME || !start.name.chars().all(plain) {
        return Err(McpError::InvalidName);
    }
    let texts = || std::iter::once(&start.command).chain(&start.args);
    let bad = |text: &String| text.len() > 1_000 || text.chars().any(char::is_control);
    if start.command.is_empty() || start.args.len() > MAX_ARGS || texts().any(bad) {
        return Err(McpError::InvalidCommand);
    }
    let is_name = |name: &String| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if start.env.len() > MAX_ARGS || !start.env.iter().all(is_name) {
        return Err(McpError::InvalidVariable);
    }
    // A long path can look like a random key, but one that exists on this computer is not.
    let is_path = |text: &String| Path::new(text).is_absolute() && Path::new(text).exists();
    let words: Vec<_> = texts().filter(|text| !is_path(text)).cloned().collect();
    // Together as well, because `--token abc` is only a secret when read as a whole.
    let line = words.join(" ");
    if words
        .iter()
        .chain([&line])
        .any(|text| !redact(text).findings.is_empty())
    {
        return Err(McpError::SecretInCommand);
    }
    Ok(())
}

fn program(start: &ServerCommand, env: &DetectEnv) -> Result<(PathBuf, Vec<OsString>), McpError> {
    let given = Path::new(&start.command);
    let found = if given.is_absolute() {
        given.is_file().then(|| given.to_owned())
    } else if given.components().count() == 1 {
        find_binary(env, &start.command)
    } else {
        // Relative to what, no one could tell.
        None
    };
    let binary = found.ok_or_else(|| McpError::NotFound(start.command.clone()))?;
    Ok(launcher(&binary, env)?)
}

/// What any program needs to run. Everything else, such as keys, must be asked for by name.
const BASIC_VARIABLES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    // Windows
    "APPDATA",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];

fn variables(
    start: &ServerCommand,
    env: &DetectEnv,
) -> Result<Vec<(OsString, OsString)>, McpError> {
    let named = |wanted: &str| {
        env.vars
            .iter()
            .filter(move |(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<Vec<_>>()
    };
    let mut found: Vec<_> = BASIC_VARIABLES.iter().copied().flat_map(named).collect();
    for name in &start.env {
        let before = found.len();
        found.extend(named(name));
        if found.len() == before {
            return Err(McpError::MissingVariable(name.clone()));
        }
    }
    Ok(found)
}

#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// JSON Schema of its arguments.
    pub schema: serde_json::Value,
}

pub struct ToolReply {
    pub text: Redacted,
    pub is_error: bool,
}

/// A running server. Dropping it stops the server and everything it started.
pub struct Session {
    name: String,
    client: RunningService<RoleClient, ()>,
    pub tools: Vec<Tool>,
    _dir: WorkDir,
}

/// Where the server runs. What it leaves there may hold anything, so it is deleted.
struct WorkDir(PathBuf);

impl Drop for WorkDir {
    fn drop(&mut self) {
        // What is still in use is deleted when the app starts again.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Session {
    pub async fn start(
        permit: Permit,
        env: &DetectEnv,
        work_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<Self, McpError> {
        let (Action::AddServer(start) | Action::StartServer(start), _) = permit.into_parts() else {
            return Err(McpError::WrongPermit);
        };
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = format!("{:x}-{:x}", now_ms(), NEXT.fetch_add(1, Ordering::Relaxed));
        let dir = WorkDir(work_dir.join(id));
        let failed = |error: &dyn std::fmt::Display| McpError::Start(error.to_string());
        tokio::fs::create_dir_all(&dir.0)
            .await
            .map_err(|e| failed(&e))?;

        let (program, first_args) = program(&start, env)?;
        let mut command = Command::new(program);
        command
            .args(first_args)
            .args(&start.args)
            .env_clear()
            .envs(variables(&start, env)?)
            .current_dir(&dir.0);
        #[allow(unused_mut)]
        let mut command =
            rmcp::transport::child_process::process_wrap::tokio::CommandWrap::from(command);
        #[cfg(windows)]
        command.wrap(
            rmcp::transport::child_process::process_wrap::tokio::CreationFlags(
                0x0800_0000, // CREATE_NO_WINDOW: no console flashes on screen
            ),
        );
        let (process, _) = TokioChildProcess::builder(command)
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| failed(&e))?;

        let connect = async {
            let client = ().serve(process).await.map_err(|e| failed(&e))?;
            let tools = client.list_all_tools().await.map_err(|e| failed(&e))?;
            Ok((client, tools))
        };
        let (client, tools) = limited(START_TIMEOUT, cancel, connect).await?;
        let tools = tools
            .into_iter()
            .map(|tool| Tool {
                name: tool.name.into_owned(),
                description: tool.description.unwrap_or_default().into_owned(),
                schema: serde_json::Value::Object((*tool.input_schema).clone()),
            })
            .collect();
        Ok(Self {
            name: start.name,
            client,
            tools,
            _dir: dir,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Makes the one call the permit covers.
    pub async fn call(
        &self,
        permit: Permit,
        cancel: &CancellationToken,
    ) -> Result<ToolReply, McpError> {
        let (
            Action::CallTool {
                server,
                tool,
                arguments,
            },
            _,
        ) = permit.into_parts()
        else {
            return Err(McpError::WrongPermit);
        };
        if server != self.name {
            return Err(McpError::WrongPermit);
        }
        let failed = |error: &dyn std::fmt::Display| McpError::Call(error.to_string());
        let arguments: JsonObject =
            serde_json::from_str(arguments.as_str()).map_err(|e| failed(&e))?;
        let request = CallToolRequestParams::new(tool).with_arguments(arguments);
        let call = async { self.client.call_tool(request).await.map_err(|e| failed(&e)) };
        let result = limited(CALL_TIMEOUT, cancel, call).await?;

        let parts: Vec<_> = result
            .content
            .iter()
            .map(|part| match part {
                ContentBlock::Text(text) => text.text.as_str(),
                _ => "[something other than text, left out]",
            })
            .collect();
        let mut text = parts.join("\n");
        if text.is_empty()
            && let Some(value) = &result.structured_content
        {
            text = value.to_string();
        }
        if let Some((end, _)) = text.char_indices().nth(MAX_REPLY) {
            text.truncate(end);
        }
        Ok(ToolReply {
            text: redact(&text).text,
            is_error: result.is_error.unwrap_or(false),
        })
    }

    pub async fn close(mut self) {
        let _ = self.client.close_with_timeout(CLOSE_TIMEOUT).await;
    }
}

async fn limited<T>(
    limit: Duration,
    cancel: &CancellationToken,
    work: impl Future<Output = Result<T, McpError>>,
) -> Result<T, McpError> {
    tokio::select! {
        done = timeout(limit, work) => done.map_err(|_| McpError::TimedOut)?,
        () = cancel.cancelled() => Err(McpError::Cancelled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(command: &str, args: &[&str], env: &[&str]) -> ServerCommand {
        ServerCommand {
            name: "Test".into(),
            command: command.into(),
            args: args.iter().map(|&arg| arg.into()).collect(),
            env: env.iter().map(|&name| name.into()).collect(),
        }
    }

    #[test]
    fn refuses_unclear_names_and_commands_with_secrets() {
        assert!(
            check(&server(
                "npx",
                &["-y", "@playwright/mcp@0.0.88", "--isolated"],
                &[]
            ))
            .is_ok()
        );
        assert!(check(&server("npx", &[], &["GITHUB_TOKEN"])).is_ok());

        let mut unnamed = server("npx", &[], &[]);
        unnamed.name = "a\u{202e}b".into();
        assert!(matches!(check(&unnamed), Err(McpError::InvalidName)));
        for bad in [server("", &[], &[]), server("npx", &["a\nb"], &[])] {
            assert!(matches!(check(&bad), Err(McpError::InvalidCommand)));
        }
        assert!(matches!(
            check(&server("npx", &[], &["A=b"])),
            Err(McpError::InvalidVariable)
        ));
        let key = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        for args in [vec![key.as_str()], vec!["--password=hunter2hunter2"]] {
            assert!(matches!(
                check(&server("npx", &args, &[])),
                Err(McpError::SecretInCommand)
            ));
        }
    }

    #[test]
    fn a_server_gets_only_basic_variables_and_the_ones_the_user_named() {
        let env = DetectEnv {
            home: PathBuf::new(),
            search_dirs: Vec::new(),
            vars: [
                ("PATH", "/bin"),
                ("OPENAI_API_KEY", "x"),
                ("DOCS_TOKEN", "y"),
            ]
            .map(|(name, value)| (name.into(), value.into()))
            .into(),
        };
        let names = |start: &ServerCommand| {
            let found = variables(start, &env).unwrap();
            let mut names: Vec<_> = found.into_iter().map(|(name, _)| name).collect();
            names.sort();
            names
        };
        assert_eq!(names(&server("x", &[], &[])), ["PATH"]);
        assert_eq!(
            names(&server("x", &[], &["DOCS_TOKEN"])),
            ["DOCS_TOKEN", "PATH"]
        );
        assert!(matches!(
            variables(&server("x", &[], &["OTHER"]), &env),
            Err(McpError::MissingVariable(name)) if name == "OTHER"
        ));
        assert!(matches!(
            program(&server("bin/tool", &[], &[]), &env),
            Err(McpError::NotFound(_))
        ));
    }
}
