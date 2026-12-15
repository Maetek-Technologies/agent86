//! End-to-end tests of `agent86 schedule run|list|show` against the local mock
//! provider (beyond Python; docs/scheduling.md, 1.5.0 slice 2).

#[path = "../crates/agent86-core/tests/support/mod.rs"]
mod support;

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};
use support::{sse_text, sse_tool_calls, MockServer, Reply};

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

    /// The job as stored, read again briefly if a writer is mid-rename (Windows
    /// can refuse a read then).
    fn job(&self) -> Value {
        for _ in 0..50 {
            let read = std::fs::read_to_string(self.store())
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok());
            if let Some(store) = read {
                return store["jobs"][0].clone();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("the store could not be read");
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
            // Notifications are recorded, never shown.
            .env(
                "AGENT86_NOTIFY_RECORD",
                self.root.join("notifications.jsonl"),
            )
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
        let command = self.command(args);
        output_of(command).await
    }

    /// `args` run from the job's workspace, as a user continuing its session would.
    async fn run_in_project(&self, args: &[&str]) -> Output {
        let mut command = self.command(args);
        command.current_dir(self.project());
        output_of(command).await
    }

    /// Replace the user's file's extra settings with `extra` (after the provider).
    fn add_user_config(&self, extra: &str) {
        let path = self.agent86_dir().join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        let base = text.split("\n# extra\n").next().unwrap().to_owned();
        std::fs::write(&path, format!("{base}\n# extra\n{extra}")).unwrap();
    }

    /// The notifications sent, as `(title, body)`, read from the recorded
    /// commands of this platform's notifier.
    fn notifications(&self) -> Vec<(String, String)> {
        std::fs::read_to_string(self.root.join("notifications.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let command: Value = serde_json::from_str(line).unwrap();
                let env = |key: &str| {
                    command["env"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|pair| pair[0] == key)
                        .map(|pair| pair[1].as_str().unwrap().to_owned())
                };
                let args = command["args"].as_array().unwrap();
                let arg =
                    |from_end: usize| args[args.len() - from_end].as_str().unwrap().to_owned();
                match command["program"].as_str().unwrap() {
                    "powershell" => (
                        env("AGENT86_NOTIFY_TITLE").unwrap(),
                        env("AGENT86_NOTIFY_BODY").unwrap(),
                    ),
                    _ => (arg(2), arg(1)),
                }
            })
            .collect()
    }

    /// The run log.
    fn log(&self) -> String {
        std::fs::read_to_string(self.agent86_dir().join("schedule.log")).unwrap_or_default()
    }

    /// The trace's events of `kind`.
    fn trace(&self, kind: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(self.agent86_dir().join("traces").join("trace.jsonl"))
            .unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["kind"] == kind)
            .collect()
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

/// Run `command` off the test's runtime, which the mock server needs.
async fn output_of(mut command: Command) -> Output {
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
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
    // A job cannot make jobs: a run is never offered the schedule tools.
    let offered = requests[0].body["tools"].to_string();
    assert!(offered.contains("read_file"), "{offered}");
    assert!(!offered.contains("schedule_"), "{offered}");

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

/// A job under `ask` whose one step reads the notes and writes `out.txt`, run
/// once: it parks (docs/scheduling.md decision 8).
async fn parked_job(name: &str, after: Vec<Reply>) -> (MockServer, Home, String) {
    let mut replies = vec![sse_tool_calls(&[
        ("a", "read_file", r#"{"path":"notes.txt"}"#),
        (
            "b",
            "write_file",
            r#"{"path":"out.txt","content":"written"}"#,
        ),
    ])];
    replies.extend(after);
    let server = MockServer::start(replies).await;
    let home = Home::new(name, &server);
    std::fs::write(home.project().join("notes.txt"), "remember the milk\n").unwrap();
    home.write_job(json!({"approval": "ask"}));
    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("job job-0000abcd: parked"), "{stderr}");
    assert!(stderr.contains("approve write_file?"), "{stderr}");
    assert!(
        stderr.contains("schedule continue job-0000abcd"),
        "{stderr}"
    );
    let session = home.job()["last_run"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    (server, home, session)
}

#[tokio::test]
async fn under_ask_a_run_parks_before_its_step_runs_and_waits_for_someone_to_ask() {
    let (server, home, session) = parked_job("ask", vec![sse_text("Wrote it.", "stop")]).await;
    assert_eq!(server.requests().len(), 1);
    assert!(!home.project().join("out.txt").exists());
    let job = home.job();
    assert_eq!(job["last_run"]["status"], "parked");
    let question = job["last_run"]["output"].as_str().unwrap();
    assert!(question.contains("out.txt"), "{question}");
    let traced: Vec<_> = home
        .trace_kinds()
        .iter()
        .map(|event| event["status"].clone())
        .collect();
    assert_eq!(traced, [json!("parked")]);

    let listed = text(&home.run(&["schedule", "list"]).await.stdout);
    assert!(listed.contains("last parked"), "{listed}");
    assert!(listed.contains("waiting: approve write_file?"), "{listed}");

    // Without a terminal, nobody can be asked: both continues are refused, and
    // nothing changes.
    let output = home.run(&["schedule", "continue", "job-0000abcd"]).await;
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr.contains("waiting for approval of write_file"),
        "{stderr}"
    );
    assert!(stderr.contains("at a terminal"), "{stderr}");
    let output = home
        .run_in_project(&["run", "--session", &session, "--continue"])
        .await;
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("waiting for approval of write_file"));
    assert_eq!(server.requests().len(), 1);
    assert_eq!(home.job()["last_run"]["status"], "parked");

    // Continued where nothing has to be asked (`--approval auto`), the parked
    // step runs, then the turn goes on.
    let output = home
        .run_in_project(&[
            "--approval",
            "auto",
            "run",
            "--session",
            &session,
            "--continue",
        ])
        .await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout).trim(), "Wrote it.");
    assert_eq!(
        std::fs::read_to_string(home.project().join("out.txt")).unwrap(),
        "written"
    );
    let sent = server.requests()[1].body["messages"].clone();
    let answered: Vec<&str> = sent
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["tool_call_id"].as_str())
        .collect();
    assert_eq!(answered, ["a", "b"]);
}

#[tokio::test]
async fn a_run_parked_too_long_expires_its_step_is_declined_and_the_job_fires_again() {
    let (server, home, session) = parked_job(
        "expire",
        vec![sse_text("Ran again.", "stop"), sse_text("Left it.", "stop")],
    )
    .await;
    // Parked 73 hours ago, and due.
    let mut store: Value =
        serde_json::from_str(&std::fs::read_to_string(home.store()).unwrap()).unwrap();
    store["jobs"][0]["last_run"]["ended_at"] = json!(at(-73 * 3600));
    store["jobs"][0]["next_fire"] = json!(at(-60));
    std::fs::write(home.store(), serde_json::to_string(&store).unwrap()).unwrap();

    let output = home.run(&["schedule", "tick"]).await;
    let stderr = text(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("parked run waited too long and expired"),
        "{stderr}"
    );
    let job = home.job();
    assert_eq!(job["run_count"], 2, "fired again once released");
    assert_eq!(job["last_run"]["status"], "ok");
    assert_ne!(job["last_run"]["session_id"], json!(session));
    assert!(!home.project().join("out.txt").exists());

    // The expired session's step was answered as declined, so it continues
    // without anyone to ask.
    let output = home
        .run_in_project(&["run", "--session", &session, "--continue"])
        .await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    let sent = server.requests().last().unwrap().body.to_string();
    assert!(
        sent.contains("parked for 72 hours with no answer"),
        "{sent}"
    );
    assert!(!home.project().join("out.txt").exists());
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

fn at(offset_s: i64) -> String {
    jiff::Timestamp::from_second(jiff::Timestamp::now().as_second() + offset_s)
        .unwrap()
        .to_string()
}

fn instant(text: &Value) -> jiff::Timestamp {
    text.as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn a_tick_runs_a_due_job_once_and_catches_up_past_now() {
    let server = MockServer::start(vec![sse_text("Ran.", "stop")]).await;
    let home = Home::new("tick", &server);
    // Five hours behind: one fire, not five.
    let missed = at(-5 * 3600 - 30);
    home.write_job(json!({"next_fire": missed}));

    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        text(&output.stderr).contains("job job-0000abcd: ok"),
        "{}",
        text(&output.stderr)
    );
    assert_eq!(server.requests().len(), 1);
    let job = home.job();
    assert_eq!(job["last_run"]["status"], "ok");
    let next = instant(&job["next_fire"]);
    let then = instant(&json!(missed));
    assert!(next > jiff::Timestamp::now(), "advanced past now: {next}");
    assert_eq!(
        (next.as_second() - then.as_second()) % 3600,
        0,
        "on the job's grid"
    );

    // Nothing is due now, so a second tick runs nothing.
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_held_run_lock_makes_a_tick_give_way_at_once() {
    let server = MockServer::start(vec![sse_text("never", "stop")]).await;
    let home = Home::new("busy", &server);
    home.write_job(json!({"next_fire": at(-60)}));
    let before = std::fs::read_to_string(home.store()).unwrap();
    // As a run in another process would hold it.
    let store = agent86::schedule::Scheduler::under_home(&home.root.join("home"));
    let lock = store.try_run_lock().unwrap();
    assert!(matches!(lock, agent86::schedule::RunLock::Held(Some(_))));

    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success());
    assert!(
        text(&output.stderr).contains("in progress"),
        "{}",
        text(&output.stderr)
    );
    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("in progress"));
    assert_eq!(std::fs::read_to_string(home.store()).unwrap(), before);
    assert!(server.requests().is_empty());

    drop(lock);
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success());
    assert_eq!(server.requests().len(), 1, "due once the lock is free");
}

#[tokio::test]
async fn a_one_shot_fires_within_its_grace_window_and_is_missed_after_it() {
    let server = MockServer::start(vec![sse_text("Once.", "stop")]).await;
    let home = Home::new("oneshot", &server);
    let late = at(-600);
    home.write_job(json!({"schedule": {"kind": "at", "at": late}, "next_fire": late}));
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    let job = home.job();
    assert_eq!(job["last_run"]["status"], "ok");
    assert!(job.get("next_fire").is_none(), "a one-shot is done: {job}");
    assert_eq!(server.requests().len(), 1);

    let too_late = at(-2 * 3600);
    home.write_job(json!({"schedule": {"kind": "at", "at": too_late}, "next_fire": too_late}));
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success());
    assert!(text(&output.stderr).contains("missed its time"));
    let job = home.job();
    assert_eq!(job["last_run"]["status"], "missed");
    assert_eq!(job["enabled"], false);
    assert!(job.get("next_fire").is_none());
    assert_eq!(server.requests().len(), 1, "a missed job is not run");

    // Both are in the run log, and the miss is traced.
    let log = home.log();
    assert!(log.contains("job-0000abcd ran: ok (session "), "{log}");
    assert!(
        log.contains("job-0000abcd missed its time, and is disabled"),
        "{log}"
    );
    assert!(home
        .trace("job_missed")
        .iter()
        .any(|event| event["job_id"] == "job-0000abcd"));
}

#[tokio::test]
async fn the_schedule_section_sets_the_default_model_and_can_turn_jobs_off() {
    let server = MockServer::start(vec![
        sse_text("From the default.", "stop"),
        sse_text("A plain answer.", "stop"),
    ])
    .await;
    let home = Home::new("section", &server);
    home.add_user_config("[schedule]\ndefault_model = \"mock:other/model\"\n");
    home.write_job(json!({}));
    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(server.requests()[0].body["model"], "other/model");
    let log = home.log();
    assert!(
        log.contains("job-0000abcd ran by hand: ok (session "),
        "{log}"
    );
    // The run's usage is traced with it.
    let run = &home.trace("job_run")[0];
    assert_eq!(run["input_tokens"], 10);
    assert_eq!(run["output_tokens"], 5);

    home.add_user_config("[schedule]\nenabled = false\n");
    let tick = home.run(&["schedule", "tick"]).await;
    assert!(tick.status.success(), "the OS timer's tick is not an error");
    assert!(text(&tick.stderr).contains("scheduled jobs are off ([schedule] enabled = false)"));
    let run = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert_eq!(run.status.code(), Some(1));
    let listed = home.run(&["schedule", "list"]).await;
    assert!(text(&listed.stdout).contains("job-0000abcd"));
    // Nor is a session offered the tools.
    let output = home.run_in_project(&["run", "hello"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    let offered = server.requests()[1].body["tools"].to_string();
    assert!(!offered.contains("schedule_"), "{offered}");
    assert!(home.log().contains("scheduled jobs are off"));
}

#[tokio::test]
async fn a_project_files_schedule_section_is_ignored() {
    let server = MockServer::start(vec![sse_text("Hello.", "stop")]).await;
    let home = Home::new("project-section", &server);
    let dir = home.project().join(".agent86");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "[schedule]\nenabled = false\n").unwrap();
    let output = home
        .run_in_project(&["--trust-project", "run", "hello"])
        .await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    let offered = server.requests()[0].body["tools"].to_string();
    assert!(offered.contains("schedule_create"), "{offered}");
}

#[tokio::test]
async fn a_job_whose_run_waits_for_the_user_is_skipped_not_queued() {
    let server = MockServer::start(vec![sse_text("never", "stop")]).await;
    let home = Home::new("parked", &server);
    home.write_job(json!({
        "next_fire": at(-60),
        "last_run": {"status": "parked", "session_id": "0123456789ab", "started_at": at(-3600)},
    }));
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success());
    assert!(text(&output.stderr).contains("waiting for you"));
    let job = home.job();
    assert_eq!(job["last_run"]["status"], "parked");
    assert!(instant(&job["next_fire"]) > jiff::Timestamp::now());
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_killed_run_becomes_interrupted_and_continue_carries_it_on() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("a", "read_file", r#"{"path":"notes.txt"}"#)]),
        Reply::StallAfter(String::new()),
        sse_text("Carried on.", "stop"),
    ])
    .await;
    let home = Home::new("interrupted", &server);
    std::fs::write(home.project().join("notes.txt"), "remember the milk\n").unwrap();
    home.write_job(json!({}));
    let mut child = home
        .command(&["schedule", "run", "job-0000abcd"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while server.requests().len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "the second request never came"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let job = home.job();
    assert_eq!(
        job["last_run"]["status"], "running",
        "the dead run is still recorded running"
    );
    let session_id = job["last_run"]["session_id"].clone();

    // It is not due, but a tick that takes the run lock knows the run is dead.
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success());
    assert!(text(&output.stderr).contains("schedule continue job-0000abcd"));
    assert_eq!(home.job()["last_run"]["status"], "interrupted");
    assert_eq!(server.requests().len(), 2, "never continued on its own");

    let output = home.run(&["schedule", "continue", "job-0000abcd"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout).trim(), "Carried on.");
    let job = home.job();
    assert_eq!(job["last_run"]["status"], "ok");
    assert_eq!(
        job["last_run"]["session_id"], session_id,
        "the same session"
    );
    assert_eq!(job["run_count"], 1, "a continue is not a new run");
    // The continued request went on from the saved step: the file's text is in it.
    let last = server.requests().last().unwrap().body.to_string();
    assert!(last.contains("remember the milk"), "{last}");

    // A finished run cannot be continued again.
    let output = home.run(&["schedule", "continue", "job-0000abcd"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("cannot be continued: its last run is ok"));
}

#[tokio::test]
async fn the_daemon_fires_a_job_when_due_advances_it_and_stops_cleanly() {
    let server = MockServer::start(vec![sse_text("Ran.", "stop")]).await;
    let home = Home::new("daemon", &server);
    home.write_job(json!({"next_fire": at(2)}));
    let child = home
        .command(&["schedule", "daemon"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while home.job()["last_run"]["status"] != "ok" {
        assert!(std::time::Instant::now() < deadline, "the job never ran");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // Advanced an interval on, and not fired again meanwhile.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(server.requests().len(), 1);
    let next = instant(&home.job()["next_fire"]);
    assert!(
        next.as_second() > jiff::Timestamp::now().as_second() + 3000,
        "{next}"
    );

    #[cfg(unix)]
    {
        let status = Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let output = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
            .await
            .unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert!(text(&output.stderr).contains("stopped"));
    }
    #[cfg(not(unix))]
    {
        let mut child = child;
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[tokio::test]
async fn a_session_is_offered_the_schedule_tools_but_creating_needs_someone_to_ask() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[(
            "c",
            "schedule_create",
            r#"{"task": "Check the build", "every_s": 3600}"#,
        )]),
        sse_text("I could not schedule it.", "stop"),
    ])
    .await;
    let home = Home::new("tools-offered", &server);
    // Piped, even `auto` has nobody to ask about a guarded change.
    let output = home
        .run_in_project(&["--approval", "auto", "run", "check the build hourly"])
        .await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    let requests = server.requests();
    let offered = requests[0].body["tools"].to_string();
    for name in ["schedule_create", "schedule_cancel", "schedule_list"] {
        assert!(offered.contains(name), "{offered}");
    }
    let answered = requests[1].body["messages"].to_string();
    assert!(answered.contains("Not executed"), "{answered}");
    assert!(!home.store().exists(), "nothing was written");
}

#[tokio::test]
async fn schedule_cancel_removes_a_job() {
    let server = MockServer::start(vec![]).await;
    let home = Home::new("cancel", &server);
    home.write_job(json!({}));
    let output = home.run(&["schedule", "cancel", "job-0000abcd"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(text(&output.stderr).contains("cancelled job-0000abcd"));
    let listed = home.run(&["schedule", "list"]).await;
    assert!(text(&listed.stderr).contains("no scheduled jobs"));
    let again = home.run(&["schedule", "cancel", "job-0000abcd"]).await;
    assert_eq!(again.status.code(), Some(1));
    assert!(text(&again.stderr).contains("no scheduled job 'job-0000abcd'"));
}

/// With nothing installed, `status` and `uninstall-service` say so and run
/// no service manager; install and the definitions are `tests/service.rs`'s.
#[tokio::test]
async fn service_status_with_nothing_installed() {
    let server = MockServer::start(vec![]).await;
    let home = Home::new("service", &server);
    let status = home.run(&["schedule", "status"]).await;
    assert!(status.status.success(), "{}", text(&status.stderr));
    assert!(text(&status.stdout).contains("service: not installed"));
    let removed = home.run(&["schedule", "uninstall-service"]).await;
    assert!(removed.status.success(), "{}", text(&removed.stderr));
    assert!(text(&removed.stderr).contains("no service is installed"));
}

#[tokio::test]
async fn scheduled_runs_that_need_the_user_send_a_notification() {
    let server = MockServer::start(vec![
        sse_text("All good.", "stop"),
        // A model call that fails, which the provider does not retry.
        Reply::Status {
            status: 400,
            headers: Vec::new(),
            body: "boom".into(),
        },
        sse_text("Fine by hand.", "stop"),
        sse_text("Always told.", "stop"),
    ])
    .await;
    let home = Home::new("notify", &server);
    let due = at(-60);
    home.write_job(json!({"next_fire": due}));

    // An ok run under the default `attention` is not told.
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(home.job()["last_run"]["status"], "ok");
    assert!(home.notifications().is_empty());

    // A failed one is, with the task as the title.
    home.write_job(json!({"next_fire": due}));
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(home.job()["last_run"]["status"], "failed");
    let sent = home.notifications();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, "agent86: Say hello");
    assert!(sent[0].1.starts_with("job-0000abcd failed: "), "{sent:?}");

    // A run by hand is watched by whoever ran it, whatever the setting.
    home.write_job(json!({"notify": "always"}));
    let output = home.run(&["schedule", "run", "job-0000abcd"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(home.notifications().len(), 1);

    // The job's own setting wins over `[schedule] notify`.
    home.add_user_config("[schedule]\nnotify = \"never\"\n");
    home.write_job(json!({"notify": "always", "next_fire": due}));
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    let sent = home.notifications();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(
        sent[1].1,
        "job-0000abcd finished. agent86 schedule show job-0000abcd has its answer."
    );
}

#[tokio::test]
async fn a_missed_one_shot_is_told_and_a_quiet_one_is_not() {
    let server = MockServer::start(vec![]).await;
    let home = Home::new("notify-missed", &server);
    let too_late = at(-2 * 3600);
    home.write_job(json!({"schedule": {"kind": "at", "at": too_late}, "next_fire": too_late}));
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    let sent = home.notifications();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].1, "job-0000abcd missed its time and is disabled.");

    home.write_job(json!({
        "schedule": {"kind": "at", "at": too_late},
        "next_fire": too_late,
        "notify": "never",
    }));
    let output = home.run(&["schedule", "tick"]).await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(home.notifications().len(), 1);
}
