pub mod detector;
pub mod mcp_client;
pub mod pty_adapter;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Code,
    WebSearch,
    /// Runs on this computer without sending anything out.
    Local,
}

pub enum AuthProbe {
    /// Exit code 0 means signed in.
    Command(&'static [&'static str]),
    NotRequired,
    /// The CLI has no command that reports it.
    Unavailable,
}

/// Everything that differs between agents. Adding one means adding a row to [`AGENTS`].
pub struct AgentSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub binary: &'static str,
    /// Relative to the home folder.
    pub config_dir: &'static str,
    pub config_dir_var: Option<&'static str>,
    pub api_key_vars: &'static [&'static str],
    pub auth: AuthProbe,
    /// Needs a running local server and a downloaded model.
    pub needs_server: bool,
    pub capabilities: &'static [Capability],
    /// Arguments for one read-only run. The prompt must not be parsed as an option,
    /// so it follows `--` or is joined to its flag with `=`.
    pub read_only_args: fn(prompt: &str, model: &str) -> Vec<String>,
    /// Lets the agent change files in its folder and nothing else. `None`: it cannot.
    pub edit_args: Option<fn(prompt: &str) -> Vec<String>>,
    /// Picks the reply text out of one JSON output line. `None` for plain-text agents.
    pub reply_text: Option<fn(&Value) -> Option<String>>,
}

/// Plan mode alone still runs the user's hooks. `--restricted` skips them, and `--tools`
/// leaves nothing that can run commands.
const CLAUDE: &[&str] = &[
    "-p",
    "--output-format",
    "stream-json",
    "--verbose",
    "--restricted",
    "--strict-mcp-config",
    "--permission-prompts",
    "none",
    "--no-session-persistence",
];

/// Its default mode runs commands and writes anywhere without asking. This one refuses
/// writes outside the folder. Plan mode often answers with a plan instead of a reply.
const ANTIGRAVITY: &[&str] = &[
    "--mode",
    "accept-edits",
    "--sandbox",
    "--output-format",
    "stream-json",
];

/// The user's config can add MCP servers, which run outside Codex's sandbox.
const CODEX: &[&str] = &[
    "exec",
    "--json",
    "--ignore-user-config",
    "--ephemeral",
    "--skip-git-repo-check",
];

const GEMINI: &[&str] = &[
    "--extensions=none",
    "--allowed-mcp-server-names=none",
    "--output-format",
    "stream-json",
];

pub static AGENTS: &[AgentSpec] = &[
    AgentSpec {
        id: "claude",
        name: "Claude Code",
        binary: "claude",
        config_dir: ".claude",
        config_dir_var: Some("CLAUDE_CONFIG_DIR"),
        api_key_vars: &["ANTHROPIC_API_KEY"],
        auth: AuthProbe::Command(&["auth", "status"]),
        needs_server: false,
        capabilities: &[Capability::Code, Capability::WebSearch],
        read_only_args: |prompt, _| args(&[CLAUDE, &["--tools", "Read,Glob,Grep", "--"]], prompt),
        edit_args: Some(|prompt| {
            let edit = &[
                "--tools",
                "Read,Glob,Grep,Edit,Write",
                "--permission-mode",
                "acceptEdits",
                "--",
            ];
            args(&[CLAUDE, edit], prompt)
        }),
        reply_text: Some(|event| {
            let blocks = (event["type"] == "assistant")
                .then(|| event["message"]["content"].as_array())??;
            let text: Vec<_> = blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect();
            message(&text.join("\n"))
        }),
    },
    AgentSpec {
        id: "antigravity",
        name: "Antigravity",
        binary: "agy",
        config_dir: ".gemini/antigravity-cli",
        config_dir_var: None,
        api_key_vars: &[],
        auth: AuthProbe::Unavailable,
        needs_server: false,
        capabilities: &[Capability::Code, Capability::WebSearch],
        read_only_args: |prompt, _| {
            let deny = r#"{"permissions":{"deny":["write_file(*)","command(*)"]}}"#;
            args(
                &[ANTIGRAVITY, &["--settings", deny]],
                &format!("--print={prompt}"),
            )
        },
        edit_args: Some(|prompt| {
            let deny = r#"{"permissions":{"deny":["command(*)"]}}"#;
            args(
                &[ANTIGRAVITY, &["--settings", deny]],
                &format!("--print={prompt}"),
            )
        }),
        reply_text: Some(|event| {
            let step = &event["step_update"];
            (step["step_type"] == "agent_response").then(|| step["text_delta"].as_str())??;
            step["text_delta"].as_str().map(str::to_owned)
        }),
    },
    AgentSpec {
        id: "codex",
        name: "Codex",
        binary: "codex",
        config_dir: ".codex",
        config_dir_var: Some("CODEX_HOME"),
        api_key_vars: &["CODEX_API_KEY"],
        auth: AuthProbe::Command(&["login", "status"]),
        needs_server: false,
        capabilities: &[Capability::Code],
        read_only_args: |prompt, _| args(&[CODEX, &["--sandbox", "read-only", "--"]], prompt),
        // Codex also runs commands here, in its own sandbox: no network, and no writes
        // outside the folder and the temporary one.
        edit_args: Some(|prompt| args(&[CODEX, &["--sandbox", "workspace-write", "--"]], prompt)),
        reply_text: Some(|event| match event["type"].as_str()? {
            "item.completed" if event["item"]["type"] == "agent_message" => {
                message(event["item"]["text"].as_str()?)
            }
            "turn.failed" => message(event["error"]["message"].as_str()?),
            _ => None,
        }),
    },
    AgentSpec {
        id: "gemini",
        name: "Gemini CLI",
        binary: "gemini",
        config_dir: ".gemini",
        config_dir_var: None,
        api_key_vars: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        auth: AuthProbe::Unavailable,
        needs_server: false,
        capabilities: &[Capability::Code, Capability::WebSearch],
        read_only_args: |prompt, _| {
            args(
                &[GEMINI, &["--approval-mode", "plan"]],
                &format!("--prompt={prompt}"),
            )
        },
        edit_args: Some(|prompt| {
            args(
                &[GEMINI, &["--approval-mode", "auto_edit"]],
                &format!("--prompt={prompt}"),
            )
        }),
        reply_text: Some(|event| match event["type"].as_str()? {
            "message" if event["role"] == "assistant" => {
                event["content"].as_str().map(str::to_owned)
            }
            "error" => message(event["message"].as_str()?),
            "result" => message(event["error"]["message"].as_str()?),
            _ => None,
        }),
    },
    AgentSpec {
        id: "ollama",
        name: "Ollama",
        binary: "ollama",
        config_dir: ".ollama",
        config_dir_var: None,
        api_key_vars: &[],
        auth: AuthProbe::NotRequired,
        needs_server: true,
        capabilities: &[Capability::Local],
        read_only_args: |prompt, model| {
            args(
                &[&["run", "--nowordwrap", "--hidethinking", "--", model]],
                prompt,
            )
        },
        edit_args: None,
        reply_text: None,
    },
];

pub fn spec(id: &str) -> Option<&'static AgentSpec> {
    AGENTS.iter().find(|spec| spec.id == id)
}

fn args(fixed: &[&[&str]], last: &str) -> Vec<String> {
    fixed
        .concat()
        .into_iter()
        .chain([last])
        .map(str::to_owned)
        .collect()
}

/// A complete message, as opposed to a fragment of one.
fn message(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| format!("{text}\n"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn every_mode(spec: &AgentSpec, prompt: &str) -> Vec<Vec<String>> {
        let mut modes = vec![(spec.read_only_args)(prompt, "model")];
        modes.extend(spec.edit_args.map(|edit_args| edit_args(prompt)));
        modes
    }

    #[test]
    fn a_prompt_can_never_become_an_option() {
        let prompt = "--dangerously-skip-permissions";
        for spec in AGENTS {
            for args in every_mode(spec, prompt) {
                let at = args.iter().position(|arg| arg == prompt);
                let after_separator = args.iter().position(|arg| arg == "--") < at;
                assert!(
                    at.is_none() || after_separator && args.contains(&"--".into()),
                    "{}",
                    spec.id
                );
                assert!(args.last().unwrap().ends_with(prompt), "{}", spec.id);
            }
        }
    }

    #[test]
    fn no_agent_is_told_to_skip_permissions() {
        for spec in AGENTS {
            for arg in every_mode(spec, "hi").concat() {
                // "auto" is Antigravity's default mode, which writes anywhere.
                assert!(arg != "auto", "{}", spec.id);
                assert!(
                    !["yolo", "dangerously", "bypass", "full-access"]
                        .iter()
                        .any(|bad| arg.contains(bad)),
                    "{}",
                    spec.id
                );
            }
        }
    }

    #[test]
    fn picks_the_reply_out_of_each_stream() {
        let reply = |id: &str, event: Value| (spec(id).unwrap().reply_text.unwrap())(&event);
        let claude = json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "name": "Read"}, {"type": "text", "text": "Hi"}]}});
        assert_eq!(reply("claude", claude).unwrap(), "Hi\n");
        assert_eq!(
            reply("claude", json!({"type": "system", "subtype": "init"})),
            None
        );

        let agy = |step: Value| {
            reply(
                "antigravity",
                json!({"event": "step_update", "step_update": step}),
            )
        };
        assert_eq!(
            agy(json!({"step_type": "agent_response", "text_delta": "H"})).unwrap(),
            "H"
        );
        assert_eq!(
            agy(json!({"step_type": "agent_response", "state": "DONE"})),
            None
        );
        assert_eq!(
            agy(json!({"step_type": "tool", "tool_name": "run_command"})),
            None
        );

        let codex =
            json!({"type": "item.completed", "item": {"type": "agent_message", "text": "Hi"}});
        assert_eq!(reply("codex", codex).unwrap(), "Hi\n");
        let failed = json!({"type": "turn.failed", "error": {"message": "limit"}});
        assert_eq!(reply("codex", failed).unwrap(), "limit\n");

        let gemini = json!({"type": "message", "role": "assistant", "content": "H", "delta": true});
        assert_eq!(reply("gemini", gemini).unwrap(), "H");
        assert_eq!(
            reply(
                "gemini",
                json!({"type": "message", "role": "user", "content": "x"})
            ),
            None
        );
    }
}
