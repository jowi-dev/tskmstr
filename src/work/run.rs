//! `tm work run --fg`: the foreground lane-run core, ported from devtools'
//! `~/devtools/work.ml`'s `run_lane` (the `opts.fg` branch, lines ~519-566).
//!
//! [`run_lane_fg`] is the single entry point: it takes every dependency as
//! an injected trait object ([`GitOps`], [`GhCli`], [`ProcessSpawner`],
//! [`RunStore`], [`Clock`]) plus a [`WorkConfig`] and a `Write` sink, so it's
//! callable from `tm work run` (see `src/cli/work.rs`) and, per
//! `docs/plans/runner-port.md`'s destination note, later from a TUI —
//! neither layer needs to duplicate this sequencing.
//!
//! This module itself never touches tmux, in any mode. Issue #2 phase 3
//! makes an interactive run tmux-hosted, but the window is
//! `crate::work::interactive`'s job and the CLI layer's to sequence —
//! everything here stays a pure resolve-provision-prepare pipeline over
//! injected seams. What this module contributes to a tmux-hosted run is the
//! `PreparedRun`, including a `RunMode::Interactive` invocation.
//!
//! # The ported `--fg` sequence
//!
//! 1. Resolve the lane's config entry (`repo`, `prompt_file`, `base_branch`,
//!    `model`, `max_turns`, `permission_mode`), falling back to
//!    `work`-level defaults. Unlike `new`/`remove` (which fall back to
//!    resolving the repo from `cwd`), a lane run always requires a
//!    configured lane — `run_lane` has no cwd-based repo-resolution path,
//!    and there is no `cwd` to fall back to (this is the specific case
//!    `docs/plans/runner-port.md` §2 requires the `repo` field for).
//! 2. Resolve the prompt file: `--prompt` override, else the lane's
//!    `prompt_file` (relative to the lane's repo root), else
//!    `~/.claude/prompts/<lane>.md` (`work.ml`'s default). Error before
//!    spawning anything if it doesn't exist.
//! 3. Derive `wt_name` (worktree/branch-prefix name): the lowercased ticket
//!    if one was given, else the lane name (`run_lane`'s `wt_name`).
//! 4. Provision the worktree if `wt_path` doesn't exist yet, cutting
//!    `wt_name` as the initial branch from the resolved base. If
//!    `<repo_root>/.env.local` exists, [`GitOps::provision_worktree`]
//!    symlinks it into the new worktree and this prints `work.ml`'s
//!    "Linked .env.local from main repo" message. Directories listed in
//!    `[work] copy_dirs` are then copied from the main checkout (see
//!    [`crate::work::copy_dirs`]).
//! 5. Fetch `origin` in the worktree ([`GitOps::fetch_origin`]), so the base
//!    ref this run's branch is about to be cut from (step 6) is current —
//!    `work.ml` does this immediately after provisioning-if-missing, before
//!    the dirty check. `work.ml` ignores this call's exit status entirely
//!    (`let _ = Sys.command ...`); this port surfaces the error but only
//!    warns and continues, since an offline fetch failure shouldn't sink an
//!    otherwise-viable run. Then error if the worktree is dirty (a previous
//!    run may have left work behind) — `work.ml`'s `git status --porcelain`
//!    guard.
//! 6. Resolve the branch owner (see [`resolve_branch_owner`]) and cut this
//!    run's fresh branch off the resolved base (`GitOps::switch_new_branch`,
//!    always `--no-track`). The branch name is `<owner>/<wt_name>-<slug>`
//!    when a ticket summary is available from the configured backend's
//!    ticket provider (see [`resolve_ticket_slug`] and
//!    [`naming::branch_name_with_slug`]), falling back to the original
//!    `<owner>/<wt_name>-<timestamp>` (`naming::branch_name`]) whenever it
//!    isn't — no ticket, no ticket-provider dependency, a failed lookup, or
//!    an empty summary all land on the fallback, silently, since a
//!    ticket-provider hiccup must never fail a run. Either
//!    way, the candidate branch name is resolved against
//!    [`naming::resolve_branch_collision`] first, since (unlike the
//!    timestamp) a slug does not guarantee uniqueness across re-runs.
//! 7. Read the prompt file and append `"\n\nWork ticket: <ticket>."` when a
//!    ticket was given.
//! 8. Deploy the configured runner's telemetry
//!    ([`crate::agent::AgentRunner::deploy_telemetry`]), which for `claude`
//!    writes the generated `--settings` JSON to
//!    `hooks_deploy_dir/settings.json`.
//! 9. [`RunStore::start_run`] — ticket (falling back to the lane name when
//!    untracked by ticket), lane, worktree, branch, and the current
//!    process's pid (this *is* the driver process for `--fg`, unlike the
//!    detached path's separate supervisor).
//! 10. Build the agent invocation ([`crate::agent::AgentRunner::build_invocation`])
//!     with the new run id wired in as `TSKMSTR_RUN_ID`, and spawn it
//!     ([`crate::work::runner`]), stdout redirected to
//!     `state_dir/<wt_name>-<timestamp>.json`.
//! 11. Parse the result JSON ([`crate::agent::AgentRunner::parse_outcome`]).
//!     A non-zero exit status forces a failed outcome regardless of what
//!     the JSON says (mirrors `work.ml`'s `if status <> 0 then ... exit
//!     status`, which never gets as far as inspecting `is_error`).
//! 12. [`RunStore::finish_run`] with `Done`/`Failed`, the parsed
//!     session id/cost/turns, and the model-usage map re-serialized to JSON.
//! 13. Print the run summary (`work.ml`'s final `printf` block).

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::agent::routing::DEFAULT_EXHAUSTED_HOLD_SECS;
use crate::agent::{AgentError, AgentInvocation, AgentRunner, InvocationInputs, RunMode};
use crate::blocker_stacking::{self, BaseContainment, InFlight, StackDecision};
use crate::config::{BackendIdentity, BackendIdentityResolver, ConfigError, WorkConfig};
use crate::github::gh_cli::{GhCli, GhError};
use crate::runs::{FinishRun, RunStatus, RunStore, RunStoreError, StartRun};
use crate::ticketing::provider::TicketProvider;
use crate::work::git::{GitError, GitOps};
use crate::work::interactive::interactive_prompt;
use crate::work::naming::{self, expand_tilde};
use crate::work::runner::{ProcessSpawner, SpawnError, SpawnRequest};

/// Errors that can occur while running [`run_lane_fg`].
#[derive(Debug, Error)]
pub enum RunLaneError {
    /// `name` doesn't match any lane in `config.work.lanes`. A lane run,
    /// unlike `tm work new`/`remove`, has no cwd-based fallback (see the
    /// module doc's step 1).
    #[error("no configured lane named `{0}` (see [work.lanes] in config)")]
    UnknownLane(String),

    /// The resolved prompt file doesn't exist. Checked before any
    /// provisioning or spawning, mirroring `work.ml`'s up-front check.
    #[error("no prompt file at {}", .0.display())]
    PromptFileMissing(PathBuf),

    /// The worktree has uncommitted changes left over from a previous run.
    #[error("worktree {} is dirty — a previous run may have left work behind", .0.display())]
    WorktreeDirty(PathBuf),

    /// A `git` shell-out failed.
    #[error(transparent)]
    Git(#[from] GitError),

    /// A `gh` shell-out failed. Only surfaced for calls other than
    /// [`GhCli::current_user_login`], whose failures are tolerated (see
    /// [`resolve_branch_owner`]).
    #[error(transparent)]
    Gh(#[from] GhError),

    /// Telemetry deployment failed (see
    /// [`crate::agent::AgentRunner::deploy_telemetry`]).
    #[error(transparent)]
    Agent(#[from] AgentError),

    /// A run-state store operation failed.
    #[error(transparent)]
    RunStore(#[from] RunStoreError),

    /// Spawning or waiting on `claude` failed.
    #[error(transparent)]
    Spawn(#[from] SpawnError),

    /// A filesystem/output-write operation failed.
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    /// Serializing the generated hooks `--settings` JSON to disk failed.
    #[error("failed to serialize settings JSON: {0}")]
    SettingsJson(#[from] serde_json::Error),

    /// The repo's default base branch could not be derived and no
    /// `base_branch`/`--from` override was given.
    #[error(
        "could not resolve a base branch for `{0}` (no --from, lane base_branch, or origin/HEAD)"
    )]
    NoBaseBranch(String),

    /// The run's ticket has one unmerged blocker with no PR yet, but a live
    /// lane run is working that blocker (see [`resolve_blocker_stacking`]).
    /// Launching now would branch from the normal base and miss the
    /// blocker's work, so this refuses until the blocker's PR opens (then
    /// the run stacks on it) or merges. `--from` overrides.
    #[error(
        "{ticket} is blocked by {blocker}, which has a lane in flight (run #{run_id} ({status})) but no PR yet — retry once its PR opens, or pass --from <base> to override"
    )]
    BlockerInFlight {
        /// The ticket the run was requested for.
        ticket: String,
        /// The blocker being worked.
        blocker: String,
        /// The blocker's live lane run.
        run_id: i64,
        /// That run's status: `running`, `queued`, or `hibernated`.
        status: &'static str,
    },

    /// The run's ticket has two or more direct `Blocks` blockers (per the
    /// configured ticket provider) that are not yet merged (see
    /// [`resolve_blocker_stacking`]'s decision
    /// table). A run branch can only be stacked on one unmerged dependency
    /// at a time, so this refuses before any run row is created rather than
    /// guessing which blocker to build on.
    #[error(
        "{ticket} has {} unmerged blockers, can't stack a single run branch on more than one: {}",
        blockers.len(),
        blockers.join(", ")
    )]
    MultipleUnmergedBlockers {
        /// The ticket the run was requested for.
        ticket: String,
        /// One entry per unmerged blocker, formatted as `<KEY> (PR #N open)`
        /// or `<KEY> (no PR)`.
        blockers: Vec<String>,
    },

    /// The run's ticket sits under an epic that still waits on unfinished
    /// work (GitHub issue #178, see [`resolve_blocker_stacking`]). A run
    /// can't stack on a whole epic, so this refuses before any run row is
    /// created. `[ready] inherit_epic_blockers = false` turns the check off.
    #[error("{ticket} is not ready: its epic {epic} is still locked, blocked by {blockers}")]
    EpicLocked {
        /// The ticket the run was requested for.
        ticket: String,
        /// The ticket's parent epic.
        epic: String,
        /// The inherited blockers, `<KEY> (via epic <EPIC>)` each.
        blockers: String,
    },

    /// `request.ticket` was given as an empty (or all-whitespace) string.
    /// Lowercased, this becomes the worktree/branch-name component
    /// (`wt_name`), and `naming::worktree_path` silently collapses an empty
    /// component via `PathBuf::join`'s no-op-on-empty-string behavior,
    /// landing the "worktree" on the project's per-repo worktree directory
    /// itself rather than a real worktree path. Rejected here, before
    /// `naming::worktree_path` is ever called.
    #[error("--ticket cannot be empty (an empty ticket collapses the worktree path)")]
    EmptyWorktreeName,

    /// Belt-and-suspenders: the worktree path computed by
    /// `naming::worktree_path` did not land exactly one level below the
    /// project's worktree directory as
    /// [`naming::worktree_path_has_expected_parent`] expects. This should
    /// be unreachable given the [`RunLaneError::EmptyWorktreeName`] check
    /// above, but is checked independently right before any
    /// `git worktree add` — a bug in that earlier check must not leave this
    /// hazard uncaught.
    #[error(
        "refusing to provision worktree at {} — it does not sit one level below the expected worktree directory",
        .0.display()
    )]
    WorktreePathMismatch(PathBuf),

    /// A config error occurred while resolving a directory's backend
    /// identity (see [`crate::config::BackendIdentityResolver`]) — most
    /// likely the lane repo's own `.tskmstr.toml`/global config failed to
    /// merge.
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// The lane's repo resolves to a different backend identity than the
    /// invoking repo's — launching it would run a session whose cwd-driven
    /// backend resolution talks to the wrong ticket provider (or the right
    /// provider, wrong project). Checked before any prompt/worktree/run-row
    /// work, exactly like [`RunLaneError::UnknownLane`]. See GitHub issue #5
    /// phase 2: `docs/plans/issue-5-lane-backend-routing.md`.
    ///
    /// Boxed (see [`BackendMismatchInfo`]): this is by far the largest
    /// variant of `RunLaneError` (two [`BackendIdentity`]s and two
    /// [`PathBuf`]s), and clippy's `result_large_err` flags every `Result<_,
    /// RunLaneError>`-returning function in this module for the size every
    /// other, much smaller, variant would otherwise pay for.
    #[error("{0}")]
    BackendMismatch(Box<BackendMismatchInfo>),
}

/// Detail carried by [`RunLaneError::BackendMismatch`]; see that variant's
/// doc comment for why it's boxed.
#[derive(Debug)]
pub struct BackendMismatchInfo {
    /// Name of the lane that was refused.
    pub lane: String,
    /// The lane's configured (already `~`/relative-resolved) repo path.
    pub lane_repo: PathBuf,
    /// The invoking repo's own directory.
    pub current_repo: PathBuf,
    /// The lane repo's resolved backend identity.
    pub lane_backend: BackendIdentity,
    /// The invoking repo's resolved backend identity.
    pub current_backend: BackendIdentity,
}

impl std::fmt::Display for BackendMismatchInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "lane `{}` (repo {}) is backend-incompatible with the current repo ({}): \
             lane resolves to {}, current repo resolves to {}",
            self.lane,
            self.lane_repo.display(),
            self.current_repo.display(),
            self.lane_backend,
            self.current_backend,
        )
    }
}

/// A clock abstraction supplying "now" as already-broken-down local time
/// components, matching [`naming::format_timestamp`]'s inputs. No trait like
/// this existed before this module — [`naming`]'s doc comments anticipated
/// exactly this seam ("the caller resolves 'now' ... and supplies the
/// already-broken-down components"), so this follows the same trait+fake
/// pattern as [`GitOps`]/[`TmuxOps`](crate::work::tmux::TmuxOps)/
/// [`ProcessSpawner`] rather than reading the clock inline.
pub trait Clock {
    /// `(year, month, day, hour, min, sec)`, `month` 1-12, in local time.
    fn now_parts(&self) -> (i32, u32, u32, u32, u32, u32);

    /// Seconds since the Unix epoch, UTC — the "now" GH-54's fallback
    /// routing (`src/agent/routing.rs`'s `plan_attempts`) compares recorded
    /// `agent_windows.exhausted_until` timestamps against. Deliberately a
    /// separate method from [`Clock::now_parts`] (local-time components for
    /// filename timestamps) rather than a derived conversion of it, so
    /// [`SystemClock`] can answer with the real epoch directly instead of
    /// round-tripping through a broken-down local time and a timezone-aware
    /// reconstruction. Mirrors `crate::work::review_watch::Clock`'s
    /// same-shaped method, kept a separate trait there because that trait
    /// needs no broken-down local time at all — see its doc comment.
    fn now_unix_secs(&self) -> i64;
}

/// Production [`Clock`] backed by `libc::time`/`libc::localtime`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_parts(&self) -> (i32, u32, u32, u32, u32, u32) {
        // SAFETY: `time(NULL)` and `localtime` on a valid `time_t` pointer
        // are both side-effect-free with respect to Rust's aliasing rules;
        // `localtime` returns a pointer to a `libc`-owned static `tm`, which
        // is copied out (by value) before this function returns, so no
        // reference escapes.
        unsafe {
            let mut t: libc::time_t = 0;
            libc::time(&mut t);
            let tm_ptr = libc::localtime(&t);
            let tm = *tm_ptr;
            (
                tm.tm_year + 1900,
                (tm.tm_mon + 1) as u32,
                tm.tm_mday as u32,
                tm.tm_hour as u32,
                tm.tm_min as u32,
                tm.tm_sec as u32,
            )
        }
    }

    fn now_unix_secs(&self) -> i64 {
        // SAFETY: `time(NULL)` is side-effect-free with respect to Rust's
        // aliasing rules; `t` is a plain stack `time_t`.
        let mut t: libc::time_t = 0;
        unsafe {
            libc::time(&mut t);
        }
        t as i64
    }
}

/// A [`Clock`] test double returning a fixed, caller-supplied time.
#[derive(Debug, Clone, Copy)]
pub struct FakeClock(pub (i32, u32, u32, u32, u32, u32));

impl Clock for FakeClock {
    fn now_parts(&self) -> (i32, u32, u32, u32, u32, u32) {
        self.0
    }

    fn now_unix_secs(&self) -> i64 {
        let (year, month, day, hour, min, sec) = self.0;
        civil_to_unix(year, month, day, hour, min, sec)
    }
}

/// Converts a civil (Gregorian) date/time, treated as UTC, to seconds since
/// the Unix epoch — Howard Hinnant's `days_from_civil` algorithm
/// (<http://howardhinnant.github.io/date_algorithms.html>), valid across
/// the full `i32` year range including proleptic Gregorian dates. Used only
/// by [`FakeClock::now_unix_secs`]: a deterministic, pure conversion of its
/// fixed test components, not a claim that local time equals UTC ([`SystemClock`]
/// reads the real epoch directly instead — see its `now_unix_secs`).
fn civil_to_unix(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> i64 {
    let y = if month <= 2 {
        year as i64 - 1
    } else {
        year as i64
    };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = (month as i64 + 9) % 12; // [0, 11]
    let doy = (153 * mp + 2) / 5 + day as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    let days = era * 146097 + doe - 719468;
    days * 86400 + hour as i64 * 3600 + min as i64 * 60 + sec as i64
}

/// Dependencies [`run_lane_fg`] needs, gathered the same way
/// [`crate::cli::work::WorkContext`] gathers `GitOps`/`TmuxOps`: trait
/// objects the caller wires up once (real or fake), threaded through by
/// reference.
pub struct RunLaneDeps<'a> {
    /// Git operations (real or fake).
    pub git: &'a dyn GitOps,
    /// `gh` CLI operations (real or fake), used for branch-owner resolution.
    pub gh: &'a dyn GhCli,
    /// Process spawning (real or fake).
    pub spawner: &'a dyn ProcessSpawner,
    /// The run-state store `start_run`/`finish_run` are called against.
    pub run_store: &'a RunStore,
    /// "Now" source for the run's timestamp.
    pub clock: &'a dyn Clock,
    /// The ticket provider for `config.backend` (Jira or GitHub — see
    /// [`crate::ticketing::provider::TicketProvider`]), used to look up a
    /// run's ticket summary for the human-readable branch-name slug (step 6
    /// of this module's doc comment). `None` when no provider could be
    /// constructed/authenticated for this invocation — `tm work run` still
    /// works without ticket-backend access, it just falls back to the
    /// original timestamp-based branch name (see [`resolve_ticket_slug`]).
    /// Never treated as a hard requirement: `tm work run` has always worked
    /// without it, and this feature must not change that.
    pub ticket_provider: Option<&'a dyn TicketProvider>,
    /// The invoking repo's own directory (typically `cwd`), named in
    /// [`RunLaneError::BackendMismatch`]'s error message alongside the
    /// lane's repo.
    pub current_repo_dir: &'a Path,
    /// The invoking repo's resolved backend identity, compared against each
    /// launched lane's own resolved identity (see
    /// [`RunLaneError::BackendMismatch`]). See GitHub issue #5 phase 2:
    /// `docs/plans/issue-5-lane-backend-routing.md`.
    pub current_backend_identity: &'a BackendIdentity,
    /// Resolves a directory's backend identity — used to resolve the lane
    /// repo's own identity for the compatibility preflight. Behind a trait
    /// so tests can stay hermetic; see
    /// [`crate::config::FsBackendIdentityResolver`] for the real
    /// filesystem-backed implementation.
    pub backend_identity_resolver: &'a dyn BackendIdentityResolver,
    /// The AI coding agent this run's invocation is built for (Claude
    /// today; see [`crate::agent::AgentRunner`] and GitHub issue #17),
    /// selected by `config.agent` via `main.rs`'s `agent_runner_for`. In
    /// priority mode this is the *preferred* agent (`order[0]`), not
    /// necessarily the one that ends up driving the primary attempt — see
    /// [`fallback_runners`](Self::fallback_runners).
    pub runner: &'a dyn AgentRunner,
    /// The configured `status_on_run_start` workflow status (see
    /// [`crate::config::Config::status_on_run_start`]), or `None` when unset.
    /// When set and this run has a ticket, [`prepare_run_lane`] advisorily
    /// moves the ticket there around the moment its run row is created — the
    /// same best-effort stance as blocker stacking: a provider failure warns
    /// (on `out` and the durable run log) but never sinks the run, and a
    /// ticket already in the target status is a silent no-op. Uses
    /// [`RunLaneDeps::ticket_provider`]; absent that, the transition is
    /// skipped exactly like the branch-name slug lookup — with a warning
    /// when [`RunLaneDeps::ticket_provider_error`] says why.
    pub status_on_run_start: Option<&'a str>,
    /// The configured `status_on_pr` workflow status (see
    /// [`crate::config::Config::status_on_pr`]), or `None` when unset.
    /// [`prepare_run_lane`] carries it on [`PreparedRun::status_on_pr`] for
    /// a ticketed run, so [`run_agent_and_finish`] can advisorily apply it
    /// once the finished run turns out to have a PR — including one the
    /// agent opened with plain `gh pr create` rather than `tm pr create`
    /// (GitHub issue #92).
    pub status_on_pr: Option<&'a str>,
    /// Why [`RunLaneDeps::ticket_provider`] is `None`, when it is `None`
    /// because construction failed (no Jira token, a github backend with no
    /// repo, ...) rather than because no config was loaded at all. Only
    /// consulted when `status_on_run_start` is set and the run has a ticket:
    /// the skipped transition then warns with this reason (on `out` and the
    /// durable run log) instead of silently never firing (GitHub issue #93).
    /// Never fails the run.
    pub ticket_provider_error: Option<&'a str>,
    /// The rest of `config.agent_fallbacks`' priority order, resolved to
    /// live runners via `crate::agent::routing::runner_for`. Empty in
    /// single-runner mode and everywhere but the lane-run path (`tm work
    /// run`) — see GitHub issue #54,
    /// `docs/plans/gh-54-priority-routing.md`'s "Selection and in-run
    /// fallback" section. When non-empty, [`prepare_run_lane`] consults
    /// `crate::agent::routing::plan_attempts` over `[runner] +
    /// fallback_runners` to pick which agent actually drives the primary
    /// invocation (it may not be `runner`, if `runner`'s usage window is
    /// still open) and builds one extra invocation per remaining attempt,
    /// carried on [`PreparedRun::fallbacks`] for
    /// [`run_agent_and_finish`] to retry through on a rate-limit outcome.
    pub fallback_runners: Vec<&'a dyn AgentRunner>,
    /// The configured `[agent.<runner>]` models (see
    /// [`crate::config::Config::models`]), which every attempt's model
    /// resolution ends in (GitHub issue #143, [`crate::work::model`]).
    pub models: &'a crate::config::ModelsConfig,
    /// `[ready] inherit_epic_blockers`: whether a ticket under a locked epic
    /// refuses to run (GitHub issue #178, see [`resolve_blocker_stacking`]).
    pub inherit_epic_blockers: bool,
}

/// Already-resolved filesystem locations [`run_lane_fg`] needs, per
/// `docs/plans/runner-port.md` §1's renaming of `work.ml`'s
/// `~/.local/{state,share}/j-work` to tm's own XDG paths.
pub struct RunLanePaths {
    /// The invoking user's home directory, for `~`-expanding
    /// `config.worktree_root` and the default prompt-file convention.
    pub home: PathBuf,
    /// Where per-run output JSON is written
    /// (`~/.local/state/tskmstr/work`).
    pub state_dir: PathBuf,
    /// Where hook scripts and the generated `--settings` JSON are deployed
    /// (`~/.local/share/tskmstr/hooks`).
    pub hooks_deploy_dir: PathBuf,
}

/// `tm work run <lane>`'s CLI-level options, already parsed but not yet
/// resolved against lane config.
#[derive(Debug, Clone, Default)]
pub struct RunLaneRequest {
    /// `--ticket`/positional ticket argument, if given. Scopes the
    /// worktree/branch name and is appended to the prompt.
    pub ticket: Option<String>,
    /// `--from`: base branch override, taking precedence over the lane's
    /// `base_branch` and the repo's `origin/HEAD` default.
    pub from_base: Option<String>,
    /// `--model` override, taking precedence over the lane's `model` and
    /// `work.default_model`.
    pub model: Option<String>,
    /// `--max-turns` override, taking precedence over the lane's
    /// `max_turns` and `work.default_max_turns`.
    pub max_turns: Option<String>,
    /// `--permission-mode` override, taking precedence over the lane's
    /// `permission_mode` and `work.default_permission_mode`.
    pub permission_mode: Option<String>,
    /// `--prompt`: prompt file path override, taking precedence over the
    /// lane's `prompt_file` and the `~/.claude/prompts/<lane>.md` default.
    pub prompt_override: Option<String>,
    /// How this run hosts `claude`: [`RunMode::Interactive`] for a
    /// tmux-hosted session (`tm work run`'s default), [`RunMode::Headless`]
    /// for `--headless`'s supervisor-driven `claude -p`.
    ///
    /// Defaults to [`RunMode::Headless`] — the shape that predates issue #2
    /// phase 3 and the only one that needs no tmux server — even though the
    /// CLI's own default is interactive. The CLI always sets this
    /// explicitly; the conservative default is for programmatic callers that
    /// have not thought about window hosting.
    pub mode: RunMode,
    /// Set by `tm work run --unattended` (GitHub issue #184) so a caller can
    /// tell when the lane is done although claude stays at its prompt: an
    /// interactive run's prompt then ends with
    /// [`crate::work::lane_await::lane_completion_section`] and its
    /// [`PreparedRun::done_marker`] is set. A headless run exits when it is
    /// done, so it ignores this.
    pub done_signal: bool,
}

/// Everything [`run_agent_and_finish`] needs to spawn the agent, wait, parse
/// its result, and finish the tracked run — the output of
/// [`prepare_run_lane`] (steps 1-9 of the module doc's sequence), consumed by
/// steps 10-13.
///
/// Deliberately `Serialize`/`Deserialize`: this is also the exact state a
/// detached run's foreground half hands to its self-re-exec'd supervisor
/// (see `src/work/detach.rs`), written to a JSON file the supervisor process
/// reads back on startup since it shares no memory with its parent. Nothing
/// here is a trait object or a borrowed reference, so it round-trips cleanly.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PreparedRun {
    /// The `RunStore` row id [`prepare_run_lane`] created via `start_run`.
    pub run_id: i64,
    /// The lane name this run was prepared for.
    pub lane: String,
    /// The ticket given for this run, if any (used for the detached path's
    /// printed `resume: tm runs resume <ticket>` line).
    pub ticket: Option<String>,
    /// The worktree/branch-prefix name (`run_lane`'s `wt_name`).
    pub wt_name: String,
    /// The timestamp this run's branch/log/state files are suffixed with.
    pub timestamp: String,
    /// The worktree path this run executes in.
    pub worktree: PathBuf,
    /// The fresh branch cut for this run.
    pub branch: String,
    /// The fully resolved agent invocation.
    pub invocation: crate::agent::AgentInvocation,
    /// Where the spawned `claude` process's stdout (its result JSON) is
    /// written, and later read back from.
    pub out_json_path: PathBuf,
    /// Remaining priority-routing attempts beyond [`PreparedRun::invocation`]
    /// (GitHub issue #54): one [`PlannedFallback`] per agent
    /// `crate::agent::routing::plan_attempts` says to try next if the
    /// active attempt's outcome classifies as a usage-limit hit. Empty in
    /// single-runner mode.
    ///
    /// `#[serde(default)]`: a state file written by a pre-#54 `tm` binary
    /// (or by prepare with no `fallback_runners` configured) has no
    /// `fallbacks` key at all — this field's absence must still deserialize
    /// cleanly, since [`PreparedRun`] round-trips through the detached
    /// supervisor's JSON state file (see this struct's doc comment).
    #[serde(default)]
    pub fallbacks: Vec<PlannedFallback>,
    /// The `status_on_pr` workflow status to advisorily move
    /// [`PreparedRun::ticket`] to once the finished run has a PR (see
    /// [`RunLaneDeps::status_on_pr`] and GitHub issue #92). Captured at
    /// prepare time from the invoking repo's config, like
    /// `status_on_run_start`, so the detached supervisor applies the same
    /// target the run started under. `None` for ticketless runs, review-fix
    /// runs (their PR predates the run), or when unset.
    ///
    /// `#[serde(default)]` for the same pre-existing-state-file reason as
    /// [`PreparedRun::fallbacks`].
    #[serde(default)]
    pub status_on_pr: Option<String>,
    /// Where the lane's agent writes its done marker (GitHub issue #184):
    /// `Some` only for an interactive run prepared with
    /// [`RunLaneRequest::done_signal`], read by
    /// [`crate::work::lane_await::await_lane`].
    ///
    /// `#[serde(default)]` for the same pre-existing-state-file reason as
    /// [`PreparedRun::fallbacks`].
    #[serde(default)]
    pub done_marker: Option<PathBuf>,
}

/// One not-yet-attempted priority-routing fallback, carried on
/// [`PreparedRun::fallbacks`] for [`run_agent_and_finish`] to retry through
/// on a rate-limit outcome. See GitHub issue #54,
/// `docs/plans/gh-54-priority-routing.md`'s "Selection and in-run fallback"
/// section.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlannedFallback {
    /// [`crate::agent::AgentRunner::name`] of the runner this attempt uses,
    /// e.g. `"opencode"` — resolved back to a live runner via
    /// [`crate::config::AgentKind::parse`] +
    /// [`crate::agent::routing::runner_for`] when the attempt is taken (see
    /// [`run_agent_and_finish`]'s doc comment on why: an unparseable value
    /// here, which should never happen from code `tm` itself writes, is
    /// skipped with a warning rather than treated as fatal).
    pub agent: String,
    /// This attempt's fully resolved invocation, built the same way as
    /// [`PreparedRun::invocation`] except `model` is always `None` — see
    /// the plan doc's "model only for the configured preferred agent" rule.
    pub invocation: crate::agent::AgentInvocation,
}

/// The result of one completed `tm work run --fg` invocation.
#[derive(Debug, Clone)]
pub struct RunLaneOutcome {
    /// The `RunStore` row id created for this run.
    pub run_id: i64,
    /// Whether the run did *not* end in [`RunStatus::Done`] — a non-zero
    /// `claude` exit status, an explicit `is_error: true` in its result
    /// JSON, or an ambiguous/unparseable result classified as
    /// [`RunStatus::Interrupted`]. Callers (the CLI layer) use this to
    /// decide the process's exit code; it collapses `Failed` and
    /// `Interrupted` into one bit because both mean "don't report success",
    /// even though the run row itself keeps the finer-grained status.
    pub is_error: bool,
    /// The worktree path this run executed in.
    pub worktree: PathBuf,
    /// The fresh branch cut for this run.
    pub branch: String,
    /// `claude`'s reported session id, when the result JSON parsed
    /// successfully.
    pub session_id: Option<String>,
}

/// Sanitize a resolved branch-owner candidate for use as a branch-name
/// segment, mirroring `work.ml`'s `sanitize_branch_owner`: trim whitespace
/// and strip anything outside `[A-Za-z0-9-_.]` (case preserved).
pub fn sanitize_branch_owner(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect()
}

/// Resolve the branch-owner prefix used when cutting a lane run's branch,
/// mirroring `work.ml`'s `branch_owner` exactly: first hit wins, an empty
/// resolution (after sanitizing) falls through to the next source.
///
/// 1. `git config --get j.branchOwner` — explicit per-machine override.
/// 2. `gh api user -q .login` — the active `gh` session's GitHub handle.
/// 3. `git config --get github.user` — a common local convention.
/// 4. [`AgentRunner::name`] — fallback so runs never fail on naming.
///
/// Every source's failure (a `git`/`gh` error, not just "not found") is
/// tolerated the same as an empty result, matching `work.ml`'s
/// `2>/dev/null`-redirected shell-outs, which never distinguish "command
/// failed" from "command printed nothing".
pub fn resolve_branch_owner(
    git: &dyn GitOps,
    gh: &dyn GhCli,
    dir: &Path,
    runner: &dyn AgentRunner,
) -> String {
    let non_empty = |s: Option<String>| -> Option<String> {
        let sanitized = sanitize_branch_owner(&s?);
        if sanitized.is_empty() {
            None
        } else {
            Some(sanitized)
        }
    };

    non_empty(git.config_get(dir, "j.branchOwner").ok().flatten())
        .or_else(|| non_empty(gh.current_user_login().ok().flatten()))
        .or_else(|| non_empty(git.config_get(dir, "github.user").ok().flatten()))
        .unwrap_or_else(|| runner.name().to_string())
}

/// Resolve the human-readable slug to fold into a lane run's branch name
/// (see [`naming::branch_name_with_slug`]), from the run's ticket's summary
/// as reported by whichever [`TicketProvider`] `config.backend` selects
/// (Jira or GitHub).
///
/// Returns `None` — meaning [`prepare_run_lane`]'s step 6 falls back to the
/// original timestamp-based [`naming::branch_name`] — whenever any of these
/// hold:
/// - `ticket` is `None` (the run isn't scoped to a ticket at all, e.g. a
///   bare lane run keyed by lane name).
/// - `ticket_provider` is `None` (no ticket backend is
///   configured/authenticated for this invocation).
/// - The `get_issue` call fails for any reason (network error, 404, auth
///   failure, ...).
/// - The issue's summary is empty or contains no alphanumeric characters,
///   per [`naming::slugify_summary`].
///
/// Every one of those is swallowed silently (no warning printed): a
/// ticket-backend hiccup must never fail a run, and the existing timestamp
/// naming is a perfectly good branch name on its own — this is a "nice to
/// have when available" enhancement, not a dependency `tm work run` should
/// ever block on or complain about losing.
fn resolve_ticket_slug(
    ticket_provider: Option<&dyn TicketProvider>,
    ticket: Option<&str>,
) -> Option<String> {
    let ticket_provider = ticket_provider?;
    let ticket = ticket?;
    let issue = ticket_provider.get_issue(ticket).ok()?;
    naming::slugify_summary(&issue.fields.summary)
}

/// The outcome of [`resolve_blocker_stacking`]: an optional base-branch
/// override plus any info/warning lines to print, in order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlockerResolution {
    /// `Some(base)` — always `origin/<head_ref_name>` — when exactly one
    /// direct blocker is unmerged and has an open PR to stack on. `None`
    /// means "use the normal base" (no blockers, a merged blocker, a
    /// no-PR/closed-PR blocker, or the ticket provider/gh unavailable/failing).
    pub stacked_base: Option<String>,
    /// Lines [`prepare_run_lane`] prints, in order — the stacking
    /// announcement, a no-PR warning, or a resolution-failure warning.
    pub messages: Vec<String>,
}

impl BlockerResolution {
    /// A resolution carrying a single warning line and no base override —
    /// every "fall back to normal base" outcome that still has something
    /// worth telling the caller (a no-PR blocker, or a ticket-provider/gh
    /// failure).
    fn warning(message: String) -> Self {
        Self {
            stacked_base: None,
            messages: vec![message],
        }
    }
}

/// Resolve whether a lane run's branch should be cut from a blocking
/// ticket's PR branch instead of the normal base, and what (if anything) to
/// print about it.
///
/// Only consulted when the run has a ticket, a ticket provider is configured,
/// and no `--from` override was given — [`prepare_run_lane`] skips calling
/// this at all in every other case, since `--from` is an explicit "use this
/// base" instruction that blocker logic must never second-guess.
///
/// The actual decision table (direct blockers only — the transitive chain is
/// never walked: if C is blocked by B which is blocked by A, B's own branch
/// already contains A's work by the time B's PR exists, so C only ever needs
/// to stack on B) lives in [`crate::blocker_stacking`], shared verbatim with
/// `tm ready`'s report of the same ticket so the two can never disagree — see
/// that module's doc comment for the incident this split fixes and the full
/// rule. This function's job is only to fetch the inputs
/// ([`TicketProvider::get_issue`], [`GhCli::pr_list_all`]) and act on the
/// resulting [`StackDecision`]:
/// - [`StackDecision::Ready`] → `stacked_base: None` (normal base).
/// - [`StackDecision::Stackable`] → `stacked_base:
///   Some("origin/<head_ref_name>")`, plus an announcement line.
/// - [`StackDecision::WaitingOnInFlight`] →
///   `Err(RunLaneError::BlockerInFlight)`: the blocker has no PR yet but a
///   live lane run (per `in_flight`, normally
///   [`blocker_stacking::in_flight_lanes`] over the run store) is about to
///   open one, so the run is not yet runnable rather than cut from a base
///   that lacks the blocker's work.
/// - [`StackDecision::BlockedNoPr`] → `stacked_base: None`, plus a warning
///   line (nothing to stack on yet).
/// - [`StackDecision::BlockedMultiple`] →
///   `Err(RunLaneError::MultipleUnmergedBlockers)`, naming every unmerged
///   blocker and its PR state — two parallel unmerged dependencies can't
///   both be stacked on, so blocker resolution refuses the run outright
///   rather than falling back (as it does for the in-flight case above).
/// - [`StackDecision::BlockedByEpic`] → `Err(RunLaneError::EpicLocked)`:
///   the ticket's parent epic still waits on another ticket (GitHub issue
///   #178), and there is no branch to stack a whole epic on. Only checked
///   when `inherit_epic_blockers` (`[ready] inherit_epic_blockers`) is set.
///
/// Any ticket-provider failure while resolving blockers (a bad `get_issue`,
/// including the parent epic's), or a
/// **transient** `gh` failure from [`GhCli::pr_list_all`] (network error,
/// rate limit, a `5xx`, expired auth, `gh` missing, a timeout — see
/// [`GhError::is_permanent`]), short-circuits to `stacked_base: None` plus a
/// warning — a network hiccup must never fail a run; refusal is otherwise
/// reserved for the confirmed in-flight and ≥2-unmerged cases above, which
/// only fire once every blocker resolved cleanly.
///
/// A **permanent** `gh` failure from [`GhCli::pr_list_all`] — `gh` telling us
/// tm itself asked it something nonsensical, e.g. an invalid `--json` field —
/// is a different case entirely and is *not* swallowed: it propagates as
/// `Err`, refusing the run. A permanent error means blocker resolution never
/// actually ran and never will until the code is fixed, so we genuinely
/// cannot know whether the ticket's blocker is stackable; falling back to
/// the normal base here would silently dispatch an autonomous run against
/// the wrong base while pretending the feature worked — which is exactly
/// what happened before this distinction existed (`gh pr list --json` was
/// requesting an invalid `merged` field for months; every call failed
/// identically, six lane runs were dispatched against the wrong base as a
/// result, and nobody could tell because the "warning" went nowhere
/// visible). See [`GhError::is_permanent`]'s doc comment for the full
/// incident and the narrow stderr-based detection this relies on.
///
/// `in_base` is [`blocker_stacking::unmerged_direct_blockers`]'s
/// containment check: whether a closed blocker PR's head commit is already
/// in the lane's base branch, which clears that blocker (GitHub issue #168).
/// [`prepare_run_lane`] passes a [`BaseContainment`] over the lane's
/// `base_branch` (or `origin/HEAD`).
///
/// `repo_root` is passed through to [`GhCli::pr_list_all`] unchanged: a lane
/// run targets `lane_config.repo`, not necessarily the invoking process's
/// cwd, so `gh` must be told explicitly which repository's PRs to list (see
/// [`GhCli::pr_list_all`]'s doc comment for the wrong-repo failure mode this
/// avoids). All blockers are resolved against a single [`GhCli::pr_list_all`]
/// call — one `gh` invocation per run, not one per blocker (see
/// [`crate::blocker_stacking::find_blocker_pr`]'s doc comment).
pub fn resolve_blocker_stacking(
    ticket_provider: Option<&dyn TicketProvider>,
    gh: &dyn GhCli,
    repo_root: &Path,
    ticket: Option<&str>,
    in_flight: &InFlight,
    in_base: &dyn Fn(&str) -> bool,
    inherit_epic_blockers: bool,
) -> Result<BlockerResolution, RunLaneError> {
    let Some(ticket_provider) = ticket_provider else {
        return Ok(BlockerResolution::default());
    };
    let Some(ticket) = ticket else {
        return Ok(BlockerResolution::default());
    };

    let issue = match ticket_provider.get_issue(ticket) {
        Ok(issue) => issue,
        Err(err) => {
            return Ok(BlockerResolution::warning(format!(
                "warning: could not resolve blockers for {ticket} ({err}) — using normal base"
            )));
        }
    };

    let epics =
        blocker_stacking::ParentEpics::from_provider(ticket_provider, inherit_epic_blockers);
    if !epics.needs_prs(&issue) {
        // No PRs to look at, but a failed epic lookup still warns.
        if let Err(err) = epics.lock(&issue, None, in_base) {
            return Ok(BlockerResolution::warning(format!(
                "warning: {err} for {ticket} — using normal base"
            )));
        }
        return Ok(BlockerResolution::default());
    }

    let prs = match gh.pr_list_all(repo_root) {
        Ok(prs) => prs,
        // A permanent gh error (see `GhError::is_permanent`'s doc comment —
        // this is the exact incident it exists for) means blocker
        // resolution did not run at all, and never will until the code is
        // fixed: we genuinely cannot know whether AX-2's blocker is
        // stackable. Silently falling back to the normal base here would
        // dispatch an autonomous run against the wrong base while
        // pretending the feature worked, which is exactly what happened
        // six times before this was caught — so this fails the run instead
        // of warning. Contrast the `Err(err)` transient arm below, which
        // preserves the original warn-and-fall-back-to-base behavior
        // exactly.
        Err(err) if err.is_permanent() => return Err(RunLaneError::Gh(err)),
        Err(err) => {
            return Ok(BlockerResolution::warning(format!(
                "warning: could not resolve PRs for blockers of {ticket} ({err}) — using normal base"
            )));
        }
    };

    let epic_lock = match epics.lock(&issue, Some(&prs), in_base) {
        Ok(lock) => lock,
        Err(err) => {
            return Ok(BlockerResolution::warning(format!(
                "warning: {err} for {ticket} — using normal base"
            )));
        }
    };
    let unmerged = blocker_stacking::unmerged_direct_blockers(&issue, &prs, in_base);
    match blocker_stacking::decide_with_epic(unmerged, epic_lock, in_flight) {
        StackDecision::Ready => Ok(BlockerResolution::default()),
        StackDecision::Stackable {
            blocker_key,
            pr_number,
            head_ref_name,
        } => {
            let base = format!("origin/{head_ref_name}");
            Ok(BlockerResolution {
                stacked_base: Some(base.clone()),
                messages: vec![format!(
                    "blocked by {blocker_key} (PR #{pr_number} open) — branching from {base}"
                )],
            })
        }
        StackDecision::BlockedNoPr { blocker } => Ok(BlockerResolution::warning(format!(
            "warning: blocked by {} but no PR found to stack on yet — using normal base",
            blocker.key
        ))),
        StackDecision::WaitingOnInFlight { blocker, run } => Err(RunLaneError::BlockerInFlight {
            ticket: ticket.to_string(),
            blocker: blocker.key,
            run_id: run.run_id,
            status: run.status.as_str(),
        }),
        StackDecision::BlockedMultiple { blockers } => {
            Err(RunLaneError::MultipleUnmergedBlockers {
                ticket: ticket.to_string(),
                blockers: blockers
                    .iter()
                    .map(blocker_stacking::format_unmerged_blocker)
                    .collect(),
            })
        }
        StackDecision::BlockedByEpic(lock) => Err(RunLaneError::EpicLocked {
            ticket: ticket.to_string(),
            epic: lock.epic_key.clone(),
            blockers: lock.describe(),
        }),
    }
}

/// Resolve the prompt file path for a lane run: `--prompt` override, else
/// the lane's configured `prompt_file`, else
/// [`runner`](AgentRunner::default_lane_prompt_path)'s default lane-prompt
/// path (`~/.claude/prompts/<lane>.md` for `claude` — `work.ml`'s default).
/// Every form is `~`-expanded against `home`.
///
/// A relative lane `prompt_file` resolves against `repo_root`, not the
/// process's cwd, so a lane prompt can live in the repo it instructs
/// (`prompt_file = ".tskmstr/prompts/<lane>-lane.md"`, which is what `tm
/// init` scaffolds) and a run works regardless of where `tm` was invoked
/// from. A
/// relative `--prompt` override stays cwd-relative: it is a path the caller
/// just typed at a shell, so shell-relative is the only reading that won't
/// surprise them.
fn resolve_prompt_path(
    lane: &str,
    prompt_override: Option<&str>,
    lane_prompt_file: Option<&str>,
    repo_root: &Path,
    home: &Path,
    runner: &dyn AgentRunner,
) -> PathBuf {
    if let Some(raw) = prompt_override {
        return expand_tilde(raw, home);
    }
    match lane_prompt_file {
        Some(raw) => {
            let path = expand_tilde(raw, home);
            if path.is_absolute() {
                path
            } else {
                repo_root.join(path)
            }
        }
        None => runner.default_lane_prompt_path(home, lane),
    }
}

/// The configured worktree root, `~`-expanded against `home`, falling back
/// to `work.ml`'s hardcoded default (`~/Worktrees`) when unset. Mirrors
/// `crate::cli::work::resolve_worktree_root`, duplicated here (rather than
/// shared) because `cli::work` depends on `work::run`, not the reverse.
pub fn resolve_worktree_root(config: &WorkConfig, home: &Path) -> PathBuf {
    let raw = config.worktree_root.as_deref().unwrap_or("~/Worktrees");
    expand_tilde(raw, home)
}

/// Where a lane keeps a ticket's worktree: the one place that computes it,
/// shared by [`prepare_run_lane`] and the board's audit launch
/// ([`crate::work::audit::launch_audit`], GitHub issue #252) so the two can
/// never disagree about where a ticket lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneWorktree {
    /// The lane's repository checkout, where `git worktree add` runs.
    pub repo_root: PathBuf,
    /// The per-repo directory under the worktree root (see
    /// [`lane_repo_key`]).
    pub repo: String,
    /// The worktree's directory name, which is also the branch
    /// [`GitOps::provision_worktree`] checks out in it: the lowercased
    /// ticket key, or the lane name for a ticketless run.
    pub wt_name: String,
    /// `<worktree_root>/<repo>/<wt_name>`.
    pub wt_path: PathBuf,
}

/// Computes `lane`'s worktree for `ticket` under `worktree_root` (already
/// `~`-expanded, see [`resolve_worktree_root`]).
///
/// Errors with [`RunLaneError::EmptyWorktreeName`] for an empty ticket and
/// [`RunLaneError::WorktreePathMismatch`] if the computed path is not
/// exactly one level below `<worktree_root>/<repo>`: an empty ticket would
/// make `naming::worktree_path`'s trailing `.join("")` a no-op and collapse
/// the path onto the project's worktree directory itself (see that
/// function's doc comment), and the path re-check guards the result
/// independently of the emptiness check (see
/// `naming::worktree_path_has_expected_parent`).
pub fn lane_worktree(
    worktree_root: &Path,
    lane: &str,
    lane_config: &crate::config::LaneConfig,
    ticket: Option<&str>,
) -> Result<LaneWorktree, RunLaneError> {
    let wt_name = ticket
        .map(str::to_lowercase)
        .unwrap_or_else(|| lane.to_string());
    if wt_name.trim().is_empty() {
        return Err(RunLaneError::EmptyWorktreeName);
    }

    let root = worktree_root.to_string_lossy();
    let repo = lane_repo_key(lane, lane_config);
    let wt_path = naming::worktree_path(&root, &repo, &wt_name);
    if !naming::worktree_path_has_expected_parent(&root, &repo, &wt_path) {
        return Err(RunLaneError::WorktreePathMismatch(wt_path));
    }

    Ok(LaneWorktree {
        repo_root: PathBuf::from(&lane_config.repo),
        repo,
        wt_name,
        wt_path,
    })
}

/// The base a lane cuts from when nothing more specific applies: the lane's
/// `base_branch`, else the repository's default branch
/// ([`GitOps::default_base`]), else [`RunLaneError::NoBaseBranch`].
/// [`prepare_run_lane`] consults a stacked blocker's branch and `--from`
/// first; an audit provisioning a worktree ahead of the lane uses this alone.
pub fn lane_base(
    git: &dyn GitOps,
    lane: &str,
    lane_config: &crate::config::LaneConfig,
) -> Result<String, RunLaneError> {
    if let Some(base) = lane_config.base_branch.clone() {
        return Ok(base);
    }
    git.default_base(Path::new(&lane_config.repo))
        .or(Err(RunLaneError::NoBaseBranch(lane.to_string())))
}

/// The final path component of `repo_root`, used as the worktree root's
/// per-repo subdirectory, mirroring `work.ml`'s `repo_name`.
/// The repo name a lane's worktrees are grouped under, and the `repo` half
/// of its memory-estimate key (GitHub issue #66): the lane repo's directory
/// name, falling back to the lane name.
pub fn lane_repo_key(lane: &str, lane_config: &crate::config::LaneConfig) -> String {
    repo_name(Path::new(&lane_config.repo)).unwrap_or_else(|| lane.to_string())
}

fn repo_name(repo_root: &Path) -> Option<String> {
    repo_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
}

/// The `repo` half of the memory-estimate key for an agent run that works
/// in `dir` rather than in a lane's repo: an audit or bugbot-cleanup
/// session's configured directory, or the repo a setup session runs in
/// (GitHub issue #156). `dir`'s final component, the same rule as
/// [`lane_repo_key`], falling back to the whole path when there is none
/// (`/`), so the key is never empty.
pub fn dir_repo_key(dir: &Path) -> String {
    repo_name(dir).unwrap_or_else(|| dir.to_string_lossy().into_owned())
}

/// The run's durable log file path: `<state_dir>/<wt_name>-<timestamp>.log`.
///
/// Pure and computed from `wt_name`/`timestamp` alone (not `PreparedRun`) so
/// [`prepare_run_lane`] can log to it *before* a run row exists — the
/// blocked-ticket branch-off resolution runs before `start_run`, and its
/// warnings/errors previously only ever reached `out` (this process's
/// stdout), which is invisible for a detached run once the launching
/// terminal closes and, worse, isn't the run's log file at all: that log
/// file's own path is computed independently by
/// `crate::cli::work::run` *after* `prepare_run_lane` returns, from the same
/// `wt_name`/`timestamp` pair. Sharing this one function is what makes both
/// computations agree, so anything appended here by `prepare_run_lane`
/// before the log file is otherwise touched is exactly the content
/// `crate::work::detach::DetachSpawner::spawn_detached`'s later
/// append-mode stdio redirection (and `tail -f`/`tm runs logs`) will see at
/// the top of the file.
pub fn run_log_path(state_dir: &Path, wt_name: &str, timestamp: &str) -> PathBuf {
    state_dir.join(format!("{wt_name}-{timestamp}.log"))
}

/// Best-effort append of one line to the run's log file (see
/// [`run_log_path`]), creating it (and `state_dir`, transitively, since the
/// caller is expected to have already created it) if it doesn't exist yet.
///
/// Deliberately swallows the write failure rather than propagating it: this
/// exists to make a warning/error *more* visible, and a full disk or a
/// permissions problem on the log file must never be the reason a run itself
/// fails — `out` (and, for the hard-fail case, the propagated `Err`) is
/// still the authoritative channel; this is only a durable mirror of it,
/// the same stance `crate::work::review_watch::log_event` takes for its own
/// best-effort log line.
fn append_log_line(log_path: &Path, line: &str) {
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// Run one foreground lane run: provision (if needed), cut this run's
/// branch, invoke `claude -p`, record the outcome in `run_store`, and print
/// the summary to `out`. See the module doc comment for the full ported
/// sequence.
///
/// Composed from [`prepare_run_lane`] (steps 1-9, provisioning through
/// `start_run`, recording *this* process's pid since `--fg` is itself the
/// driver) followed by [`run_agent_and_finish`] (steps 10-13, spawn through
/// the printed summary) — the same split the detached path
/// (`src/work/detach.rs`) uses, except the detached path hands
/// [`prepare_run_lane`]'s output to a re-exec'd supervisor instead of
/// calling [`run_agent_and_finish`] itself.
pub fn run_lane_fg(
    deps: &RunLaneDeps<'_>,
    admitted: &crate::work::admission::Admitted,
    config: &WorkConfig,
    paths: &RunLanePaths,
    lane: &str,
    request: RunLaneRequest,
    out: &mut dyn Write,
) -> Result<RunLaneOutcome, RunLaneError> {
    let prepared = prepare_run_lane(
        deps,
        admitted,
        config,
        paths,
        lane,
        request,
        Some(std::process::id()),
        out,
    )?;
    run_agent_and_finish(
        deps.spawner,
        deps.gh,
        deps.run_store,
        deps.ticket_provider,
        &prepared,
        deps.runner,
        out,
    )
}

/// Steps 1-9 of the module doc's ported sequence: resolve the lane, preflight
/// the prompt file, provision the worktree if missing, cut this run's fresh
/// branch, deploy hooks, and [`RunStore::start_run`] — everything that must
/// happen in the foreground so errors (unknown lane, missing prompt, dirty
/// worktree, a failed `git`/`gh` call) surface to the invoking terminal
/// immediately, before any `claude` process is spawned and before any run
/// row exists to leak if something below fails.
///
/// `pid` is what gets recorded on the `start_run` row: `Some(current pid)`
/// for `--fg` (this process *is* the driver and stays alive for the whole
/// run), `None` for the detached path, whose caller re-execs a separate
/// supervisor process that records its own pid via
/// [`RunStore::update_pid`] immediately on startup — see
/// `src/work/detach.rs`'s module doc for why a two-step pid handoff, not the
/// parent's pid, is what keeps `tm runs reap` accurate.
///
/// `admitted` is the caller's proof that the launch passed admission
/// (GitHub issue #149); the invocations are built with it.
#[allow(clippy::too_many_arguments)]
pub fn prepare_run_lane(
    deps: &RunLaneDeps<'_>,
    admitted: &crate::work::admission::Admitted,
    config: &WorkConfig,
    paths: &RunLanePaths,
    lane: &str,
    request: RunLaneRequest,
    pid: Option<u32>,
    out: &mut dyn Write,
) -> Result<PreparedRun, RunLaneError> {
    let lane_config = config
        .lanes
        .get(lane)
        .ok_or_else(|| RunLaneError::UnknownLane(lane.to_string()))?;
    let repo_root = PathBuf::from(&lane_config.repo);

    // Backend-compatibility preflight (GitHub issue #5 phase 2): refuse a
    // lane whose repo resolves to a different backend identity than the
    // invoking repo's own, before any prompt/worktree/run-row work below —
    // see RunLaneError::BackendMismatch's doc comment for why.
    let lane_backend = deps.backend_identity_resolver.resolve(&repo_root)?;
    if lane_backend != *deps.current_backend_identity {
        return Err(RunLaneError::BackendMismatch(Box::new(
            BackendMismatchInfo {
                lane: lane.to_string(),
                lane_repo: repo_root,
                current_repo: deps.current_repo_dir.to_path_buf(),
                lane_backend,
                current_backend: deps.current_backend_identity.clone(),
            },
        )));
    }

    // Step 2: resolve and preflight the prompt file.
    let prompt_path = resolve_prompt_path(
        lane,
        request.prompt_override.as_deref(),
        lane_config.prompt_file.as_deref(),
        &repo_root,
        &paths.home,
        deps.runner,
    );
    if !prompt_path.exists() {
        return Err(RunLaneError::PromptFileMissing(prompt_path));
    }

    // Step 3: derive the worktree/branch-prefix name and the worktree path,
    // validated by `lane_worktree` before anything below provisions at it.
    let LaneWorktree {
        repo,
        wt_name,
        wt_path,
        ..
    } = lane_worktree(
        &resolve_worktree_root(config, &paths.home),
        lane,
        lane_config,
        request.ticket.as_deref(),
    )?;

    // The timestamp is computed here — earlier than strictly needed for
    // step 6's branch name below — specifically so `log_path` (and thus
    // `run_log_path`'s durable file) exists *before* the blocked-ticket
    // branch-off resolution below runs. That resolution can warn or
    // outright fail, and both used to be visible only on `out`: for a
    // detached run that's this short-lived parent process's stdout, gone
    // the instant its terminal closes, and it's also not the run's actual
    // log file (computed independently, from this same wt_name/timestamp
    // pair, by `crate::cli::work::run` — see `run_log_path`'s doc comment).
    // `paths.state_dir` is created now too so the log file can be written
    // immediately, rather than waiting for step 9's own `create_dir_all`.
    let (year, month, day, hour, min, sec) = deps.clock.now_parts();
    let timestamp = naming::format_timestamp(year, month, day, hour, min, sec);
    std::fs::create_dir_all(&paths.state_dir)?;
    let log_path = run_log_path(&paths.state_dir, &wt_name, &timestamp);

    // Blocked-ticket branch-off: resolved once, up front, before step 4's
    // worktree provisioning (which needs a base too, if the worktree is
    // new) and step 6's branch cut both consult it — resolving it inside
    // resolve_base itself would make the ticket-provider/gh calls twice per run.
    // Skipped entirely when `--from` was given: an explicit base override
    // must never be second-guessed by blocker logic. See
    // resolve_blocker_stacking's doc comment for the full decision table.
    //
    // No run row exists yet at this point (that's step 9, below), so there
    // is no `RunStore::add_event` to write to either a warning or a
    // permanent failure here — `log_path` above is the only durable channel
    // available. A permanent gh error is logged before propagating the
    // `Err`, since prepare_run_lane's caller has no other opportunity to
    // record it anywhere durable.
    let blocker_resolution = if request.from_base.is_none() {
        // A run-store read failure only loses the in-flight refinement: the
        // blocker then reads as plain BlockedNoPr, which warns and proceeds.
        let in_flight = deps
            .run_store
            .list_runs_filtered(Some(&deps.current_backend_identity.scope()), Some("lane"))
            .map(|runs| blocker_stacking::in_flight_lanes(&runs))
            .unwrap_or_default();
        // A blocker PR closed after its commits reached this lane's base
        // counts as merged (GitHub issue #168). Checked against the lane's
        // base, not the PR's own, which for a stacked PR is another branch.
        let lane_base = lane_config
            .base_branch
            .clone()
            .or_else(|| deps.git.default_base(&repo_root).ok());
        let containment = BaseContainment::new(deps.git, &repo_root, lane_base);
        match resolve_blocker_stacking(
            deps.ticket_provider,
            deps.gh,
            &repo_root,
            request.ticket.as_deref(),
            &in_flight,
            &|sha| containment.contains(sha),
            deps.inherit_epic_blockers,
        ) {
            Ok(resolution) => resolution,
            Err(err) => {
                append_log_line(&log_path, &format!("error: {err}"));
                return Err(err);
            }
        }
    } else {
        BlockerResolution::default()
    };
    for message in &blocker_resolution.messages {
        writeln!(out, "{message}")?;
        append_log_line(&log_path, message);
    }

    // Step 4: provision the worktree if it doesn't exist yet.
    let resolve_base = |_git: &dyn GitOps| -> Result<String, RunLaneError> {
        if let Some(base) = blocker_resolution.stacked_base.clone() {
            return Ok(base);
        }
        if let Some(base) = request.from_base.clone() {
            return Ok(base);
        }
        lane_base(deps.git, lane, lane_config)
    };

    if !wt_path.exists() {
        let base = resolve_base(deps.git)?;
        for message in crate::work::copy_dirs::provision_worktree(
            deps.git,
            &repo_root,
            &wt_path,
            &wt_name,
            Some(&base),
            &config.copy_dirs,
            &config.worktree_env,
        )? {
            writeln!(out, "{message}")?;
        }
    }

    // Step 5: fetch origin so the base ref this run's branch is about to be
    // cut from is current. work.ml ignores this call's exit status
    // entirely (`let _ = Sys.command ...`) — an offline fetch failure
    // shouldn't make an otherwise-viable run fail, so this warns and
    // continues rather than propagating the error.
    if let Err(err) = deps.git.fetch_origin(&wt_path) {
        writeln!(out, "warning: git fetch origin failed: {err}")?;
    }

    // Step 5b: refuse to run in a dirty worktree.
    if !deps.git.status_is_clean(&wt_path)? {
        return Err(RunLaneError::WorktreeDirty(wt_path));
    }

    // Step 6: cut this run's fresh branch. When the run's ticket has a
    // summary available from the ticket provider, the branch is named from
    // a short slug of it
    // (`<owner>/<wt_name>-<slug>`, e.g. `jowi-dev/ax-414-delete-bid-
    // connector`) instead of the timestamp — see resolve_ticket_slug's doc
    // comment for the full list of fallback conditions, all of which land
    // back on the original `<owner>/<wt_name>-<timestamp>` naming. Unlike
    // the timestamp, a slug doesn't guarantee uniqueness across re-runs of
    // the same lane/ticket, so either way the candidate is run through
    // resolve_branch_collision against both a local and an
    // origin-remote-tracking ref before it's cut.
    let base = resolve_base(deps.git)?;
    let owner = resolve_branch_owner(deps.git, deps.gh, &repo_root, deps.runner);
    let candidate = match resolve_ticket_slug(deps.ticket_provider, request.ticket.as_deref()) {
        Some(slug) => naming::branch_name_with_slug(&owner, &wt_name, &slug),
        None => naming::branch_name(&owner, &wt_name, &timestamp),
    };
    let branch = naming::resolve_branch_collision(&candidate, |name| {
        Ok::<bool, RunLaneError>(
            deps.git.branch_exists_local(&wt_path, name)?
                || deps.git.branch_exists_remote(&wt_path, name)?,
        )
    })?;
    deps.git.switch_new_branch(&wt_path, &branch, &base)?;

    writeln!(out, "worktree: {}  branch: {}", wt_path.display(), branch)?;

    // Step 7: build the prompt.
    let prompt_text = std::fs::read_to_string(&prompt_path)?;
    let prompt = match request.ticket.as_deref() {
        Some(ticket) => format!("{prompt_text}\n\nWork ticket: {ticket}."),
        None => prompt_text,
    };

    // Priority-routing attempt plan (GitHub issue #54,
    // `docs/plans/gh-54-priority-routing.md`'s "Selection and in-run
    // fallback" section): with `fallback_runners` configured, the agent
    // that actually drives this run's primary invocation may not be
    // `deps.runner` (the configured *preferred* agent) if its usage window
    // is still open — `plan_attempts` filters `[preferred] + fallbacks` down
    // to the agents worth trying, preserving order. With no
    // `fallback_runners` configured, skip the window lookups entirely and
    // keep today's single-attempt behavior exactly: `deps.runner` is always
    // the primary, unconditionally.
    let preferred_kind = crate::config::AgentKind::parse(deps.runner.name()).unwrap_or_default();
    let attempts: Vec<crate::config::AgentKind> = if deps.fallback_runners.is_empty() {
        vec![preferred_kind]
    } else {
        let full_order: Vec<crate::config::AgentKind> = std::iter::once(preferred_kind)
            .chain(
                deps.fallback_runners
                    .iter()
                    .filter_map(|r| crate::config::AgentKind::parse(r.name())),
            )
            .collect();
        crate::agent::routing::plan_attempts(
            &full_order,
            |agent| deps.run_store.agent_exhausted_until(agent).ok().flatten(),
            deps.clock.now_unix_secs(),
        )
    };
    let primary_kind = attempts[0];
    let primary_runner: &dyn AgentRunner = if primary_kind == preferred_kind {
        deps.runner
    } else {
        crate::agent::routing::runner_for(primary_kind)
    };

    // Step 8: deploy telemetry via the primary attempt's runner — `None`
    // for a future telemetry-less runner (see
    // `AgentRunner::deploy_telemetry`'s acceptance rule; run tracking below
    // never depends on this being `Some`).
    let settings_path = primary_runner.deploy_telemetry(&paths.hooks_deploy_dir)?;

    // Step 9: start the tracked run. `pid` is `Some(current pid)` for --fg
    // (this process is the driver) and `None` for the detached path (the
    // caller re-execs a separate supervisor, which records its own pid via
    // `RunStore::update_pid` on startup — see this function's doc comment).
    let ticket_field = request.ticket.clone().unwrap_or_else(|| lane.to_string());
    let run_id = deps.run_store.start_run(&StartRun {
        ticket: ticket_field.clone(),
        scope: deps.current_backend_identity.scope(),
        lane: lane.to_string(),
        worktree: wt_path.to_string_lossy().into_owned(),
        branch: Some(branch.clone()),
        pid,
        kind: "lane".to_string(),
        log_path: None,
    })?;
    // The key memory-budget admission estimates the next lane's cost from
    // (GitHub issue #66). A fallback attempt that switches agents mid-run
    // keeps the primary's key; its peak still lands on this row.
    deps.run_store
        .update_agent_repo(run_id, primary_runner.name(), &repo)?;
    // GitHub issue #82 (ADR-0009 decision 5): the main checkout's absolute
    // path, so the cross-project overview can route this row's actions to
    // its own repo. Canonicalized so a relative lane `repo` still records
    // something usable from another cwd; falls back to the configured path
    // verbatim when it can't be resolved.
    let stamped_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.clone());
    deps.run_store
        .update_repo_root(run_id, &stamped_root.to_string_lossy())?;

    // Step 9b (GitHub issue #49): now that the run row exists — the moment tm
    // knows work is beginning — advisorily move the ticket to the configured
    // `status_on_run_start`. Best-effort, mirroring `resolve_blocker_stacking`'s
    // transient tolerance: a provider failure (offline, rate-limited, missing
    // labels, no matching transition) warns on `out` and to the durable run
    // log but never sinks the run; a ticket already in the target status is a
    // silent no-op (no warning spam on re-runs); a lane-only (ticketless) run
    // has nothing to move, so the `Some(ticket)` guard skips it. Both the
    // interactive and detached headless paths reach here, so this one
    // placement covers every run shape. A provider that couldn't be built
    // warns the same way with its construction error (GitHub issue #93),
    // rather than the transition silently never firing.
    if let (Some(target), Some(ticket)) = (deps.status_on_run_start, request.ticket.as_deref()) {
        let result = match (deps.ticket_provider, deps.ticket_provider_error) {
            (Some(provider), _) => Some(
                crate::ticketing::transition_ticket(provider, ticket, target)
                    .map_err(|e| e.to_string()),
            ),
            (None, Some(err)) => Some(Err(err.to_string())),
            (None, None) => None,
        };
        match result {
            Some(Ok(crate::ticketing::TransitionOutcome::Applied(status))) => {
                let line = format!("moved {ticket} to {status}");
                writeln!(out, "{line}")?;
                append_log_line(&log_path, &line);
            }
            None | Some(Ok(crate::ticketing::TransitionOutcome::AlreadyInStatus(_))) => {}
            Some(Err(err)) => {
                let line =
                    format!("warning: could not move {ticket} to \"{target}\" at run start: {err}");
                writeln!(out, "{line}")?;
                append_log_line(&log_path, &line);
            }
        }
    }

    // Build the agent invocation (still part of step 9's "safe to do in the
    // foreground" work: pure argv construction, no spawning yet). Every
    // attempt, primary or fallback, resolves its model through the same
    // chain on its own runner (GitHub issue #143, `crate::work::model`):
    // `--model`, lane `model`, `[work] default_model`, `[agent.<runner>]
    // default_model`, the built-in default. Model spellings are
    // runner-specific (`opus` vs `provider/model`), so a candidate the
    // attempt's runner rejects is skipped down the chain rather than
    // passed. This amends ADR-0008 decision 5, which passed no model on
    // fallback.
    let lane_model = |runner: &dyn AgentRunner| {
        crate::work::model::resolve_model(
            runner,
            crate::work::model::ModelDefaults {
                work_default: config.default_model.as_deref(),
                models: deps.models,
                agent_env: &config.agent_env,
            },
            &[
                crate::work::model::ModelCandidate {
                    source: "--model",
                    model: request.model.as_deref(),
                },
                crate::work::model::ModelCandidate {
                    source: "lane model",
                    model: lane_config.model.as_deref(),
                },
            ],
        )
        .model
    };
    let max_turns = request
        .max_turns
        .clone()
        .or_else(|| lane_config.max_turns.map(|t| t.to_string()))
        .or_else(|| config.default_max_turns.map(|t| t.to_string()));
    let permission_mode = request
        .permission_mode
        .clone()
        .or_else(|| lane_config.permission_mode.clone())
        .or_else(|| config.default_permission_mode.clone());

    // An interactive session has to adopt the row `start_run` just created,
    // and only something running *inside* the session can do that (see
    // `interactive::registration_preamble`), so the instruction rides in
    // front of the prompt. The ticket it must register against is the run
    // row's own `ticket` column, lane name included.
    let prompt = match request.mode {
        RunMode::Headless => prompt,
        RunMode::Interactive => interactive_prompt("lane", &ticket_field, &prompt),
    };

    // GitHub issue #184: an unattended interactive lane never exits, so its
    // prompt ends by telling the agent to write a done marker, after the
    // interactive wrapping. An interactive lane has no in-run fallback:
    // launch-time routing already skips an exhausted runner, but one that
    // hits its limit mid-run stays at its prompt until the idle sweep
    // hibernates it. Only the headless `run_agent_and_finish` walks
    // `fallbacks`.
    let done_marker = (request.done_signal && request.mode == RunMode::Interactive)
        .then(|| paths.state_dir.join(format!("{wt_name}-{timestamp}.done")));
    let prompt = match &done_marker {
        Some(marker) => format!(
            "{prompt}{}",
            crate::work::lane_await::lane_completion_section(marker)
        ),
        None => prompt,
    };

    let mut invocation = primary_runner.build_invocation(
        admitted,
        InvocationInputs {
            prompt: prompt.clone(),
            model: lane_model(primary_runner),
            max_turns: max_turns.clone(),
            permission_mode: permission_mode.clone(),
            settings_path,
            run_id: Some(run_id.to_string()),
            mode: request.mode,
            tool_scope: crate::agent::ToolScope::Full,
        },
    );

    // Remaining priority-routing attempts (GitHub issue #54): one
    // invocation per agent `plan_attempts` says to try next if the primary
    // attempt's outcome classifies as a usage-limit hit. Same resolved
    // prompt text, `permission_mode`/`max_turns` passed through, each
    // attempt's own `deploy_telemetry` result as `settings_path`, and the
    // model the chain above resolves on the fallback runner.
    let mut fallbacks = Vec::with_capacity(attempts.len().saturating_sub(1));
    for kind in attempts.iter().skip(1) {
        let fallback_runner = crate::agent::routing::runner_for(*kind);
        let fallback_settings_path = fallback_runner.deploy_telemetry(&paths.hooks_deploy_dir)?;
        let fallback_invocation = fallback_runner.build_invocation(
            admitted,
            InvocationInputs {
                prompt: prompt.clone(),
                model: lane_model(fallback_runner),
                max_turns: max_turns.clone(),
                permission_mode: permission_mode.clone(),
                settings_path: fallback_settings_path,
                run_id: Some(run_id.to_string()),
                mode: request.mode,
                tool_scope: crate::agent::ToolScope::Full,
            },
        );
        fallbacks.push(PlannedFallback {
            agent: fallback_runner.name().to_string(),
            invocation: fallback_invocation,
        });
    }

    // GitHub issue #194: a headless attempt on a runner configured with
    // `[agent.<runner>] mode = "server"` spawns tm's server-mode driver in
    // place of the agent CLI. Same argv and environment, so everything below
    // and the supervisor treat it as the agent process.
    if request.mode == crate::agent::RunMode::Headless
        && let Ok(tm_exe) = std::env::current_exe()
    {
        let driven = |runner: &dyn AgentRunner, invocation: &AgentInvocation| {
            let kind = crate::config::AgentKind::parse(runner.name())?;
            if deps.models.for_kind(kind).mode != crate::config::RunnerMode::Server {
                return None;
            }
            runner.server_mode_invocation(invocation, &tm_exe)
        };
        if let Some(server) = driven(primary_runner, &invocation) {
            invocation = server;
        }
        for fallback in &mut fallbacks {
            let runner = crate::config::AgentKind::parse(&fallback.agent)
                .map(crate::agent::routing::runner_for);
            if let Some(server) = runner.and_then(|runner| driven(runner, &fallback.invocation)) {
                fallback.invocation = server;
            }
        }
    }

    // GitHub issue #144: name the lane's delegation subagent to the guard
    // hook, which tells the main loop to delegate edits to it instead of
    // naming a model. Every attempt runs the same lane, so fallbacks get it
    // too.
    if let Some(subagent) = lane_config.subagent.as_deref().filter(|s| !s.is_empty()) {
        let var = (
            crate::agent::TSKMSTR_SUBAGENT.to_string(),
            subagent.to_string(),
        );
        invocation.env_set.push(var.clone());
        for fallback in &mut fallbacks {
            fallback.invocation.env_set.push(var.clone());
        }
    }

    // GitHub issue #65: with `[work] build_slots` set, put tm's `cargo`
    // wrapper first on the lane's PATH so its builds share N machine-wide
    // slots. Best-effort like the status transition above: a shim that
    // cannot be deployed warns and the lane runs unwrapped rather than not
    // at all.
    if let Some(slots) = config.build_slots.filter(|&slots| slots > 0) {
        let root = crate::work::build_slots::root_dir(&paths.home);
        let deployed = std::env::current_exe()
            .and_then(|tm_exe| crate::work::build_slots::deploy_shim(&root, &tm_exe));
        match deployed {
            Ok(shim_dir) => {
                let env = crate::work::build_slots::lane_env(
                    slots,
                    &root,
                    &shim_dir,
                    std::env::var_os("PATH").as_deref(),
                );
                // Usage-limit fallback attempts run the same lane, so they
                // share the same slots.
                for fallback in &mut fallbacks {
                    fallback.invocation.env_set.extend(env.iter().cloned());
                }
                invocation.env_set.extend(env);
            }
            Err(err) => {
                let line = format!(
                    "warning: could not deploy the cargo build-slot wrapper, running without it: {err}"
                );
                writeln!(out, "{line}")?;
                append_log_line(&log_path, &line);
            }
        }
    }

    // GitHub issue #274: the configured `[work.agent_env]` goes in front of
    // every attempt's own variables, which win a clash. Both the headless
    // spawn and the tmux-hosted window apply `env_set`.
    let agent_env = crate::work::agent_env::resolve(&config.agent_env);
    if !agent_env.is_empty() {
        let apply = |invocation: &mut AgentInvocation| {
            let own = std::mem::take(&mut invocation.env_set);
            invocation.env_set = crate::work::agent_env::with_agent_env(&agent_env, own);
        };
        apply(&mut invocation);
        for fallback in &mut fallbacks {
            apply(&mut fallback.invocation);
        }
    }

    std::fs::create_dir_all(&paths.state_dir)?;
    let out_json_path = paths.state_dir.join(format!("{wt_name}-{timestamp}.json"));

    Ok(PreparedRun {
        run_id,
        lane: lane.to_string(),
        ticket: request.ticket.clone(),
        wt_name,
        timestamp,
        worktree: wt_path,
        branch,
        invocation,
        out_json_path,
        fallbacks,
        status_on_pr: request
            .ticket
            .as_ref()
            .and(deps.status_on_pr.map(str::to_string)),
        done_marker,
    })
}

/// Errors that can occur while running [`prepare_review_fix`].
#[derive(Debug, Error)]
pub enum ReviewFixError {
    /// The worktree has uncommitted changes. See [`prepare_review_fix`]'s
    /// doc comment for why this check is kept even though (unlike
    /// [`prepare_run_lane`]'s freshly-branched worktree) this branch
    /// legitimately carries the PR's already-committed history.
    #[error(
        "worktree {} has uncommitted changes — resolve or stash them before dispatching a fix pass",
        .0.display()
    )]
    WorktreeDirty(PathBuf),

    /// A `git` shell-out failed.
    #[error(transparent)]
    Git(#[from] GitError),

    /// Telemetry deployment failed (see
    /// [`crate::agent::AgentRunner::deploy_telemetry`]).
    #[error(transparent)]
    Agent(#[from] AgentError),

    /// A run-state store operation failed.
    #[error(transparent)]
    RunStore(#[from] RunStoreError),

    /// A filesystem/output-write operation failed.
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    /// Serializing the generated hooks `--settings` JSON to disk failed.
    #[error("failed to serialize settings JSON: {0}")]
    SettingsJson(#[from] serde_json::Error),
}

/// Prepare a `tm review fix <KEY>` run (`crate::cli::review::fix`): the
/// `review-fix` analogue of [`prepare_run_lane`], for dispatching a Claude
/// fix pass over `vdiff`-captured review comments on a ticket's *existing*
/// lane-run worktree and branch — see
/// `docs/plans/board-vdiff-review-loop.md`.
///
/// Unlike [`prepare_run_lane`], this never provisions a worktree or cuts a
/// branch — both are already resolved by the caller (from the ticket's
/// latest `kind = "lane"` run row) and passed in as `worktree`/`branch`
/// unchanged. That collapses most of `prepare_run_lane`'s preflight, which
/// exists specifically to create a *new* branch off a *resolved* base:
///
/// - **Base-branch resolution, blocker stacking, worktree provisioning,
///   branch naming/cutting: dropped entirely.** None of them have anything
///   to resolve when there is no new branch to cut.
/// - **Prompt-file resolution: dropped.** The caller (`crate::cli::review::fix`)
///   builds `prompt` itself from the `vdiff --export-comments` markdown, not
///   from a lane's configured prompt file.
/// - **Dirty-worktree check: kept, but re-justified.** `prepare_run_lane`'s
///   version guards against a *previous run* leaving uncommitted work behind
///   on what is supposed to be a fresh branch. That framing does not apply
///   here — this branch legitimately has the PR's commits already on it —
///   but the underlying hazard is the same: uncommitted local changes (left
///   by an interrupted previous review-fix run, or picked up by hand while
///   reviewing in `vdiff`) would get silently folded into this fix pass's
///   session and attributed to it. So the check stays, just worded for this
///   case ([`ReviewFixError::WorktreeDirty`]) instead of reused verbatim.
/// - **Hook deployment, [`RunStore::start_run`],
///   [`RunStore::update_agent_repo`],
///   [`crate::agent::AgentRunner::build_invocation`]: kept unchanged**,
///   exactly as in `prepare_run_lane`. `repo` is the estimate-key repo to
///   stamp; see [`ExistingBranchRun::repo`].
///
/// Run rows are started with `kind = "review-fix"`, distinct from `"lane"`
/// so this run never shadows the ticket's lane run in
/// [`RunStore::latest_run_for_ticket_kind`] lookups — a second `tm review
/// fix` on the same ticket must resolve *its own* worktree/branch from the
/// lane run, not from a previous fix pass.
///
/// `pid` follows [`prepare_run_lane`]'s convention: `Some(current pid)` for
/// a foreground dispatch (this process is the driver and stays alive for
/// the whole run), `None` for a detached dispatch, whose caller re-execs the
/// same `tm work __supervise` supervisor [`prepare_run_lane`]'s detached path
/// uses (see `src/work/detach.rs`) — the supervisor only reads back a
/// [`PreparedRun`], so it has no idea (and no need to know) whether the run
/// it's supervising is a lane run or a review-fix run.
///
/// `admitted` is the caller's proof that the launch passed admission
/// (GitHub issue #149).
#[allow(clippy::too_many_arguments)]
pub fn prepare_review_fix(
    admitted: &crate::work::admission::Admitted,
    git: &dyn GitOps,
    run_store: &RunStore,
    clock: &dyn Clock,
    paths: &RunLanePaths,
    scope: &str,
    ticket: &str,
    lane: &str,
    repo: &str,
    worktree: &Path,
    branch: &str,
    prompt: String,
    model: String,
    pid: Option<u32>,
    mode: RunMode,
    runner: &dyn AgentRunner,
) -> Result<PreparedRun, ReviewFixError> {
    prepare_existing_branch_run(
        admitted,
        git,
        run_store,
        clock,
        paths,
        ExistingBranchRun {
            kind: "review-fix",
            scope,
            ticket,
            lane,
            repo,
            worktree,
            branch,
            prompt,
            model,
            pid,
            mode,
        },
        runner,
    )
}

/// What [`prepare_existing_branch_run`] starts: an agent run of `kind` on
/// a ticket's existing worktree and branch.
pub struct ExistingBranchRun<'a> {
    /// The run row's `kind`, e.g. `review-fix` or `auto-review`.
    pub kind: &'a str,
    /// See [`crate::runs::Run::scope`].
    pub scope: &'a str,
    /// The ticket key.
    pub ticket: &'a str,
    /// The ticket's lane.
    pub lane: &'a str,
    /// The `repo` half of the row's memory-estimate key, stamped with the
    /// runner's name through [`RunStore::update_agent_repo`] (GitHub issue
    /// #156). Callers pass the repo the ticket's lane row recorded, so a
    /// fix or review round keys on the same repo as the lane run it
    /// follows.
    pub repo: &'a str,
    /// The ticket's existing worktree.
    pub worktree: &'a Path,
    /// The ticket's existing branch.
    pub branch: &'a str,
    /// The agent's prompt.
    pub prompt: String,
    /// The model to pass, already resolved by the caller through
    /// [`crate::work::model::resolve_model`] (GitHub issue #143).
    pub model: String,
    /// See [`prepare_review_fix`]'s `pid`.
    pub pid: Option<u32>,
    /// Headless or interactive.
    pub mode: RunMode,
}

/// [`prepare_review_fix`]'s body for any run `kind`: the same clean-worktree
/// check, hook deployment, run row and invocation, with no worktree
/// provisioning and no branch cut. `tm review auto` (GitHub issue #124)
/// starts its review rounds through this as `kind = "auto-review"`.
///
/// # Errors
///
/// See [`prepare_review_fix`].
pub fn prepare_existing_branch_run(
    admitted: &crate::work::admission::Admitted,
    git: &dyn GitOps,
    run_store: &RunStore,
    clock: &dyn Clock,
    paths: &RunLanePaths,
    run: ExistingBranchRun<'_>,
    runner: &dyn AgentRunner,
) -> Result<PreparedRun, ReviewFixError> {
    let ExistingBranchRun {
        kind,
        scope,
        ticket,
        lane,
        repo,
        worktree,
        branch,
        prompt,
        model,
        pid,
        mode,
    } = run;
    if !git.status_is_clean(worktree)? {
        return Err(ReviewFixError::WorktreeDirty(worktree.to_path_buf()));
    }

    let settings_path = runner.deploy_telemetry(&paths.hooks_deploy_dir)?;

    let run_id = run_store.start_run(&StartRun {
        ticket: ticket.to_string(),
        scope: scope.to_string(),
        lane: lane.to_string(),
        worktree: worktree.to_string_lossy().into_owned(),
        branch: Some(branch.to_string()),
        pid,
        kind: kind.to_string(),
        log_path: None,
    })?;
    // Every agent row carries its estimate key, not just lane rows (GitHub
    // issue #156), so #149's admission can count and estimate this run too.
    run_store.update_agent_repo(run_id, runner.name(), repo)?;

    // See `prepare_run_lane`'s equivalent: an interactive session adopts its
    // pre-registered row by running `tm runs register` itself.
    let prompt = match mode {
        RunMode::Headless => prompt,
        RunMode::Interactive => interactive_prompt(kind, ticket, &prompt),
    };

    let invocation = runner.build_invocation(
        admitted,
        InvocationInputs {
            prompt,
            model,
            max_turns: None,
            permission_mode: None,
            settings_path,
            run_id: Some(run_id.to_string()),
            mode,
            tool_scope: crate::agent::ToolScope::Full,
        },
    );

    let (year, month, day, hour, min, sec) = clock.now_parts();
    let timestamp = naming::format_timestamp(year, month, day, hour, min, sec);
    std::fs::create_dir_all(&paths.state_dir)?;
    let wt_name = format!("{}-{kind}", ticket.to_lowercase());
    let out_json_path = paths.state_dir.join(format!("{wt_name}-{timestamp}.json"));

    Ok(PreparedRun {
        run_id,
        lane: lane.to_string(),
        ticket: Some(ticket.to_string()),
        wt_name,
        timestamp,
        worktree: worktree.to_path_buf(),
        branch: branch.to_string(),
        invocation,
        out_json_path,
        fallbacks: Vec::new(),
        status_on_pr: None,
        done_marker: None,
    })
}

/// Regex matching a GitHub pull-request URL in free-form text, mirroring
/// `work.ml`'s `grep -oE 'https://github[^ )]*/pull/[0-9]+'` fallback scrape
/// of the run's result text.
fn pr_url_regex() -> regex::Regex {
    regex::Regex::new(r"https://github[^\s)]*/pull/[0-9]+").expect("static regex is valid")
}

/// Resolve the PR URL for a finished run, mirroring `work.ml`'s
/// belt-and-suspenders order: prefer asking `gh` directly (accurate even if
/// the summary text never mentions the URL), then fall back to scraping the
/// first GitHub pull-request URL out of the run's result text. Both steps
/// degrade to `None` on any failure — a missing PR is the normal case for a
/// run that never opened one, never an error worth surfacing.
pub(crate) fn resolve_pr_url(
    gh: &dyn GhCli,
    branch: &str,
    result_text: Option<&str>,
) -> Option<String> {
    if let Ok(Some(url)) = gh.pr_url_for_branch(branch)
        && !url.is_empty()
    {
        return Some(url);
    }
    let text = result_text?;
    pr_url_regex().find(text).map(|m| m.as_str().to_string())
}

/// Records `usage`, the last usage snapshot one attempt's output carried, as
/// observed at `now`: upserts each window into `usage_snapshots` (source
/// `stream`), logs a `usage_snapshot` event on the run, and, when the server
/// said `rejected`, marks `agent` exhausted until the representative
/// window resets. That last step reuses `agent_windows`, so ADR-0008
/// routing skips the agent with no second code path. GitHub issue #129.
///
/// `now` is the finish time, not when claude emitted the event: the event
/// carries no timestamp of its own.
fn record_usage_snapshot(
    run_store: &RunStore,
    run_id: i64,
    agent: &str,
    usage: &crate::agent::UsageSnapshot,
    now: i64,
) -> Result<(), RunStoreError> {
    store_usage_snapshot(run_store, agent, usage, now, "stream")?;

    let windows: serde_json::Map<String, serde_json::Value> = usage
        .windows
        .iter()
        .map(|w| {
            (
                w.window.clone(),
                serde_json::json!({ "utilization": w.utilization, "resets_at": w.resets_at }),
            )
        })
        .collect();
    let detail = serde_json::json!({
        "agent": agent,
        "status": usage.status,
        "resets_at": usage.resets_at,
        "windows": windows,
    });
    run_store.add_event(run_id, "usage_snapshot", Some(&detail.to_string()))?;
    Ok(())
}

/// Upserts each of `usage`'s windows into `usage_snapshots` as observed at
/// `now` from `source` (`stream`, `probe`), and marks `agent` exhausted
/// until the reset when the server rejected the request. Shared by lane
/// runs ([`record_usage_snapshot`]) and usage admission's probe (GitHub
/// issue #114).
pub(crate) fn store_usage_snapshot(
    run_store: &RunStore,
    agent: &str,
    usage: &crate::agent::UsageSnapshot,
    now: i64,
    source: &str,
) -> Result<(), RunStoreError> {
    for window in &usage.windows {
        run_store.upsert_usage_snapshot(&crate::runs::UsageSnapshotRow {
            agent: agent.to_string(),
            window: window.window.clone(),
            utilization: window.utilization,
            resets_at: window.resets_at,
            observed_at: now,
            source: source.to_string(),
            status: usage.status.clone(),
        })?;
    }
    if usage.is_rejected()
        && let Some(until) = usage.resets_at
    {
        run_store.set_agent_exhausted_until(agent, until)?;
    }
    Ok(())
}

/// Steps 10-13 of the module doc's ported sequence: spawn the agent, wait,
/// parse its result, [`RunStore::finish_run`], and print the summary to
/// `out`. The one tail both `--fg` ([`run_lane_fg`]) and the detached
/// supervisor ([`supervise_run`]) call — per
/// `docs/plans/runner-port.md` §4, there is exactly one spawn-wait-parse
/// path, not one per run mode.
///
/// `gh` is used for the post-run PR-URL lookup (`gh pr list --head <branch>`,
/// falling back to scraping the result text — see [`resolve_pr_url`]),
/// ported from `work.ml`'s detached wrapper script so both `--fg` and
/// detached runs record `pr_url` the same way. `runner` is the adapter whose
/// [`AgentRunner::parse_outcome`] and [`AgentRunner::resume_command`] this
/// tail defers to — see GitHub issue #17.
///
/// `ticket_provider` is used only once a PR URL resolves for a ticketed run
/// carrying [`PreparedRun::status_on_pr`]: the ticket is then advisorily
/// moved there via [`crate::ticketing::reconcile_status`], after the run row
/// is finished, so a provider failure prints a warning but never fails the
/// run (GitHub issue #92). `None` skips the transition.
///
/// Every attempt whose outcome carries a usage snapshot has it recorded via
/// [`record_usage_snapshot`] (GitHub issue #129), before the rate-limit
/// fallback decision.
pub fn run_agent_and_finish(
    spawner: &dyn ProcessSpawner,
    gh: &dyn GhCli,
    run_store: &RunStore,
    ticket_provider: Option<&dyn TicketProvider>,
    prepared: &PreparedRun,
    runner: &dyn AgentRunner,
    out: &mut dyn Write,
) -> Result<RunLaneOutcome, RunLaneError> {
    // The attempt list (GitHub issue #54): the primary (`runner`,
    // `prepared.invocation`) first, then each `prepared.fallbacks` entry
    // resolved back to a live runner. A fallback whose `agent` string
    // doesn't parse is skipped with a warning rather than treated as
    // fatal — that should never happen from code `tm` itself writes (it's
    // always `AgentRunner::name()`), but a stale/foreign state file isn't
    // worth failing the run over.
    struct Attempt<'a> {
        runner: &'a dyn AgentRunner,
        invocation: &'a AgentInvocation,
    }
    let mut attempts: Vec<Attempt<'_>> = vec![Attempt {
        runner,
        invocation: &prepared.invocation,
    }];
    for fallback in &prepared.fallbacks {
        match crate::config::AgentKind::parse(&fallback.agent) {
            Some(kind) => attempts.push(Attempt {
                runner: crate::agent::routing::runner_for(kind),
                invocation: &fallback.invocation,
            }),
            None => {
                writeln!(
                    out,
                    "warning: skipping unrecognized fallback agent {:?}",
                    fallback.agent
                )?;
            }
        }
    }
    let last_attempt_index = attempts.len() - 1;

    // Spawn-wait-parse each attempt in turn. A rate-limited outcome with
    // another attempt still to try persists that agent's usage window and
    // falls through to the next attempt without finishing the run; every
    // other outcome (including a rate limit on the *last* attempt) is
    // terminal. See `docs/plans/gh-54-priority-routing.md`'s "Selection and
    // in-run fallback" section.
    let mut active_runner = runner;
    let mut status = None;
    let mut parsed = None;
    let mut all_attempts_rate_limited = false;
    for (index, attempt) in attempts.iter().enumerate() {
        // A fallback truncates the output stream and writes another
        // runner's format into it; the row says which.
        if index > 0 {
            run_store.update_agent(prepared.run_id, attempt.runner.name())?;
        }
        let attempt_status = spawner.spawn(SpawnRequest {
            program: &attempt.invocation.program,
            args: &attempt.invocation.args,
            env_set: &attempt.invocation.env_set,
            env_remove: &attempt.invocation.env_remove,
            current_dir: &prepared.worktree,
            stdout_path: &prepared.out_json_path,
        })?;
        let raw_result = std::fs::read_to_string(&prepared.out_json_path).unwrap_or_default();
        let attempt_parsed = attempt.runner.parse_outcome(&raw_result).ok();
        if let Some(usage) = attempt_parsed.as_ref().and_then(|o| o.usage.as_ref()) {
            record_usage_snapshot(
                run_store,
                prepared.run_id,
                attempt.runner.name(),
                usage,
                SystemClock.now_unix_secs(),
            )?;
        }
        let rate_limit = attempt_parsed.as_ref().and_then(|o| o.rate_limit.clone());

        if let Some(rate_limit) = rate_limit {
            let until = rate_limit
                .reset_at
                .unwrap_or_else(|| SystemClock.now_unix_secs() + DEFAULT_EXHAUSTED_HOLD_SECS);
            run_store.set_agent_exhausted_until(attempt.runner.name(), until)?;
            let detail = if index == last_attempt_index {
                format!(
                    "{} exhausted until {until}; no further agents to try",
                    attempt.runner.name()
                )
            } else {
                format!(
                    "{} exhausted until {until}, falling back to {}",
                    attempt.runner.name(),
                    attempts[index + 1].runner.name()
                )
            };
            run_store.add_event(prepared.run_id, "rate_limited", Some(&detail))?;
            writeln!(out, "{detail}")?;

            if index != last_attempt_index {
                continue;
            }
            all_attempts_rate_limited = true;
        }

        active_runner = attempt.runner;
        status = Some(attempt_status);
        parsed = attempt_parsed;
        break;
    }
    // `attempts` always has at least the primary attempt, and every
    // iteration either `continue`s (only possible before the last index) or
    // `break`s having set `status`, so this always ends up populated.
    let status = status.expect("run_agent_and_finish attempted at least one agent");
    let runner = active_runner;

    // Parse the outcome and classify the run's terminal status. A non-zero
    // exit is always Failed, regardless of what (if anything) the result
    // says -- that's an unambiguous signal from the process itself. Every
    // attempt having hit its usage limit is also unambiguously Failed,
    // overriding whatever `is_error` the last (still rate-limited) attempt
    // happened to report. Otherwise:
    //
    // - Result parsed and `is_error` was explicit -> Failed/Done, exactly as
    //   before.
    // - Result failed to parse (or had no usable session_id) -> Interrupted:
    //   we genuinely don't know what happened, which is a different claim
    //   than "the agent failed".
    // - Result parsed but `is_error` was entirely absent -> Interrupted, not
    //   Done. This is the fix for the bug this variant exists for: a mid-run
    //   event that ends the turn gracefully (exit 0) without ever writing an
    //   `is_error` field -- e.g. a usage-limit forced model switch -- used to
    //   default straight to `Done` via `unwrap_or(false)`. See
    //   `RunStatus::Interrupted`'s doc comment and
    //   `AgentRunner::parse_outcome`'s tests for the exact contract.
    let run_status = if all_attempts_rate_limited || !status.success() {
        RunStatus::Failed
    } else {
        match parsed.as_ref().map(|o| o.is_error) {
            Some(Some(true)) => RunStatus::Failed,
            Some(Some(false)) => RunStatus::Done,
            Some(None) | None => RunStatus::Interrupted,
        }
    };
    let is_error = run_status != RunStatus::Done;
    if run_status == RunStatus::Done {
        run_store.clear_agent_window(runner.name())?;
    }

    // Finish the tracked run.
    let model_usage_json = parsed
        .as_ref()
        .and_then(|o| o.model_usage.as_ref())
        .and_then(|m| serde_json::to_string(m).ok());
    let pr_url = resolve_pr_url(
        gh,
        &prepared.branch,
        parsed.as_ref().and_then(|o| o.result.as_deref()),
    );
    let has_pr = pr_url.is_some();
    // Only a non-zero exit or an explicit `is_error: true` (both folded into
    // `run_status == Failed` above) may clobber a status the in-session
    // agent already set for itself via `tm runs finish` -- a crashed run is
    // never actually "blocked" or "done". The supervisor's own inferred
    // `Done`/`Interrupted` must defer to an already-terminal row instead.
    // See `RunStore::finish_run_from_supervisor`'s doc comment and the
    // regression this exists for: an agent ending its own run with
    // `--status blocked --blocker "..."` before `claude -p` exits 0, only
    // for this unconditional write to silently overwrite it back to `Done`.
    let force_status = run_status == RunStatus::Failed;
    run_store.finish_run_from_supervisor(
        prepared.run_id,
        &FinishRun {
            status: run_status,
            exit_code: status.code(),
            session_id: parsed.as_ref().map(|o| o.session_id.clone()),
            cost_usd: parsed.as_ref().and_then(|o| o.cost_usd),
            num_turns: parsed.as_ref().and_then(|o| o.num_turns).map(|t| t as i64),
            blocker: None,
            pr_url,
            transcript: Some(prepared.out_json_path.to_string_lossy().into_owned()),
            model_usage: model_usage_json,
            findings_count: None,
        },
        force_status,
    )?;

    apply_status_on_pr(ticket_provider, prepared, has_pr, out)?;

    // Print the summary, mirroring work.ml's final printf block.
    let session_id = parsed.as_ref().map(|o| o.session_id.clone());
    let turns = parsed
        .as_ref()
        .and_then(|o| o.num_turns)
        .map(|t| t.to_string())
        .unwrap_or_default();
    let cost = parsed
        .as_ref()
        .and_then(|o| o.cost_usd)
        .map(|c| c.to_string())
        .unwrap_or_default();
    let summary = if all_attempts_rate_limited {
        format!(
            "Every configured agent hit its usage limit ({} attempt{} tried); see the run's events for the fallback trail.",
            attempts.len(),
            if attempts.len() == 1 { "" } else { "s" }
        )
    } else {
        parsed
            .as_ref()
            .and_then(|o| o.result.clone())
            .unwrap_or_default()
    };

    writeln!(out)?;
    writeln!(out, "lane      {}", prepared.lane)?;
    writeln!(out, "worktree  {}", prepared.worktree.display())?;
    writeln!(out, "branch    {}", prepared.branch)?;
    writeln!(out, "session   {}", session_id.clone().unwrap_or_default())?;
    writeln!(out, "turns     {turns}")?;
    writeln!(out, "cost      ${cost}")?;
    writeln!(out, "error     {is_error}")?;
    writeln!(out)?;
    if let Some(session_id) = &session_id {
        writeln!(out, "resume:   {}", runner.resume_command(session_id))?;
    }
    writeln!(out, "summary:")?;
    write!(out, "{summary}")?;

    Ok(RunLaneOutcome {
        run_id: prepared.run_id,
        is_error,
        worktree: prepared.worktree.clone(),
        branch: prepared.branch.clone(),
        session_id,
    })
}

/// Advisorily moves a finished run's ticket to its `status_on_pr` once the
/// run has a PR (GitHub issue #92). `tm pr create` is the only other place
/// `status_on_pr` fires, so a run whose agent opened its PR with plain
/// `gh pr create` would otherwise leave its ticket wherever run start left
/// it. Advisory, like `status_on_run_start` in [`prepare_run_lane`]: the run
/// is already recorded, a ticket already in the target status (say, `tm pr
/// create` moved it) is silent, and a failure only warns. `out` is the run
/// log for a detached run, so both lines land there. Shared by
/// [`run_agent_and_finish`] and, for an unattended interactive lane,
/// [`crate::work::lane_await::await_lane`] (GitHub issue #184).
pub(crate) fn apply_status_on_pr(
    ticket_provider: Option<&dyn TicketProvider>,
    prepared: &PreparedRun,
    has_pr: bool,
    out: &mut dyn Write,
) -> io::Result<()> {
    if let (true, Some(provider), Some(ticket), Some(target)) = (
        has_pr,
        ticket_provider,
        prepared.ticket.as_deref(),
        prepared.status_on_pr.as_deref(),
    ) {
        match crate::ticketing::reconcile_status(provider, ticket, target) {
            crate::ticketing::StatusTransition::Applied(status) => {
                writeln!(out, "moved {ticket} to {status}")?;
            }
            crate::ticketing::StatusTransition::AlreadyInStatus(_) => {}
            crate::ticketing::StatusTransition::Warning(message) => {
                writeln!(
                    out,
                    "warning: could not move {ticket} to \"{target}\" after its PR opened: {message}"
                )?;
            }
        }
    }
    Ok(())
}

/// The detached supervisor's core: record this process's own pid on the
/// already-created run row (see [`prepare_run_lane`]'s doc comment on why
/// the pid recorded at `start_run` time is `None` for this path), then run
/// the same spawn-wait-parse-finish tail `--fg` uses.
///
/// This is everything `src/work/detach.rs`'s hidden `tm work __supervise`
/// subcommand does once it has deserialized its [`PreparedRun`] state file —
/// factored out here (rather than living in `detach.rs`) so it can be
/// exercised with fakes exactly like [`run_lane_fg`], with no process
/// re-exec, setsid, or file I/O involved in the test.
///
/// `watch_armer` is `Some` when `[work.review_watch].auto_arm` is on (GitHub
/// issue #118): a ticketed run that finished with a PR then gets its
/// `tm pr watch` started here, the same point `status_on_pr` is applied —
/// see [`auto_arm_watch`]. This covers lane runs and `tm review fix` passes
/// alike, since both are supervised by this one function, so a fix pass
/// re-arms bot review on its new push. `--fg` runs and attended interactive
/// runs never reach it: such a run ends through `tm runs finish`, which is
/// not hooked, the same gap `status_on_pr` has (GitHub issue #92). An
/// unattended interactive lane (`tm work run --unattended`) gets the same
/// tail from [`crate::work::lane_await::await_lane`] once its agent writes
/// its done marker (GitHub issue #184).
///
/// `review_starter` starts `tm review auto` for a lane run that finished
/// with a PR while its scope's autopilot flag is on (GitHub issue #145), so
/// the thatch review never waits on a review bot; see
/// [`autopilot_start_review`]. The watch is still armed when `auto_arm` is
/// on, but under autopilot it only records what the bots said.
#[allow(clippy::too_many_arguments)]
pub fn supervise_run(
    spawner: &dyn ProcessSpawner,
    gh: &dyn GhCli,
    run_store: &RunStore,
    ticket_provider: Option<&dyn TicketProvider>,
    prepared: &PreparedRun,
    supervisor_pid: u32,
    runner: &dyn AgentRunner,
    watch_armer: Option<&dyn WatchArmer>,
    review_starter: Option<&dyn AutoReviewStarter>,
    out: &mut dyn Write,
) -> Result<RunLaneOutcome, RunLaneError> {
    run_store.update_pid(prepared.run_id, supervisor_pid)?;
    let outcome = run_agent_and_finish(
        spawner,
        gh,
        run_store,
        ticket_provider,
        prepared,
        runner,
        out,
    )?;
    post_pr_tail(run_store, watch_armer, review_starter, prepared, out)?;
    Ok(outcome)
}

/// What runs after a lane's row is finished and its `status_on_pr` is
/// applied: `tm pr watch` when `watch_armer` is given, then `tm review
/// auto` when `review_starter` is. Shared by the headless supervisor
/// ([`supervise_run`]) and the unattended interactive lane's awaiter
/// (`crate::work::lane_await::await_lane`), so a new post-PR step lands in
/// both.
pub fn post_pr_tail(
    run_store: &RunStore,
    watch_armer: Option<&dyn WatchArmer>,
    review_starter: Option<&dyn AutoReviewStarter>,
    prepared: &PreparedRun,
    out: &mut dyn Write,
) -> Result<(), RunLaneError> {
    if let Some(armer) = watch_armer {
        auto_arm_watch(run_store, armer, prepared, out)?;
    }
    if let Some(starter) = review_starter {
        autopilot_start_review(run_store, starter, prepared, out)?;
    }
    Ok(())
}

/// Event kind [`autopilot_start_review`] records on the lane run. Its
/// detail is `started tm review auto` or `failed: <message>`.
pub const AUTOPILOT_REVIEW_EVENT: &str = "autopilot_review";

/// Starts a detached `tm review auto` for a ticket (GitHub issue #145).
/// Behind a trait so [`supervise_run`] can be tested without spawning
/// anything; the production implementation is
/// `crate::cli::pr::DetachedAutoReviewLauncher`.
pub trait AutoReviewStarter {
    /// Start the auto-review loop for `ticket` from `working_dir`, without
    /// waiting for it. The error is only ever shown to a human.
    fn start(&self, ticket: &str, working_dir: &Path) -> Result<(), String>;
}

/// Start `tm review auto` for a finished, ticketed lane run whose row has a
/// PR, when its scope's autopilot flag is on, recording an
/// [`AUTOPILOT_REVIEW_EVENT`] on the run either way it goes. Keyed on the
/// flag rather than on how the lane was launched, so a hand-started lane
/// takes this path too while autopilot is on. `tm review auto` refuses a
/// second loop itself, so no dedup is needed here. A failed start only
/// warns: the run itself is already recorded.
pub(crate) fn autopilot_start_review(
    run_store: &RunStore,
    starter: &dyn AutoReviewStarter,
    prepared: &PreparedRun,
    out: &mut dyn Write,
) -> Result<(), RunLaneError> {
    let Some(ticket) = prepared.ticket.as_deref() else {
        return Ok(());
    };
    let Some(run) = run_store.run_by_id(prepared.run_id)? else {
        return Ok(());
    };
    if run.kind != "lane" || run.pr_url.is_none() || !run_store.autopilot_enabled(&run.scope)? {
        return Ok(());
    }

    match starter.start(ticket, &prepared.worktree) {
        Ok(()) => {
            run_store.add_event(
                prepared.run_id,
                AUTOPILOT_REVIEW_EVENT,
                Some("started tm review auto"),
            )?;
            writeln!(out, "started tm review auto for {ticket}")?;
        }
        Err(message) => {
            let detail = format!("failed: {message}");
            run_store.add_event(prepared.run_id, AUTOPILOT_REVIEW_EVENT, Some(&detail))?;
            writeln!(
                out,
                "warning: could not start tm review auto for {ticket}: {message}"
            )?;
        }
    }
    Ok(())
}

/// Starts a detached `tm pr watch` for a ticket (GitHub issue #118). Behind
/// a trait so [`supervise_run`] can be tested without spawning anything; the
/// production implementation is `crate::cli::pr::DetachedWatchArmer`.
pub trait WatchArmer {
    /// Start watching `ticket`'s PR from `working_dir`, without waiting for
    /// the watcher. The error is only ever shown to a human, so it is a
    /// message rather than a typed error.
    fn arm(&self, ticket: &str, working_dir: &Path) -> Result<(), String>;
}

/// Arm `tm pr watch` for a finished, ticketed run whose row has a PR,
/// recording an `auto_arm` event on the run either way it goes. Skipped,
/// with an event, when a `review-watch` run for the ticket is already
/// running. `tm pr watch` dedups too, but checking here keeps a duplicate
/// spawn from appending a refusal to the watcher's log. A failed arm only
/// warns: the run itself is already recorded.
pub(crate) fn auto_arm_watch(
    run_store: &RunStore,
    armer: &dyn WatchArmer,
    prepared: &PreparedRun,
    out: &mut dyn Write,
) -> Result<(), RunLaneError> {
    let Some(ticket) = prepared.ticket.as_deref() else {
        return Ok(());
    };
    let Some(run) = run_store.run_by_id(prepared.run_id)? else {
        return Ok(());
    };
    if run.pr_url.is_none() {
        return Ok(());
    }

    if let Some(existing) =
        run_store.latest_run_for_ticket_kind(Some(&run.scope), ticket, Some("review-watch"))?
        && existing.status == RunStatus::Running
    {
        let detail = format!("already watching (run {})", existing.id);
        run_store.add_event(prepared.run_id, "auto_arm", Some(&detail))?;
        return Ok(());
    }

    match armer.arm(ticket, &prepared.worktree) {
        Ok(()) => {
            run_store.add_event(prepared.run_id, "auto_arm", Some("armed tm pr watch"))?;
            writeln!(out, "armed tm pr watch for {ticket}")?;
        }
        Err(message) => {
            let detail = format!("failed: {message}");
            run_store.add_event(prepared.run_id, "auto_arm", Some(&detail))?;
            writeln!(
                out,
                "warning: could not arm tm pr watch for {ticket}: {message}"
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::claude::ClaudeRunner;
    use crate::agent::opencode::OpencodeRunner;
    use crate::blocker_stacking::InFlightRun;
    use crate::config::LaneConfig;
    use crate::github::gh_cli::FakeGhCli;
    use crate::github::gh_cli::{PrLifecycle, PrSummary};
    use crate::jira::fake::FakeJiraClient;
    use crate::runs::RunStore;
    use crate::ticketing::types::{
        Issue, IssueFields, IssueLink, IssueLinkType, LinkedIssue, LinkedIssueFields, Status,
        StatusCategory, Transition,
    };
    use crate::work::git::FakeGitOps;
    use crate::work::runner::FakeProcessSpawner;
    use std::collections::BTreeMap;
    use std::sync::OnceLock;
    use tempfile::TempDir;

    #[test]
    fn fake_clock_now_unix_secs_is_deterministic_and_matches_a_known_epoch() {
        // 2026-08-06 09:05:03 UTC, cross-checked against `date -u -d
        // '2026-08-06 09:05:03' +%s`.
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        assert_eq!(clock.now_unix_secs(), 1_786_007_103);
    }

    #[test]
    fn fake_clock_now_unix_secs_advances_with_its_components() {
        let earlier = FakeClock((2026, 8, 6, 9, 5, 3));
        let later = FakeClock((2026, 8, 6, 9, 5, 4));
        assert_eq!(later.now_unix_secs(), earlier.now_unix_secs() + 1);
    }

    /// A [`BackendIdentityResolver`] test double that resolves every
    /// directory to the same, fixed identity, regardless of what's asked.
    /// Used by the many `prepare_run_lane`/`run_lane_fg` tests below that
    /// aren't exercising the backend-compatibility preflight itself (see
    /// [`compatible_test_identity`]/[`compatible_test_resolver`]) — they
    /// don't need to care what directory the lane happens to be in, only
    /// that it's always reported compatible.
    struct AlwaysBackendIdentityResolver(BackendIdentity);

    impl BackendIdentityResolver for AlwaysBackendIdentityResolver {
        fn resolve(&self, _dir: &Path) -> Result<BackendIdentity, ConfigError> {
            Ok(self.0.clone())
        }
    }

    /// The fixed identity [`compatible_test_resolver`] always resolves to,
    /// shared with every test's `current_backend_identity` so the
    /// preflight's equality check always passes for tests that don't care
    /// about it.
    fn compatible_test_identity() -> &'static BackendIdentity {
        static IDENTITY: OnceLock<BackendIdentity> = OnceLock::new();
        IDENTITY.get_or_init(|| BackendIdentity::Jira {
            base_url: String::new(),
            project_key: String::new(),
        })
    }

    fn compatible_test_resolver() -> &'static dyn BackendIdentityResolver {
        static RESOLVER: OnceLock<AlwaysBackendIdentityResolver> = OnceLock::new();
        RESOLVER.get_or_init(|| AlwaysBackendIdentityResolver(compatible_test_identity().clone()))
    }

    /// A minimal Jira issue fixture with `summary` as its only field of
    /// interest to these tests — see [`resolve_ticket_slug`].
    fn issue(key: &str, summary: &str) -> Issue {
        Issue {
            key: key.to_string(),
            fields: IssueFields {
                summary: summary.to_string(),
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

    /// A `Blocks`-type inward link naming `blocker_key` as blocking the
    /// issue this is attached to (see [`IssueLink`]'s doc comment on
    /// direction) — the shape [`direct_blockers`]/[`resolve_blocker_stacking`]
    /// read. `blocker_status_category` lets tests seed a Jira status that
    /// disagrees with PR state, since PR state (not Jira status) is what
    /// resolve_blocker_stacking's decision table consults.
    fn blocks_link(blocker_key: &str, blocker_status_category: &str) -> IssueLink {
        IssueLink {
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
                            key: blocker_status_category.to_string(),
                        },
                    },
                },
            }),
            outward_issue: None,
        }
    }

    fn pr_summary(number: u64, head_ref_name: &str, lifecycle: PrLifecycle) -> PrSummary {
        PrSummary {
            number,
            head_ref_name: head_ref_name.to_string(),
            head_ref_oid: String::new(),
            base_ref_name: String::new(),
            lifecycle,
            updated_at: "2026-08-06T00:00:00Z".to_string(),
        }
    }

    fn lane_config(repo: &str) -> LaneConfig {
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

    fn config_with_lane(name: &str, lane: LaneConfig, worktree_root: &Path) -> WorkConfig {
        let mut lanes = BTreeMap::new();
        lanes.insert(name.to_string(), lane);
        WorkConfig {
            build_slots: None,
            worktree_root: Some(worktree_root.to_string_lossy().into_owned()),
            default_model: None,
            default_max_turns: None,
            default_permission_mode: None,
            tmux_windows: vec![],
            tmux_primary_window: None,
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

    fn canned_json() -> String {
        r#"{"session_id":"sess-1","total_cost_usd":0.5,"num_turns":3,"is_error":false,"result":"opened https://github.com/example/repo/pull/1"}"#.to_string()
    }

    #[test]
    fn sanitize_branch_owner_strips_disallowed_characters() {
        assert_eq!(sanitize_branch_owner("  jowi dev!!  "), "jowidev");
        assert_eq!(sanitize_branch_owner("jowi-dev_1.2"), "jowi-dev_1.2");
    }

    #[test]
    fn resolve_branch_owner_prefers_git_config_j_branch_owner() {
        let git = FakeGitOps::new().with_config_value("j.branchOwner", "from-git-config");
        let gh = FakeGhCli::new().with_current_user_login(Ok(Some("from-gh".to_string())));
        assert_eq!(
            resolve_branch_owner(&git, &gh, Path::new("/repo"), &ClaudeRunner),
            "from-git-config"
        );
    }

    #[test]
    fn resolve_branch_owner_falls_back_to_gh_login_when_git_config_unset() {
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new().with_current_user_login(Ok(Some("from-gh".to_string())));
        assert_eq!(
            resolve_branch_owner(&git, &gh, Path::new("/repo"), &ClaudeRunner),
            "from-gh"
        );
    }

    #[test]
    fn resolve_branch_owner_falls_back_to_github_user_config() {
        let git = FakeGitOps::new().with_config_value("github.user", "from-github-user");
        let gh = FakeGhCli::new();
        assert_eq!(
            resolve_branch_owner(&git, &gh, Path::new("/repo"), &ClaudeRunner),
            "from-github-user"
        );
    }

    #[test]
    fn resolve_branch_owner_falls_back_to_claude_when_nothing_resolves() {
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        assert_eq!(
            resolve_branch_owner(&git, &gh, Path::new("/repo"), &ClaudeRunner),
            "claude"
        );
    }

    #[test]
    fn resolve_prompt_path_resolves_relative_lane_prompt_against_repo_root() {
        assert_eq!(
            resolve_prompt_path(
                "mylane",
                None,
                Some(".tskmstr/prompts/mylane-lane.md"),
                Path::new("/repo"),
                Path::new("/home/j"),
                &ClaudeRunner,
            ),
            PathBuf::from("/repo/.tskmstr/prompts/mylane-lane.md")
        );
    }

    #[test]
    fn resolve_prompt_path_leaves_absolute_and_tilde_lane_prompts_alone() {
        assert_eq!(
            resolve_prompt_path(
                "mylane",
                None,
                Some("/elsewhere/lane.md"),
                Path::new("/repo"),
                Path::new("/home/j"),
                &ClaudeRunner,
            ),
            PathBuf::from("/elsewhere/lane.md")
        );
        assert_eq!(
            resolve_prompt_path(
                "mylane",
                None,
                Some("~/prompts/lane.md"),
                Path::new("/repo"),
                Path::new("/home/j"),
                &ClaudeRunner,
            ),
            PathBuf::from("/home/j/prompts/lane.md")
        );
    }

    #[test]
    fn resolve_prompt_path_keeps_cli_override_relative_to_cwd() {
        assert_eq!(
            resolve_prompt_path(
                "mylane",
                Some("scratch.md"),
                Some(".tskmstr/prompts/mylane-lane.md"),
                Path::new("/repo"),
                Path::new("/home/j"),
                &ClaudeRunner,
            ),
            PathBuf::from("scratch.md")
        );
    }

    #[test]
    fn resolve_prompt_path_falls_back_to_home_claude_prompts() {
        assert_eq!(
            resolve_prompt_path(
                "mylane",
                None,
                None,
                Path::new("/repo"),
                Path::new("/home/j"),
                &ClaudeRunner,
            ),
            PathBuf::from("/home/j/.claude/prompts/mylane.md")
        );
    }

    fn setup() -> (TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let worktree_root = tmp.path().join("Worktrees");
        let prompt_dir = home.join(".claude/prompts");
        std::fs::create_dir_all(&prompt_dir).unwrap();
        let prompt_path = prompt_dir.join("mylane.md");
        std::fs::write(&prompt_path, "Do the lane thing.").unwrap();
        (tmp, home, repo_root, worktree_root, prompt_path)
    }

    #[test]
    fn run_lane_fg_reaches_done_and_prints_summary_on_success() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home: home.clone(),
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        assert!(!outcome.is_error);
        assert_eq!(outcome.session_id, Some("sess-1".to_string()));

        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Done);
        assert_eq!(run.lane, "mylane");
        assert_eq!(run.branch, Some(outcome.branch.clone()));

        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("lane      mylane"));
        assert!(printed.contains("session   sess-1"));
        assert!(printed.contains("error     false"));
        assert!(printed.contains("resume:   claude --resume sess-1"));

        // Spawn argv/env/cwd/stdout path were exactly what run_lane_fg built.
        let recorded = spawner.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let call = &recorded[0];
        assert_eq!(call.program, "claude");
        assert!(call.args.contains(&"-p".to_string()));
        assert_eq!(call.current_dir, outcome.worktree);
        assert!(call.env_remove.contains(&"ANTHROPIC_API_KEY".to_string()));
    }

    #[test]
    fn run_lane_fg_nonzero_exit_marks_run_failed() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::with_exit_code(canned_json(), 1);
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        assert!(outcome.is_error);
        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Failed);

        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("error     true"));
    }

    #[test]
    fn run_lane_fg_is_error_true_in_json_marks_run_failed_even_on_zero_exit() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let json = r#"{"session_id":"sess-1","is_error":true,"result":"blocked"}"#;
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(json.to_string());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        assert!(outcome.is_error);
    }

    #[test]
    fn run_lane_fg_absent_is_error_on_zero_exit_marks_run_interrupted() {
        // The usage-runout bug this variant exists to fix: `claude` exits 0
        // and writes valid result JSON, but the JSON never got an
        // `is_error` field at all (rather than an explicit `false`). That
        // must not be treated as a confirmed `Done` -- it's ambiguous.
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let json = r#"{"session_id":"sess-1","result":"partial work"}"#;
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(json.to_string());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        assert!(outcome.is_error);
        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Interrupted);
    }

    #[test]
    fn run_lane_fg_unparseable_result_json_on_zero_exit_marks_run_interrupted() {
        // Malformed/missing-session-id JSON is ambiguous, not a confirmed
        // agent failure -- Interrupted, not Failed.
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success("not json".to_string());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        assert!(outcome.is_error);
        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Interrupted);
    }

    #[test]
    fn run_lane_fg_nonzero_exit_with_absent_is_error_still_marks_failed() {
        // A non-zero exit is an unambiguous failure signal from the process
        // itself, regardless of what (if anything) the JSON says -- it must
        // win over the "absent is_error -> Interrupted" rule.
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let json = r#"{"session_id":"sess-1","result":"partial work"}"#;
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::with_exit_code(json.to_string(), 1);
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        assert!(outcome.is_error);
        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Failed);
    }

    /// The regression this suite exists for: the in-session agent
    /// deliberately finishes its own run (`tm runs finish <id> --status
    /// blocked --blocker "..."`) before `claude -p` exits 0. The
    /// supervisor's own `run_agent_and_finish` tail must not clobber that
    /// status back to `Done` -- but it should still fill in the telemetry
    /// (turns, cost, session id) that only it can observe, since the
    /// session-set outcome leaves those fields `None`.
    #[test]
    fn run_agent_and_finish_preserves_session_set_blocked_status_on_zero_exit() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let prepare_spawner = FakeProcessSpawner::success(canned_json());

        let prepare_deps = RunLaneDeps {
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut prepare_out = Vec::new();

        let prepared = prepare_run_lane(
            &prepare_deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut prepare_out,
        )
        .unwrap();

        // The in-session agent finishes its own run before `claude -p`
        // exits.
        run_store
            .finish_run(
                prepared.run_id,
                &FinishRun {
                    status: RunStatus::Blocked,
                    blocker: Some("waiting on AX-408 / PR #490".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        // `claude -p` then exits 0 with an `is_error: false` result -- the
        // supervisor thinks this run is `Done`.
        let supervisor_spawner = FakeProcessSpawner::success(canned_json());
        let mut supervisor_out = Vec::new();

        run_agent_and_finish(
            &supervisor_spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut supervisor_out,
        )
        .unwrap();

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Blocked);
        assert_eq!(run.blocker.as_deref(), Some("waiting on AX-408 / PR #490"));
        // Telemetry only the supervisor can observe is still recorded.
        assert_eq!(run.session_id.as_deref(), Some("sess-1"));
        assert_eq!(run.num_turns, Some(3));
        assert_eq!(run.cost_usd, Some(0.5));
    }

    /// Precedence must still hold in the other direction: a non-zero exit
    /// is an unambiguous crash signal and must mark the run `Failed` even
    /// if the in-session agent already set some other status for itself.
    #[test]
    fn run_agent_and_finish_nonzero_exit_overrides_session_set_status_to_failed() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let prepare_spawner = FakeProcessSpawner::success(canned_json());

        let prepare_deps = RunLaneDeps {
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut prepare_out = Vec::new();

        let prepared = prepare_run_lane(
            &prepare_deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut prepare_out,
        )
        .unwrap();

        run_store
            .finish_run(
                prepared.run_id,
                &FinishRun {
                    status: RunStatus::Blocked,
                    blocker: Some("waiting on something".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let supervisor_spawner = FakeProcessSpawner::with_exit_code(canned_json(), 1);
        let mut supervisor_out = Vec::new();

        run_agent_and_finish(
            &supervisor_spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut supervisor_out,
        )
        .unwrap();

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Failed);
    }

    /// Same precedence rule for the `Interrupted` classification added
    /// alongside the absent/unparseable `is_error` handling: it must not
    /// override a status the in-session agent already set, since an
    /// ambiguous exit-0-but-no-`is_error` result is a weaker signal than a
    /// deliberate `tm runs finish` call.
    #[test]
    fn run_agent_and_finish_does_not_interrupt_a_session_set_blocked_status() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let prepare_spawner = FakeProcessSpawner::success(canned_json());

        let prepare_deps = RunLaneDeps {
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut prepare_out = Vec::new();

        let prepared = prepare_run_lane(
            &prepare_deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut prepare_out,
        )
        .unwrap();

        run_store
            .finish_run(
                prepared.run_id,
                &FinishRun {
                    status: RunStatus::Blocked,
                    blocker: Some("waiting on something".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        // Exit 0, but the JSON never got an `is_error` field at all -- the
        // supervisor would classify this as `Interrupted` on a fresh run.
        let json = r#"{"session_id":"sess-1","result":"partial work"}"#;
        let supervisor_spawner = FakeProcessSpawner::success(json.to_string());
        let mut supervisor_out = Vec::new();

        run_agent_and_finish(
            &supervisor_spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut supervisor_out,
        )
        .unwrap();

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Blocked);
    }

    // --- GH-54: in-run priority-routing fallback ---

    fn claude_rate_limited_json_with_epoch() -> String {
        r#"{"session_id":"sess-claude","is_error":false,"result":"Claude AI usage limit reached|1758600000"}"#.to_string()
    }

    fn claude_rate_limited_json_without_epoch() -> String {
        r#"{"session_id":"sess-claude","is_error":true,"result":"You've hit your usage limit reached for this session, try again later."}"#.to_string()
    }

    fn opencode_success_json() -> String {
        [
            r#"{"type":"step_finish","timestamp":1,"sessionID":"ses-opencode","part":{"cost":0.2,"tokens":{"input":5,"output":5}}}"#,
            r#"{"type":"text","timestamp":2,"sessionID":"ses-opencode","part":{"text":"done via opencode"}}"#,
        ]
        .join("\n")
    }

    fn opencode_rate_limited_json() -> String {
        r#"{"type":"error","timestamp":1,"sessionID":"ses-opencode","error":{"name":"RateLimitError","data":{"message":"rate limit exceeded"}}}"#.to_string()
    }

    /// Prepares a lane run configured with `claude` preferred and
    /// `opencode` as its sole fallback (GitHub issue #54), returning the
    /// owned fixtures the caller's `run_agent_and_finish` call needs —
    /// `TempDir` included, so it isn't dropped (and its directory removed)
    /// before the test runs.
    fn prepare_run_with_opencode_fallback() -> (TempDir, FakeGhCli, RunStore, PreparedRun) {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let prepare_spawner = FakeProcessSpawner::success(canned_json());

        let prepare_deps = RunLaneDeps {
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
            fallback_runners: vec![&OpencodeRunner],
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut prepare_out = Vec::new();

        let prepared = prepare_run_lane(
            &prepare_deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut prepare_out,
        )
        .unwrap();
        assert_eq!(
            prepared.fallbacks.len(),
            1,
            "sanity: one opencode fallback planned"
        );

        (tmp, gh, run_store, prepared)
    }

    #[test]
    fn run_agent_and_finish_falls_back_to_opencode_when_claude_is_rate_limited() {
        let (_tmp, gh, run_store, prepared) = prepare_run_with_opencode_fallback();

        let spawner = FakeProcessSpawner::sequence(vec![
            (claude_rate_limited_json_with_epoch(), 0),
            (opencode_success_json(), 0),
        ]);
        let mut out = Vec::new();

        let outcome = run_agent_and_finish(
            &spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut out,
        )
        .unwrap();

        assert!(!outcome.is_error);
        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Done);
        assert_eq!(run.session_id.as_deref(), Some("ses-opencode"));
        assert_eq!(
            run.agent.as_deref(),
            Some("opencode"),
            "the row names the agent that actually ran"
        );

        assert_eq!(
            run_store.agent_exhausted_until("claude").unwrap(),
            Some(1758600000)
        );

        let events = run_store.events_for_run(prepared.run_id).unwrap();
        assert!(events.iter().any(|e| {
            e.kind == "rate_limited"
                && e.detail
                    .as_deref()
                    .is_some_and(|d| d.contains("claude") && d.contains("opencode"))
        }));

        let output = String::from_utf8(out).unwrap();
        assert!(output.to_lowercase().contains("falling back"));
        // The finished run's summary/resume must reflect the active
        // (opencode) attempt, not the originally preferred claude.
        assert!(output.contains("opencode --session ses-opencode"));
    }

    #[test]
    fn run_agent_and_finish_rate_limit_without_reset_epoch_holds_for_the_default_window() {
        let (_tmp, gh, run_store, prepared) = prepare_run_with_opencode_fallback();

        let spawner = FakeProcessSpawner::sequence(vec![
            (claude_rate_limited_json_without_epoch(), 0),
            (opencode_success_json(), 0),
        ]);
        let mut out = Vec::new();

        let before = SystemClock.now_unix_secs();
        run_agent_and_finish(
            &spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut out,
        )
        .unwrap();
        let after = SystemClock.now_unix_secs();

        let until = run_store.agent_exhausted_until("claude").unwrap().unwrap();
        assert!(
            until >= before + crate::agent::routing::DEFAULT_EXHAUSTED_HOLD_SECS
                && until <= after + crate::agent::routing::DEFAULT_EXHAUSTED_HOLD_SECS,
            "expected `until` ({until}) within [{}, {}]",
            before + crate::agent::routing::DEFAULT_EXHAUSTED_HOLD_SECS,
            after + crate::agent::routing::DEFAULT_EXHAUSTED_HOLD_SECS
        );
    }

    #[test]
    fn run_agent_and_finish_all_attempts_rate_limited_marks_the_run_failed() {
        let (_tmp, gh, run_store, prepared) = prepare_run_with_opencode_fallback();

        let spawner = FakeProcessSpawner::sequence(vec![
            (claude_rate_limited_json_with_epoch(), 0),
            (opencode_rate_limited_json(), 0),
        ]);
        let mut out = Vec::new();

        let outcome = run_agent_and_finish(
            &spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut out,
        )
        .unwrap();

        assert!(outcome.is_error);
        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(
            run_store.agent_exhausted_until("claude").unwrap(),
            Some(1758600000)
        );
        assert!(
            run_store
                .agent_exhausted_until("opencode")
                .unwrap()
                .is_some()
        );

        let events = run_store.events_for_run(prepared.run_id).unwrap();
        assert_eq!(
            events.iter().filter(|e| e.kind == "rate_limited").count(),
            2
        );
    }

    #[test]
    fn run_agent_and_finish_ordinary_failure_does_not_retry_on_the_fallback() {
        let (_tmp, gh, run_store, prepared) = prepare_run_with_opencode_fallback();

        // An ordinary `is_error: true` with no rate-limit text -- must not
        // trigger any fallback attempt.
        let json = r#"{"session_id":"sess-claude","is_error":true,"result":"tool call failed"}"#;
        let spawner = FakeProcessSpawner::sequence(vec![(json.to_string(), 0)]);
        let mut out = Vec::new();

        let outcome = run_agent_and_finish(
            &spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut out,
        )
        .unwrap();

        assert!(outcome.is_error);
        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(spawner.recorded.lock().unwrap().len(), 1);
        assert!(run_store.agent_exhausted_until("claude").unwrap().is_none());
        assert!(
            run_store
                .events_for_run(prepared.run_id)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn run_agent_and_finish_success_on_primary_clears_a_stale_window() {
        let (_tmp, gh, run_store, prepared) = prepare_run_with_opencode_fallback();

        // A stale window row from an earlier rate-limited run, now expired.
        run_store.set_agent_exhausted_until("claude", 1).unwrap();

        let spawner = FakeProcessSpawner::sequence(vec![(canned_json(), 0)]);
        let mut out = Vec::new();

        let outcome = run_agent_and_finish(
            &spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut out,
        )
        .unwrap();

        assert!(!outcome.is_error);
        assert!(run_store.agent_exhausted_until("claude").unwrap().is_none());
    }

    // --- usage snapshots (GitHub issue #129) ---

    #[test]
    fn run_agent_and_finish_records_the_streams_last_usage_snapshot() {
        let (_tmp, gh, run_store, prepared) = prepare_run_with_opencode_fallback();
        let stream = include_str!("../agent/claude/fixtures/stream_unified.jsonl");
        let spawner = FakeProcessSpawner::sequence(vec![(stream.to_string(), 0)]);
        let mut out = Vec::new();

        let outcome = run_agent_and_finish(
            &spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut out,
        )
        .unwrap();

        assert!(!outcome.is_error);
        let rows = run_store.usage_snapshots("claude").unwrap();
        let windows: Vec<_> = rows
            .iter()
            .map(|r| (r.window.as_str(), r.utilization, r.resets_at))
            .collect();
        assert_eq!(
            windows,
            vec![
                ("five_hour", 0.82, 1792365600),
                ("seven_day", 0.09, 1792735200)
            ]
        );
        assert!(rows.iter().all(|r| r.source == "stream"));
        assert!(
            rows.iter()
                .all(|r| r.status.as_deref() == Some("allowed_warning"))
        );
        let events = run_store.events_for_run(prepared.run_id).unwrap();
        let usage: Vec<_> = events
            .iter()
            .filter(|e| e.kind == "usage_snapshot")
            .collect();
        assert_eq!(usage.len(), 1);
        let detail: serde_json::Value =
            serde_json::from_str(usage[0].detail.as_deref().unwrap()).unwrap();
        assert_eq!(detail["status"], "allowed_warning");
        assert_eq!(detail["windows"]["five_hour"]["utilization"], 0.82);
        assert!(run_store.agent_exhausted_until("claude").unwrap().is_none());
    }

    #[test]
    fn run_agent_and_finish_marks_the_agent_exhausted_on_a_rejected_snapshot() {
        let (_tmp, gh, run_store, prepared) = prepare_run_with_opencode_fallback();
        // The result text names no limit, so only the snapshot says so.
        let stream = concat!(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1792365600,"rateLimitType":"five_hour","unifiedWindows":{"five_hour":{"utilization":1.0,"resetsAt":1792365600}}},"session_id":"sess-claude"}"#,
            "\n",
            r#"{"type":"result","is_error":true,"result":"request failed","session_id":"sess-claude"}"#,
            "\n",
        );
        let spawner = FakeProcessSpawner::sequence(vec![(stream.to_string(), 0)]);
        let mut out = Vec::new();

        run_agent_and_finish(
            &spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut out,
        )
        .unwrap();

        assert_eq!(
            run_store.agent_exhausted_until("claude").unwrap(),
            Some(1792365600)
        );
        assert_eq!(spawner.recorded.lock().unwrap().len(), 1);
    }

    #[test]
    fn run_agent_and_finish_records_nothing_without_a_rate_limit_event() {
        let (_tmp, gh, run_store, prepared) = prepare_run_with_opencode_fallback();
        let spawner = FakeProcessSpawner::sequence(vec![(canned_json(), 0)]);
        let mut out = Vec::new();

        run_agent_and_finish(
            &spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            &ClaudeRunner,
            &mut out,
        )
        .unwrap();

        assert!(run_store.usage_snapshots("claude").unwrap().is_empty());
        let events = run_store.events_for_run(prepared.run_id).unwrap();
        assert!(!events.iter().any(|e| e.kind == "usage_snapshot"));
    }

    #[test]
    fn run_lane_fg_errors_before_any_spawn_when_prompt_file_missing() {
        let (tmp, home, repo_root, worktree_root, prompt_path) = setup();
        std::fs::remove_file(&prompt_path).unwrap();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let err = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap_err();

        assert!(matches!(err, RunLaneError::PromptFileMissing(_)));
        assert!(spawner.recorded.lock().unwrap().is_empty());
        assert_eq!(run_store.list_runs().unwrap().len(), 0);
    }

    #[test]
    fn run_lane_fg_errors_for_unknown_lane() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "other-lane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let err = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap_err();

        assert!(matches!(err, RunLaneError::UnknownLane(_)));
    }

    #[test]
    fn run_lane_fg_errors_before_any_run_row_when_lane_backend_is_incompatible() {
        // GitHub issue #5 phase 2: a lane whose repo resolves to a
        // different backend identity than the invoking repo's own must be
        // refused before any prompt/worktree/run-row work -- see
        // RunLaneError::BackendMismatch.
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let current_identity = BackendIdentity::Github {
            repo: "jowi-dev/tskmstr".to_string(),
        };
        let lane_identity = BackendIdentity::Jira {
            base_url: "https://axiom.atlassian.net".to_string(),
            project_key: "AX".to_string(),
        };
        let resolver = crate::config::FakeBackendIdentityResolver::new()
            .with_identity(repo_root.clone(), lane_identity.clone());
        let current_repo_dir = tmp.path().join("current-repo");

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            ticket_provider: None,
            current_repo_dir: &current_repo_dir,
            current_backend_identity: &current_identity,
            backend_identity_resolver: &resolver,
            runner: &ClaudeRunner,

            status_on_run_start: None,
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let err = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap_err();

        match &err {
            RunLaneError::BackendMismatch(info) => {
                assert_eq!(info.lane, "mylane");
                assert_eq!(info.lane_repo, repo_root);
                assert_eq!(info.current_repo, current_repo_dir);
                assert_eq!(info.lane_backend, lane_identity);
                assert_eq!(info.current_backend, current_identity);
            }
            other => panic!("expected BackendMismatch, got {other:?}"),
        }
        assert!(
            run_store.list_runs().unwrap().is_empty(),
            "must not create a run row before the backend-compatibility preflight passes"
        );
    }

    #[test]
    fn run_lane_fg_errors_on_dirty_worktree() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new().with_status_is_clean(Ok(false));
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let err = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap_err();

        assert!(matches!(err, RunLaneError::WorktreeDirty(_)));
        assert!(spawner.recorded.lock().unwrap().is_empty());
    }

    #[test]
    fn run_lane_fg_fetches_origin_before_cutting_the_run_branch() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        // fetch_origin must run before switch_new_branch cuts this run's
        // fresh branch, mirroring work.ml's run_lane ordering (fetch, then
        // cut) so the resolved base ref is current.
        assert_eq!(git.call_log(), vec!["fetch_origin", "switch_new_branch"]);
    }

    #[test]
    fn run_lane_fg_fetches_origin_even_when_worktree_already_exists() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );
        let wt_path = worktree_root
            .join(repo_root.file_name().unwrap())
            .join("mylane");
        std::fs::create_dir_all(&wt_path).unwrap();

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        assert_eq!(git.fetch_origin_calls(), vec![wt_path]);
    }

    #[test]
    fn run_lane_fg_warns_but_continues_when_fetch_origin_fails() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new().with_fetch_origin_result(Err(GitError::Command {
            command: "git fetch --quiet origin".to_string(),
            exit_code: Some(1),
            stderr: "could not resolve host".to_string(),
        }));
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        assert!(!outcome.is_error);
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("warning: git fetch origin failed"));
        assert!(printed.contains("could not resolve host"));
    }

    #[test]
    fn run_lane_fg_prints_linked_env_local_message_when_present_in_repo_root() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        std::fs::write(repo_root.join(".env.local"), "DATABASE_URL=postgres://\n").unwrap();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        assert!(outcome.worktree.join(".env.local").is_symlink());
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("Linked .env.local from main repo"));
    }

    #[test]
    fn run_lane_fg_scopes_worktree_and_branch_to_lowercased_ticket() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            &mut out,
        )
        .unwrap();

        assert!(outcome.worktree.ends_with("abc-123"));
        assert!(outcome.branch.contains("abc-123-"));

        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        assert_eq!(run.ticket, "ABC-123");
    }

    // Issue #5 fix 3: under the github backend, the ticket provider wired
    // into RunLaneDeps.ticket_provider is a GithubProvider, not a Jira
    // client — so GH-N slug resolution must actually resolve the issue's
    // summary via `gh`, not silently fail. Mirrors
    // `run_lane_fg_uses_jira_summary_slug_for_branch_name_when_available`
    // above, but with a real `GithubProvider` over a `FakeGhCli`.
    #[test]
    fn run_lane_fg_uses_github_summary_slug_for_branch_name_when_available() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let issue_gh = FakeGhCli::new().with_issue_view(
            3,
            Ok(crate::github::gh_cli::IssueInfo {
                number: 3,
                url: "https://github.com/jowi-dev/tskmstr/issues/3".to_string(),
                title: "Delete bid connector".to_string(),
                body: String::new(),
                state: crate::github::gh_cli::IssueState::Open,
                labels: Vec::new(),
                assignees: Vec::new(),
            }),
        );
        let github_provider = crate::ticketing::github_provider::GithubProvider::new(
            &issue_gh,
            "jowi-dev/tskmstr".to_string(),
        );
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            ticket_provider: Some(&github_provider),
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("GH-3".to_string()),
            ..Default::default()
        };

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            &mut out,
        )
        .unwrap();

        // Same shape as the Jira case: wt_name is the lowercased ticket,
        // the slug comes from the GitHub issue's title via GithubProvider's
        // get_issue mapping (title -> Issue.fields.summary).
        assert_eq!(outcome.branch, "claude/gh-3-delete-bid-connector");
    }

    // --- Jira-summary-slug branch naming and its fallbacks (module doc's
    // step 6): a ticket with a Jira summary available produces
    // `<owner>/<wt_name>-<slug>`; anything short of that (no ticket, no
    // Jira dependency, a failed/empty lookup) falls back to the original
    // `<owner>/<wt_name>-<timestamp>`, silently. See resolve_ticket_slug's
    // doc comment for the exhaustive fallback list. ---

    #[test]
    fn run_lane_fg_uses_jira_summary_slug_for_branch_name_when_available() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let jira =
            FakeJiraClient::new().with_issue("ABC-123", issue("ABC-123", "Delete bid connector"));
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            &mut out,
        )
        .unwrap();

        // No configured branch-owner source resolves ("claude" fallback);
        // wt_name is the lowercased ticket; the slug carries no timestamp.
        assert_eq!(outcome.branch, "claude/abc-123-delete-bid-connector");
    }

    #[test]
    fn prepare_run_lane_falls_back_to_timestamp_naming_when_jira_is_none() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(prepared.branch, "claude/abc-123-20260806-090503");
    }

    #[test]
    fn prepare_run_lane_falls_back_to_timestamp_naming_when_no_ticket_given() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        // Seeded so a bug that ignores "no ticket" and looks up anyway
        // would still be caught (it has nothing to key a lookup on).
        let jira =
            FakeJiraClient::new().with_issue("ABC-123", issue("ABC-123", "Delete bid connector"));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(prepared.branch, "claude/mylane-20260806-090503");
    }

    // --- status_on_run_start (GitHub issue #49): a tracked run advisorily
    // moves its ticket to the configured status around run-row creation.
    // Best-effort, exactly like resolve_blocker_stacking: a provider failure
    // warns and the run proceeds; an already-in-status ticket is silent; a
    // ticketless run does nothing; no config moves nothing. ---

    /// An [`Issue`] fixture in an arbitrary workflow `status`, for the
    /// status_on_run_start tests (the shared [`issue`] helper is fixed to
    /// "To Do").
    fn issue_in_status(key: &str, summary: &str, status: &str) -> Issue {
        let mut issue = issue(key, summary);
        issue.fields.status.name = status.to_string();
        issue
    }

    /// The one transition these tests seed: from wherever the ticket is to
    /// "In Progress".
    fn to_in_progress() -> Transition {
        Transition {
            id: "t-1".to_string(),
            name: "Start work".to_string(),
            to: Status {
                name: "In Progress".to_string(),
                status_category: StatusCategory {
                    key: "indeterminate".to_string(),
                },
            },
        }
    }

    #[test]
    fn prepare_run_lane_moves_ticket_to_status_on_run_start_when_configured() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let jira = FakeJiraClient::new()
            .with_issue("ABC-123", issue("ABC-123", "Delete bid connector"))
            .with_transitions("ABC-123", vec![to_in_progress()]);
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
            ticket_provider: Some(&jira),
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,
            status_on_run_start: Some("In Progress"),
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(
            jira.transition_calls(),
            vec![("ABC-123".to_string(), "t-1".to_string())],
        );
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("moved ABC-123 to In Progress"),
            "{printed}"
        );
    }

    #[test]
    fn prepare_run_lane_status_on_run_start_already_in_status_is_silent() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let jira = FakeJiraClient::new()
            .with_issue(
                "ABC-123",
                issue_in_status("ABC-123", "Delete bid connector", "In Progress"),
            )
            .with_transitions("ABC-123", vec![to_in_progress()]);
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
            ticket_provider: Some(&jira),
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,
            status_on_run_start: Some("In Progress"),
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert!(jira.transition_calls().is_empty());
        let printed = String::from_utf8(out).unwrap();
        assert!(!printed.contains("moved"), "{printed}");
        assert!(!printed.contains("warning"), "{printed}");
    }

    #[test]
    fn prepare_run_lane_status_on_run_start_provider_failure_warns_and_proceeds() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        // get_issue succeeds (so blocker/slug resolution is unaffected) but
        // fetching transitions fails — the transient failure the hook must
        // tolerate.
        let jira = FakeJiraClient::new()
            .with_issue("ABC-123", issue("ABC-123", "Delete bid connector"))
            .with_transitions_error("ABC-123", 503, "service unavailable");
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
            ticket_provider: Some(&jira),
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,
            status_on_run_start: Some("In Progress"),
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        // The run is still prepared despite the transition failure.
        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();
        assert!(run_store.run_by_id(prepared.run_id).unwrap().is_some());

        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("warning: could not move ABC-123 to \"In Progress\" at run start"),
            "{printed}"
        );
    }

    /// GitHub issue #93: `status_on_run_start` is configured but the ticket
    /// provider couldn't be built (no Jira token, ...). The transition can't
    /// fire, but that must warn — with the construction error, on `out` and
    /// the durable run log — rather than silently skip.
    #[test]
    fn prepare_run_lane_status_on_run_start_warns_when_provider_unavailable() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,
            status_on_run_start: Some("In Progress"),
            ticket_provider_error: Some("no Jira API token found"),
            status_on_pr: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
        };
        let state_dir = tmp.path().join("state");
        let paths = RunLanePaths {
            home,
            state_dir: state_dir.clone(),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();
        assert!(run_store.run_by_id(prepared.run_id).unwrap().is_some());

        let expected = "warning: could not move ABC-123 to \"In Progress\" at run start: \
                        no Jira API token found";
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains(expected), "{printed}");

        let log_path = run_log_path(&state_dir, "abc-123", "20260806-090503");
        let log_contents = std::fs::read_to_string(&log_path)
            .unwrap_or_else(|err| panic!("expected a log file at {log_path:?}: {err}"));
        assert!(log_contents.contains(expected), "{log_contents:?}");
    }

    #[test]
    fn prepare_run_lane_status_on_run_start_skipped_for_ticketless_run() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        // Seeded so a bug that transitions anyway would have something to move.
        let jira = FakeJiraClient::new()
            .with_issue("mylane", issue("mylane", "not a ticket"))
            .with_transitions("mylane", vec![to_in_progress()]);
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
            ticket_provider: Some(&jira),
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,
            status_on_run_start: Some("In Progress"),
            status_on_pr: None,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        // No ticket: a lane-only run has nothing to move.
        prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap();

        assert!(jira.transition_calls().is_empty());
    }

    #[test]
    fn prepare_run_lane_does_not_transition_when_status_on_run_start_unset() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let jira = FakeJiraClient::new()
            .with_issue("ABC-123", issue("ABC-123", "Delete bid connector"))
            .with_transitions("ABC-123", vec![to_in_progress()]);
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert!(jira.transition_calls().is_empty());
    }

    #[test]
    fn prepare_run_lane_falls_back_to_timestamp_naming_when_get_issue_fails() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let jira = FakeJiraClient::new().with_issue_not_found("ABC-123");
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        // A Jira lookup failure must not fail the run at all, let alone in
        // a way that surfaces as an Err here.
        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(prepared.branch, "claude/abc-123-20260806-090503");
    }

    #[test]
    fn prepare_run_lane_falls_back_to_timestamp_naming_when_summary_is_empty() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let jira = FakeJiraClient::new().with_issue("ABC-123", issue("ABC-123", ""));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(prepared.branch, "claude/abc-123-20260806-090503");
    }

    #[test]
    fn prepare_run_lane_appends_suffix_when_slug_branch_already_exists() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        // The first candidate and its "-2" retry are both already taken
        // (e.g. left over from earlier runs of the same ticket); only
        // "-3" is free.
        let git = FakeGitOps::new().with_existing_branches([
            "claude/abc-123-delete-bid-connector",
            "claude/abc-123-delete-bid-connector-2",
        ]);
        let gh = FakeGhCli::new();
        let jira =
            FakeJiraClient::new().with_issue("ABC-123", issue("ABC-123", "Delete bid connector"));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(prepared.branch, "claude/abc-123-delete-bid-connector-3");
    }

    // --- pr_url resolution: gh lookup, falling back to a result-text scrape,
    // tolerant of neither resolving (see resolve_pr_url). ---

    #[test]
    fn run_agent_and_finish_records_pr_url_from_gh_lookup() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new().with_pr_url_for_branch(Ok(Some(
            "https://github.com/example/repo/pull/7".to_string(),
        )));
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        // gh was asked about this run's own branch, not some other one.
        assert_eq!(gh.pr_url_for_branch_calls(), vec![outcome.branch.clone()]);

        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        assert_eq!(
            run.pr_url,
            Some("https://github.com/example/repo/pull/7".to_string())
        );
    }

    // --- status_on_pr at run finish (GitHub issue #92): a ticketed run that
    // ends with a PR — even one the agent opened with plain `gh pr create` —
    // advisorily moves its ticket to `status_on_pr`, with the same
    // best-effort stance as status_on_run_start. ---

    /// The one transition the status_on_pr-at-finish tests seed: to "In
    /// Review".
    fn to_in_review() -> Transition {
        Transition {
            id: "t-review".to_string(),
            name: "Request review".to_string(),
            to: Status {
                name: "In Review".to_string(),
                status_category: StatusCategory {
                    key: "indeterminate".to_string(),
                },
            },
        }
    }

    /// Run `ABC-123` through [`run_lane_fg`] with `status_on_pr` set to
    /// `status_on_pr`, `gh` reporting `pr_url` for the run's branch, and
    /// `jira` as the ticket provider. Returns the finished run row and
    /// everything printed.
    fn run_ticketed_lane_fg(
        jira: &FakeJiraClient,
        status_on_pr: Option<&str>,
        pr_url: Option<&str>,
    ) -> (crate::runs::Run, String) {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new().with_pr_url_for_branch(Ok(pr_url.map(str::to_string)));
        let spawner = FakeProcessSpawner::success(
            // No PR URL in the result text, so `pr_url` alone decides.
            r#"{"session_id":"sess-1","total_cost_usd":0.5,"num_turns":3,"is_error":false,"result":"done"}"#
                .to_string(),
        );
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            ticket_provider: Some(jira),
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,
            status_on_run_start: None,
            status_on_pr,
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let request = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            &mut out,
        )
        .unwrap();

        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        (run, String::from_utf8(out).unwrap())
    }

    #[test]
    fn run_agent_and_finish_moves_ticket_to_status_on_pr_when_the_run_has_a_pr() {
        let jira = FakeJiraClient::new()
            .with_issue("ABC-123", issue("ABC-123", "Delete bid connector"))
            .with_transitions("ABC-123", vec![to_in_review()]);

        let (run, printed) = run_ticketed_lane_fg(
            &jira,
            Some("In Review"),
            Some("https://github.com/example/repo/pull/7"),
        );

        assert_eq!(
            jira.transition_calls(),
            vec![("ABC-123".to_string(), "t-review".to_string())],
        );
        assert!(printed.contains("moved ABC-123 to In Review"), "{printed}");
        assert_eq!(run.status, RunStatus::Done);
    }

    #[test]
    fn run_agent_and_finish_leaves_ticket_alone_when_the_run_has_no_pr() {
        let jira = FakeJiraClient::new()
            .with_issue("ABC-123", issue("ABC-123", "Delete bid connector"))
            .with_transitions("ABC-123", vec![to_in_review()]);

        let (_run, printed) = run_ticketed_lane_fg(&jira, Some("In Review"), None);

        assert!(jira.transition_calls().is_empty());
        assert!(!printed.contains("moved ABC-123"), "{printed}");
    }

    #[test]
    fn run_agent_and_finish_does_nothing_when_status_on_pr_is_unset() {
        let jira = FakeJiraClient::new()
            .with_issue("ABC-123", issue("ABC-123", "Delete bid connector"))
            .with_transitions("ABC-123", vec![to_in_review()]);

        run_ticketed_lane_fg(&jira, None, Some("https://github.com/example/repo/pull/7"));

        assert!(jira.transition_calls().is_empty());
    }

    #[test]
    fn run_agent_and_finish_status_on_pr_already_in_status_is_silent() {
        let jira = FakeJiraClient::new()
            .with_issue(
                "ABC-123",
                issue_in_status("ABC-123", "Delete bid connector", "In Review"),
            )
            .with_transitions("ABC-123", vec![to_in_review()]);

        let (_run, printed) = run_ticketed_lane_fg(
            &jira,
            Some("In Review"),
            Some("https://github.com/example/repo/pull/7"),
        );

        assert!(jira.transition_calls().is_empty());
        assert!(!printed.contains("In Review"), "{printed}");
    }

    #[test]
    fn run_agent_and_finish_status_on_pr_failure_warns_and_still_finishes_the_run() {
        // No matching transition: the advisory move fails, but the run is
        // already recorded and must stay `Done`.
        let jira = FakeJiraClient::new()
            .with_issue("ABC-123", issue("ABC-123", "Delete bid connector"))
            .with_transitions("ABC-123", vec![]);

        let (run, printed) = run_ticketed_lane_fg(
            &jira,
            Some("In Review"),
            Some("https://github.com/example/repo/pull/7"),
        );

        assert!(
            printed.contains("warning: could not move ABC-123 to \"In Review\""),
            "{printed}"
        );
        assert_eq!(run.status, RunStatus::Done);
        assert_eq!(
            run.pr_url.as_deref(),
            Some("https://github.com/example/repo/pull/7")
        );
    }

    #[test]
    fn prepare_run_lane_carries_status_on_pr_only_for_ticketed_runs() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
            ticket_provider: None,
            current_repo_dir: Path::new("/irrelevant-in-tests"),
            current_backend_identity: compatible_test_identity(),
            backend_identity_resolver: compatible_test_resolver(),
            runner: &ClaudeRunner,
            status_on_run_start: None,
            status_on_pr: Some("In Review"),
            ticket_provider_error: None,
            fallback_runners: Vec::new(),
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let ticketed = RunLaneRequest {
            ticket: Some("ABC-123".to_string()),
            ..Default::default()
        };
        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            ticketed,
            None,
            &mut out,
        )
        .unwrap();
        assert_eq!(prepared.status_on_pr.as_deref(), Some("In Review"));

        let ticketless = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap();
        assert_eq!(ticketless.status_on_pr, None);
    }

    #[test]
    fn run_agent_and_finish_falls_back_to_scraping_result_text_when_gh_finds_nothing() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let json = r#"{"session_id":"sess-1","total_cost_usd":0.5,"num_turns":3,"is_error":false,"result":"opened https://github.com/example/repo/pull/42 for review"}"#;
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new(); // no gh pr_url_for_branch configured -> None
        let spawner = FakeProcessSpawner::success(json.to_string());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        assert_eq!(
            run.pr_url,
            Some("https://github.com/example/repo/pull/42".to_string())
        );
    }

    #[test]
    fn run_agent_and_finish_pr_url_is_none_when_neither_gh_nor_scrape_find_one() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let json = r#"{"session_id":"sess-1","total_cost_usd":0.5,"num_turns":3,"is_error":false,"result":"all done, no PR opened"}"#;
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(json.to_string());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let outcome = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            &mut out,
        )
        .unwrap();

        // No PR URL resolved, but the run still finishes normally.
        let run = run_store.run_by_id(outcome.run_id).unwrap().unwrap();
        assert_eq!(run.pr_url, None);
        assert_eq!(run.status, RunStatus::Done);
        assert!(!outcome.is_error);
    }

    // --- prepare_run_lane / run_agent_and_finish / supervise_run:
    // the detached path's split of run_lane_fg's sequence. ---

    #[test]
    fn prepare_run_lane_with_no_pid_starts_the_run_row_with_no_pid_recorded() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap();

        // Nothing was spawned yet — prepare_run_lane only gets as far as
        // start_run + building the invocation.
        assert!(spawner.recorded.lock().unwrap().is_empty());

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.pid, None);
        assert_eq!(run.status, RunStatus::Running);
    }

    /// `prepare_run_lane` for a headless `mylane` run with `[work]
    /// build_slots` set to `slots`, returning the prepared run and the home
    /// directory the build-slot shim would be deployed under.
    fn prepare_with_build_slots(slots: Option<u32>) -> (TempDir, PathBuf, PreparedRun) {
        prepare_with_work_config(|config| config.build_slots = slots)
    }

    /// `prepare_run_lane` for a headless `mylane` run on `PROJ-1`, after
    /// `adjust` edits the lane's `[work]` config.
    fn prepare_with_work_config(
        adjust: impl FnOnce(&mut WorkConfig),
    ) -> (TempDir, PathBuf, PreparedRun) {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let mut config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );
        adjust(&mut config);

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());
        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home: home.clone(),
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let request = RunLaneRequest {
            ticket: Some("PROJ-1".to_string()),
            mode: RunMode::Headless,
            ..RunLaneRequest::default()
        };
        let mut out = Vec::new();
        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();
        (tmp, home, prepared)
    }

    #[test]
    fn prepare_run_lane_with_build_slots_routes_cargo_through_the_wrapper() {
        let (_tmp, home, prepared) = prepare_with_build_slots(Some(3));

        let root = crate::work::build_slots::root_dir(&home);
        let shim_dir = root.join("bin");
        assert!(shim_dir.join("cargo").is_file(), "shim deployed");
        let env = &prepared.invocation.env_set;
        let get = |key: &str| {
            env.iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("{key} missing from {env:?}"))
        };
        assert!(
            get("PATH").starts_with(&*shim_dir.to_string_lossy()),
            "shim dir must be first on PATH"
        );
        assert_eq!(get(crate::work::build_slots::SLOTS_ENV), "3");
        // The run id the agent adapter set is still there.
        assert_eq!(get("TSKMSTR_RUN_ID"), prepared.run_id.to_string());
    }

    #[test]
    fn prepare_run_lane_puts_the_configured_agent_env_first() {
        let (_tmp, _home, prepared) = prepare_with_work_config(|config| {
            config.build_slots = Some(2);
            config.agent_env = BTreeMap::from([
                ("TMPDIR".to_string(), "/shared/tmp/".to_string()),
                ("PATH".to_string(), "/configured".to_string()),
            ]);
        });

        let env = &prepared.invocation.env_set;
        assert_eq!(
            env.first(),
            Some(&("TMPDIR".to_string(), "/shared/tmp/".to_string()))
        );
        let paths: Vec<_> = env.iter().filter(|(k, _)| k == "PATH").collect();
        assert_eq!(paths.len(), 1, "one PATH in {env:?}");
        assert_ne!(paths[0].1, "/configured", "the build-slot PATH wins");
        assert!(env.iter().any(|(k, _)| k == "TSKMSTR_RUN_ID"));
    }

    #[test]
    fn prepare_run_lane_without_agent_env_leaves_tmpdir_unset() {
        let (_tmp, _home, prepared) = prepare_with_work_config(|_| {});
        assert!(
            !prepared
                .invocation
                .env_set
                .iter()
                .any(|(k, _)| k == "TMPDIR")
        );
    }

    /// `prepare_run_lane` for a headless `mylane` run whose lane names
    /// `subagent`, returning the prepared run.
    fn prepare_with_subagent(subagent: Option<&str>) -> (TempDir, PreparedRun) {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let mut lane = lane_config(&repo_root.to_string_lossy());
        lane.subagent = subagent.map(str::to_string);
        let config = config_with_lane("mylane", lane, &worktree_root);

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());
        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
            fallback_runners: vec![&crate::agent::opencode::OpencodeRunner],
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let request = RunLaneRequest {
            ticket: Some("PROJ-1".to_string()),
            mode: RunMode::Headless,
            ..RunLaneRequest::default()
        };
        let mut out = Vec::new();
        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();
        (tmp, prepared)
    }

    #[test]
    fn prepare_run_lane_exports_the_lane_subagent_to_every_attempt() {
        let (_tmp, prepared) = prepare_with_subagent(Some("impl"));

        let subagent_of = |env: &[(String, String)]| {
            env.iter()
                .find(|(k, _)| k == crate::agent::TSKMSTR_SUBAGENT)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(
            subagent_of(&prepared.invocation.env_set).as_deref(),
            Some("impl")
        );
        assert!(!prepared.fallbacks.is_empty(), "fallback planned");
        for fallback in &prepared.fallbacks {
            assert_eq!(
                subagent_of(&fallback.invocation.env_set).as_deref(),
                Some("impl"),
                "fallback {} must carry the subagent too",
                fallback.agent
            );
        }
    }

    #[test]
    fn prepare_run_lane_exports_no_subagent_when_the_lane_names_none() {
        for subagent in [None, Some("")] {
            let (_tmp, prepared) = prepare_with_subagent(subagent);
            let attempts = std::iter::once(&prepared.invocation)
                .chain(prepared.fallbacks.iter().map(|f| &f.invocation));
            for invocation in attempts {
                assert!(
                    invocation
                        .env_set
                        .iter()
                        .all(|(k, _)| k != crate::agent::TSKMSTR_SUBAGENT),
                    "{subagent:?}: {:?}",
                    invocation.env_set
                );
            }
        }
    }

    #[test]
    fn prepare_run_lane_without_build_slots_leaves_path_untouched() {
        for slots in [None, Some(0)] {
            let (_tmp, home, prepared) = prepare_with_build_slots(slots);
            assert!(
                !prepared
                    .invocation
                    .env_set
                    .iter()
                    .any(|(k, _)| k == "PATH" || k == crate::work::build_slots::SLOTS_ENV),
                "{slots:?}: {:?}",
                prepared.invocation.env_set
            );
            assert!(!crate::work::build_slots::root_dir(&home).exists());
        }
    }

    #[test]
    fn prepare_run_lane_interactive_builds_a_tmux_hostable_invocation() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let request = RunLaneRequest {
            ticket: Some("PROJ-1".to_string()),
            mode: RunMode::Interactive,
            ..RunLaneRequest::default()
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(
            prepared.invocation.env_set,
            vec![(
                "TSKMSTR_SESSION_RUN_ID".to_string(),
                prepared.run_id.to_string()
            )],
            "an interactive run is finished by its SessionEnd hook, which \
             TSKMSTR_RUN_ID would gate off"
        );
        // The prompt is positional, and it opens by telling the session to
        // adopt the row `start_run` just created — the only way a session can
        // reach `register_session`, which needs an in-session env var.
        let prompt = &prepared.invocation.args[0];
        assert!(prompt.contains("tm runs register --kind lane PROJ-1"));
        assert!(prompt.contains("Work ticket: PROJ-1."));
        assert!(!prepared.invocation.args.iter().any(|arg| arg == "-p"));

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.pid, None, "no supervisor process to attribute a pid to");
    }

    /// Prepares a `PROJ-1` run of `mylane` in `mode`, with `done_signal`
    /// as given (GitHub issue #184), returning the state dir alongside.
    fn prepare_with_done_signal(
        mode: RunMode,
        done_signal: bool,
    ) -> (TempDir, PathBuf, PreparedRun) {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
            inherit_epic_blockers: true,
        };
        let state_dir = tmp.path().join("state");
        let paths = RunLanePaths {
            home,
            state_dir: state_dir.clone(),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let request = RunLaneRequest {
            ticket: Some("PROJ-1".to_string()),
            mode,
            done_signal,
            ..RunLaneRequest::default()
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();
        (tmp, state_dir, prepared)
    }

    #[test]
    fn prepare_run_lane_interactive_with_done_signal_appends_the_lane_completion_section() {
        let (_tmp, state_dir, prepared) = prepare_with_done_signal(RunMode::Interactive, true);

        let marker = state_dir.join(format!("{}-{}.done", prepared.wt_name, prepared.timestamp));
        assert_eq!(prepared.done_marker.as_deref(), Some(marker.as_path()));
        let prompt = &prepared.invocation.args[0];
        assert!(
            prompt.ends_with(&crate::work::lane_await::lane_completion_section(&marker)),
            "the section follows the interactive wrapping: {prompt}"
        );
        assert!(prompt.contains("tm runs register --kind lane PROJ-1"));
    }

    #[test]
    fn prepare_run_lane_headless_ignores_done_signal() {
        let (_tmp, _state_dir, prepared) = prepare_with_done_signal(RunMode::Headless, true);

        assert_eq!(prepared.done_marker, None);
        assert!(
            !prepared
                .invocation
                .args
                .iter()
                .any(|arg| arg.contains("## Completion signal"))
        );
    }

    #[test]
    fn prepare_run_lane_interactive_without_done_signal_has_no_marker() {
        let (_tmp, _state_dir, prepared) = prepare_with_done_signal(RunMode::Interactive, false);

        assert_eq!(prepared.done_marker, None);
        assert!(!prepared.invocation.args[0].contains("## Completion signal"));
    }

    #[test]
    fn prepare_run_lane_interactive_registers_a_ticketless_run_under_its_lane_name() {
        // With no ticket the run row's `ticket` column holds the lane name,
        // and that is what the session has to register against for adoption
        // to match.
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let request = RunLaneRequest {
            mode: RunMode::Interactive,
            ..RunLaneRequest::default()
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert!(
            prepared.invocation.args[0].contains("tm runs register --kind lane mylane"),
            "got: {}",
            prepared.invocation.args[0]
        );
    }

    #[test]
    fn prepare_run_lane_with_no_permission_mode_configured_defaults_to_bypass_permissions() {
        // Issue #29: an unconfigured lane run is autonomous, and the
        // containment that makes full-auto reasonable is the isolated
        // worktree on a fresh branch, not the operator's machine-local
        // allowlist — so the built-in default is `bypassPermissions`, not
        // `acceptEdits`.
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let request = RunLaneRequest::default();
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        let flag_index = prepared
            .invocation
            .args
            .iter()
            .position(|a| a == "--permission-mode")
            .expect("--permission-mode must always be present in argv");
        assert_eq!(
            prepared.invocation.args[flag_index + 1],
            "bypassPermissions"
        );
    }

    #[test]
    fn prepare_run_lane_permission_mode_prefers_lane_config_over_work_default() {
        // The override chain is request > lane `permission_mode` > `[work]
        // default_permission_mode` > built-in default. This pins the
        // middle two: a lane-configured value must win over a configured
        // work-level default.
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let mut lane = lane_config(&repo_root.to_string_lossy());
        lane.permission_mode = Some("plan".to_string());
        let mut config = config_with_lane("mylane", lane, &worktree_root);
        config.default_permission_mode = Some("acceptEdits".to_string());

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let request = RunLaneRequest::default();
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        let flag_index = prepared
            .invocation
            .args
            .iter()
            .position(|a| a == "--permission-mode")
            .expect("--permission-mode must always be present in argv");
        assert_eq!(prepared.invocation.args[flag_index + 1], "plan");
    }

    #[test]
    fn prepare_run_lane_with_a_pid_records_it_on_the_run_row() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            Some(4242),
            &mut out,
        )
        .unwrap();

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.pid, Some(4242));
    }

    /// GitHub issue #66: a lane row carries the (agent, repo) key that
    /// memory-budget admission estimates the next lane's cost from. GitHub
    /// issue #82: and the main checkout's absolute path, which the
    /// cross-project overview routes the row's actions by.
    #[test]
    fn prepare_run_lane_stamps_the_agent_repo_and_repo_root_on_the_run_row() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap();

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.agent.as_deref(), Some(ClaudeRunner.name()));
        assert_eq!(run.repo, repo_name(&repo_root));
        assert!(run.repo.is_some());
        assert_eq!(
            run.repo_root,
            Some(
                repo_root
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )
        );
    }

    #[test]
    fn prepare_run_lane_leaves_no_run_row_when_prompt_file_missing() {
        // Mirrors run_lane_fg_errors_before_any_spawn_when_prompt_file_missing,
        // but exercises prepare_run_lane directly — this is the guarantee the
        // detached CLI path depends on: a bad lane/prompt/dirty-worktree
        // fails before any run row or supervisor process exists.
        let (tmp, home, repo_root, worktree_root, prompt_path) = setup();
        std::fs::remove_file(&prompt_path).unwrap();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let err = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap_err();

        assert!(matches!(err, RunLaneError::PromptFileMissing(_)));
        assert_eq!(run_store.list_runs().unwrap().len(), 0);
    }

    #[test]
    fn prepare_run_lane_state_round_trips_through_json() {
        // PreparedRun is handed to a re-exec'd supervisor process via a JSON
        // file (see src/work/detach.rs) — it must serialize and deserialize
        // back to an equal value.
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap();

        let json = serde_json::to_string(&prepared).unwrap();
        let round_tripped: PreparedRun = serde_json::from_str(&json).unwrap();

        assert_eq!(round_tripped.run_id, prepared.run_id);
        assert_eq!(round_tripped.branch, prepared.branch);
        assert_eq!(round_tripped.worktree, prepared.worktree);
        assert_eq!(round_tripped.invocation, prepared.invocation);
        assert_eq!(round_tripped.out_json_path, prepared.out_json_path);
        assert_eq!(round_tripped.done_marker, prepared.done_marker);
    }

    #[test]
    fn prepared_run_state_without_a_fallbacks_key_still_deserializes() {
        // A pre-GH-54 supervisor state file (or single-runner-mode prepare)
        // has no `fallbacks` key at all — `#[serde(default)]` must keep
        // that compatible, since `PreparedRun` round-trips through the
        // detached supervisor's JSON state file.
        let json = r#"{
            "run_id": 1,
            "lane": "mylane",
            "ticket": null,
            "wt_name": "mylane",
            "timestamp": "20260806-090503",
            "worktree": "/Worktrees/axiom/mylane",
            "branch": "jowi-dev/mylane-20260806-090503",
            "invocation": {
                "program": "claude",
                "args": ["-p", "do the thing"],
                "env_set": [],
                "env_remove": []
            },
            "out_json_path": "/state/mylane-20260806-090503.json"
        }"#;

        let prepared: PreparedRun = serde_json::from_str(json).unwrap();

        assert!(prepared.fallbacks.is_empty());
        assert_eq!(
            prepared.done_marker, None,
            "a pre-#184 state file has no done_marker key"
        );
    }

    #[test]
    fn prepare_run_lane_with_no_fallback_runners_builds_no_fallbacks() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap();

        assert!(prepared.fallbacks.is_empty());
        assert_eq!(prepared.invocation.program, "claude");
    }

    /// The `--model` value an invocation passes.
    fn model_arg(invocation: &crate::agent::AgentInvocation) -> &str {
        let at = invocation
            .args
            .iter()
            .position(|a| a == "--model")
            .expect("every invocation passes --model");
        &invocation.args[at + 1]
    }

    /// Prepares a `mylane` run with `lane_model`, claude preferred and
    /// opencode as its fallback, under `models`.
    fn prepare_with_opencode_fallback(
        lane_model: &str,
        models: &crate::config::ModelsConfig,
    ) -> PreparedRun {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let mut lane = lane_config(&repo_root.to_string_lossy());
        lane.model = Some(lane_model.to_string());
        let config = config_with_lane("mylane", lane, &worktree_root);
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());
        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
            fallback_runners: vec![&OpencodeRunner],
            models,
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut Vec::new(),
        )
        .unwrap()
    }

    /// GitHub issue #143: a fallback attempt resolves its model on its own
    /// runner. The claude lane model is skipped (opencode rejects its
    /// spelling) and `[agent.opencode] default_model` is passed.
    #[test]
    fn a_fallback_attempt_passes_the_fallback_runners_configured_model() {
        let models = crate::config::ModelsConfig {
            opencode: crate::config::RunnerModels {
                default_model: Some("venice/glm-fallback".to_string()),
                usage_probe_model: None,
                ..Default::default()
            },
            ..crate::config::ModelsConfig::default()
        };

        let prepared = prepare_with_opencode_fallback("fable", &models);

        assert_eq!(model_arg(&prepared.invocation), "fable");
        assert_eq!(prepared.fallbacks.len(), 1);
        assert_eq!(
            model_arg(&prepared.fallbacks[0].invocation),
            "venice/glm-fallback"
        );
    }

    /// GitHub issue #194: a headless attempt on a runner configured with
    /// `mode = "server"` spawns tm's server-mode driver with the runner's
    /// own argv; attempts on other runners are untouched.
    #[test]
    fn a_server_mode_runner_attempt_spawns_the_driver() {
        let models = crate::config::ModelsConfig {
            opencode: crate::config::RunnerModels {
                mode: crate::config::RunnerMode::Server,
                ..Default::default()
            },
            ..crate::config::ModelsConfig::default()
        };

        let prepared = prepare_with_opencode_fallback("fable", &models);

        assert_eq!(prepared.invocation.args[0], "-p", "claude stays a process");
        let fallback = &prepared.fallbacks[0].invocation;
        let tm_exe = std::env::current_exe().unwrap();
        assert_eq!(fallback.program, tm_exe.to_string_lossy());
        assert_eq!(
            &fallback.args[..4],
            ["work", "__agent-driver", "opencode", "run"]
        );
        assert!(
            fallback
                .env_set
                .iter()
                .any(|(key, _)| key == crate::agent::TSKMSTR_RUN_ID),
            "the run id still reaches the driver: {:?}",
            fallback.env_set
        );
    }

    #[test]
    fn a_process_mode_runner_attempt_spawns_the_agent_cli() {
        let prepared =
            prepare_with_opencode_fallback("fable", &crate::config::ModelsConfig::default());

        assert_eq!(prepared.fallbacks[0].invocation.program, "opencode");
    }

    /// GitHub issue #143: a lane model is kept on whichever attempt's runner
    /// accepts its spelling and skipped on the one that doesn't.
    #[test]
    fn a_lane_model_is_kept_only_on_the_runner_that_accepts_it() {
        let prepared = prepare_with_opencode_fallback(
            "venice/glm-lane",
            &crate::config::ModelsConfig::default(),
        );

        assert_eq!(model_arg(&prepared.invocation), "opus", "claude skips it");
        assert_eq!(
            model_arg(&prepared.fallbacks[0].invocation),
            "venice/glm-lane",
            "opencode keeps it"
        );
    }

    #[test]
    fn prepare_run_lane_with_fallback_runners_builds_one_planned_fallback() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let mut lane = lane_config(&repo_root.to_string_lossy());
        lane.model = Some("fable".to_string());
        let config = config_with_lane("mylane", lane, &worktree_root);

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
            fallback_runners: vec![&OpencodeRunner],
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap();

        // Preferred (claude) is not exhausted, so it drives the primary
        // attempt and keeps its configured model.
        assert_eq!(prepared.invocation.program, "claude");
        assert!(prepared.invocation.args.iter().any(|a| a == "fable"));

        assert_eq!(prepared.fallbacks.len(), 1);
        let fallback = &prepared.fallbacks[0];
        assert_eq!(fallback.agent, "opencode");
        assert_eq!(fallback.invocation.program, "opencode");
        // Model spellings are runner-specific: opencode rejects the claude
        // lane model, so the fallback resolves to opencode's own default.
        assert_eq!(model_arg(&fallback.invocation), "venice/z-ai-glm-5-3-flash");
    }

    #[test]
    fn prepare_run_lane_uses_fallback_runner_as_primary_when_preferred_is_exhausted() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let mut lane = lane_config(&repo_root.to_string_lossy());
        lane.model = Some("fable".to_string());
        let config = config_with_lane("mylane", lane, &worktree_root);

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        // claude's window is open (exhausted until far in the future,
        // beyond the fake clock's "now").
        run_store
            .set_agent_exhausted_until("claude", 9_999_999_999)
            .unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let spawner = FakeProcessSpawner::success(canned_json());

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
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
            fallback_runners: vec![&OpencodeRunner],
            models: &crate::config::ModelsConfig::default(),
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut out,
        )
        .unwrap();

        // opencode drives the primary attempt since claude is exhausted,
        // and there's no further fallback to plan beyond it.
        assert_eq!(prepared.invocation.program, "opencode");
        assert_eq!(model_arg(&prepared.invocation), "venice/z-ai-glm-5-3-flash");
        assert!(prepared.fallbacks.is_empty());
    }

    #[test]
    fn supervise_run_records_its_own_pid_then_completes_the_run() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let prepare_spawner = FakeProcessSpawner::success(canned_json());

        let prepare_deps = RunLaneDeps {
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut prepare_out = Vec::new();

        // As the detached CLI path does: prepare with no pid yet...
        let prepared = prepare_run_lane(
            &prepare_deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut prepare_out,
        )
        .unwrap();
        assert_eq!(
            run_store.run_by_id(prepared.run_id).unwrap().unwrap().pid,
            None
        );

        // ...then a separate "supervisor" (here, just a second spawner
        // standing in for the re-exec'd process) records its own pid and
        // runs the tail.
        let supervisor_spawner = FakeProcessSpawner::success(canned_json());
        let mut supervisor_out = Vec::new();

        let outcome = supervise_run(
            &supervisor_spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            9999,
            &ClaudeRunner,
            None,
            None,
            &mut supervisor_out,
        )
        .unwrap();

        assert!(!outcome.is_error);
        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.pid, Some(9999));
        assert_eq!(run.status, RunStatus::Done);

        let printed = String::from_utf8(supervisor_out).unwrap();
        assert!(printed.contains("session   sess-1"));
    }

    /// Records every [`WatchArmer::arm`] call and answers with `result`.
    struct FakeWatchArmer {
        calls: std::cell::RefCell<Vec<(String, PathBuf)>>,
        result: Result<(), String>,
    }

    impl FakeWatchArmer {
        fn new(result: Result<(), String>) -> Self {
            FakeWatchArmer {
                calls: std::cell::RefCell::new(Vec::new()),
                result,
            }
        }
    }

    impl WatchArmer for FakeWatchArmer {
        fn arm(&self, ticket: &str, working_dir: &Path) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push((ticket.to_string(), working_dir.to_path_buf()));
            self.result.clone()
        }
    }

    /// Records every [`AutoReviewStarter::start`] call and answers with
    /// `result`.
    struct FakeReviewStarter {
        calls: std::cell::RefCell<Vec<(String, PathBuf)>>,
        result: Result<(), String>,
    }

    impl FakeReviewStarter {
        fn new(result: Result<(), String>) -> Self {
            FakeReviewStarter {
                calls: std::cell::RefCell::new(Vec::new()),
                result,
            }
        }
    }

    impl AutoReviewStarter for FakeReviewStarter {
        fn start(&self, ticket: &str, working_dir: &Path) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push((ticket.to_string(), working_dir.to_path_buf()));
            self.result.clone()
        }
    }

    /// Prepare a detached `ABC-123` lane run (or a ticketless one, when
    /// `ticket` is `None`), then supervise it with `gh` reporting `pr_url`
    /// for its branch and `armer` as the watch armer. Returns the store, the
    /// prepared run, and everything the supervisor printed.
    fn supervise_ticketed_run(
        ticket: Option<&str>,
        pr_url: Option<&str>,
        armer: Option<&dyn WatchArmer>,
        before_supervise: &dyn Fn(&RunStore),
    ) -> (TempDir, RunStore, PreparedRun, String) {
        supervise_ticketed_run_with(ticket, pr_url, armer, None, before_supervise)
    }

    /// [`supervise_ticketed_run`] with `starter` as the autopilot
    /// auto-review starter.
    fn supervise_ticketed_run_with(
        ticket: Option<&str>,
        pr_url: Option<&str>,
        armer: Option<&dyn WatchArmer>,
        starter: Option<&dyn AutoReviewStarter>,
        before_supervise: &dyn Fn(&RunStore),
    ) -> (TempDir, RunStore, PreparedRun, String) {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new().with_pr_url_for_branch(Ok(pr_url.map(str::to_string)));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let prepare_spawner = FakeProcessSpawner::success(canned_json());
        let deps = RunLaneDeps {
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let request = RunLaneRequest {
            ticket: ticket.map(str::to_string),
            ..Default::default()
        };
        let mut prepare_out = Vec::new();
        let prepared = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut prepare_out,
        )
        .unwrap();
        before_supervise(&run_store);

        let supervisor_spawner = FakeProcessSpawner::success(
            // No PR URL in the result text, so `pr_url` alone decides.
            r#"{"session_id":"sess-1","is_error":false,"result":"done"}"#.to_string(),
        );
        let mut out = Vec::new();
        supervise_run(
            &supervisor_spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            9999,
            &ClaudeRunner,
            armer,
            starter,
            &mut out,
        )
        .unwrap();
        (tmp, run_store, prepared, String::from_utf8(out).unwrap())
    }

    fn auto_arm_events(run_store: &RunStore, run_id: i64) -> Vec<Option<String>> {
        run_store
            .events_for_run(run_id)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "auto_arm")
            .map(|e| e.detail)
            .collect()
    }

    const PR_URL: &str = "https://github.com/example/repo/pull/7";

    #[test]
    fn supervise_run_arms_the_pr_watch_when_the_run_finishes_with_a_pr() {
        let armer = FakeWatchArmer::new(Ok(()));

        let (_tmp, run_store, prepared, printed) =
            supervise_ticketed_run(Some("ABC-123"), Some(PR_URL), Some(&armer), &|_| {});

        assert_eq!(
            *armer.calls.borrow(),
            vec![("ABC-123".to_string(), prepared.worktree.clone())]
        );
        assert_eq!(
            auto_arm_events(&run_store, prepared.run_id),
            vec![Some("armed tm pr watch".to_string())]
        );
        assert!(
            printed.contains("armed tm pr watch for ABC-123"),
            "{printed}"
        );
    }

    #[test]
    fn supervise_run_does_not_arm_without_an_armer() {
        let (_tmp, run_store, prepared, printed) =
            supervise_ticketed_run(Some("ABC-123"), Some(PR_URL), None, &|_| {});

        assert!(auto_arm_events(&run_store, prepared.run_id).is_empty());
        assert!(!printed.contains("tm pr watch"), "{printed}");
    }

    #[test]
    fn supervise_run_does_not_arm_when_the_run_has_no_pr() {
        let armer = FakeWatchArmer::new(Ok(()));

        let (_tmp, run_store, prepared, _) =
            supervise_ticketed_run(Some("ABC-123"), None, Some(&armer), &|_| {});

        assert!(armer.calls.borrow().is_empty());
        assert!(auto_arm_events(&run_store, prepared.run_id).is_empty());
    }

    #[test]
    fn supervise_run_does_not_arm_a_ticketless_run() {
        let armer = FakeWatchArmer::new(Ok(()));

        supervise_ticketed_run(None, Some(PR_URL), Some(&armer), &|_| {});

        assert!(armer.calls.borrow().is_empty());
    }

    #[test]
    fn supervise_run_skips_arming_when_a_watch_is_already_running() {
        let armer = FakeWatchArmer::new(Ok(()));
        let watch_id = std::cell::Cell::new(0);

        let (_tmp, run_store, prepared, _) =
            supervise_ticketed_run(Some("ABC-123"), Some(PR_URL), Some(&armer), &|store| {
                let scope = compatible_test_identity().scope();
                watch_id.set(
                    store
                        .start_run(&StartRun {
                            ticket: "ABC-123".to_string(),
                            scope,
                            lane: "review-watch".to_string(),
                            worktree: "/repo".to_string(),
                            branch: None,
                            pid: Some(4242),
                            kind: "review-watch".to_string(),
                            log_path: None,
                        })
                        .unwrap(),
                );
            });

        assert!(armer.calls.borrow().is_empty());
        assert_eq!(
            auto_arm_events(&run_store, prepared.run_id),
            vec![Some(format!("already watching (run {})", watch_id.get()))]
        );
    }

    #[test]
    fn supervise_run_arm_failure_warns_and_still_finishes_the_run() {
        let armer = FakeWatchArmer::new(Err("spawn failed".to_string()));

        let (_tmp, run_store, prepared, printed) =
            supervise_ticketed_run(Some("ABC-123"), Some(PR_URL), Some(&armer), &|_| {});

        assert!(
            printed.contains("warning: could not arm tm pr watch for ABC-123: spawn failed"),
            "{printed}"
        );
        assert_eq!(
            auto_arm_events(&run_store, prepared.run_id),
            vec![Some("failed: spawn failed".to_string())]
        );
        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Done);
    }

    fn autopilot_review_events(run_store: &RunStore, run_id: i64) -> Vec<Option<String>> {
        run_store
            .events_for_run(run_id)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == AUTOPILOT_REVIEW_EVENT)
            .map(|e| e.detail)
            .collect()
    }

    fn autopilot_on(store: &RunStore) {
        store
            .set_autopilot(&compatible_test_identity().scope(), true)
            .unwrap();
    }

    #[test]
    fn supervise_run_starts_auto_review_when_autopilot_is_on() {
        let starter = FakeReviewStarter::new(Ok(()));

        let (_tmp, run_store, prepared, printed) = supervise_ticketed_run_with(
            Some("ABC-123"),
            Some(PR_URL),
            None,
            Some(&starter),
            &autopilot_on,
        );

        assert_eq!(
            *starter.calls.borrow(),
            vec![("ABC-123".to_string(), prepared.worktree.clone())]
        );
        assert_eq!(
            autopilot_review_events(&run_store, prepared.run_id),
            vec![Some("started tm review auto".to_string())]
        );
        assert!(
            printed.contains("started tm review auto for ABC-123"),
            "{printed}"
        );
    }

    #[test]
    fn supervise_run_starts_auto_review_alongside_the_watch() {
        let armer = FakeWatchArmer::new(Ok(()));
        let starter = FakeReviewStarter::new(Ok(()));

        supervise_ticketed_run_with(
            Some("ABC-123"),
            Some(PR_URL),
            Some(&armer),
            Some(&starter),
            &autopilot_on,
        );

        assert_eq!(armer.calls.borrow().len(), 1);
        assert_eq!(starter.calls.borrow().len(), 1);
    }

    #[test]
    fn supervise_run_does_not_start_auto_review_when_autopilot_is_off() {
        let starter = FakeReviewStarter::new(Ok(()));

        let (_tmp, run_store, prepared, _) = supervise_ticketed_run_with(
            Some("ABC-123"),
            Some(PR_URL),
            None,
            Some(&starter),
            &|_| {},
        );

        assert!(starter.calls.borrow().is_empty());
        assert!(autopilot_review_events(&run_store, prepared.run_id).is_empty());
    }

    #[test]
    fn supervise_run_does_not_start_auto_review_without_a_pr() {
        let starter = FakeReviewStarter::new(Ok(()));

        supervise_ticketed_run_with(Some("ABC-123"), None, None, Some(&starter), &autopilot_on);

        assert!(starter.calls.borrow().is_empty());
    }

    #[test]
    fn supervise_run_does_not_start_auto_review_for_a_ticketless_run() {
        let starter = FakeReviewStarter::new(Ok(()));

        supervise_ticketed_run_with(None, Some(PR_URL), None, Some(&starter), &autopilot_on);

        assert!(starter.calls.borrow().is_empty());
    }

    #[test]
    fn supervise_run_auto_review_start_failure_warns_and_still_finishes_the_run() {
        let starter = FakeReviewStarter::new(Err("spawn failed".to_string()));

        let (_tmp, run_store, prepared, printed) = supervise_ticketed_run_with(
            Some("ABC-123"),
            Some(PR_URL),
            None,
            Some(&starter),
            &autopilot_on,
        );

        assert!(
            printed.contains("warning: could not start tm review auto for ABC-123: spawn failed"),
            "{printed}"
        );
        assert_eq!(
            autopilot_review_events(&run_store, prepared.run_id),
            vec![Some("failed: spawn failed".to_string())]
        );
        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Done);
    }

    #[test]
    fn supervise_run_marks_failed_on_nonzero_claude_exit() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));
        let prepare_spawner = FakeProcessSpawner::success(canned_json());

        let prepare_deps = RunLaneDeps {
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
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut prepare_out = Vec::new();

        let prepared = prepare_run_lane(
            &prepare_deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            RunLaneRequest::default(),
            None,
            &mut prepare_out,
        )
        .unwrap();

        let supervisor_spawner = FakeProcessSpawner::with_exit_code(canned_json(), 1);
        let mut supervisor_out = Vec::new();

        let outcome = supervise_run(
            &supervisor_spawner,
            &gh,
            &run_store,
            None,
            &prepared,
            4321,
            &ClaudeRunner,
            None,
            None,
            &mut supervisor_out,
        )
        .unwrap();

        assert!(outcome.is_error);
        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(run.pid, Some(4321));
    }

    // --- resolve_blocker_stacking: the blocked-ticket branch-off decision
    // table (see its doc comment for the full spec). ---

    #[test]
    fn resolve_blocker_stacking_no_ticket_never_calls_jira_or_gh() {
        let jira = FakeJiraClient::new().with_issue("AX-1", issue("AX-1", "Something"));
        let gh = FakeGhCli::new();

        let resolution = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            None,
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap();

        assert_eq!(resolution, BlockerResolution::default());
        assert!(gh.pr_list_all_calls().is_empty());
    }

    #[test]
    fn resolve_blocker_stacking_no_jira_client_never_calls_gh() {
        let gh = FakeGhCli::new();

        let resolution = resolve_blocker_stacking(
            None,
            &gh,
            Path::new("/repo"),
            Some("AX-1"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap();

        assert_eq!(resolution, BlockerResolution::default());
        assert!(gh.pr_list_all_calls().is_empty());
    }

    fn resolve_child_of_epic(
        jira: &FakeJiraClient,
        gh: &FakeGhCli,
        inherit_epic_blockers: bool,
    ) -> Result<BlockerResolution, RunLaneError> {
        resolve_blocker_stacking(
            Some(jira),
            gh,
            Path::new("/repo"),
            Some(crate::blocker_stacking::epic_fixture::CHILD),
            &InFlight::new(),
            &|_| false,
            inherit_epic_blockers,
        )
    }

    /// GitHub issue #178: a lane refuses a child of a locked epic, naming
    /// the epic and the blocker it inherits.
    #[test]
    fn resolve_blocker_stacking_refuses_a_child_of_a_locked_epic() {
        use crate::blocker_stacking::epic_fixture::{self, CHILD, EPIC, UNLOCKER};
        let jira = epic_fixture::provider("indeterminate");
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![]));

        let err = resolve_child_of_epic(&jira, &gh, true).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "{CHILD} is not ready: its epic {EPIC} is still locked, blocked by {UNLOCKER} (via epic {EPIC})"
            )
        );
    }

    #[test]
    fn resolve_blocker_stacking_runs_a_child_once_its_epic_is_unlocked() {
        let jira = crate::blocker_stacking::epic_fixture::provider("done");
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![]));

        assert_eq!(
            resolve_child_of_epic(&jira, &gh, true).unwrap(),
            BlockerResolution::default()
        );
    }

    #[test]
    fn resolve_blocker_stacking_with_inheritance_off_ignores_the_epic() {
        let jira = crate::blocker_stacking::epic_fixture::provider("indeterminate");
        let gh = FakeGhCli::new();

        assert_eq!(
            resolve_child_of_epic(&jira, &gh, false).unwrap(),
            BlockerResolution::default()
        );
        assert!(gh.pr_list_all_calls().is_empty());
    }

    #[test]
    fn resolve_blocker_stacking_warns_when_the_epic_fails_to_load() {
        use crate::blocker_stacking::epic_fixture::{self, CHILD, EPIC};
        let jira = FakeJiraClient::new()
            .with_issue(CHILD, epic_fixture::child())
            .with_parent(CHILD, EPIC);
        let gh = FakeGhCli::new();

        let resolution = resolve_child_of_epic(&jira, &gh, true).unwrap();

        assert_eq!(resolution.stacked_base, None);
        assert!(
            resolution.messages[0].contains(&format!("could not load parent epic {EPIC}")),
            "{:?}",
            resolution.messages
        );
    }

    #[test]
    fn resolve_blocker_stacking_no_blockers_uses_normal_base() {
        let jira = FakeJiraClient::new().with_issue("AX-1", issue("AX-1", "Something"));
        let gh = FakeGhCli::new();

        let resolution = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-1"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap();

        assert_eq!(resolution, BlockerResolution::default());
    }

    #[test]
    fn resolve_blocker_stacking_merged_blocker_pr_uses_normal_base() {
        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![pr_summary(
            10,
            "jowi-dev/ax-410-add-connector",
            PrLifecycle::Merged,
        )]));

        let resolution = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-2"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap();

        assert_eq!(resolution, BlockerResolution::default());
    }

    #[test]
    fn resolve_blocker_stacking_closed_pr_landed_in_base_uses_normal_base() {
        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "indeterminate")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![PrSummary {
            head_ref_oid: "aaa111".to_string(),
            base_ref_name: String::new(),
            ..pr_summary(10, "jowi-dev/ax-410-add-connector", PrLifecycle::Closed)
        }]));

        let resolution = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-2"),
            &InFlight::new(),
            &|sha| sha == "aaa111",
            true,
        )
        .unwrap();

        assert_eq!(resolution, BlockerResolution::default());
    }

    #[test]
    fn resolve_blocker_stacking_done_blocker_no_pr_uses_normal_base() {
        // A blocker that's Done in Jira with no discoverable PR at all (a
        // config change, a spike, docs, manual ops work) must clear just
        // like a merged-PR blocker does — this is the other half of
        // `unmerged_direct_blockers`'s satisfaction rule.
        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "done")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![]));

        let resolution = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-2"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap();

        assert_eq!(resolution, BlockerResolution::default());
    }

    #[test]
    fn resolve_blocker_stacking_one_open_pr_blocker_stacks_on_its_head_ref() {
        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![pr_summary(
            123,
            "jowi-dev/ax-410-add-connector",
            PrLifecycle::Open,
        )]));

        let repo_root = Path::new("/repo");
        let resolution = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            repo_root,
            Some("AX-2"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap();
        assert_eq!(gh.pr_list_all_calls(), vec![repo_root.to_path_buf()]);

        assert_eq!(
            resolution.stacked_base,
            Some("origin/jowi-dev/ax-410-add-connector".to_string())
        );
        assert_eq!(resolution.messages.len(), 1);
        assert!(resolution.messages[0].contains("AX-410"));
        assert!(resolution.messages[0].contains("PR #123 open"));
        assert!(
            resolution.messages[0].contains("origin/jowi-dev/ax-410-add-connector"),
            "message was: {}",
            resolution.messages[0]
        );
    }

    #[test]
    fn resolve_blocker_stacking_one_blocker_with_no_pr_warns_and_uses_normal_base() {
        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let gh = FakeGhCli::new(); // no PR configured -> pr_list_all returns []

        let resolution = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-2"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap();

        assert_eq!(resolution.stacked_base, None);
        assert_eq!(resolution.messages.len(), 1);
        assert!(resolution.messages[0].contains("warning"));
        assert!(resolution.messages[0].contains("AX-410"));
    }

    #[test]
    fn resolve_blocker_stacking_refuses_while_the_no_pr_blocker_has_a_live_lane_run() {
        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let gh = FakeGhCli::new();
        let in_flight = InFlight::from([(
            "AX-410".to_string(),
            InFlightRun {
                run_id: 42,
                status: RunStatus::Hibernated,
            },
        )]);

        let err = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-2"),
            &in_flight,
            &|_| false,
            true,
        )
        .unwrap_err();

        assert!(
            matches!(&err, RunLaneError::BlockerInFlight { ticket, blocker, run_id: 42, .. }
                if ticket == "AX-2" && blocker == "AX-410"),
            "got {err:?}"
        );
        let message = err.to_string();
        assert!(message.contains("run #42 (hibernated)"), "{message}");
        assert!(message.contains("--from"), "{message}");
    }

    #[test]
    fn resolve_blocker_stacking_two_unmerged_blockers_refuses() {
        let mut blocked = issue("AX-2", "Depends on two things");
        blocked.fields.issue_links =
            vec![blocks_link("AX-410", "new"), blocks_link("AX-411", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![pr_summary(
            123,
            "jowi-dev/ax-410-add-connector",
            PrLifecycle::Open,
        )]));
        // AX-411 has no matching PR at all; AX-410 has an open one — either
        // way both are unmerged, so this must refuse.

        let err = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-2"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap_err();

        match err {
            RunLaneError::MultipleUnmergedBlockers { ticket, blockers } => {
                assert_eq!(ticket, "AX-2");
                assert_eq!(blockers.len(), 2);
                assert!(blockers.iter().any(|b| b.contains("AX-410")));
                assert!(blockers.iter().any(|b| b.contains("AX-411")));
            }
            other => panic!("expected MultipleUnmergedBlockers, got {other:?}"),
        }
    }

    #[test]
    fn resolve_blocker_stacking_jira_error_warns_and_uses_normal_base() {
        let jira = FakeJiraClient::new().with_issue_not_found("AX-2");
        let gh = FakeGhCli::new();

        let resolution = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-2"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap();

        assert_eq!(resolution.stacked_base, None);
        assert_eq!(resolution.messages.len(), 1);
        assert!(resolution.messages[0].contains("warning"));
        assert!(gh.pr_list_all_calls().is_empty());
    }

    #[test]
    fn resolve_blocker_stacking_gh_error_warns_and_uses_normal_base() {
        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let gh = FakeGhCli::new().with_pr_list_all(Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(1),
            stderr: "not authenticated".to_string(),
        }));

        let resolution = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-2"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap();

        assert_eq!(resolution.stacked_base, None);
        assert_eq!(resolution.messages.len(), 1);
        assert!(resolution.messages[0].contains("warning"));
    }

    #[test]
    fn resolve_blocker_stacking_gh_permanent_error_fails_the_run_instead_of_warning() {
        // The motivating incident: `gh pr list --json ...` requesting an
        // invalid field is a permanent, code-level defect, not a network
        // hiccup. Falling back to "use the normal base" here would dispatch
        // an autonomous run against the wrong base without anyone knowing
        // blocker resolution never actually ran — this must fail loudly
        // instead, unlike the transient case pinned just above.
        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let gh = FakeGhCli::new().with_pr_list_all(Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(1),
            stderr: r#"Unknown JSON field: "merged""#.to_string(),
        }));

        let err = resolve_blocker_stacking(
            Some(&jira),
            &gh,
            Path::new("/repo"),
            Some("AX-2"),
            &InFlight::new(),
            &|_| false,
            true,
        )
        .unwrap_err();

        match err {
            RunLaneError::Gh(gh_err) => assert!(gh_err.is_permanent()),
            other => panic!("expected a permanent GhError, got {other:?}"),
        }
    }

    // --- prepare_run_lane wiring: blocker stacking overrides the branch's
    // cut base, --from bypasses it entirely, and >=2 unmerged blockers
    // refuse before any run row exists. ---

    #[test]
    fn prepare_run_lane_cuts_branch_from_stacked_blocker_base() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![pr_summary(
            123,
            "jowi-dev/ax-410-add-connector",
            PrLifecycle::Open,
        )]));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("AX-2".to_string()),
            ..Default::default()
        };

        prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        // gh must be asked about lane_config.repo (repo_root), not whatever
        // directory the test process happens to be running in — see
        // GhCli::pr_list_all's doc comment on the wrong-repo failure mode.
        assert_eq!(gh.pr_list_all_calls(), vec![repo_root.clone()]);

        let calls = git.switch_new_branch_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].base, "origin/jowi-dev/ax-410-add-connector");

        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("blocked by AX-410"));
    }

    /// GitHub issue #168: the blocker's PR was closed after its commits were
    /// pushed to the lane's base, so the run cuts from that base with no
    /// "no PR found" warning.
    #[test]
    fn prepare_run_lane_treats_a_closed_blocker_pr_landed_in_the_lane_base_as_merged() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            LaneConfig {
                base_branch: Some("staging".to_string()),
                ..lane_config(&repo_root.to_string_lossy())
            },
            &worktree_root,
        );

        let mut blocked = issue("AX-713", "Depends on AX-711");
        blocked.fields.issue_links = vec![blocks_link("AX-711", "indeterminate")];
        let jira = FakeJiraClient::new().with_issue("AX-713", blocked);
        let git = FakeGitOps::new()
            .with_is_ancestor_result(Ok(false))
            .with_is_ancestor_for("aaa111", "origin/staging", Ok(true));
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![PrSummary {
            head_ref_oid: "aaa111".to_string(),
            base_ref_name: String::new(),
            ..pr_summary(673, "jowi-dev/ax-711-thing", PrLifecycle::Closed)
        }]));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 10, 22, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("AX-713".to_string()),
            ..Default::default()
        };

        prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        let calls = git.switch_new_branch_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].base, "staging");
        let printed = String::from_utf8(out).unwrap();
        assert!(!printed.contains("AX-711"), "printed: {printed}");
    }

    #[test]
    fn prepare_run_lane_writes_a_blocker_warning_to_the_run_log_file() {
        // The other half of the incident: the stacking warning printed to
        // `out` never showed up in any of the six lane logs inspected,
        // because it's computed before the run row (and, for the detached
        // path, the log file redirection) exists. `prepare_run_lane` must
        // also append its blocker-resolution messages to the run's durable
        // log file, at the same path `crate::cli::work::run` later points
        // `RunStore::update_log_path`/`DetachSpawner::spawn_detached` at —
        // see `run_log_path`.
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new().with_pr_list_all(Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(1),
            stderr: "not authenticated".to_string(),
        }));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let state_dir = tmp.path().join("state");
        let paths = RunLanePaths {
            home,
            state_dir: state_dir.clone(),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("AX-2".to_string()),
            ..Default::default()
        };

        prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        let log_path = run_log_path(&state_dir, "ax-2", "20260806-090503");
        let log_contents = std::fs::read_to_string(&log_path)
            .unwrap_or_else(|err| panic!("expected a log file at {log_path:?}: {err}"));
        assert!(
            log_contents.contains("warning: could not resolve PRs for blockers of AX-2"),
            "expected the blocker warning in the log file, got: {log_contents:?}"
        );

        // The run row doesn't exist yet at this point (blocker resolution
        // happens before `start_run`), so this is the only durable place
        // the warning can land — `out` alone (the previous behavior) isn't
        // enough, since a detached run's `out` is only the parent
        // process's stdout, gone the moment its terminal closes.
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("warning: could not resolve PRs for blockers of AX-2"));
    }

    #[test]
    fn prepare_run_lane_writes_a_permanent_gh_error_to_the_run_log_before_failing() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new().with_pr_list_all(Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(1),
            stderr: r#"Unknown JSON field: "merged""#.to_string(),
        }));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let state_dir = tmp.path().join("state");
        let paths = RunLanePaths {
            home,
            state_dir: state_dir.clone(),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("AX-2".to_string()),
            ..Default::default()
        };

        let err = prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap_err();
        assert!(matches!(err, RunLaneError::Gh(ref e) if e.is_permanent()));

        // No run row exists to leak (prepare_run_lane's whole design point,
        // per its doc comment), but the error must still land somewhere
        // durable rather than only on this process's stdout/stderr.
        assert_eq!(run_store.list_runs().unwrap().len(), 0);

        let log_path = run_log_path(&state_dir, "ax-2", "20260806-090503");
        let log_contents = std::fs::read_to_string(&log_path)
            .unwrap_or_else(|err| panic!("expected a log file at {log_path:?}: {err}"));
        assert!(
            log_contents.contains("Unknown JSON field"),
            "expected the permanent gh error in the log file, got: {log_contents:?}"
        );
    }

    #[test]
    fn prepare_run_lane_with_explicit_from_skips_blocker_logic_entirely() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let mut blocked = issue("AX-2", "Depends on AX-410");
        blocked.fields.issue_links = vec![blocks_link("AX-410", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![pr_summary(
            123,
            "jowi-dev/ax-410-add-connector",
            PrLifecycle::Open,
        )]));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &FakeProcessSpawner::success(canned_json()),
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("AX-2".to_string()),
            from_base: Some("origin/staging".to_string()),
            ..Default::default()
        };

        prepare_run_lane(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            None,
            &mut out,
        )
        .unwrap();

        assert!(gh.pr_list_all_calls().is_empty());
        let calls = git.switch_new_branch_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].base, "origin/staging");
    }

    #[test]
    fn run_lane_fg_refuses_before_any_run_row_when_two_blockers_are_unmerged() {
        let (tmp, home, repo_root, worktree_root, _prompt_path) = setup();
        let config = config_with_lane(
            "mylane",
            lane_config(&repo_root.to_string_lossy()),
            &worktree_root,
        );

        let mut blocked = issue("AX-2", "Depends on two things");
        blocked.fields.issue_links =
            vec![blocks_link("AX-410", "new"), blocks_link("AX-411", "new")];
        let jira = FakeJiraClient::new().with_issue("AX-2", blocked);
        let git = FakeGitOps::new();
        let gh = FakeGhCli::new();
        let spawner = FakeProcessSpawner::success(canned_json());
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 6, 9, 5, 3));

        let deps = RunLaneDeps {
            inherit_epic_blockers: true,
            git: &git,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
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
        };
        let paths = RunLanePaths {
            home,
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        };
        let mut out = Vec::new();

        let request = RunLaneRequest {
            ticket: Some("AX-2".to_string()),
            ..Default::default()
        };

        let err = run_lane_fg(
            &deps,
            &crate::work::admission::Admitted::for_test(),
            &config,
            &paths,
            "mylane",
            request,
            &mut out,
        )
        .unwrap_err();

        assert!(matches!(err, RunLaneError::MultipleUnmergedBlockers { .. }));
        assert!(spawner.recorded.lock().unwrap().is_empty());
        assert_eq!(run_store.list_runs().unwrap().len(), 0);
    }

    fn review_fix_paths(tmp: &TempDir) -> RunLanePaths {
        RunLanePaths {
            home: tmp.path().join("home"),
            state_dir: tmp.path().join("state"),
            hooks_deploy_dir: tmp.path().join("hooks"),
        }
    }

    #[test]
    fn prepare_review_fix_starts_a_review_fix_run_on_the_existing_worktree_and_branch() {
        let tmp = TempDir::new().unwrap();
        let paths = review_fix_paths(&tmp);
        let git = FakeGitOps::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 18, 10, 0, 0));
        let worktree = tmp.path().join("Worktrees/axiom/proj-1");
        std::fs::create_dir_all(&worktree).unwrap();

        let prepared = prepare_review_fix(
            &crate::work::admission::Admitted::for_test(),
            &git,
            &run_store,
            &clock,
            &paths,
            crate::runs::TEST_SCOPE,
            "PROJ-1",
            "mylane",
            "axiom",
            &worktree,
            "jowi-dev/proj-1-slug",
            "fix the review comments".to_string(),
            "opus".to_string(),
            None,
            RunMode::Headless,
            &ClaudeRunner,
        )
        .unwrap();

        assert_eq!(prepared.worktree, worktree);
        assert_eq!(prepared.branch, "jowi-dev/proj-1-slug");
        assert_eq!(prepared.ticket, Some("PROJ-1".to_string()));
        assert!(
            prepared
                .invocation
                .args
                .contains(&"fix the review comments".to_string())
        );

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.kind, "review-fix");
        assert_eq!(run.ticket, "PROJ-1");
        assert_eq!(run.lane, "mylane");
        assert_eq!(run.worktree, worktree.to_string_lossy());
        assert_eq!(run.branch, Some("jowi-dev/proj-1-slug".to_string()));

        // No worktree provisioning and no branch cut -- this is the whole
        // point of prepare_review_fix over prepare_run_lane.
        assert!(git.provision_worktree_calls().is_empty());
        assert!(git.switch_new_branch_calls().is_empty());
    }

    #[test]
    fn prepare_existing_branch_run_records_the_given_kind() {
        let tmp = TempDir::new().unwrap();
        let paths = review_fix_paths(&tmp);
        let git = FakeGitOps::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 18, 10, 0, 0));
        let worktree = tmp.path().join("Worktrees/axiom/proj-1");
        std::fs::create_dir_all(&worktree).unwrap();

        let prepared = prepare_existing_branch_run(
            &crate::work::admission::Admitted::for_test(),
            &git,
            &run_store,
            &clock,
            &paths,
            ExistingBranchRun {
                kind: "auto-review",
                scope: crate::runs::TEST_SCOPE,
                ticket: "PROJ-1",
                lane: "mylane",
                repo: "axiom",
                worktree: &worktree,
                branch: "jowi-dev/proj-1-slug",
                prompt: "review it".to_string(),
                model: "opus".to_string(),
                pid: Some(77),
                mode: RunMode::Headless,
            },
            &ClaudeRunner,
        )
        .unwrap();

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.kind, "auto-review");
        assert_eq!(run.pid, Some(77));
        assert_eq!(prepared.wt_name, "proj-1-auto-review");
        assert!(git.switch_new_branch_calls().is_empty());
    }

    #[test]
    fn prepare_review_fix_stamps_the_agent_and_repo() {
        let tmp = TempDir::new().unwrap();
        let paths = review_fix_paths(&tmp);
        let git = FakeGitOps::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 18, 10, 0, 0));
        let worktree = tmp.path().join("Worktrees/axiom/proj-1");

        let prepared = prepare_review_fix(
            &crate::work::admission::Admitted::for_test(),
            &git,
            &run_store,
            &clock,
            &paths,
            crate::runs::TEST_SCOPE,
            "PROJ-1",
            "mylane",
            "axiom",
            &worktree,
            "jowi-dev/proj-1-slug",
            "fix the review comments".to_string(),
            "opus".to_string(),
            None,
            RunMode::Headless,
            &ClaudeRunner,
        )
        .unwrap();

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.kind, "review-fix");
        assert_eq!(run.agent.as_deref(), Some("claude"));
        assert_eq!(run.repo.as_deref(), Some("axiom"));
    }

    #[test]
    fn prepare_existing_branch_run_stamps_the_agent_and_repo_on_an_auto_review_row() {
        let tmp = TempDir::new().unwrap();
        let paths = review_fix_paths(&tmp);
        let git = FakeGitOps::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 18, 10, 0, 0));
        let worktree = tmp.path().join("Worktrees/axiom/proj-1");

        let prepared = prepare_existing_branch_run(
            &crate::work::admission::Admitted::for_test(),
            &git,
            &run_store,
            &clock,
            &paths,
            ExistingBranchRun {
                kind: "auto-review",
                scope: crate::runs::TEST_SCOPE,
                ticket: "PROJ-1",
                lane: "mylane",
                repo: "axiom",
                worktree: &worktree,
                branch: "jowi-dev/proj-1-slug",
                prompt: "review it".to_string(),
                model: "opus".to_string(),
                pid: Some(77),
                mode: RunMode::Headless,
            },
            &ClaudeRunner,
        )
        .unwrap();

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.kind, "auto-review");
        assert_eq!(run.agent.as_deref(), Some("claude"));
        assert_eq!(run.repo.as_deref(), Some("axiom"));
    }

    fn worktree_test_lane(repo: &str, base_branch: Option<&str>) -> LaneConfig {
        LaneConfig {
            repo: repo.to_string(),
            prompt_file: None,
            base_branch: base_branch.map(str::to_string),
            model: None,
            max_turns: None,
            permission_mode: None,
            subagent: None,
        }
    }

    #[test]
    fn lane_worktree_places_a_ticket_under_the_lane_repo() {
        let lane = worktree_test_lane("/Users/jowi/Projects/axiom", None);

        let worktree = lane_worktree(Path::new("/wt"), "axiom", &lane, Some("PROJ-1")).unwrap();

        assert_eq!(
            worktree,
            LaneWorktree {
                repo_root: PathBuf::from("/Users/jowi/Projects/axiom"),
                repo: "axiom".to_string(),
                wt_name: "proj-1".to_string(),
                wt_path: PathBuf::from("/wt/axiom/proj-1"),
            }
        );
    }

    #[test]
    fn lane_worktree_without_a_ticket_is_named_after_the_lane() {
        let lane = worktree_test_lane("/Users/jowi/Projects/axiom", None);

        let worktree = lane_worktree(Path::new("/wt"), "partner", &lane, None).unwrap();

        assert_eq!(worktree.wt_path, PathBuf::from("/wt/axiom/partner"));
    }

    #[test]
    fn lane_worktree_rejects_an_empty_ticket() {
        let lane = worktree_test_lane("/Users/jowi/Projects/axiom", None);

        let err = lane_worktree(Path::new("/wt"), "axiom", &lane, Some(" ")).unwrap_err();

        assert!(matches!(err, RunLaneError::EmptyWorktreeName), "{err:?}");
    }

    #[test]
    fn lane_base_prefers_the_configured_base_branch() {
        let lane = worktree_test_lane("/repo", Some("staging"));
        let git = FakeGitOps::new().with_default_base(Ok("origin/main".to_string()));

        assert_eq!(lane_base(&git, "axiom", &lane).unwrap(), "staging");
    }

    #[test]
    fn lane_base_falls_back_to_the_repo_default_base() {
        let lane = worktree_test_lane("/repo", None);
        let git = FakeGitOps::new().with_default_base(Ok("origin/main".to_string()));

        assert_eq!(lane_base(&git, "axiom", &lane).unwrap(), "origin/main");
    }

    #[test]
    fn lane_base_without_any_base_is_no_base_branch() {
        let lane = worktree_test_lane("/repo", None);
        let git = FakeGitOps::new().with_default_base(Err(crate::work::git::GitError::Command {
            command: "git rev-parse".to_string(),
            exit_code: Some(128),
            stderr: String::new(),
        }));

        let err = lane_base(&git, "axiom", &lane).unwrap_err();

        assert!(
            matches!(err, RunLaneError::NoBaseBranch(ref lane) if lane == "axiom"),
            "{err:?}"
        );
    }
    #[test]
    fn dir_repo_key_is_the_final_path_component() {
        assert_eq!(
            dir_repo_key(Path::new("/Users/jowi/Projects/axiom")),
            "axiom"
        );
        assert_eq!(
            dir_repo_key(Path::new("/Users/jowi/Projects/axiom/")),
            "axiom"
        );
    }

    #[test]
    fn dir_repo_key_falls_back_to_the_whole_path_without_a_final_component() {
        assert_eq!(dir_repo_key(Path::new("/")), "/");
    }

    #[test]
    fn prepare_review_fix_refuses_a_dirty_worktree_and_creates_no_run_row() {
        let tmp = TempDir::new().unwrap();
        let paths = review_fix_paths(&tmp);
        let git = FakeGitOps::new().with_status_is_clean(Ok(false));
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 18, 10, 0, 0));
        let worktree = tmp.path().join("Worktrees/axiom/proj-1");

        let err = prepare_review_fix(
            &crate::work::admission::Admitted::for_test(),
            &git,
            &run_store,
            &clock,
            &paths,
            crate::runs::TEST_SCOPE,
            "PROJ-1",
            "mylane",
            "axiom",
            &worktree,
            "jowi-dev/proj-1-slug",
            "fix the review comments".to_string(),
            "opus".to_string(),
            None,
            RunMode::Headless,
            &ClaudeRunner,
        )
        .unwrap_err();

        assert!(matches!(err, ReviewFixError::WorktreeDirty(path) if path == worktree));
        assert_eq!(run_store.list_runs().unwrap().len(), 0);
    }

    #[test]
    fn prepare_review_fix_interactive_builds_a_tmux_hostable_invocation() {
        let tmp = TempDir::new().unwrap();
        let paths = review_fix_paths(&tmp);
        let git = FakeGitOps::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 18, 10, 0, 0));
        let worktree = tmp.path().join("Worktrees/axiom/proj-1");

        let prepared = prepare_review_fix(
            &crate::work::admission::Admitted::for_test(),
            &git,
            &run_store,
            &clock,
            &paths,
            crate::runs::TEST_SCOPE,
            "PROJ-1",
            "mylane",
            "axiom",
            &worktree,
            "jowi-dev/proj-1-slug",
            "fix the review comments".to_string(),
            "opus".to_string(),
            None,
            RunMode::Interactive,
            &ClaudeRunner,
        )
        .unwrap();

        assert_eq!(
            prepared.invocation.env_set,
            vec![(
                "TSKMSTR_SESSION_RUN_ID".to_string(),
                prepared.run_id.to_string()
            )]
        );
        let prompt = &prepared.invocation.args[0];
        assert!(prompt.contains("tm runs register --kind review-fix PROJ-1"));
        assert!(prompt.ends_with("fix the review comments"));
    }

    #[test]
    fn prepare_review_fix_records_the_current_pid_when_given_one() {
        let tmp = TempDir::new().unwrap();
        let paths = review_fix_paths(&tmp);
        let git = FakeGitOps::new();
        let run_store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
        let clock = FakeClock((2026, 8, 18, 10, 0, 0));
        let worktree = tmp.path().join("Worktrees/axiom/proj-1");

        let prepared = prepare_review_fix(
            &crate::work::admission::Admitted::for_test(),
            &git,
            &run_store,
            &clock,
            &paths,
            crate::runs::TEST_SCOPE,
            "PROJ-1",
            "mylane",
            "axiom",
            &worktree,
            "jowi-dev/proj-1-slug",
            "fix the review comments".to_string(),
            "opus".to_string(),
            Some(4242),
            RunMode::Headless,
            &ClaudeRunner,
        )
        .unwrap();

        let run = run_store.run_by_id(prepared.run_id).unwrap().unwrap();
        assert_eq!(run.pid, Some(4242));
    }
}
