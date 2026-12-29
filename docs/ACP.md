# Using agent86 from an editor (ACP)

`agent86 acp` lets an editor drive agent86 over the [Agent Client Protocol](https://agentclientprotocol.com) (ACP). The editor starts agent86 as a subprocess and talks to it on its standard input and output; agent86 does the work in your project and reports back into the editor's own agent panel.

This is beyond the Python version, which has no ACP support. The design and its reasons are in [ADR 0002](adr/0002-acp-server.md), and the build history is in [the project plan](PROJECT_PLAN.md).

## Status

Every message exchanged in agent86's ACP tests was checked against the protocol's v1 JSON schema (285 messages on 2026-11-05, none invalid; again for 1.2.3, on 2026-11-26: 1,103 messages the schema covers, none invalid, and 65 of agent86's own extensions, which it does not). It has been used by hand in Zed and in Microsoft's Intelligent Terminal on Windows. It has **not** yet been tried in the other editors, so their settings are written from the editors' documentation, not from a session that worked. If one does not match your editor's current settings, the editor's own documentation wins; and please report what you find.

## Setting it up

You need agent86 on your `PATH` (see [Install](../README.md#install)) and a model it can reach, exactly as for `run`: a `[model] default` in your config or `--model`, and its key in the environment or the OS keyring (`agent86 keys set <provider>`). An editor started from a launcher may not see your shell's environment, so the keyring is the dependable place for a key.

If a client offers the **Set up a provider and API key** sign-in (the ACP registry requires an authentication method), it runs `agent86 auth` in a terminal: pick a provider, paste its key (hidden), and it is stored in the OS keyring, the same place as `agent86 keys set`. A key in the environment works just as well, so no session is refused for lack of this step.

Test it by hand first. This should print one line of JSON, the handshake answer, and exit:

```bash
echo '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}' | agent86 acp
```

### Zed

Add agent86 as a custom external agent in Zed's `settings.json`:

```json
{
  "agent_servers": {
    "agent86": {
      "command": "agent86",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

Then pick it from the agent panel's new-thread menu. agent86 has been used in Zed by hand (2026-11-05) and works. Zed has changed this setting's shape between versions (newer ones also want `"type": "custom"`), so check [Zed's external agents page](https://zed.dev/docs/ai/external-agents) for the current form. To choose the model for editor sessions, put it before the subcommand:

```json
"args": ["--model", "<provider>:<model>", "acp"]
```

### Other editors

Any ACP client works the same way: run `agent86` with the argument `acp`, in the project folder, and speak ACP on its stdin and stdout. The [client list](https://agentclientprotocol.com/get-started/clients) names the editors, plugins, and terminals that do (JetBrains IDEs, Neovim plugins, Emacs, VS Code extensions, and others). Their settings differ; the command and argument do not.

## What you get

- **A conversation per thread.** Each thread in the editor is an agent86 session, saved in the same database as every other agent86 session. The editor's session list shows them (`session/list`, newest first, only sessions that have a first message, with terminal sessions from the same folder; see *Session list and working directories*), and a saved thread can be reopened (`session/load` replays it; since 1.0.21, `session/resume`, advertised as `sessionCapabilities.resume`, reopens it without replaying anything, for a client that still shows the conversation, such as one reconnecting; the model sees the whole history either way), and `agent86 run --session <id>` or `agent86 --resume <id>` continue an editor session at a terminal.
- **Streaming.** The reply, and a thinking model's reasoning, stream into the thread as they are written.
- **Tool calls.** Each call shows in the thread when the model asks for it, with its arguments and what came back. Since 1.0.19, `write_file` and `edit_file` send the change as ACP `diff` content (the absolute path, the whole file's text before, or none for a new file, and after), which an editor can show as a reviewable diff, ahead of the same text as before, for an editor that does not show diffs. Files over 256 KiB on either side are sent as the text only. The file tools also carry `locations` (the absolute path, and for a write the first changed line), so an editor can follow along, and `search_files` and `find_files` report the `search` kind. A secret written with `${secret:NAME}` appears in every diff as its placeholder, never its value. A reopened thread (`session/load`) replays calls as text, without diffs.
- **Permission requests.** The editor asks you before anything that changes something, with the change in front of you: the diff of a file edit (as `diff` content, and as text), the command to be run, the arguments of anything else. Choose *Allow once* to let it run; anything else (reject, cancelling, closing the dialog) declines, and the model is told it was declined. A call that only reads is not asked about. There is no "always allow" for tool calls. The one exception is a project's own specialist sub-agent (`.agent86/agents/`): before it first runs you are shown its whole file with one allowing option, *Allow this version of <name>*, and agent86 remembers that answer until the file changes. An editor set to approve automatically answers that too.
- **Sub-agents.** A delegation is one tool call card, named for the specialist and its task (`reviewer: check the auth changes`). While it runs the card is marked in progress and lists the sub-agent's calls (the last 20 lines; a count at `/toolview summary`; only failures at `hidden`), and its result replaces the list when it ends. `/agent` gets a card of its own. A sub-agent's call that needs your approval appears as its own card first, and the request says which specialist is asking (`[reviewer] run_command(...)`). Tool call ids are unique within a session, even when the model's own ids repeat.
- **Context and cost.** Since 1.0.20, after each model call agent86 sends ACP's `usage_update`: how many tokens of the model's context window the last request used, the window's size, and what the session has cost so far in US dollars. The cost is left out for a model agent86 has no price for (it is unknown, not zero, as the terminal's `cost n/a`). An editor that shows a context meter or a cost needs nothing else.
- **Compaction.** When a long session is compacted into a summary, an editor that advertises `clientCapabilities.session.compaction` gets a `compaction_update` with the summary (or, if the summary could not be written, `failed` with why). Other editors get the same one-line message as before.
- **Stop.** Cancelling in the editor stops the turn at the next safe point, as Escape does in the terminal interface: a running tool finishes, no new model call starts, and the thread ends as cancelled, not as an error.
- **Mode and model pickers.** agent86 offers two session config options, which editors show as selectors: the approval mode (`ask`, `auto`, `deny`) and the model. The picker starts with a **Configured** group (`[model] default`, the two `[model.route]` entries, and whichever model is in use), so it is usable at once. In the background agent86 then asks each provider that has a key (from the environment or the OS keyring), Ollama, and vLLM and LM Studio servers (whose keys are optional) once something answers at their address, for its own model list, and each list is added under its provider's heading as it arrives. It is a network call per provider with a 10 second limit, and a failure is one line in the log and no change to the picker. `AGENT86_ACP_MODEL_LISTS` narrows this: `off` asks nobody, and `openrouter,anthropic` asks only those. A model you have no access to is refused with the reason when picked. `/model provider:model` switches to any model, listed or not, and moves the picker. Changing either takes effect from the next turn and applies to that thread only.
- **The editor's MCP servers.** The MCP servers configured in the editor are started for each thread and their tools offered to the model beside agent86's own and any in `[mcp.servers.*]`. They run as you, like the configured ones.
- **The editor's files.** When the editor offers them, `read_file`, `write_file`, and `edit_file` go through the editor: the model sees unsaved changes, the approval shows the change from what is on your screen, and the write lands in the editor, which owns the file. Everything else the agent runs, such as a command or a Python snippet, still sees the files on disk.

Approvals follow the usual setting, `[guardrails] approval` (`ask` by default). With `auto`, nothing is asked except a write into agent86's own configuration or skills, which is asked about in every mode but `deny`; with `deny`, side-effecting calls are refused without asking.

## Session list and working directories

The session database has no working-directory column (it is shared with Python's), so agent86 keeps each session's directory in `~/.agent86/acp-sessions.json`. Since 1.0.17 every session agent86 makes or resumes is recorded there, not only editor sessions: a session started with `agent86` or `agent86 run` at a terminal is recorded once it has a first message, and resuming one (`agent86 --resume`, `/resume`, or the session picker) records the directory it was resumed in. Several agent86 processes may update the file at once; each update takes a lock, so none is lost.

- **A list filtered by directory** (`session/list` with `cwd`, which is what editors and agent86-web send) returns only the sessions recorded for that directory. A session whose directory was never recorded is left out: one saved before 1.0.17 at a terminal, or by Python's agent86. Resume it once at a terminal from its project folder (`agent86 --resume <id>` there) and it is listed from then on.
- **An unfiltered list** returns every titled session. The protocol requires a directory for each, so a session whose directory is unknown is shown with the directory agent86 was started in, and marked as a stand-in:

  ```json
  {"sessionId": "…", "cwd": "/where/agent86/started", "title": "…", "updatedAt": "…",
   "_meta": {"agent86": {"cwdKnown": false}}}
  ```

  Since 1.0.20 the marker is also sent under the extension namespace, as `"com.maetek.agent86/cwdKnown": false` beside `agent86`; the bare `agent86` key will be dropped in a later release, so a new client should read the namespaced one. An entry with a recorded directory has no such `_meta`. A client that groups sessions by folder should leave the marked ones out of any folder.

agent86 never guesses a directory from what a session's tool calls touched, and nothing else in a saved session records where it ran.

### Renaming a session

`/rename <title>` names the thread's session, as in the terminal. It is answered without a model turn and is not saved into the conversation; the reply is a one-line confirmation, followed by a `session_info_update` carrying the new `title`, so a client can update its list at once. The title is trimmed, cut to its first line, stripped of control and bidirectional-formatting characters, and capped at 200 characters; one with nothing left is refused. `/rename` alone shows the current name. The new name is what `session/list`, the terminal's `/sessions`, and its `/resume` picker show, and later turns keep it.

## agent86's state (an extension)

Standard ACP carries the conversation, tool calls, permissions, and (since 1.0.20) context and cost. A client that wants more of what agent86 knows, such as agent86-web, can ask for agent86's own state events. They follow the spec's extension rules: the namespace is `com.maetek.agent86`, the capability lives in `_meta`, and the method starts with an underscore. A client that does not ask gets nothing extra, and its messages are the same as before.

- **Discover it.** `initialize`'s result advertises the extension to every client: `agentCapabilities._meta["com.maetek.agent86/state"] = {"version": 1}`. The version changes only when a change could break a reader.
- **Ask for it.** Send `clientCapabilities._meta["com.maetek.agent86/state"]` as `true` (or an object) in `initialize`. Every session of that connection then sends the events.
- **Receive it.** Each event is one notification, `_com.maetek.agent86/session/event`, with `{"sessionId": "...", "event": {...}}`, sent while the turn runs, before the prompt's response. Every event has `kind` and `ts` (seconds since the Unix epoch). A client should ignore kinds and fields it does not know.

| `kind` | When | Fields |
| --- | --- | --- |
| `model_call` | Every model call, the main agent's and each sub-agent's | `step`, `model` (the bare model id), `input_tokens`, `output_tokens`, `cost_usd`, `stop_reason`, `tool_calls` (names); `priced` (whether `cost_usd` means anything: `false` reads as unknown, not free), `turn_cost_usd` (the turn's spend so far, sub-agents included), `cost_cap_usd` (`[limits] max_cost_usd`, `null` when off). A sub-agent's call adds `agent`, `depth`, `run`, and `card` (the tool call id of its delegation's card) |
| `subagent` | A sub-agent starts or finishes | `phase` (`started` or `finished`), `card`, `run`, `agent`, `depth`; `task` (first 200 characters) when started; `ok`, `input_tokens`, `output_tokens`, `cost_usd` when finished |
| `guardrail` | A guardrail flags something | `stage` (`ingress_input`, `egress`, `egress_tool_args`, or `observation`), `findings`, and the stage's other fields |
| `route` | Triage routing picks the turn's model | `model` (the route chosen) |
| `questions` | A question (an approval, a project specialist's approval, a limit, a secret) starts being asked, joins the queue, or ends | `asking` (the question being asked, or `null`) and `waiting` (those behind it, in the order they will be asked). Each question has `kind` (`approval`, `specialty`, `limit`, or `secret`) and, where they apply, `tool`, `call` (the tool call id its permission request names), `agent` and `card` (the sub-agent asking and its delegation's card), and `subject` (the specialist to run, or the limit to raise) |

Questions are asked one at a time, in the order they arrive, so specialists running in parallel never ask at once; `questions` lets a client show the ones waiting as a list (an approval inbox). For the same client, a permission request that a sub-agent asks carries who asks in its `_meta`, under `com.maetek.agent86/subagent`: `card`, `run`, `agent`, `depth`, `worktree` (`{"path", "branch"}` for a specialist running in a git worktree, else `null`), `steps` and `cost_usd` (its model calls and spend so far, including anything it delegated), and `turn_cost_usd` and `cost_cap_usd` as in `model_call`.

The `model_call`, `guardrail`, and `route` events are the flight recorder's own (the same kinds and field names as `~/.agent86/traces/trace.jsonl`, plus the fields named above), and every event, `subagent` and `questions` too (and the permission request's `_meta`), is redacted as the trace is: a secret from the vault becomes `${secret:NAME}`, and `[observability] redact` applies, so a client never sees more than the trace would hold. The events are sent whether or not the trace is written (`[observability] trace = false` turns off the file, not the events).

## agent86's memory (an extension)

Since 1.0.22, a client can show what the agent has learned and let the user correct it: list the stored facts (what `remember` keeps) and episodes (one per finished turn, recalled into similar later tasks), pin one so that pruning and retention never remove it, and forget one. These are the terminal's `agent86 memory list`, `pin`, `unpin`, and `forget`, on the same database. `initialize` advertises them as `agentCapabilities._meta["com.maetek.agent86/memory"] = {"version": 1}`. They are requests the client makes when it wants to, so it needs no capability of its own, and a client that never calls them sees nothing new. Each takes the `sessionId` of a session open on this connection, and works on that session's memory store, with every text passed through its vault (a secret's value becomes `${secret:NAME}`). Facts and episodes number their ids separately, so `kind` (`"fact"`, the default, or `"episode"`) says which one an `id` belongs to.

| Method | Params | Result |
| --- | --- | --- |
| `_com.maetek.agent86/memory/list` | `sessionId`, `kind`, `limit` (1 to 200, default 50), `cursor`, `pinned` (`true` for pinned entries only) | `entries`, newest first, and `nextCursor` while more remain (pass it back as `cursor`) |
| `_com.maetek.agent86/memory/pin` | `sessionId`, `kind`, `id`, `pinned` (default `true`; `false` unpins) | `entry`, as it now stands |
| `_com.maetek.agent86/memory/forget` | `sessionId`, `kind`, `id` | `{}` |

An entry is `kind`, `id`, `text` (the fact, or the episode's task), `storedAt` (ISO 8601, UTC), and `pinned`, plus `pinnedAt` when pinned, `category` (a fact's kind, `"fact"` for everything `remember` stores, or `"compaction"` for an episode that archives a compaction), and an episode's `outcome` and `sessionId` (the session it came from). An unknown session or id is error `-32002`; a session with memory off (`[memory] enabled = false`) is `-32600`; bad params are `-32602`. Like any other request, they are refused while a prompt turn runs.

## agent86's secrets (an extension)

Since 1.0.23, a client that draws its own masked entry (agent86-web, for one) can hand agent86 a secret directly, rather than sending its user to a terminal. The rules are the terminal's: the model is told only the name, uses it as `$NAME` in commands and `${secret:NAME}` in files, and never sees the value; every value is replaced by its `${secret:NAME}` placeholder in everything agent86 sends afterwards (tool results, the model's text, state events, the saved session), and remembering one for the project uses the same OS keyring entries as the terminal's `/secret NAME`.

`initialize` advertises `agentCapabilities._meta["com.maetek.agent86/secrets"] = {"version": 1}`. Three requests are open to any client, with the `sessionId` of a session open on this connection:

| Method | Params | Result |
| --- | --- | --- |
| `_com.maetek.agent86/secret/set` | `sessionId`, `name`, `value`, `remember` (default `false`) | `name`, `remembered`, and `warning` when the keyring did not do as asked |
| `_com.maetek.agent86/secret/list` | `sessionId` | `secrets` (`[{name, remembered}]`, never values) and `canRemember` (a keyring is there) |
| `_com.maetek.agent86/secret/forget` | `sessionId`, `name` | `forgotten`, and `warning` when the keyring refused |

`set` is the terminal's `/secret NAME`: a name matching `^[A-Za-z_][A-Za-z0-9_]*$` (your choice, so names the model may not pick, such as `PATH`, are allowed), a value of at least 6 characters, held for the session, and with `remember` kept in the keyring for this project folder; setting a remembered name without `remember` takes the old value out of the keyring ("just this once"). With no keyring (`AGENT86_ACP_SECRETS=off`), a secret to remember is kept for the session, with a `warning` saying so. `forget` drops it from the session and the keyring. The next prompt's system message lists the names held. An unknown session is error `-32002`; a bad name, a value that is missing, not a string, or too short, or a `remember` that is not a boolean is `-32602`, and no error message ever holds the value. Like any other request, they are refused while a prompt turn runs.

A client that names the capability in its own `clientCapabilities._meta["com.maetek.agent86/secrets"]` (`true` or an object) promises that it draws a masked entry and keeps what is typed there out of its thread, its history, and its logs. Only such a client is offered `request_secret`, the tool through which the model asks for a secret, and asked for one when the model calls it:

```json
{"jsonrpc": "2.0", "id": 4, "method": "_com.maetek.agent86/secret/request",
 "params": {"sessionId": "…", "name": "STRIPE_KEY", "reason": "to create the webhook",
            "replacing": false, "canRemember": true, "remembered": false}}
```

`reason` is the model's text, with any value already held replaced by its placeholder; `replacing` says a value is held under the name already, and `remembered` that it is remembered for the project (so a remember choice should start on). The answer is `{"outcome": "entered", "value": "…", "remember": false}` or `{"outcome": "declined"}`; anything else, an error, an empty value, or a `session/cancel` while it waits declines, and the model is told. The question waits its turn with approvals (a `questions` state event shows it as kind `secret`, without its name), and the model cannot ask for a name that would change how programs run (`PATH`, `LD_*`, `NODE_OPTIONS`, and so on). Typing a secret after `/secret` in such a client's box still stores nothing: the command's reply points at the client's own entry instead.

## agent86UI (an extension)

From 1.2.3, a client that renders [A2UI 1.0](https://a2ui.org) (agent86-web, for one) can let the model draw interactive surfaces, such as a form, a choice, or a confirmation, instead of asking in prose (see [agent86ui.md](agent86ui.md) for what the model can draw and what agent86 refuses).

`initialize` advertises `agentCapabilities._meta["com.maetek.agent86/a2ui"] = {"version": 1, "catalogIds": ["https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json"]}`, the catalogs agent86 draws with (the basic catalog only; the id is the specification's, `agent86_ui::BASIC_CATALOG_ID`). A client that renders them names the capability in its own `clientCapabilities._meta` as an object listing what it supports:

```json
{"_meta": {"com.maetek.agent86/a2ui": {"supportedCatalogIds": ["https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json"]}}}
```

Only a client whose `supportedCatalogIds` holds the basic catalog's id is offered `render_ui` (and the part of the system prompt that describes it); `true`, which the other extensions take, is not enough, since a renderer has to say what it draws. Other clients are not offered the tool: for a client that shows text, the model writing Markdown reads better than a surface turned back into text, and the tool's part of the prompt would cost a few thousand tokens a request. What they do get is the text version of surfaces drawn elsewhere: when such a client loads a session whose surfaces are still up (drawn at the terminal, in agent86-desktop, or by a client with this extension), each one follows the history as an agent message, `[agent86UI surface "form": this client cannot draw it, so it is shown as text; answer in your reply]` and then its text, fields, choices, check boxes, and buttons with their values, and the user answers in an ordinary prompt.

- **Drawing.** Each message the model draws is sent, already validated against the catalog and with every held secret replaced by its placeholder, as a notification: `_com.maetek.agent86/a2ui/render` with `{"sessionId": "...", "messages": [...]}`, the A2UI messages to apply in order (`createSurface`, `updateComponents`, `updateDataModel`, `deleteSurface`). It arrives between the `render_ui` call's `tool_call` and its result, whatever `/toolview` says, since a surface is a question to the user.
- **A call that waits.** When the model needs the answer before going on (`render_ui` with `wait: true`), agent86 asks the client with a request, `_com.maetek.agent86/a2ui/wait`, `{"sessionId": "...", "surfaceIds": ["..."]}`, and waits as long as the user takes. Answer `{"outcome": "action", "action": {...}}` with the A2UI `action` the user's press produced (`name`, `surfaceId`, `sourceComponentId`, `timestamp`, `context`), or `{"outcome": "dismissed"}`. The action must come from one of the surfaces named and a component it has; its text (`[ui action] submit on form: {"name": "Ada"}`) becomes the call's result, through the same secret redaction and injection guardrail as typed text. A dismissal, an error, anything else, or a `session/cancel` while it waits leaves the surface up and tells the model a later action comes as a message. The question waits its turn with approvals (a `questions` state event shows it as kind `ui`).
- **An action after the turn.** A press on a surface no call waits on is sent as a request between turns, `_com.maetek.agent86/a2ui/action`, `{"sessionId": "...", "action": {...}}`. agent86 checks that the surface is up and holds the component, records it (`ui_action` in the trace, never its values), and runs a turn on the action's text, as if the user had typed it: the request streams that turn's updates and answers `{"stopReason": "..."}`, as `session/prompt` does. A surface that is not up, a component it does not have, or an action that is not one is error `-32602`, with no turn; so is `callAgentFunction`, since agent86 has no agent functions. Like any other request, it is refused while a prompt turn runs.
- **Loading a session.** `session/load` replays the history, then sends one `_com.maetek.agent86/a2ui/render` holding each surface still up as a single `createSurface` (its components and its data model as they are now), rebuilt from the saved steps. `session/resume` sends none, as it replays nothing.

`[ui] agent86ui` and `[ui] agent86ui_remote_media` are the terminal's settings and are not read here: the client's capability decides, and surfaces may show only `data:` URLs and the workspace's own files as media.

## Questions from the agent

From 1.2.3, when the agent needs something from the user (a choice, a few details, a decision), it asks through `ask_user`, with all its questions at once, and every ACP client can answer, in one of three ways, picked when the session opens:

- **A client that draws its own form** names `clientCapabilities._meta["com.maetek.agent86/questions"]` (`true` or an object); the agent advertises it as `{"version": 1}`. When the model asks, the client gets a request and the user answers in the client's form:

  ```json
  {"jsonrpc": "2.0", "id": 5, "method": "_com.maetek.agent86/questions/ask",
   "params": {"sessionId": "…", "title": "Your plan", "questions": [
     {"id": "plan", "question": "Which plan?", "kind": "choice", "options": ["Free", "Pro"]},
     {"id": "seats", "question": "How many seats?", "kind": "number", "optional": true}]}}
  ```

  `kind` is `choice` (one of the options), `multi` (any of them), `text`, `long_text`, `number`, `yes_no`, or `date` (`YYYY-MM-DD`); a choice question should also let the user answer in their own words. Answer `{"answers": {"plan": "Pro", "seats": 3}}` (an answer that is not one of the options is taken as the user's own words; a required question left out is reported to the model as unanswered) or `{"dismissed": true}`. An error, anything else, or a `session/cancel` while it waits is a dismissal, and the model is told not to ask again in that turn. Any value a secret holds is replaced by its placeholder in the questions, and the answers go through the same redaction and injection guardrail as typed text. The question waits its turn with approvals (a `questions` state event shows it as kind `ask`).
- **A client that renders A2UI** (see *agent86UI* above) and not that one gets agent86's own form, drawn through the a2ui extension: a surface named `agent86_ask_<n>` and an `_com.maetek.agent86/a2ui/wait` for it, answered with the action of its Send answers button, and taken down (`deleteSurface`) once answered. The form is built by agent86, so it is always valid.
- **Any other client** gets the questions as text that ends the turn: numbered, each choice question's options lettered, ending `Answer in your reply, by number.` The turn stops there (`end_turn`, with no further model call), and the user's next prompt is the answer.

`[ui] ask_user = "off"` in the config offers none of these, and the agent asks in its reply as before.

## What is different from the terminal

- **Settings come from where the editor starts agent86.** The project's `.agent86/config.toml` is the one in that directory, which is normally the project folder. A multi-folder window uses the folder the editor chose.
- **The project file must be trusted.** agent86 never asks the trust question here (its input is the protocol), so a project file's riskier settings, such as MCP servers, providers, and approval changes, are ignored, with a note in the log, until the project is trusted. Open `agent86` in the project once at a terminal and answer `y` to the question it asks, or add `--trust-project` before `acp` in the editor's arguments. That flag does not approve the project's own specialist sub-agents (`.agent86/agents/`) in an editor: the editor asks before each one first runs, showing its whole file, and the answer is remembered for that version of the file.
- **Slash commands, and no `@` menu.** agent86 offers `/mode`, `/model`, `/thinking`, `/toolview`, `/resume`, `/secret`, `/rename`, `/cost`, `/tools`, `/skills`, and `/agents` to the editor's command list (if the editor shows one), and answers them itself without a model turn, acting on that thread only. It also offers `/agent [--with-context] <name> <task>`, which runs a specialist sub-agent on the task as a turn of its own (no main-agent call; see [subagents.md](subagents.md)), `/skill <name> [task]` and, for each skill found in the thread's folder, `/<skill-name> [task]`, which run a turn with that skill chosen (its instructions are sent with your task, and its `allowed-tools` apply from the first step), and `/continue`, which goes on with the thread's last turn from its last step when it failed, was cancelled, or was cut off (a closed tab, a dead process), with no new message, as a turn whose approvals reach the editor as usual; it says why when there is nothing to continue, and a turn whose steps already fill its budget needs a larger `[limits] max_steps`; a skill named like one of the commands above, or like any terminal command, has no command of its own and is run with `/skill`, as `/skills` says. `/thinking` and `/toolview` take `full`, `summary`, or `hidden`, as in the terminal: `summary` folds reasoning to one `∴ thought for 12s · 2.1k chars` line and a tool call to its name and a one-line result, and `hidden` shows only the answer plus any call that failed. Both start at `full`, and a change applies from the next turn. `/resume` alone lists saved sessions; `/resume <id>` (or its first characters) makes that conversation the thread's context, which the model sees but the editor does not replay (the editor's own session list does that), and the thread's new turns are saved under the resumed session. `/rename <title>` renames the thread's session (see *Renaming a session* above). `/secret` lists the names of the secrets available to the thread (never their values) and `/secret forget NAME` removes one (see the next point). The rest of the terminal's commands (`/limits`, `/clear`, and so on) are not available; set those in the config or the arguments. Text starting with a slash that is none of these goes to the model as written. The editor has its own mentions, which arrive as links to the files (the model gets the link and can read the file).
- **Secrets come from the terminal**, unless the client has its own masked entry (see *agent86's secrets* above). There is no secret prompt in an editor, and `request_secret` is not offered: the protocol has no masked entry, forbids using a form for passwords or keys, and anything typed into the editor's box stays in its thread. Instead, a secret you enter at a terminal in the project (`agent86`, then `/secret NAME`, choosing to remember it for the project) is loaded into that project's editor sessions from the OS keyring. The model is told its name and uses it as `$NAME` in commands and `${secret:NAME}` in files, and never sees the value. The project is identified by its folder, so the editor must open the same folder. `/secret forget NAME` deletes it from the keyring too. From 1.5.1, a remembered secret can also configure an MCP server in agent86's own config (`${secret:NAME}` in `env` or `headers`, see [FEATURES.md](FEATURES.md#secrets-for-mcp-servers)); in a server the editor supplies, `${secret:NAME}` is plain text, as `${VAR}` is. Typing a value after `/secret` stores nothing and is not repeated back (but your editor will have it in its own history, so don't). `AGENT86_ACP_SECRETS=off` stops editor sessions reading the keyring for this.
- **No update notice.**
- **One turn at a time** in a connection. A second prompt sent while one runs is refused.

## What is not built

- Terminals (`terminal/*`): commands run in agent86's own sandbox and their output comes back as text, not in the editor's terminal.
- ACP's older `modes` field (the config options below replace it), a boolean option kind, and a plan view in the editor's panel.
- Images, audio, and embedded resources in a prompt (it accepts text and file links).
- Remembered permission choices, except a project specialist's approval (above).
- Reconnection to a running agent: if the editor goes away, the agent ends. A new agent86 process can take the session up again with `session/load` or `session/resume`; since 1.0.21 a session is saved after every step, so a turn cut off this way keeps the steps it finished (continuing the cut-off turn itself without a new prompt is not built).

## Troubleshooting

- **Nothing happens, or the editor says the agent failed to start.** Run the test above in a terminal. `agent86` must be on the `PATH` the editor sees; if it is not, give the full path as `command`.
- **A model error appears in the thread.** The message is the one `run` would print: check the model name and the key. A key in an environment variable may not reach an editor launched from a menu; store it with `agent86 keys set`.
- **Your project's settings seem ignored.** See *The project file must be trusted*.
- **Where are the logs?** agent86 writes nothing to its standard output except protocol messages. Its notes (a memory database that could not be opened, an MCP server that did not start, an ignored project setting) go to standard error, which editors show in their agent or ACP log.
- **A tool from the editor's MCP server is missing.** The server may have failed to start (look in the log), or a tool name may already be taken by another server's.

## For developers

`tests/acp.rs` drives the real binary over a pipe as an editor would. Set `AGENT86_ACP_TRANSCRIPT=<file>` when running it to keep every message exchanged (`<pid> C>|A> <json>`, client to agent or agent to client, with a secret's `value` written as `<hidden>`), which is how the messages were checked against the schema in a clone of the [protocol repository](https://github.com/agentclientprotocol/agent-client-protocol) (`schema/v1/schema.json`). The module is `src/acp/`; its layout is in `CLAUDE.md`.
