# cockpit

A web dashboard for [Claude Code](https://claude.com/claude-code) and
[Codex](https://github.com/openai/codex). It runs on your Mac and puts every project in one
place, so you can work with your agents from a browser on any of your devices.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/images/chat-light.png">
  <img alt="A chat in cockpit: a code change, two running subagents and a test run, with the project folders at the left" src="docs/images/chat.png">
</picture>

- **Both agents, one interface.** Claude Code and Codex chats sit side by side in each project.
- **Work goes on without you.** Close the page or put the phone away. The agent keeps running on
  the Mac, and cockpit can notify you when it finishes or needs an answer.
- **From prompt to pull request.** Review changes, comment on lines, commit, push and open a pull
  request without leaving the page.
- **Several agents on one task.** Brain gives them a shared plan, memory and a flow of steps.
- **Your whole Mac, from anywhere.** Use its terminals, files and screen, and watch its processes.

**[Set up your own →](SETUP.md)**

## Contents

[Chats](#chats) · [Prompts](#prompts) · [Permissions](#permissions) ·
[Source control](#source-control) · [Brain](#brain) · [Schedules](#schedules) ·
[Files](#files) · [Terminals](#terminals) · [Your Mac](#your-mac) ·
[Mac screen](#mac-screen) · [Phone and tablet](#phone-and-tablet) ·
[Agent settings](#agent-settings) · [How it works](#how-it-works) · [Security](#security)

## Chats

- Claude Code and Codex chats, grouped by project
- Resume chats that began in the terminal or your editor
- Live replies, commands, diffs and running times
- Open subagents, message them or stop just one
- Search, pin, rename, archive and delete
- Fork a chat, or go back to an earlier prompt
- Restore text files from a saved checkpoint
- Copy or export a chat as Markdown

## Prompts

- `/` for commands and skills, `@` for files and folders
- Attach images, PDFs and other files
- **Dictate** a prompt: the Mac turns your speech into text, which you check before you send it.
  No audio goes to an outside service, and none is kept. Needs macOS 26
- Choose the model, effort, plan mode and Codex Fast mode
- Send, queue, edit or withdraw messages while the agent works
- Ask side questions with `/btw`
- Save the prompts you use most as buttons
- See usage limits and how full the context is, and compact it
- Schedule a chat to continue after a limit resets

## Permissions

- Allow, deny, or say what to do instead
- Answer agents' questions and approve plans
- See where a permanent rule is saved before you accept it
- Answer Claude Code sessions in your editor or terminal too, with an optional hook

![A question in a chat: allow or deny a command that deletes files](docs/images/question.png)

## Source control

- Clone a repository or open a folder
- Changed files, diffs and a graph of commits and branches
- Comment on lines and send all comments as one prompt
- Stage, commit, pull, push, and create or switch branches
- Stage or discard a whole file or one change in it
- Undo a discard right away, or later from a list of the last 30
- Solve merge, rebase and cherry-pick conflicts side by side, or ask the agent
- Merge when a branch and its remote both have new commits
- Extra confirmation for files that may hold secrets
- A check for keys and values of your `.env` files before every commit: in the page, by agents
  and in terminals
- Reviews by either agent
- Git worktrees, with a preview before you merge
- Pull requests and their checks, with the [GitHub CLI](https://cli.github.com)

![Source control with changed files, a commit graph and a diff](docs/images/source-control.png)

## Brain

A room for a task that needs several agents: Claude, Codex or both.

- Plan with several lead agents and compare their replies
- Shared memory for the project and the task, and rules that only you write
- A live tree of every lead and subagent
- Leads can ask each other for help or a review
- Token budgets, and switching provider in the middle of a task
- Finished tasks keep a summary of each chat

![The planning chat with a Claude lead, a Codex lead and shared project memory](docs/images/brain-planning.png)

**Run a plan**

- Turn a plan into connected steps, each with its own cluster
- Nothing changes until you press Run
- See what every agent does while it does it
- Steps wait for others or run at the same time
- Optional checks after every step, with one attempt at a repair
- Look at the work of every cluster, and at how the merges would go, before you merge
- Copies of the project go after the task once all of their work is merged
- Let it ask you before it goes on

![Steps of a plan as connected boxes, one of them working](docs/images/brain-run.png)

How to use it: [docs/BRAIN.md](docs/BRAIN.md#from-plan-to-run)

## Schedules

- Send a prompt once, or repeat it like a cron job
- Works with either agent
- Can wake the Mac from sleep

![Three scheduled prompts, with waking the Mac switched on](docs/images/schedule.png)

## Files

- Project file tree and search beside the chat
- Search inside files, with match case, whole word, regular expressions and "Only in"
- Quick open with `Cmd P` or `Ctrl P`: files, chats of all projects and actions
- Browse your home folder in a window like the Finder
- Move, copy, rename, upload and download, with deleted files in the Trash
- View code in colour, HTML, Markdown, PDF, CSV, Excel (`.xlsx`), pictures, video and sound
- Mermaid diagrams in chats and Markdown files
- Edit text files with colours, find and replace, also by touch. A file that an agent has changed
  meanwhile is never overwritten unasked, and unsaved text is kept on the device

![The file window over a chat](docs/images/files.png)

## Terminals

- Real shells in every project folder, in tabs
- See which program runs in each one
- Stay open after you leave the page, for 30 minutes unless you change it
- Move a terminal from one device to another
- Extra keys for touch screens
- Save a project's commands on the Run page, or pick from those found in its files
- Start and stop them with one tap, and see whether they passed
- Errors and warnings in a list by file, each a tap away from its line
- **Fix this** puts the error into the prompt box for you to check and send

## Your Mac

- CPU temperature with its hottest spot, SSD and battery temperature
- Battery, storage, memory and processor use
- See which build folders and download caches take the space, and clear them with one tap
- A warning and one notification before the disk is full
- Running dev servers with their ports, and the busiest processes
- Stop a server or process
- Keep the Mac awake for 1 hour, 4 hours or always
- Copy text to and from its clipboard
- Open its `localhost` sites on your other devices, with [Tailscale](https://tailscale.com)

![The Mac page with its status, controls and running servers](docs/images/mac.png)

## Mac screen

- See and control the Mac's screen from the browser
- Click, right-click, scroll and zoom by touch
- Type with on-screen or hardware keys
- Uses macOS Screen Sharing and your Mac login

## Phone and tablet

- Add it to the home screen of an iPhone or iPad like an app
- Notifications when an agent finishes or needs an answer, and when a long terminal command ends
- "While you were away": what finished, failed or waits for you, when you come back
- With a standby server, a notification when the Mac stops answering and when it is back
- Come back to a running chat without losing anything
- Light and dark mode

<img width="300" alt="The same chat on a phone" src="docs/images/iphone.png">

## Agent settings

- Skills, plugins and MCP servers of each agent
- Tap a skill to use it, and switch plugins on or off
- See which servers need you to sign in
- Edit the project's `CLAUDE.md` and `AGENTS.md`

![Agent settings with a list of skills](docs/images/agent-settings.png)

## How it works

A small Rust daemon runs on the Mac and serves the page. It starts the `claude` and `codex`
programs you already have, with your own sign-in, and reads the chats they save. Claude Code runs
only while it has work to do. The Codex server starts on demand and closes when idle.

cockpit can update itself from the page. It builds the new version while chats go on, and installs
it once nothing is running. An update that changes only the screen installs right away, without a
restart.

The interface is Rust too, compiled to WebAssembly with [Leptos](https://leptos.dev).

| Folder | Contents |
|---|---|
| `crates/daemon` | The server on the Mac |
| `crates/ui` | The web interface |
| `crates/protocol` | The types that both share |
| `deploy` | Scripts to install, update and remove cockpit |
| `docs` | Design notes and decisions |

[docs/DESIGN.md](docs/DESIGN.md) records how it all behaves and why.

## Security

**Anyone with your access token can run commands on your Mac.** Treat it like a password.

- Your data is only available with the token. Large files use short-lived links, and shared dev
  sites use one-time links and a cookie.
- The daemon listens on the Mac itself by default and refuses public addresses. Use Tailscale to
  reach it from other devices.
- Agents cannot run in a folder until you trust it.
- A chat can be stricter than your permission setting, never looser.

## Licence

cockpit is available under the [MIT licence](LICENSE). The bundled code in `crates/ui/vendor` keeps
its own licences, which are included there.

This is a personal project and is not affiliated with Anthropic or OpenAI.
