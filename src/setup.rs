//! Building everything a turn needs from the configuration, shared by
//! `agent86 run` and the REPL, as Python builds one `Harness(config)` for both.

use crate::agent::Harness;
use crate::approval::{ApprovalGate, ApprovalPrompt};
use crate::config::{Config, ConfigPaths, RouterMode};
use crate::guardrails::Guardrails;
use crate::limits::output_setting;
use crate::mcp::McpManager;
use crate::memory::embeddings::build_embedder;
use crate::observability::Recorder;
use crate::prompt::build_system_prompt;
use crate::provider::capabilities::{context_window_with, ollama_num_ctx};
use crate::provider::remote_windows::{cache_path, discover_context_window, ollama_context_window};
use crate::provider::{provider_for_ref, Provider};
use crate::router::{RoutedModel, Router};
use crate::secrets::OsKeyring;
use crate::session::{expand_home, SessionStore};
use crate::skills::{discover_skills, skill_roots};
use crate::tools::sandbox::build_executor;
use crate::tools::web::WebSettings;
use crate::tools::{default_registry, ToolContext};
use crate::types::ModelRef;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// What to do next when a model cannot be built: a bad ref, an unknown provider, a missing key.
pub const MODEL_HELP: &str = "Run `agent86 models` to see the configured providers and which \
                              of them has a key, then pick one with `--model provider:model`.";

/// The plain loop's version, when the session cannot start, as Python's `run_repl`.
pub const REPL_MODEL_HELP: &str = "`agent86 models` lists the configured providers and which \
                                   of them has a key; `agent86 --model provider:model` picks \
                                   another. Then retry.";

/// The provider for a `provider:model` ref, with the parsed ref.
///
/// An Ollama model is asked for the window [`model_context_window`] reports
/// ([`ollama_num_ctx`]), so the request and the status line agree.
pub fn build_provider(
    config: &Config,
    reference: &str,
) -> Result<(Box<dyn Provider>, ModelRef), String> {
    let reference = ModelRef::parse(reference).map_err(|error| error.to_string())?;
    let provider = if reference.provider == "ollama" {
        let num_ctx = ollama_num_ctx(config.providers.get("ollama"), || {
            ollama_context_window("ollama", &reference.model, config)
        });
        let mut config = config.clone();
        config
            .providers
            .entry("ollama".to_owned())
            .or_default()
            .num_ctx = Some(num_ctx);
        provider_for_ref(&reference, &config)
    } else {
        provider_for_ref(&reference, config)
    }
    .map_err(|error| error.to_string())?;
    Ok((provider, reference))
}

/// Why the harness could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupError {
    /// The model could not be built; [`MODEL_HELP`] says what to do.
    Model(String),
    /// The workspace (the current directory) could not be opened.
    Workspace(String),
}

/// A built harness and what came with it.
pub struct Assembly {
    pub harness: Harness,
    /// The model's `provider:model` ref, which usage is priced under.
    pub model_ref: ModelRef,
    /// The session store, or `None` when memory is off or could not be opened.
    pub store: Option<SessionStore>,
    /// Why memory is unavailable or degraded (an embedder fallback), as Python's
    /// `memory_note`.
    pub memory_note: Option<String>,
    /// Why the configured sandbox was replaced, as Python's `sandbox_note`.
    pub sandbox_note: Option<String>,
    /// The names of the secrets remembered for this project and loaded into the
    /// vault (beyond Python); never values.
    pub remembered_secrets: Vec<String>,
}

/// Build the harness for `config.model.default`, jailed to the current directory,
/// with the MCP servers started and `prompt` asking for approvals.
///
/// A terminal (`prompt` is set) gets the OS keyring for secrets the user chose to
/// remember for the project; with none (piped input, CI) the keyring is never
/// touched, so those runs read and write nothing there.
pub fn assemble(config: &Config, prompt: Option<ApprovalPrompt>) -> Result<Assembly, SetupError> {
    let keyring = prompt
        .is_some()
        .then(|| Arc::new(crate::secrets::OsKeyring) as crate::secrets::SharedStore);
    assemble_with(config, prompt, keyring)
}

/// [`assemble`] with the store for remembered secrets given: tests pass a fake,
/// and never the real keyring.
pub fn assemble_with(
    config: &Config,
    prompt: Option<ApprovalPrompt>,
    secret_store: Option<crate::secrets::SharedStore>,
) -> Result<Assembly, SetupError> {
    // Tools are jailed to the directory `agent86` runs in, as in Python.
    let workspace = std::env::current_dir()
        .map_err(|error| SetupError::Workspace(format!("could not open the workspace: {error}")))?;
    let mut assembly = assemble_in(config, &workspace, prompt, secret_store)?;
    offer_schedule(&mut assembly.harness, config);
    Ok(assembly)
}

/// Offer the schedule tools on the user's job store (beyond Python;
/// `docs/scheduling.md`): for the surfaces where a user works (`run`, the
/// terminal and plain loop, ACP), never for a job run, which assembles through
/// [`assemble_in`] alone so that a job cannot make jobs. Nothing is offered with
/// `[schedule] enabled = false`, or with no home directory.
pub fn offer_schedule(harness: &mut Harness, config: &Config) {
    if !config.schedule.enabled {
        return;
    }
    let Some(home) = crate::config::home_dir() else {
        return;
    };
    // `[schedule]` and `[observability]` as the runner reads them.
    let runner = crate::schedule_run::Runner::with_config(&home, config);
    let recorder = Arc::new(
        Recorder::from_config(&config.observability).with_secrets(harness.context.secrets.clone()),
    );
    if let Err(error) = harness.attach_schedule(
        runner.store,
        Some(home.join(".agent86").join("config.toml")),
        config.schedule.tick_s(),
        Some(recorder),
    ) {
        eprintln!("schedule: {error}");
    }
}

/// [`assemble_with`] jailed to `workspace` instead of the current directory: an
/// ACP client names each session's working directory (beyond Python). The config
/// is the one the process started with, not one read from `workspace`.
pub fn assemble_in(
    config: &Config,
    workspace: &Path,
    prompt: Option<ApprovalPrompt>,
    secret_store: Option<crate::secrets::SharedStore>,
) -> Result<Assembly, SetupError> {
    let (provider, model_ref) =
        build_provider(config, &config.model.default).map_err(SetupError::Model)?;

    let mut context = ToolContext::new(workspace)
        .map_err(|error| SetupError::Workspace(format!("could not open the workspace: {error}")))?;
    context.policy.timeout = Duration::from_secs(config.limits.tool_timeout_s);
    context.policy.env_passthrough = config.sandbox.env_passthrough.clone();
    context.web = WebSettings {
        allow_private: config.tools.web_allow_private,
        user_agent: config.tools.web_user_agent.clone(),
        max_chars: config.tools.web_max_chars,
    };
    let (executor, sandbox_note) = build_executor(&config.sandbox);
    context.executor = executor;

    // Sessions, episodes, and facts live in the memory database; if it cannot be
    // opened, run statelessly.
    let (store, memory_note) = open_memory(config);
    let recorder =
        Recorder::from_config(&config.observability).with_secrets(context.secrets.clone());
    if let Some(store) = &store {
        enforce_retention(config, store, &recorder);
    }
    context.memory = store.clone();

    // Skills come from the workspace and the home directory; their folders join the
    // jail so the files a skill bundles can be read.
    let workspace = crate::tools::plain_path(context.policy.workspace());
    let home = crate::config::home_dir();
    let skills = Arc::new(discover_skills(config, &workspace, home.as_deref()));
    context
        .policy
        .allow(skill_roots(config, &workspace, home.as_deref()));
    context.skills = Arc::clone(&skills);
    // Beyond Python: the specialist sub-agents, from the built-ins, the user's
    // directory, and this workspace (the editor's project, for an ACP session).
    if config.agents.enabled {
        context.specialties = Arc::new(crate::agents_def::discover(&workspace, home.as_deref()));
    }
    // Beyond Python: the user's own agent86 directory (config, trusted projects,
    // memory, traces) and skills are agent86's own files wherever the workspace is,
    // including when it is that directory.
    if let Some(home) = &home {
        context
            .policy
            .guard([home.join(".agent86"), home.join(".claude").join("skills")]);
    }

    // Secrets are asked for where approvals are: at a terminal, hidden. With nobody
    // there, `request_secret` is not offered at all (the interface installs its own
    // panel over this prompt).
    let interactive = prompt.is_some();
    if interactive {
        context
            .secrets
            .set_prompt(Some(Box::new(crate::keys::terminal_secret_prompt)));
    }
    // Secrets remembered for this project are loaded now, so the system message
    // lists them and the tools can use them from the first turn.
    let mut remembered_secrets = Vec::new();
    if let Some(store) = secret_store {
        context
            .secrets
            .attach_store(store, context.policy.workspace());
        remembered_secrets = context.secrets.load_remembered();
    }

    // MCP servers that fail to start contribute no tools; their notes say why.
    let registry = default_registry(
        store.is_some(),
        !skills.is_empty(),
        config.agents.enabled,
        interactive,
    );
    let mcp = McpManager::start_with(config, &context.secrets).map(Arc::new);
    if let Some(manager) = &mcp {
        manager.attach(&registry);
    }
    let context_window = model_context_window(config, &model_ref.to_string());
    let mut harness = Harness {
        provider: Arc::from(provider),
        router: build_router(config),
        tracer: crate::otel::Tracer::from_config(&config.observability),
        registry,
        context,
        limits: config.limits.clone(),
        agents: config.agents.clone(),
        system: build_system_prompt(config, &skills),
        max_tokens: 0,
        session_limits: Default::default(),
        context_window,
        gate: ApprovalGate::new(config.guardrails.approval, prompt),
        guardrails: Guardrails::new(&config.guardrails),
        recorder,
        memory: store.clone(),
        mcp,
        cancel: Default::default(),
        subagents: Default::default(),
        calibration: Default::default(),
        verify: crate::verify::Verify::from_config(&config.verify),
    };
    harness.configure_output(config, &model_ref.provider);
    harness.context.can_delegate = harness.delegation_offered(&harness.context, 0);
    // One question at a time, approvals, limits, and secrets alike, and none once
    // the turn is cancelled (beyond Python: parallel sub-agents can each ask).
    harness.gate.queue.watch(harness.cancel.clone());
    harness
        .context
        .secrets
        .set_queue(harness.gate.queue.clone());
    // Worktrees that isolated specialties of exited processes left behind.
    if config.agents.enabled {
        crate::worktree::sweep();
    }
    if let Some(home) = &home {
        harness.subagents.approvals = crate::subagent::ApprovalStore::under_home(home);
    }
    Ok(Assembly {
        harness,
        model_ref,
        store,
        memory_note,
        sandbox_note,
        remembered_secrets,
    })
}

/// Declare the interactive interface's renderer (agent86UI, beyond Python; ADR
/// 0005): the basic catalog, under the egress guardrail's mode and
/// `[ui] agent86ui_remote_media`, with `render_ui` offered and the surfaces of
/// a resumed `state` rebuilt from its history. Called by the interface once the
/// terminal has started, so `run`, the plain loop (including the fallback when
/// the terminal cannot start), and ACP never offer the tool; `[ui] agent86ui =
/// "off"` leaves it out too. The interface installs the answer to a waiting
/// call itself (`UiSession::set_waiter`), once its event channel exists.
/// Returns whether a renderer is attached.
pub fn attach_renderer(
    harness: &mut Harness,
    config: &Config,
    state: &crate::session::AgentState,
) -> bool {
    if config.ui.agent86ui == crate::config::Agent86UiMode::Off {
        return false;
    }
    let Ok(session) = crate::agent86ui::UiSession::new(vec![crate::sdk::Catalog::basic().clone()])
    else {
        return false;
    };
    let session = session
        .with_egress(config.guardrails.egress)
        .with_remote_media(config.ui.agent86ui_remote_media);
    if harness.attach_ui(session).is_err() {
        return false;
    }
    if let Some(ui) = harness.context.ui.clone() {
        ui.replay(state, &harness.context);
    }
    true
}

/// The triage router for `config`, as Python's `ModelRouter`: routed models are
/// built from the config the session started with, as Python's harness keeps it.
pub fn build_router(config: &Config) -> Router {
    let routing = config.clone();
    let route = &config.model.route;
    Router::new(
        config.model.router == RouterMode::Triage,
        &route.cheap,
        &route.frontier,
        Box::new(move |reference| {
            let (provider, model_ref) = build_provider(&routing, reference)?;
            Ok(RoutedModel {
                reference: model_ref.to_string(),
                provider: Arc::from(provider),
                max_tokens: routing.max_output_tokens_for(&model_ref.provider),
                context_window: model_context_window(&routing, &model_ref.to_string()),
                output_setting: output_setting(&routing, &model_ref.provider).1,
            })
        }),
    )
}

/// Tokens of context the model behind `model_ref` can hold, as Python's
/// `context_window_for`: OpenRouter is asked for its own figure (memoized, and
/// cached beside the user config for a day) and Ollama for the model's maximum,
/// then the overrides and the table.
pub fn model_context_window(config: &Config, model_ref: &str) -> u64 {
    let cache = ConfigPaths::discover()
        .user
        .as_deref()
        .and_then(Path::parent)
        .map(cache_path);
    context_window_with(model_ref, config, |provider, model| {
        discover_context_window(provider, model, config, cache.as_deref(), &OsKeyring)
    })
}

/// The memory store for `[memory]`, or `None` with the reason, as Python's
/// `_auto_memory`: a locked or unwritable database is a reason to run without
/// recall, not a reason the user cannot talk to a model at all. The note also
/// carries an embedder fallback.
pub fn open_memory(config: &Config) -> (Option<SessionStore>, Option<String>) {
    if !config.memory.enabled {
        return (None, None);
    }
    let (embedder, note) = build_embedder(&config.memory.embeddings, config.memory.hf_offline);
    match SessionStore::open_with(&expand_home(&config.memory.path), embedder) {
        Ok(store) => (Some(store), note),
        Err(error) => (
            None,
            Some(format!(
                "unavailable, running without recall or session history. {error}"
            )),
        ),
    }
}

/// Prune the episode and session log to its caps at startup, as Python's
/// `_enforce_retention`, recording what was removed.
fn enforce_retention(config: &Config, store: &SessionStore, recorder: &Recorder) {
    let memory = &config.memory;
    if let Ok(removed) = store.enforce_retention(
        memory.retention_max_episodes,
        memory.retention_max_sessions,
        memory.retention_max_age_days,
    ) {
        if !removed.is_empty() {
            let fields = removed
                .into_iter()
                .map(|(table, count)| (table, serde_json::json!(count)))
                .collect();
            recorder.event("memory", "retention_prune", fields);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(root: &Path) -> Config {
        let paths = ConfigPaths {
            user: Some(root.join("user.toml")),
            project: root.join("project.toml"),
            project_trust: crate::config::ProjectTrust::Trusted,
        };
        let mut config =
            crate::config::load_config(&paths, &crate::config::Overrides::default()).unwrap();
        config.memory.enabled = false;
        config.agents.enabled = false;
        config.mcp.enabled = false;
        config.providers.insert(
            "local".into(),
            crate::config::ProviderConfig {
                base_url: Some("http://127.0.0.1:9/v1".into()),
                ..Default::default()
            },
        );
        config.model.default = "local:m".into();
        config
    }

    fn temp_root(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "agent86-setup-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn offers_render_ui(harness: &Harness) -> bool {
        harness
            .registry
            .specs()
            .iter()
            .any(|spec| spec.name == crate::agent86ui::RENDER_UI)
    }

    #[test]
    fn assembly_never_offers_render_ui_until_the_interface_attaches_it() {
        let root = temp_root("renderer");
        let config = config(&root);
        let mut assembly = assemble_in(&config, &root, None, None).unwrap();
        assert!(
            !offers_render_ui(&assembly.harness),
            "run and the plain loop"
        );
        assert!(assembly.harness.context.ui.is_none());

        let state = crate::session::AgentState::new();
        assert!(attach_renderer(&mut assembly.harness, &config, &state));
        assert!(offers_render_ui(&assembly.harness));
        let ui = assembly.harness.context.ui.clone().unwrap();
        assert!(!ui.remote_media());
        assert!(!ui.can_wait(), "the interface installs its own answer");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_renderer_follows_the_settings() {
        let root = temp_root("renderer-settings");
        let mut config = config(&root);
        let state = crate::session::AgentState::new();

        config.ui.agent86ui = crate::config::Agent86UiMode::Off;
        let mut assembly = assemble_in(&config, &root, None, None).unwrap();
        assert!(!attach_renderer(&mut assembly.harness, &config, &state));
        assert!(!offers_render_ui(&assembly.harness));

        config.ui.agent86ui = crate::config::Agent86UiMode::Auto;
        config.ui.agent86ui_remote_media = true;
        config.guardrails.egress = crate::config::EgressMode::Redact;
        let mut assembly = assemble_in(&config, &root, None, None).unwrap();
        assert!(attach_renderer(&mut assembly.harness, &config, &state));
        let ui = assembly.harness.context.ui.clone().unwrap();
        assert!(ui.remote_media());
        assert_eq!(ui.egress(), crate::config::EgressMode::Redact);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_resumed_session_s_surfaces_come_back() {
        let root = temp_root("renderer-replay");
        let config = config(&root);
        let mut assembly = assemble_in(&config, &root, None, None).unwrap();
        let mut state = crate::session::AgentState::new();
        let step = serde_json::json!({
            "index": 1,
            "phase": "execute",
            "tool_calls": [{
                "id": "c1",
                "name": crate::agent86ui::RENDER_UI,
                "arguments": {"messages": [{
                    "version": "1.0",
                    "createSurface": {
                        "surfaceId": "s1",
                        "catalogId": crate::sdk::Catalog::basic().id(),
                        "components": [{"id": "root", "component": "Text", "text": "Hi"}]
                    }
                }]}
            }],
            "results": [{"call_id": "c1", "name": crate::agent86ui::RENDER_UI, "content": "Rendered surface s1."}]
        });
        state.steps.push(serde_json::from_value(step).unwrap());
        assert!(attach_renderer(&mut assembly.harness, &config, &state));
        let ui = assembly.harness.context.ui.clone().unwrap();
        assert_eq!(ui.surface_ids(), ["s1"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
