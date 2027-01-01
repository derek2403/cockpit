# cockpit: design notes

This file records what was verified against Claude Code 2.1.302 on macOS (what is said about
messages during a run, questions and hooks: 2.1.357) and the decisions that follow.
`crates/protocol/src/lib.rs` is the wire contract.

## Verified facts

**Codex app-server 0.180.0** in a scratch folder:
- Before a prompt, a thread could not be resumed after shutdown (no rollout). Keep a
  cockpit id and start the thread only on the first prompt.
- Here both the terminal and the app-server reported `vscode` and appeared in the default
  list. Do not infer the client from that value. The schema says the default is interactive
  sources only (subagents not tested).
- A second server saw `notLoaded` even with the first writer open. Resume refused a second
  writer with -32600. The list alone cannot warn of this. The ChatGPT app was not tested.
- A command went from `inProgress` to `failed` with exit code 1, then a file change from
  `inProgress` to `completed`, with changes on both item events. The turn succeeded.
  An immediate interrupt failed with -32600, a later one ended with `interrupted`.
  Quota exhaustion is from the schema only (`usageLimitExceeded`), not a live failure.

**History directories.** The absolute path with every non-alphanumeric ASCII character
replaced by `-` (`my_project` -> `-Users-me-Developer-my-project`). Encoding is
lossy, so two folders can share a directory; the `cwd` field inside records disambiguates.
Only top-level `<uuid>.jsonl` files are sessions; `<uuid>/subagents/**` is not.

**Transcripts are large** (up to 115 MB, single lines of many MB) and append-only. Most
lines are bookkeeping (`data-flow-records`, `api-request*`, `attachment`...). Never load
a whole file, or JSON-parse lines whose type is irrelevant. Relevant record types:
- `ai-title` `{aiTitle}`: last one is the title. Fallback: first human prompt.
- `user`: `message.content` is a string or blocks `text` / `image` / `tool_result`
  (`tool_use_id`, `content` string or block array, `is_error`). Skip `isMeta: true` and
  `isSidechain: true`. `origin.kind` tells human prompts from injected ones.
- `assistant`: `message.content` blocks `text` / `tool_use` (`id`,`name`,`input`) /
  `thinking` (ignored). One record per block, sharing `message.id`.
- `system`: `compact_boundary`, `api_error`, `informational`, `local_command`.
- `timestamp` is ISO 8601; `cwd`, `gitBranch`, `sessionId`, `uuid` are on user/assistant.

**CLI invocation**, cwd = the project folder, prompt on **stdin** (never argv: prompts can
start with `-`, and argv is visible in `ps`):

    claude -p (--session-id <uuid> | --resume <uuid>) --output-format stream-json \
           --verbose --include-partial-messages \
           --input-format stream-json --replay-user-messages

Each line of input is `{"type":"user","uuid":...,"message":{"role":"user","content":...}}`.
Claude reads one that comes during a turn at its next step, else as a turn of its own. A
`command_lifecycle` line (`command_uuid`, `state`: `started`) or the repeated line
(`isReplay`) tells that it has been read. The transcript keeps the first kind as an
`attachment` (`queued_command`, `commandMode: "prompt"`, `source_uuid`), and the second as an
ordinary `user` record, where several that waited together are one record with a text block
each. Unread ones are gone when the process ends, and do not come back on resume.
While Claude waits for a foreground subagent it reads nothing, until the control request
`background_tasks` with the `tool_use_id` lets it go on.
A chat that was cut off with a subagent at work is resumed with a `result` about that first
(`num_turns: 0`, `origin.kind: "task-notification"`), before the turn of the prompt.
`--session-id` when no transcript exists yet, else `--resume`; both keep the id.
Resuming an unknown id exits 1 with a `result` of `is_error: true, errors: [...]`.
Every inherited `CLAUDE*` variable must be removed from the child environment.
SIGINT to the process group exits 0 within about 0.5 s.
The partial answer is then in the transcript, followed by an interruption marker. Stopped
within its first few hundredths of a second, the CLI records nothing, not even the prompt;
the next prompt still works. The UI keeps what it showed of a stopped run until the next.
After `result`, the process may stay alive for background tasks and emit further turns
and results. The run ends when the **process exits**, not at `result`.

**Mentions**: the CLI attaches the content of `@path` (a listing for a folder) to a prompt that
begins a turn, also with stream-json on stdin, and the same for `@"with space.txt"`. A
path with a `#` is not found, even in quotes, as that begins a range of lines. A message read
during a turn is not searched for them: Claude sees only the path, and reads the file
itself if it needs it.

**Stream lines used**: `stream_event` (`event.type` = `content_block_start` /
`content_block_delta` with `delta.type` = `text_delta`; `parent_tool_use_id`), `assistant`
(complete blocks; take `tool_use` from here, as the stream has only partial JSON), `user`
(`tool_result` blocks), `result` (`is_error`, `errors`, `result`), and:

    {"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{
      "five_hour":{"utilization":0.02,"resetsAt":1798070400},
      "seven_day":{"utilization":0.74,"resetsAt":1798423200}}}}

(fraction and Unix seconds). This feeds the header, so no statusline hook is needed.
`unifiedWindows`, or either window, can be absent.

**Live processes**: `~/.claude/sessions/<pid>.json` has `pid`, `sessionId`, `cwd`, `status`
(`idle`/`busy`...), `entrypoint`. Files outlive crashes, so check the pid is alive. Ignore
the `.key` files next to them: they are secrets. Seen with 2.1.357:
- `busy` while Claude works, and also while only its background subagents do.
- `waiting` for the user, with `waitingFor` (`permission prompt`, `input needed`),
  in the terminal and in the panel of the editor. It ends within 0.1 s of the answer.
- `shell` when only commands in the background go on.
- `statusUpdatedAt` moves with each change, so it is not the start of the turn. Nor is
  `promptedAt`, which is missing without a terminal and moves with messages during a turn.

**Turns in transcripts**: one begins with a `user` record that is not a tool result and not
`isMeta`, and ends with an `assistant` record whose `stop_reason` is not `tool_use`. In a
terminal, `system`/`turn_duration` follows, with `pendingBackgroundAgentCount` if there are any.

**Tasks on disk**, in `<uuid>/` beside the transcript: `subagents/agent-<id>.jsonl` and
`.meta.json` (`finished` once it is), and for a workflow `subagents/workflows/<runId>/` with
the same files and a `journal.jsonl` of `started` and `result` or `failed` lines.
- A new attempt at the same work has the same `key`; its predecessor gets no line. Neither
  does an agent that gave up after an API error: its transcript ends with that error.
- `workflows/<runId>.json` appears when a workflow ends. A resumed one keeps its `runId`,
  the old file and the old `started` lines, but has a new tool call and task id.
- Tasks stopped with `TaskStop` get no notification. The end of others is in the transcript
  first as a `queue-operation`, and as a message only when Claude gets to it.

**`PermissionRequest` hooks** run whenever Claude Code asks for permission, also about
dangerous commands in `bypassPermissions` and for calls of subagents (`agent_id`). They are not
told why it asks, nor the id of the call.
- `{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}`
  allows, `deny` with a `message` denies. `updatedInput` is a must for `AskUserQuestion` (with
  the `answers` in it) and `ExitPlanMode`. With any other tool it is harmful: the CLI checks
  the input anew and asks on (`ask rule overrides` in its debug log).
- No output, any exit code, a missing program or a timeout leave everything as it is without
  the hook. `onFailure: "block"` would deny, so it is never set. With a `timeout` of 12 hours a
  wait of 11 minutes worked, which is beyond the default of 10; longer ones are not tested.
- The dialog is there meanwhile, and whoever is first counts. Two exceptions: for a subagent in
  a terminal, the dialog only comes up once the hook is done. In the editor with
  `bypassPermissions` there is none, and what it finds dangerous is denied unless a hook allows.
- After a no in the dialog the hook gets SIGTERM. After a yes it is left to run on.
- `CLAUDE_CODE_ENTRYPOINT` is `cli`, `claude-vscode` (Cursor too) or, for `claude -p`, `sdk-cli`.

## Decisions

### Everyday chat and project controls

- **Saved chats.** Markdown export reads the full saved history on the Mac. Commands
  and their output are optional. Fences grow past embedded backticks. Safari needs the
  clipboard promise during the tap. A second tap can finish a plain HTTP copy.
  Search checks titles first and reads message history a page at a time. New input
  cancels further pages of an old search. The selected message id lets the chat load
  older pages until it reaches the hit. Pins and Claude archive marks are private
  cockpit state. Codex owns its archive. A fork uses the agent's own copy mechanism,
  with a turn id for Codex or a reply UUID for Claude. Claude uses a local `/context`
  command to save the copy. Earlier-reply support depends on the installed CLI.
- **Prompt controls.** Typing `/` immediately lists `/btw`, `/clear` and `/compact`.
  Built-ins come first so a large skill list cannot hide them. Claude uses the last
  init for the folder during the daemon's lifetime, excluding terminal commands.
  Codex loads enabled skills in the background. If that fails, type `/` again to
  retry. Submitting `/model`, `/effort`, `/fast`, `/plan`, `/status` or `/usage` on
  its own opens the corresponding setting or usage limits locally. The menu shows
  only supported settings. Unknown names pass through. `/clear` opens a fresh chat.
  `/docx` also finds `office:docx`. In Claude chats, skills are offered within a
  sentence too. Beside the text there is only the button that attaches files: `@` and
  `/btw` are typed.
  Claude can report a breakdown with `/context` and take compaction instructions.
  Codex exposes token counts and accepts only the thread id for explicit compaction.
  Fast mode appears below Effort for supported Codex models. Recheck the model at
  turn start and send its tier id in `serviceTierForTurn`. Codex 0.180.0 calls Fast
  `priority` in `serviceTiers` and `fast` in the older `additionalSpeedTiers` list.
  Prefer the current list and leave the thread's default unchanged.
  A limit error and an upcoming reset offer an ordinary one-time job in this same chat,
  one minute after reset. Only a tap schedules it and it can be cancelled.
- **Dictate.** The page records, the Mac writes, and the text goes to the cursor in the draft. It
  is never sent by itself.
  - *The helper* (`deploy/speech.swift`) is a program of its own, as SpeechAnalyzer can only be
    called from Swift. It reads samples, not a microphone, so macOS asks for no permission. The
    installer builds it beside cockpit, for macOS 26 whatever the SDK is. If it cannot be built,
    the install goes on and removes an old one. `voice.rs` looks for `cockpit-speech` next to its
    own program, or where `COCKPIT_SPEECH_BIN` says. Without it, on a server, or if it gives no
    languages, `GET /api/voice` says `available: false` and the page shows no microphone.
  - *Nothing is kept.* The recording goes from the request to the helper through memory and a
    pipe, never to a file. Neither it, the text nor what the helper complains about is logged.
  - *Checks*: one kind of WAV, 10 minutes at most, and a language only if it is in the helper's
    own list. Two recordings at a time, 2 minutes for each. The helper ends with the request.
  - *Languages*: the list is believed for 10 minutes, and longer while the helper fails to give a
    new one. Loading a model goes on without the page. A second request for it waits for the
    first, so a phone that was locked asks again; one for another language is refused meanwhile.
    An app may hold a few languages only, so the helper lets go of one of them first when that
    number is reached.
  - *What was said is only in the memory of the page* until the text has come. So a page does not
    reload itself after an update as long as there is a dictation, a reload by hand asks first
    where the browser can, and a full update waits for the text and for a model that is being
    loaded. Escape only drops what took less than 5 seconds to say, and a recording that could
    not be written down in a chat that is not on screen is named at the top.
  - *The microphone is on* only between the tap and Done. Leaving the chat, hiding the page and
    Cancel turn it off, also while it is still starting. The end of the last word is still on
    its way then, so the page asks the audio thread for it.
  - *Measured* with macOS 27.2 on Apple silicon: 17 seconds of speech took 0.25 s, 10 minutes
    4.6 s with 63 MB. Results come in several parts with their spaces, so they are only put
    together. Silence gives no text. Without any samples the results never end, so the helper does
    not ask then. Hints with words such as *worktree*, *daemon* and *Tailscale* in an
    `AnalysisContext` changed nothing in 9 samples of three voices, so there are none.
- **Files and comments.** Non-image attachments use private uploads and paths in the
  prompt. Tool images have type and size checks. A file reference opens through the
  existing file browser. Diff notes collect file and line, old-side markers for
  deletions, and commit ids on historical diffs. Send combines the notes into one
  prompt or waiting message. They belong to the current chat and leave its draft alone.
- **Questions and children.** A question still waiting after a short delay can trigger
  one push to a chat that is out of sight. A visible page, a prompt answer or a
  withdrawn request suppresses it. Child questions count. A child finishing stays
  silent. The parent stays mounted while the child transcript is open. Claude gets
  an explicit relay request while the child runs. Only the child's own transcript
  can confirm what arrived. Codex steers the active child turn or starts a new turn
  on a finished child still attached to the parent's run. Saved transcripts remain
  readable after that. Individual stop uses Claude's task id or Codex's child turn id.
  Codex's separate command termination request takes a client-supplied process id
  from a command the client started. It cannot stop an arbitrary shell command
  started inside a model turn.
- **Permission choices.** Manual approvals can narrow a permissive daemon setting.
  Plan mode takes priority. Persistent approval is available only for a rule offered
  by the agent, and the card identifies its destination. Claude's local project rule
  and Codex's global command prefix have different scopes. The client sends only the
  decision. The daemon retains the original rule with the pending request.
- **GitHub and worktrees.** Pull requests use a signed-in `gh` on the Mac and a pushed
  branch. Publishing requires an explicit action. The Worktrees dialog in Source
  control compares branches to the current checkout. A new worktree starts at the
  displayed commit and gets its own branch, folder and chat. Trust is separate.
  Git's other checkouts are listed for orientation. Open folders have a link back
  to them. Only the original project can merge or remove a checkout it created.
  Check both checkouts and preview a diverged merge with Git. Removal refuses
  dirty or ignored files and leaves the branch intact.
- **Go back.** The chat option forks before the chosen prompt. The original survives.
  Save a file checkpoint explicitly before a prompt to enable file restore. It covers
  existing eligible tracked UTF-8 text files at the same Git HEAD, up to 1 MiB each
  and 24 MiB total. Sensitive paths and links are excluded. The preview lists the
  changed files and binds confirmation to the observed state. Save a private undo
  copy before overwriting. Undo checks for further edits. No files are created or
  deleted in the project. The undo control lasts for this page session.
- **Agent settings.** One agent at a time, in four tabs. A tap on a skill puts its command
  before the text in the prompt box. Codex skills and the plugins of both agents have
  switches. `claude plugin` and Codex's config calls do the switching. The daemon only
  accepts what the agent lists, then asks again and reports a switch that did not hold.
  Claude's skills and servers come from its last init, kept in `claude-inventory.json`.
  Only the two project guidance files are editable, with stale-write and link checks.
  MCP requests share the question UI. Structured fields are validated on the Mac.
  URL-only, secret and unsupported schemas are declined.
- **Pictures that an agent names.** They open over the chat. Agents save most of them in a
  temporary folder or name them without a folder. The daemon tries the path, then full
  paths ending with that name in this chat, the last one first, then the project. Outside
  the home folder it reads only the temporary folders. Content decides what a picture is.

- **Cockpit installs its own updates.** `deploy/install.sh` leaves in `state/source` where it
  was run and which commit it installed. The Update button compares that with `main` of the
  same repository. It builds first, while chats go on, waits until no chat, side question or
  program in a terminal has run for a few seconds, and then starts the installer in a process
  group of its own, as launchd ends the daemon's group. A checkout with uncommitted changes, on
  another branch or with commits of its own is left alone and the dialog says so. The log is
  `logs/update.log`. An executable `after-update` beside `env` runs afterwards, for steps
  that belong to one Mac only. A page compares the name of its script with the one its server
  has now, and offers to reload.
- **An update of the screen alone interrupts nothing.** `update/kind.rs` sorts the files that differ
  between the installed commit and `main`. `crates/ui/` and `Trunk.toml` are the screen; `docs/`,
  `.github/`, the guides and the license at the top are documentation. The daemon is built from none
  of them: it has no build script and includes only files below `crates/daemon/src`. Any other path,
  also an unknown one, and any doubt of Git means a full update. `GET /api/update` says which `kind`
  it is: `full`, `screen` or `docs`. For the screen, `deploy/install.sh --ui-only` builds only the
  page, swaps the folder and writes the commit to `state/source`. The daemon goes on, and
  `UpdateChanged` makes open pages look for a new script, program or style, as a change may touch only
  one of them: the page that started the update reloads unless something is being dictated, the others offer it, and drafts are kept. For documentation only the commit is noted. Each kind of
  build has its own marker in `target`, so a build of the page is never installed as a full one.
- **The server tells when the Mac is silent.** After 3 minutes if the Mac was at work, after 30
  if it was only kept awake, and never if it was idle and free to sleep. Told once for each outage.
  Only where Take over is offered. See
  [FALLBACK.md](FALLBACK.md#when-the-mac-does-not-answer).

### Brain rooms

- **Room and roster.** Each task belongs to one open folder. Its title, goal, open or
  done state and ordered list of named chat ids live in private `brain.json`. A chat
  can belong to one task. Adding an existing idle chat keeps its history and draft.
  Each member heads one cluster. Adding a cluster creates a chat without sending
  a prompt. Older clients can still invite with a first message. Marking a task
  done closes it to new clusters and planning rounds. Removing a cluster keeps
  its chat in the project.
- **Planning chat.** Brain opens the task conversation in the middle. A message
  starts one plan-mode turn per selected lead in its existing chat. They answer
  independently. The next round includes recent excerpts from other leads.
  “Combine into one plan” drafts a follow-up to a single lead. The user can
  change both the recipients and the text before sending. Only one round can
  be pending per task. A restart marks unfinished replies as interrupted and
  never resends. Open a lead to answer questions, stop work or see its tools.
- **Memory and rules.** Private `planning.json` stores conversations and task
  notes by task, project notes by the original folder and user rules globally.
  Leads can append one durable decision to a planning reply or add a note
  through a tool. The user can save excerpts, review Claude project notes
  individually, edit entries, restore revisions or recover deleted entries.
  Notes retain the author, source, time and kind. Only the user can write rules.
  Ordinary prompts include the current rules (800 characters total). Member
  prompts also get short, explicitly untrusted excerpts. Native slash commands
  retain their syntax. Removing a note cannot recall text already sent to a CLI.
- **Tools.** A member receives a fresh per-run credential for the loopback-only
  `/brain/mcp` endpoint. It has no dashboard privileges. Claude reads a private
  temporary config. Codex receives thread configuration after unsubscribing
  any loaded copy. The daemon infers the caller, project and task.
  `memory_read`, `memory_search` and `memory_add` cannot edit rules. The Push
  switch requires confirmation on the cockpit Git endpoint. Arbitrary terminal
  commands remain outside this check.
- **Delegation.** A lead can use `ask_agent` for up to four requests in a run,
  each to another idle member of the task. `check_agent` lists the members and reads
  an earlier answer. A Claude chat in plan or ask-first mode asks the user before each
  `ask_agent`, as the other agent may read more than it could. `quote.rs` takes
  cockpit's own tags and `@` mentions out of what one agent passes to another, and
  the text says that it is not from the user. A delegated turn inherits plan
  and ask-first restrictions, and those of a card, and uses the target's model and effort. The tool
  waits up to 15 seconds, then gives a call id for polling. Only the user can
  resolve a pending question. Stopping the caller cancels its delegated work.
  Delegated runs and the reviewer, researcher and advisor presets stay quiet
  and cannot call another member. Advisors get roster status and memory.
- **Roles.** Each cluster has a lead and up to eight roles with work type,
  model, effort, instructions and file access. Claude gets named agents in a
  private file. Claude effort is guidance. Codex receives role TOML files and
  optional thread and depth limits. The CLI chooses when and how to delegate.
- **Checkouts.** The first lead may edit the original project. Additional leads
  there begin in plan mode outside approved board runs, and Claude edits once the user
  approves its plan. Dedicated checkouts use the existing managed worktree
  registry. Assignment requires the exact registered folder and chat, explicit
  trust and an idle member. Its former chat stays available. Helper
  turns stay in plan mode in every folder. Planning turns stay in it too, and
  so do turns that another agent asked for from one. In these, requests for permission and for the
  approval of a plan are refused at once; only questions to the user are shown. Plans can be made while a card has
  the checkout, but edits wait for it. The existing Worktrees preview owns
  the user-confirmed merge.
- **Names and lists.** A member's chat is called by its name in the task, also in
  notifications, and renaming either renames both. `in_task` in the list of chats marks
  it, and the UI lists the open task instead, which opens the planning chat.
- **Closing.** `close` marks a task done and puts one last planning prompt to every
  cluster. A chat is deleted only after its summary is saved in the planning chat, and
  not if the task was reopened by then. Without a summary the cluster and its chat stay.
  These runs raise no flag, chime or notification unless they fail. The UI does this for
  *Mark task done* unless the user keeps the chats, which is `set_done`. Summaries carry
  `closing`, by which the Summary page of a finished task finds the last one of each cluster.
- **Deleting.** Only a task that is done can lose its clusters or be deleted, and only
  while none of its chats runs. Chats go where a deleted chat goes. What cannot be
  deleted stays a member. Project memory stays.
- **Review before a merge.** `GET /api/brain/branches?id=` reads each cluster's branch: commits
  (the latest 20), files against the merge base (the first 200), what is not committed, the
  step that holds it back, and the files that several clusters changed (the first 100). The
  forecast follows the order and the rules of `combine` with `git merge-tree --write-tree`
  and puts each result under the next branch. The objects that this writes go to a temporary
  folder through `GIT_OBJECT_DIRECTORY`, so the repository stays the same to the byte.
  It needs git 2.38. With an older one the forecast is unknown and the rest is shown.
- **Copies after a task.** When a cluster leaves a task that is done, `worktrees/tidy.rs` removes
  its copy and branch only if all of this holds: the registry has the copy for this project and
  chat, in the folder of the copies and on the branch it was made with; no run, terminal,
  step or Claude Code outside of cockpit is in it or in a folder below it, which is looked at
  again right before the removal; it is no folder of another task; no other worktree lies in it,
  as agents make theirs in `.claude/worktrees`, which git may ignore; the project's HEAD contains its commits; and git shows no changed or new
  file and is not told to overlook one (`assume-unchanged`, `skip-worktree`). Ignored files go with it. Never
  `--force` or `-D`, so git checks once more. A branch that was there before the copy stays. In entries from before the
  registry kept the branch, the name of the folder tells it, and only a `brain/` branch is deleted.
  `POST /api/brain` answers with the task and, in `copies`, what became of each copy. After a summary,
  which comes later, that is said below the summary. `set_done` removes nothing.
- **Usage.** Private `brain-usage.json` tracks cumulative counters, daily UTC
  differences, reported plan windows, provider switches and per-task limits.
  The first report for an existing chat can include earlier work. Claude's
  aggregate includes its children. Separately reported Claude child totals are
  informational. Codex reports each thread. Cached input is shown separately.
  On crossing the stop threshold cockpit interrupts running work as reports
  arrive and requires user confirmation for one further prompt. Work already
  billed can exceed the threshold. Continuing with another provider starts
  a fresh member with the task goal and shared memory.
- **Brain board.** A private `brain-board.json` holds projects with a revision,
  check commands, parallelism (default two) and cards grouped by task. Dashboard
  requests to `/api/brain/board` must carry the current revision. `layout`
  asks one lead for numbered lines of four fields, and only those become drafts, in place of
  what has not run. The board has no MCP write tool. A Claude card runs in the user's own permission mode, without the commands that
  merge or push. A Codex card always asks to leave its sandbox. Approval reserves cards on disk before invoking the ordinary chat runner.
  The primary checkout is exclusive. Separate registered, trusted worktrees can
  run together. A dependent card needs each prerequisite accepted and Git must
  confirm its commit is an ancestor of the lead's HEAD, unless both used the same folder. If it
  is not, cockpit merges it there, after `merge-tree` found no conflict and only into a clean
  checkout. A step is accepted by itself unless it has `pause`. What it leaves uncommitted
  is committed if the checkout was clean before, and never files that may hold secrets.
- **Verification.** Cockpit runs up to 16 user-configured commands sequentially
  in the approved checkout with a ten-minute deadline for the sequence. Each
  starts a separate `/bin/sh -c` process group with a reduced environment.
  `sandbox-exec` confines them with the rules in `checks.sb`, closed by default. A
  private folder below `/private/tmp` serves as `TMPDIR` and for caches, and is removed
  afterwards, once every process that is still in this sandbox has been ended. If macOS refuses the sandbox, nothing runs and the card is interrupted.
  Only `unprotected`, a setting per project beside the commands, leaves it out. Tools
  that use a sandbox of their own, such as `swift build`, need it, as sandboxes do not
  nest. A server that a check starts on all addresses can be reached from the network,
  since the rules cannot tell those addresses from loopback. Check results
  use exit status and bounded output. One failure allows a single repair turn
  in the same session. A second failure flags the chat and asks for review.
  A restart interrupts reservations including queued work. Provider pauses and
  budget stops interrupt the affected cards. Automatic turns cannot consume
  an allowance for a further manual prompt.
- **Live tree.** `GET /api/agents` returns recent session snapshots for open folders.
  An empty `AgentsChanged` event wakes a visible Brain page at most once per second.
  Children link to their parent by tool call key for Claude and thread id for Codex.
  Opening a descendant goes through the member chat so questions and stop requests
  use the right session. Claude's nested transcript id comes from the daemon's
  task reports. The live tree survives page reloads, retaining up to 256 recent
  sessions plus active work and the last 256 children per finished session in
  memory. Restarting the daemon clears this cache. The task roster stays on disk.

### Agent sessions

- **Codex chats** share one app-server. The daemon starts it on demand and closes its
  input after a minute without requests or turns. Claude uses its own processes as before.
  - *Identity.* Private `chats.json` ties each new chat to its folder and agent. The Codex
    thread id is reserved in memory before `turn/start` so a concurrent list finds the
    same chat. It is saved after the call succeeds. A missing rollout allows a fresh
    thread only until the first completed turn. Imported threads and older mappings
    without that information keep their id. An unknown id with no Claude transcript
    cannot start either agent.
  - *Lists.* The daemon returns the Claude list with the last Codex rows it has, then
    refreshes those rows in the background. A change tells the page to ask again.
    Codex supplies the name or preview, the exact working folder and the update time.
    Its list gives no message count. File events in the sessions and archive directories
    and on the session index also refresh the list. Only the mapping is saved by cockpit.
  - *History.* Read up to 25 complete turns per request, newest first, and show them
    oldest first. A number scoped to the chat stands for each opaque cursor. These
    numbers expire on restart or eviction. The current turn belongs to socket replay.
    If the boundary changes during a read, the daemon reads again. Saved items and
    live notifications use the same translation. Live reasoning timestamps are on the
    two notifications, saved timestamps on the item.
  - *Controls.* The model list and usage windows load independently of Claude. Choices
    are remembered per chat, with separate last choices for each agent. The daemon checks
    explicit choices against the efforts of the selected Codex model.
  - *Questions.* Only the listening turn receives the request. The daemon keeps the server
    request id private and sends the first valid answer once. The card closes on
    `serverRequest/resolved`. A turn ending also withdraws any unanswered questions.
    Secret input requests are refused since chat answers are plain text.
  - *Waiting messages.* The daemon holds the messages until the turn succeeds, then
    sends them together in the next turn. Edit and Remove withdraw them locally.
    Send now uses `turn/steer` with the expected turn id. A refusal leaves the message
    waiting. Stopping or failing the turn returns unread messages to the sender.
  - *Side questions.* Only a separate ephemeral `thread/fork` can take the question.
    It runs read-only, with approvals off. Closing the request interrupts the fork,
    and the daemon unsubscribes when done. No chat id is assigned to it.
  - *Subagents.* Handle both `collabAgentToolCall` and the `subAgentActivity` reports
    in Codex 0.180.0. The latter name the child by the last component of `agentPath`.
    The activity kind controls membership in the working list. Even an `item/completed`
    notification can announce a child starting work. A child can register descendants
    on the same stream. If their turn began before registration, look up the current
    turn id before steering, interrupting or matching a question. Child replies stay
    on the child's thread. After the working list empties, transcript links still
    open those threads. Verify their ancestry against the root chat on every read.
  - *Review.* The button in the Source control header opens a dialog that defaults
    to the other agent where available. Check the source
    folder, trust and Git target again on submit. A branch must exist, and a commit
    is resolved to a full id. A clean checkout can still be reviewed against a branch
    or at a commit. Open a fresh chat after startup succeeds. Codex runs a read-only
    inline review with the selected target, or custom instructions containing both
    target and focus. Claude gets a scoped `/code-review` in plan mode. Earlier messages
    and the draft stay with the original chat.
  - *Open elsewhere.* Codex locks `~/.codex/thread-writer-locks/<thread>.lock` while a chat
    is open. `F_GETLK` tells that without taking the lock. Our own server locks its chats too,
    so the ones it has loaded are left out. Whether Codex works there is in the log of
    the chat: `task_started` without a `task_complete` or `turn_aborted` after it. The page then blocks the prompt box and follows
    the chat, as with Claude.
  - *Deleting* uses `thread/archive` after confirmation. Codex can undo it.

- **Auth**: a bearer token is required everywhere except `/api/health`, the static UI and
  files with a ticket (see *Files*), on loopback too (any local web page can reach
  loopback). The daemon refuses to start with a missing, placeholder or under-32-character
  token, or a non-private bind address.
  Constant-time comparison. WebSockets authenticate through the subprotocol.
- **Sign-in links** (`signin.rs`): any web page can link to `#token=...`. The token leaves the
  address at once and is taken silently only if none is saved; otherwise the UI asks before
  it replaces the saved one. A link cannot pass a daemon address.
- **Runs outlive sockets.** A phone dropping off must not kill a prompt. One run per
  session; a second prompt is rejected with `error`. Each run keeps its frames for replay.
- **Terminals outlive sockets** too: iPadOS suspends the home screen app, and with it the
  WebSocket, whenever the user leaves it. The daemon owns each terminal under a random id.
  - *Ending*: only an explicit `close`, the shell's exit, daemon shutdown, or
    `COCKPIT_TERMINAL_KEEP_MINUTES` without a client (one timer, armed only then). An exit
    is kept, for as long, until a client has confirmed it by closing the socket. The daemon
    does not close first: WebKit drops messages that a close frame overtakes.
  - *Output* always drains into a 256 KB ring, and clients read from there. So nothing ever
    blocks on a client, and one that falls behind the ring gets a fresh replay instead of
    a queue. A small scanner follows the bytes that leave the ring: a replay then starts
    outside any character or escape sequence, after restoring modes such as the alternate
    screen.
  - *Reattaching*: the page resets xterm in-band (`ESC c`), as earlier output may still be
    waiting to be parsed. Until the replay is parsed it drops what looks like xterm's own
    answers to queries, but not typing. The daemon changes the size twice if it would stay
    the same, since `less` and others redraw only for a real change.
  - *One client*: a page gives itself a name (`&client=`) and gets a terminal that is in use
    under another name only with `&take=true`, which it sends when the user asks for that.
    Its own dead connection does not stand in its way. The one that loses a terminal is told,
    and does not reconnect by itself. A client without a name always takes over.
  - *The ids* are kept in `localStorage`, as iPadOS drops `sessionStorage` with a discarded
    app. They are never logged and give no access without the token.
  - *The list* (`GET /api/terminals`) leaves out exits. `TerminalsChanged` says when to fetch
    it again, which the UI does only while its drawer is there. It names the program that a
    shell waits for, but not its arguments, which may hold secrets. The daemon looks once,
    0.4 s after output, as programs start and end with some; there is no timer without it.
  - *Long commands* (`terminal/busy.rs`): when the shell has the terminal to itself again after
    30 s or more, all devices get a notification and the journal an entry, unless a page shows
    that terminal (`TerminalControl::Watching`). It says "finished", as the shell does not tell
    how it ended. Several in a row count as one, named by the longest. After
    one was told, something has to be typed there before the next is, so that a loop that runs
    by itself tells it once. What is put aside with
    Ctrl-Z has not ended. Shells, editors, agents, `ssh`, pagers and the like are on a short
    list and never count. `python` and `node` do, as they run scripts too and arguments are not read.
    Saved commands of the Run page have no shell that waits, so they are not told either.
  - The switch (`/api/journal/notices`) is in the settings below the one for notifications. It
    counts for all devices, as the daemon decides what it sends. Off, the journal still has them.
- **Terminal tabs** (`tabs.rs`): the drawer shows the terminals of the folder on screen, and
  those of others that were opened here from the list. After a reload the drawer is hidden.
  - *Free terminals* are taken only while somebody is using the page: when the
    drawer opens, and when another folder is chosen. Otherwise a Mac left open would take
    those of an iPad each time that sleeps.
  - *Hidden tabs* keep their xterm and connection, also while another folder is on screen, so
    nothing is lost and the 30 minutes without a client do not begin. Out of sight xterm only
    parses. Eight tabs with 5,000 full lines of 116 columns took 57 MB in Chromium. Trimming
    hidden ones would lose their scroll position.
  - *Sizes*: a hidden terminal keeps its size, so that programs in it do not redraw all the
    time. Back in sight it is fitted two frames later: xterm learns its height only when it
    draws again, and one resized before that never scrolls to its last lines.
  - *Shortcuts*: Ctrl+Shift with `` ` ``, `[` and `]`. xterm sends nothing for them, and
    browsers do not use them.
- **Terminal keys for touch** (`keyrow.rs`): hidden while a hardware keyboard is in use, which
  shows in keys that have a `code` and in the slim iPadOS panel. An on-screen keyboard brings
  them back. A choice made with the button in the terminal's header wins, until a second tap
  makes it automatic again. Both are remembered per device.
  On an iPad no text field asks for suggestions, or iPadOS floats a panel with words over the
  page. It reads this as a field gets the focus, so it cannot wait until a hardware keyboard is
  noticed. A phone keeps them for its on-screen keyboard. This is done for all fields in one place.
- **No duplicate output**: while a run is active, `/history` stops at the transcript length
  recorded when the run started; the socket replays the rest. See `HistoryPage`.
- **Open elsewhere**: sessions held by another live Claude process are flagged, and prompts
  to them are rejected by the daemon.
- **Open folders** (`opened.rs`, `folders.json`): only folders the user has opened can be
  used, for prompts, terminals, chats and history alike. Every name goes through
  `OpenFolders::resolve`, and `permit` decides what can be opened: any directory below the
  home directory except hidden ones and `~/Library`, after resolving symlinks. Both are
  checked again at each use, so a folder replaced by a symlink stops working. The list is
  empty at first, and all devices share it.
  - *Names*, not paths, address a folder on the wire. A second folder called the same gets
    its parent added. Closed folders keep their name, so an old link cannot lead to another
    folder; for the same reason a name in `WATCH_ROOT` is not given to a folder elsewhere.
  - *Closing* only takes a folder off the list. Runs and terminals in it go on.
  - *Pinned* folders are at the top, in the order in which they were pinned, so Command with a
    number keeps leading to the same one. Closing a folder also unpins it.
- **Cloning** (`changes/clone.rs`, `POST /api/clone`) puts a repository into `WATCH_ROOT` and
  opens it. Only addresses of other machines are taken, and nothing that git reads as an option
  or a helper. An existing folder is never touched. It goes on when the page goes away, and says
  nothing about trust, so the first prompt still asks.
- **Renaming a chat** (`PUT /api/sessions/{id}/title`) adds the `custom-title` line that `/rename`
  of the CLI writes, so the name shows there as well. Possible at any time, as it is a single
  write at the end of the file. The time of the file stays, and so the place in the list.
- **Deleting a chat** (`DELETE /api/sessions/{id}`) moves its transcript, and the directory
  beside it, to the Trash. Not while it runs or is open in Claude Code elsewhere.
  - *Watching* covers the parents of the open folders. The watcher starts anew when these
    change, which can drop events, so clients are then told to fetch everything (`Lagged`).
- **Flags** (`flags.rs`, `flags.json`) mark chats whose run has ended, like unread messages:
  each run raises one, also if the chat is on screen, as nobody may be looking. It goes down
  everywhere once the user opens the chat, or presses or types in it (`Viewing` on the events
  socket). A page that returns to the chat by itself does not count. A run cut off by a
  stopping daemon counts as failed. Runs that the user stopped or that wrote no transcript
  show no flag, nor do Claude processes elsewhere.
- **The journal** (`journal.rs`, `journal.json`) keeps what is worth knowing later: runs that
  ended by themselves, chats that began to wait and when they were answered, steps of Brain
  tasks, scheduled prompts, long commands in terminals, and updates. 400 entries, 14 days, and
  8 of each chat, step, scheduled prompt or terminal, so that a busy one does not push out the rest.
  - *Privacy*: names and titles only. A title that is the beginning of a prompt is not saved,
    but looked up when somebody asks.
  - `GET /api/journal?since=<ms>` has the newest first, for folders that are open. `needs_you`
    is worked out then: the question is still open, the flag still up, the step still waits.
  - It hears of questions by a channel of its own. A receiver of `AppState::events` counts as a
    page that could answer, and then the hook of a terminal would wait for nobody.
- **While you were away** (`away.rs`): a visible page writes down the time every 15 s
  (`cockpit.last-seen`, per device). If that is 10 minutes old when the page is in sight again,
  it was away, however that came about. The summary waits until no dialog is open and nobody
  has typed for 3 s, and never takes the focus. Not dismissed, it comes back after a reload
  for 10 minutes. If there was no time to show it, the next one begins where it did. Several runs of a chat are one row, about the last. The palette has the last
  24 hours as "Recent activity".
- **The running creature** is one strip of poses, moved by a `steps()` animation of
  `transform`, so the browser neither lays out nor paints for it.
- **Folder trust**: `claude -p` skips the CLI's workspace trust dialog, so a cloned repo's
  hooks would run on the first prompt. The daemon refuses prompts in a folder until Claude
  Code itself has recorded trust for that exact path (`.claude.json`, only ever read), or the
  user confirms it here (`POST /api/folders/{name}/trust`, kept in `trusted.json`). A trusted
  parent does not count.
- **Connection limits** (`server.rs`): 20 s to send request headers, 5 min without write
  progress, and at most 64 connections that have not shown the token, so that nobody can use
  up the daemon's file descriptors.
- **Permissions** follow the user's own Claude settings; `CLAUDE_PERMISSION_MODE` overrides.
  What Claude Code would ask about is asked here, see the next point.
- **Questions** (`questions.rs`): with `--permission-prompt-tool stdio` the CLI writes a
  `control_request` (`can_use_tool`) and waits, without a limit, for a `control_response`. It
  does so in every permission mode for what it holds to be dangerous, such as some `rm -rf`.
  `AskUserQuestion` (allowed with `answers` by question text, several labels joined with
  `, `) and `ExitPlanMode` come the same way, whatever the mode. A subagent's request has
  `agent_id`, the id of its task. SIGINT makes the CLI send `control_cancel_request`. After
  an approved plan the CLI goes on in the mode `default`, so it may ask more often.
  - *Only an answer allows.* The task of the run writes it, so there is one per question, and
    the first counts. It sends back the input as the CLI wrote it, never one from a client.
    The end of the run, for whatever reason, withdraws what is open.
  - *A no with words* uses the CLI's own sentence around them. With any other, Claude takes
    the words for tool output and does not follow them (haiku: 0 of 8, against 4 of 4).
  - An open question keeps the input open, also beyond the 15 min of silence.
  - *The card* shows all that would run: also fields such as `run_in_background`, invisible
    characters as `[U+202E]`, and a note if it scrolls or was cut (beyond 1 MB). It never
    takes the focus, and its buttons rest for 0.7 s, as it can come up under a finger.
- **Questions of sessions elsewhere** (`outside.rs`) come through a `PermissionRequest` hook,
  `cockpit hooks ask` (`hook.rs`), and use the same card. They are `run_id` 0 frames, as
  they belong to no run.
  - *Opt-in*: only `cockpit hooks install` adds the hook to Claude Code's settings, and
    `uninstall` removes it; both have `--dry-run`. The change is cut into the text, so that the
    rest stays to the byte, checked against the parsed settings, and swapped in after a copy
    has been made. What it cannot read, it leaves alone.
  - *The hook never decides.* It prints only what came whole from the daemon, and always exits
    0. The daemon sends the head of its response at once and the decision as the body, so a
    dead daemon costs nothing and one that hangs 2 s.
  - *The token* is read from the env file of the daemon, never from the environment, which
    belongs to the project of the session, and only goes to a loopback address. It is neither in
    the settings nor in the arguments.
  - *How long it waits*: 12 hours where the dialog is there as well. Where the hook is in the
    way of it (a subagent in a terminal) 20 s, where nothing else asks (the editor with
    `bypassPermissions`) 10 minutes, and in both cases only if a page is connected.
  - *Answered there*: the hook ends (no), the session is no longer `waiting`, the call has a
    result, or the process is gone. The daemon looks twice a second, only while a question is
    open. If the session still waits 3 s after an answer from here, the chat says so.
  - *Not twice*: sessions with a run of the daemon and all `claude -p` are left out, and so are
    chats that no folder here lists.
- **Rendered Markdown is untrusted** and shares a page with a shell: no raw HTML, only
  http/https/mailto links, and a strict CSP. xterm.js is vendored, with no CDN.
- **Cloud mode transport**: an https page cannot call `http://100.x.y.z` (mixed content), so
  the daemon stays on loopback and `tailscale serve` provides https/wss at
  `https://<mac>.<tailnet>.ts.net`. The UI keeps a configurable daemon URL.
- **Model, effort and plan mode** go with each prompt. `/api/options` offers aliases, which
  the installed CLI resolves, so the UI never guesses a version from one. It names the model
  that wrote the last reply. A run names its model before it has answered, so the UI waits
  for the first context report, or for the transcript.
- **Long chats** are rendered in groups of about 50 entries (`chunks.rs`), as Safari lays out
  thousands of siblings slowly. Groups out of view are skipped (`content-visibility`), but
  only once their height is known. On every entry instead, it makes typing slow in Safari.
- **What is at work** is not taken from the pages of the history, which may not reach back
  far enough. The daemon sends the whole list (`working`) to each chat socket: from our run
  itself, else from the transcript as a whole, which is read once and then only where it
  grows, and only while a live process holds the session. The files above tell which agents
  of a workflow are at work; only the end of an agent's transcript is read. File events of
  the session trigger it, at most twice a second and only for sessions that somebody
  watches. Agents that other subagents start are listed for our own runs only.
- **Chime**: the UI rings only on `run_finished` and `question_asked` from `/ws/events`, which
  the daemon sends once each and never replays. Chat frames are replayed, so they must not ring.
- **Images in prompts** are uploaded first, to `uploads/` in the state directory, and go away
  after 7 days or beyond 500 MB in total (checked at the start and at each upload). The
  prompt ends with a `<cockpit_images>` block of `@"path"` mentions: the CLI itself then
  attaches the pictures, without a tool call or a permission, and Claude knows the paths.
  `--add-dir` lets it open them later in the chat too. The history turns the block back into
  image ids, so no path reaches the UI. The UI draws them from `data:` URLs, which the CSP
  allows, since an `<img>` cannot send the token.
- **Files** (`files.rs`) reach everything in the home folder, hidden or not, but not what a link
  leads to outside of it. Each path is resolved at each use, for something new its parent, and
  opened through `safe_fs`, which asks the kernel to reject links in every path component
  at open time.
  - *Closed*: `~/.cockpit`, the state directory, the env file and the credentials of the CLI, by
    inode, so that no other spelling, link or hard link helps. The terminal can still read them.
  - *Never replaced*: uploads, renames and moves use `RENAME_EXCL`. A copy is a clone of APFS,
    which takes no time or space, and gets a free name. An upload is a hidden temporary
    file beside its place until it is whole (2 GB at most, 30 s without data end it).
  - *Trash*: `NSFileManager.trashItemAtURL`, which notes where a file was, so that the Finder can
    put it back. With a `HOME` that is not the user's own, as in tests, it is a folder in there.
    Nothing is deleted for good. The folders of macOS, open projects, cockpit's and Claude
    Code's, and those above them, can neither go there nor get another name.
  - *Tickets* (`files/serve.rs`): `<video>` and downloads cannot send the token, so the page asks
    for `/files/<random id>`, which is good for that one path for 10 minutes. The page renews it
    while it shows the file, for which it needs the token. This way nothing large goes through
    the memory of the page, and seeking works through `Range`.
  - *Nothing runs in the app's origin*: only what begins like a PNG, JPEG, GIF, WebP, MP4, MOV,
    M4A or MP3 gets its media type. The rest, SVG and PDF too, is an attachment of
    `application/octet-stream`. Text comes as JSON (the first 512 KB) and is escaped or goes
    through the Markdown renderer.
  - *Pages*: an HTML file shows as one, with a switch to its source. A ticket asked for with `page`
    sends it as `text/html` under a policy with `sandbox` and without `allow-same-origin`, so its
    scripts run in an origin of their own wherever it is opened: they have no token and can read
    nothing of the app or the daemon. They may load from `https:`, as reports take charts and
    fonts from there. A ticket is for one file, so pictures or styles in files beside it do not load, and
    there is no `localStorage`. A small script at the end opens links to other sites in a tab.
    `publish.sh` allows the frame of the daemon in the policy of the server.
  - *Temporary folders*: agents leave many reports in `/private/tmp`, so documents there (by their
    ending, `protocol::is_document`) can be read (`Area::readable`), but nothing else but pictures.
    One that a chat names without its folder is looked for as pictures are.
  - *Diagrams and PDF*: `assets/viewer.js` draws both. It loads the vendored Mermaid and pdf.js with
    the first of them. Mermaid runs with `securityLevel: strict`, and its result is only used as the
    address of a picture, in which nothing can run. PDF files are taken apart in a worker with a
    policy of its own, and only pages near the screen have a canvas, as Safari gives them little
    memory. The daemon still sends PDF as bytes to be saved.
  - *Editing*: `vendor/codemirror` is loaded with the first tap on Edit. The daemon gives the exact
    text with a hash of the bytes as its version, and saves only over that version: the new file is
    written beside the old one, with its mode, group, access list and extended attributes, and the
    two change places. If the one that comes out is not the known version, they change back, so not
    even a change at the same moment is lost. Unsaved text is a draft in `localStorage`, or only in
    the page if it is too long for that.
  - *Workbooks*: `files/sheets.rs` reads `.xlsx` cell by cell up to fixed limits, never into a grid
    of the size that the file states, which could take all memory. Values only, without formats.
  - *Markdown files*: a picture beside the file gets a ticket, or for SVG a `data:` address. HTML in
    them gives its pictures and text and nothing else.
  - *Privacy settings of macOS*: Documents and the like answer `EPERM` until the user has
    allowed them, and calls hang while macOS asks. So they get 12 s and 8 threads at most, and
    the message says where to allow it.
    macOS remembers what was allowed by the signature of the program, and a build without one
    is a new program each time. So the installer (`deploy/sign.sh`) signs with a certificate that
    it makes once, in a keychain of its own in `~/.cockpit/signing`, trusted for nothing else.
  - *The Finder* is a window that floats over the page, which can be used behind it: sidebar,
    icons, list and columns, path bar, selection, keys and context menu work as on the Mac. It
    starts in the project on screen, or where it was last with that project. Choosing a chat, a
    file or the terminal leaves it open; uploads go on without it. Hidden files show, dimmed,
    unless they were turned off on this device.
    - Red closes it, yellow puts it away with its selection, open folders and search, as the
      button in the top bar does, and green or a double click on the bar toggles full size.
    - `files/window.rs` moves and sizes it. What is remembered on this device is where the user
      has put it; `Frame::fit` makes that fit the page at any moment, so it comes back when the
      page grows again. It is above the panels and below dialogs and what comes out over the page.
    - Its layout follows its own width by container queries, not that of the page. On phones it
      has the whole screen, and goes away when another chat or the terminal is wanted.
    - On a phone it looks as the Files app there: places in a row to swipe, high rows with a
      button for the menu, which comes from the bottom, and list or icons but no columns. Back
      goes to the folder around this one.
    - `Escape` counts for it only with the focus inside, and then before everything else.
    - Folders are listed once each by path (`listings`), and again after a change or when one
      goes there. Nothing is polled, and nothing loads while the window is closed.
    - The mouse and fingers are handled in one place (`files/finder.rs`), which finds the file by
      `data-path` and where a drop goes by `data-into`. A finger opens with a tap, and gets the
      menu by resting for half a second, as Safari sends no `contextmenu` for that. Files can
      only be dragged with a mouse or trackpad, since iPadOS starts a drag by resting as well.
    - The keys count only with the focus in the window and outside of fields. What `Cmd+C` takes
      stays in the page and does not touch the clipboard.
    - `Files::open_alone` shows one file over the chat, without the Finder. It is closed by what
      takes its place: a chat, a diff or the terminal.
- **Quick prompts** live in the daemon (`prompts.json`, 0600), as all devices share them.
  A `PUT` names the `revision` it is based on and gets 409 if another device was faster. The
  UI then applies the same change to the new list, unless the other device changed that very
  prompt: then it shows both versions. Recent prompts do not count as a revision. The text
  is never logged. The row is absent with a daemon that lacks the route.
  - *A click sends it at once*, or queues it during a run, and leaves what is in the box alone.
    If nothing can be sent now, or only its start is known, it goes into the box instead.
- **Two agents** (`agent.rs`, `agents.css`): each has a mark in its own colour, shown wherever a chat is.
  The folder on screen lists its chats below it; phones keep the list in the top bar. The prompt box names the agent, model and effort of the next prompt, from the same
  `Setup` as the panel. The panel shows the limits of the agent of the chat first, and leaves out what is
  empty or not known.
- **Scheduled prompts** (`schedule.rs`, `cron.rs`, `jobs.json`, 0600) are sent by the daemon, so
  no page has to be open. The clock above the globe lists them. A job goes to one chat, or to a new one each time.
  - *Agent.* A job saves the agent to use for a new chat. Old jobs default to Claude.
    A job for an existing chat must agree with its saved agent and folder.
  - *When*: once, or by a cron line in the time zone of the Mac. The form writes the usual lines.
  - *Never twice*: a job is moved on and saved before it is sent. Dying in between loses one.
  - *Missed*, as the Mac slept or the daemon was off: sent once afterwards, however many times it
    was due. Timers stand still during sleep, so the clock is looked at every 20 s, and only
    while something is scheduled.
  - *Busy*: a prompt for a chat at work is queued there. A repeating one is left out instead, also
    if its last new chat is still at work, or slow ones would pile up.
  - It has no rights of its own: the folder must be open and trusted when the time comes.
- **Waking the Mac** (`wake.rs`, `wake.json`, 0600) for the five soonest scheduled prompts, each
  2 minutes ahead, by `pmset schedule wake`, which only root can use.
  - *Opt-in*: the user runs `sudo cockpit wake install` once, which the page shows with the real
    path. It writes `/etc/sudoers.d/cockpit-wake`: no password for `/usr/bin/pmset`, for this
    user, with arguments that fit one regular expression, so only to set and cancel wake times of
    the owner `cockpit`. `visudo` checks the file before a rename puts it in place. It does not
    look into regular expressions, so a test does. `wake uninstall` removes the file.
  - *Whether it is allowed* is what `sudo -n -l` says of such a command, if the file is there:
    without it, the answer can be yes for what takes a password. The daemon looks when the list
    of scheduled prompts opens, else at most every 15 minutes, and only if it has a use for it.
  - *Set and cancelled* only where the wanted times differ from those in `wake.json`. A time is
    noted there before it is set, so one that a crash left in doubt is cancelled and set anew.
  - *Staying awake* needs no permission: `caffeinate`, apart from the user's own choice, while a
    prompt is due within 5 minutes or one is at work, but not below 15% on battery. A time that
    is this near gets no wake time, so a cron line for every few minutes sets none, and keeps the
    Mac awake.
  - *Limits*: a closed lid can win, and after a restart of the Mac nothing runs until somebody
    has logged in.
  - A daemon with another `HOME` than the user's own, as in tests, never uses the real `sudo`.
- **On a phone** cockpit is for upright use: held sideways it only asks to be turned (end of
  `app.css`), as iOS lets no page hold the rotation. The prompt box has a button that closes the
  keyboard, and light and dark is in the strip of the left panel.
- **The page never scrolls** (`overflow: clip` on `body`), as panels wait below the screen. The
  Finder takes the focus with `preventScroll`, and `fit_to_keyboard` undoes what iOS moves.
- **The space bar** leads to the end of the prompt box from anywhere on the page, but not from a
  field, a file, the Finder, a dialog, the screen of the Mac or a button reached with Tab.
- **Command, Control or Option with 1 to 9** leads to the folder at that place of the list, also from a field.
  **Command with W** closes what is in front: a dialog, the Finder, a file or a diff, else the
  folder. It is always caught, as the browser would close the page, where it lets the page.
- **Mentions** (`mentions.rs`, and `mention.rs` in the UI): `@` in the prompt box lists files
  and folders of the project. The text is sent as it is, also during a run, see above.
  - *The list* is what `git ls-files` tracks or would add, else that of a walk that skips hidden
    folders, `node_modules` and `target`. Git gets no `GIT_*` variables and may run nothing
    that the repository configures. A list has at most 200,000 paths and 16 MB, takes 3 s
    at most, and is kept for 8 s. Only matches that are shown are checked: they must exist and
    lead to a place inside the project. Names with a quote cannot be mentioned.
  - *Enter* takes a row, and sends as ever when the list is closed. After a folder has
    been taken no row is chosen, so Enter ends the mention there. Escape closes the list
    until the next `@`. What is pasted, deleted or undone does not open it.
  - Paths are put in with `execCommand`, as undo does not survive a change of the value.
- **Side questions** (`/btw`, which `claude -p` itself does not offer) go to a fork that is
  never saved: `--resume <id> --fork-session --no-session-persistence --tools ""`, without MCP
  servers and hooks, with the chat's last model and low effort. This only reads the
  transcript, so it is allowed during a run, also with a tool call unanswered, and while the
  chat is open elsewhere. The fork sees such a call as interrupted, hence the note in its
  prompt. It gets a live session file, under an id of its own, which the daemon leaves out by
  process group. The question ends with its HTTP request. Without the tools the prompt cache
  of the chat does not apply, so a question about a long chat costs its whole context.
  - *The section* (`btw.rs` in the UI) stands in place of the side panel, or over the page
    where there is no room beside the chat. It leaves `panel_open` alone, so the panel comes
    back as it was. It belongs to one chat and is out of sight in others.
  - *The thread* of each chat lives only in the page. A follow-up sends it along (`earlier`),
    without what failed or was stopped, and the daemon puts the latest 64 KB of it into the
    prompt. An answer goes to the thread that asked, whatever is on screen by then.
- **Messages during a run** go to the CLI's input, which stays open while Claude works or a
  subagent or workflow runs. The task of the run both writes and closes it, so a message is
  either written before or refused, and then the UI keeps the text. Commands in the
  background keep it open too: without it the CLI stops them after a while, and *Send now*
  would end them with the run. As they may never end, it is closed after 15 min of silence
  between turns.
  - *For a subagent*: Claude passes them on with `SendMessage`. The template around the text
    (`messages.rs`) has a tag with a random id, and the history removes exactly that.
  - *Unread* ones are listed in `Waiting`. What is still there when the run ends was not
    read, and the device that sent it puts it back into the prompt box. If the page is gone by
    then, so is the text.
  - *Too late for the run*: once the input is closed, messages are held and start the next run
    as soon as this one ends, whose end then is no news. After a failure or a stop they go
    back to the prompt box. A subagent cannot get any then. *Send now* ends the run.
  - *Edit and Remove* take a message back with `cancel_async_message`. Until the CLI confirms
    that, Claude may read it, so nothing is put back or sent again before. All clients see it
    go; only the one that pressed Edit gets the text.
  - *Send now* takes it back and sends it with `priority: "now"` and a new id, as the CLI
    ignores one that it has seen. What Claude waits for moves to the background, and what was
    moved keeps the input open. An interrupt
    would stop its subagents.
- **Notifications** (Web Push, `push.rs`) are sent at the same event as `run_finished`, except
  for stopped runs. A run never waits for them, and a failed one is not repeated.
  - *Crates*: `ring` has all of the cryptography (P-256, HKDF, AES-GCM, ECDSA) in one crate,
    and `hyper-tls` adds macOS's own TLS to the hyper that is there already, whose
    client follows no redirects. `web-push` would bring OpenSSL and a second HTTP client.
  - *Endpoints* are secret addresses that a client hands in, so only https at the known push
    services is accepted, and logs name just the host.
  - *Devices* (`push.json`) belong to the token, by its hash: a new token cuts off a lost
    device. The page subscribes again whenever it loads, as either side can lose the
    subscription. The key (`push-key.json`) is made on first use.
  - *Contact*: the first https origin in `ALLOWED_ORIGIN` is the VAPID `sub`. Without one the
    claim is left out, which the standard allows but a push service may refuse.
  - *The service worker* (`sw.js`) has no fetch handler and caches nothing. While a cockpit
    window has the focus it shows nothing, as the page rings; Apple's subscriptions end if a
    push shows nothing, so there it shows a silent notification. The page's policy lets it
    load through `script-src`; its own allows only the icon.
  - It opens chats on its own origin, so it works the same for the hosted page. A terminal is
    opened by its number: `/?terminal=2#/app`, which the page takes out of the address.
- **Storage** (`storage.rs`, `storage/`), a block on the Mac page, also on the server.
  - *Endpoints*: `GET /api/storage` answers at once with the last measurement,
    `POST /api/storage/measure` starts one, `POST /api/storage/clear` `{ids}` deletes and
    answers with what was freed and what was refused and why. `StorageChanged` says when to ask
    again. The measurement is in memory only, so a restart forgets it.
  - *Build files* are looked for below the open folders and `WATCH_ROOT`, 8 levels deep, never in
    `node_modules`, `.git` or one that was found, nor in hidden folders and `Library` right in the
    home folder. A target folder is known by cargo's tag (which other tools write too, so it
    has to name cargo) or its `.rustc_info.json`, `.next` and `.turbo` by what is in them and the
    project beside them. Of a target folder only what has a lock of cargo in it goes
    (`.cargo-lock`, `.cargo-build-lock` or `.cargo-artifact-lock`), as people keep files of their
    own there. So `target/doc` and the like stay. The locks are deleted last, so that the rest
    is still recognised when clearing ends early.
  - *Download caches* are fixed paths below the home folder: npm, Yarn, pnpm, pip, uv and
    Homebrew. Caches moved elsewhere by a setting are not found.
  - *Measuring* runs on a thread of its own at low priority, for 10 minutes or 30 million
    files at most, and ends with the daemon. Opening the page starts one only if the last is
    older than 6 hours (`STORAGE_FRESH_MS`). A file with several names counts once, and not at
    all if one of them is outside, as clearing would not free it.
  - *Clearing* takes only ids of the last measurement. Each item is opened anew by descriptor,
    with no link in any part of its path, and has to be inside the home folder, on its disk and
    still recognised. Deleting goes from folder to folder by descriptor and removes a link as a
    link. What is on another disk or below 40 levels stays, and is said.
  - *In use* means: a chat, Brain step or terminal program of cockpit at work in the project, a
    process of this user that works in it, was started from the item or has a file open in it,
    or the tool that fills the cache. A shell at its prompt does not count. The system is asked
    right before, with an answer at most 1 s old. If it cannot be asked, nothing goes. Cargo's
    locks are held while its folder is deleted, so a build that starts waits and then begins
    afresh. Next.js and Turborepo are not held back.
  - *An update* of cockpit keeps the target folders of its checkout from the start of the build
    until it is installed, and none can be started while something is cleared.
  - *Low space* is below 10% or 15 GB (`LOW_SPACE_*`), looked at every 5 minutes. One push is sent,
    and the next only after 2 points and 5 GB more than that were free meanwhile.
    `push.storage.json` remembers it across restarts.
- **The Mac itself** (`mac.rs`), behind one button in the header.
  - *Keep awake* is `caffeinate -i -w <pid of the daemon>`: `-s` would not hold on battery, and
    with `-w` it ends however the daemon ends. The choice is in `awake.json`, so it goes on
    after a restart. Only while it is on, the daemon looks once a minute at the clock, as timers
    stand still while the Mac sleeps, and at the battery: below 15% on battery it turns itself
    off. The page says that a closed lid wins. `AwakeChanged` tells all devices to ask again.
  - *Status and processes* are read on request, every 5 s while the section is open and in
    sight. Names come from the kernel and never from `ps`, where a process can put its
    arguments. Apps that listen are left out unless they were started in a project.
  - *Temperature* comes from sensors that Apple does not document. It needs no root. That of the
    processor is the average of its cores, `Tp..` and `Te..` of the SMC (`mac/smc.rs`), with the
    hottest beside it. The `PMU tdie` sensors of IOKit (`mac/heat.rs`) stand in where the SMC has
    no such names: on an M4 Pro at work they were 20 degrees below the average and 50 below the
    hottest. The average counts as hot from 80 degrees and as very hot from 95.
  - *Stopping* is decided here: never the daemon, its ancestors, its descendants and their
    process groups, other users' processes, those of macOS, or Tailscale, which the page itself
    needs. One process is named by pid and start, checked again right before the signal.
    SIGKILL is refused for one that was not asked to end first.
  - *Clipboard*: only on a press, text up to 1 MB, never logged or stored. The types on it are
    looked at first, and what is marked `org.nspasteboard.ConcealedType` stays on the Mac; a
    count shows whether something else came in between. An app that does not mark its secrets
    is not noticed. `pbcopy` and `pbpaste` get a UTF-8 locale, which launchd may lack. Safari
    takes a clipboard item only during the tap, so it gets a promise of the text.
  - *Tests* put fakes of these tools first on `PATH`. Headless browsers use the real clipboard
    of the Mac, so replace `navigator.clipboard` in them.
- **The screen of the Mac** (`screen.rs`, in the UI `screen.rs` and `assets/screen.js`) is macOS's
  own Screen Sharing in the page, so that a window that asks for a permission can be answered from
  afar. Nothing else can press Allow there: macOS takes no such click from a program.
  - *The daemon only passes bytes* between `/ws/screen` and `127.0.0.1:5900`, a fixed address
    (`SCREEN_ADDR` is for tests, and loopback only). noVNC in the page speaks the protocol and signs
    in with a user of the Mac: security type 30, which encrypts name and password (Diffie-Hellman,
    MD5, AES) before they leave the page. So the daemon cannot see, log or lose them. The token
    alone does not give the screen. Two devices at most; each side is read only as fast as the other
    takes it, and both end together. The close code says if Screen Sharing is off (4001) or
    taken (4002).
  - *noVNC* 1.7.0 is vendored unchanged and without its app, and loaded by `import()` only when
    somebody connects. That is `script-src 'self'`, so the policy stays as it is. Its AES needs
    `crypto.subtle`, hence https or loopback; elsewhere the page says so instead of asking for a
    password.
  - *The password* is cleared from the field at once and dropped after the sign-in, so a lost
    connection asks for it again. The device's password manager can fill it in. Only the user
    name is remembered.
  - *Fingers*: a tap is a click, two fingers scroll, a long press or the button is a right click.
    Zooming scales the picture in the page. Then one finger moves it, and it follows the mouse.
    The wrapper changes the events of noVNC's gestures before noVNC sees them.
  - *Keys* all go to the Mac while it is connected, whatever has the focus, so no shortcut of cockpit
    fires and only the button closes the screen. Cmd is sent as Alt and Option as Meta, as other
    clients do for Apple's server; this was not tried with the real one. The buttons for them hold for one key or click.
  - *Encodings*: Apple's server is said to offer ZRLE, Zlib and Hextile, which noVNC reads. They lose
    nothing, so the levels for quality matter only to other servers.
  - *The clipboard* is not passed on in either direction. There is a section for it.
  - *Limits*: after a restart of the Mac nothing answers until somebody has logged in there, as the
    daemon starts with the login. No sound. iPadOS keeps some keys for itself, such as Cmd+Tab:
    press ⌘ and then tab in the bar.
- **Light and dark**: `assets/theme.js` turns the choice on this device (`localStorage`), or
  else the system's, into `data-theme` on the root before the first paint, and again whenever
  either changes. A choice that storage does not take holds until the page is reloaded. Styles
  ask for that attribute, never for `prefers-color-scheme`. The script is inline, so its hash
  goes into the CSP like that of trunk's own.
- **What Claude is doing** (`activity.rs`, and `status.rs` in the UI) is a line at the end of
  the chat with a word and the time since the turn began.
  - *Runs of the daemon* send `activity` frames with the start of each turn, so the time is
    right after a reload and on every device. The word follows from that start too.
  - *Processes elsewhere* are followed per chat socket: the session file gives the status, and
    the transcript, of which only new lines are read, the start of the turn. The prompt is
    written a moment after the status, so the daemon waits up to 0.7 s for it, and then takes
    the time of the status (`/compact` writes none). If neither is known, no time is shown.
    After a crash no file changes, so while such a process is at work its pid is checked
    every 2 s.
  - The space for the line is always taken, so that nothing moves.
- **The left panel** (`left.rs`) is a strip of icons and one page: Chats, Explorer, Source
  control or Brain. Only the page on screen exists, so the others cost nothing, and none asks by the clock.
  - *Explorer* (`explorer.rs`) reads a folder when it is opened, and the open ones again after a
    run and a reconnect. It shows 200 rows of a folder until asked for more, as one of 5,000
    files is slow to lay out. The search is that of the mentions. A file opens over the chat.
    Letters and colours of changed files come from the changes that the page has anyway, and a
    folder has a dot for what is below it. The numbers of the lines are a column of their own,
    so that they are not copied with the text.
    The icons (`filetypes.rs`) are chosen by name alone, and are data URIs in
    `assets/filetypes.css`, taken once from Material Icon Theme (MIT). A test finds an icon
    without a picture and a picture without a use.
  - *Source control* follows VS Code: the branch, the message, one main button, the files, and the
    commits in a part of their own at the bottom. A diff opens over the chat. The button is Commit
    while there are changes, then Pull, Push or Publish branch (`changes/sync.rs`). What is needed
    now and then is in the menu at the top, whose dialogs are on the page all the time
    (`changes/menu.rs`, `Door`). GitHub is only asked when *Pull request* opens.
  - *Staged* is a choice of the page, by folder, and git's own index stays as it is. Without any,
    a commit takes all files but those that may hold secrets. It takes them as they are by then,
    not as they were when they were staged.
  - *Fast enough*: with 50,000 files, 300 of them changed, a page opens in about 60 ms, a
    folder of 5,000 in 40 ms and a diff in 170 ms. The changes are read in 270 ms.
- **Changes** (`changes.rs`, in the UI too): what differs from the last commit, Commit and
  Push, and branches. Only for open and trusted folders, as git runs filters and hooks that a repository brings.
  - *Comparing* uses a copy of the index, reset to the last commit, with the new files entered.
    So staged or not makes no difference, moved files are found, and the user's index is
    neither locked nor changed. The diffs are against that index, without naming the commit: with
    it git takes a second for one file in the first folders of a repository with 50,000 files. Reading runs without hooks, `fsmonitor`, external diffs and
    text converters. In a part of a larger repository only that part is listed.
  - *A commit* is made from such an index too, with just the chosen files, by a normal
    `git commit` with its hooks. Then only these files are entered into the user's index, so
    what is staged of others stays. Each file is sent with a fingerprint (its entry in the last
    commit, and inode, size and times on the disk), which is compared before and after staging.
    During a merge, rebase and the like nothing is committed, as it would lose the merge.
  - *A push* names one branch and its upstream, whatever `push.default` says, and only if the
    last commit is the one that was shown. ahead and behind are as of the last fetch. Without
    an upstream the button says *Publish branch*, and the daemon insists on `set_upstream`.
    *Commit and push* does not push if git had something to say about the commit.
  - *No questions*: `BatchMode` for ssh, and no prompt or askpass for git. The key agent works,
    as launchd passes `SSH_AUTH_SOCK` on, and so does the keychain helper. Credentials in
    addresses are removed from all that git says.
  - *The commits* are below the changes, 50 at a time, and read only while the page is on screen:
    again when the last commit, a branch, the upstream or the distance to it is another one. A commit
    has one line, with one of its labels, and unfolds to its message and files, compared with its first parent, and a file opens as a
    diff like any other. Its id must be hexadecimal, so it can be neither an option nor a name.
    A hollow dot is a commit that is not pushed, which is known of the first 50.
  - *The tree* (`graph.rs`) shows all branches, here and of remotes, by date but never a parent
    first, so lines only go down. The page works out the lanes from the parents. A branch keeps
    its lane and colour; the first colour is for the one that is checked out. In a part of a
    repository git rewrites the parents to the nearest commits of the list. `refs`, a digest of
    where all branches are, tells the page when to read it again.
  - *Branches* (`branches.rs`): switch, create, fetch and pull. Switching is a plain
    `git switch`, which keeps what is not committed or refuses. Pull only moves forward; with
    new commits on both sides it says so and leaves the merge to Claude. These compare the
    branch with the one shown, but not the last commit, as Claude may commit at any time.
  - *Never* amend, force, reset, discard or stash, so there are no buttons for that.
  - Once begun, commit and push go on without the client. It fetches the list when the folder or
    the section is opened, after a reconnect and after each run, never by the clock. If the
    list has changed by itself, Commit rests for a second.
- **Previews** (`previews.rs`) show dev sites of the Mac, such as localhost:3000, on other devices.
  - *An origin of their own*: served by cockpit itself, a dev site could read the token and drive
    a shell. So each gets an HTTPS port (8443 to 8450) through `tailscale serve --bg`, never
    `funnel`. Ports that are mentioned anywhere in Tailscale's configuration, or that a local
    process listens on, are skipped. An entry that turns out to be public is taken back.
  - *Only our own entries go*, with `serve --https=<port> --set-path=/ off`, and only while they
    still lead to the proxy that they were made for. `previews.json` has an entry before
    Tailscale does, so a crash leaves none behind: the daemon removes them when it starts, when
    it stops, after 12 hours and on demand. What fails is tried again at the next look.
  - *A proxy* (`previews/proxy.rs`), one listener on loopback for each, is needed in between.
    Tailscale passes on its own host name, which Vite and Next refuse as `Host` and `Origin`, so
    it puts in `localhost:<port>`, and the public address into redirects. That takes away the
    site's defence against other pages, so the proxy refuses other values of `Host` and `Origin`
    and what other sites embed. It passes on streams and WebSockets, and connects to one
    loopback port, never one of the daemon's.
  - *Who gets in*: any device in the tailnet reaches the port. A link from cockpit works once and
    sets a cookie (`__Host-`, `HttpOnly`, `SameSite=Lax`) with a name for each port, as cookies
    do not tell ports apart. The site never gets to see it. Every answer to the UI has new links,
    so that a plain `<a>` is ready before the tap; Safari blocks windows opened after a wait.
  - *Finding sites*: `lsof` names the listeners of the user, and those that were started in a
    folder in the home folder are asked with a request without `Host`, which most servers refuse
    before the site does any work. It is done only when the dialog opens, or comes back.
  - On the Mac itself, over loopback, the dialog links to localhost.
- **Idle cost**: no polling timers in the daemon, unless it keeps the Mac awake or something is
  scheduled; FSEvents drive updates.
- **The check for secrets** (`secrets.rs`, `cockpit check-commit`) looks at what is staged
  before a commit, and reports file, line and name, never a value.
  - What counts: new files that are env files (not templates), keys, keystores or sign-ins by
    name; keys and tokens in known forms in new lines; a random value given to something whose
    name calls it a secret; and values of the project's own env files that the last commit does
    not have, also those of the main working tree. Ports, modes, plain words, addresses on a
    chain and what is `PUBLIC` do not count. It errs in both directions.
  - Limits: 16 MB of diff, 1 MB of new lines per file, 20 s in all, 50 findings. Env files: 40 of
    at most 256 KB, 6 folders deep, not in `node_modules` and the like. Binary and larger files
    are left out, which is said.
  - In a merge, a cherry-pick or a rebase only what neither side has counts.
  - `POST …/changes/commit` and `…/changes/finish` answer 422 with `CommitStopped`. Its `seen`
    stands for these findings; sent back as `anyway`, it lets this commit through, and no other.
    Files that the user has confirmed by name (`allow_secrets`) are not asked about again.
  - Brain checks an index of its own before it stages anything, and never commits anyway, also
    not if the check fails. Everywhere else a check that fails gives a warning and lets go on.
  - Agents and terminals get `core.hooksPath` through `GIT_CONFIG_COUNT`, `_KEY_n` and `_VALUE_n`,
    so neither a repository nor the user's settings change. The folder, `source.git-hooks` in the state
    folder, is written at every start. It has all 17 hooks of a client, each of which hands on to
    the one that the repository would have run (`secrets/forward.sh`).
  - It is read only: lefthook, git-lfs and others install where git says that the hooks are, and
    would end up in every repository. They fail in there instead. `GIT_CONFIG_COUNT=0` before the
    command installs them.
  - Codex can be set to keep variables with `KEY` in their name from its commands
    (`shell_environment_policy`), and git then fails at every command, as half of the setting is
    missing. So its server gets the three also as `-c shell_environment_policy.set.…`. Seen with
    the real 0.180 through `command/exec`, without a prompt.
  - Not seen by the hook: `git commit --no-verify`, a `core.hooksPath` given with `git -c`, a
    merge without conflicts, and commits that a hook of the repository makes itself.
  - Names are shown, so what may be a piece of another value is never taken for one: the finding
    then says "a variable". A line may be 1 MB long, so nothing may go through its rest again from
    every match.

## Working rules for this repo

- Daemon builds use `target/`; UI builds use `CARGO_TARGET_DIR=target/ui`, so they can run
  at the same time. Use dev builds while iterating.
- Tests must not touch the real `~/.claude`, and must use a fake `claude` script instead of
  the real CLI, and `fake-tailscale.sh` instead of `tailscale`. Reading real transcripts to
  check performance is fine; print no content.
