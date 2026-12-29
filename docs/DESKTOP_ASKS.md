# Desktop asks: the pieces agent86-desktop needs from agent86

**Status:** proposed 2026-12-19 from agent86-desktop's planning; planned for 1.6.0 (decided
2026-12-29), with the feature backlog. Nothing here is built, and the designs are still to settle. Each item says what the desktop needs, why it belongs in agent86 rather than in the app,
and where it connects to this repository's existing designs.
**Source:** agent86-desktop's `docs/CODING_AGENT_GAPS.md` and `docs/PROJECT_PLAN.md` §7b (its
build assignments), written against agent86-core 1.5.0.

agent86-desktop embeds agent86 through `agent86_core::sdk` and keeps its safety model by building
on it. Its rule for what lands here: **anything that changes what the agent does or knows, or
touches the shared session, jail, or safety model, belongs in agent86; anything that changes what
the user sees or clicks belongs in the desktop app.** The items below are the first group. The
desktop's own half (the review view, the problems panel, the per-phase model switch, all the UI)
is tracked in its own plan and needs nothing from here.

Most of these connect to designs this repository already has. Where an item below says "item N",
it means the feature backlog in `PROJECT_PLAN.md` §9 ("Proposed (2026-12-04): the feature
backlog"), and "tier N" means `docs/checkpointing.md`.

---

## 1. Workspace snapshots and rewind (checkpointing tier 3)

**What the desktop needs.** A "revert this turn" on a tool card: snapshot the files a turn
touched, restore them behind the approval gate, and rewind the conversation to a chosen point.
This is the desktop's second-ranked build (its 1.8.0) and the safety net that makes its other
coding features bolder to try.

**Why it belongs here.** Core owns the file tools, the jail, and the approval gate; a
jail-aware restore can only be enforced there. If snapshots lived in the desktop, the CLI would
have no undo, and every embedder would reimplement the jail rules.

**Where it connects.** This is tier 3 of `docs/checkpointing.md`, and backlog item 4 ("Rewind
and file checkpoints") is its full design: content-addressed blobs under
`~/.agent86/file-history/`, an `agent86_file_history` table, the secret rule (no after-blob for
a write whose arguments expanded a vault secret), the conflict check against files changed
since, and the side-effect list a rollback cannot undo. The desktop needs two `sdk` surfaces
from it:

- `Agent::rewind(turn, scope)` — already proposed in item 4's "Elsewhere" line
- a way for an embedder to know which files a turn touched, so the desktop can offer "revert
  this turn" per turn rather than per session (item 4's picker is session-wide; the desktop's
  is per tool card)

**Ask:** accept item 4 as designed (it answers the tier 3 open question — "the files agent86's
file tools wrote" — already), and add the per-turn file list to its `sdk` surface.

## 2. Post-turn checks as a first-class config

**What the desktop needs.** The edit-fix-verify loop to close without the user prompting "now
run the tests": a configured command runs after a turn that changed the workspace, and a failure
goes back to the model automatically. The desktop's problems panel (its 1.8.1) is the visible
half; this is the engine.

**Why it belongs here.** It is agent-loop behavior, like `stall_nudge` and `context_sizing`
(1.2.3/1.4.1), and a `[checks]`-style config should reach the CLI too.

**Where it connects.** Most of this already exists, and for a single command the desktop can use
`AgentBuilder::verify` today (it does not set it yet): the verification gate (`[verify] command`,
built 2026-11-25, `crates/agent86-core/src/verify.rs`) runs a command after a workspace-changing
turn, feeds a failure back through the observation guardrail, and retries up to `max_attempts`.
What the desktop asks for is the gap between `[verify]` and what it wants:

- **Multiple checks, not one.** `[verify]` takes a single command; a coding project wants
  `lint`, `typecheck`, and `test` as separate entries, each with its own feedback text.
- **An embedder switch.** `sdk` has `AgentBuilder::verify`; the desktop needs the same builder
  method to accept the multi-check form (or a second method), since the desktop's settings, not
  a config file, are where its users will set these.
- **A notice the surfaces can show.** The gate's `[verify] ...` notices exist; the desktop wants
  the outcome structured enough (command, exit code, which check) to render as a list rather
  than parsed text. `RunResult::verification` already carries one check's result; the ask is
  the same shape per check.

**Ask:** extend `[verify]` (or add `[checks]`) to a list of named commands with per-check
feedback, mirror it in `AgentBuilder`, and give `RunResult` a per-check result list. Backlog
item 2 (hooks) subsumes this once its `stop` event lands — if hooks are accepted first, this
item can wait for them and the desktop builds on `AgentBuilder::hook` instead.

## 3. Git context in the system prompt

**What the desktop needs.** The agent to know the workspace's repository: branch, whether the
tree is dirty, and the repository root. The desktop shows this in its thread header (its 1.7.0)
and the model benefits from knowing it too — a coding agent that does not know it is on a
feature branch with uncommitted changes behaves differently from one that does.

**Why it belongs here.** The platform line is already in the environment line of the system
prompt ("Environment: agent86 v<version>. Default model: ..."). Git context is the same kind of
fact and helps every embedder and the CLI.

**Where it connects.** The pieces exist but are not assembled: `worktree.rs` already runs
hardened `git` (empty hooks path, no fsmonitor, explicit git dir), and backlog item 16's scripted
status line (proposed, not built) would need the same "git branch and whether dirty". The ask is small:

- a `git_context` helper (branch, dirty, repository root) reusing the hardened invocation,
  computed once per turn
- one line in the environment section or the turn note — **at the end of the request**, per
  1.4.0's stable-prefix rule, so the prompt cache holds
- outside a repository, the line is absent, never an error

**Ask:** the helper and the prompt line, now backlog item 24. Open question for the maintainer: system message or
turn note (the turn note is the cache-safe choice, and backlog item 1 proposes it for files loaded mid-turn).

## 4. A first-class commit tool (optional, deferrable)

**What the desktop needs.** A structured "commit these files with this message" action, so the
desktop's commit button (its 1.7.x) goes through a tool with a proper approval preview rather
than a `run_command(git commit ...)` string the user must parse.

**Why it belongs here.** A tool is core material: its schema, its approval preview, its jail
rules. But the shell tool covers `git commit` today, so this is deferrable and ranked below
items 1 to 3.

**Where it connects.** It would follow the write tools' pattern: jailed paths, a diff-shaped
approval preview (the staged diff), and the hardened `git` invocation from `worktree.rs`. It
must respect the guarded-target rules (`.git/hooks`, `.git/config` stay guarded) and never push
without an explicit ask.

**Ask:** none yet — recorded so the desktop's commit-button design does not assume a shape
agent86 has not agreed to.

## 5. Symbol navigation as an agent tool (optional, deferrable)

**What the desktop needs.** The agent to navigate code by symbol, not just by text search:
definition, references, document symbols. The desktop's user-facing navigation (file tree,
symbol peek) is its own work (its 1.9.0); this is the agent-side tool.

**Why it belongs here.** A tool is core material, next to the search builtins.

**Where it connects.** Backlog item 11 ("Language-server code intelligence") already designs
exactly this: the `code_nav` tool with `definition`, `references`, `document_symbols`, and
friends, over LSP servers, with diagnostics after edits. The desktop's ask is not a new design
but a priority note: **item 11's diagnostics-after-edits half is the piece the desktop's test
loop wants most** (a compile error surfaced after `edit_file` without the user running a build),
more than the navigation half. If item 11 is accepted, the desktop would build its problems
panel on `code_nav`'s diagnostics operation rather than parsing compiler output itself.

**Ask:** none yet — a priority note on item 11's slices, should it be accepted.

---

## What the desktop is NOT asking for

Recorded so the split stays clear:

- **The review view, problems panel, task buttons, per-phase model switch, diff improvements,
  plan-mode checklist** — all desktop UI over data agent86 already emits (`ApprovalPreview.change`,
  tool results, `TurnEvent`s).
- **Turn continuation** — `Agent::continue_turn` has been in `sdk` since 1.3.0; the desktop just
  has not wired it up. No ask.
- **Applying a kept worktree** — the desktop can do it with `run_command` through the existing
  approval gate; no new API needed unless the maintainer prefers a first-class one.
- **File editing in the app** — the desktop's own decision; it reopens their "not an IDE"
  non-goal and is not scheduled.

## Suggested order

1. **Item 3 (git context)** — smallest and self-contained. The desktop's 1.7.0 header does not
   wait for it (it can run `git` itself).
2. **Item 1 (tier 3 / item 4)** — the largest ask and the desktop's second build; its design
   already exists, so this is mostly an acceptance decision.
3. **Item 2 (post-turn checks)** — either the `[verify]` extension or, if hooks land first,
   nothing new.
4. **Items 4 and 5** — optional, and last in 1.6.0; both are covered by existing tools today.

All of them are planned for 1.6.0 in this repository's roadmap (`PROJECT_PLAN.md` §9). Each gets
its own decision date when its design is settled, as the backlog's rules say, and the desktop's
§7b build assignments reference the release that carries it.
