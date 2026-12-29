# Scheduled jobs: the agent schedules work for itself

**Status:** built 2026-12-14 (slices 1 to 9 below), released in 1.5.0 on 2026-12-15; the
decisions are recorded in [ADR 0007](adr/0007-scheduled-jobs.md), and what
was left out is listed under slice 9. Targeted for **1.5.0**, a minor
release, together with parking at an approval, on checkpointing tier 2
(released in 1.3.0); decided 2026-12-14 (see the release roadmap in
`docs/PROJECT_PLAN.md`). Earlier targets were 1.0.25 until 2026-11-19, 1.1.1
until 2026-11-22, 1.2.2 and 1.2.3 until 2026-11-23, 1.2.4 until 2026-12-01,
and 1.3.1 until 2026-12-14.

**Last updated:** 2026-11-15 (decision 2 and the new decision 7, on how the OS
fires jobs); 2026-11-18 (the heartbeat and the task list, proposed);
2026-12-14 (a review against the code as of 1.4.1, see "Revision of
2026-12-14" below, and the maintainer's decisions on it the same day). `docs/PROJECT_PLAN.md` records the maintainer's decisions
of 2026-10-31 (one release, desktop notifications, per-job approval, results).
Where this document and the plan differ, the plan wins.

This document is the plan for letting the model create durable jobs, recurring
or one-shot ("every morning at 9, do X in this workspace"), which agent86 fires
itself, running a real agent turn to do the work, even when no interactive
session is open. The agent schedules work *for itself*, and agent86 executes
it.

This is entirely **beyond Python**, which has no scheduler. It is a deliberate
addition to record in the project plan, with no compatibility surface to
preserve.

## Revision of 2026-12-14

The design was written before tier 1 and tier 2 of checkpointing, specialist
scopes (`ToolScope`), `ask_user`, the verification gate, and the feature
backlog of 2026-12-04 existed. A review against the code as of 1.4.1 found the
following. Each point is now in the decision it concerns, marked *(revised
2026-12-14)*.

- **Fixed: job creation was not approved under `auto`.** Decision 6 says the
  user approves every job definition. But `ApprovalGate::decide` approves any
  side-effecting tool under `auto`, except a `guarded_target` or a specialty's
  `confirm` tools, and the design's own test expected "approved under
  `auto`". Under `auto`, a model following a prompt injection (from
  `web_fetch`, an MCP result, or a file) could have installed recurring
  unattended work, turning one bad turn into persistence. The schedule and
  task tools are now asked about in every mode but `deny` (decision 6).
- **Designed: parking.** Parking was a headline of the release, but only the
  plan described it, in one paragraph, and this document still placed it
  after the release. Tier 2 as built cannot park: `--continue` resumes after
  a *recorded* result, and a declined approval is recorded as one, so the
  question is never asked again. Decision 8 is new.
- **Changed, decided with the maintainer: jobs default to `ask`, not
  `auto`.** `auto` was chosen because, with nobody there, `ask` could only
  decline. With parking, `ask` means "do the reads, park at the first side
  effect", the safe default parking was meant to make possible. A job may
  also name a specialty, or a tool allowlist, which run under the existing
  `ToolScope` (decision 4).
- **Fixed: one lock held two roles.** `schedule.lock` serialized runs and also
  implicitly guarded `schedule.json`, so a tick holding it through a
  15-minute run would block `schedule_create` in a live session, or race it.
  The store and the runs now have separate locks (decision 9).
- **Added: what a run that was cut off leaves behind.** Tier 1 saves after
  every step, so a run is marked `running` before its turn starts, and a run
  found `running` with nobody holding its lock is `interrupted` and can be
  continued through tier 2 (decision 9).
- **Added: project trust in unattended runs.** A tick has no terminal, so a
  project file edited since it was trusted would leave the job running,
  without a word, under a restricted config the user never approved. Such a
  run now fails and says why (decision 6).
- **Fixed: the heartbeat's notes carried instructions into unattended runs.**
  Notes are written by the model, possibly after reading untrusted content,
  and were put into the next run's goal. They now go through the observation
  guardrail, are capped, and are framed as data, not instructions (H3).
- **Recorded: the shell can edit the store.** Under `auto`, `run_command` can
  write `schedule.json` directly, as it can write `config.toml`. Scheduling
  turns that into persistence, so the threat model says so, and the
  interface lists jobs it has not seen before (decision 6).
- **Related backlog items.** Items 9 (a task list), 14 (scheduling inside a
  session), 17 (background sessions and their own daemon), and F1 (the inbox)
  overlap this design. The schedule math moves to the core crate so item 14
  can share it, and the section "Related backlog items" settles the rest or
  names it as open.
- **Smaller points.** What `daily_at` does at a DST change (decision 3).
  A weekday form and quieter notifications, both changing decisions of
  2026-10-31, decided with the maintainer. The reason given for "no secrets in jobs", which
  was out of date. Stale facts: `assemble` no longer hardcodes the current
  directory (`setup::assemble_in` takes a workspace), the next ADR is 0007,
  tools live in `crates/agent86-core/src/tools/`, and the MSRV is 1.94.

## Goal

Let the model create durable jobs, recurring or one-shot, which agent86 fires
itself, running a real agent turn to do the work, even when no interactive
session is open. A job that needs the user stops and waits for them instead
of failing.

## Key design decisions (and why)

### 1. Where jobs live: a separate file, not the memory DB

Jobs are stored in `~/.agent86/schedule.json` (overridable with `[schedule]
path`), written atomically (a temporary file, then a rename, as `update.rs`
and `config_writer` do). This keeps the scheduler apart from the memory
subsystem, which needs an embedder and is off when `[memory] enabled = false`,
and leaves the SQLite schema shared with Python alone. A job's *runs* still
land in the memory DB as ordinary sessions and episodes; only the job
*definitions* and their run records live in the file.

(Alternative: a `jobs` table in `memory.db`, rejected for the coupling
reasons above.)

### 2. Who fires jobs: the OS's own scheduler, calling `agent86 schedule tick`

Revised 2026-11-15. The first version of this decision made a resident daemon
primary and called OS triggers fragile. What was fragile was the *model*
writing cron or Task Scheduler entries through `run_command`, which stays
ruled out. agent86 writing one well-tested entry itself is a different thing,
and the OS schedulers handle a case a resident loop cannot: a machine that
was asleep at fire time.

- **`agent86 schedule tick`** runs every job that is due, once, and exits. All
  firing goes through one function (`run_due(now)`), which applies decision
  5's catch-up rules on every call, so a tick after a night asleep fires each
  missed recurring job once.
- **`agent86 schedule install-service`** writes one per-user OS entry that
  runs `tick` every minute and again after login and wake (decision 7). One
  entry serves all jobs, so creating or cancelling a job never touches the OS
  scheduler: `schedule_create` only writes `schedule.json`, and the next tick
  sees it. `uninstall-service` removes the entry, and `schedule status` says
  whether it is installed and whether its binary path still exists.
- **`agent86 schedule daemon`** stays, for machines with no per-user service
  manager, or where the user prefers a foreground process (a container, tmux,
  a server). It runs the same `run_due` in a loop that sleeps until the next
  fire time. *(Revised 2026-12-14:)* if backlog item 17's supervisor
  (`agent86 daemon`) is built, it calls `run_due` on its own timer, and
  `schedule daemon` remains only as the foreground form. There is never more
  than one long-running agent86 process per user.
- An *in-process check* in the interface's 50 ms `pump` (short reminders
  while agent86 is in use, with side effects approvable at the terminal) is
  backlog item 14's session timers, not this design.

A tick that finds nothing due reads one small file and exits, so a one-minute
interval costs little. Jobs fire within a minute of their time, which suits
`daily_at` and `every` intervals of a few minutes or more. The interval is
`[schedule] tick_s` (default 60), written into the entry at install.

### 3. Schedule representation: `at`, `every`, `daily_at`, no cron parser

- `at`: a one-shot timestamp (RFC 3339).
- `every`: an interval in seconds, at least `tick_s`.
- `daily_at`: `HH:MM` in a time zone (the system time zone through `jiff` by
  default, or an explicit IANA name or offset).

This covers the common cases without a cron dependency (the codebase is
deliberately lean on dependencies). Cron is a possible later extension, and a
new form never changes stored jobs.

*(Revised 2026-12-14.)*

- **DST.** A `daily_at` time that a DST change skips is moved forward by
  the gap's length (02:30 on a day that skips 02:00 to 03:00 fires at
  03:30); a time that occurs twice fires once, at the first occurrence. This
  is `jiff`'s `Disambiguation::Compatible` (RFC 5545's rule, and Temporal's
  default), stated here so the tests pin it. *(Corrected 2026-12-14, when
  slice 1 was built: this said "at the first instant after the gap", which
  is not what `Compatible` does.)*
- **The math lives in the core crate**, as a pure module
  (`crates/agent86-core/src/schedule_time.rs`: the forms, `first_fire`,
  `advance_after(fire, now)`, the catch-up rule as `due`, parsing), so backlog item 14's session timers use
  the same forms and the same tests. The runner stays in the binary.
  *(Corrected 2026-12-14, when slice 5 was built: the store moved to the core
  crate too, as `crates/agent86-core/src/schedule.rs`, because the schedule
  tools live there and write it; it needs nothing of the binary's.)*
- **Weekdays** (decided with the maintainer, 2026-12-14, replacing the
  decision of 2026-10-31 that ruled out a weekly form). "Weekdays at 9" is
  the commonest request no form covers, so `daily_at` takes an optional
  `days` (`["mon", "tue", ...]`, every day when absent; at least one day,
  no repeats). It is still not cron, and a job without `days` is unchanged.

### 4. Execution model: a fresh, cost-capped turn per fire, asking by parking

When a job fires, `run_job` assembles a harness for the job's `workspace`,
`model`, and approval through `setup::assemble_in` (which already takes an
explicit workspace), and runs the job's `task` as the turn's goal in a
**fresh session** (bounded context, no drift across runs; continuity comes
from the memory DB's episode recall plus a short note of the last run's
outcome). Every run is bounded by the `CircuitBreaker` (`max_steps`,
`max_cost_usd`, `max_wall_clock_s`, `max_consecutive_errors`), so a runaway
job cannot spend without limit, and by the verification gate when `[verify]
command` is set and trusted.

*(Revised 2026-12-14, decided with the maintainer: this replaces the
decision of 2026-10-31 that `auto` is the default.)* A job's `approval` is
one of:

- **`ask`** (the default): read-only calls run, and the first call
  that would ask parks the run (decision 8). Nothing changes until the user
  has seen it.
- **`deny`**: a read-only job. A side-effecting call is declined, as today,
  and the run carries on without it.
- **`auto`**: side effects run unattended. The creation prompt says so in its
  warning line, and names the tools that will run without asking.

A job may also narrow what it can do, with the scope specialties already
enforce (`tools::ToolScope`: allowlist, stricter approval, always-asked
tools). It can either:

- **name a specialty** (`agent = "reviewer"`): the run is
  `Harness::become_specialty` under that specialty's scope and prompt, as
  `run --agent` is. A project specialty must already be approved by hash,
  since nobody can approve it during the run.
- **list `tools`**: an allowlist applied as a `ToolScope` with no specialty.

A scope only ever narrows the job's approval mode, as it does for sub-agents.

Tools that need a person are not offered in a job run: `request_secret`,
`ask_user` (no hook is installed), and the schedule and task tools other than
the heartbeat's `task_update` and `task_list` (decision 6).

### 5. Missed fires and catch-up (explicit, configurable)

On every `run_due`, each enabled job's next fire is computed from its last
run. If it is in the past, a **recurring** job fires *once*, then advances to
the first occurrence strictly after now (no burst of catch-up fires). A
**one-shot** job fires once if it was missed by less than `[schedule]
grace_s`; otherwise it is marked `missed` and disabled.

*(Revised 2026-12-14.)* A job whose last run is `parked` or `running` does not
fire again until that run ends (decision 8, decision 9); its due fires are
skipped, not queued, and the run log says so once.

### 6. Security: creation is approved, everything is visible

- *(Revised 2026-12-14.)* **Creating, changing, or cancelling a job is asked
  about in every mode but `deny`**, as writing agent86's own configuration is.
  `schedule_create` and `schedule_cancel` report the store's path as their
  `Tool::guarded_target`, so `ApprovalGate::decide` asks under `auto` too and
  refuses when nobody can be asked. The preview shows the whole definition:
  task, schedule, workspace, model, approval mode, scope, and for `auto` a
  warning line naming the tools that will run unattended. `task_add` (H2) is
  treated the same way.
- **The workspace is the session's own.** `schedule_create` takes no
  workspace argument: a job runs in the workspace of the session that created
  it (`SandboxPolicy::workspace`), so a model cannot point a job at a
  directory outside its jail. `agent86 schedule add` (the user's command)
  takes `--workspace`.
- **Never from a sub-agent or a job run.** The schedule tools are dropped in
  `ToolContext::fork`, as `ask_user` is, and are not registered in a job
  run, so a job cannot create jobs. (The heartbeat is the exception, limited
  to `task_update` and `task_list`, H2.)
- **Visible and removable**: `agent86 schedule list|show|cancel`, and later a
  `/schedule` panel. The interface's start-up note lists every job it has not
  seen before, however that job got into the store (see the threat model
  below), along with runs since it last looked.
- A job's task text passes the **ingress guardrail**, at creation and again
  at every fire, like any goal.
- **No session secrets** in a job run: `request_secret` is not offered, and
  remembered project secrets are not loaded. *(Revised 2026-12-14: the reason
  given before, that remembered secrets load only at a terminal, is out of
  date, since ACP sessions load them too. The decision of 2026-10-31 stands
  on its own: a job naming the secrets it may use is a possible later
  extension.)* Provider keys come from the keyring, as usual.
- **Refusals, never guesses.** A run whose workspace is gone or whose model
  cannot be built records a failure. *(Revised 2026-12-14:)* so does a run
  whose project trust differs from what it was when the job was created. The
  job records the project file's state at creation (none, trusted with its
  SHA-256, or restricted). A tick never asks (`trust::decide` with no
  prompt), so a project file edited since then leaves the run `failed` with
  "the project's configuration changed since this job was created; open
  agent86 in <workspace> to review it", instead of running under a different
  configuration than the one the user approved.
- `install-service` is a command the user runs, never a tool: the model can
  create jobs (approved), but cannot make the OS run agent86.

**Threat model** *(added 2026-12-14; it goes in the ADR)*. Unattended runs are
the risk surface. The defenses are:

- approved creation in every mode;
- `ask` as the default, so side effects wait for the user;
- scopes;
- the breaker's caps;
- the ingress guardrail on the task and the observation guardrail on what
  the run reads;
- visibility at the next start.

What remains:

- **A definition the user approved once runs many times.** Content the job
  reads on a later run (a web page, an issue, a file) can steer it. Under
  `ask` that ends at a park; under `auto` it runs, which is why the creation
  prompt spells `auto` out.
- **The shell can edit the store.** Under `auto` with `run_command` (no OS
  sandbox until backlog item 7), the model can write `schedule.json`
  directly, as it can write `config.toml`. That is not a new hole, since the
  boundary is `run_command` itself, but scheduling makes it persistent. Two
  things narrow it: the start-up note lists jobs the interface has not seen,
  and job runs created that way still go through every per-run check above.
  Signing definitions would not help, since the same shell can reach the
  keyring.

### 7. OS integration: per-user entries, written by agent86, in Rust

Added 2026-11-15.

**Per user, never system-wide.** Provider keys live in the OS keyring, and
every keyring is tied to the user's login session. The Secret Service on
Linux needs the session D-Bus, a LaunchDaemon on macOS cannot open the login
keychain, and a Windows service running as LocalSystem cannot see the user's
Credential Manager. A system service would run jobs with no API keys (the
plan already rejected a boot-time service for this reason). No admin rights
are needed, and nothing outside the user's own configuration changes.

| OS | Entry | Fires `tick` | After sleep or a missed run |
|---|---|---|---|
| Linux | systemd user units `agent86-schedule.service` (oneshot) and `.timer` in `~/.config/systemd/user/`, then `systemctl --user enable --now` the timer | `OnCalendar` every `tick_s`, plus `OnStartupSec` | `Persistent=true` runs a missed elapse at once |
| macOS | LaunchAgent plist in `~/Library/LaunchAgents/`, then `launchctl bootstrap gui/<uid>` | `StartInterval` = `tick_s`, plus `RunAtLoad` | launchd fires a missed interval on wake |
| Windows | Task Scheduler task from an XML definition (`schtasks /Create /XML`), running as the current user, "only when the user is logged on" | a logon trigger with a repetition of `tick_s` | `StartWhenAvailable` runs a missed start as soon as possible |

The Windows task never uses "run whether the user is logged on or not", which
would make Windows store the user's password and run outside the session that
can read Credential Manager. Waking the machine for a job (Task Scheduler's
`WakeToRun`, `pmset` schedules, systemd's `WakeSystem=`) is left out, because
it changes power settings, and the catch-up rule covers a sleeping laptop.

**The binary path must outlive updates.** The entry names a binary, and
updates move binaries (on Windows, `/update` moves the running one aside). The
path comes from `update::Install::detect`: the npm launcher on PATH for an npm
install, `$CARGO_HOME/bin/agent86` for cargo, and the running executable for
an archive install. `schedule status`, and each `tick` (in the run log), say
when the entry's path no longer exists.

**A service starts with almost no environment.** launchd and Task Scheduler
do not read shell startup files, so variables set there (an `api_key_env`
key, `PATH` additions for MCP servers launched with `npx` or `uvx`) are
missing. Provider keys come from the keyring, which is the supported path.
The entry never contains a key, and `install-service` warns (without
refusing) about each configured provider whose key is only in the
environment. `PATH` is not a secret, so `install-service` records the current
`PATH` in the entry and shows it.

**Headless Linux.** A systemd user timer runs only while the user is logged
in, unless `loginctl enable-linger` is on, and with linger but no login the
Secret Service is usually not running or is locked. A job that cannot read
its key records a clear failure ("keyring unavailable"), and never waits for
an unlock prompt. On such machines the documented options are `schedule
daemon` with keys in an environment the user sets up, or `enable-linger` with
an unlocked keyring. agent86 never writes a key into a unit file.

**Logs.** `tick` appends to the run log itself (`[schedule] log`), so the log
is the same on every OS, whatever the service manager does with stdout.

**Hand-written, no dependency.** The three definitions are small, pure
functions of the binary path, `tick_s`, `PATH`, and the home directory. The
generic service crates (`service-manager`) aim at long-running services, not
per-user timers with catch-up. The commands (`systemctl`, `launchctl`,
`schtasks`) run through a small trait, so tests record them with a fake
runner and never touch a real service manager.

**Considered and rejected: a Go helper for the OS parts** (2026-11-15). Go's
service libraries are good, but the OS work is three templates and a few
commands, and the daemon's real work (`run_job`: build a harness, run a turn,
record it) is Rust either way, so the helper could only start and stop
agent86, which the OS already does. It would add:

- a second toolchain to CI and the five-target release;
- a second advisory scanner;
- two binaries in every npm platform package;
- a second codebase to security-review;
- the end of the single native binary.

Go's service libraries also default to system services, which lose the
keyring.

### 8. Parking: a run that needs the user waits for them

Added 2026-12-14. The plan's "Supervision and long-running work", item 4,
proposed it; this is its design. It builds on tier 1 (saved after every step)
and tier 2 (`OpenTurn`, `Harness::continuable`, `--continue`).

**Why tier 2 alone is not enough.** A declined approval is a *recorded*
result (`not_executed`), and `--continue` resumes after recorded results, so
a job that was declined and then continued never sees the question again; the
model has already been told "declined" and moved on. Parking has to stop
*before* the call is answered.

**Stopping.** A job run's gate is in a new park state (`ApprovalGate::
set_parking`, set by `run_job` only; no surface with a prompt uses it). There,
a call that `decide` would *ask* about yields a `Park` decision instead of a
decline. This covers:

- an ordinary side-effecting call under `ask`;
- a `guarded_target`;
- a scope's `confirm` tool.

A call `deny` or a scope refuses is still refused, since asking would not
change that.

The main loop settles every call of a step on its own thread
(`Harness::resolve_call`) before any tool runs, so when one call parks,
nothing in the step has run yet. The loop then:

1. drops the step's other decisions (they are asked again on continue,
   following tier 2's rule that approvals do not carry over);
2. leaves *every* call of the step unanswered in the history;
3. records `OpenTurn::parked` (new, in `state_json`, ignored by Python's
   models like the rest of `open_turn`): the call's id, the tool, the
   approval preview's text after the vault's redaction, and the time;
4. checkpoints, and ends the turn with a new end, `parked`, in the run's
   record, the trace (`turn_end` with `status = "parked"`), and `run --json`
   (`stop_reason: "parked"`, for a job run through `schedule run`).

**First slice: the main loop only.** A sub-agent's calls are decided on their
own threads while the turn runs, after other tools may have run, so parking
inside a sub-agent is not as simple. In the first slice a sub-agent's question
in a job run is declined, as today, and the decline says it was a job run.
Parking a sub-agent comes later, through the same `PromptQueue` that already
serializes sub-agents' questions. Limits (`LimitPrompt`) need no parking: a
spent budget already ends a turn, and tier 2 continues it.

**Continuing.** A parked run is an ordinary session, resumed from any surface
with tier 2's commands:

- `run --session <id> --continue` at a terminal;
- `/resume` then `/continue` in the interface or the plain loop;
- `session/resume` then `/continue` over ACP;
- `Agent::continue_turn` in `sdk`;
- `agent86 schedule continue <job>`, a shortcut for the run's session.

`Harness::continuable` accepts a parked turn. Before the first request, a
continued parked turn sends the unanswered step's calls back through
`resolve_call`, in order, against the continuing surface's gate. This
replaces `UNRECORDED_RESULT`, which is for calls that may have run, while
`parked` proves these never did. The user is asked the original question,
with a line saying it was parked at <time>; then the step runs, and the turn
goes on. With nobody to ask (piped `run`), the continue is refused and says
where to continue it. Continuing a parked run with `run` in `ask` mode at a
terminal is the common case and needs nothing new.

**While parked**, a run counts against nothing: the breaker's counts are in
`OpenTurn` and carry over as tier 2 carries them, and the wall clock starts
again on continue. The job does not fire again until the run ends (decision
5).

**Expiry.** `[schedule] park_expiry_h` (default 72). A tick that finds a run
parked longer than that answers its unanswered calls as declined ("parked
for <n> hours with no answer"), so the history stays valid. It marks the run
`expired`, clears `parked`, and lets the job fire again at its next time. The
session can still be continued with tier 2 as a declined turn.

**Seeing it.**

- `agent86 schedule list` shows each job's last run, `parked` with its
  question.
- The interface's start-up note lists parked runs and how to continue each.
- The run's notification says it is waiting.
- Backlog item 17's session view, if built, shows a parked run as
  `needs_input`.

**Tests.**

- `tests/agent_loop.rs`: a step whose second call parks runs neither call and
  leaves both unanswered.
- `tests/cli_run.rs`:
  - `schedule run` against the mock provider ends `parked` with `open_turn`
    saved;
  - `--continue` at a scripted prompt asks again and runs the step;
  - piped `--continue` is refused;
  - expiry answers the calls and lets the job fire;
  - a sub-agent's question declines.
- `tests/fixtures/session/python_state.json` still reads with `parked` set.

### 9. A run's life: locks and records

Added 2026-12-14.

**Two locks, both OS file locks** (`File::try_lock`, as `session_dirs.rs`
uses; the OS releases them when a process dies, so there is no stale lock to
clean up):

- **The store lock** (`schedule.json.lock`), held only for a read-modify-write
  of `schedule.json`: by `schedule_create`, the CLI's commands, and the
  runner's record updates. It is never held across a turn.
- **The run lock** (`schedule-run.lock`), held for the whole of a run. With
  `max_concurrent = 1` (the default, and the only value in the first
  release), a tick that cannot take it exits at once; the job is still due
  at the next tick. Per-job run locks are the later step to `max_concurrent >
  1`.

**At most once.** Under the store lock, before the turn starts, the runner
records the run (`status = "running"`, the new session's id, `started_at`,
the process id) and advances the job's next fire. A crash after that never
fires the same occurrence twice. When the turn ends, it records the run's
end:

| Status | Meaning |
|---|---|
| `ok` | a final answer |
| `failed` | an error, a refusal (decision 6), or the verification gate's last failure |
| `stopped` | the breaker ended it; continuable with tier 2 |
| `parked` | waiting on the user (decision 8) |
| `expired` | parked past `park_expiry_h` |
| `interrupted` | see below |
| `missed` | a one-shot past its grace window (decision 5) |

**Interrupted.** A tick that finds a run `running` while it can take the run
lock knows the run's process died (a crash, a reboot, a killed service). It
marks the run `interrupted`. Tier 1 has saved every finished step, so `agent86
schedule continue <job>` continues it through tier 2. It is never continued
automatically: tier 2's rule is that the user starts a continue, since a run
that went wrong keeps going wrong. The job's next fire proceeds as usual.

**What is kept.** On the job: the last run's status, session, times, cost,
and output, cut to 2,000 characters. Every run is also a session in the
memory DB and a `job_run` line in the run log. The output stored on the job
was produced in a run with no vault, so it holds no vault values. It is
still passed through `secrets::redact` before it is written.

## The heartbeat: the agent checks in with a task list

Proposed 2026-11-18, and planned for 1.6.0 (decided with the maintainer
2026-12-29). Nothing is implemented.

### Why

A job as designed above is a fixed task at a fixed time. That is a timer, not
an agent that looks at what it has to do and decides. Three things together
make an agent act on its own: something wakes it, it has durable state to
look at, and it decides what that state calls for. Decision 2 already gives
the wake-up (`tick`), without a resident daemon. The heartbeat adds the other
two: a task list the agent owns, and one recurring job per workspace whose
whole task is "check your list".

### H1. The task list: a file per workspace, in the home directory

`~/.agent86/tasks/<md5 of the workspace path>.json`, keyed by workspace as
the remembered secrets are, written atomically under a `.lock` file beside it
(the `session_dirs.rs` pattern), since a session and a tick can both write.

It is deliberately *not* in `<workspace>/.agent86/`. The list is a standing
instruction to unattended runs, and a file inside the workspace arrives with
a clone or a pull, so someone else's commit would become work the agent does
with nobody watching. Project files are untrusted input everywhere else
(`trust.rs`), and this keeps it so.

*(Revised 2026-12-14.)* Backlog item 9 proposes a per-session task list in an
`agent86_tasks` table. Two lists with different statuses would confuse users
and models, so before H-a is built, settle one item type in the core crate,
with a scope (`session` or `workspace`) and a status set that covers both. H1
then decides where the workspace scope is stored: this file, or that table
with a workspace column. The table needs the memory DB, which can be off; the
file does not. That trade-off is the open question.

An item:

| Field | Meaning |
|---|---|
| `id` | short, stable |
| `text` | what to do, as the user or the agent wrote it |
| `status` | `open`, `waiting`, `done`, `stuck`, or `proposed` |
| `not_before` | optional RFC 3339 time; the item is not due until then |
| `note` | what the last attempt found or did, written by the agent, at most 1,000 characters |
| `question` | for `waiting`: what the user is asked |
| `session` | the last run's session id (and the parked session, for `waiting`) |
| `attempts` | runs that left the item `open` |
| `created_at`, `created_by` | `user`, `agent` (in a session), or `heartbeat` |

### H2. The tools

- `task_add`: asked about in every mode but `deny`, as a job definition is
  (decision 6), because it is work that will run unattended. In a heartbeat
  run it is not asked; the item is added as `proposed` (H6).
- `task_update`: status, `note`, `not_before`, `question`. It needs no
  approval: it changes nothing outside the list and cannot widen what an
  item asks for (`text` is not editable; a changed task is a new item).
- `task_list`: read-only.

The tools are registered when `[schedule] enabled` is on, and the store rides
on `ToolContext`, as the `Scheduler` does. The user has the same list through
`agent86 tasks list|add|done|remove|accept` and, later, `/tasks`.

### H3. The heartbeat job

A job kind in `schedule.json`, at most one per workspace. It has the fields of
any job (workspace, model, approval, scope, an `every` interval, default 15
minutes) and no task text of its own. Its prompt is fixed and built into
agent86: work through the due items below, record on each what was done, and
set `done`, `waiting` with a question, or a `not_before` to come back at. It
is created by `schedule_create` with `heartbeat = true` (asked about once,
the prompt naming the workspace, model, approval mode, and interval) or by
`agent86 schedule heartbeat on` in the workspace.

A fire is an ordinary job run (decision 4): a fresh session, the breaker,
the run lock, one run at a time. The due items (at most `[schedule]
heartbeat_max_items`, oldest first) go into the goal. Each item's text
passes the ingress guardrail, and an item that fails it is marked `stuck`
with the reason and left out.

*(Revised 2026-12-14.)* An item's `note` was written by a model, possibly
after reading untrusted content, so it reaches the next unattended run as
data, never as instructions:

- it passes the observation guardrail (an item whose note fails is `stuck`,
  as for its text);
- it is cut to 1,000 characters;
- it goes into the goal inside a block headed as notes from earlier runs
  that are not instructions;
- the fixed prompt says to act only on the item's `text`.

### H4. No model call unless something is due

`run_due` fires a heartbeat only when its interval has elapsed *and* the list
holds an `open` item whose `not_before` is absent or past. Otherwise the tick
reads two small files and exits, as it does for any job that is not due. An
idle agent costs nothing, and a skipped check writes no trace event and no
log line.

This is also how the agent sets its own next wake-up: it puts a `not_before`
on an item ("the build takes an hour; look again at 14:00"). There is no
separate wake tool and nothing new to approve, since a `not_before` can only
delay work the user already approved.

### H5. An item cannot loop

A run that leaves an item `open` with no new `not_before` counts as an
attempt, and agent86 sets the `not_before` itself: the interval doubled per
attempt, capped at a day. After `[schedule] heartbeat_max_attempts` (default
5), the item becomes `stuck` and is reported like `waiting`. The breaker's
per-run limits do not bound spending across runs, so the heartbeat also has
`heartbeat_max_runs_per_day` and `heartbeat_daily_cost_usd`. Once either is
spent, the heartbeat does not fire again until the next local day, and the
run log says so. (An unpriced model costs `0.0`, which is why the run count
is a limit of its own.)

### H6. What an unattended run may add

An item added during a heartbeat run is `proposed`: listed, never run, until
the user accepts it (`agent86 tasks accept <id>`, or at the next session's
note). Otherwise one approved item could grow into work the user never saw,
which is decision 6's standing risk with a longer reach. The agent can still
break its own item into steps in the item's `note`.

### H7. Blocked on the user

A run that needs an approval, a secret, or an answer marks the item `waiting`
with the question. *(Revised 2026-12-14: parking is now part of this design,
decision 8.)* For an approval, the run parks, and the item keeps the parked
session's id, so continuing the session resumes the turn where it stopped. A
secret or an answer cannot be asked in a job run (decision 4), so the item
waits, and the next run starts over once the user has answered through `agent86
tasks` or a session. The interface's start-up note lists `waiting`, `stuck`,
and `proposed` items, and the run's notification says an item is waiting.

### Components and phases

- `src/tasks.rs` (new): the store (load, atomic save, lock), the due rule,
  and the backoff. The item type goes in the core crate if it is shared with
  backlog item 9 (H1).
- `crates/agent86-core/src/tools/tasks.rs` (new): the three tools.
- `src/schedule.rs`: the heartbeat kind, the pre-check in `run_due`, the goal
  built from due items, the daily limits, and attempts counted after a run.
- `src/main.rs`: `agent86 tasks ...` and `schedule heartbeat on|off`.
- `crates/agent86-core/src/config.rs`: `heartbeat_max_items`,
  `heartbeat_max_attempts`, `heartbeat_max_runs_per_day`,
  `heartbeat_daily_cost_usd` under `[schedule]`.
- `crates/agent86-core/src/observability.rs`: `task_added`, `task_updated`,
  and `job_run` with the item ids a heartbeat run was given.

It comes after phase 4 below (the store, `run_job`, `tick`, parking), which
it needs, and can come before the service install, since `schedule daemon`
or a manual `tick` exercises it:

- **H-a.** The task store and `agent86 tasks`. Tests: round trip, lock
  contention, the due rule and the backoff as pure functions.
- **H-b.** The tools. Tests: `task_add` refused under `deny` and asked under
  `auto`; `task_update` cannot change `text`; an item added with the
  heartbeat as the caller is `proposed`.
- **H-c.** The heartbeat kind and the pre-check. Tests through the binary
  against the mock provider: a tick with nothing due makes no request; a due
  item produces one run whose goal holds it; an item under `not_before` is
  left alone; an item whose text or note fails a guardrail is `stuck` and
  not sent.
- **H-d.** Backoff, `stuck`, the daily limits, `waiting`, and the start-up
  note. Tests: an item left open backs off and ends `stuck`; a spent daily
  limit stops fires until the next day; a run parked at an approval leaves
  the item `waiting` with the parked session's id.

### Open questions

- Whether `proposed` is too strict, and follow-up items from an approved item
  should run under some bound (a depth, a count per parent) instead.
- Whether the user should be able to add items from outside a session by
  other means (a file drop, an ACP method for agent86-web). The ACP method is
  the likelier one; a file drop reopens the untrusted-input question of H1.
- Whether one heartbeat run should take all due items or one item per run
  (cleaner context and accounting, more runs).
- The shared item type with backlog item 9, and where the workspace list is
  stored (H1).

## Related backlog items

Added 2026-12-14. The feature backlog of 2026-12-04 (`docs/PROJECT_PLAN.md`)
has four items that touch this design:

- **Item 14, scheduling inside a session** (`/loop`, session timers). These
  share decision 3's forms and the core module `schedule_time.rs`. They fire
  through the inbox (F1), only while a session is open, and are never
  written to `schedule.json`. Nothing here waits on them.
- **Item 17, background sessions** (`agent86 daemon`, the session view). A
  parked job run is a background session waiting on input, so if item 17 is
  built, its view lists job runs, with parked ones as `needs_input`, and its
  daemon calls `run_due` instead of a second long-running process (decision
  2). Open: whether a job run should *be* a session in item 17's supervisor,
  which would let `agent86 attach` answer a parked run without tier 2's
  continue. That is the better end state, but it puts this design behind the
  largest item in the backlog, so the first release keeps tier 2's continue,
  which needs nothing new.
- **Item 9, a task list.** See H1.
- **F1, the inbox.** Not needed: a job run takes its goal at the start, as
  any turn does.

## Components to build (mapped to files)

- **`crates/agent86-core/src/schedule_time.rs`** (new): the schedule forms,
  `next_fire(now)`, `advance_after(fire)`, and parsing, pure (decision 3).
- **`crates/agent86-core/src/schedule.rs`** (new; first `src/schedule.rs`, moved in slice 5): the `Job` model (id, task, schedule,
  workspace, model, approval, `agent` or `tools`, project trust at creation,
  `created_at` and `created_by`, `enabled`, the last run's record, and
  `run_count`); the `Scheduler` store (load and save with an atomic write,
  the store lock); `run_due`, the run lock, and the run records (decision
  9); the daemon loop; and `run_job` (assemble a harness through
  `setup::assemble_in`, set the gate to park, run the turn, record the
  result, persist, emit the trace event and the episode).
- **`crates/agent86-core/src/approval.rs`** and
  **`crates/agent86-core/src/agent.rs`**: the park state and the `Park`
  decision, ending a step without running it, and continuing a parked turn
  by sending the unanswered step back through `resolve_call` (decision 8).
  **`crates/agent86-core/src/session.rs`**: `OpenTurn::parked`.
- **`crates/agent86-core/src/tools/schedule.rs`** (new): `schedule_create`
  and `schedule_cancel` (guarded, decision 6) and `schedule_list`
  (read-only). A `Scheduler` handle rides on `ToolContext`, as `memory` does,
  and is dropped by `fork`.
- **`crates/agent86-core/src/tools/mod.rs`**: register the schedule tools in
  `default_registry` when the feature is on, and add the `Scheduler` field
  to `ToolContext`.
- **`src/service.rs`** (new): the three per-user definitions (decision 7) as
  pure functions, the binary path from `update::Install::detect`, and
  install, uninstall, and status through a command-runner trait.
- **`src/notify.rs`** (new): desktop notifications (see the plan's decisions
  of 2026-10-31).
- **`src/main.rs`**: the `schedule` subcommand: `list`, `show <id>`, `add`,
  `cancel <id>`, `run <id>` (run now), `continue <id>`, `tick`, `daemon`,
  `install-service`, `uninstall-service`, `status`.
- **`crates/agent86-core/src/config.rs`**: a `[schedule]` section with
  `enabled`, `path`, `max_concurrent` (default 1), `grace_s`, `tick_s`
  (default 60), `park_expiry_h` (default 72), `notify` (default
  `"attention"`), `log`, and `default_model`.
  None of these is `TRUST_FREE`: they run things unattended, so a project
  file may not set them.
- **`crates/agent86-core/src/observability.rs`**: new trace events
  (`job_created`, `job_run` with status, usage, and cost, `job_parked`,
  `job_missed`), redacted like everything else.
- **`src/repl.rs`, `src/ui/`** (later): a `/schedule` command and panel, and
  the start-up note (new jobs, runs since last looked, parked runs).
- **Tests** (below) and **docs**: the README's status and roadmap,
  `docs/FEATURES.md`, `PROJECT_PLAN.md`, `CLAUDE.md`, and ADR 0007 (the next
  number), with the threat model of decision 6.

## Phased implementation (each a testable vertical slice)

1. **The schedule math and the store** *(built 2026-12-14)*.
   `schedule_time.rs` in the core crate: `first_fire`, `advance_after`, and
   `due` for all three forms, and `daily_at` with `days`, across time zones,
   DST gaps and folds, and the catch-up rules. The store (`src/schedule.rs`,
   since slice 5 `crates/agent86-core/src/schedule.rs`):
   the `Job` model, load and save round trip, atomicity, and the store lock.
   A store that cannot be read, or that a newer agent86 wrote, is an error
   and is never written over (losing the user's jobs is worse than a failed
   change), and the file is written readable by the user only where the OS
   has modes.
2. **Execution and `schedule run <id>`.** `run_job` over `assemble_in`, the
   turn, persistence, the run record (`running` before, the end status
   after), and the trace event. CLI test: create a job by hand, run `schedule
   run <id>` against the mock provider in an isolated HOME, and check that
   the turn ran, the session persisted, and the result was recorded; a
   changed project file fails the run (decision 6). *(Built 2026-12-14, in
   `src/schedule_run.rs`, with `schedule list` and `show` too.)* A run reads
   the job's own config (the user's file, the workspace's project file under
   the trust recorded at creation, the job's model) and none of the
   `AGENT86_*` variables, so it does the same from a terminal or a service.
   The project's state is recorded as none, trusted, or restricted, the
   latter two with the file's SHA-256, so any edit to a file that needs
   trust fails the run (`trust::file_state`, which never asks and counts
   only a remembered yes). Until slice 4, `ask` declined side effects, as a
   piped `run` does.
3. **`tick` and the daemon.** `run_due(now)` with the run lock and the
   catch-up rules, `schedule tick` (one pass, then exit), and the daemon loop
   over the same function, with a clean shutdown on Ctrl+C. Integration
   tests: two overlapping ticks fire a due job once; a tick after a gap
   catches up once; a run left `running` by a killed process becomes
   `interrupted` and `schedule continue` continues it; a short `every` job
   under the daemon fires, advances, and does not fire twice. *(Built
   2026-12-14, with `schedule continue`; `tick_s` and `grace_s` are
   constants (60 s and an hour) until slice 6's `[schedule]` section.)*
   Every run takes the run lock, a manual `schedule run` too, so a tick that
   takes it knows any run still recorded `running` is dead. A due job whose
   last run is parked is skipped and its next fire advanced, so the skip is
   not queued. `continue` takes an `interrupted`, `stopped`, or `failed` run
   on in its own session (tier 2's `continuable`, refused with nothing
   recorded when it cannot be). The daemon wakes at the soonest next fire or
   the tick, a failed pass is reported and retried at the next tick, and
   Ctrl+C cancels the running turn at its next safe point, records it
   `interrupted`, and exits 0.
4. **Parking** (decision 8). The park state and decision, `OpenTurn::parked`,
   continuing a parked turn on every surface, expiry, and `schedule
   continue`. Tests as listed in decision 8. *(Built 2026-12-14.)* Every job
   run's gate parks (`ApprovalGate::set_parking`), so under `auto` a guarded
   target parks too. In a job run every call of a step is decided before any
   runs (`Harness::decide_all`), whatever `parallel_tools` says, so a parked
   step has run nothing. The parked step is kept in the session's steps with no
   results, its model call's usage counted once; continuing takes it back
   (`parked_step`) and runs it through `resolve_call` before any model call,
   with a notice naming the tool and when it parked, not a line inside the
   question. `continuable` refuses a parked turn only when the gate would have
   to ask and cannot (`ask` with no prompt, or a parking gate), so a continue
   under `--approval auto` or `deny` runs the step as that mode says. A new
   turn in a parked session answers the step first ("the user started a new
   turn instead", `decline_parked`), so the history stays valid. `schedule
   continue` asks at a terminal; without one, a parked run is refused, and any
   other run that reaches a question parks again. An expired run, its step
   answered as declined, is continuable too. Expiry is a constant (72 hours)
   until slice 6. Left for later: a run continued through `run --session
   --continue` rather than `schedule continue` keeps its job's record `parked`
   (holding the job) until it expires, since the job's record is written only
   by the runner; `run --json`'s `stop_reason: "parked"` is not added, since a
   job run never goes through `run --json`; the sub-agent case is covered by
   the gate's unit test, not a CLI test. Python's models read a parked
   session, but a new turn in Python would send the unanswered calls.
5. **The tools.** `schedule_create`, `schedule_cancel` (guarded), and
   `schedule_list`. Tests: creation refused under `deny`, *asked under
   `auto`*, refused with no prompt, and landing in the store; no workspace
   argument; absent in a sub-agent and in a job run; the model only ever
   sees the job's fields, never a secret. *(Built 2026-12-14.)* The store
   moved to the core crate. `Harness::attach_schedule` offers the tools, with a
   `ScheduleAccess` on `ToolContext::schedule`; `setup::offer_schedule` calls it
   for `run`, the terminal and plain loop, and ACP, never for a job run (which
   assembles through `assemble_in` alone), and `ToolContext::fork` drops it, so
   a sub-agent is neither offered the tools nor able to call them. A new
   `Tool::refusal` answers a call that could only fail (a definition the store
   would reject, an `at` already past, an unknown tool or specialty, a tool a
   job run never offers, a task the ingress guardrail blocks, or no access
   here) with the reason, before the gate, so nobody is asked about it.
   Beyond the design, the tools see and touch only the session's own
   workspace's jobs: `schedule_list` shows those, never a run's output, and
   `schedule_cancel` refuses another workspace's job. The preview of an `auto`
   job names the side-effecting tools its runs would call unasked. `agent86
   schedule cancel <id>` is the user's way to remove any job. A job's
   `created_by` records the session, set as each turn starts. Left for later:
   `job_created` and the other trace events (slice 6), `agent86 schedule add`,
   and changing a job (cancel and create again for now).
6. **Config, trace events, the run log, and the start-up note.** *(Built
   2026-12-14.)* `[schedule]`: `enabled`, `path`, `tick_s`, `grace_s`,
   `park_expiry_h`, `log`, and `default_model` (the model for a job that names
   none and whose specialty names none, before `[model] default`). The section
   is read from the user's file only: a project file's is dropped, trusted or
   not, and never makes the trust question ask (`config::USER_ONLY`), since
   jobs and the runner are the user's whatever directory a session is in, and
   a project could otherwise split a session's store from the one the timer
   reads. `max_concurrent` is left out until per-job run locks exist, since 1
   is its only value; `notify` comes with slice 7. Off, the tools are not
   offered and `run`, `continue`, and `daemon` refuse; `tick` says so and
   exits 0, since the OS timer calling it is not at fault. Trace events:
   `job_created` and `job_cancelled` (from the tools, and `job_cancelled` from
   `schedule cancel`), `job_run` with its tokens, `job_parked` with the tool,
   and from a tick `job_missed`, `job_interrupted`, `job_expired`, and
   `job_skipped`, each under the run's session, or `schedule` when there is
   none. The run log (`~/.agent86/schedule.log` by default, mode 0600, moved
   to `.1` past 1 MB) gets one line per run and per thing a tick found, never
   a run's output; a busy run lock is not logged, since the daemon retries
   every few seconds while a manual run goes. The start-up note
   (`src/schedule_note.rs`), shown by the interface and the plain loop at a
   terminal: each job not seen before, the runs that ended since the last
   look, and each parked run with its question, every time until it is
   answered; `~/.agent86/schedule-seen.json` remembers what was shown. The
   tick checking the service entry's binary path came with slice 8.
7. **Desktop notifications** (`src/notify.rs`), with `notify` per job and
   in `[schedule]`. Tests: the command line per OS, and which statuses
   notify under each setting.
   *(Built 2026-12-14.)* `[schedule] notify` (`attention` by default,
   `always`, `never`) and a job's own `notify` (also a `schedule_create`
   argument), which wins. `attention` is every end but `ok`: besides failed,
   parked, and interrupted, as decided, also stopped (a limit, continuable),
   expired, and missed, since each needs the user to look or act. Sent for
   scheduled runs and for what a tick finds (interrupted, expired, missed),
   never for `schedule run` or `continue`, whose user is watching. The text
   never becomes script: `osascript` gets it as `argv` to a fixed AppleScript,
   `notify-send` after `--`, and PowerShell through environment variables its
   fixed script reads, under PowerShell's own application id (Windows shows
   toasts only from a registered one). The title is the task, the body what
   happened and the command that deals with it, on one line, cut at 240
   characters. A notifier that is missing, fails, or takes over 15 seconds is
   a run-log line. `AGENT86_NOTIFY_RECORD=<file>` records the commands
   instead of running them, which the CLI tests set. Run live: none yet; the
   macOS script was compiled with `osacompile`, and the Linux and Windows
   commands are checked only as command lines.
8. **`install-service`, `uninstall-service`, `status`** (`src/service.rs`).
   Tests: each OS's definition against a golden file on every platform (the
   binary path, `tick_s`, `PATH`, no key), the commands recorded by the fake
   runner, the binary path per install kind, and a missing path reported by
   `status`. An opt-in live test per OS, like `tests/os_keyring.rs`, installs,
   sees one tick, and uninstalls; it stays out of CI.
   *(Built 2026-12-14.)* `agent86 schedule install-service` (run again to
   replace the entry), `uninstall-service`, and `status`. The definitions are
   pure functions of the binary, `tick_s`, `PATH`, and the home directory,
   checked against `tests/fixtures/service/` on every platform (the Task
   Scheduler XML byte for byte, CRLF). systemd: `OnCalendar` when `tick_s`
   divides a minute, an hour, or a day evenly, else `OnUnitActiveSec` (which
   has no `Persistent=` catch-up); units go under `$XDG_CONFIG_HOME` when it
   is set. Windows: the repetition is whole minutes, at least one (Task
   Scheduler's floor), and the tick runs through `conhost.exe --headless` so
   no console window opens each minute; the task gets the user's own
   environment, so it sets no `PATH`. What was installed is recorded in
   `~/.agent86/schedule-service.json`, which `status` and `uninstall-service`
   read (nothing recorded: neither runs a service manager), and `tick` logs and
   warns when the binary it names is gone. The key warning names each
   provider a job would use (the jobs' models, `[schedule] default_model`,
   `[model] default`) whose `api_key_env` is set here and whose key is not in
   the keyring. Commands go through `service::Runner`; `tests/service.rs`
   records them. The live test (`AGENT86_TEST_SERVICE_LIVE=1`) installs,
   asks the service manager, and uninstalls an entry of its own name running
   `/usr/bin/true` (or `whoami.exe`), never the user's; it does not wait for
   a tick. Run live on macOS only; the systemd units and the Task Scheduler
   XML are not yet checked against a real systemd or Windows.
9. **Docs, ADR 0007, and the plan.** *(Built 2026-12-14.)* ADR 0007 (the
   decisions and the threat model of decision 6), the user's account in
   `docs/FEATURES.md` ("Scheduled jobs"), the README, the plan, and
   `CLAUDE.md`. Left out of 1.5.0, and listed in the plan's "Not
   implemented": `agent86 schedule add` (decision 6's command for the user;
   jobs come only from `schedule_create` so far), the `/schedule` panel,
   `[schedule] max_concurrent` (one run at a time, as designed for the first
   release, with no setting), parking a sub-agent's question (declined, as
   decision 8's first slice says), and the heartbeat, which was then only
   proposed (planned for 1.6.0 since 2026-12-29).

## Testing strategy (matching the repo's conventions)

- No network or credentials in default tests: the mock provider and recorded
  fixtures, with an isolated `HOME`/`USERPROFILE` and working directory (the
  `tests/cli_run.rs` pattern).
- The schedule math is pure, so it gets exhaustive unit tests, the
  highest-value and cheapest tests.
- The store: round trip, atomic write (a crash mid-write simulated), and
  contention for both locks, including a session's `schedule_create` while a
  run holds the run lock (it must not wait).
- The daemon: a short-interval job against the mock server, checking that it
  fires, advances, catches up once, and shuts down cleanly.
- Parking: as listed in decision 8, including Python's models reading a
  parked `state_json`.
- The tools: approval in every mode and with no prompt, and their effect on
  the store.
- Failure paths: a bad model, a missing workspace, a changed project file, a
  cost-cap trip, and a killed run. Each records a clean status and never
  panics.

## Risks and open questions

- **A sleeping laptop:** nothing fires while the machine is asleep. The OS
  entry (decision 7) runs a tick soon after wake, and the catch-up rule fires
  each missed job once, so "I was asleep at 9am" runs the job at wake, not at
  9. A hard deadline on a machine that sleeps needs the machine awake, and
  agent86 does not change power settings. The docs should say this plainly.
- **Service managers differ in the details**: launchd's handling of missed
  intervals, systemd user sessions without linger, and Task Scheduler's
  battery conditions, which the XML must turn off. These are the likeliest
  parts to need fixes after the first live run on each OS, and the release
  notes should say which platforms were run live.
- **Harness build cost per fire:** building a harness (the provider and MCP
  servers) per run is correct but wasteful for frequent jobs. The first
  version builds and drops one per run; a later one could pool harnesses
  keyed by `(workspace, model)`, or run in item 17's supervisor.
- **Unattended runs are the risk surface.** See decision 6's threat model.
  The ADR states it.
- **Parking inside sub-agents** is left for later (decision 8). Until then, a
  job that delegates has its sub-agents' questions declined.
- **Notifications** (decided with the maintainer, 2026-12-14, replacing
  "on every run" of 2026-10-31, which would be noisy for a 15-minute
  heartbeat): `[schedule] notify = "attention"` by default (a run that
  failed, parked, or was interrupted, and an item left `waiting`, `stuck`,
  or `proposed`), with `"always"` and `"never"`, and a per-job `notify` that
  overrides it.
- **Secrets:** jobs cannot use session secrets or remembered project secrets
  (decision 6). Only keyring and environment provider keys are available.
- **Naming:** decided (see the plan): `agent86 schedule …`, with `daemon`,
  `tick`, `continue`, and the service commands as subcommands.
