# 0007. Scheduled jobs: the agent schedules work for itself, and a per-user OS entry runs it

## Status

Accepted — 2026-12-14 (decided with the maintainer on 2026-10-31, revised 2026-11-15 and 2026-12-14; built 2026-12-14 in nine slices for 1.5.0, PRs #216 to #224)

## Context

People want an agent that does recurring or later work on its own: "every weekday at 9, summarize the open issues in this repository", "in two hours, check whether the build finished". Python has no scheduler, so this is beyond Python, with no compatibility surface beyond the session database every run already uses.

Three facts shape the design:

- **Nobody is there.** A scheduled turn has no terminal, no editor, and no one to approve a side effect, enter a secret, or answer a question. Until 1.3.0, a turn that needed someone could only decline and carry on, or fail. Checkpointing tier 1 (1.0.21: the session saved after every step) and tier 2 (1.3.0: `--continue` from the last step) make it possible to stop and resume later instead.
- **Keys live in the user's keyring**, which only the user's login session can read: the Secret Service needs the session bus, a LaunchDaemon cannot open the login keychain, and a Windows service running as LocalSystem cannot see the user's Credential Manager. A system-wide service would run jobs with no keys.
- **A definition the user approved once runs many times, unattended.** That turns one bad turn (a prompt injection in a web page, an MCP result, or a file) into persistence, unless creation is guarded and runs are bounded.

The full design, its revisions, and the slices are in [docs/scheduling.md](../scheduling.md); this ADR records the decisions and the threat model.

## Decision

**Ruling:** the model creates jobs (`at`, `every`, `daily_at`) through `schedule_create`, asked about in every approval mode but `deny`; they live in `~/.agent86/schedule.json`, and `agent86 schedule tick` (called every minute by one per-user OS entry that `install-service` writes, or looped by `schedule daemon`) runs each due job as a fresh, cost-capped turn in the creating session's workspace, which, under the default `ask`, does its reads and parks at its first side effect until the user continues it.

### Jobs and their store

- **A file, not the memory database.** `~/.agent86/schedule.json` (`{"version": 1, "jobs": [...]}`, `[schedule] path`), written through a temporary file and a rename under an OS lock, mode 0600 on Unix. A store that does not parse, or that a newer agent86 wrote, is an error and is never written over. The memory database stays Python's schema; each run is an ordinary session in it.
- **Three forms, no cron parser.** `at` (RFC 3339, one-shot), `every` (seconds, at least `tick_s`, on a grid from creation), and `daily_at` (`HH:MM` in an IANA zone, `UTC`, or an offset, the system's when absent, with optional weekdays). A DST gap moves the time forward by its length and a repeated hour fires once (jiff's `Compatible`). The math is pure and in the core crate, so session timers can share it later.
- **Catch-up.** A recurring job that missed fires (a laptop asleep) fires once and skips to the next occurrence after now. A one-shot fires if it is late by less than `grace_s` (an hour), and is otherwise `missed` and disabled.

### Creating jobs

- `schedule_create`, `schedule_cancel`, and `schedule_list` are offered in a session's main loop (`run`, the interface, the plain loop, ACP), never to a sub-agent (`ToolContext::fork` drops them) or a job run (`setup::assemble_in` never registers them), so a job cannot make jobs.
- Create and cancel name the store as their `guarded_target`, so the gate asks in every mode but `deny`, including `auto`, and refuses when nobody can be asked. The question shows the whole definition; for an `auto` job it names the tools that will run unattended. A definition that could only fail is refused before anyone is asked (`Tool::refusal`).
- A job runs in the workspace of the session that created it; the tool takes no workspace argument, so a model cannot point a job outside its jail. The tools see only that workspace's jobs, and never a run's output.
- The task passes the ingress guardrail at creation and at every run.
- `install-service` is a command only the user runs, never a tool.

### Running jobs

- **A fresh, bounded turn per fire.** The job's own configuration (the user's file plus the workspace's project file, under the trust recorded at creation), its model (else `[schedule] default_model`, else `[model] default`), a fresh session, and the circuit breaker's caps. A project file that changed since creation fails the run rather than run under a configuration the user never approved; a tick never asks.
- **Approval per job:** `ask` (the default) runs reads and parks at the first call that would be asked about; `deny` declines side effects and carries on; `auto` runs them. A job may also name a specialty or a tool allowlist, which only narrow (`ToolScope`).
- **Parking.** A job run's gate decides `PARKED` where it would ask. The loop decides a step's every call before any runs, so on a park nothing in the step has run: the step stays unanswered in the history, `OpenTurn::parked` records the question, and the turn ends `parked`. The user continues it from any surface (`schedule continue`, `run --session <id> --continue`, `/continue`, ACP, `sdk`), is asked the original question, and the turn goes on. A run parked longer than `park_expiry_h` (72) is answered as declined and `expired`. A sub-agent's question in a job run is declined, for now.
- **At most once.** A run is recorded `running` and the next fire advanced under the store lock before the turn starts. A separate run lock, never waited for, covers the whole run, so a tick that finds a run `running` with the lock free knows its process died and marks it `interrupted`, for the user to continue; nothing is continued automatically.
- **No session secrets.** `request_secret` and `ask_user` are not offered, and remembered project secrets are not loaded. Provider keys come from the keyring.

### Firing

- **The OS fires `agent86 schedule tick`**, not a resident agent86 process. One per-user entry serves every job, so creating a job never touches the OS: systemd user units (a oneshot service and a timer with `Persistent=true`), a LaunchAgent (`StartInterval`, `RunAtLoad`), or a Task Scheduler task (a logon trigger with a repetition, only while the user is logged on, `StartWhenAvailable`). Never system-wide, never storing a password, never waking the machine.
- The definitions are written by agent86, in Rust, as pure functions checked against golden files; commands go through a runner the tests record. The entry names a binary that outlives updates (the npm launcher, cargo's `bin`, or the running executable), records `PATH`, never a key, and `install-service` warns about providers whose key is only in the environment. `status` and each tick say when the entry's binary is gone.
- `agent86 schedule daemon` is the foreground alternative, for machines with no per-user service manager.

### Seeing it

`agent86 schedule list|show|cancel|run|continue`; a run log (`[schedule] log`); `job_*` trace events; a start-up note in the interface and the plain loop listing jobs not seen before (however they got into the store), runs since the last look, and parked runs with their questions; and desktop notifications for runs that need the user (`[schedule] notify`, per job), sent by shelling out with the text never becoming script.

### Configuration

`[schedule]` (`enabled`, `path`, `tick_s`, `grace_s`, `park_expiry_h`, `log`, `default_model`, `notify`) is read from the user's file only. A project file's `[schedule]` is dropped, not merely untrusted: every setting there would run things unattended.

### Threat model

Unattended runs are the risk surface. The defenses:

- creation asked about in every mode, the whole definition shown, `auto` spelled out;
- `ask` as the default, so side effects wait for the user;
- scopes, which only narrow;
- the breaker's caps on steps, cost, time, and errors;
- the ingress guardrail on the task and the observation guardrail on what the run reads;
- no session secrets in a run, and no way for a run to create jobs;
- visibility at the next start, whatever wrote the store.

What remains:

- **A definition approved once runs many times.** Content a later run reads can steer it. Under `ask` that ends at a park; under `auto` it runs, which is why the creation question names the unattended tools.
- **The shell can edit the store.** Under `auto` with `run_command` (there is no OS sandbox yet), the model can write `schedule.json` directly, as it can write `config.toml`. The boundary is `run_command` itself, not new here, but scheduling makes it persistent. The start-up note lists jobs the user has not seen, and such jobs still go through every per-run check. Signing definitions would not help, since the same shell can reach the keyring.
- **Headless Linux.** A user timer runs without a login only with `loginctl enable-linger`, and the Secret Service is then often locked; such a run fails with the provider's missing-key error, recorded on the job, and never waits for an unlock, and agent86 never writes a key into a unit.

### Considered and rejected

- **A `jobs` table in the memory database:** it couples scheduling to an embedder that can be off, and the schema is Python's.
- **A resident daemon at login as the primary trigger** (the decision of 2026-10-31, revised 2026-11-15): it cannot fire for a machine that was asleep, which the OS schedulers handle.
- **The model writing cron or Task Scheduler entries through `run_command`:** fragile, invisible, and outside every check above.
- **A system-wide service:** it loses the keyring.
- **A cron parser:** a dependency for forms nobody has asked for; weekdays cover the common request.
- **`auto` as the default** (the decision of 2026-10-31, replaced 2026-12-14 once parking existed): with parking, `ask` lets a job do its reads and wait for the user before changing anything.
- **A Go helper for the OS parts:** a second toolchain, scanner, and binary for three templates and a few commands.
- **The `service-manager` crate:** it aims at long-running services, not per-user timers with catch-up.

## Consequences

- agent86 can do work with no session open, and the safe default is that it changes nothing without the user, while still doing the reading.
- Every run is an ordinary session, so everything that works on sessions (resume, `--continue`, the trace, memory) works on runs.
- `OpenTurn::parked` is new in `state_json`; Python's models ignore it, as they ignore the rest of `open_turn`.
- A job run differs from an interactive turn: no session secrets, no `ask_user`, no sub-agent questions, and a gate that parks. A feature that assumes someone is there has to say what it does in a job run.
- The OS definitions were checked live on macOS only at first; systemd and Task Scheduler are pinned by golden files and need live checks before they can be called proven.
- Not built in 1.5.0, and left open: `agent86 schedule add` (the user's own command for creating a job), a `/schedule` panel, `max_concurrent` above 1, parking a sub-agent's question, and the heartbeat (a task list the agent keeps, proposed 2026-11-18; planned for 1.6.0 since 2026-12-29).
- Every new tool must be checked against `NOT_IN_A_JOB` (`crates/agent86-core/src/tools/schedule.rs`): a tool that needs a person is never offered in a job's allowlist.
