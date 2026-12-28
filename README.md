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
- **Several agents on one task.** Brain gives them a shared plan, memory and board.

**[Set up your own →](SETUP.md)**

## Contents

[Chats](#chats) · [Prompts](#prompts) · [Permissions](#permissions) ·
[Source control](#source-control) · [Brain](#brain) · [Schedules](#schedules) ·
[Files and terminal](#files-and-terminal) · [Your Mac](#your-mac) ·
[Phone and tablet](#phone-and-tablet) · [Agent settings](#agent-settings) ·
[How it works](#how-it-works) · [Security](#security)

## Chats

Open a project folder and start a chat, or resume one that you began in the terminal or your editor.

- **See the work as it happens**: replies, highlighted commands, diffs and running times.
- **Know who is busy**: a small creature runs beside a folder while an agent works there.
- **Follow subagents**: open one to read its conversation. While the main agent's run is active, you
  can send it a message or stop only that one.
- **Search** titles and messages across all folders. Pin, rename and archive chats.
- **Fork** a chat, or go back to an earlier prompt in a copy. The original stays as it was.
- **Restore tracked text files** from a checkpoint that you saved before a prompt, with a preview
  and undo.
- **Copy or export** a whole chat as Markdown, with or without commands and their output.

## Prompts

- Type `/` for commands and skills, and `@` to mention files.
- Attach images, PDFs and other files.
- Choose the model and effort for each chat, or switch on plan mode. Codex models that offer Fast
  mode have a switch for it.
- Send a message while the agent works, or ask a side question with `/btw`.
- Keep the prompts you use most one tap away.
- See how full the context window is and compact it. Usage limits are always in view.
- When you reach a limit, schedule the chat to continue after the reset with one tap.

## Permissions

Allow a command, deny it, or say what to do instead. Agents can also ask you questions or show a
plan for approval. If the agent offers a permanent rule, you see where it is saved before accepting.

An optional hook brings in the questions of Claude Code sessions in your editor or terminal too.

![A question in a chat: allow or deny a command that deletes files](docs/images/question.png)

## Source control

- Clone a repository, or open a folder that you already have.
- See what changed, file by file, with a graph of commits and branches.
- Tap lines in a diff to comment on them, then send all comments to the agent as one prompt.
- Stage, commit, pull, push and switch branches. Files that may hold secrets need an extra
  confirmation.
- Ask either agent for a review of uncommitted changes, a branch or a commit.
- Start a chat in its own Git worktree. Preview the merge before you confirm it.
- Create a pull request and see its checks. This needs the [GitHub CLI](https://cli.github.com),
  signed in on the Mac.

![Source control with changed files, a commit graph and a diff](docs/images/source-control.png)

## Brain

Brain is a room for a task that needs more than one agent. Each cluster has a lead, Claude or
Codex, and its own subagent roles. It also works with only one of the two.

- **Plan together**: send one message to several leads, compare their replies and combine them.
- **Share memory**: decisions stay with the project or the task. Only you can write the rules.
- **Watch the tree**: see every lead and subagent, and open any of them.
- **Let leads ask each other** for help or a review.
- **Set a token budget** that stops a task once its reported usage crosses the limit.
- **Change provider** and continue the task with its goal and shared memory.

![The planning chat with a Claude lead, a Codex lead and shared project memory](docs/images/brain-planning.png)

### The board

Turn a plan into cards. Each card is one job for one cluster, and nothing runs until you approve it.

![The board with cards in Backlog, Working, Review and Done](docs/images/brain-board.png)

1. **Set the checks**, once per project. *Checks* takes the commands that prove the work is good,
   such as `cargo test`, and how many cards may run at once.
2. **Add cards.** *Make cards* in the planning chat fills in a prompt that asks a cluster for them,
   and *Add to board* under its reply imports them. Or use *Add card*, and choose the cluster and
   the cards it has to wait for.
3. **Start the cards.** The button says how many. It first shows the clusters, branches, commands
   and how many prompts they can take. Cockpit runs your checks on each result and gives a failed
   card one attempt at a repair.
4. **Review.** Open a card to read its outcome and checks. Commit the changes in Source control, then
   *Accept* it, or *Ask for changes*: that puts it back in the backlog, to start again.

Use the status filters to find failed, interrupted or review cards. On phones those cards come first.
Clusters in the project folder take turns. With *Give it its own copy* in the Brain panel, those that
have one can work at the same time. A card that waits for others starts once those are accepted and
their commits are in its branch. Cards are told never to merge or push, so both stay with you.

### Finishing a task

*Mark task done* asks each cluster for a short summary, one prompt each, and then deletes its chat.
The task moves to **Finished** in the Brain panel. Open it there to read the summaries. A chat stays
if its summary fails. Claude chats go to the Trash and Codex archives its own. The files stay in
place. To spend no prompts, tick *Keep the chats, without summaries*.

Read more in [docs/BRAIN.md](docs/BRAIN.md).

## Schedules

Send a prompt once at a set time, or again and again like a cron job, with either agent. If you
allow it, the Mac wakes from sleep for them.

![Three scheduled prompts, with waking the Mac switched on](docs/images/schedule.png)

## Files and terminal

- **Explorer**: the project's file tree and search beside the chat.
- **File window**: browse your home folder as in the Finder. Preview, move, copy, rename, upload
  and download files. Deleted files go to the Trash.
- **Documents** open with a tap on their name in a chat: HTML pages, Markdown with its pictures,
  PDF files, CSV and Excel (`.xlsx`) tables, pictures, video and sound.
- **Mermaid diagrams** are drawn in chats and in Markdown files.
- **Terminal**: real shells in every project folder, in tabs. They stay open for a while when the
  page goes away, 30 minutes unless you change it.

![The file window over a chat](docs/images/files.png)

## Your Mac

- Check its temperature, battery, storage, memory and processor.
- Keep it awake for an hour, four hours or until you switch it off. A low battery or a closed lid
  can end this sooner.
- Stop a dev server that you forgot.
- Copy text to and from its clipboard.
- See and control its screen through macOS Screen Sharing.
- Open a site that runs on the Mac's `localhost` on your other devices, live reload included. This
  needs [Tailscale](https://tailscale.com).

![The Mac page with its status, controls and running servers](docs/images/mac.png)

## Phone and tablet

Add cockpit to the home screen of your iPhone or iPad to use it like an app.

- Get a notification when an agent finishes or needs an answer.
- Answer permission questions and send follow-ups from anywhere in your tailnet.
- Use the terminal with an extra row of keys for touch.
- Come back to a running chat and find everything that happened meanwhile.

The layout adapts to the screen, in light and dark.

<img width="300" alt="The same chat on a phone" src="docs/images/iphone.png">

## Agent settings

See the skills, plugins and MCP servers of each agent, and whether a server needs you to sign in.
Tap a skill to put it in your prompt, switch plugins on or off, and edit the project's `CLAUDE.md`
and `AGENTS.md`.

![Agent settings with a list of skills](docs/images/agent-settings.png)

## How it works

A small Rust daemon runs on the Mac and serves the page. It starts the `claude` and `codex`
programs you already have, with your own sign-in, and reads the chats they save. Claude Code runs
only while it has work to do. The Codex server starts on demand and closes when idle.

cockpit can update itself from the page. It builds the new version while chats go on, and installs
it once nothing is running.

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
