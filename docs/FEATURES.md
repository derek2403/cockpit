# Task: what cockpit still lacks, for Claude and Codex

This is a brief for the coding agent that builds it. Read it whole, then the *Rules* and
*Where things are* in `docs/CODEX.md`, which hold here too, then `docs/DESIGN.md`.

## Goal

The features of the real Claude Code and Codex that help most in daily work, on Mac, iPad and
iPhone. Each works for **both agents** and looks the same for both, unless a step says otherwise.
Where an agent cannot do something, leave the control out instead of showing a dead one.

## Rules on top of those in CODEX.md

1. One step at a time, in this order. After each: say in plain words what is new and what to
   try, and wait for a go. The user tests by himself.
2. Never install or restart cockpit; say when a step is ready for it.
3. Look first at how Claude Code and Codex do it today: `claude --help`,
   <https://code.claude.com/docs/llms.txt>, and the schema that the installed
   `codex app-server` generates. Below, *open* marks what nobody has tried yet.
4. Real prompts cost the user's limits. Use the fake agents; ask before any real prompt.
5. No redesign, and the phone stays as it is apart from what a step adds. Touch targets are at
   least 40 px, nothing appears only on hover on a touch screen, light and dark both work.
6. Steps marked **sample first** change the look: show a picture and wait before building.

## There already, do not build again

Copy buttons on replies, code blocks, commands and output; `/btw`; queued messages; scheduled
prompts; plan mode; model and effort; review by the *other* agent; rename, delete and pinned
folders; context gauge and limits; Control or Command with 1 to 9 for folders.

## Steps

A tick marks implementation and testing with the fake agents. The project-specific
limits and decisions are in [DESIGN.md](DESIGN.md#everyday-chat-and-project-controls).
Browser checks used Chromium at desktop, tablet and phone widths. Live agent behaviour,
device push delivery, Safari and GitHub publishing still need a real-device check.

### 1. Copy the chat ✓

- *Copy chat* and *Save as Markdown* in the section *This chat* of the side panel.
- The whole chat, not only the loaded page: the daemon reads all of it. Prompts and replies as
  written, commands with their output in code blocks. One switch: *with commands and output*,
  off at first, so that the plain conversation is the default.
- Copying must also work in Safari, which wants the clipboard call within the tap: give
  `ClipboardItem` a promise, and see `copy_text` in `crates/ui/src/dom.rs` for plain http.
- A fence must be longer than any run of backticks in what it holds.

### 2. Menu for `/` ✓

- `/` at the start of the prompt box opens a list of commands and skills with descriptions. It
  filters while typing; arrows, Enter, Tab, Escape and touch work as in the `@` list
  (`crates/ui/src/mention.rs`). Picking one fills it in, so that arguments can follow.
- Claude: the `init` line of a run has `slash_commands`; `stream.rs` reads only the model from
  it. That line comes only with a run, so keep the last list per folder. A run with `/context`
  gives it without using the model: seen with 2.1.357, no cost and no turns. Leave out names that
  start with `__`, and what makes no sense here.
- `terminal_slash_commands` in the same line names those that need a terminal: leave them out.
- `/clear`: by the code, the next prompt resumes the old chat all the same (*open*). Let it start
  a new chat with the same agent.
- Codex: only `/btw` is handled today; anything else goes out as plain text. Map each command
  to its app-server call and list only those that are built, plus the skills it reports.
- An unknown command is sent as typed.

### 3. Notify when an agent asks ✓

- A push when an agent waits for permission or an answer: *Claude needs an answer* or *Codex
  needs an answer*, with folder and chat. A tap opens the chat.
- Start from `show_question` in `runner.rs` and `run_finished` in `push.rs`. Not if a connected
  page shows that chat, not twice for one question, and nothing if it is answered within a few
  seconds.
- A subagent makes no sound of its own, but a question of one does count.

### 4. Stop one task ✓

- A stop button on each running subagent and background command in the side panel, next to
  *Message*. The rest goes on.
- Claude: the control request `stop_task` of the Agent SDK (`stopTask`), sent like the one in
  `messages.rs`. Codex: see the schema.

### 5. Context: compact and breakdown ✓

- *Compact* beside the context gauge, with an optional line on what to keep. Show that it is
  running, then the new size.
- What fills the context: Claude answers `/context` as text. For Codex show only what it reports.

### 6. Find and tidy chats ✓

- A search box over all folders: titles first, then text. Each hit shows agent, folder and the
  words around it, and opens at that message.
- Pin a chat to the top of its folder. Archive one, and a list of the archived to bring back.
- Codex archives by itself. For Claude, cockpit keeps the mark in its own state and never moves
  or changes the transcript.
- Find in the open chat, also in what is not loaded yet.
- Searching must not slow down typing or streaming; long transcripts have many megabytes.

### 7. Fork a chat ✓

- *Fork* in the row of the chat and under a reply. The copy opens as a new chat, the original
  stays. Name it after the original.
- Claude: `--resume` with `--fork-session`, as in `btw.rs` but kept. From an earlier reply:
  `resumeSessionAt` of the Agent SDK (*open* with the CLI).
- Codex: its fork call, already used for side questions (`codex/side.rs`), but kept.

### 8. Go on when the limit resets ✓

- When a run ends at the usage limit, offer *Continue when it resets* with the time. The
  schedule form can already pick that time (`schedule.rs`). One tap plans it in the same chat,
  and it can be cancelled. Never without that tap.

### 9. Goals: skipped

The user does not want it. The number stays, so that the others keep theirs.

### 10. Better reviews ✓

- The review button gets a small menu: which agent, and what: uncommitted changes, against a
  branch, or one commit; optionally a line on what to look at.
- Codex: other targets of `review/start`. Claude: `/code-review` with a target.

### 11. Codex speed ✓

- *Fast* beside the effort, for Codex only and only for models that offer it, with a mark in
  the prompt box and a word that it uses the limit faster. No Ultrafast. Claude gets no fast
  mode: the user's plan does not have it.

### 12. Files and pictures ✓

- Attach PDFs and other files, not only images, from any device.
- Show images that a tool returns; today they become `[image]`.
- Tap a file name in a reply or a tool row to open it, at its line if there is one.
- HTML files open as pages, kept apart from the app, with a switch to the source.
- Markdown files show the pictures beside them, and CSV and Excel files are tables. PDF files
  open with all their pages. Mermaid diagrams are drawn, in chats too.

### 13. Comment on changes (sample first) ✓

- Tap a line of a diff to leave a comment; collect several and send them as one message.

### 14. Go into a subagent and prompt it ✓

- A tap on a subagent, in the side panel or at its call in the chat, opens it like a chat of
  its own: its task, replies, commands and output, live while it works. *Back* leads to the main
  chat at the place where the user was. The top bar says whose subagent it is.
- It has the normal prompt box. What is written there goes to **this subagent**, not to the
  main agent, and shows in its conversation at once: *waiting* until it has read it. Its answer
  appears there too. *Stop* stops only this one (step 4).
- While it works, it reads the message at its next step. When it has finished, a prompt wakes it
  up again with all it knows, if the agent can do that; otherwise say so and hide the box.
- Finished subagents stay in reach, also after a reload.
- Claude: there is no direct line to a subagent. Today `ChatCommand::Message` with `to` asks the
  main Claude to pass the text on, and only while the subagent runs. Keep that way, but check
  that the text arrives unchanged, and say *passed on by Claude* in the view. Whether a finished
  one can be woken that way is *open*. Its conversation is in a transcript of its own
  (`transcript/subagent.rs`); `--forward-subagent-text` may give its words live (*open*).
- Codex: a subagent has a thread of its own (`codex/agents.rs`). Find out in the schema whether
  that thread takes a turn or a message directly while the main one runs (*open*). If so, use
  that. Its commands may need an answer: show the question in its view as well.
- Sending to a subagent uses the limits like any prompt. No sound when a subagent ends.

### 15. Permissions ✓

- *Always allow this* on a question, showing exactly which rule is saved and where.
- Permission mode per chat. Today `RunOptions` deliberately cannot ask for more than the setting
  of the daemon: keep that. A chat may only be **stricter** than the setting.

### 16. Pull requests ✓

- Create one from *Source control*, and show its state and checks. Through the `gh` CLI if it is
  there and signed in; never ask for a token.

### 17. Parallel work in Git worktrees (sample first) ✓

- Start a chat in its own worktree, show its branch, and merge or remove it later. Never remove
  one with changes that are not committed without asking.

### 18. Go back (sample first) ✓

- Return a chat, its files or both to an earlier prompt. The riskiest step, as work can be lost:
  save the present state first, show which files will change, and offer to undo it.
- Claude: file checkpoints are off without a terminal unless
  `CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING=true`, and do not cover what commands changed.

### 19. Skills, MCP servers and memory (sample first) ✓

- One page that lists them for both agents, with the state of each server and a clear word if
  one failed or needs to sign in. Edit `CLAUDE.md` and `AGENTS.md` there.
- Answer the forms that MCP servers show during a run.
- Plugins and hooks: list only.

## Later, only if asked

Prompt history with the arrow keys, a suggested next prompt, Claude's thinking, Mermaid diagrams,
cost of a chat, two chats side by side. Voice input has come since: see
[DESIGN.md](DESIGN.md#everyday-chat-and-project-controls).

## Done means, for each step

The checks at the end of `docs/CODEX.md` pass, there is a test for each agent with the fake one,
pages were looked at in the sizes of Mac, iPad and iPhone, `docs/DESIGN.md` has what was learned,
and the step is ticked off here.
