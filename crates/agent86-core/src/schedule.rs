//! Scheduled jobs' store, beyond Python (`docs/scheduling.md`).
//!
//! Jobs live in `~/.agent86/schedule.json` (decision 1), never in the memory
//! database, whose schema is Python's: one JSON document, `{"version": 1, "jobs":
//! [...]}`, holding each job's definition and the record of its last run. When a
//! job fires is decided by [`crate::schedule_time`]; running one is the binary's
//! (`schedule_run`). The store is here, in the core crate, because the schedule
//! tools (`tools::schedule`) write it from a session.
//!
//! Several processes touch the store: a session creating a job, the CLI's
//! commands, and the runner recording a run (decision 9). Every change is a
//! read-modify-write under an exclusive OS lock on `schedule.json.lock` (left in
//! place: deleting a lock file reopens the race it closes; the OS releases the
//! lock when a process dies, so it never goes stale), held only for that change,
//! never across a turn. The new text goes to a temporary file that is renamed over
//! the old, so a reader, which takes no lock, sees the old store or the new one.
//!
//! Unlike `acp-sessions.json`, a store that cannot be read is an error, never an
//! empty list: writing over it would delete the user's jobs. So is a lock that
//! stays held past [`LOCK_WAIT`]. Only a file system that has no locks at all is
//! written without one.

use crate::schedule_time::{Schedule, ScheduleError};
use crate::types::ApprovalMode;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The store's name, under `~/.agent86`.
pub const FILE_NAME: &str = "schedule.json";

/// The run lock's name, beside the store.
pub const RUN_LOCK_NAME: &str = "schedule-run.lock";

/// The store's format. A store with a higher version was written by a newer
/// agent86 and is read, but never written.
pub const VERSION: u32 = 1;

/// How long a change waits for another process's change to finish.
pub const LOCK_WAIT: Duration = Duration::from_secs(5);

/// The most of a run's answer kept on its job (decision 9).
pub const MAX_OUTPUT_CHARS: usize = 2_000;

/// A job: what to run, when, where, and with what authority.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    /// `job-` and eight hex digits, unique in the store.
    pub id: String,
    /// The turn's goal, as the user or the model wrote it.
    pub task: String,
    pub schedule: Schedule,
    /// The workspace the run is jailed to: the creating session's own (decision 6).
    pub workspace: PathBuf,
    /// The model (`provider:model`), or the configured default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `ask` (the default: the run parks at its first side effect), `deny`, or
    /// `auto` (decision 4).
    #[serde(default = "default_approval")]
    pub approval: ApprovalMode,
    /// A specialty whose scope and prompt the run takes (`run --agent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// A tool allowlist, for a job with no specialty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// When the user is told about a run, overriding `[schedule] notify`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<Notify>,
    /// The project file's state when the job was created; a run whose project
    /// differs fails (decision 6).
    pub project: ProjectState,
    #[serde(with = "crate::schedule_time::timestamp_text")]
    pub created_at: Timestamp,
    pub created_by: CreatedBy,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When the job fires next; `None` once a one-shot has fired or been missed.
    #[serde(
        default,
        with = "crate::schedule_time::optional_timestamp_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub next_fire: Option<Timestamp>,
    #[serde(default)]
    pub run_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<RunRecord>,
}

fn default_approval() -> ApprovalMode {
    ApprovalMode::Ask
}

fn default_true() -> bool {
    true
}

/// What a job's definition may not be, worded for whoever wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobError(pub String);

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JobError {}

impl From<ScheduleError> for JobError {
    fn from(error: ScheduleError) -> Self {
        Self(error.0)
    }
}

/// The parts of a new job its creator chooses; [`Job::new`] fills in the rest.
#[derive(Debug, Clone)]
pub struct NewJob {
    pub task: String,
    pub schedule: Schedule,
    pub workspace: PathBuf,
    pub model: Option<String>,
    pub approval: ApprovalMode,
    pub agent: Option<String>,
    pub tools: Option<Vec<String>>,
    pub notify: Option<Notify>,
    pub project: ProjectState,
    pub created_by: CreatedBy,
}

impl Job {
    /// A job created at `now`, checked, with its first fire computed. `min_every_s`
    /// is the tick (`[schedule] tick_s`). The id is assigned when the store adds it.
    pub fn new(new: NewJob, now: Timestamp, min_every_s: u64) -> Result<Job, JobError> {
        if new.task.trim().is_empty() {
            return Err(JobError("the task is empty".into()));
        }
        if new.agent.is_some() && new.tools.is_some() {
            return Err(JobError(
                "name a specialty (agent) or a tool list (tools), not both".into(),
            ));
        }
        if new.tools.as_ref().is_some_and(Vec::is_empty) {
            return Err(JobError(
                "tools must name at least one tool; leave it out for every tool".into(),
            ));
        }
        if !new.workspace.is_absolute() {
            return Err(JobError("the workspace must be an absolute path".into()));
        }
        new.schedule.validate(min_every_s)?;
        let next_fire = new.schedule.first_fire(now)?;
        Ok(Job {
            id: String::new(),
            task: new.task,
            schedule: new.schedule,
            workspace: new.workspace,
            model: new.model,
            approval: new.approval,
            agent: new.agent,
            tools: new.tools,
            notify: new.notify,
            project: new.project,
            created_at: now,
            created_by: new.created_by,
            enabled: true,
            next_fire: Some(next_fire),
            run_count: 0,
            last_run: None,
        })
    }
}

/// When the user hears about a job's runs (decided 2026-12-14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Notify {
    /// Runs that need the user: every end but `ok`.
    Attention,
    Always,
    Never,
}

impl Notify {
    /// As written in the config and the store.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Attention => "attention",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    /// Parse `attention`, `always`, or `never`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "attention" => Some(Self::Attention),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }

    /// Whether a run that ended `status` is told about under this setting. A
    /// run still `running` never is. Under `attention`, every end but `ok`:
    /// failed, stopped, parked, expired, interrupted, and missed all need the
    /// user to look or act.
    pub fn wants(self, status: RunStatus) -> bool {
        match self {
            _ if status == RunStatus::Running => false,
            Self::Always => true,
            Self::Never => false,
            Self::Attention => status != RunStatus::Ok,
        }
    }
}

/// The project file as it stood when a job was created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProjectState {
    /// No project file, or one with nothing that needs trust.
    None,
    /// Trusted, with the SHA-256 of the bytes the user trusted.
    Trusted { sha256: String },
    /// Present and not trusted, with the SHA-256 of its bytes then: only its
    /// trust-free settings applied.
    Restricted { sha256: String },
}

impl ProjectState {
    /// The project file under `paths` as it stands now, as [`trust::file_state`]
    /// reads it: never asking, and counting only a remembered yes.
    ///
    /// [`trust::file_state`]: crate::trust::file_state
    pub fn of(paths: &crate::config::ConfigPaths) -> Self {
        match crate::trust::file_state(paths) {
            None => Self::None,
            Some((sha256, true)) => Self::Trusted { sha256 },
            Some((sha256, false)) => Self::Restricted { sha256 },
        }
    }

    /// The trust a run under this state loads the project file with.
    pub fn trust(&self) -> crate::config::ProjectTrust {
        match self {
            Self::None | Self::Trusted { .. } => crate::config::ProjectTrust::Trusted,
            Self::Restricted { .. } => crate::config::ProjectTrust::Restricted,
        }
    }
}

/// Who made a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum CreatedBy {
    /// `agent86 schedule add`.
    User,
    /// `schedule_create`, approved in the session named.
    Model { session_id: String },
}

/// The record of a job's latest run (decision 9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(with = "crate::schedule_time::timestamp_text")]
    pub started_at: Timestamp,
    #[serde(
        default,
        with = "crate::schedule_time::optional_timestamp_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub ended_at: Option<Timestamp>,
    /// The running process, while `running`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// The answer or the error, redacted, cut to [`MAX_OUTPUT_CHARS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

/// How a run ended, or that it has not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Recorded before the turn starts, so a crash never fires an occurrence twice.
    Running,
    Ok,
    Failed,
    /// The breaker ended it; continuable.
    Stopped,
    /// Waiting on the user.
    Parked,
    /// Parked past `[schedule] park_expiry_h`.
    Expired,
    /// Its process died while it ran.
    Interrupted,
    /// A one-shot past its grace window.
    Missed,
}

impl RunStatus {
    /// The status as stored and shown.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Parked => "parked",
            Self::Expired => "expired",
            Self::Interrupted => "interrupted",
            Self::Missed => "missed",
        }
    }

    /// Whether a run in this state holds its job back from firing (decision 5).
    pub fn holds_job(self) -> bool {
        matches!(self, Self::Running | Self::Parked)
    }
}

/// Cut a run's output to [`MAX_OUTPUT_CHARS`], on a character boundary.
pub fn clip_output(text: &str) -> String {
    match text.char_indices().nth(MAX_OUTPUT_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// Why the store could not be read or changed.
#[derive(Debug)]
pub enum StoreError {
    /// The file exists and is not a store this build can read.
    Unreadable { path: PathBuf, reason: String },
    /// Written by a newer agent86, so this one will not write it.
    Newer { path: PathBuf, version: u32 },
    /// Another process held the lock past [`LOCK_WAIT`].
    Busy { path: PathBuf },
    /// No job has this id.
    NoJob { id: String },
    /// The job's last run is still running or parked, so it cannot start another.
    Held { id: String, status: RunStatus },
    /// Another run holds the run lock.
    RunBusy,
    /// The job's last run cannot be continued, and why.
    NotContinuable { id: String, why: String },
    Io {
        path: PathBuf,
        error: std::io::Error,
    },
    /// The change itself was refused.
    Job(JobError),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable { path, reason } => write!(
                f,
                "cannot read the scheduled jobs in {}: {reason}; fix or move the file",
                path.display()
            ),
            Self::Newer { path, version } => write!(
                f,
                "{} was written by a newer agent86 (format {version}); update agent86 to change it",
                path.display()
            ),
            Self::Busy { path } => write!(
                f,
                "another agent86 is changing {}; try again",
                path.display()
            ),
            Self::Io { path, error } => write!(f, "cannot write {}: {error}", path.display()),
            Self::NoJob { id } => write!(f, "no scheduled job '{id}'"),
            Self::Held {
                id,
                status: RunStatus::Parked,
            } => write!(
                f,
                "job '{id}' has a run waiting for you; continue it before starting another"
            ),
            Self::Held { id, .. } => write!(f, "job '{id}' is already running"),
            Self::RunBusy => write!(
                f,
                "another scheduled run is in progress; try again when it ends"
            ),
            Self::NotContinuable { id, why } => {
                write!(f, "job '{id}' cannot be continued: {why}")
            }
            Self::Job(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<JobError> for StoreError {
    fn from(error: JobError) -> Self {
        Self::Job(error)
    }
}

#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    #[serde(default)]
    jobs: Vec<Job>,
}

/// The run lock's state ([`Scheduler::try_run_lock`]).
#[derive(Debug)]
pub enum RunLock {
    /// Ours until dropped; `None` on a file system with no locks.
    Held(Option<File>),
    /// Another process is running a job.
    Busy,
}

/// The job store: a handle on one `schedule.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scheduler {
    file: PathBuf,
}

impl Scheduler {
    /// The store under `home` (`<home>/.agent86/schedule.json`). Tests pass a
    /// temporary directory, so they never touch the user's.
    pub fn under_home(home: &Path) -> Self {
        Self::at(home.join(".agent86").join(FILE_NAME))
    }

    /// The store at `file` (`[schedule] path`).
    pub fn at(file: PathBuf) -> Self {
        Self { file }
    }

    /// The user's store, or `None` when there is no home directory.
    pub fn for_user() -> Option<Self> {
        crate::config::home_dir().map(|home| Self::under_home(&home))
    }

    /// The store's file.
    pub fn path(&self) -> &Path {
        &self.file
    }

    /// Every job, in the order they were added. A missing file is an empty store.
    pub fn load(&self) -> Result<Vec<Job>, StoreError> {
        Ok(self
            .read()?
            .map(|document| document.jobs)
            .unwrap_or_default())
    }

    /// The job with `id`.
    pub fn get(&self, id: &str) -> Result<Option<Job>, StoreError> {
        Ok(self.load()?.into_iter().find(|job| job.id == id))
    }

    /// Add `job` under a new id, which is returned.
    pub fn add(&self, mut job: Job) -> Result<String, StoreError> {
        self.update(|jobs| {
            job.id = fresh_id(jobs);
            let id = job.id.clone();
            jobs.push(job);
            Ok(id)
        })
    }

    /// Remove the job with `id`, returning it, or `None` when there is none.
    pub fn remove(&self, id: &str) -> Result<Option<Job>, StoreError> {
        self.update(|jobs| {
            Ok(jobs
                .iter()
                .position(|job| job.id == id)
                .map(|at| jobs.remove(at)))
        })
    }

    /// Change the store under its lock: read it, let `change` edit the jobs, and
    /// write the result in one rename. Nothing is written when `change` fails, and
    /// a store that cannot be read is never written over.
    pub fn update<R>(
        &self,
        change: impl FnOnce(&mut Vec<Job>) -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        let dir = self.file.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).map_err(|error| self.io(error))?;
        // Held to the end of this function; dropping the file releases the lock.
        let _lock = self.lock()?;
        let mut jobs = self.load()?;
        let result = change(&mut jobs)?;
        self.write(&jobs)?;
        Ok(result)
    }

    fn read(&self) -> Result<Option<Document>, StoreError> {
        let text = match std::fs::read_to_string(&self.file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(self.io(error)),
        };
        let document: Document =
            serde_json::from_str(&text).map_err(|error| StoreError::Unreadable {
                path: self.file.clone(),
                reason: error.to_string(),
            })?;
        if document.version > VERSION {
            return Err(StoreError::Newer {
                path: self.file.clone(),
                version: document.version,
            });
        }
        Ok(Some(document))
    }

    fn write(&self, jobs: &[Job]) -> Result<(), StoreError> {
        let document = Document {
            version: VERSION,
            jobs: jobs.to_vec(),
        };
        let mut text =
            serde_json::to_string_pretty(&document).map_err(|error| StoreError::Unreadable {
                path: self.file.clone(),
                reason: error.to_string(),
            })?;
        text.push('\n');
        // Per process, so a writer that went ahead without a lock (a file system
        // with none) cannot share a temporary file with another.
        let staged = self
            .file
            .with_extension(format!("json.{}.tmp", std::process::id()));
        let written = write_private(&staged, text.as_bytes())
            .and_then(|()| std::fs::rename(&staged, &self.file));
        if let Err(error) = written {
            let _ = std::fs::remove_file(&staged);
            return Err(self.io(error));
        }
        Ok(())
    }

    /// The run lock (`schedule-run.lock` beside the store), held for the whole of
    /// a tick or a run, never waited for (decision 9): with `max_concurrent = 1`
    /// a second runner gives way at once. The OS releases it when its holder
    /// dies, which is how a run left `running` is known to be dead.
    pub fn try_run_lock(&self) -> Result<RunLock, StoreError> {
        let dir = self.file.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).map_err(|error| self.io(error))?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(RUN_LOCK_NAME))
            .map_err(|error| self.io(error))?;
        match file.try_lock() {
            Ok(()) => Ok(RunLock::Held(Some(file))),
            Err(TryLockError::WouldBlock) => Ok(RunLock::Busy),
            Err(TryLockError::Error(error)) if error.kind() == std::io::ErrorKind::Unsupported => {
                Ok(RunLock::Held(None))
            }
            Err(TryLockError::Error(error)) => Err(self.io(error)),
        }
    }

    /// The exclusive store lock, waiting up to [`LOCK_WAIT`]. `None` only on a file
    /// system that has no locks.
    fn lock(&self) -> Result<Option<File>, StoreError> {
        let path = self.file.with_extension("json.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|error| self.io(error))?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(StoreError::Busy {
                            path: self.file.clone(),
                        });
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::Error(error))
                    if error.kind() == std::io::ErrorKind::Unsupported =>
                {
                    return Ok(None);
                }
                Err(TryLockError::Error(error)) => return Err(self.io(error)),
            }
        }
    }

    fn io(&self, error: std::io::Error) -> StoreError {
        StoreError::Io {
            path: self.file.clone(),
            error,
        }
    }
}

/// Write `bytes` to a new file only the user can read where the OS has such
/// modes: a job's task and its last answer are the user's own.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// An id no job in `jobs` has.
fn fresh_id(jobs: &[Job]) -> String {
    loop {
        let id = format!("job-{}", &crate::turn::new_session_id()[..8]);
        if !jobs.iter().any(|job| job.id == id) {
            return id;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule_time::{parse_instant, Due};
    use serde_json::json;
    use std::sync::{Arc, Barrier};

    #[test]
    fn notify_settings_choose_which_ends_are_told() {
        use RunStatus::*;
        let all = [
            Running,
            Ok,
            Failed,
            Stopped,
            Parked,
            Expired,
            Interrupted,
            Missed,
        ];
        let told = |setting: Notify| -> Vec<RunStatus> {
            all.into_iter()
                .filter(|status| setting.wants(*status))
                .collect()
        };
        assert_eq!(
            told(Notify::Attention),
            [Failed, Stopped, Parked, Expired, Interrupted, Missed]
        );
        assert_eq!(
            told(Notify::Always),
            [Ok, Failed, Stopped, Parked, Expired, Interrupted, Missed]
        );
        assert!(told(Notify::Never).is_empty());
        for setting in [Notify::Attention, Notify::Always, Notify::Never] {
            assert_eq!(Notify::parse(setting.as_str()), Some(setting));
        }
        assert_eq!(Notify::parse("loud"), None);
    }

    fn temp_home(tag: &str) -> PathBuf {
        let home =
            std::env::temp_dir().join(format!("agent86-schedule-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn ts(text: &str) -> Timestamp {
        parse_instant(text).unwrap()
    }

    fn workspace() -> PathBuf {
        std::env::temp_dir().join("agent86-schedule-workspace")
    }

    fn new_job(task: &str) -> NewJob {
        NewJob {
            task: task.to_owned(),
            schedule: Schedule::Every { every_s: 900 },
            workspace: workspace(),
            model: None,
            approval: ApprovalMode::Ask,
            agent: None,
            tools: None,
            notify: None,
            project: ProjectState::None,
            created_by: CreatedBy::User,
        }
    }

    fn job(task: &str) -> Job {
        Job::new(new_job(task), ts("2026-12-14T10:00:00Z"), 60).unwrap()
    }

    #[test]
    fn a_new_job_is_checked_and_gets_its_first_fire() {
        let made = job("check the build");
        assert_eq!(made.next_fire, Some(ts("2026-12-14T10:15:00Z")));
        assert_eq!(made.approval, ApprovalMode::Ask);
        assert!(made.enabled && made.last_run.is_none() && made.run_count == 0);

        let now = ts("2026-12-14T10:00:00Z");
        let refuse = |change: fn(&mut NewJob)| {
            let mut new = new_job("task");
            change(&mut new);
            Job::new(new, now, 60).unwrap_err().0
        };
        assert_eq!(refuse(|new| new.task = "  ".into()), "the task is empty");
        assert!(refuse(|new| {
            new.agent = Some("reviewer".into());
            new.tools = Some(vec!["read_file".into()]);
        })
        .contains("not both"));
        assert!(refuse(|new| new.tools = Some(vec![])).contains("at least one tool"));
        assert!(refuse(|new| new.workspace = PathBuf::from("relative")).contains("absolute"));
        assert!(
            refuse(|new| new.schedule = Schedule::Every { every_s: 30 }).contains("at least 60")
        );
    }

    #[test]
    fn a_job_round_trips_through_its_stored_shape() {
        let mut made = job("summarize new issues");
        made.id = "job-0123abcd".into();
        made.model = Some("openai:gpt-5".into());
        made.tools = Some(vec!["read_file".into(), "web_fetch".into()]);
        made.notify = Some(Notify::Always);
        made.project = ProjectState::Trusted {
            sha256: "ab".repeat(32),
        };
        made.created_by = CreatedBy::Model {
            session_id: "0123456789ab".into(),
        };
        made.run_count = 3;
        made.last_run = Some(RunRecord {
            status: RunStatus::Parked,
            session_id: Some("ba9876543210".into()),
            started_at: ts("2026-12-14T10:15:00Z"),
            ended_at: Some(ts("2026-12-14T10:15:42Z")),
            pid: None,
            cost_usd: Some(0.0125),
            output: Some("waiting to write notes.md".into()),
        });
        let value = serde_json::to_value(&made).unwrap();
        assert_eq!(value["schedule"], json!({"kind": "every", "every_s": 900}));
        assert_eq!(
            value["project"],
            json!({"state": "trusted", "sha256": "ab".repeat(32)})
        );
        assert_eq!(
            value["created_by"],
            json!({"by": "model", "session_id": "0123456789ab"})
        );
        assert_eq!(value["next_fire"], "2026-12-14T10:15:00Z");
        assert_eq!(value["last_run"]["status"], "parked");
        assert_eq!(value["approval"], "ask");
        assert!(value["last_run"].get("pid").is_none());
        let back: Job = serde_json::from_value(value).unwrap();
        assert_eq!(back, made);

        // The fewest fields a hand-written job needs; the rest take defaults.
        let minimal: Job = serde_json::from_value(json!({
            "id": "job-00000001",
            "task": "t",
            "schedule": {"kind": "at", "at": "2026-12-15T09:00:00Z"},
            "workspace": "/w",
            "project": {"state": "none"},
            "created_at": "2026-12-14T10:00:00Z",
            "created_by": {"by": "user"}
        }))
        .unwrap();
        assert_eq!(minimal.approval, ApprovalMode::Ask);
        assert!(minimal.enabled && minimal.next_fire.is_none());
    }

    #[test]
    fn jobs_are_added_read_and_removed() {
        let home = temp_home("crud");
        let store = Scheduler::under_home(&home);
        assert_eq!(store.path(), home.join(".agent86").join("schedule.json"));
        assert!(store.load().unwrap().is_empty(), "no file is no jobs");
        let first = store.add(job("one")).unwrap();
        let second = store.add(job("two")).unwrap();
        assert!(first.starts_with("job-") && first.len() == 12, "{first}");
        assert_ne!(first, second);
        let tasks: Vec<_> = store.load().unwrap().into_iter().map(|j| j.task).collect();
        assert_eq!(tasks, ["one", "two"]);
        assert_eq!(store.get(&second).unwrap().unwrap().task, "two");
        assert_eq!(store.remove(&first).unwrap().unwrap().task, "one");
        assert!(store.remove(&first).unwrap().is_none());
        assert!(store.get(&first).unwrap().is_none());

        let text = std::fs::read_to_string(store.path()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(value["jobs"].as_array().unwrap().len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_failed_change_writes_nothing() {
        let home = temp_home("refused");
        let store = Scheduler::under_home(&home);
        store.add(job("kept")).unwrap();
        let before = std::fs::read_to_string(store.path()).unwrap();
        let refused = store.update(|jobs| {
            jobs.clear();
            Err::<(), _>(StoreError::Job(JobError("no".into())))
        });
        assert!(matches!(refused, Err(StoreError::Job(_))));
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), before);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn an_unreadable_or_newer_store_is_never_written_over() {
        let home = temp_home("unreadable");
        let store = Scheduler::under_home(&home);
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();

        std::fs::write(store.path(), "{ not json").unwrap();
        let error = store.add(job("lost?")).unwrap_err();
        assert!(matches!(error, StoreError::Unreadable { .. }), "{error}");
        assert!(error.to_string().contains("fix or move the file"));
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "{ not json");

        let newer = r#"{"version": 2, "jobs": []}"#;
        std::fs::write(store.path(), newer).unwrap();
        let error = store.add(job("lost?")).unwrap_err();
        assert!(
            matches!(error, StoreError::Newer { version: 2, .. }),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), newer);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn writers_racing_each_other_lose_no_job() {
        let home = temp_home("race");
        let store = Scheduler::under_home(&home);
        let count = 16;
        let start = Arc::new(Barrier::new(count));
        std::thread::scope(|scope| {
            for n in 0..count {
                let store = store.clone();
                let start = Arc::clone(&start);
                scope.spawn(move || {
                    start.wait();
                    store.add(job(&format!("job {n}"))).unwrap();
                });
            }
        });
        assert_eq!(store.load().unwrap().len(), count);
        // No temporary file is left behind.
        let leftovers: Vec<_> = std::fs::read_dir(store.path().parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_held_lock_makes_a_change_wait_and_then_proceed() {
        let home = temp_home("held");
        let store = Scheduler::under_home(&home);
        store.add(job("first")).unwrap();
        let lock = store.lock().unwrap().expect("this file system has locks");
        let started = Instant::now();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| store.add(job("second")));
            std::thread::sleep(Duration::from_millis(200));
            drop(lock);
            waiter.join().unwrap().unwrap();
        });
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(store.load().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_stored_job_drives_the_catch_up_rule() {
        // The store keeps `next_fire`; `schedule_time` decides what is due.
        let made = job("t");
        let next = made.next_fire.unwrap();
        assert_eq!(
            made.schedule
                .due(next, ts("2026-12-14T12:01:00Z"), 0)
                .unwrap(),
            Due::Fire {
                next: Some(ts("2026-12-14T12:15:00Z"))
            }
        );
        assert!(RunStatus::Parked.holds_job() && RunStatus::Running.holds_job());
        assert!(!RunStatus::Interrupted.holds_job());
    }

    #[test]
    fn status_names_are_the_stored_ones() {
        for status in [
            RunStatus::Running,
            RunStatus::Ok,
            RunStatus::Failed,
            RunStatus::Stopped,
            RunStatus::Parked,
            RunStatus::Expired,
            RunStatus::Interrupted,
            RunStatus::Missed,
        ] {
            assert_eq!(serde_json::to_value(status).unwrap(), status.as_str());
        }
    }

    #[test]
    fn the_project_state_tells_no_file_trusted_and_restricted_apart() {
        use crate::config::{ConfigPaths, ProjectTrust};
        let home = temp_home("project");
        let paths = ConfigPaths {
            user: Some(home.join(".agent86").join("config.toml")),
            project: home.join("work").join(".agent86").join("config.toml"),
            project_trust: ProjectTrust::Restricted,
        };
        std::fs::create_dir_all(paths.project.parent().unwrap()).unwrap();
        assert_eq!(ProjectState::of(&paths), ProjectState::None, "no file");

        std::fs::write(&paths.project, "[limits]\nmax_steps = 5\n").unwrap();
        assert_eq!(
            ProjectState::of(&paths),
            ProjectState::None,
            "trust-free only"
        );

        std::fs::write(&paths.project, "[sandbox]\nmode = \"none\"\n").unwrap();
        let hash = crate::trust::sha256_hex(&std::fs::read(&paths.project).unwrap());
        let restricted = ProjectState::of(&paths);
        assert_eq!(
            restricted,
            ProjectState::Restricted {
                sha256: hash.clone()
            }
        );
        assert_eq!(restricted.trust(), ProjectTrust::Restricted);

        let review = crate::trust::review(&paths).unwrap();
        crate::trust::record(&paths, &review);
        let trusted = ProjectState::of(&paths);
        assert_eq!(trusted, ProjectState::Trusted { sha256: hash });
        assert_eq!(trusted.trust(), ProjectTrust::Trusted);

        // An edit after trust is a different, untrusted file.
        std::fs::write(&paths.project, "[sandbox]\nmode = \"docker\"\n").unwrap();
        assert!(matches!(
            ProjectState::of(&paths),
            ProjectState::Restricted { .. }
        ));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_run_lock_is_taken_once_and_never_waited_for() {
        let home = temp_home("runlock");
        let store = Scheduler::under_home(&home);
        let first = store.try_run_lock().unwrap();
        assert!(matches!(first, RunLock::Held(Some(_))), "{first:?}");
        // Another handle (as another process would) gives way at once.
        let other = Scheduler::under_home(&home);
        let started = Instant::now();
        assert!(matches!(other.try_run_lock().unwrap(), RunLock::Busy));
        assert!(started.elapsed() < Duration::from_secs(1));
        // The store lock is a different lock: changes go on during a run.
        other.add(job("while running")).unwrap();
        drop(first);
        assert!(matches!(other.try_run_lock().unwrap(), RunLock::Held(_)));
        assert!(home.join(".agent86").join(RUN_LOCK_NAME).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn output_is_cut_on_a_character_boundary() {
        assert_eq!(clip_output("short"), "short");
        let long = "é".repeat(MAX_OUTPUT_CHARS + 5);
        let cut = clip_output(&long);
        assert_eq!(cut.chars().count(), MAX_OUTPUT_CHARS + 1);
        assert!(cut.ends_with('…'));
    }
}
