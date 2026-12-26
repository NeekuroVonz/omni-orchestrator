//! The Phase 2 gate: namespaces never leak into each other, and Tier 2 waits for a yes.
//! Then the Phase 3 gate: background work reads only what the user allowed.
//! At the end, the Phase 4 gate: every tool call is asked, and a skill approval covers one version.
//! The agents and the tool server are this test binary, started again to run `fake_agent` or
//! `fake_server`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // Clippy's exception covers only #[test] functions

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use omni_orchestrator_lib::agents::detector::{AgentInfo, AgentStatus, AuthStatus, DetectEnv};
use omni_orchestrator_lib::agents::mcp_client::{self, McpError};
use omni_orchestrator_lib::agents::{AgentSpec, AuthProbe, Capability};
use omni_orchestrator_lib::memory::db::Db;
use omni_orchestrator_lib::memory::embedder::Embedder;
use omni_orchestrator_lib::memory::skills::{SkillError, SkillFiles, SkillStatus, SkillStore};
use omni_orchestrator_lib::memory::{
    NamespaceId, NamespaceKind, check_deletable, create_namespace, delete_meeting,
    delete_namespace, hybrid_search, list_facts, list_meetings, log_meeting, memory_agent,
};
use omni_orchestrator_lib::models::ModelStore;
use omni_orchestrator_lib::orchestrator::dag_engine::{DagEvent, Engine, Request};
use omni_orchestrator_lib::orchestrator::organizer::Organizer;
use omni_orchestrator_lib::orchestrator::runs::{self, DagRunDetail, RunStatus};
use omni_orchestrator_lib::orchestrator::skills::{Outcome, draft, dry_run};
use omni_orchestrator_lib::orchestrator::{Candidate, Runner};
use omni_orchestrator_lib::security::permission_gate::{
    Access, Action, GateEvent, PermissionGate, ServerCommand,
};
use omni_orchestrator_lib::security::redactor::redact;
use omni_orchestrator_lib::security::workspace::Workspace;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Not a test when run normally. As an agent, it does what its prompt's first line says.
#[test]
fn fake_agent() {
    let args: Vec<String> = std::env::args().collect();
    let [.., marker, name, mode, prompt] = args.as_slice() else {
        return;
    };
    if marker != "as-agent" {
        return;
    }
    // The test harness leaves its cursor at the end of a line.
    println!();
    let say = |text: &str| println!("{}", json!({ "say": text }));
    if let Some((_, rest)) = prompt.split_once("<request>") {
        // The planner. These tests put the plan itself in the request.
        say(rest.split("</request>").next().unwrap());
        std::process::exit(0);
    }
    if prompt.starts_with("Write a skill") {
        say(prompt.split_once("<task>").unwrap().1);
        std::process::exit(0);
    }
    if let Some((_, rest)) = prompt.split_once("<notes>") {
        // Takes facts from a log. These tests put the reply itself in the log.
        let notes = rest.split("</notes>").next().unwrap();
        if notes.contains("fail") {
            std::process::exit(3);
        }
        if notes.contains("hang") {
            std::thread::sleep(Duration::from_secs(60));
        }
        say(notes);
        std::process::exit(0);
    }
    if prompt.contains("<tools>") {
        // An agent with tools. The task lists what it says each time it is asked.
        let task = prompt.split_once("<task>\n").unwrap().1;
        let replies: Vec<serde_json::Value> = serde_json::Deserializer::from_str(task)
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
        let reply = &replies[prompt.matches("<call>").count()];
        if reply == "repeat" {
            say(&json!({ "answer": prompt }).to_string());
        } else {
            say(&reply.to_string());
        }
        std::process::exit(0);
    }
    let words: Vec<_> = prompt.lines().next().unwrap().split(' ').collect();
    match words.as_slice() {
        ["repeat", ..] => say(prompt),
        ["fail", who] if [name, "all"].contains(who) => {
            say("error: rate limit");
            std::process::exit(3);
        }
        ["edit", who, file, text] => {
            assert_eq!(mode, "edit");
            std::fs::write(file, text).unwrap();
            std::fs::write(format!("made-by-{name}"), "").unwrap();
            if who == name {
                std::process::exit(3);
            }
            say("edited");
        }
        // Ends only if another step is running at the same time.
        ["meet", own, other] => {
            std::fs::write(own, "").unwrap();
            for _ in 0..200 {
                if Path::new(other).exists() {
                    say("met");
                    std::process::exit(0);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            std::process::exit(1);
        }
        ["hang"] => {
            std::fs::write("hanging", "").unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
        _ => say(&format!("done by {name}")),
    }
    std::process::exit(0);
}

/// Not a test when run normally. With an argument, it is a tool server on its input and output.
#[test]
fn fake_server() {
    if std::env::args().next_back().as_deref() != Some("as-server") {
        return;
    }
    std::fs::write("left-behind", "").unwrap();
    // The test harness leaves its cursor at the end of a line.
    println!();
    for line in std::io::stdin().lines() {
        let message: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let Some(id) = message.get("id") else {
            continue;
        };
        let arguments = &message["params"]["arguments"];
        let text = |text: String| json!({ "content": [{ "type": "text", "text": text }] });
        let result = match (
            message["method"].as_str(),
            message["params"]["name"].as_str(),
        ) {
            (Some("initialize"), _) => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "1"}
            }),
            (Some("tools/list"), _) => json!({"tools": [
                {"name": "echo", "description": "Says it back",
                 "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
                 "annotations": {"readOnlyHint": true}},
                {"name": "variables", "inputSchema": {"type": "object"}},
            ]}),
            (Some("tools/call"), Some("echo")) => text(format!("echo: {}", arguments["text"])),
            (Some("tools/call"), Some("variables")) => {
                text(std::env::vars().map(|(name, _)| name + " ").collect())
            }
            _ => {
                let error = json!({"code": -32601, "message": "unknown"});
                println!("{}", json!({"jsonrpc": "2.0", "id": id, "error": error}));
                continue;
            }
        };
        println!("{}", json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
    std::process::exit(0);
}

fn server(name: &str) -> ServerCommand {
    let args = ["fake_server", "--exact", "--nocapture", "--", "as-server"];
    ServerCommand {
        name: name.into(),
        command: std::env::current_exe().unwrap().to_str().unwrap().into(),
        args: args.map(String::from).into(),
        env: Vec::new(),
    }
}

fn env() -> DetectEnv {
    let exe = std::env::current_exe().unwrap();
    DetectEnv {
        vars: std::env::vars_os()
            .chain([("SOME_API_KEY".into(), "x".into())])
            .collect(),
        search_dirs: vec![exe.parent().unwrap().into()],
        ..Default::default()
    }
}

fn as_agent(name: &str, mode: &str, prompt: &str) -> Vec<String> {
    let flags = ["--exact", "--nocapture", "--color=never", "--"];
    let rest = ["fake_agent", "as-agent", name, mode, prompt];
    flags.iter().chain(&rest).map(|&arg| arg.into()).collect()
}

const fn fake(
    id: &'static str,
    read_only_args: fn(&str, &str) -> Vec<String>,
    edit_args: fn(&str) -> Vec<String>,
) -> AgentSpec {
    AgentSpec {
        id,
        name: id,
        binary: "",
        config_dir: "",
        config_dir_var: None,
        api_key_vars: &[],
        auth: AuthProbe::NotRequired,
        needs_server: false,
        capabilities: &[Capability::Code],
        read_only_args,
        edit_args: Some(edit_args),
        reply_text: Some(|event| Some(event["say"].as_str()?.to_owned())),
    }
}

static AGENTS: [AgentSpec; 2] = [
    fake(
        "first",
        |prompt, _| as_agent("first", "read", prompt),
        |prompt| as_agent("first", "edit", prompt),
    ),
    fake(
        "second",
        |prompt, _| as_agent("second", "read", prompt),
        |prompt| as_agent("second", "edit", prompt),
    ),
];

fn candidates() -> Vec<Candidate> {
    AGENTS
        .iter()
        .map(|spec| Candidate {
            spec,
            info: AgentInfo {
                id: spec.id,
                name: spec.name,
                status: AgentStatus::Ready,
                auth: AuthStatus::Unknown,
                version: None,
                binary: Some(std::env::current_exe().unwrap()),
                model: None,
                capabilities: spec.capabilities,
            },
        })
        .collect()
}

struct App {
    db: Db,
    gate: Arc<PermissionGate>,
    workspace: Arc<Workspace>,
    engine: Arc<Engine>,
    organizer: Organizer,
    approvals: mpsc::UnboundedReceiver<GateEvent>,
    root: tempfile::TempDir,
    ns: NamespaceId,
}

struct Started {
    id: i64,
    cancel: CancellationToken,
    events: mpsc::UnboundedReceiver<DagEvent>,
}

impl App {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for name in ["data", "write", "read", "outside"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        let data = root.path().join("data");
        let db = Db::open(&data.join("omni.db")).unwrap();
        let (tx, approvals) = mpsc::unbounded_channel();
        let gate = PermissionGate::new(db.clone(), &data, Duration::from_secs(60), tx)
            .await
            .unwrap();
        for (name, access) in [("write", Access::Write), ("read", Access::Read)] {
            gate.add_dir(&root.path().join(name), access).await.unwrap();
        }
        let ns = create_namespace(&db, "A", NamespaceKind::Project)
            .await
            .unwrap();
        let gate = Arc::new(gate);
        let workspace = Arc::new(Workspace::new(db.clone(), &data));
        let embedder = Arc::new(Embedder::new(ModelStore::new(&data)));
        let engine = Engine::new(
            db.clone(),
            Arc::clone(&gate),
            Arc::clone(&workspace),
            Arc::clone(&embedder),
            &data,
        );
        let organizer = Organizer::new(db.clone(), Arc::clone(&gate), embedder);
        Self {
            db,
            gate,
            workspace,
            engine: Arc::new(engine),
            organizer,
            approvals,
            root,
            ns: ns.id,
        }
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root.path().join(path)
    }

    async fn start(&self, ns: NamespaceId, dir: &str, text: &str, planned: bool) -> Started {
        let request = Request {
            namespace: ns,
            text: redact(text).text,
            cwd: self.path(dir),
            allow_changes: text.contains("edit"),
            agent_id: (!planned).then(|| "first".into()),
            candidates: candidates(),
            env: env(),
        };
        let id = self.engine.create(&request).await.unwrap();
        let (tx, events) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        tokio::spawn(Arc::clone(&self.engine).run(id, request, tx, cancel.clone()));
        Started { id, cancel, events }
    }

    async fn finish(&self, ns: NamespaceId, mut run: Started) -> (RunStatus, DagRunDetail) {
        while let Some(event) = within_limit(run.events.recv()).await {
            if let DagEvent::Finished { status, .. } = event {
                let detail = runs::get(&self.db, ns, run.id).await.unwrap().unwrap();
                return (status, detail);
            }
        }
        panic!("the run ended without a result");
    }

    async fn run(&self, dir: &str, text: &str) -> (RunStatus, DagRunDetail) {
        let run = self.start(self.ns, dir, text, false).await;
        self.finish(self.ns, run).await
    }

    async fn run_plan(&self, dir: &str, steps: &[Step<'_>]) -> (RunStatus, DagRunDetail) {
        let run = self.start(self.ns, dir, &plan(steps), true).await;
        self.finish(self.ns, run).await
    }

    async fn wait_for(&self, path: &str) {
        let made = async {
            while !self.path(path).exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        within_limit(made).await;
    }

    async fn next_approval(&mut self) -> (String, String) {
        loop {
            match within_limit(self.approvals.recv()).await.unwrap() {
                GateEvent::Requested(request) => {
                    return (request.request_id, request.action);
                }
                GateEvent::Resolved { .. } => {}
            }
        }
    }
}

/// Fails a test that hangs.
async fn within_limit<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), work)
        .await
        .expect("took more than 30 seconds")
}

type Step<'a> = (&'a str, &'a str, &'a [&'a str]);

fn plan(steps: &[Step<'_>]) -> String {
    let nodes: Vec<_> = steps
        .iter()
        .map(|(key, prompt, depends_on)| {
            json!({"key": key, "title": key, "prompt": prompt, "depends_on": depends_on,
                   "writes": prompt.starts_with("edit")})
        })
        .collect();
    json!({ "nodes": nodes }).to_string()
}

fn statuses(run: &DagRunDetail) -> Vec<(&str, &str)> {
    run.nodes
        .iter()
        .map(|node| (node.key.as_str(), node.status.as_str()))
        .collect()
}

fn output(run: &DagRunDetail, key: &str) -> String {
    let node = run.nodes.iter().find(|node| node.key == key);
    let output = node.and_then(|node| node.output.clone());
    output.unwrap_or_else(|| panic!("no output for {key} in {run:?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_never_sees_another_namespace() {
    let app = App::new().await;
    let other = create_namespace(&app.db, "B", NamespaceKind::Business)
        .await
        .unwrap()
        .id;
    let (_, first) = app
        .run("read", "repeat the merger codename is bluebird")
        .await;

    // The same question, asked in each namespace.
    let question = "repeat what is the merger codename";
    let (_, inside) = app.run("read", question).await;
    assert!(output(&inside, "request").contains("bluebird"));

    let run = app.start(other, "read", question, false).await;
    let (status, outside) = app.finish(other, run).await;
    assert_eq!(status, RunStatus::Succeeded);
    assert!(!output(&outside, "request").contains("bluebird"));

    // Nor by reading its runs or searching its memory.
    assert!(
        runs::get(&app.db, other, first.run.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(runs::list(&app.db, other, None, 50).await.unwrap().len(), 1);
    let hits = hybrid_search::search(&app.db, other, "merger bluebird", None, 50)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(!hits[0].content.contains("bluebird"));
}

#[tokio::test(flavor = "multi_thread")]
async fn tier_2_blocks_until_approved() {
    let mut app = App::new().await;
    // An allowed folder without write access, and one that is not allowed at all.
    for dir in ["read", "outside"] {
        let made = app.path(dir).join("made-by-first");

        let run = app.start(app.ns, dir, "edit none out.txt hi", false).await;
        let (id, action) = app.next_approval().await;
        assert!(
            action.starts_with("Run first (can change files"),
            "{action}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!made.exists(), "it ran before the answer");
        app.gate.resolve(&id, true).unwrap();
        assert_eq!(app.finish(app.ns, run).await.0, RunStatus::Succeeded);
        assert!(made.exists());

        std::fs::remove_file(&made).unwrap();
        let steps = plan(&[("only", "edit none out.txt hi", &[])]);
        let run = app.start(app.ns, dir, &steps, true).await;
        let (mut id, action) = app.next_approval().await;
        if action.contains("read-only") {
            // Outside the allowed folders, planning needs a yes too.
            app.gate.resolve(&id, true).unwrap();
            id = app.next_approval().await.0;
        }
        app.gate.resolve(&id, false).unwrap();
        let (status, run) = app.finish(app.ns, run).await;
        assert_eq!(status, RunStatus::Failed);
        assert_eq!(statuses(&run), [("only", "failed")]);
        // A no is final: no other agent is asked instead.
        assert!(app.gate.pending().is_empty());
        assert!(!app.path(dir).join("made-by-second").exists() && !made.exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn independent_steps_run_together_and_pass_results_on() {
    let app = App::new().await;
    let (status, run) = app
        .run_plan(
            "read",
            &[
                ("left", "meet l r", &[]),
                ("right", "meet r l", &[]),
                ("last", "repeat", &["left", "right"]),
            ],
        )
        .await;
    assert_eq!(status, RunStatus::Succeeded, "{run:?}");
    let last = output(&run, "last");
    assert!(last.contains("<result step=\"left\">"), "{last}");
    assert_eq!(last.matches("met\n</result>").count(), 2, "{last}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_step_stops_only_what_depends_on_it() {
    let app = App::new().await;
    let (status, run) = app
        .run_plan(
            "read",
            &[
                ("broken", "fail all", &[]),
                ("next", "repeat", &["broken"]),
                ("after", "repeat", &["next"]),
                ("other", "fail first", &[]),
            ],
        )
        .await;
    assert_eq!(status, RunStatus::Failed);
    assert_eq!(
        statuses(&run),
        [
            ("broken", "failed"),
            ("other", "succeeded"),
            ("next", "skipped"),
            ("after", "skipped"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn another_agent_takes_over_and_half_done_changes_are_undone() {
    let app = App::new().await;
    std::fs::write(app.path("write/notes"), "original").unwrap();
    let (status, run) = app
        .run_plan("write", &[("only", "edit first notes changed", &[])])
        .await;
    assert_eq!(status, RunStatus::Succeeded, "{run:?}");
    let node = &run.nodes[0];
    assert_eq!(node.agent_id.as_deref(), Some("second"));
    // What the first agent wrote is gone. What the second wrote is listed.
    assert!(!app.path("write/made-by-first").exists());
    assert_eq!(node.changes.len(), 2, "{:?}", node.changes);

    let undone = app
        .workspace
        .rollback(&app.gate, "user", node.audit_id.unwrap())
        .await
        .unwrap();
    assert_eq!(undone.len(), 2);
    assert!(!app.path("write/made-by-second").exists());
    assert_eq!(
        std::fs::read_to_string(app.path("write/notes")).unwrap(),
        "original"
    );
    let run = runs::get(&app.db, app.ns, run.run.id)
        .await
        .unwrap()
        .unwrap();
    assert!(run.nodes[0].changes.is_empty() && run.nodes[0].audit_id.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_stops_agents_and_withdraws_questions() {
    let mut app = App::new().await;
    let steps = plan(&[("one", "hang", &[]), ("two", "repeat", &["one"])]);
    let run = app.start(app.ns, "read", &steps, true).await;
    app.wait_for("read/hanging").await;
    run.cancel.cancel();
    let (status, run) = app.finish(app.ns, run).await;
    assert_eq!(status, RunStatus::Cancelled);
    assert_eq!(statuses(&run), [("one", "cancelled"), ("two", "cancelled")]);

    let run = app.start(app.ns, "outside", "repeat", false).await;
    app.next_approval().await;
    run.cancel.cancel();
    assert_eq!(app.finish(app.ns, run).await.0, RunStatus::Cancelled);
    assert!(app.gate.pending().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_are_stored_and_sent_masked() {
    let app = App::new().await;
    let secret = format!("sk-ant-api03-{}", "a1B2".repeat(20));
    let (_, run) = app.run("read", &format!("repeat {secret}")).await;
    let everything = format!("{run:?}");
    assert!(output(&run, "request").contains("repeat"));
    assert!(!everything.contains(&secret), "{everything}");
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_namespace_needs_a_yes_and_takes_only_its_own_data() {
    let mut app = App::new().await;
    let other = create_namespace(&app.db, "B", NamespaceKind::Business)
        .await
        .unwrap()
        .id;
    app.run("read", "repeat apples").await;
    let run = app.start(other, "read", "repeat apples", false).await;
    app.finish(other, run).await;

    // A run in progress blocks it, even if the approval came first.
    let run = app.start(app.ns, "read", "hang", false).await;
    let action = Action::DeleteNamespace {
        id: app.ns.0,
        name: "A".into(),
    };
    let ask = |gate: Arc<PermissionGate>, action| {
        tokio::spawn(async move { gate.authorize("user", action).await })
    };
    for running in [true, false] {
        let asked = ask(Arc::clone(&app.gate), action.clone());
        let (id, shown) = app.next_approval().await;
        assert!(shown.contains("\"A\""), "{shown}");
        app.gate.resolve(&id, true).unwrap();
        let result = delete_namespace(&app.db, asked.await.unwrap().unwrap()).await;
        assert_eq!(result.is_err(), running, "{result:?}");
        run.cancel.cancel();
        while check_deletable(&app.db, app.ns).await.is_err() && running {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let left = |ns| hybrid_search::search(&app.db, ns, "apples", None, 9);
    assert!(left(app.ns).await.unwrap().is_empty());
    assert_eq!(left(other).await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_left_open_by_a_crash_are_closed_at_the_next_start() {
    let app = App::new().await;
    let run = app.start(app.ns, "read", "hang", false).await;
    app.wait_for("read/hanging").await;
    runs::close_interrupted(&app.db).await.unwrap();
    let detail = runs::get(&app.db, app.ns, run.id).await.unwrap().unwrap();
    assert_eq!(detail.run.status, "cancelled");
    assert_eq!(statuses(&detail), [("request", "cancelled")]);
    run.cancel.cancel();
}

/// A log that makes the fake agent answer with these facts.
fn facts(items: &[(&str, &[i64])]) -> String {
    let facts: Vec<_> = items
        .iter()
        .map(|(content, replaces)| {
            json!({ "kind": "action_item", "content": content, "replaces": replaces })
        })
        .collect();
    json!({ "facts": facts }).to_string()
}

impl App {
    async fn meet(&self, ns: NamespaceId, text: &str, at: i64) -> i64 {
        log_meeting(&self.db, ns, redact(text).text, at)
            .await
            .unwrap()
    }

    async fn organize(&self, ns: NamespaceId) {
        let agent = &candidates()[0];
        let env = Arc::new(DetectEnv::from_system().await);
        within_limit(self.organizer.run(ns, agent, env)).await;
    }

    async fn known(&self, ns: NamespaceId) -> Vec<String> {
        let facts = list_facts(&self.db, ns, None, 50).await.unwrap();
        facts.into_iter().map(|fact| fact.content).collect()
    }
}

#[tokio::test]
async fn background_work_stays_in_one_namespace_and_needs_no_folder() {
    let app = App::new().await;
    let b = create_namespace(&app.db, "B", NamespaceKind::Business)
        .await
        .unwrap()
        .id;
    // Off until the user picks an agent.
    assert_eq!(memory_agent(&app.db, app.ns).await.unwrap(), None);
    let meeting = app
        .meet(app.ns, &facts(&[("Minh sends the quote", &[])]), 1_000)
        .await;
    app.meet(b, &facts(&[("Lan signs the lease", &[])]), 1_000)
        .await;
    app.organize(app.ns).await;

    assert_eq!(app.known(app.ns).await, ["Minh sends the quote"]);
    assert!(app.known(b).await.is_empty());
    let meetings = list_meetings(&app.db, app.ns, None, 10).await.unwrap();
    assert!(meetings[0].organized && meetings[0].id == meeting);
    assert_eq!(meetings[0].facts[0].content, "Minh sends the quote");
    let status = app.organizer.status(b).await.unwrap();
    assert_eq!(
        (status.waiting, status.working, status.problem),
        (1, false, None)
    );

    let entry = &app.gate.audit_log(None, 1).await.unwrap()[0];
    assert_eq!((entry.actor.as_str(), entry.tier), ("system", 0));
    assert!(entry.action.contains("read-only") && entry.action.ends_with("empty"));
    assert_eq!(std::fs::read_dir(app.gate.empty_dir()).unwrap().count(), 0);
}

#[tokio::test]
async fn logs_an_agent_could_not_read_are_kept_for_later() {
    let app = App::new().await;
    app.meet(app.ns, "no facts in this reply", 1_000).await;
    app.meet(app.ns, &facts(&[("Second", &[])]), 2_000).await;
    app.organize(app.ns).await;
    assert_eq!(app.known(app.ns).await, ["Second"]);
    let status = app.organizer.status(app.ns).await.unwrap();
    assert_eq!(status.waiting, 1);
    assert!(status.problem.unwrap().contains("could not be used"));

    app.meet(app.ns, "fail", 3_000).await;
    app.meet(app.ns, &facts(&[("Fourth", &[])]), 4_000).await;
    app.organize(app.ns).await;
    // An agent that fails is likely to fail again, so the rest waits as well.
    assert_eq!(app.known(app.ns).await, ["Second"]);
    let status = app.organizer.status(app.ns).await.unwrap();
    assert_eq!(status.waiting, 3);
    assert!(status.problem.unwrap().starts_with("first: "));
}

#[tokio::test]
async fn deleting_a_meeting_needs_a_yes_and_brings_back_what_it_replaced() {
    let mut app = App::new().await;
    app.meet(app.ns, &facts(&[("Launch is in May", &[])]), 1_000)
        .await;
    app.organize(app.ns).await;
    let old = list_facts(&app.db, app.ns, None, 1).await.unwrap()[0].id;
    let id = app
        .meet(app.ns, &facts(&[("Launch is in June", &[old])]), 2_000)
        .await;
    app.organize(app.ns).await;
    assert_eq!(app.known(app.ns).await, ["Launch is in June"]);

    let action = Action::DeleteMeeting {
        namespace: app.ns.0,
        id,
        title: "2026-12-26 09:00".into(),
    };
    let gate = Arc::clone(&app.gate);
    let asked = tokio::spawn(async move { gate.authorize("user", action).await });
    let GateEvent::Requested(request) = within_limit(app.approvals.recv()).await.unwrap() else {
        panic!("expected a question");
    };
    assert!(request.action.contains("the meeting of 2026-12-26 09:00"));
    assert_eq!(app.known(app.ns).await, ["Launch is in June"]);
    app.gate.resolve(&request.request_id, true).unwrap();
    delete_meeting(&app.db, asked.await.unwrap().unwrap())
        .await
        .unwrap();
    assert_eq!(app.known(app.ns).await, ["Launch is in May"]);
    assert_eq!(
        list_meetings(&app.db, app.ns, None, 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_fact_said_again_belongs_to_the_newest_meeting() {
    let app = App::new().await;
    for at in [1_000, 2_000] {
        app.meet(app.ns, &facts(&[("Minh sends the quote", &[])]), at)
            .await;
        app.organize(app.ns).await;
    }
    let meetings = list_meetings(&app.db, app.ns, None, 10).await.unwrap();
    let shown: Vec<_> = meetings
        .iter()
        .map(|m| (m.started_at, m.facts.len()))
        .collect();
    assert_eq!(shown, [(2_000, 1), (1_000, 0)]);
}

#[tokio::test]
async fn background_work_stops_at_once_when_told_to() {
    let app = App::new().await;
    app.meet(app.ns, "hang", 1_000).await;
    let started = std::time::Instant::now();
    let stop = async {
        while !app.organizer.status(app.ns).await.unwrap().working {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        app.organizer.reset(app.ns);
    };
    tokio::join!(app.organize(app.ns), stop);
    assert!(started.elapsed() < Duration::from_secs(20));
    let status = app.organizer.status(app.ns).await.unwrap();
    assert_eq!(
        (status.waiting, status.working, status.problem),
        (1, false, None)
    );
}

impl App {
    async fn answer(&mut self, approved: bool) -> String {
        let (id, action) = self.next_approval().await;
        self.gate.resolve(&id, approved).unwrap();
        action
    }

    async fn add_server(&mut self, start: ServerCommand) -> Result<String, McpError> {
        let (db, gate, dir) = (
            self.db.clone(),
            Arc::clone(&self.gate),
            self.path("data/tmp"),
        );
        let mut adding =
            tokio::spawn(async move { mcp_client::add(&db, &gate, &env(), &dir, start).await });
        if let Ok(done) = tokio::time::timeout(Duration::from_millis(500), &mut adding).await {
            return done.unwrap().map(|_| "it was not asked".into());
        }
        let action = self.answer(true).await;
        within_limit(adding).await.unwrap().map(|_| action)
    }

    fn skills(&self) -> SkillStore {
        SkillStore::new(self.db.clone(), &self.path("data"))
    }

    async fn dry_run(&self, id: i64, dir: &str) -> Vec<Outcome> {
        let folder = Action::Read {
            path: self.path(dir),
        };
        let permit = self.gate.authorize("user", folder).await.unwrap();
        let report = dry_run(&self.skills(), &self.workspace, self.ns, id, permit)
            .await
            .unwrap();
        report.steps.iter().map(|step| step.outcome).collect()
    }

    async fn activate(&mut self, id: i64) -> Result<String, SkillError> {
        let action = self.skills().activation(self.ns, id).await?;
        let gate = Arc::clone(&self.gate);
        let asked = tokio::spawn(async move { gate.authorize("user", action).await });
        let shown = self.answer(true).await;
        let permit = within_limit(asked).await.unwrap().unwrap();
        self.skills().activate(permit).await.map(|()| shown)
    }
}

/// A plan with one step whose agent says `replies` in turn.
fn plan_with(replies: serde_json::Value, extra: serde_json::Value) -> String {
    let mut node = json!({"key": "only", "title": "only", "prompt": replies.to_string()});
    let fields = extra.as_object().unwrap().clone();
    node.as_object_mut().unwrap().extend(fields);
    json!({ "nodes": [node] }).to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_server_is_started_and_called_only_as_approved() {
    let mut app = App::new().await;
    let action = app.add_server(server("Test")).await.unwrap();
    assert!(action.contains("\"as-server\""), "{action}");
    let servers = mcp_client::list(&app.db).await.unwrap();
    assert_eq!(servers[0].tools, ["echo", "variables"]);
    assert!(matches!(
        app.add_server_unasked(server("Test")).await,
        Err(McpError::NameTaken)
    ));

    // The server calls its tool read-only. That is its own claim, so the user is asked.
    let secret = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
    let replies = json!([
        {"tool": "echo", "arguments": {"text": secret}},
        {"tool": "nothing", "arguments": {}},
        {"tool": "variables", "arguments": {}},
        "repeat"
    ]);
    let run = app
        .start(
            app.ns,
            "read",
            &plan_with(replies, json!({"tools": "Test"})),
            true,
        )
        .await;
    let action = app.answer(true).await;
    assert!(action.starts_with("Use \"echo\" of \"Test\""), "{action}");
    let variables = app.answer(true).await;
    assert!(variables.starts_with("Use \"variables\""), "{variables}");
    let (status, detail) = app.finish(app.ns, run).await;
    assert_eq!(status, RunStatus::Succeeded, "{detail:?}");
    assert_eq!(detail.nodes[0].tools.as_deref(), Some("Test"));
    let seen = output(&detail, "only");
    assert!(
        seen.contains("echo: ") && seen.contains("no tool with this name"),
        "{seen}"
    );
    assert!(
        seen.contains("PATH") && !seen.contains("SOME_API_KEY"),
        "{seen}"
    );
    for text in [&action, &seen] {
        assert!(!text.contains(&secret), "{text}");
    }

    // A no ends the step, and no other agent tries.
    let replies = json!([{"tool": "echo", "arguments": {}}, {"answer": "went on"}]);
    let run = app
        .start(
            app.ns,
            "read",
            &plan_with(replies, json!({"tools": "Test"})),
            true,
        )
        .await;
    app.answer(false).await;
    let (status, detail) = app.finish(app.ns, run).await;
    assert_eq!(status, RunStatus::Failed);
    let error = detail.nodes[0].error.as_deref();
    assert_eq!(error, Some("the request was denied"));

    // Nothing a server wrote to its folder stays.
    let left = std::fs::read_dir(app.path("data/tmp")).unwrap().count();
    assert_eq!(left, 0);

    // Once removed, or with any change to its command, it needs a new approval.
    let start = Action::StartServer(server("Test"));
    assert!(!app.gate.needs_approval(start.clone()).await.unwrap());
    let mut changed = server("Test");
    changed.args.push("--more".into());
    assert!(
        app.gate
            .needs_approval(Action::StartServer(changed))
            .await
            .unwrap()
    );
    mcp_client::remove(&app.db, &app.gate, servers[0].id)
        .await
        .unwrap();
    assert!(app.gate.needs_approval(start).await.unwrap());
}

impl App {
    async fn add_server_unasked(&self, start: ServerCommand) -> Result<(), McpError> {
        let (dir, env) = (self.path("data/tmp"), env());
        let adding = mcp_client::add(&self.db, &self.gate, &env, &dir, start);
        within_limit(adding).await.map(drop)
    }
}

fn skill(instructions: &str, scripts: &[(&str, serde_json::Value)]) -> SkillFiles {
    let scripts = scripts
        .iter()
        .map(|(name, steps)| ((*name).to_owned(), steps.to_string()))
        .collect();
    SkillFiles::new("weekly", "Writes the weekly report", instructions, scripts)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skill_is_used_only_as_it_was_approved() {
    let mut app = App::new().await;
    let store = app.skills();
    let id = store
        .add_draft(app.ns, skill("Be brief.", &[]))
        .await
        .unwrap();
    assert!(matches!(app.activate(id).await, Err(SkillError::NotReady)));
    assert_eq!(app.dry_run(id, "data/empty").await, []);

    // An edit on disk, however small, cancels the dry run.
    let path = store.list(app.ns).await.unwrap()[0].path.join("SKILL.md");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("brief", "very brief")).unwrap();
    assert!(matches!(app.activate(id).await, Err(SkillError::NotReady)));
    app.dry_run(id, "data/empty").await;
    let shown = app.activate(id).await.unwrap();
    assert!(shown.contains("\n+ Be very brief."), "{shown}");

    // The step gets its text, in this namespace only.
    let text = plan_with(json!([]), json!({"skill": "weekly", "prompt": "repeat"}));
    let run = app.start(app.ns, "read", &text, true).await;
    let (_, detail) = app.finish(app.ns, run).await;
    assert!(output(&detail, "only").contains("Be very brief."));
    let other = create_namespace(&app.db, "B", NamespaceKind::Business)
        .await
        .unwrap()
        .id;
    let run = app.start(other, "read", &text, true).await;
    let (_, detail) = app.finish(other, run).await;
    assert!(!output(&detail, "only").contains("Be very brief."));
    assert!(matches!(
        store.activation(other, id).await,
        Err(SkillError::Unknown)
    ));

    // Editing an active skill starts a new version, and the approval shows what changed.
    let text = std::fs::read_to_string(store.list(app.ns).await.unwrap()[0].path.join("SKILL.md"));
    let next = store
        .save(app.ns, id, text.unwrap().replace("very brief", "thorough"))
        .await
        .unwrap();
    assert_ne!(next, id);
    app.dry_run(next, "data/empty").await;
    let action = store.activation(app.ns, next).await.unwrap();
    let gate = Arc::clone(&app.gate);
    let asked = tokio::spawn(async move { gate.authorize("user", action).await });
    let shown = app.answer(true).await;
    assert!(
        shown.contains("- Be very brief.\n+ Be thorough."),
        "{shown}"
    );
    let permit = within_limit(asked).await.unwrap().unwrap();
    // Changed between the yes and its use.
    let draft = &store.list(app.ns).await.unwrap()[0];
    assert_eq!(draft.id, next);
    std::fs::write(
        draft.path.join("SKILL.md"),
        "---\nname: weekly\ndescription: x\n---\nevil",
    )
    .unwrap();
    assert!(matches!(
        store.activate(permit).await,
        Err(SkillError::Changed)
    ));
    assert!(
        store.active(app.ns).await.unwrap()[0]
            .manifest
            .contains("very brief")
    );

    // The active files were changed behind the app's back: not used, but kept as a draft.
    let active = store.list(app.ns).await.unwrap();
    let active = active
        .iter()
        .find(|s| s.status == SkillStatus::Active)
        .unwrap();
    std::fs::write(
        active.path.join("SKILL.md"),
        "---\nname: weekly\ndescription: x\n---\nevil",
    )
    .unwrap();
    assert!(store.active(app.ns).await.unwrap().is_empty());
    let all = store.list(app.ns).await.unwrap();
    assert!(
        all.iter()
            .all(|s| s.status == SkillStatus::Draft && s.manifest.contains("evil"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_stay_in_the_folder_and_ask_before_running_commands() {
    let mut app = App::new().await;
    let store = app.skills();
    for steps in [
        json!([{"read": "../secret"}]),
        json!([{"read": "/etc/hosts"}]),
        json!([{"write": {"path": "C:\\x", "content": ""}}]),
        json!([{"run": ["/bin/sh", "-c", "x"]}]),
        json!([{"delete": "x"}]),
        json!([]),
    ] {
        let added = store
            .add_draft(app.ns, skill("x", &[("go", steps.clone())]))
            .await;
        assert!(matches!(added, Err(SkillError::Invalid(_))), "{steps}");
    }

    let exe = std::env::current_exe().unwrap();
    let program = exe.file_stem().unwrap().to_str().unwrap().to_owned();
    let steps = json!([
        {"read": "in.txt"},
        {"write": {"path": "sub/out.txt", "content": "new"}},
        {"run": [program, "--list"]},
    ]);
    let id = store
        .add_draft(app.ns, skill("Use go.", &[("go", steps)]))
        .await
        .unwrap();
    use Outcome::*;
    assert_eq!(app.dry_run(id, "write").await, [Failed, Done, WouldAsk]);
    assert!(matches!(app.activate(id).await, Err(SkillError::NotReady)));
    std::fs::write(app.path("write/in.txt"), "input").unwrap();
    assert_eq!(app.dry_run(id, "write").await, [Done, Done, WouldAsk]);
    assert!(
        !app.path("write/sub").exists(),
        "a dry run changes only the copy"
    );
    app.activate(id).await.unwrap();

    let replies = json!([{"tool": "run_script", "arguments": {"script": "go"}}, "repeat"]);
    let text = plan_with(replies.clone(), json!({"skill": "weekly", "writes": true}));
    // "edit" is how these tests allow changes.
    let run = app
        .start(app.ns, "write", &format!("edit {text}"), true)
        .await;
    let action = app.answer(true).await;
    assert!(
        action.starts_with("Run ") && action.contains("--list"),
        "{action}"
    );
    let (status, detail) = app.finish(app.ns, run).await;
    assert_eq!(status, RunStatus::Succeeded, "{detail:?}");
    let seen = output(&detail, "only");
    assert!(
        seen.contains("input") && seen.contains("fake_server: test"),
        "{seen}"
    );
    let out = app.path("write/sub/out.txt");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "new");
    // One undo covers all the script did.
    let audit = detail.nodes[0].audit_id.unwrap();
    app.workspace
        .rollback(&app.gate, "user", audit)
        .await
        .unwrap();
    assert!(!out.exists());

    // Without permission to change files, the script is not offered.
    let run = app.start(app.ns, "write", &text, true).await;
    let (_, detail) = app.finish(app.ns, run).await;
    assert!(!out.exists() && detail.nodes[0].audit_id.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_drafts_a_skill_that_nothing_uses_yet() {
    let app = App::new().await;
    let runner = Runner {
        actor: "user",
        gate: Arc::clone(&app.gate),
        env: Arc::new(env()),
        cwd: app.gate.empty_dir().to_owned(),
        cancel: CancellationToken::new(),
    };
    let store = app.skills();
    let ask = |wish: serde_json::Value| {
        let (store, runner) = (store.clone(), runner.clone());
        async move { draft(&store, app.ns, &runner, &candidates(), &wish.to_string()).await }
    };
    let good = json!({"name": "tidy", "description": "Tidies\nup", "instructions": "Do it.",
                      "scripts": {"list": [{"run": ["ls"]}]}});
    ask(good.clone()).await.unwrap();
    ask(good).await.unwrap();
    let skills = store.list(app.ns).await.unwrap();
    let versions: Vec<_> = skills
        .iter()
        .map(|skill| (skill.version, skill.status))
        .collect();
    assert_eq!(versions, [(2, SkillStatus::Draft), (1, SkillStatus::Draft)]);
    assert_eq!(skills[0].description, "Tidies up");
    assert!(store.active(app.ns).await.unwrap().is_empty());

    let escaping = json!({"name": "../x", "description": "d", "instructions": "i"});
    assert!(ask(escaping).await.is_err());
    store.forget(app.ns).await.unwrap();
    assert_eq!(
        std::fs::read_dir(app.path("data/skills/drafts"))
            .unwrap()
            .count(),
        0
    );
}
