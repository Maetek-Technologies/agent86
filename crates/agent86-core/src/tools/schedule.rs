//! `schedule_create`, `schedule_cancel`, and `schedule_list`: the model schedules
//! work for itself, beyond Python (`docs/scheduling.md`, decision 6).
//!
//! They reach the job store through [`ScheduleAccess`] on
//! [`ToolContext::schedule`], which a surface puts there with
//! [`Harness::attach_schedule`](crate::agent::Harness::attach_schedule): the
//! terminal, the plain loop, `run`, and ACP do; a job run does not, and a
//! sub-agent's fork drops it, so a job cannot make jobs and only the main loop
//! schedules.
//!
//! Creating and cancelling change what runs later without the user, so both name
//! the store as their [`Tool::guarded_target`]: the gate asks in every mode but
//! `deny`, and refuses with nobody to ask (a job run parks). A definition that
//! cannot be created is refused before anyone is asked ([`Tool::refusal`]). A
//! job runs in the session's own workspace, never one the model names, and the
//! tools see and touch only that workspace's jobs.

use super::{display_path, failure, success, Arguments, Tool, ToolContext, ToolError};
use crate::schedule::{CreatedBy, Job, NewJob, ProjectState, Scheduler};
use crate::schedule_time::{parse_hhmm, parse_instant, Day, Schedule, Zone};
use crate::types::{ApprovalMode, ToolResult};
use jiff::Timestamp;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

pub const SCHEDULE_CREATE: &str = "schedule_create";
pub const SCHEDULE_CANCEL: &str = "schedule_cancel";
pub const SCHEDULE_LIST: &str = "schedule_list";

/// The schedule tools' names.
pub const NAMES: [&str; 3] = [SCHEDULE_CREATE, SCHEDULE_CANCEL, SCHEDULE_LIST];

/// Tools a job's own `tools` list may not name: a job run never offers them,
/// since nobody is there to answer them (decision 4).
const NOT_IN_A_JOB: [&str; 5] = [
    SCHEDULE_CREATE,
    SCHEDULE_CANCEL,
    SCHEDULE_LIST,
    crate::ask::ASK_USER,
    "request_secret",
];

const UNAVAILABLE: &str = "Scheduling is only available in the main session.";

/// What the schedule tools reach: the store, and what a new job records about
/// the session that made it. Shared by clones of the context; never by forks.
pub struct ScheduleAccess {
    store: Scheduler,
    /// The user's config file, for the project's trust state at creation.
    user_config: Option<PathBuf>,
    /// The shortest `every` (the tick).
    min_every_s: u64,
    guardrails: crate::guardrails::Guardrails,
    /// The session's tools, for the side effects an `auto` job would run unasked.
    registry: super::ToolRegistry,
    /// The session the current turn runs in; set as each turn starts.
    session_id: Mutex<String>,
    /// Where `job_created` and `job_cancelled` go.
    recorder: Option<Arc<crate::observability::Recorder>>,
}

impl std::fmt::Debug for ScheduleAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScheduleAccess")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl ScheduleAccess {
    /// Access to `store` for a session with `registry` and `guardrails`.
    /// `user_config` is the user's config file (`~/.agent86/config.toml`).
    pub fn new(
        store: Scheduler,
        user_config: Option<PathBuf>,
        min_every_s: u64,
        guardrails: crate::guardrails::Guardrails,
        registry: super::ToolRegistry,
    ) -> Self {
        Self {
            store,
            user_config,
            min_every_s,
            guardrails,
            registry,
            session_id: Mutex::new(String::new()),
            recorder: None,
        }
    }

    /// Record `job_created` and `job_cancelled` with `recorder`.
    pub fn with_recorder(mut self, recorder: Arc<crate::observability::Recorder>) -> Self {
        self.recorder = Some(recorder);
        self
    }

    fn record(&self, kind: &str, fields: Vec<(&str, Value)>) {
        if let Some(recorder) = &self.recorder {
            recorder.event(&self.session(), kind, fields);
        }
    }

    pub fn store(&self) -> &Scheduler {
        &self.store
    }

    /// Record the session the turn now starting runs in, for a new job's
    /// `created_by`.
    pub fn set_session(&self, session_id: &str) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = session_id.to_owned();
    }

    fn session(&self) -> String {
        self.session_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The project file's state for `workspace`, as a run would compare it.
    fn project_state(&self, workspace: &Path) -> ProjectState {
        ProjectState::of(&crate::config::ConfigPaths {
            user: self.user_config.clone(),
            project: workspace.join(".agent86").join("config.toml"),
            project_trust: crate::config::ProjectTrust::Restricted,
        })
    }
}

fn access(ctx: &ToolContext) -> Option<&ScheduleAccess> {
    ctx.schedule.as_deref()
}

/// The workspace a job made here runs in: the session's own.
fn workspace(ctx: &ToolContext) -> PathBuf {
    super::plain_path(ctx.policy.workspace())
}

/// Whether two workspace paths are the same place, with Windows' `\\?\`
/// verbatim prefix (which `canonicalize` adds and a session's workspace drops)
/// ignored, so a job written either way is this workspace's.
fn same_place(a: &Path, b: &Path) -> bool {
    super::plain_path(a) == super::plain_path(b)
}

/// The arguments as the registry would dispatch them, with a list sent as a JSON
/// string already parsed, so a refusal judges what would run.
fn repaired(tool: &dyn Tool, args: &Map<String, Value>) -> Map<String, Value> {
    super::repair_arguments(&tool.parameters(), args).map_or_else(|| args.clone(), |(a, _)| a)
}

/// An argument error worded as [`Tool::run`] words it.
fn invalid(tool: &str, error: ToolError) -> String {
    match error {
        ToolError::InvalidArguments(errors) => {
            format!("Invalid arguments for '{tool}': {}", errors.join("; "))
        }
        ToolError::Raised { exception, message } => format!("{exception}: {message}"),
    }
}

fn present(args: &Map<String, Value>, field: &str) -> bool {
    args.get(field).is_some_and(|value| !value.is_null())
}

/// The job `args` describe, checked as the store would and against what this
/// session can see, at `now`; or why it cannot be created.
fn new_job(args: &Map<String, Value>, ctx: &ToolContext, now: Timestamp) -> Result<Job, String> {
    let Some(access) = access(ctx) else {
        return Err(UNAVAILABLE.into());
    };
    let mut arguments = Arguments::new(args);
    let task = arguments.string("task", None);
    let at = arguments.optional_string("at");
    let every_s = arguments.integer("every_s", 0);
    let daily_at = arguments.optional_string("daily_at");
    let tz = arguments.optional_string("tz");
    let days = arguments.string_list("days");
    let approval = arguments.optional_string("approval");
    let agent = arguments.optional_string("agent");
    let tools = arguments.string_list("tools");
    let model = arguments.optional_string("model");
    let notify = arguments.optional_string("notify");
    arguments
        .finish()
        .map_err(|error| invalid(SCHEDULE_CREATE, error))?;

    let forms = [
        present(args, "at"),
        present(args, "every_s"),
        daily_at.is_some(),
    ];
    if forms.iter().filter(|given| **given).count() != 1 {
        return Err("give exactly one of at, every_s, or daily_at".into());
    }
    let schedule = if let Some(at) = at {
        let at = parse_instant(&at).map_err(|error| error.0)?;
        if at <= now {
            return Err(format!("{at} has already passed"));
        }
        Schedule::At { at }
    } else if let Some(daily_at) = daily_at {
        let days = if present(args, "days") {
            Some(
                days.iter()
                    .map(|day| Day::parse(day))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| error.0)?,
            )
        } else {
            None
        };
        Schedule::DailyAt {
            time: parse_hhmm(&daily_at).map_err(|error| error.0)?,
            tz: tz.map(Zone),
            days,
        }
    } else {
        Schedule::Every {
            every_s: u64::try_from(every_s).map_err(|_| "every_s must be positive".to_owned())?,
        }
    };
    if !matches!(schedule, Schedule::DailyAt { .. })
        && (present(args, "tz") || present(args, "days"))
    {
        return Err("tz and days go with daily_at only".into());
    }
    let approval = match approval {
        None => ApprovalMode::Ask,
        Some(text) => ApprovalMode::parse(&text)
            .ok_or_else(|| format!("approval must be ask, deny, or auto, not {text:?}"))?,
    };
    if let Some(name) = &agent {
        if ctx.specialties.get(name).is_none() {
            let mut known = ctx.specialties.names();
            known.sort_unstable();
            return Err(format!(
                "no specialist sub-agent named '{name}' (known: {})",
                if known.is_empty() {
                    "none".to_owned()
                } else {
                    known.join(", ")
                }
            ));
        }
    }
    let tools = present(args, "tools").then_some(tools);
    for name in tools.iter().flatten() {
        if NOT_IN_A_JOB.contains(&name.as_str()) {
            return Err(format!("'{name}' is never offered in a job run"));
        }
        if access.registry.get(name).is_none() {
            return Err(format!("no tool named '{name}'"));
        }
    }
    if let Some(model) = &model {
        crate::types::ModelRef::parse(model).map_err(|error| error.to_string())?;
    }
    let notify =
        match notify {
            None => None,
            Some(text) => Some(crate::schedule::Notify::parse(&text).ok_or_else(|| {
                format!("notify must be attention, always, or never, not {text:?}")
            })?),
        };
    // The task is the goal of every run: it passes the ingress guardrail now, and
    // again at each fire, as any goal does.
    let report = access.guardrails.inspect_ingress(&task);
    if access.guardrails.should_block(&report) {
        return Err(format!(
            "the task tripped the ingress guardrail ({})",
            report.summary()
        ));
    }
    let workspace = workspace(ctx);
    let project = access.project_state(&workspace);
    Job::new(
        NewJob {
            task,
            schedule,
            workspace,
            model,
            approval,
            agent,
            tools,
            notify,
            project,
            created_by: CreatedBy::Model {
                session_id: access.session(),
            },
        },
        now,
        access.min_every_s,
    )
    .map_err(|error| error.0)
}

/// How a schedule reads to a person.
pub fn describe_schedule(schedule: &Schedule) -> String {
    match schedule {
        Schedule::At { at } => format!("once, at {at}"),
        Schedule::Every { every_s } => {
            let every = *every_s;
            let (count, unit) = if every % 86_400 == 0 {
                (every / 86_400, "day")
            } else if every % 3_600 == 0 {
                (every / 3_600, "hour")
            } else if every % 60 == 0 {
                (every / 60, "minute")
            } else {
                (every, "second")
            };
            if count == 1 {
                format!("every {unit}")
            } else {
                format!("every {count} {unit}s")
            }
        }
        Schedule::DailyAt { time, tz, days } => {
            let zone = tz.as_ref().map_or_else(
                || "the system's time zone".to_owned(),
                |zone| zone.0.clone(),
            );
            let on = days.as_ref().map_or_else(String::new, |days| {
                let names: Vec<&str> = days.iter().map(|day| day.as_str()).collect();
                format!(" on {}", names.join(", "))
            });
            format!("daily at {} ({zone}){on}", time.strftime("%H:%M"))
        }
    }
}

fn describe_approval(mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::Ask => "ask (a run waits for you before its first side effect)",
        ApprovalMode::Deny => "deny (read-only: side effects are declined)",
        ApprovalMode::Auto => "auto (side effects run without asking)",
    }
}

fn describe_scope(job: &Job) -> String {
    match (&job.agent, &job.tools) {
        (Some(agent), _) => format!("the '{agent}' specialist sub-agent's tools and prompt"),
        (None, Some(tools)) => format!("only {}", tools.join(", ")),
        (None, None) => "every tool the session has, but none that asks the user".into(),
    }
}

fn describe_project(project: &ProjectState) -> &'static str {
    match project {
        ProjectState::None => "none needing trust",
        ProjectState::Trusted { .. } => "trusted (a run fails if it changes)",
        ProjectState::Restricted { .. } => {
            "not trusted: its trust-free settings only (a run fails if it changes)"
        }
    }
}

/// A job's whole definition, one field a line, as the approval shows it.
fn definition(job: &Job) -> String {
    let next = job
        .next_fire
        .map_or_else(|| "none".to_owned(), |at| at.to_string());
    [
        format!("task: {}", job.task),
        format!(
            "schedule: {} (next: {next})",
            describe_schedule(&job.schedule)
        ),
        format!("workspace: {}", display_path(&job.workspace)),
        format!(
            "model: {}",
            job.model.as_deref().unwrap_or("the configured default")
        ),
        format!("approval: {}", describe_approval(job.approval)),
        format!("tools: {}", describe_scope(job)),
        format!("project config: {}", describe_project(&job.project)),
        format!(
            "notifications: {}",
            job.notify
                .map_or("as [schedule] notify says", |notify| notify.as_str())
        ),
    ]
    .join("\n")
}

/// The side-effecting tools an `auto` job's runs would call without asking.
fn unattended(job: &Job, registry: &super::ToolRegistry) -> Vec<String> {
    registry
        .names()
        .into_iter()
        .filter(|name| !NOT_IN_A_JOB.contains(&name.as_str()))
        .filter(|name| registry.get(name).is_some_and(|tool| tool.side_effecting()))
        .filter(|name| job.tools.as_ref().is_none_or(|only| only.contains(name)))
        .collect()
}

/// Schedule a job.
pub struct ScheduleCreateTool;

impl Tool for ScheduleCreateTool {
    fn name(&self) -> &str {
        SCHEDULE_CREATE
    }

    fn description(&self) -> &str {
        "Schedule a task to run later without the user: once (at), on an interval (every_s), \
         or at a time of day (daily_at). Each run is a fresh session in this workspace with no \
         memory of this conversation, so write the task as a complete instruction. Use it only \
         when the user asks for something to happen later or repeatedly. The user is always \
         asked to approve the job. By default (approval \"ask\") a run waits for the user \
         before its first side effect; \"deny\" makes it read-only; \"auto\" lets side effects \
         run unattended, so choose it only when the user asked for that."
    }

    fn side_effecting(&self) -> bool {
        true
    }

    fn parallel_safe(&self) -> bool {
        false
    }

    fn parameters(&self) -> Value {
        json!({
            "properties": {
                "task": {
                    "description": "What each run should do, as a complete, self-contained instruction.",
                    "type": "string",
                },
                "at": {
                    "description": "Run once at this instant: RFC 3339 with an offset, such as 2026-12-15T09:00:00Z.",
                    "type": "string",
                },
                "every_s": {
                    "description": "Run every this many seconds, the first one interval from now.",
                    "type": "integer",
                },
                "daily_at": {
                    "description": "Run each day at this time, HH:MM on a 24-hour clock.",
                    "type": "string",
                },
                "tz": {
                    "description": "For daily_at: an IANA time zone (Europe/Paris), UTC, or an offset (+05:30). The system's time zone when left out.",
                    "type": "string",
                },
                "days": {
                    "description": "For daily_at: only on these days. Every day when left out.",
                    "items": {"enum": ["mon", "tue", "wed", "thu", "fri", "sat", "sun"], "type": "string"},
                    "type": "array",
                },
                "approval": {
                    "default": "ask",
                    "description": "ask: a run waits for the user before its first side effect. deny: read-only. auto: side effects run unattended.",
                    "enum": ["ask", "deny", "auto"],
                    "type": "string",
                },
                "agent": {
                    "description": "A specialist sub-agent whose tools and instructions each run takes.",
                    "type": "string",
                },
                "tools": {
                    "description": "Only these tools in each run (instead of agent).",
                    "items": {"type": "string"},
                    "type": "array",
                },
                "model": {
                    "description": "The model for each run, as provider:model. The configured default when left out.",
                    "type": "string",
                },
                "notify": {
                    "description": "Which runs end in a desktop notification: attention (those that need the user), always, or never. The user's setting when left out.",
                    "enum": ["attention", "always", "never"],
                    "type": "string",
                },
            },
            "required": ["task"],
            "type": "object",
        })
    }

    fn refusal(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Option<String> {
        new_job(&repaired(self, args), ctx, Timestamp::now()).err()
    }

    fn guarded_target(&self, _args: &Map<String, Value>, ctx: &ToolContext) -> Option<String> {
        access(ctx).map(|access| display_path(access.store.path()))
    }

    fn preview(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Option<String> {
        let job = new_job(&repaired(self, args), ctx, Timestamp::now()).ok()?;
        let mut text = format!("A scheduled job:\n{}", definition(&job));
        if job.approval == ApprovalMode::Auto {
            let tools = access(ctx).map(|access| unattended(&job, &access.registry));
            let tools = tools.unwrap_or_default();
            text.push_str(&format!(
                "\nUnder auto, every run calls {} without asking anyone{}.",
                if tools.is_empty() {
                    "its tools".to_owned()
                } else {
                    tools.join(", ")
                },
                if job.agent.is_some() {
                    ", as far as the specialist's own list allows"
                } else {
                    ""
                }
            ));
        }
        Some(text)
    }

    fn execute(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let Some(access) = access(ctx) else {
            return Ok(failure(self.name(), UNAVAILABLE.into()));
        };
        let job = match new_job(args, ctx, Timestamp::now()) {
            Ok(job) => job,
            Err(error) => return Ok(failure(self.name(), error)),
        };
        let next = job.next_fire;
        let schedule = describe_schedule(&job.schedule);
        let approval = job.approval;
        let id = access
            .store
            .add(job)
            .map_err(|error| ToolError::raised("OSError", error.to_string()))?;
        access.record(
            "job_created",
            vec![
                ("job_id", json!(id)),
                ("schedule", json!(schedule)),
                ("approval", json!(approval.as_str())),
                ("by", json!("model")),
            ],
        );
        let next = next.map_or_else(String::new, |at| format!(", first run at {at}"));
        Ok(success(
            self.name(),
            format!(
                "Scheduled {id}: {schedule}{next}. The user can see it with `agent86 schedule \
                 list` and remove it with `agent86 schedule cancel {id}`. Runs happen only while \
                 `agent86 schedule daemon` or the installed service is running."
            ),
        ))
    }
}

/// The job `args` name, if it is this workspace's.
fn own_job(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Job, String> {
    let Some(access) = access(ctx) else {
        return Err(UNAVAILABLE.into());
    };
    let mut arguments = Arguments::new(args);
    let id = arguments.string("id", None);
    arguments
        .finish()
        .map_err(|error| invalid(SCHEDULE_CANCEL, error))?;
    let workspace = workspace(ctx);
    match access.store.get(&id) {
        Err(error) => Err(error.to_string()),
        Ok(Some(job)) if same_place(&job.workspace, &workspace) => Ok(job),
        Ok(_) => Err(format!(
            "no scheduled job '{id}' in this workspace; schedule_list shows them"
        )),
    }
}

/// Remove a job.
pub struct ScheduleCancelTool;

impl Tool for ScheduleCancelTool {
    fn name(&self) -> &str {
        SCHEDULE_CANCEL
    }

    fn description(&self) -> &str {
        "Cancel a scheduled job of this workspace, by its id (schedule_list shows them). A run \
         already under way finishes. The user is asked to approve it."
    }

    fn side_effecting(&self) -> bool {
        true
    }

    fn parallel_safe(&self) -> bool {
        false
    }

    fn parameters(&self) -> Value {
        json!({
            "properties": {
                "id": {
                    "description": "The job's id, such as job-1a2b3c4d.",
                    "type": "string",
                },
            },
            "required": ["id"],
            "type": "object",
        })
    }

    fn refusal(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Option<String> {
        own_job(args, ctx).err()
    }

    fn guarded_target(&self, _args: &Map<String, Value>, ctx: &ToolContext) -> Option<String> {
        access(ctx).map(|access| display_path(access.store.path()))
    }

    fn preview(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Option<String> {
        let job = own_job(args, ctx).ok()?;
        Some(format!("Cancel {}:\n{}", job.id, definition(&job)))
    }

    fn execute(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let Some(access) = access(ctx) else {
            return Ok(failure(self.name(), UNAVAILABLE.into()));
        };
        let job = match own_job(args, ctx) {
            Ok(job) => job,
            Err(error) => return Ok(failure(self.name(), error)),
        };
        // Removed only if still this workspace's job, under the store's lock.
        let removed = access
            .store
            .update(|jobs| {
                let at = jobs
                    .iter()
                    .position(|j| j.id == job.id && same_place(&j.workspace, &job.workspace));
                Ok(at.map(|at| jobs.remove(at)))
            })
            .map_err(|error| ToolError::raised("OSError", error.to_string()))?;
        Ok(match removed {
            Some(job) => {
                access.record(
                    "job_cancelled",
                    vec![("job_id", json!(job.id)), ("by", json!("model"))],
                );
                success(self.name(), format!("Cancelled {}.", job.id))
            }
            None => failure(self.name(), format!("{} is already gone.", job.id)),
        })
    }
}

/// List this workspace's jobs.
pub struct ScheduleListTool;

impl Tool for ScheduleListTool {
    fn name(&self) -> &str {
        SCHEDULE_LIST
    }

    fn description(&self) -> &str {
        "List the scheduled jobs of this workspace: each one's id, task, schedule, approval, \
         next run, and how its last run ended."
    }

    fn parameters(&self) -> Value {
        json!({"properties": {}, "type": "object"})
    }

    fn refusal(&self, _args: &Map<String, Value>, ctx: &ToolContext) -> Option<String> {
        access(ctx).is_none().then(|| UNAVAILABLE.to_owned())
    }

    fn execute(
        &self,
        _args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let Some(access) = access(ctx) else {
            return Ok(failure(self.name(), UNAVAILABLE.into()));
        };
        let workspace = workspace(ctx);
        let jobs = access
            .store
            .load()
            .map_err(|error| ToolError::raised("OSError", error.to_string()))?;
        // Only the job's own fields: never another workspace's jobs, and never a
        // run's output, which the model of this session did not see.
        let listed: Vec<Value> = jobs
            .iter()
            .filter(|job| same_place(&job.workspace, &workspace))
            .map(|job| {
                let mut entry = json!({
                    "id": job.id,
                    "task": job.task,
                    "schedule": describe_schedule(&job.schedule),
                    "approval": job.approval.as_str(),
                    "enabled": job.enabled,
                    "next_run": job.next_fire.map(|at| at.to_string()),
                    "runs": job.run_count,
                });
                if let Some(agent) = &job.agent {
                    entry["agent"] = json!(agent);
                }
                if let Some(tools) = &job.tools {
                    entry["tools"] = json!(tools);
                }
                if let Some(run) = &job.last_run {
                    entry["last_run"] = json!({
                        "status": run.status.as_str(),
                        "started_at": run.started_at.to_string(),
                    });
                }
                entry
            })
            .collect();
        if listed.is_empty() {
            return Ok(success(
                self.name(),
                "No scheduled jobs in this workspace.".into(),
            ));
        }
        Ok(success(
            self.name(),
            serde_json::to_string_pretty(&listed).unwrap_or_default(),
        ))
    }
}

impl crate::agent::Harness {
    /// Offer the schedule tools on `store` (beyond Python; `docs/scheduling.md`).
    /// Called by the surfaces where a user works: never for a job run, so a job
    /// cannot make jobs. `user_config` is the user's config file, read for the
    /// project's trust state a job records; `min_every_s` is the tick;
    /// `recorder` gets `job_created` and `job_cancelled`.
    pub fn attach_schedule(
        &mut self,
        store: Scheduler,
        user_config: Option<PathBuf>,
        min_every_s: u64,
        recorder: Option<Arc<crate::observability::Recorder>>,
    ) -> Result<(), String> {
        for tool in [
            Box::new(ScheduleCreateTool) as Box<dyn Tool>,
            Box::new(ScheduleCancelTool),
            Box::new(ScheduleListTool),
        ] {
            if self.registry.get(tool.name()).is_none() {
                self.registry.register(tool)?;
            }
        }
        let mut access = ScheduleAccess::new(
            store,
            user_config,
            min_every_s,
            self.guardrails.clone(),
            self.registry.clone(),
        );
        if let Some(recorder) = recorder {
            access = access.with_recorder(recorder);
        }
        self.context.schedule = Some(Arc::new(access));
        Ok(())
    }
}
