//! Desktop notifications for scheduled runs, beyond Python (`docs/scheduling.md`;
//! 1.5.0, slice 7).
//!
//! Sent by shelling out to what each OS already has: `osascript` on macOS,
//! `notify-send` on Linux and the other Unixes, and a PowerShell toast on
//! Windows. No dependency, so nothing new to build on five targets. The text
//! never becomes part of a script: `osascript` gets it as `argv` to a fixed
//! AppleScript, `notify-send` as arguments after `--`, and PowerShell through
//! environment variables its fixed script reads. A missing tool (a headless Pi
//! has no `notify-send`) is an error the caller logs, never a failure of the run.
//!
//! `AGENT86_NOTIFY_RECORD=<file>` appends each command, as JSON, to the file
//! instead of running it: the CLI tests use it, so they never show a real
//! notification and can check which runs send one.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The variable that records commands instead of running them.
pub const RECORD_ENV: &str = "AGENT86_NOTIFY_RECORD";

/// How long a notifier may take before it is killed (PowerShell starts slowly).
const TIMEOUT: Duration = Duration::from_secs(15);

/// The most of a body sent.
const MAX_BODY_CHARS: usize = 240;

/// Windows only shows toasts from a registered application id; PowerShell's own
/// is always there.
const POWERSHELL_APP_ID: &str =
    r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe";

/// The PowerShell script: the text comes from the environment, never the script.
const TOAST_SCRIPT: &str = "\
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null
$template = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02)
$text = $template.GetElementsByTagName('text')
$text.Item(0).AppendChild($template.CreateTextNode($env:AGENT86_NOTIFY_TITLE)) > $null
$text.Item(1).AppendChild($template.CreateTextNode($env:AGENT86_NOTIFY_BODY)) > $null
$toast = [Windows.UI.Notifications.ToastNotification]::new($template)
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($env:AGENT86_NOTIFY_APP).Show($toast)";

/// The AppleScript: the title and body are its arguments.
const APPLESCRIPT: [&str; 3] = [
    "on run argv",
    "display notification (item 2 of argv) with title (item 1 of argv)",
    "end run",
];

/// Which notifier a platform has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    MacOs,
    /// Linux and the other Unixes: `notify-send` (libnotify).
    Unix,
    Windows,
}

impl Os {
    /// The platform this was built for.
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

/// What to tell the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: String,
}

impl Notification {
    /// A notification, each part on one line, the body cut to a glance.
    pub fn new(title: &str, body: &str) -> Self {
        let one_line = |text: &str| -> String {
            text.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .filter(|c| !c.is_control())
                .collect()
        };
        let mut body = one_line(body);
        if let Some((cut, _)) = body.char_indices().nth(MAX_BODY_CHARS) {
            body.truncate(cut);
            body.push('…');
        }
        Self {
            title: one_line(title),
            body,
        }
    }
}

/// A command line to run, with the environment it adds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NotifyCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// The command that shows `notification` on `os`.
pub fn command(os: Os, notification: &Notification) -> NotifyCommand {
    let owned = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect();
    match os {
        Os::MacOs => {
            let mut args: Vec<String> = Vec::new();
            for line in APPLESCRIPT {
                args.push("-e".into());
                args.push(line.into());
            }
            args.push(notification.title.clone());
            args.push(notification.body.clone());
            NotifyCommand {
                program: "osascript".into(),
                args,
                env: Vec::new(),
            }
        }
        Os::Unix => NotifyCommand {
            program: "notify-send".into(),
            args: owned(&[
                "--app-name=agent86",
                "--",
                &notification.title,
                &notification.body,
            ]),
            env: Vec::new(),
        },
        Os::Windows => NotifyCommand {
            program: "powershell".into(),
            args: owned(&[
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                TOAST_SCRIPT,
            ]),
            env: vec![
                ("AGENT86_NOTIFY_TITLE".into(), notification.title.clone()),
                ("AGENT86_NOTIFY_BODY".into(), notification.body.clone()),
                ("AGENT86_NOTIFY_APP".into(), POWERSHELL_APP_ID.into()),
            ],
        },
    }
}

/// Show `notification` on this platform, or record it under [`RECORD_ENV`].
/// An error says why it was not shown, for the run log.
pub fn send(notification: &Notification) -> Result<(), String> {
    let command = command(Os::current(), notification);
    if let Some(file) = std::env::var_os(RECORD_ENV).filter(|file| !file.is_empty()) {
        return record(&command, std::path::Path::new(&file));
    }
    run(&command)
}

fn record(command: &NotifyCommand, file: &std::path::Path) -> Result<(), String> {
    use std::io::Write as _;
    let line = serde_json::to_string(command).map_err(|error| error.to_string())?;
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .map_err(|error| error.to_string())?;
    writeln!(out, "{line}").map_err(|error| error.to_string())
}

fn run(command: &NotifyCommand) -> Result<(), String> {
    let mut child = Command::new(&command.program)
        .args(&command.args)
        .envs(command.env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not run {}: {error}", command.program))?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{} exited with {status}", command.program)),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} took too long and was stopped", command.program));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => return Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Notification {
        Notification::new(
            "agent86: Check \"the\" build",
            "job-1 failed: it's $HOME `rm -rf` \\ \"quoted\"\nsecond line",
        )
    }

    #[test]
    fn the_text_is_one_line_and_cut_to_a_glance() {
        let note = Notification::new("  a\ttitle\n", &"x".repeat(300));
        assert_eq!(note.title, "a title");
        assert_eq!(note.body.chars().count(), MAX_BODY_CHARS + 1);
        assert!(note.body.ends_with('…'));
        assert_eq!(
            sample().body,
            "job-1 failed: it's $HOME `rm -rf` \\ \"quoted\" second line"
        );
    }

    #[test]
    fn macos_passes_the_text_as_arguments_to_a_fixed_script() {
        let note = sample();
        let command = command(Os::MacOs, &note);
        assert_eq!(command.program, "osascript");
        assert_eq!(
            command.args,
            [
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                note.title.as_str(),
                note.body.as_str(),
            ]
        );
        assert!(command.env.is_empty());
    }

    #[test]
    fn unix_passes_the_text_after_the_end_of_options() {
        let note = Notification::new("--urgency=critical", "-t 0");
        let command = command(Os::Unix, &note);
        assert_eq!(command.program, "notify-send");
        assert_eq!(
            command.args,
            ["--app-name=agent86", "--", "--urgency=critical", "-t 0"]
        );
    }

    #[test]
    fn windows_reads_the_text_from_the_environment_never_the_script() {
        let note = sample();
        let command = command(Os::Windows, &note);
        assert_eq!(command.program, "powershell");
        let script = command.args.last().unwrap();
        assert_eq!(script, TOAST_SCRIPT);
        assert!(!script.contains("Check"), "the text is not in the script");
        assert_eq!(
            command.env,
            [
                ("AGENT86_NOTIFY_TITLE".to_owned(), note.title.clone()),
                ("AGENT86_NOTIFY_BODY".to_owned(), note.body.clone()),
                (
                    "AGENT86_NOTIFY_APP".to_owned(),
                    POWERSHELL_APP_ID.to_owned()
                ),
            ]
        );
    }

    #[test]
    fn a_missing_notifier_is_an_error_not_a_panic() {
        let missing = NotifyCommand {
            program: "agent86-no-such-notifier".into(),
            args: Vec::new(),
            env: Vec::new(),
        };
        let error = run(&missing).unwrap_err();
        assert!(
            error.starts_with("could not run agent86-no-such-notifier"),
            "{error}"
        );
    }
}
