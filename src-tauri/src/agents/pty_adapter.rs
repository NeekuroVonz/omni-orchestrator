//! Runs an agent CLI in a pseudo-terminal and streams its redacted reply.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use regex::Regex;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::AgentSpec;
use super::detector::{AgentInfo, DetectEnv};
use crate::security::permission_gate::{Action, AgentMode, Permit};
use crate::security::redactor::{LineRedactor, Redacted};

/// Very wide, because Windows wraps output at the terminal's width.
const COLUMNS: u16 = 32_000;
const RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const POLL: Duration = Duration::from_millis(100);
/// Windows allows 32,767 characters for the whole command line.
pub const MAX_PROMPT: usize = 30_000;
/// A line with no end is released at this size, so output cannot fill the memory.
const MAX_LINE: usize = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("this agent is not installed")]
    NotInstalled,
    #[error("this permission is for a different action")]
    WrongPermit,
    #[error("this agent cannot change files")]
    CannotEdit,
    #[error("the prompt is too long: the limit is {MAX_PROMPT} characters")]
    PromptTooLong,
    #[error("{0} is a script this app cannot start safely")]
    UnsafeLauncher(PathBuf),
    #[error("the folder {0} no longer exists")]
    MissingFolder(PathBuf),
    #[error("could not start the agent: {0}")]
    Start(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    Finished,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// One line of the reply, without its line break.
    Output {
        text: Redacted,
    },
    Exited {
        code: u32,
        reason: ExitReason,
    },
}

/// Starts one run in the folder and mode the permit covers. Blocks briefly.
///
/// Cancelling or dropping the receiver stops the agent.
pub fn spawn(
    spec: &'static AgentSpec,
    agent: &AgentInfo,
    env: &DetectEnv,
    prompt: &Redacted,
    permit: Permit,
    cancel: CancellationToken,
) -> Result<mpsc::Receiver<AgentEvent>, AgentError> {
    let (
        Action::AgentRun {
            agent: permitted,
            cwd,
            mode,
        },
        _,
    ) = permit.into_parts()
    else {
        return Err(AgentError::WrongPermit);
    };
    if permitted != spec.name || agent.id != spec.id {
        return Err(AgentError::WrongPermit);
    }
    // UTF-16 units, which is how Windows counts.
    if prompt.as_str().encode_utf16().count() > MAX_PROMPT {
        return Err(AgentError::PromptTooLong);
    }
    if !cwd.is_dir() {
        return Err(AgentError::MissingFolder(cwd));
    }
    let args = match (&mode, spec.edit_args) {
        (AgentMode::ReadOnly, _) => {
            (spec.read_only_args)(prompt.as_str(), agent.model.as_deref().unwrap_or_default())
        }
        (AgentMode::Write { .. }, Some(edit_args)) => edit_args(prompt.as_str()),
        (AgentMode::Write { .. }, None) => return Err(AgentError::CannotEdit),
    };
    let binary = agent.binary.as_deref().ok_or(AgentError::NotInstalled)?;
    let (program, first_args) = launcher(binary, env)?;

    let mut command = CommandBuilder::new(program);
    command.args(first_args);
    command.args(args);
    command.cwd(cwd);
    for (name, value) in &env.vars {
        command.env(name, value);
    }
    command.env("NO_COLOR", "1");
    // Some agents print warnings into the reply when the terminal looks too basic.
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");

    let start_error = |error: &dyn std::fmt::Display| AgentError::Start(error.to_string());
    let size = PtySize {
        rows: 50,
        cols: COLUMNS,
        ..Default::default()
    };
    let pty = native_pty_system()
        .openpty(size)
        .map_err(|e| start_error(&e))?;
    let reader = pty.master.try_clone_reader().map_err(|e| start_error(&e))?;
    let mut input = pty.master.take_writer().map_err(|e| start_error(&e))?;
    if cfg!(windows) {
        // The Windows console asks for the cursor position and shows nothing until told.
        input.write_all(b"\x1b[1;1R").map_err(|e| start_error(&e))?;
    }
    let mut child = pty
        .slave
        .spawn_command(command)
        .map_err(|e| start_error(&e))?;
    drop(pty.slave);

    let (events, receiver) = mpsc::channel(256);
    let (finished, output_done) = std::sync::mpsc::channel();

    std::thread::spawn({
        let events = events.clone();
        let cancel = cancel.clone();
        let reply_text = spec.reply_text;
        move || {
            read_output(reader, reply_text, |text| {
                if events.blocking_send(AgentEvent::Output { text }).is_err() {
                    cancel.cancel();
                }
            });
            let _ = finished.send(());
        }
    });

    std::thread::spawn({
        let cancel = cancel.clone();
        move || {
            let started = Instant::now();
            let mut reason = ExitReason::Finished;
            let code = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status.exit_code(),
                    Ok(None) => {}
                    Err(_) => break 1,
                }
                if reason == ExitReason::Finished {
                    if cancel.is_cancelled() || events.is_closed() {
                        reason = ExitReason::Cancelled;
                    } else if started.elapsed() > RUN_TIMEOUT {
                        reason = ExitReason::TimedOut;
                    }
                }
                if reason != ExitReason::Finished {
                    let _ = child.kill();
                }
                std::thread::sleep(POLL);
            };
            // Closing the terminal ends the output on Windows, and tells any process the
            // agent left behind to stop. One that ignores it must not hold up the result.
            drop(input);
            drop(pty.master);
            let _ = output_done.recv_timeout(Duration::from_secs(2));
            let _ = events.blocking_send(AgentEvent::Exited { code, reason });
        }
    });

    Ok(receiver)
}

/// How to start `binary`: the program, and arguments that go before the agent's own.
///
/// `cmd.exe` runs `.cmd` files and would execute parts of a prompt that look like shell
/// syntax. npm's `.cmd` files only start Node with a script, so start that directly.
pub(crate) fn launcher(
    binary: &Path,
    env: &DetectEnv,
) -> Result<(PathBuf, Vec<OsString>), AgentError> {
    let is_script = binary.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
    });
    if !is_script {
        return Ok((binary.to_owned(), Vec::new()));
    }
    let unsafe_launcher = || AgentError::UnsafeLauncher(binary.to_owned());
    #[allow(clippy::expect_used)] // constant pattern, covered by tests
    static NPM_SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#""(?:NPX_CLI_JS=)?%~?dp0%?\\([^"%]+\.[cm]?js)""#)
            .expect("npm script pattern is valid")
    });
    let shim = std::fs::read_to_string(binary).map_err(|_| unsafe_launcher())?;
    let relative = NPM_SCRIPT.captures(&shim).ok_or_else(unsafe_launcher)?[1].replace('\\', "/");
    let dir = binary.parent().ok_or_else(unsafe_launcher)?;
    let node = std::iter::once(dir)
        .chain(env.search_dirs.iter().map(PathBuf::as_path))
        .map(|dir| dir.join("node.exe"))
        .find(|node| node.is_file())
        .ok_or_else(unsafe_launcher)?;
    Ok((node, vec![dir.join(relative).into_os_string()]))
}

type ReplyText = fn(&serde_json::Value) -> Option<String>;

fn read_output(
    mut reader: impl Read,
    reply_text: Option<ReplyText>,
    mut emit: impl FnMut(Redacted),
) {
    let mut redactor = LineRedactor::default();
    let mut line = Vec::new();
    let mut chunk = [0; 8192];
    // A closed terminal is an error on some systems and a normal end on others.
    while let Ok(count @ 1..) = reader.read(&mut chunk) {
        for &byte in &chunk[..count] {
            line.push(byte);
            if byte == b'\n' || line.len() >= MAX_LINE {
                redactor
                    .push(&reply(&line, reply_text))
                    .into_iter()
                    .for_each(&mut emit);
                line.clear();
            }
        }
    }
    redactor
        .push(&reply(&line, reply_text))
        .into_iter()
        .for_each(&mut emit);
    redactor.finish().into_iter().for_each(&mut emit);
}

/// The parts of one chunk of output worth showing.
fn reply(chunk: &[u8], reply_text: Option<ReplyText>) -> String {
    #[allow(clippy::expect_used)] // constant pattern, covered by tests
    static MOVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b\[(?:(?<right>\d*)C|\d+(?:;(?<column>\d+))?H)")
            .expect("move pattern is valid")
    });
    #[allow(clippy::expect_used)] // constant pattern, covered by tests
    static CONTROL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\x1b\[[0-?]*[ -/]*[@-~]",            // colors and cursor moves
            r"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)", // window titles and links
            r"|\x1b[@-Z\\-_=>78]",
            r"|[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]",
        ))
        .expect("control pattern is valid")
    });
    let chunk = String::from_utf8_lossy(chunk);
    // Windows sends some line breaks and runs of spaces as cursor moves instead.
    let chunk = MOVE.replace_all(&chunk, |found: &regex::Captures<'_>| {
        let number = |name| found.name(name).and_then(|n| n.as_str().parse().ok());
        match found.name("right") {
            Some(_) => " ".repeat(number("right").unwrap_or(1).min(COLUMNS.into())),
            None => {
                let column: usize = number("column").unwrap_or(1).min(COLUMNS.into());
                format!("\n{}", " ".repeat(column.saturating_sub(1)))
            }
        }
    });
    CONTROL
        .replace_all(&chunk, "")
        .split_inclusive('\n')
        .map(|line| reply_line(line, reply_text))
        .collect()
}

/// Lines that are not JSON are kept, since that is how agents report errors.
fn reply_line(line: &str, reply_text: Option<ReplyText>) -> String {
    let text = line.trim_end_matches(['\r', '\n']);
    // A carriage return redraws the line, so only what follows the last one is visible.
    let text = text.rsplit('\r').next().unwrap_or_default();
    if text.trim().is_empty() {
        // Blank lines matter in a plain-text reply but are noise between JSON lines.
        return if reply_text.is_none() && line.ends_with('\n') {
            "\n".into()
        } else {
            String::new()
        };
    }
    if let Some(reply_text) = reply_text
        && let Ok(event @ serde_json::Value::Object(_)) = serde_json::from_str(text)
    {
        return reply_text(&event).unwrap_or_default();
    }
    format!("{text}\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::detector::{AgentStatus, AuthStatus};
    use crate::agents::{AuthProbe, spec};
    use crate::memory::db::Db;
    use crate::security::permission_gate::{Access, PermissionGate};
    use crate::security::redactor::redact;

    /// Runs its prompt as a shell script.
    static SHELL: AgentSpec = AgentSpec {
        id: "shell",
        name: "Shell",
        binary: "",
        config_dir: "",
        config_dir_var: None,
        api_key_vars: &[],
        auth: AuthProbe::NotRequired,
        needs_server: false,
        capabilities: &[],
        read_only_args: |script, _| {
            let flags: &[&str] = if cfg!(windows) {
                &["-NoProfile", "-Command"]
            } else {
                &["-c"]
            };
            super::super::args(&[flags], script)
        },
        edit_args: None,
        reply_text: None,
    };

    struct Fixture {
        gate: PermissionGate,
        dir: tempfile::TempDir,
        env: DetectEnv,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        for name in ["data", "work"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let (tx, _) = mpsc::unbounded_channel();
        let gate = PermissionGate::new(
            Db::in_memory().unwrap(),
            &dir.path().join("data"),
            Duration::from_millis(10),
            tx,
        )
        .await
        .unwrap();
        gate.add_dir(&dir.path().join("work"), Access::Read)
            .await
            .unwrap();
        let env = DetectEnv {
            vars: std::env::vars_os().collect(),
            ..Default::default()
        };
        Fixture { gate, dir, env }
    }

    fn info(spec: &'static AgentSpec) -> AgentInfo {
        let shell = if cfg!(windows) {
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
        } else {
            "/bin/sh"
        };
        AgentInfo {
            id: spec.id,
            name: spec.name,
            status: AgentStatus::Ready,
            auth: AuthStatus::Unknown,
            version: None,
            binary: Some(shell.into()),
            model: None,
            capabilities: &[],
        }
    }

    async fn start(f: &Fixture, script: &str) -> mpsc::Receiver<AgentEvent> {
        start_until(f, script, CancellationToken::new()).await
    }

    async fn start_until(
        f: &Fixture,
        script: &str,
        cancel: CancellationToken,
    ) -> mpsc::Receiver<AgentEvent> {
        let cwd = f.dir.path().join("work");
        let permit = f
            .gate
            .authorize(
                "user",
                Action::AgentRun {
                    agent: "Shell",
                    cwd,
                    mode: AgentMode::ReadOnly,
                },
            )
            .await
            .unwrap();
        let prompt = redact(script).text;
        spawn(&SHELL, &info(&SHELL), &f.env, &prompt, permit, cancel).unwrap()
    }

    async fn collect(mut run: mpsc::Receiver<AgentEvent>) -> (Vec<String>, u32, ExitReason) {
        let mut lines = Vec::new();
        while let Some(event) = run.recv().await {
            match event {
                AgentEvent::Output { text } => lines.push(text.as_str().to_owned()),
                AgentEvent::Exited { code, reason } => return (lines, code, reason),
            }
        }
        panic!("the run ended without an exit event");
    }

    #[tokio::test]
    async fn streams_output_and_the_exit_code() {
        let f = fixture().await;
        let (lines, code, reason) = collect(start(&f, "echo one; echo hai; exit 3").await).await;
        assert_eq!(lines, ["one", "hai"]);
        assert_eq!((code, reason), (3, ExitReason::Finished));
    }

    #[tokio::test]
    async fn output_is_redacted() {
        let f = fixture().await;
        let script = if cfg!(windows) {
            "echo ('ghp_' + 'a8Kq2LmZ9xWv4TnB7cRf' + '1YpD6sHg3JuE5oNi')"
        } else {
            "printf 'ghp_'; printf 'a8Kq2LmZ9xWv4TnB7cRf'; echo 1YpD6sHg3JuE5oNi"
        };
        // Split so the prompt redactor lets it through and only the output rule can catch it.
        assert_eq!(redact(script).text.as_str(), script);
        let (lines, ..) = collect(start(&f, script).await).await;
        assert_eq!(lines, ["[REDACTED:token]"]);
    }

    /// Agents print each JSON event as one line, which is often very long.
    #[tokio::test]
    async fn long_lines_and_spaces_survive_the_terminal() {
        let f = fixture().await;
        let script = if cfg!(windows) {
            "echo ('ab ' * 20000 + 'end'); echo ('a' + ' ' * 40 + 'b')"
        } else {
            "yes 'ab ' | head -n 20000 | tr -d '\\n'; echo end; printf 'a%40sb\\n' ''"
        };
        let (lines, ..) = collect(start(&f, script).await).await;
        assert_eq!(
            lines.iter().map(String::len).collect::<Vec<_>>(),
            [60_003, 42]
        );
        assert_eq!(lines[1], format!("a{}b", " ".repeat(40)));
    }

    #[tokio::test]
    async fn runs_in_the_permitted_folder() {
        let f = fixture().await;
        std::fs::write(f.dir.path().join("work/here.txt"), "").unwrap();
        let script = if cfg!(windows) {
            "(Get-ChildItem).Name"
        } else {
            "ls"
        };
        assert_eq!(collect(start(&f, script).await).await.0, ["here.txt"]);
    }

    #[tokio::test]
    async fn cancelling_stops_the_process() {
        let f = fixture().await;
        let script = if cfg!(windows) {
            "echo up; Start-Sleep 60"
        } else {
            "echo up; sleep 60"
        };
        let cancel = CancellationToken::new();
        let mut run = start_until(&f, script, cancel.clone()).await;
        assert!(matches!(run.recv().await, Some(AgentEvent::Output { .. })));
        let started = Instant::now();
        cancel.cancel();
        assert_eq!(collect(run).await.2, ExitReason::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_permit_for_one_agent_does_not_start_another() {
        let f = fixture().await;
        let cwd = f.dir.path().join("work");
        let permit = f
            .gate
            .authorize(
                "user",
                Action::AgentRun {
                    agent: "Codex",
                    cwd,
                    mode: AgentMode::ReadOnly,
                },
            )
            .await
            .unwrap();
        let result = spawn(
            &SHELL,
            &info(&SHELL),
            &f.env,
            &redact("echo x").text,
            permit,
            CancellationToken::new(),
        );
        assert!(matches!(result, Err(AgentError::WrongPermit)));
    }

    #[test]
    fn cleans_terminal_noise() {
        assert_eq!(
            reply("\x1b[?25l\x1b[31mđỏ\x1b[0m\r\n".as_bytes(), None),
            "đỏ\n"
        );
        assert_eq!(
            reply(b"\x1b]0;title\x07 10%\r 50%\rdone\r\n", None),
            "done\n"
        );
        assert_eq!(reply(b"\r\n", None), "\n");
    }

    #[test]
    fn json_agents_show_replies_and_plain_errors_only() {
        let parse = spec("claude").unwrap().reply_text;
        assert_eq!(reply(b"{\"type\":\"system\"}\n", parse), "");
        assert_eq!(reply(b"Error: no network\n", parse), "Error: no network\n");
        let stream = concat!(
            r#"{"step_update":{"step_type":"agent_response","text_delta":"key ghp_a8Kq2LmZ9xWv4TnB7c"}}"#,
            "\n",
            r#"{"step_update":{"step_type":"agent_response","text_delta":"Rf1YpD6sHg3JuE5oNi ok"}}"#,
            "\n",
        );
        let mut lines = Vec::new();
        read_output(
            stream.as_bytes(),
            spec("antigravity").unwrap().reply_text,
            |line| {
                lines.push(line.as_str().to_owned());
            },
        );
        assert_eq!(lines, ["key [REDACTED:token] ok"]);
    }

    #[test]
    fn npm_scripts_start_node_directly_and_others_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let env = DetectEnv {
            search_dirs: vec![dir.path().into()],
            ..Default::default()
        };
        std::fs::write(dir.path().join("node.exe"), "").unwrap();
        let shim = dir.path().join("gemini.cmd");
        std::fs::write(
            &shim,
            "@ECHO off\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \
             \"%dp0%\\node_modules\\@google\\gemini-cli\\bundle\\gemini.js\" %*\r\n",
        )
        .unwrap();
        let (program, args) = launcher(&shim, &env).unwrap();
        assert_eq!(program, dir.path().join("node.exe"));
        assert_eq!(
            Path::new(&args[0]),
            dir.path()
                .join("node_modules/@google/gemini-cli/bundle/gemini.js")
        );

        let npx = dir.path().join("npx.cmd");
        std::fs::write(
            &npx,
            "SET \"NODE_EXE=%~dp0\\node.exe\"\r\n\
             SET \"NPM_PREFIX_JS=%~dp0\\node_modules\\npm\\bin\\npm-prefix.js\"\r\n\
             SET \"NPX_CLI_JS=%~dp0\\node_modules\\npm\\bin\\npx-cli.js\"\r\n\
             \"%NODE_EXE%\" \"%NPX_CLI_JS%\" %*\r\n",
        )
        .unwrap();
        let (_, args) = launcher(&npx, &env).unwrap();
        assert_eq!(
            Path::new(&args[0]),
            dir.path().join("node_modules/npm/bin/npx-cli.js")
        );

        let other = dir.path().join("other.bat");
        std::fs::write(&other, "echo %*").unwrap();
        assert!(matches!(
            launcher(&other, &env),
            Err(AgentError::UnsafeLauncher(_))
        ));
    }

    #[test]
    fn line_breaks_and_spaces_sent_as_cursor_moves_are_kept() {
        let say: ReplyText = |event| Some(format!("{}\n", event["say"].as_str()?));
        let chunk =
            b"\x1b[2J\x1b[Hstarting\x1b[3;1H{\"say\":\"a\x1b[3Cb\"}\x1b[4;1H{\"say\":\"c\"}\r\n";
        assert_eq!(reply(chunk, Some(say)), "starting\na   b\nc\n");
        assert_eq!(reply(b"if x:\x1b[6;5Hgo\r\n", None), "if x:\n    go\n");
    }
}
