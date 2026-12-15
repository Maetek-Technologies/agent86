//! End-to-end tests of `agent86 acp`: the real binary, driven over piped stdio in
//! an isolated home and project directory against the local mock provider, with no
//! network or credentials.

#[path = "../crates/agent86-core/tests/support/mod.rs"]
mod support;

use agent86::acp::{
    A2UI_ACTION_METHOD, A2UI_CAPABILITY, A2UI_RENDER_METHOD, A2UI_WAIT_METHOD,
    QUESTIONS_ASK_METHOD, QUESTIONS_CAPABILITY, SECRETS_CAPABILITY, SECRET_FORGET_METHOD,
    SECRET_LIST_METHOD, SECRET_REQUEST_METHOD, SECRET_SET_METHOD, STATE_CAPABILITY, STATE_METHOD,
};
use agent86::prompt::without_turn_note;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use support::{fixture, sse_reasoning, sse_text, sse_tool_calls, MockServer, Reply};

struct Workspace {
    root: PathBuf,
    /// `AGENT86_ACP_MODEL_LISTS` for the agent: `off` unless a test asks for lists,
    /// and then only for the providers it names. Never the real providers or the
    /// real keyring.
    model_lists: &'static str,
}

impl Workspace {
    /// An isolated home and project; `server` is the mock model behind `mock:test/model`.
    fn new(name: &str, server: Option<&MockServer>) -> Self {
        Self::with_config(name, server, "")
    }

    /// [`Workspace::new`] with `extra` appended to the project's config.
    fn with_config(name: &str, server: Option<&MockServer>, extra: &str) -> Self {
        let root = std::env::temp_dir().join(format!("agent86-acp-{name}-{}", std::process::id()));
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
        if let Some(server) = server {
            std::fs::write(
                root.join("project").join(".agent86").join("config.toml"),
                format!(
                    "[model]\ndefault = \"mock:test/model\"\n\n[providers.mock]\nbase_url = \"{}\"\napi_key_env = \"AGENT86_TEST_MOCK_KEY\"\nmax_retries = 0\n\n{extra}",
                    server.base_url
                ),
            )
            .unwrap();
        }
        Self {
            root,
            model_lists: "off",
        }
    }

    fn project(&self) -> PathBuf {
        // The canonical path, in the plain form an editor would send: the session's
        // jail is canonical too, and on Windows `canonicalize` adds a `\\?\` prefix
        // that no editor uses.
        let path = self.root.join("project").canonicalize().unwrap();
        let text = path.display().to_string();
        match text.strip_prefix(r"\\?\") {
            Some(plain) => PathBuf::from(plain),
            None => path,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_in(&self.root.join("project"), args)
    }

    /// [`Workspace::command`] started in `dir` instead of the project.
    fn command_in(&self, dir: &std::path::Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent86"));
        command
            .args(args)
            .current_dir(dir)
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("AGENT86_TEST_MOCK_KEY", "sk-test-0123456789abcdefghij")
            .env_remove("AGENT86_MODEL")
            .env_remove("AGENT86_SANDBOX")
            .env_remove("AGENT86_APPROVAL")
            .env("AGENT86_TRUST_PROJECT", "1")
            .env("AGENT86_ACP_MODEL_LISTS", self.model_lists)
            // The real keyring is never read by a test.
            .env("AGENT86_ACP_SECRETS", "off")
            .env("AGENT86_NO_UPDATE_CHECK", "1")
            .env_remove("NO_COLOR")
            // No test may reach the Hugging Face hub or read the real cache.
            .env_remove("HF_HUB_CACHE")
            .env_remove("HF_HOME")
            .env_remove("HF_ENDPOINT")
            .env("HF_HUB_OFFLINE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Pipe `input` in, close stdin, and collect everything.
    fn run(&self, args: &[&str], input: &str) -> Output {
        let mut child = self.command(args).spawn().unwrap();
        // A command that fails early (a broken config, say) can exit before it
        // reads its input; the write then meets a closed pipe, which is not the
        // test's failure. Anything else is.
        let written = child.stdin.take().unwrap().write_all(input.as_bytes());
        if let Err(error) = written {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
        }
        child.wait_with_output().unwrap()
    }

    /// Start `agent86 acp` for a conversation: a session id comes back before the
    /// prompt that needs it, so the test has to answer line by line.
    fn connect(&self) -> Client {
        self.connect_in(&self.root.join("project"))
    }

    /// [`Workspace::connect`] with the agent started in `dir`, as a client that
    /// starts one listing process per workspace does.
    fn connect_in(&self, dir: &std::path::Path) -> Client {
        let mut child = self.command_in(dir, &["acp"]).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Client {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 0,
            choose: Some("allow-once"),
            cancel_on_update: None,
            cancel_on_request: None,
            buffers: Default::default(),
            refuse_writes: None,
            commands: Vec::new(),
            wants_state: false,
            hold_until_waiting: false,
            secret_entry: None,
            wants_ui: false,
            ui_answer: None,
            wants_questions: false,
            questions_answer: None,
            received: Vec::new(),
        }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// An editor's side of the connection.
struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    /// How the user answers a permission request: the option to select, or `None`
    /// to cancel.
    choose: Option<&'static str>,
    /// Send `session/cancel` for this session when the first update arrives.
    cancel_on_update: Option<String>,
    /// Send `session/cancel` for this session when a permission request arrives,
    /// just before answering it.
    cancel_on_request: Option<String>,
    /// The files this editor holds, by absolute path, which it serves to the
    /// agent's `fs/*` requests; writes land here too.
    buffers: std::collections::HashMap<String, String>,
    /// A message to refuse every `fs/write_text_file` with.
    refuse_writes: Option<&'static str>,
    /// The commands the agent last advertised, kept out of every exchange's updates.
    commands: Vec<Value>,
    /// Whether `initialize` asked for agent86's state events.
    wants_state: bool,
    /// Hold the first permission request unanswered until a `questions` state
    /// event shows another question waiting behind it.
    hold_until_waiting: bool,
    /// What the user types into this client's own masked entry when the agent asks
    /// for a secret (the secrets extension); `None` declines.
    secret_entry: Option<&'static str>,
    /// Whether `initialize` said this client renders A2UI (the a2ui extension).
    wants_ui: bool,
    /// How the user answers a surface the agent waits on: the A2UI action to send,
    /// or `None` to dismiss it.
    ui_answer: Option<Value>,
    /// Whether `initialize` said this client draws `ask_user`'s questions itself.
    wants_questions: bool,
    /// What the user answers to the questions extension's request: the answers by
    /// question id, or `None` to dismiss.
    questions_answer: Option<Value>,
    /// Every stdout line, as read.
    received: Vec<String>,
}

/// What came back for one request: the notifications before its response, and the
/// response itself.
struct Exchange {
    updates: Vec<Value>,
    /// The permission requests the agent made, as received.
    requests: Vec<Value>,
    /// The `fs/*` requests the agent made, as received.
    files: Vec<Value>,
    /// The `usage_update`s, kept out of `updates` (a client may ignore them, and
    /// they would shift every position the conversation's assertions name).
    usage: Vec<Value>,
    /// The `_com.maetek.agent86/session/event` notifications' events, for a client
    /// that asked for them; any other client fails on one.
    state: Vec<Value>,
    /// The A2UI messages of the `_com.maetek.agent86/a2ui/render` notifications, in
    /// order, for a client that renders them; any other client fails on one.
    ui: Vec<Value>,
    response: Value,
}

impl Exchange {
    /// The `sessionUpdate` kinds, in order.
    fn kinds(&self) -> Vec<&str> {
        self.updates
            .iter()
            .map(|message| {
                message["params"]["update"]["sessionUpdate"]
                    .as_str()
                    .unwrap()
            })
            .collect()
    }

    /// The text of the updates of one kind, joined.
    fn text_of(&self, kind: &str) -> String {
        self.updates
            .iter()
            .filter(|message| message["params"]["update"]["sessionUpdate"] == kind)
            .map(|message| {
                message["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }
}

impl Client {
    fn request(&mut self, method: &str, params: Value) -> Exchange {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&line);
        let mut updates = Vec::new();
        let mut requests = Vec::new();
        let mut files = Vec::new();
        let mut usage = Vec::new();
        let mut state = Vec::new();
        let mut ui = Vec::new();
        let mut held: Option<Value> = None;
        loop {
            let mut text = String::new();
            let read = self.stdout.read_line(&mut text).unwrap();
            assert!(
                read > 0,
                "the agent closed stdout before answering {method}"
            );
            self.received.push(text.clone());
            // The protocol forbids any stdout line that is not a message.
            let message: Value = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {text:?}"));
            self.log("A>", &message);
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return Exchange {
                    updates,
                    requests,
                    files,
                    usage,
                    state,
                    ui,
                    response: message,
                };
            }
            if message["method"] == "session/request_permission" {
                if self.hold_until_waiting && held.is_none() {
                    held = Some(message);
                    continue;
                }
                self.answer_permission(&message);
                requests.push(message);
                continue;
            }
            if message["method"] == SECRET_REQUEST_METHOD {
                let result = match self.secret_entry {
                    Some(value) => json!({"outcome": "entered", "value": value, "remember": false}),
                    None => json!({"outcome": "declined"}),
                };
                self.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result": result}));
                requests.push(message);
                continue;
            }
            if message["method"] == A2UI_RENDER_METHOD {
                assert!(
                    self.wants_ui,
                    "surfaces sent to a client that does not draw them: {message}"
                );
                assert!(message.get("id").is_none(), "{message}");
                ui.extend(
                    message["params"]["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .cloned(),
                );
                continue;
            }
            if message["method"] == QUESTIONS_ASK_METHOD {
                assert!(self.wants_questions, "{message}");
                let result = match &self.questions_answer {
                    Some(answers) => json!({"answers": answers}),
                    None => json!({"dismissed": true}),
                };
                self.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result": result}));
                requests.push(message);
                continue;
            }
            if message["method"] == A2UI_WAIT_METHOD {
                assert!(self.wants_ui, "{message}");
                let result = match &self.ui_answer {
                    Some(action) => json!({"outcome": "action", "action": action}),
                    None => json!({"outcome": "dismissed"}),
                };
                self.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result": result}));
                requests.push(message);
                continue;
            }
            if let Some(method) = message["method"]
                .as_str()
                .filter(|method| method.starts_with("fs/"))
            {
                let reply = self.serve_file(method, &message);
                self.send(&reply);
                files.push(message);
                continue;
            }
            if message["method"] == STATE_METHOD {
                assert!(
                    self.wants_state,
                    "state sent to a client that did not ask: {message}"
                );
                assert!(message.get("id").is_none(), "{message}");
                state.push(message["params"]["event"].clone());
                let event = &message["params"]["event"];
                let waiting = event["kind"] == "questions"
                    && event["waiting"]
                        .as_array()
                        .is_some_and(|waiting| !waiting.is_empty());
                if waiting {
                    // The event can arrive before the request it waits behind, which
                    // then needs no holding.
                    self.hold_until_waiting = false;
                    if let Some(request) = held.take() {
                        self.answer_permission(&request);
                        requests.push(request);
                    }
                }
                continue;
            }
            assert_eq!(message["method"], "session/update", "{message}");
            assert!(message.get("id").is_none(), "{message}");
            if message["params"]["update"]["sessionUpdate"] == "available_commands_update" {
                self.commands = message["params"]["update"]["availableCommands"]
                    .as_array()
                    .unwrap()
                    .clone();
                continue;
            }
            if message["params"]["update"]["sessionUpdate"] == "usage_update" {
                usage.push(message);
                continue;
            }
            updates.push(message);
            if let Some(session) = self.cancel_on_update.take() {
                self.notify("session/cancel", json!({"sessionId": session}));
            }
        }
    }

    /// Answer a permission request as [`Client::choose`] says.
    fn answer_permission(&mut self, message: &Value) {
        if let Some(session) = self.cancel_on_request.take() {
            self.notify("session/cancel", json!({"sessionId": session}));
        }
        let outcome = match self.choose {
            Some(option) => json!({"outcome": "selected", "optionId": option}),
            None => json!({"outcome": "cancelled"}),
        };
        let reply = json!({"jsonrpc": "2.0", "id": message["id"], "result": {"outcome": outcome}});
        self.send(&reply);
    }

    /// Answer an `fs/*` request the way an editor does.
    fn serve_file(&mut self, method: &str, request: &Value) -> Value {
        let id = &request["id"];
        let path = request["params"]["path"].as_str().unwrap().to_owned();
        assert!(
            std::path::Path::new(&path).is_absolute(),
            "paths are absolute: {path}"
        );
        let error = |code: i64, message: &str| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
        match method {
            "fs/read_text_file" => match self.buffers.get(&path) {
                Some(content) => {
                    json!({"jsonrpc": "2.0", "id": id, "result": {"content": content}})
                }
                None => error(-32002, "no such file in the editor"),
            },
            "fs/write_text_file" => {
                if let Some(message) = self.refuse_writes {
                    return error(-32603, message);
                }
                let content = request["params"]["content"].as_str().unwrap().to_owned();
                self.buffers.insert(path, content);
                json!({"jsonrpc": "2.0", "id": id, "result": {}})
            }
            other => error(-32601, &format!("unknown method {other}")),
        }
    }

    /// Write one message to the agent, and to the transcript if one is being kept.
    fn send(&mut self, message: &Value) {
        self.log("C>", message);
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    /// With `AGENT86_ACP_TRANSCRIPT` set to a path, append every message exchanged,
    /// tagged with the agent's process id and the direction (`C>` client to agent,
    /// `A>` agent to client), for checking against the protocol's schema. A
    /// secret's value (the `value` a client sends in `secret/set`, or in its answer
    /// to `secret/request`) is written as `<hidden>`, so a transcript kept and shared
    /// for a schema check holds none.
    fn log(&self, direction: &str, message: &Value) {
        let Some(path) = std::env::var_os("AGENT86_ACP_TRANSCRIPT") else {
            return;
        };
        let mut message = message.clone();
        if message["method"] == SECRET_SET_METHOD && message["params"].get("value").is_some() {
            message["params"]["value"] = json!("<hidden>");
        }
        if message["result"]["outcome"] == "entered" && message["result"].get("value").is_some() {
            message["result"]["value"] = json!("<hidden>");
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            // One write per line, so tests running in parallel do not interleave.
            let _ =
                file.write_all(format!("{} {direction} {message}\n", self.child.id()).as_bytes());
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        let line = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.send(&line);
    }

    fn load_session(&mut self, session: &str, cwd: &std::path::Path) -> Exchange {
        self.request(
            "session/load",
            json!({"sessionId": session, "cwd": cwd.to_str().unwrap(), "mcpServers": []}),
        )
    }

    fn initialize(&mut self) -> Value {
        self.initialize_with(json!({}))
    }

    /// `initialize` advertising `capabilities`, e.g. `{"fs": {"readTextFile": true}}`.
    fn initialize_with(&mut self, capabilities: Value) -> Value {
        self.wants_state = capabilities["_meta"][STATE_CAPABILITY] == json!(true);
        self.wants_ui = capabilities["_meta"][A2UI_CAPABILITY].is_object();
        let questions = &capabilities["_meta"][QUESTIONS_CAPABILITY];
        self.wants_questions = questions == &json!(true) || questions.is_object();
        self.request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": capabilities}),
        )
        .response
    }

    fn new_session(&mut self, cwd: &std::path::Path) -> String {
        self.new_session_with(cwd, json!([]))
    }

    /// `session/new` naming MCP servers, as an editor does.
    fn new_session_with(&mut self, cwd: &std::path::Path, servers: Value) -> String {
        let exchange = self.request(
            "session/new",
            json!({"cwd": cwd.to_str().unwrap(), "mcpServers": servers}),
        );
        exchange.response["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("no session id: {}", exchange.response))
            .to_owned()
    }

    fn prompt(&mut self, session: &str, text: &str) -> Exchange {
        self.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )
    }

    /// Close stdin, as an editor does when it quits, and wait for the agent.
    fn finish(mut self) -> Output {
        drop(self.stdin.take());
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut self.stdout, &mut rest).unwrap();
        // Only notifications may still be on their way, such as the command list of a
        // thread opened last; anything else is a message nobody asked for.
        for line in rest.lines() {
            let message: Value = serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line:?}"));
            assert_eq!(message["method"], "session/update", "{message}");
            assert!(message.get("id").is_none(), "{message}");
        }
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            std::io::Read::read_to_string(&mut pipe, &mut stderr).unwrap();
        }
        let status = self.child.wait().unwrap();
        Output {
            status,
            stdout: Vec::new(),
            stderr: stderr.into_bytes(),
        }
    }
}

/// Every stdout line, parsed: the protocol forbids any line that is not a message.
fn messages(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line:?}"))
        })
        .collect()
}

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;

#[test]
fn the_handshake_works_and_stdout_holds_only_protocol_messages() {
    let workspace = Workspace::new("handshake", None);
    let input = format!("{INITIALIZE}\n{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/close\",\"params\":{{}}}}\n");
    let output = workspace.run(&["acp"], &input);
    assert!(output.status.success(), "{output:?}");

    let replies = messages(&output);
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0]["id"], 0);
    assert_eq!(replies[0]["result"]["protocolVersion"], 1);
    assert_eq!(replies[0]["result"]["agentInfo"]["name"], "agent86");
    // Not built yet: said plainly, not faked.
    assert_eq!(replies[1]["id"], 1);
    assert_eq!(replies[1]["error"]["code"], -32601);
}

#[test]
fn it_ends_cleanly_when_the_client_closes_stdin_without_a_word() {
    let workspace = Workspace::new("silent", None);
    let output = workspace.run(&["acp"], "");
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
}

#[test]
fn garbage_input_is_answered_and_the_connection_goes_on() {
    let workspace = Workspace::new("garbage", None);
    let input = format!("not json\n{INITIALIZE}\n");
    let output = workspace.run(&["acp"], &input);
    assert!(output.status.success(), "{output:?}");
    let replies = messages(&output);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["result"]["protocolVersion"], 1);
}

#[test]
fn a_broken_config_keeps_stdout_clean() {
    let workspace = Workspace::new("badconfig", None);
    std::fs::write(
        workspace
            .root
            .join("home")
            .join(".agent86")
            .join("config.toml"),
        "[model\n",
    )
    .unwrap();
    // More input than a pipe buffers, so the write always meets the pipe the
    // exiting process closed, which `run` must take in its stride.
    let padding = "\n".repeat(1 << 20);
    let output = workspace.run(&["acp"], &format!("{INITIALIZE}\n{padding}"));
    // The error is on stderr as for every command, and nothing reaches stdout.
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(!output.stderr.is_empty());
}

#[tokio::test]
async fn a_prompt_streams_the_models_text_and_ends_the_turn() {
    let server = MockServer::start(vec![Reply::Sse(fixture("openai/text.sse"))]).await;
    let workspace = Workspace::new("prompt", Some(&server));
    let (output, exchange, session) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let exchange = client.prompt(&session, "Say hello");
            (client.finish(), exchange, session)
        }
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{output:?}");

    assert_eq!(exchange.text_of("agent_message_chunk"), "Hello, world");
    assert_eq!(exchange.response["result"]["stopReason"], "end_turn");
    // The model saw the prompt as the user's message, with the turn's note.
    let sent = &server.requests()[0];
    assert_eq!(sent.body["messages"][1]["role"], "user");
    assert_eq!(
        without_turn_note(sent.body["messages"][1]["content"].as_str().unwrap()),
        "Say hello"
    );

    // It is an ordinary agent86 session, saved in the shared memory database.
    let listing = workspace.run(&["memory", "stats"], "");
    let text = String::from_utf8_lossy(&listing.stderr).into_owned()
        + &String::from_utf8_lossy(&listing.stdout);
    assert!(
        text.lines()
            .any(|line| line.contains("sessions") && line.contains('1')),
        "{text}"
    );
    assert!(!session.is_empty());
}

#[tokio::test]
async fn reasoning_is_a_thought_chunk_and_the_answer_a_message_chunk() {
    let server = MockServer::start(vec![sse_reasoning("weighing it up", "Forty-two.")]).await;
    let workspace = Workspace::new("thought", Some(&server));
    let exchange = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let exchange = client.prompt(&session, "Meaning of life?");
            client.finish();
            exchange
        }
    })
    .await
    .unwrap();
    assert_eq!(exchange.text_of("agent_thought_chunk"), "weighing it up");
    assert_eq!(exchange.text_of("agent_message_chunk"), "Forty-two.");
    assert_eq!(exchange.response["result"]["stopReason"], "end_turn");
}

#[tokio::test]
async fn a_turn_that_calls_a_tool_still_finishes_and_a_session_takes_more_prompts() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("call_1", "list_dir", r#"{"path":"."}"#)]),
        sse_text("Listed it.", "stop"),
        sse_text("Second answer.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("tools", Some(&server));
    let (first, second) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let first = client.prompt(&session, "What is here?");
            let second = client.prompt(&session, "And now?");
            client.finish();
            (first, second)
        }
    })
    .await
    .unwrap();
    assert_eq!(first.text_of("agent_message_chunk"), "Listed it.");
    assert_eq!(first.response["result"]["stopReason"], "end_turn");
    // A read-only call is reported and finished, and nobody is asked.
    assert_eq!(
        first.kinds(),
        ["tool_call", "tool_call_update", "agent_message_chunk"]
    );
    assert!(first.requests.is_empty());
    let call = &first.updates[0]["params"]["update"];
    assert_eq!(call["toolCallId"], "call_1");
    assert_eq!(call["name"], "list_dir");
    assert_eq!(call["kind"], "read");
    assert_eq!(call["status"], "pending");
    assert_eq!(call["rawInput"], json!({"path": "."}));
    let done = &first.updates[1]["params"]["update"];
    assert_eq!(done["toolCallId"], "call_1");
    assert_eq!(done["status"], "completed");
    assert_eq!(second.text_of("agent_message_chunk"), "Second answer.");
    // The second turn carries the first's history to the model.
    let sent = &server.requests()[2];
    assert!(sent.body["messages"].as_array().unwrap().len() > 3);
}

#[tokio::test]
async fn a_failing_model_is_an_error_response_and_the_connection_survives() {
    let server = MockServer::start(vec![
        Reply::Status {
            status: 500,
            headers: vec![],
            body: "{\"error\":{\"message\":\"boom\"}}".into(),
        },
        sse_text("Back again.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("failing", Some(&server));
    let (failed, retried) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let failed = client.prompt(&session, "First");
            let retried = client.prompt(&session, "Second");
            client.finish();
            (failed, retried)
        }
    })
    .await
    .unwrap();
    assert_eq!(
        failed.response["error"]["code"],
        -32603,
        "{failed:?}",
        failed = failed.response
    );
    assert!(failed.response["error"]["message"]
        .as_str()
        .unwrap()
        .contains("500"));
    assert_eq!(retried.text_of("agent_message_chunk"), "Back again.");
}

#[tokio::test]
async fn bad_session_requests_are_refused_without_running_anything() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("refused", Some(&server));
    let (unknown, relative, missing, image) = tokio::task::spawn_blocking({
        let mut client = workspace.connect();
        let gone = workspace.root.join("not-a-directory");
        move || {
            // Before the handshake, sessions are refused.
            let early = client.request("session/new", json!({"cwd": "/", "mcpServers": []}));
            assert_eq!(early.response["error"]["code"], -32600);
            client.initialize();
            let unknown = client.prompt("no-such-session", "hi");
            let relative = client.request(
                "session/new",
                json!({"cwd": "relative", "mcpServers": []}),
            );
            let missing = client.request(
                "session/new",
                json!({"cwd": gone.to_str().unwrap(), "mcpServers": []}),
            );
            let image = client.request(
                "session/prompt",
                json!({"sessionId": "x", "prompt": [{"type": "image", "data": "", "mimeType": "image/png"}]}),
            );
            client.finish();
            (unknown, relative, missing, image)
        }
    })
    .await
    .unwrap();
    for exchange in [&unknown, &relative, &missing, &image] {
        assert_eq!(
            exchange.response["error"]["code"], -32602,
            "{}",
            exchange.response
        );
    }
    assert!(unknown.response["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no-such-session"));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn an_editor_lists_pins_and_forgets_memory_in_the_shared_store() {
    use agent86::acp::{MEMORY_FORGET_METHOD, MEMORY_LIST_METHOD, MEMORY_PIN_METHOD};
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("memory", Some(&server));
    let db = workspace
        .root
        .join("home")
        .join(".agent86")
        .join("memory.db");
    {
        let store = agent86::session::SessionStore::open(&db).unwrap();
        let empty = serde_json::Map::new();
        store
            .add_memory("tabs, not spaces", "fact", &empty)
            .unwrap();
        store
            .add_memory("the db is postgres", "fact", &empty)
            .unwrap();
        store
            .add_episode("old-session", "list the files", "README.md", &empty)
            .unwrap();
    }
    let (listed, paged, pinned, forgotten, gone, unknown) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let list = |client: &mut Client, params: Value| {
                let mut params = params;
                params["sessionId"] = json!(session);
                client.request(MEMORY_LIST_METHOD, params).response
            };
            let listed = list(&mut client, json!({}));
            let paged = list(&mut client, json!({"limit": 1}));
            let pinned = client
                .request(MEMORY_PIN_METHOD, json!({"sessionId": session, "id": 1}))
                .response;
            let forgotten = client
                .request(
                    MEMORY_FORGET_METHOD,
                    json!({"sessionId": session, "kind": "episode", "id": 1}),
                )
                .response;
            let gone = list(&mut client, json!({"kind": "episode"}));
            let unknown = client
                .request(MEMORY_LIST_METHOD, json!({"sessionId": "no-such-session"}))
                .response;
            client.finish();
            (listed, paged, pinned, forgotten, gone, unknown)
        }
    })
    .await
    .unwrap();

    let entries = listed["result"]["entries"].as_array().unwrap();
    let texts: Vec<&str> = entries
        .iter()
        .map(|entry| entry["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        ["the db is postgres", "tabs, not spaces"],
        "{listed}"
    );
    assert_eq!(entries[1]["id"], 1);
    assert_eq!(entries[1]["kind"], "fact");
    assert_eq!(entries[1]["pinned"], false);
    assert!(entries[1]["storedAt"].as_str().unwrap().ends_with('Z'));
    assert!(listed["result"].get("nextCursor").is_none());
    assert_eq!(paged["result"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(paged["result"]["nextCursor"], "1");

    assert_eq!(pinned["result"]["entry"]["pinned"], true, "{pinned}");
    assert_eq!(pinned["result"]["entry"]["text"], "tabs, not spaces");
    assert_eq!(forgotten["result"], json!({}), "{forgotten}");
    assert_eq!(gone["result"]["entries"], json!([]));
    assert_eq!(unknown["error"]["code"], -32002);
    assert!(server.requests().is_empty());

    // It is the database the terminal reads: the pin and the deletion are there.
    let store = agent86::session::SessionStore::open(&db).unwrap();
    let fact = store
        .entry(agent86::memory::EntryKind::Fact, 1)
        .unwrap()
        .unwrap();
    assert!(fact.pinned());
    assert_eq!(
        store.entry(agent86::memory::EntryKind::Episode, 1).unwrap(),
        None
    );
}

#[tokio::test]
async fn a_client_with_its_own_entry_hands_over_secrets_and_never_sees_them_again() {
    const SET_VALUE: &str = "pw-set-by-the-client-0123";
    const ENTERED: &str = "tok-entered-when-asked-4567";
    let server = MockServer::start(vec![
        sse_tool_calls(&[(
            "c1",
            "request_secret",
            r#"{"name":"API_TOKEN","reason":"to deploy"}"#,
        )]),
        sse_tool_calls(&[("c2", "read_file", r#"{"path":"notes.txt"}"#)]),
        sse_text("Done.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config(
        "client-secrets",
        Some(&server),
        "[guardrails]\napproval = \"auto\"\n",
    );
    std::fs::write(
        workspace.project().join("notes.txt"),
        format!("db: {SET_VALUE}\napi: {ENTERED}\n"),
    )
    .unwrap();
    let (init, set, short, listed, turn, forgotten, received, output) =
        tokio::task::spawn_blocking({
            let project = workspace.project();
            let mut client = workspace.connect();
            move || {
                client.secret_entry = Some(ENTERED);
                let init = client.initialize_with(json!({"_meta": {SECRETS_CAPABILITY: true}}));
                let session = client.new_session(&project);
                let set = client
                    .request(
                        SECRET_SET_METHOD,
                        json!({"sessionId": session, "name": "DB_PASSWORD", "value": SET_VALUE}),
                    )
                    .response;
                let short = client
                    .request(
                        SECRET_SET_METHOD,
                        json!({"sessionId": session, "name": "PIN", "value": "1234"}),
                    )
                    .response;
                let listed = client
                    .request(SECRET_LIST_METHOD, json!({"sessionId": session}))
                    .response;
                let turn = client.prompt(&session, "Read notes.txt");
                let forgotten = client
                    .request(
                        SECRET_FORGET_METHOD,
                        json!({"sessionId": session, "name": "DB_PASSWORD"}),
                    )
                    .response;
                let received = client.received.clone();
                let output = client.finish();
                (init, set, short, listed, turn, forgotten, received, output)
            }
        })
        .await
        .unwrap();

    assert_eq!(
        init["result"]["agentCapabilities"]["_meta"][SECRETS_CAPABILITY],
        json!({"version": 1})
    );
    assert_eq!(
        set["result"],
        json!({"name": "DB_PASSWORD", "remembered": false})
    );
    assert_eq!(short["error"]["code"], -32602, "{short}");
    // `AGENT86_ACP_SECRETS=off`: no keyring to remember one in.
    assert_eq!(
        listed["result"],
        json!({"secrets": [{"name": "DB_PASSWORD", "remembered": false}], "canRemember": false})
    );
    assert_eq!(forgotten["result"], json!({"forgotten": true}));

    // The agent asked this client for API_TOKEN, and used its answer.
    assert_eq!(turn.requests.len(), 1, "{:?}", turn.requests);
    let asked = &turn.requests[0];
    assert_eq!(asked["method"], SECRET_REQUEST_METHOD);
    assert_eq!(asked["params"]["name"], "API_TOKEN");
    assert_eq!(asked["params"]["reason"], "to deploy");
    assert_eq!(turn.response["result"]["stopReason"], "end_turn");
    let shown = format!("{:?}", turn.updates);
    assert!(shown.contains("db: ${secret:DB_PASSWORD}"), "{shown}");
    assert!(shown.contains("api: ${secret:API_TOKEN}"), "{shown}");

    // Neither value is on any line the agent wrote, nor in its log, nor sent to
    // the model.
    for line in &received {
        assert!(
            !line.contains(SET_VALUE) && !line.contains(ENTERED),
            "{line}"
        );
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains(SET_VALUE) && !stderr.contains(ENTERED),
        "{stderr}"
    );
    let requests = server.requests();
    assert!(requests[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "request_secret"));
    for request in &requests {
        let body = request.body.to_string();
        assert!(
            !body.contains(SET_VALUE) && !body.contains(ENTERED),
            "{body}"
        );
    }
}

// agent86UI over ACP (ADR 0005, slice 4): a client that renders A2UI draws the
// model's surfaces, answers a call that waits, and sends actions after the turn.

const BASIC: &str = agent86::sdk::agent86_ui::BASIC_CATALOG_ID;
/// So no permission request joins the wait request among an exchange's requests.
const AUTO: &str = "[guardrails]\napproval = \"auto\"\n";

/// `clientCapabilities` for a client that renders the basic catalog.
fn renders_a2ui() -> Value {
    json!({"_meta": {A2UI_CAPABILITY: {"supportedCatalogIds": [BASIC]}}})
}

/// `render_ui`'s arguments: a form asking for a name, with an OK button.
fn name_form(wait: bool) -> String {
    json!({"wait": wait, "messages": [{"version": "1.0", "createSurface": {
        "surfaceId": "form",
        "catalogId": BASIC,
        "components": [
            {"id": "root", "component": "Column", "children": ["name", "ok"]},
            {"id": "name", "component": "TextField", "label": "Name", "value": {"@path": "/name"}},
            {"id": "ok", "component": "Button", "child": "ok_label",
             "action": {"event": {"name": "submit", "context": {"name": {"@path": "/name"}}}}},
            {"id": "ok_label", "component": "Text", "text": "OK"}
        ],
        "dataModel": {"name": ""}
    }}]})
    .to_string()
}

/// The OK button pressed with `name` typed.
fn submitted(name: &str) -> Value {
    json!({"name": "submit", "surfaceId": "form", "sourceComponentId": "ok",
           "timestamp": "2026-11-26T10:00:00Z", "context": {"name": name}})
}

fn offers(request: &support::Recorded, tool: &str) -> bool {
    request.body["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|t| t["function"]["name"] == tool))
}

#[tokio::test]
async fn a_client_that_renders_a2ui_draws_surfaces_and_answers_a_waiting_call() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("c1", "render_ui", &name_form(true))]),
        sse_text("Hello, Ada.", "stop"),
        // The action sent after the turn.
        sse_text("Changed to Grace.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config("acp-a2ui", Some(&server), AUTO);
    let project = workspace.project();
    let (init, turn, action, unknown, agent_function, malformed) = tokio::task::spawn_blocking({
        let project = project.clone();
        let mut client = workspace.connect();
        move || {
            client.ui_answer = Some(submitted("Ada"));
            let init = client.initialize_with(renders_a2ui());
            let session = client.new_session(&project);
            let turn = client.prompt(&session, "Ask me my name");
            let action = client.request(
                A2UI_ACTION_METHOD,
                json!({"sessionId": session, "action": submitted("Grace")}),
            );
            let mut elsewhere = submitted("x");
            elsewhere["surfaceId"] = json!("nowhere");
            let unknown = client
                .request(
                    A2UI_ACTION_METHOD,
                    json!({"sessionId": session, "action": elsewhere}),
                )
                .response;
            let agent_function = client
                .request(
                    A2UI_ACTION_METHOD,
                    json!({"sessionId": session, "callAgentFunction": {"name": "f"}}),
                )
                .response;
            let malformed = client
                .request(
                    A2UI_ACTION_METHOD,
                    json!({"sessionId": session, "action": {"name": 1}}),
                )
                .response;
            client.finish();
            (init, turn, action, unknown, agent_function, malformed)
        }
    })
    .await
    .unwrap();

    assert_eq!(
        init["result"]["agentCapabilities"]["_meta"][A2UI_CAPABILITY],
        json!({"version": 1, "catalogIds": [BASIC]})
    );
    // Drawn: the surface, as the model sent it, then the wait for the answer.
    assert_eq!(turn.response["result"]["stopReason"], "end_turn");
    assert_eq!(turn.ui.len(), 1, "{:?}", turn.ui);
    assert_eq!(turn.ui[0]["createSurface"]["surfaceId"], "form");
    assert_eq!(turn.ui[0]["version"], "1.0");
    assert_eq!(turn.requests.len(), 1, "{:?}", turn.requests);
    assert_eq!(turn.requests[0]["method"], A2UI_WAIT_METHOD);
    assert_eq!(turn.requests[0]["params"]["surfaceIds"], json!(["form"]));
    let requests = server.requests();
    assert!(offers(&requests[0], "render_ui"));
    // The answer is the call's result.
    let result = requests[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(result["role"], "tool");
    let content = result["content"].as_str().unwrap();
    assert!(
        content.contains(r#"[ui action] submit on form: {"name": "Ada"}"#),
        "{content}"
    );

    // After the turn, an action runs a turn of its own on its text.
    assert_eq!(
        action.response["result"]["stopReason"], "end_turn",
        "{}",
        action.response
    );
    assert_eq!(action.text_of("agent_message_chunk"), "Changed to Grace.");
    let user = requests[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(user["role"], "user");
    assert!(
        user["content"]
            .as_str()
            .unwrap()
            .starts_with(r#"[ui action] submit on form: {"name": "Grace"}"#),
        "{user}"
    );
    // Refused, with no turn: a surface that is not up, an agent function, and an
    // action that is not one.
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    assert!(
        unknown["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nowhere"),
        "{unknown}"
    );
    assert_eq!(agent_function["error"]["code"], -32602, "{agent_function}");
    assert!(
        agent_function["error"]["message"]
            .as_str()
            .unwrap()
            .contains("agent functions"),
        "{agent_function}"
    );
    assert_eq!(malformed["error"]["code"], -32602, "{malformed}");
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn a_dismissed_surface_stays_up_and_a_loaded_session_shows_it_again() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("c1", "render_ui", &name_form(true))]),
        sse_text("Tell me when you are ready.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config("acp-a2ui-load", Some(&server), AUTO);
    let project = workspace.project();
    let (session, turn) = tokio::task::spawn_blocking({
        let project = project.clone();
        let mut client = workspace.connect();
        move || {
            client.initialize_with(renders_a2ui());
            let session = client.new_session(&project);
            let turn = client.prompt(&session, "Ask me my name");
            client.finish();
            (session, turn)
        }
    })
    .await
    .unwrap();
    assert_eq!(turn.requests[0]["method"], A2UI_WAIT_METHOD);
    let result = server.requests()[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert!(
        result["content"].as_str().unwrap().contains("stays up"),
        "{result}"
    );

    let loaded = tokio::task::spawn_blocking({
        let (session, project) = (session.clone(), project.clone());
        let mut client = workspace.connect();
        move || {
            client.initialize_with(renders_a2ui());
            let loaded = client.load_session(&session, &project);
            client.finish();
            loaded
        }
    })
    .await
    .unwrap();
    assert!(
        loaded.response.get("result").is_some(),
        "{}",
        loaded.response
    );
    // After the history, the surface as it is now: one createSurface.
    assert_eq!(loaded.ui.len(), 1, "{:?}", loaded.ui);
    let surface = &loaded.ui[0]["createSurface"];
    assert_eq!(surface["surfaceId"], "form");
    assert_eq!(surface["catalogId"], BASIC);
    assert!(
        surface["components"]
            .as_array()
            .is_some_and(|c| c.len() == 4),
        "{surface}"
    );

    // A client that cannot draw it gets the surface as text after the history,
    // and no render notification (the test client fails on one).
    let as_text = tokio::task::spawn_blocking({
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let loaded = client.load_session(&session, &project);
            client.finish();
            loaded
        }
    })
    .await
    .unwrap();
    assert!(as_text.ui.is_empty());
    let shown = as_text.text_of("agent_message_chunk");
    assert!(
        shown.ends_with(
            "\n\n[agent86UI surface \"form\": this client cannot draw it, so it is shown as \
             text; answer in your reply]\nName: (empty)\n[OK]\n"
        ),
        "{shown}"
    );
}

#[tokio::test]
async fn a_client_without_the_basic_catalog_is_not_offered_render_ui() {
    let server = MockServer::start(vec![sse_text("Hi.", "stop"), sse_text("Hi.", "stop")]).await;
    let workspace = Workspace::with_config("acp-a2ui-none", Some(&server), AUTO);
    let project = workspace.project();
    tokio::task::spawn_blocking({
        let mut first = workspace.connect();
        let mut second = workspace.connect();
        move || {
            // Without the extension, and with it but only another catalog.
            first.initialize();
            let session = first.new_session(&project);
            first.prompt(&session, "Hello");
            first.finish();
            second.initialize_with(
                json!({"_meta": {A2UI_CAPABILITY: {"supportedCatalogIds": ["https://example.com/other.json"]}}}),
            );
            second.wants_ui = false;
            let session = second.new_session(&project);
            second.prompt(&session, "Hello");
            second.finish();
        }
    })
    .await
    .unwrap();
    for request in server.requests() {
        assert!(!offers(&request, "render_ui"), "{}", request.body);
    }
}

// `ask_user` over ACP (ADR 0006, slice 5): the client's own form, agent86's form
// through the a2ui extension, or text that ends the turn.

const PLAN_QUESTION: &str = r#"{"title": "Your plan", "questions": [
    {"id": "plan", "question": "Which plan?", "kind": "choice", "options": ["Free", "Pro"]},
    {"id": "seats", "question": "How many seats?", "kind": "number", "optional": true}
]}"#;

/// The last message of the model's `n`th request.
fn last_sent(server: &MockServer, n: usize) -> Value {
    server.requests()[n].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn a_client_with_its_own_form_is_asked_the_questions_and_its_answers_are_the_result() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("c1", "ask_user", PLAN_QUESTION)]),
        sse_text("Pro it is.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config("acp-questions", Some(&server), AUTO);
    let project = workspace.project();
    let (init, turn) = tokio::task::spawn_blocking({
        let mut client = workspace.connect();
        move || {
            client.questions_answer = Some(json!({"plan": "Pro", "seats": 3}));
            let init = client.initialize_with(json!({"_meta": {QUESTIONS_CAPABILITY: true}}));
            let session = client.new_session(&project);
            let turn = client.prompt(&session, "Set up my plan");
            client.finish();
            (init, turn)
        }
    })
    .await
    .unwrap();
    assert_eq!(
        init["result"]["agentCapabilities"]["_meta"][QUESTIONS_CAPABILITY],
        json!({"version": 1})
    );
    assert_eq!(turn.response["result"]["stopReason"], "end_turn");
    assert_eq!(turn.requests.len(), 1, "{:?}", turn.requests);
    let asked = &turn.requests[0]["params"];
    assert_eq!(asked["title"], "Your plan");
    assert_eq!(asked["questions"][0]["options"], json!(["Free", "Pro"]));
    assert_eq!(asked["questions"][1]["optional"], true);
    assert!(asked["sessionId"].is_string());
    let result = last_sent(&server, 1);
    assert_eq!(result["role"], "tool");
    assert_eq!(
        result["content"],
        "The user answered:\n{\"plan\": \"Pro\", \"seats\": 3}"
    );
    assert_eq!(turn.text_of("agent_message_chunk"), "Pro it is.");
}

#[tokio::test]
async fn a_client_that_renders_a2ui_answers_agent86s_own_form() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("c1", "ask_user", PLAN_QUESTION)]),
        sse_text("Free it is.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config("acp-questions-form", Some(&server), AUTO);
    let project = workspace.project();
    let turn = tokio::task::spawn_blocking({
        let mut client = workspace.connect();
        move || {
            client.ui_answer = Some(json!({"name": "answers", "surfaceId": "agent86_ask_1",
                "sourceComponentId": "send", "timestamp": "2026-11-26T10:00:00Z",
                "context": {"answers": {"plan": ["Free"], "seats": null}, "other": {}}}));
            client.initialize_with(renders_a2ui());
            let session = client.new_session(&project);
            let turn = client.prompt(&session, "Set up my plan");
            client.finish();
            turn
        }
    })
    .await
    .unwrap();
    // The form is drawn, waited on, and taken down.
    assert_eq!(turn.ui[0]["createSurface"]["surfaceId"], "agent86_ask_1");
    assert_eq!(
        turn.ui.last().unwrap()["deleteSurface"]["surfaceId"],
        "agent86_ask_1"
    );
    assert_eq!(turn.requests[0]["method"], A2UI_WAIT_METHOD);
    let content = last_sent(&server, 1)["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        content.starts_with("The user answered:\n{\"plan\": \"Free\""),
        "{content}"
    );
    assert_eq!(turn.text_of("agent_message_chunk"), "Free it is.");
}

#[tokio::test]
async fn any_other_client_gets_the_questions_as_text_and_the_turn_ends() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("c1", "ask_user", PLAN_QUESTION)]),
        sse_text("Pro, for 3 seats.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config("acp-questions-text", Some(&server), AUTO);
    let project = workspace.project();
    let (asked, answered) = tokio::task::spawn_blocking({
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let asked = client.prompt(&session, "Set up my plan");
            let answered = client.prompt(&session, "1 b, 2 three");
            client.finish();
            (asked, answered)
        }
    })
    .await
    .unwrap();
    // One model call: the turn ended on the questions, which the user read.
    assert_eq!(asked.response["result"]["stopReason"], "end_turn");
    assert!(asked.requests.is_empty(), "{:?}", asked.requests);
    let shown = asked.text_of("agent_message_chunk");
    assert_eq!(
        shown,
        "Your plan\n\n1. Which plan?\n   a) Free  b) Pro, or say something else\n\
         2. How many seats? (a number) (optional)\n\nAnswer in your reply, by number."
    );
    // The reply is the next turn; the history holds the call, its result, the
    // questions as the agent's message, and the reply.
    assert_eq!(answered.text_of("agent_message_chunk"), "Pro, for 3 seats.");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let messages = requests[1].body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles[roles.len() - 4..],
        ["assistant", "tool", "assistant", "user"]
    );
    assert!(messages[messages.len() - 3]["content"]
        .as_str()
        .unwrap()
        .contains("shown to the user as text"));
    assert_eq!(messages[messages.len() - 2]["content"], shown.as_str());
    assert_eq!(
        without_turn_note(messages[messages.len() - 1]["content"].as_str().unwrap()),
        "1 b, 2 three"
    );
}

#[tokio::test]
async fn ask_user_off_offers_no_questions_to_any_client() {
    let server = MockServer::start(vec![sse_text("Hi.", "stop")]).await;
    let workspace = Workspace::with_config(
        "acp-questions-off",
        Some(&server),
        "[guardrails]\napproval = \"auto\"\n[ui]\nask_user = \"off\"\n",
    );
    let project = workspace.project();
    tokio::task::spawn_blocking({
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            client.prompt(&session, "Hello");
            client.finish();
        }
    })
    .await
    .unwrap();
    assert!(!offers(&server.requests()[0], "ask_user"));
}

#[tokio::test]
async fn memory_methods_say_when_the_session_has_no_memory() {
    use agent86::acp::MEMORY_LIST_METHOD;
    let server = MockServer::start(vec![]).await;
    let workspace =
        Workspace::with_config("memory-off", Some(&server), "[memory]\nenabled = false\n");
    let reply = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let reply = client
                .request(MEMORY_LIST_METHOD, json!({"sessionId": session}))
                .response;
            client.finish();
            reply
        }
    })
    .await
    .unwrap();
    assert_eq!(reply["error"]["code"], -32600, "{reply}");
    assert_eq!(reply["error"]["message"], "Memory is off for this session");
}

const WRITE: (&str, &str, &str) = (
    "call_w",
    "write_file",
    r#"{"path":"out.txt","content":"hi\n"}"#,
);

/// One turn in which the model asks to write `out.txt`, and then says it is done;
/// `choose` is how the user answers the permission request (`None` cancels).
async fn write_turn(
    name: &str,
    config: &str,
    choose: Option<&'static str>,
) -> (Exchange, Workspace, MockServer) {
    let server = MockServer::start(vec![
        sse_tool_calls(&[WRITE]),
        sse_text("All done.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config(name, Some(&server), config);
    let exchange = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        client.choose = choose;
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let exchange = client.prompt(&session, "Write the file");
            client.finish();
            exchange
        }
    })
    .await
    .unwrap();
    (exchange, workspace, server)
}

#[tokio::test]
async fn an_approved_write_is_asked_about_then_done() {
    let (exchange, workspace, _server) = write_turn("approve", "", Some("allow-once")).await;

    // The call is reported, then asked about by id, then finished.
    assert_eq!(
        exchange.kinds(),
        ["tool_call", "tool_call_update", "agent_message_chunk"]
    );
    assert_eq!(exchange.requests.len(), 1);
    let request = &exchange.requests[0]["params"];
    assert_eq!(request["toolCall"]["toolCallId"], "call_w");
    assert_eq!(request["toolCall"]["kind"], "edit");
    // The user sees what would be written: a diff of a new file (no old text),
    // then the tool's own preview as text, for a client that does not show diffs.
    let out_path =
        agent86::tools::display_path(&workspace.project().canonicalize().unwrap().join("out.txt"));
    assert_eq!(
        request["toolCall"]["content"][0],
        json!({"type": "diff", "path": out_path, "oldText": null, "newText": "hi\n"})
    );
    let shown = request["toolCall"]["content"][1]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(shown.contains("new file: out.txt"), "{shown}");
    assert!(shown.contains("hi"), "{shown}");
    assert_eq!(
        request["toolCall"]["locations"],
        json!([{"path": out_path, "line": 1}])
    );
    // The call was announced with where it writes, before anyone was asked.
    assert_eq!(
        exchange.updates[0]["params"]["update"]["locations"],
        json!([{"path": out_path}])
    );
    let ids: Vec<&str> = request["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| option["optionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["allow-once", "reject-once"]);

    assert_eq!(disk_text(&workspace.project().join("out.txt")), "hi\n");
    let done = &exchange.updates[1]["params"]["update"];
    assert_eq!(done["toolCallId"], "call_w");
    assert_eq!(done["status"], "completed");
    // What was written, as a diff, ahead of the text the model was shown.
    assert_eq!(
        done["content"][0],
        json!({"type": "diff", "path": out_path, "oldText": null, "newText": "hi\n"})
    );
    assert_eq!(done["content"][1]["type"], "content");
    assert_eq!(done["locations"], json!([{"path": out_path, "line": 1}]));
    assert_eq!(exchange.text_of("agent_message_chunk"), "All done.");
    assert_eq!(exchange.response["result"]["stopReason"], "end_turn");
}

/// One auto-approved turn in `name`'s workspace (holding `files`) in which the
/// model makes `calls`, then says it is done.
async fn file_turn(
    name: &str,
    files: &[(&str, &str)],
    calls: &[(&str, &str, &str)],
) -> (Exchange, Workspace) {
    let server =
        MockServer::start(vec![sse_tool_calls(calls), sse_text("All done.", "stop")]).await;
    let workspace = Workspace::with_config(
        name,
        Some(&server),
        "[guardrails]\napproval = \"auto\"\n\n[ui]\ntool_use = \"full\"\n",
    );
    for (path, text) in files {
        std::fs::write(workspace.project().join(path), text).unwrap();
    }
    let exchange = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let exchange = client.prompt(&session, "Change the files");
            client.finish();
            exchange
        }
    })
    .await
    .unwrap();
    (exchange, workspace)
}

/// The completed `tool_call_update` for `id`.
fn completed<'a>(exchange: &'a Exchange, id: &str) -> &'a Value {
    exchange
        .updates
        .iter()
        .map(|message| &message["params"]["update"])
        .find(|update| update["sessionUpdate"] == "tool_call_update" && update["toolCallId"] == id)
        .unwrap_or_else(|| panic!("no update for {id}"))
}

#[tokio::test]
async fn an_edit_is_a_diff_of_the_whole_file_at_its_first_changed_line() {
    let (exchange, workspace) = file_turn(
        "diff-edit",
        &[("notes.txt", "one\ntwo\nthree\n")],
        &[(
            "call_e",
            "edit_file",
            r#"{"path":"notes.txt","old_string":"three","new_string":"THREE"}"#,
        )],
    )
    .await;
    let path = agent86::tools::display_path(
        &workspace
            .project()
            .canonicalize()
            .unwrap()
            .join("notes.txt"),
    );

    let call = &exchange.updates[0]["params"]["update"];
    assert_eq!(call["kind"], "edit");
    assert_eq!(call["locations"], json!([{"path": path}]));
    let done = completed(&exchange, "call_e");
    assert_eq!(done["status"], "completed");
    assert_eq!(
        done["content"][0],
        json!({
            "type": "diff",
            "path": path,
            "oldText": "one\ntwo\nthree\n",
            "newText": "one\ntwo\nTHREE\n"
        })
    );
    // The text item is still there, holding the unified diff the model saw.
    let text = done["content"][1]["content"]["text"].as_str().unwrap();
    assert!(text.contains("-three\n+THREE"), "{text}");
    assert_eq!(done["locations"], json!([{"path": path, "line": 3}]));
}

#[tokio::test]
async fn a_file_over_the_cap_keeps_only_the_text_and_its_location() {
    let big = "x\n".repeat(agent86::tools::MAX_CHANGE_TEXT_BYTES / 2 + 1);
    let content = format!("{big}tail\n");
    let arguments = json!({"path": "big.txt", "content": content}).to_string();
    let (exchange, workspace) = file_turn(
        "diff-cap",
        &[("big.txt", &big)],
        &[("call_b", "write_file", &arguments)],
    )
    .await;
    let path =
        agent86::tools::display_path(&workspace.project().canonicalize().unwrap().join("big.txt"));

    let done = completed(&exchange, "call_b");
    assert_eq!(done["status"], "completed");
    let content = done["content"].as_array().unwrap();
    assert_eq!(content.len(), 1, "{content:?}");
    assert_eq!(content[0]["type"], "content");
    assert!(content[0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("+tail"));
    let line = agent86::tools::MAX_CHANGE_TEXT_BYTES / 2 + 2;
    assert_eq!(done["locations"], json!([{"path": path, "line": line}]));
}

#[tokio::test]
async fn reads_carry_their_path_and_searches_their_kind() {
    let (exchange, workspace) = file_turn(
        "diff-kinds",
        &[("a.txt", "needle\n")],
        &[
            ("call_r", "read_file", r#"{"path":"a.txt"}"#),
            ("call_s", "search_files", r#"{"pattern":"needle"}"#),
            ("call_f", "find_files", r#"{"pattern":"*.txt"}"#),
        ],
    )
    .await;
    let path =
        agent86::tools::display_path(&workspace.project().canonicalize().unwrap().join("a.txt"));

    let calls: Vec<&Value> = exchange
        .updates
        .iter()
        .map(|message| &message["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "tool_call")
        .collect();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["kind"], "read");
    assert_eq!(calls[0]["locations"], json!([{"path": path}]));
    assert_eq!(calls[1]["kind"], "search");
    assert_eq!(calls[2]["kind"], "search");
    assert!(calls[1].get("locations").is_none());
    let found = completed(&exchange, "call_s");
    assert_eq!(found["content"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_rejected_or_cancelled_write_does_not_happen_and_the_model_is_told() {
    for (name, choose) in [("reject", Some("reject-once")), ("cancel", None)] {
        let (exchange, workspace, server) = write_turn(name, "", choose).await;
        assert_eq!(exchange.requests.len(), 1, "{name}");
        assert!(
            !workspace.project().join("out.txt").exists(),
            "{name}: the file was written anyway"
        );
        let done = &exchange.updates[1]["params"]["update"];
        assert_eq!(done["status"], "failed", "{name}");
        // The turn went on: the model saw the refusal and answered.
        assert_eq!(
            exchange.text_of("agent_message_chunk"),
            "All done.",
            "{name}"
        );
        assert_eq!(
            exchange.response["result"]["stopReason"], "end_turn",
            "{name}"
        );
        let second = server.requests()[1].body["messages"].to_string();
        assert!(second.contains("declined by user"), "{name}: {second}");
    }
}

#[tokio::test]
async fn auto_mode_asks_nobody_and_deny_mode_refuses() {
    let (auto, workspace, _server) =
        write_turn("auto", "[guardrails]\napproval = \"auto\"\n", None).await;
    assert!(auto.requests.is_empty());
    assert!(workspace.project().join("out.txt").exists());
    assert_eq!(auto.updates[1]["params"]["update"]["status"], "completed");

    let (deny, workspace, server) = write_turn(
        "deny",
        "[guardrails]\napproval = \"deny\"\n",
        Some("allow-once"),
    )
    .await;
    assert!(deny.requests.is_empty());
    assert!(!workspace.project().join("out.txt").exists());
    assert_eq!(deny.updates[1]["params"]["update"]["status"], "failed");
    let second = server.requests()[1].body["messages"].to_string();
    assert!(second.contains("blocked by approval policy"), "{second}");
}

/// An SSE reply that says `text` and then goes quiet, as a slow model does.
fn stalling(text: &str) -> Reply {
    let chunk =
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]});
    Reply::StallAfter(format!("data: {chunk}\n\n"))
}

#[tokio::test]
async fn cancelling_stops_a_turn_that_is_streaming_and_the_session_goes_on() {
    let server = MockServer::start(vec![
        stalling("Thinking about"),
        sse_text("Fresh start.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("cancel-stream", Some(&server));
    let (cancelled, next) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            client.cancel_on_update = Some(session.clone());
            let cancelled = client.prompt(&session, "Go on and on");
            let next = client.prompt(&session, "Again");
            client.finish();
            (cancelled, next)
        }
    })
    .await
    .unwrap();
    // What streamed before the cancel arrived, then `cancelled`: not an error.
    assert!(cancelled
        .text_of("agent_message_chunk")
        .starts_with("Thinking about"));
    assert_eq!(
        cancelled.response["result"]["stopReason"], "cancelled",
        "{}",
        cancelled.response
    );
    // The next turn is not poisoned by the cancel.
    assert_eq!(next.text_of("agent_message_chunk"), "Fresh start.");
    assert_eq!(next.response["result"]["stopReason"], "end_turn");
}

#[tokio::test]
async fn cancelling_while_a_permission_request_is_open_declines_it_and_ends_the_turn() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[WRITE]),
        sse_text("Should not be asked.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("cancel-permission", Some(&server));
    let exchange = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            client.cancel_on_request = Some(session.clone());
            client.choose = None;
            let exchange = client.prompt(&session, "Write the file");
            client.finish();
            exchange
        }
    })
    .await
    .unwrap();
    assert_eq!(exchange.requests.len(), 1);
    assert_eq!(
        exchange.response["result"]["stopReason"], "cancelled",
        "{}",
        exchange.response
    );
    assert!(!workspace.project().join("out.txt").exists());
    // The turn stopped there: the model was not asked again.
    assert_eq!(server.requests().len(), 1);
    // The harness closes a cancelled turn without a result event for the call it
    // never ran (the history still answers it), so the editor, which marks the
    // turn's unfinished calls cancelled itself, sees the call and the notice.
    assert_eq!(exchange.kinds()[0], "tool_call");
    assert!(!exchange
        .updates
        .iter()
        .any(|message| message["params"]["update"]["status"] == "completed"));
    assert!(exchange
        .text_of("agent_message_chunk")
        .contains("[cancelled]"));
}

#[tokio::test]
async fn a_saved_session_loads_with_its_history_replayed_and_goes_on() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("call_1", "list_dir", r#"{"path":"."}"#)]),
        sse_text("One directory.", "stop"),
        sse_text("Same one.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("load", Some(&server));
    let project = workspace.project();

    // One process makes a session and leaves.
    let session = tokio::task::spawn_blocking({
        let project = project.clone();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            client.prompt(&session, "What is here?");
            client.finish();
            session
        }
    })
    .await
    .unwrap();

    // Another loads it.
    let (missing, loaded, next) = tokio::task::spawn_blocking({
        let session = session.clone();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let missing = client.load_session("0123456789ab", &project);
            let loaded = client.load_session(&session, &project);
            let next = client.prompt(&session, "And again?");
            client.finish();
            (missing, loaded, next)
        }
    })
    .await
    .unwrap();

    assert_eq!(
        missing.response["error"]["code"], -32002,
        "{}",
        missing.response
    );
    assert_eq!(
        loaded.kinds(),
        [
            "user_message_chunk",
            "tool_call",
            "tool_call_update",
            "agent_message_chunk"
        ]
    );
    // Nothing but the settings the editor's pickers show.
    assert_eq!(
        loaded.response["result"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["configOptions"]
    );
    assert_eq!(loaded.text_of("user_message_chunk"), "What is here?");
    assert_eq!(loaded.text_of("agent_message_chunk"), "One directory.");
    let call = &loaded.updates[1]["params"]["update"];
    assert_eq!(call["toolCallId"], "call_1");
    assert_eq!(call["name"], "list_dir");
    assert_eq!(call["kind"], "read");
    assert_eq!(
        loaded.updates[2]["params"]["update"]["toolCallId"],
        "call_1"
    );

    // A prompt in the loaded session carries the earlier conversation to the model.
    assert_eq!(next.text_of("agent_message_chunk"), "Same one.");
    let sent = server.requests()[2].body["messages"].to_string();
    assert!(sent.contains("What is here?"), "{sent}");
    assert!(sent.contains("One directory."), "{sent}");
    assert!(sent.contains("And again?"), "{sent}");
}

#[tokio::test]
async fn a_saved_session_resumes_without_its_history_and_goes_on() {
    // Beyond Python: `session/resume` reopens a session as `session/load` does but
    // replays nothing, as the spec requires; the model still sees the history.
    let server = MockServer::start(vec![
        sse_tool_calls(&[("call_1", "list_dir", r#"{"path":"."}"#)]),
        sse_text("One directory.", "stop"),
        sse_tool_calls(&[("call_1", "list_dir", r#"{"path":"."}"#)]),
        sse_text("Same one.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("session-resume", Some(&server));
    let project = workspace.project();
    let session = tokio::task::spawn_blocking({
        let project = project.clone();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            client.prompt(&session, "What is here?");
            client.finish();
            session
        }
    })
    .await
    .unwrap();

    let (initialized, early, missing, resumed, next) = tokio::task::spawn_blocking({
        let session = session.clone();
        let mut client = workspace.connect();
        move || {
            let resume = |client: &mut Client, id: &str| {
                client.request(
                    "session/resume",
                    json!({"sessionId": id, "cwd": project.to_str().unwrap(), "mcpServers": []}),
                )
            };
            let early = resume(&mut client, &session);
            let initialized = client.initialize();
            let missing = resume(&mut client, "0123456789ab");
            let resumed = resume(&mut client, &session);
            let next = client.prompt(&session, "And again?");
            client.finish();
            (initialized, early, missing, resumed, next)
        }
    })
    .await
    .unwrap();

    assert_eq!(
        initialized["result"]["agentCapabilities"]["sessionCapabilities"]["resume"],
        json!({})
    );
    assert_eq!(
        early.response["error"]["code"], -32600,
        "{}",
        early.response
    );
    assert_eq!(
        missing.response["error"]["code"], -32002,
        "{}",
        missing.response
    );
    // No replay: not one update before the response, and the same result as a load.
    assert!(resumed.updates.is_empty(), "{:?}", resumed.updates);
    assert_eq!(
        resumed.response["result"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["configOptions"]
    );
    assert_eq!(next.text_of("agent_message_chunk"), "Same one.");
    let sent = server.requests()[3].body["messages"].to_string();
    assert!(sent.contains("What is here?"), "{sent}");
    assert!(sent.contains("One directory."), "{sent}");
    assert!(sent.contains("And again?"), "{sent}");
    // The earlier call's id stays taken though it was not replayed, so the new call
    // does not reuse an id the editor may already hold.
    assert_eq!(
        next.updates[0]["params"]["update"]["toolCallId"],
        "call_1#1"
    );
}

/// `python3` or `python`, whichever runs; the live-server tests skip without one.
fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|candidate| {
        Command::new(candidate)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    })
}

fn mcp_script() -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mcp/server.py")
        .display()
        .to_string()
}

/// One turn against a session that names `servers`; the model makes `calls` (each its
/// own step) and then says "Done.". The user allows what is asked. Returns the
/// exchange, the requests the model received, and what the agent said on stderr.
async fn mcp_turn(
    name: &str,
    servers: Value,
    calls: Vec<(&'static str, &'static str, String)>,
) -> (Exchange, Vec<support::Recorded>, String) {
    let mut replies: Vec<Reply> = calls
        .iter()
        .map(|(id, tool, arguments)| sse_tool_calls(&[(id, tool, arguments.as_str())]))
        .collect();
    replies.push(sse_text("Done.", "stop"));
    let server = MockServer::start(replies).await;
    let workspace = Workspace::new(name, Some(&server));
    let (exchange, output) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session_with(&project, servers);
            let exchange = client.prompt(&session, "Use the tools");
            (exchange, client.finish())
        }
    })
    .await
    .unwrap();
    (
        exchange,
        server.requests(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn a_stdio_server_the_editor_names_is_started_and_its_tools_are_used() {
    let Some(python) = python() else { return };
    let servers = json!([{
        "name": "fx", "command": python, "args": [mcp_script(), "normal"], "env": []
    }]);
    let (exchange, requests, _) = mcp_turn(
        "mcp-stdio",
        servers,
        vec![
            ("c_add", "mcp__fx__add", r#"{"a":2,"b":3}"#.to_owned()),
            ("c_echo", "mcp__fx__echo", r#"{"text":"hello"}"#.to_owned()),
        ],
    )
    .await;

    // The model was offered the editor's server's tools.
    assert!(requests[0].body["tools"]
        .to_string()
        .contains("mcp__fx__add"));
    // The read-only one ran unasked; the other was put to the user.
    assert_eq!(exchange.requests.len(), 1);
    assert_eq!(
        exchange.requests[0]["params"]["toolCall"]["toolCallId"],
        "c_echo"
    );
    assert_eq!(exchange.requests[0]["params"]["toolCall"]["kind"], "other");
    let results: Vec<&Value> = exchange
        .updates
        .iter()
        .map(|message| &message["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "tool_call_update")
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["status"], "completed");
    assert!(results[0]["content"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains('5'));
    assert!(results[1]["content"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("hello"));
    assert_eq!(exchange.response["result"]["stopReason"], "end_turn");
}

#[tokio::test]
async fn values_the_editor_sends_are_literal_and_never_expanded_from_the_agents_environment() {
    let Some(python) = python() else { return };
    // The test's environment holds AGENT86_TEST_MOCK_KEY; a `${...}` reference to it
    // in a value from the editor must reach the server as the text it is.
    let servers = json!([{
        "name": "fx", "command": python, "args": [mcp_script(), "normal"],
        "env": [{"name": "MCP_TEST_TOKEN", "value": "${AGENT86_TEST_MOCK_KEY}"}]
    }]);
    let (exchange, _, _) = mcp_turn(
        "mcp-literal",
        servers,
        vec![("c1", "mcp__fx__secret", "{}".to_owned())],
    )
    .await;
    let result = exchange
        .updates
        .iter()
        .map(|message| &message["params"]["update"])
        .find(|update| update["sessionUpdate"] == "tool_call_update")
        .expect("the call finished");
    let text = result["content"][0]["content"]["text"].as_str().unwrap();
    assert!(text.contains("token=${AGENT86_TEST_MOCK_KEY}"), "{text}");
    assert!(!text.contains("sk-test-"), "{text}");
}

/// The fixture server speaking streamable HTTP, stopped when dropped.
struct HttpServer {
    child: Child,
    port: u16,
}

impl HttpServer {
    fn start(python: &str) -> Self {
        let mut child = Command::new(python)
            .args([mcp_script().as_str(), "http"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line.trim().strip_prefix("PORT ").unwrap().parse().unwrap();
        Self { child, port }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn an_http_server_the_editor_names_gets_the_editors_headers() {
    let Some(python) = python() else { return };
    let http = HttpServer::start(python);
    let servers = json!([{
        "type": "http", "name": "web", "url": format!("http://127.0.0.1:{}/mcp", http.port),
        "headers": [{"name": "Authorization", "value": "Bearer from-the-editor"}]
    }]);
    let (exchange, _, _) = mcp_turn(
        "mcp-http",
        servers,
        vec![("c1", "mcp__web__headers", "{}".to_owned())],
    )
    .await;
    let result = exchange
        .updates
        .iter()
        .map(|message| &message["params"]["update"])
        .find(|update| update["sessionUpdate"] == "tool_call_update")
        .expect("the call finished");
    let text = result["content"][0]["content"]["text"].as_str().unwrap();
    assert!(text.contains("Bearer from-the-editor"), "{text}");
}

#[tokio::test]
async fn a_server_that_will_not_start_does_not_stop_the_session() {
    let servers = json!([
        {"name": "broken", "command": "/definitely/not/a/program", "args": [], "env": []}
    ]);
    let (exchange, _, stderr) = mcp_turn("mcp-broken", servers, vec![]).await;
    assert_eq!(exchange.text_of("agent_message_chunk"), "Done.");
    assert_eq!(exchange.response["result"]["stopReason"], "end_turn");
    assert!(stderr.contains("MCP server 'broken'"), "{stderr}");
    assert!(stderr.contains("failed to start"), "{stderr}");
}

const BOTH_FILE_METHODS: fn() -> Value =
    || json!({"fs": {"readTextFile": true, "writeTextFile": true}});

/// One turn in which the model makes `calls` (each its own step) and says "Done.",
/// against an editor advertising `capabilities` and holding `buffers` (relative
/// paths in the project). `refuse_writes` is how the editor answers a write.
async fn editor_turn(
    name: &str,
    capabilities: Value,
    buffers: &[(&str, &str)],
    disk: &[(&str, &str)],
    refuse_writes: Option<&'static str>,
    calls: Vec<(&'static str, &'static str, &'static str)>,
) -> (
    Exchange,
    Workspace,
    std::collections::HashMap<String, String>,
    MockServer,
) {
    let mut replies: Vec<Reply> = calls.iter().map(|call| sse_tool_calls(&[*call])).collect();
    replies.push(sse_text("Done.", "stop"));
    let server = MockServer::start(replies).await;
    let workspace = Workspace::new(name, Some(&server));
    for (path, content) in disk {
        std::fs::write(workspace.project().join(path), content).unwrap();
    }
    let (exchange, held) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let buffers: Vec<(String, String)> = buffers
            .iter()
            .map(|(path, text)| (project.join(path).display().to_string(), (*text).to_owned()))
            .collect();
        let mut client = workspace.connect();
        move || {
            client.buffers.extend(buffers);
            client.refuse_writes = refuse_writes;
            client.initialize_with(capabilities);
            let session = client.new_session(&project);
            let exchange = client.prompt(&session, "Work on the files");
            let held = client.buffers.clone();
            client.finish();
            (exchange, held)
        }
    })
    .await
    .unwrap();
    (exchange, workspace, held, server)
}

fn tool_result_text(exchange: &Exchange) -> String {
    exchange
        .updates
        .iter()
        .map(|message| &message["params"]["update"])
        .find(|update| update["sessionUpdate"] == "tool_call_update")
        .expect("a call finished")["content"]
        .as_array()
        .and_then(|content| content.last())
        .expect("content")["content"]["text"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn reads_come_from_the_editors_buffer_not_the_disk() {
    let (exchange, _workspace, _, _) = editor_turn(
        "fs-read",
        BOTH_FILE_METHODS(),
        &[("notes.txt", "unsaved changes\n")],
        &[("notes.txt", "saved\n")],
        None,
        vec![("c1", "read_file", r#"{"path":"notes.txt"}"#)],
    )
    .await;
    assert_eq!(tool_result_text(&exchange), "unsaved changes\n");
    assert_eq!(exchange.files.len(), 1);
    let request = &exchange.files[0];
    assert_eq!(request["method"], "fs/read_text_file");
    assert_eq!(request["params"]["sessionId"].as_str().unwrap().len(), 12);
    assert!(request["params"]["path"]
        .as_str()
        .unwrap()
        .ends_with("notes.txt"));
    assert_eq!(exchange.response["result"]["stopReason"], "end_turn");
}

#[tokio::test]
async fn a_file_the_editor_does_not_have_is_read_from_the_disk() {
    let (exchange, _workspace, _, _) = editor_turn(
        "fs-read-disk",
        BOTH_FILE_METHODS(),
        &[],
        &[("only-on-disk.txt", "from the disk\n")],
        None,
        vec![("c1", "read_file", r#"{"path":"only-on-disk.txt"}"#)],
    )
    .await;
    // Asked, answered with an error, and the disk read instead.
    assert_eq!(exchange.files.len(), 1);
    assert_eq!(tool_result_text(&exchange), "from the disk\n");
}

#[tokio::test]
async fn writes_land_in_the_editor_and_the_approval_shows_the_change_from_its_buffer() {
    let (exchange, workspace, held, _) = editor_turn(
        "fs-write",
        BOTH_FILE_METHODS(),
        &[("notes.txt", "unsaved\n")],
        &[("notes.txt", "saved\n")],
        None,
        vec![(
            "c1",
            "write_file",
            r#"{"path":"notes.txt","content":"replaced\n"}"#,
        )],
    )
    .await;
    // The user was shown the change from what the editor holds, as a diff and as
    // text.
    let content = &exchange.requests[0]["params"]["toolCall"]["content"];
    assert_eq!(content[0]["type"], "diff");
    assert_eq!(content[0]["oldText"], "unsaved\n");
    assert_eq!(content[0]["newText"], "replaced\n");
    let shown = content[1]["content"]["text"].as_str().unwrap();
    assert!(
        shown.contains("-unsaved") && shown.contains("+replaced"),
        "{shown}"
    );
    // The write went to the editor, not behind its back to the disk.
    let writes: Vec<&Value> = exchange
        .files
        .iter()
        .filter(|request| request["method"] == "fs/write_text_file")
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0]["params"]["content"], "replaced\n");
    let path = workspace.project().join("notes.txt").display().to_string();
    assert_eq!(held[&path], "replaced\n");
    assert_eq!(disk_text(&workspace.project().join("notes.txt")), "saved\n");
    assert!(tool_result_text(&exchange).contains("Wrote"));
}

#[tokio::test]
async fn edit_file_works_on_the_editors_buffer() {
    let (exchange, workspace, held, _) = editor_turn(
        "fs-edit",
        BOTH_FILE_METHODS(),
        &[("a.rs", "fn one() {}\nfn two() {}\n")],
        &[("a.rs", "stale\n")],
        None,
        vec![(
            "c1",
            "edit_file",
            r#"{"path":"a.rs","old_string":"two","new_string":"deux"}"#,
        )],
    )
    .await;
    let path = workspace.project().join("a.rs").display().to_string();
    assert_eq!(held[&path], "fn one() {}\nfn deux() {}\n");
    assert!(
        tool_result_text(&exchange).contains("Edited"),
        "{}",
        tool_result_text(&exchange)
    );
}

#[tokio::test]
async fn a_write_the_editor_refuses_fails_the_call_and_does_not_touch_the_disk() {
    let (exchange, workspace, _, _) = editor_turn(
        "fs-refuse",
        BOTH_FILE_METHODS(),
        &[("notes.txt", "unsaved\n")],
        &[("notes.txt", "saved\n")],
        Some("the buffer is read-only"),
        vec![(
            "c1",
            "write_file",
            r#"{"path":"notes.txt","content":"replaced\n"}"#,
        )],
    )
    .await;
    let done = exchange
        .updates
        .iter()
        .map(|message| &message["params"]["update"])
        .find(|update| update["sessionUpdate"] == "tool_call_update")
        .unwrap();
    assert_eq!(done["status"], "failed");
    assert!(tool_result_text(&exchange).contains("the buffer is read-only"));
    assert_eq!(disk_text(&workspace.project().join("notes.txt")), "saved\n");
}

#[tokio::test]
async fn only_what_the_editor_advertises_is_used() {
    // Reads offered, writes not: the read comes from the editor, the write goes to
    // the disk, and the editor is never sent a method it did not advertise.
    let (exchange, workspace, held, _) = editor_turn(
        "fs-read-only",
        json!({"fs": {"readTextFile": true}}),
        &[("notes.txt", "unsaved\n")],
        &[("notes.txt", "saved\n")],
        None,
        vec![(
            "c1",
            "write_file",
            r#"{"path":"notes.txt","content":"replaced\n"}"#,
        )],
    )
    .await;
    assert!(exchange
        .files
        .iter()
        .all(|request| request["method"] == "fs/read_text_file"));
    assert!(!exchange.files.is_empty());
    assert_eq!(
        disk_text(&workspace.project().join("notes.txt")),
        "replaced\n"
    );
    assert_eq!(held.values().cloned().collect::<Vec<_>>(), ["unsaved\n"]);

    // Nothing advertised: no `fs/*` request at all, as in every earlier test.
    let (exchange, _workspace, _, _) = editor_turn(
        "fs-none",
        json!({}),
        &[("notes.txt", "unsaved\n")],
        &[("notes.txt", "saved\n")],
        None,
        vec![("c1", "read_file", r#"{"path":"notes.txt"}"#)],
    )
    .await;
    assert!(exchange.files.is_empty());
    assert_eq!(tool_result_text(&exchange), "saved\n");
}

/// A file's text with Windows line endings normalised: the write tools translate `\n`
/// to `\r\n` there, as Python does.
fn disk_text(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap().replace("\r\n", "\n")
}

fn command_names(client: &Client) -> Vec<&str> {
    client
        .commands
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn the_commands_are_advertised_and_run_without_the_model() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("commands", Some(&server));
    let (names, hints, mode, bad, cost, tools, model_help, bad_model) =
        tokio::task::spawn_blocking({
            let project = workspace.project();
            let mut client = workspace.connect();
            move || {
                client.initialize();
                let session = client.new_session(&project);
                // The list arrives after the response, so the next read picks it up.
                let mode = client.prompt(&session, "/mode");
                let names: Vec<String> = command_names(&client)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                let hints: Vec<Option<String>> = client
                    .commands
                    .iter()
                    .map(|c| c["input"]["hint"].as_str().map(str::to_owned))
                    .collect();
                let bad = client.prompt(&session, "/mode sideways");
                let cost = client.prompt(&session, "/cost");
                let tools = client.prompt(&session, "/tools");
                let model_help = client.prompt(&session, "/model");
                let bad_model = client.prompt(&session, "/model nonsense");
                client.finish();
                (names, hints, mode, bad, cost, tools, model_help, bad_model)
            }
        })
        .await
        .unwrap();
    assert_eq!(
        names,
        [
            "mode", "model", "thinking", "toolview", "resume", "secret", "rename", "cost", "tools",
            "skills", "agents", "skill", "agent", "continue"
        ]
    );
    assert_eq!(hints.len(), 14);
    assert_eq!(hints[0].as_deref(), Some("ask, auto, or deny"));
    assert_eq!(hints[1].as_deref(), Some("provider:model"));
    assert_eq!(hints[2].as_deref(), Some("full, summary, or hidden"));
    assert_eq!(hints[3], hints[2]);
    assert!(hints[4].is_some());
    assert_eq!(hints[5].as_deref(), Some("forget NAME"));
    assert_eq!(hints[6].as_deref(), Some("new title"));
    assert_eq!((&hints[7], &hints[8], &hints[9]), (&None, &None, &None));
    assert_eq!(hints[10].as_deref(), Some("name (optional)"));
    assert_eq!(
        hints[11].as_deref(),
        Some("skill name, then the task (optional)")
    );
    assert_eq!(
        hints[12].as_deref(),
        Some("[--with-context] name, then the task")
    );
    assert_eq!(hints[13], None);
    for exchange in [&mode, &bad, &cost, &tools, &model_help, &bad_model] {
        assert_eq!(exchange.response["result"]["stopReason"], "end_turn");
        // The answer, then the settings as they now stand (a command may change one).
        assert_eq!(
            exchange.kinds(),
            ["agent_message_chunk", "config_option_update"]
        );
    }
    assert_eq!(mode.text_of("agent_message_chunk"), "approval mode: ask");
    assert!(bad
        .text_of("agent_message_chunk")
        .contains("unknown mode 'sideways'"));
    assert!(cost
        .text_of("agent_message_chunk")
        .starts_with("steps 0  in 0  out 0 tok"));
    assert!(tools.text_of("agent_message_chunk").contains("read_file"));
    let shown = model_help.text_of("agent_message_chunk");
    assert!(
        shown.contains("current model: ") && shown.contains(":test/model"),
        "{shown}"
    );
    // A refused switch leaves things as they were, and none of it reached the model.
    assert!(!bad_model.text_of("agent_message_chunk").is_empty());
    assert!(server.requests().is_empty());
}

/// Beyond Python: an editor session lists the project's skills as commands, and
/// `/<name> [task]` runs a turn with the skill chosen, through the prompt path, so
/// its approvals still reach the editor. `/skills` and a refused `/skill` are
/// answered without the model.
#[tokio::test]
async fn skills_are_offered_as_commands_and_run_as_turns() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[WRITE]),
        sse_text("Notes drafted.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("skill-commands", Some(&server));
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
    let (commands, listed, refused, turn) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        client.choose = Some("allow-once");
        move || {
            client.initialize();
            let session = client.new_session(&project);
            // The list arrives after the response, so the next read picks it up.
            let listed = client.prompt(&session, "/skills");
            let commands = client.commands.clone();
            let refused = client.prompt(&session, "/skill nope");
            let turn = client.prompt(&session, "/notes for 1.0.16");
            client.finish();
            (commands, listed, refused, turn)
        }
    })
    .await
    .unwrap();

    let notes = commands
        .iter()
        .find(|command| command["name"] == "notes")
        .expect("the skill is offered");
    assert_eq!(notes["description"], "Draft release notes.");
    assert_eq!(notes["input"]["hint"], "task (optional)");
    // A skill named like a built-in gets no command of its own.
    let named_cost = commands
        .iter()
        .filter(|command| command["name"] == "cost")
        .count();
    assert_eq!(named_cost, 1);

    let listed = listed.text_of("agent_message_chunk");
    assert!(listed.contains("notes\n  Draft release notes."), "{listed}");
    assert!(
        listed.contains("run with /skill cost (/cost is a built-in command)"),
        "{listed}"
    );
    assert_eq!(
        refused.text_of("agent_message_chunk"),
        "no skill named 'nope' · /skills lists them"
    );

    assert_eq!(turn.response["result"]["stopReason"], "end_turn");
    // The write the skill turn asked for was put to the editor, then done.
    assert_eq!(turn.requests.len(), 1);
    assert!(workspace.project().join("out.txt").exists());
    assert!(turn
        .text_of("agent_message_chunk")
        .contains("Notes drafted."));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let sent = requests[0].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .unwrap()
        .to_owned();
    assert!(
        sent.starts_with("The user ran the skill \"notes\"."),
        "{sent}"
    );
    assert!(sent.contains("Write notes in the past tense."), "{sent}");
    assert!(
        without_turn_note(&sent).ends_with("\n\nRequest: for 1.0.16"),
        "{sent}"
    );
}

/// `/cost` prices the session's usage under the ref the user wrote. The mock is an
/// OpenAI-compatible section, whose adapter calls itself `openai`, so a ref read back
/// from the provider (`openai:test/model`) would find no price.
#[tokio::test]
async fn cost_prices_an_openai_compatible_model_under_its_configured_ref() {
    let server = MockServer::start(vec![sse_text("Hello.", "stop")]).await;
    let workspace = Workspace::with_config(
        "cost-priced",
        Some(&server),
        "[pricing.models.\"mock:test/model\"]\ninput_per_mtok = 1000.0\noutput_per_mtok = 2000.0\n",
    );
    let cost = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            client.prompt(&session, "hello");
            let cost = client.prompt(&session, "/cost");
            client.finish();
            cost
        }
    })
    .await
    .unwrap();
    let shown = cost.text_of("agent_message_chunk");
    assert!(shown.contains("in 10  out 5 tok"), "{shown}");
    assert!(shown.contains("cost $"), "{shown}");
    assert!(!shown.contains("unpriced"), "{shown}");
}

/// A turn that calls a tool and answers, in `name`'s workspace with `extra` config,
/// returning its exchange.
async fn usage_turn(name: &str, extra: &str) -> Exchange {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("call_1", "list_dir", r#"{"path":"."}"#)]),
        sse_text("Two files.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config(name, Some(&server), extra);
    tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let exchange = client.prompt(&session, "What is here?");
            client.finish();
            exchange
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn each_model_call_reports_context_and_the_sessions_running_cost() {
    let exchange = usage_turn(
        "usage-priced",
        "[model.context_window]\n\"mock:test/model\" = 50000\n\n\
         [pricing.models.\"mock:test/model\"]\ninput_per_mtok = 1000.0\noutput_per_mtok = 2000.0\n",
    )
    .await;

    // One update per model call: the tool call (20 in, 8 out), then the answer
    // (10 in, 5 out). The update when the turn ends repeats the last, so it is
    // left out.
    let usage: Vec<&Value> = exchange
        .usage
        .iter()
        .map(|message| &message["params"]["update"])
        .collect();
    assert_eq!(usage.len(), 2, "{usage:?}");
    assert_eq!(usage[0]["used"], 20);
    assert_eq!(usage[1]["used"], 10);
    for update in &usage {
        assert_eq!(update["size"], 50000);
        assert_eq!(update["cost"]["currency"], "USD");
    }
    let first = usage[0]["cost"]["amount"].as_f64().unwrap();
    let total = usage[1]["cost"]["amount"].as_f64().unwrap();
    assert!((first - 0.036).abs() < 1e-9, "{first}");
    assert!((total - 0.056).abs() < 1e-9, "{total}");
    // The conversation itself is what it always was.
    assert_eq!(
        exchange.kinds(),
        ["tool_call", "tool_call_update", "agent_message_chunk"]
    );
}

/// Four prompts in one session, the first long, under a budget the fourth goes
/// over, so the fourth turn compacts; the client advertises `capabilities`.
/// Returns the fourth prompt's exchange.
async fn compacting_session(name: &str, capabilities: Value) -> Exchange {
    let server = MockServer::start(vec![
        sse_text("ok 1", "stop"),
        sse_text("ok 2", "stop"),
        sse_text("ok 3", "stop"),
        sse_text("GOAL: keep the long note.", "stop"),
        sse_text("ok 4", "stop"),
    ])
    .await;
    let workspace =
        Workspace::with_config(name, Some(&server), "[limits]\nmax_context_tokens = 520\n");
    tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize_with(capabilities);
            let session = client.new_session(&project);
            let note = format!("Remember this note: {}", "x".repeat(980));
            for prompt in [note.as_str(), "second question", "third question"] {
                let exchange = client.prompt(&session, prompt);
                assert!(
                    !exchange.kinds().contains(&"compaction_update"),
                    "too early"
                );
            }
            let fourth = client.prompt(&session, "fourth question");
            client.finish();
            fourth
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_compaction_is_a_compaction_update_only_for_a_client_that_takes_them() {
    let with = compacting_session("compaction-cap", json!({"session": {"compaction": {}}})).await;
    assert_eq!(
        with.kinds(),
        ["compaction_update", "agent_message_chunk"],
        "{:?}",
        with.updates
    );
    let update = &with.updates[0]["params"]["update"];
    assert_eq!(update["status"], "completed");
    assert!(update["compactionId"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(
        update["summary"],
        json!([{"type": "text", "text": "GOAL: keep the long note."}])
    );
    assert_eq!(with.text_of("agent_message_chunk"), "ok 4");

    // Without the capability (or with it `null`), the notice is a message, as before.
    for (name, capabilities) in [
        ("compaction-none", json!({})),
        ("compaction-null", json!({"session": {"compaction": null}})),
    ] {
        let without = compacting_session(name, capabilities).await;
        assert_eq!(
            without.kinds(),
            ["agent_message_chunk", "agent_message_chunk"],
            "{name}"
        );
        assert!(
            without
                .text_of("agent_message_chunk")
                .contains("[compacted 1 messages into a summary]"),
            "{name}"
        );
    }
}

/// One priced turn that delegates to `planner`, which lists the directory and
/// answers; the client advertises `capabilities`. Returns `initialize`'s result
/// and the turn's exchange.
async fn delegating_turn(name: &str, capabilities: Value) -> (Value, Exchange) {
    let server = MockServer::start(vec![
        sse_tool_calls(&[(
            "call_1",
            "delegate",
            r#"{"agent": "planner", "task": "Plan the change"}"#,
        )]),
        sse_tool_calls(&[("call_1", "list_dir", r#"{"path":"."}"#)]),
        sse_text("1. Do it.", "stop"),
        sse_text("Planned.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config(
        name,
        Some(&server),
        "[pricing.models.\"mock:test/model\"]\ninput_per_mtok = 1000.0\noutput_per_mtok = 2000.0\n",
    );
    tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            let initialized = client.initialize_with(capabilities);
            let session = client.new_session(&project);
            let exchange = client.prompt(&session, "Plan it");
            client.finish();
            (initialized, exchange)
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_client_that_asks_gets_each_model_call_and_sub_agent_on_its_card() {
    let (initialized, turn) = delegating_turn(
        "state-on",
        json!({"_meta": {"com.maetek.agent86/state": true}}),
    )
    .await;
    assert_eq!(
        initialized["result"]["agentCapabilities"]["_meta"]["com.maetek.agent86/state"],
        json!({"version": 1})
    );

    let kinds: Vec<String> = turn
        .state
        .iter()
        .map(|event| match event["kind"].as_str().unwrap() {
            "subagent" => format!("subagent {}", event["phase"].as_str().unwrap()),
            kind => kind.to_owned(),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "model_call",
            "subagent started",
            "model_call",
            "model_call",
            "subagent finished",
            "model_call"
        ],
        "{:?}",
        turn.state
    );
    let near = |value: &Value, expected: f64| {
        let value = value.as_f64().unwrap();
        assert!((value - expected).abs() < 1e-9, "{value} != {expected}");
    };
    let calls: Vec<&Value> = turn
        .state
        .iter()
        .filter(|event| event["kind"] == "model_call")
        .collect();
    // The main loop's call, then the planner's two, then the main loop's answer:
    // each priced, the turn's spend running across all of them.
    for (call, (cost, spent)) in
        calls
            .iter()
            .zip([(0.036, 0.036), (0.036, 0.072), (0.02, 0.092), (0.02, 0.112)])
    {
        near(&call["cost_usd"], cost);
        near(&call["turn_cost_usd"], spent);
        assert_eq!(call["priced"], true, "{call}");
        near(&call["cost_cap_usd"], 5.0);
        assert_eq!(call["model"], "test/model");
        assert!(call.get("session").is_none(), "{call}");
        assert!(call["ts"].is_f64(), "{call}");
    }
    // The planner's calls name the card the editor shows for the delegation.
    assert!(calls[0].get("card").is_none());
    assert_eq!(calls[1]["card"], "call_1");
    assert_eq!(calls[1]["agent"], "planner");
    assert_eq!(calls[2]["card"], "call_1");

    let started = &turn.state[1];
    assert_eq!(started["card"], "call_1");
    assert_eq!(started["agent"], "planner");
    assert_eq!(started["depth"], 1);
    assert_eq!(started["task"], "Plan the change");
    let finished = &turn.state[4];
    assert_eq!(finished["card"], "call_1");
    assert_eq!(finished["ok"], true);
    assert_eq!(finished["input_tokens"], 30);
    assert_eq!(finished["output_tokens"], 13);
    near(&finished["cost_usd"], 0.056);
}

#[tokio::test]
async fn a_client_that_does_not_ask_sees_exactly_what_it_did() {
    let (initialized, without) = delegating_turn("state-off", json!({})).await;
    // Advertised to everyone, as the spec asks; the client's assertion fails on any
    // state event, so none was sent.
    assert_eq!(
        initialized["result"]["agentCapabilities"]["_meta"]["com.maetek.agent86/state"],
        json!({"version": 1})
    );
    assert!(without.state.is_empty());

    // And the conversation itself is the same as for a client that asked.
    let (_, with) = delegating_turn(
        "state-compare",
        json!({"_meta": {"com.maetek.agent86/state": true}}),
    )
    .await;
    let bodies = |exchange: &Exchange| -> Vec<Value> {
        exchange
            .updates
            .iter()
            .chain(&exchange.usage)
            .map(|message| message["params"]["update"].clone())
            .collect()
    };
    assert_eq!(bodies(&without), bodies(&with));
    assert_eq!(without.response["result"], with.response["result"]);
}

/// Writes what it is told, and nothing else.
const WRITER: &str =
    "---\nname: writer\ndescription: Writes files.\ntools: write_file\n---\nWrite what you are asked to.\n";

/// One priced turn that delegates to two `writer` sub-agents at once, each of which
/// asks to write `x.txt` and then answers; the client advertises `capabilities`,
/// and with the state events it holds the first permission request until the
/// second question is waiting behind it.
async fn parallel_questions_turn(name: &str, capabilities: Value) -> Exchange {
    let write = || sse_tool_calls(&[("w", "write_file", r#"{"path":"x.txt","content":"x\n"}"#)]);
    let server = MockServer::start(vec![
        sse_tool_calls(&[
            ("a", "delegate", r#"{"agent": "writer", "task": "one"}"#),
            ("b", "delegate", r#"{"agent": "writer", "task": "two"}"#),
        ]),
        write(),
        write(),
        sse_text("wrote", "stop"),
        sse_text("wrote", "stop"),
        sse_text("Both done.", "stop"),
    ])
    .await;
    let workspace = Workspace::with_config(
        name,
        Some(&server),
        "[pricing.models.\"mock:test/model\"]\ninput_per_mtok = 1000.0\noutput_per_mtok = 2000.0\n",
    );
    let agents = workspace.root.join("home").join(".agent86").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(agents.join("writer.md"), WRITER).unwrap();
    tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize_with(capabilities);
            client.hold_until_waiting = client.wants_state;
            let session = client.new_session(&project);
            let exchange = client.prompt(&session, "Write it twice");
            client.finish();
            exchange
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn parallel_sub_agents_questions_say_who_asks_and_what_waits() {
    // Beyond Python: an approval inbox. Each question a sub-agent asks names it,
    // its card, where it works, and its spend so far, and the questions waiting
    // behind the one asked are listed, in the order they will be asked.
    let turn = parallel_questions_turn(
        "questions-on",
        json!({"_meta": {"com.maetek.agent86/state": true}}),
    )
    .await;
    assert_eq!(turn.response["result"]["stopReason"], "end_turn");
    assert_eq!(turn.requests.len(), 2, "{:?}", turn.requests);
    let mut cards = Vec::new();
    for request in &turn.requests {
        let params = &request["params"];
        let asker = &params["_meta"]["com.maetek.agent86/subagent"];
        let card = asker["card"].as_str().unwrap().to_owned();
        assert_eq!(params["toolCall"]["toolCallId"], format!("{card}/1"));
        assert_eq!(asker["agent"], "writer");
        assert_eq!(asker["depth"], 1);
        assert_eq!(asker["steps"], 1);
        assert_eq!(asker["worktree"], Value::Null);
        assert!(asker["run"].is_u64(), "{asker}");
        // One model call each so far, a tool call at the test's prices.
        assert!(
            (asker["cost_usd"].as_f64().unwrap() - 0.036).abs() < 1e-9,
            "{asker}"
        );
        assert!(asker["turn_cost_usd"].as_f64().unwrap() > 0.0, "{asker}");
        assert!((asker["cost_cap_usd"].as_f64().unwrap() - 5.0).abs() < 1e-9);
        cards.push(card);
    }
    cards.sort();
    assert_eq!(cards, ["a", "b"]);

    let questions: Vec<&Value> = turn
        .state
        .iter()
        .filter(|event| event["kind"] == "questions")
        .collect();
    let first = turn.requests[0]["params"]["toolCall"]["toolCallId"]
        .as_str()
        .unwrap();
    let second = turn.requests[1]["params"]["toolCall"]["toolCallId"]
        .as_str()
        .unwrap();
    // While the first was asked, the second waited behind it.
    let waited = questions
        .iter()
        .find(|event| !event["waiting"].as_array().unwrap().is_empty())
        .unwrap_or_else(|| panic!("no question waited: {questions:?}"));
    assert_eq!(waited["asking"]["call"], first);
    assert_eq!(waited["asking"]["kind"], "approval");
    assert_eq!(waited["asking"]["tool"], "write_file");
    let (card, _) = second.split_once('/').unwrap();
    assert_eq!(
        waited["waiting"],
        json!([{"kind": "approval", "tool": "write_file", "call": second, "agent": "writer", "card": card}])
    );
    // Then the second was asked with nothing behind it, and the queue emptied.
    assert!(questions
        .iter()
        .any(|event| event["asking"]["call"] == second && event["waiting"] == json!([])));
    let last = questions.last().unwrap();
    assert_eq!(last["asking"], Value::Null);
    assert_eq!(last["waiting"], json!([]));
}

#[tokio::test]
async fn a_client_that_does_not_ask_gets_its_questions_without_who_asks() {
    let turn = parallel_questions_turn("questions-off", json!({})).await;
    assert_eq!(turn.response["result"]["stopReason"], "end_turn");
    assert!(!turn.requests.is_empty());
    for request in &turn.requests {
        assert!(request["params"].get("_meta").is_none(), "{request}");
    }
    assert!(turn.state.is_empty());
}

#[tokio::test]
async fn an_unpriced_model_reports_its_context_but_no_cost() {
    let exchange = usage_turn("usage-unpriced", "").await;
    assert_eq!(exchange.usage.len(), 2);
    for message in &exchange.usage {
        let update = &message["params"]["update"];
        assert!(update["size"].as_u64().unwrap() > 0, "{update}");
        // Unknown, not zero: `cost` is left out.
        assert!(update.get("cost").is_none(), "{update}");
    }
}

#[tokio::test]
async fn setting_the_mode_changes_what_is_asked_and_unknown_slashes_reach_the_model() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[WRITE]),
        sse_text("Written.", "stop"),
        sse_text("The model saw it.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("commands-mode", Some(&server));
    let (set, write, other) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let set = client.prompt(&session, "/mode auto");
            let write = client.prompt(&session, "Write the file");
            let other = client.prompt(&session, "/frobnicate now");
            client.finish();
            (set, write, other)
        }
    })
    .await
    .unwrap();
    assert_eq!(set.text_of("agent_message_chunk"), "approval mode: auto");
    // In `auto` nothing is asked, so the write just happened.
    assert!(write.requests.is_empty());
    assert!(workspace.project().join("out.txt").exists());
    // A slash the agent does not own is an ordinary prompt.
    assert_eq!(other.text_of("agent_message_chunk"), "The model saw it.");
    let sent = server.requests().last().unwrap().body["messages"].to_string();
    assert!(sent.contains("/frobnicate now"), "{sent}");
}

/// The option with this id from a `configOptions` array.
fn option<'a>(options: &'a Value, id: &str) -> &'a Value {
    options
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == id)
        .unwrap_or_else(|| panic!("no option {id} in {options}"))
}

fn choice_values(option: &Value) -> Vec<&str> {
    option["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|choice| choice["value"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn the_editors_pickers_get_the_mode_and_the_models_and_can_change_them() {
    let server = MockServer::start(vec![sse_text("From the cheap model.", "stop")]).await;
    let workspace = Workspace::with_config(
        "config-options",
        Some(&server),
        "[model.route]\ncheap = \"mock:cheap/model\"\nfrontier = \"mock:big/model\"\n",
    );
    let (created, set_model, set_mode, bad_model, bad_mode, answer, after_command) =
        tokio::task::spawn_blocking({
            let project = workspace.project();
            let mut client = workspace.connect();
            move || {
                client.initialize();
                let created = client.request(
                    "session/new",
                    json!({"cwd": project.to_str().unwrap(), "mcpServers": []}),
                );
                let session = created.response["result"]["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let set = |client: &mut Client, id: &str, value: Value| {
                    client.request(
                        "session/set_config_option",
                        json!({"sessionId": session, "configId": id, "value": value}),
                    )
                };
                let set_model = set(&mut client, "model", json!("mock:cheap/model"));
                let set_mode = set(&mut client, "mode", json!("deny"));
                let bad_model = set(&mut client, "model", json!("mock:unlisted/model"));
                let bad_mode = set(&mut client, "mode", json!("sideways"));
                let answer = client.prompt(&session, "Which model?");
                // `/mode` from the prompt box moves the picker too.
                let after_command = client.prompt(&session, "/mode auto");
                client.finish();
                (
                    created,
                    set_model,
                    set_mode,
                    bad_model,
                    bad_mode,
                    answer,
                    after_command,
                )
            }
        })
        .await
        .unwrap();

    let options = &created.response["result"]["configOptions"];
    let mode = option(options, "mode");
    assert_eq!(mode["category"], "mode");
    assert_eq!(mode["type"], "select");
    assert_eq!(mode["currentValue"], "ask");
    assert_eq!(choice_values(mode), ["ask", "auto", "deny"]);
    let model = option(options, "model");
    assert_eq!(model["category"], "model");
    let models = choice_values(model);
    // The config's own models, each once, and the one in use among them.
    assert_eq!(models[0], "mock:test/model");
    assert!(models.contains(&"mock:cheap/model") && models.contains(&"mock:big/model"));
    assert!(models.contains(&model["currentValue"].as_str().unwrap()));
    assert_eq!(model["currentValue"], "mock:test/model");

    // Picking a listed model switches the session to it, and answers with all options.
    let options = &set_model.response["result"]["configOptions"];
    assert_eq!(option(options, "model")["currentValue"], "mock:cheap/model");
    assert_eq!(option(options, "mode")["currentValue"], "ask");
    assert_eq!(
        option(&set_mode.response["result"]["configOptions"], "mode")["currentValue"],
        "deny"
    );
    // Refusals are parameter errors and change nothing.
    assert_eq!(bad_model.response["error"]["code"], -32602);
    assert_eq!(bad_mode.response["error"]["code"], -32602);
    // The next turn really ran on the chosen model.
    assert_eq!(
        answer.text_of("agent_message_chunk"),
        "From the cheap model."
    );
    assert_eq!(server.requests()[0].body["model"], "cheap/model");

    // And the slash command told the editor the picker's new position.
    let update = after_command
        .updates
        .iter()
        .map(|m| &m["params"]["update"])
        .find(|u| u["sessionUpdate"] == "config_option_update")
        .expect("a config_option_update after /mode");
    assert_eq!(
        option(&update["configOptions"], "mode")["currentValue"],
        "auto"
    );
    assert_eq!(
        option(&update["configOptions"], "model")["currentValue"],
        "mock:cheap/model"
    );
}

/// Read messages until a `session/update` of `kind` arrives; returns its update.
fn next_update(client: &mut Client, kind: &str) -> Value {
    loop {
        let mut text = String::new();
        let read = client.stdout.read_line(&mut text).unwrap();
        assert!(read > 0, "the agent closed stdout waiting for {kind}");
        let message: Value = serde_json::from_str(&text).unwrap();
        client.log("A>", &message);
        if message["params"]["update"]["sessionUpdate"] == kind {
            return message["params"]["update"].clone();
        }
    }
}

fn group_names(model: &Value) -> Vec<String> {
    model["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|group| group["name"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn the_models_a_provider_lists_arrive_in_the_picker_under_their_own_heading() {
    let server = MockServer::start(vec![Reply::Status {
        status: 200,
        headers: vec![("content-type", "application/json".to_owned())],
        body: r#"{"data":[{"id":"vendor/alpha"},{"id":"vendor/beta","name":"Beta, the second"}]}"#
            .to_owned(),
    }])
    .await;
    let mut workspace = Workspace::new("model-lists", Some(&server));
    workspace.model_lists = "mock";
    let (first, last, set) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let created = client.request(
                "session/new",
                json!({"cwd": project.to_str().unwrap(), "mcpServers": []}),
            );
            let session = created.response["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            let first = option(&created.response["result"]["configOptions"], "model").clone();
            // The list is fetched behind the session, and an update always says when
            // it is in, even if it won the race with the session's own response.
            let update = next_update(&mut client, "config_option_update");
            let last = option(&update["configOptions"], "model").clone();
            let set = client.request(
                "session/set_config_option",
                json!({"sessionId": session, "configId": "model", "value": "mock:vendor/beta"}),
            );
            client.finish();
            (first, last, set)
        }
    })
    .await
    .unwrap();

    // The session never waited for the network: its own list had the configured models.
    assert!(choice_values_flat(&first).contains(&"mock:test/model".to_owned()));
    assert_eq!(group_names(&last), ["Configured", "mock"]);
    let groups = last["options"].as_array().unwrap();
    assert_eq!(groups[0]["group"], "configured");
    assert!(groups[0]["options"][0]["value"] == "mock:test/model");
    assert_eq!(
        groups[1]["options"],
        json!([
            {"value": "mock:vendor/alpha", "name": "mock:vendor/alpha"},
            {"value": "mock:vendor/beta", "name": "Beta, the second"}
        ])
    );
    // And one of the fetched models can be picked.
    let chosen = option(&set.response["result"]["configOptions"], "model");
    assert_eq!(chosen["currentValue"], "mock:vendor/beta");
}

/// Every value in an option, whether its choices are flat or grouped.
fn choice_values_flat(option: &Value) -> Vec<String> {
    let mut values = Vec::new();
    for entry in option["options"].as_array().unwrap() {
        match entry["options"].as_array() {
            Some(members) => values.extend(
                members
                    .iter()
                    .map(|m| m["value"].as_str().unwrap().to_owned()),
            ),
            None => values.push(entry["value"].as_str().unwrap().to_owned()),
        }
    }
    values
}

#[tokio::test]
async fn saved_sessions_are_listed_with_their_directory_and_a_title_across_processes() {
    let server = MockServer::start(vec![sse_text("Noted.", "stop")]).await;
    let workspace = Workspace::new("list", Some(&server));
    let (session, empty_one) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let used = client.new_session(&project);
            client.prompt(&used, "Alpha question about the build");
            // A thread opened and never used has nothing to come back to.
            let unused = client.new_session(&project);
            client.finish();
            (used, unused)
        }
    })
    .await
    .unwrap();

    // A new process lists before it has any session of its own.
    let (all, here, elsewhere, relative) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let elsewhere = workspace.root.join("elsewhere");
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let all = client.request("session/list", json!({}));
            let here = client.request("session/list", json!({"cwd": project.to_str().unwrap()}));
            let elsewhere =
                client.request("session/list", json!({"cwd": elsewhere.to_str().unwrap()}));
            let relative = client.request("session/list", json!({"cwd": "nope"}));
            client.finish();
            (all, here, elsewhere, relative)
        }
    })
    .await
    .unwrap();

    let sessions = all.response["result"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    let listed = &sessions[0];
    assert_eq!(listed["sessionId"], session);
    assert_ne!(listed["sessionId"], empty_one);
    assert!(listed["title"].as_str().unwrap().contains("Alpha question"));
    assert_eq!(
        listed["cwd"].as_str().unwrap().to_lowercase(),
        workspace.project().display().to_string().to_lowercase()
    );
    let stamp = listed["updatedAt"].as_str().unwrap();
    assert!(stamp.ends_with('Z') && stamp.len() == 20, "{stamp}");
    assert_eq!(
        here.response["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(elsewhere.response["result"]["sessions"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(relative.response["error"]["code"], -32602);
}

/// 1.0.17: a session made at a terminal records its directory, so a list filtered
/// by directory shows it under that directory only, whichever directory the
/// listing process started in. A session whose directory was never recorded (saved
/// by an earlier build) is left out of filtered lists and marked in unfiltered ones.
/// Multi-threaded, so the blocking runs below leave the mock server a thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_sessions_are_listed_under_their_own_directory_only() {
    let server = MockServer::start(vec![
        sse_text("Noted.", "stop"),
        sse_text("Noted again.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("list-terminal", Some(&server));
    let elsewhere = workspace.root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let run_json = |goal: &str| -> String {
        let output = workspace.run(&["run", "--json", goal], "");
        assert!(output.status.success(), "{output:?}");
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        document["session_id"].as_str().unwrap().to_owned()
    };
    let recorded = run_json("Terminal question about the build");
    let older = run_json("Question from an older build");
    // Make `older` look saved before 1.0.17: no directory recorded for it.
    let dirs_file = workspace
        .root
        .join("home")
        .join(".agent86")
        .join("acp-sessions.json");
    let mut known: serde_json::Map<String, Value> =
        serde_json::from_str(&std::fs::read_to_string(&dirs_file).unwrap()).unwrap();
    assert!(known.contains_key(&recorded), "{known:?}");
    assert!(known.remove(&older).is_some(), "{known:?}");
    std::fs::write(&dirs_file, Value::Object(known).to_string()).unwrap();

    let list = |start_in: PathBuf, cwd: Option<PathBuf>| {
        let mut client = workspace.connect_in(&start_in);
        client.initialize();
        let params = match &cwd {
            Some(cwd) => json!({"cwd": cwd.to_str().unwrap()}),
            None => json!({}),
        };
        let reply = client.request("session/list", params);
        client.finish();
        reply.response["result"]["sessions"]
            .as_array()
            .unwrap()
            .clone()
    };
    let ids = |sessions: &[Value]| -> Vec<String> {
        sessions
            .iter()
            .map(|s| s["sessionId"].as_str().unwrap().to_owned())
            .collect()
    };
    let project = workspace.project();
    // Listed from another directory, filtered by the project: the recorded one only.
    let here = list(elsewhere.clone(), Some(project.clone()));
    assert_eq!(ids(&here), [recorded.as_str()]);
    assert!(here[0].get("_meta").is_none());
    // Listed from the project, filtered by another directory: nothing, although
    // the listing process started where both sessions ran.
    assert!(list(project.clone(), Some(elsewhere.clone())).is_empty());
    // Listed from the project, filtered by it: still not the unknown one.
    assert_eq!(
        ids(&list(project.clone(), Some(project.clone()))),
        [recorded.as_str()]
    );
    // Unfiltered: both, the unknown one with the stand-in directory marked.
    let all = list(elsewhere.clone(), None);
    assert_eq!(ids(&all), [older.as_str(), recorded.as_str()]);
    assert_eq!(
        all[0]["_meta"],
        json!({"agent86": {"cwdKnown": false}, "com.maetek.agent86/cwdKnown": false})
    );
    assert!(all[0]["cwd"].is_string());
    assert!(all[1].get("_meta").is_none());
    assert_eq!(
        all[1]["cwd"].as_str().unwrap().to_lowercase(),
        project.display().to_string().to_lowercase()
    );
}

/// 1.0.17: `/rename` over ACP is answered locally, announced with a
/// `session_info_update`, kept out of the conversation, and seen by `session/list`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_is_local_announced_and_listed() {
    let server = MockServer::start(vec![sse_text("Noted.", "stop")]).await;
    let workspace = Workspace::new("rename", Some(&server));
    let project = workspace.project();
    let mut client = workspace.connect();
    client.initialize();
    let session = client.new_session(&project);
    client.prompt(&session, "Alpha question about the build");
    let requests_before = server.requests().len();

    let shown = client.prompt(&session, "/rename");
    assert_eq!(
        shown.kinds(),
        ["agent_message_chunk", "config_option_update"]
    );
    let text = shown.text_of("agent_message_chunk");
    assert!(
        text.contains("session name: Alpha question about the build"),
        "{text}"
    );
    assert!(text.contains("usage: /rename <title>"), "{text}");

    let refused = client.prompt(&session, "/rename \u{202e}  ");
    assert_eq!(
        refused.kinds(),
        ["agent_message_chunk", "config_option_update"]
    );
    assert!(refused
        .text_of("agent_message_chunk")
        .contains("cannot be empty"));

    let renamed = client.prompt(&session, "/rename   Release prep\nsecond line");
    assert_eq!(renamed.response["result"]["stopReason"], "end_turn");
    assert_eq!(
        renamed.kinds(),
        [
            "agent_message_chunk",
            "session_info_update",
            "config_option_update"
        ]
    );
    assert_eq!(
        renamed.text_of("agent_message_chunk"),
        "session renamed: Release prep"
    );
    let info = renamed
        .updates
        .iter()
        .find(|u| u["params"]["update"]["sessionUpdate"] == "session_info_update")
        .unwrap();
    assert_eq!(info["params"]["update"]["title"], "Release prep");
    assert_eq!(info["params"]["sessionId"], session.as_str());
    let listed = client.request("session/list", json!({"cwd": project.to_str().unwrap()}));
    client.finish();

    // No model call, and nothing of it in the conversation.
    assert_eq!(server.requests().len(), requests_before);
    let sessions = listed.response["result"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["title"], "Release prep");
    let mut client = workspace.connect();
    client.initialize();
    let replay = client.load_session(&session, &project);
    client.finish();
    let users: Vec<String> = replay
        .updates
        .iter()
        .filter(|u| u["params"]["update"]["sessionUpdate"] == "user_message_chunk")
        .map(|u| {
            u["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(users, ["Alpha question about the build"]);
    assert!(!replay
        .updates
        .iter()
        .any(|u| u.to_string().contains("rename")));
}

#[tokio::test]
async fn resume_lists_saved_sessions_and_continues_one_in_this_thread() {
    let server = MockServer::start(vec![
        sse_text("First answer.", "stop"),
        sse_text("Second answer.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("resume", Some(&server));
    let old = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            client.prompt(&session, "Alpha question about caching");
            client.finish();
            session
        }
    })
    .await
    .unwrap();
    let short: String = old.chars().take(8).collect();

    let (listing, bad, resumed, answer) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        let short = short.clone();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let listing = client.prompt(&session, "/resume");
            let bad = client.prompt(&session, "/resume zzzzzzzz");
            let resumed = client.prompt(&session, &format!("/resume {short}"));
            let answer = client.prompt(&session, "And a follow up?");
            client.finish();
            (listing, bad, resumed, answer)
        }
    })
    .await
    .unwrap();

    let shown = listing.text_of("agent_message_chunk");
    assert!(
        shown.contains(&short) && shown.contains("Alpha question"),
        "{shown}"
    );
    assert!(shown.contains("usage: /resume <id>"));
    assert!(bad
        .text_of("agent_message_chunk")
        .contains("no session 'zzzzzzzz'"));
    let note = resumed.text_of("agent_message_chunk");
    assert!(
        note.starts_with(&format!("resumed session {old}")),
        "{note}"
    );
    assert!(note.contains("Alpha question"), "{note}");
    // Nothing reached the model for those three commands; the follow-up carried the
    // resumed conversation with it.
    assert_eq!(answer.text_of("agent_message_chunk"), "Second answer.");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let sent = requests[1].body["messages"].to_string();
    assert!(sent.contains("Alpha question about caching"), "{sent}");
    assert!(sent.contains("First answer."), "{sent}");
    assert!(sent.contains("And a follow up?"), "{sent}");
}

/// A turn in which the model reasons, calls `list_dir`, and answers, at the
/// `/thinking` and `/toolview` levels given.
async fn display_turn(name: &str, thinking: &str, toolview: &str, path: &'static str) -> Exchange {
    let server = MockServer::start(vec![
        Reply::Sse(format!(
            "{}{}",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"weighing the options carefully\"},\"finish_reason\":null}]}\n\n",
            match sse_tool_calls(&[("c1", "read_file", path)]) {
                Reply::Sse(body) => body,
                _ => unreachable!(),
            }
        )),
        sse_text("All done.", "stop"),
    ])
    .await;
    let workspace = Workspace::new(name, Some(&server));
    std::fs::write(workspace.project().join("here.txt"), "hello\n").unwrap();
    let exchange = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        let (thinking, toolview) = (thinking.to_owned(), toolview.to_owned());
        move || {
            client.initialize();
            let session = client.new_session(&project);
            if !thinking.is_empty() {
                client.prompt(&session, &format!("/thinking {thinking}"));
            }
            if !toolview.is_empty() {
                client.prompt(&session, &format!("/toolview {toolview}"));
            }
            let exchange = client.prompt(&session, "Look at it");
            client.finish();
            exchange
        }
    })
    .await
    .unwrap();
    exchange
}

#[tokio::test]
async fn thinking_and_toolview_change_what_the_editor_is_shown() {
    let read = r#"{"path":"here.txt"}"#;

    // The default is everything.
    let full = display_turn("view-full", "", "", read).await;
    assert_eq!(
        full.kinds(),
        [
            "agent_thought_chunk",
            "tool_call",
            "tool_call_update",
            "agent_message_chunk"
        ]
    );
    assert_eq!(
        full.updates[1]["params"]["update"]["rawInput"],
        json!({"path": "here.txt"})
    );

    // Summary: one reasoning line (before the call it led to), the call without its
    // arguments, and a one-line result.
    let summary = display_turn("view-summary", "summary", "summary", read).await;
    assert_eq!(
        summary.kinds(),
        [
            "agent_thought_chunk",
            "tool_call",
            "tool_call_update",
            "agent_message_chunk"
        ]
    );
    let line = summary.updates[0]["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(
        line.starts_with("∴ thought for ") && line.ends_with("30 chars"),
        "{line}"
    );
    assert!(summary.updates[1]["params"]["update"]["rawInput"].is_null());
    assert_eq!(
        summary.updates[2]["params"]["update"]["status"],
        "completed"
    );

    // Hidden: only the answer.
    let hidden = display_turn("view-hidden", "hidden", "hidden", read).await;
    assert_eq!(hidden.kinds(), ["agent_message_chunk"]);
    assert_eq!(hidden.text_of("agent_message_chunk"), "All done.");

    // But a call that failed is shown even then.
    let failed = display_turn(
        "view-failed",
        "hidden",
        "hidden",
        r#"{"path":"missing.txt"}"#,
    )
    .await;
    assert_eq!(
        failed.kinds(),
        ["tool_call", "tool_call_update", "agent_message_chunk"]
    );
    assert_eq!(failed.updates[1]["params"]["update"]["status"], "failed");
}

#[tokio::test]
async fn the_level_commands_report_and_refuse_like_the_terminals() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("levels", Some(&server));
    let (a, b, c, d) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let a = client.prompt(&session, "/thinking");
            let b = client.prompt(&session, "/thinking summary");
            let c = client.prompt(&session, "/toolview loud");
            let d = client.prompt(&session, "/thinking");
            client.finish();
            (a, b, c, d)
        }
    })
    .await
    .unwrap();
    assert_eq!(a.text_of("agent_message_chunk"), "thinking: full");
    assert!(b
        .text_of("agent_message_chunk")
        .starts_with("thinking: summary"));
    assert!(c
        .text_of("agent_message_chunk")
        .contains("unknown level 'loud'"));
    assert_eq!(d.text_of("agent_message_chunk"), "thinking: summary");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn the_secret_command_never_takes_or_repeats_a_value() {
    let server = MockServer::start(vec![]).await;
    let workspace = Workspace::new("secret-command", Some(&server));
    let (list, typed, forget_bad, forget_none) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let list = client.prompt(&session, "/secret");
            let typed = client.prompt(&session, "/secret API_KEY sk-live-0123456789abcdef");
            let forget_bad = client.prompt(&session, "/secret forget sk-live-0123456789!");
            let forget_none = client.prompt(&session, "/secret forget NOT_HELD");
            client.finish();
            (list, typed, forget_bad, forget_none)
        }
    })
    .await
    .unwrap();
    let shown = list.text_of("agent_message_chunk");
    assert!(shown.starts_with("no secrets for this project"), "{shown}");
    assert!(shown.contains("/secret NAME"), "{shown}");
    let shown = typed.text_of("agent_message_chunk");
    assert!(shown.starts_with("nothing was stored."), "{shown}");
    assert!(
        !shown.contains("sk-live") && !shown.contains("API_KEY"),
        "{shown}"
    );
    assert!(forget_bad
        .text_of("agent_message_chunk")
        .contains("not a valid secret name"));
    assert!(!forget_bad
        .text_of("agent_message_chunk")
        .contains("sk-live"));
    assert_eq!(
        forget_none.text_of("agent_message_chunk"),
        "no secret named NOT_HELD"
    );
    // None of it reached the model.
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_delegation_is_one_card_with_its_sub_agents_log_and_ids_stay_unique() {
    // Beyond Python: the `delegate` call is the sub-agent's card, named for the
    // specialty and its task, `in_progress` with a line per call while it runs,
    // and ended by its result. A provider id seen before is reported anew.
    let server = MockServer::start(vec![
        sse_tool_calls(&[(
            "call_1",
            "delegate",
            r#"{"agent": "planner", "task": "Plan the change\nin detail"}"#,
        )]),
        sse_tool_calls(&[("call_1", "list_dir", r#"{"path":"."}"#)]),
        sse_text("1. Do it.", "stop"),
        sse_text("Planned.", "stop"),
        sse_tool_calls(&[("call_1", "list_dir", r#"{"path":"."}"#)]),
        sse_text("Listed.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("delegation-card", Some(&server));
    let (first, second) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let first = client.prompt(&session, "Plan it");
            let second = client.prompt(&session, "List it");
            client.finish();
            (first, second)
        }
    })
    .await
    .unwrap();
    let updates: Vec<&Value> = first
        .updates
        .iter()
        .map(|message| &message["params"]["update"])
        .collect();
    assert_eq!(updates[0]["sessionUpdate"], "tool_call");
    assert_eq!(updates[0]["toolCallId"], "call_1");
    assert_eq!(updates[0]["title"], "planner: Plan the change");
    let progress: Vec<&&Value> = updates
        .iter()
        .filter(|update| update["status"] == "in_progress")
        .collect();
    assert!(!progress.is_empty());
    assert!(progress
        .iter()
        .all(|update| update["toolCallId"] == "call_1"));
    let log = progress.last().unwrap()["content"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(log.starts_with("planner started\nlist_dir("), "{log}");
    let done = updates
        .iter()
        .find(|update| update["status"] == "completed")
        .unwrap();
    assert_eq!(done["toolCallId"], "call_1");
    assert_eq!(first.text_of("agent_message_chunk"), "Planned.");
    // The sub-agent's own call never became a card of its own.
    assert_eq!(
        updates
            .iter()
            .filter(|update| update["sessionUpdate"] == "tool_call")
            .count(),
        1
    );
    // The next turn's `call_1` is another call, reported under another id.
    let call = &second.updates[0]["params"]["update"];
    assert_eq!(call["sessionUpdate"], "tool_call");
    assert_eq!(call["toolCallId"], "call_1#1");
    let done = &second.updates[1]["params"]["update"];
    assert_eq!(done["toolCallId"], "call_1#1");
}

/// Beyond Python (checkpointing tier 2): `/continue` is offered, and after a turn
/// the provider failed it goes on from the last step through the prompt path, with
/// no new user message. A refusal (nothing to continue, a message with it) is
/// answered without the model.
#[tokio::test]
async fn continue_goes_on_with_a_failed_turn_through_the_prompt_path() {
    let server = MockServer::start(vec![
        sse_tool_calls(&[("a", "list_dir", "{}")]),
        Reply::Status {
            status: 400,
            headers: Vec::new(),
            body: "{\"error\": \"bad request\"}".to_owned(),
        },
        sse_text("Looked around.", "stop"),
    ])
    .await;
    let workspace = Workspace::new("continue-command", Some(&server));
    let (commands, before, failed, with_message, continued, after) = tokio::task::spawn_blocking({
        let project = workspace.project();
        let mut client = workspace.connect();
        move || {
            client.initialize();
            let session = client.new_session(&project);
            let before = client.prompt(&session, "/continue");
            let commands = client.commands.clone();
            let failed = client.prompt(&session, "Look around");
            let with_message = client.prompt(&session, "/continue more");
            let continued = client.prompt(&session, "/continue");
            let after = client.prompt(&session, "/continue");
            client.finish();
            (commands, before, failed, with_message, continued, after)
        }
    })
    .await
    .unwrap();

    let offered = commands
        .iter()
        .find(|command| command["name"] == "continue")
        .expect("/continue is offered");
    assert_eq!(
        offered["description"],
        "Continue the last turn from where it stopped"
    );
    let nothing = "there is no unfinished turn to continue: the session's last turn finished";
    assert_eq!(before.text_of("agent_message_chunk"), nothing);
    assert!(
        failed.response.get("error").is_some(),
        "{:?}",
        failed.response
    );
    assert_eq!(
        with_message.text_of("agent_message_chunk"),
        "/continue takes no message; send one on its own to start a new turn"
    );
    assert_eq!(continued.response["result"]["stopReason"], "end_turn");
    let text = continued.text_of("agent_message_chunk");
    assert!(text.contains("Looked around."), "{text}");
    assert_eq!(after.text_of("agent_message_chunk"), nothing);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let messages = requests[2].body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
    let goal = messages[1]["content"].as_str().unwrap();
    assert!(goal.contains(agent86::agent::CONTINUED_NOTE), "{goal}");
    assert_eq!(
        agent86::prompt::without_turn_note(agent86::prompt::without_turn_note(goal)),
        "Look around"
    );
}
