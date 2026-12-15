//! Running scheduled jobs, beyond Python ([docs/scheduling.md](../docs/scheduling.md),
//! decisions 2, 4, 5, 6, 8, and 9; 1.5.0, slices 2 to 4 and 6).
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
//! **Two locks** (decision 9). The store lock (in [`Scheduler::update`]) is held
//! for each change to `schedule.json`, never across a turn. The run lock
//! (`schedule-run.lock`, [`Scheduler::try_run_lock`]) is held for the whole of a
//! tick or a manual run, so at most one run goes at a time (`max_concurrent = 1`);
//! a tick that cannot take it exits at once, and its due jobs wait for the next.
//! Because every run holds the run lock, a run still recorded `running` when a
//! tick takes the lock belongs to a process that died: it becomes `interrupted`,
//! and `agent86 schedule continue` continues it (never automatically: tier 2's
//! rule is that a person starts a continue).
//!
//! **At most once.** A run is recorded `running`, with the job's next fire already
//! advanced, under the store lock before its turn starts; a crash after that never
//! fires the same occurrence again. Every failure after that, including a refusal,
//! is recorded as the run's status rather than returned, so the job always shows
//! what happened to its last run.
//!
//! **Parking** (decision 8). A run's gate parks instead of asking: the first
//! step with a call that would be asked about (a side effect under `ask`, a
//! guarded target, a scope's `confirm` tool) ends the turn with none of that
//! step run, and the run is recorded `parked`, with its question. The job does
//! not fire again until the run is continued (`agent86 schedule continue` at a
//! terminal, which asks the question, or any surface's tier-2 continue) or a
//! tick finds it parked longer than `[schedule] park_expiry_h`, which answers the
//! step as declined and records the run `expired`.

use crate::agent::{CancelToken, Harness, HarnessError};
use crate::config::{
    load_config, Config, ConfigError, ConfigPaths, ObservabilityConfig, Overrides, ScheduleConfig,
};
use crate::schedule::{
    clip_output, Job, ProjectState, RunLock, RunRecord, RunStatus, Scheduler, StoreError,
};
use crate::schedule_time::Due;
use crate::session::{AgentState, SessionStore};
use crate::setup::{assemble_in, SetupError};
use crate::tools::ToolScope;
use crate::turn::final_answer;
use jiff::Timestamp;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The most the run log grows before it is moved to `<log>.1` and started again.
pub const MAX_LOG_BYTES: u64 = 1_000_000;

/// The run log (`[schedule] log`, decision 2): one line for each run and each
/// thing a tick did, appended by whichever process did it, so it reads the same
/// on every OS whatever a service manager does with output. Never a run's
/// output, only what happened; best effort, since a log that cannot be written
/// must not stop a run.
#[derive(Debug, Clone, Default)]
pub struct RunLog {
    path: Option<PathBuf>,
}

impl RunLog {
    /// The log at `path`; `None` writes nothing.
    pub fn at(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Append `line`, stamped with `now`, on one line, redacted.
    pub fn write(&self, now: Timestamp, line: &str) {
        let Some(path) = &self.path else {
            return;
        };
        let line = crate::secrets::redact(&line.replace(['\n', '\r'], " "), &[]);
        if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
            let mut old = path.as_os_str().to_owned();
            old.push(".1");
            let _ = std::fs::rename(path, old);
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        if let Ok(mut file) = options.open(path) {
            use std::io::Write as _;
            let _ = writeln!(file, "{now} {line}");
        }
    }
}

/// `path` with a leading `~` meaning `home`, as the config writes it.
fn under(home: &Path, path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            let mut expanded = home.to_owned();
            for part in rest.split(['/', '\\']).filter(|part| !part.is_empty()) {
                expanded.push(part);
            }
            expanded
        }
        _ => PathBuf::from(path),
    }
}

/// Why the run fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fire {
    /// `agent86 schedule run`: the schedule is left as it is.
    Now,
    /// The schedule fired; `next` replaces the job's next fire.
    Scheduled { next: Option<Timestamp> },
}

/// A request to stop, shared with a signal handler: set, it cancels the running
/// turn at its next safe point, and the daemon exits once that run is recorded.
#[derive(Debug, Clone, Default)]
pub struct Stop {
    requested: Arc<AtomicBool>,
    current: Arc<Mutex<Option<CancelToken>>>,
}

impl Stop {
    /// Ask everything to stop.
    pub fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        if let Some(token) = self.lock().as_ref() {
            token.cancel();
        }
    }

    /// Whether a stop was asked for.
    pub fn requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<CancelToken>> {
        self.current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn watch(&self, token: Option<CancelToken>) {
        *self.lock() = token;
    }
}

/// Runs jobs from one store, with one home directory's user config.
#[derive(Debug, Clone)]
pub struct Runner {
    pub store: Scheduler,
    /// The home directory whose `.agent86/config.toml` is the user layer.
    pub home: PathBuf,
    /// `[schedule]`, from the user's file.
    pub settings: ScheduleConfig,
    /// Where the runner's own trace events go (`[observability]`, the user's).
    observability: ObservabilityConfig,
    pub log: RunLog,
    pub stop: Stop,
}

/// What one pass over the store did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TickReport {
    /// Another run held the run lock, so nothing was looked at.
    pub busy: bool,
    /// Runs found `running` with their process gone, now `interrupted`.
    pub interrupted: Vec<String>,
    /// One-shots past their grace window, now `missed` and disabled.
    pub missed: Vec<String>,
    /// Jobs not fired because their last run is still parked.
    pub held: Vec<String>,
    /// Parked runs that waited past `park_expiry_h`, now `expired`.
    pub expired: Vec<String>,
    /// The runs made, by job id.
    pub ran: Vec<(String, RunRecord)>,
}

/// The message a run gets when its project file is not what the job was created
/// with (decision 6).
pub fn project_changed(workspace: &Path) -> String {
    format!(
        "the project's configuration changed since this job was created; open agent86 in {} to review it",
        crate::tools::display_path(workspace)
    )
}

/// A harness built for a job, and what runs it.
struct Prepared {
    harness: Harness,
    store: Option<SessionStore>,
    runtime: tokio::runtime::Runtime,
}

impl Runner {
    /// The runner for `home`, with `config`'s `[schedule]` and `[observability]`
    /// (the user's file's: a project file never sets `[schedule]`).
    pub fn with_config(home: &Path, config: &Config) -> Self {
        let settings = config.schedule.clone();
        let log = (!settings.log.trim().is_empty()).then(|| under(home, settings.log.trim()));
        Self {
            store: Scheduler::at(under(home, &settings.path)),
            home: home.to_owned(),
            observability: config.observability.clone(),
            log: RunLog::at(log),
            settings,
            stop: Stop::default(),
        }
    }

    /// The runner for `home`, with the user config under it.
    pub fn under_home(home: &Path) -> Result<Self, ConfigError> {
        Ok(Self::with_config(home, &user_config(home)?))
    }

    /// The runner for the user's own home, or `None` when there is none.
    pub fn for_user() -> Option<Result<Self, ConfigError>> {
        crate::config::home_dir().map(|home| Self::under_home(&home))
    }

    /// Log and trace a job the user cancelled (`agent86 schedule cancel`).
    pub fn cancelled(&self, id: &str) {
        self.log
            .write(Timestamp::now(), &format!("{id} cancelled by the user"));
        self.record(
            None,
            "job_cancelled",
            vec![("job_id", json!(id)), ("by", json!("user"))],
        );
    }

    /// Record one of the runner's own trace events (redacted like every other).
    fn record(&self, session: Option<&str>, kind: &str, fields: Vec<(&str, serde_json::Value)>) {
        crate::observability::Recorder::from_config(&self.observability).event(
            session.unwrap_or("schedule"),
            kind,
            fields,
        );
    }

    /// The config paths a run of a job in `workspace` reads.
    pub fn config_paths(&self, workspace: &Path) -> ConfigPaths {
        ConfigPaths {
            user: Some(self.home.join(".agent86").join("config.toml")),
            project: workspace.join(".agent86").join("config.toml"),
            project_trust: crate::config::ProjectTrust::Restricted,
        }
    }

    /// One pass (`agent86 schedule tick`): under the run lock, mark dead runs
    /// `interrupted`, mark one-shots past their grace window `missed`, then run
    /// every job that is due, once each, in store order (decision 5).
    pub fn tick(&self, now: Timestamp) -> Result<TickReport, StoreError> {
        let RunLock::Held(_lock) = self.store.try_run_lock()? else {
            return Ok(TickReport {
                busy: true,
                ..TickReport::default()
            });
        };
        let mut report = TickReport::default();
        let grace_s = self.settings.grace_s;
        let expiry = self.settings.park_expiry_h;
        let expiry_note = expired_note(expiry);
        let expire_after = jiff::SignedDuration::from_hours(expiry.min(i64::MAX as u64) as i64);
        let mut expired = Vec::new();
        let due = self.store.update(|jobs| {
            let mut due = Vec::new();
            for job in jobs.iter_mut() {
                if let Some(run) = job.last_run.as_mut() {
                    if run.status == RunStatus::Running {
                        run.status = RunStatus::Interrupted;
                        run.ended_at = Some(now);
                        run.pid = None;
                        report.interrupted.push(job.id.clone());
                    }
                    let parked_at = run.ended_at.unwrap_or(run.started_at);
                    let waited = parked_at
                        .checked_add(expire_after)
                        .is_ok_and(|deadline| deadline <= now);
                    if run.status == RunStatus::Parked && waited {
                        run.status = RunStatus::Expired;
                        run.ended_at = Some(now);
                        run.output = Some(expiry_note.clone());
                        report.expired.push(job.id.clone());
                        if let Some(session) = run.session_id.clone() {
                            expired.push((job.clone(), session));
                        }
                    }
                }
                let Some(next_fire) = job.next_fire.filter(|_| job.enabled) else {
                    continue;
                };
                let decision = match job.schedule.due(next_fire, now, grace_s) {
                    Ok(decision) => decision,
                    // A hand-edited job with a schedule that cannot be computed
                    // (a time zone gone from the system) waits to be fixed.
                    Err(_) => continue,
                };
                match decision {
                    Due::NotYet => {}
                    Due::Missed => {
                        job.next_fire = None;
                        job.enabled = false;
                        job.last_run = Some(RunRecord {
                            status: RunStatus::Missed,
                            session_id: None,
                            started_at: now,
                            ended_at: Some(now),
                            pid: None,
                            cost_usd: None,
                            output: Some(format!("missed its time, {next_fire}")),
                        });
                        report.missed.push(job.id.clone());
                    }
                    Due::Fire { .. }
                        if job
                            .last_run
                            .as_ref()
                            .is_some_and(|run| run.status.holds_job()) =>
                    {
                        // Skipped, not queued: the fire after this one still comes.
                        if let Ok(Some(next)) = job.schedule.advance_after(next_fire, now) {
                            job.next_fire = Some(next);
                        }
                        report.held.push(job.id.clone());
                    }
                    Due::Fire { next } => due.push((job.id.clone(), next)),
                }
            }
            Ok(due)
        })?;
        // The expired runs' steps are answered as declined, so their sessions are
        // valid histories again; best effort, since a new turn in the session
        // does the same.
        for (job, session) in expired {
            self.decline_session(&job, &session, &expiry_note);
        }
        self.note_pass(&report, now);
        for (id, next) in due {
            if self.stop.requested() {
                break;
            }
            match self.run_locked(&id, Fire::Scheduled { next }, now) {
                Ok(record) => report.ran.push((id, record)),
                // Removed, or started by hand, since the pass looked: not due now.
                Err(StoreError::NoJob { .. } | StoreError::Held { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(report)
    }

    /// Run job `id` once, now (`agent86 schedule run`), under the run lock. A job
    /// that does not exist, or whose last run is still running or parked, is
    /// refused with an error and nothing recorded; so is a run while another holds
    /// the lock. Otherwise the run's record is returned, whatever its status.
    pub fn run_job(&self, id: &str, fire: Fire, now: Timestamp) -> Result<RunRecord, StoreError> {
        let RunLock::Held(_lock) = self.store.try_run_lock()? else {
            return Err(StoreError::RunBusy);
        };
        self.run_locked(id, fire, now)
    }

    fn run_locked(&self, id: &str, fire: Fire, now: Timestamp) -> Result<RunRecord, StoreError> {
        let session_id = crate::turn::new_session_id();
        let started = running(session_id.clone(), now);
        let job = self.store.update(|jobs| {
            let job = find(jobs, id)?;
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
        let ended = match self.prepare(&job) {
            Err(message) => Ended::failed(message),
            Ok(prepared) => {
                let mut state = AgentState::new();
                state.session_id = session_id;
                self.fresh_turn(&job, prepared, &mut state)
            }
        };
        let record = self.finish(id, started, ended, now)?;
        let how = match fire {
            Fire::Now => "ran by hand",
            Fire::Scheduled { .. } => "ran",
        };
        self.log_run(id, how, &record);
        // A run started by hand is watched by whoever started it.
        if let Fire::Scheduled { .. } = fire {
            self.notify(&job, record.status, record.output.as_deref().unwrap_or(""));
        }
        Ok(record)
    }

    /// Tell the user about a run of `job` that ended `status`, if the job's
    /// `notify` (else `[schedule] notify`) wants it; a notifier that fails is
    /// logged, never more.
    fn notify(&self, job: &Job, status: RunStatus, output: &str) {
        let setting = job.notify.unwrap_or(self.settings.notify);
        if !setting.wants(status) {
            return;
        }
        let notification = notification(job, status, output);
        if let Err(error) = crate::notify::send(&notification) {
            self.log.write(
                Timestamp::now(),
                &format!("{} notification not sent: {error}", job.id),
            );
        }
    }

    /// The run log's line for a run that ended.
    fn log_run(&self, id: &str, how: &str, record: &RunRecord) {
        let session = record.session_id.as_deref().unwrap_or("-");
        let cost = record
            .cost_usd
            .filter(|cost| *cost > 0.0)
            .map_or_else(String::new, |cost| format!(", ${cost:.4}"));
        self.log.write(
            record.ended_at.unwrap_or(record.started_at),
            &format!(
                "{id} {how}: {} (session {session}{cost})",
                record.status.as_str()
            ),
        );
    }

    /// The run log's lines and the trace events for what a pass found, besides
    /// the runs it made.
    fn note_pass(&self, report: &TickReport, now: Timestamp) {
        let jobs = self.store.load().unwrap_or_default();
        let session_of = |id: &str| {
            jobs.iter()
                .find(|job| job.id == id)
                .and_then(|job| job.last_run.as_ref())
                .and_then(|run| run.session_id.clone())
        };
        for (ids, status) in [
            (&report.interrupted, RunStatus::Interrupted),
            (&report.expired, RunStatus::Expired),
            (&report.missed, RunStatus::Missed),
        ] {
            for job in jobs.iter().filter(|job| ids.contains(&job.id)) {
                let output = job.last_run.as_ref().and_then(|run| run.output.as_deref());
                self.notify(job, status, output.unwrap_or(""));
            }
        }
        for (ids, kind, line) in [
            (
                &report.interrupted,
                "job_interrupted",
                "its last run's process ended while it ran; `agent86 schedule continue` continues it",
            ),
            (
                &report.expired,
                "job_expired",
                "its parked run waited too long and expired; its step was declined",
            ),
            (&report.missed, "job_missed", "missed its time, and is disabled"),
            (&report.held, "job_skipped", "skipped, its last run is waiting for the user"),
        ] {
            for id in ids {
                self.log.write(now, &format!("{id} {line}"));
                self.record(session_of(id).as_deref(), kind, vec![("job_id", json!(id))]);
            }
        }
    }

    /// Continue job `id`'s last run (`agent86 schedule continue`): one that was
    /// interrupted, stopped by the breaker, failed, parked, or expired, from its
    /// last saved step (checkpointing tier 2), in the same session. With
    /// `prompt` (a terminal), the run's questions are asked there, a parked
    /// step's first; without, the run parks as a scheduled run does, and a parked
    /// run is refused. Refused, with nothing recorded, when the run cannot be
    /// continued.
    pub fn continue_job(
        &self,
        id: &str,
        now: Timestamp,
        prompt: Option<crate::approval::ApprovalPrompt>,
    ) -> Result<RunRecord, StoreError> {
        let RunLock::Held(_lock) = self.store.try_run_lock()? else {
            return Err(StoreError::RunBusy);
        };
        let job = self
            .store
            .get(id)?
            .ok_or_else(|| StoreError::NoJob { id: id.to_owned() })?;
        let refuse = |why: String| {
            Err(StoreError::NotContinuable {
                id: id.to_owned(),
                why,
            })
        };
        let Some(last) = job.last_run.clone() else {
            return refuse("it has not run yet".into());
        };
        let continuable = matches!(
            last.status,
            RunStatus::Interrupted
                | RunStatus::Stopped
                | RunStatus::Failed
                | RunStatus::Parked
                | RunStatus::Expired
        );
        let Some(session_id) = last.session_id.clone().filter(|_| continuable) else {
            return refuse(format!("its last run is {}", last.status.as_str()));
        };
        let mut prepared = match self.prepare(&job) {
            Ok(prepared) => prepared,
            Err(message) => return refuse(message),
        };
        if let Some(prompt) = prompt {
            prepared.harness.gate.prompt = Some(prompt);
            prepared.harness.gate.set_parking(false);
        }
        let Some(mut state) = prepared
            .store
            .as_ref()
            .and_then(|store| store.load(&session_id).ok().flatten())
        else {
            return refuse(format!(
                "its session {session_id} is not in the memory database"
            ));
        };
        let continuation = match prepared.harness.continuable(&state) {
            Ok(continuation) => continuation,
            Err(error) => return refuse(error.0),
        };
        let budget = prepared.harness.max_steps();
        if continuation.steps() >= budget {
            return refuse(format!(
                "the turn has already taken {} steps, its whole budget of {budget}",
                continuation.steps()
            ));
        }
        let started = running(session_id.clone(), now);
        self.store.update(|jobs| {
            let job = find(jobs, id)?;
            // Unchanged since it was read, else someone else got there first.
            if job.last_run.as_ref() != Some(&last) {
                return Err(StoreError::NotContinuable {
                    id: id.to_owned(),
                    why: "its last run changed meanwhile".into(),
                });
            }
            job.last_run = Some(started.clone());
            Ok(())
        })?;
        let Prepared {
            harness,
            store,
            runtime,
        } = prepared;
        self.stop.watch(Some(harness.cancel.clone()));
        let result = runtime.block_on(harness.continue_turn(&mut state, &continuation, |_| {}));
        self.stop.watch(None);
        save(store.as_ref(), &state);
        let ended = self.ended(&job, &harness, &state, result);
        let record = self.finish(id, started, ended, now)?;
        self.log_run(id, "continued", &record);
        Ok(record)
    }

    /// The daemon (`agent86 schedule daemon`): a tick, then sleep until the next
    /// fire or `[schedule] tick_s`, whichever is sooner, until a stop is requested. `notice`
    /// hears about each pass that did something, and about a pass that failed (a
    /// store mid-edit, say), after which the daemon carries on at the next tick.
    pub fn daemon(&self, mut notice: impl FnMut(Result<&TickReport, &StoreError>)) {
        let tick = Duration::from_secs(self.settings.tick_s());
        while !self.stop.requested() {
            let wake = match self.tick(Timestamp::now()) {
                Ok(report) => {
                    let did = !report.ran.is_empty()
                        || !report.interrupted.is_empty()
                        || !report.missed.is_empty()
                        || !report.expired.is_empty();
                    if did {
                        notice(Ok(&report));
                    }
                    // A busy lock (a manual run) is retried soon, not in a minute.
                    let soonest = if report.busy {
                        Duration::from_secs(5)
                    } else {
                        tick
                    };
                    self.next_wake().map_or(soonest, |wait| wait.min(soonest))
                }
                Err(error) => {
                    self.log
                        .write(Timestamp::now(), &format!("a pass failed: {error}"));
                    notice(Err(&error));
                    tick
                }
            };
            self.sleep(wake);
        }
    }

    /// How long until the soonest enabled job's next fire, if the store reads.
    fn next_wake(&self) -> Option<Duration> {
        let next = self
            .store
            .load()
            .ok()?
            .iter()
            .filter(|job| job.enabled)
            .filter_map(|job| job.next_fire)
            .min()?;
        Some(Duration::try_from(Timestamp::now().duration_until(next)).unwrap_or(Duration::ZERO))
    }

    /// Sleep for `duration`, waking early for a stop.
    fn sleep(&self, duration: Duration) {
        let step = Duration::from_millis(100);
        let deadline = std::time::Instant::now() + duration;
        while !self.stop.requested() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(step));
        }
    }

    /// Record a run's end, and return its record.
    fn finish(
        &self,
        id: &str,
        started: RunRecord,
        ended: Ended,
        now: Timestamp,
    ) -> Result<RunRecord, StoreError> {
        let record = RunRecord {
            status: ended.status,
            ended_at: Some(Timestamp::now().max(now)),
            pid: None,
            cost_usd: ended.cost_usd,
            output: Some(clip_output(&crate::secrets::redact(&ended.output, &[]))),
            ..started
        };
        // Onto the job, unless it is gone or a later run replaced this one's record.
        self.store.update(|jobs| {
            if let Some(job) = jobs.iter_mut().find(|job| job.id == id) {
                let ours = job.last_run.as_ref().is_some_and(|run| {
                    run.session_id == record.session_id && run.started_at == record.started_at
                });
                if ours {
                    job.last_run = Some(record.clone());
                }
            }
            Ok(())
        })?;
        Ok(record)
    }

    /// Everything before a turn: the checks, the job's config, the harness, and
    /// its scope. An error is the run's failure.
    fn prepare(&self, job: &Job) -> Result<Prepared, String> {
        let workspace = &job.workspace;
        if !workspace.is_dir() {
            return Err(format!(
                "the workspace {} is gone",
                crate::tools::display_path(workspace)
            ));
        }
        let mut paths = self.config_paths(workspace);
        if ProjectState::of(&paths) != job.project {
            return Err(project_changed(workspace));
        }
        paths.project_trust = job.project.trust();
        let overrides = Overrides {
            model: job.model.clone(),
            ..Overrides::default()
        };
        let mut config = load_config(&paths, &overrides).map_err(|error| error.to_string())?;
        config.guardrails.approval = job.approval;

        let specialty = match &job.agent {
            None => None,
            Some(_) if !config.agents.enabled => {
                return Err("specialist sub-agents are off ([agents] enabled = false)".into())
            }
            Some(name) => {
                let found = crate::agents_def::discover(workspace, Some(&self.home));
                let specialty = found
                    .get(name)
                    .ok_or_else(|| format!("no specialist sub-agent named '{name}'"))?;
                Some(Arc::clone(specialty))
            }
        };
        // The job's model, else its specialty's, else `[schedule] default_model`,
        // else `[model] default`.
        if job.model.is_none() {
            let default = self.settings.default_model.trim();
            if let Some(model) = specialty.as_ref().and_then(|s| s.model.clone()) {
                config.model.default = model;
            } else if !default.is_empty() {
                config.model.default = default.to_owned();
            }
        }

        let assembly =
            assemble_in(&config, workspace, None, None).map_err(|error| match error {
                SetupError::Model(message) | SetupError::Workspace(message) => message,
            })?;
        let mut harness = assembly.harness;
        // Nobody is here: a call that would be asked about parks the run.
        harness.gate.set_parking(true);
        if let Some(specialty) = &specialty {
            // A project specialty must have been approved already: nobody is here
            // to approve it, and the gate has no prompt.
            harness.approve_main_specialty(specialty, &job.task)?;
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
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("could not start the async runtime: {error}"))?;
        Ok(Prepared {
            harness,
            store: assembly.store,
            runtime,
        })
    }

    /// The job's task as a new turn in `state`'s fresh session.
    fn fresh_turn(&self, job: &Job, prepared: Prepared, state: &mut AgentState) -> Ended {
        let Prepared {
            harness,
            store,
            runtime,
        } = prepared;
        save(store.as_ref(), state);
        if self.stop.requested() {
            return Ended::interrupted();
        }
        self.stop.watch(Some(harness.cancel.clone()));
        let result = runtime.block_on(harness.run_turn_events(state, &job.task, &job.task, |_| {}));
        self.stop.watch(None);
        save(store.as_ref(), state);
        self.ended(job, &harness, state, result)
    }

    /// How a turn ended, with its `job_run` trace event recorded.
    fn ended(
        &self,
        job: &Job,
        harness: &Harness,
        state: &AgentState,
        result: Result<String, HarnessError>,
    ) -> Ended {
        let cost_usd = state.last_turn.as_ref().map(|turn| turn.cost_usd);
        let parked = state
            .open_turn
            .as_ref()
            .and_then(|open| open.parked.as_ref());
        let (status, output) = match (&result, parked) {
            (Ok(_), Some(parked)) => (RunStatus::Parked, parked.question.clone()),
            _ => self.status_of(harness, state, &result),
        };
        if let Some(parked) = parked {
            harness.recorder.event(
                &state.session_id,
                "job_parked",
                vec![("job_id", json!(job.id)), ("tool", json!(parked.tool))],
            );
        }
        let turn = state.last_turn.as_ref();
        harness.recorder.event(
            &state.session_id,
            "job_run",
            vec![
                ("job_id", json!(job.id)),
                ("status", json!(status.as_str())),
                ("steps", json!(state.step_count())),
                (
                    "input_tokens",
                    json!(turn.map_or(0, |turn| turn.input_tokens)),
                ),
                (
                    "output_tokens",
                    json!(turn.map_or(0, |turn| turn.output_tokens)),
                ),
                ("cost_usd", json!(cost_usd.unwrap_or(0.0))),
            ],
        );
        Ended {
            status,
            cost_usd,
            output,
        }
    }

    /// The status and output of a turn that did not park.
    fn status_of(
        &self,
        harness: &Harness,
        state: &AgentState,
        result: &Result<String, HarnessError>,
    ) -> (RunStatus, String) {
        match result {
            // A stop cancels the turn at a safe point, which ends it without an
            // error; it is continuable, like a crash.
            _ if self.stop.requested() => (
                RunStatus::Interrupted,
                "stopped by the daemon's shutdown".to_owned(),
            ),
            Ok(_) => (
                RunStatus::Ok,
                harness
                    .guardrails
                    .inspect_egress(final_answer(&state.messages))
                    .1,
            ),
            Err(error @ HarnessError::CircuitTripped(_)) => (RunStatus::Stopped, error.to_string()),
            Err(error) => (RunStatus::Failed, error.to_string()),
        }
    }

    /// Answer a parked session's step as declined with `reason`, and save it.
    fn decline_session(&self, job: &Job, session_id: &str, reason: &str) {
        let Ok(prepared) = self.prepare(job) else {
            return;
        };
        let Some(store) = prepared.store.as_ref() else {
            return;
        };
        if let Ok(Some(mut state)) = store.load(session_id) {
            if crate::agent::decline_parked(&mut state, reason) {
                save(Some(store), &state);
            }
        }
    }
}

/// The notification for a run of `job` that ended `status`: the task as the
/// title, what happened and what to do as the body.
pub fn notification(job: &Job, status: RunStatus, output: &str) -> crate::notify::Notification {
    let mut task: String = job.task.chars().take(60).collect();
    if job.task.chars().count() > 60 {
        task.push('…');
    }
    let last_line = output
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let id = &job.id;
    let body = match status {
        RunStatus::Ok => format!("{id} finished. agent86 schedule show {id} has its answer."),
        RunStatus::Parked => format!(
            "{id} is waiting for you: {last_line} Run agent86 schedule continue {id} at a terminal."
        ),
        RunStatus::Failed => format!("{id} failed: {last_line}"),
        RunStatus::Stopped => {
            format!("{id} hit a limit: {last_line} agent86 schedule continue {id} carries it on.")
        }
        RunStatus::Interrupted => {
            format!("{id} was interrupted. agent86 schedule continue {id} carries it on.")
        }
        RunStatus::Expired => format!("{id} waited too long for you; its step was declined."),
        RunStatus::Missed => format!("{id} missed its time and is disabled."),
        RunStatus::Running => format!("{id} is running."),
    };
    crate::notify::Notification::new(&format!("agent86: {task}"), &body)
}

/// What an expired run's step is answered with, and its record says.
pub fn expired_note(hours: u64) -> String {
    format!("parked for {hours} hours with no answer")
}

fn running(session_id: String, now: Timestamp) -> RunRecord {
    RunRecord {
        status: RunStatus::Running,
        session_id: Some(session_id),
        started_at: now,
        ended_at: None,
        pid: Some(std::process::id()),
        cost_usd: None,
        output: None,
    }
}

fn find<'a>(jobs: &'a mut [Job], id: &str) -> Result<&'a mut Job, StoreError> {
    jobs.iter_mut()
        .find(|job| job.id == id)
        .ok_or_else(|| StoreError::NoJob { id: id.to_owned() })
}

fn save(store: Option<&SessionStore>, state: &AgentState) {
    if let Some(store) = store {
        let _ = store.persist(state);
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

    fn interrupted() -> Self {
        Self {
            status: RunStatus::Interrupted,
            cost_usd: None,
            output: "stopped by the daemon's shutdown".into(),
        }
    }
}

/// The user's own config, without a project layer: what jobs and the runner
/// start from.
pub fn user_config(home: &Path) -> Result<crate::config::Config, ConfigError> {
    let paths = ConfigPaths {
        user: Some(home.join(".agent86").join("config.toml")),
        // No project: the runner is the user's, whichever directory it runs in.
        project: home.join(".agent86").join(".no-project.toml"),
        project_trust: crate::config::ProjectTrust::Restricted,
    };
    load_config(&paths, &Overrides::default())
}
