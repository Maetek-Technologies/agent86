//! The start-up note about scheduled jobs, beyond Python (`docs/scheduling.md`,
//! decisions 6 and 8; 1.5.0, slice 6).
//!
//! When the interface or the plain loop starts at a terminal, it lists every job
//! the user has not seen before, however that job got into the store (approved
//! in a session, or written straight into `schedule.json` by a shell), the runs
//! that ended since they last looked, and every run waiting for them. What was
//! shown is kept in `~/.agent86/schedule-seen.json` (the job ids and when), so
//! each thing is told once; a parked run is told every time, until it is
//! answered.

use crate::escape::show_controls;
use crate::schedule::{CreatedBy, Job, RunStatus, Scheduler};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The file, under `~/.agent86`, that remembers what the note has shown.
pub const SEEN_FILE: &str = "schedule-seen.json";

/// The most of a task the note quotes.
const TASK_CHARS: usize = 60;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Seen {
    #[serde(default)]
    jobs: Vec<String>,
    #[serde(
        default,
        with = "crate::schedule_time::optional_timestamp_text",
        skip_serializing_if = "Option::is_none"
    )]
    looked_at: Option<Timestamp>,
}

/// The seen file under `home`.
pub fn seen_file(home: &Path) -> PathBuf {
    home.join(".agent86").join(SEEN_FILE)
}

/// The note's lines for `store` at `now`, each starting `schedule:`; empty when
/// there is nothing to tell. What was told is recorded in `seen`.
pub fn startup_note(store: &Scheduler, seen: &Path, now: Timestamp) -> Vec<String> {
    let jobs = match store.load() {
        Ok(jobs) => jobs,
        Err(error) => return vec![format!("schedule: {}", show_controls(&error.to_string()))],
    };
    let had_file = seen.exists();
    let before: Seen = std::fs::read_to_string(seen)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let mut lines = Vec::new();
    for job in jobs.iter().filter(|job| !before.jobs.contains(&job.id)) {
        lines.push(new_job_line(job));
    }
    let ran: Vec<String> = jobs
        .iter()
        .filter_map(|job| {
            let run = job.last_run.as_ref()?;
            let ended = run.ended_at?;
            let since = before.looked_at.is_none_or(|looked| ended > looked);
            (since && run.status != RunStatus::Parked)
                .then(|| format!("{} {}", job.id, run.status.as_str()))
        })
        .collect();
    if !ran.is_empty() {
        lines.push(format!(
            "schedule: since you last looked: {} · agent86 schedule list shows them",
            ran.join(", ")
        ));
    }
    for job in &jobs {
        let Some(run) = job
            .last_run
            .as_ref()
            .filter(|run| run.status == RunStatus::Parked)
        else {
            continue;
        };
        let question = run
            .output
            .as_deref()
            .and_then(|output| output.lines().rfind(|line| !line.trim().is_empty()))
            .unwrap_or("approval")
            .trim();
        lines.push(format!(
            "schedule: {} is waiting for you ({}) · agent86 schedule continue {} answers it",
            job.id,
            show_controls(question),
            job.id
        ));
    }
    if had_file || !jobs.is_empty() {
        let after = Seen {
            jobs: jobs.iter().map(|job| job.id.clone()).collect(),
            looked_at: Some(now),
        };
        let _ = write_seen(seen, &after);
    }
    lines
}

fn new_job_line(job: &Job) -> String {
    let mut task: String = job.task.chars().take(TASK_CHARS).collect();
    if job.task.chars().count() > TASK_CHARS {
        task.push('…');
    }
    let by = match &job.created_by {
        CreatedBy::User => "added by you".to_owned(),
        CreatedBy::Model { session_id } if session_id.is_empty() => "made by the model".to_owned(),
        CreatedBy::Model { session_id } => {
            format!("made by the model in session {}", show_controls(session_id))
        }
    };
    format!(
        "schedule: new job {}: \"{}\", {}, approval {}, {by} · agent86 schedule cancel {} removes it",
        job.id,
        show_controls(&task.replace('\n', " ")),
        crate::tools::schedule::describe_schedule(&job.schedule),
        job.approval.as_str(),
        job.id
    )
}

fn write_seen(path: &Path, seen: &Seen) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(seen).map_err(std::io::Error::other)?;
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::{NewJob, ProjectState, RunRecord};
    use crate::schedule_time::{parse_instant, Schedule};
    use crate::types::ApprovalMode;

    fn home(tag: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("agent86-note-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".agent86")).unwrap();
        home
    }

    fn ts(text: &str) -> Timestamp {
        parse_instant(text).unwrap()
    }

    fn add(store: &Scheduler, task: &str, by: CreatedBy) -> String {
        let job = Job::new(
            NewJob {
                task: task.into(),
                schedule: Schedule::Every { every_s: 3600 },
                workspace: std::env::temp_dir(),
                model: None,
                approval: ApprovalMode::Ask,
                agent: None,
                tools: None,
                notify: None,
                project: ProjectState::None,
                created_by: by,
            },
            ts("2026-12-14T10:00:00Z"),
            60,
        )
        .unwrap();
        store.add(job).unwrap()
    }

    fn ended(store: &Scheduler, id: &str, status: RunStatus, at: &str, output: &str) {
        store
            .update(|jobs| {
                let job = jobs.iter_mut().find(|job| job.id == id).unwrap();
                job.last_run = Some(RunRecord {
                    status,
                    session_id: Some("s1".into()),
                    started_at: ts(at),
                    ended_at: Some(ts(at)),
                    pid: None,
                    cost_usd: None,
                    output: Some(output.into()),
                });
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn new_jobs_are_told_once_however_they_were_made() {
        let home = home("new");
        let store = Scheduler::under_home(&home);
        let seen = seen_file(&home);
        assert!(startup_note(&store, &seen, ts("2026-12-14T11:00:00Z")).is_empty());
        assert!(!seen.exists(), "nothing to remember, nothing written");

        let by_model = add(
            &store,
            "Check the build\nand report",
            CreatedBy::Model {
                session_id: "abc123".into(),
            },
        );
        let lines = startup_note(&store, &seen, ts("2026-12-14T11:00:00Z"));
        assert_eq!(
            lines,
            [format!(
                "schedule: new job {by_model}: \"Check the build and report\", every hour, \
                 approval ask, made by the model in session abc123 · agent86 schedule cancel \
                 {by_model} removes it"
            )]
        );
        assert!(startup_note(&store, &seen, ts("2026-12-14T11:01:00Z")).is_empty());

        // One a shell wrote into the store is listed all the same.
        let by_hand = add(&store, &"x".repeat(70), CreatedBy::User);
        let lines = startup_note(&store, &seen, ts("2026-12-14T11:02:00Z"));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains(&format!("new job {by_hand}: \"{}…\"", "x".repeat(60))));
        assert!(lines[0].contains("added by you"), "{}", lines[0]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn runs_since_the_last_look_are_told_once_and_parked_runs_until_answered() {
        let home = home("runs");
        let store = Scheduler::under_home(&home);
        let seen = seen_file(&home);
        let a = add(&store, "A", CreatedBy::User);
        let b = add(&store, "B", CreatedBy::User);
        let _ = startup_note(&store, &seen, ts("2026-12-14T11:00:00Z"));

        ended(
            &store,
            &a,
            RunStatus::Failed,
            "2026-12-14T12:00:00Z",
            "boom",
        );
        ended(
            &store,
            &b,
            RunStatus::Parked,
            "2026-12-14T12:00:00Z",
            "write out.txt\napprove write_file?",
        );
        let lines = startup_note(&store, &seen, ts("2026-12-14T13:00:00Z"));
        assert_eq!(
            lines,
            [
                format!(
                    "schedule: since you last looked: {a} failed · agent86 schedule list shows them"
                ),
                format!(
                    "schedule: {b} is waiting for you (approve write_file?) · agent86 schedule \
                     continue {b} answers it"
                ),
            ]
        );
        // The failure was told; the parked run is told until it is answered.
        let lines = startup_note(&store, &seen, ts("2026-12-14T14:00:00Z"));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("is waiting for you"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_store_that_cannot_be_read_says_so() {
        let home = home("broken");
        let store = Scheduler::under_home(&home);
        std::fs::write(store.path(), "{not json").unwrap();
        let lines = startup_note(&store, &seen_file(&home), Timestamp::now());
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("schedule: "), "{}", lines[0]);
        let _ = std::fs::remove_dir_all(&home);
    }
}
