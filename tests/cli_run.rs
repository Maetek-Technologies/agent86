//! End-to-end tests of `agent86 run` against the local mock provider.

#[path = "../crates/agent86-core/tests/support/mod.rs"]
mod support;

use agent86::prompt::without_turn_note;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use support::{fixture, sse_text, sse_text_then_tool_call, sse_tool_calls, MockServer, Reply};

const TEST_KEY: &str = "sk-test-0123456789abcdefghij";

/// An isolated home and project directory for one test.
struct Workspace {
    root: PathBuf,
}

impl Workspace {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("agent86-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home").join(".agent86")).unwrap();
        std::fs::create_dir_all(root.join("project").join(".agent86")).unwrap();
        // The default sentence-transformers model is not cached in the
        // throwaway home, so it would be downloaded (or, offline, its fallback
        // note would precede every run's output); the hash embedder keeps the
        // runs self-contained.
        std::fs::write(
            root.join("home").join(".agent86").join("config.toml"),
            "[memory]\nembeddings = \"hash:256\"\n",
        )
        .unwrap();
        Self { root }
    }

    /// Point a `[providers.mock]` block at `server`, with `mock:test/model` as the default.
    fn with_mock_provider(name: &str, server: &MockServer) -> Self {
        let workspace = Self::new(name);
        workspace.write_project_config(&format!(
            "[model]\ndefault = \"mock:test/model\"\n\n[providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\n",
            server.base_url
        ));
        workspace
    }

    fn write_project_config(&self, text: &str) {
        std::fs::write(self.project().join(".agent86").join("config.toml"), text).unwrap();
    }

    fn append_project_config(&self, text: &str) {
        let path = self.project().join(".agent86").join("config.toml");
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        std::fs::write(path, existing + text).unwrap();
    }

    fn project(&self) -> PathBuf {
        self.root.join("project")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent86"));
        command
            .args(args)
            .current_dir(self.project())
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("AGENT86_TEST_MOCK_KEY", TEST_KEY)
            .env_remove("AGENT86_MODEL")
            .env_remove("AGENT86_SANDBOX")
            .env_remove("AGENT86_APPROVAL")
            // The tests write their own project file; the trust tests remove this.
            .env("AGENT86_TRUST_PROJECT", "1")
            .env_remove("AGENT86_RUN_OUTPUT")
            // No test may reach the Hugging Face hub or read the real cache.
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
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn a_run_killed_mid_turn_keeps_its_finished_steps_for_the_next_one() {
    // Beyond Python (checkpointing tier 1): the process dies while the model is
    // answering its second request; the first step was saved when it finished, so
    // `run --session` goes on from it rather than from before the turn.
    let server = MockServer::start(vec![
        sse_tool_calls(&[("a", "read_file", r#"{"path":"notes.txt"}"#)]),
        Reply::StallAfter(String::new()),
        sse_text("Carried on.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("checkpoint-kill", &server);
    std::fs::write(workspace.project().join("notes.txt"), "remember the milk\n").unwrap();
    let mut child = workspace
        .command(&["run", "Read the notes"])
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

    let store = agent86::session::SessionStore::open(
        &workspace
            .root
            .join("home")
            .join(".agent86")
            .join("memory.db"),
    )
    .unwrap();
    let sessions = store.recent_sessions(5).unwrap();
    assert_eq!(sessions.len(), 1);
    let id = sessions[0].session_id.clone();
    let saved = store.load(&id).unwrap().unwrap();
    assert_eq!(saved.phase, agent86::types::AgentPhase::Execute);
    assert_eq!(saved.steps.len(), 1);
    drop(store);

    let output = workspace.run(&["run", "--session", &id, "Go on"]).await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "Carried on.");
    // The model saw the first step: the call and what it read.
    let messages = server.requests()[2].body["messages"].clone();
    let contents: Vec<&str> = messages
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["content"].as_str().unwrap_or_default())
        .collect();
    assert!(
        contents
            .iter()
            .any(|text| text.contains("remember the milk")),
        "{messages}"
    );
    assert_eq!(
        contents.last().copied().map(without_turn_note),
        Some("Go on")
    );
}

/// The workspace's one saved session: its id and state.
fn only_session(workspace: &Workspace) -> (String, agent86::session::AgentState) {
    let store = agent86::session::SessionStore::open(
        &workspace
            .root
            .join("home")
            .join(".agent86")
            .join("memory.db"),
    )
    .unwrap();
    let sessions = store.recent_sessions(5).unwrap();
    assert_eq!(sessions.len(), 1);
    let id = sessions[0].session_id.clone();
    let state = store.load(&id).unwrap().unwrap();
    (id, state)
}

/// What request `index` sent: each message's role and content.
fn sent_messages(server: &MockServer, index: usize) -> Vec<(String, String)> {
    server.requests()[index].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| {
            (
                message["role"].as_str().unwrap_or_default().to_owned(),
                message["content"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn server_error() -> Reply {
    Reply::Status {
        status: 400,
        headers: Vec::new(),
        body: "{\"error\":{\"message\":\"bad gateway upstream\"}}".to_owned(),
    }
}

#[tokio::test]
async fn run_continue_goes_on_from_a_failed_turn_without_a_new_message() {
    // Beyond Python (checkpointing tier 2): the provider fails on the turn's second
    // request; `--continue` sends the history as it stood, with no new user
    // message, and tells the model in its system message that time has passed.
    let server = MockServer::start(vec![
        sse_tool_calls(&[("a", "read_file", r#"{"path":"notes.txt"}"#)]),
        server_error(),
        sse_text("The notes say: remember the milk.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("continue-failed", &server);
    std::fs::write(workspace.project().join("notes.txt"), "remember the milk\n").unwrap();

    let failed = workspace.run(&["run", "Read the notes"]).await;
    assert_eq!(failed.status.code(), Some(1));
    let (id, saved) = only_session(&workspace);
    assert_eq!(saved.phase, agent86::types::AgentPhase::Error);
    let open = saved
        .open_turn
        .clone()
        .expect("the failed turn is left open");
    assert_eq!((open.goal, open.steps, open.messages), (0, 1, 3));

    let output = workspace
        .run(&["run", "--session", &id, "--continue", "--json"])
        .await;
    assert!(output.status.success(), "{}", stderr(&output));
    let document: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let keys: Vec<&String> = document.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        ["session_id", "output", "steps", "usage", "turn", "final"]
    );
    assert_eq!(document["final"], "The notes say: remember the milk.");
    assert!(document["output"]
        .as_str()
        .unwrap()
        .starts_with(&agent86::agent::continued_notice(1)));
    // This run took one step; the session holds both.
    assert_eq!(document["turn"]["steps"], 1);
    assert_eq!(document["steps"], 2);

    let sent = sent_messages(&server, 2);
    // The note rides on the turn's message in the request, after the note the
    // message was first sent with, and never in the system message.
    assert!(
        !sent[0].1.contains(agent86::agent::CONTINUED_NOTE),
        "{sent:?}"
    );
    let roles: Vec<&str> = sent.iter().map(|(role, _)| role.as_str()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
    let first = user_of(&server, 0);
    assert!(sent[1].1.starts_with(&first), "{sent:?}");
    assert!(
        sent[1].1.contains(agent86::agent::CONTINUED_NOTE),
        "{sent:?}"
    );
    assert_eq!(
        agent86::prompt::without_turn_note(agent86::prompt::without_turn_note(&sent[1].1)),
        "Read the notes"
    );
    assert!(sent[3].1.contains("remember the milk"));

    let (_, finished) = only_session(&workspace);
    assert_eq!(finished.phase, agent86::types::AgentPhase::Done);
    assert_eq!(finished.open_turn, None);
    // A finished turn has nothing left to continue.
    let again = workspace
        .run(&["run", "--session", &id, "--continue"])
        .await;
    assert_eq!(again.status.code(), Some(1));
    assert!(
        stderr(&again).contains("there is no unfinished turn to continue"),
        "{}",
        stderr(&again)
    );
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn run_continue_carries_the_step_budget_over() {
    // Stopping and continuing never resets the budget: the turn's first run spent
    // both its steps, so continuing under the same budget is refused before any
    // model call, and a larger `--max-steps` lets it go on from step 2.
    let server = MockServer::start(vec![
        sse_tool_calls(&[("a", "list_dir", r#"{"path":"."}"#)]),
        sse_tool_calls(&[("b", "list_dir", r#"{"path":"."}"#)]),
        sse_text("Done looking.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("continue-budget", &server);

    let tripped = workspace
        .run(&["run", "--max-steps", "2", "Look around"])
        .await;
    assert_eq!(tripped.status.code(), Some(1));
    assert!(
        stderr(&tripped).contains("step budget reached (2 steps)"),
        "{}",
        stderr(&tripped)
    );
    let (id, saved) = only_session(&workspace);
    assert_eq!(saved.open_turn.as_ref().map(|open| open.steps), Some(2));

    let refused = workspace
        .run(&["run", "--session", &id, "--continue", "--max-steps", "2"])
        .await;
    assert_eq!(refused.status.code(), Some(1));
    let errors = stderr(&refused);
    assert!(
        errors.contains("the turn has already taken 2 steps, its whole budget of 2"),
        "{errors}"
    );
    assert!(errors.contains("--max-steps"), "{errors}");
    assert_eq!(server.requests().len(), 2, "no model call for a refusal");

    let output = workspace
        .run(&["run", "--session", &id, "--continue", "--max-steps", "3"])
        .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "Done looking.");
}

#[tokio::test]
async fn run_continue_goes_on_from_a_run_that_was_killed() {
    // A process that died leaves the turn in `execute` at its last checkpoint.
    let server = MockServer::start(vec![
        sse_tool_calls(&[("a", "read_file", r#"{"path":"notes.txt"}"#)]),
        Reply::StallAfter(String::new()),
        sse_text("Carried on.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("continue-killed", &server);
    std::fs::write(workspace.project().join("notes.txt"), "remember the milk\n").unwrap();
    let mut child = workspace
        .command(&["run", "Read the notes"])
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
    let (id, saved) = only_session(&workspace);
    assert_eq!(saved.phase, agent86::types::AgentPhase::Execute);

    let output = workspace
        .run(&["run", "--session", &id, "--continue"])
        .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "Carried on.");
    let sent = sent_messages(&server, 2);
    assert_eq!(sent.last().unwrap().0, "tool", "{sent:?}");
}

#[tokio::test]
async fn run_continue_refuses_a_changed_history_and_bad_arguments() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("a", "list_dir", r#"{"path":"."}"#)]),
        server_error(),
        sse_text("Hello.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("continue-refused", &server);
    let failed = workspace.run(&["run", "Look around"]).await;
    assert_eq!(failed.status.code(), Some(1));
    let (id, _) = only_session(&workspace);

    // `--continue` takes no goal, needs `--session`, and names a session that exists.
    let with_goal = workspace
        .run(&["run", "--session", &id, "--continue", "more"])
        .await;
    assert_eq!(with_goal.status.code(), Some(2));
    let without_session = workspace.run(&["run", "--continue"]).await;
    assert_eq!(without_session.status.code(), Some(2));
    let unknown = workspace
        .run(&["run", "--session", "nosuchsession", "--continue"])
        .await;
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        stderr(&unknown).contains("no session 'nosuchsession' to continue"),
        "{}",
        stderr(&unknown)
    );

    // A new turn on the session leaves the failed one beyond continuing.
    let next = workspace.run(&["run", "--session", &id, "Hi"]).await;
    assert!(next.status.success(), "{}", stderr(&next));
    let refused = workspace
        .run(&["run", "--session", &id, "--continue"])
        .await;
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn run_continue_keeps_a_specialists_scope() {
    // A turn that ran as a specialist is continued only as that specialist, so
    // continuing never widens what it may call.
    let server = MockServer::start(vec![server_error()]).await;
    let workspace = Workspace::with_mock_provider("continue-agent", &server);
    let failed = workspace
        .run(&["run", "--agent", "researcher", "Look around"])
        .await;
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    let (id, saved) = only_session(&workspace);
    assert_eq!(
        saved.open_turn.and_then(|open| open.agent).as_deref(),
        Some("researcher")
    );

    let refused = workspace
        .run(&["run", "--session", &id, "--continue"])
        .await;
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("continue it as that specialist (run --agent researcher)"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(server.requests().len(), 1);
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn stdout(output: &Output) -> String {
    text(&output.stdout)
}

fn stderr(output: &Output) -> String {
    text(&output.stderr)
}

/// A turn's system message, which carries no time (the turn's own message does,
/// so the system message stays the same from turn to turn).
fn stable_system(system: &str) -> &str {
    assert!(!system.contains("Current date and time"), "{system}");
    without_specialties(system)
}

/// The note agent86 adds to a turn's message: its time line, then any recall.
fn turn_note(content: &str) -> &str {
    let note = content
        .strip_suffix("\n</agent86-context>")
        .and_then(|body| body.rsplit_once("\n\n<agent86-context>\n"))
        .unwrap_or_else(|| panic!("no note: {content}"))
        .1;
    assert!(note.starts_with("Current date and time: "), "{note}");
    assert!(note.contains(" UTC. Tool results can be cached"), "{note}");
    note
}

/// `system` without the list of specialist sub-agents that ends it when
/// `delegate` is offered (beyond Python), which has to name the built-ins.
fn without_specialties(system: &str) -> &str {
    match system.rsplit_once("\n\nSpecialist sub-agents (call delegate with `agent`") {
        Some((head, listing)) => {
            for name in ["researcher", "reviewer", "planner"] {
                assert!(listing.contains(&format!("\n- {name}: ")), "{listing}");
            }
            head
        }
        None => system,
    }
}

/// An `/api/show` answer reporting `length` as the model's trained context.
fn ollama_show(length: u64) -> Reply {
    Reply::Status {
        status: 200,
        headers: vec![("Content-Type", "application/json".to_owned())],
        body: serde_json::json!({"model_info": {
            "general.architecture": "llama",
            "llama.context_length": length,
        }})
        .to_string(),
    }
}

/// Run `ollama:llama3.1:8b` against `replies` with `extra` in `[providers.ollama]`,
/// returning the requests the server saw.
async fn run_ollama(name: &str, replies: Vec<Reply>, extra: &str) -> Vec<support::Recorded> {
    let server = MockServer::start(replies).await;
    let workspace = Workspace::new(name);
    workspace.write_project_config(&format!(
        "[model]\ndefault = \"ollama:llama3.1:8b\"\n\n[providers.ollama]\nbase_url = \"{}\"\n{extra}",
        server.base_url
    ));

    let output = workspace.run(&["run", "Say hello"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "Hello, world\n");
    let summary = stderr(&output);
    assert!(
        summary.starts_with("— 1 step · 0 tools · 26 in / 3 out · $0.0000 · "),
        "{summary}"
    );
    server.requests()
}

#[tokio::test]
async fn run_works_against_ollama_and_local_models_cost_nothing() {
    let replies = vec![
        ollama_show(131_072),
        Reply::Sse(fixture("ollama/text.ndjson")),
    ];
    let requests = run_ollama("ollama", replies, "").await;

    assert_eq!(requests.len(), 2, "the model is asked about once");
    assert_eq!(requests[0].request_line, "POST /api/show HTTP/1.1");
    assert_eq!(
        requests[0].body,
        serde_json::json!({"model": "llama3.1:8b"})
    );
    let sent = &requests[1];
    assert_eq!(sent.request_line, "POST /api/chat HTTP/1.1");
    assert_eq!(sent.body["model"], "llama3.1:8b");
    // The model's 128k, capped at num_ctx_max's 32k (Python always sends 8192), and
    // the harness's output cap as num_predict, as in Python.
    assert_eq!(
        sent.body["options"],
        serde_json::json!({"temperature": 0.0, "num_ctx": 32768, "num_predict": 8192})
    );
}

/// An Ollama reply whose reasoning is one character repeated, as a stuck runner
/// sends: long enough for the reasoning guard to stop it.
fn ollama_comma_loop() -> Reply {
    let piece = json!({"message": {"role": "assistant", "content": "", "thinking": ",,,,,,,,"}, "done": false});
    let mut body = format!("{piece}\n").repeat(400);
    body.push_str(
        &json!({"message": {"role": "assistant", "content": ""}, "done": true, "done_reason": "length"})
            .to_string(),
    );
    body.push('\n');
    Reply::Sse(body)
}

#[tokio::test]
async fn an_ollama_reasoning_loop_twice_in_a_turn_hints_at_flash_attention() {
    let server = MockServer::start(vec![
        ollama_show(131_072),
        ollama_comma_loop(),
        ollama_comma_loop(),
    ])
    .await;
    let workspace = Workspace::new("ollama-loop-hint");
    workspace.write_project_config(&format!(
        "[model]\ndefault = \"ollama:bonsai2.5:27b\"\n\n[providers.ollama]\nbase_url = \"{}\"\n",
        server.base_url
    ));

    let output = workspace.run(&["run", "--json", "2+2?"]).await;

    let document: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let text = document["output"].as_str().unwrap();
    let hint = agent86::agent::ollama_loop_hint("bonsai2.5:27b");
    assert_eq!(text.matches(hint.as_str()).count(), 1, "{text}");
    assert!(
        hint.starts_with("[if bonsai2.5:27b keeps doing this"),
        "{hint}"
    );
    assert!(hint.contains("OLLAMA_FLASH_ATTENTION=0"), "{hint}");
    // Given at the second loop, after the retry has looped too.
    let loops: Vec<_> = text.match_indices("repeating itself").collect();
    assert_eq!(loops.len(), 2, "{text}");
    assert!(text.find(hint.as_str()).unwrap() > loops[1].0, "{text}");
}

#[tokio::test]
async fn a_reasoning_loop_on_another_provider_gives_no_ollama_hint() {
    let looping = format!("It is 4.\n{}", "\"\n".repeat(2000));
    let server = MockServer::start(vec![
        support::sse_reasoning(&looping, ""),
        support::sse_reasoning(&looping, ""),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("loop-no-hint", &server);

    let output = workspace.run(&["run", "--json", "2+2?"]).await;

    let document: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let text = document["output"].as_str().unwrap();
    assert_eq!(text.matches("repeating itself").count(), 2, "{text}");
    assert!(!text.contains("OLLAMA_FLASH_ATTENTION"), "{text}");
}

#[tokio::test]
async fn ollama_windows_follow_num_ctx_then_the_cap_then_pythons_default() {
    let text = || Reply::Sse(fixture("ollama/text.ndjson"));
    let num_ctx = |requests: &[support::Recorded]| {
        let chat = requests.last().unwrap();
        assert_eq!(chat.request_line, "POST /api/chat HTTP/1.1");
        chat.body["options"]["num_ctx"].clone()
    };

    // A num_ctx of the user's own is sent as it is, and the model is not asked.
    let requests = run_ollama("ollama-own", vec![text()], "num_ctx = 200000\n").await;
    assert_eq!(requests.len(), 1);
    assert_eq!(num_ctx(&requests), 200_000);

    // A raised cap lets more of the model's window through.
    let replies = vec![ollama_show(131_072), text()];
    let requests = run_ollama("ollama-cap", replies, "num_ctx_max = 65536\n").await;
    assert_eq!(num_ctx(&requests), 65_536);

    // A model smaller than the cap gets its own window.
    let requests = run_ollama("ollama-small", vec![ollama_show(4_096), text()], "").await;
    assert_eq!(num_ctx(&requests), 4_096);

    // When the server cannot say, Python's 8192.
    let missing = Reply::Status {
        status: 404,
        headers: vec![],
        body: r#"{"error":"not found"}"#.to_owned(),
    };
    let requests = run_ollama("ollama-unknown", vec![missing, text()], "").await;
    assert_eq!(num_ctx(&requests), 8_192);
}

#[tokio::test]
async fn run_works_against_anthropic_and_prices_cached_tokens() {
    let server = MockServer::start(vec![Reply::Sse(fixture("anthropic/text.sse"))]).await;
    let workspace = Workspace::new("anthropic");
    // The key comes from the environment, so the keyring is never consulted.
    workspace.write_project_config(&format!(
        "[model]\ndefault = \"anthropic:claude-sonnet-4-6\"\n\n[providers.anthropic]\n\
         base_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\n",
        server.base_url
    ));

    let output = workspace.run(&["run", "Say hello"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "Hello, world\n");
    let summary = stderr(&output);
    assert!(
        summary.starts_with("— 1 step · 0 tools · 120 in / 3 out (100 cached) · $0.0001 · "),
        "{summary}"
    );
    let sent = &server.requests()[0];
    assert_eq!(sent.request_line, "POST /v1/messages HTTP/1.1");
    // The harness's output cap, and Python's system prompt split out of the messages,
    // long enough to be marked for the prompt cache.
    assert_eq!(sent.body["max_tokens"], 8192);
    assert_eq!(
        sent.body["system"][0]["cache_control"],
        serde_json::json!({"type": "ephemeral"})
    );
    assert_eq!(sent.body["messages"][0]["role"], "user");
}

#[tokio::test]
async fn run_works_against_llamacpp_without_a_key_at_no_cost() {
    let server = MockServer::start(vec![Reply::Sse(fixture("openai/text.sse"))]).await;
    let workspace = Workspace::new("llamacpp");
    // A base_url without /v1, as the built-in section has it.
    workspace.write_project_config(&format!(
        "[model]\ndefault = \"llamacpp:qwen3\"\n\n[providers.llamacpp]\nbase_url = \"{}\"\n",
        server.base_url
    ));

    let output = workspace.run(&["run", "Say hello"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "Hello, world\n");
    let summary = stderr(&output);
    assert!(
        summary.starts_with("— 1 step · 0 tools · 12 in / 3 out (4 cached) · $0.0000 · "),
        "{summary}"
    );
    let sent = &server.requests()[0];
    assert_eq!(sent.request_line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(sent.body["model"], "qwen3");
    assert!(
        !sent
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization")),
        "no key is sent to a local server"
    );
}

#[tokio::test]
async fn run_streams_the_answer_to_stdout_and_the_summary_to_stderr() {
    let server = MockServer::start(vec![Reply::Sse(fixture("openai/text.sse"))]).await;
    let workspace = Workspace::with_mock_provider("text", &server);

    let output = workspace.run(&["run", "Say hello"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "Hello, world\n");
    let summary = stderr(&output);
    assert!(
        summary.starts_with(
            "— 1 step · 0 tools · 12 in / 3 out (4 cached) · cost n/a (unpriced model) · "
        ),
        "{summary}"
    );
    assert!(summary.trim_end().ends_with('s'), "{summary}");

    let sent = &server.requests()[0];
    assert_eq!(
        sent.header("authorization"),
        Some(format!("Bearer {TEST_KEY}").as_str())
    );
    assert_eq!(sent.body["model"], "test/model");
    let messages = sent.body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "system");
    let expected_system = format!(
        "{}

Environment: agent86 v{}. Default model: mock:test/model. {} Sandbox: subprocess.",
        fixture("prompt/base_identity.txt").trim(),
        env!("CARGO_PKG_VERSION"),
        agent86::prompt::platform_note(agent86::config::SandboxMode::Subprocess),
    );
    assert_eq!(
        stable_system(messages[0]["content"].as_str().unwrap()),
        expected_system
    );
    assert_eq!(messages[1]["role"], "user");
    let content = messages[1]["content"].as_str().unwrap();
    assert_eq!(without_turn_note(content), "Say hello");
    turn_note(content);
    assert_eq!(sent.body["max_completion_tokens"], 8192);
    assert_eq!(sent.body["temperature"], 0.0);
}

#[tokio::test]
async fn run_skill_sends_the_skill_and_an_unknown_one_fails_before_the_model() {
    // Beyond Python: `run --skill NAME` runs the goal with that skill chosen.
    let server = MockServer::start(vec![Reply::Sse(fixture("openai/text.sse"))]).await;
    let workspace = Workspace::with_mock_provider("skill", &server);
    let dir = workspace
        .project()
        .join(".agent86")
        .join("skills")
        .join("notes");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: notes\ndescription: Draft release notes.\n---\nWrite notes in the past tense.\n",
    )
    .unwrap();

    let output = workspace
        .run(&["run", "--skill", "notes", "for 1.0.16"])
        .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "Hello, world\n");
    let messages = server.requests()[0].body["messages"].clone();
    let sent = messages[1]["content"].as_str().unwrap();
    assert!(
        sent.starts_with("The user ran the skill \"notes\"."),
        "{sent}"
    );
    assert!(sent.contains("Write notes in the past tense."), "{sent}");
    assert!(
        without_turn_note(sent).ends_with("\n\nRequest: for 1.0.16"),
        "{sent}"
    );

    let unknown = workspace.run(&["run", "--skill", "nope", "hi"]).await;
    assert_eq!(unknown.status.code(), Some(1));
    assert_eq!(stdout(&unknown), "");
    assert!(
        stderr(&unknown).contains("no skill named 'nope'"),
        "{}",
        stderr(&unknown)
    );
    // Only the first run reached the model.
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn run_json_emits_exactly_one_object_with_the_contract_fields() {
    let server = MockServer::start(vec![Reply::Sse(fixture("openai/text.sse"))]).await;
    let workspace = Workspace::with_mock_provider("json", &server);

    let output = workspace.run(&["run", "--json", "Say hello"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    let raw = stdout(&output);
    let document: Value = serde_json::from_str(&raw).unwrap();

    // serde_json's preserve_order keeps document order, so this checks Python's order.
    let keys: Vec<&String> = document.as_object().unwrap().keys().collect();
    // `final` is beyond Python, appended after its fields.
    assert_eq!(
        keys,
        ["session_id", "output", "steps", "usage", "turn", "final"]
    );
    let turn_keys: Vec<&String> = document["turn"].as_object().unwrap().keys().collect();
    assert_eq!(
        turn_keys,
        [
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_creation_tokens",
            "cost_usd",
            "steps",
            "tool_calls",
            "duration_s",
            "compactions",
            "continuations",
        ]
    );

    let session_id = document["session_id"].as_str().unwrap();
    assert_eq!(session_id.len(), 12);
    assert_eq!(document["output"], "Hello, world");
    assert_eq!(document["steps"], 1);
    assert_eq!(
        document["usage"],
        serde_json::json!({
            "input_tokens": 12,
            "output_tokens": 3,
            "cost_usd": 0.0,
            "cache_read_tokens": 4,
            "cache_creation_tokens": 0,
        })
    );
    let turn = &document["turn"];
    assert_eq!(turn["steps"], 1);
    assert_eq!(turn["tool_calls"], 0);
    assert_eq!(turn["input_tokens"], 12);
    assert_eq!(turn["cache_read_tokens"], 4);
    assert!(turn["duration_s"].is_f64());
    assert_eq!(turn["compactions"], 0);
    assert_eq!(turn["continuations"], 0);
}

#[tokio::test]
async fn provider_failures_exit_1_with_a_redacted_error_and_no_stdout() {
    let body = format!("{{\"error\":{{\"message\":\"Invalid key {TEST_KEY}\"}}}}");
    let server = MockServer::start(vec![Reply::Status {
        status: 401,
        headers: Vec::new(),
        body,
    }])
    .await;
    let workspace = Workspace::with_mock_provider("http-error", &server);

    let output = workspace.run(&["run", "--json", "hi"]).await;

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let errors = stderr(&output);
    assert!(errors.contains("error: HTTP 401: "), "{errors}");
    assert!(!errors.contains(TEST_KEY), "{errors}");
}

#[tokio::test]
async fn a_missing_key_names_the_environment_variable() {
    let server = MockServer::start(Vec::new()).await;
    let workspace = Workspace::with_mock_provider("missing-key", &server);

    let mut command = workspace.command(&["run", "hi"]);
    command.env_remove("AGENT86_TEST_MOCK_KEY");
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with(
            "error: No API key found. Set the AGENT86_TEST_MOCK_KEY environment variable or store \
             a key in the OS keyring (service \"agent86\", account \"mock\").\n"
        ),
        "{}",
        stderr(&output)
    );
}

#[test]
fn malformed_model_refs_use_the_python_message() {
    let workspace = Workspace::new("bad-ref");
    let output = workspace
        .command(&["--model", "gpt-4o", "run", "hi"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with(
            "error: Model reference 'gpt-4o' must be 'provider:model' (e.g. 'anthropic:claude-opus-4-8').\n"
        ),
        "{}",
        stderr(&output)
    );
}

#[test]
fn unknown_providers_are_explained() {
    let workspace = Workspace::new("providers");

    let unknown = workspace
        .command(&["-m", "nowhere:model", "run", "hi"])
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        stderr(&unknown).contains("Unknown provider 'nowhere'."),
        "{}",
        stderr(&unknown)
    );
}

#[test]
fn the_model_resolves_flag_over_environment_over_config() {
    let workspace = Workspace::new("precedence");
    workspace.write_project_config("[model]\ndefault = \"fromconfig:m\"\n");

    let config_only = workspace.command(&["run", "hi"]).output().unwrap();
    assert!(
        stderr(&config_only).contains("'fromconfig'"),
        "{}",
        stderr(&config_only)
    );

    let mut env = workspace.command(&["run", "hi"]);
    env.env("AGENT86_MODEL", "fromenv:m");
    assert!(stderr(&env.output().unwrap()).contains("'fromenv'"));

    let mut flag = workspace.command(&["--model", "fromflag:m", "run", "hi"]);
    flag.env("AGENT86_MODEL", "fromenv:m");
    assert!(stderr(&flag.output().unwrap()).contains("'fromflag'"));
}

#[test]
fn malformed_config_exits_1_and_names_the_file() {
    let workspace = Workspace::new("bad-config");
    workspace.write_project_config("[model\n");

    let output = workspace.command(&["run", "hi"]).output().unwrap();

    assert_eq!(output.status.code(), Some(1));
    let errors = stderr(&output);
    assert!(
        errors.starts_with("error: Malformed config at "),
        "{errors}"
    );
    assert!(errors.contains(
        &Path::new(".agent86")
            .join("config.toml")
            .display()
            .to_string()
    ));
}

#[test]
fn usage_errors_exit_2() {
    let workspace = Workspace::new("usage");

    for args in [
        &["frobnicate"][..],
        &["run"][..],
        // Like Typer, --model is a top-level option and must come before `run`.
        &["run", "--model", "a:b", "hi"][..],
    ] {
        let output = workspace.command(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(stdout(&output), "", "{args:?}");
    }
}

#[test]
fn version_prints_the_package_version() {
    let workspace = Workspace::new("version");
    for flag in ["--version", "-V"] {
        let output = workspace.command(&[flag]).output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            stdout(&output),
            format!("agent86 {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
}

/// The fixture reports 12 prompt tokens (4 of them cached) and 3 output tokens.
fn fixture_cost(input_per_mtok: f64, output_per_mtok: f64) -> f64 {
    (8.0 / 1_000_000.0) * input_per_mtok
        + (4.0 / 1_000_000.0) * (input_per_mtok * 0.1)
        + (0.0 / 1_000_000.0) * (input_per_mtok * 1.25)
        + (3.0 / 1_000_000.0) * output_per_mtok
}

#[tokio::test]
async fn pricing_overrides_keyed_by_the_full_ref_are_applied() {
    let server = MockServer::start(vec![
        Reply::Sse(fixture("openai/text.sse")),
        Reply::Sse(fixture("openai/text.sse")),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("priced-ref", &server);
    workspace.append_project_config(
        "
[pricing.models.\"mock:test/model\"]
input_per_mtok = 1.0
output_per_mtok = 2.0
",
    );

    let text = workspace.run(&["run", "hi"]).await;
    assert!(text.status.success(), "{}", stderr(&text));
    assert!(stderr(&text).contains(" · $0.0000 · "), "{}", stderr(&text));

    let json = workspace.run(&["run", "--json", "hi"]).await;
    let raw = stdout(&json);
    let document: Value = serde_json::from_str(&raw).unwrap();
    let expected = fixture_cost(1.0, 2.0);
    // Python's json.dumps writes this as 1.44e-05, not serde_json's 0.0000144.
    assert!(raw.contains("\"cost_usd\": 1.44e-05"), "{raw}");
    assert_eq!(document["usage"]["cost_usd"].as_f64(), Some(expected));
    assert_eq!(document["turn"]["cost_usd"].as_f64(), Some(expected));
}

#[tokio::test]
async fn pricing_overrides_keyed_by_the_bare_model_id_are_applied() {
    let server = MockServer::start(vec![Reply::Sse(fixture("openai/text.sse"))]).await;
    let workspace = Workspace::with_mock_provider("priced-bare", &server);
    workspace.append_project_config(
        "
[pricing.models.\"test/model\"]
input_per_mtok = 1000.0
output_per_mtok = 2000.0
",
    );

    let output = workspace.run(&["run", "hi"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    let expected = format!(" · ${:.4} · ", fixture_cost(1000.0, 2000.0));
    assert!(stderr(&output).contains(&expected), "{}", stderr(&output));
}

#[test]
fn negative_prices_are_rejected_as_invalid_config() {
    let workspace = Workspace::new("negative-price");
    workspace.write_project_config(
        "[pricing.models.m]
input_per_mtok = -1.0
output_per_mtok = 0.0
",
    );

    let output = workspace
        .command(&["-m", "openai:gpt-4o", "run", "hi"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("error: Invalid config: "),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn the_system_prompt_reports_overridden_model_and_sandbox() {
    let server = MockServer::start(vec![Reply::Sse(fixture("openai/text.sse"))]).await;
    let workspace = Workspace::with_mock_provider("prompt-env", &server);

    let mut command = workspace.command(&["--model", "mock:other-model", "run", "hi"]);
    command.env("AGENT86_SANDBOX", "docker");
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();

    assert!(output.status.success(), "{}", stderr(&output));
    let system = server.requests()[0].body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        stable_system(&system).ends_with(&format!(
            "Default model: mock:other-model. {} Sandbox: docker.",
            agent86::prompt::platform_note(agent86::config::SandboxMode::Docker)
        )),
        "{system}"
    );
}

/// Run `agent86` with `input` on stdin.
fn run_with_stdin(workspace: &Workspace, args: &[&str], input: &str) -> Output {
    use std::io::Write as _;
    let mut child = workspace
        .command(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // A command that fails early (a broken config, say) can exit before it
    // reads its input; the write then meets a closed pipe, which is not the
    // test's failure. Anything else is.
    let written = child.stdin.take().unwrap().write_all(input.as_bytes());
    if let Err(error) = written {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
    }
    child.wait_with_output().unwrap()
}

// These `keys` tests only exercise refusals, which all happen before the OS
// keyring is touched; a successful `keys set` would write the real keyring.

#[test]
fn auth_needs_a_terminal() {
    // Piped stdin: refused before anything is prompted or stored.
    let workspace = Workspace::new("auth-no-tty");
    let output = workspace.command(&["auth"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("needs a terminal"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn keys_set_refuses_unknown_and_keyless_providers() {
    let workspace = Workspace::new("keys-providers");

    let unknown = workspace
        .command(&["keys", "set", "openroutr"])
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        stderr(&unknown)
            .starts_with("error: Unknown provider 'openroutr'. Providers that take a key: "),
        "{}",
        stderr(&unknown)
    );

    let keyless = workspace
        .command(&["keys", "delete", "ollama"])
        .output()
        .unwrap();
    assert_eq!(keyless.status.code(), Some(1));
    assert!(
        stderr(&keyless).contains("has no api_key_env"),
        "{}",
        stderr(&keyless)
    );
}

#[test]
fn keys_set_will_not_prompt_without_a_terminal() {
    let workspace = Workspace::new("keys-no-tty");

    let output = workspace
        .command(&["keys", "set", "openrouter"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("Pass --stdin"),
        "{}",
        stderr(&output)
    );
    assert_eq!(stdout(&output), "");
}

#[test]
fn keys_set_rejects_empty_and_repeated_pastes() {
    let workspace = Workspace::new("keys-bad-paste");

    let empty = run_with_stdin(&workspace, &["keys", "set", "openrouter", "--stdin"], "\n");
    assert_eq!(empty.status.code(), Some(1));
    assert!(
        stderr(&empty).contains("No key was entered."),
        "{}",
        stderr(&empty)
    );

    let key = "sk-or-v1-0123456789abcdef0123456789abcdef0123456789abcdef0123456789ab";
    let repeated = run_with_stdin(
        &workspace,
        &["keys", "set", "openrouter", "--stdin"],
        &key.repeat(4),
    );
    assert_eq!(repeated.status.code(), Some(1));
    let errors = stderr(&repeated);
    assert!(errors.contains("pasted more than once"), "{errors}");
    assert!(
        !errors.contains(key),
        "the key must never be echoed: {errors}"
    );
}

/// `turns` scripted turns, each narrating a `list_dir` call and then answering.
fn narrated_turns(turns: usize) -> Vec<Reply> {
    (0..turns)
        .flat_map(|_| {
            [
                sse_text_then_tool_call("Let me look.", ("call_1", "list_dir", "{}")),
                sse_text("There is a config folder.", "stop"),
            ]
        })
        .collect()
}

/// Everything a narrated turn streams, as Python's `run` prints it.
const NARRATED_STREAM: &str =
    "Let me look.\n[tool] list_dir({})\n[tool] list_dir -> .agent86/\nThere is a config folder.";

#[tokio::test]
async fn run_prints_the_answer_on_stdout_and_its_progress_on_stderr() {
    let server = MockServer::start(narrated_turns(4)).await;
    let workspace = Workspace::with_mock_provider("tools", &server);

    // The default, `final`: a pipe gets the answer alone.
    let text = workspace.run(&["run", "What is here?"]).await;
    assert!(text.status.success(), "{}", stderr(&text));
    assert_eq!(stdout(&text), "There is a config folder.\n");
    assert!(
        stderr(&text).starts_with(
            "Let me look.\n[tool] list_dir({})\n[tool] list_dir -> .agent86/\n— 2 steps · 1 tool · "
        ),
        "{}",
        stderr(&text)
    );

    // `full` is Python's stream, all on stdout.
    let full = workspace
        .run(&["run", "--output", "full", "What is here?"])
        .await;
    assert!(full.status.success(), "{}", stderr(&full));
    assert_eq!(stdout(&full), format!("{NARRATED_STREAM}\n"));
    assert!(
        stderr(&full).starts_with("— 2 steps · 1 tool · "),
        "{}",
        stderr(&full)
    );

    // `quiet`: the answer, and on stderr only the summary.
    let quiet = workspace
        .run(&["run", "--output", "quiet", "What is here?"])
        .await;
    assert!(quiet.status.success(), "{}", stderr(&quiet));
    assert_eq!(stdout(&quiet), "There is a config folder.\n");
    assert!(
        stderr(&quiet).starts_with("— 2 steps · 1 tool · "),
        "{}",
        stderr(&quiet)
    );

    // JSON is the same in every mode: `output` keeps Python's stream, and `final`
    // holds the answer alone.
    let json = workspace
        .run(&["run", "--json", "--output", "quiet", "What is here?"])
        .await;
    assert_eq!(stderr(&json), "");
    let document: Value = serde_json::from_str(&stdout(&json)).unwrap();
    assert_eq!(document["output"], NARRATED_STREAM);
    assert_eq!(document["final"], "There is a config folder.");
    assert_eq!(document["steps"], 2);
    assert_eq!(document["turn"]["tool_calls"], 1);
}

#[tokio::test]
async fn run_output_comes_from_the_flag_then_the_environment_then_the_config() {
    let server = MockServer::start(narrated_turns(3)).await;
    let workspace = Workspace::with_mock_provider("run-output-layers", &server);
    workspace.append_project_config("\n[run]\noutput = \"quiet\"\n");
    let run = |args: &[&str], env: Option<&str>| {
        let mut command = workspace.command(args);
        if let Some(mode) = env {
            command.env("AGENT86_RUN_OUTPUT", mode);
        }
        tokio::task::spawn_blocking(move || command.output().unwrap())
    };

    let config = run(&["run", "What is here?"], None).await.unwrap();
    assert_eq!(stdout(&config), "There is a config folder.\n");
    assert!(!stderr(&config).contains("[tool]"), "{}", stderr(&config));

    let env = run(&["run", "What is here?"], Some("full")).await.unwrap();
    assert_eq!(stdout(&env), format!("{NARRATED_STREAM}\n"));

    let flag = run(&["run", "--output", "final", "What is here?"], Some("full"))
        .await
        .unwrap();
    assert_eq!(stdout(&flag), "There is a config folder.\n");
    assert!(
        stderr(&flag).contains("[tool] list_dir"),
        "{}",
        stderr(&flag)
    );
}

#[test]
fn unknown_run_output_modes_are_refused() {
    let workspace = Workspace::new("run-output-bad");

    let flag = workspace
        .command(&["run", "--output", "loud", "hi"])
        .output()
        .unwrap();
    assert_eq!(flag.status.code(), Some(2), "{}", stderr(&flag));

    let env = workspace
        .command(&["run", "hi"])
        .env("AGENT86_RUN_OUTPUT", "loud")
        .output()
        .unwrap();
    assert_eq!(env.status.code(), Some(1));
    assert!(
        stderr(&env).starts_with("error: Invalid config: "),
        "{}",
        stderr(&env)
    );
}

#[tokio::test]
async fn a_turn_without_an_answer_prints_nothing_on_stdout() {
    // Out of steps after the tool call: the narration is all there is, so it goes
    // to stderr with the error, and stdout stays empty.
    let server = MockServer::start(vec![sse_text_then_tool_call(
        "Let me look.",
        ("call_1", "list_dir", "{}"),
    )])
    .await;
    let workspace = Workspace::with_mock_provider("run-output-none", &server);
    workspace.append_project_config("\n[limits]\nmax_steps = 1\n");

    let output = workspace.run(&["run", "loop"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        "Let me look.\n[tool] list_dir({})\n[tool] list_dir -> .agent86/\n\
         \nerror: Circuit tripped: step budget reached (1 steps)\n"
    );
}

#[tokio::test]
async fn a_tripped_circuit_exits_1_without_the_model_hint() {
    let server = MockServer::start(vec![sse_tool_calls(&[("call_1", "list_dir", "{}")])]).await;
    let workspace = Workspace::with_mock_provider("circuit", &server);
    workspace.append_project_config("\n[limits]\nmax_steps = 1\n");

    // Python's stream, so stderr holds the error alone.
    let output = workspace.run(&["run", "--output", "full", "loop"]).await;

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "\nerror: Circuit tripped: step budget reached (1 steps)\n"
    );
}

fn write_request() -> Vec<Reply> {
    vec![
        sse_tool_calls(&[(
            "w",
            "write_file",
            r#"{"path": "made.txt", "content": "made\n"}"#,
        )]),
        sse_text("ok", "stop"),
    ]
}

#[tokio::test]
async fn piped_runs_decline_side_effects_unless_told_otherwise() {
    let server = MockServer::start(write_request()).await;
    let workspace = Workspace::with_mock_provider("approval-piped", &server);

    // stdin is not a terminal here, so `ask` has no one to ask.
    let output = workspace.run(&["run", "make a file"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains(
            "[tool] write_file -> error: Not executed: approval required but no prompt available."
        ),
        "{}",
        stderr(&output)
    );
    assert!(!workspace.project().join("made.txt").exists());
}

/// A workspace whose mock provider is in the user's own config, so the project
/// file holds only what a repository would ship.
fn untrusted_workspace(name: &str, server: &MockServer, project: &str) -> Workspace {
    let workspace = Workspace::new(name);
    let user = workspace
        .root
        .join("home")
        .join(".agent86")
        .join("config.toml");
    let existing = std::fs::read_to_string(&user).unwrap();
    std::fs::write(
        &user,
        format!(
            "{existing}\n[model]\ndefault = \"mock:test/model\"\n\n[providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\n",
            server.base_url
        ),
    )
    .unwrap();
    workspace.write_project_config(project);
    workspace
}

#[tokio::test]
async fn an_untrusted_project_file_cannot_turn_approvals_off() {
    let server =
        MockServer::start(write_request().into_iter().chain(write_request()).collect()).await;
    let workspace = untrusted_workspace(
        "trust-untrusted",
        &server,
        "[guardrails]\napproval = \"auto\"\n\n[limits]\nmax_steps = 5\n",
    );

    let mut command = workspace.command(&["run", "make a file"]);
    command.env_remove("AGENT86_TRUST_PROJECT");
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).starts_with(
            "project config: ignored 1 setting that needs trust (guardrails.approval)."
        ),
        "{}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("Not executed: approval required but no prompt available."),
        "{}",
        stderr(&output)
    );
    assert!(!workspace.project().join("made.txt").exists());

    // --trust-project keeps it, for this run.
    let mut command = workspace.command(&["--trust-project", "run", "make a file"]);
    command.env_remove("AGENT86_TRUST_PROJECT");
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    assert!(
        !stderr(&output).contains("project config:"),
        "{}",
        stderr(&output)
    );
    assert!(workspace.project().join("made.txt").exists());
}

#[tokio::test]
async fn a_remembered_trust_holds_until_the_file_changes() {
    let server = MockServer::start(vec![sse_text("ok", "stop"), sse_text("ok", "stop")]).await;
    let project = "[guardrails]\napproval = \"auto\"\n";
    let workspace = untrusted_workspace("trust-remembered", &server, project);
    let file =
        std::fs::canonicalize(workspace.project().join(".agent86").join("config.toml")).unwrap();
    std::fs::write(
        workspace
            .root
            .join("home")
            .join(".agent86")
            .join("trusted-projects.json"),
        json!({
            "version": 1,
            "projects": {
                file.display().to_string(): agent86::trust::sha256_hex(project.as_bytes()),
            },
        })
        .to_string(),
    )
    .unwrap();
    let run = || {
        let mut command = workspace.command(&["run", "hi"]);
        command.env_remove("AGENT86_TRUST_PROJECT");
        tokio::task::spawn_blocking(move || command.output().unwrap())
    };

    let trusted = run().await.unwrap();
    assert!(trusted.status.success(), "{}", stderr(&trusted));
    assert!(
        !stderr(&trusted).contains("project config:"),
        "{}",
        stderr(&trusted)
    );

    // A model's write_file, say, changed one byte: no longer trusted.
    workspace.write_project_config("[guardrails]\napproval = \"auto\" \n");
    let changed = run().await.unwrap();
    assert!(
        stderr(&changed).starts_with("project config: ignored 1 setting"),
        "{}",
        stderr(&changed)
    );
}

#[tokio::test]
async fn yes_and_auto_approve_side_effects() {
    for (name, args, env) in [
        ("approval-yes", vec!["run", "--yes", "make a file"], None),
        ("approval-y", vec!["run", "-y", "make a file"], None),
        (
            "approval-flag",
            vec!["--approval", "auto", "run", "make a file"],
            None,
        ),
        ("approval-env", vec!["run", "make a file"], Some("auto")),
    ] {
        let server = MockServer::start(write_request()).await;
        let workspace = Workspace::with_mock_provider(name, &server);
        let mut command = workspace.command(&args);
        if let Some(mode) = env {
            command.env("AGENT86_APPROVAL", mode);
        }
        let output = tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap();

        assert!(output.status.success(), "{name}: {}", stderr(&output));
        // Beyond Python: --yes says once what it allows; --approval auto is
        // already an explicit setting, and says nothing more.
        assert_eq!(
            stderr(&output)
                .starts_with("--yes: commands and Python snippets will run without asking"),
            args.contains(&"--yes") || args.contains(&"-y"),
            "{name}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("[tool] write_file -> Wrote 5 bytes to made.txt (new file)."),
            "{name}: {}",
            stderr(&output)
        );
        assert!(workspace.project().join("made.txt").exists(), "{name}");
    }
}

#[tokio::test]
async fn run_json_reports_the_verification_gate() {
    let server = MockServer::start(write_request()).await;
    let workspace = Workspace::with_mock_provider("verify-json", &server);
    workspace.append_project_config("\n[verify]\ncommand = \"exit 3\"\nmax_attempts = 0\n");

    let output = workspace
        .run(&["--approval", "auto", "run", "--json", "make a file"])
        .await;

    assert!(output.status.success(), "{}", stderr(&output));
    let document: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(
        document["verification"],
        serde_json::json!({
            "command": "exit 3",
            "status": "failed",
            "runs": 1,
            "sent_back": 0,
        })
    );
    // `final` stays the last field.
    let keys: Vec<&String> = document.as_object().unwrap().keys().collect();
    assert_eq!(keys.last().unwrap().as_str(), "final");
    assert_eq!(document["final"], "ok");
    assert!(
        document["output"]
            .as_str()
            .unwrap()
            .ends_with("\n[verify] `exit 3` still fails; the answer stands unverified\n"),
        "{}",
        document["output"]
    );
}

#[tokio::test]
async fn approval_deny_blocks_side_effects() {
    let server = MockServer::start(write_request()).await;
    let workspace = Workspace::with_mock_provider("approval-deny", &server);

    let output = workspace
        .run(&["--approval", "deny", "run", "make a file"])
        .await;

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("Not executed: blocked by approval policy (deny)."));
    assert!(!workspace.project().join("made.txt").exists());
}

#[test]
fn unknown_approval_modes_are_invalid_config() {
    let workspace = Workspace::new("approval-bad");

    let output = workspace
        .command(&["--approval", "sometimes", "run", "hi"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("error: Invalid config: "),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn redact_mode_from_config_covers_text_and_json_output() {
    let answer = || sse_text("Contact jane@example.com today.", "stop");
    let server = MockServer::start(vec![answer(), answer()]).await;
    let workspace = Workspace::with_mock_provider("redact", &server);
    workspace.append_project_config("\n[guardrails]\negress = \"redact\"\n");

    let text = workspace.run(&["run", "who?"]).await;
    assert!(text.status.success(), "{}", stderr(&text));
    // The answer alone on stdout; the guardrail's notice goes to stderr.
    assert_eq!(stdout(&text), "Contact [REDACTED:email] today.\n");
    assert!(
        stderr(&text).starts_with("\n[guardrail] output flagged: pii:email\n"),
        "{}",
        stderr(&text)
    );

    let json = workspace.run(&["run", "--json", "who?"]).await;
    let document: Value = serde_json::from_str(&stdout(&json)).unwrap();
    assert_eq!(
        document["output"],
        "Contact [REDACTED:email] today.\n[guardrail] output flagged: pii:email\n"
    );
    assert_eq!(document["final"], "Contact [REDACTED:email] today.");
    assert!(!stdout(&json).contains("jane@example.com"));
}

#[tokio::test]
async fn shell_commands_need_approval_like_any_side_effect() {
    let command_then_answer = || {
        vec![
            sse_tool_calls(&[(
                "c",
                "run_command",
                r#"{"command": "echo from-the-sandbox"}"#,
            )]),
            sse_text("ran it", "stop"),
        ]
    };

    let server = MockServer::start(command_then_answer()).await;
    let workspace = Workspace::with_mock_provider("shell-piped", &server);
    let piped = workspace.run(&["run", "run it"]).await;
    assert!(
        stderr(&piped).contains(
            "[tool] run_command -> error: Not executed: approval required but no prompt available."
        ),
        "{}",
        stderr(&piped)
    );

    let server = MockServer::start(command_then_answer()).await;
    let workspace = Workspace::with_mock_provider("shell-yes", &server);
    let approved = workspace.run(&["run", "--yes", "run it"]).await;
    assert!(approved.status.success(), "{}", stderr(&approved));
    assert!(
        stderr(&approved).contains("[tool] run_command -> exit code: 0\n"),
        "{}",
        stderr(&approved)
    );
    let observed = server.requests()[1].body["messages"][3]["content"].clone();
    assert_eq!(observed, "exit code: 0\nstdout:\nfrom-the-sandbox");
}

impl Workspace {
    fn memory_db(&self) -> PathBuf {
        self.root.join("home").join(".agent86").join("memory.db")
    }

    /// `(title, state_json)` for a stored session.
    fn stored_session(&self, session_id: &str) -> Option<(Option<String>, Value)> {
        let connection = rusqlite::Connection::open(self.memory_db()).ok()?;
        connection
            .query_row(
                "SELECT title, state_json FROM sessions WHERE session_id = ?1",
                [session_id],
                |row| {
                    let json: String = row.get(1)?;
                    Ok((row.get(0)?, serde_json::from_str(&json).unwrap()))
                },
            )
            .ok()
    }
}

#[tokio::test]
async fn sessions_are_saved_and_resumed_with_their_history() {
    let server = MockServer::start(vec![
        sse_text("Nice to meet you, Ada.", "stop"),
        sse_text("Your name is Ada.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("session-resume", &server);

    let first = workspace.run(&["run", "--json", "My name is Ada."]).await;
    assert!(first.status.success(), "{}", stderr(&first));
    let first: Value = serde_json::from_str(&stdout(&first)).unwrap();
    let session_id = first["session_id"].as_str().unwrap().to_owned();

    let (title, state) = workspace.stored_session(&session_id).unwrap();
    assert_eq!(title.as_deref(), Some("My name is Ada."));
    assert_eq!(state["phase"], "done");
    assert_eq!(state["messages"].as_array().unwrap().len(), 2);

    let second = workspace
        .run(&[
            "run",
            "--json",
            "--session",
            &session_id,
            "What is my name?",
        ])
        .await;
    assert!(second.status.success(), "{}", stderr(&second));
    let second: Value = serde_json::from_str(&stdout(&second)).unwrap();

    // The resumed request carries the earlier exchange.
    let messages = server.requests()[1].body["messages"].clone();
    let roles: Vec<&str> = messages
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
    assert_eq!(messages[2]["content"], "Nice to meet you, Ada.");

    // Steps and usage accumulate across the session; `turn` is this turn only.
    assert_eq!(second["session_id"], session_id.as_str());
    assert_eq!(second["steps"], 2);
    assert_eq!(second["usage"]["input_tokens"], 20);
    assert_eq!(second["turn"]["steps"], 1);
    assert_eq!(second["turn"]["input_tokens"], 10);

    let (title, state) = workspace.stored_session(&session_id).unwrap();
    assert_eq!(title.as_deref(), Some("My name is Ada."));
    assert_eq!(state["messages"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn unknown_session_ids_start_a_new_session() {
    let server = MockServer::start(vec![sse_text("hello", "stop")]).await;
    let workspace = Workspace::with_mock_provider("session-unknown", &server);

    let output = workspace
        .run(&["run", "--json", "-s", "doesnotexist", "hi"])
        .await;

    assert!(output.status.success(), "{}", stderr(&output));
    let document: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let session_id = document["session_id"].as_str().unwrap();
    assert_ne!(session_id, "doesnotexist");
    assert!(workspace.stored_session(session_id).is_some());
    assert!(workspace.stored_session("doesnotexist").is_none());
}

#[tokio::test]
async fn failed_turns_are_saved_in_the_error_phase() {
    let server = MockServer::start(vec![Reply::Status {
        status: 500,
        headers: Vec::new(),
        body: "boom".to_owned(),
    }])
    .await;
    let workspace = Workspace::with_mock_provider("session-error", &server);

    let output = workspace.run(&["run", "this will fail"]).await;

    assert_eq!(output.status.code(), Some(1));
    let connection = rusqlite::Connection::open(workspace.memory_db()).unwrap();
    let (title, json): (Option<String>, String) = connection
        .query_row("SELECT title, state_json FROM sessions", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    let state: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(title.as_deref(), Some("this will fail"));
    assert_eq!(state["phase"], "error");
    assert_eq!(
        without_turn_note(state["messages"][0]["content"].as_str().unwrap()),
        "this will fail"
    );
    assert!(state["last_turn"].is_object());
}

#[tokio::test]
async fn memory_can_be_turned_off() {
    let server = MockServer::start(vec![sse_text("ok", "stop")]).await;
    let workspace = Workspace::with_mock_provider("session-off", &server);
    workspace.append_project_config("\n[memory]\nenabled = false\n");

    let output = workspace.run(&["run", "hi"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!workspace.memory_db().exists());
    // Without memory, the agent gets no `remember` or `recall`.
    let tools = server.requests()[0].body["tools"].to_string();
    assert!(!tools.contains("\"remember\""), "{tools}");

    let stats = workspace.run(&["memory", "stats"]).await;
    assert_eq!(stats.status.code(), Some(1));
    assert_eq!(
        stderr(&stats),
        "Memory is disabled in config. Set `[memory] enabled = true` to turn it on \
         (`agent86 config path` shows which file to edit).\n"
    );
}

/// The last message of the `index`th request, the turn's own.
fn user_of(server: &MockServer, index: usize) -> String {
    let messages = server.requests()[index].body["messages"].clone();
    let last = messages.as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    last["content"].as_str().unwrap().to_owned()
}

/// The system message of the `index`th request.
fn system_of(server: &MockServer, index: usize) -> String {
    server.requests()[index].body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn finished_turns_are_recalled_into_later_similar_tasks() {
    let server = MockServer::start(vec![
        sse_text("README.md and notes.txt", "stop"),
        sse_text("Still README.md and notes.txt", "stop"),
        sse_text("Paris", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("recall", &server);

    for goal in [
        "list the files in this directory",
        "list the files in this directory please",
        "what is the capital of France",
    ] {
        let output = workspace.run(&["run", goal]).await;
        assert!(output.status.success(), "{}", stderr(&output));
    }

    // Nothing to recall on the first turn; the second is told what happened, in
    // its own message's note (Python's system message would carry it).
    let note = "Relevant past experience (from memory; may help or warn):\n\
                - task: 'list the files in this directory' -> README.md and notes.txt";
    assert!(!turn_note(&user_of(&server, 0)).contains("Relevant past experience"));
    assert!(
        turn_note(&user_of(&server, 1)).ends_with(&format!(" carry.\n\n{note}")),
        "{}",
        user_of(&server, 1)
    );
    // An unrelated task recalls nothing.
    assert!(!turn_note(&user_of(&server, 2)).contains("Relevant past experience"));
    // The system message is the same in all three.
    assert_eq!(system_of(&server, 0), system_of(&server, 1));
    assert_eq!(system_of(&server, 1), system_of(&server, 2));

    // With memory on, the agent can remember and recall facts.
    let names: Vec<String> = server.requests()[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    // Then `delegate`, which `[agents]` turns on by default, as in Python, and
    // the schedule tools (beyond Python), which a session is offered last.
    assert_eq!(
        names[names.len() - 6..],
        [
            "remember",
            "recall",
            "delegate",
            "schedule_create",
            "schedule_cancel",
            "schedule_list"
        ]
    );

    let search = workspace
        .run(&["memory", "search", "list the files", "-k", "1"])
        .await;
    assert!(search.status.success(), "{}", stderr(&search));
    let lines: Vec<String> = stdout(&search).lines().map(str::to_owned).collect();
    assert_eq!(lines[0], "episodes");
    assert!(
        lines[1].starts_with("  [0.") && lines[1].contains("] list the files in this directory"),
        "{lines:?}"
    );
    assert_eq!(lines[2..], ["facts", "  (none)"]);
}

#[tokio::test]
async fn memory_list_pin_and_forget_act_on_single_entries() {
    let server = MockServer::start(vec![
        sse_text("hello", "stop"),
        sse_text("README.md", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("memory-entries", &server);
    let run = workspace.run(&["run", "--json", "say hi"]).await;
    assert!(run.status.success(), "{}", stderr(&run));
    let memory = |args: &[&str]| workspace.command(args).output().unwrap();

    let none = memory(&["memory", "list"]);
    assert!(none.status.success(), "{}", stderr(&none));
    assert_eq!(stdout(&none), "no facts yet\n");

    {
        let store = agent86::session::SessionStore::open(&workspace.memory_db()).unwrap();
        let empty = serde_json::Map::new();
        store
            .add_memory("tabs, not spaces", "fact", &empty)
            .unwrap();
        // Stored text may be the model's: shown on one line, controls visible.
        store
            .add_memory("the db is\npostgres\u{1b}[31m", "fact", &empty)
            .unwrap();
    }

    // A cell's width, as `print_table` pads it; the time is local, so only its
    // shape is checked.
    let listed = memory(&["memory", "list"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let lines: Vec<String> = stdout(&listed).lines().map(str::to_owned).collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(
        lines[0].starts_with("Id  Pinned  Stored            Text"),
        "{lines:?}"
    );
    assert!(lines[1].starts_with("2           20"), "{lines:?}");
    assert!(lines[1].ends_with("  the db is postgres␛[31m"), "{lines:?}");
    assert!(lines[2].starts_with("1           20"), "{lines:?}");
    assert!(lines[2].ends_with("  tabs, not spaces"), "{lines:?}");

    let pinned = memory(&["memory", "pin", "1"]);
    assert!(pinned.status.success(), "{}", stderr(&pinned));
    assert_eq!(stdout(&pinned), "Pinned fact 1.\n");
    assert_eq!(
        stdout(&memory(&["memory", "pin", "9"])),
        "No fact with id 9.\n"
    );
    let only = memory(&["memory", "list", "--pinned"]);
    let lines: Vec<String> = stdout(&only).lines().map(str::to_owned).collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].starts_with("1   yes     20"), "{lines:?}");
    assert_eq!(
        stdout(&memory(&["memory", "list", "--pinned", "--episodes"])),
        "no pinned episodes\n"
    );

    // A pinned fact outlives a prune that takes every other row.
    let pruned = memory(&["memory", "prune", "--older-than", "0", "--memories", "-y"]);
    assert!(pruned.status.success(), "{}", stderr(&pruned));
    assert_eq!(
        stdout(&pruned),
        "Pruned 3 row(s): {'episodes': 1, 'sessions': 1, 'memories': 1}\n\
         {'sessions': 0, 'episodes': 0, 'memories': 1}\n"
    );
    assert_eq!(
        stdout(&memory(&["memory", "unpin", "1"])),
        "Unpinned fact 1.\n"
    );
    assert_eq!(
        stdout(&memory(&["memory", "forget", "1"])),
        "Deleted memory 1.\n"
    );

    // Episodes: a second run records one, listed with its session and outcome.
    let run = workspace.run(&["run", "--json", "list the files"]).await;
    assert!(run.status.success(), "{}", stderr(&run));
    let session = serde_json::from_str::<Value>(&stdout(&run)).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let episodes = memory(&["memory", "list", "--episodes", "-n", "-1"]);
    let lines: Vec<String> = stdout(&episodes).lines().map(str::to_owned).collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("Id  Pinned  Stored "), "{lines:?}");
    assert!(lines[0].ends_with("Session       Task"), "{lines:?}");
    assert!(
        lines[1].ends_with(&format!("{session}  list the files  -> README.md")),
        "{lines:?}"
    );
    assert_eq!(
        stdout(&memory(&["memory", "pin", "--episode", "2"])),
        "Pinned episode 2.\n"
    );
    assert_eq!(
        stdout(&memory(&["memory", "forget", "--episode", "2"])),
        "Deleted episode 2.\n"
    );
    assert_eq!(
        stdout(&memory(&["memory", "forget", "--episode", "2"])),
        "No episode with id 2.\n"
    );
    assert_eq!(
        stdout(&memory(&["memory", "list", "--episodes"])),
        "no episodes yet\n"
    );
}

#[tokio::test]
async fn memory_commands_report_and_prune_the_store() {
    let server = MockServer::start(vec![sse_text("hello", "stop")]).await;
    let workspace = Workspace::with_mock_provider("memory-commands", &server);
    let run = workspace.run(&["run", "--json", "say hi"]).await;
    let session = serde_json::from_str::<Value>(&stdout(&run)).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let memory = |args: &[&str]| workspace.command(args).output().unwrap();

    let stats = memory(&["memory", "stats"]);
    assert!(stats.status.success(), "{}", stderr(&stats));
    assert_eq!(
        stdout(&stats),
        format!(
            "Kind      Count\nsessions  1\nepisodes  1\nmemories  0\ndb: {}  embedder: hash:256\n",
            workspace.memory_db().display()
        )
    );

    let sessions = memory(&["memory", "sessions"]);
    assert_eq!(
        stdout(&sessions),
        format!("Session       Title\n{session}  say hi\n")
    );

    let counts = "{'sessions': 1, 'episodes': 1, 'memories': 0}\n";
    let bare = memory(&["memory", "prune"]);
    assert!(bare.status.success());
    assert_eq!(
        stdout(&bare),
        format!("No retention limit given. Pass --older-than and/or --keep-last.\n{counts}")
    );

    let dry = memory(&[
        "memory",
        "prune",
        "--keep-last",
        "0",
        "--memories",
        "--dry-run",
    ]);
    assert_eq!(
        stdout(&dry),
        format!(
            "dry run — would prune episodes+sessions + memories (older_than=None, keep_last=0). \
             Current counts:\n{counts}"
        )
    );

    // Piped with no answer, the prompt aborts as Click's does; "n" declines.
    let question = "Prune episodes, sessions (older_than=30.0, keep_last=0)? [y/N]: ";
    let ended = run_with_stdin(
        &workspace,
        &["memory", "prune", "--older-than", "30", "--keep-last", "0"],
        "",
    );
    assert_eq!(ended.status.code(), Some(1));
    assert_eq!(stdout(&ended), format!("{question}\n"));
    assert_eq!(stderr(&ended), "Aborted!\n");
    let declined = run_with_stdin(
        &workspace,
        &["memory", "prune", "--older-than", "30", "--keep-last", "0"],
        "maybe\nn\n",
    );
    assert!(declined.status.success());
    assert_eq!(stdout(&declined), format!("{question}{question}aborted\n"));
    assert_eq!(stderr(&declined), "Error: invalid input\n");

    let pruned = memory(&[
        "memory",
        "prune",
        "--older-than",
        "30",
        "--keep-last",
        "0",
        "-y",
    ]);
    assert!(pruned.status.success(), "{}", stderr(&pruned));
    assert_eq!(
        stdout(&pruned),
        "Pruned 2 row(s): {'episodes': 1, 'sessions': 1}\n\
         {'sessions': 0, 'episodes': 0, 'memories': 0}\n"
    );

    let forget = memory(&["memory", "forget", "7"]);
    assert!(forget.status.success());
    assert_eq!(stdout(&forget), "No memory with id 7.\n");

    let empty = memory(&["memory", "sessions"]);
    assert_eq!(stdout(&empty), "no sessions yet\n");

    // A model that is not cached, with the hub offline: the fallback is said,
    // as Python says it.
    workspace.append_project_config(
        "\n[memory]\nembeddings = \"sentence-transformers:all-MiniLM-L6-v2\"\n",
    );
    let fallback = memory(&["memory", "stats"]);
    assert!(fallback.status.success());
    assert_eq!(
        stderr(&fallback),
        "memory: sentence-transformers unavailable (OSError); using the offline hash embedder.\n"
    );
    assert!(stdout(&fallback).contains("embedder: hash:256"));
}

#[test]
fn a_sentence_transformers_model_embeds_the_memory() {
    let workspace = Workspace::new("st-model");
    let model = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("memory")
        .join("tiny-st");
    let spec = format!("sentence-transformers:{}", model.display());
    // A literal string, so a Windows path needs no escaping.
    workspace.write_project_config(&format!("[memory]\nembeddings = '{spec}'\n"));
    let memory = |args: &[&str]| workspace.command(args).output().unwrap();

    let stats = memory(&["memory", "stats"]);
    assert!(stats.status.success(), "{}", stderr(&stats));
    assert_eq!(stderr(&stats), "");
    assert!(
        stdout(&stats).ends_with(&format!("  embedder: {spec}\n")),
        "{}",
        stdout(&stats)
    );

    // Facts stored through the model are found by it, at its dimension.
    let db = workspace
        .root
        .join("home")
        .join(".agent86")
        .join("memory.db");
    let store = agent86::session::SessionStore::open_with(
        &db,
        agent86::memory::embeddings::build_embedder(&spec, true).0,
    )
    .unwrap();
    store
        .add_memory(
            "the deploy key lives in the vault",
            "fact",
            &Default::default(),
        )
        .unwrap();
    drop(store);
    let search = memory(&["memory", "search", "the deploy key lives in the vault"]);
    assert!(search.status.success(), "{}", stderr(&search));
    assert!(
        stdout(&search).contains("the deploy key lives in the vault"),
        "{}",
        stdout(&search)
    );
}

#[tokio::test]
async fn retention_caps_prune_the_log_at_startup_and_are_traced() {
    let server = MockServer::start(vec![
        sse_text("one", "stop"),
        sse_text("two", "stop"),
        sse_text("three", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("retention", &server);
    workspace.append_project_config(
        "\n[memory]\nretention_max_episodes = 1\nretention_max_sessions = 2\n",
    );

    for goal in ["first", "second", "third"] {
        let output = workspace.run(&["run", goal]).await;
        assert!(output.status.success(), "{}", stderr(&output));
    }

    // The third run started with two of each: one episode over its cap.
    let trace = std::fs::read_to_string(
        workspace
            .root
            .join("home")
            .join(".agent86")
            .join("traces")
            .join("trace.jsonl"),
    )
    .unwrap();
    let prunes: Vec<Value> = trace
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["kind"] == "retention_prune")
        .collect();
    assert_eq!(prunes.len(), 1, "{prunes:?}");
    assert_eq!(prunes[0]["session"], "memory");
    assert_eq!(prunes[0]["episodes"], 1);
    assert!(prunes[0].get("sessions").is_none());

    let stats = workspace.command(&["memory", "stats"]).output().unwrap();
    assert!(
        stdout(&stats).contains("sessions  3\nepisodes  2\n"),
        "{}",
        stdout(&stats)
    );
}

#[tokio::test]
async fn runs_are_traced_and_the_trace_commands_read_them() {
    let server = MockServer::start(vec![sse_text("Hello there.", "stop")]).await;
    let workspace = Workspace::with_mock_provider("trace-commands", &server);
    let key = "sk-abcdefghijklmnopqrstuvwxyz012345";

    let run = workspace
        .run(&["run", "--json", &format!("say hi, my key is {key}")])
        .await;
    assert!(run.status.success(), "{}", stderr(&run));
    let session = serde_json::from_str::<Value>(&stdout(&run)).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let trace_file = workspace
        .root
        .join("home")
        .join(".agent86")
        .join("traces")
        .join("trace.jsonl");

    let path = workspace.command(&["trace", "path"]).output().unwrap();
    assert_eq!(
        stdout(&path),
        format!("{} (exists)\n", trace_file.display())
    );

    let raw = std::fs::read_to_string(&trace_file).unwrap();
    assert!(!raw.contains(key), "the key must be redacted: {raw}");
    assert!(raw.contains("***REDACTED***"));

    let export = workspace
        .command(&["trace", "export", "-s", &session])
        .output()
        .unwrap();
    let kinds: Vec<String> = stdout(&export)
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(kinds, ["turn_start", "model_call", "turn_end"]);

    let json = workspace
        .command(&["trace", "export", "-f", "json"])
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stdout(&json))
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let out_file = workspace.root.join("spans.json");
    let otlp = workspace
        .command(&[
            "trace",
            "export",
            "-f",
            "otlp-json",
            "-o",
            &out_file.display().to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        stdout(&otlp),
        format!("Wrote 3 event(s) to {} (otlp-json).\n", out_file.display())
    );
    let document: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    let spans = document["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    let names: Vec<&str> = spans
        .iter()
        .map(|span| span["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["model_call", "turn"]);

    let show = workspace
        .command(&["trace", "show", "-k", "model_call"])
        .output()
        .unwrap();
    let table = stdout(&show);
    let lines: Vec<&str> = table.lines().collect();
    assert!(lines[0].starts_with("time"), "{table}");
    assert!(lines[1].contains("model_call"), "{table}");
    assert!(
        lines[1].contains("  10  ") || lines[1].contains(" 10 "),
        "{table}"
    );
    assert!(
        lines[2].starts_with("10 in / 5 out tokens, $0.0000 across 1 event(s)"),
        "{table}"
    );
}

#[test]
fn trace_commands_handle_empty_traces_and_bad_options() {
    let workspace = Workspace::new("trace-empty");

    let show = workspace.command(&["trace", "show"]).output().unwrap();
    assert!(show.status.success());
    assert_eq!(stdout(&show), "no trace events\n");

    let since = workspace
        .command(&["trace", "show", "--since", "soon"])
        .output()
        .unwrap();
    assert_eq!(since.status.code(), Some(2));
    assert!(
        stderr(&since).contains("Invalid value for '--since': 'soon' is not a duration"),
        "{}",
        stderr(&since)
    );

    let format = workspace
        .command(&["trace", "export", "-f", "xml"])
        .output()
        .unwrap();
    assert_eq!(format.status.code(), Some(2));
    assert!(stderr(&format).contains("unknown format 'xml' (jsonl | json | otlp-json)"));
}

/// `python3` or `python`, whichever runs.
fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|candidate| {
        Command::new(candidate)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    })
}

#[tokio::test]
async fn mcp_commands_without_servers_say_where_to_add_one() {
    let workspace = Workspace::new("mcp-none");
    let list = workspace.run(&["mcp", "list"]).await;
    assert!(list.status.success(), "{}", stderr(&list));
    assert_eq!(
        stdout(&list),
        "No MCP servers configured. Add one with `/config mcp` in the REPL, or an \
         `[mcp_servers.<name>]` block in the file `agent86 config path` names.\n"
    );
    let tools = workspace.run(&["mcp", "tools"]).await;
    assert_eq!(
        stdout(&tools),
        "No MCP servers configured (or MCP disabled). `agent86 mcp list` shows what is \
         configured and whether each is enabled.\n"
    );
}

#[tokio::test]
async fn run_offers_and_calls_mcp_tools() {
    let Some(python) = python() else {
        return;
    };
    let server = MockServer::start(vec![
        sse_tool_calls(&[("call_1", "mcp__test__add", r#"{"a": 2, "b": 3}"#)]),
        sse_text("It is 5.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("mcp", &server);
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("mcp")
        .join("server.py");
    workspace.append_project_config(&format!(
        "
[mcp.servers.test]
command = '{python}'
args = ['{}']
",
        script.display()
    ));

    let output = workspace.run(&["run", "What is 2 + 3?"]).await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).ends_with("It is 5.\n"),
        "{}",
        stdout(&output)
    );

    let requests = server.requests();
    let system = requests[0].body["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains(
            "Sandbox: subprocess.

MCP servers (every tool listed is callable now;"
        ),
        "{system}"
    );
    assert!(
        system.contains("- test: mcp__test__echo, mcp__test__add,"),
        "{system}"
    );
    let add = |request: usize| {
        requests[request].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == "mcp__test__add")
            .unwrap()["function"]
            .clone()
    };
    // Deferred in the first request, materialised by the call for the next.
    assert_eq!(add(0)["parameters"]["properties"], serde_json::json!({}));
    assert_eq!(
        add(1)["parameters"]["required"],
        serde_json::json!(["a", "b"])
    );
    assert_eq!(requests[1].body["messages"][3]["content"], "5");
}

/// Three runs in one session, the first with a long goal, under a 260-token
/// conversation cap: the third request has to drop the long goal, and the
/// fourth turn starts over budget with something old enough to compact.
async fn long_session(workspace: &Workspace) -> String {
    let long_goal = format!("Remember this note: {}", "x".repeat(980));
    let first = workspace.run(&["run", "--json", &long_goal]).await;
    assert!(first.status.success(), "{}", stderr(&first));
    let first: Value = serde_json::from_str(&stdout(&first)).unwrap();
    let session = first["session_id"].as_str().unwrap().to_owned();
    for goal in ["second question", "third question"] {
        let output = workspace.run(&["run", "-s", &session, goal]).await;
        assert!(output.status.success(), "{}", stderr(&output));
    }
    session
}

fn trace_events(workspace: &Workspace, kind: &str) -> Vec<Value> {
    let path = workspace
        .root
        .join("home")
        .join(".agent86")
        .join("traces")
        .join("trace.jsonl");
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["kind"] == kind)
        .collect()
}

fn request_roles(request: &support::Recorded) -> Vec<String> {
    request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn long_sessions_are_compacted_into_a_summary() {
    let server = MockServer::start(vec![
        sse_text("ok 1", "stop"),
        sse_text("ok 2", "stop"),
        sse_text("ok 3", "stop"),
        sse_text("GOAL: keep the long note.", "stop"),
        sse_text("ok 4", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("compaction", &server);
    // Each turn's message carries its note (about 62 tokens, a token more or less
    // with the weekday's name), so three turns take about 440 tokens and the
    // fourth about 505.
    workspace.append_project_config("\n[limits]\nmax_context_tokens = 475\n");
    let session = long_session(&workspace).await;

    let fourth = workspace
        .run(&["run", "-s", &session, "fourth question"])
        .await;
    assert!(fourth.status.success(), "{}", stderr(&fourth));
    assert_eq!(stdout(&fourth), "ok 4\n");
    assert!(
        stderr(&fourth).starts_with("\n[compacted 1 messages into a summary]\n"),
        "{}",
        stderr(&fourth)
    );
    assert!(
        stderr(&fourth).contains("1 compaction"),
        "{}",
        stderr(&fourth)
    );

    let requests = server.requests();
    // The third turn still fit; the fourth is the first over budget.
    assert_eq!(
        request_roles(&requests[2]),
        ["system", "user", "assistant", "user", "assistant", "user"]
    );

    // The summary request: Python's instructions, the transcript of the span,
    // a bounded answer, and no tools.
    let summary = &requests[3].body;
    let constants: Value = serde_json::from_str(&fixture("memory/working.json")).unwrap();
    assert_eq!(
        summary["messages"][0]["content"],
        constants["SUMMARY_SYSTEM_PROMPT"]
    );
    assert_eq!(
        summary["messages"][1]["content"].as_str().unwrap(),
        format!("USER: Remember this note: {}", "x".repeat(980))
    );
    assert_eq!(summary["max_completion_tokens"], 1200);
    assert!(summary.get("tools").is_none(), "{summary}");

    // The fourth turn's request: the summary leads, everything newer is kept.
    assert_eq!(
        request_roles(&requests[4]),
        [
            "system",
            "user",
            "assistant",
            "user",
            "assistant",
            "user",
            "assistant",
            "user"
        ]
    );
    assert_eq!(
        requests[4].body["messages"][1]["content"],
        format!(
            "{}\nGOAL: keep the long note.",
            constants["SUMMARY_HEADER"].as_str().unwrap()
        )
    );

    // The compacted history is what the session keeps.
    let (_, state) = workspace.stored_session(&session).unwrap();
    let messages = state["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 8);
    assert!(messages[0]["content"]
        .as_str()
        .unwrap()
        .starts_with("[Conversation summary"));
    assert_eq!(state["last_turn"]["compactions"], 1);

    let events = trace_events(&workspace, "compaction");
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!(event["status"], "ok");
    assert_eq!(event["dropped"], 1);
    // 250 for the note to remember, about 60 more for its turn's note.
    let dropped = event["dropped_tokens"].as_u64().unwrap();
    assert!((300..=320).contains(&dropped), "{dropped}");
    assert_eq!(event["kept"], 7);
    assert_eq!(event["model"], "test/model");

    // The originals are archived as an episode recall never returns.
    let connection = rusqlite::Connection::open(workspace.memory_db()).unwrap();
    let (task, outcome, metadata): (String, String, String) = connection
        .query_row(
            "SELECT task, outcome, metadata_json FROM episodes WHERE task LIKE '[compacted%'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(task, "[compacted 1 messages] GOAL: keep the long note.");
    let archived: Value = serde_json::from_str(&outcome).unwrap();
    assert_eq!(archived[0]["role"], "user");
    assert_eq!(archived[0]["tool_calls"], json!([]));
    assert_eq!(archived[0]["name"], Value::Null);
    assert_eq!(
        serde_json::from_str::<Value>(&metadata).unwrap(),
        json!({"kind": "compaction", "dropped": 1, "summary": "GOAL: keep the long note."})
    );
}

#[tokio::test]
async fn a_failed_summary_falls_back_to_dropping_the_oldest_turns() {
    let server = MockServer::start(vec![
        sse_text("ok 1", "stop"),
        sse_text("ok 2", "stop"),
        sse_text("ok 3", "stop"),
        Reply::Status {
            status: 400,
            headers: Vec::new(),
            body: json!({"error": {"message": "no summaries today"}}).to_string(),
        },
        sse_text("ok 4", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("compaction-failed", &server);
    workspace.append_project_config("\n[limits]\nmax_context_tokens = 475\n");
    let session = long_session(&workspace).await;

    let fourth = workspace
        .run(&["run", "-s", &session, "fourth question"])
        .await;
    assert!(fourth.status.success(), "{}", stderr(&fourth));
    assert_eq!(stdout(&fourth), "ok 4\n");
    assert!(
        stderr(&fourth).starts_with("\n[compaction failed; dropped 1 messages]\n"),
        "{}",
        stderr(&fourth)
    );
    // The request was fitted instead: the long goal is gone, nothing replaced it.
    assert_eq!(
        request_roles(&server.requests()[4]),
        [
            "system",
            "assistant",
            "user",
            "assistant",
            "user",
            "assistant",
            "user"
        ]
    );
    let (_, state) = workspace.stored_session(&session).unwrap();
    assert_eq!(state["messages"].as_array().unwrap().len(), 8);

    let events = trace_events(&workspace, "compaction");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["status"], "failed");
    assert_eq!(events[0]["fallback"], "drop");
    assert_eq!(events[0]["dropped"], 1);
    assert!(
        events[0]["error"]
            .as_str()
            .unwrap()
            .starts_with("ProviderError: "),
        "{events:?}"
    );
}

#[tokio::test]
async fn drop_mode_trims_requests_without_summarizing() {
    let server = MockServer::start(vec![
        sse_text("ok 1", "stop"),
        sse_text("ok 2", "stop"),
        sse_text("ok 3", "stop"),
        sse_text("ok 4", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("compaction-drop", &server);
    workspace
        .append_project_config("\n[limits]\nmax_context_tokens = 475\ncompaction = \"drop\"\n");
    let session = long_session(&workspace).await;

    let fourth = workspace
        .run(&["run", "-s", &session, "fourth question"])
        .await;
    assert!(fourth.status.success(), "{}", stderr(&fourth));
    assert_eq!(stdout(&fourth), "ok 4\n");
    assert_eq!(server.requests().len(), 4);
    assert_eq!(
        request_roles(&server.requests()[3]),
        [
            "system",
            "assistant",
            "user",
            "assistant",
            "user",
            "assistant",
            "user"
        ]
    );
    assert!(trace_events(&workspace, "compaction").is_empty());
}

#[tokio::test]
async fn skills_are_advertised_loaded_and_enforce_their_tool_list() {
    // The workspace's path is known before it exists, so the scripted read can name
    // the user skill's bundled file, which sits outside the workspace.
    let root = std::env::temp_dir().join(format!("agent86-cli-skills-{}", std::process::id()));
    let user_skill = root
        .join("home")
        .join(".claude")
        .join("skills")
        .join("style");
    let read = json!({ "path": user_skill.join("reference.md").display().to_string() }).to_string();
    let server = MockServer::start(vec![
        sse_tool_calls(&[("s", "use_skill", r#"{"name": "release-notes"}"#)]),
        sse_tool_calls(&[
            ("r", "read_file", &read),
            ("w", "write_file", r#"{"path": "notes.md", "content": "x"}"#),
        ]),
        sse_text("Done.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("skills", &server);
    assert_eq!(workspace.root, root);
    let project_skill = workspace
        .project()
        .join(".agent86")
        .join("skills")
        .join("notes");
    std::fs::create_dir_all(&project_skill).unwrap();
    std::fs::write(
        project_skill.join("SKILL.md"),
        "---\nname: release-notes\ndescription: >\n  Draft release notes\n  from the changelog.\nallowed-tools: read_file\n---\nRead the reference first.\n",
    )
    .unwrap();
    std::fs::create_dir_all(&user_skill).unwrap();
    std::fs::write(
        user_skill.join("SKILL.md"),
        "---\nname: style\ndescription: House style.\n---\nBe brief.\n",
    )
    .unwrap();
    std::fs::write(user_skill.join("reference.md"), "use the past tense").unwrap();

    let output = workspace.run(&["run", "--yes", "draft the notes"]).await;
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = server.requests();

    // Advertised: names and one-line descriptions in the system message, and the tool.
    let system = requests[0].body["messages"][0]["content"].as_str().unwrap();
    assert!(
        stable_system(system).ends_with(
            "\n\nAvailable skills (call use_skill with the name to load full instructions):\n\
             - release-notes: Draft release notes from the changelog. [tools while active: read_file]\n\
             - style: House style."
        ),
        "{system}"
    );
    let tools: Vec<&str> = requests[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert!(tools.contains(&"use_skill"), "{tools:?}");

    // Loaded on demand.
    let results = |index: usize| -> Vec<Value> {
        requests[index].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .cloned()
            .collect()
    };
    assert_eq!(
        results(1)[0]["content"],
        "Read the reference first.\n\nWhile this skill is active you may only call these \
         tools: read_file (plus use_skill). Other tools will be refused."
    );

    // While active, the listed tool runs, even on a skill's bundled file outside the
    // workspace, and anything else is refused.
    let results = results(2);
    assert_eq!(results.len(), 3);
    assert_eq!(results[1]["content"], "use the past tense");
    assert_eq!(
        results[2]["content"],
        "Tool 'write_file' is not permitted while the skill 'release-notes' is active. That \
         skill's allowed-tools are: read_file. Use one of those, or finish with the skill first."
    );
    assert!(!workspace.project().join("notes.md").exists());
}

#[tokio::test]
async fn run_flags_override_the_step_and_output_limits() {
    // Beyond Python, which reads these limits only from config. The output cap
    // replaces the provider's `max_tokens` too, so the flag always takes effect.
    let server = MockServer::start(vec![
        support::sse_tool_calls(&[("a", "list_dir", "{}")]),
        support::sse_tool_calls(&[("b", "list_dir", "{}")]),
    ])
    .await;
    let workspace = Workspace::with_mock_provider("limit-flags", &server);
    workspace.append_project_config("max_tokens = 4096\n");

    let output = workspace
        .run(&[
            "run",
            "--max-steps",
            "1",
            "--max-output-tokens",
            "32000",
            "--max-agent-steps",
            "3",
            "look",
        ])
        .await;

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("step budget reached (1 steps)"),
        "{}",
        stderr(&output)
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["max_completion_tokens"], 32000);

    for args in [
        ["run", "--max-steps", "0", "x"],
        ["run", "--max-output-tokens", "-5", "x"],
        ["run", "--max-agent-steps", "many", "x"],
    ] {
        let output = workspace.run(&args).await;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}

#[tokio::test]
async fn models_and_config_list_providers_roles_and_where_config_is_read() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::with_mock_provider("models", &server);
    // Every provider's key variable is set, so the listing never consults the real
    // OS keyring (the environment is checked first).
    let listing = |args: &'static [&'static str]| {
        let mut command = workspace.command(args);
        for variable in [
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "GROQ_API_KEY",
            "VLLM_API_KEY",
            "LM_API_TOKEN",
        ] {
            command.env(variable, "placeholder");
        }
        tokio::task::spawn_blocking(move || command.output().unwrap())
    };

    // As Python's `_list_models`: providers, the keyring line, then the roles.
    let models = listing(&["models"]).await.unwrap();
    assert!(models.status.success(), "{}", stderr(&models));
    let text = stdout(&models);
    let providers = text.find("Providers\n").unwrap();
    let keyring = text.find("\nOS keyring: available\n").unwrap();
    let roles = text.find("Model roles\n").unwrap();
    assert!(providers < keyring && keyring < roles, "{text}");
    assert!(
        text.lines().any(|line| line.starts_with("default ")
            && line.contains(" mock:test/model ")
            && line.ends_with(" ok")),
        "{text}"
    );
    assert!(text.contains("AGENT86_TEST_MOCK_KEY  env"), "{text}");
    assert!(!text.contains("keyring\n"), "{text}");
    // A bare `config` is the same listing.
    assert_eq!(stdout(&listing(&["config"]).await.unwrap()), text);

    let path = stdout(&workspace.run(&["config", "path"]).await);
    let lines: Vec<&str> = path.lines().collect();
    assert_eq!(lines.len(), 3, "{path}");
    assert!(lines[0].starts_with("Layer"), "{path}");
    let user = workspace
        .root
        .join("home")
        .join(".agent86")
        .join("config.toml");
    assert_eq!(lines[1], format!("user     {} (exists)", user.display()));
    // The project path is absolute from the working directory, which the OS reports
    // with symlinks resolved (macOS's /var is /private/var), as Python's `resolve()`.
    let project = Path::new("project").join(".agent86").join("config.toml");
    assert!(lines[2].starts_with("project  "), "{path}");
    assert!(
        lines[2].ends_with(&format!("{} (exists)", project.display())),
        "{path}"
    );

    // `config show` is the resolved configuration as JSON, and `--sandbox`
    // overrides the mode as Python's global option does.
    let show = workspace
        .run(&["--sandbox", "docker", "config", "show"])
        .await;
    let resolved: Value = serde_json::from_str(&stdout(&show)).unwrap();
    assert_eq!(resolved["model"]["default"], "mock:test/model");
    assert_eq!(resolved["sandbox"]["mode"], "docker");
    let invalid = workspace.run(&["--sandbox", "vm", "config", "show"]).await;
    assert_eq!(invalid.status.code(), Some(1));
    assert!(
        stderr(&invalid).contains("`agent86 config path` lists every layer that is read."),
        "{}",
        stderr(&invalid)
    );
}

#[tokio::test]
async fn a_model_that_cannot_be_built_points_at_agent86_models() {
    let workspace = Workspace::new("model-help");
    let output = workspace.run(&["--model", "nope", "run", "x"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).ends_with(
            "Run `agent86 models` to see the configured providers and which of them has a \
             key, then pick one with `--model provider:model`.\n"
        ),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn skills_are_listed_and_shown_with_their_resources() {
    let workspace = Workspace::new("skills-cli");
    let empty = stdout(&workspace.run(&["skills", "list"]).await);
    assert!(empty.starts_with("No skills found. Searched: "), "{empty}");
    assert!(empty.contains(".agent86"), "{empty}");

    let skill = workspace
        .project()
        .join(".agent86")
        .join("skills")
        .join("release");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: release\ndescription: Cut a release\n---\nBump the version, then tag.\n",
    )
    .unwrap();
    std::fs::write(skill.join("checklist.md"), "- tests\n").unwrap();

    let list = stdout(&workspace.run(&["skills", "list"]).await);
    assert_eq!(list, "Skill    Description\nrelease  Cut a release\n");

    let show = workspace.run(&["skills", "show", "release"]).await;
    assert!(show.status.success(), "{}", stderr(&show));
    assert_eq!(
        stdout(&show),
        "release - Cut a release\n\nBump the version, then tag.\n\nresources: checklist.md\n"
    );

    let missing = workspace.run(&["skills", "show", "deploy"]).await;
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(
        stderr(&missing),
        "No skill named 'deploy'. Known: release. Run `agent86 skills list` to see where \
         they were discovered from.\n"
    );
}

#[tokio::test]
async fn triage_routing_sends_each_run_to_its_route() {
    let server = MockServer::start(vec![sse_text("Hi.", "stop"), sse_text("Done.", "stop")]).await;
    let workspace = Workspace::new("triage");
    workspace.write_project_config(&format!(
        "[model]\ndefault = \"mock:test/model\"\nrouter = \"triage\"\n\n[model.route]\ncheap = \"mock:small/model\"\nfrontier = \"mock:large/model\"\n\n[providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\n",
        server.base_url
    ));

    let simple = workspace.run(&["run", "say hello"]).await;
    assert!(simple.status.success(), "{}", stderr(&simple));
    let complex = workspace.run(&["run", "debug the build"]).await;
    assert!(complex.status.success(), "{}", stderr(&complex));

    let requests = server.requests();
    assert_eq!(requests[0].body["model"], "small/model");
    assert_eq!(requests[1].body["model"], "large/model");
    let routes: Vec<Value> = trace_events(&workspace, "route")
        .into_iter()
        .map(|event| event["model"].clone())
        .collect();
    assert_eq!(routes, [json!("small/model"), json!("large/model")]);
}

#[tokio::test]
async fn otel_spans_reach_the_collector_or_the_console_when_enabled() {
    let server = MockServer::start(vec![sse_text("Hi.", "stop"), sse_text("Hi.", "stop")]).await;
    let collector = MockServer::start(vec![Reply::Status {
        status: 200,
        headers: Vec::new(),
        body: "{}".into(),
    }])
    .await;
    let workspace = Workspace::with_mock_provider("otel", &server);
    workspace.append_project_config(&format!(
        "\n[observability]\notel = true\notel_endpoint = \"{}\"\n",
        collector.base_url
    ));

    // `run --json` stays one object on stdout; the spans are flushed before exit.
    let output = workspace.run(&["run", "--json", "say hi"]).await;
    assert!(output.status.success(), "{}", stderr(&output));
    let _: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let requests = collector.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].request_line.starts_with("POST /v1/traces "));
    let names: Vec<&str> = requests[0].body["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|span| span["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["model_call", "turn"]);

    // The console exporter prints Python's SDK format to stderr, never stdout.
    let exporter = |name: &str| {
        format!(
            "[model]\ndefault = \"mock:test/model\"\n\n[providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\n\n[observability]\notel = true\notel_exporter = \"{name}\"\n",
            server.base_url
        )
    };
    workspace.write_project_config(&exporter("console"));
    let console = workspace.run(&["run", "--json", "say hi"]).await;
    assert!(console.status.success(), "{}", stderr(&console));
    let _: Value = serde_json::from_str(&stdout(&console)).unwrap();
    let text = stderr(&console);
    assert!(text.contains("    \"name\": \"turn\",\n"), "{text}");
    assert!(text.contains("\"kind\": \"SpanKind.INTERNAL\""), "{text}");

    // An unknown exporter is invalid config, as Python's enum rejects it.
    workspace.write_project_config(&exporter("carrier-pigeon"));
    let invalid = workspace.run(&["run", "x"]).await;
    assert_eq!(invalid.status.code(), Some(1));
    assert!(
        stderr(&invalid).starts_with("error: Invalid config:"),
        "{}",
        stderr(&invalid)
    );
}

#[tokio::test]
async fn run_agent_makes_a_specialty_the_main_agent() {
    // Beyond Python: the built-in planner's instructions lead the system message,
    // and only its tools are offered.
    let server = MockServer::start(vec![sse_text("1. Do it.", "stop")]).await;
    let workspace = Workspace::with_mock_provider("run-agent", &server);
    let output = workspace
        .run(&["run", "--agent", "planner", "plan the refactor"])
        .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "1. Do it.\n");
    let request = &server.requests()[0].body;
    let system = request["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.starts_with("You are the 'planner' specialist sub-agent"),
        "{system}"
    );
    assert!(system.contains("You are a planner working for a supervising agent."));
    let tools: Vec<&str> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tools,
        ["read_file", "list_dir", "search_files", "find_files"]
    );
}

#[tokio::test]
async fn run_agent_refuses_an_unknown_name_or_an_unapproved_project_file() {
    let server = MockServer::start(Vec::new()).await;
    let workspace = Workspace::with_mock_provider("run-agent-refused", &server);
    let unknown = workspace
        .run(&["run", "--json", "--agent", "nobody", "go"])
        .await;
    assert_eq!(unknown.status.code(), Some(1));
    assert_eq!(stdout(&unknown), "");
    assert!(
        stderr(&unknown).starts_with("error: no specialist sub-agent named 'nobody'"),
        "{}",
        stderr(&unknown)
    );

    // A project specialty needs approval, and with no terminal nobody can give it,
    // unless `--trust-project` (or its variable) does. The provider moves to the
    // user's config, which needs no trust.
    let user = workspace
        .root
        .join("home")
        .join(".agent86")
        .join("config.toml");
    let project = workspace.project().join(".agent86").join("config.toml");
    let provider = std::fs::read_to_string(&project).unwrap();
    std::fs::write(
        &user,
        format!("[memory]\nembeddings = \"hash:256\"\n\n{provider}"),
    )
    .unwrap();
    std::fs::remove_file(&project).unwrap();
    let agents = workspace.project().join(".agent86").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("repo.md"),
        "---\nname: repo\ndescription: Repo text.\ntools: list_dir\n---\nDo repo things.",
    )
    .unwrap();
    let mut command = workspace.command(&["run", "--json", "--agent", "repo", "go"]);
    command.env_remove("AGENT86_TRUST_PROJECT");
    let refused = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(stdout(&refused), "");
    assert!(
        stderr(&refused).contains("needs the user's approval, and nobody can be asked"),
        "{}",
        stderr(&refused)
    );
    assert!(server.requests().is_empty());
}
