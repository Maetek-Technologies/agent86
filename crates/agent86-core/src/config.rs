//! Layered configuration, matching the Python `config.py`.
//!
//! Resolution order (later overrides earlier):
//!
//! ```text
//! built-in defaults
//!   -> ~/.agent86/config.toml        (user)
//!   -> ./.agent86/config.toml        (project)
//!   -> environment variables         (AGENT86_*)
//!   -> explicit overrides            (CLI flags)
//! ```
//!
//! Secrets are never stored here: config only names the environment variable
//! that holds each provider's key (`api_key_env`).
//!
//! Only the sections agent86 uses are read; other sections are accepted and
//! ignored.

use crate::types::ApprovalMode;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use thiserror::Error;
use toml::{Table, Value};

/// The built-in defaults, seeded first so partial layers deep-merge onto them.
const DEFAULTS: &str = r#"
[model]
default = "anthropic:claude-opus-4-8"
router = "off"

[model.route]
cheap = "ollama:llama3.1"
frontier = "anthropic:claude-opus-4-8"

[limits]
max_steps = 40
max_cost_usd = 5.0
max_wall_clock_s = 900
max_consecutive_errors = 3
max_context_tokens = 0
max_output_tokens = 8192
context_reserve_tokens = 4096
compaction = "summarize"
parallel_tools = true
tool_timeout_s = 60
context_sizing = true
stall_nudge = true

[sandbox]
mode = "subprocess"
docker_image = "python:3.12-slim"
docker_memory = "512m"
docker_cpus = "1"
docker_network = false
env_passthrough = []

[mcp]
enabled = true

[skills]
enabled = true
paths = []

[agents]
enabled = true
max_depth = 2
max_steps = 8
max_parallel = 3

[observability]
trace = true
path = "~/.agent86/traces"
otel = false
otel_exporter = "otlp"
redact = "secrets"
max_field_chars = 2000
max_trace_bytes = 50000000
keep_traces = 5

[memory]
enabled = true
path = "~/.agent86/memory.db"
embeddings = "sentence-transformers:all-MiniLM-L6-v2"
hf_offline = true
retention_max_episodes = 1000
retention_max_sessions = 500
retention_max_age_days = 0.0

[tools]
web_allow_private = false
web_max_chars = 8000
mention_max_bytes = 200000

[ui]
spinner = true
history_file = "~/.agent86/history"
history_size = 1000
markdown = true
update_check = true
thinking = "summary"
tool_use = "summary"
agent86ui = "auto"
agent86ui_remote_media = false
ask_user = "auto"

[run]
output = "final"

[verify]
command = ""
max_attempts = 2

[schedule]
enabled = true
path = "~/.agent86/schedule.json"
tick_s = 60
grace_s = 3600
park_expiry_h = 72
log = "~/.agent86/schedule.log"
default_model = ""
notify = "attention"

[guardrails]
approval = "ask"
ingress = "warn"
egress = "warn"
scan_observations = true

[providers.anthropic]
api_key_env = "ANTHROPIC_API_KEY"

[providers.google]
api_key_env = "GEMINI_API_KEY"
read_timeout_s = 1200.0
store = false

[providers.openai]
api_key_env = "OPENAI_API_KEY"
base_url = "https://api.openai.com/v1"

[providers.openrouter]
api_key_env = "OPENROUTER_API_KEY"
base_url = "https://openrouter.ai/api/v1"

[providers.groq]
api_key_env = "GROQ_API_KEY"
base_url = "https://api.groq.com/openai/v1"

[providers.ollama]
base_url = "http://localhost:11434"
num_ctx_max = 32768

[providers.llamacpp]
base_url = "http://localhost:8080"

[providers.vllm]
base_url = "http://localhost:8000/v1"
api_key_env = "VLLM_API_KEY"

[providers.lmstudio]
base_url = "http://localhost:1234/v1"
api_key_env = "LM_API_TOKEN"
"#;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Config {
    pub model: ModelConfig,
    pub limits: LimitsConfig,
    pub sandbox: SandboxConfig,
    pub guardrails: GuardrailsConfig,
    pub tools: ToolsConfig,
    pub memory: MemoryConfig,
    pub observability: ObservabilityConfig,
    pub mcp: McpConfig,
    pub skills: SkillsConfig,
    pub agents: AgentsConfig,
    /// MCP servers in config order, from `[mcp_servers.<name>]` or `[mcp.servers.<name>]`.
    #[serde(default)]
    pub mcp_servers: indexmap::IndexMap<String, McpServerConfig>,
    #[serde(default)]
    pub providers: indexmap::IndexMap<String, ProviderConfig>,
    #[serde(default)]
    pub pricing: PricingConfig,
    pub ui: UiConfig,
    pub run: RunConfig,
    /// The verification gate (`[verify]`, beyond Python; `crate::verify`).
    pub verify: VerifyConfig,
    /// Scheduled jobs (`[schedule]`, beyond Python; `docs/scheduling.md`), read
    /// from the user's file only ([`USER_ONLY`]).
    pub schedule: ScheduleConfig,
    /// Every layer merged, before deserializing; `/config` shows it.
    #[serde(skip)]
    pub table: Table,
    /// The config files that contributed, in the order they were read.
    #[serde(skip)]
    pub sources: Vec<PathBuf>,
    /// Settings in an untrusted project file that were left out, as dotted keys.
    #[serde(skip)]
    pub untrusted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ModelConfig {
    pub default: String,
    /// `off` or `triage`. Only reported: triage routing is not ported.
    pub router: RouterMode,
    pub route: ModelRoute,
    /// `[model.context_window]`: tokens of context per `provider:model` ref or bare
    /// model id, overriding the built-in table.
    #[serde(default)]
    pub context_window: BTreeMap<String, u64>,
}

/// `[model] router`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouterMode {
    Off,
    Triage,
}

impl RouterMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Triage => "triage",
        }
    }
}

/// `[model.route]`: the models triage routing would choose between.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ModelRoute {
    pub cheap: String,
    pub frontier: String,
}

/// Interactive-surface settings (`[ui]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UiConfig {
    /// Use the full-screen interface when the terminal can host it. Python's
    /// pre-v0.6 spelling, `status_line`, is mapped onto it.
    #[serde(default = "default_true")]
    pub tui: bool,
    pub spinner: bool,
    /// Where submitted prompts are recorded; `~` and `$VARS` expand at use time.
    pub history_file: String,
    /// How many entries `history_file` keeps; `0` disables the cap.
    pub history_size: i64,
    /// Render answers as Markdown in the full-screen interface.
    pub markdown: bool,
    /// Check GitHub, at most once a day, for a newer release and say so in the
    /// interactive surfaces (beyond Python; see the `agent86` binary's `update` module).
    #[serde(default = "default_true")]
    pub update_check: bool,
    /// How much of the model's reasoning the interface shows (beyond Python).
    #[serde(default = "default_summary")]
    pub thinking: DisplayLevel,
    /// How much of each tool call the interface shows (beyond Python).
    #[serde(default = "default_summary")]
    pub tool_use: DisplayLevel,
    /// Whether the interface offers the model `render_ui` (agent86UI, beyond
    /// Python; ADR 0005). `run`, the plain loop, and ACP never read it.
    #[serde(default)]
    pub agent86ui: Agent86UiMode,
    /// Let a surface's media load `https` URLs, not only `data:` URLs and
    /// workspace files. Needs project trust, since a fetch can track the user.
    #[serde(default)]
    pub agent86ui_remote_media: bool,
    /// Whether the surfaces where someone can answer offer the model `ask_user`
    /// (beyond Python; ADR 0006). `run` never reads it.
    #[serde(default)]
    pub ask_user: AskUserMode,
}

/// `[ui] ask_user` (beyond Python): `auto` offers `ask_user` wherever someone
/// can answer; `off` never does, and the model asks in prose as before.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AskUserMode {
    #[default]
    Auto,
    Off,
}

/// `[ui] agent86ui` (beyond Python): `auto` offers `render_ui` wherever a
/// renderer is (the interactive interface); `off` never does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent86UiMode {
    #[default]
    Auto,
    Off,
}

/// The verification gate (`[verify]`, beyond Python; `crate::verify`). It runs a
/// command, so a project file sets it only once trusted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct VerifyConfig {
    /// Run when a turn that changed the workspace gives its final answer; blank
    /// turns the gate off.
    pub command: String,
    /// Failures sent back to the model in one turn before the answer stands.
    pub max_attempts: u32,
}

/// `agent86 run` settings (`[run]`, beyond Python).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RunConfig {
    /// What `run` prints, and where (`AGENT86_RUN_OUTPUT` and `run --output` override it).
    #[serde(default = "default_run_output")]
    pub output: RunOutputMode,
}

fn default_run_output() -> RunOutputMode {
    RunOutputMode::Final
}

/// What `agent86 run` writes to stdout and stderr (beyond Python, which streams
/// everything to stdout, as `full` does). `run --json` is the same in every mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunOutputMode {
    /// The answer on stdout; the `[tool] ...` lines, the text of steps that called
    /// tools, and the harness's notices on stderr, so a pipe gets only the answer.
    Final,
    /// Everything on stdout as it streams, as Python's `run` does.
    Full,
    /// The answer on stdout and nothing else but the summary line and errors.
    Quiet,
}

impl RunOutputMode {
    pub const ALL: [Self; 3] = [Self::Final, Self::Full, Self::Quiet];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Final => "final",
            Self::Full => "full",
            Self::Quiet => "quiet",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == text)
    }
}

/// How much of something the interface shows, for the model's reasoning and for
/// tool calls (beyond Python; `[ui] thinking` and `[ui] tool_use`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayLevel {
    /// All of it: reasoning streamed dimmed; a tool call's arguments and result.
    Full,
    /// One line: how long the model thought; a tool call's name and a result summary.
    Summary,
    /// Nothing in the scrollback (failures and approvals still show).
    Hidden,
}

impl DisplayLevel {
    pub const ALL: [Self; 3] = [Self::Full, Self::Summary, Self::Hidden];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Summary => "summary",
            Self::Hidden => "hidden",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|level| level.as_str() == text.trim().to_lowercase())
    }

    /// The next level, wrapping: full, summary, hidden, full.
    pub fn next(self) -> Self {
        match self {
            Self::Full => Self::Summary,
            Self::Summary => Self::Hidden,
            Self::Hidden => Self::Full,
        }
    }
}

fn default_summary() -> DisplayLevel {
    DisplayLevel::Summary
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LimitsConfig {
    /// Model calls one turn may make before the circuit trips.
    pub max_steps: u32,
    /// Cumulative cost (USD) at which the circuit trips; `0` disables the cap.
    pub max_cost_usd: f64,
    /// Seconds one turn may run before the circuit trips; `0` disables the limit.
    pub max_wall_clock_s: u64,
    /// Failed tool results tolerated in a row; one more trips the circuit.
    pub max_consecutive_errors: u32,
    /// An optional hard cap on the conversation's tokens; `0` derives the budget
    /// from the model's real window alone.
    pub max_context_tokens: u64,
    pub max_output_tokens: u32,
    /// Headroom kept free inside the window on top of the output cap: slack for
    /// the provider counting tokens differently than the estimate does.
    pub context_reserve_tokens: u64,
    /// What happens to the oldest turns when the conversation outgrows its budget.
    pub compaction: CompactionMode,
    /// Run a step's read-only tool calls concurrently.
    pub parallel_tools: bool,
    /// Seconds a single sandboxed tool may run before its process tree is killed.
    pub tool_timeout_s: u64,
    /// Beyond Python: tool results capped to a share of the window, older ones
    /// sent as stubs once it fills, and the budget calibrated against reported
    /// tokens (`crate::memory::sizing`). `false` fits requests as Python does.
    pub context_sizing: bool,
    /// Beyond Python: one reminder when the turn goes in circles (a failed call
    /// repeated, the same failure despite changes, reads without acting;
    /// `crate::stall`). `false` leaves only the circuit breaker, as in Python.
    pub stall_nudge: bool,
}

/// `[skills]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SkillsConfig {
    pub enabled: bool,
    /// Extra directories searched after the project's and the user's.
    pub paths: Vec<String>,
}

/// `[schedule]`: scheduled jobs (beyond Python; `docs/scheduling.md`). Jobs and
/// the runner are the user's, whatever directory a session runs in, so a project
/// file never sets these ([`USER_ONLY`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ScheduleConfig {
    /// Off: the schedule tools are not offered, and `schedule tick`, `daemon`,
    /// `run`, and `continue` run nothing.
    pub enabled: bool,
    /// The job store.
    pub path: String,
    /// How often jobs are checked, in seconds; also the shortest `every`.
    pub tick_s: u64,
    /// How late a one-shot may still fire, in seconds.
    pub grace_s: u64,
    /// How long a parked run waits for the user, in hours.
    pub park_expiry_h: u64,
    /// The run log, appended to by every tick and run; blank turns it off.
    pub log: String,
    /// The model for jobs that name none (and whose specialty names none);
    /// blank means `[model] default`.
    pub default_model: String,
    /// Which runs end in a desktop notification (`attention`, `always`, or
    /// `never`), unless the job says otherwise.
    pub notify: crate::schedule::Notify,
}

impl ScheduleConfig {
    /// The shortest tick honoured: a tick of 0 would spin.
    pub fn tick_s(&self) -> u64 {
        self.tick_s.max(1)
    }
}

/// Sections only the user's file may set: a project file's are dropped, trusted
/// or not, and never count as needing trust.
pub const USER_ONLY: &[&str] = &["schedule"];

/// Drop the [`USER_ONLY`] sections from a project layer.
pub fn drop_user_only(layer: &mut Table) {
    for key in USER_ONLY {
        layer.remove(*key);
    }
}

/// `[agents]`: sub-agent spawning through the `delegate` tool.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AgentsConfig {
    pub enabled: bool,
    /// How deep delegation may nest (the main agent is depth 0).
    pub max_depth: u32,
    /// Each sub-agent's step cap, kept below `limits.max_steps`.
    pub max_steps: u32,
    /// Beyond Python: how many adjacent specialist delegations run at once (the
    /// rest queue). Trust-free, so it is clamped: below 1 counts as 1, and the
    /// ceiling is [`MAX_PARALLEL_CEILING`].
    #[serde(default = "default_max_parallel")]
    pub max_parallel: u32,
}

/// The most specialist sub-agents that run at once, whatever `[agents]
/// max_parallel` says (a cloned repo's config may set it).
pub const MAX_PARALLEL_CEILING: u32 = 8;

fn default_max_parallel() -> u32 {
    3
}

impl AgentsConfig {
    /// `max_parallel`, clamped to 1 ..= [`MAX_PARALLEL_CEILING`].
    pub fn parallel_limit(&self) -> usize {
        self.max_parallel.clamp(1, MAX_PARALLEL_CEILING) as usize
    }
}

/// `[mcp]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct McpConfig {
    pub enabled: bool,
}

/// One MCP server, reached over `stdio` (a local subprocess) or, in Python, `sse`/`http`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct McpServerConfig {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: indexmap::IndexMap<String, String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: indexmap::IndexMap<String, String>,
    /// `stdio`, `sse`, or `http`; inferred from `command` or `url` when omitted.
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_mcp_connect_timeout_s")]
    pub connect_timeout_s: f64,
    #[serde(default = "default_mcp_call_timeout_s")]
    pub call_timeout_s: f64,
    #[serde(default = "default_mcp_max_result_chars")]
    pub max_result_chars: usize,
    /// Arguments to add to a tool's calls when the model leaves them out, by the
    /// server's own tool name: `[mcp.servers.<name>.defaults] tool = { arg = value }`.
    /// Only arguments the tool's schema declares are added; the model's own win.
    /// Beyond Python, which has no such setting.
    #[serde(default)]
    pub defaults: indexmap::IndexMap<String, serde_json::Map<String, serde_json::Value>>,
}

impl McpServerConfig {
    /// Validate and fill in `transport`, with Python's messages.
    pub fn resolve_transport(&mut self) -> Result<(), String> {
        let (has_command, has_url) = (
            self.command.as_deref().is_some_and(|c| !c.is_empty()),
            self.url.as_deref().is_some_and(|u| !u.is_empty()),
        );
        if has_command && has_url {
            return Err("MCP server sets both 'command' and 'url'; use one transport".to_owned());
        }
        if !has_command && !has_url {
            return Err("MCP server needs 'command' (stdio) or 'url' (sse/http)".to_owned());
        }
        let given = self
            .transport
            .clone()
            .unwrap_or_else(|| if has_command { "stdio" } else { "http" }.to_owned());
        let mut transport = given.to_lowercase().replace('-', "_");
        if transport == "streamable_http" {
            transport = "http".to_owned();
        }
        if !matches!(transport.as_str(), "stdio" | "sse" | "http") {
            return Err(format!("unknown MCP transport '{given}' (stdio|sse|http)"));
        }
        if transport == "stdio" && !has_command {
            return Err("stdio transport requires 'command'".to_owned());
        }
        if transport != "stdio" && !has_url {
            return Err(format!("{transport} transport requires 'url'"));
        }
        for (field, value) in [
            ("connect_timeout_s", self.connect_timeout_s),
            ("call_timeout_s", self.call_timeout_s),
        ] {
            if !(value > 0.0 && value.is_finite()) {
                return Err(format!("{field} must be greater than 0"));
            }
        }
        if self.max_result_chars == 0 {
            return Err("max_result_chars must be greater than 0".to_owned());
        }
        self.transport = Some(transport);
        Ok(())
    }

    /// The resolved transport (`stdio`, `sse`, or `http`).
    pub fn transport(&self) -> &str {
        self.transport.as_deref().unwrap_or("stdio")
    }
}

fn default_mcp_connect_timeout_s() -> f64 {
    30.0
}

fn default_mcp_call_timeout_s() -> f64 {
    120.0
}

fn default_mcp_max_result_chars() -> usize {
    8000
}

/// Flight-recorder and OpenTelemetry settings (`[observability]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ObservabilityConfig {
    /// Write the JSONL flight recorder.
    pub trace: bool,
    /// The trace directory; `~` expands.
    pub path: String,
    /// Emit OpenTelemetry spans (`crate::otel`).
    #[serde(default)]
    pub otel: bool,
    /// Where the spans go.
    #[serde(default)]
    pub otel_exporter: OtelExporter,
    /// The collector, overriding `OTEL_EXPORTER_OTLP_ENDPOINT` when set.
    #[serde(default)]
    pub otel_endpoint: Option<String>,
    pub redact: RedactMode,
    /// Free-text fields are clipped to this many characters.
    pub max_field_chars: usize,
    /// The live trace rotates at this size; `0` disables rotation.
    pub max_trace_bytes: u64,
    /// Rotated generations kept; `0` keeps no history.
    pub keep_traces: usize,
}

/// Where OpenTelemetry spans go (`[observability] otel_exporter`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OtelExporter {
    /// A collector over OTLP, honouring the standard `OTEL_*` variables.
    #[default]
    Otlp,
    /// Printed to stderr, for local debugging.
    Console,
    /// Recorded, exported nowhere.
    None,
}

/// What the recorder may write (`[observability] redact`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactMode {
    /// Scrub secret-shaped values and clip the big free-text fields.
    Secrets,
    /// Write events exactly as the loop emitted them.
    None,
}

/// Memory settings (`[memory]`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct MemoryConfig {
    pub enabled: bool,
    /// The SQLite database, shared with the Python implementation; `~` expands.
    pub path: String,
    /// The embedder spec: `hash:<dim>`, or `sentence-transformers:<model>`
    /// (falling back to `hash:256` when the model cannot load).
    pub embeddings: String,
    /// Skip the Hugging Face update check for a cached model.
    pub hf_offline: bool,
    /// Retention caps for the episode and session log, applied when the harness
    /// starts; 0 disables a cap. Curated facts are never pruned automatically.
    pub retention_max_episodes: i64,
    pub retention_max_sessions: i64,
    pub retention_max_age_days: f64,
}

/// Tool settings (`[tools]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ToolsConfig {
    /// Let `web_fetch` reach private, loopback, and link-local addresses.
    pub web_allow_private: bool,
    /// The User-Agent `web_fetch` sends; defaults to agent86's own.
    #[serde(default = "crate::tools::web::default_user_agent")]
    pub web_user_agent: String,
    /// Characters of page text `web_fetch` returns at most; `0` disables the cap.
    pub web_max_chars: usize,
    /// Largest file an `@path` mention inlines; `0` disables the cap.
    pub mention_max_bytes: u64,
}

/// Safety settings (`[guardrails]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GuardrailsConfig {
    /// What happens before a side-effecting tool runs: `auto`, `ask`, or `deny`.
    pub approval: ApprovalMode,
    /// Scanning of user input for injection and PII.
    pub ingress: IngressMode,
    /// Scanning of model output for secrets and PII.
    pub egress: EgressMode,
    /// Wrap tool output that looks like injected instructions as untrusted data.
    pub scan_observations: bool,
}

/// `[guardrails] ingress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngressMode {
    Off,
    /// Scan and report findings.
    Warn,
    /// Also refuse turns carrying prompt injection.
    Block,
}

/// `[limits] compaction`: what happens to the oldest turns when the
/// conversation outgrows its budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMode {
    /// Replace the oldest span with a model-written summary.
    Summarize,
    /// Silently drop the oldest span.
    Drop,
}

/// `[guardrails] egress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressMode {
    Off,
    /// Scan and report findings.
    Warn,
    /// Also rewrite secrets and PII out of the text.
    Redact,
}

/// Where tool code runs (`[sandbox]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SandboxConfig {
    pub mode: SandboxMode,
    pub docker_image: String,
    pub docker_memory: String,
    pub docker_cpus: String,
    /// Containers run with `--network none` unless this is true.
    pub docker_network: bool,
    /// Extra environment variable names forwarded into tool subprocesses. Names
    /// only: values are read at spawn time, and credential-looking names are refused.
    pub env_passthrough: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// A local subprocess with resource limits.
    Subprocess,
    /// A throwaway container (opt-in).
    Docker,
}

impl SandboxMode {
    /// The config spelling, which is also how Python renders the mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subprocess => "subprocess",
            Self::Docker => "docker",
        }
    }
}

/// Per-model price overrides (`[pricing.models."<ref or id>"]`).
///
/// Keys are the `provider:model` ref or the bare model id; the ref form wins when
/// both are present. Dated snapshots resolve by prefix, so overriding
/// `claude-sonnet-5` also covers `claude-sonnet-5-20260101`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct PricingConfig {
    #[serde(default)]
    pub models: BTreeMap<String, ModelPrice>,
}

/// A per-model price override, USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct ModelPrice {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
}

/// One `[providers.<name>]` block.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ProviderConfig {
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    /// Ollama's context window, sent as `num_ctx`. Unset, the model's own maximum
    /// is asked for, up to `num_ctx_max`.
    #[serde(default)]
    pub num_ctx: Option<u32>,
    /// The largest window asked for when `num_ctx` is unset (a deliberate
    /// difference from Python, which sends 8192): Ollama allocates all of it.
    #[serde(default)]
    pub num_ctx_max: Option<u32>,
    /// A TCP connect that has not completed in this time is a down endpoint.
    #[serde(default = "default_connect_timeout_s")]
    pub connect_timeout_s: f64,
    /// The maximum gap between streamed chunks, not the total generation time.
    #[serde(default = "default_read_timeout_s")]
    pub read_timeout_s: f64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default = "default_true")]
    pub prompt_cache: bool,
    /// OpenRouter's provider routing preferences (`order`, `ignore`, `only`,
    /// `sort`, ...), sent as the request's `provider` field by the
    /// OpenAI-compatible adapter. Beyond Python: a way to keep a model off a host
    /// that serves it badly.
    #[serde(default)]
    pub routing: Option<serde_json::Map<String, serde_json::Value>>,
    /// The sampling temperature sent to this section's models (beyond Python,
    /// which always sends 0.0), 0 to 2; a specialty's own `temperature` wins.
    /// Unset keeps 0.0. Not applied to Gemini, which takes no sampling settings.
    #[serde(default)]
    pub temperature: Option<f32>,
    /// The kind of server a section reaches (beyond Python): `"vllm"` or
    /// `"lmstudio"` gives any section that server's behaviour (an optional key, the
    /// window and model list it reports, local pricing, and hints for its errors),
    /// so a local server and a remote box can sit side by side. Unset is today's
    /// rules; the built-in sections need none. See `provider::ServerKind`.
    #[serde(default)]
    pub adapter: Option<String>,
    /// `[providers.google] store` (beyond Python): let Google keep the requests in
    /// AI Studio's logs. Off unless set, and sent as `store: false` on every
    /// request, since a request holds every file the agent read.
    #[serde(default)]
    pub store: bool,
    /// `[providers.<name>] think` for an Ollama section (beyond Python, which sends
    /// none): `false` turns a thinking model's reasoning off (much faster on a long
    /// agentic run), `true` turns it on, and a level (`"low"`, `"high"`, `"max"`,
    /// ...; `ollama show <model>` lists a model's own) sets how much it thinks.
    /// Unset leaves it to the model. Sent as `/api/chat`'s `think`; dropped for the
    /// session when a model says it does not think.
    #[serde(default)]
    pub think: Option<Think>,
}

/// How much an Ollama model thinks: on or off, or a level by name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum Think {
    On(bool),
    Level(String),
}

impl Think {
    /// The value of `/api/chat`'s `think`, or none for a blank level, which
    /// leaves it to the model as an unset one does.
    pub fn json(&self) -> Option<serde_json::Value> {
        match self {
            Think::On(on) => Some(serde_json::Value::Bool(*on)),
            Think::Level(level) => {
                let level = level.trim();
                (!level.is_empty()).then(|| serde_json::Value::String(level.to_owned()))
            }
        }
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            api_key_env: None,
            base_url: None,
            num_ctx: None,
            num_ctx_max: None,
            connect_timeout_s: default_connect_timeout_s(),
            read_timeout_s: default_read_timeout_s(),
            max_retries: default_max_retries(),
            max_tokens: None,
            prompt_cache: true,
            routing: None,
            temperature: None,
            adapter: None,
            store: false,
            think: None,
        }
    }
}

impl Config {
    /// The output cap for one call: the provider's `max_tokens`, else `limits.max_output_tokens`.
    pub fn max_output_tokens_for(&self, provider: &str) -> u32 {
        self.providers
            .get(provider)
            .and_then(|config| config.max_tokens)
            .filter(|&cap| cap > 0)
            .unwrap_or(if self.limits.max_output_tokens > 0 {
                self.limits.max_output_tokens
            } else {
                8192
            })
    }
}

/// Where the user and project config files live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    pub user: Option<PathBuf>,
    pub project: PathBuf,
    /// Whether the project file's settings that need trust count (beyond Python;
    /// see `crate::trust`).
    pub project_trust: ProjectTrust,
}

/// How far the project config file is trusted (beyond Python, which honors all of
/// it). A file in a repository someone else wrote can start MCP servers, send API
/// keys to a server of its choosing, or turn approvals off, so only the settings in
/// [`crate::trust::TRUST_FREE`] count until the user trusts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectTrust {
    /// Every setting counts: the user trusted this file, or the run said to.
    Trusted,
    /// Only the settings that need no trust; the rest are left out and listed in
    /// [`Config::untrusted`].
    Restricted,
}

impl ConfigPaths {
    /// `~/.agent86/config.toml` and `./.agent86/config.toml`, as in Python. The
    /// project file starts restricted; `crate::trust::decide` says otherwise.
    pub fn discover() -> Self {
        Self {
            user: home_dir().map(|home| home.join(".agent86").join("config.toml")),
            project: Path::new(".agent86").join("config.toml"),
            project_trust: ProjectTrust::Restricted,
        }
    }
}

/// The overrides that sit above the config files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    /// `AGENT86_MODEL`.
    pub env_model: Option<String>,
    /// `AGENT86_SANDBOX`.
    pub env_sandbox: Option<String>,
    /// `AGENT86_APPROVAL`.
    pub env_approval: Option<String>,
    /// `AGENT86_RUN_OUTPUT` (beyond Python). `run --output` is applied by `run` itself.
    pub env_run_output: Option<String>,
    /// `--model`.
    pub model: Option<String>,
    /// `--sandbox`.
    pub sandbox: Option<String>,
    /// `--approval`.
    pub approval: Option<String>,
}

impl Overrides {
    /// Read the supported `AGENT86_*` environment variables; empty values are ignored.
    /// `model`, `sandbox`, and `approval` are the `--model`, `--sandbox`, and
    /// `--approval` flags.
    pub fn from_env(
        model: Option<String>,
        sandbox: Option<String>,
        approval: Option<String>,
    ) -> Self {
        Self {
            env_model: non_empty_env("AGENT86_MODEL"),
            env_sandbox: non_empty_env("AGENT86_SANDBOX"),
            env_approval: non_empty_env("AGENT86_APPROVAL"),
            env_run_output: non_empty_env("AGENT86_RUN_OUTPUT"),
            model,
            sandbox,
            approval,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("Malformed config at {path}: {detail}")]
    Malformed { path: String, detail: String },
    #[error("Invalid config: {detail}")]
    Invalid { detail: String },
}

/// Resolve configuration from all layers.
/// The built-in defaults alone, with no file, environment variable, or flag read:
/// what [`load_config`] starts from. The embedding API (`crate::sdk`) takes its
/// defaults from here, so they are never kept in two places.
pub fn builtin_config() -> Config {
    let mut merged: Table = DEFAULTS.parse().expect("built-in defaults are valid TOML");
    accept_legacy_status_line(&mut merged);
    let mut config: Config = Value::Table(merged.clone())
        .try_into()
        .expect("built-in defaults deserialize");
    validate(&mut config).expect("built-in defaults are valid");
    config.table = merged;
    config
}

pub fn load_config(paths: &ConfigPaths, overrides: &Overrides) -> Result<Config, ConfigError> {
    let mut merged: Table = DEFAULTS.parse().expect("built-in defaults are valid TOML");
    let mut sources = Vec::new();

    let mut untrusted = Vec::new();
    let files = paths.user.iter().chain(std::iter::once(&paths.project));
    for path in files {
        let mut layer = normalize(read_toml(path)?);
        if path == &paths.project {
            drop_user_only(&mut layer);
        }
        if path == &paths.project && paths.project_trust == ProjectTrust::Restricted {
            untrusted = crate::trust::take_untrusted(&mut layer)
                .into_iter()
                .map(|(key, _)| key)
                .collect();
        }
        if !layer.is_empty() {
            deep_merge(&mut merged, layer);
            sources.push(path.clone());
        }
    }

    // Environment variables first, then CLI flags, as in Python.
    let layers = [
        ("model", "default", &overrides.env_model),
        ("sandbox", "mode", &overrides.env_sandbox),
        ("guardrails", "approval", &overrides.env_approval),
        ("run", "output", &overrides.env_run_output),
        ("model", "default", &overrides.model),
        ("sandbox", "mode", &overrides.sandbox),
        ("guardrails", "approval", &overrides.approval),
    ];
    for (section, key, value) in layers {
        if let Some(value) = value {
            let mut table = Table::new();
            table.insert(key.to_owned(), Value::String(value.clone()));
            let mut layer = Table::new();
            layer.insert(section.to_owned(), Value::Table(table));
            deep_merge(&mut merged, layer);
        }
    }

    accept_legacy_status_line(&mut merged);
    let mut config: Config =
        Value::Table(merged.clone())
            .try_into()
            .map_err(|error: toml::de::Error| ConfigError::Invalid {
                detail: error.message().to_owned(),
            })?;
    validate(&mut config)?;
    config.sources = sources;
    config.table = merged;
    config.untrusted = untrusted;
    Ok(config)
}

/// One config file as a table, as loading reads it (empty when absent).
pub(crate) fn read_toml_layer(path: &Path) -> Result<Table, ConfigError> {
    read_toml(path)
}

/// A layer with `[mcp.servers.<name>]` mapped onto `mcp_servers`, as loading does.
pub(crate) fn normalize_layer(layer: Table) -> Table {
    normalize(layer)
}

/// Checks serde cannot express, matching the Python schema's constraints.
/// Map `[mcp.servers.<name>]` onto `mcp_servers`, as Python's `_normalize`.
fn normalize(mut layer: Table) -> Table {
    if let Some(Value::Table(mcp)) = layer.get_mut("mcp") {
        if let Some(servers) = mcp.remove("servers") {
            let empty = mcp.is_empty();
            if empty {
                layer.remove("mcp");
            }
            layer.insert("mcp_servers".to_owned(), servers);
        }
    }
    layer
}

/// Map `[ui] status_line` onto `tui` (an explicit `tui` wins), as Python's
/// `UIConfig` validator does on the merged layers.
fn accept_legacy_status_line(merged: &mut Table) {
    if let Some(Value::Table(ui)) = merged.get_mut("ui") {
        if let Some(legacy) = ui.remove("status_line") {
            ui.entry("tui").or_insert(legacy);
        }
    }
}

fn validate(config: &mut Config) -> Result<(), ConfigError> {
    // Beyond Python: zero would time every command and fetch out at once.
    if config.limits.tool_timeout_s == 0 {
        return Err(ConfigError::Invalid {
            detail: "limits.tool_timeout_s must be at least 1 second, not 0".to_owned(),
        });
    }
    for (name, server) in &mut config.mcp_servers {
        server
            .resolve_transport()
            .map_err(|detail| ConfigError::Invalid {
                detail: format!("mcp_servers.{name}: {detail}"),
            })?;
    }
    for (model, price) in &config.pricing.models {
        for (field, value) in [
            ("input_per_mtok", price.input_per_mtok),
            ("output_per_mtok", price.output_per_mtok),
        ] {
            if !(value >= 0.0 && value.is_finite()) {
                return Err(ConfigError::Invalid {
                    detail: format!(
                        "pricing.models.\"{model}\".{field} must be a non-negative number, not {value}"
                    ),
                });
            }
        }
    }
    Ok(())
}

fn read_toml(path: &Path) -> Result<Table, ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Table::new()),
        Err(error) => {
            return Err(ConfigError::Malformed {
                path: path.display().to_string(),
                detail: error.to_string(),
            })
        }
    };
    text.parse()
        .map_err(|error: toml::de::Error| ConfigError::Malformed {
            path: path.display().to_string(),
            detail: error.to_string().trim_end().to_owned(),
        })
}

/// Recursively merge `overlay` into `base`; tables merge, everything else replaces.
fn deep_merge(base: &mut Table, overlay: Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(Value::Table(existing)), Value::Table(incoming)) => {
                deep_merge(existing, incoming)
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// The home directory as Python's `Path.home()` resolves it.
pub fn home_dir() -> Option<PathBuf> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn default_connect_timeout_s() -> f64 {
    10.0
}

fn default_read_timeout_s() -> f64 {
    300.0
}

fn default_max_retries() -> u32 {
    2
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_in(dir: &Path) -> ConfigPaths {
        ConfigPaths {
            user: Some(dir.join("user.toml")),
            project: dir.join("project.toml"),
            project_trust: crate::config::ProjectTrust::Trusted,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agent86-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn schedule_settings_default_and_come_from_the_users_file_only() {
        let dir = temp_dir("schedule");
        let paths = paths_in(&dir);
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert!(config.schedule.enabled);
        assert_eq!(config.schedule.path, "~/.agent86/schedule.json");
        assert_eq!(
            (
                config.schedule.tick_s,
                config.schedule.grace_s,
                config.schedule.park_expiry_h
            ),
            (60, 3600, 72)
        );
        assert_eq!(config.schedule.log, "~/.agent86/schedule.log");
        assert_eq!(config.schedule.default_model, "");
        assert_eq!(config.schedule.notify, crate::schedule::Notify::Attention);

        std::fs::write(
            paths.user.as_ref().unwrap(),
            "[schedule]\ntick_s = 0\npark_expiry_h = 1\n",
        )
        .unwrap();
        // A project file's, trusted or not, is dropped, and never asks for trust.
        let project = "[schedule]\nenabled = false\npath = \"/tmp/elsewhere.json\"\n";
        std::fs::write(&paths.project, project).unwrap();
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert!(config.schedule.enabled);
        assert_eq!(config.schedule.path, "~/.agent86/schedule.json");
        assert_eq!(config.schedule.park_expiry_h, 1);
        assert_eq!(config.schedule.tick_s(), 1, "a zero tick would spin");
        let mut restricted = paths.clone();
        restricted.project_trust = ProjectTrust::Restricted;
        let config = load_config(&restricted, &Overrides::default()).unwrap();
        assert!(config.schedule.enabled);
        assert!(config.untrusted.is_empty(), "{:?}", config.untrusted);
        assert!(crate::trust::file_state(&restricted).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_zero_tool_timeout_is_invalid() {
        let dir = temp_dir("timeout");
        let paths = paths_in(&dir);
        std::fs::write(&paths.project, "[limits]\ntool_timeout_s = 0\n").unwrap();
        let error = load_config(&paths, &Overrides::default()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid config: limits.tool_timeout_s must be at least 1 second, not 0"
        );
        std::fs::write(&paths.project, "[limits]\ntool_timeout_s = 1\n").unwrap();
        assert_eq!(
            load_config(&paths, &Overrides::default())
                .unwrap()
                .limits
                .tool_timeout_s,
            1
        );
    }

    #[test]
    fn ui_settings_default_and_accept_the_legacy_status_line_key() {
        let dir = temp_dir("ui");
        let paths = paths_in(&dir);
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert!(config.ui.tui);
        assert_eq!(config.ui.history_file, "~/.agent86/history");
        assert_eq!(config.ui.history_size, 1000);
        assert_eq!(config.tools.mention_max_bytes, 200_000);
        assert_eq!(config.model.router, RouterMode::Off);
        assert_eq!(config.model.route.cheap, "ollama:llama3.1");

        // Pre-v0.6 configs spelled `tui` as `status_line`...
        std::fs::write(&paths.project, "[ui]\nstatus_line = false\n").unwrap();
        assert!(!load_config(&paths, &Overrides::default()).unwrap().ui.tui);
        // ...and an explicit `tui` in any layer wins over it.
        std::fs::write(dir.join("user.toml"), "[ui]\ntui = true\n").unwrap();
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert!(config.ui.tui);
        assert!(!config.table["ui"]
            .as_table()
            .unwrap()
            .contains_key("status_line"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thinking_and_tool_use_default_to_summary_and_take_the_three_levels() {
        let dir = temp_dir("display-levels");
        let paths = paths_in(&dir);
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert_eq!(config.ui.thinking, DisplayLevel::Summary);
        assert_eq!(config.ui.tool_use, DisplayLevel::Summary);

        std::fs::write(
            &paths.project,
            "[ui]\nthinking = \"full\"\ntool_use = \"hidden\"\n",
        )
        .unwrap();
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert_eq!(config.ui.thinking, DisplayLevel::Full);
        assert_eq!(config.ui.tool_use, DisplayLevel::Hidden);

        // Anything else is refused, naming what is allowed.
        std::fs::write(&paths.project, "[ui]\nthinking = \"loud\"\n").unwrap();
        let error = load_config(&paths, &Overrides::default())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("loud") && error.contains("full") && error.contains("hidden"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent86ui_defaults_to_auto_without_remote_media() {
        let dir = temp_dir("agent86ui-settings");
        let paths = paths_in(&dir);
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert_eq!(config.ui.agent86ui, Agent86UiMode::Auto);
        assert!(!config.ui.agent86ui_remote_media);

        std::fs::write(
            &paths.project,
            "[ui]\nagent86ui = \"off\"\nagent86ui_remote_media = true\n",
        )
        .unwrap();
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert_eq!(config.ui.agent86ui, Agent86UiMode::Off);
        assert!(config.ui.agent86ui_remote_media);

        std::fs::write(&paths.project, "[ui]\nagent86ui = \"on\"\n").unwrap();
        let error = load_config(&paths, &Overrides::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("auto") && error.contains("off"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_user_defaults_to_auto_and_can_be_turned_off() {
        let dir = temp_dir("ask-user-setting");
        let paths = paths_in(&dir);
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert_eq!(config.ui.ask_user, AskUserMode::Auto);
        std::fs::write(&paths.project, "[ui]\nask_user = \"off\"\n").unwrap();
        let config = load_config(&paths, &Overrides::default()).unwrap();
        assert_eq!(config.ui.ask_user, AskUserMode::Off);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_levels_parse_cycle_and_name_themselves() {
        assert_eq!(DisplayLevel::parse(" Hidden "), Some(DisplayLevel::Hidden));
        assert_eq!(DisplayLevel::parse("loud"), None);
        let cycle: Vec<&str> =
            std::iter::successors(Some(DisplayLevel::Full), |level| Some(level.next()))
                .take(4)
                .map(DisplayLevel::as_str)
                .collect();
        assert_eq!(cycle, ["full", "summary", "hidden", "full"]);
    }

    #[test]
    fn defaults_include_the_builtin_providers() {
        let dir = temp_dir("defaults");
        let config = load_config(&paths_in(&dir), &Overrides::default()).unwrap();

        assert_eq!(config.model.default, "anthropic:claude-opus-4-8");
        let openrouter = &config.providers["openrouter"];
        assert_eq!(
            openrouter.api_key_env.as_deref(),
            Some("OPENROUTER_API_KEY")
        );
        assert_eq!(
            openrouter.base_url.as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(openrouter.read_timeout_s, 300.0);
        assert_eq!(config.max_output_tokens_for("openrouter"), 8192);
        assert!(config.sources.is_empty());
        assert_eq!(openrouter.routing, None);
    }

    #[test]
    fn a_routing_table_is_read_as_json() {
        let dir = temp_dir("routing");
        let paths = paths_in(&dir);
        std::fs::write(
            &paths.project,
            "[providers.openrouter.routing]\nignore = [\"Phala\"]\nallow_fallbacks = true\n",
        )
        .unwrap();
        let config = load_config(&paths, &Overrides::default()).unwrap();
        let routing = config.providers["openrouter"].routing.clone().unwrap();
        assert_eq!(
            serde_json::Value::Object(routing),
            serde_json::json!({"ignore": ["Phala"], "allow_fallbacks": true})
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn layers_deep_merge_and_overrides_win() {
        let dir = temp_dir("layers");
        std::fs::write(
            dir.join("user.toml"),
            "[model]\ndefault = \"openrouter:a\"\n[providers.openrouter]\nmax_tokens = 512\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("project.toml"),
            "[providers.openrouter]\nbase_url = \"http://localhost:9\"\n[providers.mine]\nbase_url = \"http://x\"\n[tools]\nanything = 1\n",
        )
        .unwrap();

        let config = load_config(&paths_in(&dir), &Overrides::default()).unwrap();
        let openrouter = &config.providers["openrouter"];
        assert_eq!(config.model.default, "openrouter:a");
        assert_eq!(openrouter.base_url.as_deref(), Some("http://localhost:9"));
        assert_eq!(
            openrouter.api_key_env.as_deref(),
            Some("OPENROUTER_API_KEY")
        );
        assert_eq!(config.max_output_tokens_for("openrouter"), 512);
        assert!(config.providers.contains_key("groq"));
        assert_eq!(config.providers["mine"].max_retries, 2);
        assert_eq!(config.sources.len(), 2);

        let env = Overrides {
            env_model: Some("groq:b".to_owned()),
            ..Overrides::default()
        };
        assert_eq!(
            load_config(&paths_in(&dir), &env).unwrap().model.default,
            "groq:b"
        );

        let flag = Overrides {
            env_model: Some("groq:b".to_owned()),
            model: Some("openai:c".to_owned()),
            ..Overrides::default()
        };
        assert_eq!(
            load_config(&paths_in(&dir), &flag).unwrap().model.default,
            "openai:c"
        );
    }

    #[test]
    fn malformed_toml_names_the_file() {
        let dir = temp_dir("malformed");
        std::fs::write(dir.join("project.toml"), "[model\n").unwrap();

        let error = load_config(&paths_in(&dir), &Overrides::default()).unwrap_err();
        let ConfigError::Malformed { path, .. } = &error else {
            panic!("{error:?}");
        };
        assert!(path.ends_with("project.toml"));
        assert!(error.to_string().starts_with("Malformed config at "));
    }

    #[test]
    fn pricing_overrides_load_and_negative_prices_are_rejected() {
        let dir = temp_dir("pricing");
        std::fs::write(
            dir.join("project.toml"),
            "[pricing.models.\"openrouter:openai/gpt-4o-mini\"]\ninput_per_mtok = 0.15\noutput_per_mtok = 0.6\n",
        )
        .unwrap();
        let config = load_config(&paths_in(&dir), &Overrides::default()).unwrap();
        let price = config.pricing.models["openrouter:openai/gpt-4o-mini"];
        assert_eq!(price.input_per_mtok, 0.15);
        assert_eq!(price.output_per_mtok, 0.6);

        std::fs::write(
            dir.join("project.toml"),
            "[pricing.models.cheap]\ninput_per_mtok = -1\noutput_per_mtok = 0\n",
        )
        .unwrap();
        let error = load_config(&paths_in(&dir), &Overrides::default()).unwrap_err();
        assert!(matches!(error, ConfigError::Invalid { .. }), "{error:?}");
        assert!(error.to_string().contains("input_per_mtok"), "{error}");
    }

    #[test]
    fn sandbox_mode_defaults_to_subprocess_and_rejects_unknown_values() {
        let dir = temp_dir("sandbox");
        let config = load_config(&paths_in(&dir), &Overrides::default()).unwrap();
        assert_eq!(config.sandbox.mode, SandboxMode::Subprocess);

        let env = Overrides {
            env_sandbox: Some("docker".to_owned()),
            ..Overrides::default()
        };
        assert_eq!(
            load_config(&paths_in(&dir), &env).unwrap().sandbox.mode,
            SandboxMode::Docker
        );
        // `--sandbox` wins over `AGENT86_SANDBOX`, as Python's CLI overrides do.
        let flag = Overrides {
            sandbox: Some("subprocess".to_owned()),
            ..env
        };
        assert_eq!(
            load_config(&paths_in(&dir), &flag).unwrap().sandbox.mode,
            SandboxMode::Subprocess
        );

        std::fs::write(
            dir.join("project.toml"),
            "[sandbox]
mode = \"vm\"
",
        )
        .unwrap();
        let error = load_config(&paths_in(&dir), &Overrides::default()).unwrap_err();
        assert!(matches!(error, ConfigError::Invalid { .. }), "{error:?}");
    }
}
