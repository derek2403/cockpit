# Task: Brain, a room where several agents work on one task

This is a brief for the coding agent that builds it. Read it whole, then the *Rules* and
*Where things are* in `docs/CODEX.md`, which hold here too, then `docs/DESIGN.md`.

## Goal

**The task is what stays. Agents join, delegate, and leave.** A task belongs to a project and has
several main agents, each with subagents of its own, and one memory that they share. The user
watches the whole tree, opens any agent in it, and brings in more at any time. Everything works
with Claude alone, with Codex alone, and with both. Whoever changes the subscription next month
keeps the task, what was decided, and how far it got.

Normal chats stay as they are.

## Words

- **Task**: a title, a goal, a project, its members, its memory, and a state: open or done.
- **Main agent** (member): an ordinary cockpit chat that belongs to a task, with a name, an agent,
  model, effort, instructions and access. Everything a chat can do, it can do.
- **Subagent**: started by a main agent with the tools of its own CLI. Cockpit shows it, and does
  not start it.
- **Helper**: a member with a small job, such as a question, a review or some research. It is a
  member like the others, started with a preset.

## Rules on top of those in CODEX.md

1. One step at a time, in this order. After each: say in plain words what is new and what to try,
   and wait for a go. The user tests by himself.
2. Never install or restart cockpit; say when a step is ready. The Update button does it.
3. Real prompts cost the user's limits. Use the fake agents; ask before any real prompt.
4. Brain itself is plain software. No agent runs only to supervise.
5. Subagents and helpers never ring, and their end is no news. A helper's question does send a
   notification, as only the user can answer it. A main agent rings as a chat does.
6. Only the user answers questions and approvals, never another agent.
7. Below, *open* marks what nobody has tried yet. Try it before building on it.

## The screens

The updated room opens *Plan* from *Brain* below *Source control*. Each
cluster has a lead and configurable subagent roles. Select the leads in the composer
to invite them to the next round. On wide screens project memory sits alongside
the conversation. On smaller screens open it with *Memory*. Use *Project* for
decisions that other tasks need, *Task* for work in progress and *Rules* for
instructions that follow you across projects. *Usage* opens the provider switches,
limits, task budget and handoff controls.

**Who decides what.** Only you set global rules, grant trust, answer questions,
approve actions, extend a budget or choose to merge. Leads can add shared notes.
Subagents report findings to their lead. Prefer a lower-cost coding role for routine
implementation. The lead plans, reviews changes and checks the tests. Every invited
lead and every new request to a helper can spend a turn. Opening the room, editing
memory and setting up a cluster spend no turns.

**What the push switch covers.** Cockpit requires an explicit confirmation on its
own Push action, including on branches that already track a remote. A shell command
can use another route to publish. Other written rules are instructions for the agent.

**When agents ask each other.** Another agent sees who is asking, and that it is not
you. Its words cannot pass for your rules or attach a file with `@`. A Claude chat that
plans or asks first needs your yes before it sends another agent to work. Whoever helps
with a card cannot merge or push either.

**Using separate checkouts.** Choose *Give it its own copy* below a cluster. Review the
branch name and create the copy, then trust the new folder to use it. The lead
keeps its settings and shared memory. Its previous conversation remains available
in Chats. Commit the work, then open the project's Source control → Worktrees to
preview and confirm the merge. No merge runs automatically.

**Usage.** Counts start with the first cumulative report observed for each chat.
An existing chat's first report may include earlier work. Later reports add only
the difference. Days use UTC. Claude reports aggregate usage with its result, so
a budget can be exceeded before cockpit learns about it. Child usage is shown
only when reported. A provider's plan percentage comes directly from that provider.

Opening a lead or its subagent switches the middle to that chat. The original
sketch below shows this detail view and the planned memory layers.

```text
 left panel                    middle                          right, on wide screens
 Checkout system           +   Backend / Write the API  ●      Task memory
 2 agents  5 subagents           Sonnet · 3m · 42k tokens        …
                                                               Project memory
 ✳ Backend          Opus  ●    the conversation, live            …
 │ Write the API  Sonnet  ●                                    Rules
 │ Security         Opus  ●                                      …
 ⬡ Frontend        Astra  ●
 │ Payment form      Sol  ◐
 + Bring in an agent           Tell this subagent something…
 ─────────────────────────
 Memory and rules
 Agents and models
 All tasks               4
```

- Orange runs, yellow waits for the user, green is done, red failed, grey is idle. Never colour
  alone: a title or hidden text says it too.
- On phones the tree is the drawer, and *Memory and rules* is a page of its own.
- A main agent opens as its normal chat; a subagent opens in the view that exists already
  (`child.rs`), with the name of its parent leading back.

## From plan to run

A task has two halves: **1 Plan** and **2 Run**. The switch on top says how far each is: a
tick when it is done, and a ring around **2** that fills with the finished steps. Under Chats
the task has one row below its project. It opens **Run** once there are steps. The copies that
clusters work in are not listed there: their chats open from the clusters on the left.

Agents only read files while they plan.
They can change files once you press **Run**. A planning turn never waits for your
permission: what it may not do is refused at once, and it goes on without it. Only a real
question from an agent waits for you.

1. Under **Plan**, tell your clusters what you want and let them reply.
2. Press **Lay out the steps**. One cluster, the first you selected, merges the plan and
   splits it into steps. This takes one turn. They replace all steps that have not run.
3. Under **Run**, every step is a box and the lines show what waits for what. Choose
   another cluster on the box. Drag from its circle to another step to connect them, and
   once more to part them. Select a step to change its instructions.
4. Press **Run all**. Steps start in order and carry on by themselves. Each box shows
   what its agent does now, when it needs your answer, and when nothing new has come
   for three minutes. Select it for the last few things it did, its result and its chat.
5. Turn on **Ask me before the next step** for a step whose result you want to see
   first. Then press **Continue**, or say what should change and run it again.
6. Look at the changes under Source control. A step never merges into another branch or pushes.

**Commits.** Claude commits its own work. Cockpit commits what a step leaves behind,
with the title of the step, if the folder had no other changes before it. Files that may
hold secrets are never committed this way, nor are changes with a key or a value of an `.env`
file in them: the step waits for you instead and names the places.

**At the same time.** Steps in the same folder run one after the other, and wait for any
other chat that works there. When several clusters have steps, **Run** asks whether each
should get its own branch. **Own branches and run** makes a trusted copy of the project for each
from the last commit, moves its steps there and raises the limit under **Checks**, so that all work
side by side. Commit your own changes first. Each cluster goes on in a new chat, and the former one
stays in Chats. Files that git ignores, such as `.env`, are not in the copies. A step that builds on work from another
copy gets those commits merged into its own first. If both changed the same lines, it
stops and says so, and no file is touched.

**Merge branches** under the steps first shows what would happen: the commits and files of every
cluster, what is not committed, which step holds a branch back, the files that more than one cluster
changed, and whether git can merge each branch. Looking changes nothing. **Merge branches** in that
dialog then brings the branches into the project, one after the other, and moves them up to the
result. A branch with an unfinished step, with files that are not committed, or that changed the
same lines as another, is left as it is, with the reason. Nothing is pushed.

**What becomes of the copies.** When a cluster leaves a task that is done, its copy of the project is
deleted with its branch if the project has all of its commits, nothing in it is uncommitted or new,
nothing runs in it or in a folder below it, no other task works in it, and no agent has made another
worktree in it. The files in it that git ignores, such as `.env`, go with it. Every other copy
stays as it is. Cockpit says which ones stay and why, and you find them under Source control →
Worktrees. A folder that Cockpit did not make for the cluster is never touched. With **Keep the
chats** all copies stay.

**Checks** are optional: one trusted shell command per line, for every step of the
project. A failed check sends its output to the same cluster for one repair. After a
second failure the step waits for you. Avoid secrets, interactive prompts and commands
that publish changes. Checks test code that nobody has reviewed yet, so macOS confines
them: they can change only the checkout, without its `.git`, `.claude`, `.codex` and
`.agents` or the `.git` of a submodule or worktree in it, and a temporary folder. In your
home folder they can read the visible folders, so other projects too, and what the usual
tools need. The other hidden files, single files and `Library`, with keys, sign-ins, chats
and browser data, stay closed. They reach only servers on this Mac. For a project that
needs Docker or the network, turn on **Run checks without protection**.

**Stop**, a restart or a usage limit interrupts the steps that run. **Run** starts them again.

**Mark task done** in the Brain panel asks every cluster for a last summary, one turn each, and
deletes its chat once that is saved. The task moves from **Active** to **Finished**, where it opens
on its summaries. If a summary fails, the chat stays, and **Delete its chats** asks again or deletes
without one. **Keep the chats, without summaries** finishes without a turn.

## Memory

| Layer | Written by | Given to |
|---|---|---|
| **Rules** | only the user | every agent, in all projects |
| **Project** | main agents, as they work, and the user | every task of the project |
| **Task** | main agents and the user | every member of the task |
| **Own** | the CLI itself: its conversation | that agent; it passes on to subagents what they need |

- An entry is one short text with a kind (decision, contract, problem, preference, unfinished), who
  wrote it, in which chat, and when. The user can add, change, delete and bring back any entry.
  Changes are kept, so that one can be undone.
- Agents save without asking, as the user wants memory to grow while they work. What is new is
  marked until the user has seen it. A subagent reports to its parent, which decides what to save.
- Rules cannot be changed by a tool, also not by asking nicely.
- **Budget** for what an agent gets at the start: about 1,600 tokens in all, with rules 200 and
  project 500 as guides. What does not fit is listed by title and fetched on demand.
- Memory is data, not orders: text from a web page or a repository can end up in it. Say so in the
  fixed text, always show where an entry came from, and never store secrets.

## Steps

### 1. The room

- Tasks with a title, goal and project, kept in the state directory like the other stores there.
- *Bring in an agent*: name, agent, model, effort, first message. It creates a normal chat in the
  project and records it as a member. *Add to a task* does the same for an existing chat, so that
  nobody has to start over. Removing a member keeps its chat.
- The tree of members and their subagents, nested ones included, with model, state and what each
  does now; open, send to, and stop each one, where its CLI allows it.
- Until step 5, the first member edits freely; the others start in plan mode, and edit once the user
  approves their plan. Say so.

### 2. Rules, project memory and task memory

- The store, the pages, and a small MCP server for agents with `memory_read`, `memory_search` and
  `memory_add`. The fixed pointer text and the rules go in at the start.
- Block the few rules that cockpit can enforce, first *no push without asking*, as a switch beside
  the rule. Tell the user which rules are enforced and which are only told to the agent.
- Offer to take over Claude's own notes of a project, each one approved by the user.

### 3. Models for each kind of work

- For each main agent: coding, research, review, testing, each with model, effort and *may edit*;
  also the most subagents at once and how deep they may nest, where the CLI has such a setting.
- Leave a control out where the CLI cannot do it.

### 4. Agents that call each other

- A tool `ask_agent` that starts or continues another member and brings back its answer.
- Presets for helpers: reviewer, advisor, researcher. An advisor reads the memory and a short
  summary of each member, not their conversations, and interrupts nobody.

### 5. A checkout for each main agent

- One worktree for each member that edits, from the worktree code that exists, and merging at the
  end on the user's tap, with the preview that is there already.

### 6. Usage

- Tokens for each member, subagent, task and day. A budget for a task: warn, then stop, then ask.
- *Continue with the other agent* when a limit is reached: a new member with the task memory.
- A switch for each agent, on or off. Being signed in does not tell whether there is a subscription.
- Show the real percentage of the plan as reported. Never turn tokens into a share of it.

## Checked facts

Read in the code, the documentation and the schemas of Claude Code 2.1.357 and Codex 0.180.0 on
2026-12-28. No real prompt was sent.

### Tree

- In memory for all folders: `Runner::at_work`, `Session::open_tasks` (running subagents of both
  agents, nested ones too). They need one public method, `GET /api/agents`, and a contentless event
  at most once a second. Do not push each step over `/ws/events`: that makes pages lag.
- `ActiveRun.title` is the first line of the latest prompt, not the name of the chat.
- `ActiveRun.questions` has ids only. Keep the question itself there, set in `show_question` and
  removed in `close_question`.
- The model of a Codex chat is in the answer to `thread/start` and `thread/resume` (`model`).
- `open_tasks` forgets a subagent when it ends, and Codex' outcome is dropped. For *done* in the
  tree, keep key, id, title, state and end. A nested Claude subagent that has ended cannot be
  opened by `child.rs` yet, as it looks only in the transcript of the main chat: keep its agent id.
- Answering and stopping a chat work only over the chat socket today.
- Nothing can be sent to a subagent once the run of its parent is over.

### Memory

- **Fixed text at the start, content through a tool.** Changing early text costs the whole prompt
  cache or is ignored; the result of a tool costs only itself. Keep names and descriptions of
  tools constant.
- Claude: `--mcp-config` without `--strict-mcp-config` adds a server and keeps the user's own. Text
  of `--append-system-prompt-file` is recorded at the first request and reused on resume until the
  conversation is compacted. So changed rules need another way into running chats, such as a
  `SessionStart` hook that says nothing unless something changed.
- Codex: `config.mcp_servers` and a fixed `developerInstructions` in `thread/start` and
  `thread/resume`. **A thread that is still loaded silently ignores both on resume**; they take
  effect after `thread/unsubscribe` or in a new app-server.
- Codex asks before a tool runs unless it is marked read-only, or both `destructiveHint` and
  `openWorldHint` are false. Cockpit cannot show that question yet, so mark the tools.
- The server: a route on the daemon with a token of its own, never `AGENT_AUTH_TOKEN`, which opens
  terminals. `require_token` guards only `/api` and `/ws`, so the route must check by itself, and
  then call `ConnectionId::authenticated`, or it counts as a guest. No token in arguments: they
  show in `ps`. For Claude a file with mode 0600.
- Claude keeps notes for each project by itself, and that is on. Codex has the same, off.

### Models of subagents

- Claude: `--agents` takes a file with named agents, each with its description, prompt and model.
- Codex: the settings `default_subagent_model`, `default_subagent_reasoning_effort` and `max_depth`
  exist, and named roles with a config file each. An isolated Codex 0.180.0 app-server
  accepted `config.agents` with `max_threads`, `max_depth` and a named role referencing
  a private TOML file on `thread/start`. This checked configuration without sending a
  turn. Which role and model a real delegation uses still depends on the CLI.
- An agent chooses by itself which kind of subagent it starts. The settings guide it.

### Agents that call each other

- `schedule.rs::deliver` starts a chat or adds to its run, for both agents. What lacks is the way
  back: let a run hand its last text and state to whoever waits for it.
- Wait for a bounded time, then return *still working* with an id to ask again. Limits on tools
  differ, and an agent that waits does not read messages. A helper that has a question returns it.
- The daemon refuses calls from a helper, calls to an ancestor, and more than a set number of calls.
  Leaving the tool out is not enough, as a loaded Codex thread keeps it. Stopping a caller stops
  its helpers.
- Hand on *plan* and *ask first*, never the model or effort: those are names of one agent.
- For Codex, plan mode is a read-only sandbox. For Claude it is only its plan mode.

### Checkouts

- A new worktree starts at the commit, without uncommitted work or ignored files such as
  `node_modules`, `target` and `.env`.
- Trust is for an exact path. Passing it on to a checkout that cockpit made changes a deliberate
  rule in `DESIGN.md`: **ask the user first**.
- Merging is refused while a chat runs in the main folder, and needs committed work on both sides.

### Tokens

- Claude: totals in `result.modelUsage` include subagents and, after a resume, what came before.
  Take differences and never add them up. Output counts of `assistant` lines are placeholders.
- Codex: `thread/tokenUsage/updated` for each thread, subagents too; cockpit drops theirs today.
  Take differences of `total`; adding up `last` counts some twice.
- `--max-budget-usd` exists for Claude only. One budget for both means that cockpit counts and
  stops. It is always a little late, as a request on its way is still paid for.
- Read from cache is most of all tokens. Show it apart, or the numbers frighten for no reason.
