//! Running a scheduled job, beyond Python ([docs/scheduling.md](../docs/scheduling.md),
//! decisions 4, 6, and 9; 1.5.0, slice 2).
//!
//! A run is an ordinary agent86 turn in a fresh session, built by
//! [`setup::assemble_in`](crate::setup::assemble_in) for the job's workspace with
//! nobody to ask: no approval prompt, no secret prompt (so `request_secret` is not
//! offered), no `ask_user` hook, and no keyring for remembered project secrets.
//! Its config is read as the job's own, not the calling process's: the user's file
//! and the workspace's project file, the job's model over the default, and none of
//! the `AGENT86_*` variables, so a job does the same thing from a terminal, a tick,
//! or a service.
//!
//! The run is recorded `running` under the store lock before anything else (at
//! most once, decision 9), and its end afterwards. Every failure after that,
//! including a refusal, is recorded as the run's status rather than returned, so
//! the job always shows what happened to its last run.
//!
//! Until parking (slice 4), a job under `ask` has its side-effecting calls
//! declined, as a piped `run` does.

use crate::agent::HarnessError;
use crate::config::{load_config, ConfigPaths, Overrides};
use crate::schedule::{
    clip_output, Job, ProjectState, RunRecord, RunStatus, Scheduler, StoreError,
};
use crate::session::AgentState;
use crate::setup::{assemble_in, SetupError};
use crate::tools::ToolScope;
use crate::turn::final_answer;
use jiff::Timestamp;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Why the run fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fire {
    /// `agent86 schedule run`: the schedule is left as it is.
    Now,
    /// The schedule fired; `next` replaces the job's next fire.
    Scheduled { next: Option<Timestamp> },
}

/// Runs jobs from one store, with one home directory's user config.
#[derive(Debug, Clone)]
pub struct Runner {
    pub store: Scheduler,
    /// The home directory whose `.agent86/config.toml` is the user layer.
    pub home: PathBuf,
}

/// The message a run gets when its project file is not what the job was created
/// with (decision 6).
pub fn project_changed(workspace: &Path) -> String {
    format!(
        "the project's configuration changed since this job was created; open agent86 in {} to review it",
        crate::tools::display_path(workspace)
    )
}

impl Runner {
    /// The runner for the user's own store and home.
    pub fn for_user() -> Option<Self> {
        let home = crate::config::home_dir()?;
        Some(Self {
            store: Scheduler::under_home(&home),
            home,
        })
    }

    /// The config paths a run of a job in `workspace` reads.
    pub fn config_paths(&self, workspace: &Path) -> ConfigPaths {
        ConfigPaths {
            user: Some(self.home.join(".agent86").join("config.toml")),
            project: workspace.join(".agent86").join("config.toml"),
            project_trust: crate::config::ProjectTrust::Restricted,
        }
    }

    /// Run job `id` once. A job that does not exist, or whose last run is still
    /// running or parked, is refused with an error and nothing recorded; otherwise
    /// the run's record is returned, whatever its status.
    pub fn run_job(&self, id: &str, fire: Fire, now: Timestamp) -> Result<RunRecord, StoreError> {
        let session_id = crate::turn::new_session_id();
        let started = RunRecord {
            status: RunStatus::Running,
            session_id: Some(session_id.clone()),
            started_at: now,
            ended_at: None,
            pid: Some(std::process::id()),
            cost_usd: None,
            output: None,
        };
        let job = self.store.update(|jobs| {
            let job = jobs
                .iter_mut()
                .find(|job| job.id == id)
                .ok_or_else(|| StoreError::NoJob { id: id.to_owned() })?;
            if let Some(last) = job.last_run.as_ref().filter(|run| run.status.holds_job()) {
                return Err(StoreError::Held {
                    id: id.to_owned(),
                    status: last.status,
                });
            }
            job.last_run = Some(started.clone());
            job.run_count += 1;
            if let Fire::Scheduled { next } = fire {
                job.next_fire = next;
            }
            Ok(job.clone())
        })?;

        let ended = self.turn(&job, session_id);
        let record = RunRecord {
            status: ended.status,
            ended_at: Some(Timestamp::now().max(now)),
            pid: None,
            cost_usd: ended.cost_usd,
            output: Some(clip_output(&crate::secrets::redact(&ended.output, &[]))),
            ..started
        };
        self.record_end(id, &record)?;
        Ok(record)
    }

    /// Put the run's end on its job, unless the job is gone or a later run has
    /// replaced this one's record.
    fn record_end(&self, id: &str, record: &RunRecord) -> Result<(), StoreError> {
        self.store.update(|jobs| {
            if let Some(job) = jobs.iter_mut().find(|job| job.id == id) {
                let ours = job
                    .last_run
                    .as_ref()
                    .is_some_and(|run| run.session_id == record.session_id);
                if ours {
                    job.last_run = Some(record.clone());
                }
            }
            Ok(())
        })
    }

    /// The turn itself, from the checks to the answer.
    fn turn(&self, job: &Job, session_id: String) -> Ended {
        let workspace = &job.workspace;
        if !workspace.is_dir() {
            return Ended::failed(format!(
                "the workspace {} is gone",
                crate::tools::display_path(workspace)
            ));
        }
        let mut paths = self.config_paths(workspace);
        if ProjectState::of(&paths) != job.project {
            return Ended::failed(project_changed(workspace));
        }
        paths.project_trust = job.project.trust();
        let overrides = Overrides {
            model: job.model.clone(),
            ..Overrides::default()
        };
        let mut config = match load_config(&paths, &overrides) {
            Ok(config) => config,
            Err(error) => return Ended::failed(error.to_string()),
        };
        config.guardrails.approval = job.approval;

        let specialty = match &job.agent {
            None => None,
            Some(name) => {
                if !config.agents.enabled {
                    return Ended::failed(
                        "specialist sub-agents are off ([agents] enabled = false)".into(),
                    );
                }
                let found = crate::agents_def::discover(workspace, Some(&self.home));
                match found.get(name) {
                    Some(specialty) => Some(Arc::clone(specialty)),
                    None => {
                        return Ended::failed(format!("no specialist sub-agent named '{name}'"))
                    }
                }
            }
        };
        if let (None, Some(model)) = (&job.model, specialty.as_ref().and_then(|s| s.model.clone()))
        {
            config.model.default = model;
        }

        let assembly = match assemble_in(&config, workspace, None, None) {
            Ok(assembly) => assembly,
            Err(SetupError::Model(message) | SetupError::Workspace(message)) => {
                return Ended::failed(message)
            }
        };
        let mut harness = assembly.harness;
        if let Some(specialty) = &specialty {
            // A project specialty must have been approved already: nobody is here
            // to approve it, and the gate has no prompt.
            if let Err(error) = harness.approve_main_specialty(specialty, &job.task) {
                return Ended::failed(error);
            }
            harness.become_specialty(specialty);
            if job.model.is_some() || specialty.model.is_some() {
                harness.router.pin();
            }
        } else if let Some(tools) = &job.tools {
            harness.context.scope = Some(Arc::new(ToolScope {
                label: format!("job {}", job.id),
                only: Some(tools.clone()),
                ..ToolScope::default()
            }));
            harness.context.can_delegate = harness.delegation_offered(&harness.context, 0);
        }

        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                return Ended::failed(format!("could not start the async runtime: {error}"))
            }
        };
        let store = assembly.store;
        let mut state = AgentState::new();
        state.session_id = session_id;
        let save = |state: &AgentState| {
            if let Some(store) = &store {
                let _ = store.persist(state);
            }
        };
        save(&state);
        let result =
            runtime.block_on(harness.run_turn_events(&mut state, &job.task, &job.task, |_| {}));
        save(&state);

        let cost_usd = state.last_turn.as_ref().map(|turn| turn.cost_usd);
        let (status, output) = match &result {
            Ok(_) => (
                RunStatus::Ok,
                harness
                    .guardrails
                    .inspect_egress(final_answer(&state.messages))
                    .1,
            ),
            Err(error @ HarnessError::CircuitTripped(_)) => (RunStatus::Stopped, error.to_string()),
            Err(error) => (RunStatus::Failed, error.to_string()),
        };
        harness.recorder.event(
            &state.session_id,
            "job_run",
            vec![
                ("job_id", json!(job.id)),
                ("status", json!(status.as_str())),
                ("steps", json!(state.step_count())),
                ("cost_usd", json!(cost_usd.unwrap_or(0.0))),
            ],
        );
        Ended {
            status,
            cost_usd,
            output,
        }
    }
}

/// How a run's turn ended, before it is recorded.
struct Ended {
    status: RunStatus,
    cost_usd: Option<f64>,
    output: String,
}

impl Ended {
    fn failed(output: String) -> Self {
        Self {
            status: RunStatus::Failed,
            cost_usd: None,
            output,
        }
    }
}
