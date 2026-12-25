# cockpit

A web dashboard for [Claude Code](https://claude.com/claude-code). It puts every project
on your Mac in one place, so you can work with Claude from any of your devices instead of
one IDE window at a time.

- **Your projects and chats**: open the folders you work in, as in an IDE, and browse, resume
  and start Claude Code sessions. They are the same ones the CLI and the IDE extension use.
- **See who is busy**: a little creature runs beside a folder while Claude works there, and
  a flag waits for you when it is done.
- **Work as it happens**: replies, highlighted commands, diffs and subagents with their
  running time.
- **Asked where you are**: allow, deny or redirect what Claude wants to do. With an optional
  hook, that also works for sessions in your editor or terminal.
- **Your settings at hand**: model, effort, plan mode, context window and usage limits in
  a side panel.
- **Made for quick prompting**: paste images, mention files with `@` and keep the prompts you use most one tap away.
- **Later, or every morning**: schedule a prompt for a time, for when your limit resets, or
  again and again like a cron job. If you allow it, the Mac wakes up for them.
- **Review and ship**: see what has changed file by file, commit what you tick and push it.
- **A real terminal** in every project folder.
- **The files of your project** at the left, as in an editor: a tree, search and what changed.
- **The files of your Mac** in a window like the Finder: move, copy, rename, upload and download.
- **Your Mac at a distance**: keep it awake, see how it does, stop a forgotten dev server and
  share its clipboard.
- **Dev sites on your tablet**: open what runs at localhost on the Mac on any device in your
  tailnet, live reload included.
- **Works on a tablet**: install it to the home screen, and hear a chime when Claude is done.

A small Rust daemon runs on the Mac and starts Claude Code only while a prompt is being
answered. The interface is Rust too, compiled to WebAssembly with Leptos.

This is a personal project and not affiliated with Anthropic.
