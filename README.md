# tskmstr

`tm` is a personal CLI + TUI for managing Jira tickets and GitHub pull
requests from the terminal. It links a PR to a Jira issue (title prefix +
Jira remote link), can spin up a ticket automatically when you open a PR
without one, and gives you a small `ratatui` board of your assigned Jira
tickets with vim-style keys.

## Requirements

- [Nix](https://nixos.org/) with flakes enabled, and (recommended)
  [direnv](https://direnv.net/)
- [`gh`](https://cli.github.com/), authenticated (`gh auth login`)
- A Jira Cloud API token for your Atlassian account

## tm and thatch

tm's agent sessions use [thatch](https://github.com/sysread/thatch) for
memory, planning, review and session coordination. tm itself owns tickets,
dispatch, admission, processes, worktrees and merges. The split, and the
rule that agent-side features check thatch before tm builds them, is
recorded in
[ADR-0012](docs/decisions/0012-tm-control-plane-thatch-agent-plane.md).

## Setup

```
direnv allow      # or: nix develop
```

Either drops you into a shell with `cargo`, `rustc`, `clippy`, `rustfmt`,
and `gh` on `PATH`.

The default shell does not include `rust-analyzer`. Agent lanes use the
default shell, and opencode starts a language server whenever its binary is
on `PATH`. Each copy uses 1-2 GB of memory, so a dozen lanes would start a
dozen copies. For interactive editing, get `rust-analyzer` from your editor's
own setup, or enter the opt-in editor shell, which adds it to the default
shell:

```
nix develop .#editor
```

A `rust-analyzer` installed in your user profile (for example
`~/.nix-profile`) stays on `PATH` inside the default shell, and agents
launched from that shell will find it.

To onboard a repo in one step, run the interactive wizard from its root:

```
tm init
```

It asks for the ticket backend (defaulting to `github` when an `origin`
remote is detected, with the slug pre-filled), writes the repo-local
`.tskmstr.toml`, scaffolds a work lane (`repo = "."`, an explicit
`base_branch`, an optional starter prompt file at
`.tskmstr/prompts/<lane>-lane.md` — a committed, `.vscode/`-style home for
tm's repo-local assets; see `docs/decisions/0006-repo-local-assets.md` — and
the lane's `model`, runner-spelled; see `docs/plans/gh-51-lane-model.md`
and "Which model a launch uses" below),
creates the GitHub backend's `tm:status/*` labels, offers to wire the
four status transitions (`status_on_create`, `status_on_run_start`,
`status_on_pr`, `status_on_merge`: the statuses a ticket moves to when it
is created, when a run starts on it, when its PR opens, and when its PR
merges — defaulting under the GitHub backend to `"To Do"`, `"In
Progress"`, `"In Review"` and `"Done"`, the labels init just created; a
blank answer leaves a key unset), asks for `[work.merge] model` (the
model a rebase conflict session uses, defaulting to the runner's built-in
default), offers to configure the board's `[work.create]` /
`[work.review_watch]` / `[work.audit]` sessions — scaffolding a thatch
prompt file at `.tskmstr/prompts/{create,review,audit}.md` and wiring each
section's `prompt_file` at it, so those sessions default to the thatch
skill + memory workflow (a section that already sets its own `prompt` or
`prompt_file` is left untouched) — asks which AI agent runner tm launches
(`[agent] runner`; the default stays implicit), and offers `tm
work hooks install --user` when the session hooks are absent — everything
`tm board` and the board's `w`/`c`/`a` keys need.

The model question adapts to the selected runner: `claude` takes a bare
model name, `opencode` a `provider/model` spelling (e.g.
`venice/z-ai-glm-5-3-flash`). The offered default, and what `--yes` writes, is the
runner's built-in default model (`opus` for claude,
`venice/z-ai-glm-5-3-flash` for opencode). An empty interactive answer
leaves the key unset, and runs then resolve their model through the rest of
the chain described in "Which model a launch uses".

The scaffolded lane prompt gives lane runs the same thatch session shape
the create, audit and review prompts have (GitHub issue #205): recall
project and branch-scoped memory for the ticket before reading code,
investigate with the `thatch-code-archaeology` skill and plan with
`thatch-coding-workflow`, keep work-in-progress notes as memories scoped
to the lane's branch, draft the `tm pr create` body with
`thatch-pr-description`, and record what the session learned with
`thatch-session-reflection` before the final message. There is no
self-review step: `/thatch:self-review` is interactive, and the post-PR
review loop covers review. `tm check` reports any of those skills that
isn't installed. Existing lane prompts are never rewritten, so a repo
onboarded earlier adopts the steps by hand or through the setup session.

Beyond that, the scaffolded lane prompt is a generic skeleton, so after
everything is written the wizard offers to launch an agent-assisted setup
session (GitHub issue #30): an interactive session, in the repo root,
prompted to explore the repo, verify the build/test/lint/format gates that actually
exist here, fill the scaffolded lane and thatch session prompts out in
place, and author any session skills the config references but that exist
nowhere on disk —
asking you the things the repo can't answer (deploy rules, forbidden
paths, review conventions). Declining keeps the static skeleton; review
and commit whatever the session writes. While it runs, the session shows in
`tm runs` as a `setup` run (ticket `setup`), finished `done` or `failed`
from the agent's exit status.

When you configure a lane, `tm init` also offers to set up a **delegation
subagent** for it: name the agent (e.g. `impl`) and the model its delegated
work should run as, and tm scaffolds the runner's agent *definition* — a
`.claude/agents/<name>.md` (claude) or `.opencode/agent/<name>.md`
(opencode) file whose `model` frontmatter carries that model — plus a
`## Delegation` section in the lane prompt that hands implementation,
test-writing, and mechanical edits to the agent *by name*. This keeps the
model and the delegation policy together in one owned, committed asset,
instead of a lane prompt naming a model string in prose that nothing backs
(so delegation can no longer silently resolve to the wrong model). The
lane records only the agent's name in its `subagent` key; an existing
definition file is never overwritten. `tm init --yes` scaffolds no
subagent — a scripted run has no model to declare.

Re-running `tm init` is a review pass: every question offers the
current value as its default, and nothing is overwritten without
confirmation. A re-run also audits the lanes already in the config and
offers to scaffold a starter prompt for any whose `prompt_file` (or
`~/.claude/prompts/<lane>.md` fallback) is missing — that check runs
whether or not you take up the "add or update a lane?" question, since a
missing prompt is what fails a lane run's preflight. On a re-run, an
absent `status_on_*` key or `[work.merge] model` is offered blank rather
than with a default, so accepting every default changes nothing; `tm
update` fills the missing recommended keys instead. `tm init --yes`
accepts every default for scripted setup: it scaffolds the static
skeleton and never launches the setup session. On a fresh repo it also
writes every key `src/config/manifest.rs`'s `EXPECTED_CONFIG_KEYS` has a
default for on the chosen backend, so a scripted onboarding passes `tm
check` with no advisory findings.

Every `tm init` run also stamps `.tskmstr.toml`'s top-level `schema_version`
with the running tskmstr's expected asset/config revision. `tm check` is
the read-only counterpart: it reports whether a repo already onboarded by
`tm init` is still up to date, checking the stamp (missing, stale, or
newer than this binary expects) and the same structural presence checks
`tm init` re-runs on every visit — a configured lane's missing prompt
file, a lane whose `subagent` key names a definition that doesn't exist,
a configured session's missing skill, a skill a lane prompt names (as
"the `name` skill") that isn't installed, a relative `prompt_file` still
pointing at the legacy top-level `prompts/` directory instead of the
canonical `.tskmstr/prompts/`. It also names every expected config key
(registered in `src/config/manifest.rs`'s `EXPECTED_CONFIG_KEYS`) that is
set in neither the repo nor the global config, with the value to set —
e.g. `status_on_pr = "In Review"` on the GitHub backend. A *required* key
is drift; a *recommended* one (a default is assumed, but explicit is
better) is advisory and doesn't affect the exit code. A recommended key
with no safe default for the repo's backend (Jira's workflow status names
are the board's own) isn't reported. It never writes anything and
never diffs a scaffolded asset's *content*: lane prompts and skills are
meant to be edited after `tm init` writes them, so only their presence is
checked (a lane prompt is read only to learn which skills it names; see
`docs/decisions/0007-asset-schema-version.md`).

When any configured prompt names a thatch skill (a `thatch-<name>` token
or a `thatch:<name>` command, with or without a leading slash, in a lane
prompt file, or in the
`[work.audit]`, `[work.create]`, `[work.review_watch]` or
`[work.auto_review]` prompt, built-in defaults included even when the
section is absent; the default auto-review prompt names the runner's
review skill, or `first_round_skill`, then `thatch-review-followup`),
`tm check` also reports thatch's health as drift:

- **thatch missing**: `thatch` is not on PATH. Install it and run
  `thatch setup` for your agent (e.g. `thatch setup --claude --global`);
  `tm update` does not install it.
- **thatch outdated**: `thatch --version` is older than the minimum
  tskmstr's prompts are written against (`MIN_THATCH_VERSION` in
  `src/cli/check.rs`).
- **host-limited skill**: a named skill's `SKILL.md` description says it
  only works on another agent (a sentence opening "opencode only" while
  this repo runs Claude Code, say). The line names the `[work.*]` section,
  the skill, and both agents.
- **skill not installed**: `thatch` is installed, but a named
  `thatch-*` skill has no `SKILL.md` in the runner's repo-local or
  user-level skills dir, or a named `thatch:<name>` command (Claude
  Code's default `thatch:peer-review` review skill, say) has no
  `thatch/<name>.md` in its commands dir (`.claude/commands`). A
  `/thatch:<name>` command is not looked up. Either `thatch setup` was
  never run for this agent, or thatch leaves that skill out for it (on Claude Code there is
  no `thatch-code-review`, which is opencode only). Run `thatch setup`
  for the agent, or point the prompt at a skill it has.

tm reads only thatch's `--version` output and the skill files, never its
database or config.

Exit code `0` means up to date, `1` means drift was found, `2` means an
error (e.g. the repo was never onboarded).

`tm update` applies the additive fixes for what `tm check` reports: it
scaffolds a starter prompt for any configured lane whose prompt file is
missing, scaffolds a missing subagent definition for any lane that
declares one (with a placeholder `model` for you to fill, since `tm
update` has no model to declare — that's `tm init`'s interactive
question), writes the suggested value for each missing expected config
key after one confirmation (`--yes` writes them without asking), bumps
the `schema_version` stamp, and makes the same
agent-assisted setup offer `tm init` does — for only the new assets
(`--yes` skips the offer and keeps the static skeletons). It never
overwrites an existing file or config value, so hand-edited assets are
safe. Drift it cannot fix additively is reported instead, with `tm
check`'s exit codes: a user-supplied session skill that exists nowhere
(tm doesn't ship skill content), and a stamp *newer* than the running
binary (bumping that would be a downgrade — update tskmstr instead).

`tm check --quiet` is the cheap staleness nudge for shell entry: it
compares only the `schema_version` stamp and flags missing *required*
config keys — no lane/skill scans, no merged config loading — prints
nothing when current, and prints one line naming the remedy per finding
when the repo is behind. With direnv, add this to an onboarded repo's
`.envrc`:

```
tm check --quiet || true
```

The `|| true` keeps a stale repo from failing the `.envrc` under direnv's
strict shell; the nudge line still prints. The full asset scan stays
behind on-demand `tm check`/`tm update`, so the per-`cd` cost is one
or two small file reads.

Under the Jira backend, `tm init` hands off to `tm auth login` when no
API token resolves; you can also bootstrap auth directly:

```
tm auth login
```

If `~/.config/tskmstr/config.toml` doesn't exist yet, `login` walks you
through creating it (Jira base URL, email, default project key). It then
prompts for a Jira API token — create one at
https://id.atlassian.com/manage-profile/security/api-tokens — validates it
against `GET /myself`, and stores it in the macOS keychain. On first
success it also fills in `default_assignee_account_id` in the config so
auto-created tickets get assigned to you.

Check things are working any time with:

```
tm auth status
```

## Commands

| Command | What it does |
|---|---|
| `tm init [--yes]` | Interactive wizard onboarding the current repo: backend choice, `.tskmstr.toml`, a work lane, status labels, and session assets, so `tm board` works immediately after; `--yes` accepts every default |
| `tm check [--quiet]` | Read-only drift report: does this onboarded repo's `schema_version` stamp, asset presence, and expected config keys match what the running tskmstr expects, and is thatch installed, current, and suited to the runner when prompts name its skills? Never writes anything or diffs asset content. `--quiet` is a stamp-and-required-keys fast path for direnv: silent when current, one nudge line per finding when not. Exits `0` up to date (recommended keys are advisory), `1` drift found, `2` error |
| `tm update [--yes]` | Apply `tm check`'s additive fixes: scaffold missing lane prompts and subagent definitions, write suggested values for missing config keys (one confirmation), bump the `schema_version` stamp, and offer the agent-assisted setup session for only the new assets (`--yes` skips it). Never overwrites existing files or config values; unfixable drift is reported with `tm check`'s exit codes |
| `tm auth login` | Bootstrap config if needed, validate a Jira API token, store it in the keychain |
| `tm auth status` | Report config, token source, and whether Jira auth + the default project resolve |
| `tm ticket <KEY>` | Associate Jira issue `<KEY>` (e.g. `PROJ-123`) with the PR open for the current branch |
| `tm ticket create [--title] [--body] [--status <STATUS>\|--no-transition] [--audited [--audit-notes]]` | Create a new ticket in the configured default project. No PR required or touched. `--audited` also records a passing audit so `tm ready` can pick it up |
| `tm ticket create --epic [--title] [--body]` | Create an epic instead of a task. Conflicts with `--parent` (epics are not nested). Backend-dependent (see the note below the table) |
| `tm ticket create --parent <EPIC> [--title] [--body]` | Create the ticket under epic `<EPIC>`, which must be an epic. Backend-dependent |
| `tm ticket transition <KEY> <STATUS>` | Move ticket `<KEY>` to `<STATUS>`. Fails (non-zero exit) if no transition matches or the Jira API call fails |
| `tm ticket transition <KEY>` | List ticket `<KEY>`'s current status and available transitions |
| `tm ticket assign <KEY> <NAME>` | Assign ticket `<KEY>` to the assignable user matching `<NAME>` (exact displayName match, else an unambiguous substring match). Fails if no user or more than one matches |
| `tm ticket assign <KEY> --me` | Assign ticket `<KEY>` to you (cached account ID from `tm auth login`, or the Jira `myself` endpoint) |
| `tm ticket assign <KEY> --unassign` | Clear ticket `<KEY>`'s assignee |
| `tm ticket rank <KEY> --above <OTHER>` | Rank ticket `<KEY>` above `<OTHER>` in Jira's native backlog rank |
| `tm ticket rank <KEY> --below <OTHER>` | Rank ticket `<KEY>` below `<OTHER>` in Jira's native backlog rank |
| `tm ticket link <KEY> --blocks <OTHER>` | Create a `Blocks` link: `<KEY>` blocks `<OTHER>` |
| `tm ticket link <KEY> --blocked-by <OTHER>` | Create a `Blocks` link: `<KEY>` is blocked by `<OTHER>` |
| `tm ticket link <KEY>` | List `<KEY>`'s existing links, of any link type |
| `tm ticket unlink <KEY> <OTHER>` | Remove the `Blocks` link(s) between `<KEY>` and `<OTHER>`, either direction |
| `tm ticket parent <KEY> <EPIC>` | Put `<KEY>` under epic `<EPIC>`. Fails if `<EPIC>` is not an epic or `<KEY>` is one. Backend-dependent |
| `tm ticket parent <KEY> --clear` | Take `<KEY>` out from under its epic. Backend-dependent |
| `tm ticket parent <KEY>` | Print the epic `<KEY>` sits under, or that it has none. Backend-dependent |
| `tm ticket children <EPIC>` | List the tickets under `<EPIC>`, one `KEY  STATUS  SUMMARY` line each. Backend-dependent |
| `tm ticket update <KEY> --body <BODY>` | Replace ticket `<KEY>`'s description with `<BODY>` (GitHub-flavored Markdown, converted to Jira's ADF format) |
| `tm ticket comment [<KEY>] [--body <TEXT>] [--pr]` | Post a comment to ticket `<KEY>` (inferred from the current branch's PR if omitted); `--pr` also posts it to the current branch's PR |
| `tm ticket audit <KEY>` | Print `<KEY>`'s summary, status, assignee, links, last recorded audit (plus its usage, if any), and description — the material for an audit conversation |
| `tm ticket audit <KEY> --record <ready\|needs-work> [--notes]` | Record an audit verdict for `<KEY>` (offline; never touches Jira) |
| `tm ticket retro <KEY> --clean` | Record that `<KEY>` shipped clean, with no known production defect (offline; never touches Jira) |
| `tm ticket retro <KEY> --defect --severity <minor\|major\|critical> [--note]` | Record that `<KEY>` shipped a production defect, with its severity, then offer a session that saves the lesson as a thatch memory (see `[work.retro]`) |
| `tm ticket search <TEXT>` | Search the configured default project for open (non-`Done`) tickets matching `<TEXT>`, most recently updated first |
| `tm ready [--json]` | List your To Do tickets in rank order, each marked ready, stackable (on which branch), needs audit, waiting (on a blocker's live lane run), or blocked (and why), with how many others each unblocks; `--json` for scripts |
| `tm ready <KEY>` | Check whether ticket `<KEY>` (any assignee, any status) is ready, stackable, not audited, waiting, or blocked. Exits `0` (ready), `3` (stackable), `4` (not audited), or `1` (waiting/blocked/error) |
| `tm graph [EPIC] [--json \| --mermaid \| --html]` | Show the epic unlock graph: every open epic (plus Done epics linked to one) with its `(done/total)` child progress and which epics it unlocks or is unlocked by. Record "A unlocks B" with `tm ticket link A --blocks B`. `EPIC` scopes it to the epics connected to that one; `--json` prints the versioned document described in [docs/graph-format.md](docs/graph-format.md), `--mermaid` a flowchart, and `--html` a self-contained page that colors each epic by availability and shows its child progress (`tm graph --html > plan.html` to share it; it needs no network). Unlocks cycles warn on stderr and still exit `0` |
| `tm pr create [--title] [--body] [--base] [--auto-ticket]` | Open a PR for the current branch and associate a ticket |
| `tm pr status [--auto-ticket]` | Report the PR open for the current branch and its associated ticket |
| `tm pr watch <KEY> [--foreground]` | Poll `<KEY>`'s open PR until its review bots have posted (or the PR merges/closes), detached by default; `--foreground` runs the poll loop in this process |
| `tm merge <KEY>... [--allow-red-base]` | Rebase, merge, and locally sync `<KEY>`'s open PR (refuses while the base branch's head commit has a failed check unless `--allow-red-base`, fetch, auto-rebase onto its base, agent-assisted conflict resolution if needed, `gh pr merge`, local base fast-forward, worktree/branch cleanup, finishing the ticket's live runs, archive-then-kill of the `tm-<scope>-<key>` tmux session, `status_on_merge`, stale `tm:status/*` label sweep on a closed GitHub issue, then the same for stacked PRs already merged into its branch, then a short headless agent session that archives the merged branch's thatch memories). Several keys merge as a batch sharing one conflict session, stacked parents first. A stacked PR whose parent already merged has its base switched to where the parent landed; one stacked on an open parent offers to merge the parent too (`--with-parents` / `--no-parents` answer without asking). Exits `0` (merged), `2` (a conflict session never resolved — rebase left in progress), or `1` (error). See "Merging a ticket's PR" below |
| `tm merge --queue <KEY>...` / `--unqueue <KEY>...` | Add tickets to, or remove them from, the repo's merge queue instead of merging now. The dispatch tick merges them in order once each is ready, autopilot on or off. See "The merge queue" below |
| `tm drift [KEY...] [--fix] [--stall-hours <N>]` | List tickets whose tracker status has drifted from what their lane runs and PRs did, across every project the run store has lane runs for: finished work still in To Do, merged PRs whose ticket isn't done, running lanes on a To Do ticket, and in-progress tickets with no live run or open PR for more than `N` hours (default 24). Read-only by default; `--fix` applies each finding's `status_on_*` transition (stalled tickets are never moved), and `KEY...` restricts listing and fixing to those tickets. See "Ticket/run status drift" below |
| `tm usage` | Print the stored usage snapshots (5-hour / 7-day utilization per agent) with their source, age and reset time — what the usage gate sees. See "Usage snapshots" below |
| `tm usage statusline [-- <command...>]` | Claude Code statusline shim: save the stdin payload's `rate_limits` as usage snapshots (at most every 30s), then run `<command...>` with the same stdin and print its output unchanged. Recording errors never change the output or exit code (`TM_DEBUG=1` prints them on stderr). See "Usage snapshots" below |
| `tm dispatch tick [--scope S \| --all] [--json]` | Run one autopilot dispatch pass for the current repo, one scope, or every scope that is on or has queued merges. Exits `0` even when a scope is off, locked, or refused by a gate; `1` only when a scope can't tick. See "Running autopilot without a TUI" below |
| `tm dispatch on\|off [--scope S \| --all]` | Turn autopilot on or off. `on` inside a repo also records the repo for `tick --all`; `off --all` is the kill switch |
| `tm dispatch status` | Per scope: on or off, running lanes, last tick, time since the last launch, the refusal blocking it now (with how long it has lasted) or why it has nothing to launch, the newest automerge, and the merge epic and merge queue |
| `tm` / `tm board` | Open the interactive TUI board of your assigned tickets |
| `tm runs [--kind <KIND>]` | List every recorded run in a table, optionally restricted to one `kind` (`lane`, `audit`, `create`, `review-fix`, `auto-review`, `review-watch`, `bugbot-cleanup`, `merge-conflict`, `setup`, `walkthrough`) |
| `tm runs --by-outcome [--kind <KIND>]` | Print cost totals grouped by bot-findings outcome (not measured / clean / findings) instead of listing individual runs |
| `tm runs --by-retro [--kind <KIND>]` | Print cost totals grouped by shipped-ticket retro verdict (clean / defect, from `tm ticket retro`) instead of listing individual runs; tickets with a recorded verdict but no run are counted separately rather than as a `$0` run |
| `tm runs start --ticket <KEY> --lane <LANE> --worktree <PATH> [--branch] [--pid] [--kind <KIND>]` | Record the start of a run (`--kind` defaults to `lane`); prints the new run id |
| `tm runs finish <RUN_ID> --status <STATUS> [...] [--model-usage <JSON>] [--findings-count <N>]` | Record a run's terminal outcome (`done`/`failed`/`blocked`/`review`/`interrupted`), optionally with the authoritative per-model token/cost breakdown and/or the number of unresolved bot review findings (`0` for measured-clean; omit to leave it unmeasured). Refuses a `hibernated` run unless `--force` is passed |
| `tm runs event <RUN_ID> --kind <KIND> [--detail <JSON>]` | Append a telemetry event to a run and bump its heartbeat |
| `tm runs reap [--stale-after <MINS>]` | Mark abandoned runs as terminal: a dead recorded pid or killed tmux session immediately (as `interrupted`), a stale signal-less heartbeat otherwise (as `failed`). Also hibernates interactive runs idle past `[work] idle_hibernate_mins`; see "Hibernating idle interactive runs" below |
| `tm runs kill-safety <SESSION>` | Classify how dangerous killing a tmux session would be (`live-run`/`root-session`/`safe`/`unknown` on line 1, reason on line 2), for the session picker's kill confirmation — see `docs/decisions/0005-kill-safety-classification.md` |
| `tm runs show <KEY> [--kind <KIND>] [--json]` | Print the latest run for a ticket (optionally restricted to one `kind`), its latest checklist (if any), and its event timeline (newest first); `--json` prints one machine-readable JSON object instead (see below) |
| `tm runs resume <KEY>` | Print the session id of the latest run of a ticket, for `claude --resume`; warns on stderr (without blocking) if that run's status is terminal, pointing at `tm runs reopen` |
| `tm runs reopen <ticket-or-run-id> [--kind <KIND>] [--to queued\|running\|blocked]` | Reopen a finished run (status `done`/`failed`/`interrupted`) so it's actionable again — clears `ended_at`/`pid`/`heartbeat_at` and moves `status` to `--to` (default `queued`); `--to blocked` is for repairing a run mislabeled `done` when it was actually blocked |
| `tm runs register --kind <KIND> <KEY>` | Adopt (or start) a run for `<KEY>` under `<KIND>`, for a skill invoked directly rather than through `tm ticket audit`/`create` (no-op if `CLAUDE_CODE_SESSION_ID` is unset) |
| `tm runs watch` | Live kanban board of every run, polling the local run db; `s` attaches to a run's session, `f`/`F` filter by kind/scope, and `Tab` switches to `tm overview` |
| `tm overview [--json]` | Cross-project attention queue: one row per ticket with a run, most urgent first, under a per-project counts strip; `c` toggles lifecycle columns, `s` attaches, `v`/`L` show the run detail/log, `B` opens `tm board` for the row's repo in a new tmux window, `V`/`F`/`M`/`Space` review, fix and merge in the row's own repo, `Tab` switches to `tm runs watch`; `--json` prints the rows once for other tools (see "`tm overview --json`" below) |
| `tm runs logs <ticket-or-run-id> [--kind <KIND>] [--tail <N>] [--follow] [--transcript]` | Print (`--tail`, default 200 lines) or follow (`--follow`, like `tail -f`) a run's detached-process log file, `--transcript` adds the agent's messages and tool calls, or an interactive run's Claude Code transcript as readable text |
| `tm runs scrollback <KEY> [--window <NAME>]` | List a ticket's archived tmux scrollback (one line per window: captured-at, window, file), or print one window's newest archive. Written by `tm merge` and `tm work clean` just before they kill the ticket's session; see "Archived scrollback" below |
| `tm work new <name> [branch] [--from base]` | Provision a lane's worktree (if missing) and start/attach its tmux session |
| `tm work remove <name>` | Kill the worktree's tmux session (if any) and remove the worktree |
| `tm work list` | List every current tmux session with a worktree/session kind column |
| `tm work restore` | Recreate tmux sessions for every existing worktree that doesn't already have one running |
| `tm work session <KEY>` | Rebuild `<KEY>`'s `tm-<scope>-<key>` tmux session and its windows from the ticket's recorded runs — after a reboot, a `tmux kill-server`, or an accidental `kill-session`. Only runs still in flight come back; never attaches, and does nothing to a healthy session. See "Per-ticket tmux sessions" below |
| `tm work clean <KEY>` | Finish with `<KEY>`: archive each window's scrollback, then one `kill-session` on `tm-<scope>-<key>`, plus one worktree removal (including one an audit provisioned). Only a path under the configured worktree root is ever removed, so an audit run's `[work.audit].dir` is never touched |
| `tm work sweep [KEYS...] [--merged] [--closed] [--yes]` | Clean many tickets in one pass: mark them by key and/or every ticket whose PR is merged or closed, confirm once, then run `tm work clean` for each. Live runs, root sessions, and dirty worktrees are skipped; exits 1 when any ticket failed. See "Sweeping many tickets" below |
| `tm work start [<dir>]` | Attach to (or create) the tmux session for `<dir>`, defaulting to `cwd` |
| `tm work run <lane> [ticket] [--from] [--model] [--max-turns] [--permission-mode] [--prompt] [--headless] [--fg]` | Provision (if needed) and run one Claude Code session for a configured lane, tracked in `tm runs`; interactive in a `work` window of the ticket's `tm-<scope>-<key>` tmux session by default, `--headless` runs the autonomous `claude -p` pass under a detached supervisor, `--fg` runs that headless pass synchronously |
| `tm work hooks install --user [--dry-run]` | Install tm's `Stop`/`SubagentStop`/`SessionEnd` telemetry hooks into your own Claude Code settings, so interactive `tm ticket audit`/`tm ticket create` sessions get usage tracking too (see below) |
| `tm review fix <KEY> [--headless] [--fg]` | Dispatch a Claude fix pass over the `vdiff` review comments captured for `<KEY>`'s lane-run worktree, tracked as a `review-fix` run on that same worktree and branch. The agent triages the comments with `thatch-review-response`, fixes the ones that hold up, declines the rest with a one-line reason, and posts nothing to GitHub; interactive in a `fix` window of the ticket's `tm-<scope>-<key>` session by default (a repeat pass becomes `fix-2`), `--headless` uses the detached supervisor, `--fg` runs synchronously. Exits `0` (dispatched), `3` (no comments captured, no run created), or `1` (error) |
| `tm review auto <KEY> [--foreground]` | Run thatch auto-review rounds over `<KEY>`'s lane-run branch: each round is an interactive `auto-review` run in a `review` window of the ticket's `tm-<scope>-<key>` session (`review-2` for round 2). Its confirmed findings are appended to the worktree's vdiff comment store, and findings at or above `[work.auto_review].fix_threshold` start an interactive `tm review fix` pass in a `fix` / `fix-N` window. The loop waits for each step's signal file for up to `round_timeout_mins` and leaves the windows open. Stops on a clean round, or flags the round for review at `max_review_rounds` or when a step never signals. Detaches by default, logging to `~/.local/state/tskmstr/auto-review/<key>.log`; see "Auto-review" below |
| `tm review ci-fix <KEY>` | Start one fix pass over the failing CI checks on `<KEY>`'s PR, as an interactive `review-fix` run in a `fix` / `fix-N` window of the ticket's `tm-<scope>-<key>` session, with the failing checks' logs in its prompt. Starts nothing while a check is still running or when none failed. Ignores `max_fix_rounds`; see "Fixing failing CI" below |
| `tm review import <KEY> [--fix]` | Import the unresolved human review threads on `<KEY>`'s PR into the worktree's vdiff comment store, once each, skipping review bots and comments tm or vdiff posted. `--fix` then runs `tm review fix <KEY> --fg` unless the ticket is at `[dispatch] max_fix_rounds`; see "Importing a GitHub review" below |

**Epics and parents are backend-dependent.** The `--epic`/`--parent` create flags, `tm ticket parent <KEY> <EPIC>`/`--clear`, and `tm ticket children` go through the ticket backend, and both backends support them. In Jira, an epic is an issue of type `Epic` (or whatever `epic_issue_type` names, see "Configuration"), a child points at its epic through Jira's `parent` field, and `tm ticket children` lists every ticket under the epic, done ones included, in backlog rank order. In GitHub, an epic is an issue labeled `tm:epic` (`tm backend init-labels` creates the label), and a ticket's epic is its GitHub sub-issue parent. `tm ticket create --parent` creates the issue and then adds it as a sub-issue; if that second step fails, the error names the created issue so you can retry with `tm ticket parent`. Sub-issues can live in other repos: `tm ticket children` lists such a child as `owner/repo#N`, which is display-only, so `tm` won't accept it as a ticket key. A parent always means "this epic is made of these tickets"; ordering between epics is a `Blocks` link (`tm ticket link`).

## Ticket/run status drift (`tm drift`)

Every status move tskmstr makes (`status_on_create`, `status_on_run_start`,
`status_on_pr`, `status_on_merge`) is a one-shot, advisory transition fired
by one command. A key left unset, a transition that fails with a warning, or
a bypass path (an interactive agent running `gh pr create` itself, a PR
merged in the GitHub UI) leaves the ticket behind, and nothing corrects it later. `tm drift` is
the safety net that shows when that has happened:

```
$ tm drift
vocalfry
  GH-17 [In Review] PR merged, ticket not done (run: done, pr: merged) -> Done
1 drifted ticket(s) across 6 project(s). Run `tm drift --fix` to apply the suggested transitions.
```

Each finding names the transition `--fix` would apply: the repo's
configured `status_on_*` key for the hook that should have fired, falling
back to `In Review` / `Done` / `In Progress`. Review the list before fixing.
A PR written with `Refs #N` rather than `Closes #N` may intentionally leave
its ticket open, so use `tm drift --fix KEY...` to move only the tickets you
agree with. Stalled tickets are listed but never moved. The full drift
matrix (every hook, every bypass path) is in
`docs/plans/gh-80-status-drift.md`.

A done ticket whose lane run is still live after its PR merged is listed
as `PR merged, lane run still live`. This happens when the merge closed the
ticket. `--fix` does not touch it. An open ticket in the same state is
listed as `PR merged, ticket not done`, with the live run in its run
column, and `--fix` moves it as usual. The dispatcher finishes such runs on its next tick (see
"Autopilot dispatcher"); with the dispatcher off, end the run with `tm runs finish
<id> --status done`.

## Usage snapshots (`tm usage`)

The usage gate reads each agent's latest 5-hour and 7-day utilization from
the `usage_snapshots` table in the run store. Headless claude lane runs
record a snapshot when they finish (source `stream`). `tm usage` prints
what is stored:

```
$ tm usage
AGENT    WINDOW      USED  SOURCE     STATUS          OBSERVED   RESETS
claude   five_hour    34%  statusline -               12s ago    in 3h12m
claude   seven_day     7%  stream     allowed         2h05m ago  in 4d5h
```

`USED` can exceed 100% under overage. A `RESETS` of `reset … ago` means the
window has rolled over since the snapshot was taken.

### Keeping snapshots fresh from your statusline

While you work interactively, Claude Code passes the current utilization
to your statusline command on every render. `tm usage statusline` saves it
(source `statusline`) and then runs your real statusline with the same
stdin bytes. Your statusline's output and exit code stay the same. Wrap the
existing `statusLine.command` in `~/.claude/settings.json` by putting
`tm usage statusline --` in front of it:

```json
{
  "statusLine": {
    "type": "command",
    "command": "tm usage statusline -- ~/.claude/statusline.sh"
  }
}
```

Everything after `--` runs as a program with its arguments, not through
a shell. If your current command is a shell snippet (pipes, `$(...)`,
quoting), wrap it in `sh -c`:

```json
"command": "tm usage statusline -- sh -c 'jq -r .model.display_name'"
```

With no command after `--`, the shim records the snapshot and prints
nothing.

- **It never fails the statusline.** A payload that isn't JSON, or a run
  store that can't be opened, is skipped and your command still runs. Set
  `TM_DEBUG=1` to see those errors on stderr.
- **Writes are throttled.** After a write, the shim skips writing for 30
  seconds and doesn't open the run store at all. The time of the last
  write is kept in `usage-statusline.stamp` next to `runs.db`.
- **It does nothing without `rate_limits`.** The payload has no
  `rate_limits` before the session's first API response, or under an API
  key, Bedrock or Vertex. Then nothing is recorded.

Writes are newest-wins against lane-run snapshots. See
`docs/plans/gh-113-proactive-usage-signal.md` for the signal's details.

## `tm runs`

`tm runs` inspects and records autonomous lane runs. Ticket data still lives
in Jira and process lifecycle is owned by whatever supervises the runner
(systemd, launchd, a shell loop) — `tm` never spawns or supervises a runner
itself; see `docs/decisions/0001-run-state.md`. State lives in a local
SQLite database at `$XDG_DATA_HOME/tskmstr/runs.db` (falling back to
`~/.local/share/tskmstr/runs.db` when `XDG_DATA_HOME` isn't set), or wherever
`run_db_path` in `config.toml` points instead.

A runner (or its hooks) is expected to call `start`/`event`/`finish` around
its own lifecycle:

```
run_id=$(tm runs start --ticket PROJ-123 --lane backend --worktree /path/to/wt --pid $$)
tm runs event "$run_id" --kind tool_use --detail '{"file":"a.rs"}'
tm runs finish "$run_id" --status done --session-id sess-abc --cost-usd 1.23 --num-turns 7
```

`tm runs reap` (also run automatically on `tm runs watch` startup and every
~30s while it's open, and on the board's status poll) marks a `running` run
terminal. A recorded liveness signal decides immediately: a dead recorded
pid, or a recorded-but-vanished hosting tmux session, marks the run
`interrupted` on the spot — so a ticket session killed from the session
picker frees its lane right away instead of blocking the board's `w` key
for the staleness window. A row with no such signal falls back to the old
rule: `failed` once its last heartbeat is older than `--stale-after`
minutes (default 10). An alive recorded pid always protects a run, however
stale.

`tm runs` also has a `MEM` column: a live run's current memory footprint, or
a finished run's peak. See "Memory footprint and the memory budget"
below for how it is measured.

### Hibernating idle interactive runs

An interactive run's agent sits at its prompt in its tmux window until
someone closes it, holding hundreds of MB the whole time. Every reap (the
board's poll, `tm runs watch`, `tm runs reap`) therefore also
**hibernates** interactive runs whose heartbeat is older than
`[work] idle_hibernate_mins` (default 120). Every hook event bumps the
heartbeat, so its age is the time since the agent last did anything.

```toml
[work]
idle_hibernate_mins = 120   # 0 turns hibernation off
```

Hibernating marks the run `hibernated`, then stops its agent with
`SIGKILL` and closes its window. `SIGKILL` gives the agent no chance to run
its session-end hook, so the run is never closed as `done`, and
`tm runs finish` refuses a hibernated run without `--force` anyway. The
reaper ignores hibernated runs.

Attaching to the ticket's session from the board (`a`, `b`, `s`, `m`), from
`tm runs watch`, or with `tm work session <KEY>` resumes it. tm reopens the
same conversation in a fresh window with the runner's resume flag and the
launch's original flags, and the run goes back to `running`.

Only runs tm can resume are hibernated: an interactive work or fix run
launched by tm, with a live recorded pid, a registered session id, and not
hosted in a project root session. Headless runs, audits, and sessions tm
did not launch are never touched. The kill-safety picker treats a
hibernated run as `live-run`.

### The `checklist` event convention

A `checklist` event reports a run's current todo list (Claude's own
checklist) so `tm runs watch` can show fine-grained progress rather than
just coarse status-column moves. `--detail` must be a full snapshot of the
whole checklist, not a diff — each new `checklist` event replaces the
previous one entirely, and `tm` always renders the newest one it can parse:

```
tm runs event abc123 --kind checklist --detail '{"items":[{"text":"write tests","done":true},{"text":"implement","done":false}]}'
```

`items` is a list of `{"text": string, "done": bool}` objects, in display
order. An event whose `detail` isn't valid JSON, or doesn't match this
shape, is skipped in favor of the next-newest `checklist` event that does
parse — a malformed emission never crashes the watch board, it just falls
back.

`tm runs watch` opens a full-screen kanban board of every run, one column
per status (Queued, Running, Blocked, Review, Done, Failed, Interrupted),
refreshing from the database every ~500ms. `h`/`l` move between columns, `j`/`k` move within
a column, `Enter` opens a floating window with the selected run's full
detail and event timeline (`j`/`k` scroll it, `Esc`/`q` closes it), `r`
refreshes immediately, and `q`/`Esc` quits when no detail window is open. A
`Running` card whose heartbeat is more than 10 minutes stale is marked with
a red `!`. A run's latest checklist (see above), if it has emitted one, is
rendered as a `[x]`/`[ ]` section above the event timeline in the detail
window, and as a terse `{done}/{total}` marker on its kanban card. `tm runs
show` renders the same checklist section, in the same place, for the
non-interactive one-shot view.

Both `tm runs show` and the watch detail window print the event timeline
newest first — the most recent event is always the first line, so you don't
have to scroll to see what a run just did.

The watch screen is also a cockpit, not just a dashboard (GitHub issue
#25). `s` attaches to the highlighted run's tmux session — `switch-client`
when the watch itself runs inside tmux, blocking `attach-session`
otherwise, the same inside/outside logic as the board's `s`. The session
name is resolved from the *run's own* recorded scope (the watch lists every
repo's runs, so the invoking repo's slug would be wrong for another repo's
card); legacy unscoped rows fall back to the invoking repo. A run whose
session no longer exists degrades to the tmux error on the status line with
the screen fully restored.

Before switching, the watch best-effort stamps the target session's
`@root_session` tmux user option with the name of the session the watch
client is in — the same producer contract as issue #19 (the external
session picker's jump-back key reads that option; see
jowi-dev/devtools#8), so one picker keypress returns from the run's
session to wherever monitoring happens. Outside tmux nothing is stamped:
detaching already lands back in the watch.

At volume, `f` cycles a kind filter (each distinct kind among the loaded
runs, then back to unfiltered) and `F` cycles a scope filter the same way;
active filters are pinned as a `Filter: ...` prefix on the status line so
a narrowed view is never mistaken for the whole. Filters only affect what
is shown — nothing is reloaded or discarded.

### `tm overview`: the cross-project attention queue

`tm overview` (GitHub issue #83, ADR-0009
`docs/decisions/0009-cross-project-overview.md`) answers "what do I touch
next" across every repo. Watch is per **run**; the overview is per
**ticket**: every run recorded for a `(scope, ticket)` collapses into one
row, placed in the most urgent stage its runs reach and sorted by that
stage, oldest first within it:

- **needs input**: a running session awaiting input, a hibernated one, or a
  running session waiting on a thatch chat reply (tagged `chat?`; see
  "Lane chat" below)
- **awaiting review** (GitHub issue #119): the machine is done and it is
  your turn. A run recorded the PR, the latest `tm pr watch` finished clean
  (or with findings whose bugbot-cleanup session has finished), nothing is
  live for the ticket, and nothing failed since the watch. `V` reads the
  diff, `F` sends it back for a fix pass, `M`/`Space` accepts it into the
  merge queue. The row shows how many fix passes it has had (`2 fixes`).
  `tm merge` records the merge on the watch, so a merged ticket drops out.
- **stuck**: the latest run failed, was interrupted, or is blocked, or a
  running run's heartbeat is more than 10 minutes stale
- **running**: a live run that needs nothing from you

The review, merge, and not-started stages need tracker and PR state and
light up once the per-repo poller lands (ADR-0009 slice 3); until then the
overview is built from the run db alone. Above the queue, one line per
project counts its rows by stage. Only tickets still in flight are shown:
one with a live run, or a run that ended in the last 7 days, so a ticket or
repo you stopped working on drops out on its own. A refresh reads only
those tickets' runs, so it stays fast however much history the run db
holds.

The top line is a system header (GitHub issue #86) that answers "can I
launch another lane":

```
8 lanes · cpu 240% of 10 cores · mem 6.2 GB of 32.0 GB · pressure normal · budget 9.0 GB of 24.0 GB · build slots 1/2
```

- **cpu**: the running lanes' summed CPU use, measured across each lane's
  whole process tree every ~2 seconds, in percent of one core, against the
  host's core count
- **mem**: the running lanes' summed memory footprint (the latest sample the
  reaper recorded), against the host's memory
- **pressure**: the kernel's memory-pressure level
- **budget**: what the running agents (every agent kind, not only lanes)
  count against `[work] memory_budget_gb`, computed the same way launch
  admission computes it (`off` with no budget configured)
- **build slots**: `[work] build_slots` held right now out of the total
  (`off` when unset or `0`)

A figure that can't be read on this platform shows as `?`. Footprint,
memory pressure, and CPU are read on macOS and Linux. The
line turns red when a new lane would be refused: warn or critical pressure,
or a budget the running lanes already fill. Budget and build slots come
from the config of the repo you launched `tm overview` from.

`j`/`k` move, `s` attaches to the highlighted ticket's session exactly as
watch's `s` does (routed by the row's own scope), `r` refreshes, and `q`
quits. `Tab` switches to `tm runs watch` in place and back again, keeping
the highlighted ticket: from the overview, watch lands on the run the row
stood for (or any visible run of the ticket); from watch, the overview
lands on the card's ticket.

`c` switches the queue to lifecycle columns and back (GitHub issue #85):
one column per stage, left to right in the order a ticket lives through
them (not started, running, needs input, awaiting review, needs review,
conflicted, ready to merge, stuck), each card tagged with its project. It
is the same rows as the queue, so nothing is refetched and the highlighted
ticket stays highlighted. In columns, `h`/`l` move between non-empty columns and
`j`/`k` within one. The layout is kept across `Tab` to watch and back.

The read actions route by the row itself (GitHub issue #87). `v` opens the
run detail window on the row's run and `L` pages that run's log, both by
run id, so they work for any repo. `B` opens `tm board` for the row's repo
in a new window of the tmux session the overview runs in. It needs the
repo's main checkout: the run's recorded `repo_root`, or for a run that
predates it, the repo its worktree belongs to while the worktree still
exists. When neither resolves, `B` stays disabled for that row and the
status line says why. Outside tmux, `B` says it needs tmux.

The board's write actions work here too (GitHub issue #88). Each one runs
in the highlighted row's own repo, not the directory you started `tm
overview` from:

- `V` opens the ticket's latest run worktree in `vdiff`.
- `F` dispatches `tm review fix <key>` in the row's repo.
- `M` asks to confirm, then runs `tm merge <key>` in the row's repo. It
  needs a known PR: a run that recorded a PR URL, or a PR stage from the
  tracker.
- `Space` adds the row to a merge batch, with the same gate as `M`. With
  anything batched, `M` confirms the whole batch and runs one `tm merge K1 K2
  …` per repo, because a batch shares one conflict session and that session
  lives in one repo. Batched rows show `+` after the key.
- `+` adds the row's ticket to its repo's merge queue, or removes it, and
  `Q` opens the merge queue view (see "The merge queue" below).

A row needs its repo root. Runs started before the `runs.repo_root` column
existed don't have one, so their actions stay disabled and the status line
says why.

`P` turns autopilot on or off for the highlighted row's repo (GitHub issue
#116). A project with autopilot on ends its strip line with its state, and
the system header counts those projects. See "Running autopilot from the
TUI" below.

#### `tm overview --json`

`tm overview --json` (GitHub issue #284) prints the overview's rows once as
a JSON document and exits without opening the screen. Other tools can read
each ticket's stage from it instead of re-deriving the stage from the run
db. The screen and the JSON use the same loader, so a row's stage always
matches what the screen shows, including needs input for a running lane
waiting on a thatch chat reply.

The command reads the local run db, runs `thatch chat` to read local chat
state (one roster lookup plus two tail reads per running lane that has
joined chat; none without `thatch` on `PATH`), and runs `git` for a
worktree with no recorded repo root. It makes no network calls, so polling
it every couple of seconds stays cheap.

```json
{
  "schema_version": 1,
  "generated_at": "2026-12-27T18:10:02Z",
  "rows": [
    {
      "scope": "github:jowi-dev/tskmstr",
      "ticket": "GH-284",
      "stage": "needs_input",
      "stage_age_secs": 484,
      "run_id": 489,
      "run_status": "running",
      "kind": "lane",
      "tmux_session": "tm-jowi-dev-tskmstr-gh-284",
      "worktree": "/home/jowi/Worktrees/tskmstr/gh-284",
      "repo_root": "/home/jowi/Projects/tskmstr",
      "pr_url": null,
      "awaiting_reply": true
    }
  ]
}
```

- `schema_version`: the format version, currently `1`. Adding a field
  keeps the number; removing, renaming, or changing the meaning of a field
  bumps it.
- `generated_at`: when the rows were built, in UTC.
- `rows`: one row per ticket, most urgent first, in the screen's queue
  order.
  - `scope`: the ticket's project, such as `github:owner/repo`.
  - `ticket`: the ticket key.
  - `stage`: one of `needs_input`, `awaiting_review`, `ready_to_merge`,
    `needs_review`, `conflicted`, `stuck`, `running`, `not_started`. The
    stages are described above. For now the overview reads only the run
    db, so `--json` prints only `needs_input`, `awaiting_review`,
    `needs_review`, `stuck`, and `running`. Today `needs_review` comes
    from a run that finished with status `review`. The values
    `ready_to_merge`, `conflicted`, and `not_started` are reserved. They
    will appear once the overview reads tracker and PR signals.
  - `stage_age_secs`: seconds the ticket has been in that stage, `0` when
    unknown.
  - `run_id`, `run_status`, `kind`: the run the stage came from, its status
    as stored in the run db (such as `running` or `hibernated`), and its
    kind (such as `lane` or `review-fix`).
  - `tmux_session`: the tmux session that hosts the run, `null` for a
    headless run.
  - `worktree`: the run's worktree.
  - `repo_root`: the main checkout of the ticket's repo, `null` when it
    can't be resolved.
  - `pr_url`: the newest PR URL any of the ticket's runs recorded.
  - `awaiting_reply`: whether the run is waiting on a thatch chat reply.

There is no watch or streaming mode; run the command again to refresh.

### `Interrupted` vs. `Failed`, and recovering a run

`Failed` means the agent ran and reported failure (a non-zero `claude` exit,
or an explicit `is_error: true` in its result). `Interrupted` means the run's
outcome couldn't be determined at all — its result JSON didn't parse, or it
parsed but never got an `is_error` field one way or the other. That absent
field is exactly the shape a mid-run event like a usage-limit forced model
switch can leave behind: the turn ends gracefully (`claude` exits 0) but
never records whether it succeeded, and treating that silence as success is
what used to mark a still-in-flight ticket `done`.

If a run lands on `Interrupted` (or was wrongly marked `done`/`failed`) and
you want to pick it back up, reopen it first:

```
tm runs reopen PROJ-123          # or a numeric run id; --to defaults to queued
tm runs resume PROJ-123          # claude --resume <the printed session id>
```

`tm runs reopen` only accepts a run whose status is already terminal
(`done`/`failed`/`interrupted`) — reopening a `queued`/`running`/`blocked`/
`review` run is a hard error, since those aren't finished yet. It defaults to
`--to queued` rather than `--to running`: reopening straight to `running`
would leave a pid-less row that `tm runs reap` could immediately re-mark
failed once its (inherited, already-old) `started_at` looks stale.
`tm runs resume` still works on a terminal run without reopening it first —
it just warns on stderr and points here, without blocking.

`--to blocked` is a repair target rather than a "make it actionable again"
one: use it when a run's `done`/`failed`/`interrupted` status is simply
wrong and the run is actually `blocked` (e.g. a run a bug mislabeled — see
below), not when you want to resume work on it.

#### Precedence when a run finishes itself

A headless lane run's in-session agent can finish its own run mid-session
with a deliberate status, e.g. `tm runs finish 18 --status blocked --blocker
"waiting on PROJ-408"`, before `claude -p` exits. When `tm work run`'s
supervisor then observes that exit, its own inferred status only wins over
that deliberate one when it's an unambiguous crash signal — a non-zero exit,
or an explicit `is_error: true` in the result JSON — which always marks the
run `Failed` regardless of what the session already set. An exit-0
`Done`/`Interrupted` classification, by contrast, defers to any status the
session already recorded: it fills in the telemetry only the supervisor
can see (turns, cost, session id, transcript, PR URL) without touching
`status`. This matters because a run finished twice used to always let the
second (supervisor's) write win outright, silently overwriting a
deliberate `blocked` status back to `done`.

### Log files

Every detached process (`tm pr watch <KEY>`, `tm work run <lane> ...
--headless`, and an unattended lane's awaiter) redirects its
stdout/stderr to a log file, recorded on the run row as `log_path`:

- `tm pr watch` (`kind = review-watch`): `<home>/.local/state/tskmstr/review-watch/<lowercased key>.log`
- `tm work run --headless` (`kind = lane`): `<state_dir>/<worktree name>-<timestamp>.log`, printed as the `log` line when the run starts
- `tm work run --unattended` without `--headless` (`kind = lane`, the
  dispatcher's launch): the same `<state_dir>/<worktree name>-<timestamp>.log`,
  holding only the lane awaiter's own lines (`tm work __await-lane`; see
  [Autopilot dispatcher](#autopilot-dispatcher-dispatch)). The agent's output is its window's scrollback.

Attended interactive runs (`tm work run` and `tm review fix` without
`--headless` or `--unattended`) have no log file: their output is the tmux
window's scrollback, and their prompt is kept at
`<state_dir>/<worktree name>-<timestamp>.prompt.md`. `tm runs show`
remains the durable record of what happened.

For `tm work run`, that file can already have content in it by the time the
detached process's stdio is redirected there: the blocked-ticket
branch-off decision (stacking this run's branch on a blocking ticket's PR
instead of the normal base — see [The stack decision](#the-stack-decision)
below, shared verbatim with `tm ready`) resolves before a run row even
exists, and any warning or error it produces is appended to this same log
file as soon as its path is known — not just printed to the invoking
terminal, which for a detached run is gone the moment its launching shell
closes. A permanent `gh` failure during that resolution (see below) fails
the run outright, and that failure is logged here too before it propagates.

`tm runs logs <ticket-or-run-id> [--kind <KIND>] [--tail <N>] [--follow] [--transcript]`
resolves a run the same way `tm runs reopen` does (numeric row id, or ticket
key optionally disambiguated with `--kind`) and prints its log:

```
tm runs logs AX-408                    # last 200 lines
tm runs logs AX-408 --kind review-watch --tail 500
tm runs logs AX-408 --follow           # like tail -f
tm runs logs AX-408 --follow --transcript  # plus the agent's tool calls
```

A headless run's log holds only tm's own status lines; everything the agent
does goes to its output stream, the `.json` file beside the log.
`--transcript` prints that stream too, one readable line per message or
tool call (`→ Bash cargo test`, `✗ tool error: ...`, `result: done`),
rendered by the run's agent adapter. If the run falls back to another
agent, the stream starts over in that agent's format and `--follow`
starts over with it. Without `--follow` it prints the last `--tail` rendered lines
after the log tail; a stream that doesn't exist yet prints nothing extra.

Runs started before the `log_path` column existed have it as `NULL`; for
`kind = review-watch` specifically, `tm runs logs` falls back to the same
by-convention path above, so even a run predating this feature stays
viewable. Other kinds have no derivable fallback (a lane run's filename also
bears a worktree name and timestamp that don't survive anywhere recoverable)
and fall through to the transcript fallback below. A zero-byte log file
(the poll loop having emitted nothing) is reported distinctly too, pointing
at `tm runs show <KEY>` for the recorded event timeline. On the board,
pressing `L` on a ticket opens its latest run's log in `less` the same way
`a`/`b` attach to a live tmux session.

Interactive runs (an agent session in a tmux window rather than a detached
process) have no detached log at all. For those, `tm runs logs` prints the
run's Claude Code transcript as readable text instead: user and assistant
messages, with tool calls (`  -> Bash cargo test`) and their results
(`  <- result: ...`) in brief; thinking blocks and bookkeeping entries are
left out. `--tail` counts rendered lines, and `--follow` renders new
messages as they land. The transcript is found via the path the SessionEnd
hook records on the run (`tm runs finish --transcript`), or, failing that,
by the run's session id under `$CLAUDE_CONFIG_DIR/projects/*/<session>.jsonl`
(`$CLAUDE_CONFIG_DIR` defaults to `~/.claude`). The session-id lookup is
what keeps it working for runs whose SessionEnd hook never fired, such as
those hibernated by the idle sweep or cleaned up by `tm merge`: Claude
Code's transcript file outlives the killed session. The transcript is read
by the agent that recorded the run (falling back to the configured `[agent]
runner` for rows that recorded none), so a claude run still renders under an
opencode config. Only Claude Code transcripts are supported: an opencode run
with no log still reports the distinct "no recorded log path or transcript"
error, as does any run with neither a log nor a transcript.

### Per-model token/cost usage

Two complementary sources feed the "Model usage" breakdown shown by `tm runs
show` and the watch detail window:

- **Live snapshots, via `usage` events.** A runner's Stop hook can report
  running token counts the same way it reports a checklist: a full snapshot
  each time, latest-parseable-wins, garbage-tolerant.

  ```
  tm runs event abc123 --kind usage --detail '{"models":{"claude-fable-5":{"inputTokens":146,"outputTokens":58564,"cacheReadInputTokens":6535803,"cacheCreationInputTokens":203983}}}'
  ```

  `models` maps model name to `{inputTokens, outputTokens,
  cacheReadInputTokens, cacheCreationInputTokens}` (all default to `0` if
  omitted). These live events never carry `costUSD` — cost isn't known until
  the run finishes.

- **The authoritative breakdown, via `tm runs finish --model-usage`.** A
  runner wrapper passes the `claude -p` result's `modelUsage` map verbatim
  (a bare object, no `"models"` wrapper) when the run ends:

  ```
  tm runs finish "$run_id" --status done --model-usage '{"claude-fable-5":{"inputTokens":146,"outputTokens":58564,"cacheReadInputTokens":6535803,"cacheCreationInputTokens":203983,"costUSD":12.996}}'
  ```

  Unlike every other `finish` flag, `--model-usage` is validated eagerly:
  since `finish` is an explicit, one-shot command (not a best-effort hook),
  a value that isn't a JSON object is a hard error and nothing is stored.
  Omitting the flag leaves any previously recorded `model_usage` untouched,
  same as `finish`'s other optional flags.

`tm runs show` and the watch detail window render a `Model usage` section
using the authoritative column when the run has finished with one, falling
back to the latest `usage` event's live snapshot (labeled `Model usage
(live)`) while the run is still running; the section is omitted entirely
when neither is available. Cache tokens are always shown alongside
input/output — on a cache-heavy run they dominate the real cost, and hiding
them would misrepresent it:

```
Model usage
claude-fable-5   $13.00  out 58.6k, in 146, cache-read 6.5M, cache-write 204.0k
claude-sonnet-5  $2.81   out 30.7k, in 150, cache-read 5.4M, cache-write 191.0k
total            $15.81
```

The `total` line is only added when at least one model carries a `costUSD`
(i.e. the authoritative column, never a live snapshot). A `usage` event also
gets a compact one-line rendering in the event timeline itself, e.g. `fable-5
89.2k out / sonnet-5 30.7k out` (a leading `claude-` is stripped from each
model name for brevity).

#### Estimated cost for interactive sessions

Lane runs (`tm work run`) get their cost straight from `claude -p`'s
authoritative `modelUsage.costUSD` — no guessing involved. Interactive
sessions (`tm ticket audit`, `tm ticket create`) have no equivalent: a Claude
Code transcript's `assistant` turns carry only token counts, never a dollar
figure, so `tm` derives an approximate cost from a small per-model price
table (`src/runs/pricing.rs`) instead. That table is a hand-maintained
estimate, not a vendor price list, and needs manual updates if pricing
changes — see its module docs for how the current rates were derived.

Every place a cost like this appears, it is marked so it can never be
mistaken for an authoritative figure:

- In `tm runs show`'s `cost` header line and `Model usage` section, an
  estimated cost gets a leading `~` (`cost ~$3.28 / 12 turns`, `Model usage
  (estimated)`), including any `total` line that sums in at least one
  estimated entry.
- In `tm runs show --json`, each model's object in `models` carries
  `"estimated": true` when its `costUSD` was derived rather than reported,
  and the top-level `model_usage.source` is `"estimated"` (a third value
  alongside `"final"` and `"live"`) whenever any model in the authoritative
  column is.

This estimation happens automatically when an audit/create session's run
finishes — either explicitly (`tm runs finish --model-usage <JSON>` fills in
any model missing a `costUSD`) or implicitly (recording an audit verdict
rolls up whatever `usage` events were recorded during the conversation the
same way). It never overwrites a `costUSD` that's already present, and never
estimates a model absent from the price table.

### Friendly event rendering

`tool`, `checklist`, and `usage` events render as a short human-readable
summary instead of raw detail JSON, in both `tm runs show` and the watch
detail window:

- A `tool` event's `detail` is `{"tool": string, "summary"?: string,
  "agent"?: string}` — `summary` and `agent` are optional (older events may
  carry only `tool`). It renders as the tool name, prefixed with
  `[<agent>]` when `agent` is present, suffixed with ` — <summary>` when
  `summary` is present: `{"tool":"Bash","summary":"cargo test"}` renders as
  `Bash — cargo test`; `{"tool":"Read","summary":"src/main.rs","agent":
  "Explore"}` renders as `[Explore] Read — src/main.rs`.
- A `checklist` event renders as `{done}/{total} done`, using the same
  `items` shape as the checklist section above.
- A `usage` event renders as `{model} {out} out`, joined by ` / ` for
  multiple models, using the same `models` shape as the per-model usage
  section above (see "Per-model token/cost usage").

Any other event kind, or a `tool`/`checklist` event whose `detail` doesn't
match the shape above, falls back to the raw `{at}  {kind}  {detail}` line
used before this convention existed.

`tm runs show` also prints a `Tools: <name> ×<count>, ...` summary line —
counting every `tool` event by tool name, sorted by count descending then
name ascending — right after the run's header fields and before the
checklist section, omitted entirely when the run has emitted no `tool`
events. The watch detail window shows the same line in its header block.

### `tm runs show --json`

`tm runs show <KEY> --json` prints a single pretty-printed JSON object to
stdout instead of the rendering above, and nothing else (errors, e.g. an
unknown ticket, still go to stderr with a non-zero exit). It's meant for
scripts and LLM tooling that would otherwise have to parse the human-oriented
prose.

Two things differ deliberately from the human rendering:

- **`events` is oldest-first** (chronological order), not newest-first — the
  newest-first reversal `tm runs show` uses is a display-only convenience.
- **Each event's `detail` is the raw stored string verbatim**, never the
  friendly one-line rendering (see "Friendly event rendering" above).

Every optional field on `run` is present as `null` rather than omitted, so
the schema is stable regardless of which fields a given run happens to have
set. `checklist` and `model_usage` are `null` when the run has none;
`model_usage.source` is `"final"` when it came from the authoritative
`runs.model_usage` column and every model's cost was reported verbatim,
`"estimated"` when it came from that same column but at least one model's
`costUSD` was derived from `src/runs/pricing.rs`'s price table (see "Estimated
cost for interactive sessions" above), or `"live"` when it fell back to the
latest `usage` event snapshot (same three-way distinction as the "Model
usage" / "Model usage (estimated)" / "Model usage (live)" section label). A
model entry itself carries `"estimated": true` when its own `costUSD` was
derived rather than reported. `tool_counts` is the same `(tool, count)` list
`tool_counts()` computes, just as objects instead of tuples.

```json
{
  "run": {
    "id": 12,
    "ticket": "PROJ-123",
    "lane": "backend",
    "kind": "lane",
    "status": "done",
    "session_id": "sess-abc",
    "worktree": "/path/to/wt",
    "branch": null,
    "pid": null,
    "transcript": null,
    "started_at": "2026-08-05 12:00:00",
    "heartbeat_at": null,
    "ended_at": "2026-08-05 12:04:00",
    "exit_code": null,
    "num_turns": 3,
    "cost_usd": 1.5,
    "blocker": null,
    "pr_url": "https://example.invalid/pr/1",
    "age_secs": 240,
    "findings_count": null
  },
  "checklist": {
    "done": 1,
    "total": 2,
    "items": [
      {"text": "write tests", "done": true},
      {"text": "implement", "done": false}
    ]
  },
  "model_usage": {
    "source": "final",
    "models": {
      "claude-fable-5": {
        "inputTokens": 146,
        "outputTokens": 58564,
        "cacheReadInputTokens": 6535803,
        "cacheCreationInputTokens": 203983,
        "costUSD": 12.996
      }
    }
  },
  "tool_counts": [{"tool": "Bash", "count": 2}],
  "events": [
    {"at": "2026-08-05 12:00:01", "kind": "tool", "detail": "{\"tool\":\"Bash\"}"},
    {"at": "2026-08-05 12:04:00", "kind": "stop", "detail": null}
  ]
}
```

`run.findings_count` is the number of unresolved bot review findings tallied
by `tm pr watch` at the run's end (see `--by-outcome` above): `null` means
"not measured" (every run kind other than `review-watch`, and any
`review-watch` run finished before this field existed), `0` means "measured,
clean". The two are never conflated.

`--auto-ticket` skips the "create a ticket?" prompt and just creates one
(in the configured default project, assigned to the configured default
assignee) when no key can be resolved from the PR's title, branch name, or
body.

## `tm work`

`tm work` provisions per-lane git worktrees and tmux sessions, and can run
one Claude Code session per lane, tracked in `tm runs`
(ported from a personal `j work` runner; see
`docs/plans/runner-port.md`/`docs/decisions/0002-runner-absorption.md`).
Each lane is configured under `[work.lanes.<name>]` in `config.toml`
(`repo` is required; `prompt_file`, `base_branch`, `model`, `max_turns`,
`permission_mode` fall back to the `[work]`-level defaults, then to
built-in defaults). The built-in `permission_mode` default is
`bypassPermissions` (full-auto): a lane run executes in an isolated
worktree on a fresh branch, and that isolation is what makes full-auto
reasonable as a default. Dial an individual lane back with its own
`permission_mode` or with `[work] default_permission_mode`. `tm work run
<lane>` provisions the lane's worktree if
missing, cuts a fresh timestamped branch off the resolved base for this
run, and invokes `claude` with the lane's prompt. That prompt is the lane's
`prompt_file`, resolved against the lane's repo root when it is a relative
path (so `prompt_file = ".tskmstr/prompts/<lane>-lane.md"`, what `tm init`
scaffolds, keeps the prompt versioned alongside the code it instructs), and
falling back to `~/.claude/prompts/<lane>.md` when unset.
`.tskmstr/prompts/<name>.md` is the canonical home for every repo-local
prompt file tm resolves — lane prompts and the optional `[work.audit]` /
`[work.create]` / `[work.review_watch]` `prompt_file`s alike — so an
onboarded repo carries exactly two top-level tm artifacts: `.tskmstr.toml`
and `.tskmstr/`. A relative `prompt_file` still pointing at the legacy
top-level `prompts/` directory keeps working (any path is honored), but
`tm check` reports it as drift until the file moves under
`.tskmstr/prompts/` (GitHub issue #53). In a repo-local
`.tskmstr.toml`, `repo` may
also be a relative path — see "Relative `repo`/`dir` paths in a repo-local
config" below.

### Which model a launch uses

Every agent tm launches gets an explicit `--model`: lane runs and their
usage-limit fallbacks, `tm review fix`/`auto`, `tm merge` conflict sessions
(single and batch), the `tm ticket retro --defect` session, the
`tm init`/`tm update` setup session, the board's
audit, create, walkthrough and review_watch cleanup sessions, and the
usage probe. None
of them falls through to the agent CLI's own default, so an
enterprise-pinned claude model is overridden too. A launch on runner R
takes the first of these that R accepts (GitHub issue #143):

1. `tm work run --model` (lane runs only);
2. the surface's own key: the lane's `model` (lane runs, review fix/auto),
   `[work.merge] model`, `[work.retro] model`, `[work.audit] model`,
   `[work.create] model`, `[work.walkthrough] model`, or
   `[work.review_watch] model` (which falls back to `[work.audit] model`).
   The setup session has no key of its own;
3. `[work] default_model`;
4. `[agent.<R>] default_model`;
5. R's built-in default: `opus` for claude, `venice/z-ai-glm-5-3-flash`
   for opencode.

"Accepts" means the runner's spelling check: claude rejects a
`provider/model` name, and opencode requires one. A rejected candidate is
skipped, not passed, so a usage-limit fallback from claude to opencode
skips a claude lane `model` and lands on `[agent.opencode] default_model`
(ADR-0010 amends ADR-0008's decision to pass no model on fallback).

```toml
[agent.claude]
# default_model = "opus"          # this runner's default; built-in is opus
# usage_probe_model = "haiku"     # the usage probe's model; built-in is haiku

[agent.opencode]
# default_model = "venice/z-ai-glm-5-3-flash"   # built-in default
```

These keys merge key by key, repo over global, like the usage keys below.
opencode has no usage probe, so `[agent.opencode] usage_probe_model` is a
config error. `tm check` lists the model every surface resolves to on each
runner, and flags a configured model the runner would reject: as drift on
the preferred runner, and as an advisory note on a priority-routing
fallback, where skipping a model spelled for the preferred runner is
expected.

An optional `subagent` key names the lane's delegation subagent (see
"Setup"): it is a reference to a scaffolded agent *definition*
(`.claude/agents/<name>.md` or `.opencode/agent/<name>.md`, which carries
the subagent's own `model`), not a runtime driver setting. It is consumed
by `tm init`/`tm check`/`tm update` to detect and additively fix a missing
definition; the lane's own model/turn/permission keys are unaffected. Lane
runs also export it as `TSKMSTR_SUBAGENT`, so the lane's
`guard-delegate.sh` hook tells the main loop to delegate edits to that
agent by name (with no `subagent` set, it says to delegate to a subagent
without naming one).

`tm work run <lane> [ticket]` and the board's `w` key (see "Board-launched
lane runs" below) both refuse a lane whose `repo` resolves to a different
ticket backend than the current repo's own: the CLI as a hard preflight
error naming both backends, the board by filtering the lane out of the
picker (GitHub issue #5).

Interactive by default: provisioning/preflight run in the foreground so
errors surface immediately, then `claude` is launched in a `work` window of
the ticket's `tm-<scope>-<key>` tmux session and the invocation returns the terminal
right away. `tmux attach -t tm-<scope>-<key>` to watch or steer the run mid-flight.
The run row is finished by the session's own `SessionEnd` hook, so the
prompt opens by telling the session to run `tm runs register --kind lane
<KEY>` — that is what lets it adopt the run row `tm work run` pre-registered
for it. A second `work` run is refused while one is still live in the
session, before anything is provisioned.

`--headless` keeps the previous behavior for CI and cron: a one-shot `claude -p` under a `setsid`'d supervisor that runs
`claude`, records the outcome, and is bounded by `--max-turns`. `--fg` runs
that same headless pass synchronously and reports the run's outcome in the
command's exit code — it implies `--headless`, since an interactive session
has no outcome to report back. `--max-turns` applies only to the headless
pass; an interactive session has no turn budget. On
completion it records the PR URL, if any, on the run's `pr_url` field:
first by asking `gh` directly for the branch's open PR, falling back to
scraping the first GitHub pull-request URL out of the run's result text —
no PR is a normal outcome, not an error.

### Memory footprint and the memory budget

tm records the memory footprint of every run that has a recorded pid
(GitHub issue #66). **Footprint** is the macOS measure Activity Monitor and
`footprint -p` show: unlike resident set size, it counts compressed and
swapped-out pages, so it stays accurate on a machine that is already under
pressure. On Linux it is the proportional set size (PSS) from
`/proc/<pid>/smaps_rollup`, which splits shared pages among the processes
that map them, with resident set size from `/proc/<pid>/statm` as the
fallback. tm measures the run's whole process tree, because most of a
lane's memory goes to the `cargo`, `rustc`, language-server, and test
processes the agent starts, not to the agent itself.

There is no sampling daemon. A sample is taken whenever something already
looks at the run: bare `tm runs`, every `tm runs event` a hook sends, the
board's status poll, and `tm runs watch`'s reap. Each run keeps its latest
sample and its peak. `tm runs` shows them in its `MEM` column, and the run
detail overlay shows a `mem` line. Tracking is always on, on macOS and
Linux; on other platforms the column stays `-`.

Memory admission is off until you set a budget:

```toml
[work]
memory_budget_gb = 20          # turns admission on
# lane_memory_estimate_gb = 2  # estimate for a lane with no history; default 2
# admission_wait_mins = 60     # how long an unattended launch waits; default 60
```

With a budget set, every agent tm starts is checked before it starts
(GitHub issue #149), not only lanes:

- lane runs: `tm work run`, the board's `w` key (which runs it), and the
  autopilot dispatcher
- `tm review auto` review rounds and the fix passes they start
- `tm review fix` (CLI and the board's key) and `tm review import --fix`
- `tm merge` conflict sessions, single and batch
- bugbot cleanup, from the board's key and from `tm pr watch` with
  `on_bots_done = "launch"`
- the board's audit and create sessions
- the `tm init` / `tm update` setup session
- hibernate wake, from a board attach or `tm work session`

Manual `m` sessions are not checked: they run your configured window
commands, not an agent tm builds. Each launch checks two things:

- **Memory pressure.** If the kernel reports warn or critical pressure, the
  launch is refused, whatever the budget says. On Linux the level comes
  from PSI (`/proc/pressure/memory`): warn once tasks stall on memory for
  10% of the last ten seconds (`some avg10`), critical at 40%. Kernels
  without PSI fall back to `/proc/meminfo`: warn below 10% of memory
  available, critical below 5%.
- **The budget.** The new run is estimated at the largest peak among the
  last five finished runs of the same kind for the same agent and repo.
  With no such runs it falls back to a built-in default for its kind:
  `lane_memory_estimate_gb` for `lane` and `review-fix` runs, which build
  and test like a lane, and 1 GB for `auto-review`, `audit`, `create`,
  `bugbot-cleanup`, `merge-conflict`, `setup` and `walkthrough` runs. Every running agent
  counts, whatever its kind, at the larger of its own peak so far and its
  kind's estimate, so a run that is quiet now but will build later still
  holds its share. A `review-watch` row is a small `gh` poller, not an
  agent, and is not counted. If the running total plus the new estimate
  exceeds the budget, the launch is refused with the numbers, for example
  `not launching: memory budget exceeded: lemma/opencode lanes peak ~2.5
  GB; 8 running (~20.0 GB); budget 20.0 GB`.

Only `running` rows count, so a finished or hibernated run frees its share
at once. A pre-registered row whose agent hasn't reported a pid yet counts
at its estimate, since the agent is booting. Gigabytes here are GiB, the
same unit Activity Monitor labels "GB".

What a refusal does depends on who started the launch:

- **A human** (every path above except the two below): the launch is
  refused, and is not queued; launch it again once memory frees up. Board
  launches show the refusal in the status line, and a refused wake does
  not attach.
- **tm, with nobody present**: `tm review auto`'s rounds and fix passes
  (including under autopilot), and a bugbot cleanup `tm pr watch` starts.
  These wait instead of being dropped, rechecking every 30 seconds for up
  to `admission_wait_mins`. An `admission_wait` run event records why
  (`memory: ...` or `usage: ...`), on the ticket's lane run for a review
  round or fix pass, and on its own row for a bugbot cleanup. If nothing
  frees up in time, an `admission_timeout` event is recorded, the review
  loop stops (no retry), and a waiting bugbot cleanup row ends failed.
- **The dispatcher** keeps its own behavior: it refuses and tries again on
  its next tick.

Every command line tm builds for an agent requires proof that admission
ran (an `Admitted` value only `src/work/admission.rs` can make), so a new
launch path can't skip the check.

### Usage admission

Before any agent launches (every path listed under "Memory footprint and
the memory budget"), tm also checks how much of the subscription's usage
windows are used (GitHub issues #114 and #149). It reads the `usage_snapshots` table,
which claude lane runs fill from the `rate_limit_event` in their stream-json
output. The check:

- **refuses** while the agent is marked exhausted (ADR-0008's
  `exhausted_until`, also set when the server reports `rejected`).
- **refuses** when the `five_hour` or `seven_day` window is at or above its
  ceiling. A window past its `resets_at` counts as 0. The reason reads like
  `not launching: claude 5h usage at 83% >= 80% ceiling, resets in 1h 12m`.
- **probes** when there is no snapshot, or a window's snapshot is older than
  `snapshot_max_age_secs` and the window hasn't reset. The probe is one
  turn on `[agent.claude] usage_probe_model`, Haiku by default (`claude -p
  'ok' --model haiku --max-turns 1 --output-format stream-json --verbose`). It runs in an empty temp directory with the same
  billing-safety env stripping as a lane run, and its result is stored with
  source `probe`. Concurrent `tm` processes share one probe per max-age
  window. If the probe fails, the launch isn't refused for staleness: the
  verdict says `usage unknown`, and ADR-0008's reactive fallback still
  catches an exhausted window at run time.

A launch a human started only warns (`warning: not launching: ...
(launching anyway)`), because you chose to launch: a manual `tm work run`,
`tm review fix`, `tm merge`, the setup session, and the board's launches,
which show the warning in the status line. The dispatcher (GitHub issue
#115) and `tm work run --unattended` enforce the same check as a hard gate.
A launch tm starts with nobody present (an auto-review round or fix pass,
a `tm pr watch` bugbot cleanup) waits while refused, the same way it waits
for memory.

Unattended launches (the dispatcher and `tm work run --unattended`) don't
stop at the first runner that refuses (GitHub issue #192). They walk the
unattended runner order: `[agent] default` first, then the rest of
`available`, with metered runners already dropped unless `[dispatch]
allow_paid_fallback` is set. Each runner gets the memory check and the
usage check, and the lane launches on the first runner that passes both. A
runner that is exhausted, over a usage ceiling, over its token budget, or
over the memory budget is skipped for the next one. The launch is refused
only when every runner refuses. With more than one runner, the reason
names each one, for example `not launching: every runner refused: claude
5h usage at 85% >= 80% ceiling, resets in 1h 12m; opencode used 5000000
tokens in the last 5h, budget 5000000`. With a single runner the refusal
reads exactly as before. For `--unattended`, the runners after the chosen
one stay as its in-run fallbacks (ADR-0008); skipped ones are dropped. A
manual `tm work run` still checks only the preferred runner, and only
warns.

A routed lane with no `prompt_file` reads the routed runner's own default
lane prompt, such as `~/.config/opencode/prompts/<lane>.md`, because a
claude prompt can open with a claude-only `/skill`. If that file is
missing, the launch fails before anything is provisioned. Lanes with
`prompt_file` (what `tm init` writes) are unaffected.

```toml
[agent.claude]
five_hour_ceiling = 0.80       # default; leaves headroom for interactive work
seven_day_ceiling = 0.90       # default
snapshot_max_age_secs = 600    # default; also the minimum gap between probes
# billing = "subscription"     # default for claude; "metered" for opencode

[agent.opencode]
# A runner with no usage signal (opencode, or claude under an API key) can
# have a token budget per rolling window instead, summed from runs.db
# (input + output tokens). Off unless set; never used while snapshots exist.
# token_budget = 5000000
# token_budget_window_hours = 5

[dispatch]
# Unattended dispatch never routes to a metered (pay-per-token) runner
# unless this is set, so a used-up subscription window can't silently
# become real spend.
allow_paid_fallback = false
```

These keys only set limits. They don't select a runner; `[agent]`'s
`default` and `available` do that.

### Autopilot dispatcher (`[dispatch]`)

The autopilot dispatcher (GitHub issue #115, `src/work/dispatch.rs`)
launches lane runs for ready tickets without a human pressing `w`. Each
call to `dispatch::tick` does one pass for one repo (scope). The TUI toggle
(#116) and `tm dispatch` with a systemd timer (#117, see below) are the hosts that call
it. A tick:

1. **Takes a per-scope lock.** It is an exclusive `flock` on
   `$XDG_RUNTIME_DIR/tskmstr/dispatch/<scope>.lock`, or
   `~/.local/share/tskmstr/dispatch/` when `XDG_RUNTIME_DIR` is unset. If
   another host holds it, the tick is skipped. Two hosts therefore never
   launch the same ticket.

   Next it **finishes lane runs whose PR was merged or closed** outside
   `tm merge` (GitHub issue #283). For each live lane run in the scope it
   asks `gh` for its PR's state, by the run's recorded PR number or else
   its branch. For a merged PR, the ticket's live runs are marked `done`.
   For a closed PR, they are marked `interrupted`. Either way the lane run
   gets a `pr_closed` event, and each running agent is stopped by the
   rules `tm merge` uses. An open PR changes nothing. The ticket's status,
   tmux session, and worktree are left alone. The step runs before the
   tick counts running lanes, so a lane it finishes frees its `max_lanes`
   slot. It also runs in a tick of a scope whose autopilot is off, but
   `tm dispatch tick --all` visits such a scope only when it has queued
   merges, so with autopilot off `tm drift` is what shows these runs. It
   costs one `gh` call per live lane run per tick.
2. **Reads the scope's autopilot flag** from runs.db's `autopilot` table.
   It is off until a host turns it on. A tick that gets past this step
   stamps the scope's `last_tick_at`, which `tm dispatch status` shows.
3. **Takes `tm ready`'s ready and stackable tickets.** The audit gate
   applies. Waiting and blocked tickets are skipped. So is any ticket the
   run store says is already in hand:
   - it has a live run of any kind;
   - it had a lane run before (a tick launches a ticket at most once, so a
     lane that ended without a PR waits for a human instead of looping);
   - a run recorded a PR that no run recorded merged or closed;
   - its newest auto-review round hit the round cap.

   Only runs recorded under this scope count. GitHub keys restart at
   `GH-1` in every repo, so another repo's `GH-3` never holds this one's.
4. **Orders them** by how many other candidates each one unblocks, most
   first. Ties keep the tracker's rank order. When the scope has a
   **priority epic** (GitHub issue #237, set from the board's `e` picker),
   that epic's tickets come first, each group in this same order. Tickets
   outside the epic still launch once the epic's ready tickets are
   launched. The tick asks the tracker for parent epics only when a
   priority epic is set, whatever `[ready] inherit_epic_blockers` says.
5. **Launches them in that order.** Each launch runs `tm work run
   --unattended <lane> <KEY>`. The lane is the first one the board would
   offer for this repo. A stackable ticket is stacked by `tm work run`
   itself. Launching stops at the first of these refusals:
   - `max_lanes` lanes are running in this repo's scope (every running
     lane in the scope counts, however it was launched; lanes in other
     repos do not, ADR-0011). The refusal names the lanes it counted;
   - the repo launched `max_launches_per_day` lanes in the last 24 hours, a
     backstop against a runaway dispatcher;
   - no lane matches the repo;
   - every runner is metered and `allow_paid_fallback` is off;
   - memory or usage admission refuses on every runner the launch may
     use. Each runner is checked in order, and the lane launches on the
     first one that passes. This is a hard gate here, not a warning.

   A launch that fails, such as a dirty worktree, is recorded and the tick
   moves on to the next ticket.
6. **Records what it did** in runs.db's `dispatch_events`: a `launch` row
   per launch, whose detail names the lane and the runner (`lane backend on
   opencode`), and a `refused` row with the first refusal's reason and a
   short reason code (`max_lanes`, `daily_cap`, `memory`, `usage`,
   `every_runner`, ...). When every runner refused for the same kind of
   reason, the code is that kind (`memory` or `usage`); mixed reasons give
   `every_runner`.
7. **Starts CI fixes**, when `fix_failing_ci` is on: a fix pass for each
   lane PR whose checks finished red (see "Fixing failing CI" below). A
   fix pass is not a lane, so it counts against neither `max_lanes` nor
   `max_launches_per_day`.
8. **Drains the merge queue**: with `auto_merge` not `off`, it first adds
   each lane PR whose review is complete to the repo's merge queue. Then it
   starts one detached `tm merge` for the highest queued ticket that is
   ready, unless the repo already has a merge running (see "Merging
   automatically" and "The merge queue" below). A merge is not a lane
   either. This step alone also runs while autopilot is off, so tickets you
   queued by hand still merge.
9. **Wakes idle lanes with unread chat mail**, unless `[work]
   wake_on_chat_mail = false`: see "Waking lanes for chat mail" below.
10. **Sends desktop notifications** (GitHub issue #121,
   `src/work/notify.rs`) when:
   - a ticket enters "awaiting review": its PR is open, the bots have
     reviewed, and nothing is running;
   - a ticket hits the fix-round cap: auto-review stopped at its round cap,
     or the ticket has `max_fix_rounds` fix passes;
   - an automerge did not land;
   - the dispatcher has refused for the same reason code for longer than
     `stall_notify_mins`;
   - a lane base branch (each lane's `base_branch`, or the repo's
     `origin/HEAD`) has a failed check on its head commit, so `tm merge`
     will refuse to merge onto it (GitHub issue #242). This one fires once
     per red commit: a new red commit on the same base notifies again.
     Lane launches are not stopped by a red base.

   Each of these fires once per transition, not once per tick. runs.db's
   `notifications` table remembers, per ticket and reason, the transition
   it last notified. A ticket that goes back to work and returns to the
   same state notifies again. While the scope's autopilot is off, a tick
   sends only the automerge-failure notice, since queued tickets still
   merge then. Only tickets active in the last 7 days notify.

   Notifications use `notify-send` on Linux and `osascript` on macOS. If
   the command is not installed, the tick sends nothing and carries on.

`--unattended` is a hidden `tm work run` flag. It drops metered runners
from the fallback chain unless `allow_paid_fallback` is set. It walks
the runners the same way the dispatcher does, and refuses, rather than
warns, only when every runner fails memory or usage admission.

Before anything else, an unattended run makes the same decision as `tm
ready <KEY>` and refuses, naming the reason, unless the ticket is ready or
stackable. A ticket that needs an audit, or is blocked, never launches
unattended, whoever calls it. The refusal happens before any admission
check, worktree, branch, run row or window is created (GitHub issue #254).

An unattended lane runs interactively, in the ticket's `work` window, so
you can attach to it like any other lane (GitHub issue #184). Its prompt
ends by asking the agent to write a done marker once its PR is open, or
to write a failure marker if it stops without one. A detached `tm work
__await-lane` process waits for that marker. Then it finishes the run row
(`done`, or `blocked` with no PR) and runs what a headless run does once
its PR is open: `status_on_pr`, `tm pr watch` when `auto_arm` is on, and
`tm review auto` under autopilot. A status the agent set itself with `tm
runs finish` is kept, and a marker written up to two minutes after that
still counts. Until the marker appears, the row stays `running` and
counts toward `max_lanes`. If the session ends first, or the row stays
ended past those two minutes, the awaiter stops and leaves the row
alone. Every dispatch tick restarts the awaiter of a live lane that lost
its own (a failed spawn, a crash, a reboot while the lane was
hibernated), from the `<wt>-<ts>.await.json` state file kept beside the
run's log until the awaiter finishes.

An interactive lane has no in-run fallback. The launch still routes past
an agent already known to be exhausted, but an agent that hits its usage
limit partway through stays at its prompt, holding its `max_lanes` slot,
until the idle sweep hibernates it; resume it once the limit resets.
Headless lanes (`--headless`) still fall back to the next runner mid-run. Pass `--headless` as well to get the old
supervisor-driven `claude -p` run.

```toml
[dispatch]
max_lanes = 1               # default; the most lane runs at once in this repo's scope
allow_paid_fallback = false # default; see "Usage admission" above
tick_secs = 60              # default; how often an open TUI ticks (10 minimum)
max_launches_per_day = 20   # default; launches per repo in any rolling 24 hours
stall_notify_mins = 30      # default; refusing this long for one reason notifies
max_fix_rounds = 3          # default; automatic fix passes per ticket, every source
fix_failing_ci = false      # default; start a fix pass when a lane PR's CI fails
auto_merge = "off"          # default; "approved" or "reviewed" queues reviewed PRs to merge
```

#### Running autopilot from the TUI

`P` on `tm board` turns autopilot on or off for the board's repo. On `tm
overview` it does the same for the highlighted row's repo. It writes
runs.db's `autopilot` flag, so the setting survives a restart and every
host sees it.

While `tm board` or `tm overview` is open, a background thread runs a tick
for each repo it shows, every `tick_secs`. The board ticks its own repo.
The overview ticks each project in its strip that it has a repo root for.
Turning autopilot on ticks at once. A tick reads the tracker, so it never
runs on the thread that draws the screen. Each tick loads that repo's own
config, so `max_lanes`, the lanes and the runners all come from it.

A tick whose scope has autopilot off only drains the merge queue and
sends automerge-failure notices. Two open TUIs (or a TUI
and `tm dispatch`) take the same per-scope lock, so they never launch the
same ticket.

The board's status bar starts with its repo's state. On the overview, a
project with autopilot on shows it at the end of its strip line:

```
autopilot on · lanes 2/2 (GH-7, GH-8) · launched 12m ago · not launching: 2 lanes running (GH-7, GH-8), [dispatch] max_lanes is 2 (5m)
```

- **lanes**: this repo's lane runs running now, against `max_lanes` from
  the config you started the TUI from, followed by their tickets. The
  count is the one `max_lanes` caps and `tm dispatch status` prints, so a
  lane the board's filter hides is still named.
- **launched**: how long ago this repo last launched a lane. It is left out
  when the repo has never launched one.
- the last part is the newest tick's refusal, from `dispatch_events`, and
  how long refusals for that reason have lasted. It
  clears once a later tick launches something. A tick that failed outright,
  such as a tracker timeout, shows `tick failed: <error>` instead until a
  tick succeeds. The thread keeps ticking either way.

When a tick launches lanes, the status line names them.

#### Choosing an epic for autopilot to launch first

In the board's `e` epic picker, `P` marks the highlighted epic as the
repo's **priority epic**: autopilot launches that epic's ready tickets
before any others (GitHub issue #237). `P` on the marked epic, or on `All
epics`, clears it. The marked epic shows `(autopilot)` in the picker.

The choice is saved per scope in runs.db's `autopilot` table, next to the
on/off flag, so a second board, `tm overview` and the `tm dispatch` timer
all follow it, and it survives a restart. It is separate from the view
filter: `Enter` in the picker still only filters the board, and `P` never
filters it. Setting the epic doesn't turn autopilot on or off; it only
matters while autopilot is on.

The status line names the epic, on or off:

```
autopilot on · epic GH-176 · lanes 1/2 (GH-177) · launched 3m ago
```

When the epic has no ready tickets left, ticks launch from the rest as
they would without one.

### Running autopilot without a TUI (`tm dispatch`)

`tm dispatch` hosts the dispatcher from the command line (GitHub issue
#117). Run `tm dispatch on` inside each repo autopilot should work in. It
sets the scope's flag and records the repo, so a timer can find it later.
Then let a systemd user timer run `tm dispatch tick --all` every 5 minutes.

```sh
tm dispatch on              # this repo on; records its checkout
tm dispatch status          # per scope: on/off, lanes, last tick, last launch, current block
tm dispatch tick [--json]   # one pass for this repo
tm dispatch tick --all      # one pass for every scope that is on
tm dispatch off --all       # kill switch: the next tick launches nothing
```

`status` prints, for example:

```
github:o/r: on, 1 lanes running (GH-5), last tick 2026-10-19T14:03:22Z, last launch 2h10m ago
  repo: /home/me/r
  blocked for 45m: not launching: 1 lanes running (GH-5), [dispatch] max_lanes is 1
```

The lane count is the one `max_lanes` caps: this scope's running lanes.
The board's `lanes` count reads the same rows, so the two always agree.

The `blocked` line appears only while the newest tick refused. While the
newest tick launched nothing and refused nothing, an `idle` line says why
instead, naming the run that holds each in-hand ticket:

```
  idle for 2h: nothing to launch: every ready ticket is in hand: GH-3 (lane already attempted, run 412)
```

or `nothing to launch: no ready tickets`. `tick` prints the same text, and
`--json` carries it as `"idle"`.
`tick` prints one line per launch, naming the runner the lane landed on,
for example `github:o/r: launched GH-1 in lane backend on opencode`. A
stacked launch adds `(stacked on <base>)`. With `--json`, each launch
carries a `"runner"` field. `tick` also prints a `notified:` line for each
notification it sent.

`tick` exits 0 when a scope is off, locked by another host, or refused by a
gate. It exits 1 only when a scope can't tick at all. The flag and the lock
are the ones the TUI uses, so a timer and an open board never launch the
same ticket.

Example `tm-dispatch.service` and `tm-dispatch.timer` units are in
[`docs/systemd/`](docs/systemd/). [`docs/dispatch-timer.md`](docs/dispatch-timer.md)
explains how to install them, why the 5-minute cadence, and the launchd
setup for macOS. The service must keep `KillMode=process`. Without it,
systemd kills every lane a tick launched as soon as the tick exits.

### Limiting concurrent cargo builds (`[work] build_slots`)

Parallel lanes each run `cargo` from inside their agent, and cargo starts
one compile job per core by default. A dozen lanes building at once can
run the machine out of memory. Set `build_slots` to cap how many cargo
builds run at the same moment across every lane on the machine:

```toml
[work]
build_slots = 3   # 0 or unset: lanes run cargo directly, PATH untouched
```

With a positive N, `tm work run` writes a small `cargo` shim to
`~/.local/share/tskmstr/build-slots/bin` and puts that directory first on
the lane's `PATH`, for both interactive and headless runs. The shim runs
`tm __cargo-wrap`, which:

- **takes a slot** by locking one of N files under
  `~/.local/share/tskmstr/build-slots/locks`. When all N are held it prints
  one `tm: ... queued for a build slot...` line to stderr and waits. The
  lock is released when the process exits, so a killed build never strands
  its slot.
- **splits the cores** by setting `CARGO_BUILD_JOBS` to cores / N, unless
  it is already set.
- **runs the real cargo**, the next `cargo` on `PATH`, with the original
  arguments. Its stdout, stderr, and exit code pass through unchanged.

Commands that compile nothing skip the slot, so a queued build never
blocks them. That covers `fmt`, `metadata`, `tree`, `clean`, `add`,
`update`, `--version`, and similar. A cargo started from inside a build
that already holds a slot, such as a build script calling cargo, also
skips it. The slot pool is shared by every lane on the machine, whichever
repo it belongs to.

### Copying dependency and build directories into new worktrees (`[work] copy_dirs`)

Every worktree normally downloads and builds its own dependencies, even
though most lane runs never change them. List the directories a new
worktree should start with instead:

```toml
[work]
copy_dirs = ["deps", "_build", "assets/node_modules"]
```

When `tm work new` or `tm work run` creates a worktree, each listed
directory is copied from the main checkout. On macOS the copy is an APFS
copy-on-write clone (`cp -c`): it shares the original's disk blocks and
uses new space only for files that are later rewritten, so an unchanged
`deps` costs almost nothing. Elsewhere `cp` uses a reflink where the
filesystem supports one, and a full copy where it doesn't.

The copy belongs to the worktree. A dependency install there, such as
`mix deps.get` after a lock file change, updates only the worktree's copy
and never the main checkout's. A copy that no longer matches the lock file
is just a head start for that install.

- Paths are relative to the checkout root and may not be absolute or
  contain `..`. A repo-local list replaces the global one.
- Build output (`_build` for Mix, `target` for Cargo) works too, and
  skips the cold dependency build a fresh worktree would otherwise start
  with. Mix and Cargo decide what to rebuild from timestamps and content
  hashes, so a copy older than the worktree's sources only costs a rebuild
  of the stale parts. Cargo always rebuilds the crate the worktree itself
  checks out, so `target` saves less than `_build`.
- The copy is made once, when the worktree is created, and never synced
  again. Refresh the main checkout's build to give new worktrees a fresher
  start.
- A directory is skipped when the main checkout doesn't have it. Each
  copied directory is reported as cloned or, when the filesystem can't
  clone, as a full copy. A copy that fails entirely prints a warning and
  the worktree builds that directory itself.
- `du` counts a clone at its full size even though it shares disk blocks,
  so summed worktree sizes overstate the real disk use.
- Worktrees that already exist are not touched. With no `copy_dirs` set,
  worktrees are created as before.
- This saves disk, not memory.

### Setting environment variables on agent launches (`[work.agent_env]`)

Agents tm launches inherit tm's own environment. If tm runs inside a nix
devshell, that includes the devshell's private `TMPDIR`. A tool that puts a
shared socket in the temp directory, such as thatch's embed daemon, then
starts one copy per devshell instead of sharing one. Set the variables
every agent launch should get instead:

```toml
[work.agent_env]
TMPDIR = "@system-tmp"
```

tm applies these to every agent it starts: lane runs (headless and
interactive), review fix passes and auto-review rounds, audit, create,
cleanup, walkthrough, coordinator and retro sessions, merge conflict and
memory sessions, and hibernated agents when they wake.

- `@system-tmp` resolves at launch time to your system temp directory:
  `getconf DARWIN_USER_TEMP_DIR` on macOS, `/tmp` elsewhere. Any other
  value starting with `@` is a config error.
- Keys starting with `TSKMSTR_` are a config error, because tm sets those
  itself.
- When a launch sets a variable itself, its own value wins. For example,
  `[work] build_slots` sets `PATH`, so a configured `PATH` is ignored on
  those lanes.
- A repo-local entry overrides the global entry with the same key. The
  other global entries still apply.
- The `tm init` setup session runs in your own terminal and does not get
  these variables.

### Giving each worktree its own environment values (`[work.worktree_env]`)

Every worktree on a machine shares whatever the repo's devshell sets up,
including the name of the test database. Two worktrees that run tests
against the same database share its table locks, so one worktree's
`TRUNCATE` can deadlock another worktree's insert. Give each worktree its
own value instead:

```toml
[work.worktree_env]
AXIOM_TEST_DATABASE_NAME = "axiom_test_{worktree_hash}"
```

When `tm work new` or `tm work run` creates a worktree, tm renders each
template and appends one `export KEY='value'` line per entry to
`.env.local.override` in the worktree. Have the repo's devshell source
that file, and every command run in the worktree sees the values.

- `{worktree_hash}` is the first 8 hex digits of the SHA-256 of the
  worktree's absolute path, with symlinks resolved. A test setup can
  compute the same value itself, for worktrees tm did not create:
  `printf %s "$(git rev-parse --show-toplevel)" | sha256sum | cut -c1-8`.
- `{worktree_name}` is the worktree directory's name, such as `gh-288`.
  Any other `{...}` placeholder is a config error.
- Keys must be shell variable names: letters, digits and `_`, not
  starting with a digit.
- `[work] worktree_env_file` writes to another file, relative to the
  worktree root. It may not be absolute or contain `..`. tm refuses to
  write to a symlink, so `.env.local` does not work: tm links it to the
  main checkout's copy, and every worktree would read the same values.
- When git does not already ignore the file, tm adds it to the repo's
  `.git/info/exclude`, so the worktree stays clean. An exclude entry
  cannot hide a tracked file, so tm refuses to write to a file the repo
  tracks and prints a warning instead.
- A repo-local entry overrides the global entry with the same key. The
  other global entries still apply.
- Worktrees that already exist, and worktrees made by `git worktree add`
  or other tools, do not get the file. Something that uses the value, such
  as a test database, has to be created under that name, and tm does not
  drop it when the worktree is removed.

### Interactive-session hooks (`tm work hooks install --user`)

`tm work run`'s lane worktrees get tm's telemetry hooks deployed fresh on
every run (copy-on-every-run, no install step — see `src/work/hooks.rs`).
But interactive sessions like `tm ticket audit`/`tm ticket create` run in
your normal Claude Code, which reads `~/.claude/settings.json` (or
`$CLAUDE_CONFIG_DIR/settings.json`), and nothing installs tm's hooks there
automatically. Without them, those sessions' token usage and cost are
invisible to `tm runs`.

`tm work hooks install --user` closes that gap: it copies tm's hook
scripts into `${XDG_DATA_HOME:-~/.local/share}/tskmstr/hooks/` and
additively merges just three hook entries into your settings file —
`Stop`/`SubagentStop` -> `tm-usage.sh` and `SessionEnd` ->
`tm-session-end.sh`. It never removes, reorders, or rewrites any existing
entry (your settings file is likely shared with other tools), never
duplicates an entry on repeat runs, and always writes a timestamped backup
(`settings.json.bak-<timestamp>`) next to the file before changing it. An
absent, empty, or unparseable settings file is a hard error rather than
something this command will overwrite or recreate.

It deliberately does **not** wire in `guard-delegate.sh`: that hook denies
main-loop file edits while its gate is active, and installing it at user
level would start blocking your ordinary editing in every Claude Code
session, not just lane runs. `tm-event.sh`, `tm-checklist.sh`,
`tm-tasklist.sh`, and `tm-session-state.sh` are excluded too — none of them
are needed to close the interactive-session cost gap, and each adds
per-tool-call overhead to every session if wired in.

Given the blast radius of editing a settings file you rely on for
everything else, run `tm work hooks install --user --dry-run` first — it
performs every check and prints the same summary, but touches nothing.
Once the diff looks right, re-run without `--dry-run` to apply it.

## TUI keybindings

The board lays tickets out as columns, one per Jira status, ordered by
status category (new, then indeterminate, then done) and alphabetically by
status name within a category. Set `board_column_order` in `config.toml` to
override this ordering (see Configuration below). Drilling into a ticket or
its transitions opens a centered floating window on top of the board rather
than replacing it, so the board stays visible behind the detail and "Move
to" windows.

A ticket that sits under an epic shows it on its card as an `epic <KEY>`
line, and in the detail window as `Epic: <KEY>  <summary>` under its
status. Tickets without a parent epic render without either line, and
their cards keep their usual height. If the epics can't be loaded, the
board still loads, without epic lines, and the status line says why.

Epics themselves never appear as cards on the ticket board, under any
assignee filter: nobody works an epic directly, so the board, the priority
view, `tm ready`, and `tm dispatch` all leave them out. Press `E` to see and
move them in the epics view instead; see "The epics view" below.

| Key | Action |
|---|---|
| `j` / `Down` | Move selection down |
| `k` / `Up` | Move selection up |
| `h` / `Left` | Move to the previous column (board only) |
| `l` / `Right` | Move to the next column (board only) |
| `Enter` | Drill into the selected ticket, or apply the selected transition |
| `Esc` / `q` | Go back a screen, or quit from the board. On the board, `Esc` with a search query applied clears the query instead of quitting; `q` always quits |
| `r` | Refresh from Jira |
| `o` | Open the selected ticket in the browser |
| `f` | Open the assignee filter picker (board only) |
| `E` | Switch between the ticket board and the epics view (board only); see "The epics view" below |
| `e` | Open the epic filter picker; see "Filtering the board by epic" below (board only) |
| `i` / `/` | Start searching the board's cards; see "Searching the board" below (board only) |
| `A` | Open the assign picker for the selected ticket (board only) |
| `p` | Open the priority (stack-rank) view (board only) |
| `a` | Launch a ticket-audit session for the selected ticket, or attach to it if one is live (board only) |
| `Y` | Record a `ready` audit verdict for the selected ticket after a confirmation prompt, without starting an audit session: the same row `tm ticket audit <KEY> --record ready` writes (board only); see "Readiness glyphs" below |
| `w` | Launch a lane run for the selected ticket: zero backend-compatible lanes sets a status-line message, exactly one launches it directly, more than one opens a lane picker; a ticket whose readiness glyph shows blocked asks for confirmation first, naming its blockers (board only); see "Board-launched lane runs" below |
| `s` | Attach to the selected ticket's `tm-<scope>-<key>` tmux session — its whole action history, whatever is in it (board only). Unlike `a`, it never launches anything; if the ticket has no session yet, the status line says so |
| `m` | Ensure the selected ticket's session holds your configured `[work.manual]` window layout, then attach (board only); see "Board-opened manual sessions" below |
| `b` | Arm a PR bot-findings watcher for the selected ticket, launch (or attach to) its cleanup session once the watcher finds something, or attach to a live cleanup session directly (board only) |
| `c` | Launch the scope's ticket-creation session and attach to it immediately, or re-attach to a live one (board only); see "Board-launched ticket creation" below |
| `v` | Open the run-detail overlay for the selected ticket's latest run, any `kind` (board only) |
| `L` | Open the selected ticket's latest run's log file in `less` (board only); see "`tm runs logs`" below |
| `V` | Open the selected ticket's lane-run worktree in `vdiff` for review (board only); see "Board-launched vdiff review loop" below |
| `W` | Open a change walkthrough of the selected ticket's lane PR in a `walkthrough` window of its session (board only); see "Board-launched change walkthroughs" below |
| `F` | Dispatch a fix pass over the review comments `vdiff` captured for the selected ticket (board only); see "Board-launched vdiff review loop" below |
| `M` | Merge the selected ticket's open PR, after a confirmation prompt naming the PR and the post-merge status: runs the full `tm merge <KEY>` flow in the background, board stays responsive (board only); with tickets batched via `Space`, confirms and merges the whole batch in one `tm merge KEY1 KEY2 ...` instead; see "Merging from the board" below |
| `Space` | Toggle the selected ticket in or out of the merge batch, marked `+` on its card (board only; on the priority screen `Space` grabs/drops instead) |
| `+` | Add the selected ticket to the repo's merge queue, or remove it; see "The merge queue" below |
| `Q` | Open the merge queue view; see "The merge queue" below |
| `R` | Open the retro board (board only); see "Retro board" below |
| `P` | Turn autopilot on or off for the board's repo, or for the highlighted row's repo on `tm overview`; see "Running autopilot from the TUI" below |
| `C` | Type a message and send it to every live agent session in the board's repo through `thatch chat broadcast` (board only); see "Broadcasting to the project's lanes" below |
| `?` | Toggle the help overlay (any other key closes it; `q` still quits) |

### Filtering the board by assignee

By default the board shows only your own open tickets (`assignee =
currentUser()`), same as always. Pressing `f` on the board opens a floating
picker listing `Me`, `Unassigned`, `Everyone`, and every user assignable in
`default_project_key` (fetched from Jira the first time the picker opens and
cached for the rest of the session). `j`/`k` navigate the list, `Enter`
applies the highlighted filter and refetches the board, `Esc`/`q` closes the
picker without changing anything. The currently active filter is marked with
a leading `*`.

### The epics view

Pressing `E` on the board swaps its cards for every open epic in
`default_project_key` (Jira issues of the `epic_issue_type`, GitHub issues
labeled `tm:epic`), in the same status columns. The status line reads
`View: Epics`. `h`/`j`/`k`/`l`, `Enter`, the "Move to" transition window,
`r`, `o`, and search all work as they do on tickets, so moving an epic as
its children finish is the same as moving a ticket. Done epics are hidden,
the same way the board hides done tickets; `tm graph` still shows them.

Keys that only make sense on a workable ticket do nothing in the epics view
except set a status-line message: `w` (lane run), `m` (manual session), `a`
and `Y` (audit), `M` and `Space` (merge), and `f` and `e` (the assignee and epic
filters do not apply to epics). Press `E` again to return to the ticket
board under the assignee and epic filters you left it with.

### Filtering the board by epic

Pressing `e` on the board opens a floating picker listing `All epics`, `No
epic`, and each epic that the loaded cards belong to, shown as `KEY  Title`
and sorted by key. `j`/`k` navigate, `Enter` applies the highlighted choice,
`Esc`/`q` closes the picker without changing anything. The active choice is
marked with a leading `*`. `P` sets or clears the autopilot priority epic
instead of filtering; see "Choosing an epic for autopilot to launch first"
above.

Choosing an epic narrows every column to that epic's child cards; `No epic`
shows only cards with no parent, and `All epics` clears the filter. Columns
keep their order and stay on screen when empty, every column title reads
`shown/total` while the filter is applied, and the status line shows `Epic:
KEY  Title`.

Like the search, the epic filter works on the cards the board has already
loaded, so it combines with the `f` assignee filter and the `i`/`/` search
and survives `r` refreshes and `f` refetches. The picker only offers epics
with at least one loaded card. The one exception is the active epic: if a
refetch leaves it with no cards, the board shows empty columns and the
picker keeps the epic listed, rather than clearing the filter. The
autopilot priority epic is also always listed, by key alone when no loaded
card names it, so `P` can still clear it.

### Searching the board

Pressing `i` or `/` on the board enters search mode. Every key you type then
goes into the search query rather than running its usual action, so `q`,
`M`, `?` and the rest are typed as text. Each keystroke narrows the board to
the cards whose key or summary contains the query, ignoring case. A card
also matches when its parent epic's key or title contains the query, so
typing an epic key like `GH-176` or a word from an epic's title shows that
epic's children. Columns
keep their order; a column with no matching cards stays on screen, empty, and
every column title reads `shown/total` while a query is applied. The status
line shows `Search: <query>`.

`Enter` leaves search mode and keeps the filter, so the normal board keys act
on the filtered cards. `Esc` in search mode clears the query and leaves.
Back in normal mode, `Esc` clears an applied query, and quits only once no
query is left. `Backspace` deletes the last character.

The search filters only the cards the board has already loaded, so it works
the same on Jira and GitHub and composes with the `f` assignee filter: the
query survives `r` refreshes and `f` refetches. A merge queue built with
`Space` still merges every queued ticket, including ones the search hides.

### Broadcasting to the project's lanes

Pressing `C` on the board opens a one-line message input in the status line.
Every key you type goes into the message, `Backspace` deletes the last
character, `Esc` discards it, and `Enter` sends it with:

```
thatch chat broadcast --project <owner/name> -- <message>
```

`<owner/name>` is the board repo's `origin` remote slug, which is the project
label thatch gives every session started in that repo (`thatch chat list`
shows it). thatch delivers the message to each live session in the project,
and the status line then reports who received it and which sessions thatch
skipped, for example `broadcast delivered to 2 sessions (a, b); skipped 1
(c: stale)`. An empty message sends nothing.

Use it when something every running lane needs to know changes, such as
`main` moving under them. Open opencode sessions are woken at once; Claude
lanes and other sessions without an open tab read the message at their next
prompt.

`C` needs `thatch` on `PATH` and a GitHub `origin` remote. Without either,
pressing `C` says which is missing in the status line instead of opening the
input.

### Lane chat

When a run's agent session has joined thatch's cross-session chat, the run
detail window (`Enter` in `tm runs watch`, `v` on the overview and the board) shows a
**Chat** panel under the usage and checklist panels. It lists the session's
latest sent and received messages, oldest first:

```
10:00:05 -> coord-00001: which base should I stack on?
10:02:09 <- coord-00001: main
```

`->` is a message the lane sent and `<-` one it received; times are thatch's
UTC timestamps. The panel title is the session's chat name, marked `(awaiting
reply)` while the lane has sent a peer a message the peer has not answered
yet. A reply from that peer clears it; a message from someone else does not.
A broadcast the lane sent never marks it: an announcement expects no reply.

The overview raises the same signal: a running lane awaiting a reply moves
to **needs input** and its row shows `chat?` until the answer arrives. It
reads each lane's own messages, the same ones the detail panel shows, so a
busy chat elsewhere on the machine can't push the question out of view.

tm reads chat through thatch's CLI only (ADR-0011). It maps the run's
recorded session id to a chat name with `thatch chat list --json --host-id
<session id>` and lists messages with `thatch chat tail --once`, caching
each answer for 5 seconds so the views' half-second refresh doesn't spawn
`thatch` every time. This view is read-only: it never sends a message. With
no `thatch` on `PATH`, or a session that never joined chat, the panel and
the badge simply don't appear.

#### Waking lanes for chat mail

**A Claude Code session reads its chat mail only when its next prompt
arrives**: thatch prints the "unread mail" line from its `UserPromptSubmit`
hook. An autonomous lane gets one prompt at launch and none after, so mail
sent to it while it sits idle would wait until a human typed something.

So **each dispatch tick types a fixed prompt into an idle lane that has new
unread mail** (GitHub issue #224, `src/work/chat_wake.rs`):

```
You have unread thatch chat mail; read it and continue.
```

A lane is woken only when all of these hold:

- it is running in the ticked repo and **idle at its prompt**: its latest
  event is the `await` the session hooks write when the agent stops. **A
  lane mid-turn is never typed into**, and neither is a lane sitting at a
  permission prompt: the hooks write `await` for that too, and Enter would
  answer it.
- thatch lists its session as an `mcp` (Claude Code) session with unread
  mail. thatch's opencode plugin wakes opencode sessions itself, so tm
  leaves those alone.
- its newest unread message is not the one tm last woke it for. **One batch
  of mail wakes a lane once**, even if the agent goes idle again without
  reading it; a new message wakes it again.
- its tmux window is known (recorded at launch).
- **nobody is attached to its tmux session.** You may be typing a reply
  into the lane, and the wake would submit your draft with its prompt
  added. tm wakes the lane on the first tick after you detach.

Each wake records a `chat_wake` event on the run, and `tm dispatch tick`
prints `woke GH-9 (run 41) for unread chat mail`. Like the rest of the
tick, waking needs autopilot on for the repo and happens at the tick's
cadence. To turn it off:

```toml
[work]
wake_on_chat_mail = false   # default true
```

### Epic coordinators

**An epic coordinator is one agent session that drives an epic's tickets to
merged PRs**: it launches their lanes, talks to them over thatch chat, and
merges the PRs it has verified (GitHub issue #209). The design is in
`docs/plans/gh-209-epic-coordinator.md`.

```
tm work coordinator start GH-176   # run inside the repo
tm work coordinator stop GH-176
```

`start` checks that the key is an epic, lists its children into the
session's opening prompt, and opens a `coordinator` window in the epic's
`tm-<scope>-<EPIC>` session, in the repo's checkout. The session is recorded
as a run of kind `coordinator` on the epic, so it shows up in `tm runs`,
`tm overview` and the chat panel like any run, counts against the memory
budget, and is reaped, hibernated and woken for chat mail like any
interactive run. A second `start` while one is live is refused, and so is
one while the epic's coordinator is hibernated: attach to the epic's session
to resume it, or `stop` it first. `stop` also finishes a hibernated
coordinator, so a later attach does not wake it.

**Chat wakes need autopilot on for the scope.** Wakes run in the dispatch
tick, and the tick does nothing while autopilot is off, so with autopilot
off the coordinator reads its mail only when you prompt it. But with
autopilot on, autopilot also launches the scope's ready tickets, this
epic's children included. It does not tell the coordinator, which treats a
lane it did not launch as unsupervised. **Pick one per epic**: leave
autopilot off and prompt the coordinator yourself, or turn it on only once
every one of the epic's children is launched. A child that is not ready yet
is not safe: autopilot launches it the moment it becomes ready, before the
coordinator does.

**tm is the coordinator's hands.** Its prompt lets it act on the epic only
through `tm` commands: `tm ticket children`, `tm ready`, `tm work run
--unattended`, `tm runs` and `tm merge`. Memory admission, the lane cap and
the usage gate apply to its launches as they do to autopilot's. **The
readiness check is in the prompt, not in tm**: the coordinator is told to
launch only when `tm ready` returns 0 or 3, but `tm work run` itself does
not run the full `tm ready` decision yet.

**thatch chat is its voice.** It maps each lane's session id (from `tm runs
show`) to a chat name with `thatch chat list --json --host-id`, and keeps
the supervision discipline of thatch's `thatch-coordination` skill: one
tracked entry per lane, reconcile every turn, and verify a lane's "done"
before merging. thatch installs that skill for opencode only, so tm's
prompt carries the discipline itself.

`stop` kills the coordinator's window and marks its run interrupted. **The
lanes it launched keep running.**

```toml
[work.coordinator]
# prompt_file = ".tskmstr/prompts/coordinator.md"  # optional; see [work.audit]'s prompt_file
# model = "opus"                                     # optional; falls back to [work] default_model
```

`prompt` or `prompt_file` replace the built-in prompt; `{epic}` becomes the
epic key and `{children}` one `KEY  STATUS  SUMMARY` line per child ticket.

### Assigning a ticket from the board

Pressing `A` on the board opens a floating picker for the selected card,
listing `Me`, `Unassign`, and every user assignable in `default_project_key`
(the same lazily fetched, session-cached list the assignee filter picker
uses). `j`/`k` navigate, `Enter` applies the highlighted choice via the
ticket provider and closes the picker, `Esc`/`q` closes it without changing
anything. The option matching the card's current assignee is marked with a
leading `*`. Applying a choice updates the card and the status line in
place, with no board refetch. Under the GitHub backend this is exclusive
single-assignee semantics on top of GitHub's multi-assignee model —
multi-assignee support is deliberately out of scope here (see
`docs/plans/github-issues-backend.md`'s phase 6 notes).

### Priority view (stack-ranking)

Pressing `p` on the board opens a full-screen "Priority" list of every open
ticket in `default_project_key`, in Jira's own backlog rank order, regardless
of assignee. This is a separate list from the board: leaving the priority
view with `Esc`/`q` shows the board exactly as it was, with no refetch.

| Key | Action |
|---|---|
| `j`/`k` / arrows | Move the cursor (or, if a ticket is grabbed, move the ticket itself) |
| `Enter` / `Space` | Grab the highlighted ticket, or drop it if already grabbed |
| `Esc` / `q` | Cancel the grab and restore the original order, or (if nothing is grabbed) return to the board |
| `r` | Refetch the priority list from Jira (inert while a ticket is grabbed) |
| `o` | Open the highlighted ticket in the browser |
| `?` | Toggle the help overlay |

Grabbing a row (`Enter`/`Space`) marks it with a leading `><` and lets `j`/`k`
reorder it in place, with the cursor following it. Dropping it (`Enter`/`Space`
again) re-ranks it in Jira: relative to its new neighbors, it's anchored
`Before` the ticket now below it, or `After` the ticket above it if it landed
at the bottom of the list. Dropping it back at its starting position sends no
request. A successful re-rank shows a confirmation like `Ranked PROJ-3 above
PROJ-7` in the status bar and keeps the already-reordered list; a failed one
shows the error and refetches the list so the display returns to Jira's
actual order. `q` never quits from the priority view — while a ticket is
grabbed it cancels the grab instead of leaving the screen, matching `Esc`.

Every filter other than `Me` scopes the query to `default_project_key`
(`Me` keeps the board's original, project-independent query). When a
non-`Me` filter is active, the status line shows `Filter: <name>` and each
ticket card also shows its assignee (`Assignee: <name>` or `Assignee:
Unassigned`).

### One tmux session per ticket

Every action tskmstr takes against a ticket runs in a window of that
ticket's own detached tmux session, named `tm-<scope>-<lowercased key>` —
the audit in a window named `audit`, the bugbot-cleanup session in
`bugbot`, `tm review auto`'s rounds in `review` / `review-N` and its fix
passes in `fix` / `fix-N`, plus a plain `shell` window rooted where the session was created,
for `claude --resume`, manual git work, and running tests. So `tmux attach
-t tm-proj-proj-123` shows one ticket's whole history, live windows
included. The session lasts until the ticket is finished. `tm merge` and
`tm work clean` then archive each window's scrollback and kill it (see
"Archived scrollback" below).

The `<scope>` segment is the repo's backend identity slug — the lowercased
`owner-name` repo slug under the GitHub backend, the lowercased project key
under Jira. tmux session names are global to the tmux server, and GitHub
issue numbers restart at 1 in every repo, so an unscoped `tm-gh-3` would
alias two repos' unrelated `GH-3` tickets into one session; the scope
segment keeps them apart, and each repo's board only recognizes sessions
carrying its own prefix. The same scoping applies inside `runs.db`: runs,
audit/retro verdicts, and the local `ticket_rank` table are all recorded
under the repo's scope, so ranking `GH-3` on one repo's board never touches
another repo's `GH-3`. Rows written before scoping existed stay readable
from every repo.

One deliberate exception to per-ticket naming: the board's ticket-creation
session (`c`, see "Board-launched ticket creation" below) has no ticket yet,
so the whole scope shares a single keyless `tm-<scope>-create` session.

Windows are append-only: nothing renames or reorders them, so window order
is the action history. A repeat action whose window name is still taken
(by a previous run's dead window) gets a numeric suffix — `audit`,
`audit-2`, `audit-3`. Badges and the refuse-to-double-launch guard key off
*live window names*, not session existence: once one session outlives every
individual action, the session merely existing means "this ticket has been
touched".

Press `s` on the board to attach to the selected ticket's session. Every
attach — `s`, `a`, `b`, `tm work start` — is inside-tmux aware: from a
plain terminal it runs a blocking `tmux attach-session`; when `$TMUX` is
set it runs `tmux switch-client` instead, jumping your current client to
the session rather than tripping tmux's nested-session refusal. The board
keeps running in its own window — switch back to it the usual tmux ways
(`prefix + s`, `switch-client -l`).

#### Interactive windows own their process; headless ones only watch

An interactive action (`tm work run`, `tm review fix`, an audit, a
bugbot-cleanup) *is* the `claude` process in its window: attach and you can
steer it. A `--headless` run is different — its `claude` belongs to a
`setsid`'d supervisor that deliberately lives outside tmux, because it is
the only thing that will record the run's outcome when `claude` exits.
Binding it to a window would make `tmux kill-session` (or a reboot) silently
kill a run mid-flight.

So a headless run gets a window too, but a **viewer**: it runs
`tm runs logs <id> --follow --transcript`, which shows the agent's messages
and tool calls as they happen, and owns nothing. Kill it, or kill the whole
session, and the run carries on. If tmux is unavailable the viewer is simply
skipped, reported as a `window none` line — the run is unaffected either way.

This mixed ownership is deliberate, not an inconsistency waiting to be
tidied up.

#### Rebuilding a session: `tm work session <KEY>`

The session is convenience; the run rows and log files are the record. tmux
scrollback is capped by `history-limit` and dies with the server, so it is
never what happened — the log file is.

After a reboot, a `tmux kill-server`, or an accidental
`tmux kill-session -t tm-proj-123`, `tm work session PROJ-123` rebuilds the
session from the ticket's runs:

- A **headless run still in flight** gets its viewer window back and keeps
  going, none the wiser — its supervisor survived whatever killed tmux.
- An **interactive run still in flight** has lost its `claude` with the
  pane. Its window comes back as a shell in the run's worktree, and the
  command prints the `claude --resume <session-id>` line for it. Resuming is
  never automatic: it would start billing and start editing unasked.
- A **hibernated run** (see "Hibernating idle interactive runs") is resumed
  in place, in its own window: tm stopped that agent itself, so nothing can
  be driving it twice.
- A **finished run** gets no window, of either kind. Reconstruction restores
  working state, not history; `tm runs show`/`tm runs logs` (and the board's
  `L`) are where a finished run lives. A finished interactive run has no log
  at all — its durable artifact is its prompt file.

It never attaches, and running it against a healthy session does nothing, so
it is safe to run at any time or from a script.

#### Finishing with a ticket: `tm work clean <KEY>`

Because the session is the ticket, cleanup is one `kill-session` plus one
worktree removal. The worktree comes from the ticket's run rows, and only a
path sitting one level below the configured worktree root is ever removed —
an `audit` run that fell back to `[work.audit].dir`, your own checkout,
records that path, and it can never be handed to `git worktree remove`. An
audit that ran in the ticket's lane worktree records the worktree, so
`clean` removes it even when no lane run ever followed. A worktree that is
already gone is reported, not an error.

The session is archived before it is killed, and sometimes left running,
exactly as after `tm merge`. See "Archived scrollback" below. You rarely
need `tm work clean` after a `tm merge`, since the merge already does both
halves.

#### Sweeping many tickets: `tm work sweep`

`tm work clean` handles one ticket. `tm work sweep` handles many: mark
tickets by key, by PR state, or both, and the sweep cleans them all in one
pass.

```
tm work sweep --merged              # every ticket whose PR is merged
tm work sweep --closed GH-12 GH-14  # closed-unmerged PRs, plus two by key
tm work sweep --merged --yes        # no confirmation prompt
```

`--merged` and `--closed` only mark tickets of the current repo's scope
that still have something to clean: a worktree on disk or a running
session. The sweep prints one line per marked ticket with its kill-safety
tier (see `tm runs kill-safety`), its worktree and PR, and whether it will
be cleaned or skipped, then asks once. A ticket is **skipped, never
removed**, when:

- its session is a project root session,
- a run is live in its session,
- its worktree has uncommitted changes, or `git status` fails there.

Every other ticket goes through `tm work clean` itself, so the same guards
apply: scrollback is archived before the kill, and only a path under the
worktree root is removed. A ticket that fails is recorded and the sweep
moves on. The run ends with one summary of cleaned, skipped, and failed
tickets, and exits 1 when any failed.

#### Archived scrollback

Sessions don't pile up after their tickets finish: `tm merge` (after a
successful merge, single or batch) and `tm work clean` kill the ticket's
`tm-<scope>-<key>` session. Before killing it they capture every window's
scrollback (`tmux capture-pane -p -S -`) to
`~/.local/state/tskmstr/work/archive/<scope>/<KEY>/<YYYYMMDD-HHMMSS>-<window>.log`
and record one row per window in `runs.db`. Read it back without tmux:

```
tm runs scrollback GH-78                 # list: captured-at, window, file
tm runs scrollback GH-78 --window work   # print that window's newest archive
```

The session is **left running**, with a `warning:` line that gives the
`tmux kill-session` command, when:

- a run hosted in it is still `running` (pid alive or unrecorded) or
  `hibernated`. This is the same test as kill-safety's `live-run` tier.
  `tm merge` finishes the merged ticket's own runs first (see "Merging a
  ticket's PR"), so only another ticket's live run in the session, or one
  that could not be finished, still blocks it there.
- it is the session the command itself is running in.
- any window fails to capture, or the archive can't be written or recorded.
  Nothing is killed unarchived.

None of these fail the merge or the clean. A ticket with no session is a
quiet no-op.

The archive is **best-effort history, not a transcript**. `capture-pane`
only sees what is still inside tmux's `history-limit`. For an agent window,
the agent's own transcript (found through the run's recorded session id,
e.g. `tm runs resume`) is still the authoritative record. The archive
matters most for windows that have nothing else, like `shell` and finished
interactive runs, which keep no log file.

### Board-launched lane runs

Pressing `w` on a board ticket runs `tm work run <lane> <KEY>` for it (see
"`tm work`" above) without leaving the board: it launches directly if
there's exactly one lane, opens a picker if there's more than one, and sets
a status-line message if there are none.

"None"/"more than one" is computed only over lanes whose configured `repo`
resolves to the *same backend* as the board's own repo — same
`BackendKind`, and for GitHub the same `[backend.github].repo` slug, or for
Jira the same base URL and project key (GitHub issue #5). A lane rooted in
a differently-backed repo would launch a session that can't resolve the
selected ticket's key at all (a GitHub-backend board handing a `GH-3`
ticket to a Jira-backed lane, or vice versa), so it's filtered out of the
count and the picker rather than offered. When every configured lane gets
filtered this way, the status line says so explicitly — `no compatible
lanes (N hidden: backend mismatch)` — instead of the plain `no lanes
configured` it shows when `[work.lanes]` is genuinely empty. `tm work run
<lane> <KEY>` run directly from the CLI enforces the same check as a hard
preflight error naming both backends, before any worktree or run-row work
happens.

This is also why a lane's `repo` accepts a relative path: written in a
repo-local `.tskmstr.toml`, `repo = "."` roots the lane in that same repo,
which is guaranteed backend-compatible with the board that offers it. See
"Relative `repo`/`dir` paths in a repo-local config" under Configuration
below.

#### Readiness glyphs

Each card's title shows a one-column glyph beside the key: `✓` ready, `◐`
stackable, `!` needs audit, `✗` blocked, `?` unknown (GitHub issue #62). It is the same
classification `tm ready <KEY>` reports, computed by the same rule
(`blocker_stacking::decide`) from the ticket's direct `Blocks` links and the
board repo's PR list, plus the blockers a card inherits from a locked
parent epic (see [Inherited blockers](#inherited-blockers-children-of-a-locked-epic)).

With `[ready] require_audit` on, a ticket that would be ready or stackable
but has no passing audit verdict shows a yellow `!` instead (GitHub issue
#193): `tm ready` lists it as needs audit and autopilot skips it. The
detail overlay (`Enter`) gives the reason in `tm ready`'s words, such as
`Readiness: needs audit (not audited)` or `(last audit was needs-work)`,
and for a blocked ticket names its blockers. Two keys clear the gate: `a`
starts an audit session, and `Y` records a `ready` verdict directly after a
confirmation, with no session, then refreshes the board.
Pressing `w` on a blocked ticket opens a confirmation listing the blocking
keys, an inherited one as `PROJ-12 (via epic PROJ-30)`; `y`/`Enter`
launches anyway, `n`/`Esc` launches nothing. Ready, stackable, and unknown tickets launch without a prompt.

The lookup runs on the board's network worker with each ticket refresh and
costs a fixed number of calls, not one per ticket: at most one `gh pr list`
(skipped when no listed ticket has a blocker), and on the GitHub backend one
batched GraphQL `blockedBy` query for every listed issue, plus one ticket
lookup per distinct parent epic. If a lookup fails, the affected cards show
`?`, never `✓`, and the status line says why; unknown parents make every
card `?` while `[ready] inherit_epic_blockers` is on.
Unlike `tm ready <KEY>`, the board has no Jira-status-only fallback when the
PR list fails, because a guessed "ready" is worse than no answer. GitHub
dependency data only records open or closed, so an open blocker counts as
cleared only once its PR is merged.

### Board-launched audit sessions

Pressing `a` on a board ticket launches a ticket-audit Claude session for
it in the `audit` window of its `tm-<scope>-<key>` session — several tickets can
run concurrently. Pressing `a` again on the same ticket attaches the
terminal to that session (the board suspends, tmux takes over; detach with
`C-b d` to land back on the board). Launching requires:

```toml
[work.audit]
dir = "~/Projects/axiom"            # required: enables `a`; where the session runs without a lane worktree
# prompt = "/ticket-audit {key}"    # optional; this is the default
# prompt_file = ".tskmstr/prompts/audit.md"  # optional; see below
# model = "opus"                    # optional; see "Which model a launch uses"
```

`dir` is the repo whose `.claude/` provides the audit skill and telemetry
hook settings; `{key}` in `prompt` (or in `prompt_file`'s contents) is
replaced with the ticket key. `prompt_file` and `prompt` are mutually
exclusive — setting both is a config error; a relative `prompt_file` is only
legal in a repo-local `.tskmstr.toml`, resolved against that repo's root
(`.tskmstr/prompts/` is the canonical home for it, as for every prompt
file tm resolves). A missing or
unreadable `prompt_file` at launch time is a status-line error, never an
empty prompt. The
launch pre-registers a `kind = "audit"` run, and the in-session
`tm ticket audit <KEY>` adopts it (via `TSKMSTR_SESSION_RUN_ID`), so the
whole conversation's telemetry lands on one run.

**The session runs in the ticket's lane worktree** when one can be
resolved: the same `<worktree_root>/<repo>/<key>` path and local branch a
`tm work run <lane> <KEY>` would provision, cut from the lane's
`base_branch` (or the repo's default branch). The audit creates it if it
is missing, and the lane run launched afterwards reuses it. Nothing is
pushed. Rooting the session there is what lets the session picker show the
ticket's branch and merge status and jump back to the root session. The
lane is resolved from the lanes `w` would offer for this repo: one lane,
or several that all keep the ticket in the same worktree (lanes sharing a
repo). With no such lane, or lanes that disagree, the audit runs in `dir`
and the status line says why, for example `launched audit for <KEY> in
[work.audit].dir (no lane is configured for this repo) -- press a to
attach`.

If `dir`'s resolved backend doesn't match the current repo's own — the
same mismatch `w`'s lane filtering checks for (GitHub issue #5) — the
audit session falls back to launching in the current repo instead of
refusing outright, since a repo hosting the ticket's own backend always
resolves the ticket correctly. The status line notes the fallback:
`launched audit for <KEY> in the current repo (configured audit dir is
backend-incompatible; <reason>) -- press a to attach`. This only applies
when the audit is not running in a lane worktree.

`model` takes precedence over `[work] default_model` for audits only. Leave
it unset and the session falls back to `[work] default_model`, then the
runner's default (see "Which model a launch uses"). The session always
passes `--model`, so an enterprise-managed claude model pin never applies.
Since an audit is where digging quality matters most, it is worth setting
deliberately.

The audit's investigation step is `/thatch:refine` run on the ticket's
PROPOSED APPROACH, so the approach's premises are checked against the code
before a lane runs it (GitHub issue #206). The `.tskmstr/prompts/audit.md`
scaffold `tm init` writes carries this step. The plain default prompt,
`/ticket-audit {key}`, does not name refine, because tm only checks that the
prompt's leading skill is installed and refine comes from the thatch plugin.
The audit still checks links, blockers and lane size itself, writes refine's
revisions back to the ticket body, and only then records a verdict with `tm
ticket audit <KEY> --record`. If you use your own `ticket-audit` skill, add a
`/thatch:refine` step on the ticket's PROPOSED APPROACH so the default or a
custom `prompt` gets the same investigation.

Each card with a live `audit` window (or a live audit run) shows a badge:
`audit: starting` (window up, run not registered yet), `audit: running`, `audit:
waiting` (bold yellow — Claude stopped or asked a question and is waiting
for you; attach and answer), and `audit: done` / `audit: failed` while
the window is still up. Waiting-state telemetry comes from the `Stop` /
`Notification` / `UserPromptSubmit` hooks emitting `await`/`resume`
events; `tm runs watch` renders the same state as a `waiting` marker on
running audit/create cards. The board polls the run store and tmux for
badge updates every ~2s (this `audit:` badge, and the `run:`, `bots:`,
`clean:` and `review:` badges described below); the ticket list itself
still refreshes only on `r`.

### Board-opened manual sessions

Every other board action drives a Claude session; for a ticket small enough
that the round trip is slower than making the change by hand, `m` is the
human escape hatch. Pressing it ensures the selected ticket's
`tm-<scope>-<key>` session exists with your default manual window layout and
attaches. The layout comes from config:

```toml
[work.manual]
dir = "~/Projects/axiom"    # required: working directory for the windows
windows = [                 # required, in creation order
  { name = "code", command = "nvim" },
  { name = "fish" },        # no command = plain interactive shell
  { name = "claude", command = "claude" },
  { name = "server", command = "make server" },
]
```

With no `[work.manual]` section (or an empty `windows` list), `m` reports a
status-line message instead of acting. Windows are created only when
missing — pressing `m` again just re-attaches, and pressing it on a session
that already holds `audit`/`work`/`fix` windows adds the manual windows
alongside them without duplicating anything. A window whose pane has died
is replaced under a `-2` repeat suffix, like every other tmux-hosted
action.

Manual sessions are human work: no run row is registered in runs.db, and no
badge appears on the card. `dir` is a plain configured directory for now;
opening the windows in the ticket's own worktree (so `tm pr create` can
link the branch) is a possible future refinement.

### Board-launched ticket creation

Pressing `c` on the board launches an interactive Claude session running the
configured create prompt (default `/ticket-create`) and — unlike `a`'s
detached audit launch — attaches immediately: the point is to start
dictating the new ticket right away. Detach (`C-b d`) to land back on the
board; the new ticket shows up on the next `r` refresh. Launching requires:

```toml
[work.create]
dir = "~/Projects/axiom"     # required: where the session runs
# prompt = "/ticket-create"  # optional; this is the default
# prompt_file = ".tskmstr/prompts/create.md"  # optional; see [work.audit]'s prompt_file
# model = "opus"             # optional; see "Which model a launch uses"
```

`prompt_file`'s contents become the opening prompt, mutually exclusive with
`prompt` (a config error if both are set) — no `{key}` substitution applies
here, as no ticket key exists yet. See `[work.audit]`'s `prompt_file` above
for path resolution and the missing-file behavior.

`dir` is the repo whose `.claude/` provides the ticket-create skill and hook
settings. Without the section (or `dir`), `c` reports a status-line message
instead of acting. Unlike `[work.review_watch].dir`, there is no fallback to
`[work.audit].dir` — the section's absence is what disables the key. `dir`
gets the same backend-compatibility fallback the audit dir does: if its
resolved backend doesn't match the current repo's own, the session launches
in the current repo instead, so the in-session `tm ticket create` files
against the board's backend, and the post-detach status line notes the
fallback.

No ticket exists when the session launches, so per-ticket session naming
can't apply: the whole scope shares one keyless `tm-<scope>-create` session
holding a `create` window. One draft at a time — pressing `c` while it is
live re-attaches to it rather than starting a parallel session (a dead
window from a finished draft is aftermath; relaunching appends a suffixed
`create-2` window and lands on it). The launch pre-registers a running
`kind = "create"` row straight away, with the placeholder ticket
`new-ticket` since no ticket exists yet. The session's first `tm ticket
create` adopts that row and re-stamps its ticket to the new key; creating
more tickets in the same session keeps the one row. A session that never
creates a ticket still has its row finished when it ends.

### Board-launched bot-findings watch

Once a ticket's PR is up for review, its bots (`review_bots`) take anywhere
from seconds to tens of minutes to post their findings. Pressing `b` on a
board ticket arms a watcher for it: `tm pr watch <KEY>` resolves the
ticket's open PR and polls `gh` in a detached process, never on the
board's own tick — the board only ever reads the local run db. The card
shows a `bots:` badge: `bots: starting` while the launcher child is still
resolving the PR, `bots: watching` once the poll loop is running, `bots:
ready` (bold — the watcher finished and left unresolved findings) when a
cleanup session is worth launching, `bots: clean` when the bots reviewed
and found nothing (no cleanup needed), and `bots: failed` if the watcher
gave up: either the PR sat open past `max_wait_mins`, or `gh` failed —
after 10 consecutive failures (~7-8 minutes of backoff at the default
`poll_secs`) for an ordinary transient failure (network, rate limit,
expired auth), or immediately, on the very first failed poll, for a
permanent one (e.g. `gh` rejecting a request tm itself built wrong) —
retrying a failure that's going to recur identically forever gains
nothing, so that case skips the backoff. Either way, `tm runs logs
<KEY> --kind review-watch` shows what `gh` actually said.

Pressing `b` again is context-sensitive, mirroring `a`'s attach-or-launch
shape:

- A live cleanup session (see below) → attach to it.
- No cleanup session, but the watcher is `bots: ready` → launch the
  cleanup session.
- The watcher is still `bots: watching` → a status-line message, no
  action.
- Otherwise (no watcher yet, or the last one is `bots: clean`/`bots:
  failed`) → arm a new watcher.

Watching requires:

```toml
[work.review_watch]
dir = "~/Projects/axiom"          # optional; falls back to [work.audit].dir
# prompt = "/bugbot-triage {key} {findings_file}"  # optional; this is the default
# prompt_file = ".tskmstr/prompts/cleanup.md"      # optional; see [work.audit]'s prompt_file
# model = "opus"                  # optional; falls back to [work.audit].model, then [work] default_model
# poll_secs = 45                  # optional, default 45
# max_wait_mins = 1440            # optional, default 1440 (24h)
# on_bots_done = "notify"         # optional, "notify" # auto_arm = false               # optional; arm the watch when a run ends with a PR
| "launch"; default "notify"
```

`poll_secs` is the cadence `tm pr watch`'s foreground loop sleeps between
`gh` checks; `max_wait_mins` is how long it keeps polling an open PR
before giving up. `on_bots_done` gates whether finding unresolved bot
comments spends tokens automatically: `"notify"` (the default) just
leaves the card at `bots: ready` for you to launch by hand; `"launch"`
launches the cleanup session itself the moment the watcher sees
unresolved findings. Zero unresolved findings always goes straight to
`bots: clean` — no cleanup session either way.

`auto_arm = true` arms the watcher without the `b` press. When a
detached lane run (`tm work run <lane> --headless`) or a detached `tm
review fix` pass finishes and its branch has a PR, its supervisor starts
the same detached `tm pr watch <KEY>`, unless a watcher for the ticket is
already running. A fix pass therefore re-arms bot review for the commits
it pushed. Each attempt is recorded as an `auto_arm` event on the run
(`armed tm pr watch`, `already watching (run N)`, or `failed: ...`); a
failure only warns and never fails the run. An unattended interactive
lane (the dispatcher's launch) is covered too: its lane awaiter (`tm work
__await-lane`) arms the watch once the agent signals it is done.
Attended interactive runs and `--fg` runs are not: an attended run ends
through `tm runs finish`, which is not hooked, the same gap
`status_on_pr` has. Combined with
`on_bots_done = "launch"`, a run can go from PR to cleanup session
unattended, so it is off by default.

**Under autopilot the watch only records what the bots said.** While the
ticket's scope has autopilot on (`tm dispatch on` or the TUI toggle), the
watch never launches the cleanup session and never chains `tm review
auto`, whatever `on_bots_done` and `[work.auto_review].auto` say. The lane
supervisor starts the review itself (see [Auto-review](#auto-review)), and a
cleanup session on the same branch would race its fixer. The flag is read
when the watch finishes, so turning autopilot on during a long watch counts.

When there are findings, the watcher writes them to
`${XDG_DATA_HOME:-~/.local/share}/tskmstr/findings/<key>.json` before
finishing, and the cleanup session (the `bugbot` window of the ticket's
`tm-<scope>-<key>` session, launched the same way the `audit` window is) runs
`prompt` with both `{key}` and `{findings_file}` substituted. Unlike the
audit session, nothing in this repo calls `tm ticket audit` for you
inside the cleanup conversation — the axiom-side `/bugbot-triage` skill's
documented first step is `tm runs register --kind bugbot-cleanup <KEY>`,
which adopts the pre-registered run via `TSKMSTR_SESSION_RUN_ID` so the
whole conversation's telemetry lands on it, the same way `tm ticket
audit`/`create` adopt theirs.

### Board-launched vdiff review loop

`vdiff` (https://github.com/jowi-dev/vdiff) is a visual PR reviewer with an
embedded nvim; its `vdiff.nvim` plugin captures per-hunk review comments into
`<git-dir>/vdiff/comments.json` as you review. `V` and `F` close that review
loop from the board without leaving the keyboard: `V` opens the review, `F`
dispatches a fix pass over whatever comments you left.

Pressing `V` on a board ticket resolves its latest `kind = "lane"` run and
opens `vdiff --tui` with `current_dir` set to that run's `worktree` — the
same worktree `tm work run` provisioned, on its existing branch. `--tui`
picks vdiff's terminal frontend over its default window: the board is
already something you are driving over a TTY, possibly a remote one with no
display attached. `vdiff` detects the PR's base branch itself, so no `--pr`
flag or other resolution is needed. Unlike `a`/`w`/`b`, this is a
foreground, terminal-suspending launch (mirroring `L`'s log viewer): the
board leaves the alternate screen and hands the terminal to `vdiff`
directly, since it's an interactive frontend that needs the real TTY, and
returns to an intact board once you quit it. A ticket with no lane run, a lane run whose worktree has since
been removed (`tm work remove`), or a `vdiff` not found on `PATH` all set a
status-line message rather than launching anything or appearing to hang.

Reviewing PRs with no local worktree (someone else's PR, not run from this
board) is out of scope for now — `vdiff` has no `--pr` flag yet.

Pressing `F` dispatches `tm review fix <KEY>` as a watched-child launch, the
same shape as `w`/`b`: `tm review fix` resolves the ticket's lane run,
renders its captured `vdiff` comments via `vdiff --export-comments`, and
dispatches a tracked run in the ticket's existing worktree and branch — no
new worktree, no new branch. The agent does not fix every comment blindly:
it triages them with thatch's `thatch-review-response` skill (legitimate,
intentional, false positive, unlikely edge case), merges comments that share
a root cause, fixes and commits the legitimate ones, and ends with each
comment's outcome: fixed, declined with a one-line reason, or merged with
another. It uses only the skill's triage and fix steps: it never replies to
a review thread or posts a summary comment, since vdiff owns the comment
state. The pass itself runs interactively in a `fix`
window of the ticket's `tm-<scope>-<key>` session (`fix-2` for a second pass), so
`tmux attach -t tm-<scope>-<key>` shows it alongside the ticket's other actions. Its run rows
use `kind = "review-fix"`, so they never shadow the lane run and show up
separately in `tm runs`; there is no board badge for them yet, so track
progress via `tm runs` or the run-detail overlay (`v`). A ticket with no
lane run sets a status-line message immediately; one with a lane run but no
captured comments launches the child, which resolves quickly (like every
watched-child launch) and reports "no comments captured" (or similar) in the
status line without leaving a `review-fix` run behind.

### Board-launched change walkthroughs

Pressing `W` on a board ticket opens an interactive agent session in its
lane worktree that runs the `thatch-change-walkthrough` skill over the
lane's pull request, so you start reviewing from an explanation of the
change instead of the raw diff.

The key reads the ticket's latest `kind = "lane"` run from the runs DB. It
needs three things from it: a worktree that still exists, a recorded PR
URL (written when the lane finishes after opening its PR), and nothing
already live in the ticket's `walkthrough` window. When one is missing the
status line says which, and nothing launches. Otherwise the launch goes
through the same memory and usage admission as the board's other agent
sessions and pre-registers a `kind = "walkthrough"` run. The session then
starts in a `walkthrough` window of the ticket's `tm-<scope>-<key>` session
(`walkthrough-2` when an earlier one's dead window still holds the name).
It launches detached, like `a`; press `s` to attach.

The prompt is configurable under `[work.walkthrough]`, and every field is
optional:

```toml
[work.walkthrough]
# prompt = "..."                                  # optional; ships a built-in default prompt
# prompt_file = ".tskmstr/prompts/walkthrough.md"  # optional; see [work.audit]'s prompt_file above
# model = "opus"                                   # optional; see "Which model a launch uses"
```

`prompt` and `prompt_file` are mutually exclusive, as in the other session
sections. Both support `{key}` (the ticket key) and `{pr}` (the lane's PR
URL). Leave both unset and tm asks the agent to use the
`thatch-change-walkthrough` skill on the PR's diff against its base branch.

### Auto-review

`tm review auto <KEY>` reviews a ticket's PR branch with thatch before a
human does, and writes what it finds where `V` and `F` already look: the
worktree's vdiff comment store, `<git-dir>/vdiff/comments.json`. Each round:

1. Runs an interactive `auto-review` agent in a `review` window of the
   ticket's `tm-<scope>-<key>` session, rooted in the ticket's lane worktree
   (`review-2` for round 2). Round 1 uses thatch's review entry point for
   the lane's runner: `thatch-code-review` on opencode, which fans out
   sub-agents, and the `/thatch:peer-review` command on Claude Code, which
   runs the same specialists in-session. `first_round_skill` pins one
   entry point for every runner. Later rounds use `thatch-review-followup`
   on both runners and are pointed at the previous round's archived
   comments. The agent writes its confirmed findings to
   `<git-dir>/vdiff/auto-review/findings-<loop>-<round>.json`, and the
   round is done once that file exists and parses. `<loop>` is the loop's
   pid and start time, so an agent left over from an earlier loop can never
   signal a later loop's step.
2. Appends the findings to the comment store with vdiff schema v1's rules
   (`c<n>` ids after the existing ones, `created_at`, sorted by
   `(path, start_line)`, pretty-printed). Your own comments are kept. Each
   finding's text starts with `[auto-review · <specialist> · <SEVERITY>]`.
3. With `publish = true`, runs `vdiff --publish-comments <pr>`.
4. Stops if no finding is at or above `fix_threshold`. LOW findings stay in
   the store for you to read in `V`.
5. Otherwise starts an interactive `tm review fix <KEY>` pass in a `fix`
   window (`fix-2` for round 2). The pass is done once the agent writes
   `<git-dir>/vdiff/auto-review/fix-<loop>-<round>.done`, holding
   `{"succeeded": true}` or `{"succeeded": false}`, plus a `declined`
   array of `{"comment": "<path:start-end>", "reason": "..."}` for each
   comment the pass triaged as not needing a change. Then tm moves the
   consumed store to `<git-dir>/vdiff/archive/<round>.json` so the next
   round never re-reads comments with stale line anchors. The next round's
   prompt lists the declines with their reasons, so `thatch-review-followup`
   checks each reason instead of re-reporting the finding as unaddressed.

**The windows are yours to watch and steer.** Attach to the ticket's
session to read a round or type into it. The loop does not wait for claude
to exit: it polls the step's signal file, records an
`auto_review_signalled` event on the step's run when the file appears, and
moves on. The window stays open, and its run stays `running` until you exit
claude there, so memory admission still counts the agent and the idle sweep
hibernates it like any other interactive window. A later step opens beside
a signalled window (`review-2`, `fix-2`), never beside one still working.
`tm merge` removes the windows with the rest of the ticket's session, which
also ends the loop.

tm appends a completion section to every round and fix prompt, so a custom
`prompt_file` that never mentions the signal files still produces them. It
names the exact path and tells the agent to write `<file>.tmp` and rename
it into place. A signal file whose JSON is cut short counts as not ready.
One that is complete JSON of the wrong shape (a finding without `body`, a
string `start_line`) can never become ready, so tm flags the step and
stops the loop with the parse error in its log.

**A step that never signals stops the loop.** If a round or fix pass
writes nothing within `round_timeout_mins` (default 60, per step; `0`
turns the timeout off), or the
idle sweep hibernates it before it signals, tm flags its run for review,
records the round as `stuck`, and stops. The agent may still be working, so
the flag waits: the run ends as `review` ("needs review" in the overview)
when you exit its claude. Until then its window is left open for you, and
blocks a second fix pass from opening beside it. A hibernated step stays
hibernated, so attaching to the session resumes its conversation. A flagged
step that already ended moves to `review` at once. If the step's run is
ended by something else, such as you exiting claude before it signalled, or
the ticket's session is gone, the loop records `stopped` and exits without
flagging. Exiting a window's claude after its run already ended never
changes that run's status.

At `max_review_rounds` with findings still above the threshold, the loop
stops and flags that round's run for review the same way, instead of
fixing again. Each
round records an `auto_review_round` event (`1/2 fix`, `2/2 clean`,
`2/2 capped`, `1/2 fix-failed`, `1/2 stuck`, `1/2 stopped`), and the overview row shows the newest one as
`review 2/2 capped`, drawn as a warning when the loop stopped short of
clean.

On the board, a ticket with an auto-review run shows a `review:` badge.
`review: reviewing` means the loop is alive, including during a fix pass
between rounds. `review: clean` means the newest round came back clean.
`review: needs you` (bold red) means the loop stopped without a clean
verdict: it hit the round cap, the fix pass failed, a step never
signalled, or the loop process died. That holds even while a round's window
and its claude are still open: liveness comes from the loop's pid, which
the loop records on every row it creates as an `auto_review_loop_pid`
event. The round count follows once a round has finished, as in
`review: needs you 2/2`. The badge is computed from the run store and a
local pid check, never from GitHub, and only the ticket's newest
auto-review run counts. A fix you make by hand after a cap isn't detected,
so the badge stays at `needs you` until another round runs.

```toml
[work.auto_review]
# prompt_file = ".tskmstr/prompts/auto-review.md"  # tm init scaffolds this with the review prompt
# prompt = "..."                  # or a string template; not both
# fix_threshold = "medium"        # low | medium | high | blocking
# max_review_rounds = 2
# publish = false                 # post each round with vdiff --publish-comments
# auto = false                    # chain from a clean tm pr watch
# round_timeout_mins = 60         # per round and per fix pass, then flag and stop; 0 = no timeout
# first_round_skill = "thatch-code-review"  # round 1's {skill}; unset = the runner's default
```

The prompt is rendered per round with `{key}`, `{round}`, `{skill}`,
`{findings_file}`, `{archive}` and `{prior}` (a sentence pointing a
follow-up round at the archive, then the previous fix pass's declines). With `auto = true`, a `tm pr watch` that
finds every bot done with nothing unresolved launches `tm review auto` for
the ticket. A watch that hands off to a bugbot cleanup session does not
chain, because tm can't see that interactive session finish.

**Under autopilot, review bots never gate the review.** While the ticket's
scope has autopilot on, a lane run that finishes with a PR starts `tm
review auto` straight away, without waiting for any review bot, and
records an `autopilot_review` event on the run (`started tm review auto`
or `failed: ...`). A headless lane starts it from its supervisor; the
dispatcher's interactive lanes start it from their lane awaiter (`tm work
__await-lane`). This keys on the flag, not on how the lane was launched,
so a headless lane you start by hand takes this path too. An attended
interactive lane (no `--headless`, no `--unattended`) has neither, so it
does not.
Before each fix round, the loop imports the PR's unresolved `review_bots`
threads into the comment store the same way `tm review import` imports
human ones, so one fix pass handles thatch's findings and bugbot's comments
together. Each bot thread is imported once, and a thread bugbot posts
late is picked up by the next fix round. Bot comments only ride along: a round
whose own findings are all below `fix_threshold` does not fix, even when
bugbot left comments. Those stay out of the store, on the PR, for you.
With autopilot off, none of this applies.

Every automatic fix pass, from `tm review auto`, `tm review import --fix`,
or a CI fix, stops at `[dispatch] max_fix_rounds` (default 3). The cap counts every
`review-fix` run the ticket has had, including ones you started with `F`.

### Importing a GitHub review

**`tm review import <KEY>` copies the unresolved human review threads on a
ticket's PR into the same comment store**, so a review left on github.com
shows in `V` and feeds `F` like a local comment. Each thread becomes one
comment whose text starts with `[github · @author]`, with the replies
folded in and the thread URL at the end. A thread whose code moved since
the review is anchored at its original line and marked
`(outdated: was L<n> @ <sha>)`.

Review-bot threads (`review_bots`) are skipped (under autopilot,
`tm review auto` imports those itself before each fix round), and so are
comments tm or vdiff posted, such as a published auto-review finding. Each GitHub comment
is imported once: `<git-dir>/vdiff/imported-threads.json` records what was
imported. An import that added anything records a `review_import` event,
and the overview row shows it as `gh 2 imported`.

With `--fix`, tm then runs `tm review fix <KEY> --fg` over the store,
unless the ticket is at `max_fix_rounds`. A successful pass archives the
store to `<git-dir>/vdiff/archive/import-<n>.json`.

```toml
[dispatch]
# max_fix_rounds = 3        # automatic fix passes per ticket, every source

[review]
# resolve_imported = false  # after a fix pass that pushed, reply
#                           # "Addressed in <sha>." and resolve each thread
```

See `docs/plans/gh-120-import-github-review.md` for the details.

### Fixing failing CI

**With `[dispatch] fix_failing_ci = true`, autopilot starts a fix pass when
a lane PR's CI fails** (GitHub issue #226). It is off by default and only
runs while autopilot is on for the repo: each dispatch tick checks the PR
of every finished lane with nothing running.

A pass starts when every check on the PR's head commit has finished and at
least one failed. A check still running holds it back, so a re-run in
progress never triggers, and neither does a re-run that passes. The pass
runs `tm review ci-fix <KEY>`: an interactive `review-fix` run in a `fix`
window of the ticket's session, whose prompt lists the failing checks and
carries their failure logs (`gh run view --log-failed`), trimmed to about
24 KB in total. The agent fixes the cause on the PR's branch and pushes.

One pass runs per red head commit. tm records a `ci_fix started <sha>`
event on the lane run before it starts the pass, so later ticks leave that
commit alone. A new push that fails again gets its own pass.

CI fixes count against `[dispatch] max_fix_rounds` with every other fix
pass. At the cap, tm starts nothing, records `ci_fix capped <sha>`, flags
the lane for review, and sends the fix-cap notification.

`tm review ci-fix <KEY>` runs a pass by hand. It ignores the cap.

```toml
[dispatch]
# fix_failing_ci = false    # needs autopilot on for the repo
```

### Merging automatically

**With `[dispatch] auto_merge`, autopilot merges tickets on its own once
their review is complete** (GitHub issues #243, #247). It adds each one to
the repo's merge queue (see "The merge queue" below), which then merges
them in order. It is `"off"` by default and only adds tickets while
autopilot is on for the repo. The two other values say when a review counts
as complete:

- **`"approved"`** queues a PR at the overview's Ready to merge: an
  explicit GitHub approval, no conflicts, and green checks.
- **`"reviewed"`** also queues a PR at Awaiting review: the review bots and
  auto-review are done, any cleanup has finished, and nothing is running.
  **This merges with no human approval at all.** Use it only in a repo
  where you trust auto-review and CI to stand in for a reviewer.

A PR with a failing check is never queued this way; `fix_failing_ci` owns
it. When several PRs qualify on one tick, the lowest-numbered one is queued
first.

**A merge epic limits what autopilot queues.** Press `m` on an epic in the
board's epic picker (`e`) to make it the repo's merge epic; `m` on it again,
or on `All epics`, clears it. With one set, autopilot only queues that
epic's tickets. You can still queue any ticket by hand. The merge epic is
separate from the priority epic (`P` in the same picker), so lanes and
merges can work on different epics.

**One queue entry per head commit.** When autopilot queues a ticket, tm
records an `auto_merge queued <sha>` event on the lane run. If you remove
the ticket from the queue, autopilot does not add it back until the PR's
head changes, for example after a fix pass pushes.

```toml
[dispatch]
# auto_merge = "off"        # or "approved", or "reviewed" (no human approval)
```

### The merge queue

**The merge queue is a per-repo list of tickets waiting to merge, kept in
runs.db** (GitHub issue #247). It outlives the TUI, the dispatch tick reads
it with or without a TUI open, and every tick merges at most one of its
tickets per repo.

**Adding tickets.** Autopilot adds reviewed tickets as described above. You
add any ticket by hand, whether autopilot is on or off:

- `tm merge --queue KEY...` inside the repo. It also records the repo's
  checkout, so the dispatch timer's `tm dispatch tick --all` drains the
  queue even while autopilot is off. `tm merge --unqueue KEY...` removes
  tickets.
- `+` on a board card or an overview row. `+` again removes it.

**Draining.** Each dispatch tick starts `tm merge` for **the highest ticket
in the queue that is ready**. A ticket is ready when its PR is open with
green (or no) checks, it is not a draft, no reviewer requested changes, and
nothing is running for it. A ticket that autopilot queued must also still
pass its `auto_merge` mode, so turning autopilot off stops those but not
yours. A ticket that is not ready keeps its place, and the queue shows why
it is waiting (`checks pending`, `no open PR`, `autopilot off`, ...).
Conflicts do not block a ticket: `tm merge` rebases it and opens its
conflict session as usual.

**One merge runs per repo at a time.** Each merge rebases onto the base the
previous one changed, so a tick starts nothing while the repo has an
automerge or a `tm merge` conflict session running.

**A merge that does not land holds its ticket.** A merged ticket leaves the
queue. Otherwise the ticket stays where it is, marked held with the reason,
and is not tried again until its PR's head changes. That holds in both
modes: in `"reviewed"` the failed `auto-merge` run does not take the PR out
of Awaiting review. A ticket whose PR was merged or closed some other way
also leaves the queue.

Each merge is an `auto-merge` run: `tm dispatch` spawns `tm merge <KEY>`
detached in the repo, logging to
`~/.local/state/tskmstr/auto-merge/<key>.log`. Because it is `tm merge`,
every gate `tm merge` applies holds for it too: the wait for green checks
on the pushed head, `verify_command`, and the conflict
session. The run ends `done` when the PR merged. Anything else ends it
`failed`, with the reason as its blocker, and flags the ticket's lane run
for review. That covers a conflict session that was handed back, checks
still running at `checks_timeout_secs`, and any refusal or error. A failed
or interrupted automerge sends one desktop notification.

**Seeing and reordering it.** `Q` on the board or the overview opens the
merge queue view: the board's repo, or every repo the overview shows plus
any other repo with queued tickets. Each repo lists its merge epic, then its
tickets in merge order, each with who added it (`manual` or `autopilot`) and
its state: `waiting` (with the reason), `merging`, or `held` (with the
reason). In the view:

| Key | Action |
|---|---|
| `j`/`k` | Move the highlight |
| `Enter`/`Space` | Grab the highlighted ticket; `j`/`k` then move it within its repo's queue, and `Enter`/`Space` drops it there. `Esc` cancels the move |
| `x` | Remove the highlighted ticket from the queue |
| `E` | Clear the repo's merge epic |
| `r` | Reload (the view also reloads every ~2 seconds) |
| `Esc`/`q` | Back to the board or overview |

`tm dispatch tick` prints what the queue did (`automerge GH-12 queued`,
`started`, `left the queue`). `tm dispatch status` shows each repo's newest
automerge, its merge epic and its queue.

**The queue is not the board's merge batch.** `Space` and `M` on the board
and the overview build a *merge batch*: a set kept in TUI memory that
merges right away in one `tm merge K1 K2 ...` when you confirm it (see
"Batching several tickets for one merge" below). Use the batch to merge
now, and the queue to merge later, once each ticket is ready.

### Merging from the board

Merging is the one lifecycle step that used to force you out of the board:
`tm ticket create` moves a ticket to `status_on_create`, `tm pr create` to
`status_on_pr`, and the board launches everything in between — but the
merge itself meant a browser or another terminal, plus a manual status
move afterwards. Pressing `M` on a board ticket closes that gap.

`M` first resolves the ticket's open PR — the same single bounded
`gh pr list` lookup the `o` key uses, against the ticket's lane repo
(falling back to the board's own repo). A ticket with no open PR — never
opened, or already merged or closed — just sets a status-line message;
nothing is merged and no status is touched. Ungated by column, like `a`:
the PR resolution itself is the authority on whether there's anything to
merge.

When an open PR resolves, a confirmation window names exactly what
confirming will do: the PR number and title, and the ticket's post-merge
status (`status_on_merge`, or "merge only" when it's unset). `y`/`Enter`
confirms; `n`/`Esc`/`q` cancels and leaves everything untouched — every
other key is inert while the prompt is up.

When the PR is stacked on open parent PRs, the window also asks "Also
merge parent PR #N (KEY)?" for each one and lists the merge plan: every
PR in order, with the branch it lands on. `y` merges the parents first,
root first, then the selected PR, all into the default branch. `o` merges
only the selected PR, into its parent's branch. The board always runs
`tm merge --no-parents` with the keys it chose, so the child never stops
to ask. See "Merging stacked PRs" below.

Confirming runs `tm merge <KEY>` itself, spawned as a detached, watched
child process — the same launch-and-poll mechanism `w`/`b`/`F` use, so the
board keeps redrawing and taking input while it runs rather than freezing
for however long the merge takes. A "merging `<KEY>` via `tm merge`..."
status line shows immediately; a second `M` press (or confirm) for the
same ticket is refused with "merge for `<KEY>` already in flight" while
it's out. That single command does everything "Merging a ticket's PR"
below describes: rebase onto a moved base, an agent-assisted conflict
window if the rebase can't complete cleanly, `gh pr merge`, a local
base-branch sync, worktree/branch cleanup, and the advisory
`status_on_merge` transition.

A clean merge reports its outcome on the status line and refetches the
board's tickets, so a moved ticket changes column (or, on the GitHub
backend, a closed one leaves the board) right away. A rebase that hits
conflicts is not a failure: it hands off to the merge tmux window for the
agent (or you) to resolve, and the status line names that window and the
`tm merge <KEY>` to rerun once it's resolved — the rebase itself is left
in progress on disk in the meantime. Any other failure (no mergeable PR, a
`gh`/`git` error) surfaces as its own status-line message; nothing is
merged and no status is touched.

#### Batching several tickets for one merge

`Space` on a board card toggles it in and out of a merge batch; a batched
card shows a magenta `+` after its readiness glyph. A ticket whose merge is
already in flight can't be batched (the status line says so). With anything
batched, `M` skips the PR lookup and opens a "Merge batch" confirmation
listing every batched key in board order (column, then position), which is
the order `tm merge` receives them. Confirming runs one
`tm merge KEY1 KEY2 ...` watched child (see "Merging several tickets at once"
below), clears the batch, and marks every key in flight until it
finishes. Cancelling leaves the batch as it was. With nothing batched, `M`
merges the hovered ticket exactly as described above.

A batch lives only in the TUI and merges as soon as you confirm. To have
tickets merge later, each once it is ready, add them to the merge queue
with `+` instead (see "The merge queue" above).

### Merging a ticket's PR

`tm merge <KEY>` is what the board's `M` key runs (see "Merging from the
board" above) and works standalone from any shell the same way. It
resolves `<KEY>`'s open PR (the same lookup `M`/`o` use), then runs through
these stages:

0. **Refuse a red base.** Before fetching or rebasing, `tm merge` reads
   the checks on the head commit of the PR's base branch. When any of
   them failed, it stops with exit `1` and names the base, the commit and
   the failing checks: a rebase onto a broken base can't tell its own
   failures from the base's, and every merge on top buries the breakage
   deeper. Pending checks don't block, and a failure to read the checks
   only warns. Pass `--allow-red-base` to merge anyway, e.g. when the PR
   is the fix for the broken base. In a batch, a ticket refused this way
   is recorded as failed and the batch moves on.

1. **Fetch and catch up.** `git fetch origin` in the ticket's local
   checkout (found the same way `tm work session` locates one: the newest
   run row for `<KEY>` checked out on the PR's branch, falling back to
   `cwd` or the repo root). If the local branch trails its own
   `origin/<branch>`, it's fast-forwarded first. A branch that has
   diverged from its own remote (neither side is an ancestor of the
   other) is reported and left alone — reconcile it by hand.
2. **Auto-rebase onto a moved base.** If `origin/<base>` (the PR's base
   branch, e.g. `main`) isn't yet an ancestor of the PR branch, `tm merge`
   rebases the branch onto it. A clean rebase is force-pushed
   (`--force-with-lease`) automatically. If `[work.merge] verify_command`
   is set (for example `cargo test`), it runs in the checkout first, and a
   non-zero exit stops the merge with nothing pushed. A checkout with
   uncommitted changes is refused rather than rebased out from under you.
   `[work.merge] strategy` changes how the branch catches up (see
   "Choosing a merge strategy" below): `squash` squashes it into one
   commit before the rebase, and `merge` merges the base into it instead
   and pushes without force.
3. **Agent-assisted conflict resolution.** A rebase that stops on
   conflicts opens a `merge` window running the configured agent with a
   conflict-resolution prompt — on your *current* tmux session's window
   when `tm merge` is itself run inside tmux, or a standalone
   `tm-<scope>-<key>` ticket session otherwise (same session-targeting
   `tm work session` uses). The default prompt lists the pull requests
   merged into the base since the branch was cut that changed the
   conflicted files (number, title, trimmed body; see `{upstream_context}`
   below), and tells the agent to recall those branches' archived thatch
   memories and to run only tests scoped to the conflicted area until the
   rebase finishes. `tm merge` then polls until the rebase
   completes, the window dies, or 15 minutes pass with no resolution. A
   session that never resolves isn't a failure: the rebase is left
   in-progress on disk, `tm merge` exits `2`, and it prints exactly how to
   pick it back up — `tmux attach -t <target>` to keep resolving, or
   `git -C <dir> rebase --abort` to bail out.

   Every rebase `tm merge` runs turns on git's **rerere** ("reuse
   recorded resolution") for that command only, by passing
   `-c rerere.enabled=true -c rerere.autoupdate=true`; your git config is
   not changed. A conflict resolved once is resolved again automatically
   the next time it appears: a rerun after an abort, the stale-base retry
   in stage 4, or another ticket in a batch that hits the same upstream
   change. When rerere resolves every conflict in a stop, `tm merge`
   continues the rebase itself and opens no conflict window. A window
   opens only for conflicts rerere did not resolve. Recorded resolutions
   live in the repository's shared git directory (`rr-cache`), so all of
   its worktrees use them. Once that directory exists, git also turns
   rerere on for your own rebases and merges in that repository. A wrong
   recorded resolution repeats too: clear it with
   `git rerere forget <path>` while the conflict is in progress.
4. **Wait for green checks, then merge.** A rebased head is a commit CI
   has never seen: the PR's old green checks belong to the old head. So
   before merging, `tm merge` polls the PR's checks every 15 seconds,
   printing progress, until every check on the head it pushed has passed.
   It ignores checks GitHub still reports for the old head, and when the
   PR had checks before the push it waits for them to start on the new
   one. A PR with no checks at all merges straight away. The same gate
   applies when nothing was pushed, so a rerun after a timeout never
   merges a head that is still running or red. A failing check stops the
   merge: the PR stays open, the branch stays pushed, the failing checks
   are named, and `tm merge` exits `1`. Checks still running after
   `[work.merge] checks_timeout_secs` (default 30 minutes) hand the ticket
   back unmerged with exit `2`; rerun `tm merge <KEY>` once they finish.
   An interactive `tm merge` now takes as long as CI does. Turn the gate
   off with `[work.merge] wait_for_checks = false`.

   The merge itself is `gh pr merge`, using the repository's default merge method —
   the same "first enabled of merge commit, squash, rebase" order the
   board's `M` key and GitHub's own merge button use. No per-invocation
   override in v1. If GitHub rejects the merge because the branch is
   behind its base (branch protection's "require branches to be up to
   date", or the base moving mid-merge), `tm merge` fetches, rebases the
   checkout onto the current `origin/<base>`, runs `verify_command`,
   force-pushes with lease, waits for the checks on that head the same
   way, and retries the merge once. Conflicts in that rebase go through the same
   conflict session as stage 3 (and hand back the same way, exit `2`). A
   second rejection, or a stale-base rejection with no local checkout to
   rebase, is an error. Other rejections are never retried.
5. **Sync the local base.** `git fetch origin` again, then fast-forward the
   repo root's checkout of the base branch if it's currently on that
   branch and clean (or fetch it straight to the ref if the repo root is
   checked out elsewhere) — best-effort; a dirty or diverged base is
   reported with the manual command to run instead.
6. **Clean up.** Best-effort removal of the ticket's worktree (if it's a
   separate `git worktree`, not the repo root) and deletion of its local
   branch (only once the local branch matches `origin/<branch>`).
   Skipped, with a warning naming the manual follow-up command, when `cwd`
   is inside the worktree being removed — you can't remove the worktree
   you're standing in. Then every live run (`queued`, `running`,
   `hibernated`) recorded for the ticket is finished as `done`, and a
   `running` run's agent process, if still alive, is stopped (`SIGKILL`,
   as idle hibernation does) — unless `tm merge` is itself running inside
   the ticket's session, where the rows are finished but agents are left
   alone with a warning. This drops merged tickets out of `tm runs watch`'s
   live columns and `tm overview`. Then the ticket's `tm-<scope>-<key>` tmux session
   has every window's scrollback archived and is killed. It is left running
   instead, with a warning, if it hosts another ticket's live run, if it is the session
   `tm merge` is running in, or if archiving fails (see "Archived
   scrollback").
7. **`status_on_merge`.** Same advisory transition the board's `M` key
   applies (see its config docs below).
8. **Stale status-label sweep (GitHub backend).** If the ticket's issue is
   now closed (typically GitHub closing it for the PR's `Closes #N`), any
   `tm:status/*` label left on it is removed, with or without
   `status_on_merge`. An issue that's still open (a PR that only says
   `Refs #N`) keeps its label. GitHub closes the issue asynchronously, so a
   rare close that lands after this step is caught by `tm backend
   clean-status-labels`. A failure here only warns.
9. **Stacked children.** Every PR already merged into this PR's branch
   (a stacked PR, `tm pr create --base <blocker branch>`, merged outside
   `tm merge`), and transitively into those PRs' branches, has its ticket
   moved to `status_on_merge`, or `Done` when that's unset, with the same
   label sweep and the same run close-out and session archive-then-kill
   as step 6. GitHub only honours `Closes #N` on a PR into the default
   branch, so nothing else closes those issues. Already-done tickets are
   reported, not moved. A failure here only warns; `tm drift` still finds
   any left behind.
10. **Branch memory consolidation.** tm starts a short headless agent
    session in a `memory` window, at the repo root, on the same tmux
    session a conflict session would use. The agent lists the thatch
    memories scoped to the merged branch in the project store and exits
    straight away if there are none. Otherwise it folds them into one
    unscoped archived record and forgets the originals, so branch-scoped
    memories don't go stale once their branch is deleted. tm doesn't
    wait for it: the window closes when the agent exits, and its output
    goes to `merge-memory-<key>-<timestamp>.log` under tm's run-state
    directory. The session has no run row, so it is confined instead:
    it can call thatch's MCP tools and nothing else (no shell, no file
    edits), and it gets a 30-turn budget. Under opencode, which has no
    flag for that, it runs without the permission bypass and your own
    opencode `permission` config decides. A merge that fails or is
    handed back starts no session. A failure to start one only warns and
    never changes the exit code. Turn it off with `[work.merge]
    consolidate_memories = false`.

Exit codes: `0` merged (steps 4-10 all attempted; cleanup/base-sync
warnings don't change this), `2` a conflict session never resolved (step
3, or the step 4 retry) or the checks were still running at the timeout
(step 4), `1` any other error (no open PR, a diverged branch, a dirty
worktree, a failing check, a failing `verify_command`, a red base without
`--allow-red-base`, a `gh`/`git` failure).

V1 boundaries, matched to the board's `M` key and worth knowing before you
rely on this:

- **The conflict session is a `merge-conflict` run.** Each conflict
  session (one per ticket, or one shared session for a batch, whose row
  names the first conflicted key and records the full list in a
  `merge-batch` event) shows up in `tm runs --kind merge-conflict` while it
  is open. It ends `done` when the rebase resolves and `failed` when it is
  handed back, unless the session's own exit finished it first.
- **No PR merge-method override.** `gh pr merge` always uses the repo's
  configured default, same as `M`. `[work.merge] strategy` only changes how
  the branch catches up with its base before that.
- **Cleanup is best-effort.** A failed worktree removal or branch deletion
  never fails the command — it's reported with the exact manual command to
  finish the job, and the PR is already merged by that point regardless.
- **Cleanup is skipped from inside the worktree.** Running `tm merge` from
  a shell whose `cwd` is inside the ticket's worktree can't remove that
  worktree (you'd be removing your own cwd); the branch deletion that
  depends on it is skipped too, with pointers to finish both once you `cd`
  out.

### Merging stacked PRs

A stacked PR is opened against another open PR's branch instead of the
default branch, so it can build on code that has not landed yet. Stacks
can be several levels deep: C on B on A on `main`. GitHub keeps a PR's
base as it was opened. When the parent merges, its branch usually stays,
so GitHub never moves the child's base to `main`. Merging the child then
lands it on a branch nothing reads.

`tm merge` works out each PR's stack before it merges:

- **Parent already merged.** The PR's base is a dead branch. `tm merge`
  switches the PR's base (`gh pr edit --base`) to where the parent landed
  and rebases onto that, without asking. It follows a chain of merged
  parents down to the first live branch. The default branch (from
  `origin/HEAD`) and every lane's `base_branch` are never treated as dead,
  even when some merged PR came from them.
- **Parent still open.** `tm merge` lists each open parent ("Also merge
  parent PR #N (KEY)?"), prints the merge plan for each answer, and then
  asks on the terminal. Yes adds the parents to the merge, root first, so
  every PR lands on the default branch. No merges the PR into its parent's
  branch, and the "if no" plan names that branch. `--with-parents` and `--no-parents` answer without asking.
  Without a terminal and without either flag, the parents are left out.
  A parent whose PR names no ticket cannot be merged by key, so the offer
  stops below it.
- **Batches.** Parents in the same batch merge before their children,
  whatever order the keys were given in. A child waits while its parent is
  in the shared conflict session, and is skipped (reported as failed) when
  its parent does not merge.

The automerge sweep never adds parents: a headless merge cannot ask. It
still switches a PR off a merged parent's branch.

### Merging several tickets at once

`tm merge KEY1 KEY2 KEY3` merges a queue of tickets in one invocation. A
single key always takes the single-ticket flow above, unchanged. With two
or more keys, tm works in two phases:

1. **Unattended merges.** tm first prints the merge plan. Tickets are
   processed in the order given, one at a time, except that a stacked
   ticket's parents in the batch move ahead of it (see "Merging stacked
   PRs"); parallel rebases would race on the repo. Each runs
   stages 1-2 above. A ticket that rebases cleanly, or needs no rebase,
   goes straight through stages 4-7, including stage 4's wait for its own
   checks, before the next ticket starts. A
   ticket that stops on conflicts is set aside with its rebase left in
   progress on disk. A ticket that errors, for example one with no open PR,
   is reported and the batch moves on.
2. **One shared conflict session.** If exactly one ticket was set aside,
   it gets the normal single-ticket session. If two or more were, tm opens
   a single `merge` window whose prompt lists every conflicting ticket's
   key, branch, base, and checkout directory, and asks the agent to resolve
   them in order. tm polls all of them together. The timeout is 15 minutes
   per set-aside ticket. Once polling ends, each ticket whose rebase
   resolved is pushed, merged, cleaned up, and transitioned. The rest are
   handed back. A handed-back ticket's session is never killed. When the
   shared window lives in a merged ticket's session (the case outside tmux),
   that session is also kept while any ticket is still handed back to it.

The batch ends with one memory-consolidation session (stage 10) naming
every branch it merged, not one session per branch. A batch spanning
several repos gets one session per repo.

The batch ends with a summary of what merged, what was handed back, whose
checks were still pending, and what failed. The exit code is `1` if any
ticket failed (a failing check counts), else `2` if any was handed back or
still had checks pending, else `0`.

Two boundaries worth knowing:

- **The board's `M` key batches only what you batch.** Batch tickets with
  `Space` first (see "Batching several tickets for one merge" above);
  with nothing batched, `M` merges just the selected ticket.
- **Earlier merges can leave a later ticket behind its base.** A ticket
  that resolved in the shared session was rebased onto the base as it was
  then; if another batch ticket merged into that base since, branch
  protection may refuse it. The stage-4 retry covers this: the ticket is
  rebased and merged again once. Conflicts in that rebase open a
  single-ticket conflict session; if it never resolves, the ticket is
  handed back. A ticket still rejected after the retry is reported as
  failed; rerun `tm merge <KEY>` for it.

### `[work.merge]`: merge settings

Both the board's `M` key and `tm merge <KEY>` share this section. It
configures the agent session a rebase conflict opens (stage 3 above), the
checks gate and `verify_command` (stages 2 and 4), and the post-merge
memory session (stage 10); it never gates whether merging is available at all, unlike `[work.audit]`'s
`dir`. Every field is optional:

```toml
[work.merge]
# prompt = "..."                              # optional; ships a built-in default prompt
# prompt_file = ".tskmstr/prompts/merge.md"    # optional; see [work.audit]'s prompt_file above
# model = "opus"                               # optional; see "Which model a launch uses"
# batch_conflict_prompt = "..."               # optional; combined session for `tm merge KEY1 KEY2 ...`
# consolidate_memories = false                # optional; default true, see stage 10
# strategy = "squash"                         # optional; "rebase" (default), "squash", or "merge"
# wait_for_checks = false                     # optional; default true, see stage 4
# checks_timeout_secs = 1800                  # optional; default 1800 (30 minutes)
# verify_command = "cargo test"               # optional; runs before every push, see stage 2
```

`prompt_file` and `prompt` are mutually exclusive — setting both is a
config error, same as `[work.audit]`/`[work.create]`/`[work.review_watch]`.
Leave both unset and tm ships a sensible default prompt itself,
`{key}`/`{branch}`/`{base}`-substituted the same way `prompt`/`prompt_file`
are — no config is required to get a working conflict-resolution session.
`{key}` is the ticket key, `{branch}` is the PR's branch, and `{base}` is
the PR's base branch (e.g. `main`).

`{upstream_context}` (in `prompt`, `prompt_file`, and
`batch_conflict_prompt`) is replaced with the pull requests behind the
upstream commits that touched the conflicted files: the commits in
`<branch tip before the rebase>..origin/<base>` touching those paths,
each mapped to its PR with `gh api repos/{owner}/{repo}/commits/<sha>/pulls`.
Each PR appears once, as `- PR #N: title` with its body indented below,
and the bodies are trimmed to share a 12,000-byte cap. Only the newest 25
matching commits are looked up; the placeholder notes how many older ones
were skipped. If a single commit's `gh` lookup fails, the PRs already found
are kept and the placeholder notes the gap. If the `git` lookup fails, or
every `gh` lookup fails, the placeholder says the context is unavailable
and why. Either way the session still opens. A template without the placeholder skips
the lookup and renders exactly as before. In `batch_conflict_prompt` it
becomes one `<KEY> upstream context:` section per conflicting ticket.

`model` takes precedence over `[work]
default_model` for conflict sessions, the same way `[work.audit].model`
does for audits.

`batch_conflict_prompt` is the template for the single combined session a
multi-key `tm merge` opens when its tickets stop on conflicts (see
"Merging several tickets at once" above). Its `{ticket_list}`
placeholder is replaced with one line per conflicting ticket giving its
key, branch, base, and checkout directory; `{upstream_context}` works as
described above. Leave it unset and tm ships
a built-in batch prompt. It is independent of `prompt`/`prompt_file`,
which stay single-ticket only, so setting it alongside either is fine.

`consolidate_memories` turns off the post-merge memory-consolidation
session (stage 10). It is on by default. That session uses `model` the
same way the conflict sessions do.

`wait_for_checks` and `checks_timeout_secs` control stage 4's wait for
green checks: on by default, handing the ticket back after 30 minutes.
`verify_command` is a shell command (run with `sh -c`) that runs in the
branch's checkout after a rebase and before every push. Its output goes
to `merge-<KEY>-verify.log` in tm's run-state directory, which `tm merge`
names when it starts the command and again if it fails. It catches breakage before CI does, so the conflict agent
doesn't need to run the full suite after every commit. A non-zero exit
stops the merge with nothing pushed. Unset, nothing runs.

#### Choosing a merge strategy

A rebase stops at every commit that conflicts, so a long branch that
touches a file the base restructured can need several conflict passes.
`strategy` picks how stage 2 brings the branch up to date instead:

- **`rebase`** (the default): rebase the branch's commits onto
  `origin/<base>`, exactly as described above.
- **`squash`**: squash the branch's commits since its merge base into one
  commit, titled with the PR's title, then rebase that commit. Every
  conflict comes up in one pass. The squash only happens when a rebase is
  needed. If the repo merges PRs with a merge commit, tm warns that the
  branch's commit history won't reach the base, but squashes anyway. tm
  logs `squashed <branch> (was <tip>)` right after the squash, and a
  conflict session that is handed back repeats the original tip, so if the
  flow stops for any reason, `git reset --hard <tip>` restores the
  unsquashed commits.
- **`merge`**: merge `origin/<base>` into the branch (`git merge --no-ff`).
  One conflict pass and no rewritten history, at the cost of a merge
  commit on the branch, which is pushed without force.

The conflict session follows the strategy. Its built-in prompt (single and
batch) finishes with `git rebase --continue` for `rebase` and `squash`, and
with `git commit --no-edit` for `merge`, and tm polls for the rebase or the
merge accordingly. A custom `prompt`, `prompt_file`, or
`batch_conflict_prompt` is used as written for every strategy, so keep its
instructions in line with the strategy you set. The stage-4 retry uses the
same strategy.

### Retro board

Pressing `R` on the board opens a full-screen "Retro" list: every ticket in
`default_project_key` that shipped (moved to a `Done`-category status)
within the last 30 days and has no recorded retro verdict yet (see
"Recording ship-defect retros" below), newest-resolved first. Bounded to a
recent window rather than every `Done` ticket ever, so the screen reads as
a queue to clear, not a wall of history. Once a ticket has a verdict —
recorded here or via `tm ticket retro` — it drops off the list for good.

Each row shows the ticket's key and summary plus its latest `kind = lane`
run's cost and model mix, when it has one. A ticket with no lane run at all
(common — not all shipped work goes through a lane) shows `no run`, kept
visibly distinct from a run that cost `$0.00` — that distinction is the
whole point, since it separates "shipped manually" from "shipped cheaply".

| Key | Action |
|---|---|
| `j` / `k` / arrows | Move the cursor |
| `d` | Flag a defect: opens a severity picker (`Minor`/`Major`/`Critical`), then an optional one-line note |
| `c` | Mark the highlighted ticket clean, immediately, no picker |
| `r` | Refetch the retro list from Jira |
| `o` | Open the highlighted ticket in the browser |
| `Esc` / `q` | Return to the board |
| `?` | Toggle the help overlay |

The note step is a single-line field built up a character at a time
(`Backspace` deletes, `Enter` submits — blank submits with no note, `Esc`
cancels the whole defect flow, ticket included). It doesn't shell out to
`$EDITOR` the way `tm ticket comment`'s prompter does: doing that from
inside the board would mean suspending raw mode and the alternate screen
around the child process, the same dance `a`/`L` already do for `tmux
attach`/`less`, and wiring the `EditorPrompter` trait through the TUI's
dependencies for one optional field wasn't worth the extra moving parts.
If you need a longer note, `tm ticket retro <KEY> --defect --severity
<...> --note "..."` isn't limited to one line.

A successful verdict removes the ticket from the list immediately (no
refetch) and confirms in the status line (`Recorded clean for PROJ-3`); a
failed one (e.g. the runs database is unavailable) leaves the ticket in
place and shows the error instead — the board never freezes or panics on a
failed Jira/store call here, same stance as everywhere else in the TUI.
When nothing is awaiting a verdict, the screen says so plainly rather than
rendering an empty box — that's the steady state this screen is meant to
reach, not an error.

## Configuration

`tm init` writes both files described below interactively; everything here
can also be authored by hand.

Global config lives at `~/.config/tskmstr/config.toml`:

```toml
jira_base_url = "https://example.atlassian.net"
jira_email = "dev@example.com"
default_project_key = "PROJ"
default_assignee_account_id = "..."   # filled in by `tm auth login`
# epic_issue_type = "Epic"            # optional, see below; this is the default
# status_on_pr = "In Review"          # optional, see below
# status_on_create = "In Progress"    # optional, see below
# status_on_merge = "Done"            # optional, see below
# status_on_run_start = "In Progress" # optional, see below
# review_bots = ["cursor[bot]"]       # optional, see below; this is the default
# board_column_order = ["To Do", "In Progress", "Code Review"]  # optional, see below

# [ready]                             # optional, see below
# require_audit = true                # the default
# inherit_epic_blockers = true        # the default

# [backend]                           # optional, see below; "jira" is the default
# provider = "jira"

# [agent]                              # optional, see below; "claude" is the default
# default = "claude"                   # or "opencode"
# available = ["claude", "opencode"]   # fallback order; optional
```

A repo can override any subset of these fields with a `.tskmstr.toml` in
its root; fields it doesn't set fall back to the global config.
`jira_base_url`, `jira_email`, and `default_project_key` must resolve
between the two files whenever the Jira backend is selected, or `tm`
refuses to run; `default_assignee_account_id`, `epic_issue_type`, `status_on_pr`,
`status_on_create`, `status_on_merge`, `status_on_run_start`, `review_bots`,
`board_column_order`, `[ready]`, and `[backend]` are optional.

`epic_issue_type` is the Jira issue type name `tm ticket create --epic`
creates and `tm ticket parent` checks a parent against (case-insensitively).
It defaults to `"Epic"`; set it when your project's epic type is named
something else. `tm` doesn't look the type up first: if the project has no
issue type by that name, Jira's create error is shown as is. Like the other
Jira fields it can also live under `[backend.jira]`.

### Relative `repo`/`dir` paths in a repo-local config

A `[work.lanes.<name>].repo`, `[work.audit].dir`, or `[work.manual].dir`
value set by a repo-local `.tskmstr.toml` may be a plain relative path (not
`~`-prefixed, not absolute); it resolves against that repo's own root. `repo = "."` is
the common case — it resolves to the repo root itself, not `<root>/.` —
letting a repo point a lane straight at itself:

```toml
[work.lanes.tskmstr]
repo = "."
```

This is what makes a lane trivially backend-compatible with the repo that
defines it (see "Board-launched lane runs" above): the lane's repo and the
board's own repo are the same directory, so their resolved backends can
never mismatch.

The same relative value set by the *global* config
(`~/.config/tskmstr/config.toml`) is a hard error
(`RelativePathRequiresRepoConfig`, naming the field and the value) rather
than resolving against some fallback directory — the global config has no
repo of its own to resolve a relative path against, and a lane inherited
verbatim into every project (the root cause behind GitHub issue #5) is
exactly the failure mode this restriction rules out. Use an absolute or
`~`-prefixed path for any lane/audit/manual dir value set globally.

### `[backend]`: choosing a ticket provider

`[backend].provider` selects which ticket provider this config uses. It
defaults to `"jira"` when `[backend]` is absent from both global and repo
config, so an existing config with no `[backend]` table at all keeps
working exactly as before. `"jira"` and `"github"` are both implemented;
any other value is an invalid-provider error naming the value that was set.

Each adapter validates only its own required fields: under the Jira
provider, `jira_base_url`, `jira_email`, and `default_project_key` are
required exactly as before `[backend]` existed; under the GitHub provider,
`[backend.github].repo` (an `"owner/name"` slug) is required instead, and
none of the Jira fields are. A repo-local `.tskmstr.toml` can override
`[backend].provider` on its own, same as every other field.

```toml
[backend]
provider = "github"

[backend.github]
repo = "jowi-dev/tskmstr"   # "owner/name"; defaults to the checkout's
                             # `origin` remote when unset (see below)
```

`[backend.github].repo` can be omitted: `tm` then runs `git config --get
remote.origin.url` in the repo-local config file's directory (or the
current directory, if there's no repo-local config at all) and parses an
`"owner/name"` slug out of it, recognizing both the SSH
(`git@github.com:owner/name.git`) and HTTPS
(`https://github.com/owner/name.git`) forms GitHub hands out. If that
doesn't resolve to anything (not a git checkout, no `origin` remote, a
non-GitHub host), `tm` fails with the same missing-field error an explicit
`repo` omission would produce — it never guesses.

`[backend.jira]` is the canonical location for Jira's own fields —
`jira_base_url`, `jira_email`, `default_project_key` — mirroring
`[backend.github]`'s shape:

```toml
[backend.jira]
jira_base_url = "https://example.atlassian.net"
jira_email = "dev@example.com"
default_project_key = "PROJ"
```

The legacy flat top-level keys shown at the top of this section keep working
unchanged as a silent fallback (checked only when the corresponding
`[backend.jira]` field is absent) — existing configs, including
`~/.config/tskmstr/config.toml` in the wild, need no migration. When a field
is set in both places within the same file, `[backend.jira]` wins.

Selecting the GitHub backend changes several things: `tm auth login`/`tm
auth status` are no-ops (GitHub Issues authenticates via `gh`'s own `gh auth
login`/`gh auth status`, not a stored Jira token); ticket keys are
`GH-<issue number>` instead of a Jira project key; status lives in
`tm:status/{todo,in-progress,in-review,blocked}` labels (no label, or a
closed issue, both map to their obvious default) rather than a Jira
workflow; and `tm backend init-labels` creates those four labels, plus the
`tm:epic` label that marks an epic, in the configured repo (idempotently — safe to re-run) so a fresh repo's board has
somewhere to put issues. `tm backend clean-status-labels` (`--dry-run` to
preview) removes `tm:status/*` labels left on closed issues — GitHub's
closing keywords close an issue without touching its labels; `tm merge`
sweeps the ticket it merged, and this command backfills the rest. Open
issues are never touched. `tm ticket`/`tm ready`/the board's mutating keys
work end to end under the GitHub backend: create, comment, update
description, and transitions map onto `gh issue create/comment/edit`;
associating a PR needs no remote link (the `Closes #N` line already renders
the backlink); links (`Blocks`) use GitHub's native issue-dependencies
GraphQL mutations; and rank has no GitHub equivalent, so it's tracked in a
local `ticket_rank` table in `runs.db` (unranked issues sort to the end by
issue number, same as before anything is ranked). Ticket URLs — the ones
`tm pr create`/`tm pr status`/`tm ticket create` print and the board's
`o`/`O` keys open — are the issue's own GitHub page
(`https://github.com/<owner>/<name>/issues/<n>`); each backend renders its
own links, never `{jira_base_url}/browse/...`. See
`docs/plans/github-issues-backend.md` for the full design and phase status.

This repo dogfoods the GitHub backend on itself: its own `.tskmstr.toml`
sets `provider = "github"` with no `[backend.github]` section at all, so
`tm` running inside a checkout of this repo resolves `repo` from the
checkout's own `origin` remote (`jowi-dev/tskmstr`) rather than a hardcoded
slug. `tm board`/`tm ready`/`tm ticket *` run against this repo's own
issues.

`review_bots` lists the GitHub bot logins (e.g. `cursor[bot]`) whose PR
review comment threads count as "bot findings" for `tm pr status` and
`tm ready`. Defaults to `["cursor[bot]"]` when unset in both global and
repo config.

`tm pr status` reports these as a `Bot findings:` line: `Bot findings: 2
unresolved (of 3)` when at least one bot-authored review thread exists, or
`Bot findings: none` when there are none. If the GitHub lookup itself fails,
`tm` prints `warning: could not check bot findings: ...` instead and
continues with the rest of `tm pr status` — this is informational and never
fails the command.

`status_on_pr` names the workflow status (e.g. `"In Review"`) to move a
ticket to when `tm pr create` gives it a ticket, whether that ticket was
just auto-created or already existed (e.g. one made by `tm ticket create`
and picked up via the branch/title/body). If the ticket already sits in
the target status, `tm pr create` leaves it alone and prints nothing extra.
`tm pr status --auto-ticket` also applies it to a freshly auto-created
ticket. Jira's create-issue API can't set status directly, so without this
setting an auto-created ticket is left in the workflow's initial status
(typically Backlog/To Do). When set, `tm` first checks the ticket's current
status: a ticket already in the target status is left alone and reported
as `<KEY> already in <STATUS>`, not warned about. Otherwise it looks up
the ticket's available transitions and applies the first one whose
target status matches, case-insensitively; if none match, or the
transition call itself fails, `tm` prints a warning and continues — the
ticket is still created/linked either way. The warning is actionable: on
no match it lists the ticket's available transitions and names `tm
ticket transition <KEY> <STATUS>` as the manual recovery. `tm ticket
<KEY>` (plain association, no PR being created) never changes an existing
ticket's status. `tm init` offers to wire this key, together with
`status_on_create`, `status_on_run_start` and `status_on_merge`, when
onboarding a repo. On GitHub it defaults them to `"To Do"`, `"In
Progress"`, `"In Review"` and `"Done"`, so a fresh repo's board moves
without your having to know the keys exist. When `status_on_pr` is unset,
`tm pr create` leaves every ticket in its current status.

A `tm work run` lane run applies `status_on_pr` too: when the finished run
has a PR (found by asking `gh` for the run's branch, or in the agent's
result text), its ticket is moved the same advisory way, so an agent that
opened its PR with plain `gh pr create` still moves the board. A ticket
already in the target status (say, `tm pr create` moved it) is left alone
silently; a failed transition is a warning in the run's output (the run
log, for a detached run), never a failed run.

`status_on_create` names the workflow status (e.g. `"In Progress"`) to
move a ticket to right after `tm ticket create` makes it. It's matched the
same way as `status_on_pr` (available transitions, case-insensitive,
warn-and-continue on no match or API failure) and is independent of it —
set one, both, or neither depending on your workflow.

`status_on_merge` names the workflow status (e.g. `"Done"`) to move a
ticket to after its PR is merged from the board (the `M` key). It's
matched the same way as its siblings (available transitions,
case-insensitive, warn-and-continue on no match or API failure), applied
only after the merge itself succeeds. When unset, merging moves nothing:
there is no safe universal post-merge status — in a repo whose root branch
deploys, merged means done; in a repo whose root branch is staging, a
human moves the ticket when the work actually ships — so absence means
"merge only". A ticket already sitting in the target status (on the
GitHub backend, an issue the PR's closing keyword auto-closed reads as
Done) is reported as `<KEY> already in <STATUS>` rather than warned about.

`status_on_run_start` names the workflow status (e.g. `"In Progress"`) to
move a ticket to when a tracked `tm work run` starts against it — the
moment `tm` knows work is beginning, so pressing `w` on the board moves the
ticket before the session even boots, with no agent action required. It
covers every run shape (interactive and detached/headless run through the
same path) and is matched the same way as its siblings (available
transitions, case-insensitive, warn-and-continue on no match or API
failure): a provider hiccup warns and the run proceeds rather than sinking
it. So does a provider that can't be built at all (no Jira token in the
environment, a github backend with no repo): the warning carries the
construction error instead of the transition silently never firing. A
ticket already in the target status is a silent no-op, so re-running a lane
doesn't spam warnings, and a lane-only (ticketless) run has nothing to move
and does nothing. When unset, a run starts without touching its
ticket's status.

`tm ticket create` takes two flags to control this per invocation:
`--status <STATUS>` transitions the new ticket to `<STATUS>` instead of
`status_on_create`, with the same case-insensitive, warn-and-continue
matching; `--no-transition` creates the ticket with no transition at all,
even if `status_on_create` is configured. They're mutually exclusive.

`tm ticket create --audited` also records a passing (`ready`) audit for the
new ticket, with notes `audited at creation` (or `--audit-notes "..."`),
so it clears `tm ready`'s audit gate immediately: the one-step form of
creating and then running `tm ticket audit KEY --record ready`. Pass it only
when a human has confirmed the ticket is well-defined; the scaffolded create
prompt tells the drafting agent the same. If the audit can't be recorded,
the ticket is still created and a `warning:` line names the `tm ticket
audit` command to finish the job.

`tm ticket transition <KEY> <STATUS>` uses the same case-insensitive
matching rule (target status name, falling back to the transition's own
name), but unlike `status_on_pr`/`status_on_create` it's a hard failure
if nothing matches or the API call fails, since the command is an explicit
request rather than an automatic side effect of creating/linking a ticket.
If `<KEY>` is already in `<STATUS>`, it prints a message and exits 0
without calling the transition API. Omit `<STATUS>` to list the ticket's
current status and available transitions instead.

Under the GitHub backend, all of these paths first translate the
requested status into the backend's fixed vocabulary (To Do / In Progress /
In Review / Blocked / Done): common Jira names for the review status —
`"Code Review"`, `"Under Review"`, `"Review"` — map onto `"In Review"`, so
a Jira-shaped `status_on_pr` inherited from a global config still moves the
ticket rather than warning and leaving it in To Do. Any other name is
matched as-is, and a repo-local `.tskmstr.toml` can always override
`status_on_pr`/`status_on_create` outright. Every status change under this
backend is a `tm:status/*` label swap, so it fails in a repo whose labels
were never created; that failure names the missing label and points at
`tm backend init-labels` as the fix.

Note that `tm`'s status under the GitHub backend is *label-scoped*: it
lives entirely in the issue's `tm:status/*` labels, which `tm`'s own board
and CLI read back. A GitHub Projects board's Status column is a separate
project-owned field that labels never touch, so moving a ticket with `tm`
(or editing its labels by hand) will not move a card on a Projects board.

`board_column_order` lists workflow status names (case-insensitive match)
in the order the board's columns should appear, e.g. `["To Do", "In
Progress", "Code Review"]`. Listed statuses sort first, in that order;
any status not listed keeps the board's default ordering (status category,
then alphabetically by name) and sorts after every listed column. Useful
when two statuses share a category but Jira's alphabetical fallback puts
them in the wrong order for your workflow (e.g. "Code Review" sorting
before "In Progress"). Unset (the default) leaves the board's ordering
unchanged.

`tm ticket assign <KEY> <NAME>` resolves `<NAME>` against the assignable
users of `<KEY>`'s *own* project (not `default_project_key` — assigning a
ticket in another project still works): a case-insensitive exact match on
displayName wins first, falling back to a case-insensitive substring match,
but only when exactly one user matches it. Zero or more than one substring
match is a hard failure listing the candidates found (or every assignable
user in the project, when none matched at all). `--me` assigns to you,
preferring the `default_assignee_account_id` cached by `tm auth login` over
an extra Jira `myself` call; `--unassign` clears the assignee. Like `tm
ticket transition`, every failure here is a hard error (non-zero exit) —
this is an explicit command, not an automatic side effect.

### `[agent]`: choosing an AI coding runner

`[agent].default` selects which AI coding agent `tm work run`, `tm review
fix`, `tm ticket audit`/`create`, and `tm work hooks install --user` drive,
mirroring `[backend].provider`'s shape: an unrecognized value is an
invalid-runner error naming the value that was set, and it defaults to
`"claude"` when `[agent]` is absent from both global and repo config, so an
existing config with no `[agent]` table at all keeps working exactly as
before. `[agent].available` optionally lists the runners routing may use,
in fallback order (see "Priority routing between runners" below).

The older `runner`, `strategy` and `order` keys still load unchanged.
`tm check` notes a repo `[agent]` table that uses them and names the
equivalent new keys. `tm update` rewrites the table to `default` and
`available` after asking, keeping the runner order. `tm init`'s runner
question writes `[agent] default`.

```toml
# [agent]                              # optional, see below; "claude" is the default
# default = "claude"                   # or "opencode"
# available = ["claude", "opencode"]   # fallback order; optional
```

Two runners are implemented: `"claude"` (Claude Code) and `"opencode"`
(the opencode CLI). Everything this README describes as `claude`/Claude
Code behavior — the `-p`/argv shape, the `--settings`-deployed telemetry
hooks, the price table behind per-model cost estimates, the `claude
--resume <id>` hint, the `~/.claude/prompts/<lane>.md`/`~/.claude/skills/`
conventions — is sourced from that adapter behind an internal
`AgentRunner` trait, not hardcoded at each call site; `opencode` plugs in
the same way `GithubProvider` did for `[backend]` (see
`docs/decisions/0004-agent-runners.md`), without changing anything else in
config, the TUI, or any `tm work`/`tm review`/`tm ticket` command. `[work].
default_model`/`default_max_turns`/`default_permission_mode` (see "`tm
work`" above) stay runner-neutral concepts — model, turn budget, and
permission posture are meaningful for any agentic CLI — with each adapter
mapping them onto its own flags.

With `default = "opencode"`, headless lane runs go through `opencode run
--format json` and interactive sessions through the opencode TUI's
`--prompt` flag; lane prompts default to `~/.config/opencode/prompts/
<lane>.md` and the resume hint becomes `opencode --session <id>`. The
runner-neutral `[work]` keys map as follows: `default_model` passes
through as `--model` in opencode's `provider/model` spelling (e.g.
`venice/z-ai-glm-5-3-flash`), and when unset the model comes from the
rest of the chain in "Which model a launch uses", ending at the built-in
`venice/z-ai-glm-5-3-flash`; `default_permission_mode
= "bypassPermissions"` (and the unset default) maps to
`--dangerously-skip-permissions` on headless `opencode run` runs only —
the TUI accepts no permission flag at all, so interactive sessions pass
none — while any other value passes no flag in either mode; opencode's
own `permission` config governs, and a headless run auto-rejects (never
hangs on) any permission it isn't configured to allow; `default_max_turns` is
**ignored** — opencode has no CLI turn budget (its per-agent `steps`
config is the closest analog, and it belongs to your opencode config, not
tm). opencode deploys no tm telemetry hooks (run start/finish recording,
authoritative per-run cost, and turn counts still land in `runs.db`,
parsed from the JSON event stream; per-model token breakdowns and the
SessionEnd-triggered interactive finish are claude-only until an opencode
plugin exists — interactive opencode runs are finished by the liveness
reap instead). Slash-command prompt defaults like `/ticket-audit {key}`
work unchanged: opencode interprets a `--prompt` starting with `/` as a
custom command, discovers commands in `.opencode/command/` and
`~/.config/opencode/command/`, and auto-registers skills — including
Claude-format `.claude/skills/**/SKILL.md` — as slash commands, so an
existing tm skill set works as-is. See
`docs/plans/gh-41-opencode-runner.md` for the full CLI contract this
adapter binds to.

#### opencode server mode (`[agent.opencode] mode`)

opencode 2.x runs one background server per user, and each `opencode
run` is a client of it. With server mode, a headless lane (`tm work run
--headless`/`--fg`, or a usage-limit fallback attempt that lands on
opencode) runs as a session on that server with no `opencode run`
process. A small tm process creates the session, sends the prompt, and
polls until the session goes idle:

```toml
[agent.opencode]
mode = "server"   # default "process": one `opencode run` per lane
```

What changes and what doesn't:

- The supervisor still spawns one process per lane:
  `tm work __agent-driver opencode run ...` in place of `opencode run
  ...`. That process writes the same JSON event stream, so cost, turns,
  session id, the run viewer, and the rate-limit fallback work as in
  process mode.
- The lane's environment (`TSKMSTR_RUN_ID`, the build-slot `PATH`, and
  the rest) reaches the session's tools: the driver copies its whole
  environment into the session.
- Permission requests get the same answers as `opencode run`: approved
  when the lane bypasses permissions, rejected otherwise.
- `SIGTERM`, `SIGINT` or `SIGHUP` to the driver interrupts the session.
  `SIGKILL` cannot be caught, and the session then finishes on the
  server with nobody reading it.
- Memory accounting (`[work] memory_budget_gb`) sees the driver, not the
  session's growth inside the shared server.
- The driver talks to the server through `opencode api`, so the
  opencode service must be running (`opencode service start`). tm never
  reads the server's password.

Server mode does **not** save memory on opencode 2.x. An `opencode run`
client there is already about 80 MB, each `opencode api` call the
driver makes costs about the same, and the session's memory lives in the
shared server in both modes. Measured at 5 concurrent lanes, server mode
peaked between 0.88x and 1.22x of process mode. Leave it at the default
unless that changes. The plan doc below has the numbers.

Interactive sessions always run the opencode TUI. `mode = "server"` on
`[agent.claude]` is a config error. See
`docs/plans/gh-194-opencode-server-mode.md` for the verified server API
and the design.

The delegation-subagent asset (see "Setup" above) is runner-aware the same
way: `tm init` scaffolds a claude definition at `.claude/agents/<name>.md`
and an opencode one at `.opencode/agent/<name>.md` (with `mode: subagent`),
each carrying the declared `model` in its frontmatter. Both runners
discover these files for any session run in the repo, so the lane prompt's
`## Delegation` section can name the agent and trust it resolves to the
declared model.

#### Priority routing between runners

`[agent]` can route board-launched lane runs (`tm work run`, both `--fg`
and the default detached/interactive dispatch) across more than one
runner by usage availability. List the runners in `available`, in
fallback order:

```toml
[agent]
default = "claude"
available = ["claude", "opencode"]
```

`default` is the runner a launch prefers, and it must be one of the
`available` entries when both are set. `available` alone makes its first
entry the default. `default` alone makes it the only runner, with no
fallback. An empty `available`, an unknown runner name, or a duplicate
entry is a config error. So is mixing `default` or `available` with the
legacy `runner`, `strategy` or `order` keys in one `[agent]` table. The
legacy priority form (`strategy = "priority"` with `order = [...]`) still
loads: it means `default = order[0]` and `available = order`. A repo
`[agent]` table that sets any of these routing keys replaces the global
one as a whole.

`default` is the runner used everywhere a single runner is expected
(interactive sessions, `tm check`, board display, prompt template
resolution, `tm work hooks install --user`), so only the lane-run dispatch
path uses the rest of `available`. `tm review fix`, `tm ticket
audit`/`create`, and interactive tmux sessions always use the default
runner alone, no fallback.

Unattended launches (the autopilot dispatcher and `tm work run
--unattended`) also route before launch. They check memory and usage
admission on each runner in turn and launch on the first one that passes.
See "Usage admission" above. The reactive routing below still backs that
up once a run has started.

Routing is **reactive**, not a live quota check: no runner exposes a
stable "how much usage do I have left" API. Instead, `tm` classifies each
finished attempt's result for a usage-limit shape (Claude's `usage limit
reached`/`credit balance too low`/`rate limit` text, opencode's
`error`-event payload for `rate limit`/`429`/`quota`/`credit`), and on a
match falls back to the next runner in `available` for that run, retrying the
same prompt from scratch (sessions aren't portable across runners). The
exhausted runner is remembered in `runs.db` and skipped on subsequent
runs until its window reopens — the reset timestamp Claude's legacy
usage-limit response carries, when present, or a 15-minute hold
otherwise, since re-probing is cheap (the run still completes on the
fallback runner; a premature probe costs one spawn, not the whole run). A
successful run on a runner clears its recorded window, so a stale
"exhausted" record self-heals rather than sticking around after the
window has actually reset. If every runner in `available` is still within its
window, `tm` still runs — it probes whichever one recovers soonest rather
than refusing to run at all.

Model strings are runner-specific (`"opus"` vs. opencode's
`"provider/model"` spelling), so each attempt resolves its own model
through the chain in "Which model a launch uses" on its own runner. A
`--model`, `[work].default_model` or lane `model` the fallback runner
rejects is skipped, and the attempt falls through to that runner's
`[agent.<runner>] default_model` or built-in default instead of
misapplying the preferred runner's model string.

### Ranking

`tm ticket rank <KEY> (--above|--below) <OTHER>` moves `<KEY>` to a new
position in Jira's native backlog rank (the `Rank` field Jira's own
backlog/board drag-and-drop uses), relative to `<OTHER>`. `<KEY>` is
verified to exist first, so a typo'd primary key gives the same friendly
"not found" error as every other `tm ticket` subcommand; a typo'd `<OTHER>`
surfaces from the rank request itself. Ranking `<KEY>` relative to itself
is rejected as a usage error. Like `tm ticket transition`/`tm ticket
assign`, this is an explicit command, so every failure is a hard error
(non-zero exit).

### Linking

`tm ticket link <KEY> (--blocks|--blocked-by) <OTHER>` creates a `Blocks`
link between two tickets: `--blocks <OTHER>` records that `<KEY>` blocks
`<OTHER>`, `--blocked-by <OTHER>` records that `<KEY>` is blocked by
`<OTHER>` — getting these backwards writes inverted dependency data, so the
direction is worth double-checking. `<KEY>` is verified to exist first, same
as `rank`; a typo'd `<OTHER>` surfaces from the link request itself. Linking
`<KEY>` to itself is rejected as a usage error. Giving neither flag lists
`<KEY>`'s existing links instead of creating one — a discovery view that
includes every link type, not just `Blocks`. Like `tm ticket rank`, creating
a link is an explicit command, so every failure is a hard error (non-zero
exit).

`tm ticket unlink <KEY> <OTHER>` is the inverse: it removes the `Blocks`
link(s) between the two tickets, direction-agnostic — you don't need to
remember which of `--blocks`/`--blocked-by` was used to create it. It only
ever touches `Blocks`-type links; if no `Blocks` link exists between
`<KEY>` and `<OTHER>`, it's a hard error, and if a link of some other type
(e.g. `Relates`) exists between the pair instead, the error names it so you
can see what's actually there. Unlinking `<KEY>` from itself is rejected as
a usage error, same as `link`.

### Auditing

`tm ticket audit <KEY>` prints the raw material for a pre-handoff audit
conversation — a ticket's summary, status, assignee, existing links (in the
same style as `tm ticket link <KEY>`'s bare listing, omitted entirely when
there are none), its last recorded audit verdict (or `Last audit: never`),
and its description. `tm` only owns the state/data side of an audit: the
actual human + Claude conversation that decides whether a ticket is ready
for an autonomous run is a Claude skill, not something `tm` runs itself.

This command also runs inside its own tracked run: if it's invoked from a
Claude Code session (an interactive `/ticket-audit` skill, not a plain
terminal command), `tm` registers an `audit`-kind run in the same runs
database `tm runs` uses, keyed by the session's identity, so the
conversation's tool and model usage get recorded exactly like a `tm work
run` lane's. `--record` (below) finishes that run. This is pure telemetry —
a plain terminal invocation, or one with no runs database available,
registers nothing and behaves exactly as before. When a finished `audit`-kind
run for `<KEY>` recorded model usage, a `Last audit usage: <model> <n>k
out / ...` line follows `Last audit: ...` (omitted otherwise, or on a
runs-DB error). `tm runs --kind audit` and `tm runs show <KEY> --kind audit`
surface these runs directly. `tm ticket create` registers a `create`-kind run
the same way, immediately after the new ticket exists.

Session registration only writes the marker file (`register_session` in
`src/runs/session.rs`) that ties a Claude Code session to its run row — it
does not, by itself, make any usage data show up. That still depends on
`hooks/tm-usage.sh` (Stop/SubagentStop) and `hooks/tm-session-end.sh`
(SessionEnd) actually firing during the conversation. `tm work run` deploys
those hooks automatically into each lane's worktree-local Claude Code
settings (see [`src/work/hooks.rs`](src/work/hooks.rs)), but an interactive
`tm ticket audit`/`create` session runs under your normal, global Claude Code
settings (`~/.claude/settings.json`), which `tm` never touches. Wiring
`tm-usage.sh` (`Stop`, `SubagentStop`) and `tm-session-end.sh` (`SessionEnd`)
into your global `settings.json` — additively, alongside whatever hooks are
already there — is a one-time, manual step; without it, `tm ticket audit`/
`create` runs register correctly but never accumulate any usage or cost.

`tm ticket audit <KEY> --record <ready|needs-work> [--notes "..."]` persists
that conversation's verdict, timestamped, to the same local SQLite database
`tm runs` uses (`$XDG_DATA_HOME/tskmstr/runs.db`, or wherever `run_db_path`
in `config.toml` points instead). Recording never touches Jira and works
fully offline; every past verdict is kept (no upsert), and the read mode
above always shows the most recent one. `--notes` only makes sense alongside
`--record`, so it requires it. `tm ready` reads the latest verdict as its
audit gate (see `[ready] require_audit`).

### Recording ship-defect retros

`tm ticket retro <KEY> --clean` or `tm ticket retro <KEY> --defect --severity
<minor|major|critical> [--note "..."]` records whether a ticket, once shipped,
turned out to be defective in production. This is a different signal from
`findings_count` (what review bots caught pre-merge, via `tm runs finish
--findings-count`): a retro records what production revealed *after* ship,
and the two are allowed to disagree — a ticket clean in bugbot but defective
in prod is exactly the case this exists to surface. `--severity` is required
with `--defect` and rejected with `--clean` (enforced by
`RunStore::record_retro`, not by clap — see its doc comment for why). Exactly
one of `--clean`/`--defect` is required; `--note` is optional but, if given,
must not be empty or all-whitespace.

Retros are stored in the same local SQLite database `tm runs` uses, in a
`ticket_retros` table modeled on `ticket_audits`: every call inserts a new
row rather than upserting, so a ticket can be re-recorded (marked clean, then
later found defective once a bug surfaces) while every past verdict stays
queryable, and reads always resolve to the most recent one. Recording never
touches Jira and works fully offline.

`tm runs --by-retro [--kind <KIND>]` joins retro verdicts to run cost: for
each verdict (clean/defect), it reports the number of tickets carrying that
verdict, how many of them have no recorded run at all, the number of runs
across the rest, and total/average cost over those runs. A ticket with a
verdict but no run (common — not all shipped work goes through a lane)
contributes to the ticket count but is excluded from the cost columns
entirely, rather than counted as a `$0` run.

#### Saving a defect's lesson as a thatch memory

A defect recorded only in runs.db is invisible to the next agent that
changes the same code. So once `tm ticket retro <KEY> --defect` has
recorded its verdict, tm offers a short agent session that saves the lesson
where lanes already look: a thatch project memory (GitHub issue #227).
`--clean` retros never start one.

The session gets the ticket, its PR (the latest PR URL tm recorded for the
ticket's runs, or a hint to find it with `gh` when none was recorded), the
severity, and the note. It uses the `thatch-code-archaeology` skill to find
what in the shipped change caused the defect, then saves exactly one
unscoped memory in the repo's project store naming the area of the code,
the cause, and the warning sign a future change there should watch for. If
the defect is still open, it hands it to the `thatch-bug-intake` skill to
file rather than fixing it.

It runs headless in a `retro` window, at the root of the repo you ran
`tm ticket retro` in, on your current tmux session (or the ticket's own
session outside tmux). tm doesn't wait for it: the window closes when the
agent exits, and its output goes to `retro-<key>-<timestamp>.log` under
tm's run-state directory. It has a 60-turn budget and no run row.

Because it runs in your live checkout rather than an isolated worktree, it
never gets the permission bypass lanes run with. Under claude it may only
read and search files, load skills, use thatch's MCP tools, and run
read-only `git` (`log`, `show`, `diff`, `blame`) and `gh` (`pr view`,
`pr diff`, `pr list`, `issue view`, `issue list`) commands, plus
`gh issue create`; every other call is denied. opencode has no CLI flag for
that allowlist, so under opencode tm passes no bypass and your own
opencode `permission` config decides, auto-rejecting any ask in a headless
run. With `defect_session = "start"`, a still-open defect is filed as a
GitHub issue with nobody confirming it.

The verdict is recorded first and stays recorded whatever happens next: a
session that fails to start (outside a git repo, say, or refused by memory
admission) only prints a warning, and the command still exits `0`.

Configure it with `[work.retro]`:

```toml
[work.retro]
# defect_session = "ask"   # optional; "ask" (default), "start", or "off"
# model = "opus"           # optional; see "Which model a launch uses"
```

`"ask"` confirms on the terminal before starting; with no terminal (a
script or an agent running the command), it starts nothing and prints how
to turn on `"start"`. `"start"` starts the session without asking, and
`"off"` never starts it. Any other value is a config error.

### Commenting

`tm ticket comment [<KEY>] [--body <TEXT>] [--pr]` posts a comment to a Jira
ticket. `<KEY>` is verified to exist first, same as `rank`/`link`; if it's
omitted, it's inferred from the current branch's pull request the same way
`tm pr create` infers an existing ticket (title, branch name, then body). If
neither an explicit `<KEY>` nor a resolvable one is available — no pull
request open for the branch at all, or one exists but carries no ticket key
anywhere — it's a hard error naming the branch.

The comment body is resolved in this order: `--body`, then piped stdin (when
stdin isn't a terminal, e.g. `git log -1 --format=%B | tm ticket comment
PROJ-372`), then `$EDITOR` as a last resort (opened on a scratch file; its
saved contents become the body). An empty or all-whitespace resolved body is
rejected as a usage error, same rationale as `tm ticket search`'s empty-text
check. The body is Markdown throughout; it's converted to Jira's ADF format
for the Jira comment (the same conversion `tm ticket update`/`create --body`
use).

`--pr` **means the pull request open for the current branch** — not "the
pull request associated with the ticket". There is no reverse lookup from a
Jira issue back to a PR in this codebase (it would mean re-deriving one via
`gh pr list`), and every other explicit `tm ticket <KEY>` command already
only ever touches the current branch's PR, so `comment` follows the same
rule. When set, the same Markdown body is also posted to that PR via `gh pr
comment`, unconverted — GitHub comments are Markdown natively, unlike Jira's
ADF requirement. Like every other explicit `tm ticket` subcommand, every
failure here is a hard error (non-zero exit); there's no advisory/warning
path, since nothing has already been created or linked by the time a comment
attempt fails.

### Searching

`tm ticket search <TEXT>` searches the configured default project
(`default_project_key`) for open (non-`Done`) tickets whose text matches
`<TEXT>`, most recently updated first. It's meant for a quick sweep — e.g. a
Claude skill checking for potential blockers or duplicates before creating a
new ticket — not for browsing: it prints one line per match, `KEY  STATUS
SUMMARY`, or a friendly "no matches" message (exit 0) when nothing is found.
`<TEXT>` must not be empty or all-whitespace; unlike a missing match, that's
rejected up front as a usage error, mirroring `tm ticket assign`'s empty-name
check. Any other Jira/config failure is a hard error, same as every other
`tm ticket` subcommand.

### Readiness

Only a ticket's direct `Blocks`-type blockers matter; a ticket that merely
blocks something else is never "blocked" by that relationship. Both `tm
ready` forms run every ticket with a blocker through the **stack decision**
below and report it ready, stackable, or blocked. This is what tells the
difference between "genuinely stuck" and "safe to build on top of, without
waiting for the blocker to merge".

#### The stack decision

`tm ready` and `tm work run` (which cuts a lane run's branch — see
[Log files](#log-files) above) share one decision table so they can never
disagree about a ticket's blockers, instead of `tm ready` trusting Jira
status while `tm work run` trusted PR merge state, which is what happened
before this was unified: a ticket blocked in Jira by an unmerged-but-open PR
was stackable by `tm work run`'s own logic, but `tm ready` still reported it
`BLOCKED`, and an autonomous lane prompt that treats `tm ready`'s word as
final refused to touch it.

For each of a ticket's *direct* `Blocks` blockers, satisfied means ANY of
these — a Jira status check and two PR checks, each one clearing it
independently:

- Jira status category **done** → satisfied, doesn't count, regardless of
  whether it ever had a PR at all (a config change, a spike, docs, or manual
  ops work often has none to find).
- PR **merged** → satisfied, doesn't count, regardless of whether Jira's
  status has caught up yet.
- PR **closed, with its head commit already in the lane base branch** →
  satisfied. This covers a PR merged locally and pushed, then closed, and a
  stacked PR whose own base was the blocker's branch: GitHub reports neither
  as merged. `tm work run` checks the lane's `base_branch` (or
  `origin/HEAD`); `tm ready` checks every configured lane's `base_branch`.
  Both compare against the `origin/` ref after one `git fetch origin`, and
  any git failure counts as "not in base". Squash and rebase merges rewrite
  commits, so they are not detected. The board does not run this check.
- otherwise, PR **open** → unmerged, a candidate to stack on.
- otherwise, **no PR** (including a closed one whose head is not in the
  base, or a PR whose branch name doesn't match the lane-branch naming
  convention) → unmerged, with nothing to stack on yet.

Then, across the ticket's unmerged blockers:

- **zero** → **ready**.
- **exactly one, with an open PR** → **stackable**: `tm work run` (with no
  `--from` override) cuts the run's branch from that PR's head branch
  instead of the normal base, rather than waiting for it to merge; `tm
  ready <KEY>` reports the same branch so a human or an autonomous agent can
  do the equivalent by hand.
- **exactly one, with no PR yet, but a live lane run working it** (a `lane`
  run for the blocker that is `running`, `queued`, or `hibernated` in the
  run store) → **waiting**: its PR is probably on the way, so check again
  later instead of treating the blocker as unworked. `tm work run` refuses
  the run with a message naming the blocker's run (pass `--from <base>` to
  override); it does not cut the branch from a base that lacks the
  blocker's work.
- **exactly one, with no PR yet and no live run** → **blocked**: nothing
  exists to build on, and nobody is building it.
- **two or more** → **blocked**: a single branch can only be stacked on one
  dependency at a time, so this refuses rather than guessing which one.

#### Inherited blockers: children of a locked epic

A ticket also inherits its **parent epic's** blockers. When epic A blocks
(unlocks) epic B, B's work should not start until A is done, so every child
of B is **blocked** while A is unfinished, even with no links of its own.
`tm ready`, `tm ready <KEY>`, `tm work run`, and the board all apply this
through the same shared rule:

- The epic's direct `Blocks` blockers are judged by the same satisfaction
  rule as a ticket's own (done status, merged PR, or a closed PR already in
  the base). Once every one is satisfied, the child depends only on its own
  links again.
- An inherited blocker is **never stackable**, even with an open PR: a lane
  can't stack a branch on a whole epic. `tm work run` refuses the run.
- **One level only.** A child inherits its epic's direct blockers, not the
  epic's whole upstream chain, matching how direct blockers work.
- An epic counts as finished by its own status, never by its children's
  progress. This is the same "locked" the epic graph (`tm graph`) reports.
- Each distinct parent epic is fetched once per readiness check, however
  many of its children are being checked.

The reason names the epic:

```
PROJ-40  Build the screen  [blocked by PROJ-12 (via epic PROJ-30)]
```

If a parent epic can't be loaded, `tm ready <KEY>` exits `1` rather than
guessing, the list marks that ticket blocked with the lookup error, the
board shows `?`, and `tm work run` warns and runs on the normal base (as it
does when the ticket itself can't be loaded). Set `[ready]
inherit_epic_blockers = false` to judge every ticket by its own links only,
as before.

`tm ready` (no key) lists your "To Do" tickets (something already In
Progress has already been picked up), each classified by the stack decision
above and by the audit gate below. Ready tickets come first, then
stackable, then needs audit, then waiting, then blocked,
each group in Jira's native backlog rank order:

```
PROJ-1  Fix the thing  [unblocks 2]
AX-409  Add the connector  [stackable on origin/jowi-dev/ax-408-... — blocked by AX-408, PR #490 open]
PROJ-5  Tidy the config  [needs audit: not audited]
PROJ-4  Ship the docs  [waiting on PROJ-7 (running)]
PROJ-2  Add the widget  [blocked by PROJ-9 (In Progress), no PR yet]
PROJ-3  Wire it up  [blocked by PROJ-8 (PR #3 open), PROJ-9 (no PR) — can't stack on more than one]
```

`[unblocks N]` counts the other listed tickets this one blocks, directly or
through a chain. A ticket two others both depend on counts once. Only links
between listed tickets count. If the listed tickets block each other in a
cycle, a `warning: blocker cycle among ...` line names them, since none of
them can become ready until the cycle is broken.

`No ready tickets.` heads the list when nothing is ready or stackable. The
PR list is fetched once per invocation, and only if some candidate has a
blocker.

**The audit gate.** A ticket that would be ready or stackable is only
offered once its latest recorded audit verdict is `ready`, so autopilot never
dispatches a ticket nobody groomed. Record one with `tm ticket audit KEY
--record ready`, or in one step at creation with `tm ticket create
--audited`. A ticket never audited, or whose latest verdict is
`needs-work`, is listed as `[needs audit: not audited]` or `[needs audit:
last audit was needs-work]` instead, so it doesn't vanish; a later
`needs-work` verdict takes an audited ticket back out of ready. Blocked and
waiting tickets keep their blocker reason. If the runs DB can't be opened,
every such ticket needs audit (the gate fails closed). Audits live in the
local runs DB (see `tm ticket audit` below), so **the gate is per-machine**:
a ticket audited on one host is unaudited on another. Set `[ready]
require_audit = false` to turn the gate off and decide on blockers alone.

`tm ready --json` prints the same classification as one JSON object for
scripts: `tickets` (rank order, each with `key`, `summary`, `unblocks`, and
`decision` of `ready`, `stackable` (plus `base`, `blocker_key`,
`pr_number`), `needs_audit` (plus `reason`),
`waiting` (plus `blocker_key`, `run_id`, `run_status`,
`reason`), or `blocked` (plus `blocker_keys`, `reason`); a ready ticket with
unresolved bot findings also has `unresolved_bot_findings`) and `warnings`
(what the text form prints as `warning:` lines). `--json` is for the list
form only.

`tm ready <KEY>` checks one specific ticket, regardless of assignee or
status:

- **ready** — prints `KEY is ready (<status>)`, exits `0`.
- **stackable** — prints `KEY is stackable on <branch> (blocked by
  <BLOCKER>, PR #<N> open)`, exits `3` — a distinct code from both `0` and
  `1` so a script or an autonomous lane prompt can branch on "safe to
  proceed by stacking" without parsing stdout.
- **waiting** or **blocked** — prints `KEY is blocked by:` followed by one
  line per unmerged blocker (a waiting blocker's line ends `— waiting on
  lane run #<N> (<status>), no PR yet`; when there's more than one blocker,
  a final line explains that two parallel unmerged blockers can't both be
  stacked on), exits `1`.
- **not audited** — the ticket would be ready or stackable but fails the
  audit gate: prints ``KEY needs audit (<reason>); record one with `tm
  ticket audit KEY --record ready` ``, exits `4`. A blocked ticket reports
  blocked (`1`) whatever its audit says.

Resolving the stack decision needs `gh` (to check each blocker's PR state),
but only when the ticket actually has a direct blocker — one with none never
shells out. A **transient** `gh` failure (network error, rate limit, `gh`
missing, expired auth) degrades quietly to the pre-stacking, Jira-status-only
answer, printing a `warning: could not resolve blocker PRs for KEY (...) —
falling back to Jira-only readiness check` line first (`list`'s equivalent
warning is `warning: could not check stackability: ...`; it falls back the
same way, listing a candidate with a still-open blocker as `[blocked by KEY
(<status>) — blocker PRs unresolved]` rather than guessing). A **permanent** `gh`
failure — `gh` telling `tm` it asked for something nonsensical, e.g. an
invalid `--json` field — is not swallowed: `tm ready <KEY>` fails loudly with
`bug in tm itself while resolving blockers for KEY: ... (this will not
resolve on retry)` instead of silently misreporting the ticket's real
stackability (the list form records it as a `warning` flagged as a tm bug and falls back as above).

Both forms also carry a best-effort, advisory annotation of unresolved
GitHub bot review findings (see `review_bots` above and `Bot findings`
below) on a ready ticket's associated open pull request (matched by title,
the same way as `tm ticket`/`tm pr` association) — stackable and blocked
tickets never carry this annotation. `tm ready`'s list adds `  [N unresolved
bot findings]` to a matched ready ticket's line when `N > 0`; `tm ready
<KEY>` prints a `  note: N unresolved bot findings on PR #<number>` line
after the ready message. This is purely visible, never blocks claimability,
and never changes an exit code: if the GitHub lookup fails, `tm` prints a
single `warning: could not check bot findings: ...` line and falls back to
the unannotated output rather than failing the command.

The Jira API token itself is never stored in either config file — it
lives in the macOS keychain (service `tskmstr`, account `jira`), or comes
from the `JIRA_API_TOKEN` environment variable, which always takes
precedence over the keychain.

## How PR/ticket association works

`tm ticket <KEY>` and `tm pr create`/`tm pr status --auto-ticket` both
converge on the same association step: prefix the PR title with
`[KEY]` (idempotent — a no-op if it's already there, and any *stale*
key-shaped prefix from a previous association is replaced rather than
stacked) and post a Jira remote link pointing at the PR.

Looking up an existing key on a PR checks, in order, stopping at the
first match:

1. A `[KEY-123]` prefix on the title, or a bare `KEY-123` token
   elsewhere in the title.
2. The branch name (e.g. `proj-123-fix` or `feature/proj-123-fix`),
   normalized to uppercase.
3. A `KEY-123` token in the body.

The branch outranks the body deliberately: a branch is named for the
ticket it was cut for, while body prose freely quotes other tickets and
doc labels. Key-shaped tokens that aren't ticket keys for the configured
backend are skipped entirely — under the github backend only `GH-<n>`
counts, and under Jira known doc-label prefixes (`ADR-`, `RFC-`) are
ignored — so an `ADR-0006` reference in a PR body can't hijack the
association (GitHub issue #35).

Title and body matches are trusted outright — someone wrote them on
purpose. A branch-derived key is only inferred, so it's validated with
a ticket lookup first; if the backend reports it not found, the scan
falls through to the body instead of failing.

## Known limitations

- **macOS-only keychain.** Token storage shells out to `security`. On any
  other platform, set `JIRA_API_TOKEN` in the environment instead.
- **Ticket search caps at 500 results.** `POST /search/jql` is paged
  through via `nextPageToken`, but only up to 5 pages of 100 issues. Past
  that the board and rank screens show the first 500 and warn "showing
  first N tickets -- more matched; narrow the filter" in the status line.
- **PR title edits are last-write-wins.** `tm` doesn't read back the
  title before prefixing it, so a concurrent edit to the PR title can be
  clobbered.
- **`/search/jql` response shape is unverified against live Jira.** The
  parsing code follows Atlassian's documented contract (`issues` plus an
  optional `nextPageToken`), but hasn't yet been exercised against a real
  Jira Cloud instance — only against `httpmock` fixtures.

## Development

```
nix develop -c cargo test
nix develop -c cargo clippy
nix develop -c cargo fmt
```

TDD: write a failing test first, then the minimum code to pass it, then
refactor with tests green. Commits are checkpoints — one small working
change per commit, no `Co-Authored-By` trailers.

`nix build` produces `./result/bin/tm` from a fully pinned dependency
tree (`Cargo.lock` via `rustPlatform.buildRustPackage`), independent of
whatever toolchain is on `PATH`.
