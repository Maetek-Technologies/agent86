//! The interactive REPL, ported from Python's `ui/repl.py` (the plain `input()`
//! loop) and the slash-command registry both of Python's surfaces share,
//! `tui/commands.py`.
//!
//! Python's default surface is a full-screen Textual app, with this loop as the
//! fallback for `--plain`, `AGENT86_PLAIN`, piped stdin, or a terminal that cannot
//! host it. Here the default is the inline interface in `crate::ui`, which runs the
//! same registry on the same [`Repl`].
//!
//! Ctrl+C during a turn cancels it at the next safe point, as Python's full-screen
//! app does with its cancel key: the turn ends with `[cancelled]` and is saved. At
//! the prompt, Ctrl+C starts a fresh line; Ctrl+D (Ctrl+Z, Enter on Windows) quits.

use crate::agent::Harness;
use crate::approval::{stdout_prompt, ApprovalPrompt};
use crate::config::{Config, ConfigPaths};
use crate::history::PromptHistory;
use crate::limits::{configured, setting, LimitKind};
use crate::mentions::expand_mentions;
use crate::pricing::{format_cost, PriceTable, UNPRICED_LABEL};
use crate::secrets::{SecretStore, SERVICE_NAME};
use crate::session::{AgentState, SessionInfo, SessionStore};
use crate::session_dirs::SessionDirs;
use crate::setup::{assemble, build_provider, SetupError, REPL_MODEL_HELP};
use crate::turn::format_turn_summary;
use crate::types::{ApprovalMode, ModelRef};
use std::io::{BufRead, IsTerminal, Write};
use std::sync::mpsc;

/// What both surfaces show when the session log is not being kept.
pub const NO_MEMORY_NOTE: &str =
    "memory is disabled - sessions are not saved, so there is nothing to resume";

/// Prefixes of the harness's own mid-turn notices. They arrive as ordinary text, but
/// they are the harness talking about the conversation, not the model answering, so
/// they are set apart (dim, on their own line).
pub const NOTICE_PREFIXES: [&str; 7] = [
    "[compacted",
    "[compacting",
    "[compaction",
    "[continuation",
    "[continuing",
    "[no answer",
    "[the model gave no answer",
];

/// The notice carried by this text, stripped, or `None` if it is not one.
pub fn notice_text(text: &str) -> Option<&str> {
    let stripped = text.trim();
    NOTICE_PREFIXES
        .iter()
        .any(|prefix| stripped.starts_with(prefix))
        .then_some(stripped)
}

// --------------------------------------------------------------------------
// Styled text
// --------------------------------------------------------------------------

/// The few Rich styles the REPL uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Plain,
    Dim,
    Bold,
    Cyan,
    BoldCyan,
    Green,
    Yellow,
    Red,
    BoldRed,
    DimRed,
    DimYellow,
    Italic,
    BoldUnderline,
    /// agent86UI's surfaces (beyond Python): their frame, never used for
    /// agent86's own panels or approvals.
    Magenta,
    BoldMagenta,
    /// Bold in one of the 256 terminal colours (the interface's logo gradient).
    BoldColor(u8),
    /// A foreground colour over an optional background, both in the 256 terminal
    /// colours: one cell of the startup header's half-block mascot.
    Pixels {
        fg: u8,
        bg: Option<u8>,
    },
}

impl Style {
    pub(crate) fn ansi(self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed(match self {
            Self::BoldColor(index) => {
                return std::borrow::Cow::Owned(format!("\x1b[1;38;5;{index}m"));
            }
            Self::Pixels { fg, bg: None } => {
                return std::borrow::Cow::Owned(format!("\x1b[38;5;{fg}m"));
            }
            Self::Pixels { fg, bg: Some(bg) } => {
                return std::borrow::Cow::Owned(format!("\x1b[38;5;{fg};48;5;{bg}m"));
            }
            Self::Plain => "",
            Self::Dim => "\x1b[2m",
            Self::Bold => "\x1b[1m",
            Self::Cyan => "\x1b[36m",
            Self::BoldCyan => "\x1b[1;36m",
            Self::Green => "\x1b[32m",
            Self::Yellow => "\x1b[33m",
            Self::Red => "\x1b[31m",
            Self::BoldRed => "\x1b[1;31m",
            Self::DimRed => "\x1b[2;31m",
            Self::DimYellow => "\x1b[2;33m",
            Self::Italic => "\x1b[3m",
            Self::BoldUnderline => "\x1b[1;4m",
            Self::Magenta => "\x1b[35m",
            Self::BoldMagenta => "\x1b[1;35m",
        })
    }
}

/// Text made of styled spans; what a slash command renders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Text {
    spans: Vec<(Style, String)>,
}

impl Text {
    pub fn plain(text: impl Into<String>) -> Self {
        Self::styled(Style::Plain, text)
    }

    pub fn styled(style: Style, text: impl Into<String>) -> Self {
        Self {
            spans: vec![(style, text.into())],
        }
    }

    pub fn push(&mut self, style: Style, text: impl Into<String>) -> &mut Self {
        self.spans.push((style, text.into()));
        self
    }

    pub fn append(&mut self, other: Text) -> &mut Self {
        self.spans.extend(other.spans);
        self
    }

    /// The styled pieces, in order.
    pub fn spans(&self) -> &[(Style, String)] {
        &self.spans
    }

    /// The text without styling.
    pub fn plain_text(&self) -> String {
        self.spans.iter().map(|(_, text)| text.as_str()).collect()
    }

    /// The text with ANSI styling when `color` is on.
    pub fn render(&self, color: bool) -> String {
        self.spans
            .iter()
            .map(|(style, text)| {
                if color && *style != Style::Plain && !text.is_empty() {
                    format!("{}{text}\x1b[0m", style.ansi())
                } else {
                    text.clone()
                }
            })
            .collect()
    }
}

/// A plain aligned table; Python renders the same columns as a Rich table.
fn table(title: &str, headers: &[&str], rows: &[Vec<(Style, String)>]) -> Text {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in rows {
        for (width, (_, cell)) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut text = Text::styled(Style::Bold, title);
    text.push(Style::Plain, "\n");
    let line = |cells: Vec<(Style, String)>, text: &mut Text| {
        let last = cells.len() - 1;
        for (index, (style, cell)) in cells.into_iter().enumerate() {
            let pad = if index == last {
                0
            } else {
                widths[index] - cell.chars().count() + 2
            };
            text.push(style, cell);
            text.push(Style::Plain, " ".repeat(pad));
        }
    };
    line(
        headers
            .iter()
            .map(|header| (Style::Bold, (*header).to_owned()))
            .collect(),
        &mut text,
    );
    for row in rows {
        text.push(Style::Plain, "\n");
        line(row.clone(), &mut text);
    }
    text
}

/// The startup identity panel, as Python's `banner(cfg, compact=False)`: a Rich
/// rounded panel titled `agent86`.
pub fn banner(config: &Config, version: &str) -> Text {
    panel(vec![
        vec![
            (Style::Plain, "version  ".into()),
            (Style::Cyan, version.into()),
        ],
        vec![
            (Style::Plain, "model    ".into()),
            (Style::Cyan, config.model.default.clone()),
            (Style::Plain, "   router ".into()),
            (Style::Cyan, config.model.router.as_str().into()),
        ],
        vec![
            (Style::Plain, "sandbox  ".into()),
            (Style::Cyan, config.sandbox.mode.as_str().into()),
            (Style::Plain, "   approval ".into()),
            (Style::Cyan, config.guardrails.approval.as_str().into()),
        ],
        vec![(Style::Dim, "Type /help for commands, /exit to quit.".into())],
    ])
}

/// A Rich rounded panel titled `agent86`, as wide as its widest row.
fn panel(rows: Vec<Vec<(Style, String)>>) -> Text {
    let width = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|(_, text)| text.chars().count())
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0);
    // Rich pads the title with a space each side and centres it in the top rule.
    let title = " agent86 ";
    let excess = width.saturating_sub(title.chars().count());
    let left = excess / 2;
    let mut text = Text::styled(
        Style::Cyan,
        format!(
            "╭─{}{title}{}─╮",
            "─".repeat(left),
            "─".repeat(excess - left)
        ),
    );
    for row in rows {
        let used: usize = row.iter().map(|(_, text)| text.chars().count()).sum();
        text.push(Style::Plain, "\n");
        text.push(Style::Cyan, "│ ");
        for (style, cell) in row {
            text.push(style, cell);
        }
        text.push(Style::Plain, " ".repeat(width - used));
        text.push(Style::Cyan, " │");
    }
    text.push(Style::Plain, "\n");
    text.push(Style::Cyan, format!("╰{}╯", "─".repeat(width + 2)));
    text
}

// --------------------------------------------------------------------------
// Slash commands
// --------------------------------------------------------------------------

/// What dispatching one input line did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A command ran; its output (if any) is in `render`.
    Handled,
    /// Not a command: run it as a turn.
    Turn,
    /// A command that asks for a turn of a particular kind, on
    /// [`CommandResult::directed`]: run it where turns run, since a command handler
    /// runs where an approval could never be answered. Beyond Python.
    Directed,
    Exit,
    /// An empty line: nothing to run and nothing to say.
    Noop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandResult {
    pub action: Action,
    pub render: Option<Text>,
    /// The conversation was reset, so the interface wipes its transcript and
    /// reprints the banner. Signalled here rather than by matching the command's
    /// name; the plain loop has no transcript and prints `render` regardless.
    pub clears_transcript: bool,
    /// The turn an [`Action::Directed`] asks for.
    pub directed: Option<DirectedTurn>,
}

/// A turn a command asks for, beyond Python. A skill run as a command
/// (`/<name> [task]`, `/skill <name> [task]`) is one; specialist sub-agents'
/// `/agent` (docs/subagents.md) is meant to join it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectedTurn {
    /// Run `task` with the skill `name` chosen ([`Harness::run_skill_turn`]).
    Skill { name: String, task: String },
    /// Run the specialist sub-agent `name` on `task` (`/agent`,
    /// [`Harness::run_agent_turn`]).
    Agent {
        name: String,
        task: String,
        with_context: bool,
    },
    /// Continue the session's unfinished last turn (`/continue`,
    /// [`Harness::continue_turn`]; checkpointing tier 2).
    Continue(Box<crate::agent::Continuation>),
}

impl CommandResult {
    fn of(action: Action) -> Self {
        Self {
            action,
            render: None,
            clears_transcript: false,
            directed: None,
        }
    }

    fn directed(turn: DirectedTurn) -> Self {
        Self {
            directed: Some(turn),
            ..Self::of(Action::Directed)
        }
    }

    fn handled(render: Text) -> Self {
        Self {
            render: Some(render),
            ..Self::of(Action::Handled)
        }
    }

    fn message(text: impl Into<String>) -> Self {
        Self::handled(Text::plain(text))
    }
}

/// What a bare command (no argument) asks the interface to pick, as Python's
/// `ChoiceKind`. The plain loop ignores it and runs the handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Model,
    Mode,
    ConfigModel,
    ConfigMcp,
    Resume,
}

/// One slash command, backing dispatch, `/help`, and the interface's command menu.
pub struct CommandEntry {
    pub name: &'static str,
    pub usage: &'static str,
    pub description: &'static str,
    handler: fn(&mut Repl, &str) -> CommandResult,
    pub needs_choice: Option<Choice>,
}

/// Python's registry, in its order.
pub const COMMANDS: [CommandEntry; 25] = [
    CommandEntry {
        name: "/help",
        usage: "/help",
        description: "Show this help",
        needs_choice: None,
        handler: |repl, _| CommandResult::handled(help_table(&repl.harness.context.skills)),
    },
    CommandEntry {
        name: "/config",
        usage: "/config",
        description: "Show the resolved configuration",
        needs_choice: None,
        handler: |repl, _| CommandResult::message(repl.config_render()),
    },
    CommandEntry {
        name: "/config model",
        usage: "/config model",
        description: "Manage providers & models: add, key, test, switch, save",
        needs_choice: Some(Choice::ConfigModel),
        handler: |_, _| {
            let mut text = Text::plain("The model manager is a TUI surface — press / and pick ");
            text.push(Style::Cyan, "/config model");
            text.push(Style::Plain, ", or run agent86 without --plain.");
            CommandResult::handled(text)
        },
    },
    CommandEntry {
        name: "/config mcp",
        usage: "/config mcp",
        description: "Manage MCP servers: add, test, enable/disable, remove",
        needs_choice: Some(Choice::ConfigMcp),
        handler: |_, _| {
            let mut text = Text::plain("The MCP manager is a TUI surface — press / and pick ");
            text.push(Style::Cyan, "/config mcp");
            text.push(Style::Plain, ", or run agent86 without --plain.");
            CommandResult::handled(text)
        },
    },
    CommandEntry {
        name: "/models",
        usage: "/models",
        description: "List configured models",
        needs_choice: None,
        handler: |repl, _| CommandResult::handled(models_tables(&repl.config, &*repl.secrets)),
    },
    CommandEntry {
        name: "/model",
        usage: "/model <provider:model>",
        description: "Switch the active model for this session",
        needs_choice: Some(Choice::Model),
        handler: |repl, arg| CommandResult::message(repl.set_model(arg)),
    },
    CommandEntry {
        name: "/tools",
        usage: "/tools",
        description: "List available tools",
        needs_choice: None,
        handler: |repl, _| CommandResult::message(repl.tools_render()),
    },
    CommandEntry {
        name: "/skills",
        usage: "/skills",
        description: "List available skills",
        needs_choice: None,
        handler: |repl, _| {
            let skills = &repl.harness.context.skills;
            if skills.is_empty() {
                return CommandResult::message("no skills discovered");
            }
            CommandResult::handled(skills_list(skills))
        },
    },
    CommandEntry {
        name: "/skill",
        usage: "/skill <name> [task]",
        description: "Run a skill now, with an optional task",
        needs_choice: None,
        handler: |repl, arg| repl.skill_command(arg),
    },
    CommandEntry {
        name: "/agent",
        usage: "/agent <name> <task>",
        description: "Run a specialist sub-agent now (--with-context first passes a summary)",
        needs_choice: None,
        handler: |repl, arg| repl.agent_command(arg),
    },
    CommandEntry {
        name: "/agents",
        usage: "/agents [name]",
        description: "List specialist sub-agents, or show one",
        needs_choice: None,
        handler: |repl, arg| CommandResult::message(agents_render(&repl.harness, arg)),
    },
    CommandEntry {
        name: "/memory",
        usage: "/memory",
        description: "Show memory stats and session id",
        needs_choice: None,
        handler: |repl, _| CommandResult::message(repl.memory_render()),
    },
    CommandEntry {
        name: "/mode",
        usage: "/mode [ask|auto|deny]",
        description: "Show/set approval mode (Shift+Tab cycles)",
        needs_choice: Some(Choice::Mode),
        handler: |repl, arg| CommandResult::message(repl.set_mode(arg)),
    },
    CommandEntry {
        name: "/cost",
        usage: "/cost",
        description: "Show token usage and cost this session",
        needs_choice: None,
        handler: |repl, _| CommandResult::message(repl.cost_render()),
    },
    // Beyond Python, which reads these limits only from config.
    CommandEntry {
        name: "/limits",
        usage: "/limits [name value]",
        description: "Show/set step and output limits for this session",
        needs_choice: None,
        handler: |repl, arg| repl.limits(arg),
    },
    // Beyond Python: a secret for the agent, entered hidden (see `crate::vault`).
    CommandEntry {
        name: "/secret",
        usage: "/secret [NAME]",
        description: "Enter a secret for the agent, hidden; list or forget them",
        needs_choice: None,
        handler: |repl, arg| repl.secret(arg),
    },
    // Beyond Python: how much of the model's reasoning and of each tool call the
    // interface shows. They are interface settings; the plain loop only says so.
    CommandEntry {
        name: "/thinking",
        usage: "/thinking [level|save]",
        description: "Show/set reasoning: full, summary, hidden (Ctrl+T cycles)",
        needs_choice: None,
        handler: |_, _| CommandResult::message(INTERFACE_ONLY),
    },
    CommandEntry {
        name: "/toolview",
        usage: "/toolview [level|save]",
        description: "Show/set tool calls: full, summary, hidden",
        needs_choice: None,
        handler: |_, _| CommandResult::message(INTERFACE_ONLY),
    },
    CommandEntry {
        name: "/sessions",
        usage: "/sessions",
        description: "List recent sessions",
        needs_choice: None,
        handler: |repl, _| CommandResult::handled(repl.sessions_render(now())),
    },
    CommandEntry {
        name: "/resume",
        usage: "/resume [session-id]",
        description: "Resume a saved session",
        needs_choice: Some(Choice::Resume),
        handler: |repl, arg| repl.resume(arg),
    },
    // Beyond Python: checkpointing tier 2 (docs/checkpointing.md).
    CommandEntry {
        name: "/continue",
        usage: "/continue",
        description: "Continue the last turn from where it stopped",
        needs_choice: None,
        handler: |repl, arg| repl.continue_command(arg),
    },
    // Beyond Python, which names a session once, from its first message.
    CommandEntry {
        name: "/rename",
        usage: "/rename <title>",
        description: "Rename this session",
        needs_choice: None,
        handler: |repl, arg| {
            CommandResult::message(rename_session(repl.store.as_ref(), &repl.state, arg).0)
        },
    },
    CommandEntry {
        name: "/clear",
        usage: "/clear",
        description: "Start a fresh conversation",
        needs_choice: None,
        handler: |repl, _| {
            repl.state = repl.new_session();
            CommandResult {
                clears_transcript: true,
                ..CommandResult::message("conversation cleared")
            }
        },
    },
    // Beyond Python: see `crate::update`.
    CommandEntry {
        name: "/update",
        usage: "/update [now]",
        description: "Check for a newer release; /update now installs it",
        needs_choice: None,
        handler: |_, arg| update_command(arg, true),
    },
    CommandEntry {
        name: "/exit",
        usage: "/exit",
        description: "Quit",
        needs_choice: None,
        handler: |_, _| CommandResult::of(Action::Exit),
    },
];

/// `/update`: say whether a newer release exists and how to install it, and with
/// `now`, install it. `inherit` lets the installer write to the terminal.
pub fn update_command(arg: &str, inherit: bool) -> CommandResult {
    let now = match arg.trim() {
        "" => false,
        "now" => true,
        _ => return CommandResult::message("usage: /update [now]"),
    };
    let plan = match crate::update::plan() {
        Ok(plan) => plan,
        Err(error) => {
            return CommandResult::handled(Text::styled(
                Style::Red,
                format!("could not check for a newer release: {error}"),
            ))
        }
    };
    if !now {
        return CommandResult::message(plan.describe());
    }
    match crate::update::apply(&plan, inherit) {
        Ok(text) => CommandResult::message(text),
        Err(error) => CommandResult::handled(Text::styled(Style::Red, error)),
    }
}

const INTERFACE_ONLY: &str =
    "this is a setting of the interactive interface; run agent86 without --plain to use it";

const SECRET_USAGE: &str =
    "/secret NAME enters a secret, hidden, and can remember it for this project · /secret lists them · /secret forget NAME drops one";

/// The name `/secret <arg>` asks to enter, when that is what it asks.
pub fn secret_to_enter(arg: &str) -> Option<&str> {
    match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
        [name] if *name != "forget" && crate::vault::valid_name(name) => Some(name),
        _ => None,
    }
}

const LIMITS_USAGE: &str = "/limits <steps|agent_steps|output> <n> sets one for this session · /limits reset · /limits save";

/// `/help`: every command, then (beyond Python) the skills that can be run as
/// commands, aligned in one column.
fn help_table(skills: &crate::skills::Skills) -> Text {
    let shortcuts: Vec<(String, String)> = skill_shortcuts(skills)
        .into_iter()
        .map(|skill| {
            (
                format!("/{} [task]", skill.name),
                crate::skills::one_line(&skill.description),
            )
        })
        .collect();
    let width = COMMANDS
        .iter()
        .map(|entry| entry.usage.chars().count())
        .chain(shortcuts.iter().map(|(usage, _)| usage.chars().count()))
        .max()
        .unwrap_or(0);
    let mut text = Text::default();
    for (index, entry) in COMMANDS.iter().enumerate() {
        if index > 0 {
            text.push(Style::Plain, "\n");
        }
        text.push(Style::Cyan, entry.usage);
        text.push(
            Style::Plain,
            format!(
                "{}{}",
                " ".repeat(width - entry.usage.chars().count() + 2),
                entry.description
            ),
        );
    }
    if !shortcuts.is_empty() {
        text.push(Style::Plain, "\n\nSkills");
        for (usage, description) in &shortcuts {
            text.push(Style::Plain, "\n");
            text.push(Style::Cyan, usage.as_str());
            if !description.is_empty() {
                text.push(
                    Style::Plain,
                    format!(
                        "{}{description}",
                        " ".repeat(width - usage.chars().count() + 2)
                    ),
                );
            }
        }
    }
    text
}

/// `/agent`'s argument as `(name, task, with_context)`, or what to say instead:
/// usage, an unknown name (with the ones there are), or a missing task. Shared by
/// both terminal surfaces and editors.
pub fn parse_agent_command(
    specialties: &crate::agents_def::Specialties,
    arg: &str,
) -> Result<(String, String, bool), String> {
    const USAGE: &str = "usage: /agent [--with-context] <name> <task> · /agents lists them";
    let mut rest = arg.trim();
    let mut with_context = false;
    if let Some(after) = rest.strip_prefix("--with-context") {
        if after.is_empty() || after.starts_with(char::is_whitespace) {
            with_context = true;
            rest = after.trim_start();
        }
    }
    let (name, task) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if name.is_empty() {
        return Err(USAGE.to_owned());
    }
    if specialties.get(name).is_none() {
        let known = specialties.names();
        return Err(format!(
            "no specialist sub-agent named '{}' (known: {})",
            crate::escape::show_controls(name),
            if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            }
        ));
    }
    let task = task.trim();
    if task.is_empty() {
        return Err(format!("/agent {name} needs a task · {USAGE}"));
    }
    Ok((name.to_owned(), task.to_owned(), with_context))
}

/// `/agents [name]`: every specialty with where it comes from and what it may use,
/// or one specialty in full. A project file the user has not approved shows its
/// name and path only, since its text is untrusted until then.
pub fn agents_render(harness: &Harness, arg: &str) -> String {
    use crate::escape::show_controls;
    let specialties = &harness.context.specialties;
    if !harness.agents.enabled {
        return "specialist sub-agents are off ([agents] enabled = false)".to_owned();
    }
    let path_of = |specialty: &crate::agents_def::Specialty| {
        specialty
            .source
            .path()
            .map(|path| show_controls(&crate::tools::display_path(path)))
    };
    let approved =
        |specialty: &crate::agents_def::Specialty| harness.subagents.approvals.approved(specialty);
    let name = arg.trim();
    if !name.is_empty() {
        let Some(specialty) = specialties.get(name) else {
            return format!(
                "no specialist sub-agent named '{}' (known: {})",
                show_controls(name),
                specialties.names().join(", ")
            );
        };
        let mut lines = vec![format!(
            "{} ({}{})",
            specialty.name,
            specialty.source.label(),
            path_of(specialty).map_or(String::new(), |path| format!(", {path}"))
        )];
        if !approved(specialty) {
            lines.push(
                "not approved yet: you are shown the whole file and asked before it first runs"
                    .to_owned(),
            );
            return lines.join("\n");
        }
        lines.push(show_controls(&specialty.description));
        let tools = match &specialty.tools {
            None => "all but delegate (inherited)".to_owned(),
            Some(tools) if tools.is_empty() => "none".to_owned(),
            Some(tools) => tools.join(", "),
        };
        lines.push(format!("tools: {}", show_controls(&tools)));
        if !specialty.confirm.is_empty() {
            lines.push(format!(
                "always asked: {}",
                show_controls(&specialty.confirm.join(", "))
            ));
        }
        if let Some(model) = &specialty.model {
            lines.push(format!("model: {}", show_controls(model)));
        }
        if let Some(steps) = specialty.max_steps {
            lines.push(format!("max_steps: {steps}"));
        }
        if let Some(mode) = specialty.approval {
            lines.push(format!("approval: {}", mode.as_str()));
        }
        if !specialty.skills.is_empty() {
            lines.push(format!(
                "skills: {}",
                show_controls(&specialty.skills.join(", "))
            ));
        }
        if specialty.worktree {
            lines.push("isolation: worktree (not supported yet)".to_owned());
        }
        lines.push(String::new());
        lines.push(show_controls(&specialty.instructions));
        return lines.join("\n");
    }
    if specialties.is_empty() {
        return "no specialist sub-agents".to_owned();
    }
    let mut lines = vec!["specialist sub-agents (/agent <name> <task> runs one):".to_owned()];
    for specialty in specialties.found.values() {
        let summary = if approved(specialty) {
            show_controls(&specialty.description)
        } else {
            "(project file, not approved yet)".to_owned()
        };
        lines.push(format!(
            "  {} [{}] {summary}",
            specialty.name,
            specialty.source.label()
        ));
    }
    for notice in &specialties.notices {
        lines.push(format!("  ! {notice}"));
    }
    lines.join("\n")
}

/// Whether `name` (without the slash) is a built-in command, `/exit` and `/quit`
/// included. A built-in always wins over a skill of the same name.
pub fn is_builtin_command(name: &str) -> bool {
    matches!(name, "exit" | "quit")
        || COMMANDS
            .iter()
            .any(|entry| entry.name.strip_prefix('/') == Some(name))
}

/// The skill a line runs and its task, beyond Python: `/skill <name> [task]` for
/// any discovered skill, or `/<name> [task]` for one in [`skill_shortcuts`]. `None`
/// for anything else, including an unknown name. Shared by both terminal surfaces
/// and editors, so a line means the same everywhere.
pub fn skill_invocation<'a>(
    skills: &crate::skills::Skills,
    line: &'a str,
) -> Option<(std::sync::Arc<crate::skills::Skill>, &'a str)> {
    let rest = line.trim().strip_prefix('/')?;
    let (word, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if word == "skill" {
        let after = after.trim_start();
        let (name, task) = after.split_once(char::is_whitespace).unwrap_or((after, ""));
        return skills.get(name).map(|skill| (skill.clone(), task.trim()));
    }
    let skill = skills.get(word)?;
    let shortcut = skill
        .command_name()
        .is_some_and(|name| !is_builtin_command(name));
    shortcut.then(|| (skill.clone(), after.trim()))
}

/// What `/skill` says instead of running anything: the usage with no name, or an
/// unknown name. `None` when the line names a skill. `arg` is what follows `/skill`.
pub fn skill_refusal(skills: &crate::skills::Skills, arg: &str) -> Option<String> {
    let name = arg.split_whitespace().next().unwrap_or("");
    if name.is_empty() {
        return Some("usage: /skill <name> [task] · /skills lists them".to_owned());
    }
    (!skills.contains_key(name)).then(|| format!("no skill named '{name}' · /skills lists them"))
}

/// What `/rename` shows with no title, and after a refusal.
pub const RENAME_USAGE: &str = "usage: /rename <title>";

/// `/rename [title]` on `state`'s session, beyond Python: with a title, set it
/// (cleaned by [`crate::session::clean_title`]) and return the confirmation and the
/// title; with none, show the current name and the usage. Shared by both terminal
/// surfaces and editors. Nothing is added to the conversation, and a session not
/// yet in the store is saved first, so the title has a row to go on.
pub fn rename_session(
    store: Option<&SessionStore>,
    state: &AgentState,
    arg: &str,
) -> (String, Option<String>) {
    let Some(store) = store else {
        return (
            "memory is disabled - sessions are not saved, so there is nothing to rename".to_owned(),
            None,
        );
    };
    if arg.trim().is_empty() {
        let current = match store.title(&state.session_id).ok().flatten() {
            Some(title) => format!("session name: {title}"),
            None => "this session has no name yet".to_owned(),
        };
        return (format!("{current}\n{RENAME_USAGE}"), None);
    }
    let Ok(title) = crate::session::clean_title(arg) else {
        return (
            format!("a session name cannot be empty\n{RENAME_USAGE}"),
            None,
        );
    };
    let renamed = store
        .set_title(&state.session_id, &title)
        .and_then(|found| {
            if found {
                return Ok(());
            }
            store.persist(state)?;
            store.set_title(&state.session_id, &title).map(drop)
        });
    match renamed {
        Ok(()) => (format!("session renamed: {title}"), Some(title)),
        Err(error) => (format!("could not rename the session: {error}"), None),
    }
}

/// The skills the user can run as `/<name>`, in discovery order: those whose name
/// can be a command ([`crate::skills::Skill::command_name`]) and is not a built-in's.
pub fn skill_shortcuts(
    skills: &crate::skills::Skills,
) -> Vec<&std::sync::Arc<crate::skills::Skill>> {
    skills
        .values()
        .filter(|skill| {
            skill
                .command_name()
                .is_some_and(|name| !is_builtin_command(name))
        })
        .collect()
}

/// `/skills`: each name on its own line, with its description (and any tool
/// restriction) indented under it. Python prints `name - description` on one
/// line, which is hard to scan once descriptions run past the terminal's width.
pub(crate) fn skills_list(skills: &crate::skills::Skills) -> Text {
    let mut text = Text::default();
    for (index, skill) in skills.values().enumerate() {
        if index > 0 {
            text.push(Style::Plain, "\n");
        }
        text.push(Style::BoldCyan, skill.name.as_str());
        let description = crate::skills::one_line(&skill.description);
        if !description.is_empty() {
            text.push(Style::Plain, format!("\n  {description}"));
        }
        if !skill.allowed_tools.is_empty() {
            text.push(
                Style::Dim,
                format!("\n  tools while active: {}", skill.allowed_tools.join(", ")),
            );
        }
        // Beyond Python: how to run it, when that is not simply `/<name>`.
        let how = match skill.command_name() {
            Some(name) if is_builtin_command(name) => Some(format!(
                "\n  run with /skill {name} (/{name} is a built-in command)"
            )),
            Some(_) => None,
            None if !skill.name.contains(char::is_whitespace) => {
                Some(format!("\n  run with /skill {}", skill.name))
            }
            None => {
                Some("\n  only the model can choose this one: its name is not a command".to_owned())
            }
        };
        if let Some(how) = how {
            text.push(Style::Dim, how);
        }
    }
    text.push(
        Style::Dim,
        "\n\nrun one with /<name> [task] or /skill <name> [task]",
    );
    text
}

/// Match `line` against the registry, longest name first, so `/config model`
/// wins over `/config` and `/models` is not read as `/model` plus `s`.
pub fn find_command_for_line(line: &str) -> Option<(&'static CommandEntry, String)> {
    let mut entries: Vec<&'static CommandEntry> = COMMANDS.iter().collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.name.len()));
    entries.into_iter().find_map(|entry| {
        if line == entry.name {
            Some((entry, String::new()))
        } else {
            line.strip_prefix(entry.name)
                .and_then(|rest| rest.strip_prefix(' '))
                .map(|arg| (entry, arg.trim().to_owned()))
        }
    })
}

/// Where a provider's key comes from, never the key itself. A server whose key is
/// optional (vLLM, beyond Python) shows `optional` when none resolves, not `none`.
fn key_source(
    name: &str,
    section: &crate::config::ProviderConfig,
    secrets: &dyn SecretStore,
) -> (Style, String) {
    let api_key_env = section.api_key_env.as_deref();
    let Some(variable) = api_key_env.filter(|variable| !variable.is_empty()) else {
        return (Style::Dim, "n/a".into());
    };
    if std::env::var_os(variable).is_some_and(|value| !value.is_empty()) {
        (Style::Green, "env".into())
    } else if secrets.get_password(SERVICE_NAME, name).is_some() {
        (Style::Green, "keyring".into())
    } else if crate::provider::key_optional(name, Some(section)) {
        (Style::Dim, "optional".into())
    } else {
        (Style::Yellow, "none".into())
    }
}

/// `/models`: the providers and where their keys come from, then the model roles.
pub fn models_tables(config: &Config, secrets: &dyn SecretStore) -> Text {
    let mut text = providers_table(config, secrets);
    text.push(Style::Plain, "\n");
    text.append(roles_table(config));
    text.append(keyring_line());
    text
}

/// `agent86 models` and a bare `agent86 config`, as Python's `_list_models`, which
/// puts the keyring line between the two tables.
pub fn cli_models_tables(config: &Config, secrets: &dyn SecretStore) -> Text {
    let mut text = providers_table(config, secrets);
    text.append(keyring_line());
    text.push(Style::Plain, "\n");
    text.append(roles_table(config));
    text
}

fn keyring_line() -> Text {
    let mut text = Text::plain("\nOS keyring: ");
    text.push(Style::Green, "available");
    text
}

fn providers_table(config: &Config, secrets: &dyn SecretStore) -> Text {
    let dash = || (Style::Dim, "-".to_owned());
    let providers: Vec<Vec<(Style, String)>> = config
        .providers
        .iter()
        .map(|(name, provider)| {
            vec![
                (Style::Plain, name.clone()),
                provider
                    .base_url
                    .clone()
                    .map_or_else(dash, |url| (Style::Plain, url)),
                provider
                    .api_key_env
                    .clone()
                    .map_or_else(dash, |env| (Style::Plain, env)),
                key_source(name, provider, secrets),
            ]
        })
        .collect();
    table(
        "Providers",
        &["Provider", "Base URL", "API key env", "Key"],
        &providers,
    )
}

fn roles_table(config: &Config) -> Text {
    let roles: Vec<Vec<(Style, String)>> = [
        ("default", &config.model.default),
        ("route.cheap", &config.model.route.cheap),
        ("route.frontier", &config.model.route.frontier),
    ]
    .into_iter()
    .map(|(role, reference)| {
        let valid = if ModelRef::parse(reference).is_ok() {
            (Style::Green, "ok".to_owned())
        } else {
            (Style::Red, "invalid".to_owned())
        };
        vec![
            (Style::Plain, role.to_owned()),
            (Style::Plain, reference.clone()),
            valid,
        ]
    })
    .collect();
    table("Model roles", &["Role", "Model", "Valid"], &roles)
}

/// The merged config layers as indented JSON, for `/config` and `agent86 config show`.
pub fn config_json(config: &Config) -> String {
    serde_json::to_value(&config.table)
        .and_then(|value| serde_json::to_string_pretty(&value))
        .unwrap_or_else(|error| format!("could not render the configuration: {error}"))
}

/// `when` (seconds since the epoch) as a coarse "how long ago", as Python's `relative_time`.
pub fn relative_time(when: f64, now: f64) -> String {
    if when == 0.0 {
        return "unknown".into();
    }
    let delta = now - when;
    if delta < 60.0 {
        // Covers a clock that skewed backwards, too.
        "just now".into()
    } else if delta < 3600.0 {
        format!("{}m ago", (delta / 60.0) as u64)
    } else if delta < 86400.0 {
        format!("{}h ago", (delta / 3600.0) as u64)
    } else if delta < 86400.0 * 30.0 {
        format!("{}d ago", (delta / 86400.0) as u64)
    } else {
        format!("{}mo ago", (delta / (86400.0 * 30.0)) as u64)
    }
}

/// One session as a single line, `title · id[:8] · how long ago`, as Python's
/// `session_label`. Shared by the session picker and anything else that lists
/// sessions on one line. The title is the user's own text, so it is drawn plain.
pub fn session_label(info: &SessionInfo, now: f64) -> String {
    format!(
        "{} · {} · {}",
        info.label(),
        short_id(&info.session_id),
        relative_time(info.updated_at, now)
    )
}

/// The model picker's choices, as Python's `model_choices`: the three role slots,
/// deduplicated by ref, with roles that share a ref named together
/// (`default, route.frontier — openai:gpt-4o`), then `extra`, the active
/// provider's catalog as (ref, label) with full refs, minus what is already listed.
/// Each choice is (label, ref).
pub fn model_choices(config: &Config, extra: &[(String, String)]) -> Vec<(String, String)> {
    let roles = [
        ("default", &config.model.default),
        ("route.cheap", &config.model.route.cheap),
        ("route.frontier", &config.model.route.frontier),
    ];
    let mut order: Vec<(&str, Vec<&str>)> = Vec::new();
    for (role, reference) in roles {
        if reference.is_empty() {
            continue;
        }
        match order
            .iter_mut()
            .find(|(seen, _)| *seen == reference.as_str())
        {
            Some((_, names)) => names.push(role),
            None => order.push((reference, vec![role])),
        }
    }
    let mut choices: Vec<(String, String)> = order
        .into_iter()
        .map(|(reference, names)| {
            (
                format!("{} — {reference}", names.join(", ")),
                reference.to_owned(),
            )
        })
        .collect();
    for (reference, label) in extra {
        if !choices.iter().any(|(_, listed)| listed == reference) {
            choices.push((label.clone(), reference.clone()));
        }
    }
    choices
}

pub(crate) fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn short_id(session_id: &str) -> &str {
    session_id
        .char_indices()
        .nth(8)
        .map_or(session_id, |(end, _)| &session_id[..end])
}

// --------------------------------------------------------------------------
// The REPL
// --------------------------------------------------------------------------

/// The interactive session: the harness, the live conversation, and the
/// prompt history, as Python's `_Repl`.
pub struct Repl {
    pub config: Config,
    pub harness: Harness,
    pub store: Option<SessionStore>,
    pub state: AgentState,
    /// The current model's `provider:model` ref, which usage is priced under.
    model_ref: String,
    prices: PriceTable,
    /// Where `/models` looks for stored keys.
    pub(crate) secrets: Box<dyn SecretStore>,
    /// Built on first use, so constructing a `Repl` never reads the history file.
    history: Option<PromptHistory>,
    /// How far the MCP note log has been shown.
    pub(crate) mcp_cursor: u64,
    /// Launch notes: resume, memory, MCP, collisions, sandbox, and the session id.
    pub startup_notes: Vec<String>,
    /// Where the configuration came from, so the interface can write it back and
    /// reload it; `None` when there is nowhere to write (tests).
    pub config_paths: Option<ConfigPaths>,
    /// Counts successful `/model` switches. Python tells a switch from a refusal by
    /// the provider object changing; this is the same signal.
    pub(crate) model_switches: u64,
    /// Where each session's directory is recorded, for editors' and browsers'
    /// session lists (beyond Python; see [`crate::session_dirs`]). `None` when
    /// sessions are not saved to a file.
    pub session_dirs: Option<SessionDirs>,
    /// The session whose directory has been recorded, so a session is recorded
    /// once, not on every save.
    dir_recorded: std::sync::Mutex<Option<String>>,
}

impl Repl {
    /// Build the harness and open (or resume) the session.
    pub fn new(
        config: Config,
        resume: Option<&str>,
        prompt: Option<ApprovalPrompt>,
        secrets: Box<dyn SecretStore>,
    ) -> Result<Self, SetupError> {
        let assembly = assemble(&config, prompt)?;
        Ok(Self::from_assembly(config, resume, assembly, secrets))
    }

    /// [`Repl::new`] with the store for remembered secrets given, so tests never
    /// reach the real keyring.
    pub fn with_secret_store(
        config: Config,
        resume: Option<&str>,
        prompt: Option<ApprovalPrompt>,
        secrets: Box<dyn SecretStore>,
        secret_store: Option<crate::secrets::SharedStore>,
    ) -> Result<Self, SetupError> {
        let assembly = crate::setup::assemble_with(&config, prompt, secret_store)?;
        Ok(Self::from_assembly(config, resume, assembly, secrets))
    }

    fn from_assembly(
        config: Config,
        resume: Option<&str>,
        assembly: crate::setup::Assembly,
        secrets: Box<dyn SecretStore>,
    ) -> Self {
        let mut resume_notes = Vec::new();
        let resumed = resume.and_then(|id| {
            let loaded = assembly
                .store
                .as_ref()
                .map(|store| store.load(id))
                .transpose()
                .unwrap_or_else(|error| {
                    resume_notes.push(error.to_string());
                    None
                })
                .flatten();
            match &loaded {
                None => resume_notes.push(format!("no session '{id}' found; starting fresh")),
                Some(state) => {
                    // The title is what tells the user which conversation they walked back into.
                    let note = format!(
                        "resumed session {} ({} messages)",
                        state.session_id,
                        state.messages.len()
                    );
                    let title = assembly
                        .store
                        .as_ref()
                        .and_then(|store| store.title(&state.session_id).ok().flatten());
                    resume_notes.push(match title {
                        Some(title) => format!("{note} - {title}"),
                        None => note,
                    });
                }
            }
            loaded
        });
        let mut repl = Self {
            prices: PriceTable::from_config(&config),
            model_ref: assembly.model_ref.to_string(),
            harness: assembly.harness,
            store: assembly.store,
            state: AgentState::new(),
            config,
            secrets,
            history: None,
            mcp_cursor: 0,
            startup_notes: Vec::new(),
            config_paths: None,
            model_switches: 0,
            session_dirs: None,
            dir_recorded: std::sync::Mutex::new(None),
        };
        // Recorded only for a database on disk: a `:memory:` one (tests) keeps no
        // sessions to list.
        let on_disk = repl
            .store
            .as_ref()
            .is_some_and(|store| store.path() != std::path::Path::new(":memory:"));
        if on_disk {
            repl.session_dirs = SessionDirs::for_user();
        }
        repl.state = match resumed {
            Some(state) => {
                repl.record_directory(&state, true);
                state
            }
            None => repl.new_session(),
        };
        // Marked before the startup notes are collected, so a note racing startup
        // can be shown twice but never lost.
        repl.mcp_cursor = repl
            .harness
            .mcp
            .as_ref()
            .map_or(0, |mcp| mcp.notes_since(u64::MAX).0);
        let mut notes = resume_notes;
        if let Some(note) = &assembly.memory_note {
            notes.push(format!("memory: {note}"));
        }
        if let Some(mcp) = &repl.harness.mcp {
            notes.extend(mcp.notes().iter().map(|note| format!("mcp: {note}")));
        }
        let collisions = repl.harness.registry.collisions();
        if !collisions.is_empty() {
            notes.push(format!(
                "tools: name collision, not callable: {}",
                collisions.join(", ")
            ));
        }
        if let Some(note) = &assembly.sandbox_note {
            notes.push(format!("sandbox: {note}"));
        }
        if !assembly.remembered_secrets.is_empty() {
            notes.push(format!(
                "secrets remembered for this project: {} · /secret forget NAME drops one",
                assembly.remembered_secrets.join(", ")
            ));
        }
        // Beyond Python: scheduled jobs not seen before, runs since the last
        // look, and runs waiting (docs/scheduling.md). Only for someone at a
        // terminal, since telling it marks it told.
        let at_terminal = {
            use std::io::IsTerminal as _;
            std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
        };
        if at_terminal && repl.config.schedule.enabled {
            if let Some(home) = crate::config::home_dir() {
                let runner = crate::schedule_run::Runner::with_config(&home, &repl.config);
                notes.extend(crate::schedule_note::startup_note(
                    &runner.store,
                    &crate::schedule_note::seen_file(&home),
                    jiff::Timestamp::now(),
                ));
            }
        }
        notes.push(format!("session {}", repl.state.session_id));
        repl.startup_notes = notes;
        repl
    }

    /// A fresh session, saved at once, as Python's `Harness.new_session`.
    fn new_session(&self) -> AgentState {
        let state = AgentState::new();
        self.persist(&state);
        state
    }

    /// Save the session; a failure is not fatal (the conversation goes on unsaved).
    /// Once the session has a title, its directory is recorded too.
    pub(crate) fn persist(&self, state: &AgentState) {
        if let Some(store) = &self.store {
            let _ = store.persist(state);
            self.record_directory(state, false);
        }
    }

    /// Record the directory `state`'s session works in (the workspace), once per
    /// session: on resume (`resumed`), or else once it has a title, which is when
    /// session lists start showing it.
    fn record_directory(&self, state: &AgentState, resumed: bool) {
        let (Some(dirs), Some(store)) = (&self.session_dirs, &self.store) else {
            return;
        };
        let mut recorded = self
            .dir_recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recorded.as_deref() == Some(state.session_id.as_str()) {
            return;
        }
        let workspace = crate::tools::plain_path(self.harness.context.policy.workspace());
        let done = if resumed {
            dirs.record(&state.session_id, &workspace);
            true
        } else {
            dirs.record_if_titled(store, &state.session_id, &workspace)
        };
        if done {
            *recorded = Some(state.session_id.clone());
        }
    }

    /// Whether the current model has a known price, so a dollar figure means something.
    pub(crate) fn priced(&self) -> bool {
        self.prices.is_priced(&self.model_ref())
    }

    /// The current model's `provider:model` ref: the one the last turn was routed
    /// to, else the session's.
    pub(crate) fn model_ref(&self) -> String {
        self.harness
            .routed_ref()
            .unwrap_or_else(|| self.model_ref.clone())
    }

    /// The prompt history both surfaces record into (`[ui] history_file`).
    pub fn history(&mut self) -> &mut PromptHistory {
        let ui = &self.config.ui;
        self.history
            .get_or_insert_with(|| PromptHistory::from_config(ui))
    }

    /// The live MCP manager, made (empty, and attached to the tool registry) when
    /// the session started without one, so the first server can be added mid-session
    /// (Python's `ensure_mcp`).
    pub fn ensure_mcp(&mut self) -> std::sync::Arc<crate::mcp::McpManager> {
        if let Some(mcp) = &self.harness.mcp {
            return std::sync::Arc::clone(mcp);
        }
        let mcp = std::sync::Arc::new(crate::mcp::McpManager::empty_with(
            &self.config,
            &self.harness.context.secrets,
        ));
        mcp.attach(&self.harness.registry);
        self.mcp_cursor = 0;
        self.harness.mcp = Some(std::sync::Arc::clone(&mcp));
        mcp
    }

    /// MCP notes recorded since the last call, `mcp: `-prefixed. A repeat outage is
    /// shown again: a second identical drop is real news, not noise.
    pub fn pending_mcp_notes(&mut self) -> Vec<String> {
        let Some(mcp) = &self.harness.mcp else {
            return Vec::new();
        };
        let (seq, fresh) = mcp.notes_since(self.mcp_cursor);
        self.mcp_cursor = seq;
        fresh
            .into_iter()
            .map(|note| format!("mcp: {note}"))
            .collect()
    }

    /// Dispatch one stripped input line, as Python's `handle_command`.
    pub fn handle_command(&mut self, line: &str) -> CommandResult {
        if line.is_empty() {
            return CommandResult::of(Action::Noop);
        }
        if line == "/exit" || line == "/quit" {
            return CommandResult::of(Action::Exit);
        }
        if !line.starts_with('/') {
            return CommandResult::of(Action::Turn);
        }
        match find_command_for_line(line) {
            Some((entry, arg)) => (entry.handler)(self, &arg),
            // Beyond Python: `/<name> [task]` runs a skill, when no built-in has
            // that name.
            None => match skill_invocation(&self.harness.context.skills, line) {
                Some((skill, task)) => CommandResult::directed(DirectedTurn::Skill {
                    name: skill.name.clone(),
                    task: task.to_owned(),
                }),
                None => CommandResult::message(format!("unknown command {line}")),
            },
        }
    }

    /// `/skill <name> [task]`: any discovered skill, including one whose `/<name>`
    /// a built-in takes. An unknown name is answered here, with no model call.
    fn skill_command(&self, arg: &str) -> CommandResult {
        let skills = &self.harness.context.skills;
        if let Some(refusal) = skill_refusal(skills, arg) {
            return CommandResult::message(refusal);
        }
        let (name, task) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
        CommandResult::directed(DirectedTurn::Skill {
            name: name.to_owned(),
            task: task.trim().to_owned(),
        })
    }

    /// `/continue`: the session's unfinished last turn goes on from its last step,
    /// as a turn (where turns run, so its approvals can be answered). Anything that
    /// cannot be continued is answered here, with no model call, and so is a turn
    /// whose steps fill the budget when no surface will offer to raise it.
    fn continue_command(&self, arg: &str) -> CommandResult {
        if !arg.is_empty() {
            return CommandResult::message(
                "/continue takes no message; send one on its own to start a new turn",
            );
        }
        let continuation = match self.harness.continuable(&self.state) {
            Ok(continuation) => continuation,
            Err(refusal) => return CommandResult::message(refusal.to_string()),
        };
        let budget = self.harness.max_steps();
        if continuation.steps() >= budget && self.harness.session_limits.prompt.is_none() {
            return CommandResult::message(format!(
                "the turn has already taken {} steps, its whole budget of {budget}; \
                 /limits steps <n> allows more",
                continuation.steps()
            ));
        }
        CommandResult::directed(DirectedTurn::Continue(Box::new(continuation)))
    }

    /// `/agent [--with-context] <name> <task>`: a known specialty runs as a turn
    /// (where turns run, so its approvals can be answered); anything else is
    /// answered here, with no model call.
    fn agent_command(&self, arg: &str) -> CommandResult {
        match parse_agent_command(&self.harness.context.specialties, arg) {
            Ok((name, task, with_context)) => CommandResult::directed(DirectedTurn::Agent {
                name,
                task,
                with_context,
            }),
            Err(message) => CommandResult::message(message),
        }
    }

    /// How to run a line that [`Repl::handle_command`] answered with `result`, and
    /// the text to expand for the model: a skill's or a specialty's task, or the line.
    pub fn turn_input<'a>(
        &self,
        result: &'a CommandResult,
        line: &'a str,
    ) -> (crate::specialty_turn::TurnKind, &'a str) {
        use crate::specialty_turn::TurnKind;
        match &result.directed {
            Some(DirectedTurn::Skill { name, task }) => (
                self.harness
                    .context
                    .skills
                    .get(name)
                    .cloned()
                    .map_or(TurnKind::Plain, TurnKind::Skill),
                task.as_str(),
            ),
            Some(DirectedTurn::Agent {
                name,
                task,
                with_context,
            }) => (
                TurnKind::Agent {
                    name: name.clone(),
                    with_context: *with_context,
                },
                task.as_str(),
            ),
            Some(DirectedTurn::Continue(continuation)) => {
                (TurnKind::Continue(continuation.clone()), "")
            }
            None => (TurnKind::Plain, line),
        }
    }

    /// The one-line summary of the turn that just finished.
    pub fn turn_summary_line(&self) -> Option<String> {
        self.state
            .last_turn
            .as_ref()
            .map(|turn| format_turn_summary(turn, self.priced()))
    }

    fn config_render(&self) -> String {
        config_json(&self.config)
    }

    fn set_model(&mut self, arg: &str) -> String {
        if arg.is_empty() {
            return format!(
                "current model: {}:{}\nusage: /model <provider:model>  \
                 e.g. /model openrouter:anthropic/claude-3.7-sonnet",
                self.harness.active_provider().name(),
                self.harness.active_provider().model()
            );
        }
        match build_provider(&self.config, arg) {
            // The current model is left unchanged.
            Err(message) => message,
            Ok((provider, reference)) => {
                self.harness
                    .configure_output(&self.config, &reference.provider);
                self.harness.context_window =
                    crate::setup::model_context_window(&self.config, &reference.to_string());
                self.harness.provider = provider.into();
                // A chosen model is pinned: triage routing stops, as Python's `set_forced`.
                self.harness.router.pin();
                self.model_ref = reference.to_string();
                self.model_switches += 1;
                format!(
                    "model: {}:{}",
                    self.harness.provider.name(),
                    self.harness.provider.model()
                )
            }
        }
    }

    /// The config section the active model was built from.
    pub(crate) fn provider_section(&self) -> String {
        let reference = self.model_ref();
        reference
            .split_once(':')
            .map_or(reference.as_str(), |(provider, _)| provider)
            .to_owned()
    }

    /// `/limits`: show the limits, or set, reset, or save the session's overrides.
    fn limits(&mut self, arg: &str) -> CommandResult {
        let words: Vec<&str> = arg.split_whitespace().collect();
        match words.as_slice() {
            [] => CommandResult::handled(self.limits_render()),
            ["reset"] => {
                self.harness.session_limits.clear();
                CommandResult::message("limits: back to the config")
            }
            // The interface saves through its diff panel before this runs.
            ["save"] => {
                let mut text = Text::plain("Saving limits is a TUI surface — run agent86 without ");
                text.push(Style::Cyan, "--plain");
                text.push(Style::Plain, " and use ");
                text.push(Style::Cyan, "/limits save");
                text.push(Style::Plain, ".");
                CommandResult::handled(text)
            }
            [name, value] => CommandResult::message(self.set_limit(name, value)),
            _ => CommandResult::message(LIMITS_USAGE),
        }
    }

    /// `/secret`: list the names held, enter one (hidden, at the terminal; the
    /// interface opens its panel before this runs), or forget one.
    fn secret(&mut self, arg: &str) -> CommandResult {
        let vault = &self.harness.context.secrets;
        let words: Vec<&str> = arg.split_whitespace().collect();
        let message = match words.as_slice() {
            [] if vault.is_empty() => {
                format!("no secrets this session · {SECRET_USAGE}")
            }
            [] => {
                let remembered = vault.remembered_names();
                let names: Vec<String> = vault
                    .names()
                    .into_iter()
                    .map(|name| match remembered.contains(&name) {
                        true => format!("{name} (remembered)"),
                        false => name,
                    })
                    .collect();
                format!("secrets (values hidden): {}", names.join(", "))
            }
            ["forget", name] => match vault.forget(name) {
                Ok(true) => format!("secret {name} forgotten"),
                Ok(false) => format!("no secret named {name}"),
                Err(error) => format!(
                    "secret {name} dropped from this session, but the keyring refused: {error}"
                ),
            },
            _ => match secret_to_enter(arg) {
                Some(name) if !vault.can_ask() => format!(
                    "secret {name} can only be entered at a terminal, where the input can be hidden"
                ),
                Some(name) => match vault.ask(name, "") {
                    Ok(stored) => stored.describe(name),
                    Err(not_set) => not_set.describe(name),
                },
                None if words.len() == 1 => format!(
                    "'{}' is not a valid name (letters, digits, and _, not starting with a digit)",
                    words[0]
                ),
                None => SECRET_USAGE.to_owned(),
            },
        };
        CommandResult::message(message)
    }

    fn set_limit(&mut self, name: &str, value: &str) -> String {
        let Some(kind) = LimitKind::parse(name) else {
            return format!("unknown limit '{name}' (steps|agent_steps|output)");
        };
        let value = match value.parse::<u32>() {
            Ok(value) if value > 0 => value,
            _ => return format!("'{value}' is not a positive whole number"),
        };
        let section = self.provider_section();
        // The configured value needs no override.
        let keep = (value != configured(kind, &self.config, &section)).then_some(value);
        self.harness.session_limits.set(kind, keep);
        let effective = self.harness.limit(kind);
        if effective < value {
            format!(
                "{}: {value} for this session, capped at steps ({effective})",
                kind.name()
            )
        } else if keep.is_none() {
            format!("{}: {value}, as configured", kind.name())
        } else {
            format!(
                "{}: {value} for this session (/limits save keeps it)",
                kind.name()
            )
        }
    }

    fn limits_render(&self) -> Text {
        let section = &self.provider_section();
        let mut text = Text::styled(Style::Bold, "limit        value  from");
        for kind in LimitKind::ALL {
            let label = setting(kind, &self.config, section).1;
            let configured = configured(kind, &self.config, section);
            let set = self.harness.session_limits.get(kind);
            let effective = self.harness.limit(kind);
            let mut from = match set {
                Some(_) => format!("session ({label} {configured})"),
                None => label,
            };
            if effective < set.unwrap_or(configured) {
                from.push_str(", capped at steps");
            }
            text.push(
                Style::Plain,
                format!("\n{:<11} {effective:>6}  ", kind.name()),
            );
            text.push(
                if set.is_some() {
                    Style::Cyan
                } else {
                    Style::Dim
                },
                from,
            );
        }
        text.push(Style::Dim, format!("\n{LIMITS_USAGE}"));
        text
    }

    fn set_mode(&mut self, arg: &str) -> String {
        let gate = &self.harness.gate;
        if arg.is_empty() {
            gate.set_mode(gate.mode().cycle());
        } else {
            match ApprovalMode::parse(arg) {
                Some(mode) => gate.set_mode(mode),
                None => return format!("unknown mode '{arg}' (ask|auto|deny)"),
            }
        }
        format!("approval mode: {}", gate.mode().as_str())
    }

    fn tools_render(&self) -> String {
        let mut lines = vec![format!(
            "tools: {}",
            self.harness.registry.names().join(", ")
        )];
        if let Some(mcp) = &self.harness.mcp {
            lines.extend(
                mcp.server_statuses()
                    .into_iter()
                    .map(|(name, status)| format!("mcp {name}: {status}")),
            );
        }
        lines.join("\n")
    }

    fn memory_render(&self) -> String {
        match self.store.as_ref().map(SessionStore::counts) {
            Some(Ok(counts)) => format!(
                "memory sessions {}  episodes {}  facts {}  session {}",
                counts.sessions, counts.episodes, counts.memories, self.state.session_id
            ),
            Some(Err(error)) => error.to_string(),
            None => "memory is disabled".into(),
        }
    }

    fn cost_render(&self) -> String {
        let usage = &self.state.usage;
        // On a model with no known rate, a running total of $0.0000 would read as
        // "free" when the truth is "unknown"; the label says so itself.
        let cost = format_cost(usage.cost_usd, self.priced());
        let cost_text = if cost == UNPRICED_LABEL {
            cost
        } else {
            format!("cost {cost}")
        };
        let mut line = format!(
            "steps {}  in {}  out {} tok  {cost_text}",
            self.state.step_count(),
            usage.input_tokens,
            usage.output_tokens
        );
        if usage.cache_read_tokens > 0 || usage.cache_creation_tokens > 0 {
            line.push_str(&format!(
                "\ncache read {}  written {} tok",
                usage.cache_read_tokens, usage.cache_creation_tokens
            ));
        }
        line
    }

    /// Recent sessions, or `None` when memory (and so the log) is off. A broken
    /// log must not take a command down, so a failure reads as no sessions.
    pub(crate) fn recent_sessions(&self, limit: usize) -> Option<Vec<SessionInfo>> {
        self.store
            .as_ref()
            .map(|store| store.recent_sessions(limit).unwrap_or_default())
    }

    fn sessions_render(&self, now: f64) -> Text {
        let Some(sessions) = self.recent_sessions(20) else {
            return Text::plain(NO_MEMORY_NOTE);
        };
        if sessions.is_empty() {
            return Text::plain("no saved sessions yet");
        }
        let rows: Vec<Vec<(Style, String)>> = sessions
            .iter()
            .map(|info| {
                let active = info.session_id == self.state.session_id;
                vec![
                    (
                        if active { Style::Green } else { Style::Plain },
                        short_id(&info.session_id).to_owned(),
                    ),
                    (Style::Plain, info.label().to_owned()),
                    (Style::Plain, relative_time(info.updated_at, now)),
                ]
            })
            .collect();
        table("Recent sessions", &["Session", "Title", "Updated"], &rows)
    }

    /// Turn what the user typed into a full session id: an exact id, or a prefix
    /// (the lists show eight characters) that matches exactly one session.
    fn resolve_session_id(&self, arg: &str) -> Option<String> {
        let ids: Vec<String> = self
            .recent_sessions(200)
            .unwrap_or_default()
            .into_iter()
            .map(|info| info.session_id)
            .collect();
        if ids.iter().any(|id| id == arg) {
            return Some(arg.to_owned());
        }
        let mut matches = ids.into_iter().filter(|id| id.starts_with(arg));
        match (matches.next(), matches.next()) {
            (Some(id), None) => Some(id),
            _ => None,
        }
    }

    fn resume(&mut self, arg: &str) -> CommandResult {
        let Some(store) = &self.store else {
            return CommandResult::message(NO_MEMORY_NOTE);
        };
        if arg.is_empty() {
            // The plain loop shows the list, so an id can be copied out of it.
            return CommandResult::handled(self.sessions_render(now()));
        }
        let loaded = self
            .resolve_session_id(arg)
            .and_then(|id| store.load(&id).ok().flatten());
        let Some(state) = loaded else {
            return CommandResult::message(format!("no session '{arg}' found"));
        };
        let message = self.resumed_note(&state);
        self.record_directory(&state, true);
        self.state = state;
        CommandResult::message(message)
    }

    /// Make the picked session the live one, as Python's `_on_session_picked`:
    /// the note a rebuilt transcript ends with, or why the session could not load.
    pub(crate) fn switch_session(&mut self, session_id: &str) -> Result<String, String> {
        let loaded = self
            .store
            .as_ref()
            .and_then(|store| store.load(session_id).ok().flatten());
        let Some(state) = loaded else {
            return Err(format!("no session '{session_id}' found"));
        };
        let note = self.resumed_note(&state);
        self.record_directory(&state, true);
        self.state = state;
        Ok(note)
    }

    /// `resumed session <id> (<n> messages) - <title>`: an id alone doesn't say
    /// which conversation this is, so the stored title comes along.
    fn resumed_note(&self, state: &AgentState) -> String {
        let title = self
            .store
            .as_ref()
            .and_then(|store| store.title(&state.session_id).ok().flatten());
        let note = format!(
            "resumed session {} ({} messages)",
            state.session_id,
            state.messages.len()
        );
        match title {
            Some(title) => format!("{note} - {title}"),
            None => note,
        }
    }
}

// --------------------------------------------------------------------------
// Terminal input
// --------------------------------------------------------------------------

/// One thing that happened at the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Input {
    Line(String),
    Eof,
    Interrupt,
}

/// Lines from stdin, read on demand by a helper thread, and Ctrl+C presses,
/// reported by a signal thread that also cancels the running turn.
///
/// Reading only on demand matters: during a turn no read is pending, so the
/// approval prompt can read stdin itself.
struct TerminalInput {
    events: mpsc::Receiver<Input>,
    requests: mpsc::Sender<()>,
    pending: bool,
    stashed: Option<Input>,
}

impl TerminalInput {
    fn start(harness: &Harness) -> Self {
        let (event_tx, events) = mpsc::channel();
        let (requests, request_rx) = mpsc::channel::<()>();
        let lines = event_tx.clone();
        std::thread::spawn(move || {
            for () in request_rx {
                let mut buffer = Vec::new();
                let event = match std::io::stdin().lock().read_until(b'\n', &mut buffer) {
                    Ok(0) | Err(_) => Input::Eof,
                    Ok(_) => {
                        if buffer.ends_with(b"\n") {
                            buffer.pop();
                            if buffer.ends_with(b"\r") {
                                buffer.pop();
                            }
                        }
                        Input::Line(String::from_utf8_lossy(&buffer).into_owned())
                    }
                };
                if lines.send(event).is_err() {
                    break;
                }
            }
        });
        let cancel = harness.cancel.clone();
        std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async {
                while tokio::signal::ctrl_c().await.is_ok() {
                    cancel.cancel();
                    if event_tx.send(Input::Interrupt).is_err() {
                        break;
                    }
                }
            });
        });
        Self {
            events,
            requests,
            pending: false,
            stashed: None,
        }
    }

    /// The next line, end of input, or a Ctrl+C. After a Ctrl+C the read stays
    /// pending, so the next call waits for the same line.
    fn next(&mut self) -> Input {
        if let Some(event) = self.stashed.take() {
            return event;
        }
        if !self.pending {
            if self.requests.send(()).is_err() {
                return Input::Eof;
            }
            self.pending = true;
        }
        let event = self.events.recv().unwrap_or(Input::Eof);
        if event != Input::Interrupt {
            self.pending = false;
        }
        event
    }

    /// Forget Ctrl+C presses that landed during a turn; they cancelled it already.
    fn drain_interrupts(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            if event != Input::Interrupt {
                self.pending = false;
                self.stashed = Some(event);
            }
        }
    }
}

// --------------------------------------------------------------------------
// The loop
// --------------------------------------------------------------------------

/// stdout, styled like Rich: colour only on a terminal, and never with `NO_COLOR`.
struct Console {
    color: bool,
}

impl Console {
    fn new() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        Self {
            color: std::io::stdout().is_terminal() && !no_color,
        }
    }

    fn write(&self, text: &Text) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(text.render(self.color).as_bytes());
        let _ = stdout.flush();
    }

    fn print(&self, text: &Text) {
        let mut line = text.clone();
        line.push(Style::Plain, "\n");
        self.write(&line);
    }

    fn line(&self, style: Style, text: &str) {
        self.print(&Text::styled(style, text));
    }
}

/// The plain loop's entry point: build the session, then run the loop on it.
pub fn run_repl(config: Config, resume: Option<&str>, secrets: Box<dyn SecretStore>) {
    if let Some(repl) = start_repl(config, resume, secrets) {
        plain_loop(repl);
    }
}

/// Build the session both surfaces run on, or say why it cannot start.
///
/// Approvals are asked at the terminal; piped input has nobody to ask, so `ask`
/// declines. The full-screen interface replaces the prompt with its own panel.
pub fn start_repl(
    config: Config,
    resume: Option<&str>,
    secrets: Box<dyn SecretStore>,
) -> Option<Repl> {
    let prompt = std::io::stdin()
        .is_terminal()
        .then(|| Box::new(stdout_prompt) as ApprovalPrompt);
    match Repl::new(config, resume, prompt, secrets) {
        Ok(repl) => Some(repl),
        Err(SetupError::Model(message) | SetupError::Workspace(message)) => {
            let console = Console::new();
            let mut text = Text::styled(Style::Red, "Cannot start:");
            text.push(Style::Plain, format!(" {message}"));
            console.print(&text);
            console.line(Style::Dim, REPL_MODEL_HELP);
            None
        }
    }
}

/// Python's plain `input()` loop over an already-built session.
pub fn plain_loop(mut repl: Repl) {
    let console = Console::new();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            console.line(
                Style::Red,
                &format!("could not start the async runtime: {error}"),
            );
            return;
        }
    };

    // A non-terminal stdout means output is piped or redirected: no decorative
    // panel, and no new-version notice in the output either.
    let (notices, notice) = std::sync::mpsc::channel();
    if std::io::stdout().is_terminal() {
        console.print(&banner(&repl.config, env!("CARGO_PKG_VERSION")));
        crate::update::start(repl.config.ui.update_check, move |text| {
            let _ = notices.send(text);
        });
    }
    for note in &repl.startup_notes {
        let style = if note.starts_with("sandbox:") {
            Style::Yellow
        } else {
            Style::Dim
        };
        console.line(style, note);
    }

    // Beyond Python (ADR 0006): at a terminal the agent asks its questions here,
    // as text, one at a time; piped input has nobody to answer, so the tool is
    // not offered. The interface installs its own form instead.
    if std::io::stdin().is_terminal() && repl.config.ui.ask_user == crate::config::AskUserMode::Auto
    {
        let cancel = repl.harness.cancel.clone();
        let color = console.color;
        let _ = repl.harness.attach_questions(Box::new(move |form| {
            let stdin = std::io::stdin();
            let mut input = stdin.lock();
            crate::ask_text::ask_in_text(form, &mut input, &mut std::io::stdout(), color, &|| {
                cancel.is_cancelled()
            })
        }));
    }
    let mut input = TerminalInput::start(&repl.harness);
    loop {
        for note in repl.pending_mcp_notes() {
            console.line(Style::Yellow, &note);
        }
        if let Ok(text) = notice.try_recv() {
            console.line(Style::Dim, &text);
        }
        console.write(&Text::plain("agent86> "));
        let raw = match input.next() {
            Input::Line(raw) => raw,
            Input::Eof => {
                console.write(&Text::plain("\n"));
                console.line(Style::Dim, "bye");
                return;
            }
            Input::Interrupt => {
                console.write(&Text::plain("\n"));
                continue;
            }
        };

        let line = raw.trim();
        // The unstripped line, so a prompt typed with a leading space stays out of the
        // file; a secret the user entered is kept out of it too.
        let kept = repl.harness.context.secrets.redact(raw.trim_end());
        repl.history().append(&kept);
        let result = repl.handle_command(line);
        match result.action {
            Action::Exit => {
                console.line(Style::Dim, "bye");
                return;
            }
            Action::Noop => continue,
            Action::Handled => {
                if let Some(render) = &result.render {
                    console.print(render);
                }
                continue;
            }
            Action::Turn | Action::Directed => {}
        }
        // A skill or a specialty run as a command: its task is what is expanded.
        let (kind, typed) = repl.turn_input(&result, line);
        // Beyond Python: `#name` names a specialty to delegate to, as a hint.
        let typed = &crate::mentions::with_agent_hints(&repl.harness.context.specialties, typed);

        // `@path` mentions become inline file blocks before the model sees the line.
        // Refusals are shown here and carried in the prompt, so neither side assumes
        // a file arrived when it didn't.
        let mentions = expand_mentions(
            typed,
            &repl.harness.context.policy,
            repl.config.tools.mention_max_bytes,
        );
        for problem in &mentions.errors {
            console.line(Style::Yellow, problem);
        }

        if let crate::specialty_turn::TurnKind::Skill(skill) = &kind {
            console.line(Style::Dim, &format!("using skill {}", skill.name));
        }
        console.write(&Text::plain("\n"));
        let mut label = Text::styled(Style::BoldCyan, "agent86");
        label.push(Style::Plain, " ");
        console.write(&label);
        let mut printed = false;
        // The label was printed without a newline: the cursor is mid-line.
        let mut at_line_start = false;
        let result = {
            let Repl { harness, state, .. } = &mut repl;
            let mut on_text = |text: &str| {
                if text.is_empty() {
                    return;
                }
                if let Some(notice) = notice_text(text) {
                    // Harness chatter, not the answer: break the current line first.
                    if !at_line_start {
                        console.write(&Text::plain("\n"));
                        at_line_start = true;
                    }
                    console.line(Style::Dim, notice);
                    return;
                }
                console.write(&Text::plain(text));
                at_line_start = text.ends_with('\n');
                printed = true;
            };
            runtime.block_on(
                harness.run_kind(state, &kind, &mentions.prompt, line, |event| {
                    on_text(event.text())
                }),
            )
        };
        input.drain_interrupts();
        match result {
            Ok(_) => {
                if !printed {
                    console.write(&Text::styled(Style::Dim, "(no response)"));
                }
                console.write(&Text::plain("\n"));
            }
            Err(error) => {
                let mut text = Text::plain("\n");
                text.push(Style::Red, "error:");
                text.push(Style::Plain, format!(" {error}"));
                console.print(&text);
            }
        }
        // Saved whether the turn finished, failed, or was cancelled.
        repl.persist(&repl.state);
        // Printed on the error and cancel paths too: a turn that failed halfway still spent tokens.
        if let Some(summary) = repl.turn_summary_line() {
            console.line(Style::Dim, &summary);
        }
        console.write(&Text::plain("\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_match_longest_name_first() {
        let name = |line: &str| find_command_for_line(line).map(|(entry, arg)| (entry.name, arg));
        assert_eq!(
            name("/config model"),
            Some(("/config model", String::new()))
        );
        assert_eq!(name("/config"), Some(("/config", String::new())));
        assert_eq!(name("/models"), Some(("/models", String::new())));
        assert_eq!(name("/model  a:b "), Some(("/model", "a:b".to_owned())));
        assert_eq!(name("/modelx"), None);
        assert_eq!(name("/mode auto"), Some(("/mode", "auto".to_owned())));
    }

    #[test]
    fn notices_are_recognised_by_prefix() {
        assert_eq!(
            notice_text("\n[continuation 1/3]\n"),
            Some("[continuation 1/3]")
        );
        assert_eq!(notice_text("[tool] x -> ok"), None);
        assert_eq!(notice_text("\n[cancelled]\n"), None);
    }

    #[test]
    fn relative_times_are_coarse() {
        let now = 1_000_000_000.0;
        assert_eq!(relative_time(0.0, now), "unknown");
        assert_eq!(relative_time(now + 5.0, now), "just now");
        assert_eq!(relative_time(now - 59.0, now), "just now");
        assert_eq!(relative_time(now - 125.0, now), "2m ago");
        assert_eq!(relative_time(now - 7200.0, now), "2h ago");
        assert_eq!(relative_time(now - 86400.0 * 3.0, now), "3d ago");
        assert_eq!(relative_time(now - 86400.0 * 65.0, now), "2mo ago");
    }

    #[test]
    fn bare_commands_that_need_a_choice_are_python_s() {
        let choices: Vec<(&str, Choice)> = COMMANDS
            .iter()
            .filter_map(|entry| entry.needs_choice.map(|choice| (entry.name, choice)))
            .collect();
        assert_eq!(
            choices,
            [
                ("/config model", Choice::ConfigModel),
                ("/config mcp", Choice::ConfigMcp),
                ("/model", Choice::Model),
                ("/mode", Choice::Mode),
                ("/resume", Choice::Resume),
            ]
        );
    }

    #[test]
    fn model_choices_merge_roles_that_share_a_ref() {
        let mut config = crate::config::load_config(
            &crate::config::ConfigPaths {
                user: None,
                project: std::path::PathBuf::from("does-not-exist.toml"),
                project_trust: crate::config::ProjectTrust::Trusted,
            },
            &crate::config::Overrides::default(),
        )
        .unwrap();
        config.model.default = "openai:gpt-4o".into();
        config.model.route.cheap = "ollama:llama3.1".into();
        config.model.route.frontier = "openai:gpt-4o".into();
        assert_eq!(
            model_choices(&config, &[]),
            [
                (
                    "default, route.frontier — openai:gpt-4o".to_owned(),
                    "openai:gpt-4o".to_owned()
                ),
                (
                    "route.cheap — ollama:llama3.1".to_owned(),
                    "ollama:llama3.1".to_owned()
                ),
            ]
        );
        // Catalog entries follow, without repeating a role slot's ref.
        let catalog = [
            ("openai:gpt-4o".to_owned(), "openai:gpt-4o".to_owned()),
            ("openai:o3".to_owned(), "o3 (reasoning)".to_owned()),
        ];
        let choices = model_choices(&config, &catalog);
        assert_eq!(choices.len(), 3);
        assert_eq!(
            choices[2],
            ("o3 (reasoning)".to_owned(), "openai:o3".to_owned())
        );
        config.model.default.clear();
        config.model.route.cheap.clear();
        config.model.route.frontier.clear();
        assert!(model_choices(&config, &[]).is_empty());
    }

    #[test]
    fn a_session_label_is_title_id_and_age() {
        let info = SessionInfo {
            session_id: "0123456789abcdef".into(),
            title: Some("fix the parser".into()),
            updated_at: 1_000.0,
        };
        assert_eq!(
            session_label(&info, 1_000.0 + 7_200.0),
            "fix the parser · 01234567 · 2h ago"
        );
    }

    #[test]
    fn the_help_table_lists_every_command_aligned() {
        let help = help_table(&crate::skills::Skills::new()).plain_text();
        let lines: Vec<&str> = help.lines().collect();
        assert_eq!(lines.len(), COMMANDS.len());
        // Rendered by Rich from Python's `_help_table` (trailing padding trimmed).
        assert_eq!(lines[0], "/help                    Show this help");
        assert_eq!(
            lines[12],
            "/mode [ask|auto|deny]    Show/set approval mode (Shift+Tab cycles)"
        );
    }

    #[test]
    fn styling_is_only_added_with_color() {
        let mut text = Text::styled(Style::Red, "error:");
        text.push(Style::Plain, " boom");
        assert_eq!(text.render(false), "error: boom");
        assert_eq!(text.render(true), "\x1b[31merror:\x1b[0m boom");
    }

    /// A keyring in memory that outlives one `Repl`, as the real one does.
    #[derive(Default)]
    struct SharedKeyring {
        entries: std::sync::Mutex<Vec<((String, String), String)>>,
    }

    impl SecretStore for SharedKeyring {
        fn get_password(&self, service: &str, account: &str) -> Option<String> {
            let entries = self.entries.lock().unwrap();
            entries
                .iter()
                .find(|(key, _)| key.0 == service && key.1 == account)
                .map(|(_, value)| value.clone())
        }

        fn set_password(
            &self,
            service: &str,
            account: &str,
            secret: &str,
        ) -> Result<(), crate::secrets::SecretStoreError> {
            let mut entries = self.entries.lock().unwrap();
            entries.retain(|(key, _)| !(key.0 == service && key.1 == account));
            entries.push(((service.to_owned(), account.to_owned()), secret.to_owned()));
            Ok(())
        }

        fn delete_password(
            &self,
            service: &str,
            account: &str,
        ) -> Result<bool, crate::secrets::SecretStoreError> {
            let mut entries = self.entries.lock().unwrap();
            let before = entries.len();
            entries.retain(|(key, _)| !(key.0 == service && key.1 == account));
            Ok(entries.len() != before)
        }
    }

    #[test]
    fn remembered_secrets_load_at_startup_list_and_forget() {
        use crate::vault::SecretAnswer;
        let root = std::env::temp_dir().join(format!("agent86-repl-secret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = crate::config::ConfigPaths {
            user: Some(root.join("user.toml")),
            project: root.join("project.toml"),
            project_trust: crate::config::ProjectTrust::Trusted,
        };
        let mut config =
            crate::config::load_config(&paths, &crate::config::Overrides::default()).unwrap();
        config.memory.enabled = false;
        config.providers.insert(
            "local".into(),
            crate::config::ProviderConfig {
                base_url: Some("http://127.0.0.1:9/v1".into()),
                ..Default::default()
            },
        );
        config.model.default = "local:m".into();
        let keyring = std::sync::Arc::new(SharedKeyring::default());
        let start = || {
            Repl::with_secret_store(
                config.clone(),
                None,
                None,
                Box::new(crate::secrets::NoSecretStore),
                Some(keyring.clone()),
            )
            .unwrap()
        };

        // One session remembers a secret and holds another for itself only.
        let mut first = start();
        assert!(!first
            .startup_notes
            .iter()
            .any(|note| note.contains("remembered")));
        let vault = first.harness.context.secrets.clone();
        let answer = |remember| {
            Some(SecretAnswer {
                value: "v4lue-1".to_owned(),
                remember,
            })
        };
        vault.set_prompt(Some(Box::new(move |request| {
            answer(request.name == "KEPT")
        })));
        assert!(vault.ask("KEPT", "").unwrap().remembered);
        assert!(!vault.ask("ONCE", "").unwrap().remembered);
        let said = |repl: &mut Repl, line: &str| {
            repl.handle_command(line)
                .render
                .map(|text| text.plain_text())
                .unwrap_or_default()
        };
        assert_eq!(
            said(&mut first, "/secret"),
            "secrets (values hidden): KEPT (remembered), ONCE"
        );

        // The next session loads it, says so, and lists it; the other one is gone.
        let mut second = start();
        assert!(
            second.startup_notes.iter().any(|note| note
                == "secrets remembered for this project: KEPT · /secret forget NAME drops one"),
            "{:?}",
            second.startup_notes
        );
        assert_eq!(
            said(&mut second, "/secret"),
            "secrets (values hidden): KEPT (remembered)"
        );
        // Forgetting reaches the keyring, so a third session starts empty.
        assert_eq!(
            said(&mut second, "/secret forget KEPT"),
            "secret KEPT forgotten"
        );
        assert_eq!(
            said(&mut second, "/secret forget KEPT"),
            "no secret named KEPT"
        );
        let third = start();
        assert!(third.harness.context.secrets.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    struct FakeKeyring;

    impl SecretStore for FakeKeyring {
        fn get_password(&self, _service: &str, account: &str) -> Option<String> {
            (account == "groq").then(|| "stored".to_owned())
        }
    }

    #[test]
    fn models_report_where_each_key_comes_from_without_the_key() {
        let config = crate::config::load_config(
            &crate::config::ConfigPaths {
                user: None,
                project: std::path::PathBuf::from("does-not-exist.toml"),
                project_trust: crate::config::ProjectTrust::Trusted,
            },
            &crate::config::Overrides::default(),
        )
        .unwrap();
        let text = models_tables(&config, &FakeKeyring).plain_text();
        let row = |name: &str| -> Vec<String> {
            text.lines()
                .find(|line| line.starts_with(name))
                .unwrap()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(
            row("groq"),
            [
                "groq",
                "https://api.groq.com/openai/v1",
                "GROQ_API_KEY",
                "keyring"
            ]
        );
        assert_eq!(
            row("ollama"),
            ["ollama", "http://localhost:11434", "-", "n/a"]
        );
        assert_eq!(row("route.cheap"), ["route.cheap", "ollama:llama3.1", "ok"]);
        if std::env::var_os("VLLM_API_KEY").is_none() {
            assert_eq!(
                row("vllm"),
                [
                    "vllm",
                    "http://localhost:8000/v1",
                    "VLLM_API_KEY",
                    "optional"
                ]
            );
        }
        if std::env::var_os("LM_API_TOKEN").is_none() {
            assert_eq!(
                row("lmstudio"),
                [
                    "lmstudio",
                    "http://localhost:1234/v1",
                    "LM_API_TOKEN",
                    "optional"
                ]
            );
        }
        assert!(!text.contains("stored"));
    }

    #[test]
    fn the_banner_is_a_rounded_panel() {
        // Rendered by Rich from Python's `banner(cfg, compact=False)`.
        let config = crate::config::load_config(
            &crate::config::ConfigPaths {
                user: None,
                project: std::path::PathBuf::from("does-not-exist.toml"),
                project_trust: crate::config::ProjectTrust::Trusted,
            },
            &crate::config::Overrides::default(),
        )
        .unwrap();
        let text = banner(&config, "1.0.0").plain_text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "╭──────────────────── agent86 ────────────────────╮"
        );
        assert_eq!(
            lines[1],
            "│ version  1.0.0                                  │"
        );
        assert_eq!(
            lines[2],
            "│ model    anthropic:claude-opus-4-8   router off │"
        );
        assert_eq!(
            lines[3],
            "│ sandbox  subprocess   approval ask              │"
        );
        assert_eq!(
            lines[4],
            "│ Type /help for commands, /exit to quit.         │"
        );
        assert_eq!(
            lines[5],
            "╰─────────────────────────────────────────────────╯"
        );
    }

    fn skill_set(names: &[&str]) -> crate::skills::Skills {
        names
            .iter()
            .map(|name| {
                (
                    (*name).to_owned(),
                    std::sync::Arc::new(crate::skills::Skill::new(
                        name,
                        "",
                        std::path::PathBuf::from("SKILL.md"),
                        Vec::new(),
                    )),
                )
            })
            .collect()
    }

    #[test]
    fn skill_lines_name_a_skill_and_built_ins_win() {
        let skills = skill_set(&["pdf", "cost", "exit", "a b"]);
        let run = |line: &str| {
            skill_invocation(&skills, line)
                .map(|(skill, task)| (skill.name.clone(), task.to_owned()))
        };
        assert_eq!(run("/pdf"), Some(("pdf".into(), String::new())));
        assert_eq!(
            run("/pdf  summarize it "),
            Some(("pdf".into(), "summarize it".into()))
        );
        assert_eq!(run("/skill pdf go"), Some(("pdf".into(), "go".into())));
        // A built-in's name is no shortcut, but `/skill` still reaches the skill.
        assert_eq!(run("/cost"), None);
        assert_eq!(run("/exit"), None);
        assert_eq!(run("/skill cost now"), Some(("cost".into(), "now".into())));
        assert_eq!(run("/nope"), None);
        assert_eq!(run("/skill nope"), None);
        assert_eq!(run("pdf"), None);
        assert_eq!(run("/a b"), None);

        assert!(is_builtin_command("cost") && is_builtin_command("quit"));
        assert!(!is_builtin_command("pdf"));
        let shortcuts: Vec<&str> = skill_shortcuts(&skills)
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(shortcuts, ["pdf"]);

        assert_eq!(
            skill_refusal(&skills, "").as_deref(),
            Some("usage: /skill <name> [task] · /skills lists them")
        );
        assert_eq!(
            skill_refusal(&skills, "nope go").as_deref(),
            Some("no skill named 'nope' · /skills lists them")
        );
        assert_eq!(skill_refusal(&skills, "pdf go"), None);
    }

    #[test]
    fn help_and_the_skill_list_say_how_to_run_each_skill() {
        let skills = skill_set(&["pdf", "cost", "a b", "a/b"]);
        let help = help_table(&skills).plain_text();
        assert!(
            help.ends_with("\n/exit                    Quit\n\nSkills\n/pdf [task]"),
            "{help:?}"
        );
        let list = skills_list(&skills).plain_text();
        assert_eq!(
            list,
            "pdf\ncost\n  run with /skill cost (/cost is a built-in command)\n\
             a b\n  only the model can choose this one: its name is not a command\n\
             a/b\n  run with /skill a/b\n\n\
             run one with /<name> [task] or /skill <name> [task]"
        );
    }
}
