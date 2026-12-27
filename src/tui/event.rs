//! Terminal wiring: the only module in `tui` that touches a real terminal or
//! performs network/process I/O.
//!
//! [`run`] owns the event loop; [`execute`] (local I/O, on the loop's own
//! thread) and [`execute_net`] (network I/O, on the worker thread -- see
//! below) are the thin translations from a [`Cmd`] to the [`Msg`]s it
//! produces, kept separate from the loop so they can be unit tested with
//! [`crate::jira::fake::FakeJiraClient`] instead of a live Jira and a real
//! terminal.
//!
//! Network-bound commands never run on the event loop (GitHub issue #56):
//! a provider or `gh` round trip is routinely a second or more, and running
//! one inline froze the board -- no redraws, no input -- for its duration.
//! [`run_cmds`] dispatches them (see [`is_net_cmd`]) over a channel to a
//! single worker thread ([`spawn_net_worker`]), which owns the network
//! half of the dependencies ([`NetDeps`]) and sends each resulting [`Msg`]
//! back for [`run`]'s poll loop to drain. The `Msg`/`Cmd` split already
//! modeled request/response, so moving `execute_net` off-thread changes
//! where it runs, not what it returns.
//!
//! [`Cmd::AttachSession`] is the one exception to the `execute` split:
//! attaching needs `&mut Terminal` to suspend and restore the alternate
//! screen around the blocking `tmux attach-session` call, which `execute`'s
//! signature has no access to (and shouldn't grow one just for this).
//! [`run_cmds`] intercepts it before it ever reaches `execute`, handles the
//! suspend/restore itself (see [`attach_session`]), and feeds the result
//! back through `update` as an ordinary [`Msg`] -- terminal-owning commands
//! like this stay synchronous by design: they intentionally hand the
//! terminal to another process, so there is no UI to keep alive.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use crossterm::event::{self, Event as CEvent, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use thiserror::Error;

use crate::blocker_stacking::{ParentEpics, Readiness, readiness};
use crate::cli::ready::AuditGate;
use crate::jira::client::RankAnchor;
use crate::ticketing::error::ProviderError;
use crate::ticketing::provider::{TicketProvider, TicketQuery};
use crate::ticketing::types::Issue;
use crate::tui::app::update;
use crate::tui::app::{
    App, AssignChoice, AuditStatusEntry, Cmd, Msg, TicketSummary, audit_indicator,
    auto_review_indicator, bot_watch_indicator, lane_run_indicator,
};
use crate::tui::keymap::{RetroOverlay, map_key};
use crate::tui::launcher::LaneLauncher;
use crate::tui::ui::draw;
use crate::work::audit::AUDIT_WINDOW_NAME;
use crate::work::bugbot::CLEANUP_WINDOW_NAME;
use crate::work::tmux::{AttachOutcome, TmuxOps, session_alive_probe};

/// How long to wait for a key press between redraws.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Which of [`Screen::Retro`]'s overlays `app` currently has open, for
/// [`map_key`]'s `retro_overlay` parameter. The two `App` fields are mutually
/// exclusive by construction (see [`App::show_retro_note_entry`]'s doc
/// comment), so `show_retro_note_entry` is checked first without needing to
/// assert the other is unset.
///
/// [`Screen::Retro`]: crate::tui::app::Screen::Retro
/// [`App::show_retro_note_entry`]: crate::tui::app::App::show_retro_note_entry
fn retro_overlay_for(app: &App) -> RetroOverlay {
    if app.show_retro_note_entry {
        RetroOverlay::NoteEntry
    } else if app.show_retro_severity_picker {
        RetroOverlay::SeverityPicker
    } else {
        RetroOverlay::None
    }
}

/// How long [`resolve_pr_for_ticket`]'s `gh pr list` lookup (the `o` key's
/// PR-vs-Jira picker) waits before giving up and falling back to opening
/// Jira directly, via [`crate::github::gh_cli::GhCli::pr_list_bounded`].
///
/// 8s: comfortably above how long an ordinary `gh pr list` call takes against
/// GitHub's API (a few hundred milliseconds to low seconds), so a healthy
/// network never spuriously falls back to Jira; short enough that a dead
/// network or expired `gh` auth -- which otherwise hangs forever -- gives a
/// timely answer. The lookup runs on the worker thread now (GitHub issue
/// #56), so a hang no longer freezes the board either way; the bound's
/// remaining job is capping how long the hung call occupies the worker's
/// one-at-a-time queue and how long the user waits for the picker.
const PR_LOOKUP_TIMEOUT: Duration = Duration::from_secs(8);

/// Run `kind` of a `tm pr watch` poll loop, filtered on by
/// [`load_bot_watch_status`].
const REVIEW_WATCH_KIND: &str = "review-watch";

/// Run `kind` of a bugbot-cleanup session, filtered on by
/// [`load_cleanup_status`]. Matches
/// [`crate::work::bugbot::launch_cleanup`]'s own `kind`.
const CLEANUP_KIND: &str = "bugbot-cleanup";

/// Errors that can occur while running the TUI.
#[derive(Debug, Error)]
pub enum TuiError {
    /// Setting up or tearing down the terminal, or drawing to it, failed.
    #[error("terminal I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// The network-facing dependencies of the board, owned by the network
/// worker thread rather than the event loop (GitHub issue #56): every
/// provider/`gh` call these back can take a network round trip, and running
/// one on the event loop freezes the board for its duration.
///
/// Kept separate from [`TuiDeps`] rather than borrowed out of it because the
/// two halves live on different threads: [`run`] moves a [`NetDepsBuilder`]
/// into the worker, which builds this struct *in place* there. Building
/// in-thread (instead of moving a constructed `NetDeps` across) is what lets
/// these fields keep their ordinary non-`Send` trait-object types --
/// [`crate::ticketing::github_provider::GithubProvider`] borrows leaked
/// `&'static` values (`dyn GhCli`, [`crate::runs::RunStore`]) that are not
/// `Sync`, so a constructed provider can never cross a thread boundary.
pub struct NetDeps {
    /// Client used to fetch tickets, transitions, and apply transitions.
    pub jira: Box<dyn TicketProvider>,
    /// `gh` CLI wrapper used by [`Cmd::ResolvePrForTicket`]/
    /// [`Cmd::ResolvePrForMerge`] to list a ticket's repo's open pull
    /// requests. The merge itself now runs through `tm merge` as a watched
    /// child ([`Cmd::LaunchMerge`], GitHub issue #61), not through this
    /// worker.
    pub gh: Box<dyn crate::github::gh_cli::GhCli>,
    /// `git` operations used by [`resolve_repo_root_for_pr_lookup`]'s
    /// `resolve_watch_repo_root` fallback (`git rev-parse` the repo root of
    /// `cwd`) when a ticket has no lane run to resolve a repo from.
    pub git: Box<dyn crate::work::git::GitOps>,
    /// The worker's own run-store connection (a [`crate::runs::RunStore`]
    /// wraps a single SQLite connection, so the event loop's
    /// [`TuiDeps::store`] cannot be shared across threads), used by
    /// [`resolve_repo_root_for_pr_lookup`] and [`fetch_retro_tickets`].
    /// The open error's text when the runs DB failed to open, with the
    /// same leniency stance as [`TuiDeps::store`]; kept (not dropped to
    /// `None`) so the board's needs-audit reason names the real failure,
    /// as `tm ready` does.
    pub store: Result<crate::runs::RunStore, String>,
    /// `config.work.lanes`, kept in full so
    /// [`resolve_repo_root_for_pr_lookup`] can look up a lane's `repo` the
    /// same way `tm pr watch`'s `crate::cli::pr::resolve_watch_repo_root`
    /// does.
    pub lanes: std::collections::BTreeMap<String, crate::config::LaneConfig>,
    /// The board process's working directory, passed to
    /// [`resolve_repo_root_for_pr_lookup`] as the `cwd` a lane-less ticket's
    /// PR lookup falls back to resolving a repo root from.
    pub cwd: std::path::PathBuf,
    /// The board's own repo's resolved backend identity, scoping the run
    /// rows [`resolve_repo_root_for_pr_lookup`] and [`fetch_retro_tickets`]
    /// read. A clone of [`TuiDeps::backend_identity`].
    pub backend_identity: crate::config::BackendIdentity,
    /// The AI coding agent, used by [`fetch_retro_tickets`] to shorten model
    /// names (see [`crate::runs::format_model_usage_compact`]). The same
    /// `&'static` value as [`TuiDeps::runner`]; sharing it across threads is
    /// what [`crate::agent::AgentRunner`]'s `Sync` supertrait exists for.
    pub runner: &'static dyn crate::agent::AgentRunner,
    /// `[ready] inherit_epic_blockers`: whether [`board_readiness`] marks a
    /// child of a locked epic blocked (GitHub issue #178).
    pub inherit_epic_blockers: bool,
    /// `[ready] require_audit`: whether [`board_readiness`] applies `tm
    /// ready`'s audit gate, reading verdicts from [`NetDeps::store`] (GitHub
    /// issue #193).
    pub require_audit: bool,
}

/// Builds the network worker thread's [`NetDeps`] in place on that thread --
/// see [`NetDeps`]'s doc comment for why the deps are built there rather
/// than moved across. `Send` is exactly the bound that makes the closure
/// itself movable while its *product* doesn't have to be; in practice the
/// closure captures only plain data (paths, config strings, a resolved
/// token).
pub type NetDepsBuilder = Box<dyn FnOnce() -> NetDeps + Send>;

/// Dependencies the TUI needs to talk to the ticket backend and (per
/// `docs/plans/board-audits.md`'s "Board integration" design) launch and
/// attach to board-launched ticket-audit sessions. Browsable ticket URLs
/// come from the provider itself ([`TicketProvider::issue_url`]), not a
/// separate base-URL field.
///
/// Holds only what the event loop's own thread uses; everything a network
/// round trip can hide behind lives in [`NetDeps`] on the worker thread
/// instead (GitHub issue #56).
pub struct TuiDeps {
    /// The configured default Jira project key, used to scope every
    /// assignee filter other than `Me`.
    pub project_key: String,
    /// Configured board column order, from
    /// [`crate::config::Config::board_column_order`]. Empty when
    /// unconfigured, leaving the board's default column ordering unchanged.
    pub board_column_order: Vec<String>,
    /// Handle to the run-state database, or `None` if it failed to open.
    /// Lenient by design (mirroring
    /// [`crate::cli::ticket::AuditStoreStatus`]'s stance for `tm ticket
    /// audit`'s read mode): a broken runs DB must never block the Jira
    /// board itself, only degrade audit status/launch to unavailable.
    pub store: Option<crate::runs::RunStore>,
    /// tmux operations used to list/launch/attach audit sessions.
    pub tmux: Box<dyn TmuxOps>,
    /// Validated `[work.audit]` settings; launching is disabled (a
    /// status-line error) when `dir` is unset. See
    /// [`crate::work::audit::launch_audit`].
    pub audit: crate::config::AuditConfig,
    /// Validated `[work.create]` settings; launching the ticket-creation
    /// session is disabled (a status-line error) when `dir` is unset. See
    /// [`crate::work::create::launch_create`].
    pub create: crate::config::CreateConfig,
    /// Validated `[work.manual]` settings; the board's manual-session key is
    /// disabled (a status-line error) when `dir` is unset or `windows` is
    /// empty. See [`crate::work::manual::ensure_manual_session`].
    pub manual: crate::config::ManualConfig,
    /// The user's home directory, used to expand a leading `~` in
    /// `audit.dir`/`create.dir`/`manual.dir`.
    pub home: std::path::PathBuf,
    /// Launcher used to spawn `tm work run <lane> <key>` for
    /// [`Cmd::LaunchLaneRun`] (see `docs/plans/board-lane-runs.md`). Boxed
    /// for the same trait+fake reason as `tmux`.
    pub launcher: Box<dyn LaneLauncher>,
    /// Validated `[work.review_watch]` settings, with its `[work.audit].dir`
    /// fallback already applied by [`crate::config::merge_work`]. Launching a
    /// cleanup session is disabled (a status-line error) when `dir` is unset;
    /// see [`crate::work::bugbot::launch_cleanup`].
    pub review_watch: crate::config::ReviewWatchConfig,
    /// Validated `[work.walkthrough]` settings for the board's `W` key (see
    /// [`crate::work::walkthrough::launch_walkthrough`]). Every field is
    /// optional; an empty section uses the runner's built-in prompt.
    pub walkthrough: crate::config::WalkthroughConfig,
    /// `[work] default_model`, which the audit, create and cleanup sessions'
    /// models fall back to after their own `model` keys (GitHub issue
    /// #143).
    pub work_default_model: Option<String>,
    /// The `[agent.<runner>]` models those sessions' model chain ends in.
    pub models: crate::config::ModelsConfig,
    /// `[work.agent_env]`, which every agent session the board launches
    /// gets (GitHub issue #274). See [`crate::work::agent_env`].
    pub agent_env: std::collections::BTreeMap<String, String>,
    /// `$XDG_DATA_HOME`, if set, used (with `home`) to locate the findings
    /// file a launched cleanup session's prompt points at.
    pub xdg_data_home: Option<std::path::PathBuf>,
    /// `[work] idle_hibernate_mins`: the board's poll hibernates interactive
    /// runs idle this long (GitHub issue #64); `0` disables it.
    pub idle_hibernate_mins: u64,
    /// How hibernation stops an idle agent: [`crate::runs::pid::kill_pid`]
    /// in production, a no-op in tests (which would otherwise kill the test
    /// process whose pid stands in for a live agent).
    pub kill_pid: fn(u32),
    /// `config.work.lanes` keys, threaded into
    /// [`crate::tui::app::App::with_lane_names`] at construction (see that
    /// method's doc comment).
    pub lane_names: Vec<String>,
    /// Count of configured `[work.lanes]` entries hidden from `lane_names`
    /// because their repo's resolved backend identity doesn't match this
    /// repo's own (see [`crate::config::compatible_lane_names`]), threaded
    /// into [`crate::tui::app::App::with_hidden_lane_count`] at
    /// construction. See GitHub issue #5 phase 2:
    /// `docs/plans/issue-5-lane-backend-routing.md`.
    pub hidden_lane_count: usize,
    /// The `lane_names` lanes' configs, in the same order, so an audit can
    /// root itself in the ticket's lane worktree (GitHub issue #252; see
    /// [`crate::work::audit::resolve_audit_placement`]).
    pub audit_lanes: Vec<(String, crate::config::LaneConfig)>,
    /// `[work] worktree_root`, `~`-expanded, where those lane worktrees live.
    pub worktree_root: std::path::PathBuf,
    /// `git` operations an audit launch uses to provision the ticket's lane
    /// worktree. Local-only (`git worktree add`, `git rev-parse`), so it
    /// runs on the event loop rather than through [`NetDeps`].
    pub git: Box<dyn crate::work::git::GitOps>,
    /// Whether `audit.dir` above was already redirected from
    /// `[work.audit].dir`'s configured value to the current repo (`cwd`)
    /// because the configured dir's resolved backend identity didn't match
    /// this repo's own (see [`crate::config::resolve_audit_host_dir`]).
    /// [`launch_audit_cmd`] notes this in its status-line message when
    /// `true`, per the plan's "surface the fallback in the status line"
    /// decision.
    pub audit_dir_fallback: bool,
    /// Whether `create.dir` above was already redirected from
    /// `[work.create].dir`'s configured value to the current repo (`cwd`)
    /// because the configured dir's resolved backend identity didn't match
    /// this repo's own — the same
    /// [`resolve_audit_host_dir`](crate::config::resolve_audit_host_dir)
    /// treatment `audit_dir_fallback` reports, applied to the create dir so
    /// an in-session `tm ticket create` files against the board's own
    /// backend. [`launch_create_and_attach`] notes this in its status-line
    /// message when `true`.
    pub create_dir_fallback: bool,
    /// The board's own repo's resolved backend identity (the same value
    /// issue #5's lane-compatibility filtering derives `lane_names` from).
    /// Its [`session_slug`](crate::config::BackendIdentity::session_slug)
    /// qualifies every ticket-session name the board builds or recognizes,
    /// so same-numbered tickets in different repos never alias (GitHub
    /// issue #10).
    pub backend_identity: crate::config::BackendIdentity,
    /// The AI coding agent board-launched audit/cleanup sessions run
    /// (Claude today; see [`crate::agent::AgentRunner`] and GitHub issue
    /// #17), selected by `config.agent` via `main.rs`'s `agent_runner_for`.
    pub runner: &'static dyn crate::agent::AgentRunner,
    /// The configured post-merge status target
    /// ([`crate::config::Config::status_on_merge`]), threaded into
    /// [`crate::tui::app::App::with_status_on_merge`] so the merge
    /// confirmation overlay can describe the follow-up transition. The
    /// merge itself now applies it via `tm merge`'s own flow
    /// ([`crate::work::merge::run_merge`]), spawned as a watched child --
    /// see [`Cmd::LaunchMerge`] (GitHub issue #61).
    pub status_on_merge: Option<String>,
    /// The autopilot host thread ticking the board's own scope, and
    /// `max_lanes` (GitHub issue #116).
    pub autopilot: AutopilotDeps,
    /// Memory and usage admission for the agents the board starts in
    /// process: audit, create and bugbot-cleanup sessions, and hibernate
    /// wake (GitHub issue #149). A refusal or warning shows in the status
    /// line. Lane runs, fix passes and merges go through their `tm`
    /// commands' own admission.
    pub admission: crate::work::admission::OwnedAdmission,
    /// Runs `thatch` for the broadcast key's `thatch chat broadcast`
    /// (GitHub issue #225) and for the run detail window's lane chat
    /// (GitHub issue #223).
    pub thatch: Box<dyn crate::work::thatch_chat::ThatchRunner>,
    /// The thatch project label broadcasts address: the board repo's
    /// `owner/name` origin slug (see
    /// [`crate::work::thatch_chat::detect_project`]). `None` when the repo
    /// has no GitHub origin remote.
    pub thatch_project: Option<String>,
}

/// Why the board's broadcast key can't send, or `None` when it can: thatch
/// must be on `PATH`, and the repo must have a project for thatch to
/// address (GitHub issue #225).
pub fn broadcast_unavailable(thatch_available: bool, project: Option<&str>) -> Option<String> {
    if !thatch_available {
        Some("thatch not found on PATH; broadcast unavailable".to_string())
    } else if project.is_none() {
        Some("no GitHub origin remote to name a thatch project; broadcast unavailable".to_string())
    } else {
        None
    }
}

/// One board-launched child (`tm work run`, `tm pr watch`, `tm review fix`,
/// or `tm merge`) that hasn't yet reported completion, tracked by [`run`]'s
/// event loop between [`run_cmds`]'s [`Cmd::LaunchLaneRun`]/
/// [`Cmd::LaunchBotWatch`]/[`Cmd::LaunchReviewFix`]/[`Cmd::LaunchMerge`]
/// interception (which creates the entry) and [`poll_pending_launches`]
/// (which removes it once
/// [`crate::tui::launcher::LaunchHandle::try_finish`] resolves).
struct PendingLaunch {
    /// The ticket key the launch was for, echoed back in the result `Msg`.
    /// For a [`PendingLaunchKind::Merge`] it is only a space-joined label;
    /// the kind itself carries the keys its result reports.
    key: String,
    /// Which `Msg` this entry's completion reports as.
    kind: PendingLaunchKind,
    /// The in-flight launcher child.
    handle: Box<dyn crate::tui::launcher::LaunchHandle>,
}

/// What a [`PendingLaunch`] was spawned for, which is all
/// [`poll_pending_launches`] needs in order to pick the right result `Msg`.
/// Both kinds share one launcher trait and one registry -- they differ only in
/// argv and in which `Msg` their completion feeds back through `update`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingLaunchKind {
    /// `tm work run <lane> <key>`; reports [`Msg::LaneRunLaunchResult`].
    LaneRun,
    /// `tm pr watch <key>`; reports [`Msg::BotWatchLaunchResult`].
    BotWatch,
    /// `tm review fix <key>`; reports [`Msg::ReviewFixLaunchResult`].
    ReviewFix,
    /// `tm merge <key>...`; reports [`Msg::MergePrResult`] (GitHub issue
    /// #61). Carries every key the child merges, since a batch (GitHub
    /// issue #68) clears all of them from `pending_merge_launches` at once
    /// while [`PendingLaunch::key`] holds only a single label.
    Merge {
        /// Every ticket key passed to `tm merge`, in argv order.
        keys: Vec<String>,
    },
    /// An overview-launched `tm merge <key>...` (GitHub issue #88), run in
    /// one scope's repo root; reports [`Msg::OverviewMergeResult`].
    OverviewMerge {
        /// The scope every key belongs to.
        scope: String,
        /// Every ticket key passed to `tm merge`, in argv order.
        keys: Vec<String>,
    },
}

/// Restores the terminal (raw mode and the alternate screen) when dropped.
///
/// Constructed immediately after `enable_raw_mode` succeeds, so the terminal
/// is restored whether `run` returns normally, returns an error, or the
/// current thread panics while the guard is in scope (`Drop` still runs
/// during unwinding).
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
    }
}

/// Run the interactive board until the user quits.
///
/// Enters raw mode and the alternate screen, spawns the network worker
/// thread (see [`spawn_net_worker`]), dispatches the initial ticket fetch
/// and every badge load, then loops: draw the current screen, wait up to
/// `POLL_INTERVAL` for a key press. A key press maps to a [`Msg`] which runs
/// through [`crate::tui::app::update`], executing any resulting [`Cmd`]s; a
/// timed-out poll feeds [`Msg::Tick`] through the same path (mirroring
/// [`run_watch`]), which is what drives [`Screen::Board`]'s periodic badge
/// polling ([`Cmd::LoadAuditStatus`], [`Cmd::LoadLaneRunStatus`],
/// [`Cmd::LoadBotWatchStatus`], [`Cmd::LoadCleanupStatus`] and
/// [`Cmd::LoadAutoReviewStatus`]). Every
/// iteration also drains the worker's completed results (so a finished
/// provider call lands within one poll interval) and polls `launches` (the
/// board-launched lane runs still in flight, per [`run_cmds`]'s
/// [`Cmd::LaunchLaneRun`] interception) via [`poll_pending_launches`],
/// feeding each result through `update` the same way a key press or tick
/// would. The terminal is always restored before returning, including on
/// error.
///
/// `net` is consumed here: the builder moves into the worker thread, which
/// is the only place [`NetDeps`] ever exists -- see its doc comment.
///
/// [`Screen::Board`]: crate::tui::app::Screen::Board
pub fn run(deps: TuiDeps, net: NetDepsBuilder) -> Result<(), TuiError> {
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    execute!(std::io::stdout(), EnterAlternateScreen)?;

    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut launches: Vec<PendingLaunch> = Vec::new();
    let (msg_tx, msg_rx) = std::sync::mpsc::channel();
    let net_tx = spawn_net_worker(net, msg_tx);

    let mut app = App {
        project_key: deps.project_key.clone(),
        session_slug: deps.backend_identity.session_slug(),
        board_column_order: deps.board_column_order.clone(),
        autopilot_scope: Some(deps.backend_identity.scope()),
        broadcast_unavailable: broadcast_unavailable(
            deps.thatch.available(),
            deps.thatch_project.as_deref(),
        ),
        ..App::new()
    }
    .with_lane_names(deps.lane_names.clone())
    .with_hidden_lane_count(deps.hidden_lane_count)
    .with_status_on_merge(deps.status_on_merge.clone());
    let query = app.board_query();
    // Registered through `admit_net_cmds` like every `update`-emitted
    // command, so the initial fetch shows the pending indicator and can't
    // be doubled by an early `r` press.
    let initial = crate::tui::app::admit_net_cmds(
        &mut app,
        vec![
            Cmd::FetchTickets { query },
            Cmd::ReapRuns,
            Cmd::LoadAuditStatus,
            Cmd::LoadLaneRunStatus,
            Cmd::LoadBotWatchStatus,
            Cmd::LoadCleanupStatus,
            Cmd::LoadAutoReviewStatus,
            Cmd::LoadAutopilotStatus {
                scopes: vec![deps.backend_identity.scope()],
            },
        ],
    );
    app = run_cmds(app, initial, &deps, &net_tx, &mut terminal, &mut launches);

    while !app.quit {
        terminal.draw(|frame| draw(frame, &app, deps.runner))?;

        if event::poll(POLL_INTERVAL)? {
            if let CEvent::Key(key_event) = event::read()?
                && key_event.kind == KeyEventKind::Press
                && let Some(msg) = map_key(
                    &app.screen,
                    app.show_help,
                    app.show_filter_picker,
                    app.show_epic_picker,
                    app.show_assign_picker,
                    app.show_lane_picker,
                    app.show_browser_picker,
                    app.is_rank_grabbed(),
                    app.show_run_detail,
                    app.confirm_open(),
                    retro_overlay_for(&app),
                    app.board_searching,
                    app.board_broadcasting,
                    key_event.code,
                )
            {
                let (next_app, cmds) = update(app, msg);
                app = run_cmds(next_app, cmds, &deps, &net_tx, &mut terminal, &mut launches);
            }
        } else {
            let (next_app, cmds) = update(app, Msg::Tick);
            app = run_cmds(next_app, cmds, &deps, &net_tx, &mut terminal, &mut launches);
        }

        while let Ok(msg) = msg_rx.try_recv() {
            let (next_app, cmds) = update(app, msg);
            app = run_cmds(next_app, cmds, &deps, &net_tx, &mut terminal, &mut launches);
        }

        for msg in drain_autopilot(&deps.autopilot) {
            let (next_app, cmds) = update(app, msg);
            app = run_cmds(next_app, cmds, &deps, &net_tx, &mut terminal, &mut launches);
        }

        for msg in poll_pending_launches(&mut launches) {
            let (next_app, cmds) = update(app, msg);
            app = run_cmds(next_app, cmds, &deps, &net_tx, &mut terminal, &mut launches);
        }
    }

    Ok(())
}

/// Spawn the network worker thread: build its [`NetDeps`] in place (see
/// that type's doc comment for why construction happens on the worker), then
/// serve [`Cmd`]s off `cmd_rx` one at a time through [`execute_net`],
/// sending each resulting [`Msg`] back over `msg_tx` for [`run`]'s poll loop
/// to drain. Returns the sender [`run_cmds`] dispatches network commands
/// into.
///
/// One worker, deliberately: commands execute in dispatch order, so a
/// stale result can never land after a fresher one for the same action
/// (e.g. two ticket fetches under a changed filter), and the existing
/// per-call timeout ([`PR_LOOKUP_TIMEOUT`]) bounds how long any one command
/// can occupy the queue. The merge itself no longer runs here at all -- see
/// [`Cmd::LaunchMerge`] (GitHub issue #61).
///
/// The thread is detached rather than joined: on quit, [`run`] drops the
/// returned sender, the worker's `for` loop ends after its current command
/// (a mid-flight network call finishes into a closed `msg_tx`, which it
/// ignores), and process exit reaps a call still hung inside a provider.
/// Joining would make quitting the board wait on that hang, which is the
/// exact defect this worker exists to remove.
fn spawn_net_worker(
    net: NetDepsBuilder,
    msg_tx: std::sync::mpsc::Sender<Msg>,
) -> std::sync::mpsc::Sender<Cmd> {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Cmd>();
    std::thread::spawn(move || {
        let net = net();
        for cmd in cmd_rx {
            for msg in execute_net(&net, cmd) {
                if msg_tx.send(msg).is_err() {
                    return;
                }
            }
        }
    });
    cmd_tx
}

/// Whether `cmd` performs provider/`gh` network I/O and therefore runs on
/// the worker thread (GitHub issue #56) instead of inline in [`run_cmds`].
/// Exactly the [`Cmd`]s [`execute_net`] handles.
fn is_net_cmd(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::FetchTickets { .. }
            | Cmd::FetchAssignableUsers { .. }
            | Cmd::FetchTransitions { .. }
            | Cmd::ApplyTransition { .. }
            | Cmd::AssignTicket { .. }
            | Cmd::RankTicket { .. }
            | Cmd::FetchRankTickets { .. }
            | Cmd::FetchRetroTickets { .. }
            | Cmd::ResolvePrForTicket { .. }
            | Cmd::ResolvePrForMerge { .. }
    )
}

/// The failure [`Msg`]s a network `cmd` reports when it could not be
/// dispatched to the worker at all (the worker thread died, so
/// [`std::sync::mpsc::Sender::send`] returned the command back). Mapping to
/// the same failure variant the command's own execution would produce keeps
/// every downstream consumer -- the status line, and the reducer's
/// in-flight bookkeeping -- on its ordinary path.
fn net_dispatch_failed(cmd: Cmd) -> Vec<Msg> {
    const REASON: &str = "network worker unavailable";
    match cmd {
        Cmd::FetchTickets { .. } => vec![Msg::TicketsFailed(REASON.to_string())],
        Cmd::FetchAssignableUsers { .. } => vec![Msg::AssignableUsersFailed(REASON.to_string())],
        Cmd::FetchTransitions { .. } => vec![Msg::TransitionsFailed(REASON.to_string())],
        Cmd::ApplyTransition { .. } => vec![Msg::TransitionFailed(REASON.to_string())],
        Cmd::AssignTicket { key, .. } => {
            vec![Msg::AssignFailed(format!("assign {key} failed: {REASON}"))]
        }
        Cmd::RankTicket { .. } => vec![Msg::RankFailed(REASON.to_string())],
        Cmd::FetchRankTickets { .. } => vec![Msg::RankTicketsFailed(REASON.to_string())],
        Cmd::FetchRetroTickets { .. } => vec![Msg::RetroTicketsFailed(REASON.to_string())],
        Cmd::ResolvePrForTicket { key, jira_url } => vec![Msg::BrowserOptionsResolved {
            key,
            jira_url,
            pr: None,
            note: Some(REASON.to_string()),
        }],
        Cmd::ResolvePrForMerge { key } => vec![Msg::MergePrResolved {
            key,
            pr: None,
            repo_root: None,
            note: Some(REASON.to_string()),
            chain: None,
        }],
        other => {
            debug_assert!(false, "net_dispatch_failed: not a network Cmd: {other:?}");
            Vec::new()
        }
    }
}

/// Execute every `Cmd` in `cmds`, feeding each resulting `Msg` back through
/// `update` (which may itself produce further `Cmd`s, e.g. loading
/// transitions after opening the detail screen).
///
/// [`Cmd::AttachSession`] is intercepted here rather than passed to `execute`:
/// see the module docs. [`Cmd::EnsureManualSession`] is intercepted for the
/// same reason (its ensure step ends in that very attach).
/// [`Cmd::LaunchLaneRun`]/[`Cmd::LaunchBotWatch`]/
/// [`Cmd::LaunchReviewFix`]/[`Cmd::LaunchMerge`] are intercepted for the
/// same kind of reason -- they need mutable access to `launches`, the
/// in-flight launcher registry,
/// which `execute`'s signature has no access to. A spawn failure feeds an
/// immediate launch-result `Msg` error straight through `update`; a spawn
/// success instead pushes a [`PendingLaunch`] onto `launches` for
/// [`poll_pending_launches`] to resolve later, once its
/// [`crate::tui::launcher::LaunchHandle::try_finish`] reports completion.
/// [`Cmd::ViewDiff`] is intercepted like [`Cmd::AttachSession`] (needs `&mut
/// Terminal` to suspend/restore around the blocking `vdiff` call -- see
/// [`view_diff`]).
///
/// Network commands (see [`is_net_cmd`]) are not executed here at all:
/// they're dispatched to the worker thread over `net_tx` and their result
/// [`Msg`]s come back through [`run`]'s drain of the worker's channel, so
/// the event loop keeps polling input and redrawing while a provider call
/// is out (GitHub issue #56). This is also what retired the forced
/// pre-draw workaround the PR-resolve and merge commands used to need: the
/// "resolving PR for <key>..." status line now reaches the screen through
/// the ordinary draw at the top of [`run`]'s loop, because the blocking
/// call no longer stands between `update` setting it and that draw.
///
/// Generic over the terminal backend (rather than fixed to
/// [`CrosstermBackend`]) purely so tests can drive it with
/// `ratatui::backend::TestBackend` instead of a real terminal.
fn run_cmds<B: Backend>(
    mut app: App,
    cmds: Vec<Cmd>,
    deps: &TuiDeps,
    net_tx: &std::sync::mpsc::Sender<Cmd>,
    terminal: &mut Terminal<B>,
    launches: &mut Vec<PendingLaunch>,
) -> App {
    let mut pending: VecDeque<Cmd> = cmds.into();
    while let Some(cmd) = pending.pop_front() {
        if is_net_cmd(&cmd) {
            if let Err(std::sync::mpsc::SendError(cmd)) = net_tx.send(cmd) {
                for msg in net_dispatch_failed(cmd) {
                    let (next_app, more_cmds) = update(app, msg);
                    app = next_app;
                    pending.extend(more_cmds);
                }
            }
            continue;
        }
        if let Cmd::AttachSession { session_name } = cmd {
            // One result `Msg` for every key that attaches (`a`, `b`, `s`,
            // and `m`'s attach step): the Cmd is "attach to this ticket's
            // session" in every case, and only its status line differs.
            // `Msg::AuditActionResult` stays for *launch* outcomes, which are
            // audit-specific. Hibernated runs in the session are resumed
            // first (GitHub issue #64).
            let sessions_dir =
                crate::runs::session::sessions_dir(&deps.home, deps.xdg_data_home.as_deref());
            let message = wake_and_attach(
                terminal,
                &deps.admission,
                deps.store.as_ref(),
                deps.tmux.as_ref(),
                &deps.agent_env,
                &session_name,
                &sessions_dir,
            );
            let (next_app, more_cmds) = update(app, Msg::SessionAttachResult(message));
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::LaunchCreate = cmd {
            // Launch-then-attach in one keypress (issue #15): the launch
            // itself is `execute`-shaped, but the immediate attach needs
            // `&mut Terminal`, so the whole command is intercepted here like
            // `Cmd::AttachSession`.
            let message = launch_create_and_attach(terminal, deps);
            let (next_app, more_cmds) = update(app, Msg::CreateActionResult(message));
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::EnsureManualSession { key } = cmd {
            // Intercepted for the same reason as `Cmd::AttachSession`: the
            // ensure step needs no terminal, but the attach that follows it
            // does. The ensure failing (not configured, tmux error) becomes
            // the status line and no attach is attempted.
            let (next_app, more_cmds) = match crate::work::manual::ensure_manual_session(
                deps.tmux.as_ref(),
                &deps.manual,
                &deps.home,
                &deps.backend_identity,
                &key,
            ) {
                Ok(outcome) => {
                    let sessions_dir = crate::runs::session::sessions_dir(
                        &deps.home,
                        deps.xdg_data_home.as_deref(),
                    );
                    let message = wake_and_attach(
                        terminal,
                        &deps.admission,
                        deps.store.as_ref(),
                        deps.tmux.as_ref(),
                        &deps.agent_env,
                        &outcome.session_name,
                        &sessions_dir,
                    );
                    update(app, Msg::SessionAttachResult(message))
                }
                Err(err) => update(app, Msg::SessionAttachResult(err.to_string())),
            };
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::LaunchLaneRun { lane, key } = cmd {
            let argv = lane_run_argv(&lane, &key);
            let (next_app, more_cmds) = spawn_watched_child(
                app,
                deps.launcher.as_ref(),
                None,
                launches,
                key,
                PendingLaunchKind::LaneRun,
                &argv,
            );
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::LaunchBotWatch { key } = cmd {
            let argv = bot_watch_argv(&key);
            let (next_app, more_cmds) = spawn_watched_child(
                app,
                deps.launcher.as_ref(),
                None,
                launches,
                key,
                PendingLaunchKind::BotWatch,
                &argv,
            );
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::ViewLogs { key } = cmd {
            let scope = deps.backend_identity.scope();
            let message = view_logs(
                terminal,
                deps.store.as_ref(),
                Some(&scope),
                &deps.home,
                &key,
            );
            let (next_app, more_cmds) = update(app, Msg::LogsActionResult(message));
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::ViewDiff { key } = cmd {
            let scope = deps.backend_identity.scope();
            let message = view_diff(terminal, deps.store.as_ref(), Some(&scope), &key);
            let (next_app, more_cmds) = update(app, Msg::DiffActionResult(message));
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::LaunchReviewFix { key } = cmd {
            let argv = review_fix_argv(&key);
            let (next_app, more_cmds) = spawn_watched_child(
                app,
                deps.launcher.as_ref(),
                None,
                launches,
                key,
                PendingLaunchKind::ReviewFix,
                &argv,
            );
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::LaunchMerge { keys } = cmd {
            let argv = merge_argv(&keys);
            let label = keys.join(" ");
            let (next_app, more_cmds) = spawn_watched_child(
                app,
                deps.launcher.as_ref(),
                None,
                launches,
                label,
                PendingLaunchKind::Merge { keys },
                &argv,
            );
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        for msg in execute(deps, cmd) {
            let (next_app, more_cmds) = update(app, msg);
            app = next_app;
            pending.extend(more_cmds);
        }
    }
    app
}

/// The argv [`Cmd::LaunchLaneRun`] spawns through
/// [`crate::tui::launcher::LaneLauncher::spawn`]: `tm work run <lane> <key>`,
/// as owned `String`s (the trait takes a general argv, not a lane/key pair,
/// so it can also spawn `tm pr watch <key>`).
fn lane_run_argv(lane: &str, key: &str) -> Vec<String> {
    vec![
        "work".to_string(),
        "run".to_string(),
        lane.to_string(),
        key.to_string(),
    ]
}

/// The argv [`Cmd::LaunchBotWatch`] spawns through
/// [`crate::tui::launcher::LaneLauncher::spawn`]: `tm pr watch <key>`, whose
/// own quick resolve-then-detach step (see `docs/plans/bugbot-watch.md`'s "CLI
/// surface") is what makes it watchable in the same way `tm work run`'s
/// preflight is.
fn bot_watch_argv(key: &str) -> Vec<String> {
    vec!["pr".to_string(), "watch".to_string(), key.to_string()]
}

/// The argv [`Cmd::LaunchReviewFix`] spawns through
/// [`crate::tui::launcher::LaneLauncher::spawn`]: `tm review fix <key>`, the
/// fixed contract agreed in `docs/plans/board-vdiff-review-loop.md`'s
/// "Decisions" section between this board half and `tm review fix`'s own
/// (concurrently developed) CLI half.
fn review_fix_argv(key: &str) -> Vec<String> {
    vec!["review".to_string(), "fix".to_string(), key.to_string()]
}

/// The argv [`Cmd::LaunchMerge`] spawns through
/// [`crate::tui::launcher::LaneLauncher::spawn`]: `tm merge <key>...`
/// (GitHub issue #61), one child for every key -- a single ticket or a
/// board batch (GitHub issue #68). `tm merge` re-resolves the PR itself, so unlike the old
/// direct-merge `Cmd`, no PR number rides along.
///
/// Always passes `--no-parents` (GitHub issue #273): the board's own
/// confirmation already decided which stacked parents join, by listing
/// their keys, and the child must never stop to ask on a terminal the
/// board owns.
fn merge_argv(keys: &[String]) -> Vec<String> {
    ["merge".to_string(), "--no-parents".to_string()]
        .into_iter()
        .chain(keys.iter().cloned())
        .collect()
}

/// Spawn `argv` as a watched child for `key`, registering it in `launches` on
/// success. A spawn failure never reaches the registry: it feeds the matching
/// launch-result `Msg` (an `Err`) straight back through `update`, returning
/// any further `Cmd`s that produced. The child runs in `cwd` when given (the
/// overview's repo-routed launches, GitHub issue #88). Shared by
/// [`Cmd::LaunchLaneRun`] and
/// [`Cmd::LaunchBotWatch`], which differ only in argv and result `Msg`.
fn spawn_watched_child(
    app: App,
    launcher: &dyn crate::tui::launcher::LaneLauncher,
    cwd: Option<&std::path::Path>,
    launches: &mut Vec<PendingLaunch>,
    key: String,
    kind: PendingLaunchKind,
    argv: &[String],
) -> (App, Vec<Cmd>) {
    match launcher.spawn_in(argv, cwd) {
        Ok(handle) => {
            launches.push(PendingLaunch { key, kind, handle });
            (app, Vec::new())
        }
        Err(err) => update(app, launch_result_msg(kind, key, Err(err))),
    }
}

/// The result `Msg` a [`PendingLaunchKind`] reports its outcome as.
///
/// [`PendingLaunchKind::Merge`] doesn't fit the other three's plain
/// `{ key, result }` shape: [`Msg::MergePrResult`] predates the watched-child
/// seam (GitHub issue #32, before #61 moved the merge itself onto it) and
/// carries `merged`/`message` instead, so its mapping is spelled out here
/// rather than reusing `result` directly -- `Ok(())` reports a merge (`tm
/// merge`'s own summary already printed to the terminal by the time this
/// fires; the board's message is deliberately generic), `Err` carries
/// [`crate::tui::launcher::LaunchHandle::try_finish`]'s stderr snippet,
/// which is exactly the line `tm merge`'s `ConflictsHandedBack` exit prints
/// (see `main.rs`'s `run_merge_cmd`) when the merge hands conflicts back.
fn launch_result_msg(kind: PendingLaunchKind, key: String, result: Result<(), String>) -> Msg {
    match kind {
        PendingLaunchKind::LaneRun => Msg::LaneRunLaunchResult { key, result },
        PendingLaunchKind::BotWatch => Msg::BotWatchLaunchResult { key, result },
        PendingLaunchKind::ReviewFix => Msg::ReviewFixLaunchResult { key, result },
        PendingLaunchKind::Merge { keys } => match result {
            Ok(()) => Msg::MergePrResult {
                message: format!("merged {} via tm merge", keys.join(", ")),
                keys,
                merged: true,
            },
            Err(message) => Msg::MergePrResult {
                keys,
                merged: false,
                message,
            },
        },
        PendingLaunchKind::OverviewMerge { scope, keys } => match result {
            Ok(()) => Msg::OverviewMergeResult {
                message: format!("merged {} via tm merge", keys.join(", ")),
                scope,
                keys,
                merged: true,
            },
            Err(message) => Msg::OverviewMergeResult {
                scope,
                keys,
                merged: false,
                message,
            },
        },
    }
}

/// Poll every entry in `launches` for completion (non-blocking, via
/// [`crate::tui::launcher::LaunchHandle::try_finish`]), removing each one
/// that finishes and returning its [`Msg::LaneRunLaunchResult`]. Entries
/// still in flight are left in `launches` untouched. Pure with respect to
/// `App` -- it only mutates the registry and returns `Msg`s -- so it's
/// tested here without a real event loop; [`run`] feeds the returned `Msg`s
/// through `update` itself.
fn poll_pending_launches(launches: &mut Vec<PendingLaunch>) -> Vec<Msg> {
    let mut msgs = Vec::new();
    launches.retain_mut(|pending| match pending.handle.try_finish() {
        Some(result) => {
            msgs.push(launch_result_msg(
                pending.kind.clone(),
                pending.key.clone(),
                result,
            ));
            false
        }
        None => true,
    });
    msgs
}

/// Resume any hibernated runs hosted in `session_name` before attaching to
/// it (GitHub issue #64), via [`crate::work::hibernate::wake_session`].
/// Returns a status-line prefix naming what was resumed, or the failure;
/// `None` when there was nothing to resume (or no store), in which case no
/// tmux call is made. A failure never blocks the attach that follows,
/// except an admission refusal (GitHub issue #149): that is `Err`, the
/// status line to show instead of attaching.
fn wake_hibernated(
    admission: &crate::work::admission::OwnedAdmission,
    store: Option<&crate::runs::RunStore>,
    tmux: &dyn TmuxOps,
    agent_env: &std::collections::BTreeMap<String, String>,
    session_name: &str,
    sessions_dir: &std::path::Path,
) -> Result<Option<String>, String> {
    let Some(store) = store else {
        return Ok(None);
    };
    let mut warning = Vec::new();
    match crate::work::hibernate::wake_session(
        &admission.deps(),
        store,
        tmux,
        agent_env,
        session_name,
        sessions_dir,
        &mut warning,
    ) {
        Ok(woken) if woken.is_empty() => Ok(None),
        Ok(woken) => {
            let windows: Vec<String> = woken
                .iter()
                .map(|run| format!("{session_name}:{}", run.window))
                .collect();
            Ok(Some(with_warning(
                format!("resumed hibernated run in {}", windows.join(", ")),
                crate::work::admission::warning_text(&warning),
            )))
        }
        Err(crate::work::hibernate::WakeError::Admission(err)) => Err(err.to_string()),
        Err(err) => Ok(Some(format!("resuming hibernated run failed: {err}"))),
    }
}

/// [`attach_session`], preceded by [`wake_hibernated`]; the status line
/// reports both. A wake admission refused does not attach.
fn wake_and_attach<B: Backend>(
    terminal: &mut Terminal<B>,
    admission: &crate::work::admission::OwnedAdmission,
    store: Option<&crate::runs::RunStore>,
    tmux: &dyn TmuxOps,
    agent_env: &std::collections::BTreeMap<String, String>,
    session_name: &str,
    sessions_dir: &std::path::Path,
) -> String {
    let woke = match wake_hibernated(
        admission,
        store,
        tmux,
        agent_env,
        session_name,
        sessions_dir,
    ) {
        Ok(woke) => woke,
        Err(refusal) => return refusal,
    };
    let attached = attach_session(terminal, tmux, session_name);
    match woke {
        Some(woke) => format!("{woke}; {attached}"),
        None => attached,
    }
}

/// Suspend the board's alternate screen and raw mode, run
/// [`TmuxOps::attach`] with inherited stdio — outside tmux that's a
/// blocking `tmux attach-session -t <session_name>` (until the user
/// detaches, e.g. `C-b d`, or the session ends); inside tmux it's a `tmux
/// switch-client -t <session_name>` that returns immediately while the
/// user's client is now showing the target session (issue #6) — then
/// restore the alternate screen and raw mode and clear the terminal so the
/// board redraws cleanly. In the switch case the board keeps running in its
/// own tmux window, ready for the user to jump back (`prefix + s`,
/// `switch-client -l`). Returns a status-line message describing the
/// outcome, worded per [`AttachOutcome`].
///
/// Shared by all three keys that attach: `a` (a live `audit` window), `b` (a
/// live `bugbot` window), and `s` (the ticket's session as such, issue #2
/// phase 5). They differ only in how they decide *which* session, which is
/// [`crate::tui::app`]'s job; the suspend/restore dance is identical, and is
/// the part that must not be reimplemented per key — getting the ordering
/// wrong strands the user's shell.
///
/// Ordering rationale: restore runs [`run`]'s setup operations in their
/// original order (`enable_raw_mode` then `EnterAlternateScreen`), and
/// suspend is its exact reverse (`LeaveAlternateScreen` then
/// `disable_raw_mode`), so the round trip unwinds and rebuilds the terminal
/// state symmetrically. Note this suspend order is the *reverse* of
/// [`TerminalGuard::drop`]'s (which disables raw mode first); both orders
/// restore a usable terminal, but the symmetric one is used here because
/// this pair must compose with a re-entry rather than end the program. Every step is best-effort (`let _ =`): if `tmux attach` itself
/// fails, the terminal must still be restored before the error is reported,
/// so a restore step failing too must not short-circuit the ones after it.
///
/// ## Manual test plan
///
/// The suspend/restore mechanics need a real terminal and a real `tmux`, so
/// (like `src/work/detach.rs`'s `RealDetachSpawner`, see its "What's
/// unit-tested vs. deferred to manual verification" section) they aren't
/// unit-tested; [`Cmd`] routing and the resulting status-line message are
/// (see this module's tests). Verify manually:
///
/// 1. Configure `[work.audit].dir` and launch a session from the board
///    (`a` on a ticket with no live audit session; the badge should read
///    `Starting` then `Running`).
/// 2. Press `a` again: confirm the board's alternate screen is left, the
///    terminal shows the `claude` session's own output, and typing works
///    normally (tmux's own raw mode takes over; this process's is off).
/// 3. Detach with `C-b d`: confirm the board's alternate screen re-enters,
///    the screen clears and redraws cleanly (no leftover tmux output visible
///    behind it), and the status line reads `detached from tm-<scope>-<key>`.
/// 4. Kill the tmux session from another terminal while attached (`tmux
///    kill-session -t tm-<scope>-<key>`); confirm `tmux attach-session`
///    exiting with an error still leaves this terminal fully usable (raw
///    mode re-enabled, alternate screen re-entered, board redrawn) rather
///    than stranding the shell.
/// 5. Press `s` on a ticket whose session holds a `work` window but no
///    `audit` one: it must still attach, where `a` would launch an audit.
/// 6. Press `s` on a ticket that has never been touched: no session exists,
///    so the status line reports the `tmux attach-session` failure and the
///    board must be fully usable afterwards (this is the same restore path
///    as step 4, reached without ever having attached).
/// 7. Run the board itself inside a tmux session and press `s` on a ticket
///    with a live session: the client must switch to that session (no
///    "sessions should be nested with care" refusal). Jump back to the
///    board's window (`prefix + s`): it must be redrawn cleanly with the
///    status line reading `switched client to tm-<scope>-<key>`.
fn attach_session<B: Backend>(
    terminal: &mut Terminal<B>,
    tmux: &dyn TmuxOps,
    session_name: &str,
) -> String {
    let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
    let _ = disable_raw_mode();

    let result = tmux.attach(session_name);

    let _ = enable_raw_mode();
    let _ = execute!(std::io::stdout(), EnterAlternateScreen);
    let _ = terminal.clear();

    match result {
        Ok(AttachOutcome::Detached) => format!("detached from {session_name}"),
        Ok(AttachOutcome::Switched) => format!("switched client to {session_name}"),
        Err(err) => format!("attach to {session_name} failed: {err}"),
    }
}

/// Run [`Cmd::ViewLogs`]: resolve `key`'s latest run (any `kind`, same
/// resolution [`Msg::ViewRunAction`]'s overlay uses) via
/// [`crate::cli::runs::resolve_run`], then its log path via
/// [`crate::cli::runs::resolve_log_path`], and open it in `less`, suspending
/// and restoring the board's terminal state around the blocking call exactly
/// like [`attach_session`]. Every failure mode (no store, no run, no log path,
/// missing file, pager launch failure) is reported as a status-line message
/// rather than an error -- viewing a log is a convenience action, not
/// something that should be able to crash the board.
fn view_logs<B: Backend>(
    terminal: &mut Terminal<B>,
    store: Option<&crate::runs::RunStore>,
    scope: Option<&str>,
    home: &std::path::Path,
    key: &str,
) -> String {
    let Some(store) = store else {
        return "no run store available".to_string();
    };
    let run = match crate::cli::runs::resolve_run(store, scope, key, None) {
        Ok(run) => run,
        Err(_) => return format!("no runs recorded for {key}"),
    };
    match existing_log_path(&run, home) {
        Ok(path) => page_log(terminal, &path, key),
        Err(message) => message,
    }
}

/// `run`'s log file (see [`crate::cli::runs::resolve_log_path`]), or the
/// status-line message saying why there isn't one on disk.
fn existing_log_path(
    run: &crate::runs::Run,
    home: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let Some(path) = crate::cli::runs::resolve_log_path(run, home) else {
        return Err(format!("run {} for {} has no log path", run.id, run.ticket));
    };
    if !path.exists() {
        return Err(format!("log file {} does not exist", path.display()));
    }
    Ok(path)
}

/// Run [`Cmd::ViewRunLogs`]'s resolution: run `run_id`'s log file and
/// ticket, or the status-line message saying why it can't be paged. Pulled
/// out of the watch loop's interception so it stays unit-testable.
fn resolve_run_log(
    store: &crate::runs::RunStore,
    run_id: i64,
    home: &std::path::Path,
) -> Result<(std::path::PathBuf, String), String> {
    let run = match store.run_by_id(run_id) {
        Ok(Some(run)) => run,
        Ok(None) => return Err(format!("no run with id {run_id}")),
        Err(err) => return Err(err.to_string()),
    };
    existing_log_path(&run, home).map(|path| (path, run.ticket))
}

/// Page `path` in `less`, suspending and restoring the TUI's terminal state
/// around the blocking call, and report the outcome for `key`'s log.
fn page_log<B: Backend>(terminal: &mut Terminal<B>, path: &std::path::Path, key: &str) -> String {
    let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
    let _ = disable_raw_mode();

    let result = std::process::Command::new("less")
        .arg("+G")
        .arg(path)
        .status();

    let _ = enable_raw_mode();
    let _ = execute!(std::io::stdout(), EnterAlternateScreen);
    let _ = terminal.clear();

    match result {
        Ok(status) if status.success() => format!("viewed log for {key}"),
        Ok(status) => format!("less exited with {status}"),
        Err(err) => format!("failed to launch pager: {err}"),
    }
}

/// Resolves the worktree directory [`Cmd::ViewDiff`] should launch `vdiff`
/// in: `key`'s latest `kind = "lane"` run's `worktree` column, per
/// `docs/plans/board-vdiff-review-loop.md`'s "Decisions" section (`vdiff`
/// has no `--pr` flag and detects the base branch itself, so the run row's
/// recorded `worktree` is all that's needed -- no path reconstruction).
///
/// Pulled out of [`view_diff`] so this resolution logic -- unlike the actual
/// `vdiff` launch, which needs a real terminal and a real subprocess --
/// stays unit-testable (see this module's tests). Checks the worktree still
/// exists on disk before returning it: a run row can outlive `tm work
/// remove`, which deletes the worktree but not its run history.
fn resolve_vdiff_worktree(
    store: Option<&crate::runs::RunStore>,
    scope: Option<&str>,
    key: &str,
) -> Result<std::path::PathBuf, String> {
    let store = store.ok_or_else(|| "no run store available".to_string())?;
    let run = crate::cli::runs::resolve_run(store, scope, key, Some("lane"))
        .map_err(|_| format!("no lane run for {key}"))?;
    let worktree = std::path::PathBuf::from(&run.worktree);
    if !worktree.is_dir() {
        return Err(format!(
            "worktree {} for {key} no longer exists",
            run.worktree
        ));
    }
    Ok(worktree)
}

/// The executable [`view_diff`] launches. A bare name, looked up on `PATH`:
/// every flag belongs in [`VDIFF_ARGS`], since anything in here is taken
/// literally as the file to execute.
const VDIFF_PROGRAM: &str = "vdiff";

/// The flags [`view_diff`] launches [`VDIFF_PROGRAM`] with. `--tui` selects
/// vdiff's ratatui frontend over its default egui window: the board is
/// already a terminal application the user is driving over a TTY (possibly a
/// remote one), so handing the review off to a windowed GUI is the wrong
/// medium — and on a machine with no display, no medium at all.
const VDIFF_ARGS: [&str; 1] = ["--tui"];

/// Run [`Cmd::ViewDiff`]: resolve `key`'s lane-run worktree (via
/// [`resolve_vdiff_worktree`]) and open it in `vdiff`, suspending and
/// restoring the board's terminal state around the blocking call exactly
/// like [`view_logs`]/[`attach_session`] -- `vdiff` is an interactive GUI/TUI
/// that needs the real TTY, per
/// `docs/plans/board-vdiff-review-loop.md`'s "Decisions" section. No
/// `--pr`/PR-resolution flags are passed: `vdiff` detects the worktree's base
/// branch itself.
///
/// Every failure mode is a status-line message rather than an error: no run
/// store, no lane run, a worktree that's since been removed (all three from
/// [`resolve_vdiff_worktree`]), and -- the one case only reachable past the
/// suspend/restore dance -- `vdiff` missing from `PATH`, distinguished from
/// other spawn failures via [`std::io::ErrorKind::NotFound`] so it reads as
/// "not installed" rather than looking like the board hung.
///
/// ## What's unit-tested vs. deferred to manual verification
///
/// [`resolve_vdiff_worktree`]'s resolution logic is exercised directly in
/// this module's tests. The actual `vdiff` launch and its interaction with a
/// real terminal are not -- matching [`view_logs`]'s and
/// `crate::tui::launcher::RealLaunchHandle`'s existing carve-outs for this
/// class of mechanics. Verify manually per
/// `docs/plans/board-vdiff-review-loop.md`'s "Manual verification" section.
fn view_diff<B: Backend>(
    terminal: &mut Terminal<B>,
    store: Option<&crate::runs::RunStore>,
    scope: Option<&str>,
    key: &str,
) -> String {
    let worktree = match resolve_vdiff_worktree(store, scope, key) {
        Ok(worktree) => worktree,
        Err(message) => return message,
    };

    let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
    let _ = disable_raw_mode();

    let result = std::process::Command::new(VDIFF_PROGRAM)
        .args(VDIFF_ARGS)
        .current_dir(&worktree)
        .status();

    let _ = enable_raw_mode();
    let _ = execute!(std::io::stdout(), EnterAlternateScreen);
    let _ = terminal.clear();

    match result {
        Ok(status) if status.success() => format!("reviewed {key} in vdiff"),
        Ok(status) => format!("vdiff exited with {status}"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            "vdiff not found on PATH".to_string()
        }
        Err(err) => format!("failed to launch vdiff: {err}"),
    }
}

/// Dependencies for `tm runs watch`: just the run store.
///
/// Deliberately separate from [`TuiDeps`] rather than a superset of it: `tm
/// runs watch` is a local-only command and must not drag a Jira client or
/// token into scope just to satisfy a shared dependency struct.
pub struct WatchDeps {
    /// Store used to load and reap runs.
    pub store: crate::runs::RunStore,
    /// The AI coding agent used only to shorten model names in the run
    /// detail window's event timeline (see
    /// [`crate::runs::format_model_usage_compact`]); selected by
    /// `config.agent` via `main.rs`'s `agent_runner_for`, same as
    /// [`TuiDeps::runner`]. Not a Jira/token dependency, so it doesn't
    /// violate this struct's "local-only" stance above.
    pub runner: &'static dyn crate::agent::AgentRunner,
    /// Used by the `s` (attach) key (GitHub issue #25) to reach the tmux
    /// session behind the highlighted run card. Local-only, like `runner`.
    pub tmux: Box<dyn TmuxOps>,
    /// The invoking repo's [`crate::config::BackendIdentity::session_slug`],
    /// or `""` when no config loads (`tm runs watch` stays lenient, like the
    /// rest of `tm runs`). Only the fallback for legacy unscoped run rows —
    /// scoped rows resolve their slug from their own recorded scope; see
    /// [`crate::tui::app::Msg::RunSessionAction`].
    pub session_slug: String,
    /// See [`TuiDeps::idle_hibernate_mins`].
    pub idle_hibernate_mins: u64,
    /// See [`TuiDeps::kill_pid`].
    pub kill_pid: fn(u32),
    /// Spawns the overview's write actions (`F` fix pass, `M` merge,
    /// GitHub issue #88) as watched `tm` children in each row's repo root.
    /// See [`TuiDeps::launcher`].
    pub launcher: Box<dyn crate::tui::launcher::LaneLauncher>,
    /// The invoking repo's `[work]` memory budget, shown against the
    /// running lanes' estimated cost in the overview's system header
    /// (GitHub issue #86). Off without a loaded config.
    pub memory: crate::config::MemoryConfig,
    /// The invoking repo's `[work] build_slots`, the header's slot total.
    /// `None` or `0` shows build slots as off.
    pub build_slots: Option<u32>,
    /// Where the build-slot lock files live (see
    /// [`crate::work::build_slots::root_dir`]), probed for slots in use.
    pub build_slot_lock_dir: std::path::PathBuf,
    /// The invoking repo's `[work.agent_env]`, which a resumed hibernated
    /// agent gets (GitHub issue #274). Empty without a loaded config.
    pub agent_env: std::collections::BTreeMap<String, String>,
    /// Keeps each lane's previous CPU reading between header samples. A
    /// `RefCell` because commands run against `&WatchDeps`.
    pub cpu_sampler: std::cell::RefCell<crate::runs::cpu::CpuSampler>,
    /// The user's home directory, for `L`'s fallback log path on the
    /// overview (see [`crate::cli::runs::resolve_log_path`]).
    pub home: std::path::PathBuf,
    /// Resolves an overview row's repo root from its worktree when its runs
    /// predate `runs.repo_root` (ADR-0009 decision 5), for `B`.
    pub repo_roots: RepoRootCache,
    /// The autopilot host thread and `max_lanes` (GitHub issue #116). The
    /// overview hands the host its rows' scopes; `tm runs watch` shares
    /// the loop, so `Tab` keeps ticking whatever the overview last set.
    pub autopilot: AutopilotDeps,
    /// Memory and usage admission for hibernate wake on attach (GitHub
    /// issue #149); see [`TuiDeps::admission`].
    pub admission: crate::work::admission::OwnedAdmission,
    /// Reads lane chat for the run detail window and the overview's
    /// waiting-on-a-reply signal (GitHub issue #223); see
    /// [`crate::work::thatch_chat`]. Local-only, like `tmux`.
    pub thatch: Box<dyn crate::work::thatch_chat::ThatchRunner>,
    /// Runs `Cmd::LoadOverview` on a worker thread so keys stay responsive
    /// while a refresh waits on the store, `thatch` or `git` (GitHub issue
    /// #291). `None` loads on the event-loop thread through `store`,
    /// `thatch` and `repo_roots` above, as tests do.
    pub overview_loader: Option<crate::tui::overview_loader::OverviewLoader>,
    /// Loads the runs board's cards on a worker thread (GitHub issue #290),
    /// so a slow load never blocks key presses. `None` loads on the
    /// event-loop thread instead, which tests use.
    pub runs_loader: Option<crate::tui::runs_loader::RunsLoader>,
}

/// The autopilot host a board or overview runs (GitHub issue #116).
#[derive(Default)]
pub struct AutopilotDeps {
    /// The background thread that ticks the view's scopes. `None` when the
    /// view's config didn't load, or in tests that don't tick.
    pub host: Option<crate::work::autopilot::AutopilotHost>,
    /// `[dispatch] max_lanes`, shown against the running lane count.
    pub max_lanes: usize,
    /// The board's repo checkout (its first target's), recorded when `+`
    /// queues a merge so `tm dispatch tick --all` can drain the queue
    /// (GitHub issue #247). `None` on the overview, whose rows carry their
    /// own.
    pub repo_root: Option<std::path::PathBuf>,
}

/// Run an autopilot [`Cmd`] against `store` and the host. `store` is
/// `None` when the board's runs DB failed to open.
fn execute_autopilot(
    store: Option<&crate::runs::RunStore>,
    autopilot: &AutopilotDeps,
    cmd: Cmd,
) -> Vec<Msg> {
    const NO_STORE: &str = "the runs DB is unavailable";
    match cmd {
        Cmd::LoadAutopilotStatus { scopes } => {
            let result = match store {
                Some(store) => crate::work::autopilot::load_status(
                    store,
                    &scopes,
                    autopilot.max_lanes,
                    crate::work::review_watch::Clock::now_unix_secs(
                        &crate::work::review_watch::SystemClock,
                    ),
                )
                .map_err(|err| err.to_string()),
                None => Err(NO_STORE.to_string()),
            };
            vec![Msg::AutopilotStatusLoaded(result)]
        }
        Cmd::ToggleAutopilot { scope, enabled } => {
            let result = match store {
                Some(store) => store
                    .set_autopilot(&scope, enabled)
                    .map_err(|err| err.to_string()),
                None => Err(NO_STORE.to_string()),
            };
            if result.is_ok()
                && enabled
                && let Some(host) = &autopilot.host
            {
                host.tick_now();
            }
            vec![Msg::AutopilotToggled {
                scope,
                enabled,
                result,
            }]
        }
        Cmd::SetAutopilotEpic { scope, epic } => {
            let result = match store {
                Some(store) => store
                    .set_autopilot_epic(&scope, epic.as_deref())
                    .map_err(|err| err.to_string()),
                None => Err(NO_STORE.to_string()),
            };
            vec![Msg::AutopilotEpicSet {
                scope,
                epic,
                result,
            }]
        }
        Cmd::SetAutopilotTargets(targets) => {
            if let Some(host) = &autopilot.host {
                host.set_targets(targets);
            }
            Vec::new()
        }
        other => {
            debug_assert!(false, "execute_autopilot: not an autopilot Cmd: {other:?}");
            Vec::new()
        }
    }
}

/// Every tick the autopilot host finished since the last call, as
/// [`Msg::AutopilotTicked`]s. Called once per loop iteration.
fn drain_autopilot(autopilot: &AutopilotDeps) -> Vec<Msg> {
    autopilot
        .host
        .as_ref()
        .map(|host| host.drain().into_iter().map(Msg::AutopilotTicked).collect())
        .unwrap_or_default()
}

/// Every overview load the worker thread finished since the last call, as
/// the [`Msg`]s that deliver them (see [`WatchDeps::overview_loader`]).
/// Called once per loop iteration; empty without a loader.
fn drain_overview_loads(deps: &WatchDeps) -> Vec<Msg> {
    deps.overview_loader
        .as_ref()
        .map(|loader| loader.drain().into_iter().map(overview_load_msg).collect())
        .unwrap_or_default()
}

/// The worktree-to-repo-root lookup a [`RepoRootCache`] memoises.
pub type RepoRootLookup = Box<dyn Fn(&std::path::Path) -> Option<std::path::PathBuf>>;

/// A memoised worktree-to-repo-root lookup for [`load_overview`]'s rows. The
/// overview reloads every other tick and the production lookup spawns `git
/// rev-parse --git-common-dir`, so each worktree is asked about once per
/// process, and a miss is remembered too: a worktree `tm merge` removed
/// doesn't come back.
pub struct RepoRootCache {
    lookup: RepoRootLookup,
    resolved: std::cell::RefCell<HashMap<std::path::PathBuf, Option<std::path::PathBuf>>>,
}

impl RepoRootCache {
    /// A cache over `lookup`.
    pub fn new(lookup: RepoRootLookup) -> Self {
        Self {
            lookup,
            resolved: std::cell::RefCell::new(HashMap::new()),
        }
    }

    /// The repo root for `worktree`, asking `lookup` only the first time.
    pub fn resolve(&self, worktree: &std::path::Path) -> Option<std::path::PathBuf> {
        if let Some(hit) = self.resolved.borrow().get(worktree) {
            return hit.clone();
        }
        let root = (self.lookup)(worktree);
        self.resolved
            .borrow_mut()
            .insert(worktree.to_path_buf(), root.clone());
        root
    }
}

/// Run the live runs kanban board until the user quits.
///
/// Mirrors [`run`]'s skeleton (raw mode, the alternate screen, a
/// [`TerminalGuard`], a [`POLL_INTERVAL`] poll loop), but starts on
/// [`crate::tui::app::Screen::Runs`], reaps and loads runs on startup, and
/// feeds [`Msg::Tick`] through [`update`] whenever a poll times out with no
/// key pressed (the board loop just redraws instead; the watch loop uses the
/// timeout as its clock for polling and periodic reaping).
pub fn run_watch(deps: WatchDeps) -> Result<(), TuiError> {
    run_watch_loop(
        deps,
        crate::tui::app::Screen::Runs,
        vec![Cmd::ReapRuns, Cmd::LoadRuns],
    )
}

/// Run `tm overview` (GitHub issue #83) until the user quits: the same loop
/// as [`run_watch`], started on [`crate::tui::app::Screen::Overview`]. The
/// two share one loop so `Tab` can switch between them in place.
pub fn run_overview(deps: WatchDeps) -> Result<(), TuiError> {
    run_watch_loop(
        deps,
        crate::tui::app::Screen::Overview,
        vec![Cmd::ReapRuns, Cmd::LoadOverview, Cmd::LoadSystem],
    )
}

/// The loop behind [`run_watch`] and [`run_overview`]: starts on `screen`
/// and runs `startup` before the first draw. Like the board's [`run`], it
/// polls the overview's in-flight `tm` children every iteration (see
/// [`poll_pending_launches`]).
fn run_watch_loop(
    deps: WatchDeps,
    screen: crate::tui::app::Screen,
    startup: Vec<Cmd>,
) -> Result<(), TuiError> {
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    execute!(std::io::stdout(), EnterAlternateScreen)?;

    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut launches: Vec<PendingLaunch> = Vec::new();

    let mut app = App {
        screen,
        session_slug: deps.session_slug.clone(),
        ..App::new()
    };
    app = run_watch_cmds(app, startup, &deps, &mut terminal, &mut launches);

    while !app.quit {
        terminal.draw(|frame| draw(frame, &app, deps.runner))?;

        if event::poll(POLL_INTERVAL)? {
            if let CEvent::Key(key_event) = event::read()?
                && key_event.kind == KeyEventKind::Press
                && let Some(msg) = map_key(
                    &app.screen,
                    app.show_help,
                    app.show_filter_picker,
                    app.show_epic_picker,
                    app.show_assign_picker,
                    app.show_lane_picker,
                    app.show_browser_picker,
                    app.is_rank_grabbed(),
                    app.show_run_detail,
                    app.confirm_open(),
                    RetroOverlay::None,
                    false,
                    false,
                    key_event.code,
                )
            {
                let (next_app, cmds) = update(app, msg);
                app = run_watch_cmds(next_app, cmds, &deps, &mut terminal, &mut launches);
            }
        } else {
            let (next_app, cmds) = update(app, Msg::Tick);
            app = run_watch_cmds(next_app, cmds, &deps, &mut terminal, &mut launches);
        }

        for msg in drain_runs(&deps) {
            let (next_app, cmds) = update(app, msg);
            app = run_watch_cmds(next_app, cmds, &deps, &mut terminal, &mut launches);
        }

        for msg in drain_autopilot(&deps.autopilot) {
            let (next_app, cmds) = update(app, msg);
            app = run_watch_cmds(next_app, cmds, &deps, &mut terminal, &mut launches);
        }

        for msg in drain_overview_loads(&deps) {
            let (next_app, cmds) = update(app, msg);
            app = run_watch_cmds(next_app, cmds, &deps, &mut terminal, &mut launches);
        }

        for msg in poll_pending_launches(&mut launches) {
            let (next_app, cmds) = update(app, msg);
            app = run_watch_cmds(next_app, cmds, &deps, &mut terminal, &mut launches);
        }
    }

    Ok(())
}

/// Best-effort producer side of the jump-back contract (GitHub issue #25,
/// riding #19/devtools#8's `@root_session` option): before the watch screen
/// switches the client into a run's session, point that session's
/// [`crate::work::tmux::ROOT_SESSION_OPTION`] back at the session the watch
/// client is currently in, so the external picker's jump-back key returns
/// to the watch in one motion. Outside tmux there is no client session to
/// record (and no need — detaching from `tmux attach-session` lands back in
/// the watch's own terminal), and every failure is swallowed: a stamp must
/// never block the attach itself.
fn stamp_root_session(tmux: &dyn TmuxOps, session_name: &str) {
    if let Ok(Some(host)) = tmux.current_session_name() {
        let _ =
            tmux.set_session_option(session_name, crate::work::tmux::ROOT_SESSION_OPTION, &host);
    }
}

/// Execute every `Cmd` in `cmds` against [`WatchDeps`], feeding each
/// resulting `Msg` back through `update` (which may itself produce further
/// `Cmd`s). Mirrors [`run_cmds`], including its [`Cmd::AttachSession`]
/// interception (the attach needs `&mut Terminal` to suspend/restore around
/// the blocking call — see the module docs); the watch additionally stamps
/// the jump-back option first, see [`stamp_root_session`]. The overview's
/// repo-routed actions (GitHub issue #88) are intercepted the same way:
/// [`Cmd::ViewDiffInScope`] needs the terminal for `vdiff`, and
/// [`Cmd::LaunchReviewFixIn`]/[`Cmd::LaunchMergeIn`] spawn into
/// `launches` with the row's repo root as cwd. [`Cmd::ViewRunLogs`] is
/// intercepted too, since paging also needs the terminal.
fn run_watch_cmds<B: Backend>(
    mut app: App,
    cmds: Vec<Cmd>,
    deps: &WatchDeps,
    terminal: &mut Terminal<B>,
    launches: &mut Vec<PendingLaunch>,
) -> App {
    let mut pending: VecDeque<Cmd> = cmds.into();
    while let Some(cmd) = pending.pop_front() {
        if let Cmd::AttachSession { session_name } = cmd {
            stamp_root_session(deps.tmux.as_ref(), &session_name);
            let sessions_dir = crate::runs::session::sessions_dir_from_process_env();
            let message = wake_and_attach(
                terminal,
                &deps.admission,
                Some(&deps.store),
                deps.tmux.as_ref(),
                &deps.agent_env,
                &session_name,
                &sessions_dir,
            );
            let (next_app, more_cmds) = update(app, Msg::SessionAttachResult(message));
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::ViewDiffInScope { scope, key } = cmd {
            let message = view_diff(terminal, Some(&deps.store), Some(&scope), &key);
            let (next_app, more_cmds) = update(app, Msg::DiffActionResult(message));
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::LaunchReviewFixIn { key, repo_root } = cmd {
            let argv = review_fix_argv(&key);
            let (next_app, more_cmds) = spawn_watched_child(
                app,
                deps.launcher.as_ref(),
                Some(&repo_root),
                launches,
                key,
                PendingLaunchKind::ReviewFix,
                &argv,
            );
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let Cmd::LaunchMergeIn {
            scope,
            repo_root,
            keys,
        } = cmd
        {
            let argv = merge_argv(&keys);
            let label = keys.join(" ");
            let (next_app, more_cmds) = spawn_watched_child(
                app,
                deps.launcher.as_ref(),
                Some(&repo_root),
                launches,
                label,
                PendingLaunchKind::OverviewMerge { scope, keys },
                &argv,
            );
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        if let (Cmd::LoadOverview, Some(loader)) = (&cmd, &deps.overview_loader) {
            loader.request();
            continue;
        }
        if let Cmd::ViewRunLogs { run_id } = cmd {
            let message = match resolve_run_log(&deps.store, run_id, &deps.home) {
                Ok((path, ticket)) => page_log(terminal, &path, &ticket),
                Err(message) => message,
            };
            let (next_app, more_cmds) = update(app, Msg::LogsActionResult(message));
            app = next_app;
            pending.extend(more_cmds);
            continue;
        }
        for msg in execute_watch(deps, cmd) {
            let (next_app, more_cmds) = update(app, msg);
            app = next_app;
            pending.extend(more_cmds);
        }
    }
    app
}

/// Translate a single [`Cmd`] into the [`Msg`]s it produces, for `tm runs
/// watch` and `tm overview`. Handles only the run-store `Cmd`s; every other
/// variant is unreachable from [`crate::tui::app::Screen::Runs`] and
/// [`crate::tui::app::Screen::Overview`].
fn execute_watch(deps: &WatchDeps, cmd: Cmd) -> Vec<Msg> {
    match cmd {
        Cmd::LoadRuns => load_runs(deps),
        Cmd::LoadOverview => load_overview(deps),
        Cmd::LoadSystem => load_system(deps),
        cmd @ (Cmd::LoadAutopilotStatus { .. }
        | Cmd::ToggleAutopilot { .. }
        | Cmd::SetAutopilotEpic { .. }
        | Cmd::SetAutopilotTargets(_)) => {
            execute_autopilot(Some(&deps.store), &deps.autopilot, cmd)
        }
        cmd @ (Cmd::LoadMergeQueue { .. }
        | Cmd::ToggleQueuedMerge { .. }
        | Cmd::MoveQueuedMerge { .. }
        | Cmd::RemoveQueuedMerge { .. }
        | Cmd::SetMergeEpic { .. }) => {
            crate::tui::merge_queue::execute(Some(&deps.store), None, cmd)
        }
        Cmd::LoadRunDetail { run_id } => load_run_detail(deps, run_id),
        Cmd::ReapRuns => reap_runs(deps),
        Cmd::OpenBoardWindow { repo_root } => match std::env::current_exe() {
            Ok(exe) => vec![Msg::OpenBoardResult(open_board_window(
                deps.tmux.as_ref(),
                &repo_root,
                &exe,
            ))],
            Err(err) => vec![Msg::OpenBoardResult(format!(
                "cannot find the tm executable: {err}"
            ))],
        },
        other => {
            debug_assert!(
                false,
                "execute_watch: unreachable Cmd from Screen::Runs/Overview: {other:?}"
            );
            Vec::new()
        }
    }
}

/// Run `Cmd::LoadRuns`. With [`WatchDeps::runs_loader`] set, ask the
/// worker thread for a load and return nothing: the cards arrive later
/// through [`drain_runs`] (GitHub issue #290). Without one, load on this
/// thread.
fn load_runs(deps: &WatchDeps) -> Vec<Msg> {
    if let Some(loader) = &deps.runs_loader {
        loader.request();
        return Vec::new();
    }
    vec![runs_load_msg(load_run_cards(&deps.store))]
}

/// Every runs load the worker finished since the last call, as
/// [`Msg::RunsLoaded`] or [`Msg::RunsFailed`]. Called once per loop
/// iteration; empty without a [`WatchDeps::runs_loader`].
fn drain_runs(deps: &WatchDeps) -> Vec<Msg> {
    deps.runs_loader
        .as_ref()
        .map(|loader| loader.drain().into_iter().map(runs_load_msg).collect())
        .unwrap_or_default()
}

/// The [`Msg`] that reports one runs load.
fn runs_load_msg(load: crate::tui::runs_loader::RunsLoad) -> Msg {
    match load {
        Ok(cards) => Msg::RunsLoaded(cards),
        Err(err) => Msg::RunsFailed(err),
    }
}

/// The cards `tm runs watch` shows, in two queries however many runs the
/// store holds (GitHub issue #290).
///
/// [`crate::runs::RunStore::watch_runs`] picks every unfinished run plus
/// the newest finished runs of the last week, up to
/// [`crate::runs::WATCH_FINISHED_LIMIT`]. Then
/// [`crate::runs::RunStore::latest_checklists`] reads the picked runs'
/// latest checklists, for each card's progress marker, in one query.
pub fn load_run_cards(
    store: &crate::runs::RunStore,
) -> Result<Vec<crate::tui::app::RunCard>, String> {
    let summaries = store
        .watch_runs(
            crate::runs::WATCH_FINISHED_WINDOW_SECS,
            crate::runs::WATCH_FINISHED_LIMIT,
        )
        .map_err(|err| err.to_string())?;
    let ids: Vec<i64> = summaries.iter().map(|summary| summary.id).collect();
    let mut checklists = store
        .latest_checklists(&ids)
        .map_err(|err| err.to_string())?;
    Ok(summaries
        .into_iter()
        .map(|summary| {
            let checklist = checklists.remove(&summary.id);
            run_summary_to_card(summary, checklist)
        })
        .collect())
}

/// Run `Cmd::LoadOverview` on the event-loop thread: [`load_overview_rows`]
/// against [`WatchDeps`]. `tm overview` itself loads on a worker thread
/// instead (see [`WatchDeps::overview_loader`]); this path serves tests and
/// any [`WatchDeps`] built without a loader.
fn load_overview(deps: &WatchDeps) -> Vec<Msg> {
    vec![overview_load_msg(load_overview_rows(
        &deps.store,
        deps.thatch.as_ref(),
        &deps.repo_roots,
    ))]
}

/// The [`Msg`] that delivers one overview load to `update`.
fn overview_load_msg(load: crate::tui::overview_loader::OverviewLoad) -> Msg {
    match load {
        Ok(rows) => Msg::OverviewLoaded(rows),
        Err(err) => Msg::RunsFailed(err),
    }
}

/// Join the run store into [`crate::runs::overview::OverviewRow`]s, one per
/// `(scope, ticket)`, for the tickets still in flight (see
/// [`crate::runs::RunStore::active_overview_runs`]). Older runs are never
/// read, so a refresh costs the same however much history the store holds
/// (GitHub issue #291).
///
/// Runs-only for now (GitHub issue #83): the tracker signals are empty, so
/// no row reaches a PR stage or Not started until the per-repo poller
/// (ADR-0009 slice 3) feeds them in. Repo roots come from `runs.repo_root`,
/// falling back to the row's worktree through `repo_roots` (GitHub issue
/// #87), which spawns at most one `git` per worktree.
///
/// Running runs with a session id are checked against thatch chat (GitHub
/// issue #223): one awaiting a reply reads as needs input. Without
/// `thatch` on `PATH` no run is flagged.
pub(crate) fn load_overview_rows(
    store: &crate::runs::RunStore,
    thatch: &dyn crate::work::thatch_chat::ThatchRunner,
    repo_roots: &RepoRootCache,
) -> crate::tui::overview_loader::OverviewLoad {
    use crate::runs::overview;
    let mut runs = store
        .active_overview_runs(overview::ACTIVE_SCOPE_WINDOW_SECS)
        .map_err(|err| err.to_string())?;
    flag_runs_awaiting_reply(thatch, &mut runs);
    Ok(overview::join_rows(
        &runs,
        &overview::TrackerSignals::default(),
        crate::tui::ui::STALE_HEARTBEAT_SECS,
        &|worktree| repo_roots.resolve(worktree),
    ))
}

/// Set [`crate::runs::overview::OverviewRun::awaiting_reply`] on each
/// running run whose thatch chat session is waiting on an answer.
fn flag_runs_awaiting_reply(
    thatch: &dyn crate::work::thatch_chat::ThatchRunner,
    runs: &mut [crate::runs::overview::OverviewRun],
) {
    let session_ids: Vec<String> = runs
        .iter()
        .filter(|run| run.status == crate::runs::RunStatus::Running)
        .filter_map(|run| run.session_id.clone())
        .collect();
    let waiting = crate::work::thatch_chat::lanes_awaiting_reply(thatch, &session_ids);
    for run in runs.iter_mut() {
        run.awaiting_reply = run.status == crate::runs::RunStatus::Running
            && run
                .session_id
                .as_ref()
                .is_some_and(|id| waiting.contains(id));
    }
}

/// Run `Cmd::LoadSystem`: sample the overview's system header (GitHub issue
/// #86, ADR-0009 decision 7). Lane memory is the latest footprint the
/// reaper recorded, CPU is sampled here per lane process tree, and the
/// budget figure is what admission would count (see
/// [`crate::work::admission::running_agent_estimate`]). A probe that can't
/// read on this platform shows as unknown, never as an error.
fn load_system(deps: &WatchDeps) -> Vec<Msg> {
    use crate::runs::system::{BudgetUse, SlotUse, SystemHeader, lane_totals};
    let lanes = match deps.store.running_lanes() {
        Ok(lanes) => lanes,
        Err(err) => return vec![Msg::RunsFailed(err.to_string())],
    };
    let (lane_cpu_percent, lane_mem_bytes) = lane_totals(
        &lanes,
        &mut deps.cpu_sampler.borrow_mut(),
        std::time::Instant::now(),
        &crate::runs::cpu::tree_cpu_time,
    );
    let budget = match deps.memory.budget_bytes {
        Some(budget_bytes) => {
            match crate::work::admission::running_agent_estimate(&deps.store, &deps.memory) {
                Ok(running) => Some(BudgetUse {
                    committed_bytes: running.bytes,
                    budget_bytes,
                }),
                Err(err) => return vec![Msg::RunsFailed(err.to_string())],
            }
        }
        None => None,
    };
    let build_slots = deps.build_slots.filter(|&n| n > 0).map(|total| SlotUse {
        in_use: crate::work::build_slots::slots_in_use(&deps.build_slot_lock_dir, total),
        total,
    });
    vec![Msg::SystemLoaded(SystemHeader {
        lanes: lanes.len(),
        lane_cpu_percent,
        lane_mem_bytes,
        host_cores: crate::runs::cpu::host_cores(),
        host_mem_bytes: crate::runs::cpu::host_memory_bytes(),
        pressure: crate::runs::footprint::memory_pressure(),
        budget,
        build_slots,
    })]
}

/// Run [`Cmd::OpenBoardWindow`]: append a window running `<exe> board` in
/// `repo_root` to the tmux session the overview runs in, named after the
/// repo directory. Outside tmux there is no session to add it to, so the
/// status line says so; every outcome is a status-line message.
fn open_board_window(
    tmux: &dyn TmuxOps,
    repo_root: &std::path::Path,
    exe: &std::path::Path,
) -> String {
    let session = match tmux.current_session_name() {
        Ok(Some(session)) => session,
        Ok(None) => return "B opens tm board in a new tmux window: not inside tmux".to_string(),
        Err(err) => return format!("cannot read the current tmux session: {err}"),
    };
    let repo = repo_root
        .file_name()
        .map_or_else(|| "repo".into(), |name| name.to_string_lossy());
    let command = format!(
        "{} board",
        crate::agent::shell_quote(&exe.to_string_lossy())
    );
    match tmux.new_window_with_command(
        &session,
        &format!("board-{repo}"),
        &repo_root.to_string_lossy(),
        &[],
        &command,
    ) {
        Ok(()) => format!("opened tm board for {}", repo_root.display()),
        Err(err) => format!("opening tm board for {} failed: {err}", repo_root.display()),
    }
}

/// Map a [`crate::runs::RunSummary`] to a [`crate::tui::app::RunCard`],
/// attaching its latest checklist (if any), as [`load_run_cards`] reads it.
fn run_summary_to_card(
    summary: crate::runs::RunSummary,
    checklist: Option<crate::runs::ChecklistState>,
) -> crate::tui::app::RunCard {
    crate::tui::app::RunCard {
        id: summary.id,
        ticket: summary.ticket,
        lane: summary.lane,
        kind: summary.kind,
        status: summary.status,
        age_secs: summary.age_secs,
        heartbeat_age_secs: summary.heartbeat_age_secs,
        last_event_kind: summary.last_event_kind,
        last_event_age_secs: summary.last_event_age_secs,
        awaiting_input: summary.awaiting_input,
        checklist,
        scope: summary.scope,
    }
}

/// Run `Cmd::LoadRunDetail`: load the run and its full event timeline for the
/// run detail floating window.
fn load_run_detail(deps: &WatchDeps, run_id: i64) -> Vec<Msg> {
    let run = match deps.store.run_by_id(run_id) {
        Ok(Some(run)) => run,
        Ok(None) => return vec![Msg::RunDetailFailed(format!("no run with id {run_id}"))],
        Err(err) => return vec![Msg::RunDetailFailed(err.to_string())],
    };
    load_run_detail_tail(&deps.store, deps.thatch.as_ref(), run)
}

/// Run `Cmd::LoadTicketRunDetail`: resolve `key`'s latest run (any `kind`)
/// and load its full detail, for the run detail floating window opened from
/// the board. Unlike [`load_run_detail`], `deps.store` may be absent (a
/// broken runs DB must never block the Jira board), so that case gets its
/// own `Msg::RunDetailFailed` rather than the debug-assert `execute` uses for
/// truly unreachable `Cmd`s.
fn load_ticket_run_detail(deps: &TuiDeps, key: &str) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::RunDetailFailed("run database unavailable".to_string())];
    };
    let run = match store.latest_run_for_ticket(Some(&deps.backend_identity.scope()), key) {
        Ok(Some(run)) => run,
        Ok(None) => return vec![Msg::RunDetailFailed(format!("no runs for {key}"))],
        Err(err) => return vec![Msg::RunDetailFailed(err.to_string())],
    };
    load_run_detail_tail(store, deps.thatch.as_ref(), run)
}

/// Shared tail of [`load_run_detail`]/[`load_ticket_run_detail`]: given a
/// resolved [`crate::runs::Run`], load its event timeline and its thatch
/// chat (GitHub issue #223) and produce [`Msg::RunDetailLoaded`], or
/// [`Msg::RunDetailFailed`] if the events can't be read. A run with no
/// session id, or no `thatch` on `PATH`, loads with no chat.
fn load_run_detail_tail(
    store: &crate::runs::RunStore,
    thatch: &dyn crate::work::thatch_chat::ThatchRunner,
    run: crate::runs::Run,
) -> Vec<Msg> {
    let events = match store.events_for_run(run.id) {
        Ok(events) => events,
        Err(err) => return vec![Msg::RunDetailFailed(err.to_string())],
    };
    let chat = run
        .session_id
        .as_deref()
        .and_then(|session_id| crate::work::thatch_chat::lane_chat(thatch, session_id));
    vec![Msg::RunDetailLoaded(Box::new(run_to_detail(
        run, events, chat,
    )))]
}

/// Map a [`crate::runs::Run`] plus its events and chat to a
/// [`crate::tui::app::RunDetail`].
fn run_to_detail(
    run: crate::runs::Run,
    events: Vec<crate::runs::RunEvent>,
    chat: Option<crate::work::thatch_chat::LaneChat>,
) -> crate::tui::app::RunDetail {
    let checklist = crate::runs::latest_checklist(&events);
    let tool_counts = crate::runs::tool_counts(&events);
    let model_usage = run_model_usage(run.model_usage.as_deref(), run.status, &events);
    let agent_usage = crate::runs::format_agent_usage(&crate::runs::aggregate_agent_usage(
        &crate::runs::collect_agent_usage(&events),
    ));
    crate::tui::app::RunDetail {
        id: run.id,
        ticket: run.ticket,
        lane: run.lane,
        kind: run.kind,
        status: run.status,
        worktree: run.worktree,
        branch: run.branch,
        pid: run.pid,
        session_id: run.session_id,
        cost_usd: run.cost_usd,
        num_turns: run.num_turns,
        pr_url: run.pr_url,
        blocker: run.blocker,
        started_at: run.started_at,
        ended_at: run.ended_at,
        events: events
            .into_iter()
            .map(|e| crate::tui::app::RunDetailEvent {
                at: e.at,
                kind: e.kind,
                detail: e.detail,
            })
            .collect(),
        checklist,
        tool_counts,
        model_usage,
        agent_usage,
        mem_current_bytes: run.mem_current_bytes,
        mem_peak_bytes: run.mem_peak_bytes,
        chat,
    }
}

/// Resolves a [`crate::tui::app::RunModelUsage`] for the run detail window:
/// prefers `model_usage_column` (the authoritative, cost-bearing snapshot
/// recorded by `tm runs finish --model-usage`), falling back to the
/// latest `usage` event's live snapshot while `status` is
/// [`crate::runs::RunStatus::Running`]. `None` when neither is available.
fn run_model_usage(
    model_usage_column: Option<&str>,
    status: crate::runs::RunStatus,
    events: &[crate::runs::RunEvent],
) -> Option<crate::tui::app::RunModelUsage> {
    if let Some(usage) = model_usage_column.and_then(crate::runs::parse_model_usage) {
        return Some(crate::tui::app::RunModelUsage {
            label: "Model usage",
            lines: crate::runs::format_model_usage(&usage),
        });
    }
    if status == crate::runs::RunStatus::Running
        && let Some(usage) = crate::runs::latest_usage(events)
    {
        return Some(crate::tui::app::RunModelUsage {
            label: "Model usage (live)",
            lines: crate::runs::format_model_usage(&usage),
        });
    }
    None
}

/// Run `Cmd::ReapRuns` on the watch screen: sample live runs' memory
/// footprint, then mark abandoned runs as terminal,
/// using the same staleness threshold as `tm runs reap`'s default (10
/// minutes) and a real tmux snapshot for the session-liveness probe (see
/// [`crate::runs::RunStore::reap`]). `WatchDeps` carries no tmux seam, so
/// unlike the board's [`reap_lane_runs`] this probe is not fakeable —
/// [`session_alive_probe`]'s tolerant fallback (no `tmux` binary reports
/// every session alive) keeps tests deterministic anyway.
fn reap_runs(deps: &WatchDeps) -> Vec<Msg> {
    // Sampled before reaping (GitHub issue #66), so a run's last sample
    // lands while its process is still there to measure.
    if let Err(err) = deps
        .store
        .sample_footprints(&crate::runs::footprint::tree_footprint)
    {
        return vec![Msg::RunsFailed(err.to_string())];
    }
    let session_alive = session_alive_probe(&crate::work::tmux::ShellTmuxOps);
    let reaped = match deps
        .store
        .reap(10, &crate::runs::pid::pid_alive, &session_alive)
    {
        Ok(reaped) => reaped,
        Err(err) => return vec![Msg::RunsFailed(err.to_string())],
    };
    // Idle hibernation (GitHub issue #64), as on the board.
    if let Err(err) = crate::work::hibernate::sweep_idle(
        &deps.store,
        deps.tmux.as_ref(),
        deps.idle_hibernate_mins,
        &crate::runs::pid::pid_alive,
        &deps.kill_pid,
    ) {
        return vec![Msg::RunsFailed(err.to_string())];
    }
    vec![Msg::RunsReaped(reaped.len())]
}

/// Translate a single local (non-network) [`Cmd`] into the [`Msg`]s it
/// produces, on the event loop's own thread.
///
/// Performs local I/O only (the runs DB, tmux queries, spawning the `open`
/// process); everything that can take a network round trip lives in
/// [`execute_net`] on the worker thread instead (GitHub issue #56), and
/// everything else in `tui` stays pure and terminal-free.
fn execute(deps: &TuiDeps, cmd: Cmd) -> Vec<Msg> {
    match cmd {
        Cmd::OpenUrl(url) => open_url(&url),
        Cmd::ReapRuns => reap_lane_runs(deps),
        Cmd::LoadAuditStatus => load_audit_status(deps),
        Cmd::LaunchAudit { key } => launch_audit_cmd(deps, &key),
        Cmd::LaunchWalkthrough { key } => launch_walkthrough_cmd(deps, &key),
        Cmd::LoadLaneRunStatus => load_lane_run_status(deps),
        Cmd::LoadBotWatchStatus => load_bot_watch_status(deps),
        Cmd::LoadCleanupStatus => load_cleanup_status(deps),
        Cmd::LoadAutoReviewStatus => load_auto_review_status(deps),
        cmd @ (Cmd::LoadAutopilotStatus { .. }
        | Cmd::ToggleAutopilot { .. }
        | Cmd::SetAutopilotEpic { .. }
        | Cmd::SetAutopilotTargets(_)) => {
            execute_autopilot(deps.store.as_ref(), &deps.autopilot, cmd)
        }
        cmd @ (Cmd::LoadMergeQueue { .. }
        | Cmd::ToggleQueuedMerge { .. }
        | Cmd::MoveQueuedMerge { .. }
        | Cmd::RemoveQueuedMerge { .. }
        | Cmd::SetMergeEpic { .. }) => crate::tui::merge_queue::execute(
            deps.store.as_ref(),
            deps.autopilot.repo_root.as_deref(),
            cmd,
        ),
        Cmd::LaunchCleanup { key } => launch_cleanup_cmd(deps, &key),
        Cmd::LoadTicketRunDetail { key } => load_ticket_run_detail(deps, &key),
        Cmd::RecordAudit { key } => record_audit(deps, &key),
        Cmd::RecordRetro {
            key,
            verdict,
            severity,
            notes,
        } => record_retro(deps, &key, verdict, severity, notes.as_deref()),
        Cmd::Broadcast { message } => broadcast_cmd(
            deps.thatch.as_ref(),
            deps.thatch_project.as_deref(),
            &message,
        ),
        // `Cmd::AttachSession`/`Cmd::ViewDiff` need `&mut Terminal` (to
        // suspend/restore the alternate screen around a blocking call --
        // `tmux attach`/`vdiff`, respectively); `Cmd::LaunchLaneRun`/
        // `Cmd::LaunchBotWatch`/`Cmd::LaunchReviewFix` need `&mut
        // Vec<PendingLaunch>` (the in-flight launcher registry) -- none of
        // which this function's signature has access to; `run_cmds` always
        // intercepts all of these before calling `execute` (see the module
        // docs). Network commands (`is_net_cmd`) are dispatched to the
        // worker thread before `execute` is reached, so they're unreachable
        // here too.
        //
        // The Jira board never enters `Screen::Runs` or `Screen::Overview`,
        // so `update` can never produce `Cmd::LoadRuns`/`Cmd::LoadRunDetail`
        // or the overview's scope-routed `*In` commands for `run`/`execute`
        // to handle either. (`Cmd::ReapRuns` *is* a board cmd since GitHub
        // issue #26 — the board reaps dead runs on its own poll — so it's
        // handled above.)
        other @ (Cmd::LoadRuns
        | Cmd::LoadOverview
        | Cmd::LoadSystem
        | Cmd::LoadRunDetail { .. }
        | Cmd::AttachSession { .. }
        | Cmd::LaunchCreate
        | Cmd::EnsureManualSession { .. }
        | Cmd::LaunchLaneRun { .. }
        | Cmd::LaunchBotWatch { .. }
        | Cmd::LaunchMerge { .. }
        | Cmd::ViewLogs { .. }
        | Cmd::ViewRunLogs { .. }
        | Cmd::OpenBoardWindow { .. }
        | Cmd::ViewDiff { .. }
        | Cmd::LaunchReviewFix { .. }
        | Cmd::ViewDiffInScope { .. }
        | Cmd::LaunchReviewFixIn { .. }
        | Cmd::LaunchMergeIn { .. }
        | Cmd::FetchTickets { .. }
        | Cmd::FetchAssignableUsers { .. }
        | Cmd::FetchTransitions { .. }
        | Cmd::ApplyTransition { .. }
        | Cmd::AssignTicket { .. }
        | Cmd::RankTicket { .. }
        | Cmd::FetchRankTickets { .. }
        | Cmd::FetchRetroTickets { .. }
        | Cmd::ResolvePrForTicket { .. }
        | Cmd::ResolvePrForMerge { .. }) => {
            debug_assert!(
                false,
                "execute: unreachable Cmd on the Jira board: {other:?}"
            );
            Vec::new()
        }
    }
}

/// Translate a single network-bound [`Cmd`] into the [`Msg`]s it produces,
/// on the worker thread (see [`spawn_net_worker`]). Exactly the [`Cmd`]s
/// [`is_net_cmd`] matches; every other variant is unreachable because
/// [`run_cmds`] only ever dispatches network commands here.
fn execute_net(deps: &NetDeps, cmd: Cmd) -> Vec<Msg> {
    match cmd {
        Cmd::FetchTickets { query } => fetch_tickets(deps, &query),
        Cmd::FetchAssignableUsers { project } => fetch_assignable_users(deps, &project),
        Cmd::FetchTransitions { key } => fetch_transitions(deps, &key),
        Cmd::ApplyTransition { key, transition_id } => apply_transition(deps, &key, &transition_id),
        Cmd::AssignTicket { key, choice } => assign_ticket_cmd(deps, &key, &choice),
        Cmd::FetchRankTickets { query } => fetch_rank_tickets(deps, &query),
        Cmd::RankTicket { key, anchor } => rank_ticket(deps, &key, anchor),
        Cmd::FetchRetroTickets { query } => fetch_retro_tickets(deps, &query),
        Cmd::ResolvePrForTicket { key, jira_url } => resolve_pr_for_ticket(deps, key, jira_url),
        Cmd::ResolvePrForMerge { key } => resolve_pr_for_merge(deps, key),
        other => {
            debug_assert!(
                false,
                "execute_net: unreachable Cmd on the network worker: {other:?}"
            );
            Vec::new()
        }
    }
}

/// Run `Cmd::LoadAuditStatus`: build the board's per-ticket audit badge map
/// from live `audit` tmux windows (see [`live_action_tickets`]) and the
/// latest `kind = "audit"` run per ticket, via [`audit_indicator`]'s pure
/// precedence rule.
///
/// `deps.store` being `None` (an unopenable runs DB) yields an empty map
/// rather than an error -- the Jira board must keep working without run-store
/// access. A `tmux.list_windows()` or `store.list_runs_filtered()` failure
/// is likewise treated as "nothing to report" rather than a board-wide error,
/// matching this command's role as best-effort background enrichment, not a
/// primary data load.
fn load_audit_status(deps: &TuiDeps) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::AuditStatusLoaded(HashMap::new())];
    };

    let sessions = live_action_tickets(
        &deps.tmux.list_windows().unwrap_or_default(),
        &ticket_session_prefix(&deps.backend_identity.session_slug()),
        AUDIT_WINDOW_NAME,
    );

    // `list_runs_filtered` orders active runs before terminal ones, and by
    // `started_at` descending within each group (see
    // `crate::runs::RunStore::list_runs_filtered`), so the first run seen
    // per ticket here is exactly "the live run if one exists, otherwise the
    // most recent terminal one" -- precisely the run `audit_indicator` wants.
    let mut latest_by_ticket: HashMap<String, (crate::runs::RunStatus, bool)> = HashMap::new();
    for run in store
        .list_runs_filtered(Some(&deps.backend_identity.scope()), Some("audit"))
        .unwrap_or_default()
    {
        latest_by_ticket
            .entry(run.ticket)
            .or_insert((run.status, run.awaiting_input));
    }

    let mut keys: HashSet<&String> = sessions.iter().collect();
    keys.extend(latest_by_ticket.keys());

    let mut status = HashMap::new();
    for key in keys {
        let window_live = sessions.contains(key);
        let run = latest_by_ticket.get(key).copied();
        if let Some(indicator) = audit_indicator(window_live, run) {
            status.insert(
                key.clone(),
                AuditStatusEntry {
                    indicator,
                    window_live,
                },
            );
        }
    }

    vec![Msg::AuditStatusLoaded(status)]
}

/// Run `Cmd::LoadLaneRunStatus`: build the board's per-ticket lane-run badge
/// map from the latest `kind = "lane"` run per ticket, via
/// [`lane_run_indicator`]'s pure precedence rule.
///
/// `deps.store` being `None`, or `list_runs_filtered` failing, yields an
/// empty map rather than an error, mirroring [`load_audit_status`]'s
/// leniency: this is best-effort background enrichment, not a primary data
/// load. Unlike `load_audit_status` there is no tmux-session liveness signal
/// to fold in here -- a lane run's indicator comes purely from its run row
/// (see `docs/plans/board-lane-runs.md`'s "Indicator mapping"), so this
/// always calls [`lane_run_indicator`] with `pending: false`. The
/// pending-launch overlay (`RunIndicator::Starting` for a ticket whose
/// launcher child is still in flight with no run row yet) is applied
/// reducer-side instead, by `Msg::LaneRunStatusLoaded` in `app.rs`, since
/// this function only sees `TuiDeps` and has no access to
/// `App::pending_lane_launches`.
/// Run `Cmd::ReapRuns` on the board: sample live runs' memory footprint
/// (GitHub issue #66), then mark runs whose process or tmux session
/// died as terminal, so the status loads that follow on the same poll report
/// their lanes relaunchable (GitHub issue #26). Then hibernate interactive runs
/// idle past [`TuiDeps::idle_hibernate_mins`] (GitHub issue #64). Same staleness threshold as
/// `tm runs reap`'s default; the session probe comes from the board's own
/// tmux seam, so tests drive it with a [`crate::work::tmux::FakeTmuxOps`].
///
/// Lenient like every other run-store consumer on the board: no store, no
/// reap. A reap *error* is reported through the same [`Msg::RunsFailed`]
/// path the watch screen uses.
fn reap_lane_runs(deps: &TuiDeps) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return Vec::new();
    };

    // Same sample-then-reap order as the watch screen's `reap_runs`.
    if let Err(err) = store.sample_footprints(&crate::runs::footprint::tree_footprint) {
        return vec![Msg::RunsFailed(err.to_string())];
    }
    let session_alive = session_alive_probe(deps.tmux.as_ref());
    let reaped = match store.reap(10, &crate::runs::pid::pid_alive, &session_alive) {
        Ok(reaped) => reaped,
        Err(err) => return vec![Msg::RunsFailed(err.to_string())],
    };
    // Idle hibernation (GitHub issue #64) rides along with the reap, so
    // the status loads that follow on this poll show it too.
    if let Err(err) = crate::work::hibernate::sweep_idle(
        store,
        deps.tmux.as_ref(),
        deps.idle_hibernate_mins,
        &crate::runs::pid::pid_alive,
        &deps.kill_pid,
    ) {
        return vec![Msg::RunsFailed(err.to_string())];
    }
    vec![Msg::RunsReaped(reaped.len())]
}

fn load_lane_run_status(deps: &TuiDeps) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::LaneRunStatusLoaded(HashMap::new())];
    };

    // `list_runs_filtered` orders active runs before terminal ones, and by
    // `started_at` descending within each group (see
    // `crate::runs::RunStore::list_runs_filtered`), so the first run seen
    // per ticket here is exactly "the live run if one exists, otherwise the
    // most recent terminal one" -- precisely what `lane_run_indicator` wants.
    let mut latest_by_ticket: HashMap<String, (crate::runs::RunStatus, bool, Option<i64>)> =
        HashMap::new();
    for run in store
        .list_runs_filtered(Some(&deps.backend_identity.scope()), Some("lane"))
        .unwrap_or_default()
    {
        latest_by_ticket.entry(run.ticket).or_insert((
            run.status,
            run.awaiting_input,
            run.ended_age_secs,
        ));
    }

    let mut status = HashMap::new();
    for (key, run) in latest_by_ticket {
        if let Some(indicator) = lane_run_indicator(false, Some(run)) {
            status.insert(key, indicator);
        }
    }

    vec![Msg::LaneRunStatusLoaded(status)]
}

/// Run `Cmd::LoadBotWatchStatus`: build the board's per-ticket PR bot-watch
/// badge map from the latest `kind = "review-watch"` run per ticket, via
/// [`bot_watch_indicator`]'s pure mapping.
///
/// Same leniency and same "latest run per ticket" ordering argument as
/// [`load_lane_run_status`], and the same absence of a tmux-session signal:
/// `tm pr watch`'s poll loop is a headless background process, so its run row
/// is the only source of truth (see `docs/plans/bugbot-watch.md`'s "Board
/// integration"). A ticket whose *launcher* child is still in flight has no
/// run row yet; that pending state is rendered from
/// `App::pending_bot_watch_launches` instead, which this function cannot see.
fn load_bot_watch_status(deps: &TuiDeps) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::BotWatchStatusLoaded(HashMap::new())];
    };

    let mut latest_by_ticket: HashMap<String, crate::runs::RunStatus> = HashMap::new();
    for run in store
        .list_runs_filtered(
            Some(&deps.backend_identity.scope()),
            Some(REVIEW_WATCH_KIND),
        )
        .unwrap_or_default()
    {
        latest_by_ticket.entry(run.ticket).or_insert(run.status);
    }

    let mut status = HashMap::new();
    for (key, run_status) in latest_by_ticket {
        if let Some(indicator) = bot_watch_indicator(Some(run_status)) {
            status.insert(key, indicator);
        }
    }

    vec![Msg::BotWatchStatusLoaded(status)]
}

/// Run `Cmd::LoadAutoReviewStatus`: build the board's per-ticket `review:`
/// badge map (GitHub issue #153) from the newest `kind = "auto-review"` run
/// per ticket ([`crate::runs::RunStore::latest_round_runs`]), via
/// [`auto_review_indicator`]'s pure mapping.
///
/// The loop-liveness input is a local [`crate::runs::pid::pid_alive`] check
/// on the loop's pid, so a fix pass between rounds still reads as
/// reviewing; nothing here calls GitHub. The loop records its pid as a
/// [`crate::work::auto_review::LOOP_PID_EVENT`] on each row it creates,
/// because an interactive round's own pid is its agent's (GitHub issue
/// #150); a row from before that event falls back to its recorded pid,
/// which was the loop's. Same leniency as [`load_bot_watch_status`]: a store error yields
/// an empty map rather than an error.
fn load_auto_review_status(deps: &TuiDeps) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::AutoReviewStatusLoaded(HashMap::new())];
    };

    let status = store
        .latest_round_runs(
            Some(&deps.backend_identity.scope()),
            crate::work::auto_review::AUTO_REVIEW_KIND,
        )
        .unwrap_or_default()
        .into_iter()
        .map(|run| {
            let loop_alive = run
                .loop_pid
                .or(run.pid)
                .is_some_and(crate::runs::pid::pid_alive);
            let badge = auto_review_indicator(run.status, run.round.as_deref(), loop_alive);
            (run.ticket, badge)
        })
        .collect();

    vec![Msg::AutoReviewStatusLoaded(status)]
}

/// Run `Cmd::LoadCleanupStatus`: build the board's per-ticket bugbot-cleanup
/// badge map from live `bugbot` tmux windows and the latest
/// `kind = "bugbot-cleanup"` run per ticket.
///
/// Structurally identical to [`load_audit_status`] -- same leniency, same
/// ordering argument, and the *same* [`audit_indicator`] precedence rule and
/// [`AuditStatusEntry`] output type, which were already generic over "a
/// tmux-hosted interactive session kind" rather than audits specifically (see
/// `docs/plans/bugbot-watch.md`'s "Ground truth"). Only the session-name
/// prefix, the window name, and the run `kind` differ.
fn load_cleanup_status(deps: &TuiDeps) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::CleanupStatusLoaded(HashMap::new())];
    };

    let sessions = live_action_tickets(
        &deps.tmux.list_windows().unwrap_or_default(),
        &ticket_session_prefix(&deps.backend_identity.session_slug()),
        CLEANUP_WINDOW_NAME,
    );

    let mut latest_by_ticket: HashMap<String, (crate::runs::RunStatus, bool)> = HashMap::new();
    for run in store
        .list_runs_filtered(Some(&deps.backend_identity.scope()), Some(CLEANUP_KIND))
        .unwrap_or_default()
    {
        latest_by_ticket
            .entry(run.ticket)
            .or_insert((run.status, run.awaiting_input));
    }

    let mut keys: HashSet<&String> = sessions.iter().collect();
    keys.extend(latest_by_ticket.keys());

    let mut status = HashMap::new();
    for key in keys {
        let window_live = sessions.contains(key);
        let run = latest_by_ticket.get(key).copied();
        if let Some(indicator) = audit_indicator(window_live, run) {
            status.insert(
                key.clone(),
                AuditStatusEntry {
                    indicator,
                    window_live,
                },
            );
        }
    }

    vec![Msg::CleanupStatusLoaded(status)]
}

/// The ticket keys that currently have a *live window* for action
/// `window_name` in a session named `<session_prefix><lowercased key>` --
/// the board's liveness signal for tmux-hosted actions.
///
/// Window names, not session existence: a ticket's session collects one
/// window per action taken against it, so its existence only says the ticket
/// has been touched (see [`TmuxOps::list_windows`]). A window that exists but
/// whose pane has died (`remain-on-exit`) is aftermath, not a running action,
/// so `dead` windows are excluded.
///
/// Round-trip assumption, unchanged from the session-prefix scheme this
/// replaced: Jira ticket keys are always uppercase (`PROJ-123`) and the
/// session-name functions only ever lowercase -- never otherwise transform --
/// the key, so uppercasing the stripped suffix recovers the original key
/// exactly.
fn live_action_tickets(
    windows: &[crate::work::tmux::TmuxWindow],
    session_prefix: &str,
    window_name: &str,
) -> HashSet<String> {
    windows
        .iter()
        .filter(|window| {
            !window.dead && crate::work::tmux::window_action(&window.name) == window_name
        })
        .filter_map(|window| window.session.strip_prefix(session_prefix))
        .map(str::to_uppercase)
        .collect()
}

/// Session-name prefix every ticket session of the board's own scope shares
/// (see [`crate::work::naming::ticket_session_name`]), and so the prefix
/// [`live_action_tickets`] strips. One prefix for both badge maps now that a
/// ticket's audit and bugbot windows live in the same session -- the *window*
/// name is what tells them apart. Computed from the board's own
/// [`crate::config::BackendIdentity::session_slug`] rather than a bare
/// `tm-`, so sessions belonging to another repo's same-numbered tickets are
/// simply not recognized (GitHub issue #10).
fn ticket_session_prefix(session_slug: &str) -> String {
    format!("tm-{session_slug}-")
}

/// The model defaults the board's interactive sessions resolve against.
fn model_defaults(deps: &TuiDeps) -> crate::work::model::ModelDefaults<'_> {
    crate::work::model::ModelDefaults {
        work_default: deps.work_default_model.as_deref(),
        models: &deps.models,
        agent_env: &deps.agent_env,
    }
}

/// Run `Cmd::LaunchAudit`: launch a ticket-audit session for `key` via
/// [`crate::work::audit::launch_audit`], mapping the outcome to a
/// status-line message. `deps.store` being `None` surfaces as `runs db
/// unavailable` rather than attempting a launch that has nowhere to
/// pre-register a run row.
fn launch_audit_cmd(deps: &TuiDeps, key: &str) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::AuditActionResult("runs db unavailable".to_string())];
    };

    let worktrees = crate::work::audit::AuditWorktrees {
        git: deps.git.as_ref(),
        worktree_root: deps.worktree_root.clone(),
        lanes: deps.audit_lanes.clone(),
    };
    let message = match crate::work::audit::launch_audit(
        &deps.admission.deps(),
        store,
        deps.tmux.as_ref(),
        &worktrees,
        &deps.audit,
        &deps.home,
        &deps.backend_identity,
        deps.runner,
        model_defaults(deps),
        key,
    ) {
        Ok(crate::work::audit::LaunchOutcome {
            fallback: Some(reason),
            warning,
            ..
        }) if deps.audit_dir_fallback => with_warning(
            format!(
                "launched audit for {key} in the current repo (configured audit dir is \
                 backend-incompatible; {reason}) -- press a to attach"
            ),
            warning,
        ),
        Ok(crate::work::audit::LaunchOutcome {
            fallback: Some(reason),
            warning,
            ..
        }) => with_warning(
            format!("launched audit for {key} in [work.audit].dir ({reason}) -- press a to attach"),
            warning,
        ),
        Ok(outcome) => with_warning(
            format!("launched audit for {key} -- press a to attach"),
            outcome.warning,
        ),
        Err(crate::work::audit::AuditLaunchError::AlreadyRunning {
            session_name,
            window_name,
        }) => {
            format!("audit already running ({session_name}:{window_name}) -- press a to attach")
        }
        Err(err) => err.to_string(),
    };
    vec![Msg::AuditActionResult(message)]
}

/// Run `Cmd::LaunchWalkthrough`: launch a change-walkthrough session for
/// `key` via [`crate::work::walkthrough::launch_walkthrough`], mapping the
/// outcome to a status-line message. `deps.store` being `None` surfaces as
/// `runs db unavailable`, as in [`launch_audit_cmd`]: the lane run the
/// walkthrough needs is read from it.
fn launch_walkthrough_cmd(deps: &TuiDeps, key: &str) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::WalkthroughActionResult(
            "runs db unavailable".to_string(),
        )];
    };

    let launch_deps = crate::work::walkthrough::WalkthroughLaunchDeps {
        store,
        tmux: deps.tmux.as_ref(),
        runner: deps.runner,
        model_defaults: model_defaults(deps),
        admission: deps.admission.deps(),
    };
    let request = crate::work::walkthrough::WalkthroughLaunchRequest {
        cfg: &deps.walkthrough,
        home: &deps.home,
        identity: &deps.backend_identity,
        key,
    };

    let message = match crate::work::walkthrough::launch_walkthrough(&launch_deps, &request) {
        Ok(outcome) => with_warning(
            format!("launched walkthrough for {key} -- press s to attach"),
            outcome.warning,
        ),
        Err(crate::work::walkthrough::WalkthroughLaunchError::AlreadyRunning {
            session_name,
            window_name,
        }) => format!(
            "walkthrough already running ({session_name}:{window_name}) -- press s to attach"
        ),
        Err(err) => err.to_string(),
    };
    vec![Msg::WalkthroughActionResult(message)]
}

/// Run `Cmd::LaunchCreate`: launch the scope's ticket-creation session via
/// [`crate::work::create::launch_create`] and attach to it immediately
/// (issue #15's dictation flow), returning the status-line message the user
/// sees once they detach and land back on the board.
///
/// An [`AlreadyRunning`](crate::work::create::CreateLaunchError::AlreadyRunning)
/// outcome attaches too — a second `c` press is "take me back to my draft",
/// never a duplicate session. Only `NotConfigured` and tmux failures skip
/// the attach, surfacing as a plain status line; so does an admission
/// refusal (GitHub issue #149). Unlike [`launch_audit_cmd`]
/// there is no `deps.store` guard: the `create` row the launch pre-registers
/// (GitHub issue #156) is telemetry, skipped when the store is unavailable,
/// so a broken runs DB never blocks creating tickets.
fn launch_create_and_attach<B: Backend>(terminal: &mut Terminal<B>, deps: &TuiDeps) -> String {
    let (session_name, warning) = match crate::work::create::launch_create(
        &deps.admission.deps(),
        deps.store.as_ref(),
        deps.tmux.as_ref(),
        &deps.create,
        &deps.home,
        &deps.backend_identity,
        deps.runner,
        model_defaults(deps),
    ) {
        Ok(outcome) => (outcome.session_name, outcome.warning),
        Err(crate::work::create::CreateLaunchError::AlreadyRunning { session_name, .. }) => {
            (session_name, None)
        }
        Err(err) => return err.to_string(),
    };
    let message = with_warning(
        attach_session(terminal, deps.tmux.as_ref(), &session_name),
        warning,
    );
    if deps.create_dir_fallback {
        format!(
            "{message} (create session ran in the current repo; configured create dir is \
             backend-incompatible)"
        )
    } else {
        message
    }
}

/// Appends an admission warning (GitHub issue #149) to a launch's status
/// message.
fn with_warning(message: String, warning: Option<String>) -> String {
    match warning {
        Some(warning) => format!("{message} ({warning})"),
        None => message,
    }
}

/// Run `Cmd::LaunchCleanup`: launch a bugbot-cleanup session for `key` via
/// [`crate::work::bugbot::launch_cleanup`], mapping the outcome to a
/// status-line message. Mirrors [`launch_audit_cmd`] exactly, including its
/// `deps.store` being `None` case: there would be nowhere to pre-register the
/// run row.
fn launch_cleanup_cmd(deps: &TuiDeps, key: &str) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::BotsActionResult("runs db unavailable".to_string())];
    };

    let launch_deps = crate::work::bugbot::CleanupLaunchDeps {
        store,
        tmux: deps.tmux.as_ref(),
        runner: deps.runner,
        model_defaults: model_defaults(deps),
        admission: deps.admission.deps(),
    };
    let request = crate::work::bugbot::CleanupLaunchRequest {
        cfg: &deps.review_watch,
        home: &deps.home,
        xdg_data_home: deps.xdg_data_home.as_deref(),
        identity: &deps.backend_identity,
        key,
        unattended: false,
    };

    let message = match crate::work::bugbot::launch_cleanup(&launch_deps, &request) {
        Ok(outcome) => with_warning(
            format!("launched bugbot cleanup for {key} -- press b to attach"),
            outcome.warning,
        ),
        Err(crate::work::bugbot::CleanupLaunchError::AlreadyRunning {
            session_name,
            window_name,
        }) => {
            format!(
                "bugbot cleanup already running ({session_name}:{window_name}) -- press b to attach"
            )
        }
        Err(err) => err.to_string(),
    };
    vec![Msg::BotsActionResult(message)]
}

/// Search for tickets matching `query` and map them to
/// [`crate::tui::app::TicketSummary`]s. Shared by `Cmd::FetchTickets` and
/// `Cmd::FetchRankTickets`, which differ only in which `Msg` the result (or
/// error) becomes.
fn search_tickets(deps: &NetDeps, query: &TicketQuery) -> Result<TicketPage, ProviderError> {
    let result = deps.jira.search(query)?;
    Ok(TicketPage {
        truncated: result.next_page_token.is_some(),
        tickets: result
            .issues
            .into_iter()
            .map(|issue| to_ticket_summary(deps.jira.as_ref(), issue))
            .collect(),
    })
}

/// What [`search_tickets`] found: the mapped tickets, plus whether
/// [`crate::ticketing::provider::TicketProvider::search`] stopped on its page budget
/// with more matches unfetched.
struct TicketPage {
    tickets: Vec<TicketSummary>,
    truncated: bool,
}

impl TicketPage {
    /// The truncation warning to append after the screen's loaded message,
    /// or nothing when the results are complete.
    fn truncation_msg(&self) -> Option<Msg> {
        self.truncated.then_some(Msg::SearchTruncated {
            shown: self.tickets.len(),
        })
    }
}

/// Run `Cmd::FetchTickets`: search for tickets matching `query`, fill in
/// each one's epic ([`TicketProvider::hydrate_parents`], one batched call on
/// GitHub), classify each one's worker-lane readiness ([`board_readiness`],
/// GitHub issue #62), and map them to
/// [`crate::tui::app::TicketSummary`]s.
///
/// Emits [`Msg::TicketsLoaded`], then [`Msg::SearchTruncated`] if the search
/// hit its page budget, then [`Msg::BoardDegraded`] if the epics or a
/// readiness input couldn't be fetched -- last, so the status line keeps
/// the note the missing epic lines or affected `?` glyphs need explaining
/// by. A failed epic lookup leaves every card without an epic line but
/// never fails the fetch.
fn fetch_tickets(deps: &NetDeps, query: &TicketQuery) -> Vec<Msg> {
    let result = match deps.jira.search(query) {
        Ok(result) => result,
        Err(err) => return vec![Msg::TicketsFailed(err.to_string())],
    };
    let truncated = result.next_page_token.is_some();
    let mut issues = result.issues;
    let epics_degraded = deps
        .jira
        .hydrate_parents(&mut issues)
        .err()
        .map(|err| format!("epics unknown: could not load parents ({err})"));
    let (readiness, readiness_degraded) =
        board_readiness(deps, &mut issues, epics_degraded.is_none());
    let degraded = [readiness_degraded, epics_degraded]
        .into_iter()
        .flatten()
        .reduce(|a, b| format!("{a}; {b}"));
    let page = TicketPage {
        truncated,
        tickets: issues
            .into_iter()
            .zip(readiness)
            .map(|(issue, readiness)| TicketSummary {
                readiness,
                ..to_ticket_summary(deps.jira.as_ref(), issue)
            })
            .collect(),
    };
    let truncation = page.truncation_msg();
    let mut msgs = vec![Msg::TicketsLoaded(page.tickets)];
    msgs.extend(truncation);
    msgs.extend(degraded.map(Msg::BoardDegraded));
    msgs
}

/// Classify every issue in `issues` (one [`Readiness`] each, in order) via
/// [`crate::blocker_stacking::readiness`] -- the same rule `tm ready <KEY>`
/// applies -- plus a status-line note when an input lookup failed.
///
/// Cost is bounded per refresh, not per ticket: one
/// [`TicketProvider::hydrate_blockers`] (a no-op on Jira, one batched
/// GraphQL query on GitHub) and at most one [`GhCli::pr_list_all`] against
/// the board's own repo (`deps.cwd`), skipped entirely when no issue has a
/// direct blocker.
///
/// A card under an epic inherits the epic's blockers (GitHub issue #178,
/// [`ParentEpics`]): each distinct parent epic costs one
/// [`TicketProvider::get_issue`] per refresh, however many of its children
/// are on the board.
///
/// Failure never reads as ready: a failed blocker fetch makes every card
/// [`Readiness::Unknown`] (no blocker data at all), and so do unknown
/// parents (`parents_known` false) while inheritance is on, since any card
/// might sit under a locked epic. A failed PR list makes every card *with*
/// blockers unknown (a card with none is still ready, since `decide` never
/// needs PRs for it), and a failed epic lookup makes that epic's children
/// unknown.
///
/// A ready or stackable card that fails `tm ready`'s audit gate
/// ([`board_audit_gate`]) becomes [`Readiness::NeedsAudit`] (GitHub issue
/// #193): autopilot will skip it, so it must not read as launchable.
///
/// [`GhCli::pr_list_all`]: crate::github::gh_cli::GhCli::pr_list_all
fn board_readiness(
    deps: &NetDeps,
    issues: &mut [Issue],
    parents_known: bool,
) -> (Vec<Readiness>, Option<String>) {
    if let Err(err) = deps.jira.hydrate_blockers(issues) {
        return (
            vec![Readiness::Unknown; issues.len()],
            Some(format!(
                "readiness unknown: could not load blockers ({err})"
            )),
        );
    }
    if deps.inherit_epic_blockers && !parents_known {
        return (
            vec![Readiness::Unknown; issues.len()],
            Some("readiness unknown: parent epics unknown".to_string()),
        );
    }
    let epics = ParentEpics::from_provider(deps.jira.as_ref(), deps.inherit_epic_blockers);
    let mut degraded = None;
    let prs = if issues.iter().any(|issue| epics.needs_prs(issue)) {
        match deps.gh.pr_list_all(&deps.cwd) {
            Ok(prs) => Some(prs),
            Err(err) => {
                let note = crate::github::gh_cli::permanence_note(&err);
                degraded = Some(format!(
                    "readiness unknown for blocked tickets: could not list PRs ({err}){note}"
                ));
                None
            }
        }
    } else {
        None
    };
    let gate = board_audit_gate(deps);
    let readiness = issues
        .iter()
        .map(|issue| match readiness(issue, prs.as_deref(), &epics) {
            ready @ (Readiness::Ready | Readiness::Stackable { .. }) => {
                match gate.needs_audit(&issue.key) {
                    Some(reason) => Readiness::NeedsAudit { reason },
                    None => ready,
                }
            }
            other => other,
        })
        .collect();
    (readiness, degraded)
}

/// `tm ready`'s audit gate over the worker's own runs DB, so a card reads
/// [`Readiness::NeedsAudit`] exactly when `tm ready` and the dispatcher
/// would skip it. A runs DB that failed to open fails closed, as it does
/// for `tm ready`, with the open error as the reason.
fn board_audit_gate(deps: &NetDeps) -> AuditGate<'_> {
    match (&deps.store, deps.require_audit) {
        (_, false) => AuditGate::Off,
        (Ok(store), true) => AuditGate::Store {
            store,
            scope: deps.backend_identity.scope(),
        },
        (Err(err), true) => AuditGate::Unavailable(err.clone()),
    }
}

/// Run `Cmd::FetchRankTickets`: search for the project's full ranked ticket
/// list for [`crate::tui::app::Screen::Rank`].
fn fetch_rank_tickets(deps: &NetDeps, query: &TicketQuery) -> Vec<Msg> {
    match search_tickets(deps, query) {
        Ok(page) => {
            let truncation = page.truncation_msg();
            let mut msgs = vec![Msg::RankTicketsLoaded(page.tickets)];
            msgs.extend(truncation);
            msgs
        }
        Err(err) => vec![Msg::RankTicketsFailed(err.to_string())],
    }
}

/// Run `Cmd::FetchRetroTickets`: search for shipped tickets matching `query`,
/// drop any that already have a recorded retro verdict (via
/// [`crate::runs::RunStore::retro_verdicts_for_tickets`]'s batch lookup), and
/// enrich the rest with their latest `kind = "lane"` run's cost/model info,
/// for [`crate::tui::app::Screen::Retro`].
///
/// Requires `deps.store`: unlike the board's badge polls (which degrade to
/// an empty map when the runs DB is unavailable, since badges are best-effort
/// enrichment of a still-useful board), the retro board's entire reason to
/// exist is filtering by recorded verdicts -- showing an unfiltered list
/// would be actively misleading, not just less enriched. So a missing store
/// fails the whole screen with a status-line message instead.
pub fn fetch_retro_tickets(deps: &NetDeps, query: &TicketQuery) -> Vec<Msg> {
    // No truncation warning here, unlike the board and rank screens: this
    // list is filtered down again below (tickets with a recorded verdict drop
    // out), so a "showing first N" count taken from the fetch wouldn't match
    // what ends up on screen. The 30-day window keeps it well inside one
    // search's page budget anyway.
    let tickets = match search_tickets(deps, query) {
        Ok(page) => page.tickets,
        Err(err) => return vec![Msg::RetroTicketsFailed(err.to_string())],
    };
    let Ok(store) = &deps.store else {
        return vec![Msg::RetroTicketsFailed(
            "run database unavailable".to_string(),
        )];
    };

    let scope = deps.backend_identity.scope();
    let keys: Vec<String> = tickets.iter().map(|t| t.key.clone()).collect();
    let verdicts = match store.retro_verdicts_for_tickets(Some(&scope), &keys) {
        Ok(verdicts) => verdicts,
        Err(err) => return vec![Msg::RetroTicketsFailed(err.to_string())],
    };

    let mut rows = Vec::new();
    for ticket in tickets {
        if verdicts.contains_key(&ticket.key) {
            continue;
        }
        let run = match store.latest_run_for_ticket_kind(Some(&scope), &ticket.key, Some("lane")) {
            Ok(Some(run)) => Some(crate::tui::app::RetroRunInfo {
                cost_usd: run.cost_usd,
                model_summary: run
                    .model_usage
                    .as_deref()
                    .and_then(crate::runs::parse_model_usage)
                    .and_then(|usage| crate::runs::format_model_usage_compact(&usage, deps.runner)),
            }),
            Ok(None) => None,
            Err(err) => return vec![Msg::RetroTicketsFailed(err.to_string())],
        };
        rows.push(crate::tui::app::RetroRow {
            key: ticket.key,
            summary: ticket.summary,
            url: ticket.url,
            run,
        });
    }
    vec![Msg::RetroTicketsLoaded(rows)]
}

/// Run `Cmd::RecordAudit`: record a passing audit verdict for `key` in the
/// board's scope, the same row `tm ticket audit KEY --record ready` writes,
/// so the next refresh and the next dispatcher tick both see it pass the
/// audit gate. `deps.store` being unavailable degrades to
/// [`Msg::AuditMarkFailed`], like [`record_retro`].
pub fn record_audit(deps: &TuiDeps, key: &str) -> Vec<Msg> {
    let failed = |err: &dyn std::fmt::Display| {
        vec![Msg::AuditMarkFailed(format!(
            "could not record audit for {key}: {err}"
        ))]
    };
    let Some(store) = &deps.store else {
        return failed(&"run database unavailable");
    };
    match store.record_audit(
        &deps.backend_identity.scope(),
        key,
        crate::cli::ready::PASSING_AUDIT_VERDICT,
        None,
    ) {
        Ok(()) => vec![Msg::AuditMarked {
            key: key.to_string(),
        }],
        Err(err) => failed(&err),
    }
}

/// Run [`Cmd::Broadcast`]: send `message` to `project`'s live sessions
/// through `thatch chat broadcast` and report who received it (or why it
/// wasn't sent) in the status line. `thatch` writes to a local database and
/// returns at once, so this runs on the event loop rather than the network
/// worker.
fn broadcast_cmd(
    thatch: &dyn crate::work::thatch_chat::ThatchRunner,
    project: Option<&str>,
    message: &str,
) -> Vec<Msg> {
    let Some(project) = project else {
        return vec![Msg::BroadcastFinished(
            broadcast_unavailable(true, None).unwrap_or_default(),
        )];
    };
    let result = match crate::work::thatch_chat::broadcast(thatch, project, message) {
        Ok(report) => report.summary(),
        Err(err) => err.to_string(),
    };
    vec![Msg::BroadcastFinished(result)]
}

/// Run `Cmd::RecordRetro`: record a retro verdict via
/// [`crate::runs::RunStore::record_retro`].
///
/// `deps.store` being unavailable degrades to [`Msg::RetroFailed`] rather
/// than a panic -- the same "never freeze or crash the board" stance every
/// other store-backed command here takes.
pub fn record_retro(
    deps: &TuiDeps,
    key: &str,
    verdict: crate::runs::RetroVerdict,
    severity: Option<crate::runs::RetroSeverity>,
    notes: Option<&str>,
) -> Vec<Msg> {
    let Some(store) = &deps.store else {
        return vec![Msg::RetroFailed("run database unavailable".to_string())];
    };
    match store.record_retro(
        &deps.backend_identity.scope(),
        key,
        verdict,
        severity,
        notes,
    ) {
        Ok(()) => vec![Msg::RetroRecorded {
            key: key.to_string(),
            verdict,
        }],
        Err(err) => vec![Msg::RetroFailed(err.to_string())],
    }
}

/// Run `Cmd::RankTicket`: move `key` to its new position relative to
/// `anchor`, reporting a human-readable confirmation on success (e.g.
/// `Ranked PROJ-3 above PROJ-7`).
fn rank_ticket(deps: &NetDeps, key: &str, anchor: RankAnchor) -> Vec<Msg> {
    let message = match &anchor {
        RankAnchor::Before(other) => format!("Ranked {key} above {other}"),
        RankAnchor::After(other) => format!("Ranked {key} below {other}"),
    };
    match deps.jira.rank(&[key.to_string()], anchor) {
        Ok(()) => vec![Msg::RankApplied(message)],
        Err(err) => vec![Msg::RankFailed(err.to_string())],
    }
}

/// Run `Cmd::FetchAssignableUsers`: list the users eligible for assignment in
/// `project`, for the filter picker.
fn fetch_assignable_users(deps: &NetDeps, project: &str) -> Vec<Msg> {
    match deps.jira.assignable_users(project) {
        Ok(users) => vec![Msg::AssignableUsersLoaded(users)],
        Err(err) => vec![Msg::AssignableUsersFailed(err.to_string())],
    }
}

/// Run `Cmd::FetchTransitions`: list the workflow transitions available on
/// `key`.
fn fetch_transitions(deps: &NetDeps, key: &str) -> Vec<Msg> {
    match deps.jira.transitions(key) {
        Ok(transitions) => vec![Msg::TransitionsLoaded(transitions)],
        Err(err) => vec![Msg::TransitionsFailed(err.to_string())],
    }
}

/// Run `Cmd::ApplyTransition`: apply the transition, then re-fetch the issue
/// to learn its resulting status (the transition endpoint itself returns no
/// body).
fn apply_transition(deps: &NetDeps, key: &str, transition_id: &str) -> Vec<Msg> {
    if let Err(err) = deps.jira.transition(key, transition_id) {
        return vec![Msg::TransitionFailed(err.to_string())];
    }
    match deps.jira.get_issue(key) {
        Ok(issue) => vec![Msg::TransitionApplied {
            key: key.to_string(),
            status_category: issue.fields.status.status_category.key.clone(),
            status: issue.fields.status.name,
        }],
        Err(err) => vec![Msg::TransitionFailed(err.to_string())],
    }
}

/// Run `Cmd::AssignTicket`: resolve `choice` to a target account/display name
/// and call [`crate::ticketing::provider::TicketProvider::assign`].
///
/// [`AssignChoice::Me`] goes through [`crate::ticketing::provider::TicketProvider::myself`]
/// rather than any cached account ID: the only cache available to the board
/// TUI is a Jira accountId
/// ([`crate::config::Config::default_assignee_account_id`]), which is
/// meaningless under the GitHub
/// backend (its assignee is a login, not a Jira accountId). `myself()` is
/// also the only source of a human-readable display name for the card, which
/// a raw accountId/login lookup wouldn't give us for free.
fn assign_ticket_cmd(deps: &NetDeps, key: &str, choice: &AssignChoice) -> Vec<Msg> {
    let (account_id, display_name) = match choice {
        AssignChoice::Me => match deps.jira.myself() {
            Ok(myself) => (Some(myself.account_id), Some(myself.display_name)),
            Err(err) => return vec![Msg::AssignFailed(format!("assign {key} failed: {err}"))],
        },
        AssignChoice::Unassign => (None, None),
        AssignChoice::User(user) => (
            Some(user.account_id.clone()),
            Some(user.display_name.clone()),
        ),
    };

    match deps.jira.assign(key, account_id.as_deref()) {
        Ok(()) => vec![Msg::AssignApplied {
            key: key.to_string(),
            assignee: display_name,
        }],
        Err(err) => vec![Msg::AssignFailed(format!("assign {key} failed: {err}"))],
    }
}

/// Run `Cmd::ResolvePrForTicket`: look up `key`'s open GitHub PR (if any),
/// one `gh pr list` call, and report the result as
/// [`Msg::BrowserOptionsResolved`]. Never fails outright -- every failure
/// mode (no runs DB, `git`/`gh` erroring, no PR resolving to `key`) degrades
/// to `pr: None`, letting [`crate::tui::app::browser_options_resolved`] open
/// Jira directly rather than leaving the user stuck, per [`TuiDeps`]'s
/// leniency stance.
///
/// The lookup fires only on an explicit keypress (never prefetched for
/// every card on refresh), and -- like every network command since GitHub
/// issue #56 -- runs on the worker thread, so even a hung `gh` can't freeze
/// the board. The [`PR_LOOKUP_TIMEOUT`] bound on
/// [`crate::github::gh_cli::GhCli::pr_list_bounded`] still matters: it caps
/// how long the user waits for the picker and how long a dead call blocks
/// the worker's one-at-a-time queue. On timeout specifically, `note`
/// carries a status-line explanation (rather than silently landing on Jira
/// looking like "no PR found") -- see
/// [`crate::tui::app::browser_options_resolved`].
fn resolve_pr_for_ticket(deps: &NetDeps, key: String, jira_url: String) -> Vec<Msg> {
    let Some(repo_root) = resolve_repo_root_for_pr_lookup(deps, &key) else {
        return vec![Msg::BrowserOptionsResolved {
            key,
            jira_url,
            pr: None,
            note: None,
        }];
    };

    match deps.gh.pr_list_bounded(&repo_root, PR_LOOKUP_TIMEOUT) {
        Ok(prs) => {
            let pr = crate::github::pr::find_pr_for_ticket(&prs, &key, &|token| {
                deps.jira.is_ticket_key(token)
            })
            .cloned();
            vec![Msg::BrowserOptionsResolved {
                key,
                jira_url,
                pr,
                note: None,
            }]
        }
        Err(crate::github::gh_cli::GhError::Timeout { .. }) => {
            let note = format!(
                "PR lookup for {key} timed out after {}s; opening Jira",
                PR_LOOKUP_TIMEOUT.as_secs()
            );
            vec![Msg::BrowserOptionsResolved {
                key,
                jira_url,
                pr: None,
                note: Some(note),
            }]
        }
        Err(_) => vec![Msg::BrowserOptionsResolved {
            key,
            jira_url,
            pr: None,
            note: None,
        }],
    }
}

/// Resolve the repository `key`'s `gh pr list` lookup should run against, for
/// [`resolve_pr_for_ticket`].
///
/// Reuses [`crate::cli::pr::resolve_watch_repo_root`] -- the same "ticket's
/// lane repo, falling back to `cwd`'s git repo root" resolution `tm pr watch`
/// already relies on to answer this exact question (see that function's doc
/// comment) -- whenever a runs DB is open. `None` on any resolution failure
/// (a `RunStoreError` or `GitError`), which [`resolve_pr_for_ticket`] folds
/// into "no PR found" rather than an error.
///
/// When `deps.store` is `None` (an unopenable runs DB), there is no way to
/// look up the ticket's lane run, so this skips straight to
/// `resolve_watch_repo_root`'s own fallback -- `deps.git.repo_root(deps.cwd)`
/// -- directly. That fallback is only correct when `deps.cwd` really is the
/// ticket's repo (the same caveat `resolve_watch_repo_root`'s doc comment
/// already accepts for the lane-less/no-store case), which holds for the
/// ordinary case of running `tm board` from inside the repo.
fn resolve_repo_root_for_pr_lookup(deps: &NetDeps, key: &str) -> Option<std::path::PathBuf> {
    match &deps.store {
        Ok(store) => crate::cli::pr::resolve_watch_repo_root(
            Some(&deps.backend_identity.scope()),
            &deps.lanes,
            store,
            deps.git.as_ref(),
            &deps.cwd,
            key,
        )
        .ok(),
        Err(_) => deps.git.repo_root(&deps.cwd).ok(),
    }
}

/// `pr`'s stack for the merge confirmation (GitHub issue #273): its open
/// parents from `open`, and where it would land after any merged parent's
/// branch. When listing every PR fails, merged parents are not followed;
/// `tm merge` itself still switches the base before merging.
fn merge_stack_chain(
    deps: &NetDeps,
    repo_root: &std::path::Path,
    open: &[crate::github::pr::PrInfo],
    pr: &crate::github::pr::PrInfo,
) -> crate::work::stack::StackChain {
    let all = deps.gh.pr_list_all(repo_root).unwrap_or_default();
    let terminals = crate::work::stack::terminal_branches(
        deps.lanes
            .values()
            .filter_map(|lane| lane.base_branch.as_deref()),
        repo_root,
    );
    let accept = |token: &str| deps.jira.is_ticket_key(token);
    crate::work::stack::StackLookup {
        open,
        all: &all,
        terminals: &terminals,
        accept: &accept,
    }
    .chain(pr)
}

/// Run `Cmd::ResolvePrForMerge`: look up `key`'s open GitHub PR (if any)
/// ahead of the merge confirmation overlay, reporting the result as
/// [`Msg::MergePrResolved`]. The same single bounded `gh pr list` call --
/// and the same leniency stance -- as [`resolve_pr_for_ticket`], sharing
/// [`resolve_repo_root_for_pr_lookup`] and
/// [`crate::github::pr::find_pr_for_ticket`]; only the reported `Msg`
/// differs, because here "no PR" means "nothing to merge" (a status-line
/// message) rather than "open Jira instead". Because the lookup lists open
/// PRs only, an already-merged or closed PR resolves to `None` too, which
/// is exactly the inert behavior GitHub issue #32's acceptance criteria
/// ask for.
fn resolve_pr_for_merge(deps: &NetDeps, key: String) -> Vec<Msg> {
    let Some(repo_root) = resolve_repo_root_for_pr_lookup(deps, &key) else {
        return vec![Msg::MergePrResolved {
            key,
            pr: None,
            repo_root: None,
            note: None,
            chain: None,
        }];
    };

    match deps.gh.pr_list_bounded(&repo_root, PR_LOOKUP_TIMEOUT) {
        Ok(prs) => {
            let pr = crate::github::pr::find_pr_for_ticket(&prs, &key, &|token| {
                deps.jira.is_ticket_key(token)
            })
            .cloned();
            let chain = pr
                .as_ref()
                .map(|pr| merge_stack_chain(deps, &repo_root, &prs, pr));
            let repo_root = pr.is_some().then_some(repo_root);
            vec![Msg::MergePrResolved {
                key,
                pr,
                repo_root,
                note: None,
                chain,
            }]
        }
        Err(crate::github::gh_cli::GhError::Timeout { .. }) => {
            let note = format!(
                "PR lookup for {key} timed out after {}s; nothing merged",
                PR_LOOKUP_TIMEOUT.as_secs()
            );
            vec![Msg::MergePrResolved {
                key,
                pr: None,
                repo_root: None,
                note: Some(note),
                chain: None,
            }]
        }
        Err(err) => {
            let note = format!("PR lookup for {key} failed: {err}");
            vec![Msg::MergePrResolved {
                key,
                pr: None,
                repo_root: None,
                note: Some(note),
                chain: None,
            }]
        }
    }
}

/// Best-effort open `url` in the user's default browser via the `open`
/// command. Failures are not surfaced as a dedicated message (the fixed `Msg`
/// set has no `OpenUrlFailed` variant); [`Msg::TicketsFailed`] is reused
/// purely for its `status_line`-setting effect, which is exactly what an
/// open-browser failure needs.
fn open_url(url: &str) -> Vec<Msg> {
    match std::process::Command::new("open").arg(url).status() {
        Ok(status) if status.success() => Vec::new(),
        Ok(status) => vec![Msg::TicketsFailed(format!(
            "failed to open browser (exit {status})"
        ))],
        Err(err) => vec![Msg::TicketsFailed(format!("failed to open browser: {err}"))],
    }
}

/// Convert a backend [`Issue`] into a [`crate::tui::app::TicketSummary`],
/// deriving `url` from [`TicketProvider::issue_url`] and `description` from
/// [`TicketProvider::description_text`].
fn to_ticket_summary(jira: &dyn TicketProvider, issue: Issue) -> crate::tui::app::TicketSummary {
    let description = jira.description_text(&issue);
    let assignee = issue
        .fields
        .assignee
        .as_ref()
        .map(|a| a.display_name.clone());
    crate::tui::app::TicketSummary {
        url: jira.issue_url(&issue.key),
        key: issue.key,
        summary: issue.fields.summary,
        status_category: issue.fields.status.status_category.key.clone(),
        status: issue.fields.status.name,
        description,
        assignee,
        readiness: Readiness::Unknown,
        epic: issue.fields.parent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jira::fake::FakeJiraClient;
    use crate::ticketing::provider::JiraProvider;
    use crate::ticketing::types::{IssueFields, JiraUser, Myself, Status, StatusCategory};

    fn issue(key: &str, status: &str) -> Issue {
        Issue {
            key: key.to_string(),
            fields: IssueFields {
                summary: "Fix the thing".to_string(),
                status: Status {
                    name: status.to_string(),
                    status_category: StatusCategory {
                        key: "new".to_string(),
                    },
                },
                description: Some(serde_json::json!({
                    "type": "doc",
                    "version": 1,
                    "content": [
                        { "type": "paragraph", "content": [{ "type": "text", "text": "Body text" }] }
                    ]
                })),
                assignee: None,
                issue_links: vec![],
                parent: None,
                labels: Vec::new(),
                issue_type: None,
            },
        }
    }

    /// A minimal in-memory terminal for tests that need to call [`run_cmds`]
    /// (which requires `&mut Terminal` for [`Cmd::AttachSession`]'s
    /// suspend/restore, even though most tests never exercise that path).
    fn test_terminal() -> Terminal<ratatui::backend::TestBackend> {
        Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal should build")
    }

    fn deps() -> TuiDeps {
        TuiDeps {
            project_key: "PROJ".to_string(),
            board_column_order: Vec::new(),
            store: None,
            tmux: Box::new(crate::work::tmux::FakeTmuxOps::new()),
            audit: crate::config::AuditConfig::default(),
            create: crate::config::CreateConfig::default(),
            manual: crate::config::ManualConfig::default(),
            home: std::path::PathBuf::from("/home/test"),
            review_watch: crate::config::ReviewWatchConfig::default(),
            walkthrough: crate::config::WalkthroughConfig::default(),
            work_default_model: None,
            models: crate::config::ModelsConfig::default(),
            agent_env: std::collections::BTreeMap::new(),
            xdg_data_home: None,
            idle_hibernate_mins: 0,
            kill_pid: |_| {},
            launcher: Box::new(crate::tui::launcher::FakeLaneLauncher::new()),
            lane_names: Vec::new(),
            hidden_lane_count: 0,
            audit_lanes: Vec::new(),
            worktree_root: std::path::PathBuf::from("/home/test/Worktrees"),
            git: Box::new(crate::work::git::FakeGitOps::new()),
            audit_dir_fallback: false,
            create_dir_fallback: false,
            backend_identity: crate::config::BackendIdentity::Jira {
                base_url: "https://x.atlassian.net".to_string(),
                project_key: "PROJ".to_string(),
            },
            runner: &crate::agent::claude::ClaudeRunner,
            status_on_merge: None,
            autopilot: AutopilotDeps::default(),
            admission: crate::work::admission::OwnedAdmission::off(),
            thatch: Box::new(crate::work::thatch_chat::FakeThatchRunner::missing()),
            thatch_project: Some("acme/proj".to_string()),
        }
    }

    /// The worker-thread half of the test dependencies, mirroring [`deps`]
    /// the way production's `NetDeps` mirrors its `TuiDeps` (same fakes,
    /// same identity/scope), for tests that drive [`execute_net`] and its
    /// helpers directly.
    fn net_deps(jira: FakeJiraClient) -> NetDeps {
        NetDeps {
            jira: Box::new(JiraProvider::new(jira, "https://example.atlassian.net")),
            gh: Box::new(crate::github::gh_cli::FakeGhCli::new()),
            git: Box::new(crate::work::git::FakeGitOps::new()),
            store: Err("no runs db in this test".to_string()),
            lanes: std::collections::BTreeMap::new(),
            cwd: std::path::PathBuf::from("/repo"),
            backend_identity: crate::config::BackendIdentity::Jira {
                base_url: "https://x.atlassian.net".to_string(),
                project_key: "PROJ".to_string(),
            },
            runner: &crate::agent::claude::ClaudeRunner,
            inherit_epic_blockers: true,
            require_audit: false,
        }
    }

    /// A connected network-command channel for [`run_cmds`] calls in tests:
    /// the receiver is returned (rather than dropped) so dispatches succeed
    /// and queue, and tests can assert what was routed to the worker.
    fn net_channel() -> (std::sync::mpsc::Sender<Cmd>, std::sync::mpsc::Receiver<Cmd>) {
        std::sync::mpsc::channel()
    }

    /// [`run_cmds`] with a throwaway connected network channel, for the many
    /// tests that only exercise local commands: dispatches succeed (and are
    /// discarded), so no spurious `net_dispatch_failed` messages appear.
    /// Tests asserting on what gets routed to the worker call [`run_cmds`]
    /// directly with their own [`net_channel`].
    fn run_cmds_test<B: Backend>(
        app: App,
        cmds: Vec<Cmd>,
        deps: &TuiDeps,
        terminal: &mut Terminal<B>,
        launches: &mut Vec<PendingLaunch>,
    ) -> App {
        let (net_tx, _net_rx) = net_channel();
        run_cmds(app, cmds, deps, &net_tx, terminal, launches)
    }

    #[test]
    fn fetch_tickets_maps_issues_to_ticket_summaries() {
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "To Do")],
            next_page_token: None,
        });
        let msgs = fetch_tickets(&net_deps(jira), &TicketQuery::MyOpen);
        match msgs.as_slice() {
            [Msg::TicketsLoaded(tickets)] => {
                assert_eq!(tickets.len(), 1);
                assert_eq!(tickets[0].key, "PROJ-1");
                assert_eq!(tickets[0].status, "To Do");
                assert_eq!(
                    tickets[0].url,
                    "https://example.atlassian.net/browse/PROJ-1"
                );
                assert_eq!(tickets[0].description, "Body text");
            }
            other => panic!("expected TicketsLoaded, got {other:?}"),
        }
    }

    #[test]
    fn fetch_tickets_with_empty_search_result_loads_empty_list() {
        let jira = FakeJiraClient::new();
        let msgs = fetch_tickets(&net_deps(jira), &TicketQuery::MyOpen);
        assert_eq!(msgs, vec![Msg::TicketsLoaded(vec![])]);
    }

    #[test]
    fn fetch_tickets_appends_search_truncated_when_a_page_was_left_unfollowed() {
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "To Do"), issue("PROJ-2", "To Do")],
            next_page_token: Some("more".to_string()),
        });
        let msgs = fetch_tickets(&net_deps(jira), &TicketQuery::MyOpen);
        match msgs.as_slice() {
            [Msg::TicketsLoaded(tickets), Msg::SearchTruncated { shown }] => {
                assert_eq!(tickets.len(), 2);
                assert_eq!(*shown, 2);
            }
            other => panic!("expected TicketsLoaded then SearchTruncated, got {other:?}"),
        }
    }

    // --- Board readiness (GitHub issue #62) ---

    /// `issue(key, "To Do")` with one direct `Blocks` link to an
    /// in-progress `blocker_key`.
    fn blocked_issue(key: &str, blocker_key: &str) -> Issue {
        use crate::ticketing::types::{IssueLink, IssueLinkType, LinkedIssue, LinkedIssueFields};
        let mut issue = issue(key, "To Do");
        issue.fields.issue_links = vec![IssueLink {
            id: "1".to_string(),
            link_type: IssueLinkType {
                name: "Blocks".to_string(),
                inward: "is blocked by".to_string(),
                outward: "blocks".to_string(),
            },
            inward_issue: Some(LinkedIssue {
                key: blocker_key.to_string(),
                fields: LinkedIssueFields {
                    summary: "Blocker".to_string(),
                    status: Status {
                        name: "In Progress".to_string(),
                        status_category: StatusCategory {
                            key: "indeterminate".to_string(),
                        },
                    },
                },
            }),
            outward_issue: None,
        }];
        issue
    }

    fn pr_summary(
        number: u64,
        head_ref_name: &str,
        lifecycle: crate::github::gh_cli::PrLifecycle,
    ) -> crate::github::gh_cli::PrSummary {
        crate::github::gh_cli::PrSummary {
            number,
            head_ref_name: head_ref_name.to_string(),
            head_ref_oid: String::new(),
            base_ref_name: String::new(),
            lifecycle,
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn loaded_readiness(msgs: &[Msg]) -> Vec<(String, Readiness)> {
        match msgs.first() {
            Some(Msg::TicketsLoaded(tickets)) => tickets
                .iter()
                .map(|t| (t.key.clone(), t.readiness.clone()))
                .collect(),
            other => panic!("expected TicketsLoaded first, got {other:?}"),
        }
    }

    #[test]
    fn fetch_tickets_classifies_readiness_with_one_pr_list_call() {
        use crate::github::gh_cli::{FakeGhCli, PrLifecycle};
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![
                issue("PROJ-1", "To Do"),
                blocked_issue("PROJ-2", "PROJ-8"),
                blocked_issue("PROJ-3", "PROJ-9"),
            ],
            next_page_token: None,
        });
        let gh = FakeGhCli::new().with_pr_list_all(Ok(vec![pr_summary(
            90,
            "jowi-dev/proj-9-thing",
            PrLifecycle::Open,
        )]));
        let mut deps = net_deps(jira);
        deps.gh = Box::new(gh);

        let msgs = fetch_tickets(&deps, &TicketQuery::MyOpen);

        assert_eq!(
            loaded_readiness(&msgs),
            vec![
                ("PROJ-1".to_string(), Readiness::Ready),
                (
                    "PROJ-2".to_string(),
                    Readiness::Blocked {
                        blocker_keys: vec!["PROJ-8".to_string()],
                        via_epic: None,
                    }
                ),
                (
                    "PROJ-3".to_string(),
                    Readiness::Stackable {
                        blocker_key: "PROJ-9".to_string()
                    }
                ),
            ]
        );
        assert_eq!(msgs.len(), 1, "no degradation note on success: {msgs:?}");
    }

    /// [`net_deps`] with `[ready] require_audit` on over a fresh runs DB
    /// holding `audits` (ticket key, verdict) in the board's own scope.
    fn audit_gated_deps(
        jira: FakeJiraClient,
        audits: &[(&str, &str)],
    ) -> (NetDeps, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = net_deps(jira);
        let scope = deps.backend_identity.scope();
        for (key, verdict) in audits {
            store.record_audit(&scope, key, verdict, None).unwrap();
        }
        deps.store = Ok(store);
        deps.require_audit = true;
        (deps, dir)
    }

    #[test]
    fn fetch_tickets_marks_unaudited_ready_and_stackable_tickets_needs_audit() {
        use crate::github::gh_cli::{FakeGhCli, PrLifecycle};
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![
                issue("PROJ-1", "To Do"),
                blocked_issue("PROJ-2", "PROJ-8"),
                blocked_issue("PROJ-3", "PROJ-9"),
                issue("PROJ-4", "To Do"),
                issue("PROJ-5", "To Do"),
            ],
            next_page_token: None,
        });
        let (mut deps, _dir) =
            audit_gated_deps(jira, &[("PROJ-4", "ready"), ("PROJ-5", "needs-work")]);
        deps.gh = Box::new(FakeGhCli::new().with_pr_list_all(Ok(vec![pr_summary(
            90,
            "jowi-dev/proj-9-thing",
            PrLifecycle::Open,
        )])));

        let msgs = fetch_tickets(&deps, &TicketQuery::MyOpen);

        let not_audited = Readiness::NeedsAudit {
            reason: "not audited".to_string(),
        };
        assert_eq!(
            loaded_readiness(&msgs),
            vec![
                ("PROJ-1".to_string(), not_audited.clone()),
                (
                    "PROJ-2".to_string(),
                    Readiness::Blocked {
                        blocker_keys: vec!["PROJ-8".to_string()],
                        via_epic: None,
                    }
                ),
                ("PROJ-3".to_string(), not_audited),
                ("PROJ-4".to_string(), Readiness::Ready),
                (
                    "PROJ-5".to_string(),
                    Readiness::NeedsAudit {
                        reason: "last audit was needs-work".to_string(),
                    }
                ),
            ]
        );
    }

    #[test]
    fn fetch_tickets_fails_the_audit_gate_closed_without_a_runs_db() {
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "To Do")],
            next_page_token: None,
        });
        let mut deps = net_deps(jira);
        deps.require_audit = true;
        deps.store = Err("unable to open database file".to_string());

        let msgs = fetch_tickets(&deps, &TicketQuery::MyOpen);

        // The open error itself, as `tm ready` prints it.
        match &loaded_readiness(&msgs)[0].1 {
            Readiness::NeedsAudit { reason } => assert_eq!(
                reason,
                "audit store unavailable: unable to open database file"
            ),
            other => panic!("expected NeedsAudit, got {other:?}"),
        }
    }

    #[test]
    fn fetch_tickets_skips_the_pr_list_when_nothing_has_blockers() {
        use crate::github::gh_cli::FakeGhCli;
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "To Do")],
            next_page_token: None,
        });
        // A PR list that would fail if called: no blockers means no call,
        // so no degradation note either.
        let mut deps = net_deps(jira);
        deps.gh = Box::new(FakeGhCli::new().with_pr_list_all(Err(
            crate::github::gh_cli::GhError::Command {
                command: "gh pr list".to_string(),
                exit_code: Some(1),
                stderr: "must not be called".to_string(),
            },
        )));

        let msgs = fetch_tickets(&deps, &TicketQuery::MyOpen);

        assert_eq!(
            loaded_readiness(&msgs),
            vec![("PROJ-1".to_string(), Readiness::Ready)]
        );
        assert_eq!(msgs.len(), 1, "{msgs:?}");
    }

    #[test]
    fn fetch_tickets_pr_list_failure_marks_blocked_candidates_unknown_and_notes_it() {
        use crate::github::gh_cli::{FakeGhCli, GhError};
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "To Do"), blocked_issue("PROJ-2", "PROJ-8")],
            next_page_token: None,
        });
        let mut deps = net_deps(jira);
        deps.gh = Box::new(FakeGhCli::new().with_pr_list_all(Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        })));

        let msgs = fetch_tickets(&deps, &TicketQuery::MyOpen);

        assert_eq!(
            loaded_readiness(&msgs),
            vec![
                ("PROJ-1".to_string(), Readiness::Ready),
                ("PROJ-2".to_string(), Readiness::Unknown),
            ]
        );
        match msgs.last() {
            Some(Msg::BoardDegraded(note)) => {
                assert!(note.contains("boom"), "{note}");
                assert!(note.contains("readiness"), "{note}");
            }
            other => panic!("expected a trailing BoardDegraded, got {other:?}"),
        }
    }

    #[test]
    fn fetch_tickets_on_github_marks_an_open_blocked_by_dependency_blocked_in_bounded_calls() {
        use crate::github::gh_cli::{FakeGhCli, IssueInfo, IssueRef, IssueState};
        use crate::ticketing::github_provider::GithubProvider;

        let info = |number: u64| IssueInfo {
            number,
            url: String::new(),
            title: format!("Issue {number}"),
            body: String::new(),
            state: IssueState::Open,
            labels: Vec::new(),
            assignees: Vec::new(),
        };
        let provider_gh: &'static FakeGhCli = Box::leak(Box::new(
            FakeGhCli::new()
                .with_current_user_login(Ok(Some("jowi-dev".to_string())))
                .with_issue_list(Ok((1..=20).map(info).collect()))
                .with_issue_blocked_by(
                    2,
                    vec![IssueRef {
                        number: 7,
                        title: "Blocker".to_string(),
                        state: IssueState::Open,
                        url: String::new(),
                    }],
                ),
        ));
        let mut deps = net_deps(FakeJiraClient::new());
        deps.jira = Box::new(GithubProvider::new(
            provider_gh,
            "jowi-dev/tskmstr".to_string(),
        ));
        deps.gh = Box::new(FakeGhCli::new().with_pr_list_all(Ok(vec![])));

        let msgs = fetch_tickets(&deps, &TicketQuery::MyOpen);

        let readiness = loaded_readiness(&msgs);
        assert_eq!(readiness.len(), 20);
        assert_eq!(
            readiness[1],
            (
                "GH-2".to_string(),
                Readiness::Blocked {
                    blocker_keys: vec!["GH-7".to_string()],
                    via_epic: None,
                }
            )
        );
        assert!(
            readiness
                .iter()
                .filter(|(key, _)| key != "GH-2")
                .all(|(_, r)| *r == Readiness::Ready)
        );
        // Bounded regardless of ticket count: one list and one batched
        // dependency query on the provider side -- never one per issue.
        assert_eq!(provider_gh.issue_list_calls().len(), 1);
        assert_eq!(provider_gh.issues_blocked_by_calls().len(), 1);
        assert!(provider_gh.issue_dependencies_calls().is_empty());
    }

    #[test]
    fn fetch_tickets_blocker_fetch_failure_marks_every_card_unknown() {
        use crate::github::gh_cli::{FakeGhCli, GhError, IssueInfo, IssueState};
        use crate::ticketing::github_provider::GithubProvider;

        let provider_gh: &'static FakeGhCli = Box::leak(Box::new(
            FakeGhCli::new()
                .with_current_user_login(Ok(Some("jowi-dev".to_string())))
                .with_issue_list(Ok(vec![IssueInfo {
                    number: 1,
                    url: String::new(),
                    title: "Issue 1".to_string(),
                    body: String::new(),
                    state: IssueState::Open,
                    labels: Vec::new(),
                    assignees: Vec::new(),
                }]))
                .with_issues_blocked_by_error(GhError::Command {
                    command: "gh api graphql".to_string(),
                    exit_code: Some(1),
                    stderr: "rate limited".to_string(),
                }),
        ));
        let mut deps = net_deps(FakeJiraClient::new());
        deps.jira = Box::new(GithubProvider::new(
            provider_gh,
            "jowi-dev/tskmstr".to_string(),
        ));

        let msgs = fetch_tickets(&deps, &TicketQuery::MyOpen);

        assert_eq!(
            loaded_readiness(&msgs),
            vec![("GH-1".to_string(), Readiness::Unknown)],
            "no blocker data must never read as ready"
        );
        match msgs.last() {
            Some(Msg::BoardDegraded(note)) => assert!(note.contains("rate limited"), "{note}"),
            other => panic!("expected a trailing BoardDegraded, got {other:?}"),
        }
    }

    #[test]
    fn fetch_tickets_on_github_carries_each_parent_onto_its_card_epic_in_one_call() {
        use crate::github::gh_cli::{FakeGhCli, IssueInfo, IssueParent, IssueState};
        use crate::ticketing::github_provider::GithubProvider;

        let info = |number: u64| IssueInfo {
            number,
            url: String::new(),
            title: format!("Issue {number}"),
            body: String::new(),
            state: IssueState::Open,
            labels: Vec::new(),
            assignees: Vec::new(),
        };
        let provider_gh: &'static FakeGhCli = Box::leak(Box::new(
            FakeGhCli::new()
                .with_current_user_login(Ok(Some("jowi-dev".to_string())))
                .with_issue_list(Ok(vec![info(2), info(3)]))
                .with_issue_parent(
                    2,
                    IssueParent {
                        node_id: "I_1".to_string(),
                        repo: "jowi-dev/tskmstr".to_string(),
                        number: 1,
                        title: "The epic".to_string(),
                    },
                ),
        ));
        let mut deps = net_deps(FakeJiraClient::new());
        deps.jira = Box::new(GithubProvider::new(
            provider_gh,
            "jowi-dev/tskmstr".to_string(),
        ));

        let msgs = fetch_tickets(&deps, &TicketQuery::MyOpen);

        match msgs.as_slice() {
            [Msg::TicketsLoaded(tickets)] => {
                let epics: Vec<Option<(String, String)>> = tickets
                    .iter()
                    .map(|t| t.epic.as_ref().map(|e| (e.key.clone(), e.summary.clone())))
                    .collect();
                assert_eq!(
                    epics,
                    vec![Some(("GH-1".to_string(), "The epic".to_string())), None]
                );
            }
            other => panic!("expected only TicketsLoaded, got {other:?}"),
        }
        assert_eq!(provider_gh.issues_parents_calls().len(), 1);
    }

    /// A board whose parents failed to load, over the GitHub backend.
    fn deps_with_failing_parents(inherit_epic_blockers: bool) -> NetDeps {
        use crate::github::gh_cli::{FakeGhCli, GhError, IssueInfo, IssueState};
        use crate::ticketing::github_provider::GithubProvider;

        let provider_gh: &'static FakeGhCli = Box::leak(Box::new(
            FakeGhCli::new()
                .with_current_user_login(Ok(Some("jowi-dev".to_string())))
                .with_issue_list(Ok(vec![IssueInfo {
                    number: 2,
                    url: String::new(),
                    title: "Issue 2".to_string(),
                    body: String::new(),
                    state: IssueState::Open,
                    labels: Vec::new(),
                    assignees: Vec::new(),
                }]))
                .with_issues_parents_error(GhError::Command {
                    command: "gh api graphql".to_string(),
                    exit_code: Some(1),
                    stderr: "rate limited".to_string(),
                }),
        ));
        NetDeps {
            jira: Box::new(GithubProvider::new(
                provider_gh,
                "jowi-dev/tskmstr".to_string(),
            )),
            inherit_epic_blockers,
            ..net_deps(FakeJiraClient::new())
        }
    }

    /// GitHub issue #178: with inheritance on, an unknown parent may be a
    /// locked epic, so the card is unknown rather than ready.
    #[test]
    fn fetch_tickets_parent_fetch_failure_still_loads_cards_as_unknown_and_notes_it() {
        let msgs = fetch_tickets(&deps_with_failing_parents(true), &TicketQuery::MyOpen);

        assert_eq!(
            loaded_readiness(&msgs),
            vec![("GH-2".to_string(), Readiness::Unknown)],
            "an unknown epic may be locked, so it never reads as ready"
        );
        match msgs.last() {
            Some(Msg::BoardDegraded(note)) => {
                assert!(note.contains("epics unknown"), "{note}");
                assert!(note.contains("rate limited"), "{note}");
            }
            other => panic!("expected a trailing BoardDegraded, got {other:?}"),
        }
    }

    #[test]
    fn fetch_tickets_parent_fetch_failure_leaves_readiness_alone_with_inheritance_off() {
        let msgs = fetch_tickets(&deps_with_failing_parents(false), &TicketQuery::MyOpen);

        assert_eq!(
            loaded_readiness(&msgs),
            vec![("GH-2".to_string(), Readiness::Ready)],
        );
    }

    /// GitHub issue #178's board half, from the shared locked-epic fixture:
    /// every child of the locked epic is blocked via the epic.
    #[test]
    fn fetch_tickets_marks_children_of_a_locked_epic_blocked() {
        use crate::blocker_stacking::epic_fixture::{self, EPIC, UNLOCKER};
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new()
            .with_search_result(SearchResult {
                issues: vec![
                    epic_fixture::child_keyed("PROJ-41"),
                    epic_fixture::child_keyed("PROJ-42"),
                    issue("PROJ-1", "To Do"),
                ],
                next_page_token: None,
            })
            .with_issue(EPIC, epic_fixture::epic("indeterminate"));
        let msgs = fetch_tickets(&net_deps(jira), &TicketQuery::MyOpen);

        let locked = Readiness::Blocked {
            blocker_keys: vec![UNLOCKER.to_string()],
            via_epic: Some(EPIC.to_string()),
        };
        assert_eq!(
            loaded_readiness(&msgs),
            vec![
                ("PROJ-41".to_string(), locked.clone()),
                ("PROJ-42".to_string(), locked),
                ("PROJ-1".to_string(), Readiness::Ready),
            ]
        );
    }

    #[test]
    fn fetch_tickets_ignores_a_locked_epic_with_inheritance_off() {
        use crate::blocker_stacking::epic_fixture::{self, EPIC};
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new()
            .with_search_result(SearchResult {
                issues: vec![epic_fixture::child()],
                next_page_token: None,
            })
            .with_issue(EPIC, epic_fixture::epic("indeterminate"));
        let deps = NetDeps {
            inherit_epic_blockers: false,
            require_audit: false,
            ..net_deps(jira)
        };
        let msgs = fetch_tickets(&deps, &TicketQuery::MyOpen);

        assert_eq!(
            loaded_readiness(&msgs),
            vec![(epic_fixture::CHILD.to_string(), Readiness::Ready)]
        );
    }

    #[test]
    fn fetch_tickets_failure_emits_tickets_failed() {
        let jira = FakeJiraClient::new().with_search_error(500, "boom");
        let msgs = fetch_tickets(&net_deps(jira), &TicketQuery::MyOpen);
        match msgs.as_slice() {
            [Msg::TicketsFailed(message)] => {
                assert_eq!(message, "ticket provider API error (500): boom")
            }
            other => panic!("expected TicketsFailed, got {other:?}"),
        }
    }

    #[test]
    fn fetch_assignable_users_success_emits_loaded() {
        let jira = FakeJiraClient::new().with_assignable_users(
            "PROJ",
            vec![JiraUser {
                account_id: "acct-1".to_string(),
                display_name: "Jane Doe".to_string(),
            }],
        );
        let msgs = fetch_assignable_users(&net_deps(jira), "PROJ");
        assert_eq!(
            msgs,
            vec![Msg::AssignableUsersLoaded(vec![JiraUser {
                account_id: "acct-1".to_string(),
                display_name: "Jane Doe".to_string(),
            }])]
        );
    }

    #[test]
    fn fetch_assignable_users_failure_emits_failed() {
        let jira = FakeJiraClient::new().with_assignable_users_error("PROJ", 500, "boom");
        let msgs = fetch_assignable_users(&net_deps(jira), "PROJ");
        match msgs.as_slice() {
            [Msg::AssignableUsersFailed(message)] => {
                assert_eq!(message, "ticket provider API error (500): boom")
            }
            other => panic!("expected AssignableUsersFailed, got {other:?}"),
        }
    }

    #[test]
    fn fetch_transitions_success_emits_transitions_loaded() {
        let jira = FakeJiraClient::new();
        let msgs = fetch_transitions(&net_deps(jira), "PROJ-1");
        assert_eq!(msgs, vec![Msg::TransitionsLoaded(vec![])]);
    }

    #[test]
    fn apply_transition_success_refetches_issue_for_new_status() {
        let jira = FakeJiraClient::new().with_issue("PROJ-1", issue("PROJ-1", "In Progress"));
        let msgs = apply_transition(&net_deps(jira), "PROJ-1", "11");
        assert_eq!(
            msgs,
            vec![Msg::TransitionApplied {
                key: "PROJ-1".to_string(),
                status: "In Progress".to_string(),
                status_category: "new".to_string()
            }]
        );
    }

    #[test]
    fn apply_transition_failure_to_refetch_emits_transition_failed() {
        let jira = FakeJiraClient::new().with_issue_not_found("PROJ-1");
        let msgs = apply_transition(&net_deps(jira), "PROJ-1", "11");
        match msgs.as_slice() {
            [Msg::TransitionFailed(_)] => {}
            other => panic!("expected TransitionFailed, got {other:?}"),
        }
    }

    #[test]
    fn assign_ticket_to_user_emits_assign_applied_with_display_name() {
        let jira = FakeJiraClient::new();
        let choice = AssignChoice::User(JiraUser {
            account_id: "acct-1".to_string(),
            display_name: "Jane Doe".to_string(),
        });
        let msgs = assign_ticket_cmd(&net_deps(jira), "PROJ-1", &choice);
        assert_eq!(
            msgs,
            vec![Msg::AssignApplied {
                key: "PROJ-1".to_string(),
                assignee: Some("Jane Doe".to_string()),
            }]
        );
    }

    #[test]
    fn assign_ticket_unassign_emits_assign_applied_with_none() {
        let jira = FakeJiraClient::new();
        let d = net_deps(jira);
        let msgs = assign_ticket_cmd(&d, "PROJ-1", &AssignChoice::Unassign);
        assert_eq!(
            msgs,
            vec![Msg::AssignApplied {
                key: "PROJ-1".to_string(),
                assignee: None,
            }]
        );
    }

    #[test]
    fn assign_ticket_me_resolves_myself_then_assigns_with_resolved_id() {
        let jira = FakeJiraClient::new().with_myself(Myself {
            account_id: "acct-1".to_string(),
            display_name: "Ada Lovelace".to_string(),
            email_address: None,
        });
        let msgs = assign_ticket_cmd(&net_deps(jira), "PROJ-1", &AssignChoice::Me);
        assert_eq!(
            msgs,
            vec![Msg::AssignApplied {
                key: "PROJ-1".to_string(),
                assignee: Some("Ada Lovelace".to_string()),
            }]
        );
    }

    #[test]
    fn assign_ticket_me_myself_failure_emits_assign_failed_without_assigning() {
        let jira = FakeJiraClient::new().with_myself_unauthorized();
        let msgs = assign_ticket_cmd(&net_deps(jira), "PROJ-1", &AssignChoice::Me);
        match msgs.as_slice() {
            [Msg::AssignFailed(message)] => {
                assert!(message.starts_with("assign PROJ-1 failed:"));
            }
            other => panic!("expected AssignFailed, got {other:?}"),
        }
    }

    #[test]
    fn assign_ticket_assign_failure_emits_assign_failed() {
        let jira = FakeJiraClient::new().with_assign_error(500, "boom");
        let choice = AssignChoice::User(JiraUser {
            account_id: "acct-1".to_string(),
            display_name: "Jane Doe".to_string(),
        });
        let msgs = assign_ticket_cmd(&net_deps(jira), "PROJ-1", &choice);
        match msgs.as_slice() {
            [Msg::AssignFailed(message)] => {
                assert!(message.starts_with("assign PROJ-1 failed:"));
            }
            other => panic!("expected AssignFailed, got {other:?}"),
        }
    }

    fn pr(number: u64, title: &str, branch: &str) -> crate::github::pr::PrInfo {
        crate::github::pr::PrInfo {
            number,
            url: format!("https://github.com/example/repo/pull/{number}"),
            title: title.to_string(),
            body: String::new(),
            head_ref_name: branch.to_string(),
            base_ref_name: "main".to_string(),
        }
    }

    #[test]
    fn resolve_pr_for_ticket_finds_pr_via_git_fallback_when_no_runs_store() {
        let mut deps = net_deps(FakeJiraClient::new());
        deps.git = Box::new(
            crate::work::git::FakeGitOps::new()
                .with_repo_root(Ok(std::path::PathBuf::from("/repo"))),
        );
        deps.gh = Box::new(
            crate::github::gh_cli::FakeGhCli::new().with_pr_list(Ok(vec![pr(
                42,
                "[PROJ-1] Fix the thing",
                "proj-1-fix",
            )])),
        );
        let msgs = resolve_pr_for_ticket(&deps, "PROJ-1".to_string(), "jira-url".to_string());
        assert_eq!(
            msgs,
            vec![Msg::BrowserOptionsResolved {
                key: "PROJ-1".to_string(),
                jira_url: "jira-url".to_string(),
                pr: Some(pr(42, "[PROJ-1] Fix the thing", "proj-1-fix")),
                note: None,
            }]
        );
    }

    #[test]
    fn resolve_pr_for_ticket_with_no_matching_pr_resolves_none() {
        let mut deps = net_deps(FakeJiraClient::new());
        deps.git = Box::new(
            crate::work::git::FakeGitOps::new()
                .with_repo_root(Ok(std::path::PathBuf::from("/repo"))),
        );
        deps.gh = Box::new(
            crate::github::gh_cli::FakeGhCli::new().with_pr_list(Ok(vec![pr(
                7,
                "unrelated PR",
                "some-branch",
            )])),
        );
        let msgs = resolve_pr_for_ticket(&deps, "PROJ-1".to_string(), "jira-url".to_string());
        assert_eq!(
            msgs,
            vec![Msg::BrowserOptionsResolved {
                key: "PROJ-1".to_string(),
                jira_url: "jira-url".to_string(),
                pr: None,
                note: None,
            }]
        );
    }

    #[test]
    fn resolve_pr_for_ticket_degrades_to_none_when_repo_root_fails() {
        let mut deps = net_deps(FakeJiraClient::new());
        deps.git = Box::new(crate::work::git::FakeGitOps::new().with_repo_root(Err(
            crate::work::git::GitError::Command {
                command: "git rev-parse".to_string(),
                exit_code: Some(128),
                stderr: "not a git repository".to_string(),
            },
        )));
        let msgs = resolve_pr_for_ticket(&deps, "PROJ-1".to_string(), "jira-url".to_string());
        assert_eq!(
            msgs,
            vec![Msg::BrowserOptionsResolved {
                key: "PROJ-1".to_string(),
                jira_url: "jira-url".to_string(),
                pr: None,
                note: None,
            }]
        );
    }

    #[test]
    fn resolve_pr_for_ticket_degrades_to_none_when_gh_pr_list_fails() {
        let mut deps = net_deps(FakeJiraClient::new());
        deps.git = Box::new(
            crate::work::git::FakeGitOps::new()
                .with_repo_root(Ok(std::path::PathBuf::from("/repo"))),
        );
        deps.gh = Box::new(crate::github::gh_cli::FakeGhCli::new().with_pr_list(Err(
            crate::github::gh_cli::GhError::Spawn {
                command: "gh pr list".to_string(),
                message: "gh not found".to_string(),
            },
        )));
        let msgs = resolve_pr_for_ticket(&deps, "PROJ-1".to_string(), "jira-url".to_string());
        assert_eq!(
            msgs,
            vec![Msg::BrowserOptionsResolved {
                key: "PROJ-1".to_string(),
                jira_url: "jira-url".to_string(),
                pr: None,
                note: None,
            }]
        );
    }

    #[test]
    fn resolve_pr_for_ticket_on_timeout_falls_back_to_jira_with_a_status_note() {
        let mut deps = net_deps(FakeJiraClient::new());
        deps.git = Box::new(
            crate::work::git::FakeGitOps::new()
                .with_repo_root(Ok(std::path::PathBuf::from("/repo"))),
        );
        deps.gh = Box::new(
            crate::github::gh_cli::FakeGhCli::new().with_pr_list_bounded(Err(
                crate::github::gh_cli::GhError::Timeout {
                    command: "gh pr list".to_string(),
                    seconds: PR_LOOKUP_TIMEOUT.as_secs(),
                },
            )),
        );
        let msgs = resolve_pr_for_ticket(&deps, "PROJ-1".to_string(), "jira-url".to_string());
        match msgs.as_slice() {
            [
                Msg::BrowserOptionsResolved {
                    key,
                    jira_url,
                    pr,
                    note: Some(note),
                },
            ] => {
                assert_eq!(key, "PROJ-1");
                assert_eq!(jira_url, "jira-url");
                assert_eq!(*pr, None);
                assert_eq!(
                    note,
                    "PR lookup for PROJ-1 timed out after 8s; opening Jira"
                );
            }
            other => panic!("expected BrowserOptionsResolved with a timeout note, got {other:?}"),
        }
    }

    #[test]
    fn resolve_pr_for_merge_finds_open_pr_and_carries_repo_root() {
        let mut deps = net_deps(FakeJiraClient::new());
        deps.git = Box::new(
            crate::work::git::FakeGitOps::new()
                .with_repo_root(Ok(std::path::PathBuf::from("/repo"))),
        );
        deps.gh = Box::new(
            crate::github::gh_cli::FakeGhCli::new().with_pr_list(Ok(vec![pr(
                42,
                "[PROJ-1] Fix the thing",
                "proj-1-fix",
            )])),
        );
        let msgs = resolve_pr_for_merge(&deps, "PROJ-1".to_string());
        assert_eq!(
            msgs,
            vec![Msg::MergePrResolved {
                key: "PROJ-1".to_string(),
                pr: Some(pr(42, "[PROJ-1] Fix the thing", "proj-1-fix")),
                repo_root: Some(std::path::PathBuf::from("/repo")),
                note: None,
                chain: Some(crate::work::stack::StackChain {
                    pr: crate::work::stack::StackPr {
                        number: 42,
                        key: Some("PROJ-1".to_string()),
                        branch: "proj-1-fix".to_string(),
                        base: "main".to_string(),
                        target: "main".to_string(),
                    },
                    ancestors: Vec::new(),
                }),
            }]
        );
    }

    #[test]
    fn resolve_pr_for_merge_carries_the_prs_open_parents() {
        let mut deps = net_deps(FakeJiraClient::new());
        deps.git = Box::new(
            crate::work::git::FakeGitOps::new()
                .with_repo_root(Ok(std::path::PathBuf::from("/repo"))),
        );
        let mut child = pr(42, "[PROJ-1] Fix the thing", "proj-1-fix");
        child.base_ref_name = "proj-0-fix".to_string();
        deps.gh = Box::new(
            crate::github::gh_cli::FakeGhCli::new()
                .with_pr_list(Ok(vec![pr(41, "[PROJ-0] Base", "proj-0-fix"), child])),
        );
        let msgs = resolve_pr_for_merge(&deps, "PROJ-1".to_string());
        let Some(Msg::MergePrResolved {
            chain: Some(chain), ..
        }) = msgs.first()
        else {
            panic!("expected a resolved chain, got {msgs:?}");
        };
        let parents: Vec<u64> = chain.ancestors.iter().map(|pr| pr.number).collect();
        assert_eq!(parents, [41]);
        assert_eq!(chain.pr.target, "proj-0-fix");
    }

    #[test]
    fn resolve_pr_for_merge_with_no_matching_pr_resolves_none() {
        let mut deps = net_deps(FakeJiraClient::new());
        deps.git = Box::new(
            crate::work::git::FakeGitOps::new()
                .with_repo_root(Ok(std::path::PathBuf::from("/repo"))),
        );
        deps.gh = Box::new(
            crate::github::gh_cli::FakeGhCli::new().with_pr_list(Ok(vec![pr(
                7,
                "[OTHER-9] Unrelated",
                "other-9",
            )])),
        );
        let msgs = resolve_pr_for_merge(&deps, "PROJ-1".to_string());
        assert_eq!(
            msgs,
            vec![Msg::MergePrResolved {
                key: "PROJ-1".to_string(),
                pr: None,
                repo_root: None,
                note: None,
                chain: None,
            }]
        );
    }

    #[test]
    fn resolve_pr_for_merge_on_timeout_reports_nothing_merged() {
        let mut deps = net_deps(FakeJiraClient::new());
        deps.git = Box::new(
            crate::work::git::FakeGitOps::new()
                .with_repo_root(Ok(std::path::PathBuf::from("/repo"))),
        );
        deps.gh = Box::new(
            crate::github::gh_cli::FakeGhCli::new().with_pr_list_bounded(Err(
                crate::github::gh_cli::GhError::Timeout {
                    command: "gh pr list".to_string(),
                    seconds: PR_LOOKUP_TIMEOUT.as_secs(),
                },
            )),
        );
        let msgs = resolve_pr_for_merge(&deps, "PROJ-1".to_string());
        assert_eq!(
            msgs,
            vec![Msg::MergePrResolved {
                key: "PROJ-1".to_string(),
                pr: None,
                repo_root: None,
                note: Some("PR lookup for PROJ-1 timed out after 8s; nothing merged".to_string()),
                chain: None,
            }]
        );
    }

    #[test]
    fn to_ticket_summary_derives_url_and_extracts_description() {
        let summary = to_ticket_summary(&FakeJiraClient::new(), issue("PROJ-1", "To Do"));
        assert_eq!(summary.key, "PROJ-1");
        assert_eq!(summary.status, "To Do");
        assert_eq!(summary.url, "https://example.atlassian.net/browse/PROJ-1");
        assert_eq!(summary.description, "Body text");
    }

    #[test]
    fn to_ticket_summary_url_comes_from_the_provider() {
        let gh = crate::github::gh_cli::FakeGhCli::new();
        let provider = crate::ticketing::github_provider::GithubProvider::new(
            &gh,
            "jowi-dev/tskmstr".to_string(),
        );

        let summary = to_ticket_summary(&provider, issue("GH-13", "To Do"));

        assert_eq!(summary.url, "https://github.com/jowi-dev/tskmstr/issues/13");
    }

    #[test]
    fn to_ticket_summary_with_no_description_is_empty_string() {
        let mut issue = issue("PROJ-1", "To Do");
        issue.fields.description = None;
        let summary = to_ticket_summary(&FakeJiraClient::new(), issue);
        assert_eq!(summary.description, "");
    }

    #[test]
    fn to_ticket_summary_with_no_assignee_is_none() {
        let summary = to_ticket_summary(&FakeJiraClient::new(), issue("PROJ-1", "To Do"));
        assert_eq!(summary.assignee, None);
    }

    #[test]
    fn to_ticket_summary_with_assignee_extracts_display_name() {
        use crate::ticketing::types::UserRef;

        let mut issue = issue("PROJ-1", "To Do");
        issue.fields.assignee = Some(UserRef {
            account_id: "acct-1".to_string(),
            display_name: "Jane Doe".to_string(),
        });
        let summary = to_ticket_summary(&FakeJiraClient::new(), issue);
        assert_eq!(summary.assignee, Some("Jane Doe".to_string()));
    }

    #[test]
    fn to_ticket_summary_with_no_parent_has_no_epic() {
        let summary = to_ticket_summary(&FakeJiraClient::new(), issue("PROJ-1", "To Do"));
        assert_eq!(summary.epic, None);
    }

    #[test]
    fn to_ticket_summary_carries_the_parent_as_its_epic() {
        use crate::ticketing::types::ParentRef;

        let epic = ParentRef {
            key: "PROJ-9".to_string(),
            summary: "Ship epics".to_string(),
        };
        let mut issue = issue("PROJ-1", "To Do");
        issue.fields.parent = Some(epic.clone());
        let summary = to_ticket_summary(&FakeJiraClient::new(), issue);
        assert_eq!(summary.epic, Some(epic));
    }

    #[test]
    fn fetch_rank_tickets_maps_issues_to_ticket_summaries() {
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "To Do")],
            next_page_token: None,
        });
        let msgs = fetch_rank_tickets(
            &net_deps(jira),
            &TicketQuery::Ranked {
                project_key: "PROJ".to_string(),
            },
        );
        match msgs.as_slice() {
            [Msg::RankTicketsLoaded(tickets)] => {
                assert_eq!(tickets.len(), 1);
                assert_eq!(tickets[0].key, "PROJ-1");
            }
            other => panic!("expected RankTicketsLoaded, got {other:?}"),
        }
    }

    #[test]
    fn fetch_rank_tickets_failure_emits_rank_tickets_failed() {
        let jira = FakeJiraClient::new().with_search_error(500, "boom");
        let msgs = fetch_rank_tickets(
            &net_deps(jira),
            &TicketQuery::Ranked {
                project_key: "PROJ".to_string(),
            },
        );
        match msgs.as_slice() {
            [Msg::RankTicketsFailed(message)] => {
                assert_eq!(message, "ticket provider API error (500): boom")
            }
            other => panic!("expected RankTicketsFailed, got {other:?}"),
        }
    }

    #[test]
    fn rank_ticket_before_emits_rank_applied_with_above_message() {
        let jira = FakeJiraClient::new();
        let msgs = rank_ticket(
            &net_deps(jira),
            "PROJ-3",
            RankAnchor::Before("PROJ-7".to_string()),
        );
        assert_eq!(
            msgs,
            vec![Msg::RankApplied("Ranked PROJ-3 above PROJ-7".to_string())]
        );
    }

    #[test]
    fn rank_ticket_after_emits_rank_applied_with_below_message() {
        let jira = FakeJiraClient::new();
        let msgs = rank_ticket(
            &net_deps(jira),
            "PROJ-3",
            RankAnchor::After("PROJ-7".to_string()),
        );
        assert_eq!(
            msgs,
            vec![Msg::RankApplied("Ranked PROJ-3 below PROJ-7".to_string())]
        );
    }

    #[test]
    fn rank_ticket_failure_emits_rank_failed() {
        let jira = FakeJiraClient::new().with_rank_error(500, "boom");
        let msgs = rank_ticket(
            &net_deps(jira),
            "PROJ-3",
            RankAnchor::Before("PROJ-7".to_string()),
        );
        match msgs.as_slice() {
            [Msg::RankFailed(message)] => {
                assert_eq!(message, "ticket provider API error (500): boom")
            }
            other => panic!("expected RankFailed, got {other:?}"),
        }
    }

    // --- Cmd::FetchRetroTickets / fetch_retro_tickets ---

    #[test]
    fn fetch_retro_tickets_with_no_store_reports_unavailable() {
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "Done")],
            next_page_token: None,
        });
        let mut deps = net_deps(jira);
        deps.store = Err("unopenable".to_string());
        let msgs = fetch_retro_tickets(
            &deps,
            &TicketQuery::ShippedAwaitingRetro {
                project_key: "PROJ".to_string(),
            },
        );
        assert_eq!(
            msgs,
            vec![Msg::RetroTicketsFailed(
                "run database unavailable".to_string()
            )]
        );
    }

    #[test]
    fn fetch_retro_tickets_search_failure_reports_failed() {
        let jira = FakeJiraClient::new().with_search_error(500, "boom");
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = net_deps(jira);
        deps.store = Ok(store);
        let msgs = fetch_retro_tickets(
            &deps,
            &TicketQuery::ShippedAwaitingRetro {
                project_key: "PROJ".to_string(),
            },
        );
        match msgs.as_slice() {
            [Msg::RetroTicketsFailed(message)] => {
                assert_eq!(message, "ticket provider API error (500): boom")
            }
            other => panic!("expected RetroTicketsFailed, got {other:?}"),
        }
    }

    #[test]
    fn fetch_retro_tickets_excludes_tickets_with_a_recorded_verdict() {
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "Done"), issue("PROJ-2", "Done")],
            next_page_token: None,
        });
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                crate::runs::RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();
        let mut deps = net_deps(jira);
        deps.store = Ok(store);

        let msgs = fetch_retro_tickets(
            &deps,
            &TicketQuery::ShippedAwaitingRetro {
                project_key: "PROJ".to_string(),
            },
        );
        match msgs.as_slice() {
            [Msg::RetroTicketsLoaded(rows)] => {
                let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
                assert_eq!(keys, vec!["PROJ-2"]);
            }
            other => panic!("expected RetroTicketsLoaded, got {other:?}"),
        }
    }

    #[test]
    fn fetch_retro_tickets_ticket_with_no_run_has_run_none() {
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "Done")],
            next_page_token: None,
        });
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = net_deps(jira);
        deps.store = Ok(store);

        let msgs = fetch_retro_tickets(
            &deps,
            &TicketQuery::ShippedAwaitingRetro {
                project_key: "PROJ".to_string(),
            },
        );
        match msgs.as_slice() {
            [Msg::RetroTicketsLoaded(rows)] => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].key, "PROJ-1");
                assert_eq!(rows[0].run, None);
            }
            other => panic!("expected RetroTicketsLoaded, got {other:?}"),
        }
    }

    #[test]
    fn fetch_retro_tickets_ticket_with_a_lane_run_reports_cost_and_model_mix() {
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "Done")],
            next_page_token: None,
        });
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&lane_start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                run_id,
                &crate::runs::FinishRun {
                    status: crate::runs::RunStatus::Done,
                    cost_usd: Some(4.5),
                    model_usage: Some(
                        r#"{"claude-fable-5":{"outputTokens":58564,"costUSD":4.5}}"#.to_string(),
                    ),
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();
        let mut deps = net_deps(jira);
        deps.store = Ok(store);

        let msgs = fetch_retro_tickets(
            &deps,
            &TicketQuery::ShippedAwaitingRetro {
                project_key: "PROJ".to_string(),
            },
        );
        match msgs.as_slice() {
            [Msg::RetroTicketsLoaded(rows)] => {
                let run = rows[0].run.as_ref().expect("expected a run");
                assert_eq!(run.cost_usd, Some(4.5));
                assert_eq!(run.model_summary.as_deref(), Some("fable-5 58.6k out"));
            }
            other => panic!("expected RetroTicketsLoaded, got {other:?}"),
        }
    }

    // --- Cmd::Broadcast / broadcast_cmd ---

    #[test]
    fn broadcast_cmd_runs_thatch_chat_broadcast_for_the_project() {
        let thatch = crate::work::thatch_chat::FakeThatchRunner::returning(
            "Broadcast from me to 1 of 2 registered sessions (projects: acme/proj):\n\
             \x20 delivered: rex-00001 (acme/proj) [open]\n\
             \x20 skipped (stale): vera-00002 (acme/proj)\n",
        );
        let msgs = broadcast_cmd(&thatch, Some("acme/proj"), "main moved");
        assert_eq!(
            thatch.calls.borrow().as_slice(),
            [vec![
                "chat".to_string(),
                "broadcast".to_string(),
                "--project".to_string(),
                "acme/proj".to_string(),
                "--".to_string(),
                "main moved".to_string(),
            ]]
        );
        assert_eq!(
            msgs,
            vec![Msg::BroadcastFinished(
                "broadcast delivered to 1 session (rex-00001); skipped 1 (vera-00002: stale)"
                    .to_string()
            )]
        );
    }

    #[test]
    fn broadcast_cmd_reports_a_missing_thatch() {
        let thatch = crate::work::thatch_chat::FakeThatchRunner::missing();
        let msgs = broadcast_cmd(&thatch, Some("acme/proj"), "hi");
        assert_eq!(
            msgs,
            vec![Msg::BroadcastFinished(
                "thatch not found on PATH; broadcast not sent".to_string()
            )]
        );
    }

    #[test]
    fn broadcast_cmd_without_a_project_sends_nothing() {
        let thatch = crate::work::thatch_chat::FakeThatchRunner::returning("");
        let msgs = broadcast_cmd(&thatch, None, "hi");
        assert!(thatch.calls.borrow().is_empty());
        assert!(matches!(&msgs[..], [Msg::BroadcastFinished(m)] if m.contains("no GitHub origin")));
    }

    #[test]
    fn broadcast_unavailable_names_the_missing_piece() {
        assert_eq!(broadcast_unavailable(true, Some("a/b")), None);
        assert_eq!(
            broadcast_unavailable(false, Some("a/b")).as_deref(),
            Some("thatch not found on PATH; broadcast unavailable")
        );
        assert!(broadcast_unavailable(true, None).is_some_and(|m| m.contains("origin remote")));
    }

    // --- Cmd::RecordRetro / record_retro ---

    #[test]
    fn record_audit_writes_the_verdict_tm_ready_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = deps();
        deps.store = Some(store);

        let msgs = record_audit(&deps, "PROJ-1");

        assert_eq!(
            msgs,
            vec![Msg::AuditMarked {
                key: "PROJ-1".to_string()
            }]
        );
        let scope = deps.backend_identity.scope();
        let gate = AuditGate::Store {
            store: deps.store.as_ref().unwrap(),
            scope,
        };
        assert_eq!(gate.needs_audit("PROJ-1"), None);
    }

    #[test]
    fn record_audit_with_no_store_reports_unavailable() {
        let msgs = record_audit(&deps(), "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::AuditMarkFailed(
                "could not record audit for PROJ-1: run database unavailable".to_string()
            )]
        );
    }

    #[test]
    fn record_retro_clean_success_emits_retro_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = deps();
        deps.store = Some(store);

        let msgs = record_retro(
            &deps,
            "PROJ-1",
            crate::runs::RetroVerdict::Clean,
            None,
            None,
        );
        assert_eq!(
            msgs,
            vec![Msg::RetroRecorded {
                key: "PROJ-1".to_string(),
                verdict: crate::runs::RetroVerdict::Clean,
            }]
        );
    }

    #[test]
    fn record_retro_defect_with_severity_and_note_success() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = deps();
        deps.store = Some(store);

        let msgs = record_retro(
            &deps,
            "PROJ-1",
            crate::runs::RetroVerdict::Defect,
            Some(crate::runs::RetroSeverity::Critical),
            Some("it broke prod"),
        );
        assert_eq!(
            msgs,
            vec![Msg::RetroRecorded {
                key: "PROJ-1".to_string(),
                verdict: crate::runs::RetroVerdict::Defect,
            }]
        );
        let recorded = deps
            .store
            .as_ref()
            .unwrap()
            .latest_retro_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected a recorded retro");
        assert_eq!(
            recorded.severity,
            Some(crate::runs::RetroSeverity::Critical)
        );
        assert_eq!(recorded.notes.as_deref(), Some("it broke prod"));
    }

    #[test]
    fn record_retro_defect_with_no_severity_reports_the_store_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = deps();
        deps.store = Some(store);

        let msgs = record_retro(
            &deps,
            "PROJ-1",
            crate::runs::RetroVerdict::Defect,
            None,
            None,
        );
        match msgs.as_slice() {
            [Msg::RetroFailed(message)] => {
                assert_eq!(
                    message,
                    "--severity is required when recording a defect retro"
                );
            }
            other => panic!("expected RetroFailed, got {other:?}"),
        }
    }

    #[test]
    fn record_retro_with_no_store_reports_unavailable() {
        let mut deps = deps();
        deps.store = None;
        let msgs = record_retro(
            &deps,
            "PROJ-1",
            crate::runs::RetroVerdict::Clean,
            None,
            None,
        );
        assert_eq!(
            msgs,
            vec![Msg::RetroFailed("run database unavailable".to_string())]
        );
    }

    #[test]
    fn run_cmds_routes_network_cmds_to_the_worker_instead_of_executing() {
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let (net_tx, net_rx) = net_channel();
        let cmd = Cmd::FetchTickets {
            query: TicketQuery::MyOpen,
        };
        let app = run_cmds(
            App::new(),
            vec![cmd.clone()],
            &deps(),
            &net_tx,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(net_rx.try_recv(), Ok(cmd));
        // Nothing executed inline: the tickets arrive later, through `run`'s
        // drain of the worker's result channel.
        assert!(app.columns.is_empty());
    }

    #[test]
    fn spawn_net_worker_executes_cmds_off_thread_and_reports_results() {
        use crate::ticketing::types::SearchResult;

        let jira = FakeJiraClient::new().with_search_result(SearchResult {
            issues: vec![issue("PROJ-1", "To Do")],
            next_page_token: None,
        });
        let (msg_tx, msg_rx) = std::sync::mpsc::channel();
        let net_tx = spawn_net_worker(Box::new(move || net_deps(jira)), msg_tx);

        net_tx
            .send(Cmd::FetchTickets {
                query: TicketQuery::MyOpen,
            })
            .expect("worker should be alive");

        let msg = msg_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker should report a result");
        match msg {
            Msg::TicketsLoaded(tickets) => assert_eq!(tickets[0].key, "PROJ-1"),
            other => panic!("expected TicketsLoaded, got {other:?}"),
        }
    }

    /// A [`TicketProvider`] whose `search` blocks until the test releases it
    /// over a channel, standing in for a slow network. Every other method is
    /// unreachable in the tests that use it.
    struct BlockingProvider {
        release: std::sync::mpsc::Receiver<()>,
    }

    impl TicketProvider for BlockingProvider {
        fn myself(&self) -> Result<crate::ticketing::types::Myself, ProviderError> {
            unreachable!()
        }
        fn get_issue(&self, _key: &str) -> Result<Issue, ProviderError> {
            unreachable!()
        }
        fn create_issue(
            &self,
            _req: &crate::ticketing::provider::NewTicket,
        ) -> Result<Issue, ProviderError> {
            unreachable!()
        }
        fn add_remote_link(
            &self,
            _key: &str,
            _link: &crate::ticketing::types::RemoteLinkRequest,
        ) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn transitions(
            &self,
            _key: &str,
        ) -> Result<Vec<crate::ticketing::types::Transition>, ProviderError> {
            unreachable!()
        }
        fn transition(&self, _key: &str, _transition_id: &str) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn search(
            &self,
            _query: &TicketQuery,
        ) -> Result<crate::ticketing::types::SearchResult, ProviderError> {
            self.release
                .recv()
                .expect("test should release the blocked search");
            Ok(crate::ticketing::types::SearchResult {
                issues: vec![issue("PROJ-1", "To Do")],
                next_page_token: None,
            })
        }
        fn get_project(&self, _key: &str) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn assignable_users(&self, _project: &str) -> Result<Vec<JiraUser>, ProviderError> {
            unreachable!()
        }
        fn assign(&self, _key: &str, _account_id: Option<&str>) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn rank(&self, _keys: &[String], _anchor: RankAnchor) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn create_link(
            &self,
            _req: &crate::ticketing::types::CreateLinkRequest,
        ) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn delete_link(&self, _link_id: &str) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn update_description(&self, _key: &str, _description: &str) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn add_comment(&self, _key: &str, _body: &str) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn description_text(&self, _issue: &Issue) -> String {
            // Reached while mapping the released search's issues to cards.
            String::new()
        }
        fn issue_url(&self, key: &str) -> String {
            format!("https://example.test/{key}")
        }
    }

    /// GitHub issue #56's core acceptance shape: with a provider call
    /// blocked mid-flight on the worker, the event loop's side of the
    /// machinery (reducing a key press, dispatching further commands) keeps
    /// working, and the blocked call's result arrives only after release.
    #[test]
    fn board_processes_input_while_a_provider_call_is_in_flight() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (msg_tx, msg_rx) = std::sync::mpsc::channel();
        let net_tx = spawn_net_worker(
            Box::new(move || NetDeps {
                jira: Box::new(BlockingProvider {
                    release: release_rx,
                }),
                ..net_deps(FakeJiraClient::new())
            }),
            msg_tx,
        );

        // Dispatch the fetch; the worker is now blocked inside `search`.
        net_tx
            .send(Cmd::FetchTickets {
                query: TicketQuery::MyOpen,
            })
            .expect("worker should be alive");
        assert!(
            msg_rx.try_recv().is_err(),
            "no result may land before the provider call finishes"
        );

        // A key press still reduces normally while the call is out: this is
        // the same `update` + `run_cmds` path `run`'s loop takes, no longer
        // serialized behind the provider call.
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = App {
            status_line: String::new(),
            ..App::new()
        };
        let (next_app, cmds) = update(app, Msg::ToggleHelp);
        let next_app = run_cmds(
            next_app,
            cmds,
            &deps(),
            &net_tx,
            &mut terminal,
            &mut launches,
        );
        assert!(next_app.show_help, "input must be processed while blocked");
        assert!(msg_rx.try_recv().is_err(), "still blocked");

        release_tx.send(()).expect("worker should be waiting");
        let msg = msg_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("released call should report its result");
        assert!(matches!(msg, Msg::TicketsLoaded(_)));
    }

    #[test]
    fn run_cmds_reports_a_failure_when_the_worker_is_gone() {
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let (net_tx, net_rx) = net_channel();
        drop(net_rx);
        let app = run_cmds(
            App::new(),
            vec![Cmd::AssignTicket {
                key: "PROJ-1".to_string(),
                choice: AssignChoice::Unassign,
            }],
            &deps(),
            &net_tx,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(
            app.status_line,
            "assign PROJ-1 failed: network worker unavailable"
        );
    }

    fn watch_deps(store: crate::runs::RunStore) -> WatchDeps {
        WatchDeps {
            store,
            runner: &crate::agent::claude::ClaudeRunner,
            tmux: Box::new(crate::work::tmux::FakeTmuxOps::new()),
            session_slug: String::new(),
            idle_hibernate_mins: 0,
            admission: crate::work::admission::OwnedAdmission::off(),
            kill_pid: |_| {},
            launcher: Box::new(crate::tui::launcher::FakeLaneLauncher::new()),
            memory: crate::config::MemoryConfig::default(),
            build_slots: None,
            build_slot_lock_dir: std::path::PathBuf::from("/nonexistent/locks"),
            agent_env: std::collections::BTreeMap::new(),
            cpu_sampler: std::cell::RefCell::new(crate::runs::cpu::CpuSampler::new()),
            home: std::path::PathBuf::new(),
            repo_roots: RepoRootCache::new(Box::new(|_| None)),
            autopilot: AutopilotDeps::default(),
            thatch: Box::new(crate::work::thatch_chat::FakeThatchRunner::missing()),
            overview_loader: None,
            runs_loader: None,
        }
    }

    /// GitHub issue #25 swap-back: attaching from the watch screen stamps
    /// `@root_session` on the target session with the watch client's own
    /// session name, so the external session picker (the #19/devtools#8
    /// contract) can jump back to the watch in one key.
    #[test]
    fn stamp_root_session_points_the_target_back_at_the_watch_session() {
        let tmux = crate::work::tmux::FakeTmuxOps::new()
            .with_current_session_name(Ok(Some("monitoring".to_string())));

        stamp_root_session(&tmux, "tm-proj-proj-1");

        assert!(
            tmux.calls()
                .contains(&crate::work::tmux::TmuxCall::SetSessionOption {
                    name: "tm-proj-proj-1".to_string(),
                    option: crate::work::tmux::ROOT_SESSION_OPTION.to_string(),
                    value: "monitoring".to_string(),
                }),
            "expected a @root_session stamp, got {:?}",
            tmux.calls()
        );
    }

    /// GitHub issue #64: attaching to a session that hosts a hibernated run
    /// resumes it first, and says so on the status line.
    #[test]
    fn wake_hibernated_resumes_the_sessions_hibernated_run_before_attach() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.update_session_id(run_id, "sess-1").unwrap();
        store.update_tmux_session(run_id, "tm-proj-proj-1").unwrap();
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
        let tmux = crate::work::tmux::FakeTmuxOps::new();

        let message = wake_hibernated(
            &crate::work::admission::OwnedAdmission::off(),
            Some(&store),
            &tmux,
            &crate::work::model::NO_AGENT_ENV,
            "tm-proj-proj-1",
            &dir.path().join("sessions"),
        );

        assert_eq!(
            message,
            Ok(Some(
                "resumed hibernated run in tm-proj-proj-1:work".to_string()
            ))
        );
        assert_eq!(
            store.run_by_id(run_id).unwrap().unwrap().status,
            crate::runs::RunStatus::Running
        );
    }

    #[test]
    fn wake_hibernated_refuses_over_the_memory_budget_so_the_attach_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.update_session_id(run_id, "sess-1").unwrap();
        store.update_tmux_session(run_id, "tm-proj-proj-1").unwrap();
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
        let tmux = crate::work::tmux::FakeTmuxOps::new();

        let mut admission = crate::work::admission::OwnedAdmission::off();
        admission.memory.budget_bytes = Some(1);
        let message = wake_hibernated(
            &admission,
            Some(&store),
            &tmux,
            &crate::work::model::NO_AGENT_ENV,
            "tm-proj-proj-1",
            &dir.path().join("sessions"),
        );

        let refusal = message.unwrap_err();
        assert!(
            refusal.starts_with("not launching: memory budget exceeded"),
            "{refusal}"
        );
        assert_eq!(
            store.run_by_id(run_id).unwrap().unwrap().status,
            crate::runs::RunStatus::Hibernated
        );
        assert!(!tmux.calls().iter().any(|c| matches!(
            c,
            crate::work::tmux::TmuxCall::NewWindowWithCommand { .. }
                | crate::work::tmux::TmuxCall::NewSessionWithCommand { .. }
        )));
    }

    #[test]
    fn wake_hibernated_is_silent_when_nothing_is_hibernated() {
        let tmux = crate::work::tmux::FakeTmuxOps::new();
        assert_eq!(
            wake_hibernated(
                &crate::work::admission::OwnedAdmission::off(),
                None,
                &tmux,
                &crate::work::model::NO_AGENT_ENV,
                "tm-proj-proj-1",
                std::path::Path::new("/nowhere")
            ),
            Ok(None)
        );
        assert!(tmux.calls().is_empty());
    }

    /// Outside tmux there is no client session to point back at (and no
    /// need: detaching from `tmux attach-session` lands back in the watch's
    /// own terminal), so nothing is stamped.
    #[test]
    fn stamp_root_session_is_a_no_op_outside_tmux() {
        let tmux = crate::work::tmux::FakeTmuxOps::new();

        stamp_root_session(&tmux, "tm-proj-proj-1");

        assert!(
            !tmux
                .calls()
                .iter()
                .any(|call| matches!(call, crate::work::tmux::TmuxCall::SetSessionOption { .. })),
            "expected no stamp outside tmux, got {:?}",
            tmux.calls()
        );
    }

    /// The watch loop intercepts [`Cmd::AttachSession`] exactly like the
    /// board loop (it needs `&mut Terminal`); the attach outcome becomes the
    /// status line via [`Msg::SessionAttachResult`].
    #[test]
    fn run_watch_cmds_routes_attach_session_to_the_status_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let deps = watch_deps(store);
        let mut terminal = test_terminal();
        let app = App {
            screen: crate::tui::app::Screen::Runs,
            ..App::new()
        };

        let app = run_watch_cmds(
            app,
            vec![Cmd::AttachSession {
                session_name: "tm-proj-proj-1".to_string(),
            }],
            &deps,
            &mut terminal,
            &mut Vec::new(),
        );

        assert_eq!(app.status_line, "detached from tm-proj-proj-1");
    }

    /// GitHub issue #291: with a loader, `LoadOverview` goes to the worker
    /// thread and `run_watch_cmds` returns without the rows; they arrive
    /// through [`drain_overview_loads`] on a later loop iteration.
    #[test]
    fn run_watch_cmds_hands_load_overview_to_the_worker_thread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.db");
        let store = crate::runs::RunStore::open(&path).unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: "github:a/b".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();
        let worker_path = path.clone();
        let deps = WatchDeps {
            overview_loader: Some(crate::tui::overview_loader::OverviewLoader::spawn(
                Box::new(move || {
                    Ok(crate::tui::overview_loader::OverviewSource {
                        store: crate::runs::RunStore::open(&worker_path)
                            .map_err(|e| e.to_string())?,
                        thatch: Box::new(crate::work::thatch_chat::FakeThatchRunner::missing()),
                        repo_roots: RepoRootCache::new(Box::new(|_| None)),
                    })
                }),
            )),
            ..watch_deps(store)
        };
        let mut terminal = test_terminal();
        let app = App {
            screen: crate::tui::app::Screen::Overview,
            ..App::new()
        };

        let app = run_watch_cmds(
            app,
            vec![Cmd::LoadOverview],
            &deps,
            &mut terminal,
            &mut Vec::new(),
        );
        assert!(
            app.overview_rows.is_empty(),
            "no rows before the worker answers"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let msgs = loop {
            let msgs = drain_overview_loads(&deps);
            if !msgs.is_empty() {
                break msgs;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the worker never answered"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        match msgs.as_slice() {
            [Msg::OverviewLoaded(rows)] => assert_eq!(rows[0].key.ticket, "GH-1"),
            other => panic!("expected OverviewLoaded, got {other:?}"),
        }
    }

    /// Every spawn's argv and cwd, shared with the test after the launcher
    /// moves into [`WatchDeps`].
    type SpawnLog = std::rc::Rc<std::cell::RefCell<Vec<(Vec<String>, Option<std::path::PathBuf>)>>>;

    /// A [`crate::tui::launcher::LaneLauncher`] recording argv *and* cwd,
    /// for the overview's repo-routed launches (GitHub issue #88).
    struct CwdRecordingLauncher(SpawnLog, Option<String>);

    impl crate::tui::launcher::LaneLauncher for CwdRecordingLauncher {
        fn spawn_in(
            &self,
            argv: &[String],
            cwd: Option<&std::path::Path>,
        ) -> Result<Box<dyn crate::tui::launcher::LaunchHandle>, String> {
            self.0
                .borrow_mut()
                .push((argv.to_vec(), cwd.map(std::path::Path::to_path_buf)));
            if let Some(err) = &self.1 {
                return Err(err.clone());
            }
            crate::tui::launcher::FakeLaneLauncher::new()
                .with_finish_sequence(vec![None])
                .spawn(argv)
        }
    }

    fn overview_watch_deps(spawn_error: Option<&str>) -> (WatchDeps, SpawnLog, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let log = SpawnLog::default();
        let mut deps = watch_deps(store);
        deps.launcher = Box::new(CwdRecordingLauncher(
            log.clone(),
            spawn_error.map(str::to_string),
        ));
        (deps, log, dir)
    }

    fn overview_screen() -> App {
        App {
            screen: crate::tui::app::Screen::Overview,
            ..App::new()
        }
    }

    #[test]
    fn run_watch_cmds_spawns_the_overview_fix_pass_in_the_repo_root() {
        let (deps, log, _dir) = overview_watch_deps(None);
        let mut launches = Vec::new();
        run_watch_cmds(
            overview_screen(),
            vec![Cmd::LaunchReviewFixIn {
                key: "GH-3".to_string(),
                repo_root: std::path::PathBuf::from("/repos/b"),
            }],
            &deps,
            &mut test_terminal(),
            &mut launches,
        );
        assert_eq!(
            log.borrow().clone(),
            vec![(
                review_fix_argv("GH-3"),
                Some(std::path::PathBuf::from("/repos/b"))
            )]
        );
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].kind, PendingLaunchKind::ReviewFix);
    }

    #[test]
    fn run_watch_cmds_spawns_one_overview_merge_per_repo() {
        let (deps, log, _dir) = overview_watch_deps(None);
        let mut launches = Vec::new();
        run_watch_cmds(
            overview_screen(),
            vec![
                Cmd::LaunchMergeIn {
                    scope: "github:o/a".to_string(),
                    repo_root: std::path::PathBuf::from("/repos/a"),
                    keys: vec!["GH-1".to_string(), "GH-2".to_string()],
                },
                Cmd::LaunchMergeIn {
                    scope: "github:o/b".to_string(),
                    repo_root: std::path::PathBuf::from("/repos/b"),
                    keys: vec!["GH-1".to_string()],
                },
            ],
            &deps,
            &mut test_terminal(),
            &mut launches,
        );
        assert_eq!(
            log.borrow().clone(),
            vec![
                (
                    merge_argv(&["GH-1".to_string(), "GH-2".to_string()]),
                    Some(std::path::PathBuf::from("/repos/a"))
                ),
                (
                    merge_argv(&["GH-1".to_string()]),
                    Some(std::path::PathBuf::from("/repos/b"))
                ),
            ]
        );
        assert_eq!(
            launches.iter().map(|l| l.kind.clone()).collect::<Vec<_>>(),
            vec![
                PendingLaunchKind::OverviewMerge {
                    scope: "github:o/a".to_string(),
                    keys: vec!["GH-1".to_string(), "GH-2".to_string()],
                },
                PendingLaunchKind::OverviewMerge {
                    scope: "github:o/b".to_string(),
                    keys: vec!["GH-1".to_string()],
                },
            ]
        );
    }

    /// A spawn failure clears the in-flight marker straight away, so the
    /// ticket can be merged again.
    #[test]
    fn run_watch_cmds_reports_an_overview_merge_spawn_failure() {
        let (deps, _log, _dir) = overview_watch_deps(Some("no exe"));
        let mut app = overview_screen();
        app.overview_pending_merges
            .insert(crate::runs::overview::TicketKey::new("github:o/a", "GH-1"));
        let mut launches = Vec::new();
        let app = run_watch_cmds(
            app,
            vec![Cmd::LaunchMergeIn {
                scope: "github:o/a".to_string(),
                repo_root: std::path::PathBuf::from("/repos/a"),
                keys: vec!["GH-1".to_string()],
            }],
            &deps,
            &mut test_terminal(),
            &mut launches,
        );
        assert!(launches.is_empty());
        assert!(app.overview_pending_merges.is_empty());
        assert_eq!(app.status_line, "no exe");
    }

    #[test]
    fn poll_pending_launches_reports_an_overview_merge_with_its_scope() {
        let launcher =
            crate::tui::launcher::FakeLaneLauncher::new().with_finish_sequence(vec![Some(Ok(()))]);
        let keys = vec!["GH-1".to_string()];
        let handle = launcher.spawn(&merge_argv(&keys)).unwrap();
        let mut launches = vec![PendingLaunch {
            key: "GH-1".to_string(),
            kind: PendingLaunchKind::OverviewMerge {
                scope: "github:o/a".to_string(),
                keys: keys.clone(),
            },
            handle,
        }];
        assert_eq!(
            poll_pending_launches(&mut launches),
            vec![Msg::OverviewMergeResult {
                scope: "github:o/a".to_string(),
                keys,
                merged: true,
                message: "merged GH-1 via tm merge".to_string(),
            }]
        );
    }

    fn start_params(ticket: &str) -> crate::runs::StartRun {
        crate::runs::StartRun {
            scope: crate::runs::TEST_SCOPE.to_string(),
            ticket: ticket.to_string(),
            lane: "backend".to_string(),
            worktree: "/tmp/wt".to_string(),
            branch: None,
            pid: None,
            kind: "lane".to_string(),
            log_path: None,
        }
    }

    #[test]
    fn execute_watch_load_runs_maps_summaries_to_cards() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&start_params("PROJ-1")).unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRuns);
        match msgs.as_slice() {
            [Msg::RunsLoaded(cards)] => {
                assert_eq!(cards.len(), 1);
                assert_eq!(cards[0].ticket, "PROJ-1");
                assert_eq!(cards[0].status, crate::runs::RunStatus::Running);
            }
            other => panic!("expected RunsLoaded, got {other:?}"),
        }
    }

    /// GitHub issue #290: with a loader, `LoadRuns` only asks the worker
    /// for a load, and [`drain_runs`] turns the finished load into
    /// `RunsLoaded` on a later loop iteration.
    #[test]
    fn load_runs_with_a_loader_hands_the_load_to_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.db");
        let store = crate::runs::RunStore::open(&path).unwrap();
        store.start_run(&start_params("PROJ-1")).unwrap();
        let deps = WatchDeps {
            runs_loader: Some(crate::tui::runs_loader::RunsLoader::for_store(path)),
            ..watch_deps(store)
        };

        assert!(execute_watch(&deps, Cmd::LoadRuns).is_empty());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let msgs = loop {
            let msgs = drain_runs(&deps);
            if !msgs.is_empty() {
                break msgs;
            }
            assert!(std::time::Instant::now() < deadline, "no load arrived");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        match msgs.as_slice() {
            [Msg::RunsLoaded(cards)] => assert_eq!(cards[0].ticket, "PROJ-1"),
            other => panic!("expected RunsLoaded, got {other:?}"),
        }
    }

    #[test]
    fn drain_runs_reports_a_failed_load_as_runs_failed() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let deps = WatchDeps {
            runs_loader: Some(crate::tui::runs_loader::RunsLoader::spawn(Box::new(|| {
                Box::new(|| Err("boom".to_string()))
            }))),
            ..watch_deps(store)
        };

        execute_watch(&deps, Cmd::LoadRuns);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let msgs = loop {
            let msgs = drain_runs(&deps);
            if !msgs.is_empty() {
                break msgs;
            }
            assert!(std::time::Instant::now() < deadline, "no load arrived");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(matches!(msgs.as_slice(), [Msg::RunsFailed(err)] if err == "boom"));
    }

    #[test]
    fn load_run_cards_attaches_each_runs_latest_checklist() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let with = store.start_run(&start_params("PROJ-1")).unwrap();
        store.start_run(&start_params("PROJ-2")).unwrap();
        store
            .add_event(
                with,
                "checklist",
                Some(r#"{"items":[{"text":"write tests","done":true}]}"#),
            )
            .unwrap();

        let cards = load_run_cards(&store).unwrap();

        let card = |ticket: &str| cards.iter().find(|c| c.ticket == ticket).unwrap();
        let checklist = card("PROJ-1").checklist.as_ref().expect("a checklist");
        assert_eq!(checklist.items[0].text, "write tests");
        assert!(card("PROJ-2").checklist.is_none());
    }

    #[test]
    fn execute_watch_load_overview_maps_runs_to_overview_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: "github:a/b".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadOverview);
        match msgs.as_slice() {
            [Msg::OverviewLoaded(rows)] => {
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    rows[0].key,
                    crate::runs::overview::TicketKey::new("github:a/b", "GH-1")
                );
                assert_eq!(rows[0].stage, crate::runs::overview::Stage::Running);
            }
            other => panic!("expected OverviewLoaded, got {other:?}"),
        }
    }

    /// GitHub issue #291: a ticket idle past the active window drops out
    /// even while another ticket in the same repo is running, so the
    /// refresh never reads its runs.
    #[test]
    fn execute_watch_load_overview_drops_an_idle_ticket_in_an_active_repo() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let stale = store
            .start_run(&crate::runs::StartRun {
                scope: "github:a/b".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();
        store
            .finish_run(
                stale,
                &crate::runs::FinishRun {
                    status: crate::runs::RunStatus::Failed,
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();
        store.backdate_end_for_tests(stale, 30);
        store
            .start_run(&crate::runs::StartRun {
                scope: "github:a/b".to_string(),
                ..start_params("GH-2")
            })
            .unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadOverview);
        match msgs.as_slice() {
            [Msg::OverviewLoaded(rows)] => {
                let keys: Vec<_> = rows.iter().map(|row| row.key.clone()).collect();
                assert_eq!(
                    keys,
                    vec![crate::runs::overview::TicketKey::new("github:a/b", "GH-2")]
                );
            }
            other => panic!("expected OverviewLoaded, got {other:?}"),
        }
    }

    /// GitHub issue #223: a running lane whose chat session sent an
    /// unanswered message reads as needs input, with the badge set.
    #[test]
    fn execute_watch_load_overview_flags_a_lane_awaiting_a_chat_reply() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&crate::runs::StartRun {
                scope: "github:a/b".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();
        store.update_session_id(run_id, "sess-1").unwrap();
        let mut deps = watch_deps(store);
        deps.thatch = Box::new(crate::work::thatch_chat::FakeThatchRunner::returning(
            CHAT_STDOUT,
        ));

        let msgs = execute_watch(&deps, Cmd::LoadOverview);
        match msgs.as_slice() {
            [Msg::OverviewLoaded(rows)] => {
                assert_eq!(rows[0].stage, crate::runs::overview::Stage::NeedsInput);
                assert!(rows[0].awaiting_reply);
            }
            other => panic!("expected OverviewLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_overview_without_thatch_has_no_chat_signal() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&crate::runs::StartRun {
                scope: "github:a/b".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();
        store.update_session_id(run_id, "sess-1").unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadOverview);
        match msgs.as_slice() {
            [Msg::OverviewLoaded(rows)] => {
                assert_eq!(rows[0].stage, crate::runs::overview::Stage::Running);
                assert!(!rows[0].awaiting_reply);
            }
            other => panic!("expected OverviewLoaded, got {other:?}"),
        }
    }

    /// GitHub issue #87: a run that predates `runs.repo_root` resolves its
    /// row's repo root from its worktree, so `B` can route by it.
    #[test]
    fn execute_watch_load_overview_resolves_unstamped_rows_from_their_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: "github:a/b".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();
        let deps = WatchDeps {
            repo_roots: RepoRootCache::new(Box::new(|worktree| {
                (worktree == std::path::Path::new("/tmp/wt"))
                    .then(|| std::path::PathBuf::from("/repos/b"))
            })),
            ..watch_deps(store)
        };

        match execute_watch(&deps, Cmd::LoadOverview).as_slice() {
            [Msg::OverviewLoaded(rows)] => assert_eq!(
                rows[0].repo_root,
                crate::runs::overview::RepoRoot::FromWorktree("/repos/b".into())
            ),
            other => panic!("expected OverviewLoaded, got {other:?}"),
        }
    }

    // --- autopilot (GitHub issue #116) ---

    /// A host whose ticker records each scope it ticks, never ticking a
    /// scope twice inside an hour on its own.
    fn recording_host() -> (
        crate::work::autopilot::AutopilotHost,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&calls);
        let host = crate::work::autopilot::AutopilotHost::spawn(
            move || {
                move |target: &crate::work::autopilot::AutopilotTarget| {
                    seen.lock().unwrap().push(target.scope.clone());
                    Ok(crate::work::dispatch::TickReport::default())
                }
            },
            Duration::from_secs(3600),
        );
        (host, calls)
    }

    /// Drain `host` until it has reported `count` ticks in total.
    fn drain_ticks(
        host: &crate::work::autopilot::AutopilotHost,
        count: usize,
    ) -> Vec<crate::work::autopilot::TickOutcome> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut outcomes = Vec::new();
        while outcomes.len() < count {
            assert!(std::time::Instant::now() < deadline, "{outcomes:?}");
            outcomes.extend(host.drain());
            std::thread::sleep(Duration::from_millis(10));
        }
        outcomes
    }

    #[test]
    fn toggling_autopilot_writes_runs_db_so_it_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("runs.db");
        let deps = watch_deps(crate::runs::RunStore::open(&db).unwrap());

        let msgs = execute_watch(
            &deps,
            Cmd::ToggleAutopilot {
                scope: "github:o/r".to_string(),
                enabled: true,
            },
        );

        assert_eq!(
            msgs,
            [Msg::AutopilotToggled {
                scope: "github:o/r".to_string(),
                enabled: true,
                result: Ok(()),
            }]
        );
        let reopened = crate::runs::RunStore::open(&db).unwrap();
        assert!(reopened.autopilot_enabled("github:o/r").unwrap());
    }

    #[test]
    fn loading_autopilot_status_reads_the_flag_and_max_lanes() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.set_autopilot("s", true).unwrap();
        let mut deps = watch_deps(store);
        deps.autopilot.max_lanes = 3;

        match execute_watch(
            &deps,
            Cmd::LoadAutopilotStatus {
                scopes: vec!["s".to_string()],
            },
        )
        .as_slice()
        {
            [Msg::AutopilotStatusLoaded(Ok(status))] => {
                assert!(status[0].enabled);
                assert_eq!(status[0].max_lanes, 3);
            }
            other => panic!("expected AutopilotStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn targets_go_to_the_host_and_turning_autopilot_on_ticks_now() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let (host, calls) = recording_host();
        let mut deps = watch_deps(store);
        deps.autopilot.host = Some(host);
        let target = crate::work::autopilot::AutopilotTarget {
            scope: "s".to_string(),
            repo_root: std::path::PathBuf::from("/src/s"),
        };

        assert!(execute_watch(&deps, Cmd::SetAutopilotTargets(vec![target])).is_empty());
        drain_ticks(deps.autopilot.host.as_ref().unwrap(), 1);

        execute_watch(
            &deps,
            Cmd::ToggleAutopilot {
                scope: "s".to_string(),
                enabled: true,
            },
        );
        drain_ticks(deps.autopilot.host.as_ref().unwrap(), 1);
        assert_eq!(*calls.lock().unwrap(), ["s", "s"]);
    }

    #[test]
    fn the_board_without_a_runs_db_cannot_toggle_autopilot() {
        let msgs = execute(
            &deps(),
            Cmd::ToggleAutopilot {
                scope: "s".to_string(),
                enabled: true,
            },
        );
        match msgs.as_slice() {
            [
                Msg::AutopilotToggled {
                    result: Err(err), ..
                },
            ] => assert!(err.contains("runs DB"), "{err}"),
            other => panic!("expected a failed AutopilotToggled, got {other:?}"),
        }
    }

    #[test]
    fn host_ticks_drain_into_autopilot_ticked_msgs() {
        let (host, _calls) = recording_host();
        let deps = AutopilotDeps {
            host: Some(host),
            max_lanes: 1,
            repo_root: None,
        };
        deps.host
            .as_ref()
            .unwrap()
            .set_targets(vec![crate::work::autopilot::AutopilotTarget {
                scope: "s".to_string(),
                repo_root: std::path::PathBuf::from("/src/s"),
            }]);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut msgs = Vec::new();
        while msgs.is_empty() {
            assert!(std::time::Instant::now() < deadline);
            msgs = drain_autopilot(&deps);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(
            msgs.as_slice(),
            [Msg::AutopilotTicked(outcome)] if outcome.scope == "s"
        ));
    }

    /// The overview reloads every ~500ms; the worktree fallback spawns a
    /// `git`, so each worktree is asked about once per process.
    #[test]
    fn repo_root_cache_resolves_each_worktree_once() {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = calls.clone();
        let cache = RepoRootCache::new(Box::new(move |_| {
            counted.set(counted.get() + 1);
            None
        }));
        let worktree = std::path::Path::new("/tmp/wt");
        assert_eq!(cache.resolve(worktree), None);
        assert_eq!(cache.resolve(worktree), None);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn open_board_window_outside_tmux_says_it_needs_tmux() {
        let tmux = crate::work::tmux::FakeTmuxOps::new().with_current_session_name(Ok(None));
        let message = open_board_window(
            &tmux,
            std::path::Path::new("/repos/alpha"),
            std::path::Path::new("/bin/tm"),
        );
        assert_eq!(
            message,
            "B opens tm board in a new tmux window: not inside tmux"
        );
    }

    #[test]
    fn open_board_window_appends_a_board_window_in_the_repo_root() {
        let tmux = crate::work::tmux::FakeTmuxOps::new()
            .with_current_session_name(Ok(Some("monitoring".to_string())));
        let message = open_board_window(
            &tmux,
            std::path::Path::new("/repos/alpha"),
            std::path::Path::new("/bin/tm"),
        );
        assert_eq!(message, "opened tm board for /repos/alpha");
        assert!(
            tmux.calls()
                .contains(&crate::work::tmux::TmuxCall::NewWindowWithCommand {
                    name: "monitoring".to_string(),
                    window_name: "board-alpha".to_string(),
                    dir: "/repos/alpha".to_string(),
                    env: Vec::new(),
                    command: "'/bin/tm' board".to_string(),
                })
        );
    }

    #[test]
    fn execute_watch_load_system_reports_lanes_budget_and_slots() {
        use crate::runs::footprint::GIB;
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&start_params("GH-1")).unwrap();
        let deps = WatchDeps {
            memory: crate::config::MemoryConfig {
                budget_bytes: Some(8 * GIB),
                default_lane_estimate_bytes: 2 * GIB,
                admission_wait_mins: 60,
            },
            build_slots: Some(3),
            build_slot_lock_dir: dir.path().join("locks"),
            agent_env: std::collections::BTreeMap::new(),
            ..watch_deps(store)
        };

        let msgs = execute_watch(&deps, Cmd::LoadSystem);
        match msgs.as_slice() {
            [Msg::SystemLoaded(header)] => {
                assert_eq!(header.lanes, 1);
                assert_eq!(
                    header.budget,
                    Some(crate::runs::system::BudgetUse {
                        committed_bytes: 2 * GIB,
                        budget_bytes: 8 * GIB,
                    })
                );
                assert_eq!(
                    header.build_slots,
                    Some(crate::runs::system::SlotUse {
                        in_use: 0,
                        total: 3
                    })
                );
                assert!(header.host_cores >= 1);
            }
            other => panic!("expected SystemLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_system_leaves_off_settings_off() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let deps = WatchDeps {
            build_slots: Some(0),
            ..watch_deps(store)
        };

        match execute_watch(&deps, Cmd::LoadSystem).as_slice() {
            [Msg::SystemLoaded(header)] => {
                assert_eq!(header.lanes, 0);
                assert_eq!(header.budget, None);
                assert_eq!(header.build_slots, None);
            }
            other => panic!("expected SystemLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_run_detail_for_existing_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.add_event(run_id, "tool_use", None).unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRunDetail { run_id });
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => {
                assert_eq!(detail.id, run_id);
                assert_eq!(detail.ticket, "PROJ-1");
                assert_eq!(detail.events.len(), 1);
                assert_eq!(detail.events[0].kind, "tool_use");
            }
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    /// One canned `thatch` stdout serving both the roster lookup and the
    /// tail snapshots: each parser skips the other's lines.
    const CHAT_STDOUT: &str = concat!(
        r#"{"name":"lane-00007","session_id":"mcp_x","host_kind":"mcp","project":"a/b","topic":null,"status":"idle","last_seen":"2026-11-19T10:00:00Z","unread":0,"host_id":"sess-1"}"#,
        "\n",
        r#"{"event":"sent","at":"2026-11-19T10:00:00Z","id":1,"from":"lane-00007","from_topic":null,"to":"coord","to_topic":null,"broadcast":false,"body":"which base?"}"#,
        "\n",
    );

    #[test]
    fn execute_watch_load_run_detail_includes_the_runs_thatch_chat() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.update_session_id(run_id, "sess-1").unwrap();
        let mut deps = watch_deps(store);
        deps.thatch = Box::new(crate::work::thatch_chat::FakeThatchRunner::returning(
            CHAT_STDOUT,
        ));

        let msgs = execute_watch(&deps, Cmd::LoadRunDetail { run_id });
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => {
                let chat = detail.chat.as_ref().expect("chat section");
                assert_eq!(chat.name, "lane-00007");
                assert_eq!(chat.messages.len(), 1);
                assert_eq!(chat.messages[0].body, "which base?");
            }
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_run_detail_has_no_chat_without_thatch() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.update_session_id(run_id, "sess-1").unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRunDetail { run_id });
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => assert_eq!(detail.chat, None),
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_run_detail_populates_tool_counts() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .add_event(run_id, "tool", Some(r#"{"tool":"Bash"}"#))
            .unwrap();
        store
            .add_event(run_id, "tool", Some(r#"{"tool":"Bash"}"#))
            .unwrap();
        store
            .add_event(run_id, "tool", Some(r#"{"tool":"Edit"}"#))
            .unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRunDetail { run_id });
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => {
                assert_eq!(
                    detail.tool_counts,
                    vec![("Bash".to_string(), 2), ("Edit".to_string(), 1)]
                );
            }
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_run_detail_prefers_authoritative_model_usage() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .add_event(
                run_id,
                "usage",
                Some(r#"{"models":{"claude-fable-5":{"outputTokens":1}}}"#),
            )
            .unwrap();
        store
            .finish_run(
                run_id,
                &crate::runs::FinishRun {
                    status: crate::runs::RunStatus::Done,
                    model_usage: Some(
                        r#"{"claude-fable-5":{"outputTokens":58564,"costUSD":12.996}}"#.to_string(),
                    ),
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRunDetail { run_id });
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => {
                let usage = detail.model_usage.as_ref().expect("expected model usage");
                assert_eq!(usage.label, "Model usage");
                assert!(usage.lines.iter().any(|l| l.contains("$13.00")));
            }
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_run_detail_falls_back_to_live_usage_while_running() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .add_event(
                run_id,
                "usage",
                Some(r#"{"models":{"claude-fable-5":{"outputTokens":58564}}}"#),
            )
            .unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRunDetail { run_id });
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => {
                let usage = detail.model_usage.as_ref().expect("expected model usage");
                assert_eq!(usage.label, "Model usage (live)");
                assert!(usage.lines.iter().any(|l| l.contains("out 58.6k")));
            }
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_run_detail_with_no_usage_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRunDetail { run_id });
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => {
                assert!(detail.model_usage.is_none());
            }
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_run_detail_populates_agent_usage() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .add_event(
                run_id,
                "agent_usage",
                Some(
                    r#"{"agentType":"elixir-implementer","description":"Implement thing",
                    "model":"claude-sonnet-5","outputTokens":1143,"inputTokens":2,
                    "cacheReadInputTokens":87519,"cacheCreationInputTokens":3012,
                    "totalToolUseCount":38,"durationMs":193659}"#,
                ),
            )
            .unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRunDetail { run_id });
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => {
                assert_eq!(detail.agent_usage.len(), 1);
                assert!(detail.agent_usage[0].contains("elixir-implementer"));
            }
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_run_detail_with_no_agent_usage_events_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRunDetail { run_id });
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => {
                assert!(detail.agent_usage.is_empty());
            }
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    #[test]
    fn execute_watch_load_run_detail_for_missing_id_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::LoadRunDetail { run_id: 999 });
        match msgs.as_slice() {
            [Msg::RunDetailFailed(_)] => {}
            other => panic!("expected RunDetailFailed, got {other:?}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn execute_watch_reap_runs_samples_the_footprint_of_live_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&crate::runs::StartRun {
                pid: Some(std::process::id()),
                ..start_params("PROJ-1")
            })
            .unwrap();
        let deps = watch_deps(store);

        execute_watch(&deps, Cmd::ReapRuns);

        let run = deps.store.run_by_id(run_id).unwrap().unwrap();
        assert!(run.mem_peak_bytes.is_some_and(|b| b > 0));
    }

    /// GitHub issue #64: `tm runs watch`'s periodic reap also hibernates.
    #[test]
    fn execute_watch_reap_runs_hibernates_an_idle_interactive_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&crate::runs::StartRun {
                pid: Some(std::process::id()),
                ..start_params("PROJ-1")
            })
            .unwrap();
        store.update_session_id(run_id, "sess-1").unwrap();
        store.update_tmux_session(run_id, "tm-proj-proj-1").unwrap();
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
        store.backdate_heartbeat_for_tests(run_id, 200);
        let mut deps = watch_deps(store);
        deps.idle_hibernate_mins = 120;

        execute_watch(&deps, Cmd::ReapRuns);

        assert_eq!(
            deps.store.run_by_id(run_id).unwrap().unwrap().status,
            crate::runs::RunStatus::Hibernated
        );
    }

    #[test]
    fn execute_watch_reap_runs_on_empty_store_reaps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let msgs = execute_watch(&watch_deps(store), Cmd::ReapRuns);
        assert_eq!(msgs, vec![Msg::RunsReaped(0)]);
    }

    // --- live_action_tickets ---

    fn window(session: &str, name: &str, dead: bool) -> crate::work::tmux::TmuxWindow {
        crate::work::tmux::TmuxWindow {
            session: session.to_string(),
            name: name.to_string(),
            dead,
        }
    }

    #[test]
    fn live_action_tickets_maps_the_owning_session_back_to_its_ticket_key() {
        let windows = vec![window("tm-proj-proj-1", "audit", false)];
        assert_eq!(
            live_action_tickets(&windows, &ticket_session_prefix("proj"), AUDIT_WINDOW_NAME),
            HashSet::from(["PROJ-1".to_string()])
        );
    }

    #[test]
    fn live_action_tickets_ignores_dead_windows() {
        // A window whose pane exited (`remain-on-exit`) is aftermath, not a
        // running action.
        let windows = vec![window("tm-proj-proj-1", "audit", true)];
        assert!(
            live_action_tickets(&windows, &ticket_session_prefix("proj"), AUDIT_WINDOW_NAME)
                .is_empty()
        );
    }

    #[test]
    fn live_action_tickets_ignores_other_windows_in_the_same_session() {
        // The whole point of window-name liveness: a ticket's session can be
        // up with only unrelated windows in it.
        let windows = vec![
            window("tm-proj-proj-1", "shell", false),
            window("tm-proj-proj-1", "fix", false),
        ];
        assert!(
            live_action_tickets(&windows, &ticket_session_prefix("proj"), AUDIT_WINDOW_NAME)
                .is_empty()
        );
    }

    #[test]
    fn live_action_tickets_ignores_sessions_without_the_prefix() {
        let windows = vec![window("axiom-lane", "audit", false)];
        assert!(
            live_action_tickets(&windows, &ticket_session_prefix("proj"), AUDIT_WINDOW_NAME)
                .is_empty()
        );
    }

    #[test]
    fn live_action_tickets_does_not_cross_match_the_other_action_kind() {
        let windows = vec![
            window("tm-proj-proj-1", AUDIT_WINDOW_NAME, false),
            window("tm-proj-proj-2", CLEANUP_WINDOW_NAME, false),
        ];
        assert_eq!(
            live_action_tickets(&windows, &ticket_session_prefix("proj"), AUDIT_WINDOW_NAME),
            HashSet::from(["PROJ-1".to_string()])
        );
        assert_eq!(
            live_action_tickets(
                &windows,
                &ticket_session_prefix("proj"),
                CLEANUP_WINDOW_NAME
            ),
            HashSet::from(["PROJ-2".to_string()])
        );
    }

    // --- Cmd::LoadAuditStatus / load_audit_status ---

    fn audit_start_params(ticket: &str) -> crate::runs::StartRun {
        crate::runs::StartRun {
            kind: "audit".to_string(),
            lane: "audit".to_string(),
            ..start_params(ticket)
        }
    }

    #[test]
    fn load_audit_status_with_no_store_yields_empty_map() {
        let mut deps = deps();
        deps.store = None;
        let msgs = load_audit_status(&deps);
        assert_eq!(msgs, vec![Msg::AuditStatusLoaded(HashMap::new())]);
    }

    #[test]
    fn load_audit_status_marks_running_audit_with_matching_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&audit_start_params("PROJ-1")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new().with_list_windows(Ok(vec![
                crate::work::tmux::TmuxWindow {
                    session: "tm-proj-proj-1".to_string(),
                    name: "audit".to_string(),
                    dead: false,
                },
            ])),
        );

        let msgs = load_audit_status(&deps);
        match msgs.as_slice() {
            [Msg::AuditStatusLoaded(status)] => {
                let entry = status.get("PROJ-1").expect("PROJ-1 should have an entry");
                assert_eq!(entry.indicator, crate::tui::app::AuditIndicator::Running);
                assert!(entry.window_live);
            }
            other => panic!("expected AuditStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_audit_status_marks_starting_when_session_exists_with_no_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new().with_list_windows(Ok(vec![
                crate::work::tmux::TmuxWindow {
                    session: "tm-proj-proj-2".to_string(),
                    name: "audit".to_string(),
                    dead: false,
                },
            ])),
        );

        let msgs = load_audit_status(&deps);
        match msgs.as_slice() {
            [Msg::AuditStatusLoaded(status)] => {
                let entry = status.get("PROJ-2").expect("PROJ-2 should have an entry");
                assert_eq!(entry.indicator, crate::tui::app::AuditIndicator::Starting);
                assert!(entry.window_live);
            }
            other => panic!("expected AuditStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_audit_status_omits_finished_run_with_no_live_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&audit_start_params("PROJ-3")).unwrap();
        store
            .finish_run(
                run_id,
                &crate::runs::FinishRun {
                    status: crate::runs::RunStatus::Done,
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        // No live `audit` window: `FakeTmuxOps::new()`'s default
        // `list_windows` is `Ok(vec![])`.

        let msgs = load_audit_status(&deps);
        assert_eq!(msgs, vec![Msg::AuditStatusLoaded(HashMap::new())]);
    }

    // --- Cmd::LoadTicketRunDetail / load_ticket_run_detail ---

    #[test]
    fn load_ticket_run_detail_with_no_store_reports_unavailable() {
        let mut deps = deps();
        deps.store = None;
        let msgs = load_ticket_run_detail(&deps, "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::RunDetailFailed("run database unavailable".to_string())]
        );
    }

    #[test]
    fn load_ticket_run_detail_with_no_runs_reports_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_ticket_run_detail(&deps, "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::RunDetailFailed("no runs for PROJ-1".to_string())]
        );
    }

    #[test]
    fn load_ticket_run_detail_picks_the_latest_of_several_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&start_params("PROJ-1")).unwrap();
        let latest_id = store.start_run(&start_params("PROJ-1")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_ticket_run_detail(&deps, "PROJ-1");
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => assert_eq!(detail.id, latest_id),
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_ticket_run_detail_is_kind_agnostic() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&audit_start_params("PROJ-1")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_ticket_run_detail(&deps, "PROJ-1");
        match msgs.as_slice() {
            [Msg::RunDetailLoaded(detail)] => assert_eq!(detail.kind, "audit"),
            other => panic!("expected RunDetailLoaded, got {other:?}"),
        }
    }

    // --- Cmd::LaunchWalkthrough / launch_walkthrough_cmd (GitHub issue #210) ---

    #[test]
    fn launch_walkthrough_cmd_with_no_store_reports_unavailable() {
        let mut deps = deps();
        deps.store = None;
        assert_eq!(
            launch_walkthrough_cmd(&deps, "PROJ-1"),
            vec![Msg::WalkthroughActionResult(
                "runs db unavailable".to_string()
            )]
        );
    }

    #[test]
    fn launch_walkthrough_cmd_without_a_lane_run_reports_why() {
        let dir = tempfile::tempdir().unwrap();
        let mut deps = deps();
        deps.store = Some(crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap());
        assert_eq!(
            launch_walkthrough_cmd(&deps, "PROJ-1"),
            vec![Msg::WalkthroughActionResult(
                "no lane run for PROJ-1 -- press w first".to_string()
            )]
        );
    }

    #[test]
    fn launch_walkthrough_cmd_success_reports_launched_message() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = deps();
        let id = store
            .start_run(&crate::runs::StartRun {
                scope: deps.backend_identity.scope(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: worktree.path().to_string_lossy().into_owned(),
                branch: Some("proj-1".to_string()),
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                id,
                &crate::runs::FinishRun {
                    status: crate::runs::RunStatus::Done,
                    pr_url: Some("https://github.com/a/b/pull/7".to_string()),
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();
        deps.store = Some(store);

        assert_eq!(
            launch_walkthrough_cmd(&deps, "PROJ-1"),
            vec![Msg::WalkthroughActionResult(
                "launched walkthrough for PROJ-1 -- press s to attach".to_string()
            )]
        );
    }

    #[test]
    fn launch_walkthrough_cmd_already_running_reports_attach_hint() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = deps();
        let id = store
            .start_run(&crate::runs::StartRun {
                scope: deps.backend_identity.scope(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: worktree.path().to_string_lossy().into_owned(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                id,
                &crate::runs::FinishRun {
                    status: crate::runs::RunStatus::Done,
                    pr_url: Some("https://github.com/a/b/pull/7".to_string()),
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();
        deps.store = Some(store);
        deps.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new().with_list_windows(Ok(vec![
                crate::work::tmux::TmuxWindow {
                    session: "tm-proj-proj-1".to_string(),
                    name: "walkthrough".to_string(),
                    dead: false,
                },
            ])),
        );

        assert_eq!(
            launch_walkthrough_cmd(&deps, "PROJ-1"),
            vec![Msg::WalkthroughActionResult(
                "walkthrough already running (tm-proj-proj-1:walkthrough) -- press s to attach"
                    .to_string()
            )]
        );
    }

    // --- Cmd::LaunchAudit / launch_audit_cmd ---

    #[test]
    fn launch_audit_cmd_with_no_store_reports_unavailable() {
        let mut deps = deps();
        deps.store = None;
        let msgs = launch_audit_cmd(&deps, "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::AuditActionResult("runs db unavailable".to_string())]
        );
    }

    #[test]
    fn launch_audit_cmd_success_reports_launched_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.audit = crate::config::AuditConfig {
            dir: Some("/repo/axiom".to_string()),
            prompt: None,
            prompt_file: None,
            model: None,
        };

        let msgs = launch_audit_cmd(&deps, "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::AuditActionResult(
                "launched audit for PROJ-1 in [work.audit].dir (no lane is configured for this \
                 repo) -- press a to attach"
                    .to_string()
            )]
        );
    }

    /// GitHub issue #252: with a lane to resolve, the audit runs in the
    /// ticket's worktree and the status line has no fallback note.
    #[test]
    fn launch_audit_cmd_in_the_lane_worktree_reports_plain_launch() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.audit = crate::config::AuditConfig {
            dir: Some("/repo/axiom".to_string()),
            prompt: None,
            prompt_file: None,
            model: None,
        };
        deps.worktree_root = dir.path().join("Worktrees");
        deps.audit_lanes = vec![(
            "axiom".to_string(),
            crate::config::LaneConfig {
                repo: "/repo/axiom".to_string(),
                prompt_file: None,
                base_branch: Some("main".to_string()),
                model: None,
                max_turns: None,
                permission_mode: None,
                subagent: None,
            },
        )];

        let msgs = launch_audit_cmd(&deps, "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::AuditActionResult(
                "launched audit for PROJ-1 -- press a to attach".to_string()
            )]
        );
    }

    #[test]
    fn launch_audit_cmd_success_with_fallback_notes_backend_mismatch() {
        // GitHub issue #5 phase 2: `deps.audit_dir_fallback` is set by
        // `main.rs` when the configured audit dir was already redirected to
        // the current repo for a backend mismatch; the launch message
        // should say so rather than the plain "launched audit" text.
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.audit = crate::config::AuditConfig {
            dir: Some("/repo/tskmstr".to_string()),
            prompt: None,
            prompt_file: None,
            model: None,
        };
        deps.audit_dir_fallback = true;

        let msgs = launch_audit_cmd(&deps, "PROJ-1");
        match msgs.as_slice() {
            [Msg::AuditActionResult(message)] => {
                assert!(
                    message.contains("backend-incompatible"),
                    "expected a backend-mismatch note, got: {message}"
                );
            }
            other => panic!("expected AuditActionResult, got {other:?}"),
        }
    }

    #[test]
    fn launch_audit_cmd_not_configured_surfaces_error_text() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        // `deps.audit` defaults to `AuditConfig::default()`: no `dir` set.

        let msgs = launch_audit_cmd(&deps, "PROJ-1");
        match msgs.as_slice() {
            [Msg::AuditActionResult(message)] => {
                assert!(message.contains("[work.audit].dir"));
            }
            other => panic!("expected AuditActionResult, got {other:?}"),
        }
    }

    #[test]
    fn launch_audit_cmd_already_running_reports_attach_hint() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.audit = crate::config::AuditConfig {
            dir: Some("/repo/axiom".to_string()),
            prompt: None,
            prompt_file: None,
            model: None,
        };
        deps.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new().with_list_windows(Ok(vec![window(
                "tm-proj-proj-1",
                AUDIT_WINDOW_NAME,
                false,
            )])),
        );

        let msgs = launch_audit_cmd(&deps, "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::AuditActionResult(
                "audit already running (tm-proj-proj-1:audit) -- press a to attach".to_string()
            )]
        );
    }

    // --- Cmd::EnsureManualSession routing (run_cmds intercepts it before `execute`) ---

    /// GitHub issue #14: with no `[work.manual]` configured, `m` reports the
    /// gate on the status line and never touches the terminal or tmux.
    #[test]
    fn run_cmds_manual_session_not_configured_surfaces_error_text() {
        let d = deps();
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::EnsureManualSession {
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert!(
            app.status_line.contains("[work.manual]"),
            "status line should point at the missing config section: {}",
            app.status_line
        );
    }

    /// GitHub issue #14: a configured `m` press ensures the layout windows
    /// and ends attached, reporting the attach outcome like every other
    /// attach key.
    #[test]
    fn run_cmds_manual_session_creates_layout_and_attaches() {
        let mut d = deps();
        d.manual = crate::config::ManualConfig {
            dir: Some("/work/dir".to_string()),
            windows: vec![
                crate::config::ManualWindow {
                    name: "code".to_string(),
                    command: Some("nvim".to_string()),
                },
                crate::config::ManualWindow {
                    name: "fish".to_string(),
                    command: None,
                },
            ],
        };
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::EnsureManualSession {
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        // "detached from" proves the ensure step succeeded AND the attach
        // ran against the ticket's session; window-creation details are
        // covered by `crate::work::manual`'s own tests.
        assert_eq!(app.status_line, "detached from tm-proj-proj-1");
    }

    // --- Cmd::AttachSession routing (run_cmds intercepts it before `execute`) ---

    #[test]
    fn run_cmds_intercepts_audit_attach_and_reports_status_line() {
        let d = deps();
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::AttachSession {
                session_name: "tm-proj-proj-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(app.status_line, "detached from tm-proj-proj-1");
    }

    /// Phase 5's board attach reuses `attach_session`'s suspend/restore dance
    /// exactly, so it routes through `run_cmds` the same way and reports the
    /// same shape of status line.
    #[test]
    fn run_cmds_intercepts_attach_session_and_reports_status_line() {
        let d = deps();
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::AttachSession {
                session_name: "tm-proj-proj-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(app.status_line, "detached from tm-proj-proj-1");
    }

    /// GitHub issue #64: every board attach (`a`, `b`, `s`) wakes the
    /// session's hibernated runs first.
    #[test]
    fn run_cmds_attach_session_wakes_hibernated_runs_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.update_session_id(run_id, "sess-1").unwrap();
        store.update_tmux_session(run_id, "tm-proj-proj-1").unwrap();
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
        let mut d = deps();
        d.store = Some(store);
        d.home = dir.path().to_path_buf();
        let mut terminal = test_terminal();

        let app = run_cmds_test(
            App::new(),
            vec![Cmd::AttachSession {
                session_name: "tm-proj-proj-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut Vec::new(),
        );

        assert_eq!(
            app.status_line,
            "resumed hibernated run in tm-proj-proj-1:work; detached from tm-proj-proj-1"
        );
    }

    /// From inside tmux, attach runs `switch-client` and returns immediately
    /// while the user is now looking at the target session -- the status
    /// line must not claim they detached (issue #6).
    #[test]
    fn run_cmds_attach_reports_switch_wording_when_client_switched() {
        let mut d = deps();
        d.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new()
                .with_attach_outcome(crate::work::tmux::AttachOutcome::Switched),
        );
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::AttachSession {
                session_name: "tm-proj-proj-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(app.status_line, "switched client to tm-proj-proj-1");
    }

    // --- Cmd::LaunchCreate routing (run_cmds intercepts it before `execute`,
    //     issue #15) ---

    /// A `deps` whose `[work.create]` is configured and whose tmux fake
    /// reports `windows` (each `(session, window, dead)`).
    fn create_deps(windows: &[(&str, &str, bool)]) -> TuiDeps {
        let mut d = deps();
        d.create = crate::config::CreateConfig {
            dir: Some("/repo/axiom".to_string()),
            prompt: None,
            prompt_file: None,
            model: None,
        };
        d.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new().with_list_windows(Ok(windows
                .iter()
                .map(|(session, name, dead)| crate::work::tmux::TmuxWindow {
                    session: (*session).to_string(),
                    name: (*name).to_string(),
                    dead: *dead,
                })
                .collect())),
        );
        d
    }

    #[test]
    fn run_cmds_launch_create_unconfigured_reports_status_line_without_attaching() {
        // `deps()` leaves `create.dir` unset; the status line must be the
        // NotConfigured message, not an attach outcome.
        let d = deps();
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchCreate],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(
            app.status_line,
            "ticket creation is not configured; set [work.create].dir"
        );
    }

    #[test]
    fn run_cmds_launch_create_launches_then_attaches_immediately() {
        // The launch/attach tmux call sequence itself is pinned by
        // `crate::work::create`'s unit tests; this covers the routing: one
        // `Cmd` ends in `attach_session`'s message, with no second keypress.
        let d = create_deps(&[]);
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchCreate],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(app.status_line, "detached from tm-proj-create");
    }

    #[test]
    fn run_cmds_launch_create_attaches_to_a_live_create_session_instead_of_erroring() {
        // With the create window already live, `launch_create` reports
        // AlreadyRunning -- which must read as "attach to the draft", never
        // surface as an error message (issue #15's deliberate re-entry).
        let d = create_deps(&[("tm-proj-create", "create", false)]);
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchCreate],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(app.status_line, "detached from tm-proj-create");
    }

    #[test]
    fn run_cmds_launch_create_notes_the_dir_fallback_in_the_status_line() {
        let mut d = create_deps(&[]);
        d.create_dir_fallback = true;
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchCreate],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(
            app.status_line,
            "detached from tm-proj-create (create session ran in the current repo; configured \
             create dir is backend-incompatible)"
        );
    }

    // --- Cmd::LaunchLaneRun routing (run_cmds intercepts it before `execute`) ---

    #[test]
    fn run_cmds_launch_lane_run_success_registers_pending_launch() {
        let d = deps();
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchLaneRun {
                lane: "backend".to_string(),
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].key, "PROJ-1");
        // No result has been fed through `update` yet -- the launcher's
        // fake handle hasn't been polled -- so `app` is untouched.
        assert_eq!(app.status_line, "");
    }

    #[test]
    fn run_cmds_launch_lane_run_spawn_failure_feeds_immediate_launch_result() {
        let mut d = deps();
        d.launcher = Box::new(
            crate::tui::launcher::FakeLaneLauncher::new().with_spawn_error("no such lane"),
        );
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchLaneRun {
                lane: "bogus".to_string(),
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert!(launches.is_empty());
        assert_eq!(
            app.status_line,
            "lane run launch failed for PROJ-1: no such lane"
        );
    }

    /// A [`LaneLauncher`] that records the argv it was handed into a shared
    /// buffer the test can inspect after [`run_cmds`] has consumed
    /// [`TuiDeps`]'s boxed launcher. [`crate::tui::launcher::FakeLaneLauncher`]
    /// records the same thing but is moved into the box, so its `calls()` is
    /// no longer reachable from the test.
    struct RecordingLauncher(std::rc::Rc<std::cell::RefCell<Vec<Vec<String>>>>);

    impl crate::tui::launcher::LaneLauncher for RecordingLauncher {
        fn spawn_in(
            &self,
            argv: &[String],
            _cwd: Option<&std::path::Path>,
        ) -> Result<Box<dyn crate::tui::launcher::LaunchHandle>, String> {
            self.0.borrow_mut().push(argv.to_vec());
            crate::tui::launcher::FakeLaneLauncher::new()
                .with_finish_sequence(vec![None])
                .spawn(argv)
        }
    }

    #[test]
    fn run_cmds_launch_lane_run_spawns_work_run_argv() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut d = deps();
        d.launcher = Box::new(RecordingLauncher(calls.clone()));
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        run_cmds_test(
            App::new(),
            vec![Cmd::LaunchLaneRun {
                lane: "backend".to_string(),
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(
            calls.borrow().clone(),
            vec![vec![
                "work".to_string(),
                "run".to_string(),
                "backend".to_string(),
                "PROJ-1".to_string(),
            ]]
        );
    }

    // --- Cmd::LaunchBotWatch routing (run_cmds intercepts it too) ---

    #[test]
    fn run_cmds_launch_bot_watch_spawns_pr_watch_argv() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut d = deps();
        d.launcher = Box::new(RecordingLauncher(calls.clone()));
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        run_cmds_test(
            App::new(),
            vec![Cmd::LaunchBotWatch {
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(
            calls.borrow().clone(),
            vec![vec![
                "pr".to_string(),
                "watch".to_string(),
                "PROJ-1".to_string(),
            ]]
        );
        assert_eq!(launches.len(), 1);
    }

    #[test]
    fn run_cmds_launch_bot_watch_spawn_failure_feeds_immediate_launch_result() {
        let mut d = deps();
        d.launcher =
            Box::new(crate::tui::launcher::FakeLaneLauncher::new().with_spawn_error("boom"));
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchBotWatch {
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert!(launches.is_empty());
        assert_eq!(app.status_line, "PR watch failed for PROJ-1: boom");
    }

    #[test]
    fn poll_pending_launches_reports_a_bot_watch_entry_as_bot_watch_result() {
        let launcher =
            crate::tui::launcher::FakeLaneLauncher::new().with_finish_sequence(vec![Some(Ok(()))]);
        let handle = launcher.spawn(&bot_watch_argv("PROJ-1")).unwrap();
        let mut launches = vec![PendingLaunch {
            key: "PROJ-1".to_string(),
            kind: PendingLaunchKind::BotWatch,
            handle,
        }];
        let msgs = poll_pending_launches(&mut launches);
        assert_eq!(
            msgs,
            vec![Msg::BotWatchLaunchResult {
                key: "PROJ-1".to_string(),
                result: Ok(()),
            }]
        );
        assert!(launches.is_empty());
    }

    // --- Cmd::LaunchReviewFix routing (run_cmds intercepts it too) ---

    #[test]
    fn run_cmds_launch_review_fix_spawns_review_fix_argv() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut d = deps();
        d.launcher = Box::new(RecordingLauncher(calls.clone()));
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        run_cmds_test(
            App::new(),
            vec![Cmd::LaunchReviewFix {
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(
            calls.borrow().clone(),
            vec![vec![
                "review".to_string(),
                "fix".to_string(),
                "PROJ-1".to_string(),
            ]]
        );
        assert_eq!(launches.len(), 1);
    }

    #[test]
    fn run_cmds_launch_review_fix_success_registers_pending_launch() {
        let d = deps();
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchReviewFix {
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].key, "PROJ-1");
        assert_eq!(app.status_line, "");
    }

    #[test]
    fn run_cmds_launch_review_fix_spawn_failure_feeds_immediate_launch_result() {
        let mut d = deps();
        d.launcher = Box::new(
            crate::tui::launcher::FakeLaneLauncher::new().with_spawn_error("current_exe failed"),
        );
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchReviewFix {
                key: "PROJ-1".to_string(),
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert!(launches.is_empty());
        assert_eq!(
            app.status_line,
            "fix pass for PROJ-1 failed: current_exe failed"
        );
    }

    #[test]
    fn poll_pending_launches_reports_a_review_fix_entry_as_review_fix_result() {
        let launcher = crate::tui::launcher::FakeLaneLauncher::new()
            .with_finish_sequence(vec![Some(Err("no comments captured".to_string()))]);
        let handle = launcher.spawn(&review_fix_argv("PROJ-1")).unwrap();
        let mut launches = vec![PendingLaunch {
            key: "PROJ-1".to_string(),
            kind: PendingLaunchKind::ReviewFix,
            handle,
        }];
        let msgs = poll_pending_launches(&mut launches);
        assert_eq!(
            msgs,
            vec![Msg::ReviewFixLaunchResult {
                key: "PROJ-1".to_string(),
                result: Err("no comments captured".to_string()),
            }]
        );
        assert!(launches.is_empty());
    }

    // --- Cmd::LaunchMerge routing (run_cmds intercepts it too, GitHub issue #61) ---

    #[test]
    fn run_cmds_launch_merge_spawns_merge_argv() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut d = deps();
        d.launcher = Box::new(RecordingLauncher(calls.clone()));
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        run_cmds_test(
            App::new(),
            vec![Cmd::LaunchMerge {
                keys: vec!["PROJ-1".to_string()],
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(
            calls.borrow().clone(),
            vec![vec![
                "merge".to_string(),
                "--no-parents".to_string(),
                "PROJ-1".to_string()
            ]]
        );
        assert_eq!(launches.len(), 1);
    }

    #[test]
    fn run_cmds_launch_merge_spawns_one_child_with_every_batch_key() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut d = deps();
        d.launcher = Box::new(RecordingLauncher(calls.clone()));
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        run_cmds_test(
            App::new(),
            vec![Cmd::LaunchMerge {
                keys: vec!["PROJ-1".to_string(), "PROJ-2".to_string()],
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(
            calls.borrow().clone(),
            vec![vec![
                "merge".to_string(),
                "--no-parents".to_string(),
                "PROJ-1".to_string(),
                "PROJ-2".to_string()
            ]]
        );
        assert_eq!(launches.len(), 1);
    }

    #[test]
    fn poll_pending_launches_reports_a_batch_merge_with_every_key() {
        let keys = vec!["PROJ-1".to_string(), "PROJ-2".to_string()];
        let launcher =
            crate::tui::launcher::FakeLaneLauncher::new().with_finish_sequence(vec![Some(Ok(()))]);
        let handle = launcher.spawn(&merge_argv(&keys)).unwrap();
        let mut launches = vec![PendingLaunch {
            key: "PROJ-1 PROJ-2".to_string(),
            kind: PendingLaunchKind::Merge { keys: keys.clone() },
            handle,
        }];
        let msgs = poll_pending_launches(&mut launches);
        assert_eq!(
            msgs,
            vec![Msg::MergePrResult {
                keys,
                merged: true,
                message: "merged PROJ-1, PROJ-2 via tm merge".to_string(),
            }]
        );
    }

    #[test]
    fn run_cmds_launch_merge_success_registers_pending_launch() {
        let d = deps();
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchMerge {
                keys: vec!["PROJ-1".to_string()],
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].key, "PROJ-1");
        assert_eq!(app.status_line, "");
    }

    #[test]
    fn run_cmds_launch_merge_spawn_failure_feeds_immediate_launch_result() {
        let mut d = deps();
        d.launcher = Box::new(
            crate::tui::launcher::FakeLaneLauncher::new().with_spawn_error("current_exe failed"),
        );
        let mut terminal = test_terminal();
        let mut launches = Vec::new();
        let app = run_cmds_test(
            App::new(),
            vec![Cmd::LaunchMerge {
                keys: vec!["PROJ-1".to_string()],
            }],
            &d,
            &mut terminal,
            &mut launches,
        );
        assert!(launches.is_empty());
        assert_eq!(app.status_line, "current_exe failed");
    }

    #[test]
    fn poll_pending_launches_reports_a_successful_merge_entry_as_merged() {
        let launcher =
            crate::tui::launcher::FakeLaneLauncher::new().with_finish_sequence(vec![Some(Ok(()))]);
        let handle = launcher
            .spawn(&merge_argv(&["PROJ-1".to_string()]))
            .unwrap();
        let mut launches = vec![PendingLaunch {
            key: "PROJ-1".to_string(),
            kind: PendingLaunchKind::Merge {
                keys: vec!["PROJ-1".to_string()],
            },
            handle,
        }];
        let msgs = poll_pending_launches(&mut launches);
        assert_eq!(
            msgs,
            vec![Msg::MergePrResult {
                keys: vec!["PROJ-1".to_string()],
                merged: true,
                message: "merged PROJ-1 via tm merge".to_string(),
            }]
        );
        assert!(launches.is_empty());
    }

    #[test]
    fn poll_pending_launches_reports_a_failed_merge_entry_with_its_stderr_snippet() {
        let launcher =
            crate::tui::launcher::FakeLaneLauncher::new().with_finish_sequence(vec![Some(Err(
                "conflicts handed back for PROJ-1: resolve in the merge tmux window, then \
                 rerun `tm merge PROJ-1`"
                    .to_string(),
            ))]);
        let handle = launcher
            .spawn(&merge_argv(&["PROJ-1".to_string()]))
            .unwrap();
        let mut launches = vec![PendingLaunch {
            key: "PROJ-1".to_string(),
            kind: PendingLaunchKind::Merge {
                keys: vec!["PROJ-1".to_string()],
            },
            handle,
        }];
        let msgs = poll_pending_launches(&mut launches);
        assert_eq!(
            msgs,
            vec![Msg::MergePrResult {
                keys: vec!["PROJ-1".to_string()],
                merged: false,
                message: "conflicts handed back for PROJ-1: resolve in the merge tmux window, \
                          then rerun `tm merge PROJ-1`"
                    .to_string(),
            }]
        );
        assert!(launches.is_empty());
    }

    // --- resolve_vdiff_worktree (Cmd::ViewDiff's testable resolution logic) ---

    #[test]
    fn vdiff_launches_the_terminal_frontend() {
        assert!(
            VDIFF_ARGS.contains(&"--tui"),
            "the board runs inside a terminal; vdiff must open its TUI, not the GUI"
        );
    }

    /// A flag glued onto the program name (`Command::new("vdiff --tui")`)
    /// makes the whole string the executable to look up, so the launch fails
    /// with `NotFound` and the board reports "vdiff not found on PATH" no
    /// matter how correctly vdiff is installed.
    #[test]
    fn vdiff_program_is_a_bare_executable_name() {
        assert!(
            !VDIFF_PROGRAM.contains(char::is_whitespace),
            "flags belong in VDIFF_ARGS, not the program name: {VDIFF_PROGRAM:?}"
        );
    }

    #[test]
    fn resolve_vdiff_worktree_with_no_store_reports_unavailable() {
        let result = resolve_vdiff_worktree(None, None, "PROJ-1");
        assert_eq!(result, Err("no run store available".to_string()));
    }

    #[test]
    fn resolve_vdiff_worktree_with_no_lane_run_reports_no_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let result = resolve_vdiff_worktree(Some(&store), None, "PROJ-1");
        assert_eq!(result, Err("no lane run for PROJ-1".to_string()));
    }

    #[test]
    fn resolve_vdiff_worktree_ignores_a_non_lane_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let worktree = tempfile::tempdir().unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: worktree.path().to_string_lossy().to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        let result = resolve_vdiff_worktree(Some(&store), None, "PROJ-1");
        assert_eq!(result, Err("no lane run for PROJ-1".to_string()));
    }

    #[test]
    fn resolve_vdiff_worktree_with_a_missing_worktree_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let gone = dir.path().join("gone-worktree");
        store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: gone.to_string_lossy().to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let result = resolve_vdiff_worktree(Some(&store), None, "PROJ-1");
        assert_eq!(
            result,
            Err(format!(
                "worktree {} for PROJ-1 no longer exists",
                gone.display()
            ))
        );
    }

    #[test]
    fn resolve_vdiff_worktree_with_an_existing_worktree_resolves_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let worktree = tempfile::tempdir().unwrap();
        store
            .start_run(&crate::runs::StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: worktree.path().to_string_lossy().to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let result = resolve_vdiff_worktree(Some(&store), None, "PROJ-1");
        assert_eq!(result, Ok(worktree.path().to_path_buf()));
    }

    // --- Cmd::ViewRunLogs / resolve_run_log (GitHub issue #87) ---

    fn start_run_with_log(store: &crate::runs::RunStore, log_path: Option<String>) -> i64 {
        store
            .start_run(&crate::runs::StartRun {
                scope: "github:a/b".to_string(),
                ticket: "GH-2".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path,
            })
            .unwrap()
    }

    #[test]
    fn resolve_run_log_with_an_unknown_run_id_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let result = resolve_run_log(&store, 99, dir.path());
        assert_eq!(result, Err("no run with id 99".to_string()));
    }

    #[test]
    fn resolve_run_log_resolves_the_runs_recorded_log_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let log = dir.path().join("gh-2.log");
        std::fs::write(&log, "hello\n").unwrap();
        let id = start_run_with_log(&store, Some(log.to_string_lossy().to_string()));
        let result = resolve_run_log(&store, id, dir.path());
        assert_eq!(result, Ok((log, "GH-2".to_string())));
    }

    #[test]
    fn resolve_run_log_with_a_missing_log_file_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let log = dir.path().join("gone.log");
        let id = start_run_with_log(&store, Some(log.to_string_lossy().to_string()));
        let result = resolve_run_log(&store, id, dir.path());
        assert_eq!(
            result,
            Err(format!("log file {} does not exist", log.display()))
        );
    }

    // --- Cmd::LaunchCleanup / launch_cleanup_cmd ---

    #[test]
    fn launch_cleanup_cmd_with_no_store_reports_unavailable() {
        let mut deps = deps();
        deps.store = None;
        let msgs = launch_cleanup_cmd(&deps, "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::BotsActionResult("runs db unavailable".to_string())]
        );
    }

    #[test]
    fn launch_cleanup_cmd_success_reports_launched_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.review_watch = crate::config::ReviewWatchConfig {
            dir: Some("/repo/axiom".to_string()),
            ..crate::config::ReviewWatchConfig::default()
        };

        let msgs = launch_cleanup_cmd(&deps, "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::BotsActionResult(
                "launched bugbot cleanup for PROJ-1 -- press b to attach".to_string()
            )]
        );
    }

    #[test]
    fn launch_cleanup_cmd_surfaces_an_admission_refusal_and_a_usage_warning() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let mut deps = deps();
        deps.store = Some(store);
        deps.review_watch = crate::config::ReviewWatchConfig {
            dir: Some("/repo/axiom".to_string()),
            ..crate::config::ReviewWatchConfig::default()
        };
        deps.admission.memory.budget_bytes = Some(1);

        let msgs = launch_cleanup_cmd(&deps, "PROJ-1");
        match msgs.as_slice() {
            [Msg::BotsActionResult(message)] => {
                assert!(
                    message.starts_with("not launching: memory budget exceeded"),
                    "{message}"
                );
            }
            other => panic!("expected BotsActionResult, got {other:?}"),
        }

        deps.admission.memory.budget_bytes = None;
        deps.store
            .as_ref()
            .unwrap()
            .set_agent_exhausted_until("claude", i64::MAX / 2)
            .unwrap();
        let msgs = launch_cleanup_cmd(&deps, "PROJ-1");
        match msgs.as_slice() {
            [Msg::BotsActionResult(message)] => {
                assert!(
                    message.starts_with("launched bugbot cleanup for PROJ-1")
                        && message.contains("usage window exhausted")
                        && message.contains("launching anyway"),
                    "{message}"
                );
            }
            other => panic!("expected BotsActionResult, got {other:?}"),
        }
    }

    #[test]
    fn launch_cleanup_cmd_not_configured_surfaces_error_text() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        // `deps.review_watch` defaults to no `dir`.

        let msgs = launch_cleanup_cmd(&deps, "PROJ-1");
        match msgs.as_slice() {
            [Msg::BotsActionResult(message)] => {
                assert!(message.contains("[work.review_watch].dir"));
            }
            other => panic!("expected BotsActionResult, got {other:?}"),
        }
    }

    #[test]
    fn launch_cleanup_cmd_already_running_reports_attach_hint() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.review_watch = crate::config::ReviewWatchConfig {
            dir: Some("/repo/axiom".to_string()),
            ..crate::config::ReviewWatchConfig::default()
        };
        deps.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new().with_list_windows(Ok(vec![window(
                "tm-proj-proj-1",
                CLEANUP_WINDOW_NAME,
                false,
            )])),
        );

        let msgs = launch_cleanup_cmd(&deps, "PROJ-1");
        assert_eq!(
            msgs,
            vec![Msg::BotsActionResult(
                "bugbot cleanup already running (tm-proj-proj-1:bugbot) -- press b to attach"
                    .to_string()
            )]
        );
    }

    // --- poll_pending_launches ---

    #[test]
    fn poll_pending_launches_leaves_still_running_entries_in_place() {
        let launcher =
            crate::tui::launcher::FakeLaneLauncher::new().with_finish_sequence(vec![None]);
        let handle = launcher.spawn(&lane_run_argv("backend", "PROJ-1")).unwrap();
        let mut launches = vec![PendingLaunch {
            key: "PROJ-1".to_string(),
            kind: PendingLaunchKind::LaneRun,
            handle,
        }];
        let msgs = poll_pending_launches(&mut launches);
        assert!(msgs.is_empty());
        assert_eq!(launches.len(), 1);
    }

    #[test]
    fn poll_pending_launches_removes_and_reports_completed_entries() {
        let launcher =
            crate::tui::launcher::FakeLaneLauncher::new().with_finish_sequence(vec![Some(Ok(()))]);
        let handle = launcher.spawn(&lane_run_argv("backend", "PROJ-1")).unwrap();
        let mut launches = vec![PendingLaunch {
            key: "PROJ-1".to_string(),
            kind: PendingLaunchKind::LaneRun,
            handle,
        }];
        let msgs = poll_pending_launches(&mut launches);
        assert_eq!(
            msgs,
            vec![Msg::LaneRunLaunchResult {
                key: "PROJ-1".to_string(),
                result: Ok(()),
            }]
        );
        assert!(launches.is_empty());
    }

    #[test]
    fn poll_pending_launches_reports_nonzero_exit_as_err() {
        let launcher = crate::tui::launcher::FakeLaneLauncher::new()
            .with_finish_sequence(vec![Some(Err("boom".to_string()))]);
        let handle = launcher.spawn(&lane_run_argv("backend", "PROJ-1")).unwrap();
        let mut launches = vec![PendingLaunch {
            key: "PROJ-1".to_string(),
            kind: PendingLaunchKind::LaneRun,
            handle,
        }];
        let msgs = poll_pending_launches(&mut launches);
        assert_eq!(
            msgs,
            vec![Msg::LaneRunLaunchResult {
                key: "PROJ-1".to_string(),
                result: Err("boom".to_string()),
            }]
        );
        assert!(launches.is_empty());
    }

    // --- Cmd::LoadLaneRunStatus / load_lane_run_status ---

    fn lane_start_params(ticket: &str) -> crate::runs::StartRun {
        crate::runs::StartRun {
            kind: "lane".to_string(),
            ..start_params(ticket)
        }
    }

    #[test]
    fn load_lane_run_status_with_no_store_yields_empty_map() {
        let mut deps = deps();
        deps.store = None;
        let msgs = load_lane_run_status(&deps);
        assert_eq!(msgs, vec![Msg::LaneRunStatusLoaded(HashMap::new())]);
    }

    /// GitHub issue #26's regression case: a run row left `running` whose
    /// tmux session has been killed must not keep blocking the lane guard.
    /// The board's periodic `Cmd::ReapRuns` marks it terminal from the same
    /// tmux snapshot seam the rest of the board uses, so the very next
    /// `Cmd::LoadLaneRunStatus` reports the lane relaunchable.
    #[test]
    fn board_reap_clears_a_lane_run_whose_session_died() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&lane_start_params("PROJ-1")).unwrap();
        store.update_tmux_session(run_id, "tm-proj-proj-1").unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        // deps.tmux is a fresh FakeTmuxOps: it lists no sessions, so the
        // recorded session reads as killed.

        let msgs = execute(&deps, Cmd::ReapRuns);
        assert_eq!(msgs, vec![Msg::RunsReaped(1)]);

        let msgs = execute(&deps, Cmd::LoadLaneRunStatus);
        match msgs.as_slice() {
            [Msg::LaneRunStatusLoaded(status)] => {
                assert_eq!(
                    status.get("PROJ-1"),
                    Some(&crate::tui::app::RunIndicator::Interrupted),
                    "a reaped run must surface as terminal, not Running/Waiting"
                );
            }
            other => panic!("expected LaneRunStatusLoaded, got {other:?}"),
        }
    }

    /// GitHub issue #66: the board's periodic reap is also a footprint
    /// sampling point, so a live run's peak gets recorded while the board is
    /// open. The test process itself stands in for a live lane.
    #[cfg(target_os = "macos")]
    #[test]
    fn board_reap_samples_the_footprint_of_live_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&crate::runs::StartRun {
                pid: Some(std::process::id()),
                ..lane_start_params("PROJ-1")
            })
            .unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        execute(&deps, Cmd::ReapRuns);

        let run = deps
            .store
            .as_ref()
            .unwrap()
            .run_by_id(run_id)
            .unwrap()
            .unwrap();
        assert!(run.mem_peak_bytes.is_some_and(|b| b > 0));
    }

    /// GitHub issue #64: the board's poll also hibernates idle interactive
    /// runs, and the lane badge then reads hibernated rather than running.
    #[test]
    fn board_reap_hibernates_an_idle_interactive_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&crate::runs::StartRun {
                // Our own pid: alive, so the reap half keeps the run.
                pid: Some(std::process::id()),
                ..lane_start_params("PROJ-1")
            })
            .unwrap();
        store.update_session_id(run_id, "sess-1").unwrap();
        store.update_tmux_session(run_id, "tm-proj-proj-1").unwrap();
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
        store.backdate_heartbeat_for_tests(run_id, 200);

        let mut deps = deps();
        deps.store = Some(store);
        deps.idle_hibernate_mins = 120;
        // Never SIGKILL the test process.
        deps.kill_pid = |_| {};

        execute(&deps, Cmd::ReapRuns);

        let msgs = execute(&deps, Cmd::LoadLaneRunStatus);
        match msgs.as_slice() {
            [Msg::LaneRunStatusLoaded(status)] => {
                assert_eq!(
                    status.get("PROJ-1"),
                    Some(&crate::tui::app::RunIndicator::Hibernated)
                );
            }
            other => panic!("expected LaneRunStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn board_reap_without_a_store_is_a_noop() {
        let mut deps = deps();
        deps.store = None;

        let msgs = execute(&deps, Cmd::ReapRuns);

        assert!(msgs.is_empty());
    }

    #[test]
    fn load_lane_run_status_running_maps_to_running() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&lane_start_params("PROJ-1")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_lane_run_status(&deps);
        match msgs.as_slice() {
            [Msg::LaneRunStatusLoaded(status)] => {
                assert_eq!(
                    status.get("PROJ-1"),
                    Some(&crate::tui::app::RunIndicator::Running)
                );
            }
            other => panic!("expected LaneRunStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_lane_run_status_running_and_awaiting_maps_to_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&lane_start_params("PROJ-1")).unwrap();
        store.add_event(run_id, "await", None).unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_lane_run_status(&deps);
        match msgs.as_slice() {
            [Msg::LaneRunStatusLoaded(status)] => {
                assert_eq!(
                    status.get("PROJ-1"),
                    Some(&crate::tui::app::RunIndicator::Waiting)
                );
            }
            other => panic!("expected LaneRunStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_lane_run_status_blocked_maps_to_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&lane_start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                run_id,
                &crate::runs::FinishRun {
                    status: crate::runs::RunStatus::Blocked,
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_lane_run_status(&deps);
        match msgs.as_slice() {
            [Msg::LaneRunStatusLoaded(status)] => {
                assert_eq!(
                    status.get("PROJ-1"),
                    Some(&crate::tui::app::RunIndicator::Blocked { age_secs: 0 })
                );
            }
            other => panic!("expected LaneRunStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_lane_run_status_done_maps_to_done() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&lane_start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                run_id,
                &crate::runs::FinishRun {
                    status: crate::runs::RunStatus::Done,
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_lane_run_status(&deps);
        match msgs.as_slice() {
            [Msg::LaneRunStatusLoaded(status)] => {
                assert_eq!(
                    status.get("PROJ-1"),
                    Some(&crate::tui::app::RunIndicator::Done)
                );
            }
            other => panic!("expected LaneRunStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_lane_run_status_failed_maps_to_failed() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&lane_start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                run_id,
                &crate::runs::FinishRun {
                    status: crate::runs::RunStatus::Failed,
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_lane_run_status(&deps);
        match msgs.as_slice() {
            [Msg::LaneRunStatusLoaded(status)] => {
                assert_eq!(
                    status.get("PROJ-1"),
                    Some(&crate::tui::app::RunIndicator::Failed)
                );
            }
            other => panic!("expected LaneRunStatusLoaded, got {other:?}"),
        }
    }

    // --- Cmd::LoadBotWatchStatus / load_bot_watch_status ---

    fn review_watch_start_params(ticket: &str) -> crate::runs::StartRun {
        crate::runs::StartRun {
            kind: "review-watch".to_string(),
            lane: "review-watch".to_string(),
            ..start_params(ticket)
        }
    }

    fn cleanup_start_params(ticket: &str) -> crate::runs::StartRun {
        crate::runs::StartRun {
            kind: "bugbot-cleanup".to_string(),
            lane: "bugbot-cleanup".to_string(),
            ..start_params(ticket)
        }
    }

    /// Finish `run_id` with `status`, the shorthand every badge-status test
    /// here needs to reach a terminal run row.
    fn finish(store: &crate::runs::RunStore, run_id: i64, status: crate::runs::RunStatus) {
        store
            .finish_run(
                run_id,
                &crate::runs::FinishRun {
                    status,
                    ..crate::runs::FinishRun::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn load_bot_watch_status_with_no_store_yields_empty_map() {
        let mut deps = deps();
        deps.store = None;
        let msgs = load_bot_watch_status(&deps);
        assert_eq!(msgs, vec![Msg::BotWatchStatusLoaded(HashMap::new())]);
    }

    #[test]
    fn load_bot_watch_status_running_maps_to_watching() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store
            .start_run(&review_watch_start_params("PROJ-1"))
            .unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_bot_watch_status(&deps);
        match msgs.as_slice() {
            [Msg::BotWatchStatusLoaded(status)] => {
                assert_eq!(
                    status.get("PROJ-1"),
                    Some(&crate::tui::app::BotWatchIndicator::Watching)
                );
            }
            other => panic!("expected BotWatchStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_bot_watch_status_review_maps_to_ready() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store
            .start_run(&review_watch_start_params("PROJ-1"))
            .unwrap();
        finish(&store, run_id, crate::runs::RunStatus::Review);

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_bot_watch_status(&deps);
        match msgs.as_slice() {
            [Msg::BotWatchStatusLoaded(status)] => {
                assert_eq!(
                    status.get("PROJ-1"),
                    Some(&crate::tui::app::BotWatchIndicator::Ready)
                );
            }
            other => panic!("expected BotWatchStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_bot_watch_status_excludes_other_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&lane_start_params("PROJ-1")).unwrap();
        store.start_run(&cleanup_start_params("PROJ-2")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_bot_watch_status(&deps);
        assert_eq!(msgs, vec![Msg::BotWatchStatusLoaded(HashMap::new())]);
    }

    // --- Cmd::LoadAutoReviewStatus / load_auto_review_status ---

    /// Record a finished `tm review auto` round for `ticket` whose loop ran
    /// as `pid`, with `round` as its `auto_review_round` event detail.
    fn finished_round(store: &crate::runs::RunStore, ticket: &str, pid: u32, round: &str) {
        let run_id = store
            .start_run(&crate::runs::StartRun {
                kind: crate::work::auto_review::AUTO_REVIEW_KIND.to_string(),
                pid: Some(pid),
                ..start_params(ticket)
            })
            .unwrap();
        finish(store, run_id, crate::runs::RunStatus::Done);
        store
            .add_event(run_id, crate::work::auto_review::ROUND_EVENT, Some(round))
            .unwrap();
    }

    /// A pid that's certainly dead: a spawned and already-reaped child.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    /// The single [`Msg::AutoReviewStatusLoaded`] map `msgs` must hold.
    fn auto_review_map(msgs: Vec<Msg>) -> HashMap<String, crate::tui::app::AutoReviewBadge> {
        match msgs.as_slice() {
            [Msg::AutoReviewStatusLoaded(status)] => status.clone(),
            other => panic!("expected AutoReviewStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_auto_review_status_with_no_store_yields_empty_map() {
        let mut deps = deps();
        deps.store = None;
        let msgs = load_auto_review_status(&deps);
        assert_eq!(msgs, vec![Msg::AutoReviewStatusLoaded(HashMap::new())]);
    }

    #[test]
    fn load_auto_review_status_capped_round_needs_you() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        finished_round(&store, "PROJ-1", dead_pid(), "2/3 capped");

        let mut deps = deps();
        deps.store = Some(store);

        let status = auto_review_map(load_auto_review_status(&deps));
        assert_eq!(
            status.get("PROJ-1"),
            Some(&crate::tui::app::AutoReviewBadge {
                indicator: crate::tui::app::AutoReviewIndicator::NeedsYou,
                rounds: Some("2/3".to_string()),
            })
        );
    }

    #[test]
    fn load_auto_review_status_fix_round_with_a_live_loop_is_reviewing() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        finished_round(&store, "PROJ-1", std::process::id(), "1/3 fix");

        let mut deps = deps();
        deps.store = Some(store);

        let status = auto_review_map(load_auto_review_status(&deps));
        assert_eq!(
            status.get("PROJ-1").map(|badge| badge.indicator),
            Some(crate::tui::app::AutoReviewIndicator::Reviewing)
        );
    }

    #[test]
    fn load_auto_review_status_fix_round_with_a_dead_loop_needs_you() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        finished_round(&store, "PROJ-1", dead_pid(), "1/3 fix");

        let mut deps = deps();
        deps.store = Some(store);

        let status = auto_review_map(load_auto_review_status(&deps));
        assert_eq!(
            status.get("PROJ-1").map(|badge| badge.indicator),
            Some(crate::tui::app::AutoReviewIndicator::NeedsYou)
        );
    }

    /// An interactive round (GitHub issue #150): the row's own pid is its
    /// agent's, still alive in the open window, while the loop that owns the
    /// round recorded its pid as an event.
    fn interactive_round(store: &crate::runs::RunStore, agent_pid: u32, loop_pid: u32) {
        let run_id = store
            .start_run(&crate::runs::StartRun {
                kind: crate::work::auto_review::AUTO_REVIEW_KIND.to_string(),
                pid: Some(agent_pid),
                ..start_params("PROJ-1")
            })
            .unwrap();
        store
            .add_event(
                run_id,
                crate::work::auto_review::LOOP_PID_EVENT,
                Some(&loop_pid.to_string()),
            )
            .unwrap();
    }

    #[test]
    fn load_auto_review_status_reads_liveness_from_the_loop_pid_event() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        interactive_round(&store, std::process::id(), dead_pid());

        let mut deps = deps();
        deps.store = Some(store);

        let status = auto_review_map(load_auto_review_status(&deps));
        assert_eq!(
            status.get("PROJ-1").map(|badge| badge.indicator),
            Some(crate::tui::app::AutoReviewIndicator::NeedsYou),
            "a live agent in the window must not read as a live loop"
        );
    }

    #[test]
    fn load_auto_review_status_interactive_round_with_a_live_loop_is_reviewing() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        interactive_round(&store, dead_pid(), std::process::id());

        let mut deps = deps();
        deps.store = Some(store);

        let status = auto_review_map(load_auto_review_status(&deps));
        assert_eq!(
            status.get("PROJ-1").map(|badge| badge.indicator),
            Some(crate::tui::app::AutoReviewIndicator::Reviewing)
        );
    }

    #[test]
    fn load_auto_review_status_excludes_other_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&lane_start_params("PROJ-1")).unwrap();
        store
            .start_run(&review_watch_start_params("PROJ-2"))
            .unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_auto_review_status(&deps);
        assert_eq!(msgs, vec![Msg::AutoReviewStatusLoaded(HashMap::new())]);
    }

    // --- Cmd::LoadCleanupStatus / load_cleanup_status ---

    #[test]
    fn load_cleanup_status_with_no_store_yields_empty_map() {
        let mut deps = deps();
        deps.store = None;
        let msgs = load_cleanup_status(&deps);
        assert_eq!(msgs, vec![Msg::CleanupStatusLoaded(HashMap::new())]);
    }

    #[test]
    fn load_cleanup_status_marks_running_cleanup_with_matching_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&cleanup_start_params("PROJ-1")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new().with_list_windows(Ok(vec![
                crate::work::tmux::TmuxWindow {
                    session: "tm-proj-proj-1".to_string(),
                    name: CLEANUP_WINDOW_NAME.to_string(),
                    dead: false,
                },
            ])),
        );

        let msgs = load_cleanup_status(&deps);
        match msgs.as_slice() {
            [Msg::CleanupStatusLoaded(status)] => {
                let entry = status.get("PROJ-1").expect("PROJ-1 should have an entry");
                assert_eq!(entry.indicator, crate::tui::app::AuditIndicator::Running);
                assert!(entry.window_live);
            }
            other => panic!("expected CleanupStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_cleanup_status_marks_starting_when_session_exists_with_no_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new().with_list_windows(Ok(vec![
                crate::work::tmux::TmuxWindow {
                    session: "tm-proj-proj-2".to_string(),
                    name: CLEANUP_WINDOW_NAME.to_string(),
                    dead: false,
                },
            ])),
        );

        let msgs = load_cleanup_status(&deps);
        match msgs.as_slice() {
            [Msg::CleanupStatusLoaded(status)] => {
                let entry = status.get("PROJ-2").expect("PROJ-2 should have an entry");
                assert_eq!(entry.indicator, crate::tui::app::AuditIndicator::Starting);
                assert!(entry.window_live);
            }
            other => panic!("expected CleanupStatusLoaded, got {other:?}"),
        }
    }

    #[test]
    fn load_cleanup_status_ignores_audit_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);
        deps.tmux = Box::new(
            crate::work::tmux::FakeTmuxOps::new().with_list_windows(Ok(vec![
                crate::work::tmux::TmuxWindow {
                    session: "tm-proj-proj-1".to_string(),
                    name: "audit".to_string(),
                    dead: false,
                },
            ])),
        );

        let msgs = load_cleanup_status(&deps);
        assert_eq!(msgs, vec![Msg::CleanupStatusLoaded(HashMap::new())]);
    }

    #[test]
    fn load_cleanup_status_omits_finished_run_with_no_live_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        let run_id = store.start_run(&cleanup_start_params("PROJ-3")).unwrap();
        finish(&store, run_id, crate::runs::RunStatus::Done);

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_cleanup_status(&deps);
        assert_eq!(msgs, vec![Msg::CleanupStatusLoaded(HashMap::new())]);
    }

    #[test]
    fn load_lane_run_status_excludes_audit_kind_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runs::RunStore::open(&dir.path().join("runs.db")).unwrap();
        store.start_run(&audit_start_params("PROJ-1")).unwrap();

        let mut deps = deps();
        deps.store = Some(store);

        let msgs = load_lane_run_status(&deps);
        assert_eq!(msgs, vec![Msg::LaneRunStatusLoaded(HashMap::new())]);
    }
}
