use agent86::agent::{HarnessError, TurnEvent};
use agent86::approval::terminal_prompt_if_interactive;
use agent86::config::{home_dir, load_config, Config, ConfigPaths, Overrides, RunOutputMode};
use agent86::keys;
use agent86::limits::{LimitKind, LimitOverrides};
use agent86::mcp::McpManager;
use agent86::memory::{Entry, EntryKind, ListQuery};
use agent86::observability::{
    otlp_document, parse_since, python_repr_value, read_trace, trace_generations, TraceFilter,
    SPAN_KINDS,
};
use agent86::pricing::PriceTable;
use agent86::pyjson::{python_float_repr, python_json_dumps, python_json_dumps_indented};
use agent86::repl::{cli_models_tables, config_json, Text};
use agent86::secrets::{OsKeyring, SecretStore, SERVICE_NAME};
use agent86::session::{expand_home, AgentState, SessionStore, StoreCounts};
use agent86::setup::{assemble, open_memory, SetupError, MODEL_HELP};
use agent86::skills::{default_skill_paths, discover_skills};
use agent86::tools::memory::format_2f;
use agent86::trust;
use agent86::turn::{final_answer, format_turn_summary, RunOutput};
use agent86::types::ApprovalMode;
use agent86::ui::run_interactive;
use clap::{Parser, Subcommand};
use std::io::{IsTerminal, Write};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "agent86",
    bin_name = "agent86",
    version,
    about = "An agentic harness on the command line - connect to remote or local models \
             and let them use tools and skills.",
    disable_help_subcommand = true
)]
struct Cli {
    /// Override model (provider:model).
    #[arg(short, long)]
    model: Option<String>,

    /// Override sandbox mode.
    #[arg(long)]
    sandbox: Option<String>,

    /// HITL mode: auto|ask|deny.
    #[arg(long)]
    approval: Option<String>,

    /// Resume a prior session by id (REPL).
    #[arg(short, long)]
    resume: Option<String>,

    /// Force the plain REPL (no status line / spinner / hotkeys).
    #[arg(long)]
    plain: bool,

    /// Honor every setting in ./.agent86/config.toml for this run, without asking,
    /// and run the project's own specialist sub-agents (./.agent86/agents) without
    /// asking either (for CI; also AGENT86_TRUST_PROJECT=1).
    #[arg(long)]
    trust_project: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run a single goal non-interactively (scriptable).
    Run {
        /// The goal for the agent to accomplish.
        #[arg(required_unless_present = "continue_turn")]
        goal: Option<String>,

        /// Continue the session's unfinished last turn (one that failed, was
        /// cancelled, or was cut off) from its last step, with no new goal. Its
        /// step budget and cost carry over; --max-steps allows more.
        #[arg(long = "continue", requires = "session", conflicts_with_all = ["goal", "skill"])]
        continue_turn: bool,

        /// Emit structured JSON output.
        #[arg(long = "json")]
        json: bool,

        /// final: the answer on stdout, tool calls and notices on stderr; full:
        /// everything on stdout, as it streams; quiet: the answer only. In place of
        /// AGENT86_RUN_OUTPUT and [run] output.
        #[arg(long, value_name = "MODE", value_parser = ["final", "full", "quiet"])]
        output: Option<String>,

        /// Auto-approve side-effecting tools (non-interactive).
        #[arg(short, long)]
        yes: bool,

        /// Resume/continue a session by id.
        #[arg(short, long)]
        session: Option<String>,

        /// Step budget for the turn, in place of [limits] max_steps.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        max_steps: Option<u32>,

        /// Output cap for every model call, in place of the provider's max_tokens
        /// and [limits] max_output_tokens.
        #[arg(long, value_name = "TOKENS", value_parser = clap::value_parser!(u32).range(1..))]
        max_output_tokens: Option<u32>,

        /// Step budget for each sub-agent, in place of [agents] max_steps.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        max_agent_steps: Option<u32>,

        /// Run the goal with this skill chosen: its instructions go to the model
        /// ahead of the goal, and its allowed-tools apply from the first step.
        #[arg(long, value_name = "NAME")]
        skill: Option<String>,

        /// Run the goal with this specialist sub-agent as the main agent: its
        /// instructions, tools, approval mode, and model apply to the run.
        #[arg(long, value_name = "NAME", conflicts_with = "skill")]
        agent: Option<String>,
    },

    /// Inspect configuration. With no subcommand: show providers, key source, and
    /// OS keyring status.
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },

    /// List configured models and providers.
    Models,

    /// Manage skills.
    #[command(subcommand)]
    Skills(SkillsCommand),

    /// Inspect the flight-data recorder.
    #[command(subcommand)]
    Trace(TraceCommand),

    /// Store or delete provider API keys in the OS keyring.
    #[command(subcommand)]
    Keys(KeysCommand),

    /// Interactive setup: choose a provider and store its API key in the OS
    /// keyring. This is what an editor runs for ACP terminal authentication.
    Auth,

    /// Manage MCP servers.
    #[command(subcommand)]
    Mcp(McpCommand),

    /// Inspect long-term memory.
    #[command(subcommand)]
    Memory(MemoryCommand),

    /// Speak the Agent Client Protocol on stdin and stdout, so an editor such as
    /// Zed can drive agent86 (see docs/ACP.md).
    Acp,

    /// Scheduled jobs: list, inspect, and run them (see docs/scheduling.md).
    #[command(subcommand)]
    Schedule(ScheduleCommand),
}

#[derive(Subcommand)]
enum ScheduleCommand {
    /// List scheduled jobs, with each one's next fire and last run.
    List,

    /// Show a job's whole definition and its last run, as JSON.
    Show {
        /// The job's id (see list).
        id: String,
    },

    /// Remove a job. A run already under way finishes; its session is kept.
    Cancel {
        /// The job's id (see list).
        id: String,
    },

    /// Run a job now, once, in a fresh session, as its schedule would; the
    /// schedule itself is unchanged.
    Run {
        /// The job's id (see list).
        id: String,
    },

    /// Continue a job's last run that was interrupted, stopped by a limit,
    /// failed, parked, or expired, from its last saved step, in the same
    /// session; at a terminal, a parked run's question is asked first.
    Continue {
        /// The job's id (see list).
        id: String,
    },

    /// Run every job that is due, once, and exit (what the OS timer calls).
    Tick,

    /// Stay in the foreground and run jobs as they come due, until Ctrl+C.
    Daemon,

    /// Install a per-user OS entry (a systemd user timer, a LaunchAgent, or a
    /// Task Scheduler task) that runs `schedule tick` every `[schedule] tick_s`;
    /// run again to replace it.
    InstallService,

    /// Remove the entry install-service made.
    UninstallService,

    /// Whether the OS entry is installed and loaded, and its binary still there.
    Status,
}

#[derive(Subcommand)]
enum MemoryCommand {
    /// Show counts of stored sessions, episodes, and facts.
    Stats,

    /// List recent sessions (most recent first).
    Sessions {
        /// Max sessions to show.
        #[arg(short = 'n', long, default_value_t = 20, allow_negative_numbers = true)]
        limit: i64,
    },

    /// Search episodic and semantic memory.
    Search {
        /// What to search episodic + semantic memory for.
        query: String,

        /// Results per store.
        #[arg(short = 'k', long = "k", default_value_t = 5)]
        k: usize,
    },

    /// Trim the flight-recorder log (episodes + sessions) by age and/or count.
    ///
    /// Curated semantic facts are left untouched unless --memories is given. With
    /// no limits, prints current counts and exits (nothing is deleted).
    Prune {
        /// Delete log rows older than this many days.
        #[arg(long, allow_negative_numbers = true)]
        older_than: Option<f64>,

        /// Keep only the most recent N rows per table.
        #[arg(long, allow_negative_numbers = true)]
        keep_last: Option<i64>,

        /// Also prune curated semantic facts (off by default).
        #[arg(long)]
        memories: bool,

        /// Show what would be deleted without deleting.
        #[arg(long)]
        dry_run: bool,

        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,
    },

    /// List stored facts (or episodes), newest first, with their ids.
    List {
        /// List episodes (finished turns) instead of facts.
        #[arg(long)]
        episodes: bool,

        /// Only pinned entries.
        #[arg(long)]
        pinned: bool,

        /// Max entries to show (negative for all).
        #[arg(short = 'n', long, default_value_t = 20, allow_negative_numbers = true)]
        limit: i64,
    },

    /// Pin a fact (or episode), so prune and retention never remove it.
    Pin {
        /// Id of the fact or episode (see list).
        #[arg(allow_negative_numbers = true)]
        id: i64,

        /// The id is an episode's, not a fact's.
        #[arg(long, visible_alias = "episodes")]
        episode: bool,
    },

    /// Unpin a fact (or episode).
    Unpin {
        /// Id of the fact or episode (see list).
        #[arg(allow_negative_numbers = true)]
        id: i64,

        /// The id is an episode's, not a fact's.
        #[arg(long, visible_alias = "episodes")]
        episode: bool,
    },

    /// Delete a single semantic fact (or episode) by id.
    Forget {
        /// Id of the semantic memory to delete (see search or list).
        #[arg(allow_negative_numbers = true)]
        mem_id: i64,

        /// Delete an episode instead of a fact.
        #[arg(long, visible_alias = "episodes")]
        episode: bool,
    },
}

#[derive(Subcommand)]
enum McpCommand {
    /// List configured MCP servers.
    List,

    /// Start configured MCP servers and list the tools they expose.
    Tools,
}

#[derive(Subcommand)]
enum TraceCommand {
    /// Show the trace file location.
    Path,

    /// Show recent events from the flight recorder.
    Show {
        /// Filter to one session.
        #[arg(short, long)]
        session: Option<String>,

        /// Max events to show.
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,

        /// Only this event kind (repeatable), e.g. -k tool_call.
        #[arg(short, long)]
        kind: Vec<String>,

        /// Only events newer than this duration, e.g. 30m, 2h, 7d.
        #[arg(long)]
        since: Option<String>,
    },

    /// Export the trace: raw events, or spans reconstructed into the OTLP JSON shape.
    Export {
        /// Export one session (default: every session in the trace).
        #[arg(short, long)]
        session: Option<String>,

        /// jsonl (filtered events) | json (one array) | otlp-json.
        #[arg(short = 'f', long = "format", default_value = "jsonl")]
        format: String,

        /// Write here instead of stdout.
        #[arg(short, long)]
        out: Option<String>,

        /// Max events to consider.
        #[arg(short = 'n', long, default_value_t = 100_000)]
        limit: usize,

        /// Only events newer than this duration, e.g. 2h.
        #[arg(long)]
        since: Option<String>,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Show where configuration is read from.
    Path,

    /// Print the fully-resolved configuration.
    Show,
}

#[derive(Subcommand)]
enum SkillsCommand {
    /// List discovered skills.
    List,

    /// Show a skill's full instructions.
    Show {
        /// Skill name.
        name: String,
    },
}

#[derive(Subcommand)]
enum KeysCommand {
    /// Store a provider's API key, prompting for it with input hidden.
    Set {
        /// The provider section name, e.g. openrouter.
        provider: String,

        /// Read the key from stdin instead of prompting.
        #[arg(long)]
        stdin: bool,
    },

    /// Delete a provider's stored API key.
    Delete {
        /// The provider section name, e.g. openrouter.
        provider: String,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let stderr = Stderr::new();

    // Beyond Python: an untrusted project file's riskier settings are left out
    // until the user trusts it. The question comes only from the commands that act
    // on them (the agent, and starting MCP servers), and only at a terminal.
    let mut paths = ConfigPaths::discover();
    let acts = matches!(
        cli.command,
        None | Some(Command::Run { .. }) | Some(Command::Mcp(McpCommand::Tools))
    );
    let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let ask: &dyn Fn(&trust::Review) -> bool = &trust::ask_at_terminal;
    trust::decide(
        &mut paths,
        cli.trust_project || trust::forced_by_env(),
        (acts && terminal).then_some(ask),
    );

    // Recorded before `cli.model` moves: an explicit `--model` wins over a
    // specialty's `model` under `run --agent`.
    let model_flag = cli.model.is_some();
    let trust_specialties = cli.trust_project || trust::forced_by_env();
    let config = match load_config(
        &paths,
        &Overrides::from_env(cli.model, cli.sandbox, cli.approval),
    ) {
        Ok(config) => config,
        Err(error) => {
            stderr.error(&error.to_string());
            stderr.dim(
                "Fix the TOML, or move that file aside to fall back to the defaults. \
                 `agent86 config path` lists every layer that is read.",
            );
            return ExitCode::from(1);
        }
    };
    if let Some(note) = trust::untrusted_note(&config.untrusted) {
        stderr.warn(&note);
    }

    match cli.command {
        Some(Command::Run {
            goal,
            continue_turn,
            json,
            output,
            yes,
            session,
            max_steps,
            max_output_tokens,
            max_agent_steps,
            skill,
            agent,
        }) => {
            let mut config = config;
            if yes {
                config.guardrails.approval = ApprovalMode::Auto;
                // Beyond Python: say once what --yes means, unless Docker contains it.
                if config.sandbox.mode != agent86::config::SandboxMode::Docker {
                    stderr.warn(YES_WARNING);
                }
            }
            if let Some(mode) = output.as_deref().and_then(RunOutputMode::parse) {
                config.run.output = mode;
            }
            let limits = LimitOverrides {
                steps: max_steps,
                agent_steps: max_agent_steps,
                output: max_output_tokens,
            };
            // Beyond Python: `--agent` is resolved before the harness is built, since
            // its model may be the one that has to be built.
            let specialty = match agent.as_deref() {
                None => None,
                Some(name) => {
                    let workspace = std::env::current_dir().unwrap_or_default();
                    let home = agent86::config::home_dir();
                    let found = agent86::agents_def::discover(&workspace, home.as_deref());
                    match found.get(name) {
                        Some(specialty) if config.agents.enabled => Some(specialty.clone()),
                        Some(_) => {
                            stderr
                                .error("specialist sub-agents are off ([agents] enabled = false)");
                            return ExitCode::from(1);
                        }
                        None => {
                            stderr.error(&format!(
                                "no specialist sub-agent named '{}'",
                                agent86::escape::show_controls(name)
                            ));
                            stderr.dim(&format!("known: {}", found.names().join(", ")));
                            return ExitCode::from(1);
                        }
                    }
                }
            };
            if let Some(specialty) = &specialty {
                // `--model`, then the specialty's `model`, then the config.
                if let (false, Some(model)) = (model_flag, &specialty.model) {
                    config.model.default = model.clone();
                }
            }
            let goal = Goal {
                text: goal.as_deref().unwrap_or_default(),
                continue_turn,
                skill: skill.as_deref(),
                agent: specialty,
                pin_model: model_flag,
                trust_specialties,
            };
            run(&config, goal, json, session.as_deref(), limits, &stderr)
        }
        Some(Command::Config { command }) => config_command(&config, command, &stderr),
        Some(Command::Models) => {
            print_text(&cli_models_tables(&config, &OsKeyring), &stderr);
            ExitCode::SUCCESS
        }
        Some(Command::Skills(command)) => skills_command(&config, command, &stderr),
        Some(Command::Keys(command)) => keys_command(&config, command, &stderr),
        Some(Command::Auth) => auth_command(&config, &stderr),
        Some(Command::Trace(command)) => trace_command(&config, command, &stderr),
        Some(Command::Mcp(command)) => mcp_command(&config, command, &stderr),
        Some(Command::Memory(command)) => memory_command(&config, command, &stderr),
        Some(Command::Schedule(command)) => schedule_command(command, &stderr),
        Some(Command::Acp) => {
            // Stdout belongs to the protocol: nothing else may print to it here.
            let backend = match agent86::acp::harness::HarnessBackend::with_secret_store(
                config,
                agent86::acp::harness::default_secret_store(),
            ) {
                Ok(backend) => backend,
                Err(error) => {
                    stderr.error(&format!("could not start the async runtime: {error}"));
                    return ExitCode::from(1);
                }
            };
            // The protocol is read on a thread of its own, so the reader is owned.
            let stdin = std::io::BufReader::new(std::io::stdin());
            let stdout = std::io::stdout();
            match agent86::acp::serve(stdin, stdout.lock(), backend) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    stderr.error(&format!("acp: {error}"));
                    ExitCode::from(1)
                }
            }
        }
        None => {
            run_interactive(
                config,
                paths,
                cli.resume.as_deref(),
                cli.plain,
                Box::new(OsKeyring),
                trust_specialties,
            );
            ExitCode::SUCCESS
        }
    }
}

/// What `run` was asked to do: the goal, and the skill `--skill` chose (beyond
/// Python).
struct Goal<'a> {
    text: &'a str,
    /// `--continue`: no goal; the session's unfinished turn goes on (beyond Python).
    continue_turn: bool,
    skill: Option<&'a str>,
    /// `--agent`: the specialty that is the run's main agent.
    agent: Option<std::sync::Arc<agent86::agents_def::Specialty>>,
    /// `--model` was given, so routing is off under `--agent`.
    pin_model: bool,
    /// `--trust-project` or its variable: project specialties need no approval.
    trust_specialties: bool,
}

fn run(
    config: &Config,
    goal: Goal<'_>,
    as_json: bool,
    session: Option<&str>,
    limits: LimitOverrides,
    stderr: &Stderr,
) -> ExitCode {
    // At a terminal, `ask` prompts for each side-effecting call; piped or in CI
    // there is no prompt, so `ask` declines them unless --yes was given.
    let assembly = match assemble(config, terminal_prompt_if_interactive()) {
        Ok(assembly) => assembly,
        Err(SetupError::Model(message)) => {
            stderr.error(&message);
            stderr.dim(MODEL_HELP);
            return ExitCode::from(1);
        }
        Err(SetupError::Workspace(message)) => {
            stderr.error(&message);
            return ExitCode::from(1);
        }
    };
    let mut harness = assembly.harness;
    harness.subagents.approvals.forced = goal.trust_specialties;
    // Beyond Python: `--agent` makes a specialty the main agent. A refused project
    // file fails the run before a session is made, with nothing on stdout.
    if let Some(specialty) = &goal.agent {
        if let Err(error) = harness.approve_main_specialty(specialty, goal.text) {
            stderr.error(&agent86::escape::show_controls(&error));
            return ExitCode::from(1);
        }
        harness.become_specialty(specialty);
        // Whichever model applies (`--model` or the specialty's) bypasses routing.
        if goal.pin_model || specialty.model.is_some() {
            harness.router.pin();
        }
        // Its `max_steps` can lower the turn's budget but not raise it, and
        // `--max-steps` wins over it.
        if let (None, Some(steps)) = (limits.steps, specialty.max_steps) {
            harness
                .session_limits
                .set(LimitKind::Steps, Some(steps.min(config.limits.max_steps)));
        }
    }
    // An unknown skill fails before a session is made or a model is called.
    let skill = match goal.skill {
        Some(name) => match harness.context.skills.get(name) {
            Some(skill) => Some(skill.clone()),
            None => {
                stderr.error(&format!("no skill named '{name}'"));
                stderr.dim("agent86 skills lists them");
                return ExitCode::from(1);
            }
        },
        None => None,
    };
    let continue_turn = goal.continue_turn;
    let goal = goal.text;
    for kind in LimitKind::ALL {
        if let Some(value) = limits.get(kind) {
            harness.session_limits.set(kind, Some(value));
        }
    }
    let store = assembly.store;
    let session_ref = assembly.model_ref.to_string();

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            stderr.error(&format!("could not start the async runtime: {error}"));
            return ExitCode::from(1);
        }
    };

    if !as_json {
        if let Some(note) = &assembly.memory_note {
            stderr.dim(&format!("memory: {note}"));
        }
        if let Some(note) = &assembly.sandbox_note {
            stderr.warn(&format!("sandbox: {note}"));
        }
    }

    // Resume the named session, or start a new one (also when the id is unknown).
    let resumed = match (&store, session) {
        (Some(store), Some(id)) => match store.load(id) {
            Ok(found) => found,
            Err(error) => {
                stderr.error(&error.to_string());
                return ExitCode::from(1);
            }
        },
        _ => None,
    };
    let mut state = match resumed {
        Some(state) => state,
        // `--continue` needs the session it names.
        None if continue_turn => {
            stderr.error(&format!(
                "no session '{}' to continue",
                agent86::escape::show_controls(session.unwrap_or_default())
            ));
            stderr.dim("agent86 lists recent sessions with /sessions; run --session <id> <goal> starts a new turn");
            return ExitCode::from(1);
        }
        None => {
            let state = AgentState::new();
            persist(store.as_ref(), &state, as_json, stderr);
            state
        }
    };

    // Beyond Python (checkpointing tier 2): what `--continue` goes on from, checked
    // before any model is called.
    let continuation = match continue_turn {
        false => None,
        true => match harness.continuable(&state) {
            Ok(continuation) => {
                let budget = harness.max_steps();
                if continuation.steps() >= budget {
                    stderr.error(&format!(
                        "the turn has already taken {} steps, its whole budget of {budget}",
                        continuation.steps()
                    ));
                    stderr.dim("pass --max-steps with a larger number to allow more");
                    return ExitCode::from(1);
                }
                Some(continuation)
            }
            Err(refusal) => {
                stderr.error(&refusal.to_string());
                stderr.dim("run --session <id> <goal> starts a new turn instead");
                return ExitCode::from(1);
            }
        },
    };

    let mut printer = RunPrinter::new((!as_json).then_some(config.run.output), stderr);
    let on_event = |event: TurnEvent<'_>| printer.event(event);
    let result = match (&continuation, &skill) {
        (Some(continuation), _) => {
            runtime.block_on(harness.continue_turn(&mut state, continuation, on_event))
        }
        (None, skill) => match skill {
            // The trace records the run as the command a terminal would take.
            Some(skill) => runtime.block_on(harness.run_skill_turn(
                &mut state,
                skill,
                goal,
                &format!("/skill {} {goal}", skill.name),
                on_event,
            )),
            None => runtime.block_on(harness.run_turn_events(&mut state, goal, goal, on_event)),
        },
    };
    // Saved whether the turn finished or failed, so the session stays resumable.
    persist(store.as_ref(), &state, as_json, stderr);
    // And where it ran, for editors' and browsers' session lists (beyond Python).
    if let (Some(store), Some(dirs)) = (&store, agent86::session_dirs::SessionDirs::for_user()) {
        if store.path() != std::path::Path::new(":memory:") {
            let workspace = agent86::tools::plain_path(harness.context.policy.workspace());
            dirs.record_if_titled(store, &state.session_id, &workspace);
        }
    }

    let streamed = match result {
        Ok(streamed) => streamed,
        Err(error) => {
            printer.release(true);
            stderr.error_after_stream(&error.to_string());
            // Python adds the model hint for provider failures only.
            if matches!(error, HarnessError::Provider(_)) {
                stderr.dim(MODEL_HELP);
            }
            return ExitCode::from(1);
        }
    };
    let output = RunOutput {
        session_id: state.session_id.clone(),
        // Honor the egress guardrail (e.g. redact mode) on the machine-readable output.
        output: harness.guardrails.inspect_egress(&streamed).1,
        steps: state.step_count() as u64,
        usage: state.usage,
        turn: state.last_turn.clone(),
        verification: harness.verify.last(),
        final_answer: harness
            .guardrails
            .inspect_egress(final_answer(&state.messages))
            .1,
    };

    if as_json {
        match serde_json::to_string_pretty(&output) {
            Ok(document) => {
                let mut stdout = std::io::stdout().lock();
                let _ = writeln!(stdout, "{document}");
            }
            Err(error) => {
                stderr.error(&format!("could not encode the JSON output: {error}"));
                return ExitCode::from(1);
            }
        }
    } else {
        printer.finish(&output.final_answer);
        if let Some(turn) = &output.turn {
            // stderr: stdout is the answer, and `agent86 run ... > out.txt` must keep only that.
            // Priced under the model the turn was routed to, as Python's `config_ref`.
            let model_ref = harness.routed_ref().unwrap_or(session_ref);
            let priced = PriceTable::from_config(config).is_priced(&model_ref);
            stderr.dim(&format_turn_summary(turn, priced));
        }
    }
    ExitCode::SUCCESS
}

/// The note `run --yes` prints (beyond Python), unless the Docker sandbox runs the
/// commands: `run_command` and `python_exec` run as the user, with the network and
/// the home directory, so text the model reads (a file, a web page) could steer it.
const YES_WARNING: &str = "--yes: commands and Python snippets will run without asking, as \
     you, with your network and files. Instructions hidden in a file or page the model reads \
     could make use of that; [sandbox] mode = \"docker\" contains them.";

/// Where `run` sends what a turn streams, as `[run] output` says.
///
/// `full` streams everything to stdout, as Python does. `final` and `quiet` cannot
/// know a step's text is the answer until the step ends without calling a tool, so
/// they hold each step's text and notices: a tool call releases them to stderr as
/// narration (`final`) or drops them (`quiet`), and the turn's end prints the answer
/// on stdout with only the notices on stderr.
struct RunPrinter<'a> {
    /// `None` for `--json`, which prints only its document.
    mode: Option<RunOutputMode>,
    stderr: &'a Stderr,
    /// The current step's pieces, in order: (is it a notice, its text).
    held: Vec<(bool, String)>,
    /// Whether stderr's progress ended mid-line, so the summary starts a fresh one.
    mid_line: bool,
}

impl<'a> RunPrinter<'a> {
    fn new(mode: Option<RunOutputMode>, stderr: &'a Stderr) -> Self {
        Self {
            mode,
            stderr,
            held: Vec::new(),
            mid_line: false,
        }
    }

    fn event(&mut self, event: TurnEvent<'_>) {
        match (self.mode, event) {
            (None, _) | (_, TurnEvent::Thinking(_) | TurnEvent::Usage { .. }) => {}
            // `run` declares no renderer, so `render_ui` is never offered and
            // this never comes; were it to, it adds nothing to the output and is
            // not a sign that tools follow.
            (_, TurnEvent::Ui(_)) => {}
            (Some(RunOutputMode::Full), event) => {
                // Raw write + flush streams partial lines reliably across terminals.
                let mut stdout = std::io::stdout().lock();
                let _ = stdout.write_all(event.text().as_bytes());
                let _ = stdout.flush();
            }
            (Some(_), TurnEvent::Text(text)) => self.held.push((false, text.to_owned())),
            (Some(_), TurnEvent::Notice(text) | TurnEvent::Compacted { notice: text, .. }) => {
                self.held.push((true, text.to_owned()))
            }
            (Some(_), event) => {
                // Tools follow, so what the step said was narration, not the answer.
                self.release(true);
                self.progress(event.text());
            }
        }
    }

    /// Send what is held to stderr: all of it, or with `text` false only the notices.
    fn release(&mut self, text: bool) {
        for (notice, piece) in std::mem::take(&mut self.held) {
            if notice || text {
                self.progress(&piece);
            }
        }
    }

    /// Progress on stderr, dimmed at a terminal, in `final` mode only.
    fn progress(&mut self, text: &str) {
        if self.mode != Some(RunOutputMode::Final) || text.is_empty() {
            return;
        }
        let mut stderr = std::io::stderr().lock();
        let _ = if self.stderr.color {
            write!(stderr, "\x1b[2m{text}\x1b[0m")
        } else {
            stderr.write_all(text.as_bytes())
        };
        let _ = stderr.flush();
        self.mid_line = !text.ends_with('\n');
    }

    /// The turn finished: end the stream, or print its answer.
    fn finish(mut self, answer: &str) {
        let mut stdout = std::io::stdout().lock();
        match self.mode {
            None => return,
            Some(RunOutputMode::Full) => {
                let _ = writeln!(stdout);
            }
            Some(_) => {
                // No answer (cancelled, say): what the step said is all there is.
                self.release(answer.is_empty());
                if self.mid_line {
                    eprintln!();
                }
                if !answer.is_empty() {
                    let _ = writeln!(stdout, "{answer}");
                }
            }
        }
        let _ = stdout.flush();
    }
}

/// Styled text on stdout, coloured as `Styled` colours it.
fn print_text(text: &Text, stderr: &Stderr) {
    println!("{}", text.render(Styled::stdout(stderr).color));
}

fn config_command(config: &Config, command: Option<ConfigCommand>, stderr: &Stderr) -> ExitCode {
    match command {
        None => print_text(&cli_models_tables(config, &OsKeyring), stderr),
        Some(ConfigCommand::Path) => {
            // Each layer, and whether it exists, as Python's `config_paths`.
            let paths = ConfigPaths::discover();
            let describe = |path: &std::path::Path| {
                let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
                let found = if path.is_file() {
                    "exists"
                } else {
                    "not found"
                };
                format!("{} ({found})", path.display())
            };
            let user = paths
                .user
                .as_deref()
                .map_or_else(|| "- (no home directory)".to_owned(), describe);
            print_table(
                &["Layer", "Path"],
                &[
                    vec!["user".to_owned(), user],
                    vec!["project".to_owned(), describe(&paths.project)],
                ],
            );
        }
        Some(ConfigCommand::Show) => println!("{}", config_json(config)),
    }
    ExitCode::SUCCESS
}

fn skills_command(config: &Config, command: SkillsCommand, stderr: &Stderr) -> ExitCode {
    // Skills are found from the directory agent86 runs in, as `run` finds them.
    let workspace = std::env::current_dir().unwrap_or_default();
    let home = home_dir();
    let skills = discover_skills(config, &workspace, home.as_deref());
    match command {
        SkillsCommand::List => {
            if skills.is_empty() {
                let searched: Vec<String> =
                    default_skill_paths(config, &workspace, home.as_deref())
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect();
                stdout_dim(
                    &format!("No skills found. Searched: {}", searched.join(", ")),
                    stderr,
                );
                return ExitCode::SUCCESS;
            }
            let rows: Vec<Vec<String>> = skills
                .values()
                .map(|skill| vec![skill.name.clone(), skill.description.clone()])
                .collect();
            print_table(&["Skill", "Description"], &rows);
        }
        SkillsCommand::Show { name } => {
            let Some(skill) = skills.get(&name) else {
                let known: Vec<&str> = skills.keys().map(String::as_str).collect();
                let known = if known.is_empty() {
                    "(none)".to_owned()
                } else {
                    known.join(", ")
                };
                stderr.red_lead(
                    &format!("No skill named '{name}'."),
                    &format!(
                        "Known: {known}. Run `agent86 skills list` to see where they were \
                         discovered from."
                    ),
                );
                return ExitCode::from(1);
            };
            let out = Styled::stdout(stderr);
            out.line("\x1b[1m", &skill.name, &format!(" - {}", skill.description));
            println!();
            println!("{}", skill.instructions());
            let resources = skill.resources();
            if !resources.is_empty() {
                println!();
                stdout_dim(&format!("resources: {}", resources.join(", ")), stderr);
            }
        }
    }
    ExitCode::SUCCESS
}

fn mcp_command(config: &Config, command: McpCommand, stderr: &Stderr) -> ExitCode {
    match command {
        McpCommand::List => {
            if config.mcp_servers.is_empty() {
                stdout_dim(
                    "No MCP servers configured. Add one with `/config mcp` in the REPL, or an \
                     `[mcp_servers.<name>]` block in the file `agent86 config path` names.",
                    stderr,
                );
                return ExitCode::SUCCESS;
            }
            let rows: Vec<Vec<String>> = config
                .mcp_servers
                .iter()
                .map(|(name, server)| {
                    let endpoint = server.url.clone().unwrap_or_else(|| {
                        std::iter::once(server.command.clone().unwrap_or_default())
                            .chain(server.args.iter().cloned())
                            .collect::<Vec<_>>()
                            .join(" ")
                            .trim()
                            .to_owned()
                    });
                    vec![
                        name.clone(),
                        server.transport().to_owned(),
                        if server.enabled { "yes" } else { "no" }.to_owned(),
                        endpoint,
                    ]
                })
                .collect();
            print_table(&["Name", "Transport", "Enabled", "Endpoint"], &rows);
        }
        McpCommand::Tools => {
            // The secrets remembered for this project, at a terminal only, as in a
            // session (`setup::assemble`): piped runs never read the keyring for them.
            let secrets = agent86::vault::SecretVault::default();
            if std::io::stdin().is_terminal() {
                if let Ok(workspace) =
                    std::env::current_dir().and_then(|dir| agent86::tools::ToolContext::new(&dir))
                {
                    secrets.attach_store(
                        std::sync::Arc::new(agent86::secrets::OsKeyring),
                        workspace.policy.workspace(),
                    );
                    secrets.load_remembered();
                }
            }
            let Some(manager) = McpManager::start_with(config, &secrets) else {
                stdout_dim(
                    "No MCP servers configured (or MCP disabled). `agent86 mcp list` shows what \
                     is configured and whether each is enabled.",
                    stderr,
                );
                return ExitCode::SUCCESS;
            };
            // One line per failed server, so none is skimmed past.
            for note in &manager.notes() {
                stderr.warn(note);
            }
            let rows: Vec<Vec<String>> = manager
                .tools()
                .iter()
                .map(|tool| vec![tool.name().to_owned(), tool.description().to_owned()])
                .collect();
            if rows.is_empty() {
                stdout_dim("No MCP tools discovered.", stderr);
            } else {
                print_table(&["Tool", "Description"], &rows);
            }
        }
    }
    ExitCode::SUCCESS
}

/// A plain left-aligned table; Python renders the same columns as a Rich table.
fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let render = |cells: Vec<&str>| {
        let last = cells.len() - 1;
        cells
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                if index == last {
                    (*cell).to_owned()
                } else {
                    format!("{cell:<width$}", width = widths[index])
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    println!("{}", render(headers.to_vec()));
    for row in rows {
        println!("{}", render(row.iter().map(String::as_str).collect()));
    }
}

fn trace_command(config: &Config, command: TraceCommand, stderr: &Stderr) -> ExitCode {
    let observability = &config.observability;
    let path = expand_home(&observability.path).join("trace.jsonl");
    let keep = observability.keep_traces;
    let since = |since: &Option<String>| -> Result<Option<f64>, String> {
        match since {
            None => Ok(None),
            Some(text) => {
                let seconds = parse_since(text)
                    .map_err(|message| format!("Invalid value for '--since': {message}"))?;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |elapsed| elapsed.as_secs_f64());
                Ok(Some(now - seconds))
            }
        }
    };
    let usage_error = |message: &str| {
        stderr.error(message);
        ExitCode::from(2)
    };

    match command {
        TraceCommand::Path => {
            let exists = if path.exists() { "exists" } else { "not found" };
            println!("{} ({exists})", path.display());
            for older in trace_generations(&path, keep)
                .into_iter()
                .filter(|older| *older != path)
            {
                let size = std::fs::metadata(&older).map_or(0, |metadata| metadata.len());
                stdout_dim(
                    &format!("{} ({} bytes)", older.display(), thousands(size)),
                    stderr,
                );
            }
            ExitCode::SUCCESS
        }
        TraceCommand::Show {
            session,
            limit,
            kind,
            since: since_text,
        } => {
            let after_ts = match since(&since_text) {
                Ok(after) => after,
                Err(message) => return usage_error(&message),
            };
            let filter = TraceFilter {
                session,
                kinds: (!kind.is_empty()).then_some(kind),
                after_ts,
            };
            let events = read_trace(&path, &filter, limit, keep);
            if events.is_empty() {
                stdout_dim("no trace events", stderr);
                return ExitCode::SUCCESS;
            }
            print_trace_table(&events, stderr);
            ExitCode::SUCCESS
        }
        TraceCommand::Export {
            session,
            format,
            out,
            limit,
            since: since_text,
        } => {
            let choice = format.to_lowercase().replace('_', "-");
            if !matches!(choice.as_str(), "jsonl" | "json" | "otlp-json") {
                return usage_error(&format!(
                    "Invalid value: unknown format {} (jsonl | json | otlp-json)",
                    agent86::types::python_repr(&format)
                ));
            }
            let after_ts = match since(&since_text) {
                Ok(after) => after,
                Err(message) => return usage_error(&message),
            };
            let filter = TraceFilter {
                session,
                kinds: (choice == "otlp-json")
                    .then(|| SPAN_KINDS.iter().map(|kind| (*kind).to_owned()).collect()),
                after_ts,
            };
            let events = read_trace(&path, &filter, limit, keep);
            let values: Vec<serde_json::Value> = events
                .iter()
                .cloned()
                .map(serde_json::Value::Object)
                .collect();
            let text = match choice.as_str() {
                "jsonl" => values
                    .iter()
                    .map(|event| format!("{}\n", python_json_dumps(event, false)))
                    .collect::<String>(),
                "json" => format!(
                    "{}\n",
                    python_json_dumps_indented(&serde_json::Value::Array(values), false, 2)
                ),
                _ => format!(
                    "{}\n",
                    python_json_dumps_indented(&otlp_document(&events), false, 2)
                ),
            };
            match out {
                None => {
                    let mut stdout = std::io::stdout().lock();
                    let _ = stdout.write_all(text.as_bytes());
                    let _ = stdout.flush();
                }
                Some(out) => {
                    let target = expand_home(&out);
                    if let Some(parent) = target
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                    {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    // As Python's write_text: text mode, so `\n` is `\r\n` on Windows.
                    let on_disk = if cfg!(windows) {
                        text.replace('\n', "\r\n")
                    } else {
                        text
                    };
                    if let Err(error) = std::fs::write(&target, on_disk) {
                        stderr.error(&format!("could not write {}: {error}", target.display()));
                        return ExitCode::from(1);
                    }
                    println!(
                        "Wrote {} event(s) to {} ({choice}).",
                        events.len(),
                        target.display()
                    );
                }
            }
            ExitCode::SUCCESS
        }
    }
}

/// The memory store for the `memory` commands, as Python's `_open_memory`: a
/// disabled or unopenable store is an error, and an embedder fallback is noted.
fn open_memory_store(config: &Config, stderr: &Stderr) -> Option<SessionStore> {
    if !config.memory.enabled {
        stderr.warn_lead(
            "Memory is disabled in config.",
            "Set `[memory] enabled = true` to turn it on \
             (`agent86 config path` shows which file to edit).",
        );
        return None;
    }
    match open_memory(config) {
        (Some(store), note) => {
            if let Some(note) = note {
                stderr.dim(&format!("memory: {note}"));
            }
            Some(store)
        }
        (None, note) => {
            // `open_memory` prefixes the store's error with the REPL's degradation
            // note; here, as in Python, the store's own message is the error.
            let note = note.unwrap_or_default();
            let message = note
                .strip_prefix("unavailable, running without recall or session history. ")
                .unwrap_or(&note);
            stderr.error(message);
            None
        }
    }
}

fn memory_command(config: &Config, command: MemoryCommand, stderr: &Stderr) -> ExitCode {
    let style = Styled::stdout(stderr);
    // Python prints this before it opens the store.
    if let MemoryCommand::Prune {
        older_than: None,
        keep_last: None,
        ..
    } = command
    {
        style.line(
            "\x1b[33m",
            "No retention limit given.",
            " Pass --older-than and/or --keep-last.",
        );
    }
    let Some(store) = open_memory_store(config, stderr) else {
        return ExitCode::from(1);
    };
    let failed = |error: agent86::session::StoreError| {
        stderr.error(&error.to_string());
        ExitCode::from(1)
    };
    match command {
        MemoryCommand::Stats => {
            let counts = match store.counts() {
                Ok(counts) => counts,
                Err(error) => return failed(error),
            };
            let rows: Vec<Vec<String>> = [
                ("sessions", counts.sessions),
                ("episodes", counts.episodes),
                ("memories", counts.memories),
            ]
            .iter()
            .map(|(kind, count)| vec![(*kind).to_owned(), count.to_string()])
            .collect();
            print_table(&["Kind", "Count"], &rows);
            println!(
                "{} {}  {} {}",
                style.paint("\x1b[2m", "db:"),
                store.path().display(),
                style.paint("\x1b[2m", "embedder:"),
                store.embedder_spec()
            );
        }
        MemoryCommand::Sessions { limit } => {
            // A negative limit is SQLite's "no limit", as Python passes it through.
            let sessions = match store.recent_sessions(usize::try_from(limit).unwrap_or(usize::MAX))
            {
                Ok(sessions) => sessions,
                Err(error) => return failed(error),
            };
            if sessions.is_empty() {
                stdout_dim("no sessions yet", stderr);
            } else {
                let rows: Vec<Vec<String>> = sessions
                    .into_iter()
                    .map(|info| {
                        let title = info.title.unwrap_or_else(|| style.paint("\x1b[2m", "-"));
                        vec![info.session_id, title]
                    })
                    .collect();
                print_table(&["Session", "Title"], &rows);
            }
        }
        MemoryCommand::Search { query, k } => {
            let (episodes, facts) = match (
                store.search_episodes(&query, k),
                store.search_memories(&query, k),
            ) {
                (Ok(episodes), Ok(facts)) => (episodes, facts),
                (Err(error), _) | (_, Err(error)) => return failed(error),
            };
            println!("{}", style.paint("\x1b[1m", "episodes"));
            for hit in &episodes {
                let outcome: String = hit.outcome().chars().take(80).collect();
                println!(
                    "  [{}] {}  {}",
                    format_2f(hit.score),
                    hit.text,
                    style.paint("\x1b[2m", &format!("-> {outcome}"))
                );
            }
            if episodes.is_empty() {
                println!("  {}", style.paint("\x1b[2m", "(none)"));
            }
            println!("{}", style.paint("\x1b[1m", "facts"));
            for hit in &facts {
                println!("  [{}] {}", format_2f(hit.score), hit.text);
            }
            if facts.is_empty() {
                println!("  {}", style.paint("\x1b[2m", "(none)"));
            }
        }
        MemoryCommand::Prune {
            older_than,
            keep_last,
            memories,
            dry_run,
            yes,
        } => {
            let counts = |store: &SessionStore| store.counts().map(|counts| counts_repr(&counts));
            if older_than.is_none() && keep_last.is_none() {
                return match counts(&store) {
                    Ok(counts) => {
                        println!("{counts}");
                        ExitCode::SUCCESS
                    }
                    Err(error) => failed(error),
                };
            }
            let limits = format!(
                "older_than={}, keep_last={}",
                older_than.map_or("None".to_owned(), python_float_repr),
                keep_last.map_or("None".to_owned(), |keep| keep.to_string())
            );
            if dry_run {
                stdout_dim(
                    &format!(
                        "dry run — would prune episodes+sessions{} ({limits}). Current counts:",
                        if memories { " + memories" } else { "" }
                    ),
                    stderr,
                );
                return match counts(&store) {
                    Ok(counts) => {
                        println!("{counts}");
                        ExitCode::SUCCESS
                    }
                    Err(error) => failed(error),
                };
            }
            if !yes {
                let target = if memories {
                    "episodes, sessions, memories"
                } else {
                    "episodes, sessions"
                };
                match confirm(&format!("Prune {target} ({limits})?")) {
                    Some(true) => {}
                    Some(false) => {
                        stdout_dim("aborted", stderr);
                        return ExitCode::SUCCESS;
                    }
                    None => {
                        // Click's `Abort` on end of input.
                        eprintln!("Aborted!");
                        return ExitCode::from(1);
                    }
                }
            }
            let removed = match store.prune(older_than, keep_last, memories) {
                Ok(removed) => removed,
                Err(error) => return failed(error),
            };
            let total: i64 = removed.iter().map(|(_, count)| count).sum();
            let listed = removed
                .iter()
                .map(|(table, count)| format!("'{table}': {count}"))
                .collect::<Vec<_>>()
                .join(", ");
            style.line(
                "\x1b[32m",
                &format!("Pruned {total} row(s):"),
                &format!(" {{{listed}}}"),
            );
            match counts(&store) {
                Ok(counts) => println!("{counts}"),
                Err(error) => return failed(error),
            }
        }
        MemoryCommand::List {
            episodes,
            pinned,
            limit,
        } => {
            let kind = entry_kind(episodes);
            let entries = match store.list_entries(ListQuery {
                kind,
                limit: usize::try_from(limit).ok(),
                offset: 0,
                pinned_only: pinned,
            }) {
                Ok(entries) => entries,
                Err(error) => return failed(error),
            };
            if entries.is_empty() {
                let noun = match kind {
                    EntryKind::Fact => "facts",
                    EntryKind::Episode => "episodes",
                };
                let message = if pinned {
                    format!("no pinned {noun}")
                } else {
                    format!("no {noun} yet")
                };
                stdout_dim(&message, stderr);
            } else {
                print_entries(&entries, &style);
            }
        }
        MemoryCommand::Pin { id, episode } | MemoryCommand::Unpin { id, episode } => {
            let pin = matches!(command, MemoryCommand::Pin { .. });
            let kind = entry_kind(episode);
            match store.set_pinned(kind, id, pin) {
                Ok(Some(_)) => style.line(
                    "\x1b[32m",
                    &format!(
                        "{} {} {id}.",
                        if pin { "Pinned" } else { "Unpinned" },
                        kind.as_str()
                    ),
                    "",
                ),
                Ok(None) => style.line(
                    "\x1b[33m",
                    &format!("No {} with id {id}.", kind.as_str()),
                    "",
                ),
                Err(error) => return failed(error),
            }
        }
        MemoryCommand::Forget { mem_id, episode } => {
            // Python's words for a fact; the same shape for an episode.
            let noun = if episode { "episode" } else { "memory" };
            match store.forget(entry_kind(episode), mem_id) {
                Ok(true) => style.line("\x1b[32m", &format!("Deleted {noun} {mem_id}."), ""),
                Ok(false) => style.line("\x1b[33m", &format!("No {noun} with id {mem_id}."), ""),
                Err(error) => return failed(error),
            }
        }
    }
    ExitCode::SUCCESS
}

fn entry_kind(episode: bool) -> EntryKind {
    if episode {
        EntryKind::Episode
    } else {
        EntryKind::Fact
    }
}

/// `memory list`'s table: one line per entry, its text on one line with control
/// characters shown (stored text may be the model's), an episode's task and
/// outcome cut at 80 characters, as `memory search` cuts the outcome.
fn print_entries(entries: &[Entry], style: &Styled) {
    let episodes = entries
        .first()
        .is_some_and(|entry| entry.kind == EntryKind::Episode);
    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            let mut row = vec![
                entry.id.to_string(),
                if entry.pinned() { "yes" } else { "" }.to_owned(),
                local_time(entry.ts),
            ];
            if episodes {
                row.push(entry.session_id.clone().unwrap_or_else(|| "-".to_owned()));
                let outcome = one_line(entry.outcome.as_deref().unwrap_or_default(), 80);
                row.push(format!(
                    "{}  {}",
                    one_line(&entry.text, 80),
                    style.paint("\x1b[2m", &format!("-> {outcome}"))
                ));
            } else {
                row.push(one_line(&entry.text, usize::MAX));
            }
            row
        })
        .collect();
    if episodes {
        print_table(&["Id", "Pinned", "Stored", "Session", "Task"], &rows);
    } else {
        print_table(&["Id", "Pinned", "Stored", "Text"], &rows);
    }
}

/// `text` on one line (whitespace runs as one space), control characters shown,
/// cut to `max` characters with `...`.
fn one_line(text: &str, max: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown = agent86::escape::show_controls(&joined);
    if shown.chars().count() > max {
        shown.chars().take(max).collect::<String>() + "..."
    } else {
        shown
    }
}

/// Seconds since the epoch as local `YYYY-MM-DD HH:MM`.
fn local_time(seconds: f64) -> String {
    jiff::Timestamp::from_second(seconds as i64).map_or_else(
        |_| String::new(),
        |time| {
            time.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

/// The counts as Python prints the dict: `{'sessions': 1, 'episodes': 2, 'memories': 0}`.
fn counts_repr(counts: &StoreCounts) -> String {
    format!(
        "{{'sessions': {}, 'episodes': {}, 'memories': {}}}",
        counts.sessions, counts.episodes, counts.memories
    )
}

/// Click's `confirm` with a `False` default: `Some(answer)`, or `None` at end of
/// input. Anything but yes or no asks again.
fn confirm(question: &str) -> Option<bool> {
    let stdin = std::io::stdin();
    loop {
        print!("{question} [y/N]: ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::BufRead::read_line(&mut stdin.lock(), &mut line) {
            Ok(0) | Err(_) => {
                println!();
                return None;
            }
            Ok(_) => {}
        }
        match line.trim().to_lowercase().as_str() {
            "y" | "yes" => return Some(true),
            "n" | "no" | "" => return Some(false),
            _ => eprintln!("Error: invalid input"),
        }
    }
}

/// Rich-style colouring for stdout, only when stdout is a terminal and colour is on.
struct Styled {
    color: bool,
}

impl Styled {
    fn stdout(stderr: &Stderr) -> Self {
        Self {
            color: stderr.color && std::io::stdout().is_terminal(),
        }
    }

    fn paint(&self, style: &str, text: &str) -> String {
        if self.color {
            format!("{style}{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    /// `[style]lead[/style]rest` on one line.
    fn line(&self, style: &str, lead: &str, rest: &str) {
        println!("{}{rest}", self.paint(style, lead));
    }
}

/// A dim line on stdout, as Python's `console.print("[dim]...")`.
fn stdout_dim(message: &str, stderr: &Stderr) {
    if stderr.color && std::io::stdout().is_terminal() {
        println!("\x1b[2m{message}\x1b[0m");
    } else {
        println!("{message}");
    }
}

/// `1234567` as `1,234,567`, as Python's `{:,}`.
fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The trace as a plain aligned table: time, session, kind, tokens, cost, detail.
/// Python renders the same columns as a Rich table.
fn print_trace_table(events: &[serde_json::Map<String, serde_json::Value>], stderr: &Stderr) {
    const SKIP: &[&str] = &[
        "ts",
        "session",
        "kind",
        "input_tokens",
        "output_tokens",
        "cost_usd",
    ];
    let mut rows: Vec<[String; 7]> = Vec::new();
    let (mut spent, mut tokens_in, mut tokens_out) = (0.0_f64, 0_u64, 0_u64);
    for event in events {
        let text = |name: &str| match event.get(name) {
            None | Some(serde_json::Value::Null) => String::new(),
            Some(serde_json::Value::String(text)) => text.clone(),
            Some(other) => python_repr_value(other),
        };
        let is_call = event.get("kind").and_then(serde_json::Value::as_str) == Some("model_call");
        let cost = event.get("cost_usd").and_then(serde_json::Value::as_f64);
        if is_call {
            spent += cost.unwrap_or(0.0);
            tokens_in += event
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            tokens_out += event
                .get("output_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
        }
        let detail: serde_json::Map<String, serde_json::Value> = event
            .iter()
            .filter(|(key, _)| !SKIP.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let clock = event
            .get("ts")
            .and_then(serde_json::Value::as_f64)
            .and_then(|ts| jiff::Timestamp::from_second(ts.trunc() as i64).ok())
            .map(|utc| {
                utc.to_zoned_datetime(jiff::tz::TimeZone::system())
                    .strftime("%H:%M:%S")
                    .to_string()
            })
            .unwrap_or_default();
        rows.push([
            clock,
            text("session").chars().take(12).collect(),
            text("kind"),
            if is_call {
                text("input_tokens")
            } else {
                String::new()
            },
            if is_call {
                text("output_tokens")
            } else {
                String::new()
            },
            match (is_call, cost) {
                (true, Some(cost)) => format!("${cost:.4}"),
                _ => String::new(),
            },
            python_repr_value(&serde_json::Value::Object(detail))
                .chars()
                .take(100)
                .collect(),
        ]);
    }

    let headers = ["time", "session", "kind", "in", "out", "cost", "detail"];
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let right_aligned = [false, false, false, true, true, true, false];
    let render = |cells: [&str; 7]| {
        cells
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let pad = widths[index].saturating_sub(cell.chars().count());
                if index == 6 {
                    (*cell).to_owned()
                } else if right_aligned[index] {
                    format!("{}{cell}", " ".repeat(pad))
                } else {
                    format!("{cell}{}", " ".repeat(pad))
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    println!("{}", render(headers));
    for row in &rows {
        println!("{}", render(row.each_ref().map(String::as_str)));
    }
    if tokens_in > 0 || tokens_out > 0 || spent > 0.0 {
        stdout_dim(
            &format!(
                "{} in / {} out tokens, ${spent:.4} across {} event(s)",
                thousands(tokens_in),
                thousands(tokens_out),
                events.len()
            ),
            stderr,
        );
    }
}

/// Save the session if there is a store; a failure is reported, not fatal.
fn persist(store: Option<&SessionStore>, state: &AgentState, as_json: bool, stderr: &Stderr) {
    if let Some(Err(error)) = store.map(|store| store.persist(state)) {
        if !as_json {
            stderr.dim(&format!("memory: could not save the session: {error}"));
        }
    }
}

/// `agent86 schedule ...` (beyond Python). Jobs carry their own workspace, model,
/// and approval mode, so the process's config and flags do not apply.
fn schedule_command(command: ScheduleCommand, stderr: &Stderr) -> ExitCode {
    let fail = |error: &dyn std::fmt::Display| {
        stderr.error(&agent86::escape::show_controls(&error.to_string()));
        ExitCode::from(1)
    };
    let runner = match agent86::schedule_run::Runner::for_user() {
        Some(Ok(runner)) => runner,
        Some(Err(error)) => return fail(&error),
        None => {
            stderr.error("no home directory, so there is no job store");
            return ExitCode::from(1);
        }
    };
    // Off, nothing runs; the jobs can still be listed, shown, and cancelled.
    let runs = matches!(
        command,
        ScheduleCommand::Run { .. }
            | ScheduleCommand::Continue { .. }
            | ScheduleCommand::Tick
            | ScheduleCommand::Daemon
    );
    if runs && !runner.settings.enabled {
        const OFF: &str = "scheduled jobs are off ([schedule] enabled = false)";
        runner.log.write(jiff::Timestamp::now(), OFF);
        // The OS timer's tick is not an error: it just has nothing to do.
        if matches!(command, ScheduleCommand::Tick) {
            stderr.dim(OFF);
            return ExitCode::SUCCESS;
        }
        return fail(&OFF);
    }
    match command {
        ScheduleCommand::List => {
            let jobs = match runner.store.load() {
                Ok(jobs) => jobs,
                Err(error) => return fail(&error),
            };
            if jobs.is_empty() {
                stderr.dim("no scheduled jobs");
                return ExitCode::SUCCESS;
            }
            let mut stdout = std::io::stdout().lock();
            for job in &jobs {
                let next = match (job.enabled, job.next_fire) {
                    (false, _) => "disabled".to_owned(),
                    (true, Some(at)) => at.to_string(),
                    (true, None) => "done".to_owned(),
                };
                let last = job
                    .last_run
                    .as_ref()
                    .map_or("never run", |run| run.status.as_str());
                let task: String = job.task.chars().take(60).collect();
                let _ = writeln!(
                    stdout,
                    "{}  next {next}  last {last}  {}",
                    job.id,
                    agent86::escape::show_controls(&task.replace('\n', " "))
                );
                // A parked run's question, so the user knows what it waits on.
                if let Some(question) = job
                    .last_run
                    .as_ref()
                    .filter(|run| run.status == agent86::schedule::RunStatus::Parked)
                    .and_then(|run| run.output.as_deref())
                    .and_then(|output| output.lines().rfind(|line| !line.trim().is_empty()))
                {
                    let _ = writeln!(
                        stdout,
                        "    waiting: {}",
                        agent86::escape::show_controls(question.trim())
                    );
                }
            }
            ExitCode::SUCCESS
        }
        ScheduleCommand::Show { id } => match runner.store.get(&id) {
            Ok(Some(job)) => match serde_json::to_string_pretty(&job) {
                Ok(text) => {
                    println!("{text}");
                    ExitCode::SUCCESS
                }
                Err(error) => fail(&error),
            },
            Ok(None) => fail(&agent86::schedule::StoreError::NoJob { id }),
            Err(error) => fail(&error),
        },
        ScheduleCommand::Cancel { id } => match runner.store.remove(&id) {
            Ok(Some(job)) => {
                runner.cancelled(&job.id);
                stderr.dim(&format!("cancelled {}", job.id));
                ExitCode::SUCCESS
            }
            Ok(None) => fail(&agent86::schedule::StoreError::NoJob { id }),
            Err(error) => fail(&error),
        },
        ScheduleCommand::Run { id } => {
            let now = jiff::Timestamp::now();
            let result = runner.run_job(&id, agent86::schedule_run::Fire::Now, now);
            print_job_run(&id, result, stderr)
        }
        ScheduleCommand::Continue { id } => {
            let prompt = agent86::approval::terminal_prompt_if_interactive();
            let result = runner.continue_job(&id, jiff::Timestamp::now(), prompt);
            print_job_run(&id, result, stderr)
        }
        ScheduleCommand::Tick => match runner.tick(jiff::Timestamp::now()) {
            Ok(report) => {
                // The entry calling this may be an old one whose binary an
                // update moved; say so where the user will look.
                if let Some(warning) = agent86::service::missing_binary(&runner.home) {
                    runner.log.write(jiff::Timestamp::now(), &warning);
                    stderr.warn(&warning);
                }
                report_tick(&report, stderr);
                ExitCode::SUCCESS
            }
            Err(error) => fail(&error),
        },
        ScheduleCommand::Daemon => {
            // Ctrl+C stops the running turn at its next safe point; the daemon
            // records that run as interrupted and exits.
            let stop = runner.stop.clone();
            std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                if runtime.block_on(tokio::signal::ctrl_c()).is_ok() {
                    stop.request();
                }
            });
            stderr.dim(&format!(
                "running scheduled jobs from {}; Ctrl+C stops",
                runner.store.path().display()
            ));
            runner.daemon(|pass| match pass {
                Ok(report) => report_tick(report, stderr),
                Err(error) => stderr.warn(&agent86::escape::show_controls(&error.to_string())),
            });
            stderr.dim("stopped");
            ExitCode::SUCCESS
        }
        ScheduleCommand::InstallService => install_service(&runner, stderr),
        ScheduleCommand::UninstallService => {
            match agent86::service::uninstall(&runner.home, &agent86::service::System) {
                Ok(Some(record)) => {
                    stderr.dim(&format!("removed {}", record.name));
                    ExitCode::SUCCESS
                }
                Ok(None) => {
                    stderr.dim("no service is installed");
                    ExitCode::SUCCESS
                }
                Err(error) => fail(&error),
            }
        }
        ScheduleCommand::Status => service_status(&runner, stderr),
    }
}

/// `agent86 schedule install-service`.
fn install_service(runner: &agent86::schedule_run::Runner, stderr: &Stderr) -> ExitCode {
    use agent86::service;
    let path = std::env::var("PATH").unwrap_or_default();
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            stderr.error(&format!("could not find the running binary: {error}"));
            return ExitCode::from(1);
        }
    };
    let cargo_bin = agent86::update::cargo_bin();
    let installer = std::env::var(agent86::update::INSTALLER_ENV).ok();
    let install =
        agent86::update::Install::detect(&exe, installer.as_deref(), cargo_bin.as_deref());
    let os = service::Os::current();
    let spec = service::ServiceSpec {
        os,
        name: if os == service::Os::Launchd {
            service::LABEL.into()
        } else {
            service::NAME.into()
        },
        binary: service::service_binary(install, &exe, cargo_bin.as_deref(), &path),
        tick_s: runner.settings.tick_s(),
        path,
        home: runner.home.clone(),
        user: windows_user(),
    };
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from);
    let record = match service::install(
        &spec,
        &service::System,
        xdg.as_deref(),
        jiff::Timestamp::now(),
    ) {
        Ok(record) => record,
        Err(error) => {
            stderr.error(&agent86::escape::show_controls(&error));
            return ExitCode::from(1);
        }
    };
    stderr.dim(&format!(
        "installed {}: runs {} schedule tick every {} s",
        record.name,
        record.binary.display(),
        record.tick_s
    ));
    // A service starts with almost none of this shell's environment.
    if let Ok(config) = agent86::schedule_run::user_config(&runner.home) {
        let models: Vec<String> = (runner.store.load().unwrap_or_default().into_iter())
            .filter_map(|job| job.model)
            .collect();
        let providers = service::providers_used(&config, &models);
        for (provider, variable) in
            service::keys_only_in_environment(&config, &providers, &OsKeyring, &|name| {
                std::env::var(name).ok()
            })
        {
            stderr.warn(&format!(
                "{provider}'s key is only in ${variable}, which the service will not see; \
                 `agent86 keys set {provider}` puts it in the keyring"
            ));
        }
    }
    if !runner.settings.enabled {
        stderr.warn("[schedule] enabled = false, so each tick will do nothing until it is on");
    }
    ExitCode::SUCCESS
}

/// `DOMAIN\user` for the Windows task; empty elsewhere.
fn windows_user() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() && !user.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    }
}

/// `agent86 schedule status`.
fn service_status(runner: &agent86::schedule_run::Runner, stderr: &Stderr) -> ExitCode {
    let mut stdout = std::io::stdout().lock();
    let Some(status) = agent86::service::status(&runner.home, &agent86::service::System) else {
        let _ = writeln!(
            stdout,
            "service: not installed (agent86 schedule install-service)"
        );
        return ExitCode::SUCCESS;
    };
    let loaded = match status.active {
        Some(true) => "active",
        Some(false) => "installed but not active",
        None => "installed (could not ask the service manager)",
    };
    let _ = writeln!(stdout, "service: {} {loaded}", status.installed.name);
    let _ = writeln!(
        stdout,
        "binary: {}{}",
        status.installed.binary.display(),
        if status.binary_exists {
            ""
        } else {
            " (missing)"
        }
    );
    let _ = writeln!(stdout, "every: {} s", status.installed.tick_s);
    let _ = writeln!(stdout, "installed: {}", status.installed.installed_at);
    if !status.binary_exists {
        stderr.warn("the binary is gone; run `agent86 schedule install-service` again");
    }
    if !runner.settings.enabled {
        stderr.warn("[schedule] enabled = false");
    }
    ExitCode::SUCCESS
}

/// A run's outcome: the answer on stdout, the status on stderr, exit 1 unless ok.
fn print_job_run(
    id: &str,
    result: Result<agent86::schedule::RunRecord, agent86::schedule::StoreError>,
    stderr: &Stderr,
) -> ExitCode {
    let record = match result {
        Ok(record) => record,
        Err(error) => {
            stderr.error(&agent86::escape::show_controls(&error.to_string()));
            return ExitCode::from(1);
        }
    };
    let session = record.session_id.as_deref().unwrap_or("-");
    let output = record.output.as_deref().unwrap_or_default();
    if record.status == agent86::schedule::RunStatus::Ok {
        if !output.is_empty() {
            println!("{output}");
        }
        stderr.dim(&format!("job {id}: ok (session {session})"));
        ExitCode::SUCCESS
    } else if record.status == agent86::schedule::RunStatus::Parked {
        stderr.warn(&format!(
            "job {id}: parked (session {session}), waiting for your approval:\n{}\n\
             `agent86 schedule continue {id}` at a terminal answers it",
            agent86::escape::show_controls(output)
        ));
        ExitCode::from(1)
    } else {
        stderr.error(&format!(
            "job {id}: {} (session {session}): {}",
            record.status.as_str(),
            agent86::escape::show_controls(output)
        ));
        ExitCode::from(1)
    }
}

/// What a tick did, on stderr.
fn report_tick(report: &agent86::schedule_run::TickReport, stderr: &Stderr) {
    if report.busy {
        stderr.dim("another scheduled run is in progress; its due jobs wait for the next tick");
        return;
    }
    for id in &report.interrupted {
        stderr.warn(&format!(
            "job {id}: its last run was interrupted; `agent86 schedule continue {id}` continues it"
        ));
    }
    for id in &report.expired {
        stderr.warn(&format!(
            "job {id}: its parked run waited too long and expired; its step was declined"
        ));
    }
    for id in &report.missed {
        stderr.warn(&format!("job {id}: missed its time, and is disabled"));
    }
    for id in &report.held {
        stderr.dim(&format!(
            "job {id}: skipped, its last run is waiting for you"
        ));
    }
    for (id, record) in &report.ran {
        let session = record.session_id.as_deref().unwrap_or("-");
        stderr.dim(&format!(
            "job {id}: {} (session {session})",
            record.status.as_str()
        ));
    }
}

fn auth_command(config: &Config, stderr: &Stderr) -> ExitCode {
    if !std::io::stdin().is_terminal() {
        stderr.error("`agent86 auth` is interactive and needs a terminal.");
        return ExitCode::from(1);
    }
    let mut input = std::io::stdin().lock();
    let mut out = std::io::stdout();
    let mut read_key = |provider: &str| keys::read_key(provider, false);
    match agent86::auth::run(config, &OsKeyring, &mut input, &mut out, &mut read_key) {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            stderr.error(&message);
            ExitCode::from(1)
        }
    }
}

fn keys_command(config: &Config, command: KeysCommand, stderr: &Stderr) -> ExitCode {
    let store = OsKeyring;
    let (provider, result) = match command {
        KeysCommand::Set { provider, stdin } => {
            let result = keys::check_provider(config, &provider)
                .and_then(|()| keys::read_key(&provider, stdin))
                .and_then(|key| {
                    store
                        .set_password(SERVICE_NAME, &provider, &key)
                        .map_err(|error| {
                            format!("Could not store the key for '{provider}': {error}")
                        })
                })
                .map(|()| {
                    format!(
                        "Stored the key for '{provider}' in the OS keyring \
                         (service \"{SERVICE_NAME}\", account \"{provider}\")."
                    )
                });
            (provider, result)
        }
        KeysCommand::Delete { provider } => {
            let result = keys::check_provider(config, &provider).and_then(|()| {
                match store.delete_password(SERVICE_NAME, &provider) {
                    Ok(true) => Ok(format!("Deleted the stored key for '{provider}'.")),
                    Ok(false) => Ok(format!("No key was stored for '{provider}'.")),
                    Err(error) => Err(format!(
                        "Could not delete the key for '{provider}': {error}"
                    )),
                }
            });
            (provider, result)
        }
    };

    match result {
        Ok(message) => {
            println!("{message}");
            if let Some(variable) = keys::overriding_variable(config, &provider) {
                stderr.dim(&format!(
                    "Note: {variable} is set in this environment and takes precedence over the keyring."
                ));
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            stderr.error(&message);
            ExitCode::from(1)
        }
    }
}

/// stderr writer that styles like Rich: colour only on a terminal, and never with `NO_COLOR`.
struct Stderr {
    color: bool,
}

impl Stderr {
    fn new() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        Self {
            color: std::io::stderr().is_terminal() && !no_color,
        }
    }

    fn error(&self, message: &str) {
        self.write("", "\x1b[31m", "error:", message);
    }

    /// An error printed after streamed text, starting on a fresh line.
    fn error_after_stream(&self, message: &str) {
        self.write("\n", "\x1b[31m", "error:", message);
    }

    /// `[red]lead[/red] rest`.
    fn red_lead(&self, lead: &str, rest: &str) {
        if self.color {
            eprintln!("\x1b[31m{lead}\x1b[0m {rest}");
        } else {
            eprintln!("{lead} {rest}");
        }
    }

    /// `[yellow]lead[/yellow] rest`.
    fn warn_lead(&self, lead: &str, rest: &str) {
        if self.color {
            eprintln!("\x1b[33m{lead}\x1b[0m {rest}");
        } else {
            eprintln!("{lead} {rest}");
        }
    }

    /// A yellow notice, as Rich's `[yellow]...[/yellow]`.
    fn warn(&self, message: &str) {
        if self.color {
            eprintln!("\x1b[33m{message}\x1b[0m");
        } else {
            eprintln!("{message}");
        }
    }

    fn dim(&self, message: &str) {
        if self.color {
            eprintln!("\x1b[2m{message}\x1b[0m");
        } else {
            eprintln!("{message}");
        }
    }

    fn write(&self, lead: &str, style: &str, label: &str, message: &str) {
        if self.color {
            eprintln!("{lead}{style}{label}\x1b[0m {message}");
        } else {
            eprintln!("{lead}{label} {message}");
        }
    }
}
