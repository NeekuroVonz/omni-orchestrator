//! Asks an agent to split a request into steps, checks the answer, and picks the agents.
//!
//! The planner's reply is data. It can suggest what a step needs, but this code decides
//! which agent runs it and whether it may change files.

use std::collections::HashSet;

use serde::Deserialize;

use super::{Candidate, Runner, StepError, clip, find_json};
use crate::agents::Capability;
use crate::agents::mcp_client::McpServer;
use crate::memory::skills::Playbook;
use crate::security::permission_gate::AgentMode;
use crate::security::redactor::redact;

pub const MAX_NODES: usize = 20;
/// Leaves room for notes and earlier results under the adapter's limit.
pub const MAX_REQUEST: usize = 20_000;
const MAX_STEP_PROMPT: usize = 8_000;
const MAX_SKILLS: usize = 15;

#[derive(Debug, Clone, PartialEq)]
pub struct Dag {
    /// Every node comes after the ones it depends on.
    pub nodes: Vec<DagNode>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DagNode {
    pub key: String,
    pub title: String,
    pub prompt: String,
    pub depends_on: Vec<String>,
    pub needs: Capability,
    pub writes: bool,
    /// Names of the tool server and the skill to work with.
    pub tools: Option<String>,
    pub skill: Option<String>,
}

/// What the user approved for steps to use.
#[derive(Default)]
pub struct Available {
    pub servers: Vec<McpServer>,
    pub skills: Vec<Playbook>,
}

impl Available {
    pub fn server(&self, name: &str) -> Option<&McpServer> {
        self.servers.iter().find(|server| server.start.name == name)
    }

    pub fn skill(&self, name: &str) -> Option<&Playbook> {
        self.skills.iter().find(|skill| skill.name == name)
    }
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PlanError {
    #[error("the reply has no plan in it")]
    NoPlan,
    #[error("a plan needs between 1 and {MAX_NODES} steps")]
    WrongSize,
    #[error("a step is empty or too long")]
    BadStep,
    #[error("two steps have the same key")]
    DuplicateKey,
    #[error("a step depends on one that does not exist")]
    UnknownDependency,
    #[error("the steps depend on each other in a circle")]
    Cycle,
}

/// Splits the request, or returns it as one step if no agent gives a usable plan.
pub async fn plan(
    runner: &Runner,
    candidates: &[Candidate],
    request: &str,
    notes: &str,
    allow_changes: bool,
    available: &Available,
) -> Result<Dag, StepError> {
    let prompt = planner_prompt(request, notes, candidates, allow_changes, available);
    let prompt = redact(&prompt).text;
    for agent in rank(candidates, Capability::Code, false) {
        let reply = runner
            .run(&agent, AgentMode::ReadOnly, prompt.clone(), |_| {})
            .await;
        match reply {
            Ok(reply) => {
                return Ok(parse(&reply, allow_changes, available)
                    .unwrap_or_else(|_| single(request, allow_changes)));
            }
            Err(StepError::Failed(_)) => {}
            Err(stop) => return Err(stop),
        }
    }
    Ok(single(request, allow_changes))
}

pub fn single(request: &str, writes: bool) -> Dag {
    Dag {
        nodes: vec![DagNode {
            key: "request".into(),
            title: clip(request.lines().next().unwrap_or_default(), 60),
            prompt: request.to_owned(),
            depends_on: Vec::new(),
            needs: Capability::Code,
            writes,
            tools: None,
            skill: None,
        }],
    }
}

/// The agents that may do a step, best first. The rest are fallbacks.
pub fn rank(candidates: &[Candidate], needs: Capability, writes: bool) -> Vec<Candidate> {
    let has = |agent: &Candidate| agent.info.capabilities.contains(&needs);
    let mut agents: Vec<_> = candidates
        .iter()
        .filter(|agent| !writes || agent.spec.edit_args.is_some())
        // Work meant for this computer must never fall back to a cloud agent.
        .filter(|agent| needs != Capability::Local || has(agent))
        .cloned()
        .collect();
    // Stable, so agents that are equally able keep the order of the agent table.
    agents.sort_by_key(|agent| !has(agent));
    agents
}

fn planner_prompt(
    request: &str,
    notes: &str,
    candidates: &[Candidate],
    allow_changes: bool,
    available: &Available,
) -> String {
    let mut extras = String::new();
    if !available.servers.is_empty() {
        extras.push_str(
            "\n- A step can also have \"tools\": the name of one tool server from this list, only if the step cannot be done without it. The user has to approve each use.",
        );
        for server in &available.servers {
            let tools = clip(&server.tools.join(", "), 400);
            extras.push_str(&format!("\n  - {:?} has {tools}", server.start.name));
        }
    }
    if !available.skills.is_empty() {
        extras.push_str(
            "\n- A step can also have \"skill\": the name of one skill from this list, if the step is what the skill is for. Its agent then gets the skill's instructions.",
        );
        for skill in available.skills.iter().take(MAX_SKILLS) {
            extras.push_str(&format!("\n  - {:?}: {}", skill.name, skill.description));
        }
    }
    let local = if candidates
        .iter()
        .any(|agent| agent.info.capabilities.contains(&Capability::Local))
    {
        ", or \"local\" if its data must stay on this computer"
    } else {
        ""
    };
    let writes = if allow_changes {
        "\"writes\" is true only for steps that must create or change files."
    } else {
        "No step may create or change files, so \"writes\" is always false. If the request \
         asks for changes, have a step describe them in its reply."
    };
    format!(
        r#"Plan the request below. Do not carry it out. Reply with only this JSON object and no other text:
{{"nodes":[{{"key":"short_id","title":"Short title","prompt":"Full instructions for this step","depends_on":["another_key"],"needs":"code","writes":false}}]}}

Rules:
- Use as few steps as possible, and at most {MAX_NODES}. Use one step unless parts of the request can be done separately.
- Steps that do not depend on each other run at the same time.
- A different AI agent does each step, in the current folder. It sees its own prompt and the results of the steps it depends on, and nothing else.
- Write titles and prompts in the language of the request.
- "needs" is "code" for reading files, writing and reasoning, "web_search" if the step needs the web{local}.
- {writes}{extras}
{notes}
<request>
{request}
</request>"#
    )
}

#[derive(Deserialize)]
struct Plan {
    nodes: Vec<PlanNode>,
}

#[derive(Deserialize)]
struct PlanNode {
    key: String,
    title: String,
    prompt: String,
    #[serde(default)]
    depends_on: Vec<String>,
    needs: Option<Capability>,
    #[serde(default)]
    writes: bool,
    tools: Option<String>,
    skill: Option<String>,
}

pub fn parse(reply: &str, allow_changes: bool, available: &Available) -> Result<Dag, PlanError> {
    let nodes = find_json::<Plan>(reply).ok_or(PlanError::NoPlan)?.nodes;
    if nodes.is_empty() || nodes.len() > MAX_NODES {
        return Err(PlanError::WrongSize);
    }
    let keys: HashSet<_> = nodes.iter().map(|node| node.key.clone()).collect();
    if keys.len() != nodes.len() {
        return Err(PlanError::DuplicateKey);
    }
    let mut waiting = Vec::new();
    for node in nodes {
        let prompt_fits = (1..=MAX_STEP_PROMPT).contains(&node.prompt.trim().chars().count());
        if node.key.trim().is_empty() || node.title.trim().is_empty() || !prompt_fits {
            return Err(PlanError::BadStep);
        }
        if node.depends_on.iter().any(|key| !keys.contains(key)) {
            return Err(PlanError::UnknownDependency);
        }
        waiting.push(DagNode {
            key: node.key,
            title: clip(&node.title.replace(char::is_control, " "), 80),
            prompt: node.prompt,
            depends_on: node.depends_on,
            needs: node.needs.unwrap_or(Capability::Code),
            writes: node.writes && allow_changes,
            tools: node.tools.filter(|name| available.server(name).is_some()),
            skill: node.skill.filter(|name| available.skill(name).is_some()),
        });
    }

    // Take the steps whose dependencies are already placed, until none are left.
    let mut nodes: Vec<DagNode> = Vec::new();
    let mut placed: HashSet<String> = HashSet::new();
    while !waiting.is_empty() {
        let (ready, blocked): (Vec<_>, Vec<_>) = waiting
            .into_iter()
            .partition(|node| node.depends_on.iter().all(|key| placed.contains(key)));
        if ready.is_empty() {
            return Err(PlanError::Cycle);
        }
        placed.extend(ready.iter().map(|node| node.key.clone()));
        nodes.extend(ready);
        waiting = blocked;
    }
    Ok(Dag { nodes })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agents::AGENTS;
    use crate::agents::detector::{AgentInfo, AgentStatus, AuthStatus};
    use crate::security::permission_gate::ServerCommand;

    fn plan_of(edges: &[(&str, &[&str])]) -> String {
        let nodes: Vec<_> = edges
            .iter()
            .map(|(key, deps)| json!({"key": key, "title": "t", "prompt": "p", "depends_on": deps}))
            .collect();
        json!({ "nodes": nodes }).to_string()
    }

    fn keys(dag: &Dag) -> Vec<&str> {
        dag.nodes.iter().map(|node| node.key.as_str()).collect()
    }

    fn candidates(ids: &[&str]) -> Vec<Candidate> {
        AGENTS
            .iter()
            .filter(|spec| ids.contains(&spec.id))
            .map(|spec| Candidate {
                spec,
                info: AgentInfo {
                    id: spec.id,
                    name: spec.name,
                    status: AgentStatus::Ready,
                    auth: AuthStatus::Unknown,
                    version: None,
                    binary: None,
                    model: None,
                    capabilities: spec.capabilities,
                },
            })
            .collect()
    }

    fn ranked(ids: &[&str], needs: Capability, writes: bool) -> Vec<&'static str> {
        rank(&candidates(ids), needs, writes)
            .iter()
            .map(|agent| agent.spec.id)
            .collect()
    }

    #[test]
    fn finds_the_plan_in_a_chatty_reply_and_orders_it() {
        let plan = plan_of(&[("c", &["a", "b"]), ("a", &[]), ("b", &["a"])]);
        let reply = format!("Here is {{the plan}}:\n```json\n{plan}\n```\nDone.");
        let dag = parse(&reply, false, &Available::default()).unwrap();
        assert_eq!(keys(&dag), ["a", "b", "c"]);
    }

    #[test]
    fn rejects_plans_that_cannot_run() {
        let many: Vec<_> = (0..21).map(|i| i.to_string()).collect();
        let many: Vec<_> = many.iter().map(|key| (key.as_str(), &[][..])).collect();
        for (reply, error) in [
            ("I created a plan.".into(), PlanError::NoPlan),
            (plan_of(&[]), PlanError::WrongSize),
            (plan_of(&many), PlanError::WrongSize),
            (plan_of(&[("a", &[]), ("a", &[])]), PlanError::DuplicateKey),
            (plan_of(&[("a", &["z"])]), PlanError::UnknownDependency),
            (plan_of(&[("a", &["a"])]), PlanError::Cycle),
            (
                plan_of(&[("a", &["b"]), ("b", &["a"]), ("c", &[])]),
                PlanError::Cycle,
            ),
            (
                plan_of(&[("a", &[])]).replace("\"p\"", "\" \""),
                PlanError::BadStep,
            ),
        ] {
            assert_eq!(
                parse(&reply, false, &Available::default()),
                Err(error),
                "{reply}"
            );
        }
    }

    #[test]
    fn a_plan_cannot_give_itself_write_access() {
        let reply = r#"{"nodes":[{"key":"a","title":"t","prompt":"p","writes":true}]}"#;
        let none = Available::default();
        assert!(!parse(reply, false, &none).unwrap().nodes[0].writes);
        assert!(parse(reply, true, &none).unwrap().nodes[0].writes);
    }

    #[test]
    fn a_plan_can_only_use_what_the_user_approved() {
        let available = Available {
            servers: vec![McpServer {
                id: 1,
                start: ServerCommand {
                    name: "browser".into(),
                    command: "npx".into(),
                    args: Vec::new(),
                    env: Vec::new(),
                },
                tools: vec!["open".into()],
            }],
            skills: Vec::new(),
        };
        let reply = r#"{"nodes":[
            {"key":"a","title":"t","prompt":"p","tools":"browser","skill":"mine"},
            {"key":"b","title":"t","prompt":"p","tools":"shell"}]}"#;
        let dag = parse(reply, false, &available).unwrap();
        assert_eq!(dag.nodes[0].tools.as_deref(), Some("browser"));
        assert_eq!(dag.nodes[0].skill, None);
        assert_eq!(dag.nodes[1].tools, None);
    }

    #[test]
    fn picks_agents_by_what_the_step_needs() {
        let all = ["claude", "codex", "ollama"];
        use Capability::*;
        assert_eq!(
            ranked(&all, WebSearch, false),
            ["claude", "codex", "ollama"]
        );
        assert_eq!(
            ranked(&["codex", "claude"], Code, false),
            ["claude", "codex"]
        );
        assert_eq!(
            ranked(&["codex", "ollama"], WebSearch, false),
            ["codex", "ollama"]
        );
        // Private work stays local even if that means no agent, and Ollama cannot edit.
        assert_eq!(ranked(&all, Local, false), ["ollama"]);
        assert!(ranked(&["claude"], Local, false).is_empty());
        assert_eq!(ranked(&all, Code, true), ["claude", "codex"]);
    }
}
