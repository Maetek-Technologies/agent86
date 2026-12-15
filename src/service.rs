//! `agent86 schedule install-service`, `uninstall-service`, and `status`, beyond
//! Python (`docs/scheduling.md`, decision 7; 1.5.0, slice 8).
//!
//! A per-user entry in the OS's own scheduler runs `agent86 schedule tick` every
//! `[schedule] tick_s`, never a system service, since only the user's login
//! session can read their keyring:
//!
//! - Linux and the other Unixes: systemd user units (`<name>.service`, a
//!   oneshot, and `<name>.timer`) in `~/.config/systemd/user/`, enabled with
//!   `systemctl --user enable --now`;
//! - macOS: a LaunchAgent in `~/Library/LaunchAgents/`, loaded with `launchctl
//!   bootstrap gui/<uid>`;
//! - Windows: a Task Scheduler task from an XML definition (`schtasks /Create
//!   /XML`), as the current user, only while they are logged on.
//!
//! The definitions are pure functions of a [`ServiceSpec`] (the binary, the
//! tick, `PATH`, the home directory), checked against golden files on every
//! platform. Commands run through [`Runner`], so tests record them and never
//! touch a real service manager. No entry ever holds a key.
//!
//! What was installed is recorded in `~/.agent86/schedule-service.json`, so
//! `status` and each tick (in the run log) can say when the binary the entry
//! names is gone, as an update can leave it.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The entry's name: the systemd units' and the task's.
pub const NAME: &str = "agent86-schedule";

/// The LaunchAgent's label.
pub const LABEL: &str = "com.maetek.agent86.schedule";

/// The record of what was installed, under `~/.agent86`.
pub const RECORD_FILE: &str = "schedule-service.json";

/// Which service manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Systemd,
    Launchd,
    Windows,
}

impl Os {
    /// This platform's.
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Launchd
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Systemd
        }
    }
}

/// What an entry is made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    pub os: Os,
    /// The entry's name ([`NAME`], or [`LABEL`] on macOS); the live test uses
    /// its own, so it never touches the user's entry.
    pub name: String,
    /// The binary the entry runs: one that outlives updates ([`service_binary`]).
    pub binary: PathBuf,
    pub tick_s: u64,
    /// `PATH` as it was at install (not a secret), for MCP servers started with
    /// `npx` or `uvx`, and for the npm launcher's `node`.
    pub path: String,
    pub home: PathBuf,
    /// Windows: `DOMAIN\user`, whom the task runs as.
    pub user: String,
}

/// The binary an entry should run: for an npm install, the launcher on `PATH`
/// (the package directory is replaced by each update); for cargo, its `bin`
/// directory's; otherwise the running executable.
pub fn service_binary(
    install: crate::update::Install,
    exe: &Path,
    cargo_bin: Option<&Path>,
    path: &str,
) -> PathBuf {
    let file = if cfg!(windows) {
        "agent86.exe"
    } else {
        "agent86"
    };
    match install {
        crate::update::Install::Npm => {
            let launcher = if cfg!(windows) {
                "agent86.cmd"
            } else {
                "agent86"
            };
            std::env::split_paths(path)
                .map(|dir| dir.join(launcher))
                .find(|candidate| candidate.is_file())
                .unwrap_or_else(|| exe.to_owned())
        }
        crate::update::Install::Cargo => cargo_bin
            .map(|bin| bin.join(file))
            .unwrap_or_else(|| exe.to_owned()),
        crate::update::Install::Archive => exe.to_owned(),
    }
}

// ---- The definitions ----------------------------------------------------------

/// The header every definition starts with, in its own comment syntax.
const WRITTEN_BY: &str = "Written by `agent86 schedule install-service`; `agent86 schedule uninstall-service` removes it.";

/// A value for a systemd unit's `ExecStart` word or `Environment=` assignment,
/// quoted: `\` and `"` escaped, `%` doubled (specifiers), and in `ExecStart`
/// (`exec`), which expands variables, `$` doubled.
fn systemd_quoted(value: &str, exec: bool) -> String {
    let mut quoted = String::from('"');
    for c in value.chars() {
        match c {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            '$' if exec => quoted.push_str("$$"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// The systemd service unit: one tick, then exit.
pub fn systemd_service(spec: &ServiceSpec) -> String {
    format!(
        "# {WRITTEN_BY}\n\
         [Unit]\n\
         Description=agent86 scheduled jobs (one tick)\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={} schedule tick\n\
         Environment={}\n\
         Environment={}\n",
        systemd_quoted(&spec.binary.display().to_string(), true),
        systemd_quoted(&format!("PATH={}", spec.path), false),
        systemd_quoted(&format!("HOME={}", spec.home.display()), false),
    )
}

/// `OnCalendar=` for every `tick_s`, when it divides a minute, an hour, or a
/// day evenly; `None` otherwise.
fn calendar(tick_s: u64) -> Option<String> {
    let tick = tick_s.max(1);
    if tick < 60 && 60_u64.is_multiple_of(tick) {
        Some(format!("*-*-* *:*:0/{tick}"))
    } else if tick.is_multiple_of(60) && tick < 3600 && 60_u64.is_multiple_of(tick / 60) {
        Some(format!("*-*-* *:0/{}:00", tick / 60))
    } else if tick.is_multiple_of(3600) && tick < 86_400 && 24_u64.is_multiple_of(tick / 3600) {
        Some(format!("*-*-* 0/{}:00:00", tick / 3600))
    } else if tick == 86_400 {
        Some("*-*-* 00:00:00".into())
    } else {
        None
    }
}

/// The systemd timer: every `tick_s` on the calendar, with `Persistent=true`
/// running an elapse missed while off or asleep at once; a tick that divides
/// nothing evenly is an interval from the last run instead (and catches up on
/// the next tick).
pub fn systemd_timer(spec: &ServiceSpec) -> String {
    let every = match calendar(spec.tick_s) {
        Some(calendar) => format!("OnCalendar={calendar}\nPersistent=true\n"),
        None => format!("OnUnitActiveSec={}s\n", spec.tick_s.max(1)),
    };
    format!(
        "# {WRITTEN_BY}\n\
         [Unit]\n\
         Description=Run agent86 scheduled jobs every {tick} seconds\n\
         \n\
         [Timer]\n\
         OnStartupSec=60\n\
         {every}\
         AccuracySec=1s\n\
         Unit={name}.service\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n",
        tick = spec.tick_s.max(1),
        name = spec.name,
    )
}

fn xml_escaped(value: &str) -> String {
    let mut escaped = String::new();
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// The LaunchAgent: `StartInterval` of `tick_s` (launchd runs a missed interval
/// on wake) and `RunAtLoad`.
pub fn launchd_plist(spec: &ServiceSpec) -> String {
    let string = |value: &str| format!("<string>{}</string>", xml_escaped(value));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <!-- {written} -->\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t{label}\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t{binary}\n\
         \t\t<string>schedule</string>\n\
         \t\t<string>tick</string>\n\
         \t</array>\n\
         \t<key>StartInterval</key>\n\
         \t<integer>{tick}</integer>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         \t<key>ProcessType</key>\n\
         \t<string>Background</string>\n\
         \t<key>EnvironmentVariables</key>\n\
         \t<dict>\n\
         \t\t<key>PATH</key>\n\
         \t\t{path}\n\
         \t\t<key>HOME</key>\n\
         \t\t{home}\n\
         \t</dict>\n\
         </dict>\n\
         </plist>\n",
        written = xml_escaped(WRITTEN_BY),
        label = string(&spec.name),
        binary = string(&spec.binary.display().to_string()),
        tick = spec.tick_s.max(1),
        path = string(&spec.path),
        home = string(&spec.home.display().to_string()),
    )
}

/// The Task Scheduler task: at logon, repeated every `tick_s` (at least a
/// minute, Task Scheduler's floor), as the user, only while they are logged on
/// (never storing a password), starting a missed run as soon as it can, and
/// never two at once. The tick runs through `conhost --headless`, so no console
/// window opens every minute. The task gets the user's own environment, so it
/// sets none.
pub fn task_xml(spec: &ServiceSpec) -> String {
    let minutes = spec.tick_s.max(1).div_ceil(60);
    let user = xml_escaped(&spec.user);
    let binary = spec.binary.display().to_string();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n\
         \x20 <RegistrationInfo>\r\n\
         \x20   <Description>agent86 scheduled jobs: runs agent86 schedule tick. {written}</Description>\r\n\
         \x20 </RegistrationInfo>\r\n\
         \x20 <Triggers>\r\n\
         \x20   <LogonTrigger>\r\n\
         \x20     <Enabled>true</Enabled>\r\n\
         \x20     <UserId>{user}</UserId>\r\n\
         \x20     <Repetition>\r\n\
         \x20       <Interval>PT{minutes}M</Interval>\r\n\
         \x20       <StopAtDurationEnd>false</StopAtDurationEnd>\r\n\
         \x20     </Repetition>\r\n\
         \x20   </LogonTrigger>\r\n\
         \x20 </Triggers>\r\n\
         \x20 <Principals>\r\n\
         \x20   <Principal id=\"Author\">\r\n\
         \x20     <UserId>{user}</UserId>\r\n\
         \x20     <LogonType>InteractiveToken</LogonType>\r\n\
         \x20     <RunLevel>LeastPrivilege</RunLevel>\r\n\
         \x20   </Principal>\r\n\
         \x20 </Principals>\r\n\
         \x20 <Settings>\r\n\
         \x20   <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\r\n\
         \x20   <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\r\n\
         \x20   <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\r\n\
         \x20   <StartWhenAvailable>true</StartWhenAvailable>\r\n\
         \x20   <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\r\n\
         \x20   <Enabled>true</Enabled>\r\n\
         \x20 </Settings>\r\n\
         \x20 <Actions Context=\"Author\">\r\n\
         \x20   <Exec>\r\n\
         \x20     <Command>conhost.exe</Command>\r\n\
         \x20     <Arguments>--headless {arguments}</Arguments>\r\n\
         \x20   </Exec>\r\n\
         \x20 </Actions>\r\n\
         </Task>\r\n",
        written = xml_escaped(WRITTEN_BY),
        arguments = xml_escaped(&format!("\"{binary}\" schedule tick")),
    )
}

/// `text` as UTF-16LE with a byte-order mark, as `schtasks /XML` reads it.
pub fn utf16_with_bom(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

// ---- Running commands ---------------------------------------------------------

/// What a command did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ran {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs the service manager's commands; tests record them instead.
pub trait Runner {
    fn run(&self, program: &str, args: &[String]) -> Result<Ran, String>;
}

/// The real one.
pub struct System;

impl Runner for System {
    fn run(&self, program: &str, args: &[String]) -> Result<Ran, String> {
        let output = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| format!("could not run {program}: {error}"))?;
        Ok(Ran {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// Run a command that must succeed.
fn must(runner: &dyn Runner, program: &str, arguments: Vec<String>) -> Result<(), String> {
    let ran = runner.run(program, &arguments)?;
    if ran.success {
        Ok(())
    } else {
        let said = ran.stderr.trim();
        let said = if said.is_empty() {
            ran.stdout.trim()
        } else {
            said
        };
        Err(format!(
            "`{program} {}` failed{}",
            arguments.join(" "),
            if said.is_empty() {
                String::new()
            } else {
                format!(": {said}")
            }
        ))
    }
}

// ---- Where things go ----------------------------------------------------------

/// The record of an installed entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub os: Os,
    pub name: String,
    pub binary: PathBuf,
    pub tick_s: u64,
    /// The definition files written (none for Windows, whose task lives in
    /// Task Scheduler).
    #[serde(default)]
    pub files: Vec<PathBuf>,
    /// When, as RFC 3339.
    pub installed_at: String,
}

/// The record's file under `home`.
pub fn record_file(home: &Path) -> PathBuf {
    home.join(".agent86").join(RECORD_FILE)
}

/// The installed entry's record, if there is one.
pub fn installed(home: &Path) -> Option<Installed> {
    let text = std::fs::read_to_string(record_file(home)).ok()?;
    serde_json::from_str(&text).ok()
}

/// systemd's user unit directory: `$XDG_CONFIG_HOME/systemd/user`, else
/// `~/.config/systemd/user`.
fn systemd_dir(home: &Path, xdg_config_home: Option<&Path>) -> PathBuf {
    xdg_config_home
        .filter(|dir| dir.is_absolute())
        .map_or_else(|| home.join(".config"), Path::to_owned)
        .join("systemd")
        .join("user")
}

/// The user id launchd's `gui/<uid>` domain needs: the owner of the home
/// directory, which is the user installing.
fn uid(home: &Path) -> Result<u32, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(home)
            .map(|meta| meta.uid())
            .map_err(|error| format!("could not read {}: {error}", home.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = home;
        Err("launchd is only on macOS".into())
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    std::fs::write(path, bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

// ---- Install, uninstall, status -----------------------------------------------

/// Install (or replace) the entry `spec` describes, and record it. Returns
/// what was installed.
pub fn install(
    spec: &ServiceSpec,
    runner: &dyn Runner,
    xdg_config_home: Option<&Path>,
    now: jiff::Timestamp,
) -> Result<Installed, String> {
    let mut files = Vec::new();
    match spec.os {
        Os::Systemd => {
            let dir = systemd_dir(&spec.home, xdg_config_home);
            let service = dir.join(format!("{}.service", spec.name));
            let timer = dir.join(format!("{}.timer", spec.name));
            write_file(&service, systemd_service(spec).as_bytes())?;
            write_file(&timer, systemd_timer(spec).as_bytes())?;
            files = vec![service, timer];
            must(runner, "systemctl", args(&["--user", "daemon-reload"]))?;
            must(
                runner,
                "systemctl",
                args(&["--user", "enable", "--now", &format!("{}.timer", spec.name)]),
            )?;
        }
        Os::Launchd => {
            let plist = spec
                .home
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{}.plist", spec.name));
            write_file(&plist, launchd_plist(spec).as_bytes())?;
            files = vec![plist.clone()];
            let domain = format!("gui/{}", uid(&spec.home)?);
            // A previous install is unloaded first; none is not an error.
            let _ = runner.run(
                "launchctl",
                &args(&["bootout", &format!("{domain}/{}", spec.name)]),
            );
            must(
                runner,
                "launchctl",
                args(&["bootstrap", &domain, &plist.display().to_string()]),
            )?;
        }
        Os::Windows => {
            let xml =
                std::env::temp_dir().join(format!("{}-{}.xml", spec.name, std::process::id()));
            write_file(&xml, &utf16_with_bom(&task_xml(spec)))?;
            let created = must(
                runner,
                "schtasks",
                args(&[
                    "/Create",
                    "/TN",
                    &spec.name,
                    "/XML",
                    &xml.display().to_string(),
                    "/F",
                ]),
            );
            let _ = std::fs::remove_file(&xml);
            created?;
        }
    }
    let record = Installed {
        os: spec.os,
        name: spec.name.clone(),
        binary: spec.binary.clone(),
        tick_s: spec.tick_s,
        files,
        installed_at: now.to_string(),
    };
    let text = serde_json::to_string_pretty(&record).map_err(|error| error.to_string())?;
    write_file(&record_file(&spec.home), text.as_bytes())?;
    Ok(record)
}

/// Remove the installed entry and its record. `Ok(None)` when none is recorded.
pub fn uninstall(home: &Path, runner: &dyn Runner) -> Result<Option<Installed>, String> {
    let Some(record) = installed(home) else {
        return Ok(None);
    };
    match record.os {
        Os::Systemd => {
            // Already disabled by hand is not an error.
            let _ = runner.run(
                "systemctl",
                &args(&[
                    "--user",
                    "disable",
                    "--now",
                    &format!("{}.timer", record.name),
                ]),
            );
            remove_files(&record.files)?;
            must(runner, "systemctl", args(&["--user", "daemon-reload"]))?;
        }
        Os::Launchd => {
            let domain = format!("gui/{}", uid(home)?);
            let _ = runner.run(
                "launchctl",
                &args(&["bootout", &format!("{domain}/{}", record.name)]),
            );
            remove_files(&record.files)?;
        }
        Os::Windows => {
            let ran = runner.run("schtasks", &args(&["/Delete", "/TN", &record.name, "/F"]))?;
            // Deleted by hand is not an error; anything else is.
            if !ran.success && schtasks_knows(runner, &record.name) {
                return Err(format!(
                    "`schtasks /Delete /TN {}` failed: {}",
                    record.name,
                    ran.stderr.trim()
                ));
            }
        }
    }
    let _ = std::fs::remove_file(record_file(home));
    Ok(Some(record))
}

fn remove_files(files: &[PathBuf]) -> Result<(), String> {
    for file in files {
        match std::fs::remove_file(file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not remove {}: {error}", file.display())),
        }
    }
    Ok(())
}

fn schtasks_knows(runner: &dyn Runner, name: &str) -> bool {
    runner
        .run("schtasks", &args(&["/Query", "/TN", name]))
        .is_ok_and(|ran| ran.success)
}

/// What `status` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub installed: Installed,
    /// The binary the entry runs still exists.
    pub binary_exists: bool,
    /// The service manager has it loaded and active; `None` when it could not
    /// be asked.
    pub active: Option<bool>,
}

/// The installed entry's state, or `None` when none is recorded. The service
/// manager is only asked when something is installed.
pub fn status(home: &Path, runner: &dyn Runner) -> Option<Status> {
    let installed = installed(home)?;
    let active = match installed.os {
        Os::Systemd => runner
            .run(
                "systemctl",
                &args(&["--user", "is-active", &format!("{}.timer", installed.name)]),
            )
            .ok()
            .map(|ran| ran.stdout.trim() == "active"),
        Os::Launchd => uid(home).ok().and_then(|uid| {
            runner
                .run(
                    "launchctl",
                    &args(&["print", &format!("gui/{uid}/{}", installed.name)]),
                )
                .ok()
                .map(|ran| ran.success)
        }),
        Os::Windows => runner
            .run("schtasks", &args(&["/Query", "/TN", &installed.name]))
            .ok()
            .map(|ran| ran.success),
    };
    Some(Status {
        binary_exists: installed.binary.is_file(),
        installed,
        active,
    })
}

/// The run log's warning for a tick when the installed entry names a binary
/// that is gone (an update moved it), or `None`.
pub fn missing_binary(home: &Path) -> Option<String> {
    let installed = installed(home)?;
    (!installed.binary.exists()).then(|| {
        format!(
            "the service runs {}, which is gone; run `agent86 schedule install-service` again",
            installed.binary.display()
        )
    })
}

/// Providers whose key a service would not have: their `api_key_env` is set in
/// this environment but the keyring holds nothing for them, and a service
/// starts with almost no environment. `providers` are the ones jobs use.
pub fn keys_only_in_environment(
    config: &crate::config::Config,
    providers: &[String],
    store: &dyn crate::secrets::SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for name in providers {
        let Some(section) = config.providers.get(name) else {
            continue;
        };
        let Some(variable) = section.api_key_env.as_deref().filter(|v| !v.is_empty()) else {
            continue;
        };
        let in_environment = env(variable).is_some_and(|value| !value.is_empty());
        if in_environment
            && store
                .get_password(crate::secrets::SERVICE_NAME, name)
                .is_none()
            && !found.iter().any(|(known, _)| known == name)
        {
            found.push((name.clone(), variable.to_owned()));
        }
    }
    found
}

/// The providers jobs would use: the jobs' own models (`job_models`),
/// `[schedule] default_model`, and `[model] default`, in that order, without
/// repeats.
pub fn providers_used(config: &crate::config::Config, job_models: &[String]) -> Vec<String> {
    let refs = job_models.iter().cloned().chain([
        config.schedule.default_model.clone(),
        config.model.default.clone(),
    ]);
    let mut providers: Vec<String> = Vec::new();
    for text in refs {
        if let Ok(model) = crate::types::ModelRef::parse(&text) {
            if !providers.contains(&model.provider) {
                providers.push(model.provider);
            }
        }
    }
    providers
}
