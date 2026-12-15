//! `agent86 schedule install-service`, `uninstall-service`, and `status`
//! (1.5.0, slice 8): each OS's definition against a golden file, on every
//! platform, and install, uninstall, and status through a recording runner, so
//! no test touches a real service manager. `AGENT86_TEST_SERVICE_LIVE=1` runs
//! the opt-in live round trip on this OS, under a name of its own.

use agent86::secrets::{SecretStore, SERVICE_NAME};
use agent86::service::{self, Os, Ran, Runner, ServiceSpec};
use std::cell::RefCell;
use std::path::{Path, PathBuf};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/service")
}

/// A fresh, empty directory standing in for the home directory.
fn temp_home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agent86-service-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A spec with nothing taken from this machine, so the golden files hold on
/// every platform. The values carry characters each format must escape.
fn golden_spec(os: Os) -> ServiceSpec {
    ServiceSpec {
        os,
        name: match os {
            Os::Launchd => service::LABEL.into(),
            _ => service::NAME.into(),
        },
        binary: PathBuf::from("/opt/agent 86/bin/agent$86"),
        tick_s: 60,
        path: "/opt/agent 86/bin:/usr/bin:/bin:/home/a&b/100%$x".into(),
        home: PathBuf::from("/home/a&b"),
        user: "HOST\\a&b".into(),
    }
}

/// Compare with the golden file; `AGENT86_UPDATE_GOLDEN=1` writes it instead.
fn golden(name: &str, actual: &str) {
    let path = fixtures().join(name);
    if std::env::var_os("AGENT86_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(fixtures()).unwrap();
        std::fs::write(&path, actual).unwrap();
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert_eq!(actual, expected, "{name} differs from its golden file");
}

#[test]
fn each_definition_matches_its_golden_file() {
    golden(
        "agent86-schedule.service",
        &service::systemd_service(&golden_spec(Os::Systemd)),
    );
    golden(
        "agent86-schedule.timer",
        &service::systemd_timer(&golden_spec(Os::Systemd)),
    );
    golden(
        "com.maetek.agent86.schedule.plist",
        &service::launchd_plist(&golden_spec(Os::Launchd)),
    );
    golden(
        "agent86-schedule.xml",
        &service::task_xml(&golden_spec(Os::Windows)),
    );
}

#[test]
fn the_timer_follows_the_tick() {
    let timer = |tick_s| {
        service::systemd_timer(&ServiceSpec {
            tick_s,
            ..golden_spec(Os::Systemd)
        })
    };
    assert!(timer(15).contains("OnCalendar=*-*-* *:*:0/15\nPersistent=true\n"));
    assert!(timer(300).contains("OnCalendar=*-*-* *:0/5:00\n"));
    assert!(timer(7200).contains("OnCalendar=*-*-* 0/2:00:00\n"));
    assert!(timer(86_400).contains("OnCalendar=*-*-* 00:00:00\n"));
    // Nothing divides 7 minutes evenly into an hour: an interval instead.
    let odd = timer(420);
    assert!(odd.contains("OnUnitActiveSec=420s\n"), "{odd}");
    assert!(!odd.contains("OnCalendar"), "{odd}");

    // Task Scheduler repeats in whole minutes, at least one.
    let task = |tick_s| {
        service::task_xml(&ServiceSpec {
            tick_s,
            ..golden_spec(Os::Windows)
        })
    };
    assert!(task(15).contains("<Interval>PT1M</Interval>"));
    assert!(task(90).contains("<Interval>PT2M</Interval>"));
    assert!(service::launchd_plist(&ServiceSpec {
        tick_s: 45,
        ..golden_spec(Os::Launchd)
    })
    .contains("<integer>45</integer>"));
}

#[test]
fn the_task_is_written_as_utf16_with_a_bom() {
    let bytes = service::utf16_with_bom("<a/>");
    assert_eq!(bytes, [0xFF, 0xFE, b'<', 0, b'a', 0, b'/', 0, b'>', 0]);
}

/// How a recording runner answers a command.
type Answer = Box<dyn Fn(&str, &[String]) -> Ran>;

/// Records every command and answers each with `answer`.
struct Recording {
    commands: RefCell<Vec<String>>,
    answer: Answer,
}

impl Recording {
    fn succeeding() -> Self {
        Self::answering(|_, _| Ran {
            success: true,
            stdout: "active\n".into(),
            stderr: String::new(),
        })
    }

    fn answering(answer: impl Fn(&str, &[String]) -> Ran + 'static) -> Self {
        Self {
            commands: RefCell::new(Vec::new()),
            answer: Box::new(answer),
        }
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.commands.borrow_mut())
    }
}

impl Runner for Recording {
    fn run(&self, program: &str, args: &[String]) -> Result<Ran, String> {
        self.commands
            .borrow_mut()
            .push(format!("{program} {}", args.join(" ")));
        Ok((self.answer)(program, args))
    }
}

fn spec_in(home: &Path, os: Os, binary: &Path) -> ServiceSpec {
    ServiceSpec {
        os,
        name: "agent86-schedule-test".into(),
        binary: binary.to_owned(),
        tick_s: 60,
        path: "/usr/bin".into(),
        home: home.to_owned(),
        user: "HOST\\someone".into(),
    }
}

fn now() -> jiff::Timestamp {
    "2026-12-14T09:00:00Z".parse().unwrap()
}

#[test]
fn systemd_install_status_and_uninstall() {
    let home = temp_home("systemd");
    let binary = home.join("agent86");
    std::fs::write(&binary, "").unwrap();
    let runner = Recording::succeeding();
    // No status, and no command, before anything is installed.
    assert!(service::status(&home, &runner).is_none());
    assert!(runner.take().is_empty());

    let spec = spec_in(&home, Os::Systemd, &binary);
    let record = service::install(&spec, &runner, None, now()).unwrap();
    let units = home.join(".config/systemd/user");
    let service_file = units.join("agent86-schedule-test.service");
    let timer_file = units.join("agent86-schedule-test.timer");
    assert_eq!(record.files, vec![service_file.clone(), timer_file.clone()]);
    assert_eq!(
        std::fs::read_to_string(&service_file).unwrap(),
        service::systemd_service(&spec)
    );
    assert!(timer_file.is_file());
    assert_eq!(
        runner.take(),
        [
            "systemctl --user daemon-reload",
            "systemctl --user enable --now agent86-schedule-test.timer",
        ]
    );
    assert_eq!(service::installed(&home), Some(record));

    let status = service::status(&home, &runner).unwrap();
    assert_eq!(status.active, Some(true));
    assert!(status.binary_exists);
    assert_eq!(
        runner.take(),
        ["systemctl --user is-active agent86-schedule-test.timer"]
    );
    assert_eq!(service::missing_binary(&home), None);

    // An update moved the binary: status and each tick say so.
    std::fs::remove_file(&binary).unwrap();
    assert!(!service::status(&home, &runner).unwrap().binary_exists);
    runner.take();
    let warning = service::missing_binary(&home).unwrap();
    assert!(warning.contains("install-service"), "{warning}");

    service::uninstall(&home, &runner).unwrap().unwrap();
    assert!(!service_file.exists() && !timer_file.exists());
    assert!(service::installed(&home).is_none());
    assert_eq!(
        runner.take(),
        [
            "systemctl --user disable --now agent86-schedule-test.timer",
            "systemctl --user daemon-reload",
        ]
    );
    // Nothing installed: nothing to do, and no command.
    assert_eq!(service::uninstall(&home, &runner).unwrap(), None);
    assert!(runner.take().is_empty());
}

#[test]
fn systemd_units_follow_xdg_config_home() {
    let home = temp_home("xdg");
    let xdg = home.join("xdg");
    let runner = Recording::succeeding();
    let record = service::install(
        &spec_in(&home, Os::Systemd, &home.join("agent86")),
        &runner,
        Some(&xdg),
        now(),
    )
    .unwrap();
    assert!(record.files[0].starts_with(xdg.join("systemd/user")));
}

#[test]
fn a_failed_command_fails_the_install_and_records_nothing() {
    let home = temp_home("fails");
    let runner = Recording::answering(|_, args| Ran {
        success: !args.iter().any(|arg| arg == "enable"),
        stdout: String::new(),
        stderr: "Failed to connect to bus\n".into(),
    });
    let error = service::install(
        &spec_in(&home, Os::Systemd, &home.join("agent86")),
        &runner,
        None,
        now(),
    )
    .unwrap_err();
    assert!(error.contains("enable --now"), "{error}");
    assert!(error.contains("Failed to connect to bus"), "{error}");
    assert!(service::installed(&home).is_none());
}

#[test]
fn windows_install_status_and_uninstall() {
    let home = temp_home("windows");
    let runner = Recording::succeeding();
    let spec = spec_in(&home, Os::Windows, &home.join("agent86.exe"));
    let record = service::install(&spec, &runner, None, now()).unwrap();
    assert!(record.files.is_empty());
    let commands = runner.take();
    assert_eq!(commands.len(), 1);
    assert!(
        commands[0].starts_with("schtasks /Create /TN agent86-schedule-test /XML "),
        "{commands:?}"
    );
    assert!(commands[0].ends_with(" /F"), "{commands:?}");
    // The temporary definition is gone once the task exists.
    let xml = commands[0]
        .trim_start_matches("schtasks /Create /TN agent86-schedule-test /XML ")
        .trim_end_matches(" /F");
    assert!(!Path::new(xml).exists());

    assert_eq!(service::status(&home, &runner).unwrap().active, Some(true));
    assert_eq!(runner.take(), ["schtasks /Query /TN agent86-schedule-test"]);

    service::uninstall(&home, &runner).unwrap().unwrap();
    assert_eq!(
        runner.take(),
        ["schtasks /Delete /TN agent86-schedule-test /F"]
    );
    assert!(service::installed(&home).is_none());
}

#[test]
fn a_task_deleted_by_hand_still_uninstalls() {
    let home = temp_home("windows-gone");
    let ok = Recording::succeeding();
    service::install(
        &spec_in(&home, Os::Windows, &home.join("agent86.exe")),
        &ok,
        None,
        now(),
    )
    .unwrap();
    let gone = Recording::answering(|_, _| Ran {
        success: false,
        stdout: String::new(),
        stderr: "ERROR: The system cannot find the file specified.\n".into(),
    });
    service::uninstall(&home, &gone).unwrap().unwrap();
    assert!(service::installed(&home).is_none());
}

#[cfg(unix)]
#[test]
fn launchd_install_status_and_uninstall() {
    use std::os::unix::fs::MetadataExt as _;
    let home = temp_home("launchd");
    let uid = std::fs::metadata(&home).unwrap().uid();
    let runner = Recording::succeeding();
    let spec = spec_in(&home, Os::Launchd, &home.join("agent86"));
    let record = service::install(&spec, &runner, None, now()).unwrap();
    let plist = home.join("Library/LaunchAgents/agent86-schedule-test.plist");
    assert_eq!(record.files, vec![plist.clone()]);
    assert_eq!(
        std::fs::read_to_string(&plist).unwrap(),
        service::launchd_plist(&spec)
    );
    assert_eq!(
        runner.take(),
        [
            format!("launchctl bootout gui/{uid}/agent86-schedule-test"),
            format!("launchctl bootstrap gui/{uid} {}", plist.display()),
        ]
    );
    assert_eq!(service::status(&home, &runner).unwrap().active, Some(true));
    assert_eq!(
        runner.take(),
        [format!("launchctl print gui/{uid}/agent86-schedule-test")]
    );
    service::uninstall(&home, &runner).unwrap().unwrap();
    assert!(!plist.exists());
    assert_eq!(
        runner.take(),
        [format!("launchctl bootout gui/{uid}/agent86-schedule-test")]
    );
}

struct OneKey(&'static str);

impl SecretStore for OneKey {
    fn get_password(&self, service: &str, account: &str) -> Option<String> {
        (service == SERVICE_NAME && account == self.0).then(|| "stored".to_owned())
    }
}

#[test]
fn keys_only_in_the_environment_are_named() {
    let config = agent86::config::builtin_config();
    let jobs = ["anthropic:claude-x", "openai:gpt-x", "ollama:m"].map(String::from);
    let providers = service::providers_used(&config, &jobs);
    assert!(providers.starts_with(&[
        "anthropic".to_owned(),
        "openai".to_owned(),
        "ollama".to_owned()
    ]));
    let env = |name: &str| {
        matches!(name, "ANTHROPIC_API_KEY" | "OPENAI_API_KEY").then(|| "sk-test".to_owned())
    };
    // OpenAI's key is in the keyring; Anthropic's only in the environment;
    // Ollama has none to find.
    let found = service::keys_only_in_environment(&config, &providers, &OneKey("openai"), &env);
    assert_eq!(
        found,
        [("anthropic".to_owned(), "ANTHROPIC_API_KEY".to_owned())]
    );
}

/// `AGENT86_TEST_SERVICE_LIVE=1`: install, ask, and remove a real entry on
/// this OS, under its own name and pointing at a binary that does nothing, so
/// the user's own entry is never touched. Never in CI.
#[test]
fn live_round_trip() {
    if std::env::var("AGENT86_TEST_SERVICE_LIVE").as_deref() != Ok("1") {
        return;
    }
    let home = agent86::config::home_dir().expect("a home directory");
    let os = Os::current();
    let spec = ServiceSpec {
        os,
        name: match os {
            Os::Launchd => "com.maetek.agent86.schedule-livetest".into(),
            _ => "agent86-schedule-livetest".into(),
        },
        // Something harmless that ignores `schedule tick`.
        binary: if cfg!(windows) {
            PathBuf::from(r"C:\Windows\System32\whoami.exe")
        } else {
            PathBuf::from("/usr/bin/true")
        },
        tick_s: 3600,
        path: std::env::var("PATH").unwrap_or_default(),
        home: temp_home("live-record"),
        user: format!(
            "{}\\{}",
            std::env::var("USERDOMAIN").unwrap_or_default(),
            std::env::var("USERNAME").unwrap_or_default()
        ),
    };
    // The record goes in a temporary home, never the user's; systemd only
    // reads units from the real config directory.
    let units = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    service::install(
        &spec,
        &service::System,
        Some(&units),
        jiff::Timestamp::now(),
    )
    .unwrap();
    let status = service::status(&spec.home, &service::System).unwrap();
    let removed = service::uninstall(&spec.home, &service::System);
    assert_eq!(status.active, Some(true));
    removed.unwrap().unwrap();
}
