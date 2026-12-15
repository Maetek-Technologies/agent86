//! End-to-end tests of `agent86 schedule run|list|show` against the local mock
//! provider (beyond Python; docs/scheduling.md, 1.5.0 slice 2).

#[path = "../crates/agent86-core/tests/support/mod.rs"]
mod support;

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};
use support::{sse_text, sse_tool_calls, MockServer};

const TEST_KEY: &str = "sk-test-0123456789abcdefghij";

/// An isolated home and workspace. The mock provider is configured in the
/// user's file, so the workspace has no project file unless a test writes one.
struct Home {
    root: PathBuf,
}

impl Home {
    fn new(name: &str, server: &MockServer) -> Self {
        let root =
            std::env::temp_dir().join(format!("agent86-sched-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home").join(".agent86")).unwrap();
        std::fs::create_dir_all(root.join("project")).unwrap();
        std::fs::write(
            root.join("home").join(".agent86").join("config.toml"),
            format!(
                "[memory]\nembeddings = \"hash:256\"\n\n[model]\ndefault = \"mock:test/model\"\n\n\
                 [providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\n",
                server.base_url
            ),
        )
        .unwrap();
        Self { root }
    }

    fn agent86_dir(&self) -> PathBuf {
        self.root.join("home").join(".agent86")
    }

    fn project(&self) -> PathBuf {
        // Canonical, as a session's own workspace would be.
        std::fs::canonicalize(self.root.join("project")).unwrap()
    }

    fn store(&self) -> PathBuf {
        self.agent86_dir().join("schedule.json")
    }

    /// Write one job, as a hand-edited store would hold it, with `extra` fields
    /// over the defaults.
    fn write_job(&self, extra: Value) {
        let mut job = json!({
            "id": "job-0000abcd",
            "task": "Say hello",
            "schedule": {"kind": "every", "every_s": 3600},
            "workspace": self.project(),
            "project": {"state": "none"},
            "created_at": "2026-12-14T10:00:00Z",
            "created_by": {"by": "user"},
            "next_fire": "2030-01-01T00:00:00Z",
        });
        for (key, value) in extra.as_object().unwrap() {
            job[key] = value.clone();
        }
        let store = json!({"version": 1, "jobs": [job]});
        std::fs::write(self.store(), serde_json::to_string_pretty(&store).unwrap()).unwrap();
    }

    fn job(&self) -> Value {
        let store: Value =
            serde_json::from_str(&std::fs::read_to_string(self.store()).unwrap()).unwrap();
        store["jobs"][0].clone()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent86"));
        // Run from somewhere else: a job uses its own workspace, not the caller's.
        command
            .args(args)
            .current_dir(&self.root)
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("AGENT86_TEST_MOCK_KEY", TEST_KEY)
            .env_remove("AGENT86_MODEL")
            .env_remove("AGENT86_SANDBOX")
            .env_remove("AGENT86_APPROVAL")
            .env_remove("AGENT86_TRUST_PROJECT")
            .env_remove("AGENT86_RUN_OUTPUT")
            .env_remove("HF_HUB_CACHE")
            .env_remove("HF_HOME")
            .env_remove("HF_ENDPOINT")
            .env("HF_HUB_OFFLINE", "1");
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        let mut command = self.command(args);
        tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap()
    }

    fn trace_kinds(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.agent86_dir().join("traces").join("trace.jsonl"))
            .unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["kind"] == "job_run")
            .collect()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test]
async fn a_job_runs_in_a_fresh_session_and_its_run_is_recorded() {
    let server = MockServer::start(vec![sse_text("Hello from the job.", "stop")]).await;
    let home = Home::new("ok", &server);
    home.write_job(json!({}));

    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout).trim(), "Hello from the job.");
    assert!(text(&output.stderr).contains("job job-0000abcd: ok (session "));

    // The task was the turn's goal.
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].body.to_string().contains("Say hello"));

    let job = home.job();
    let run = &job["last_run"];
    assert_eq!(run["status"], "ok");
    assert_eq!(run["output"], "Hello from the job.");
    assert!(
        run.get("pid").is_none(),
        "the pid is only kept while running"
    );
    assert!(run["ended_at"].is_string());
    assert_eq!(job["run_count"], 1);
    // A manual run leaves the schedule alone.
    assert_eq!(job["next_fire"], "2030-01-01T00:00:00Z");

    // The run is an ordinary session in the memory database.
    let session_id = run["session_id"].as_str().unwrap();
    let store =
        agent86::session::SessionStore::open(&home.agent86_dir().join("memory.db")).unwrap();
    let saved = store.load(session_id).unwrap().expect("the run's session");
    assert!(saved
        .messages
        .iter()
        .any(|m| m.content.contains("Say hello")));

    let events = home.trace_kinds();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["job_id"], "job-0000abcd");
    assert_eq!(events[0]["status"], "ok");
    assert_eq!(events[0]["session"], session_id);

    let listed = home.run(&["schedule", "list"]).await;
    let listed = text(&listed.stdout);
    assert!(listed.contains("job-0000abcd"), "{listed}");
    assert!(listed.contains("last ok"), "{listed}");
    let shown = home.run(&["schedule", "show", "job-0000abcd"]).await;
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown["last_run"]["status"], "ok");
}

#[tokio::test]
async fn under_ask_a_side_effect_is_declined_with_nobody_to_ask() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[(
            "a",
            "write_file",
            r#"{"path":"out.txt","content":"written"}"#,
        )]),
        sse_text("Could not write.", "stop"),
    ])
    .await;
    let home = Home::new("ask", &server);
    home.write_job(json!({"approval": "ask"}));
    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!home.project().join("out.txt").exists());
    assert_eq!(home.job()["last_run"]["status"], "ok");
}

#[tokio::test]
async fn under_auto_a_side_effect_runs() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[(
            "a",
            "write_file",
            r#"{"path":"out.txt","content":"written"}"#,
        )]),
        sse_text("Wrote it.", "stop"),
    ])
    .await;
    let home = Home::new("auto", &server);
    home.write_job(json!({"approval": "auto"}));
    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        std::fs::read_to_string(home.project().join("out.txt")).unwrap(),
        "written"
    );
}

#[tokio::test]
async fn a_tool_allowlist_keeps_other_tools_away() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[(
            "a",
            "write_file",
            r#"{"path":"out.txt","content":"written"}"#,
        )]),
        sse_text("Refused.", "stop"),
    ])
    .await;
    let home = Home::new("tools", &server);
    home.write_job(json!({"approval": "auto", "tools": ["read_file", "list_dir"]}));
    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!home.project().join("out.txt").exists());
    // Only the allowed tools were offered.
    let body = server.requests()[0].body.clone();
    let mut offered: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    offered.sort_unstable();
    assert_eq!(offered, ["list_dir", "read_file"]);
}

#[tokio::test]
async fn a_changed_project_file_fails_the_run_before_any_model_call() {
    let server = MockServer::start(vec![sse_text("never", "stop")]).await;
    let home = Home::new("trust", &server);
    home.write_job(json!({}));
    // A project file that needs trust appears after the job was created.
    std::fs::create_dir_all(home.project().join(".agent86")).unwrap();
    std::fs::write(
        home.project().join(".agent86").join("config.toml"),
        "[sandbox]\nmode = \"none\"\n",
    )
    .unwrap();
    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert_eq!(output.status.code(), Some(1));
    let stderr = text(&output.stderr);
    assert!(stderr.contains("job job-0000abcd: failed"), "{stderr}");
    assert!(
        stderr.contains("configuration changed since this job was created"),
        "{stderr}"
    );
    assert!(server.requests().is_empty());
    let run = &home.job()["last_run"];
    assert_eq!(run["status"], "failed");
    assert!(run["output"]
        .as_str()
        .unwrap()
        .contains(&agent86::tools::display_path(&home.project())));
}

#[tokio::test]
async fn a_missing_workspace_fails_the_run() {
    let server = MockServer::start(vec![sse_text("never", "stop")]).await;
    let home = Home::new("gone", &server);
    home.write_job(json!({"workspace": home.root.join("gone")}));
    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("is gone"));
    assert_eq!(home.job()["last_run"]["status"], "failed");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_running_or_parked_job_is_not_started_again() {
    let server = MockServer::start(vec![sse_text("never", "stop")]).await;
    let home = Home::new("held", &server);
    for (status, says) in [
        ("running", "already running"),
        ("parked", "waiting for you"),
    ] {
        home.write_job(json!({"last_run": {
            "status": status,
            "session_id": "0123456789ab",
            "started_at": "2026-12-14T11:00:00Z",
        }}));
        let before = std::fs::read_to_string(home.store()).unwrap();
        let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
        assert_eq!(output.status.code(), Some(1));
        assert!(
            text(&output.stderr).contains(says),
            "{}",
            text(&output.stderr)
        );
        assert_eq!(std::fs::read_to_string(home.store()).unwrap(), before);
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn an_unknown_job_or_an_empty_store_says_so() {
    let server = MockServer::start(vec![]).await;
    let home = Home::new("unknown", &server);
    let listed = home.run(&["schedule", "list"]).await;
    assert!(listed.status.success());
    assert!(text(&listed.stderr).contains("no scheduled jobs"));
    let output = home.run(&["schedule", "run", "job-ffffffff"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("no scheduled job 'job-ffffffff'"));
    assert!(!home.store().exists(), "a refused run writes no store");
}
