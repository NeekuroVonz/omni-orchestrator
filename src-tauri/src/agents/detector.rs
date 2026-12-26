//! Finds installed agent CLIs and checks whether each is ready to use.
//!
//! Probes run local status commands only. They never send a prompt or read credentials.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use tokio::process::Command;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::pty_adapter::launcher;
use super::{AGENTS, AgentSpec, AuthProbe, Capability};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Ready,
    NotInstalled,
    /// A settings folder exists, but no program.
    ConfigOnly,
    /// The program was found but did not answer.
    NotResponding,
    ServerStopped,
    NoModel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthStatus {
    SignedIn,
    SignedOut,
    /// An API key is set in the environment. Only its presence is checked.
    ApiKey,
    NotRequired,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub status: AgentStatus,
    pub auth: AuthStatus,
    pub version: Option<String>,
    pub binary: Option<PathBuf>,
    /// The local model that runs will use, for agents that have one.
    pub model: Option<String>,
    pub capabilities: &'static [Capability],
}

/// Where to look and what environment agents get. Tests build their own.
#[derive(Debug, Clone, Default)]
pub struct DetectEnv {
    pub home: PathBuf,
    pub search_dirs: Vec<PathBuf>,
    pub vars: HashMap<OsString, OsString>,
}

impl DetectEnv {
    /// An app opened from Finder does not get the user's shell environment, so its PATH
    /// misses Homebrew and `~/.local/bin`. Ask the login shell, and also try known folders.
    pub async fn from_system() -> Self {
        let home = std::env::home_dir().unwrap_or_default();
        let mut vars: HashMap<_, _> = std::env::vars_os().collect();
        let mut search_dirs: Vec<PathBuf> = path_dirs(vars.get(OsStr::new("PATH")));
        if let Some(shell_vars) = login_shell_vars().await {
            search_dirs.extend(path_dirs(shell_vars.get(OsStr::new("PATH"))));
            vars.extend(shell_vars);
        }
        search_dirs.extend(known_dirs(&home, &vars));

        let mut seen = std::collections::HashSet::new();
        // A relative PATH entry would run whatever is in the current folder.
        search_dirs.retain(|dir| dir.is_absolute() && seen.insert(dir.clone()));
        if let Ok(path) = std::env::join_paths(&search_dirs) {
            vars.retain(|name, _| !name.eq_ignore_ascii_case("PATH"));
            vars.insert("PATH".into(), path);
        }
        Self {
            home,
            search_dirs,
            vars,
        }
    }

    fn var(&self, name: &str) -> Option<&OsStr> {
        self.vars
            .get(OsStr::new(name))
            .map(OsString::as_os_str)
            .filter(|value| !value.is_empty())
    }
}

fn path_dirs(path: Option<&OsString>) -> Vec<PathBuf> {
    path.map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default()
}

#[cfg(unix)]
async fn login_shell_vars() -> Option<HashMap<OsString, OsString>> {
    use std::os::unix::ffi::OsStringExt;

    // Shell startup files may print, so the variables follow a marker.
    const MARKER: &[u8] = b"\0omni-env\0";
    let shell = std::env::var_os("SHELL")?;
    let output = Command::new(shell)
        .args(["-ilc", r"printf '\0omni-env\0'; /usr/bin/env -0"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let stdout = timeout(PROBE_TIMEOUT, output).await.ok()?.ok()?.stdout;
    let start = stdout
        .windows(MARKER.len())
        .position(|window| window == MARKER)?
        + MARKER.len();
    let vars = stdout[start..]
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let equals = entry.iter().position(|byte| *byte == b'=')?;
            Some((
                OsString::from_vec(entry[..equals].to_vec()),
                OsString::from_vec(entry[equals + 1..].to_vec()),
            ))
        })
        .collect();
    Some(vars)
}

/// Windows gives every app the user's full environment.
#[cfg(windows)]
async fn login_shell_vars() -> Option<HashMap<OsString, OsString>> {
    None
}

#[cfg(unix)]
fn known_dirs(home: &Path, _vars: &HashMap<OsString, OsString>) -> Vec<PathBuf> {
    [
        ".local/bin",
        ".bun/bin",
        ".cargo/bin",
        ".npm-global/bin",
        ".volta/bin",
    ]
    .map(|dir| home.join(dir))
    .into_iter()
    .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from))
    .collect()
}

#[cfg(windows)]
fn known_dirs(home: &Path, vars: &HashMap<OsString, OsString>) -> Vec<PathBuf> {
    let under = |name: &str, dirs: &[&str]| -> Vec<PathBuf> {
        vars.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, base)| dirs.iter().map(|dir| Path::new(base).join(dir)).collect())
            .unwrap_or_default()
    };
    let mut dirs = vec![home.join(r".local\bin"), home.join(r".bun\bin")];
    dirs.extend(under("APPDATA", &["npm"]));
    dirs.extend(under(
        "LOCALAPPDATA",
        &[r"Programs\Ollama", r"Microsoft\WinGet\Links"],
    ));
    dirs
}

pub(crate) fn find_binary(env: &DetectEnv, name: &str) -> Option<PathBuf> {
    env.search_dirs
        .iter()
        .flat_map(|dir| {
            executable_names(name)
                .into_iter()
                .map(|file| dir.join(file))
        })
        .find(|path| is_executable(path))
}

#[cfg(unix)]
fn executable_names(name: &str) -> Vec<String> {
    vec![name.to_owned()]
}

#[cfg(windows)]
fn executable_names(name: &str) -> Vec<String> {
    [".exe", ".cmd", ".bat"]
        .map(|extension| format!("{name}{extension}"))
        .to_vec()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Checks every known agent at once. One that hangs or fails never hides the others.
pub async fn detect_all(env: &DetectEnv) -> Vec<AgentInfo> {
    let mut probes = JoinSet::new();
    for (index, spec) in AGENTS.iter().enumerate() {
        let env = env.clone();
        probes.spawn(async move { (index, detect(spec, &env).await) });
    }
    let mut found: Vec<_> = probes.join_all().await;
    found.sort_by_key(|(index, _)| *index);
    found.into_iter().map(|(_, info)| info).collect()
}

async fn detect(spec: &'static AgentSpec, env: &DetectEnv) -> AgentInfo {
    let mut info = AgentInfo {
        id: spec.id,
        name: spec.name,
        status: AgentStatus::NotInstalled,
        auth: AuthStatus::Unknown,
        version: None,
        binary: find_binary(env, spec.binary),
        model: None,
        capabilities: spec.capabilities,
    };
    let Some(binary) = info.binary.clone() else {
        let config = spec
            .config_dir_var
            .and_then(|name| env.var(name))
            .map_or_else(|| env.home.join(spec.config_dir), PathBuf::from);
        if config.is_dir() {
            info.status = AgentStatus::ConfigOnly;
        }
        return info;
    };

    let (version, auth) = tokio::join!(
        probe(env, &binary, &["--version"]),
        auth(spec, env, &binary)
    );
    info.auth = auth;
    info.version = version.as_ref().and_then(find_version);
    info.status = match version {
        None => AgentStatus::NotResponding,
        Some(_) if spec.needs_server => {
            if server_answers(env).await {
                info.model = first_model(env, &binary).await;
                if info.model.is_some() {
                    AgentStatus::Ready
                } else {
                    AgentStatus::NoModel
                }
            } else {
                AgentStatus::ServerStopped
            }
        }
        Some(_) => AgentStatus::Ready,
    };
    info
}

async fn auth(spec: &AgentSpec, env: &DetectEnv, binary: &Path) -> AuthStatus {
    let probed = match spec.auth {
        AuthProbe::NotRequired => return AuthStatus::NotRequired,
        AuthProbe::Unavailable => AuthStatus::Unknown,
        AuthProbe::Command(args) => match probe(env, binary, args).await {
            Some(output) if output.status.success() => AuthStatus::SignedIn,
            Some(_) => AuthStatus::SignedOut,
            None => AuthStatus::Unknown,
        },
    };
    let has_key = spec.api_key_vars.iter().any(|name| env.var(name).is_some());
    if has_key && probed != AuthStatus::SignedIn {
        AuthStatus::ApiKey
    } else {
        probed
    }
}

/// Runs a short status command. `None` if it cannot start or takes too long.
async fn probe(env: &DetectEnv, binary: &Path, args: &[&str]) -> Option<Output> {
    let (program, first_args) = launcher(binary, env).ok()?;
    let mut command = Command::new(program);
    command
        .args(first_args)
        .args(args)
        .envs(&env.vars)
        .current_dir(&env.home)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flashes on screen
    timeout(PROBE_TIMEOUT, command.output()).await.ok()?.ok()
}

fn find_version(output: &Output) -> Option<String> {
    #[allow(clippy::expect_used)] // constant pattern, covered by tests
    static VERSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\d+\.\d+(?:\.\d+)?").expect("version pattern is valid"));
    [&output.stdout, &output.stderr]
        .into_iter()
        .find_map(|bytes| {
            Some(
                VERSION
                    .find(&String::from_utf8_lossy(bytes))?
                    .as_str()
                    .to_owned(),
            )
        })
}

/// Connects directly, because `ollama list` would start the server by itself.
async fn server_answers(env: &DetectEnv) -> bool {
    let host = env
        .var("OLLAMA_HOST")
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let connect = tokio::net::TcpStream::connect(server_address(host));
    matches!(timeout(Duration::from_secs(1), connect).await, Ok(Ok(_)))
}

fn server_address(host: &str) -> String {
    const PORT: &str = "11434";
    let host = host.rsplit("://").next().unwrap_or_default();
    let host = host.split('/').next().unwrap_or_default();
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => (name, port),
        _ => (host, PORT),
    };
    let name = if name.is_empty() || name == "0.0.0.0" {
        "127.0.0.1"
    } else {
        name
    };
    format!("{name}:{port}")
}

async fn first_model(env: &DetectEnv, binary: &Path) -> Option<String> {
    let output = probe(env, binary, &["list"]).await?;
    let table = String::from_utf8_lossy(&output.stdout);
    table
        .lines()
        .nth(1)?
        .split_whitespace()
        .next()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_ollama_host_format() {
        for (host, address) in [
            ("", "127.0.0.1:11434"),
            ("0.0.0.0", "127.0.0.1:11434"),
            ("0.0.0.0:9000", "127.0.0.1:9000"),
            (":9000", "127.0.0.1:9000"),
            ("http://gpu.local:9000/", "gpu.local:9000"),
            ("gpu.local", "gpu.local:11434"),
        ] {
            assert_eq!(server_address(host), address, "{host}");
        }
    }

    #[tokio::test]
    async fn reports_missing_agents_and_leftover_settings() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        let env = DetectEnv {
            home: home.path().into(),
            ..Default::default()
        };
        let agents = detect_all(&env).await;
        assert_eq!(agents.len(), AGENTS.len());
        for agent in agents {
            let expected = match agent.id {
                "codex" => AgentStatus::ConfigOnly,
                _ => AgentStatus::NotInstalled,
            };
            assert_eq!(agent.status, expected, "{}", agent.id);
        }
    }

    #[cfg(unix)]
    mod with_fake_programs {
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        fn install(env: &DetectEnv, name: &str, script: &str) {
            let path = env.search_dirs[0].join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        }

        fn env(root: &Path) -> DetectEnv {
            DetectEnv {
                home: root.into(),
                search_dirs: vec![root.into()],
                // A port nothing listens on.
                vars: [("OLLAMA_HOST".into(), "127.0.0.1:1".into())].into(),
            }
        }

        #[tokio::test]
        async fn checks_version_sign_in_and_server() {
            let root = tempfile::tempdir().unwrap();
            let env = env(root.path());
            install(
                &env,
                "claude",
                r#"[ "$1" = auth ] && exit 1; echo "2.1.0 (Claude Code)""#,
            );
            install(&env, "codex", "echo codex-cli 0.9.1");
            install(
                &env,
                "ollama",
                "echo 'Warning: no server' >&2; echo 'client version is 0.5.7'",
            );
            let agents = detect_all(&env).await;
            let get = |id| agents.iter().find(|agent| agent.id == id).unwrap();

            assert_eq!(get("claude").version.as_deref(), Some("2.1.0"));
            assert_eq!(get("claude").auth, AuthStatus::SignedOut);
            assert_eq!(get("claude").status, AgentStatus::Ready);
            assert_eq!(get("codex").auth, AuthStatus::SignedIn);
            assert_eq!(get("ollama").status, AgentStatus::ServerStopped);
            assert_eq!(get("ollama").version.as_deref(), Some("0.5.7"));
            assert_eq!(get("gemini").status, AgentStatus::NotInstalled);
        }

        #[tokio::test]
        async fn an_api_key_is_noticed_but_not_exposed() {
            let root = tempfile::tempdir().unwrap();
            let mut env = env(root.path());
            env.vars.insert("GEMINI_API_KEY".into(), "hunter2".into());
            install(&env, "gemini", "echo 1.0.0");
            let agents = detect_all(&env).await;
            let gemini = agents.iter().find(|agent| agent.id == "gemini").unwrap();
            assert_eq!(gemini.auth, AuthStatus::ApiKey);
            assert!(!serde_json::to_string(&agents).unwrap().contains("hunter2"));
        }

        #[tokio::test]
        async fn a_file_without_execute_permission_is_not_an_agent() {
            let root = tempfile::tempdir().unwrap();
            let env = env(root.path());
            std::fs::write(root.path().join("claude"), "notes").unwrap();
            assert_eq!(find_binary(&env, "claude"), None);
        }

        #[tokio::test]
        async fn uses_the_first_listed_model_when_the_server_runs() {
            let root = tempfile::tempdir().unwrap();
            let mut env = env(root.path());
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = server.local_addr().unwrap().to_string();
            env.vars.insert("OLLAMA_HOST".into(), address.into());
            install(
                &env,
                "ollama",
                r#"[ "$1" = list ] && printf 'NAME ID\nllama3:8b abc\nqwen def\n' || echo 1.0.0"#,
            );
            let agents = detect_all(&env).await;
            let ollama = agents.iter().find(|agent| agent.id == "ollama").unwrap();
            assert_eq!(ollama.status, AgentStatus::Ready);
            assert_eq!(ollama.model.as_deref(), Some("llama3:8b"));
        }
    }
}
