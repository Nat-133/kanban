# kanban

A local-first personal orchestration system for work split between you and AI agents.
It presents a Kanban board in the terminal, but the board is only a view: the real state
is a directory of YAML and Markdown files, and cards move because agents emit events, not
because anyone remembered to drag them.

## Model

Three pieces, deliberately separated:

- **Controller** — a daemon that is the *single writer* of all authoritative state under
  `.kanban/`. It services intents from clients, drains worker events from a hook intake
  spool, derives state, and persists. It keeps nothing authoritative in memory, so killing
  and restarting it just re-reads the filesystem.
- **TUI** — a thin client. It sends intents (create, edit, move, archive, hand off, attach)
  over HTTP and renders observed state. It never writes authoritative files.
- **Workers** — agent sessions (Claude Code in tmux, via a pluggable adapter) launched with
  a per-task workspace and an explicit allowlist of context.

Because there is exactly one writer, a human moving a card and an agent finishing a step are
the same kind of thing: inputs the controller services in order.

## Derived state, not reported state

A task's phase is never stored and never self-reported by the agent. Claude Code hooks drop
raw payloads into `sessions/<task>/hooks/intake/`; the controller ingests each exactly once
(the atomic move to `processed/` *is* the once-only guarantee), appends to an append-only
event stream, and derives the phase from the latest event. `Notification` of type
`permission_prompt` or `idle_prompt` raises "waiting for human"; a `UserPromptSubmit` clears
it. An agent that exits cleanly is recorded as exited; anything else is an interruption or a
failure. None of them finishes the task: the card stays in `doing` until the human marks it
done, so no agent — and no future Claude Code release — can ever mark work done.

A `Stop` normally means the same thing — the turn is over, the human's move — except while a
subagent is still running, when the agent is only yielding until that reports back. Each
subagent is bracketed by `PreToolUse` and `SubagentStop` into a marker file under
`sessions/<task>/background/`, and a `Stop` with any marker outstanding stays "working". A
subagent that dies without reporting leaks a marker; the next prompt clears it, and Claude
Code's own `idle_prompt` still raises the warning meanwhile, so the worst case is a late
warning rather than a stuck card.

Agents launched detached can die without emitting anything, so the supervisor beats while
the agent lives, and a liveness sweep marks any session that claims to be running without a
recent beat as interrupted. Recovery is operator-triggered: handing an interrupted or exited
task off again rebuilds its launch command from current config and resumes its transcript
with `--resume`; handing off a live one leaves it alone, so two agents can never land on one
task.

## One task, one terminal

Every task has a tmux session, `kanban-task-NNNN`, that belongs to the task rather than to
its agent. The agent runs in its `claude` window; anything else opened there (shells, logs)
lives alongside it. The name is derived from the task id and never stored. Whether the agent
is alive comes only from its heartbeat, never from tmux, because the operator's windows keep
the session up after the agent has gone.

| Event | Terminal |
|---|---|
| Hand off (`c`) | session created if missing (a shell in `work/`), agent started in its `claude` window |
| Open (`t`/`T`) | session created if missing; attaches with the agent's window in front. Never starts or resumes the agent |
| Re-handoff (`Ctrl+G r`, or `c` on a stopped agent) | the `claude` window's process is replaced in place; other windows survive |
| Claude exits | its window closes; the session and the card stay where they are |
| Done (`D`, `Ctrl+G d`) | card moved to `done`, session killed (agent and all) |
| Archive (`d`) | session killed |

Moving a card to `done` by hand (`L`) is only a move: it leaves the terminal alone. Once a
card is in `done`, nothing its agent reports moves it back out; handing it off again does.
A session started before this layout (the whole session is the agent, no `claude` window) is
recognised by a missing `@kanban-layout` session option, and replaced rather than joined on
its next re-handoff.

Nothing in the lifecycle depends on an LLM following prose instructions.

## One task, one branch

A worker starts in its own `work/` sandbox, never in a repo. `spec.repo` says which repo
the task is *about*; the handoff tells the agent to take its own worktree of it at
`work/repo`, on branch `task-NNNN-<slug>` — derived from the task id, so two tasks cannot
name the same branch — cut from the freshly fetched remote default ref rather than a local
`main` that may be stale. The task ends at a draft PR from that branch.

Taking the worktree is the agent's job, because the controller cannot know whether a task
is repo work at all. Removing it is the controller's, because by the time a card is
archived the agent is gone: archiving deregisters any worktree under `work/` and leaves a
dirty one alone rather than forcing it. The branch is never deleted, so committed work
outlives the card.

## Layout

```text
.kanban/
  config.yaml            # worker adapters, base directory grants, permission profiles
  board.yaml             # columns and card order (controller-owned)
  daemon.addr            # where the running daemon listens; daemon.log is its log
  activity/              # append-only human-involvement facts, one JSON file each
  tasks/task-0001/       # task.yaml, description.md, notes.md — kept for good,
                         # even when the task is archived
  sessions/task-0001/    # control plane: session.yaml, state.yaml, heartbeat,
                         # hooks/settings.json, transcript.jsonl, agent.sock, agent.log
    work/                # the agent's sandbox and cwd: handoff.md, symlinked
                         # context, scratch/, repo/ (its git worktree)
  archive/sessions/      # an archived task's session record; its work/ is deleted
```

Task content is independent of board position, and a session sees only the files symlinked
into its `work/` by the task's `context.include` allowlist. Agents additionally get a standing grant
to the configured base directories (e.g. `~/vcs/*`) so they can reach your repos — a
deliberate trust decision for a single-user local tool, and the one place per-task isolation
is relaxed.

## Task documents

An agent never writes `tasks/<id>/` itself. It reads and replaces its task's description
and notes with `kanban description get|set` and `kanban notes get|set`, which ask the
session's supervisor over `sessions/<id>/agent.sock`; the supervisor forwards the change to
the daemon, which stays the only writer:

```text
claude ─Bash─▶ kanban description set ─unix socket─▶ kanban agent ─HTTP─▶ daemon
```

The supervisor names the task, so the agent never does, and it only answers processes
running inside its own agent (checked through the kernel's peer credentials and the
process tree). Writes are checked against what the agent last saw, so an edit you make on
the board in the meantime comes back as a conflict, never clobbered. Every failure exits
non-zero with a message saying what failed and what to do:

| Exit | Meaning |
|---|---|
| 0 | done |
| 1 | the daemon refused it (e.g. unknown task) |
| 2 | conflict: the current content is printed; merge and `set` again |
| 64 | usage (e.g. empty input without `--allow-empty`) |
| 69 | no supervisor: not in a session, or the session ended |
| 75 | daemon unreachable or timed out; temporary, retry |
| 76 | protocol or version mismatch |
| 77 | caller rejected: not part of this session's agent |

The supervisor logs socket problems, rejected callers and each request to
`sessions/<id>/agent.log`.

Temp files stay in the sandbox too. The supervisor launches the agent with `TMPDIR` and
`CLAUDE_CODE_TMPDIR` pointing at `work/scratch`, so builds, dumps and Claude's own
scratchpad land on the workspace's disk rather than in `/tmp` (RAM-backed on many
machines), survive a `--resume`, and are dropped with `work/` when the card is archived.

## Usage

```sh
cargo build --release

kanban init                # create the workspace layout and a default board
kanban                     # same as `kanban start`
kanban start               # open the TUI, starting the daemon in the background if needed
kanban stop                # stop the background daemon
kanban daemon              # run the controller in the foreground (default 127.0.0.1:7777)
kanban tui                 # attach the terminal UI to a running daemon
kanban activity            # human-involvement log: interruptions, steers, profile changes
```

`kanban start` leaves the daemon running when the TUI exits, so agents keep reporting
while the board is closed and the next start attaches immediately. It logs to
`~/.kanban/daemon.log`. Run `kanban stop` to end it.

When the binary it was started from is replaced (a package upgrade, a reinstall), the
daemon restarts into the new one on its own: once the new file has stopped changing and
accepts the daemon's arguments, it re-execs in place, keeping its pid and port, and
connected TUIs reconnect. A replacement that fails that check is left alone; the daemon
keeps serving on the old binary, refuses to launch agents, and reports why in every TUI.
The TUI also notes when the daemon's version differs from its own.

The workspace lives at `~/.kanban` wherever you run from; every command takes
`--root <dir>` to use another one.

`kanban hook <event> --session <task-id>` is internal — the installed Claude Code hook script
calls it to record a worker event and ring the daemon's doorbell.

The TUI is vim-keyed: `h/l` and `j/k` to move, `H/L` and `J/K` to move and reorder cards,
`enter` to open, `a`/`e`/`d` to add, edit and archive, `c` to hand off to a worker, `t` to
open its terminal, `D` to mark it done, `/` to search, `?` for help.

Inside the terminal popup, `Ctrl+G` prefixes the popup's own commands: `q` closes it, `T`
re-attaches full-screen, `d` marks the task done, and `r` re-hands the task off — the agent's
window is respawned with regenerated hooks, handoff and allowlist, `--resume`d onto the same
conversation, and the rest of the terminal is left alone. That is the only way a change to what a session is given reaches a running
agent, since Claude reads `--settings` once at launch. `n` and `p` move the popup to the
next and previous card blocked on a human, so a round of replies needs no trip back to the
board.
