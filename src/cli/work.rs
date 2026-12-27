//! `tm work new/remove/list/restore/start`: CLI wiring for the lane runner's
//! worktree/tmux-session provisioning, ported from devtools'
//! `~/devtools/work.ml` (see `docs/plans/runner-port.md` step 5).
//!
//! Every function here takes `&dyn GitOps`/`&dyn TmuxOps`/`&Config` plus an
//! explicit `home`/`cwd` and a `Write` sink, mirroring the existing
//! `cli::pr`/`cli::ticket` pattern: no env reads, no real process/terminal
//! interaction inside the logic itself, so tests exercise it with
//! `FakeGitOps`/`FakeTmuxOps` and a `Vec<u8>` sink. `src/main.rs` is the
//! only place that wires up the real `ShellGitOps`/`ShellTmuxOps` and reads
//! `$HOME`/`cwd`.
//!
//! # Repo resolution (`new`/`remove`)
//!
//! `work.ml` always resolves the target repo from the current working
//! directory (`git_repo_root()`), which assumes the invoker is standing
//! inside the repo they want to operate on. Per `docs/plans/runner-port.md`
//! §2, `tm work` widens that: [`resolve_repo_root`] first checks whether
//! `name` matches a configured lane in `config.work.lanes`, and if so uses
//! that lane's `repo` path directly (no `cwd` involved at all — this is
//! what lets `tm work new <lane>` work from a board TUI or a cron job that
//! isn't "in" any repo). Only when `name` doesn't match a configured lane
//! does it fall back to `work.ml`'s original behavior: resolve the repo
//! root from `cwd` via [`crate::work::git::GitOps::repo_root`], so the
//! command still works stand-alone inside any repo, lane-configured or not.
//!
//! # `start`
//!
//! `tm work start [<dir>]` is Joe's main tmux entry point (see the plan's
//! amended inventory): `dir` defaults to `cwd` when omitted. It ports
//! `work.ml`'s `start`/`tmux_new_session`/`tmux_attach` verbatim other than
//! reading window names from config instead of a hardcoded list, and the
//! attach step being inside-tmux aware — `switch-client` instead of
//! `attach-session` when `$TMUX` is set, issue #6 (see
//! `crate::work::tmux` module docs for both).
//!
//! # `list`/`restore`
//!
//! `list` renders every current tmux session with a `worktree`/`session`
//! kind column (`work.ml`'s `worktree_list`). `restore` walks
//! `config.work.worktree_root`'s subdirectories two levels deep
//! (`<repo>/<lane>`) and recreates a session for every linked worktree that
//! doesn't already have one running (`work.ml`'s `worktree_restore`) —
//! this is the after-a-reboot operation, and never attaches.

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::agent::{AgentRunner, RunMode};
use crate::config::WorkConfig;
use crate::github::gh_cli::GhCli;
use crate::runs::{RunStore, RunStoreError};
use crate::ticketing::provider::TicketProvider;
use crate::work::detach::{DetachError, DetachSpawner};
use crate::work::git::{GitError, GitOps};
use crate::work::interactive::{
    InteractiveLaunchError, WORK_WINDOW_NAME, launch_interactive_run, resolve_action_window,
};
use crate::work::naming::{self, expand_tilde};
use crate::work::run::{Clock, RunLaneError, RunLaneRequest};
use crate::work::runner::ProcessSpawner;
use crate::work::tmux::{TmuxError, TmuxOps};

/// Errors surfaced by `tm work new/remove/list/restore/start`.
#[derive(Debug, Error)]
pub enum WorkCliError {
    /// A `git` shell-out failed.
    #[error(transparent)]
    Git(#[from] GitError),

    /// A `tmux` shell-out failed.
    #[error(transparent)]
    Tmux(#[from] TmuxError),

    /// Resuming a hibernated run failed (GitHub issue #64).
    #[error(transparent)]
    Wake(#[from] crate::work::hibernate::WakeError),

    /// A filesystem or output-write operation failed.
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    /// `tm work start <dir>` was given a directory that doesn't exist.
    /// Mirrors `work.ml`'s `start`, which checks `Sys.file_exists` up
    /// front.
    #[error("directory does not exist: {}", .0.display())]
    DirectoryNotFound(PathBuf),

    /// `tm work remove <name>` named a worktree that hasn't been
    /// provisioned. Mirrors `work.ml`'s `worktree_remove` existence check.
    #[error("worktree does not exist: {}", .0.display())]
    WorktreeNotFound(PathBuf),

    /// The resolved repo root has no final path component to use as a
    /// worktree-root subdirectory name (e.g. `/`). `work.ml` has no
    /// equivalent guard — `Filename.basename` never fails — but
    /// `Path::file_name` can return `None`, so this is a deliberate,
    /// explicit error rather than a silent empty-string fallback.
    #[error("cannot derive a repo name from `{}`", .0.display())]
    UnresolvableRepoName(PathBuf),

    /// The lane-run core (shared by `--fg` and the detached path's
    /// foreground provisioning half) failed. See
    /// [`crate::work::run::RunLaneError`] for the specific cause.
    #[error(transparent)]
    Run(#[from] RunLaneError),

    /// Spawning the detached run's supervisor process failed.
    #[error(transparent)]
    Detach(#[from] DetachError),

    /// The detached lane awaiter failed (GitHub issue #184). See
    /// [`crate::work::lane_await::AwaitLaneError`] for the specific cause.
    #[error(transparent)]
    AwaitLane(#[from] crate::work::lane_await::AwaitLaneError),

    /// The supervisor's `--state-file` could not be serialized/deserialized
    /// as JSON.
    #[error("failed to (de)serialize supervisor state: {0}")]
    SupervisorState(#[from] serde_json::Error),

    /// A run-state store operation failed (the supervisor path's
    /// `update_pid` call, outside [`RunLaneError`]'s scope).
    #[error(transparent)]
    RunStore(#[from] RunStoreError),

    /// The ready gate refused an unattended launch (GitHub issue #254):
    /// `tm ready <KEY>` would not launch the ticket. `reason` is the
    /// gate's own message (blocked, needs audit, a lookup failure).
    #[error("refusing to launch {key} unattended: {reason}")]
    NotReady { key: String, reason: String },

    /// An unattended launch carried no ticket key (GitHub issue #254), so
    /// there is nothing to check readiness for.
    #[error("an unattended lane run needs a ticket key to check readiness")]
    UnattendedWithoutTicket,

    /// Memory-budget admission refused the lane (GitHub issue #66): the
    /// estimate would exceed `[work] memory_budget_gb`, or the kernel
    /// reports memory pressure. Checked before anything is provisioned.
    #[error(transparent)]
    MemoryAdmission(#[from] crate::work::admission::AdmissionRefusal),

    /// Usage admission refused an unattended lane (GitHub issues #114 and
    /// #115): see [`RunDeps::usage_gate`]. Checked before anything is
    /// provisioned.
    #[error(transparent)]
    UsageAdmission(#[from] crate::work::admission::UsageRefusal),

    /// Every runner an unattended lane may route to refused it (GitHub
    /// issue #192), each for its own memory or usage reason. A route with
    /// only one runner reports [`WorkCliError::MemoryAdmission`] or
    /// [`WorkCliError::UsageAdmission`] instead.
    #[error(transparent)]
    RouteAdmission(#[from] crate::work::admission::RouteRefusal),

    /// `tm work new`/`remove` was given an empty (or all-whitespace) name.
    /// See [`worktree_path_for`]'s doc comment for why this is rejected
    /// before ever calling `naming::worktree_path`.
    #[error("worktree name cannot be empty")]
    EmptyWorktreeName,

    /// Belt-and-suspenders: the worktree path computed by
    /// `naming::worktree_path` did not land exactly one level below the
    /// project's worktree directory, as
    /// [`naming::worktree_path_has_expected_parent`] expects. Should be
    /// unreachable given [`WorkCliError::EmptyWorktreeName`]'s check, but
    /// checked independently right before any `git worktree add`/`remove`.
    #[error(
        "refusing to touch computed worktree path {} — it does not sit one level below the expected worktree directory",
        .0.display()
    )]
    WorktreePathMismatch(PathBuf),

    /// Launching the interactive run's tmux window failed — including the
    /// refusal to double-launch an action that is already live in the
    /// ticket's session.
    #[error(transparent)]
    Interactive(#[from] InteractiveLaunchError),

    /// `tm work session <KEY>` was given a ticket with no recorded runs.
    /// Reconstruction rebuilds a session *from* the run rows, so with none
    /// there is nothing to rebuild — and a bare `tm-<scope>-<key>` session with a
    /// single shell rooted nowhere in particular would be a worse answer
    /// than saying so.
    #[error("no runs recorded for {0} — nothing to rebuild a session from")]
    NoRunsForTicket(String),

    /// `tm work coordinator start|stop` refused or failed (GitHub issue
    /// #209).
    #[error(transparent)]
    Coordinator(#[from] crate::work::coordinator::CoordinatorError),
}

/// How a run is hosted and whether the invoking process waits for it — the
/// three-way resolution of `tm work run`/`tm review fix`'s `--headless` and
/// `--fg` flags (see [`Dispatch::from_flags`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Dispatch {
    /// The default since issue #2 phase 3: `claude` runs interactively in a
    /// window of the ticket's `tm-<scope>-<key>` session, so the run can be attached
    /// to and steered. Returns as soon as the window is launched.
    #[default]
    Interactive,
    /// `--headless`: the `setsid`'d supervisor drives a one-shot `claude -p`
    /// (see `src/work/detach.rs`) and this invocation returns immediately.
    Headless,
    /// `--fg`: the one-shot `claude -p` runs synchronously in *this* process,
    /// so the command's exit code reports the run's outcome.
    HeadlessForeground,
}

impl Dispatch {
    /// Resolve `--headless` and `--fg` into one dispatch mode.
    ///
    /// **`--fg` implies headless.** `--fg`'s contract has always been "run
    /// synchronously and let my exit code report the outcome", and an
    /// interactive session cannot honor it: there is no result JSON to parse,
    /// no bounded turn count, and a human may still be typing at it. Rather
    /// than redefine `--fg` to mean "launch the window and attach" — which
    /// would silently change what existing scripts get, and duplicates the
    /// board attach work of phase 5 — it keeps meaning exactly what it means
    /// today, which makes it a *selector* for the headless path. `--headless
    /// --fg` is the same thing said twice, so the two flags do not conflict.
    pub fn from_flags(headless: bool, fg: bool) -> Self {
        match (headless, fg) {
            (_, true) => Dispatch::HeadlessForeground,
            (true, false) => Dispatch::Headless,
            (false, false) => Dispatch::Interactive,
        }
    }

    /// The [`RunMode`] this dispatch builds its `claude` invocation for.
    pub fn run_mode(self) -> RunMode {
        match self {
            Dispatch::Interactive => RunMode::Interactive,
            Dispatch::Headless | Dispatch::HeadlessForeground => RunMode::Headless,
        }
    }
}

/// Dependencies `tm work` subcommands need, gathered so callers don't have
/// to thread four separate parameters through every function. Follows the
/// same "trait objects + config, no env reads" shape as
/// [`crate::ticketing::TicketingContext`].
pub struct WorkContext<'a> {
    /// Git operations (real or fake).
    pub git: &'a dyn GitOps,
    /// tmux operations (real or fake).
    pub tmux: &'a dyn TmuxOps,
    /// Validated `[work]` config.
    pub config: &'a WorkConfig,
    /// The invoking user's home directory, for `~`-expanding
    /// `config.worktree_root`. Passed explicitly rather than read from
    /// `$HOME` here, so tests never depend on the real environment.
    pub home: &'a Path,
}

/// Resolve the repository a lane/worktree name operates against: the
/// configured lane's `repo` if `name` matches one, otherwise `cwd`'s repo
/// root. See the module docs' "Repo resolution" section.
fn resolve_repo_root(
    ctx: &WorkContext<'_>,
    name: &str,
    cwd: &Path,
) -> Result<PathBuf, WorkCliError> {
    match ctx.config.lanes.get(name) {
        Some(lane) => Ok(PathBuf::from(&lane.repo)),
        None => Ok(ctx.git.repo_root(cwd)?),
    }
}

/// The configured worktree root, `~`-expanded against `ctx.home`, falling
/// back to `work.ml`'s hardcoded default (`~/Worktrees`) when unset.
fn resolve_worktree_root(ctx: &WorkContext<'_>) -> PathBuf {
    let raw = ctx.config.worktree_root.as_deref().unwrap_or("~/Worktrees");
    expand_tilde(raw, ctx.home)
}

/// The final path component of `repo_root`, used as the worktree root's
/// per-repo subdirectory, mirroring `work.ml`'s `repo_name`
/// (`Filename.basename (git_repo_root ())`).
fn repo_name(repo_root: &Path) -> Result<String, WorkCliError> {
    repo_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .ok_or_else(|| WorkCliError::UnresolvableRepoName(repo_root.to_path_buf()))
}

/// Build a lane/worktree's full path, given an already-resolved repo root.
///
/// Rejects an empty (or all-whitespace) `name` up front: `naming::worktree_path`'s
/// `PathBuf::join("")` no-op would otherwise silently collapse the result
/// onto `<worktree_root>/<repo>` — the project's per-repo worktree
/// directory — rather than a real worktree path one level below it. As a
/// second, independent guard (a bug in the check above must not leave this
/// uncaught), the computed path is also re-checked against
/// [`naming::worktree_path_has_expected_parent`] before being returned to
/// `new`/`remove`, both of which use it to provision/remove a worktree.
fn worktree_path_for(
    ctx: &WorkContext<'_>,
    repo_root: &Path,
    name: &str,
) -> Result<PathBuf, WorkCliError> {
    if name.trim().is_empty() {
        return Err(WorkCliError::EmptyWorktreeName);
    }

    let root = resolve_worktree_root(ctx);
    let repo = repo_name(repo_root)?;
    let wt_path = naming::worktree_path(&root.to_string_lossy(), &repo, name);

    if !naming::worktree_path_has_expected_parent(&root.to_string_lossy(), &repo, &wt_path) {
        return Err(WorkCliError::WorktreePathMismatch(wt_path));
    }

    Ok(wt_path)
}

/// Create (or attach to an already-provisioned) session in `dir`, and
/// finally attach to it. Shared by `tm work new` (once the worktree exists)
/// and `tm work start`, mirroring `work.ml`'s `start`.
fn start_in_dir(
    ctx: &WorkContext<'_>,
    dir: &Path,
    out: &mut dyn Write,
) -> Result<(), WorkCliError> {
    if !dir.exists() {
        return Err(WorkCliError::DirectoryNotFound(dir.to_path_buf()));
    }

    let name = naming::session_name_from_dir(&dir.to_string_lossy());
    let dir_str = dir.to_string_lossy();

    if ctx.tmux.has_session(&name)? {
        writeln!(out, "Attaching to existing session: {name}")?;
    } else {
        writeln!(out, "Creating session: {name} ({dir_str})")?;
        create_session(ctx, &name, &dir_str)?;
    }
    ctx.tmux.attach(&name)?;
    Ok(())
}

/// Create a new tmux session named `name` rooted at `dir`, building every
/// window from [`crate::work::tmux::window_creation_sequence`] and
/// selecting the primary window at the end, mirroring `work.ml`'s
/// `tmux_new_session`.
fn create_session(ctx: &WorkContext<'_>, name: &str, dir: &str) -> Result<(), WorkCliError> {
    let sequence = crate::work::tmux::window_creation_sequence(
        &ctx.config.tmux_windows,
        ctx.config.tmux_primary_window.as_deref(),
    );
    let (primary, extras) = sequence
        .split_first()
        .expect("window_creation_sequence always returns at least the primary window");

    ctx.tmux.new_session(name, dir, primary)?;
    for window in extras {
        ctx.tmux.new_window(name, window, dir)?;
    }
    ctx.tmux.select_window(name, primary)?;
    Ok(())
}

/// Dependencies `tm work run` needs beyond [`WorkContext`]'s
/// `git`/`config`/`home` (which it reuses): the extra seams
/// [`crate::work::run::run_lane_fg`] requires. Kept separate from
/// [`WorkContext`] rather than folded into it so the four existing
/// `new`/`remove`/`list`/`restore`/`start` commands (and every existing test
/// constructing a bare `WorkContext`) are unaffected by `run`'s wider
/// dependency set.
pub struct RunDeps<'a> {
    /// `gh` CLI operations (real or fake), for branch-owner resolution.
    pub gh: &'a dyn GhCli,
    /// Process spawning (real or fake).
    pub spawner: &'a dyn ProcessSpawner,
    /// The run-state store `start_run`/`finish_run` are called against.
    pub run_store: &'a RunStore,
    /// "Now" source for the run's timestamp.
    pub clock: &'a dyn Clock,
    /// Detached-supervisor process spawning (real or fake). Only used when
    /// `run`'s `fg` argument is `false`.
    pub detach: &'a dyn DetachSpawner,
    /// This process's own executable path (`std::env::current_exe()` in
    /// production), re-exec'd as the detached supervisor. Only used when
    /// `fg` is `false`.
    pub current_exe: &'a Path,
    /// The run-state database path, threaded through to the state file so
    /// the re-exec'd supervisor (a separate process, sharing no memory with
    /// this one) knows which `RunStore` to open. Only used when `fg` is
    /// `false`.
    pub run_db_path: &'a Path,
    /// The ticket provider selected by `config.backend` (Jira or GitHub),
    /// used to look up a run's ticket summary for the human-readable
    /// branch-name slug (see
    /// [`crate::work::run::RunLaneDeps::ticket_provider`]), or `None` when
    /// no provider could be constructed/authenticated. Absence — like any
    /// lookup failure through it — silently falls back to the
    /// timestamp-based branch name; it is never a hard error for `tm work
    /// run` to have no ticket-backend access.
    pub ticket_provider: Option<&'a dyn TicketProvider>,
    /// The invoking repo's own directory (typically `cwd`), passed through
    /// to [`crate::work::run::RunLaneDeps::current_repo_dir`].
    pub current_repo_dir: &'a Path,
    /// The invoking repo's resolved backend identity, passed through to
    /// [`crate::work::run::RunLaneDeps::current_backend_identity`]. See
    /// GitHub issue #5 phase 2: `docs/plans/issue-5-lane-backend-routing.md`.
    pub current_backend_identity: &'a crate::config::BackendIdentity,
    /// Resolves a directory's backend identity, passed through to
    /// [`crate::work::run::RunLaneDeps::backend_identity_resolver`].
    pub backend_identity_resolver: &'a dyn crate::config::BackendIdentityResolver,
    /// The AI coding agent this run's invocation is built for, passed
    /// through to [`crate::work::run::RunLaneDeps::runner`]. See
    /// [`crate::agent::AgentRunner`] and GitHub issue #17.
    pub runner: &'a dyn AgentRunner,
    /// The configured `status_on_run_start`, passed through to
    /// [`crate::work::run::RunLaneDeps::status_on_run_start`]. `None` when
    /// unset. See [`crate::config::Config::status_on_run_start`].
    pub status_on_run_start: Option<&'a str>,
    /// The configured `status_on_pr`, passed through to
    /// [`crate::work::run::RunLaneDeps::status_on_pr`]. `None` when unset.
    /// See [`crate::config::Config::status_on_pr`].
    pub status_on_pr: Option<&'a str>,
    /// Why `ticket_provider` could not be built, passed through to
    /// [`crate::work::run::RunLaneDeps::ticket_provider_error`]. `None` when
    /// a provider was built or no config was loaded. See GitHub issue #93.
    pub ticket_provider_error: Option<&'a str>,
    /// The rest of the priority-routing order, passed through to
    /// [`crate::work::run::RunLaneDeps::fallback_runners`]. Empty in
    /// single-runner mode. See GitHub issue #54.
    pub fallback_runners: Vec<&'a dyn AgentRunner>,
    /// The configured per-runner models, passed through to
    /// [`crate::work::run::RunLaneDeps::models`]. See GitHub issue #143.
    pub models: &'a crate::config::ModelsConfig,
    /// `[ready] inherit_epic_blockers`, passed through to
    /// [`crate::work::run::RunLaneDeps::inherit_epic_blockers`]. See GitHub
    /// issue #178.
    pub inherit_epic_blockers: bool,
    /// Reads the kernel's memory-pressure level for memory-budget admission
    /// (GitHub issue #66); production passes
    /// [`crate::runs::footprint::memory_pressure`]. Only called when
    /// `[work] memory_budget_gb` is set.
    pub memory_pressure: &'a dyn Fn() -> crate::runs::footprint::MemoryPressure,
    /// The configured `[agent.<runner>]` usage settings, for usage
    /// admission (GitHub issue #114).
    pub usage: &'a crate::config::UsageConfig,
    /// Refreshes a stale usage snapshot for usage admission; production
    /// passes a [`crate::work::admission::SpawnUsageProber`].
    pub usage_prober: &'a dyn crate::work::admission::UsageProber,
    /// How a usage refusal is acted on: [`crate::work::admission::UsageGateMode::Warn`]
    /// for a manual run, [`crate::work::admission::UsageGateMode::Enforce`] for
    /// `--unattended` (the autopilot dispatcher, GitHub issue #115).
    pub usage_gate: crate::work::admission::UsageGateMode,
    /// The `tm ready <KEY>` decision for `--unattended` launches (GitHub
    /// issue #254): `Ok(())` when the ticket is ready or stackable,
    /// otherwise why not. `None` (manual launches) skips the check.
    /// [`run`] calls it first, before admission and provisioning, so a
    /// refusal leaves no worktree, branch, run row or window behind.
    /// Production builds it from [`crate::cli::ready::check`].
    pub ready_gate: Option<&'a ReadyGate<'a>>,
}

/// A `tm ready <KEY>` decision, see [`RunDeps::ready_gate`].
pub type ReadyGate<'a> = dyn Fn(&str) -> Result<(), String> + 'a;

impl From<crate::work::admission::AdmissionError> for WorkCliError {
    fn from(err: crate::work::admission::AdmissionError) -> Self {
        use crate::work::admission::AdmissionError;
        match err {
            AdmissionError::Memory(refusal) => WorkCliError::MemoryAdmission(refusal),
            AdmissionError::Usage(refusal) => WorkCliError::UsageAdmission(refusal),
            AdmissionError::Store(err) => WorkCliError::RunStore(err),
        }
    }
}

/// Memory and usage admission for `tm work run` (GitHub issues #66, #114
/// and #149), ahead of every dispatch and of all provisioning, so a refusal
/// leaves no worktree, branch, or run row behind. Returns the runner to
/// launch on, its fallbacks, and the [`crate::work::admission::Admitted`]
/// proof the launch needs.
///
/// A manual run checks only the preferred runner and only warns about
/// usage, since a human chose to launch; the estimate is keyed by the
/// preferred runner, and priority routing may hand the run to a fallback
/// agent. An `--unattended` run
/// ([`crate::work::admission::UsageGateMode::Enforce`], from the dispatcher)
/// walks the preferred runner then its fallbacks and launches on the first
/// that passes both gates (GitHub issue #192), keeping only the runners
/// after it as fallbacks. It is refused only when every runner refuses.
///
/// The board launches lanes through this same command, so this covers it
/// too.
///
/// # Errors
///
/// [`RunLaneError::UnknownLane`] for a lane missing from the config, the
/// refusal, or a store error.
#[allow(clippy::type_complexity)]
fn admit_run<'d>(
    ctx: &WorkContext<'_>,
    deps: &RunDeps<'d>,
    lane: &str,
    out: &mut dyn Write,
) -> Result<
    (
        &'d dyn AgentRunner,
        Vec<&'d dyn AgentRunner>,
        crate::work::admission::Admitted,
    ),
    WorkCliError,
> {
    let lane_config = ctx
        .config
        .lanes
        .get(lane)
        .ok_or_else(|| RunLaneError::UnknownLane(lane.to_string()))?;
    let repo = crate::work::run::lane_repo_key(lane, lane_config);
    let now = || deps.clock.now_unix_secs();

    if deps.usage_gate == crate::work::admission::UsageGateMode::Enforce {
        let runners: Vec<&'d dyn AgentRunner> = std::iter::once(deps.runner)
            .chain(deps.fallback_runners.iter().copied())
            .collect();
        let names: Vec<&str> = runners.iter().map(|runner| runner.name()).collect();
        let routed = crate::work::admission::route_unattended(
            deps.run_store,
            &ctx.config.memory,
            deps.usage,
            &names,
            Some(&repo),
            deps.memory_pressure,
            now(),
            deps.usage_prober,
        )?;
        return match routed {
            Ok(routed) => {
                if let Some(warning) = routed.warning {
                    writeln!(out, "warning: {warning}")?;
                }
                Ok((
                    runners[routed.index],
                    runners[routed.index + 1..].to_vec(),
                    routed.admitted,
                ))
            }
            Err(mut refusal) if refusal.0.len() == 1 => Err(match refusal.0.remove(0).1 {
                crate::work::admission::RunnerRefusal::Memory(r) => r.into(),
                crate::work::admission::RunnerRefusal::Usage(r) => r.into(),
            }),
            Err(refusal) => Err(refusal.into()),
        };
    }

    let gate = crate::work::admission::AdmissionGate {
        store: deps.run_store,
        memory: &ctx.config.memory,
        usage: deps.usage,
        prober: deps.usage_prober,
        pressure: deps.memory_pressure,
        now: &now,
    };
    let admitted = gate.admit(
        &crate::work::admission::LaunchRequest {
            kind: "lane",
            agent: deps.runner.name(),
            repo: &repo,
            own_run: None,
        },
        deps.usage_gate,
        out,
    )?;
    Ok((deps.runner, deps.fallback_runners.clone(), admitted))
}

/// `tm work run <lane> [ticket] [--from base] [--model m] [--max-turns n]
/// [--permission-mode m] [--prompt path] [--fg]`: run one lane run. Thin CLI
/// wiring over [`crate::work::run`], which owns the actual sequencing (see
/// that module's doc comment) so it stays callable from a future TUI
/// without going through this CLI layer at all.
///
/// [`Dispatch::Interactive`] (the default) hosts `claude` in a window of
/// the ticket's `tm-<scope>-<key>` session and returns as soon as the
/// window is launched; see [`run_interactive`]. With
/// [`RunLaneRequest::done_signal`] set (`tm work run --unattended`, GitHub
/// issue #184) it also spawns a detached awaiter that finishes the run on
/// the lane's done marker. [`Dispatch::HeadlessForeground`] runs
/// synchronously in this process ([`crate::work::run::run_lane_fg`]) and
/// returns once `claude` has finished. [`Dispatch::Headless`] does
/// provisioning/preflight/`start_run` in this process — so a bad lane,
/// missing prompt, or dirty worktree still errors out immediately with no run
/// row left behind — then re-execs `deps.current_exe` as a detached
/// supervisor (see `crate::work::detach`) to run `claude` and finish the
/// tracked run, and returns without waiting for it.
///
/// Returns `Ok(true)` when the run completed successfully
/// ([`Dispatch::HeadlessForeground`]) or was successfully handed off (to a
/// supervisor, or to a tmux window); `Ok(false)` only when a foreground run
/// completed but was recorded as failed (a non-zero `claude` exit or
/// `is_error: true`) — mirroring `work.ml`'s `if is_err then exit 1 else exit
/// 0`, which is not itself an error condition worth an `Err`. Neither
/// hand-off path has an equivalent "did it fail" signal at hand-off time —
/// `tm runs watch`/`tm runs show` are how that outcome is observed later —
/// so both always return `Ok(true)`.
///
/// When `deps.ready_gate` is set (`--unattended`), the gate runs before
/// anything else and a ticket it refuses fails with
/// [`WorkCliError::NotReady`] with nothing admitted or provisioned (GitHub
/// issue #254).
pub fn run(
    ctx: &WorkContext<'_>,
    deps: &RunDeps<'_>,
    lane: &str,
    request: RunLaneRequest,
    dispatch: Dispatch,
    out: &mut dyn Write,
) -> Result<bool, WorkCliError> {
    let paths = crate::work::run::RunLanePaths {
        home: ctx.home.to_path_buf(),
        state_dir: ctx.home.join(".local/state/tskmstr/work"),
        hooks_deploy_dir: ctx.home.join(".local/share/tskmstr/hooks"),
    };
    if let Some(gate) = deps.ready_gate {
        let key = request
            .ticket
            .clone()
            .ok_or(WorkCliError::UnattendedWithoutTicket)?;
        gate(&key).map_err(|reason| WorkCliError::NotReady { key, reason })?;
    }
    let (runner, fallback_runners, admitted) = admit_run(ctx, deps, lane, out)?;
    let run_deps = crate::work::run::RunLaneDeps {
        git: ctx.git,
        gh: deps.gh,
        spawner: deps.spawner,
        run_store: deps.run_store,
        clock: deps.clock,
        ticket_provider: deps.ticket_provider,
        current_repo_dir: deps.current_repo_dir,
        current_backend_identity: deps.current_backend_identity,
        backend_identity_resolver: deps.backend_identity_resolver,
        runner,
        status_on_run_start: deps.status_on_run_start,
        status_on_pr: deps.status_on_pr,
        ticket_provider_error: deps.ticket_provider_error,
        fallback_runners,
        models: deps.models,
        inherit_epic_blockers: deps.inherit_epic_blockers,
    };
    let request = RunLaneRequest {
        mode: dispatch.run_mode(),
        ..request
    };

    match dispatch {
        Dispatch::Interactive => {
            return run_interactive(ctx, deps, &run_deps, &admitted, &paths, lane, request, out);
        }
        Dispatch::HeadlessForeground => {
            let outcome = crate::work::run::run_lane_fg(
                &run_deps, &admitted, ctx.config, &paths, lane, request, out,
            )?;
            return Ok(!outcome.is_error);
        }
        Dispatch::Headless => {}
    }

    // The ticket's viewer window is resolved from one `list_windows`
    // snapshot *before* provisioning, for the same reason the interactive
    // path does it there: `prepare_run_lane` cuts a branch and starts a run
    // row, so a refusal afterwards would leave both behind. A headless run
    // is subject to the same double-launch refusal as an interactive one —
    // "this action is already live for this ticket" is true either way, and
    // whether the live window hosts `claude` or merely tails its log makes
    // no difference to that.
    let session_key = request.ticket.clone().unwrap_or_else(|| lane.to_string());
    let windows = ctx.tmux.list_windows()?;
    let viewer_target = resolve_action_window(
        &windows,
        &[],
        &run_deps.current_backend_identity.session_slug(),
        &session_key,
        WORK_WINDOW_NAME,
    )?;

    // Detached: provisioning/preflight/start_run happen here, in the
    // foreground, with pid = None (the supervisor records its own pid on
    // startup — see prepare_run_lane's doc comment on why).
    let prepared = crate::work::run::prepare_run_lane(
        &run_deps, &admitted, ctx.config, &paths, lane, request, None, out,
    )?;

    std::fs::create_dir_all(&paths.state_dir)?;
    // Same path `prepare_run_lane` may already have started writing to
    // before this run row existed (a blocker-resolution warning or a
    // permanent gh error) — see `run_log_path`'s doc comment. Computing it
    // via the same shared function, rather than re-deriving the filename
    // format independently, is what keeps the two computations from
    // silently drifting apart.
    let log_path =
        crate::work::run::run_log_path(&paths.state_dir, &prepared.wt_name, &prepared.timestamp);
    let state_path = paths.state_dir.join(format!(
        "{}-{}.supervisor.json",
        prepared.wt_name, prepared.timestamp
    ));

    // `prepare_run_lane` already called `start_run` (see its doc comment),
    // before `log_path` above could be computed — it needs `prepared.wt_name`
    // /`prepared.timestamp`, which don't exist until `prepare_run_lane`
    // returns. So the row is updated with its log path here, a beat after
    // creation, mirroring how the supervisor itself records its own pid via
    // `RunStore::update_pid` once it learns it.
    deps.run_store
        .update_log_path(prepared.run_id, &log_path.to_string_lossy())?;

    let ticket = prepared.ticket.clone();
    let branch = prepared.branch.clone();
    let worktree = prepared.worktree.clone();
    let run_id = prepared.run_id;

    let state = crate::work::detach::SupervisorState {
        prepared,
        run_db_path: deps.run_db_path.to_path_buf(),
    };
    std::fs::write(&state_path, serde_json::to_string_pretty(&state)?)?;

    let argv = crate::work::detach::supervisor_argv(&state_path);
    deps.detach
        .spawn_detached(deps.current_exe, &argv, &worktree, &log_path)?;

    writeln!(
        out,
        "started   {lane} {} on {branch}",
        ticket.as_deref().unwrap_or("-")
    )?;
    writeln!(out, "worktree  {}", worktree.display())?;
    writeln!(out, "log       {}", log_path.display())?;
    // After `spawn_detached`, deliberately: the log file the viewer follows
    // is created by the spawn itself, and the viewer is a courtesy over a
    // run that is already going — so its failure is reported, not returned.
    crate::work::viewer::launch_and_report_viewer(
        ctx.tmux,
        &viewer_target,
        &worktree.to_string_lossy(),
        deps.current_exe,
        run_id,
        out,
    )?;
    writeln!(out, "watch:    tm runs watch")?;
    writeln!(out, "follow:   tail -f {}", log_path.display())?;
    if let Some(ticket) = &ticket {
        writeln!(out, "resume:   tm runs resume {ticket}")?;
    }

    Ok(true)
}

/// The interactive half of [`run`]: host this lane run's `claude` in a
/// window of the ticket's `tm-<scope>-<key>` session.
///
/// Ordering matters. The window is resolved (and a double-launch refused)
/// from one `tmux list_windows` snapshot *before*
/// [`crate::work::run::prepare_run_lane`] runs, because preparing is what
/// provisions the worktree, cuts the branch, and starts the run row — doing
/// it first and refusing afterwards would leave all three behind. See
/// [`crate::work::interactive`]'s module docs.
///
/// The run row is started with `pid = None`: there is no supervisor process
/// to attribute a pid to, and the session stamps its own `CLAUDE_PID` when
/// it adopts the row. Window existence, not a live pid, is what says a
/// tmux-hosted run is still going.
///
/// An unattended lane ([`RunLaneRequest::done_signal`], set by `tm work run
/// --unattended`; GitHub issue #184) is prepared with a
/// [`crate::work::run::PreparedRun::done_marker`]. Once its window is
/// launched, a detached `tm work __await-lane` is spawned through
/// `deps.detach` with a [`crate::work::detach::SupervisorState`] state file
/// written before the launch: it waits for the marker and finishes the row,
/// since the agent stays at its prompt and the SessionEnd hook would only
/// fire when someone exits the session. Its output goes to the run's log,
/// recorded on the row. A failed spawn is printed rather than returned,
/// since the agent is already running; the dispatcher's tick restarts the
/// awaiter ([`crate::work::lane_await::revive_awaiters`]).
#[allow(clippy::too_many_arguments)]
fn run_interactive(
    ctx: &WorkContext<'_>,
    deps: &RunDeps<'_>,
    run_deps: &crate::work::run::RunLaneDeps<'_>,
    admitted: &crate::work::admission::Admitted,
    paths: &crate::work::run::RunLanePaths,
    lane: &str,
    request: RunLaneRequest,
    out: &mut dyn Write,
) -> Result<bool, WorkCliError> {
    let session_key = request.ticket.clone().unwrap_or_else(|| lane.to_string());
    let windows = ctx.tmux.list_windows()?;
    let target = resolve_action_window(
        &windows,
        &[],
        &run_deps.current_backend_identity.session_slug(),
        &session_key,
        WORK_WINDOW_NAME,
    )?;

    let prepared = crate::work::run::prepare_run_lane(
        run_deps, admitted, ctx.config, paths, lane, request, None, out,
    )?;

    // Stamp the hosting session a beat after `start_run` (which has no
    // tmux_session field — most of its callers have no tmux host), so a
    // kill of the ticket's session reaps this row immediately instead of
    // waiting out the staleness window (GitHub issue #26).
    run_deps
        .run_store
        .update_tmux_session(prepared.run_id, &target.session_name)?;

    // The awaiter's state file goes down before the window, so a launched
    // lane always has one for `revive_awaiters` to restart from.
    let awaiter = match prepared.done_marker {
        Some(_) => Some(write_lane_awaiter_state(deps, paths, &prepared)?),
        None => None,
    };
    let prompt_path = paths.state_dir.join(format!(
        "{}-{}.prompt.md",
        prepared.wt_name, prepared.timestamp
    ));
    launch_interactive_run(ctx.tmux, &target, &prepared, &prompt_path, run_deps.runner)?;
    crate::work::hibernate::record_launch(
        run_deps.run_store,
        prepared.run_id,
        &crate::work::hibernate::LaunchRecord {
            window: target.window_name.clone(),
            resume: run_deps.runner.resume_spec(&prepared.invocation),
        },
    )?;
    // The agent is already working, so a failed spawn is reported, not
    // returned: the next dispatch tick restarts the awaiter.
    if let Some((state_path, log_path)) = &awaiter
        && let Err(err) = crate::work::lane_await::spawn_awaiter(
            deps.run_store,
            deps.detach,
            deps.current_exe,
            prepared.run_id,
            state_path,
            &prepared.worktree,
            log_path,
        )
    {
        writeln!(
            out,
            "awaiter   not started ({err}); the next dispatch tick restarts it"
        )?;
    }

    writeln!(
        out,
        "started   {lane} {} on {}",
        prepared.ticket.as_deref().unwrap_or("-"),
        prepared.branch
    )?;
    writeln!(out, "worktree  {}", prepared.worktree.display())?;
    writeln!(
        out,
        "window    {}:{}",
        target.session_name, target.window_name
    )?;
    if let Some(marker) = &prepared.done_marker {
        writeln!(out, "awaiting  {}", marker.display())?;
    }
    writeln!(out, "attach:   tmux attach -t {}", target.session_name)?;
    writeln!(out, "watch:    tm runs watch")?;

    Ok(true)
}

/// Prepares an unattended interactive lane's awaiter (GitHub issue #184;
/// see [`run_interactive`]): records the run's log path on its row and
/// writes the awaiter's state file beside it
/// ([`crate::work::lane_await::await_state_path`]). Returns the state file
/// and log paths to spawn the awaiter with.
fn write_lane_awaiter_state(
    deps: &RunDeps<'_>,
    paths: &crate::work::run::RunLanePaths,
    prepared: &crate::work::run::PreparedRun,
) -> Result<(PathBuf, PathBuf), WorkCliError> {
    std::fs::create_dir_all(&paths.state_dir)?;
    let log_path =
        crate::work::run::run_log_path(&paths.state_dir, &prepared.wt_name, &prepared.timestamp);
    deps.run_store
        .update_log_path(prepared.run_id, &log_path.to_string_lossy())?;
    let state_path = crate::work::lane_await::await_state_path(&log_path);
    let state = crate::work::detach::SupervisorState {
        prepared: prepared.clone(),
        run_db_path: deps.run_db_path.to_path_buf(),
    };
    std::fs::write(&state_path, serde_json::to_string_pretty(&state)?)?;
    Ok((state_path, log_path))
}

/// `tm work __supervise --state-file <path>`: the detached run's re-exec'd
/// supervisor entry point. Reads back the [`crate::work::detach::SupervisorState`]
/// `run` (above) wrote, opens the run store it points at, and runs
/// [`crate::work::run::supervise_run`] — record this process's own pid, then
/// spawn `claude`, wait, parse, and finish the tracked run.
/// `watch_armer` is passed straight through to it (GitHub issue #118).
///
/// Split from the thin `main.rs`-level dispatch (which owns reading the
/// state file, opening the real [`RunStore`], and picking
/// [`crate::work::runner::StdProcessSpawner`]) so the actual supervision
/// logic here is exercised with injected fakes in tests, exactly like
/// [`run`] above.
#[allow(clippy::too_many_arguments)]
pub fn supervise(
    spawner: &dyn ProcessSpawner,
    gh: &dyn GhCli,
    run_store: &RunStore,
    ticket_provider: Option<&dyn TicketProvider>,
    state: &crate::work::detach::SupervisorState,
    runner: &dyn AgentRunner,
    watch_armer: Option<&dyn crate::work::run::WatchArmer>,
    review_starter: Option<&dyn crate::work::run::AutoReviewStarter>,
    out: &mut dyn Write,
) -> Result<bool, WorkCliError> {
    let outcome = crate::work::run::supervise_run(
        spawner,
        gh,
        run_store,
        ticket_provider,
        &state.prepared,
        std::process::id(),
        runner,
        watch_armer,
        review_starter,
        out,
    )?;
    Ok(!outcome.is_error)
}

/// `tm work __await-lane --state-file <path>`: the detached lane awaiter's
/// entry point (GitHub issue #184). Runs
/// [`crate::work::lane_await::await_lane`] over the
/// [`crate::work::detach::SupervisorState`] [`run_interactive`] wrote: wait
/// for the lane's done marker, then finish its run and run the post-PR tail.
///
/// Split from the thin `main.rs`-level dispatch (which reads the state file
/// and builds the real dependencies), like [`supervise`].
pub fn await_lane(
    deps: &crate::work::lane_await::AwaitLaneDeps<'_>,
    state: &crate::work::detach::SupervisorState,
    out: &mut dyn Write,
) -> Result<crate::work::lane_await::AwaitOutcome, WorkCliError> {
    Ok(crate::work::lane_await::await_lane(
        deps,
        &state.prepared,
        out,
    )?)
}

/// `tm work session <KEY>`: rebuild `key`'s `tm-<scope>-<key>` tmux session and its
/// window set from the ticket's run rows — the after-a-reboot,
/// after-a-`kill-session`, after-a-`tmux kill-server` operation.
///
/// [`crate::work::session::plan_session`] owns every decision about *what*
/// comes back (only in-flight runs; a viewer for a headless one, a shell plus
/// a printed `claude --resume` line for an interactive one) and why; this
/// function is the I/O around it: one `list_windows` snapshot, the run rows,
/// then the tmux calls and a summary. Hibernated runs are resumed first, in
/// their own windows ([`crate::work::hibernate::wake_session`]; GitHub issue
/// #64), since their agent was stopped by tm and cannot be driven twice.
///
/// Never attaches, matching [`restore`]: reconstruction is something you may
/// want to do for several tickets in a row, and it must be safe to run from a
/// script.
///
/// # Errors
///
/// [`WorkCliError::NoRunsForTicket`] when the ticket has no runs at all, and
/// [`WorkCliError::Tmux`] when a `tmux` call fails. Unlike a viewer launched
/// alongside a live run (see [`crate::work::viewer`]), a tmux failure *is*
/// fatal here — rebuilding the session is the entire point of the command, so
/// there is nothing left to succeed at.
#[allow(clippy::too_many_arguments)]
pub fn session(
    ctx: &WorkContext<'_>,
    store: &RunStore,
    identity: &crate::config::BackendIdentity,
    current_exe: &Path,
    sessions_dir: &Path,
    key: &str,
    runner: &dyn AgentRunner,
    admission: &crate::work::admission::AdmissionDeps<'_>,
    out: &mut dyn Write,
) -> Result<(), WorkCliError> {
    let ticket = key.to_uppercase();
    let runs = store.runs_for_ticket(Some(&identity.scope()), &ticket)?;
    if runs.is_empty() {
        return Err(WorkCliError::NoRunsForTicket(ticket));
    }

    // Hibernated runs come back as their own agent, resumed in place
    // (GitHub issue #64), before the snapshot the plan is built from; the
    // plan then sees them as live and leaves their windows alone.
    let session_name = crate::work::naming::ticket_session_name(&identity.session_slug(), &ticket);
    for woken in crate::work::hibernate::wake_session(
        admission,
        store,
        ctx.tmux,
        &ctx.config.agent_env,
        &session_name,
        sessions_dir,
        out,
    )? {
        writeln!(
            out,
            "resumed   {session_name}:{} — hibernated run {} picked up where it left off",
            woken.window, woken.id
        )?;
    }

    let windows = ctx.tmux.list_windows()?;
    let viewer = |run_id: i64| crate::work::viewer::viewer_command(current_exe, run_id);
    let launched = |run_id: i64| {
        crate::work::hibernate::launch_record(store, run_id).is_ok_and(|record| record.is_some())
    };
    let plan = crate::work::session::plan_session(
        &identity.session_slug(),
        &ticket,
        &runs,
        &windows,
        &viewer,
        &launched,
    );

    if plan.windows.is_empty() {
        writeln!(
            out,
            "{} already has every window its runs call for; nothing to rebuild",
            plan.session_name
        )?;
        return Ok(());
    }

    crate::work::session::reconstruct_session(ctx.tmux, &plan)?;

    for window in &plan.windows {
        let role = match (&window.command, window.run_id) {
            (Some(_), _) => "log viewer".to_string(),
            (None, Some(_)) => format!("shell (its {} session died with the pane)", runner.name()),
            (None, None) => "shell".to_string(),
        };
        writeln!(
            out,
            "window    {}:{} — {role}",
            plan.session_name, window.name
        )?;
        if let Some(session_id) = &window.resume_session_id {
            writeln!(out, "resume:   {}", runner.resume_command(session_id))?;
        }
    }
    writeln!(out, "attach:   tmux attach -t {}", plan.session_name)?;

    Ok(())
}

/// `tm work clean <KEY>`: finish with a ticket in one command — kill its
/// `tm-<scope>-<key>` session and remove its lane-run worktree.
///
/// This is the payoff of issue #2's consolidation. Before it, being done with
/// a ticket meant killing `tm-audit-<key>`, killing `tm-bugbot-<key>`,
/// running `tm work remove <lane-ish name>` if you could remember what the
/// worktree was called, and leaving any orphaned supervisor untracked. Now
/// the session *is* the ticket, so cleanup is one `kill-session` plus one
/// worktree removal.
///
/// The session goes through [`crate::work::session_gc::archive_and_kill`],
/// the same path `tm merge` uses (GitHub issue #78): every window's
/// scrollback is archived under `~/.local/state/tskmstr/work/archive` and
/// recorded in `runs.db` first (readable later via `tm runs scrollback`),
/// and the session is left running, with a `warning:`, when it hosts a live
/// run, is the session `tm` is running in, or can't be archived. The
/// worktree step runs either way.
///
/// # Which worktree, and the guard on it
///
/// The worktree comes from the ticket's run rows, newest first — the rows
/// know where the worktree actually is, so nothing has to be re-derived from
/// a lane name. But not every run's `worktree` is a worktree: an `audit`
/// run with no lane worktree to use records `[work.audit].dir`, the user's
/// own checkout. Two conditions must
/// therefore both hold before anything is removed:
///
/// 1. A configured lane gives a repo root to run `git worktree remove`
///    against: the run's own `lane`, or, for an audit run (whose `lane` is
///    `audit`), any configured lane whose repo the path sits under. An audit
///    launched before a lane run provisions the ticket's lane worktree
///    (GitHub issue #252), so its row may be the only one recording it.
/// 2. The recorded path sits exactly one level below
///    `<worktree_root>/<repo>`, per
///    [`naming::worktree_path_has_expected_parent`] — the same guard
///    [`worktree_path_for`] applies to `new`/`remove`.
///
/// Condition 2 is what makes an audit run's checkout un-removable: it is not
/// under the worktree root at all. A ticket whose runs offer no qualifying
/// path is reported, not an error — the session cleanup still happened, and
/// there may genuinely be no worktree (an audit-only ticket).
///
/// Never fails on a worktree that is already gone: cleanup is idempotent, so
/// running it twice, or after removing the directory by hand, is fine.
pub fn clean(
    ctx: &WorkContext<'_>,
    store: &RunStore,
    identity: &crate::config::BackendIdentity,
    key: &str,
    out: &mut dyn Write,
) -> Result<(), WorkCliError> {
    let ticket = key.to_uppercase();
    let slug = identity.session_slug();
    let session_name = naming::ticket_session_name(&slug, &ticket);

    let archive_root =
        crate::work::session_gc::archive_root(&ctx.home.join(".local/state/tskmstr/work"));
    let gc = crate::work::session_gc::SessionGcDeps {
        tmux: ctx.tmux,
        store: Some(store),
        archive_root: &archive_root,
        pid_alive: &crate::runs::pid::pid_alive,
        now_unix_secs: crate::work::review_watch::Clock::now_unix_secs(
            &crate::work::review_watch::SystemClock,
        ),
    };
    if crate::work::session_gc::archive_and_kill(&gc, &identity.scope(), &slug, &ticket, out)?
        == crate::work::session_gc::SessionGcOutcome::NoSession
    {
        writeln!(out, "No tmux session {session_name} to kill")?;
    }

    let runs = store.runs_for_ticket(Some(&identity.scope()), &ticket)?;
    let Some((repo_root, wt_path)) = removable_worktree(ctx, &runs) else {
        writeln!(
            out,
            "No lane-run worktree recorded for {ticket} — nothing to remove"
        )?;
        return Ok(());
    };

    if !wt_path.exists() {
        writeln!(out, "Worktree already gone: {}", wt_path.display())?;
        return Ok(());
    }

    writeln!(out, "Removing worktree: {}", wt_path.display())?;
    ctx.git.remove_worktree(&repo_root, &wt_path)?;
    writeln!(out, "Done.")?;
    Ok(())
}

/// The `(repo_root, worktree)` pair [`clean`] may remove: the newest run in
/// `runs` (which arrive oldest-first) whose recorded worktree passes
/// [`naming::worktree_path_has_expected_parent`] for its lane's repo, or,
/// for a run whose lane is not configured (an audit), for any configured
/// lane's repo. `None` when no run
/// qualifies — see [`clean`]'s doc comment for why both conditions are
/// required.
fn removable_worktree(
    ctx: &WorkContext<'_>,
    runs: &[crate::runs::Run],
) -> Option<(PathBuf, PathBuf)> {
    let root = resolve_worktree_root(ctx);
    let root_str = root.to_string_lossy();

    runs.iter().rev().find_map(|run| {
        // An audit row's `lane` is `audit`, not a configured lane; its
        // worktree, when it provisioned one (GitHub issue #252), belongs to
        // whichever configured lane's repo it sits under.
        let candidates: Vec<&crate::config::LaneConfig> = match ctx.config.lanes.get(&run.lane) {
            Some(lane) => vec![lane],
            None => ctx.config.lanes.values().collect(),
        };
        let wt_path = PathBuf::from(&run.worktree);
        candidates.into_iter().find_map(|lane| {
            let repo_root = PathBuf::from(&lane.repo);
            let repo = repo_name(&repo_root).ok()?;
            naming::worktree_path_has_expected_parent(&root_str, &repo, &wt_path)
                .then(|| (repo_root, wt_path.clone()))
        })
    })
}

/// What [`sweep`] did with each marked ticket, in plan order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepSummary {
    /// Tickets whose [`clean`] succeeded.
    pub cleaned: Vec<String>,
    /// Tickets skipped before anything ran, with the reason.
    pub skipped: Vec<(String, String)>,
    /// Tickets whose [`clean`] failed, with the error.
    pub failed: Vec<(String, String)>,
}

/// `tm work sweep [KEYS...] [--merged] [--closed] [--yes]`: clean many
/// tickets in one pass (GitHub issue #253).
///
/// Plans the sweep with [`crate::work::sweep::plan_sweep`], prints one line
/// per marked ticket (kill-safety tier, then `clean` or `skip: <reason>`),
/// and asks once on `input` before touching anything, unless `assume_yes`.
/// Anything but `y`/`yes` declines. Each unskipped ticket then goes through
/// [`clean`] itself, so every guard single cleanup has (archive before kill,
/// the worktree-root check, no `--force` removal) holds here too. One
/// ticket failing is recorded and the sweep moves on to the next.
///
/// Returns the [`SweepSummary`], also printed; the caller decides the exit
/// code from its `failed` list.
#[allow(clippy::too_many_arguments)]
pub fn sweep(
    ctx: &WorkContext<'_>,
    store: &RunStore,
    gh: &dyn GhCli,
    identity: &crate::config::BackendIdentity,
    selection: &crate::work::sweep::SweepSelection,
    assume_yes: bool,
    input: &mut dyn io::BufRead,
    out: &mut dyn Write,
) -> Result<SweepSummary, WorkCliError> {
    let removable = |runs: &[crate::runs::Run]| removable_worktree(ctx, runs);
    let deps = crate::work::sweep::SweepPlanDeps {
        store,
        tmux: ctx.tmux,
        gh,
        git: ctx.git,
        pid_alive: &crate::runs::pid::pid_alive,
        identity,
        removable: &removable,
    };
    let plan = crate::work::sweep::plan_sweep(&deps, selection)?;

    let mut summary = SweepSummary::default();
    if plan.is_empty() {
        writeln!(out, "Nothing marked for sweeping.")?;
        return Ok(summary);
    }

    writeln!(out, "Sweep plan ({} tickets):", plan.len())?;
    for candidate in &plan {
        let action = match &candidate.skip {
            Some(reason) => format!("skip: {reason}"),
            None => "clean".to_string(),
        };
        let worktree = match &candidate.worktree {
            None => "(no worktree)".to_string(),
            Some(wt) if wt.exists() => wt.display().to_string(),
            Some(wt) => format!("{} (gone)", wt.display()),
        };
        let pr = candidate.pr.map_or_else(String::new, |pr| {
            format!("  PR #{} {}", pr.number, pr_lifecycle_word(pr.lifecycle))
        });
        writeln!(
            out,
            "  {:<12} {:<12} {:<32} {worktree}{pr}",
            candidate.ticket,
            candidate.verdict.tier.as_str(),
            action
        )?;
    }

    let to_clean = plan.iter().filter(|c| c.skip.is_none()).count();
    if to_clean > 0 && !assume_yes {
        write!(out, "Clean {to_clean} tickets? [y/N] ")?;
        out.flush()?;
        let mut answer = String::new();
        input.read_line(&mut answer)?;
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            writeln!(out, "Sweep cancelled; nothing removed.")?;
            return Ok(summary);
        }
    }

    for candidate in plan {
        if let Some(reason) = candidate.skip {
            summary.skipped.push((candidate.ticket, reason.to_string()));
            continue;
        }
        writeln!(out, "== {}", candidate.ticket)?;
        match clean(ctx, store, identity, &candidate.ticket, out) {
            Ok(()) => summary.cleaned.push(candidate.ticket),
            Err(err) => {
                writeln!(out, "error: {err}")?;
                summary.failed.push((candidate.ticket, err.to_string()));
            }
        }
    }

    writeln!(
        out,
        "Sweep summary: {} cleaned, {} skipped, {} failed",
        summary.cleaned.len(),
        summary.skipped.len(),
        summary.failed.len()
    )?;
    for ticket in &summary.cleaned {
        writeln!(out, "  cleaned  {ticket}")?;
    }
    for (ticket, reason) in &summary.skipped {
        writeln!(out, "  skipped  {ticket}  {reason}")?;
    }
    for (ticket, err) in &summary.failed {
        writeln!(out, "  failed   {ticket}  {err}")?;
    }
    Ok(summary)
}

/// The lowercase word for a PR state in the sweep plan.
fn pr_lifecycle_word(lifecycle: crate::github::gh_cli::PrLifecycle) -> &'static str {
    match lifecycle {
        crate::github::gh_cli::PrLifecycle::Open => "open",
        crate::github::gh_cli::PrLifecycle::Merged => "merged",
        crate::github::gh_cli::PrLifecycle::Closed => "closed",
    }
}

/// `tm work start [<dir>]`: attach to (or create) the tmux session for
/// `dir`, defaulting to `cwd` when `dir` is `None`. Joe's main tmux entry
/// point; see the module docs.
pub fn start(
    ctx: &WorkContext<'_>,
    dir: Option<&Path>,
    cwd: &Path,
    out: &mut dyn Write,
) -> Result<(), WorkCliError> {
    let target = dir.unwrap_or(cwd);
    start_in_dir(ctx, target, out)
}

/// `tm work new <name> [branch] [--from base]`: provision the worktree if
/// missing, then start/attach its session. Mirrors `work.ml`'s
/// `worktree_new`/`provision_worktree`, including the `.env.local` symlink:
/// [`GitOps::provision_worktree`] performs the link (it's the provisioning
/// path shared with [`crate::work::run::run_lane_fg`]) and reports back
/// whether one was created, so this prints `work.ml`'s "Linked .env.local
/// from main repo" message at the same point `work.ml` does.
pub fn new(
    ctx: &WorkContext<'_>,
    name: &str,
    branch: Option<&str>,
    from_base: Option<&str>,
    cwd: &Path,
    out: &mut dyn Write,
) -> Result<(), WorkCliError> {
    let repo_root = resolve_repo_root(ctx, name, cwd)?;
    let wt_path = worktree_path_for(ctx, &repo_root, name)?;

    if wt_path.exists() {
        writeln!(out, "Worktree already exists: {}", wt_path.display())?;
        writeln!(out, "Attaching to session...")?;
    } else {
        let branch_name = branch.unwrap_or(name);
        writeln!(
            out,
            "Creating worktree: {} (branch: {branch_name})",
            wt_path.display()
        )?;
        for message in crate::work::copy_dirs::provision_worktree(
            ctx.git,
            &repo_root,
            &wt_path,
            branch_name,
            from_base,
            &ctx.config.copy_dirs,
            &ctx.config.worktree_env,
        )? {
            writeln!(out, "{message}")?;
        }
    }

    start_in_dir(ctx, &wt_path, out)
}

/// `tm work remove <name>`: kill the worktree's tmux session (if any) and
/// remove the worktree. Mirrors `work.ml`'s `worktree_remove`.
pub fn remove(
    ctx: &WorkContext<'_>,
    name: &str,
    cwd: &Path,
    out: &mut dyn Write,
) -> Result<(), WorkCliError> {
    let repo_root = resolve_repo_root(ctx, name, cwd)?;
    let wt_path = worktree_path_for(ctx, &repo_root, name)?;

    if !wt_path.exists() {
        return Err(WorkCliError::WorktreeNotFound(wt_path));
    }

    let session = naming::session_name_from_dir(&wt_path.to_string_lossy());
    if ctx.tmux.has_session(&session)? {
        writeln!(out, "Killing tmux session: {session}")?;
        ctx.tmux.kill_session(&session)?;
    }

    writeln!(out, "Removing worktree: {}", wt_path.display())?;
    ctx.git.remove_worktree(&repo_root, &wt_path)?;
    writeln!(out, "Done.")?;
    Ok(())
}

/// `tm work list`: render every current tmux session with a
/// `worktree`/`session` kind column. Mirrors `work.ml`'s `worktree_list`.
///
/// A session whose path isn't a git repository at all makes
/// [`GitOps::is_worktree`] return an `Err` (it shells out to `git
/// rev-parse`, which fails outside a repo) rather than `work.ml`'s tolerant
/// `false` (its `is_worktree` only ever inspects a file's existence after a
/// `Sys.command`, never surfacing an error). This function restores that
/// tolerance at the call site: any `is_worktree` error is treated as "not a
/// worktree" (kind `session`), matching `work.ml`'s observable behavior
/// without changing `GitOps`'s stricter error-propagating contract.
pub fn list(ctx: &WorkContext<'_>, out: &mut dyn Write) -> Result<(), WorkCliError> {
    let sessions = ctx.tmux.list_sessions()?;

    writeln!(out, "{:<20} {:<50} TYPE", "SESSION", "DIR")?;
    writeln!(out, "{:<20} {:<50} ----", "-------", "---")?;
    for session in sessions {
        let kind = match ctx.git.is_worktree(Path::new(&session.path)) {
            Ok(true) => "worktree",
            _ => "session",
        };
        writeln!(out, "{:<20} {:<50} {kind}", session.name, session.path)?;
    }
    Ok(())
}

/// `tm work restore`: recreate tmux sessions for every existing worktree
/// under the configured worktree root that doesn't already have one
/// running. Mirrors `work.ml`'s `worktree_restore`. Never attaches.
///
/// Iterates `<worktree_root>/<repo>/<name>` two levels deep, exactly the
/// shape [`resolve_worktree_root`]/[`naming::worktree_path`] produce.
/// Directory entries are sorted at each level for deterministic output —
/// `work.ml`'s `Sys.readdir` order is OS-dependent and never a documented
/// guarantee, so sorting is a strict improvement, not a semantics change.
pub fn restore(ctx: &WorkContext<'_>, out: &mut dyn Write) -> Result<(), WorkCliError> {
    let root = resolve_worktree_root(ctx);

    if !root.exists() {
        writeln!(out, "No worktrees directory found at {}", root.display())?;
        return Ok(());
    }

    let mut restored = 0u32;
    let mut skipped = 0u32;
    let mut misplaced = 0u32;

    for repo_dir in sorted_subdirs(&root)? {
        // A `repo_dir` (`<worktree_root>/<repo>`) that is ITSELF a worktree
        // root means a worktree got provisioned directly onto the project's
        // worktree directory — e.g. the `naming::worktree_path` empty-name
        // collapse this module's `worktree_path_for` now rejects, or a
        // manually-run `git worktree add` outside `tm`. Drilling into it as
        // if it were a normal `<repo>` directory is exactly what made a
        // real incident spin up a tmux session per ordinary subdirectory
        // (`lib/`, `test/`, ...) of a misplaced worktree. Surface it as a
        // warning naming the offending path and skip it entirely, rather
        // than walking its contents. Counted separately from `skipped`
        // (already-active sessions) so the summary line doesn't conflate
        // the two.
        if ctx.git.is_worktree(&repo_dir).unwrap_or(false) {
            writeln!(
                out,
                "Warning: {} is itself a worktree, not a repo directory — skipping (this usually means a worktree was accidentally created without a name; see `tm work new`)",
                repo_dir.display()
            )?;
            misplaced += 1;
            continue;
        }

        for wt_dir in sorted_subdirs(&repo_dir)? {
            if !ctx.git.is_worktree(&wt_dir).unwrap_or(false) {
                continue;
            }

            let session = naming::session_name_from_dir(&wt_dir.to_string_lossy());
            if ctx.tmux.has_session(&session)? {
                writeln!(out, "Already active: {session}")?;
                skipped += 1;
            } else {
                writeln!(out, "Restoring: {session} ({})", wt_dir.display())?;
                create_session(ctx, &session, &wt_dir.to_string_lossy())?;
                restored += 1;
            }
        }
    }

    writeln!(out)?;
    write!(out, "{restored} restored, {skipped} already active")?;
    if misplaced > 0 {
        write!(out, ", {misplaced} misplaced worktree(s) skipped")?;
    }
    writeln!(out, ".")?;
    Ok(())
}

/// Sorted list of `dir`'s direct subdirectories (non-directory entries
/// skipped), for deterministic `restore` iteration.
fn sorted_subdirs(dir: &Path) -> Result<Vec<PathBuf>, WorkCliError> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    entries.sort();
    Ok(entries)
}

impl fmt::Debug for WorkContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkContext")
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

/// What `tm work coordinator start <EPIC>` needs beyond the launch's own
/// dependencies (GitHub issue #209).
pub struct CoordinatorStartRequest<'a> {
    /// Reads the epic and its children.
    pub provider: &'a dyn crate::ticketing::provider::TicketProvider,
    /// Validated `[work.coordinator]` config.
    pub cfg: &'a crate::config::CoordinatorConfig,
    /// The invoking user's home directory.
    pub home: &'a Path,
    /// The invoking repo's backend identity.
    pub identity: &'a crate::config::BackendIdentity,
    /// The epic key as typed.
    pub epic: &'a str,
    /// The invoking repo's checkout, where the coordinator runs.
    pub repo_dir: &'a Path,
}

/// `tm work coordinator start <EPIC>`: checks that `EPIC` is an epic, lists
/// its children into the opening prompt, and launches the coordinator via
/// [`crate::work::coordinator::launch_coordinator`].
///
/// # Errors
///
/// [`WorkCliError::Coordinator`] for every refusal: not an epic, already
/// running, admission, a bad prompt file, or a tracker, store or tmux
/// failure.
pub fn coordinator_start(
    deps: &crate::work::coordinator::CoordinatorLaunchDeps<'_>,
    req: &CoordinatorStartRequest<'_>,
    out: &mut dyn Write,
) -> Result<(), WorkCliError> {
    let epic = req.epic.to_uppercase();
    let children = crate::work::coordinator::epic_brief(req.provider, &epic)?;
    let outcome = crate::work::coordinator::launch_coordinator(
        deps,
        &crate::work::coordinator::CoordinatorLaunchRequest {
            cfg: req.cfg,
            home: req.home,
            identity: req.identity,
            epic: &epic,
            children: &children,
            repo_dir: req.repo_dir,
        },
    )?;
    writeln!(
        out,
        "started coordinator for {epic} (run {}) in {}:{}",
        outcome.run_id, outcome.session_name, outcome.window_name
    )?;
    writeln!(out, "attach: tmux attach -t {}", outcome.session_name)?;
    if let Some(warning) = outcome.warning {
        writeln!(out, "warning: {warning}")?;
    }
    Ok(())
}

/// `tm work coordinator stop <EPIC>`: stops the epic's coordinator via
/// [`crate::work::coordinator::stop_coordinator`]. Lanes it launched keep
/// running.
///
/// # Errors
///
/// [`WorkCliError::Coordinator`] when nothing is running, or on a store or
/// tmux failure.
pub fn coordinator_stop(
    store: &RunStore,
    tmux: &dyn TmuxOps,
    identity: &crate::config::BackendIdentity,
    epic: &str,
    out: &mut dyn Write,
) -> Result<(), WorkCliError> {
    let epic = epic.to_uppercase();
    let stopped = crate::work::coordinator::stop_coordinator(store, tmux, identity, &epic)?;
    match stopped.run_id {
        Some(run_id) => writeln!(
            out,
            "stopped coordinator for {epic} (run {run_id} marked interrupted)"
        )?,
        None => writeln!(out, "stopped coordinator for {epic}")?,
    }
    writeln!(out, "its lanes keep running; see `tm runs`")?;
    Ok(())
}

#[cfg(test)]
mod coordinator_cli_tests {
    use super::*;
    use crate::agent::claude::ClaudeRunner;
    use crate::config::{BackendIdentity, CoordinatorConfig};
    use crate::jira::fake::FakeJiraClient;
    use crate::ticketing::types::{Issue, IssueFields, Status, StatusCategory};
    use crate::work::tmux::{FakeTmuxOps, TmuxWindow};
    use tempfile::tempdir;

    fn issue(key: &str) -> Issue {
        Issue {
            key: key.to_string(),
            fields: IssueFields {
                summary: "Part".to_string(),
                status: Status {
                    name: "To Do".to_string(),
                    status_category: StatusCategory {
                        key: "new".to_string(),
                    },
                },
                description: None,
                assignee: None,
                issue_links: vec![],
                parent: None,
                labels: Vec::new(),
                issue_type: None,
            },
        }
    }

    fn identity() -> BackendIdentity {
        BackendIdentity::Jira {
            base_url: "https://x.atlassian.net".to_string(),
            project_key: "PROJ".to_string(),
        }
    }

    fn start(
        store: &RunStore,
        tmux: &FakeTmuxOps,
        jira: &FakeJiraClient,
        epic: &str,
    ) -> Result<String, WorkCliError> {
        let repo = tempdir().unwrap();
        let identity = identity();
        let cfg = CoordinatorConfig::default();
        let deps = crate::work::coordinator::CoordinatorLaunchDeps {
            store,
            tmux,
            runner: &ClaudeRunner,
            model_defaults: crate::work::model::ModelDefaults::none(),
            admission: crate::work::admission::AdmissionDeps::off(),
        };
        let req = CoordinatorStartRequest {
            provider: jira,
            cfg: &cfg,
            home: Path::new("/home/test"),
            identity: &identity,
            epic,
            repo_dir: repo.path(),
        };
        let mut out = Vec::new();
        coordinator_start(&deps, &req, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn start_normalizes_the_key_and_says_where_to_attach() {
        let db = tempdir().unwrap();
        let store = RunStore::open(&db.path().join("runs.db")).unwrap();
        let jira = FakeJiraClient::new()
            .with_epic("PROJ-1", issue("PROJ-1"))
            .with_issue("PROJ-2", issue("PROJ-2"))
            .with_parent("PROJ-2", "PROJ-1");

        let text = start(&store, &FakeTmuxOps::new(), &jira, "proj-1").unwrap();

        let run = &store.list_runs().unwrap()[0];
        assert_eq!(run.ticket, "PROJ-1");
        assert_eq!(
            text,
            format!(
                "started coordinator for PROJ-1 (run {}) in tm-proj-proj-1:coordinator\n\
                 attach: tmux attach -t tm-proj-proj-1\n",
                run.id
            )
        );
    }

    #[test]
    fn start_refuses_a_ticket_that_is_not_an_epic_before_any_row() {
        let db = tempdir().unwrap();
        let store = RunStore::open(&db.path().join("runs.db")).unwrap();
        let jira = FakeJiraClient::new().with_issue("PROJ-2", issue("PROJ-2"));
        let tmux = FakeTmuxOps::new();

        let err = start(&store, &tmux, &jira, "PROJ-2").unwrap_err();

        assert_eq!(err.to_string(), "PROJ-2 is not an epic");
        assert!(store.list_runs().unwrap().is_empty());
        assert!(tmux.calls().is_empty());
    }

    #[test]
    fn stop_reports_the_interrupted_run() {
        let db = tempdir().unwrap();
        let store = RunStore::open(&db.path().join("runs.db")).unwrap();
        let jira = FakeJiraClient::new().with_epic("PROJ-1", issue("PROJ-1"));
        start(&store, &FakeTmuxOps::new(), &jira, "PROJ-1").unwrap();
        let run_id = store.list_runs().unwrap()[0].id;
        let tmux = FakeTmuxOps::new().with_list_windows(Ok(vec![TmuxWindow {
            session: "tm-proj-proj-1".to_string(),
            name: "coordinator".to_string(),
            dead: false,
        }]));
        let mut out = Vec::new();

        coordinator_stop(&store, &tmux, &identity(), "proj-1", &mut out).unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "stopped coordinator for PROJ-1 (run {run_id} marked interrupted)\n\
                 its lanes keep running; see `tm runs`\n"
            )
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::claude::ClaudeRunner;
    use crate::config::{BackendIdentity, BackendIdentityResolver, ConfigError, LaneConfig};
    use crate::work::git::FakeGitOps;
    use crate::work::tmux::{FakeTmuxOps, TmuxCall, TmuxWindow};
    use std::collections::BTreeMap;
    use std::sync::OnceLock;
    use tempfile::TempDir;

    /// A [`BackendIdentityResolver`] test double that resolves every
    /// directory to the same, fixed identity — see
    /// `crate::work::run::tests`'s identical helper for why: these tests
    /// aren't exercising the backend-compatibility preflight itself.
    struct AlwaysBackendIdentityResolver(BackendIdentity);

    impl BackendIdentityResolver for AlwaysBackendIdentityResolver {
        fn resolve(&self, _dir: &Path) -> Result<BackendIdentity, ConfigError> {
            Ok(self.0.clone())
        }
    }

    /// Ends every run in `store` as done, so `tm work clean`'s live-run
    /// guard doesn't hold the ticket session open.
    fn finish_done(store: &RunStore) {
        for run in store.all_runs().unwrap() {
            store
                .finish_run(
                    run.id,
                    &crate::runs::FinishRun {
                        status: crate::runs::RunStatus::Done,
                        ..crate::runs::FinishRun::default()
                    },
                )
                .unwrap();
        }
    }

    fn compatible_test_identity() -> &'static BackendIdentity {
        static IDENTITY: OnceLock<BackendIdentity> = OnceLock::new();
        // `session_slug()` is `proj`, so ticket sessions in these tests are
        // named `tm-proj-<lowercased key>`.
        IDENTITY.get_or_init(|| BackendIdentity::Jira {
            base_url: "https://x.atlassian.net".to_string(),
            project_key: "PROJ".to_string(),
        })
    }

    fn compatible_test_resolver() -> &'static dyn BackendIdentityResolver {
        static RESOLVER: OnceLock<AlwaysBackendIdentityResolver> = OnceLock::new();
        RESOLVER.get_or_init(|| AlwaysBackendIdentityResolver(compatible_test_identity().clone()))
    }

    fn config_with_lanes(lanes: BTreeMap<String, LaneConfig>) -> WorkConfig {
        WorkConfig {
            build_slots: None,
            worktree_root: Some("/Worktrees".to_string()),
            default_model: None,
            default_max_turns: None,
            default_permission_mode: None,
            tmux_windows: vec!["fish".to_string()],
            tmux_primary_window: Some("code".to_string()),
            idle_hibernate_mins: 0,
            wake_on_chat_mail: true,
            lanes,
            audit: crate::config::AuditConfig::default(),
            create: crate::config::CreateConfig::default(),
            merge: crate::config::MergeConfig::default(),
            retro: crate::config::RetroConfig::default(),
            walkthrough: crate::config::WalkthroughConfig::default(),
            coordinator: crate::config::CoordinatorConfig::default(),
            review_watch: crate::config::ReviewWatchConfig::default(),
            auto_review: crate::config::AutoReviewConfig::default(),
            manual: crate::config::ManualConfig::default(),
            memory: crate::config::MemoryConfig::default(),
            copy_dirs: Vec::new(),
            agent_env: BTreeMap::new(),
            worktree_env: Default::default(),
        }
    }

    fn default_config() -> WorkConfig {
        config_with_lanes(BTreeMap::new())
    }

    fn out_string(buf: &[u8]) -> String {
        String::from_utf8(buf.to_vec()).unwrap()
    }

    // --- resolve_repo_root ---

    #[test]
    fn resolve_repo_root_uses_lane_repo_when_name_matches_a_lane() {
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "partner-integrations".to_string(),
            LaneConfig {
                repo: "/Users/jowi/Projects/axiom".to_string(),
                prompt_file: None,
                base_branch: None,
                model: None,
                max_turns: None,
                permission_mode: None,
                subagent: None,
            },
        );
        let config = config_with_lanes(lanes);
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let home = PathBuf::from("/Users/jowi");
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let repo =
            resolve_repo_root(&ctx, "partner-integrations", Path::new("/somewhere/else")).unwrap();
        assert_eq!(repo, PathBuf::from("/Users/jowi/Projects/axiom"));
        // No cwd-based git lookup should happen when a lane matched.
        assert!(git.branch_exists_local_calls().is_empty());
    }

    #[test]
    fn resolve_repo_root_falls_back_to_cwd_repo_root_when_no_lane_matches() {
        let config = default_config();
        let git = FakeGitOps::new().with_repo_root(Ok(PathBuf::from("/repo")));
        let tmux = FakeTmuxOps::new();
        let home = PathBuf::from("/Users/jowi");
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let repo = resolve_repo_root(&ctx, "not-a-lane", Path::new("/somewhere")).unwrap();
        assert_eq!(repo, PathBuf::from("/repo"));
    }

    // --- new: provisioning ---

    #[test]
    fn new_provisions_worktree_when_missing_then_creates_and_attaches_session() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_repo_root(Ok(PathBuf::from("/repo/axiom")));
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();
        // FakeGitOps::provision_worktree creates `wt_path` on disk on
        // success (mirroring what a real `git worktree add` would do), so
        // this doesn't need to be created here.
        let wt_path = worktree_root.join("axiom").join("my-lane");

        new(
            &ctx,
            "my-lane",
            None,
            Some("origin/main"),
            Path::new("/cwd"),
            &mut out,
        )
        .unwrap();

        assert_eq!(
            git.provision_worktree_calls(),
            vec![crate::work::git::ProvisionWorktreeCall {
                repo_dir: PathBuf::from("/repo/axiom"),
                wt_path: wt_path.clone(),
                branch: "my-lane".to_string(),
                from_base: Some("origin/main".to_string()),
            }]
        );

        let session_name = naming::session_name_from_dir(&wt_path.to_string_lossy());
        assert_eq!(
            tmux.calls(),
            vec![
                TmuxCall::HasSession(session_name.clone()),
                TmuxCall::NewSession {
                    name: session_name.clone(),
                    dir: wt_path.to_string_lossy().into_owned(),
                    primary_window: "code".to_string(),
                },
                TmuxCall::NewWindow {
                    name: session_name.clone(),
                    window_name: "fish".to_string(),
                    dir: wt_path.to_string_lossy().into_owned(),
                },
                TmuxCall::SelectWindow {
                    name: session_name.clone(),
                    window: "code".to_string(),
                },
                TmuxCall::Attach(session_name),
            ]
        );

        let printed = out_string(&out);
        assert!(printed.contains("Creating worktree:"));
        assert!(printed.contains("branch: my-lane"));
        assert!(printed.contains("Creating session:"));
    }

    #[test]
    fn new_rejects_an_empty_name_instead_of_collapsing_the_worktree_path() {
        // Regression test for Defect A: an empty name used to make
        // `naming::worktree_path`'s trailing `.join("")` a no-op, landing
        // `git worktree add` directly on `<worktree_root>/<repo>` — the
        // project's per-repo worktree directory itself.
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_repo_root(Ok(PathBuf::from("/repo/axiom")));
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        let err = new(&ctx, "", None, None, Path::new("/cwd"), &mut out).unwrap_err();

        assert!(matches!(err, WorkCliError::EmptyWorktreeName));
        assert!(git.provision_worktree_calls().is_empty());
    }

    #[test]
    fn new_prints_linked_env_local_message_when_main_repo_has_one() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let repo_root = tmp.path().join("repo").join("axiom");
        std::fs::create_dir_all(&repo_root).unwrap();
        std::fs::write(repo_root.join(".env.local"), "DATABASE_URL=postgres://\n").unwrap();
        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_repo_root(Ok(repo_root.clone()));
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        new(
            &ctx,
            "my-lane",
            None,
            Some("origin/main"),
            Path::new("/cwd"),
            &mut out,
        )
        .unwrap();

        let wt_path = worktree_root.join("axiom").join("my-lane");
        assert!(wt_path.join(".env.local").is_symlink());

        let printed = out_string(&out);
        assert!(printed.contains("Linked .env.local from main repo"));
    }

    #[test]
    fn new_does_not_print_linked_env_local_message_when_main_repo_has_none() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let repo_root = tmp.path().join("repo").join("axiom");
        std::fs::create_dir_all(&repo_root).unwrap();
        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_repo_root(Ok(repo_root.clone()));
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        new(
            &ctx,
            "my-lane",
            None,
            Some("origin/main"),
            Path::new("/cwd"),
            &mut out,
        )
        .unwrap();

        let wt_path = worktree_root.join("axiom").join("my-lane");
        assert!(!wt_path.join(".env.local").exists());

        let printed = out_string(&out);
        assert!(!printed.contains("Linked .env.local"));
    }

    #[test]
    fn new_uses_given_branch_name_instead_of_lane_name() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_repo_root(Ok(PathBuf::from("/repo/axiom")));
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        new(
            &ctx,
            "my-lane",
            Some("custom-branch"),
            None,
            Path::new("/cwd"),
            &mut out,
        )
        .unwrap();

        let calls = git.provision_worktree_calls();
        assert_eq!(calls[0].branch, "custom-branch");
        assert_eq!(calls[0].from_base, None);
    }

    #[test]
    fn new_skips_provisioning_when_worktree_already_exists() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let wt_path = worktree_root.join("axiom").join("my-lane");
        std::fs::create_dir_all(&wt_path).unwrap();

        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_repo_root(Ok(PathBuf::from("/repo/axiom")));
        let tmux = FakeTmuxOps::new().with_has_session(Ok(true));
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        new(&ctx, "my-lane", None, None, Path::new("/cwd"), &mut out).unwrap();

        assert!(git.provision_worktree_calls().is_empty());
        let session_name = naming::session_name_from_dir(&wt_path.to_string_lossy());
        assert_eq!(
            tmux.calls(),
            vec![
                TmuxCall::HasSession(session_name.clone()),
                TmuxCall::Attach(session_name),
            ]
        );

        let printed = out_string(&out);
        assert!(printed.contains("Worktree already exists:"));
        assert!(printed.contains("Attaching to session..."));
        assert!(printed.contains("Attaching to existing session:"));
    }

    // --- remove ---

    #[test]
    fn remove_kills_session_and_removes_worktree() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let wt_path = worktree_root.join("axiom").join("my-lane");
        std::fs::create_dir_all(&wt_path).unwrap();

        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_repo_root(Ok(PathBuf::from("/repo/axiom")));
        let tmux = FakeTmuxOps::new().with_has_session(Ok(true));
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        remove(&ctx, "my-lane", Path::new("/cwd"), &mut out).unwrap();

        let session_name = naming::session_name_from_dir(&wt_path.to_string_lossy());
        assert_eq!(
            tmux.calls(),
            vec![
                TmuxCall::HasSession(session_name.clone()),
                TmuxCall::KillSession(session_name),
            ]
        );
        assert_eq!(
            git.remove_worktree_calls(),
            vec![(PathBuf::from("/repo/axiom"), wt_path.clone())]
        );

        let printed = out_string(&out);
        assert!(printed.contains("Killing tmux session:"));
        assert!(printed.contains("Removing worktree:"));
        assert!(printed.contains("Done."));
    }

    #[test]
    fn remove_skips_kill_session_when_no_session_running() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let wt_path = worktree_root.join("axiom").join("my-lane");
        std::fs::create_dir_all(&wt_path).unwrap();

        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_repo_root(Ok(PathBuf::from("/repo/axiom")));
        let tmux = FakeTmuxOps::new().with_has_session(Ok(false));
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        remove(&ctx, "my-lane", Path::new("/cwd"), &mut out).unwrap();

        assert_eq!(
            tmux.calls(),
            vec![TmuxCall::HasSession(naming::session_name_from_dir(
                &wt_path.to_string_lossy()
            ))]
        );
    }

    #[test]
    fn remove_errors_when_worktree_does_not_exist() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_repo_root(Ok(PathBuf::from("/repo/axiom")));
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        let err = remove(&ctx, "ghost-lane", Path::new("/cwd"), &mut out).unwrap_err();
        assert!(matches!(err, WorkCliError::WorktreeNotFound(_)));
    }

    // --- list ---

    #[test]
    fn list_renders_header_and_rows_with_kind() {
        let config = default_config();
        let git = FakeGitOps::new().with_is_worktree(Ok(true));
        let tmux =
            FakeTmuxOps::new().with_list_sessions(Ok(vec![crate::work::tmux::TmuxSession {
                name: "axiom-lane".to_string(),
                path: "/Worktrees/axiom/axiom-lane".to_string(),
            }]));
        let home = PathBuf::from("/Users/jowi");
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        list(&ctx, &mut out).unwrap();

        let printed = out_string(&out);
        assert!(printed.contains("SESSION"));
        assert!(printed.contains("axiom-lane"));
        assert!(printed.contains("worktree"));
    }

    #[test]
    fn list_treats_is_worktree_error_as_a_plain_session() {
        let config = default_config();
        let git = FakeGitOps::new().with_is_worktree(Err(GitError::Command {
            command: "git rev-parse".to_string(),
            exit_code: Some(128),
            stderr: "not a git repository".to_string(),
        }));
        let tmux =
            FakeTmuxOps::new().with_list_sessions(Ok(vec![crate::work::tmux::TmuxSession {
                name: "main".to_string(),
                path: "/Users/jowi/Projects/axiom".to_string(),
            }]));
        let home = PathBuf::from("/Users/jowi");
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        list(&ctx, &mut out).unwrap();

        let printed = out_string(&out);
        assert!(printed.contains("main"));
        assert!(printed.contains("session"));
        assert!(!printed.contains("worktree\n") && !printed.trim_end().ends_with("worktree"));
    }

    // --- restore ---

    #[test]
    fn restore_reports_no_worktrees_directory_when_root_missing() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        restore(&ctx, &mut out).unwrap();

        assert!(out_string(&out).contains("No worktrees directory found"));
    }

    #[test]
    fn restore_recreates_missing_sessions_and_skips_active_ones() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let lane_a = worktree_root.join("axiom").join("lane-a");
        let lane_b = worktree_root.join("axiom").join("lane-b");
        std::fs::create_dir_all(&lane_a).unwrap();
        std::fs::create_dir_all(&lane_b).unwrap();

        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new()
            .with_is_worktree(Ok(false))
            .with_is_worktree_for_path(lane_a.clone(), Ok(true))
            .with_is_worktree_for_path(lane_b.clone(), Ok(true));
        // lane-a already has an active session; lane-b does not.
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        // Configure has_session to answer true for lane-a's session name and
        // false otherwise isn't directly supported by FakeTmuxOps (single
        // canned answer for all calls), so exercise the "none active" path
        // here and the "all active" path in a second test below.
        restore(&ctx, &mut out).unwrap();

        let calls = tmux.calls();
        let restore_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, TmuxCall::NewSession { .. }))
            .collect();
        assert_eq!(restore_calls.len(), 2);

        let printed = out_string(&out);
        assert!(printed.contains("Restoring:"));
        assert!(printed.contains("2 restored, 0 already active."));
    }

    #[test]
    fn restore_skips_worktrees_with_an_already_active_session() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let lane_a = worktree_root.join("axiom").join("lane-a");
        std::fs::create_dir_all(&lane_a).unwrap();

        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new()
            .with_is_worktree(Ok(false))
            .with_is_worktree_for_path(lane_a.clone(), Ok(true));
        let tmux = FakeTmuxOps::new().with_has_session(Ok(true));
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        restore(&ctx, &mut out).unwrap();

        assert!(
            !tmux
                .calls()
                .iter()
                .any(|c| matches!(c, TmuxCall::NewSession { .. }))
        );
        let printed = out_string(&out);
        assert!(printed.contains("Already active:"));
        assert!(printed.contains("0 restored, 1 already active."));
    }

    #[test]
    fn restore_ignores_non_worktree_directories() {
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let not_a_worktree = worktree_root.join("axiom").join("scratch");
        std::fs::create_dir_all(&not_a_worktree).unwrap();

        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        let git = FakeGitOps::new().with_is_worktree(Ok(false));
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        restore(&ctx, &mut out).unwrap();

        assert!(tmux.calls().is_empty());
        assert!(out_string(&out).contains("0 restored, 0 already active."));
    }

    #[test]
    fn restore_skips_a_repo_dir_that_is_itself_a_misplaced_worktree() {
        // Regression test for the reported incident: a worktree got
        // provisioned directly at `<worktree_root>/<repo>` (e.g. via the
        // `naming::worktree_path` empty-name collapse), so that directory
        // now holds a checkout's ordinary subdirectories (`lib/`, `test/`)
        // rather than per-lane worktree directories. Before the fix,
        // `is_worktree` answered `true` for those subdirectories too
        // (`git rev-parse` walks upward), so `restore` spun up a tmux
        // session for each of them. The fix must skip the whole misplaced
        // `repo_dir` — zero sessions for its subdirectories — and warn
        // about it by name instead of silently ignoring it.
        let tmp = TempDir::new().unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let misplaced = worktree_root.join("axiom");
        let lib_subdir = misplaced.join("lib");
        let test_subdir = misplaced.join("test");
        std::fs::create_dir_all(&lib_subdir).unwrap();
        std::fs::create_dir_all(&test_subdir).unwrap();

        let config = WorkConfig {
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            ..config_with_lanes(BTreeMap::new())
        };
        // Model the real upward-walking bug this guards against
        // independently of: the misplaced worktree ROOT, and both of its
        // ordinary subdirectories, all answer `true` — exactly what a
        // pre-fix (or hypothetically regressed) `is_worktree` would report.
        let git = FakeGitOps::new()
            .with_is_worktree(Ok(false))
            .with_is_worktree_for_path(misplaced.clone(), Ok(true))
            .with_is_worktree_for_path(lib_subdir.clone(), Ok(true))
            .with_is_worktree_for_path(test_subdir.clone(), Ok(true));
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        restore(&ctx, &mut out).unwrap();

        assert!(
            !tmux
                .calls()
                .iter()
                .any(|c| matches!(c, TmuxCall::NewSession { .. })),
            "must not create a session for either subdirectory of the misplaced worktree"
        );
        let printed = out_string(&out);
        assert!(printed.contains("Warning:"));
        assert!(printed.contains(&misplaced.display().to_string()));
        assert!(printed.contains("0 restored, 0 already active"));
        assert!(printed.contains("1 misplaced worktree(s) skipped"));
    }

    // --- start ---

    #[test]
    fn start_defaults_to_cwd_when_no_dir_given() {
        let tmp = TempDir::new().unwrap();
        let config = default_config();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        start(&ctx, None, tmp.path(), &mut out).unwrap();

        let session_name = naming::session_name_from_dir(&tmp.path().to_string_lossy());
        assert!(tmux.calls().contains(&TmuxCall::Attach(session_name)));
    }

    #[test]
    fn start_attaches_to_existing_session_without_creating_one() {
        let tmp = TempDir::new().unwrap();
        let config = default_config();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_has_session(Ok(true));
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        start(&ctx, Some(tmp.path()), Path::new("/irrelevant"), &mut out).unwrap();

        assert!(
            !tmux
                .calls()
                .iter()
                .any(|c| matches!(c, TmuxCall::NewSession { .. }))
        );
        assert!(out_string(&out).contains("Attaching to existing session:"));
    }

    #[test]
    fn start_creates_session_with_configured_windows_when_none_exists() {
        let tmp = TempDir::new().unwrap();
        let config = default_config();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_has_session(Ok(false));
        let home = tmp.path().to_path_buf();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        start(&ctx, Some(tmp.path()), Path::new("/irrelevant"), &mut out).unwrap();

        let session_name = naming::session_name_from_dir(&tmp.path().to_string_lossy());
        assert_eq!(
            tmux.calls(),
            vec![
                TmuxCall::HasSession(session_name.clone()),
                TmuxCall::NewSession {
                    name: session_name.clone(),
                    dir: tmp.path().to_string_lossy().into_owned(),
                    primary_window: "code".to_string(),
                },
                TmuxCall::NewWindow {
                    name: session_name.clone(),
                    window_name: "fish".to_string(),
                    dir: tmp.path().to_string_lossy().into_owned(),
                },
                TmuxCall::SelectWindow {
                    name: session_name.clone(),
                    window: "code".to_string(),
                },
                TmuxCall::Attach(session_name),
            ]
        );
    }

    #[test]
    fn start_errors_when_dir_does_not_exist() {
        let config = default_config();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let home = PathBuf::from("/Users/jowi");
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut out = Vec::new();

        let err = start(
            &ctx,
            Some(Path::new("/does/not/exist")),
            Path::new("/cwd"),
            &mut out,
        )
        .unwrap_err();
        assert!(matches!(err, WorkCliError::DirectoryNotFound(_)));
    }

    // --- session (reconstruction) ---

    #[test]
    fn session_rebuilds_a_viewer_for_a_live_headless_run() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let config = default_config();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "mylane".to_string(),
                worktree: "/wt/proj-1".to_string(),
                branch: None,
                pid: Some(4242),
                kind: "lane".to_string(),
                log_path: Some("/state/proj-1.log".to_string()),
            })
            .unwrap();
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let mut out = Vec::new();

        session(
            &ctx,
            &store,
            compatible_test_identity(),
            &current_exe,
            &tmp.path().join("sessions"),
            "proj-1",
            &ClaudeRunner,
            &crate::work::admission::AdmissionDeps::off(),
            &mut out,
        )
        .unwrap();

        assert_eq!(
            tmux.calls(),
            vec![
                TmuxCall::ListWindows,
                TmuxCall::NewSessionWithCommand {
                    name: "tm-proj-proj-1".to_string(),
                    dir: "/wt/proj-1".to_string(),
                    window_name: "work".to_string(),
                    env: Vec::new(),
                    command: format!(
                        "'/usr/local/bin/tm' runs logs {run_id} --follow --transcript"
                    ),
                },
                TmuxCall::NewWindow {
                    name: "tm-proj-proj-1".to_string(),
                    window_name: "shell".to_string(),
                    dir: "/wt/proj-1".to_string(),
                },
                TmuxCall::SelectWindow {
                    name: "tm-proj-proj-1".to_string(),
                    window: "work".to_string(),
                },
            ]
        );

        let printed = out_string(&out);
        assert!(printed.contains("tm-proj-proj-1:work"), "{printed}");
        assert!(printed.contains("attach:"), "{printed}");
    }

    /// A live interactive run lost its `claude` with the pane. Its window
    /// comes back as a shell, and the `claude --resume` line is *printed* —
    /// see `crate::work::session`'s module docs on why it is not run.
    #[test]
    fn session_prints_a_resume_line_for_a_live_interactive_run() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let config = default_config();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "mylane".to_string(),
                worktree: "/wt/proj-1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store.update_session_id(run_id, "sess-abc").unwrap();
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let mut out = Vec::new();

        session(
            &ctx,
            &store,
            compatible_test_identity(),
            &current_exe,
            &tmp.path().join("sessions"),
            "PROJ-1",
            &ClaudeRunner,
            &crate::work::admission::AdmissionDeps::off(),
            &mut out,
        )
        .unwrap();

        assert!(
            tmux.calls().iter().any(|call| matches!(
                call,
                TmuxCall::NewSession {
                    primary_window,
                    ..
                } if primary_window == "work"
            )),
            "expected a plain shell window, got {:?}",
            tmux.calls()
        );
        let printed = out_string(&out);
        assert!(printed.contains("claude --resume sess-abc"), "{printed}");
    }

    /// GitHub issue #64: opening the ticket's session resumes a hibernated
    /// run in its window, rather than only printing a resume hint.
    #[test]
    fn session_resumes_a_hibernated_run() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let config = default_config();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "mylane".to_string(),
                worktree: "/wt/proj-1".to_string(),
                branch: None,
                pid: Some(4242),
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store.update_session_id(run_id, "sess-abc").unwrap();
        let session_name = crate::work::naming::ticket_session_name(
            &compatible_test_identity().session_slug(),
            "PROJ-1",
        );
        store.update_tmux_session(run_id, &session_name).unwrap();
        crate::work::hibernate::record_launch(
            &store,
            run_id,
            &crate::work::hibernate::LaunchRecord {
                window: "work".to_string(),
                resume: crate::agent::ResumeSpec {
                    program: "agent".to_string(),
                    resume_flag: "--resume".to_string(),
                    args: Vec::new(),
                    env_remove: Vec::new(),
                },
            },
        )
        .unwrap();
        store.hibernate_run(run_id).unwrap();
        let mut out = Vec::new();

        session(
            &ctx,
            &store,
            compatible_test_identity(),
            &PathBuf::from("/usr/local/bin/tm"),
            &tmp.path().join("sessions"),
            "PROJ-1",
            &ClaudeRunner,
            &crate::work::admission::AdmissionDeps::off(),
            &mut out,
        )
        .unwrap();

        assert_eq!(
            store.run_by_id(run_id).unwrap().unwrap().status,
            crate::runs::RunStatus::Running
        );
        let printed = out_string(&out);
        assert!(
            printed.contains(&format!("resumed   {session_name}:work")),
            "{printed}"
        );
    }

    #[test]
    fn session_reports_nothing_to_do_for_a_healthy_session() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let config = default_config();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_list_windows(Ok(vec![
            TmuxWindow {
                session: "tm-proj-proj-1".to_string(),
                name: "work".to_string(),
                dead: false,
            },
            TmuxWindow {
                session: "tm-proj-proj-1".to_string(),
                name: "shell".to_string(),
                dead: false,
            },
        ]));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "mylane".to_string(),
                worktree: "/wt/proj-1".to_string(),
                branch: None,
                pid: Some(1),
                kind: "lane".to_string(),
                log_path: Some("/state/a.log".to_string()),
            })
            .unwrap();
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let mut out = Vec::new();

        session(
            &ctx,
            &store,
            compatible_test_identity(),
            &current_exe,
            &tmp.path().join("sessions"),
            "PROJ-1",
            &ClaudeRunner,
            &crate::work::admission::AdmissionDeps::off(),
            &mut out,
        )
        .unwrap();

        assert_eq!(
            tmux.calls(),
            vec![TmuxCall::ListWindows],
            "reconstruction of a healthy session must touch nothing"
        );
        let printed = out_string(&out);
        assert!(printed.contains("already"), "{printed}");
    }

    #[test]
    fn session_errors_when_the_ticket_has_no_runs_to_rebuild_from() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let config = default_config();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let mut out = Vec::new();

        let err = session(
            &ctx,
            &store,
            compatible_test_identity(),
            &current_exe,
            &tmp.path().join("sessions"),
            "PROJ-404",
            &ClaudeRunner,
            &crate::work::admission::AdmissionDeps::off(),
            &mut out,
        )
        .unwrap_err();

        assert!(matches!(err, WorkCliError::NoRunsForTicket(_)));
    }

    // --- clean (per-ticket cleanup unification) ---

    /// Config with one lane whose repo is `repo`, and a worktree root at
    /// `<tmp>/Worktrees`, so `<tmp>/Worktrees/<repo name>/<lane>` is the only
    /// path shape `clean` will accept as removable.
    fn clean_config(tmp: &TempDir, repo: &Path) -> WorkConfig {
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo.to_string_lossy()),
        );
        WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        }
    }

    #[test]
    fn clean_kills_the_ticket_session_and_removes_its_worktree() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let worktree = tmp.path().join("Worktrees/repo/proj-1");
        std::fs::create_dir_all(&worktree).unwrap();
        let config = clean_config(&tmp, &repo);

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new()
            .with_has_session(Ok(true))
            .with_list_windows(Ok(vec![crate::work::tmux::TmuxWindow {
                session: "tm-proj-proj-1".to_string(),
                name: "work".to_string(),
                dead: false,
            }]));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "mylane".to_string(),
                worktree: worktree.to_string_lossy().into_owned(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        finish_done(&store);
        let mut out = Vec::new();

        clean(&ctx, &store, compatible_test_identity(), "proj-1", &mut out).unwrap();

        let gc_calls: Vec<TmuxCall> = tmux
            .calls()
            .into_iter()
            .filter(|c| matches!(c, TmuxCall::CapturePane { .. } | TmuxCall::KillSession(_)))
            .collect();
        assert_eq!(
            gc_calls,
            vec![
                TmuxCall::CapturePane {
                    name: "tm-proj-proj-1".to_string(),
                    window: "work".to_string()
                },
                TmuxCall::KillSession("tm-proj-proj-1".to_string()),
            ],
            "archive each window, then one kill-session, not one per action"
        );
        let archives = store
            .session_archives_for_ticket(Some(&compatible_test_identity().scope()), "PROJ-1")
            .unwrap();
        assert_eq!(archives.len(), 1);
        assert!(
            Path::new(&archives[0].path)
                .starts_with(home.join(".local/state/tskmstr/work/archive")),
            "{archives:?}"
        );
        assert_eq!(
            git.remove_worktree_calls(),
            vec![(repo.clone(), worktree.clone())],
            "one worktree removal"
        );
    }

    /// GitHub issue #252: an audit launched before any lane run records the
    /// ticket's lane worktree, under the worktree root, as its `worktree`.
    /// `clean` removes it like a lane run's, even though the audit row's
    /// `lane` is `audit` rather than a configured lane.
    #[test]
    fn clean_removes_a_worktree_an_audit_provisioned() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let worktree = tmp.path().join("Worktrees/repo/proj-1");
        std::fs::create_dir_all(&worktree).unwrap();
        let config = clean_config(&tmp, &repo);

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_has_session(Ok(false));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: compatible_test_identity().scope(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: worktree.to_string_lossy().into_owned(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        let mut out = Vec::new();

        clean(&ctx, &store, compatible_test_identity(), "PROJ-1", &mut out).unwrap();

        assert_eq!(git.remove_worktree_calls(), vec![(repo, worktree)]);
    }

    /// The safety property that matters most: an audit run's `worktree` is
    /// `[work.audit].dir` — the user's actual checkout. `clean` must never
    /// hand that to `git worktree remove`.
    #[test]
    fn clean_never_removes_a_path_outside_the_worktree_root() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let config = clean_config(&tmp, &repo);

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_has_session(Ok(true));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        // An audit run, rooted in the real repo rather than a worktree.
        store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: repo.to_string_lossy().into_owned(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        finish_done(&store);
        let mut out = Vec::new();

        clean(&ctx, &store, compatible_test_identity(), "PROJ-1", &mut out).unwrap();

        assert!(
            git.remove_worktree_calls().is_empty(),
            "an audit run points at the user's checkout, not a worktree"
        );
        // The session cleanup still happened.
        assert!(
            tmux.calls()
                .contains(&TmuxCall::KillSession("tm-proj-proj-1".to_string()))
        );
        let printed = out_string(&out);
        assert!(printed.contains("No lane-run worktree"), "{printed}");
    }

    /// Same kill-safety guard as `tm merge`: a session hosting a live run is
    /// left running, with a warning, instead of killed out from under it.
    #[test]
    fn clean_leaves_a_session_hosting_a_live_run() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let config = clean_config(&tmp, &repo);

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_has_session(Ok(true));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: compatible_test_identity().scope(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: repo.to_string_lossy().into_owned(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        let mut out = Vec::new();

        clean(&ctx, &store, compatible_test_identity(), "PROJ-1", &mut out).unwrap();

        assert!(
            !tmux
                .calls()
                .contains(&TmuxCall::KillSession("tm-proj-proj-1".to_string()))
        );
        let printed = out_string(&out);
        assert!(printed.contains("warning:"), "{printed}");
    }

    #[test]
    fn clean_skips_a_session_that_is_not_running() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let config = clean_config(&tmp, &repo);

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_has_session(Ok(false));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let mut out = Vec::new();

        clean(&ctx, &store, compatible_test_identity(), "PROJ-1", &mut out).unwrap();

        assert_eq!(
            tmux.calls(),
            vec![TmuxCall::HasSession("tm-proj-proj-1".to_string())]
        );
    }

    /// A worktree already gone from disk (removed by hand, or by an earlier
    /// `tm work clean`) is not an error — cleanup is idempotent.
    #[test]
    fn clean_reports_an_already_removed_worktree_without_erroring() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let worktree = tmp.path().join("Worktrees/repo/proj-1");
        let config = clean_config(&tmp, &repo);

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_has_session(Ok(false));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "mylane".to_string(),
                worktree: worktree.to_string_lossy().into_owned(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let mut out = Vec::new();

        clean(&ctx, &store, compatible_test_identity(), "PROJ-1", &mut out).unwrap();

        assert!(git.remove_worktree_calls().is_empty());
        let printed = out_string(&out);
        assert!(printed.contains("already gone"), "{printed}");
    }

    // --- sweep (mark-and-sweep cleanup, GitHub issue #253) ---

    /// Record a finished lane run for `ticket` with its worktree on disk
    /// under `clean_config`'s worktree root, and return that worktree.
    fn sweep_lane_run(tmp: &TempDir, store: &RunStore, ticket: &str) -> PathBuf {
        let worktree = tmp
            .path()
            .join("Worktrees/repo")
            .join(ticket.to_lowercase());
        std::fs::create_dir_all(&worktree).unwrap();
        let id = store
            .start_run(&crate::runs::StartRun {
                scope: compatible_test_identity().scope(),
                ticket: ticket.to_string(),
                lane: "mylane".to_string(),
                worktree: worktree.to_string_lossy().into_owned(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(id, &crate::runs::FinishRun::default())
            .unwrap();
        worktree
    }

    fn sweep_keys(keys: &[&str]) -> crate::work::sweep::SweepSelection {
        crate::work::sweep::SweepSelection {
            keys: keys.iter().map(|k| k.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn sweep_cleans_each_ticket_and_reports_skips_and_failures_without_stopping() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let config = clean_config(&tmp, &repo);
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let wt1 = sweep_lane_run(&tmp, &store, "PROJ-1");
        let wt2 = sweep_lane_run(&tmp, &store, "PROJ-2");
        let wt3 = sweep_lane_run(&tmp, &store, "PROJ-3");
        let wt4 = sweep_lane_run(&tmp, &store, "PROJ-4");

        let git = FakeGitOps::new()
            .with_status_is_clean(Ok(true))
            .with_status_is_clean_for(&wt2, Ok(false))
            .with_remove_worktree_result_for(
                &wt3,
                Err(GitError::Command {
                    command: "git worktree remove".to_string(),
                    exit_code: Some(128),
                    stderr: "locked".to_string(),
                }),
            );
        let tmux = FakeTmuxOps::new().with_has_session(Ok(false));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut input: &[u8] = b"y\n";
        let mut out = Vec::new();

        let summary = sweep(
            &ctx,
            &store,
            &FakeGhCli::new(),
            compatible_test_identity(),
            &sweep_keys(&["PROJ-1", "PROJ-2", "PROJ-3", "PROJ-4"]),
            false,
            &mut input,
            &mut out,
        )
        .unwrap();

        assert_eq!(summary.cleaned, vec!["PROJ-1", "PROJ-4"]);
        assert_eq!(
            summary.skipped,
            vec![("PROJ-2".to_string(), "uncommitted changes".to_string())]
        );
        assert_eq!(summary.failed.len(), 1, "{summary:?}");
        assert_eq!(summary.failed[0].0, "PROJ-3");
        assert_eq!(
            git.remove_worktree_calls(),
            vec![(repo.clone(), wt1), (repo.clone(), wt3), (repo, wt4)],
            "the dirty worktree is never handed to git; the failure does not stop PROJ-4"
        );
        let printed = out_string(&out);
        assert!(printed.contains("PROJ-2"), "{printed}");
        assert!(printed.contains("1 failed"), "{printed}");
    }

    #[test]
    fn sweep_plan_flags_a_recorded_worktree_that_is_already_gone() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let config = clean_config(&tmp, &repo);
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let wt = sweep_lane_run(&tmp, &store, "PROJ-1");
        std::fs::remove_dir_all(&wt).unwrap();
        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_has_session(Ok(false));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut input: &[u8] = b"n\n";
        let mut out = Vec::new();

        sweep(
            &ctx,
            &store,
            &FakeGhCli::new(),
            compatible_test_identity(),
            &sweep_keys(&["PROJ-1"]),
            false,
            &mut input,
            &mut out,
        )
        .unwrap();

        let printed = out_string(&out);
        assert!(
            printed.contains(&format!("{} (gone)", wt.display())),
            "{printed}"
        );
    }

    #[test]
    fn sweep_removes_nothing_when_the_confirmation_is_declined() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let config = clean_config(&tmp, &repo);
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        sweep_lane_run(&tmp, &store, "PROJ-1");
        let git = FakeGitOps::new().with_status_is_clean(Ok(true));
        let tmux = FakeTmuxOps::new().with_has_session(Ok(true));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut input: &[u8] = b"\n";
        let mut out = Vec::new();

        let summary = sweep(
            &ctx,
            &store,
            &FakeGhCli::new(),
            compatible_test_identity(),
            &sweep_keys(&["PROJ-1"]),
            false,
            &mut input,
            &mut out,
        )
        .unwrap();

        assert!(summary.cleaned.is_empty(), "{summary:?}");
        assert!(git.remove_worktree_calls().is_empty());
        assert!(
            !tmux
                .calls()
                .iter()
                .any(|c| matches!(c, TmuxCall::KillSession(_)))
        );
        assert!(out_string(&out).contains("[y/N]"));
    }

    #[test]
    fn sweep_with_yes_does_not_prompt() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let config = clean_config(&tmp, &repo);
        let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let wt = sweep_lane_run(&tmp, &store, "PROJ-1");
        let git = FakeGitOps::new().with_status_is_clean(Ok(true));
        let tmux = FakeTmuxOps::new().with_has_session(Ok(false));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };
        let mut input: &[u8] = b"";
        let mut out = Vec::new();

        let summary = sweep(
            &ctx,
            &store,
            &FakeGhCli::new(),
            compatible_test_identity(),
            &sweep_keys(&["PROJ-1"]),
            true,
            &mut input,
            &mut out,
        )
        .unwrap();

        assert_eq!(summary.cleaned, vec!["PROJ-1"]);
        assert_eq!(git.remove_worktree_calls(), vec![(repo, wt)]);
        assert!(!out_string(&out).contains("[y/N]"));
    }

    // --- run (detached) / supervise ---

    use crate::github::gh_cli::FakeGhCli;
    use crate::runs::RunStatus;
    use crate::work::detach::{FakeDetachSpawner, SupervisorState};
    use crate::work::run::FakeClock;
    use crate::work::runner::FakeProcessSpawner;

    fn lane_config_for_run(repo: &str) -> LaneConfig {
        LaneConfig {
            repo: repo.to_string(),
            prompt_file: None,
            base_branch: None,
            model: None,
            max_turns: None,
            permission_mode: None,
            subagent: None,
        }
    }

    fn run_setup() -> (TempDir, PathBuf, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let prompt_dir = home.join(".claude/prompts");
        std::fs::create_dir_all(&prompt_dir).unwrap();
        let prompt_path = prompt_dir.join("mylane.md");
        std::fs::write(&prompt_path, "Do the lane thing.").unwrap();
        (tmp, home, repo_root, prompt_path)
    }

    fn canned_claude_json() -> String {
        r#"{"session_id":"sess-1","total_cost_usd":0.5,"num_turns":3,"is_error":false,"result":"done"}"#.to_string()
    }

    #[test]
    fn dispatch_from_flags_resolves_the_three_hosting_modes() {
        assert_eq!(Dispatch::from_flags(false, false), Dispatch::Interactive);
        assert_eq!(Dispatch::from_flags(true, false), Dispatch::Headless);
        // --fg selects the headless path: an interactive session has no
        // outcome it could report back synchronously.
        assert_eq!(
            Dispatch::from_flags(false, true),
            Dispatch::HeadlessForeground
        );
        assert_eq!(
            Dispatch::from_flags(true, true),
            Dispatch::HeadlessForeground,
            "--headless --fg is the same request said twice, not a conflict"
        );
    }

    #[test]
    fn dispatch_maps_to_the_invocation_shape_it_needs() {
        assert_eq!(Dispatch::Interactive.run_mode(), RunMode::Interactive);
        assert_eq!(Dispatch::Headless.run_mode(), RunMode::Headless);
        assert_eq!(Dispatch::HeadlessForeground.run_mode(), RunMode::Headless);
    }

    /// A usage prober for runs that must never probe: these tests seed no
    /// snapshots, so admission would otherwise spawn one.
    struct NoUsageProbe;

    impl crate::work::admission::UsageProber for NoUsageProbe {
        fn supports(&self, _agent: &str) -> bool {
            false
        }

        fn probe(&self, _agent: &str) -> Result<crate::agent::UsageSnapshot, String> {
            unreachable!("unsupported agents are never probed")
        }
    }

    fn normal_pressure() -> crate::runs::footprint::MemoryPressure {
        crate::runs::footprint::MemoryPressure::Normal
    }

    /// Runs `tm work run mylane PROJ-1` headless in the foreground against
    /// `memory`, returning the result and the run store it used.
    fn run_with_memory_config(
        memory: crate::config::MemoryConfig,
        pressure: &dyn Fn() -> crate::runs::footprint::MemoryPressure,
        seed: &dyn Fn(&RunStore),
    ) -> (
        Result<bool, WorkCliError>,
        Vec<crate::runs::RunSummary>,
        String,
    ) {
        run_with_admission(
            memory,
            pressure,
            seed,
            crate::work::admission::UsageGateMode::Warn,
        )
    }

    fn run_with_admission(
        memory: crate::config::MemoryConfig,
        pressure: &dyn Fn() -> crate::runs::footprint::MemoryPressure,
        seed: &dyn Fn(&RunStore),
        usage_gate: crate::work::admission::UsageGateMode,
    ) -> (
        Result<bool, WorkCliError>,
        Vec<crate::runs::RunSummary>,
        String,
    ) {
        let (result, runs, out, _) = run_with_routing(
            memory,
            pressure,
            seed,
            usage_gate,
            Vec::new(),
            &crate::config::UsageConfig::default(),
        );
        (result, runs, out)
    }

    /// [`run_with_admission`] with `fallback_runners` after claude and
    /// `usage`, also returning the programs spawned.
    fn run_with_routing(
        memory: crate::config::MemoryConfig,
        pressure: &dyn Fn() -> crate::runs::footprint::MemoryPressure,
        seed: &dyn Fn(&RunStore),
        usage_gate: crate::work::admission::UsageGateMode,
        fallback_runners: Vec<&dyn AgentRunner>,
        usage: &crate::config::UsageConfig,
    ) -> (
        Result<bool, WorkCliError>,
        Vec<crate::runs::RunSummary>,
        String,
        Vec<String>,
    ) {
        let launched = run_with_ready_gate(
            memory,
            pressure,
            seed,
            usage_gate,
            fallback_runners,
            usage,
            None,
            Some("PROJ-1"),
        );
        (
            launched.result,
            launched.runs,
            launched.out,
            launched.programs,
        )
    }

    /// What [`run_with_ready_gate`] observed.
    struct Launched {
        result: Result<bool, WorkCliError>,
        runs: Vec<crate::runs::RunSummary>,
        out: String,
        programs: Vec<String>,
        provisioned: usize,
    }

    /// [`run_with_routing`] with a `ready_gate` and the request's `ticket`,
    /// also counting the worktrees provisioned.
    #[allow(clippy::too_many_arguments)]
    fn run_with_ready_gate(
        memory: crate::config::MemoryConfig,
        pressure: &dyn Fn() -> crate::runs::footprint::MemoryPressure,
        seed: &dyn Fn(&RunStore),
        usage_gate: crate::work::admission::UsageGateMode,
        fallback_runners: Vec<&dyn AgentRunner>,
        usage: &crate::config::UsageConfig,
        ready_gate: Option<&ReadyGate<'_>>,
        ticket: Option<&str>,
    ) -> Launched {
        let (tmp, home, repo_root, prompt_path) = run_setup();
        // A routed run reads the routed runner's own default lane prompt.
        let opencode_prompt = home.join(".config/opencode/prompts/mylane.md");
        std::fs::create_dir_all(opencode_prompt.parent().unwrap()).unwrap();
        std::fs::copy(&prompt_path, &opencode_prompt).unwrap();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            memory,
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        seed(&run_store);
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            inherit_epic_blockers: true,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,
            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners,
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: pressure,
            usage,
            usage_prober: &NoUsageProbe,
            usage_gate,
            ready_gate,
        };
        let request = RunLaneRequest {
            ticket: ticket.map(str::to_string),
            ..Default::default()
        };
        let mut out = Vec::new();

        let result = run(
            &ctx,
            &deps,
            "mylane",
            request,
            Dispatch::HeadlessForeground,
            &mut out,
        );
        let programs = spawner
            .recorded
            .lock()
            .unwrap()
            .iter()
            .map(|spawn| spawn.program.clone())
            .collect();
        Launched {
            result,
            runs: run_store.list_runs().unwrap(),
            out: String::from_utf8(out).unwrap(),
            programs,
            provisioned: git.provision_worktree_calls().len(),
        }
    }

    fn one_gig_budget() -> crate::config::MemoryConfig {
        crate::config::MemoryConfig {
            budget_bytes: Some(crate::runs::footprint::GIB),
            ..Default::default()
        }
    }

    #[test]
    fn run_refuses_an_over_budget_lane_before_creating_a_run_row() {
        let (result, runs, _) = run_with_memory_config(one_gig_budget(), &normal_pressure, &|_| {});

        let err = result.expect_err("a 2 GB default estimate exceeds a 1 GB budget");
        assert!(
            matches!(
                err,
                WorkCliError::MemoryAdmission(
                    crate::work::admission::AdmissionRefusal::OverBudget(_)
                )
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("budget 1.0 GB"), "{err}");
        assert!(runs.is_empty(), "no run row may be left behind: {runs:?}");
    }

    #[test]
    fn run_refuses_a_lane_under_memory_pressure() {
        let budget = crate::config::MemoryConfig {
            budget_bytes: Some(1000 * crate::runs::footprint::GIB),
            ..Default::default()
        };
        let (result, runs, _) = run_with_memory_config(
            budget,
            &|| crate::runs::footprint::MemoryPressure::Critical,
            &|_| {},
        );

        let err = result.expect_err("critical pressure refuses any launch");
        assert!(
            err.to_string().contains("critical memory pressure"),
            "{err}"
        );
        assert!(runs.is_empty());
    }

    #[test]
    fn run_warns_about_an_exhausted_usage_window_but_still_launches() {
        let (result, runs, out) = run_with_memory_config(
            crate::config::MemoryConfig::default(),
            &normal_pressure,
            &|store| store.set_agent_exhausted_until("claude", i64::MAX).unwrap(),
        );

        assert!(result.unwrap(), "a manual run only warns");
        assert_eq!(runs.len(), 1);
        assert!(
            out.contains("warning: not launching: claude usage window exhausted"),
            "{out}"
        );
        assert!(out.contains("(launching anyway)"), "{out}");
    }

    #[test]
    fn an_enforced_usage_gate_refuses_before_creating_a_run_row() {
        let (result, runs, _) = run_with_admission(
            crate::config::MemoryConfig::default(),
            &normal_pressure,
            &|store| store.set_agent_exhausted_until("claude", i64::MAX).unwrap(),
            crate::work::admission::UsageGateMode::Enforce,
        );

        let err = result.expect_err("an unattended run is refused");
        assert!(
            matches!(
                err,
                WorkCliError::UsageAdmission(
                    crate::work::admission::UsageRefusal::Exhausted { .. }
                )
            ),
            "{err:?}"
        );
        assert!(runs.is_empty(), "no run row may be left behind: {runs:?}");
    }

    fn run_gated(gate: &dyn Fn(&str) -> Result<(), String>, ticket: Option<&str>) -> Launched {
        run_with_ready_gate(
            crate::config::MemoryConfig::default(),
            &normal_pressure,
            &|_| {},
            crate::work::admission::UsageGateMode::Enforce,
            Vec::new(),
            &crate::config::UsageConfig::default(),
            Some(gate),
            ticket,
        )
    }

    #[test]
    fn a_refusing_ready_gate_stops_the_launch_before_anything_is_created() {
        let launched = run_gated(
            &|_| Err("PROJ-1 needs audit (not audited)".to_string()),
            Some("PROJ-1"),
        );

        let err = launched.result.expect_err("a not-ready ticket is refused");
        assert!(
            matches!(
                &err,
                WorkCliError::NotReady { key, reason }
                    if key == "PROJ-1" && reason == "PROJ-1 needs audit (not audited)"
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("PROJ-1"), "{err}");
        assert!(err.to_string().contains("needs audit"), "{err}");
        assert!(launched.runs.is_empty(), "{:?}", launched.runs);
        assert!(launched.programs.is_empty(), "{:?}", launched.programs);
        assert_eq!(launched.provisioned, 0);
    }

    #[test]
    fn a_passing_ready_gate_launches_as_usual() {
        let seen = std::cell::RefCell::new(Vec::new());
        let launched = run_gated(
            &|key| {
                seen.borrow_mut().push(key.to_string());
                Ok(())
            },
            Some("PROJ-1"),
        );

        assert!(launched.result.is_ok(), "{:?}", launched.result);
        assert_eq!(launched.runs.len(), 1);
        assert_eq!(*seen.borrow(), vec!["PROJ-1".to_string()]);
    }

    #[test]
    fn a_ready_gate_without_a_ticket_refuses_and_never_runs() {
        let called = std::cell::Cell::new(false);
        let launched = run_gated(
            &|_| {
                called.set(true);
                Ok(())
            },
            None,
        );

        assert!(
            matches!(launched.result, Err(WorkCliError::UnattendedWithoutTicket)),
            "{:?}",
            launched.result
        );
        assert!(!called.get());
        assert!(launched.runs.is_empty());
    }

    fn claude_over_ceiling(store: &RunStore) {
        store
            .upsert_usage_snapshot(&crate::runs::UsageSnapshotRow {
                agent: "claude".to_string(),
                window: "five_hour".to_string(),
                utilization: 0.85,
                resets_at: i64::MAX,
                observed_at: i64::MAX - 1,
                source: "stream".to_string(),
                status: Some("allowed".to_string()),
            })
            .unwrap();
    }

    #[test]
    fn an_unattended_run_routes_past_an_over_ceiling_runner() {
        let (result, runs, _, programs) = run_with_routing(
            crate::config::MemoryConfig::default(),
            &normal_pressure,
            &claude_over_ceiling,
            crate::work::admission::UsageGateMode::Enforce,
            vec![&crate::agent::opencode::OpencodeRunner],
            &crate::config::UsageConfig::default(),
        );

        result.expect("opencode admits the lane");
        assert_eq!(runs.len(), 1);
        assert_eq!(programs, vec!["opencode"]);
    }

    #[test]
    fn an_unattended_run_every_runner_refuses_names_each_reason() {
        let mut usage = crate::config::UsageConfig::default();
        usage.opencode.token_budget = Some(crate::config::TokenBudget {
            tokens: 0,
            window_secs: 3600,
        });
        let (result, runs, _, programs) = run_with_routing(
            crate::config::MemoryConfig::default(),
            &normal_pressure,
            &claude_over_ceiling,
            crate::work::admission::UsageGateMode::Enforce,
            vec![&crate::agent::opencode::OpencodeRunner],
            &usage,
        );

        let err = result.expect_err("every runner refuses");
        assert!(matches!(err, WorkCliError::RouteAdmission(_)), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("claude 5h usage at 85%"), "{message}");
        assert!(message.contains("opencode used 0 tokens"), "{message}");
        assert!(runs.is_empty());
        assert!(programs.is_empty());
    }

    #[test]
    fn a_manual_run_does_not_route_past_an_over_ceiling_runner() {
        let (result, _, out, programs) = run_with_routing(
            crate::config::MemoryConfig::default(),
            &normal_pressure,
            &claude_over_ceiling,
            crate::work::admission::UsageGateMode::Warn,
            vec![&crate::agent::opencode::OpencodeRunner],
            &crate::config::UsageConfig::default(),
        );

        assert!(result.unwrap());
        assert_eq!(programs, vec!["claude"]);
        assert!(out.contains("(launching anyway)"), "{out}");
    }

    #[test]
    fn run_launches_as_before_with_no_memory_budget() {
        let (result, runs, _) = run_with_memory_config(
            crate::config::MemoryConfig::default(),
            &|| crate::runs::footprint::MemoryPressure::Critical,
            &|_| {},
        );

        assert!(result.unwrap());
        assert_eq!(runs.len(), 1);
    }

    #[test]
    fn run_interactive_hosts_claude_in_the_tickets_tmux_session() {
        let (tmp, home, repo_root, _prompt_path) = run_setup();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            inherit_epic_blockers: true,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: &normal_pressure,
            usage: &crate::config::UsageConfig::default(),
            usage_prober: &NoUsageProbe,
            usage_gate: crate::work::admission::UsageGateMode::Warn,
            ready_gate: None,
        };
        let request = RunLaneRequest {
            ticket: Some("PROJ-1".to_string()),
            ..Default::default()
        };
        let mut out = Vec::new();

        let succeeded = run(
            &ctx,
            &deps,
            "mylane",
            request,
            Dispatch::Interactive,
            &mut out,
        )
        .unwrap();

        assert!(succeeded);
        // Neither of the headless mechanisms is involved: no supervisor is
        // re-exec'd and no `claude` process is spawned by this process.
        assert!(detach.recorded.lock().unwrap().is_empty());
        assert!(spawner.recorded.lock().unwrap().is_empty());

        let (window_name, env, command) = tmux
            .calls()
            .iter()
            .find_map(|call| match call {
                TmuxCall::NewSessionWithCommand {
                    name,
                    window_name,
                    env,
                    command,
                    ..
                } => {
                    assert_eq!(name, "tm-proj-proj-1");
                    Some((window_name.clone(), env.clone(), command.clone()))
                }
                _ => None,
            })
            .expect("a work window was launched");
        assert_eq!(window_name, "work");

        let run_row = run_store
            .latest_run_for_ticket_kind(None, "PROJ-1", Some("lane"))
            .unwrap()
            .unwrap();
        assert_eq!(
            env,
            vec![("TSKMSTR_SESSION_RUN_ID".to_string(), run_row.id.to_string())],
            "the SessionEnd hook is the only thing that will finish this run, \
             and TSKMSTR_RUN_ID would gate it off"
        );
        assert_eq!(run_row.pid, None);
        // The hosting session is stamped on the row so the reaper can treat
        // a killed session as proof of death (GitHub issue #26).
        assert_eq!(run_row.tmux_session, Some("tm-proj-proj-1".to_string()));
        // The launch records how to resume it, so an idle run can be
        // hibernated and woken (GitHub issue #64).
        let record = crate::work::hibernate::launch_record(&run_store, run_row.id)
            .unwrap()
            .expect("an interactive launch records a resume recipe");
        assert_eq!(record.window, "work");
        assert_eq!(record.resume.resume_flag, "--resume");
        assert!(record.resume.args.iter().any(|arg| arg == "--settings"));

        // The prompt reaches `claude` through a file, not through the
        // command string tmux hands to `$SHELL -c`.
        assert!(command.contains("$(cat "));
        assert!(!command.contains("Do the lane thing"));
        let prompt_path = tmp
            .path()
            .join("home/.local/state/tskmstr/work/proj-1-20260806-090503.prompt.md");
        let prompt = std::fs::read_to_string(&prompt_path).unwrap();
        assert!(prompt.contains("tm runs register --kind lane PROJ-1"));
        assert!(prompt.contains("Do the lane thing."));

        let printed = out_string(&out);
        assert!(printed.contains("window    tm-proj-proj-1:work"));
        assert!(printed.contains("attach:   tmux attach -t tm-proj-proj-1"));
    }

    /// An unattended interactive `tm work run` with `detach` as its
    /// spawner: the temp dir, the run store, whether it succeeded and what
    /// it printed.
    fn unattended_interactive_run(
        detach: &dyn crate::work::detach::DetachSpawner,
    ) -> (TempDir, RunStore, bool, String) {
        let (tmp, home, repo_root, _prompt_path) = run_setup();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: &normal_pressure,
            usage: &crate::config::UsageConfig::default(),
            usage_prober: &NoUsageProbe,
            usage_gate: crate::work::admission::UsageGateMode::Enforce,
            ready_gate: None,
            inherit_epic_blockers: true,
        };
        let request = RunLaneRequest {
            ticket: Some("PROJ-1".to_string()),
            done_signal: true,
            ..Default::default()
        };
        let mut out = Vec::new();

        let succeeded = run(
            &ctx,
            &deps,
            "mylane",
            request,
            Dispatch::Interactive,
            &mut out,
        )
        .unwrap();

        assert!(
            spawner.recorded.lock().unwrap().is_empty(),
            "the agent runs in the window, not headless"
        );
        (tmp, run_store, succeeded, out_string(&out))
    }

    #[test]
    fn run_interactive_with_done_signal_spawns_the_lane_awaiter() {
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let (tmp, run_store, succeeded, printed) = unattended_interactive_run(&detach);
        let run_db_path = tmp.path().join("runs.db");

        assert!(succeeded);
        let state_dir = tmp.path().join("home/.local/state/tskmstr/work");
        let state_path = state_dir.join("proj-1-20260806-090503.await.json");
        let recorded = detach.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1, "exactly one awaiter");
        assert_eq!(recorded[0].program, current_exe);
        assert_eq!(
            recorded[0].argv,
            crate::work::detach::await_lane_argv(&state_path)
        );

        let marker = state_dir.join("proj-1-20260806-090503.done");
        let raw = std::fs::read_to_string(&state_path).unwrap();
        let state: SupervisorState = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            state.prepared.done_marker.as_deref(),
            Some(marker.as_path())
        );
        assert_eq!(state.run_db_path, run_db_path);

        let run_row = run_store.run_by_id(state.prepared.run_id).unwrap().unwrap();
        assert_eq!(run_row.status, RunStatus::Running);
        assert_eq!(
            run_row.log_path.as_deref(),
            Some(recorded[0].log_path.to_string_lossy()).as_deref()
        );
        let pids: Vec<_> = run_store
            .events_for_run(run_row.id)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == crate::work::lane_await::LANE_AWAIT_PID_EVENT)
            .map(|event| event.detail)
            .collect();
        assert_eq!(pids, vec![Some("9999".to_string())]);

        assert!(
            printed.contains(&format!("awaiting  {}", marker.display())),
            "{printed}"
        );
        assert!(printed.contains("window    tm-proj-proj-1:work"));
    }

    /// A [`crate::work::detach::DetachSpawner`] whose every spawn fails.
    struct FailingDetach;

    impl crate::work::detach::DetachSpawner for FailingDetach {
        fn spawn_detached(
            &self,
            _program: &Path,
            _argv: &[String],
            _working_dir: &Path,
            _log_path: &Path,
        ) -> Result<u32, crate::work::detach::DetachError> {
            Err(crate::work::detach::DetachError::Spawn {
                program: "tm".to_string(),
                message: "fork failed".to_string(),
            })
        }
    }

    /// The agent is already working in its window when the awaiter spawn
    /// fails, so the launch still succeeds, and the state file is left for
    /// the dispatcher's tick to restart the awaiter from.
    #[test]
    fn a_failed_awaiter_spawn_is_reported_and_leaves_the_state_file() {
        let (tmp, run_store, succeeded, printed) = unattended_interactive_run(&FailingDetach);

        assert!(succeeded);
        assert!(
            printed.contains("awaiter   not started") && printed.contains("fork failed"),
            "{printed}"
        );
        let state_path = tmp
            .path()
            .join("home/.local/state/tskmstr/work/proj-1-20260806-090503.await.json");
        assert!(state_path.exists());
        let run_row = &run_store.all_runs().unwrap()[0];
        assert_eq!(run_row.status, RunStatus::Running);
    }

    #[test]
    fn run_interactive_refuses_a_second_live_work_window_before_provisioning() {
        let (tmp, home, repo_root, _prompt_path) = run_setup();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_list_windows(Ok(vec![TmuxWindow {
            session: "tm-proj-proj-1".to_string(),
            name: "work".to_string(),
            dead: false,
        }]));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            inherit_epic_blockers: true,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: &normal_pressure,
            usage: &crate::config::UsageConfig::default(),
            usage_prober: &NoUsageProbe,
            usage_gate: crate::work::admission::UsageGateMode::Warn,
            ready_gate: None,
        };
        let request = RunLaneRequest {
            ticket: Some("PROJ-1".to_string()),
            ..Default::default()
        };
        let mut out = Vec::new();

        let err = run(
            &ctx,
            &deps,
            "mylane",
            request,
            Dispatch::Interactive,
            &mut out,
        )
        .unwrap_err();

        assert!(matches!(err, WorkCliError::Interactive(_)));
        // The refusal comes before anything is provisioned: no run row, no
        // branch cut, no worktree.
        assert!(run_store.list_runs().unwrap().is_empty());
        assert!(git.switch_new_branch_calls().is_empty());
        assert!(git.provision_worktree_calls().is_empty());
    }

    #[test]
    fn run_detached_spawns_a_supervisor_and_returns_without_running_claude() {
        let (tmp, home, repo_root, _prompt_path) = run_setup();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            inherit_epic_blockers: true,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: &normal_pressure,
            usage: &crate::config::UsageConfig::default(),
            usage_prober: &NoUsageProbe,
            usage_gate: crate::work::admission::UsageGateMode::Warn,
            ready_gate: None,
        };
        let mut out = Vec::new();

        let succeeded = run(
            &ctx,
            &deps,
            "mylane",
            RunLaneRequest::default(),
            Dispatch::Headless,
            &mut out,
        )
        .unwrap();

        assert!(succeeded);

        // The supervisor path never spawns `claude` itself — that's the
        // re-exec'd supervisor's job.
        assert!(spawner.recorded.lock().unwrap().is_empty());

        let recorded = detach.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].program, current_exe);
        assert_eq!(recorded[0].argv[0], "work");
        assert_eq!(recorded[0].argv[1], "__supervise");
        assert_eq!(recorded[0].argv[2], "--state-file");
        let state_path = PathBuf::from(&recorded[0].argv[3]);
        assert!(state_path.exists());

        // A run row was started (with no pid yet — the supervisor records
        // its own).
        let runs = run_store.list_runs().unwrap();
        assert_eq!(runs.len(), 1);
        let run_row = run_store.run_by_id(runs[0].id).unwrap().unwrap();
        assert_eq!(run_row.pid, None);
        assert_eq!(run_row.status, RunStatus::Running);
        assert_eq!(
            run_row.log_path.as_deref(),
            Some(recorded[0].log_path.to_string_lossy()).as_deref()
        );

        let printed = out_string(&out);
        assert!(printed.contains("started   mylane"));
        assert!(printed.contains("worktree "));
        assert!(printed.contains("log       "));
        assert!(printed.contains("watch:    tm runs watch"));
        assert!(printed.contains("follow:   tail -f"));

        // The written state file round-trips into a valid SupervisorState
        // pointing at the same run.
        let raw = std::fs::read_to_string(&state_path).unwrap();
        let state: SupervisorState = serde_json::from_str(&raw).unwrap();
        assert_eq!(state.prepared.run_id, run_row.id);
        assert_eq!(state.run_db_path, run_db_path);
    }

    /// A minimal Jira issue fixture carrying a single `Blocks`-type
    /// blocker, mirroring `work::run`'s own private `issue`/`blocks_link`
    /// test helpers (not reusable across modules, so duplicated here).
    fn blocked_issue(blocker_key: &str) -> crate::ticketing::types::Issue {
        use crate::ticketing::types::{
            IssueFields, IssueLink, IssueLinkType, LinkedIssue, LinkedIssueFields, Status,
            StatusCategory,
        };
        crate::ticketing::types::Issue {
            key: "ABC-123".to_string(),
            fields: IssueFields {
                summary: "Depends on a blocker".to_string(),
                status: Status {
                    name: "To Do".to_string(),
                    status_category: StatusCategory {
                        key: "new".to_string(),
                    },
                },
                description: None,
                assignee: None,
                issue_links: vec![IssueLink {
                    id: format!("link-{blocker_key}"),
                    link_type: IssueLinkType {
                        name: "Blocks".to_string(),
                        inward: "is blocked by".to_string(),
                        outward: "blocks".to_string(),
                    },
                    inward_issue: Some(LinkedIssue {
                        key: blocker_key.to_string(),
                        fields: LinkedIssueFields {
                            summary: "blocker".to_string(),
                            status: Status {
                                name: "In Progress".to_string(),
                                status_category: StatusCategory {
                                    key: "new".to_string(),
                                },
                            },
                        },
                    }),
                    outward_issue: None,
                }],
                parent: None,
                labels: Vec::new(),
                issue_type: None,
            },
        }
    }

    #[test]
    fn run_detached_writes_a_pre_run_blocker_warning_to_the_run_log_file() {
        // The incident this closes: the stacking warning is computed by
        // `prepare_run_lane`, before this function even knows the log
        // path, and previously only ever reached `out` — never the log
        // file `tail -f`/`tm runs logs` actually reads. This exercises the
        // whole `cli::work::run` → `prepare_run_lane` → `run_log_path` path
        // the way a real detached `tm work run` invocation would.
        use crate::jira::fake::FakeJiraClient;

        let (tmp, home, repo_root, _prompt_path) = run_setup();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let jira = FakeJiraClient::new().with_issue("ABC-123", blocked_issue("ABC-1"));
        let gh = FakeGhCli::new().with_pr_list_all(Err(crate::github::gh_cli::GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(1),
            stderr: "not authenticated".to_string(),
        }));
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            inherit_epic_blockers: true,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: Some(&jira),
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: &normal_pressure,
            usage: &crate::config::UsageConfig::default(),
            usage_prober: &NoUsageProbe,
            usage_gate: crate::work::admission::UsageGateMode::Warn,
            ready_gate: None,
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        run(&ctx, &deps, "mylane", request, Dispatch::Headless, &mut out).unwrap();

        let recorded = detach.recorded.lock().unwrap();
        let log_path = recorded[0].log_path.clone();
        drop(recorded);

        let log_contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            log_contents.contains("warning: could not resolve PRs for blockers of ABC-123"),
            "expected the blocker warning already in the log file \
             DetachSpawner::spawn_detached is about to redirect the \
             supervisor's stdio into, got: {log_contents:?}"
        );

        // The run row's own recorded log_path must be the exact same file.
        let runs = run_store.list_runs().unwrap();
        let run_row = run_store.run_by_id(runs[0].id).unwrap().unwrap();
        assert_eq!(
            run_row.log_path.as_deref(),
            Some(log_path.to_string_lossy()).as_deref()
        );
    }

    #[test]
    fn run_detached_prints_resume_line_only_when_a_ticket_was_given() {
        let (tmp, home, repo_root, _prompt_path) = run_setup();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            inherit_epic_blockers: true,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: &normal_pressure,
            usage: &crate::config::UsageConfig::default(),
            usage_prober: &NoUsageProbe,
            usage_gate: crate::work::admission::UsageGateMode::Warn,
            ready_gate: None,
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        run(&ctx, &deps, "mylane", request, Dispatch::Headless, &mut out).unwrap();

        let printed = out_string(&out);
        assert!(printed.contains("resume:   tm runs resume ABC-123"));
    }

    /// Issue #2 phase 4: a headless run gets a window in the ticket's session
    /// too, but a *viewer* — `tm runs logs <id> --follow` — never the run's
    /// own process. See `crate::work::viewer`'s module docs.
    #[test]
    fn run_headless_gets_a_viewer_window_that_does_not_own_the_run() {
        let (tmp, home, repo_root, _prompt_path) = run_setup();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            inherit_epic_blockers: true,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: &normal_pressure,
            usage: &crate::config::UsageConfig::default(),
            usage_prober: &NoUsageProbe,
            usage_gate: crate::work::admission::UsageGateMode::Warn,
            ready_gate: None,
        };
        let request = RunLaneRequest {
            ticket: Some("PROJ-1".to_string()),
            ..Default::default()
        };
        let mut out = Vec::new();

        run(&ctx, &deps, "mylane", request, Dispatch::Headless, &mut out).unwrap();

        // The supervisor is still what runs `claude`; the window is extra.
        assert_eq!(detach.recorded.lock().unwrap().len(), 1);

        let run_row = run_store
            .latest_run_for_ticket_kind(None, "PROJ-1", Some("lane"))
            .unwrap()
            .unwrap();
        let (window_name, env, command) = tmux
            .calls()
            .iter()
            .find_map(|call| match call {
                TmuxCall::NewSessionWithCommand {
                    name,
                    window_name,
                    env,
                    command,
                    ..
                } => {
                    assert_eq!(name, "tm-proj-proj-1");
                    Some((window_name.clone(), env.clone(), command.clone()))
                }
                _ => None,
            })
            .expect("a viewer window was launched");

        assert_eq!(window_name, "work");
        assert_eq!(
            command,
            format!(
                "'/usr/local/bin/tm' runs logs {} --follow --transcript",
                run_row.id
            ),
            "the window must follow the log, not host claude"
        );
        assert!(
            !command.contains("claude"),
            "binding the supervisor's claude to a tmux window would make \
             kill-session destructive: {command}"
        );
        assert!(
            env.is_empty(),
            "a viewer owns no run and adopts no row: {env:?}"
        );

        let printed = out_string(&out);
        assert!(
            printed.contains("window    tm-proj-proj-1:work (log viewer)"),
            "{printed}"
        );
        // The log line stays: the file, not the window, is the archive.
        assert!(printed.contains("log       "), "{printed}");
    }

    /// A headless run's viewer is a courtesy over a run that is already
    /// going. Refusing to launch one when the action is already live still
    /// has to happen *before* provisioning, exactly like the interactive
    /// path, or the refusal leaves a worktree and a run row behind.
    #[test]
    fn run_headless_refuses_a_second_live_work_window_before_provisioning() {
        let (tmp, home, repo_root, _prompt_path) = run_setup();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new().with_list_windows(Ok(vec![TmuxWindow {
            session: "tm-proj-proj-1".to_string(),
            name: "work".to_string(),
            dead: false,
        }]));
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            inherit_epic_blockers: true,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: &normal_pressure,
            usage: &crate::config::UsageConfig::default(),
            usage_prober: &NoUsageProbe,
            usage_gate: crate::work::admission::UsageGateMode::Warn,
            ready_gate: None,
        };
        let request = RunLaneRequest {
            ticket: Some("PROJ-1".to_string()),
            ..Default::default()
        };
        let mut out = Vec::new();

        let err = run(&ctx, &deps, "mylane", request, Dispatch::Headless, &mut out).unwrap_err();

        assert!(matches!(
            err,
            WorkCliError::Interactive(InteractiveLaunchError::AlreadyRunning { .. })
        ));
        assert!(run_store.list_runs().unwrap().is_empty());
        assert!(detach.recorded.lock().unwrap().is_empty());
    }

    #[test]
    fn run_detached_errors_before_any_supervisor_spawn_when_prompt_file_missing() {
        let (tmp, home, repo_root, prompt_path) = run_setup();
        std::fs::remove_file(&prompt_path).unwrap();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        let git = FakeGitOps::new();
        let tmux = FakeTmuxOps::new();
        let ctx = WorkContext {
            git: &git,
            tmux: &tmux,
            config: &config,
            home: &home,
        };

        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let detach = FakeDetachSpawner::new(9999);
        let current_exe = PathBuf::from("/usr/local/bin/tm");
        let run_db_path = tmp.path().join("runs.db");
        let deps = RunDeps {
            inherit_epic_blockers: true,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
            memory_pressure: &normal_pressure,
            usage: &crate::config::UsageConfig::default(),
            usage_prober: &NoUsageProbe,
            usage_gate: crate::work::admission::UsageGateMode::Warn,
            ready_gate: None,
        };
        let mut out = Vec::new();

        let err = run(
            &ctx,
            &deps,
            "mylane",
            RunLaneRequest::default(),
            Dispatch::Headless,
            &mut out,
        )
        .unwrap_err();

        assert!(matches!(
            err,
            WorkCliError::Run(RunLaneError::PromptFileMissing(_))
        ));
        assert!(detach.recorded.lock().unwrap().is_empty());
        assert_eq!(run_store.list_runs().unwrap().len(), 0);
    }

    #[test]
    fn supervise_records_its_own_pid_and_completes_the_run() {
        let (tmp, home, repo_root, _prompt_path) = run_setup();
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "mylane".to_string(),
            lane_config_for_run(&repo_root.to_string_lossy()),
        );
        let config = WorkConfig {
            worktree_root: Some(tmp.path().join("Worktrees").to_string_lossy().into_owned()),
            ..config_with_lanes(lanes)
        };

        // Prepare a run row exactly the way the detached `run` path would,
        // with no pid yet.
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let prepare_spawner = FakeProcessSpawner::success(canned_claude_json());
        let run_deps = crate::work::run::RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &prepare_spawner,
            run_store: &run_store,
            clock: &clock,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = crate::work::run::RunLanePaths {
            home: home.clone(),
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut prepare_out = Vec::new();
        let prepared = crate::work::run::prepare_run_lane(
            &run_deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut prepare_out,
        )
        .unwrap();

        let state = SupervisorState {
            prepared,
            run_db_path: tmp.path().join("runs.db"),
        };

        let supervisor_spawner = FakeProcessSpawner::success(canned_claude_json());
        let mut out = Vec::new();

        let succeeded = supervise(
            &supervisor_spawner,
            &gh,
            &run_store,
            None,
            &state,
            &ClaudeRunner,
            None,
            None,
            &mut out,
        )
        .unwrap();

        assert!(succeeded);
        let run_row = run_store.run_by_id(state.prepared.run_id).unwrap().unwrap();
        assert_eq!(run_row.pid, Some(std::process::id()));
        assert_eq!(run_row.status, RunStatus::Done);

        let printed = out_string(&out);
        assert!(printed.contains("session   sess-1"));
    }
}
