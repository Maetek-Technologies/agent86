//! End-to-end tests of the interactive REPL (`agent86` with no subcommand), driven
//! through piped stdin against the local mock provider.

#[path = "../crates/agent86-core/tests/support/mod.rs"]
mod support;

use regex::Regex;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use support::{fixture, sse_text, MockServer, Reply};

/// An isolated home and project directory for one test.
struct Workspace {
    root: PathBuf,
}

impl Workspace {
    fn new(name: &str, server: &MockServer) -> Self {
        let root = std::env::temp_dir().join(format!("agent86-repl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home").join(".agent86")).unwrap();
        std::fs::create_dir_all(root.join("project").join(".agent86")).unwrap();
        // The default sentence-transformers model is not cached in the throwaway
        // home; the hash embedder keeps the sessions self-contained.
        std::fs::write(
            root.join("home").join(".agent86").join("config.toml"),
            "[memory]\nembeddings = \"hash:256\"\n",
        )
        .unwrap();
        let workspace = Self { root };
        workspace.write_config(&format!(
            "[model]\ndefault = \"mock:test/model\"\n\n[providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\n",
            server.base_url
        ));
        workspace
    }

    fn write_config(&self, text: &str) {
        std::fs::write(self.project().join(".agent86").join("config.toml"), text).unwrap();
    }

    fn project(&self) -> PathBuf {
        self.root.join("project")
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// Run `agent86 <args>` with `input` piped to stdin, then end of input.
    async fn repl(&self, args: &[&str], input: &str) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent86"));
        command
            .args(args)
            .current_dir(self.project())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("AGENT86_TEST_MOCK_KEY", "sk-test-0123456789abcdefghij")
            .env_remove("AGENT86_MODEL")
            .env_remove("AGENT86_SANDBOX")
            .env_remove("AGENT86_APPROVAL")
            // The tests write their own project file.
            .env("AGENT86_TRUST_PROJECT", "1")
            .env_remove("NO_COLOR")
            // No test may reach the Hugging Face hub or read the real cache.
            .env_remove("HF_HUB_CACHE")
            .env_remove("HF_HOME")
            .env_remove("HF_ENDPOINT")
            .env("HF_HUB_OFFLINE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let input = input.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut child = command.spawn().unwrap();
            // A command that fails early (a broken config, say) can exit before it
            // reads its input; the write then meets a closed pipe, which is not the
            // test's failure. Anything else is.
            let written = child.stdin.take().unwrap().write_all(input.as_bytes());
            if let Err(error) = written {
                assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
            }
            child.wait_with_output().unwrap()
        })
        .await
        .unwrap()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// The session id from the `session <id>` startup note.
fn session_id(text: &str) -> String {
    Regex::new(r"(?m)^session ([0-9a-f]{12})$")
        .unwrap()
        .captures(text)
        .unwrap_or_else(|| panic!("no session note in {text:?}"))[1]
        .to_owned()
}

#[tokio::test]
async fn piped_input_runs_turns_and_commands_until_end_of_input() {
    let server = MockServer::start(vec![Reply::Sse(fixture("openai/text.sse"))]).await;
    let workspace = Workspace::new("basic", &server);

    let output = workspace
        .repl(
            &[],
            "Say hello\n/cost\n/mode\n/mode bogus\n\n/nope\n/skills\n",
        )
        .await;

    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    let id = session_id(&text);
    // Durations vary; everything else is fixed.
    let text = Regex::new(r"· \d+\.\ds\n")
        .unwrap()
        .replace(&text, "· 0.0s\n");
    assert_eq!(
        text,
        format!(
            "session {id}\n\
             agent86> \n\
             agent86 Hello, world\n\
             — 1 step · 0 tools · 12 in / 3 out (4 cached) · cost n/a (unpriced model) · 0.0s\n\
             \n\
             agent86> steps 1  in 12  out 3 tok  cost n/a (unpriced model)\n\
             cache read 4  written 0 tok\n\
             agent86> approval mode: auto\n\
             agent86> unknown mode 'bogus' (ask|auto|deny)\n\
             agent86> agent86> unknown command /nope\n\
             agent86> no skills discovered\n\
             agent86> \n\
             bye\n"
        )
    );
    // No banner, no colour: stdout is not a terminal.
    assert!(!text.contains('╭') && !text.contains('\x1b'));
    let sent = &server.requests()[0];
    assert_eq!(sent.body["messages"][1]["role"], "user");
    assert_eq!(
        agent86::prompt::without_turn_note(sent.body["messages"][1]["content"].as_str().unwrap()),
        "Say hello"
    );
}

#[tokio::test]
async fn exit_and_quit_say_bye() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("exit", &server);

    for command in ["/exit\nignored\n", "/quit\n"] {
        let output = workspace.repl(&[], command).await;
        assert!(output.status.success());
        assert!(stdout(&output).ends_with("agent86> bye\n"), "{output:?}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn mentions_inline_files_and_report_what_was_not_attached() {
    let server = MockServer::start(vec![sse_text("Read it.", "stop")]).await;
    let workspace = Workspace::new("mentions", &server);
    std::fs::write(workspace.project().join("notes.txt"), "remember the milk\n").unwrap();

    let output = workspace
        .repl(&[], "Summarize @notes.txt and @missing.txt\n")
        .await;

    let text = stdout(&output);
    assert!(
        text.contains("agent86> @missing.txt: no such file or directory\n\nagent86 Read it.\n"),
        "{text}"
    );
    let sent = &server.requests()[0];
    assert_eq!(
        agent86::prompt::without_turn_note(sent.body["messages"][1]["content"].as_str().unwrap()),
        "Summarize @notes.txt and @missing.txt\n\n\
         --- @notes.txt (1 lines) ---\n```\nremember the milk\n```\n\n\
         --- @missing.txt (not attached) ---\nno such file or directory"
    );
    // The session is named after what the user typed, not the attached files.
    let listed = workspace.repl(&[], "/sessions\n").await;
    assert!(
        stdout(&listed).contains("Summarize @notes.txt and @missing.txt"),
        "{listed:?}"
    );
}

#[tokio::test]
async fn sessions_can_be_listed_and_resumed_by_id_or_prefix() {
    let server = MockServer::start(vec![
        Reply::Sse(fixture("openai/text.sse")),
        sse_text("You said hello.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("sessions", &server);

    let first = stdout(&workspace.repl(&[], "Say hello\n").await);
    let id = session_id(&first);

    let resumed = stdout(
        &workspace
            .repl(&["--resume", &id], "What did I say?\n")
            .await,
    );
    assert!(
        resumed.starts_with(&format!(
            "resumed session {id} (2 messages) - Say hello\nsession {id}\n"
        )),
        "{resumed}"
    );
    // The resumed history went to the model.
    let sent = &server.requests()[1];
    let messages = sent.body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[2]["content"], "Hello, world");

    let listing = stdout(
        &workspace
            .repl(&[], &format!("/sessions\n/resume {}\n/resume\n", &id[..8]))
            .await,
    );
    let rows = Regex::new(&format!(r"(?m)^{}  Say hello +just now$", &id[..8])).unwrap();
    assert!(
        listing.contains("Recent sessions\nSession   Title"),
        "{listing}"
    );
    assert!(rows.is_match(&listing), "{listing}");
    assert!(
        listing.contains(&format!(
            "agent86> resumed session {id} (4 messages) - Say hello\n"
        )),
        "{listing}"
    );

    let unknown = stdout(&workspace.repl(&["-r", "nope"], "").await);
    assert!(
        unknown.starts_with("no session 'nope' found; starting fresh\nsession "),
        "{unknown}"
    );
    let missing = stdout(&workspace.repl(&[], "/resume zzz\n").await);
    assert!(
        missing.contains("agent86> no session 'zzz' found\n"),
        "{missing}"
    );
}

#[tokio::test]
async fn clear_starts_a_new_session_and_memory_reports_it() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("clear", &server);

    let text = stdout(&workspace.repl(&[], "/memory\n/clear\n/memory\n").await);

    let id = session_id(&text);
    let memory =
        Regex::new(r"memory sessions (\d+)  episodes 0  facts 0  session ([0-9a-f]{12})").unwrap();
    let reports: Vec<(String, String)> = memory
        .captures_iter(&text)
        .map(|found| (found[1].to_owned(), found[2].to_owned()))
        .collect();
    assert_eq!(reports.len(), 2, "{text}");
    assert_eq!(reports[0], ("1".to_owned(), id.clone()));
    assert_eq!(reports[1].0, "2");
    assert_ne!(reports[1].1, id);
    assert!(text.contains("agent86> conversation cleared\n"), "{text}");
}

#[tokio::test]
async fn memory_off_means_nothing_to_resume() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("no-memory", &server);
    let config =
        std::fs::read_to_string(workspace.project().join(".agent86").join("config.toml")).unwrap();
    workspace.write_config(&format!("{config}\n[memory]\nenabled = false\n"));

    let text = stdout(&workspace.repl(&[], "/memory\n/sessions\n/resume x\n").await);

    assert!(text.contains("agent86> memory is disabled\n"), "{text}");
    let note = "memory is disabled - sessions are not saved, so there is nothing to resume";
    assert_eq!(text.matches(note).count(), 2, "{text}");
}

#[tokio::test]
async fn prompts_are_recorded_in_the_history_file_by_bash_rules() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("history", &server);

    workspace
        .repl(&[], "/cost\n/cost\n secret\n/mode auto\n")
        .await;

    let history =
        std::fs::read_to_string(workspace.home().join(".agent86").join("history")).unwrap();
    assert_eq!(history, "/cost\n/mode auto\n");
}

#[tokio::test]
async fn tools_model_and_config_commands_report_the_session() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("commands", &server);

    let text = stdout(
        &workspace
            .repl(
                &[],
                "/tools\n/model\n/model mock:other/model\n/model nope\n/config\n",
            )
            .await,
    );

    assert!(
        text.contains(
            "agent86> tools: delegate, edit_file, find_files, list_dir, python_exec, read_file, recall, remember, run_command, schedule_cancel, schedule_create, schedule_list, search_files, web_fetch, write_file\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "agent86> current model: openai:test/model\n\
             usage: /model <provider:model>  e.g. /model openrouter:anthropic/claude-3.7-sonnet\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("agent86> model: openai:other/model\n"),
        "{text}"
    );
    assert!(
        text.contains("agent86> Model reference 'nope' must be 'provider:model'"),
        "{text}"
    );
    assert!(text.contains("\"default\": \"mock:test/model\""), "{text}");
}

#[tokio::test]
async fn piped_turns_decline_side_effects() {
    let server = MockServer::start(vec![
        support::sse_tool_calls(&[("w", "write_file", r#"{"path": "x.txt", "content": "hi"}"#)]),
        sse_text("Could not write.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("approval", &server);

    let text = stdout(&workspace.repl(&[], "write x.txt\n").await);

    assert!(
        text.contains(
            "[tool] write_file -> error: Not executed: approval required but no prompt available.\n"
        ),
        "{text}"
    );
    assert!(!workspace.project().join("x.txt").exists());
}

#[tokio::test]
async fn provider_errors_are_reported_and_the_loop_goes_on() {
    let server = MockServer::start(vec![Reply::Status {
        status: 400,
        headers: Vec::new(),
        body: "{\"error\": \"bad request\"}".to_owned(),
    }])
    .await;
    let workspace = Workspace::new("errors", &server);

    let output = workspace.repl(&[], "hello\n/cost\n").await;

    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("agent86 \nerror: "), "{text}");
    assert!(text.contains("agent86> steps 0  in 0  out 0 tok"), "{text}");
    assert!(text.ends_with("agent86> \nbye\n"), "{text}");
}

#[tokio::test]
async fn an_unusable_model_cannot_start_the_repl() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("bad-model", &server);

    let output = workspace.repl(&["--model", "nope"], "").await;

    assert!(output.status.success());
    let text = stdout(&output);
    assert!(
        text.starts_with("Cannot start: Model reference 'nope' must be 'provider:model'"),
        "{text}"
    );
    assert!(!text.contains("agent86>"));
}

#[tokio::test]
async fn skills_lists_the_discovered_skills() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("skills", &server);
    let none = stdout(&workspace.repl(&[], "/skills\n").await);
    assert!(none.contains("agent86> no skills discovered\n"), "{none}");

    for (folder, text) in [
        (
            "b",
            "---\nname: lint\ndescription: \"Run the \\\"strict\\\" linters.\"\nallowed-tools: read_file run_command\n---\n",
        ),
        (
            "a",
            "---\nname: notes\ndescription: Draft release notes.\n---\n",
        ),
    ] {
        let dir = workspace
            .project()
            .join(".agent86")
            .join("skills")
            .join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), text).unwrap();
    }
    let text = stdout(&workspace.repl(&[], "/skills\n/tools\n").await);
    assert!(
        text.contains(
            "agent86> notes\n  Draft release notes.\nlint\n  Run the \"strict\" linters.\n  tools while active: read_file, run_command\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(", run_command, schedule_cancel, schedule_create, schedule_list, search_files, use_skill, web_fetch,"),
        "{text}"
    );
}

/// The last user message the model was sent in `request`.
fn last_user_message(request: &support::Recorded) -> String {
    request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .map(agent86::prompt::without_turn_note)
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn skills_run_as_commands_and_built_ins_keep_their_names() {
    // Beyond Python: `/<name> [task]` and `/skill <name> [task]` run a skill.
    let server = MockServer::start(vec![
        sse_text("Notes drafted.", "stop"),
        sse_text("Tallied.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("skill-commands", &server);
    for (folder, text) in [
        (
            "notes",
            "---\nname: notes\ndescription: Draft release notes.\n---\nWrite notes in the past tense.\n",
        ),
        (
            "cost",
            "---\nname: cost\ndescription: Tally costs.\n---\nAdd it all up.\n",
        ),
    ] {
        let dir = workspace
            .project()
            .join(".agent86")
            .join("skills")
            .join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), text).unwrap();
    }

    let output = workspace
        .repl(
            &[],
            "/notes for 1.0.16\n/skill cost tally it\n/cost\n/skill nope\n/zzz\n/help\n",
        )
        .await;
    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    assert!(text.contains("using skill notes\n"), "{text}");
    assert!(text.contains("Notes drafted."), "{text}");
    assert!(text.contains("using skill cost\n"), "{text}");
    // `/cost` is still the built-in, not the skill.
    assert!(text.contains("agent86> steps 2  in "), "{text}");
    assert!(
        text.contains("agent86> no skill named 'nope' · /skills lists them\n"),
        "{text}"
    );
    assert!(text.contains("agent86> unknown command /zzz\n"), "{text}");
    // `/help` lists the skill that has a shortcut, and not the shadowed one.
    assert!(
        text.contains("\n\nSkills\n/notes [task]            Draft release notes.\n"),
        "{text}"
    );
    assert!(!text.contains("/cost [task]"), "{text}");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let notes = last_user_message(&requests[0]);
    assert!(
        notes.starts_with("The user ran the skill \"notes\"."),
        "{notes}"
    );
    assert!(notes.contains("Write notes in the past tense."), "{notes}");
    assert!(notes.ends_with("\n\nRequest: for 1.0.16"), "{notes}");
    let cost = last_user_message(&requests[1]);
    assert!(cost.contains("Add it all up."), "{cost}");
    assert!(cost.ends_with("\n\nRequest: tally it"), "{cost}");
}

#[tokio::test]
async fn limits_are_shown_set_for_the_session_and_reset() {
    // Beyond Python, which reads these limits only from config.
    let server = MockServer::start(vec![sse_text("Hello", "stop")]).await;
    let workspace = Workspace::new("limits", &server);
    workspace.write_config(&format!(
        "[model]\ndefault = \"mock:test/model\"\n\n[providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\nmax_tokens = 4096\n",
        server.base_url
    ));

    let text = stdout(
        &workspace
            .repl(
                &[],
                "/limits\n/limits output 32000\n/limits agent_steps 50\n/limits steps 40\n\
                 /limits bogus 1\n/limits steps 0\n/limits steps\nhi\n/limits\n/limits save\n\
                 /limits reset\n/limits\n",
            )
            .await,
    );

    let configured = "limit        value  from\n\
                      steps           40  [limits] max_steps\n\
                      agent_steps      8  [agents] max_steps\n\
                      output        4096  [providers.mock] max_tokens\n\
                      /limits <steps|agent_steps|output> <n> sets one for this session · /limits reset · /limits save\n";
    assert_eq!(text.matches(configured).count(), 2, "{text}");
    for line in [
        "agent86> output: 32000 for this session (/limits save keeps it)\n",
        "agent86> agent_steps: 50 for this session, capped at steps (40)\n",
        "agent86> steps: 40, as configured\n",
        "agent86> unknown limit 'bogus' (steps|agent_steps|output)\n",
        "agent86> '0' is not a positive whole number\n",
        "agent86> /limits <steps|agent_steps|output> <n> sets one for this session · /limits reset · /limits save\n",
        "agent86> limit        value  from\n\
         steps           40  [limits] max_steps\n\
         agent_steps     40  session ([agents] max_steps 8), capped at steps\n\
         output       32000  session ([providers.mock] max_tokens 4096)\n",
        "agent86> Saving limits is a TUI surface — run agent86 without --plain and use /limits save.\n",
        "agent86> limits: back to the config\n",
    ] {
        assert!(text.contains(line), "{line:?} not in {text}");
    }
    // The session's cap is the one the model was sent.
    assert_eq!(server.requests()[0].body["max_completion_tokens"], 32000);
}

#[tokio::test]
async fn secrets_cannot_be_entered_on_piped_input_and_the_agent_is_not_offered_the_tool() {
    // Beyond Python. With no terminal the value could not be hidden, so `/secret`
    // refuses, and the model is offered exactly Python's tools.
    let server = MockServer::start(vec![sse_text("Hello", "stop")]).await;
    let workspace = Workspace::new("secret", &server);
    workspace.write_config(&format!(
        "[model]\ndefault = \"mock:test/model\"\n\n[providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\n",
        server.base_url
    ));

    let text = stdout(
        &workspace
            .repl(
                &[],
                "/secret\n/secret API_TOKEN\n/secret 1bad\n/secret forget API_TOKEN\n/secret a b c\nhi\n",
            )
            .await,
    );

    for line in [
        "agent86> no secrets this session · /secret NAME enters a secret, hidden, and can remember it for this project · /secret lists them · /secret forget NAME drops one\n",
        "agent86> secret API_TOKEN can only be entered at a terminal, where the input can be hidden\n",
        "agent86> '1bad' is not a valid name (letters, digits, and _, not starting with a digit)\n",
        "agent86> no secret named API_TOKEN\n",
        "agent86> /secret NAME enters a secret, hidden, and can remember it for this project · /secret lists them · /secret forget NAME drops one\n",
    ] {
        assert!(text.contains(line), "{line:?} not in {text}");
    }
    let tools = server.requests()[0].body["tools"].to_string();
    assert!(tools.contains("\"run_command\""), "{tools}");
    assert!(!tools.contains("request_secret"), "{tools}");
    // Nobody can answer questions on piped input either (ADR 0006), so
    // `ask_user` is not offered and the system message does not mention it.
    assert!(!tools.contains("ask_user"), "{tools}");
    let system = server.requests()[0].body["messages"][0]["content"].to_string();
    assert!(!system.contains("Asking the user"), "{system}");
}

#[tokio::test]
async fn a_chosen_model_pins_the_session_and_stops_triage_routing() {
    let server =
        MockServer::start(vec![sse_text("Hi.", "stop"), sse_text("Hi again.", "stop")]).await;
    let workspace = Workspace::new("triage-pin", &server);
    workspace.write_config(&format!(
        "[model]\ndefault = \"mock:test/model\"\nrouter = \"triage\"\n\n[model.route]\ncheap = \"mock:small/model\"\nfrontier = \"mock:large/model\"\n\n[providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\n",
        server.base_url
    ));

    let text = stdout(
        &workspace
            .repl(
                &[],
                "say hello\n/model\n/model mock:pinned/model\nsay hello\n",
            )
            .await,
    );

    // The bare `/model` reports the model the last turn was routed to.
    assert!(
        text.contains("agent86> current model: openai:small/model\n"),
        "{text}"
    );
    let requests = server.requests();
    assert_eq!(requests[0].body["model"], "small/model");
    assert_eq!(requests[1].body["model"], "pinned/model");
}

/// The directory recorded for `id` in the isolated home, if any.
fn recorded_dir(workspace: &Workspace, id: &str) -> Option<String> {
    let file = workspace.home().join(".agent86").join("acp-sessions.json");
    let text = std::fs::read_to_string(file).ok()?;
    let known: serde_json::Value = serde_json::from_str(&text).unwrap();
    known[id].as_str().map(str::to_owned)
}

/// Drop `id` from the record, as for a session saved before 1.0.17.
fn forget_dir(workspace: &Workspace, id: &str) {
    let file = workspace.home().join(".agent86").join("acp-sessions.json");
    let mut known: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    known.remove(id);
    std::fs::write(&file, serde_json::Value::Object(known).to_string()).unwrap();
}

/// The project as recorded: canonical, without Windows' `\?\` prefix.
fn project_dir(workspace: &Workspace) -> String {
    let text = workspace
        .project()
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

/// 1.0.17: a terminal session records its directory once it has a title, and
/// resuming one (`--resume` or `/resume`) records it again, so a session saved
/// before then is found in its directory's list after one resume there.
#[tokio::test]
async fn terminal_sessions_record_their_directory_when_named_or_resumed() {
    let server = MockServer::start(vec![sse_text("Hello.", "stop")]).await;
    let workspace = Workspace::new("dirs", &server);

    let text = stdout(&workspace.repl(&[], "Say hello\n/clear\n").await);
    let id = session_id(&text);
    assert_eq!(recorded_dir(&workspace, &id), Some(project_dir(&workspace)));
    // The session `/clear` started never got a title, so it is not recorded.
    let file = workspace.home().join(".agent86").join("acp-sessions.json");
    let known: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(known.as_object().unwrap().len(), 1, "{known}");

    forget_dir(&workspace, &id);
    workspace.repl(&["--resume", &id], "").await;
    assert_eq!(recorded_dir(&workspace, &id), Some(project_dir(&workspace)));

    forget_dir(&workspace, &id);
    workspace
        .repl(&[], &format!("/resume {}\n", &id[..8]))
        .await;
    assert_eq!(recorded_dir(&workspace, &id), Some(project_dir(&workspace)));
}

/// 1.0.17: `/rename` names the session, cleaned and capped, and the name is what
/// `/sessions` shows and what later turns keep.
#[tokio::test]
async fn rename_shows_sets_and_keeps_the_session_name() {
    let server =
        MockServer::start(vec![sse_text("Hello.", "stop"), sse_text("Again.", "stop")]).await;
    let workspace = Workspace::new("rename", &server);
    let long = "x".repeat(250);

    let text = stdout(
        &workspace
            .repl(
                &[],
                &format!(
                    "/rename\nSay hello\n/rename\n/rename    \n/rename \u{202e}\u{7}\n\
                     /rename {long}\n/rename  Re\u{7}lease\u{202e} prep  \n/rename\n\
                     Another question\n/sessions\n/help\n"
                ),
            )
            .await,
    );
    let id = session_id(&text);
    for line in [
        "agent86> this session has no name yet\nusage: /rename <title>\n",
        "agent86> session name: Say hello\nusage: /rename <title>\n",
        "agent86> a session name cannot be empty\nusage: /rename <title>\n",
        &format!("agent86> session renamed: {}\n", "x".repeat(200)),
        "agent86> session renamed: Release prep\n",
        "agent86> session name: Release prep\nusage: /rename <title>\n",
    ] {
        assert!(text.contains(line), "{line:?} not in {text}");
    }
    // Spaces alone are no title at all (the name is shown); a title of nothing but
    // control and formatting characters is refused.
    assert_eq!(
        text.matches("session name: Say hello\n").count(),
        2,
        "{text}"
    );
    assert_eq!(
        text.matches("a session name cannot be empty").count(),
        1,
        "{text}"
    );
    // The turn after the rename saved the session again; the name stayed.
    let rows = Regex::new(&format!(r"(?m)^{}  Release prep +just now$", &id[..8])).unwrap();
    assert!(rows.is_match(&text), "{text}");
    assert!(
        text.contains("/rename <title>          Rename this session\n"),
        "{text}"
    );
    // Nothing of it reached the model.
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let sent = requests[1].body["messages"].as_array().unwrap();
    assert!(
        !sent.iter().any(|m| m.to_string().contains("rename")),
        "{sent:?}"
    );
    let resumed = stdout(&workspace.repl(&["--resume", &id], "").await);
    assert!(
        resumed.starts_with(&format!(
            "resumed session {id} (4 messages) - Release prep\n"
        )),
        "{resumed}"
    );
}

#[tokio::test]
async fn rename_needs_memory() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("rename-no-memory", &server);
    let config =
        std::fs::read_to_string(workspace.project().join(".agent86").join("config.toml")).unwrap();
    workspace.write_config(&format!("{config}\n[memory]\nenabled = false\n"));
    let text = stdout(&workspace.repl(&[], "/rename Release prep\n").await);
    assert!(
        text.contains(
            "agent86> memory is disabled - sessions are not saved, so there is nothing to rename\n"
        ),
        "{text}"
    );
}

#[tokio::test]
async fn agents_lists_specialties_and_agent_runs_one_without_the_main_agent() {
    // Beyond Python: `/agents` lists the built-ins; `/agent` runs one directly, and
    // an unknown name or a missing task is answered with no model call.
    let server = MockServer::start(vec![sse_text("Plan: one step.", "stop")]).await;
    let workspace = Workspace::new("agents", &server);
    let text = stdout(
        &workspace
            .repl(
                &[],
                "/agents\n/agents reviewer\n/agent nobody go\n/agent planner\n/agent planner plan it\n",
            )
            .await,
    );
    assert!(
        text.contains("agent86> specialist sub-agents (/agent <name> <task> runs one):\n  researcher [built-in] "),
        "{text}"
    );
    assert!(
        text.contains(
            "tools: read_file, list_dir, search_files, find_files, run_command\nalways asked: run_command\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("agent86> no specialist sub-agent named 'nobody' (known: researcher, reviewer, planner)\n"),
        "{text}"
    );
    assert!(text.contains("/agent planner needs a task"), "{text}");
    assert!(text.contains("Plan: one step."), "{text}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "only the planner's own call");
    let system = requests[0].body["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.starts_with("You are the 'planner' specialist sub-agent"),
        "{system}"
    );
}

#[tokio::test]
async fn continue_goes_on_with_a_turn_that_failed_and_refuses_otherwise() {
    // Beyond Python (checkpointing tier 2): the provider fails on the turn's second
    // request; `/continue` sends the history as it stood, with no new user message.
    let server = MockServer::start(vec![
        support::sse_tool_calls(&[("a", "list_dir", "{}")]),
        Reply::Status {
            status: 400,
            headers: Vec::new(),
            body: "{\"error\": \"bad request\"}".to_owned(),
        },
        sse_text("Looked around.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("continue", &server);

    let output = workspace
        .repl(
            &[],
            "/continue\nLook around\n/continue more\n/continue\n/continue\n",
        )
        .await;

    assert!(output.status.success());
    let text = stdout(&output);
    let nothing = "there is no unfinished turn to continue: the session's last turn finished";
    // Before any turn, and after the turn finished.
    assert_eq!(text.matches(nothing).count(), 2, "{text}");
    assert!(text.contains("error: "), "{text}");
    assert!(
        text.contains("/continue takes no message; send one on its own to start a new turn"),
        "{text}"
    );
    assert!(
        text.contains("[continuing the turn after step 1]"),
        "{text}"
    );
    assert!(text.contains("Looked around."), "{text}");

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    // The continued request adds a second note, the continued one, in the
    // request only.
    let continued = last_user_message(&requests[2]);
    assert_eq!(
        agent86::prompt::without_turn_note(&continued),
        "Look around"
    );
    let last = requests[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(last["role"], "tool", "{last}");
}

#[tokio::test]
async fn continue_says_when_the_budget_is_spent() {
    // The plain loop cannot offer to raise a budget, so `/continue` says how.
    let server = MockServer::start(vec![support::sse_tool_calls(&[("a", "list_dir", "{}")])]).await;
    let workspace = Workspace::new("continue-budget", &server);

    let output = workspace
        .repl(&[], "/limits steps 1\nLook around\n/continue\n")
        .await;

    let text = stdout(&output);
    assert!(text.contains("step budget reached (1 steps)"), "{text}");
    assert!(
        text.contains(
            "the turn has already taken 1 steps, its whole budget of 1; /limits steps <n> allows more"
        ),
        "{text}"
    );
    assert_eq!(server.requests().len(), 1);
}
