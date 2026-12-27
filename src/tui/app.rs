//! Pure Elm-style state and reducer for the TUI.
//!
//! [`App`] holds all UI state, [`Msg`] is every event the reducer can react
//! to, and [`update`] is the single place state transitions happen. No I/O
//! occurs here: [`Cmd`] values name the I/O the caller (`crate::tui::event`)
//! should perform next, and *Failed messages let callers feed I/O errors back
//! in without `update` ever needing to panic.

use std::collections::HashMap;

use crate::blocker_stacking::Readiness;
use crate::jira::client::RankAnchor;
use crate::runs::{RetroSeverity, RetroVerdict, RunStatus};
use crate::ticketing::provider::TicketQuery;
use crate::ticketing::types::{JiraUser, ParentRef, Transition};

/// A ticket as displayed on the board, derived from a
/// [`crate::ticketing::types::Issue`] plus the configured Jira base URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketSummary {
    /// Issue key, e.g. `PROJ-123`.
    pub key: String,
    /// One-line issue summary.
    pub summary: String,
    /// Current workflow status name.
    pub status: String,
    /// Browsable URL for the issue, as the provider renders it via
    /// [`crate::ticketing::provider::TicketProvider::issue_url`].
    pub url: String,
    /// Plain-text description, as the provider renders it via
    /// [`crate::ticketing::provider::TicketProvider::description_text`].
    pub description: String,
    /// Status category key (`new`, `indeterminate`, `done`, or anything else
    /// Jira reports), used to order board columns.
    pub status_category: String,
    /// Display name of the ticket's assignee, or `None` if unassigned.
    pub assignee: Option<String>,
    /// Worker-lane readiness (GitHub issue #62), computed on the board's
    /// network worker by [`crate::blocker_stacking::readiness`] after the
    /// fetch. [`Readiness::Unknown`] wherever it wasn't (or couldn't be)
    /// computed, e.g. on [`Screen::Rank`], which never renders it.
    pub readiness: Readiness,
    /// The epic this ticket sits under (GitHub issue #159), copied from
    /// [`crate::ticketing::types::IssueFields::parent`]. `None` when the
    /// ticket has no parent or the backend didn't report one.
    pub epic: Option<ParentRef>,
}

/// Which kind of card [`Screen::Board`] shows (GitHub issue #200). Epics are
/// kept off the ticket board's queries, since nobody works an epic directly,
/// so the epics view is the board's place to see and move them. Toggled by
/// [`Msg::ToggleEpicsView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoardView {
    /// Workable tickets under the active [`AssigneeFilter`].
    #[default]
    Tickets,
    /// The project's open epics ([`TicketQuery::OpenEpics`]), whatever the
    /// assignee filter. Ticket-only actions are refused here; see
    /// [`is_ticket_only_action`].
    Epics,
}

/// The board's assignee filter: which subset of tickets to show.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AssigneeFilter {
    /// The current user's open tickets (the original, unfiltered board).
    #[default]
    Me,
    /// Open tickets in the default project with no assignee.
    Unassigned,
    /// Every open ticket in the default project, regardless of assignee.
    Everyone,
    /// Open tickets in the default project assigned to a specific user.
    User(JiraUser),
}

impl AssigneeFilter {
    /// The human-readable label for this filter, used both in the picker
    /// list and the board's status line.
    pub fn label(&self) -> String {
        match self {
            AssigneeFilter::Me => "Me".to_string(),
            AssigneeFilter::Unassigned => "Unassigned".to_string(),
            AssigneeFilter::Everyone => "Everyone".to_string(),
            AssigneeFilter::User(user) => user.display_name.clone(),
        }
    }
}

/// Build the [`TicketQuery`] for `filter`, scoping project-wide filters to
/// `project_key`. [`AssigneeFilter::Me`] ignores `project_key` entirely,
/// preserving the board's original, unscoped query.
pub fn query_for_filter(filter: &AssigneeFilter, project_key: &str) -> TicketQuery {
    match filter {
        AssigneeFilter::Me => TicketQuery::MyOpen,
        AssigneeFilter::Unassigned => TicketQuery::Unassigned {
            project_key: project_key.to_string(),
        },
        AssigneeFilter::Everyone => TicketQuery::Everyone {
            project_key: project_key.to_string(),
        },
        AssigneeFilter::User(user) => TicketQuery::Assignee {
            project_key: project_key.to_string(),
            account_id: user.account_id.clone(),
        },
    }
}

/// The board's epic filter (GitHub issue #199): which epic's cards to show.
/// Applied client-side in [`App::tickets_in_col`], alongside the search
/// query, against each card's [`TicketSummary::epic`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EpicFilter {
    /// Every card, whatever its epic (no filter).
    #[default]
    All,
    /// Only cards with no parent epic.
    NoEpic,
    /// Only the children of this epic.
    Epic(ParentRef),
}

impl EpicFilter {
    /// The human-readable label for this choice, used both in the picker
    /// list and the board's status line: an epic shows as `KEY  Title`.
    pub fn label(&self) -> String {
        match self {
            EpicFilter::All => "All epics".to_string(),
            EpicFilter::NoEpic => "No epic".to_string(),
            EpicFilter::Epic(epic) => format!("{}  {}", epic.key, epic.summary),
        }
    }

    /// Whether `ticket` passes this filter.
    fn matches(&self, ticket: &TicketSummary) -> bool {
        match self {
            EpicFilter::All => true,
            EpicFilter::NoEpic => ticket.epic.is_none(),
            EpicFilter::Epic(epic) => ticket.epic.as_ref().is_some_and(|e| e.key == epic.key),
        }
    }
}

/// One option in the board's assign picker: who to hand the selected card
/// to. Unlike [`AssigneeFilter`] there is no `Everyone`, and `Me` is an
/// action (assign to the current user) rather than a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignChoice {
    /// Assign the ticket to the current user, resolved via
    /// [`crate::ticketing::provider::TicketProvider::myself`] so it works
    /// under either backend (Jira accountId or GitHub login).
    Me,
    /// Clear the ticket's assignee.
    Unassign,
    /// Assign the ticket to a specific assignable user.
    User(JiraUser),
}

impl AssignChoice {
    /// The human-readable label for this choice, shown in the picker list.
    pub fn label(&self) -> String {
        match self {
            AssignChoice::Me => "Me".to_string(),
            AssignChoice::Unassign => "Unassign".to_string(),
            AssignChoice::User(user) => user.display_name.clone(),
        }
    }
}

/// One column of the sprint board: all tickets currently in a given status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    /// Status name shared by every ticket in this column.
    pub title: String,
    /// Tickets in this column, in fetch order.
    pub tickets: Vec<TicketSummary>,
}

/// Rank a status category for column ordering: `new` sorts first, then
/// `indeterminate`, then `done`, then anything unrecognized.
fn category_rank(category: &str) -> u8 {
    match category {
        "new" => 0,
        "indeterminate" => 1,
        "done" => 2,
        _ => 3,
    }
}

/// Group `tickets` into [`Column`]s, one per distinct status name.
///
/// Columns whose status name (case-insensitively) appears in `column_order`
/// sort first, in the order listed there. Every other column keeps the
/// default ordering -- status category rank (new, then indeterminate, then
/// done, then unknown categories), and alphabetically by status name within
/// a category -- and sorts after every listed column. Pass an empty slice to
/// leave every column on the default ordering. Tickets keep their relative
/// fetch order within a column.
pub fn group_into_columns(tickets: Vec<TicketSummary>, column_order: &[String]) -> Vec<Column> {
    let mut columns: Vec<Column> = Vec::new();

    for ticket in tickets {
        match columns.iter_mut().find(|c| c.title == ticket.status) {
            Some(column) => column.tickets.push(ticket),
            None => columns.push(Column {
                title: ticket.status.clone(),
                tickets: vec![ticket],
            }),
        }
    }

    let listed_rank = |title: &str| {
        column_order
            .iter()
            .position(|configured| configured.eq_ignore_ascii_case(title))
    };

    columns.sort_by(
        |a, b| match (listed_rank(&a.title), listed_rank(&b.title)) {
            (Some(rank_a), Some(rank_b)) => rank_a.cmp(&rank_b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => {
                let rank_a = category_rank(&a.tickets[0].status_category);
                let rank_b = category_rank(&b.tickets[0].status_category);
                rank_a.cmp(&rank_b).then_with(|| a.title.cmp(&b.title))
            }
        },
    );

    columns
}

/// Which screen is currently shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    /// The list of open tickets.
    #[default]
    Board,
    /// Full detail view of the ticket selected on the board.
    Detail,
    /// Menu of workflow transitions available on the selected ticket.
    TransitionMenu,
    /// The project's full open-ticket list in Jira backlog rank order,
    /// spanning every assignee, with grab-and-drop reordering.
    Rank,
    /// Live kanban of lane runs, entered via `tm runs watch`.
    Runs,
    /// Shipped tickets awaiting a retro verdict, entered via `R` from
    /// [`Screen::Board`]. See [`RetroRow`].
    Retro,
    /// Cross-project attention queue, one row per `(scope, ticket)`,
    /// entered via `tm overview` (GitHub issue #83, ADR-0009). Shares the
    /// watch loop with [`Screen::Runs`]; `Tab` switches between the two.
    Overview,
    /// The runs.db merge queue (GitHub issue #247), entered via `Q` from
    /// [`Screen::Board`] or [`Screen::Overview`]; see
    /// [`crate::tui::merge_queue`].
    MergeQueue,
}

/// A run as displayed on the [`Screen::Runs`] kanban board, derived from a
/// [`crate::runs::RunSummary`]. Kept as its own type (rather than reusing
/// `RunSummary` directly) so the pure Elm core stays decoupled from the
/// store module's evolution; `crate::tui::event` maps between the two.
#[derive(Debug, Clone, PartialEq)]
pub struct RunCard {
    /// Row id.
    pub id: i64,
    /// Jira ticket key.
    pub ticket: String,
    /// Lane name.
    pub lane: String,
    /// Discriminates what kind of run this is, e.g. `lane`, `audit`,
    /// `create`; see [`crate::runs::StartRun::kind`].
    pub kind: String,
    /// Current status.
    pub status: crate::runs::RunStatus,
    /// Seconds since the run started.
    pub age_secs: i64,
    /// Seconds since the last heartbeat, or `None` if the run has ended.
    pub heartbeat_age_secs: Option<i64>,
    /// Kind of the most recent event recorded for this run, if any.
    pub last_event_kind: Option<String>,
    /// Seconds since the most recent event, if any.
    pub last_event_age_secs: Option<i64>,
    /// Whether the run is currently awaiting user input; see
    /// [`crate::runs::is_awaiting_input`].
    pub awaiting_input: bool,
    /// The run's latest checklist snapshot (see
    /// [`crate::runs::latest_checklist`]), if it has emitted one.
    pub checklist: Option<crate::runs::ChecklistState>,
    /// The ticket namespace the run was recorded under (see
    /// [`crate::runs::StartRun::scope`]); `""` for legacy pre-scoping rows.
    /// The watch screen resolves a card's tmux session name from this — its
    /// run list is machine-wide, so the invoking repo's own slug would be
    /// wrong for another repo's run.
    pub scope: String,
}

/// How [`Screen::Overview`] lays out its rows (ADR-0009 decision 1), toggled
/// by `c` ([`Msg::ToggleOverviewLayout`]). Both render the same
/// [`App::overview_rows`] and share [`App::overview_selected`], so the
/// toggle is presentation only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverviewLayout {
    /// One list in attention-queue order (the default).
    #[default]
    Queue,
    /// One column per stage in lifecycle order
    /// ([`crate::runs::overview::LIFECYCLE_COLUMNS`]), with project-tagged
    /// cards (GitHub issue #85).
    Columns,
}

/// The ticket [`Msg::ToggleOverview`] hands from one view to the other: its
/// `(scope, ticket)`, plus the run the overview row stood for, which the
/// watch screen prefers when the ticket has several run cards.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewFocus {
    /// The ticket.
    pub key: crate::runs::overview::TicketKey,
    /// The run to land on in [`Screen::Runs`], if known.
    pub run_id: Option<i64>,
}

/// One event in a [`RunDetail`]'s timeline, mirroring
/// [`crate::runs::RunEvent`].
#[derive(Debug, Clone, PartialEq)]
pub struct RunDetailEvent {
    /// When the event was recorded.
    pub at: String,
    /// Event kind, e.g. `tool_use` or `stop`.
    pub kind: String,
    /// Optional detail payload.
    pub detail: Option<String>,
}

/// Full detail for the floating window opened on [`Screen::Runs`], mirroring
/// [`crate::runs::Run`] plus its event timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct RunDetail {
    /// Row id.
    pub id: i64,
    /// Jira ticket key.
    pub ticket: String,
    /// Lane name.
    pub lane: String,
    /// Discriminates what kind of run this is, e.g. `lane`, `audit`,
    /// `create`; see [`crate::runs::StartRun::kind`].
    pub kind: String,
    /// Current status.
    pub status: crate::runs::RunStatus,
    /// Filesystem path of the git worktree the run used.
    pub worktree: String,
    /// Branch checked out in the worktree, if known.
    pub branch: Option<String>,
    /// PID of the runner process, if known.
    pub pid: Option<u32>,
    /// `claude -p` session id, if recorded.
    pub session_id: Option<String>,
    /// Reported cost of the run in USD, if known.
    pub cost_usd: Option<f64>,
    /// Number of turns the run took, if known.
    pub num_turns: Option<i64>,
    /// URL of the pull request the run opened, if any.
    pub pr_url: Option<String>,
    /// Escalation text, set when `status` is [`crate::runs::RunStatus::Blocked`].
    pub blocker: Option<String>,
    /// When the run started.
    pub started_at: String,
    /// When the run ended, if it has.
    pub ended_at: Option<String>,
    /// The run's event timeline, oldest first.
    pub events: Vec<RunDetailEvent>,
    /// The run's latest checklist snapshot (see
    /// [`crate::runs::latest_checklist`]), if it has emitted one.
    pub checklist: Option<crate::runs::ChecklistState>,
    /// Counts of `tool` events by tool name (see
    /// [`crate::runs::tool_counts`]), sorted by count descending then name
    /// ascending. Empty when the run has emitted no `tool` events.
    pub tool_counts: Vec<(String, usize)>,
    /// Per-model token/cost usage to render, and whether it's the
    /// authoritative (has `costUSD`) or a live (running, no cost yet)
    /// snapshot. Prefers the run's `model_usage` column, falling back to
    /// the latest `usage` event while the run is still running (see
    /// [`crate::runs::latest_usage`]). `None` when neither is available.
    pub model_usage: Option<RunModelUsage>,
    /// Per-agent-type token usage lines (see
    /// [`crate::runs::format_agent_usage`]), computed from every
    /// `agent_usage` event the run has emitted (see
    /// [`crate::runs::collect_agent_usage`] and
    /// [`crate::runs::aggregate_agent_usage`]). Unlike `model_usage` there
    /// is no authoritative-vs-live distinction: agent usage always comes
    /// from events, never from a finish-time column. Empty when the run
    /// has emitted no `agent_usage` events.
    pub agent_usage: Vec<String>,
    /// Latest footprint sample of the run's process tree, in bytes; see
    /// [`crate::runs::Run::mem_current_bytes`].
    pub mem_current_bytes: Option<u64>,
    /// Largest footprint sample, in bytes; see
    /// [`crate::runs::Run::mem_peak_bytes`].
    pub mem_peak_bytes: Option<u64>,
    /// The run's thatch chat (GitHub issue #223): its session's chat name
    /// and messages. `None` when `thatch` is not installed, the run has no
    /// session id, or the session never joined chat; the window then shows
    /// no chat section.
    pub chat: Option<crate::work::thatch_chat::LaneChat>,
}

/// A [`RunDetail`]'s model usage breakdown, labeled so the UI can
/// distinguish the authoritative (post-finish, cost-bearing) snapshot from
/// a live in-progress one.
#[derive(Debug, Clone, PartialEq)]
pub struct RunModelUsage {
    /// Section label: `"Model usage"` when authoritative, `"Model usage
    /// (live)"` when sourced from a running run's latest `usage` event.
    pub label: &'static str,
    /// Formatted lines, per [`crate::runs::format_model_usage`].
    pub lines: Vec<String>,
}

/// A ticket's board-launched audit session state, per
/// `docs/plans/board-audits.md`'s "Board integration" design. Derived, never
/// stored: [`audit_indicator`] computes it fresh each poll from a live
/// `audit` window in the ticket's `tm-<scope>-<key>` tmux session and the ticket's
/// latest `kind = "audit"` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditIndicator {
    /// A live `audit` window exists but no run has reached
    /// [`RunStatus::Running`] yet (or none was ever registered for it).
    Starting,
    /// The latest audit run is [`RunStatus::Running`], not currently
    /// awaiting input.
    Running,
    /// The latest audit run is [`RunStatus::Running`] and its most recent
    /// event was `await` (see [`crate::runs::is_awaiting_input`]).
    Waiting,
    /// The latest audit run finished successfully and its tmux session is
    /// still up: attachable aftermath. Once the session goes away the badge
    /// disappears entirely -- history lives in `tm runs`, not the board.
    Done,
    /// The latest audit run finished with an error and its tmux session is
    /// still up: attachable aftermath, same lifecycle as `Done`.
    Failed,
    /// The latest audit run ended abnormally, or its outcome couldn't be
    /// determined ([`RunStatus::Interrupted`]), and its tmux session is still
    /// up: attachable aftermath, same lifecycle as `Done`/`Failed`.
    Interrupted,
}

/// A ticket's full audit badge state on the board: its [`AuditIndicator`]
/// plus whether the action's tmux window is live.
///
/// `window_live` means exactly that: a live *window* for this action
/// (`audit`, or `bugbot` for `cleanup_status`) inside the ticket's shared
/// `tm-<scope>-<key>` session. It was called `has_session` until issue #2 phase 5,
/// from when each action owned a whole session; once one session came to hold
/// a ticket's entire action history, session existence stopped being a
/// liveness signal at all and the old name actively misled (see
/// [`crate::work::tmux::TmuxOps::list_windows`]).
///
/// Kept separate from `AuditIndicator` (rather than deriving `window_live`
/// back out of it) because attach-vs-launch (see [`Msg::AuditAction`]) must
/// key off that liveness alone: `Running`/`Waiting` can, in principle, be
/// reported for an audit run with no live window on this machine (e.g. one
/// launched and later killed on another host sharing the same runs DB), and
/// attaching is only ever possible when the window itself is live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditStatusEntry {
    /// The badge to render on the ticket's card.
    pub indicator: AuditIndicator,
    /// Whether the ticket has a live window for this action.
    pub window_live: bool,
}

/// Pure precedence rule for deriving a ticket's [`AuditIndicator`] from
/// whether its `audit` window is live (`window_live`) and its latest
/// `kind = "audit"` run's `(status, awaiting_input)`, if any exists.
/// `None` when neither a live window nor a run at [`RunStatus::Done`]/
/// [`RunStatus::Failed`] with a live window applies -- no badge.
///
/// Precedence, per `docs/plans/board-audits.md`'s "Board integration"
/// design:
/// 1. Running + awaiting input -> [`AuditIndicator::Waiting`].
/// 2. Running, not awaiting -> [`AuditIndicator::Running`].
/// 3. No run recorded at all, but the window is live -> [`AuditIndicator::Starting`].
/// 4. A finished (`Done`/`Failed`/`Interrupted`) run *and* a still-live
///    window -> the matching terminal indicator (attachable aftermath).
/// 5. Otherwise: no badge.
pub fn audit_indicator(
    window_live: bool,
    run: Option<(RunStatus, bool)>,
) -> Option<AuditIndicator> {
    match run {
        Some((RunStatus::Running, true)) => Some(AuditIndicator::Waiting),
        Some((RunStatus::Running, false)) => Some(AuditIndicator::Running),
        Some((RunStatus::Done, _)) if window_live => Some(AuditIndicator::Done),
        Some((RunStatus::Failed, _)) if window_live => Some(AuditIndicator::Failed),
        Some((RunStatus::Interrupted, _)) if window_live => Some(AuditIndicator::Interrupted),
        None if window_live => Some(AuditIndicator::Starting),
        _ => None,
    }
}

/// A ticket's board-launched lane run state, per
/// `docs/plans/board-lane-runs.md`. Derived, never stored:
/// [`lane_run_indicator`] computes it fresh each poll from the ticket's
/// latest `kind = "lane"` run plus the pending-launch set. Unlike
/// [`AuditIndicator`] there is no tmux-session liveness input -- the
/// indicator comes purely from the run row (which outlives the process), so
/// terminal badges persist until a newer run replaces them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunIndicator {
    /// A launcher child is in flight (no run row yet -- `prepare_run_lane`
    /// creates none until preflight succeeds).
    Starting,
    /// The latest lane run is [`RunStatus::Queued`] or [`RunStatus::Running`],
    /// not currently awaiting input.
    Running,
    /// The latest lane run is [`RunStatus::Running`] and its most recent
    /// event was `await` (see [`crate::runs::is_awaiting_input`]): a live
    /// agent is waiting for input.
    Waiting,
    /// The latest lane run is [`RunStatus::Blocked`]: it escalated to a
    /// human and ended, so nothing is working on the ticket (GitHub issue
    /// #277). `age_secs` is how long ago it ended.
    Blocked {
        /// Seconds since the blocked run ended.
        age_secs: i64,
    },
    /// The latest lane run finished successfully ([`RunStatus::Review`] or
    /// [`RunStatus::Done`]).
    Done,
    /// The latest lane run finished with an error.
    Failed,
    /// The latest lane run ended abnormally, or its outcome couldn't be
    /// determined ([`RunStatus::Interrupted`]) — distinct from `Failed`
    /// because the agent never actually reported failure.
    Interrupted,
    /// The latest lane run is [`RunStatus::Hibernated`]: tm stopped its idle
    /// agent, and attaching to the ticket's session resumes it (GitHub
    /// issue #64).
    Hibernated,
}

/// Pure precedence rule for deriving a ticket's [`RunIndicator`] from
/// whether a launcher child is in flight for it (`pending`) and its latest
/// `kind = "lane"` run's `(status, awaiting_input, ended_age_secs)`, if any
/// exists.
///
/// A run row, once it exists, is fresher truth than the pending flag -- it
/// reflects what `prepare_run_lane` actually recorded, whereas `pending`
/// only covers the window before preflight succeeds. So `pending` wins as
/// [`RunIndicator::Starting`] only when there is no run row at all; once one
/// exists, its status decides the indicator regardless of `pending`.
///
/// Mapping, per `docs/plans/board-lane-runs.md`'s "Indicator mapping" table:
/// 1. `Running` + awaiting input -> [`RunIndicator::Waiting`];
///    `Blocked` -> [`RunIndicator::Blocked`], aged by `ended_age_secs`
///    (`0` when unknown).
/// 2. `Queued`/`Running`, not awaiting -> [`RunIndicator::Running`].
/// 3. `Review`/`Done` -> [`RunIndicator::Done`].
/// 4. `Failed` -> [`RunIndicator::Failed`].
/// 5. `Interrupted` -> [`RunIndicator::Interrupted`].
/// 6. `Hibernated` -> [`RunIndicator::Hibernated`].
/// 7. No run recorded at all, but a launch is pending ->
///    [`RunIndicator::Starting`].
/// 8. Otherwise: no badge.
pub fn lane_run_indicator(
    pending: bool,
    run: Option<(RunStatus, bool, Option<i64>)>,
) -> Option<RunIndicator> {
    match run {
        Some((RunStatus::Running, true, _)) => Some(RunIndicator::Waiting),
        Some((RunStatus::Blocked, _, ended_age_secs)) => Some(RunIndicator::Blocked {
            age_secs: ended_age_secs.unwrap_or(0),
        }),
        Some((RunStatus::Queued, _, _)) => Some(RunIndicator::Running),
        Some((RunStatus::Running, false, _)) => Some(RunIndicator::Running),
        Some((RunStatus::Review, _, _)) => Some(RunIndicator::Done),
        Some((RunStatus::Done, _, _)) => Some(RunIndicator::Done),
        Some((RunStatus::Failed, _, _)) => Some(RunIndicator::Failed),
        Some((RunStatus::Interrupted, _, _)) => Some(RunIndicator::Interrupted),
        Some((RunStatus::Hibernated, _, _)) => Some(RunIndicator::Hibernated),
        None if pending => Some(RunIndicator::Starting),
        None => None,
    }
}

/// A ticket's PR bot-watch state on the board, per
/// `docs/plans/bugbot-watch.md`'s "Board integration" design. Derived, never
/// stored: [`bot_watch_indicator`] computes it fresh each poll from the
/// ticket's latest `kind = "review-watch"` run.
///
/// Like [`RunIndicator`] (and unlike [`AuditIndicator`]) there is no
/// tmux-session liveness input: `tm pr watch`'s poll loop is a headless
/// background process, so the run row is the only source of truth and a
/// terminal badge persists until a newer watcher run supersedes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotWatchIndicator {
    /// The latest watcher run is [`RunStatus::Running`]: the PR is up and the
    /// bots haven't all reviewed yet.
    Watching,
    /// The latest watcher run finished [`RunStatus::Review`]: every bot has
    /// reviewed and left unresolved findings, so a cleanup session is worth
    /// launching. The loud, act-on-me state.
    Ready,
    /// The latest watcher run finished [`RunStatus::Done`]: the bots reviewed
    /// with nothing left unresolved (or the PR merged/closed first) -- nothing
    /// to clean up.
    Clean,
    /// The latest watcher run finished [`RunStatus::Failed`]: it gave up (bad
    /// `gh`, or the wall-clock timeout) rather than reaching a verdict.
    Failed,
}

/// Pure mapping from a ticket's latest `kind = "review-watch"` run status to
/// its [`BotWatchIndicator`], per `docs/plans/bugbot-watch.md`'s "Board
/// integration" design. `None` (no badge) when there is no watcher run at all,
/// or when its status is one a watcher never reports
/// ([`RunStatus::Queued`]/[`RunStatus::Blocked`]).
pub fn bot_watch_indicator(run: Option<RunStatus>) -> Option<BotWatchIndicator> {
    match run {
        Some(RunStatus::Running) => Some(BotWatchIndicator::Watching),
        Some(RunStatus::Review) => Some(BotWatchIndicator::Ready),
        Some(RunStatus::Done) => Some(BotWatchIndicator::Clean),
        Some(RunStatus::Failed) => Some(BotWatchIndicator::Failed),
        _ => None,
    }
}

/// A ticket's `tm review auto` state on the board's `review:` badge (GitHub
/// issue #153). Derived, never stored: [`auto_review_indicator`] computes it
/// fresh each poll from the ticket's newest `kind = "auto-review"` run
/// ([`crate::runs::RunStore::latest_round_runs`]) plus a local pid check, with
/// no GitHub calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoReviewIndicator {
    /// A round is running, or the loop is alive between steps (including
    /// the fix pass after a `fix` round).
    Reviewing,
    /// The newest round came back clean.
    Clean,
    /// The loop stopped without a clean verdict: capped, fix-failed, or died
    /// mid-loop. The loud, act-on-me state.
    NeedsYou,
}

/// The board's `review:` badge for one ticket: its [`AutoReviewIndicator`]
/// plus the round count when an `auto_review_round` event supplies one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoReviewBadge {
    /// The ticket's auto-review state.
    pub indicator: AutoReviewIndicator,
    /// The `"<round>/<max>"` part of the latest round event (e.g. `"1/3"`),
    /// or `None` before the first round ends.
    pub rounds: Option<String>,
}

/// Pure mapping from a ticket's newest auto-review run to its
/// [`AutoReviewBadge`]. `round` is the latest `auto_review_round` event
/// detail (`"<round>/<max> <verdict>"`, see
/// [`crate::work::auto_review::ROUND_EVENT`]); `loop_alive` is whether the
/// round loop's pid is still alive (see
/// [`crate::work::auto_review::LOOP_PID_EVENT`]). Rules, in order:
///
/// 1. [`RunStatus::Running`] with a live loop ->
///    [`AutoReviewIndicator::Reviewing`]. An interactive round's row stays
///    running while its window's agent lives, even after the loop died
///    (GitHub issue #150), so a dead loop falls through.
/// 2. Verdict `clean` -> [`AutoReviewIndicator::Clean`].
/// 3. No verdict yet, or `fix`, with a live loop ->
///    [`AutoReviewIndicator::Reviewing`]: the fix pass runs after the round
///    row is finished, and the round event lands only once it ends.
/// 4. Everything else -> [`AutoReviewIndicator::NeedsYou`]: `capped`,
///    `fix-failed`, a dead loop with `fix` or no event, or an unknown verdict.
pub fn auto_review_indicator(
    status: RunStatus,
    round: Option<&str>,
    loop_alive: bool,
) -> AutoReviewBadge {
    // A detail with no space has no round count; the whole detail is then an
    // unknown verdict.
    let (rounds, verdict) = match round.and_then(|detail| detail.split_once(' ')) {
        Some((rounds, verdict)) => (Some(rounds.to_string()), Some(verdict)),
        None => (None, round),
    };
    let indicator = match (status, verdict) {
        (RunStatus::Running, _) if loop_alive => AutoReviewIndicator::Reviewing,
        (_, Some("clean")) => AutoReviewIndicator::Clean,
        (_, None | Some("fix")) if loop_alive => AutoReviewIndicator::Reviewing,
        _ => AutoReviewIndicator::NeedsYou,
    };
    AutoReviewBadge { indicator, rounds }
}

/// The pending merge the confirmation overlay ([`Msg::MergePrAction`],
/// GitHub issue #32) is asking about, captured whole at resolution time
/// ([`merge_pr_resolved`]) rather than re-read off the selection at confirm
/// time, so the merge still targets the right PR even if the selection or
/// board contents change while the overlay is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConfirm {
    /// Ticket key whose PR is pending merge.
    pub key: String,
    /// The resolved open PR's number.
    pub pr_number: u64,
    /// The resolved open PR's title, shown in the prompt.
    pub pr_title: String,
    /// Repo root the PR resolution ran against; the merge runs there too.
    pub repo_root: std::path::PathBuf,
    /// The configured `status_on_merge` target the ticket will advisorily
    /// move to after the merge, or `None` for "merge only".
    pub target_status: Option<String>,
    /// The PR's stack (GitHub issue #273): its open parent PRs and the
    /// branch it would land on. `None` when the lookup could not tell.
    /// With mergeable parents, `y` merges them first and `o` merges only
    /// this PR, into its parent's branch.
    pub chain: Option<crate::work::stack::StackChain>,
}

impl MergeConfirm {
    /// The open parent PRs `y` merges first, root first (see
    /// [`crate::work::stack::StackChain::mergeable_ancestors`]); empty
    /// when the PR is not stacked on an open PR tm can merge.
    pub fn parents(&self) -> &[crate::work::stack::StackPr] {
        self.chain
            .as_ref()
            .map(|chain| chain.mergeable_ancestors())
            .unwrap_or_default()
    }

    /// The merge plan `y` (`include_parents`) or `o` would run.
    pub fn plan(&self, include_parents: bool) -> Vec<crate::work::stack::PlanStep> {
        match &self.chain {
            Some(chain) => crate::work::stack::plan(
                &[(self.key.clone(), Some(chain.clone()))],
                include_parents,
            ),
            None => Vec::new(),
        }
    }
}

/// The pending batch merge the board's `M` key opens when
/// [`App::merge_queue`] is non-empty (GitHub issue #68). Kept separate from
/// [`MergeConfirm`]: a batch never resolves PRs up front -- `tm merge`
/// resolves each one itself -- so there is no PR number or title to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchMergeConfirm {
    /// The queued ticket keys, in the order they will be passed to `tm
    /// merge`: board position (column, then row), with any queued key no
    /// longer on the board appended last.
    pub keys: Vec<String>,
}

/// The pending lane launch the blocked-launch confirmation overlay is asking
/// about (GitHub issue #62): `w` on a card whose readiness is
/// [`Readiness::Blocked`]. Captured whole at keypress time, like
/// [`MergeConfirm`], so the prompt names exactly the blockers the glyph did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneConfirm {
    /// Ticket key the lane run would launch for.
    pub key: String,
    /// The ticket's unmerged blockers, shown in the prompt.
    pub blocker_keys: Vec<String>,
}

/// One choice in the floating picker [`Msg::OpenBrowserAction`] opens when
/// the selected ticket has both a Jira issue and an open GitHub pull request.
/// Built once, in [`browser_options_resolved`], from the ticket's own `url`
/// plus the [`crate::github::pr::PrInfo`] [`Cmd::ResolvePrForTicket`]
/// resolved -- never rebuilt by the picker's up/down/select handlers, which
/// only move `App::browser_picker_selected` or read `url()` off of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserPickerOption {
    /// Open the ticket's Jira issue.
    Jira {
        /// Issue key, shown in the picker as `Jira (<key>)`.
        key: String,
        /// Browsable Jira URL.
        url: String,
    },
    /// Open the associated GitHub pull request.
    GitHub {
        /// Pull request number, shown in the picker as `GitHub (#<number>)`.
        number: u64,
        /// Browsable GitHub URL.
        url: String,
    },
}

impl BrowserPickerOption {
    /// The label to render for this option in the picker list.
    pub fn label(&self) -> String {
        match self {
            BrowserPickerOption::Jira { key, .. } => format!("Jira ({key})"),
            BrowserPickerOption::GitHub { number, .. } => format!("GitHub (#{number})"),
        }
    }

    /// The URL [`Msg::BrowserPickerSelect`] opens for this option.
    pub fn url(&self) -> &str {
        match self {
            BrowserPickerOption::Jira { url, .. } | BrowserPickerOption::GitHub { url, .. } => url,
        }
    }
}

/// A shipped ticket's latest `kind = "lane"` run, as much of it as
/// [`Screen::Retro`] shows: cost and model mix. Kept separate from
/// [`crate::runs::Run`] for the same reason [`RunCard`]/[`RunDetail`] are --
/// decoupling the pure Elm core from the store module's evolution.
///
/// A ticket with `run: None` on its [`RetroRow`] never had a lane run at
/// all (shipped manually, or through some other path); that's a distinct
/// case from *this* struct's fields being `None` (a lane run exists but
/// hasn't recorded a cost or model breakdown yet, e.g. still running) --
/// [`RetroRow::run`] is what carries the "no run at all" case, not this
/// type. Rendering must keep those two states visually distinct: a ticket
/// with no run is not the same as a ticket whose run cost `$0.00`.
#[derive(Debug, Clone, PartialEq)]
pub struct RetroRunInfo {
    /// The run's reported cost in USD, `None` if not yet recorded (e.g. the
    /// run is still in progress).
    pub cost_usd: Option<f64>,
    /// One-line model-mix summary (see
    /// [`crate::runs::format_model_usage_compact`]), `None` if the run has
    /// no per-model usage recorded yet.
    pub model_summary: Option<String>,
}

/// One row on [`Screen::Retro`]: a shipped ticket (Jira status category
/// `Done`) with no recorded retro verdict yet, per
/// [`crate::ticketing::provider::TicketQuery::ShippedAwaitingRetro`].
#[derive(Debug, Clone, PartialEq)]
pub struct RetroRow {
    /// Issue key, e.g. `PROJ-123`.
    pub key: String,
    /// One-line issue summary.
    pub summary: String,
    /// Browsable Jira URL, for `o`/`O`.
    pub url: String,
    /// Its latest `kind = "lane"` run's cost/model info, or `None` if it has
    /// never had one (e.g. the work shipped manually) -- see
    /// [`RetroRunInfo`]'s doc comment for why that's a distinct state from
    /// this struct's fields being unset.
    pub run: Option<RetroRunInfo>,
}

/// The severities [`Msg::RetroSeverityPickerUp`]/`Down` cycle through, in
/// display order.
pub const RETRO_SEVERITIES: [RetroSeverity; 3] = [
    RetroSeverity::Minor,
    RetroSeverity::Major,
    RetroSeverity::Critical,
];

/// The fixed column order for [`Screen::Runs`]'s kanban board. All seven
/// columns always render, even when empty.
pub const RUN_COLUMNS: [crate::runs::RunStatus; 7] = [
    crate::runs::RunStatus::Queued,
    crate::runs::RunStatus::Running,
    crate::runs::RunStatus::Blocked,
    crate::runs::RunStatus::Review,
    crate::runs::RunStatus::Done,
    crate::runs::RunStatus::Failed,
    crate::runs::RunStatus::Interrupted,
];

/// All state needed to render and drive the TUI.
#[derive(Debug, Clone, Default)]
pub struct App {
    /// Board columns, one per status, in display order.
    pub columns: Vec<Column>,
    /// Index into `columns` of the currently selected column. Always clamped
    /// into bounds (`0` when `columns` is empty).
    pub selected_col: usize,
    /// Index into the selected column's tickets of the currently selected
    /// ticket. Always clamped into bounds (`0` when the column is empty).
    pub selected_row: usize,
    /// The screen currently shown.
    pub screen: Screen,
    /// Transitions available on the selected ticket, populated when
    /// [`Screen::TransitionMenu`] opens.
    pub transitions: Vec<Transition>,
    /// Index into `transitions` of the currently highlighted transition.
    pub transition_selected: usize,
    /// Scroll offset into the detail view's body text.
    pub detail_scroll: u16,
    /// Feedback from the last action or error, shown in the status bar.
    pub status_line: String,
    /// The network actions currently out on the worker thread (GitHub issue
    /// #56), in dispatch order. [`update`] registers an entry for every
    /// network [`Cmd`] it emits (see [`admit_net_cmds`]), drops a duplicate
    /// of an entry already here instead of dispatching it again, and clears
    /// a kind's entries when its result [`Msg`] lands. Rendered as the
    /// status bar's pending indicator while non-empty.
    pub in_flight: Vec<InFlight>,
    /// Whether the help overlay is shown.
    pub show_help: bool,
    /// The configured default Jira project key, used to scope every
    /// [`AssigneeFilter`] other than [`AssigneeFilter::Me`].
    pub project_key: String,
    /// The current repo's [`crate::config::BackendIdentity::session_slug`],
    /// qualifying every ticket-session name this board builds (see
    /// [`crate::work::naming::ticket_session_name`]) so same-numbered
    /// tickets in different repos never share a tmux session (GitHub issue
    /// #10). Set from `TuiDeps` at construction, like `project_key`.
    pub session_slug: String,
    /// Configured board column order (status names, case-insensitive),
    /// from [`crate::config::Config::board_column_order`]. Listed columns
    /// sort first, in this order; unlisted columns keep the default
    /// category-then-name ordering and sort after. Empty when unconfigured.
    pub board_column_order: Vec<String>,
    /// The board's active assignee filter. Kept as is while
    /// [`App::board_view`] is [`BoardView::Epics`], so toggling back
    /// restores the same ticket board.
    pub filter: AssigneeFilter,
    /// Whether the board shows tickets or epics.
    pub board_view: BoardView,
    /// Assignable users for `project_key`, fetched lazily the first time the
    /// filter picker opens and cached for the rest of the session. `None`
    /// until a fetch has succeeded at least once.
    pub assignable_users: Option<Vec<JiraUser>>,
    /// Whether the assignee filter picker overlay is shown.
    pub show_filter_picker: bool,
    /// Whether the board is in search mode (GitHub issue #152): every
    /// printable key edits [`App::board_search_query`] instead of running its
    /// usual board action.
    pub board_searching: bool,
    /// The board's client-side search query. Non-empty narrows every column
    /// to the cards whose key or summary contains it, case-insensitive (see
    /// [`App::tickets_in_col`]). Kept separate from [`App::filter`], so it
    /// survives `r` refreshes and `f` refetches.
    pub board_search_query: String,
    /// The board's epic filter (GitHub issue #199), applied client-side in
    /// [`App::tickets_in_col`] together with [`App::board_search_query`].
    /// Like the search query, it survives `r` refreshes and `f` refetches,
    /// even when a refetch leaves the chosen epic with no cards.
    pub epic_filter: EpicFilter,
    /// Whether the epic filter picker overlay is shown.
    pub show_epic_picker: bool,
    /// Index into [`App::epic_options`] of the currently highlighted option.
    pub epic_picker_selected: usize,
    /// Whether the board's broadcast input is open (GitHub issue #225):
    /// every printable key edits [`App::broadcast_draft`] until
    /// [`Msg::BroadcastSubmit`] or [`Msg::BroadcastCancel`].
    pub board_broadcasting: bool,
    /// The message being typed into the broadcast input.
    pub broadcast_draft: String,
    /// Why the broadcast key can't send (thatch missing from `PATH`, or no
    /// project to address), shown instead of opening the input. `None` when
    /// broadcasting is available. Set from `TuiDeps` at construction.
    pub broadcast_unavailable: Option<String>,
    /// Index into the picker's option list of the currently highlighted
    /// option.
    pub filter_picker_selected: usize,
    /// Error from the last failed assignable-users fetch, shown in the
    /// picker until the next successful fetch.
    pub filter_picker_error: Option<String>,
    /// Whether the assign picker overlay is shown.
    pub show_assign_picker: bool,
    /// Key of the ticket the assign picker was opened on. `Some` whenever
    /// the picker is open; captured at open time so the picker stays aimed
    /// at that card no matter what the board does underneath it.
    pub assign_picker_key: Option<String>,
    /// Index into [`App::assign_options`] of the currently highlighted
    /// option.
    pub assign_picker_selected: usize,
    /// Error from the last failed assignable-users fetch, shown in the
    /// assign picker until the next successful fetch. Kept separate from
    /// [`App::filter_picker_error`] so each picker renders its own state.
    pub assign_picker_error: Option<String>,
    /// [`Screen::Rank`]'s ticket list, in Jira backlog rank order. Kept
    /// entirely separate from `columns` so leaving the rank screen never
    /// requires refetching (or clobbers) the board.
    pub rank_tickets: Vec<TicketSummary>,
    /// Index into `rank_tickets` of the currently highlighted row.
    pub rank_selected: usize,
    /// The original index of the currently grabbed ticket in `rank_tickets`,
    /// or `None` if nothing is grabbed. Used to detect a no-op drop (dropped
    /// back at its starting position) and to restore `rank_selected` on
    /// cancel.
    pub rank_grab_origin: Option<usize>,
    /// A snapshot of `rank_tickets` taken at grab time, restored verbatim if
    /// the grab is cancelled. `None` whenever nothing is grabbed.
    pub rank_snapshot: Option<Vec<TicketSummary>>,
    /// [`Screen::MergeQueue`]'s state.
    pub merge_queue_view: crate::tui::merge_queue::MergeQueueView,
    /// Set when the event loop should exit.
    pub quit: bool,
    /// [`Screen::Runs`]'s cards, in the order [`RunStore::list_runs`] returns
    /// them.
    pub runs: Vec<RunCard>,
    /// Index into [`RUN_COLUMNS`] of the currently selected column.
    pub runs_selected_col: usize,
    /// Index into the selected run column's cards of the currently selected
    /// card. Always clamped into bounds (`0` when the column is empty).
    pub runs_selected_row: usize,
    /// When `Some`, only run cards of this kind are shown on
    /// [`Screen::Runs`]; cycled by the `f` key (GitHub issue #25). Applied
    /// in [`App::runs_in_col`], so rendering, selection clamping, and column
    /// counts all agree.
    pub runs_kind_filter: Option<String>,
    /// When `Some`, only run cards recorded under this scope (see
    /// [`RunCard::scope`]) are shown on [`Screen::Runs`]; cycled by the `F`
    /// key. Applied in [`App::runs_in_col`] like `runs_kind_filter`.
    pub runs_scope_filter: Option<String>,
    /// [`Screen::Overview`]'s rows, already in attention-queue order
    /// (see [`crate::runs::overview::attention_order`]).
    pub overview_rows: Vec<crate::runs::overview::OverviewRow>,
    /// Index into `overview_rows` of the highlighted row. Always clamped
    /// into bounds (`0` when the queue is empty).
    pub overview_selected: usize,
    /// Whether [`Screen::Overview`] shows the queue or lifecycle columns.
    /// Kept across `Tab` switches to watch and back.
    pub overview_layout: OverviewLayout,
    /// The ticket to highlight on the next load after [`Msg::ToggleOverview`]
    /// switched between [`Screen::Runs`] and [`Screen::Overview`], so the
    /// operator keeps their place across the switch. Consumed by that load
    /// whether or not the ticket is there.
    pub view_focus: Option<ViewFocus>,
    /// [`Screen::Overview`]'s system header (GitHub issue #86), from the
    /// latest [`Msg::SystemLoaded`]; `None` until the first sample lands.
    pub system_header: Option<crate::runs::system::SystemHeader>,
    /// The scope `P` toggles autopilot for on [`Screen::Board`] (GitHub
    /// issue #116): the board's own repo. `None` on the overview, where `P`
    /// uses the highlighted row's scope.
    pub autopilot_scope: Option<String>,
    /// Each shown scope's autopilot state, from the latest
    /// [`Msg::AutopilotStatusLoaded`]. See [`crate::tui::autopilot`].
    pub autopilot: Vec<crate::work::autopilot::AutopilotStatus>,
    /// The error of each scope's newest tick, when that tick failed.
    /// Cleared by the scope's next tick that succeeds.
    pub autopilot_errors: std::collections::BTreeMap<String, String>,
    /// The scopes last handed to the autopilot host thread, so the overview
    /// only sends [`Cmd::SetAutopilotTargets`] when they change.
    pub autopilot_targets: Vec<crate::work::autopilot::AutopilotTarget>,
    /// Whether the run detail floating window is shown.
    pub show_run_detail: bool,
    /// Detail for the run shown in the floating window, `None` while it's
    /// still loading.
    pub run_detail: Option<RunDetail>,
    /// Scroll offset into the run detail window's event timeline.
    pub run_detail_scroll: u16,
    /// Number of [`Msg::Tick`]s processed since the event loop started, used
    /// to throttle [`Screen::Runs`]'s polling/periodic reaping and
    /// [`Screen::Board`]'s audit-status polling. Shared across both screens
    /// since only one is ever active at a time.
    pub watch_tick: u64,
    /// Per-ticket audit badge state for [`Screen::Board`], keyed by ticket
    /// key. Populated by [`Cmd::LoadAuditStatus`], polled every 8th
    /// [`Msg::Tick`] (~2s at the 250ms poll interval) plus once at startup.
    /// Empty when the runs DB is unavailable or no ticket has ever had an
    /// audit session.
    pub audit_status: HashMap<String, AuditStatusEntry>,
    /// Whether the lane picker overlay is shown (see [`Msg::LaneRunAction`]).
    pub show_lane_picker: bool,
    /// Index into `lane_names` of the currently highlighted lane in the
    /// picker.
    pub lane_picker_selected: usize,
    /// Configured `[work.lanes]` names, in `BTreeMap` order. Threaded from
    /// config at construction (see [`App::with_lane_names`]); empty until
    /// wired up, which disables `w`'s launch entirely (see
    /// [`Msg::LaneRunAction`]'s "no lanes configured" case).
    pub lane_names: Vec<String>,
    /// Count of configured `[work.lanes]` entries hidden from `lane_names`
    /// because their repo's resolved backend identity doesn't match the
    /// board's own repo (see [`crate::config::compatible_lane_names`]),
    /// threaded from config at construction alongside `lane_names` (see
    /// [`App::with_hidden_lane_count`]). Used only for status-line/picker
    /// messaging so a backend mismatch reads as "hidden", not "unconfigured"
    /// — see GitHub issue #5 phase 2:
    /// `docs/plans/issue-5-lane-backend-routing.md`.
    pub hidden_lane_count: usize,
    /// Ticket keys with a lane-run launcher child currently in flight (no
    /// run row recorded yet). Populated by [`Msg::LaneRunAction`]/
    /// [`Msg::LanePickerSelect`], cleared by [`Msg::LaneRunLaunchResult`].
    pub pending_lane_launches: std::collections::HashSet<String>,
    /// Ticket keys with a `tm merge` launcher child currently in flight.
    /// Populated by [`Msg::ConfirmAccept`]'s handler, cleared by
    /// [`Msg::MergePrResult`]. Gates a second `M` press/confirm for the
    /// same key the way `pending_lane_launches` gates a second `w` press,
    /// now that the merge itself is a watched child rather than a tracked
    /// [`InFlight`] network action (GitHub issue #61).
    pub pending_merge_launches: std::collections::HashSet<String>,
    /// Ticket keys the operator has marked on [`Screen::Board`] for one
    /// batch `tm merge KEY1 KEY2 ...` ([`Msg::ToggleMergeQueue`], GitHub
    /// issue #68). Non-empty, it turns `M` into the batch confirmation
    /// ([`Msg::MergePrAction`]); accepting that confirmation moves every key
    /// into `pending_merge_launches` and clears this set. A `BTreeSet` so
    /// membership and rendering are deterministic; the launch itself orders
    /// keys by board position, not by this set's lexical order.
    pub merge_queue: std::collections::BTreeSet<String>,
    /// Per-ticket lane-run badge state for [`Screen::Board`], keyed by ticket
    /// key. Populated by [`Cmd::LoadLaneRunStatus`], polled every 8th
    /// [`Msg::Tick`] (~2s at the 250ms poll interval), same cadence as
    /// `audit_status`. Empty when the runs DB is unavailable or no ticket has
    /// ever had a lane run.
    pub lane_run_status: HashMap<String, RunIndicator>,
    /// Per-ticket PR bot-watch badge state for [`Screen::Board`], keyed by
    /// ticket key. Populated by [`Cmd::LoadBotWatchStatus`], polled every 8th
    /// [`Msg::Tick`] (~2s at the 250ms poll interval), same cadence as
    /// `audit_status`/`lane_run_status`. Empty when the runs DB is unavailable
    /// or no ticket has ever had a `tm pr watch` run.
    pub bot_watch_status: HashMap<String, BotWatchIndicator>,
    /// Per-ticket `tm review auto` badge state for [`Screen::Board`], keyed by
    /// ticket key. Populated by [`Cmd::LoadAutoReviewStatus`] on the same
    /// cadence as `bot_watch_status`, from the newest `kind = "auto-review"`
    /// run per ticket plus a local pid check (see [`auto_review_indicator`]).
    /// Empty when the runs DB is unavailable or no ticket has ever had an
    /// auto-review round.
    pub auto_review_status: HashMap<String, AutoReviewBadge>,
    /// Per-ticket bugbot-cleanup session badge state for [`Screen::Board`],
    /// keyed by ticket key. Populated by [`Cmd::LoadCleanupStatus`] on the same
    /// cadence, and derived by the *same* [`audit_indicator`] rule as
    /// `audit_status` (a cleanup session is a tmux-hosted interactive session
    /// too -- see `docs/plans/bugbot-watch.md`'s "Board integration"), just
    /// over `kind = "bugbot-cleanup"` runs and `bugbot` windows.
    pub cleanup_status: HashMap<String, AuditStatusEntry>,
    /// Ticket keys with a `tm pr watch` launcher child currently in flight (no
    /// `review-watch` run row recorded yet). Populated by [`Msg::BotsAction`],
    /// cleared by [`Msg::BotWatchLaunchResult`]. Rendered as a starting-style
    /// `bots:` badge, the bot-watch counterpart of `pending_lane_launches`.
    pub pending_bot_watch_launches: std::collections::HashSet<String>,
    /// Whether the browser picker overlay is shown (see
    /// [`Msg::OpenBrowserAction`]).
    pub show_browser_picker: bool,
    /// Index into `browser_picker_options` of the currently highlighted
    /// option.
    pub browser_picker_selected: usize,
    /// The browser picker's option list -- Jira plus the resolved GitHub PR
    /// -- built by [`browser_options_resolved`] once [`Cmd::ResolvePrForTicket`]
    /// reports a PR was found. Empty whenever the picker is closed.
    pub browser_picker_options: Vec<BrowserPickerOption>,
    /// The merge confirmation overlay's pending merge (the `M` key, GitHub
    /// issue #32), or `None` when the overlay is closed. A single `Option`
    /// rather than the `show_*` bool + data pair the pickers use: unlike a
    /// picker's option list, there is no meaningful "data without overlay"
    /// state here -- the overlay being open and a merge being pending are
    /// the same fact.
    pub merge_confirm: Option<MergeConfirm>,
    /// The batch merge confirmation overlay (`M` with a non-empty
    /// [`App::merge_queue`], GitHub issue #68), or `None` when closed. Never
    /// open alongside `merge_confirm` or `lane_confirm`; shares their
    /// confirm/cancel keys.
    pub batch_merge_confirm: Option<BatchMergeConfirm>,
    /// The blocked-launch confirmation overlay's pending lane launch (`w`
    /// on a [`Readiness::Blocked`] card, GitHub issue #62), or `None` when
    /// closed. Shares the confirm/cancel keys with `merge_confirm`; the two
    /// are never open at once, since each overlay makes every other key
    /// inert.
    pub lane_confirm: Option<LaneConfirm>,
    /// The mark-audited confirmation overlay's ticket key (`Y` on a board
    /// card, GitHub issue #193), or `None` when closed. Shares the
    /// confirm/cancel keys with the other confirmation overlays.
    pub audit_mark_confirm: Option<String>,
    /// Tickets queued on [`Screen::Overview`] for a batch merge (`Space`,
    /// GitHub issue #88), each with the repo root its `tm merge` runs in.
    /// Separate from the board's [`App::merge_queue`]: the overview spans
    /// repos, so entries are keyed by `(scope, ticket)` and confirming
    /// fires one `tm merge` per scope. See
    /// [`crate::tui::overview_actions`].
    pub overview_merge_queue:
        std::collections::BTreeMap<crate::runs::overview::TicketKey, std::path::PathBuf>,
    /// The overview's merge confirmation (`M`), or `None` when closed.
    /// Shares the confirm/cancel keys with the board's overlays.
    pub overview_merge_confirm: Option<crate::tui::overview_actions::OverviewMergeConfirm>,
    /// Tickets with an overview-launched `tm merge` child in flight, keyed
    /// by `(scope, ticket)`. Cleared by [`Msg::OverviewMergeResult`].
    pub overview_pending_merges: std::collections::HashSet<crate::runs::overview::TicketKey>,
    /// The configured `status_on_merge` target (see
    /// [`crate::config::Config::status_on_merge`]), threaded in at
    /// construction via [`App::with_status_on_merge`] so
    /// [`merge_pr_resolved`] can show the confirmation's post-merge status
    /// (or "merge only") without the reducer touching config I/O.
    pub status_on_merge: Option<String>,
    /// [`Screen::Retro`]'s ticket list: shipped tickets awaiting a retro
    /// verdict, newest-resolved first. Kept entirely separate from
    /// `columns`/`rank_tickets`, same reasoning as those two.
    pub retro_tickets: Vec<RetroRow>,
    /// Index into `retro_tickets` of the currently highlighted row.
    pub retro_selected: usize,
    /// Whether the defect-severity picker overlay is shown (see
    /// [`Msg::RetroDefectStart`]).
    pub show_retro_severity_picker: bool,
    /// Index into [`RETRO_SEVERITIES`] of the currently highlighted severity.
    pub retro_severity_selected: usize,
    /// Whether the optional note-entry overlay is shown, following severity
    /// selection in the defect flow.
    pub show_retro_note_entry: bool,
    /// The note's in-progress text, built up character by character while
    /// [`App::show_retro_note_entry`] is set. Submitting with this empty
    /// records no note at all, rather than an empty string.
    pub retro_note_draft: String,
    /// The ticket key a defect flow (severity picker, then note entry) is
    /// in progress for. Captured at [`Msg::RetroDefectStart`] rather than
    /// re-read off `retro_selected` at submit time, so the flow still
    /// targets the right ticket even if -- not that anything currently lets
    /// it -- the underlying list were to change out from under it.
    pub retro_action_key: Option<String>,
    /// The severity chosen by [`Msg::RetroSeverityPickerSelect`], carried
    /// through the note-entry step to [`Msg::RetroNoteSubmit`].
    pub retro_pending_severity: Option<RetroSeverity>,
}

impl App {
    /// An app with no tickets, showing the board.
    pub fn new() -> Self {
        Self::default()
    }

    /// The query [`Screen::Board`] fetches its cards with: the active
    /// [`AssigneeFilter`]'s ([`query_for_filter`]) in the ticket view, or
    /// every open epic in the epics view.
    pub fn board_query(&self) -> TicketQuery {
        match self.board_view {
            BoardView::Tickets => query_for_filter(&self.filter, &self.project_key),
            BoardView::Epics => TicketQuery::OpenEpics {
                project_key: self.project_key.clone(),
            },
        }
    }

    /// Set `lane_names`, for threading the board's repo-compatible
    /// `[work.lanes]` names into the board at construction (see
    /// [`App::lane_names`]'s doc comment). Called from `tui::event::run`.
    pub fn with_lane_names(mut self, lane_names: Vec<String>) -> Self {
        self.lane_names = lane_names;
        self
    }

    /// Set `hidden_lane_count` (see that field's doc comment), for threading
    /// how many configured lanes were filtered out for a backend mismatch
    /// into the board at construction, alongside [`Self::with_lane_names`].
    pub fn with_hidden_lane_count(mut self, hidden_lane_count: usize) -> Self {
        self.hidden_lane_count = hidden_lane_count;
        self
    }

    /// Set `status_on_merge` (see that field's doc comment), for threading
    /// the configured post-merge status target into the board at
    /// construction, alongside [`Self::with_lane_names`].
    pub fn with_status_on_merge(mut self, status_on_merge: Option<String>) -> Self {
        self.status_on_merge = status_on_merge;
        self
    }

    /// Whether any confirmation overlay -- single merge, batch merge,
    /// blocked lane launch, or mark audited -- is open, which is what gates
    /// [`crate::tui::keymap::map_key`] down to its confirm/cancel keys.
    pub fn confirm_open(&self) -> bool {
        self.merge_confirm.is_some()
            || self.batch_merge_confirm.is_some()
            || self.lane_confirm.is_some()
            || self.audit_mark_confirm.is_some()
            || self.overview_merge_confirm.is_some()
    }

    /// The currently selected ticket, if any. `selected_row` indexes the
    /// search-filtered column (see [`App::tickets_in_col`]).
    pub fn selected_ticket(&self) -> Option<&TicketSummary> {
        self.tickets_in_col(self.selected_col)
            .get(self.selected_row)
            .copied()
    }

    /// The tickets of board column `col` that pass [`App::epic_filter`]
    /// (GitHub issue #199; ignored in [`BoardView::Epics`]) and match [`App::board_search_query`] (GitHub
    /// issue #152): with an empty query, every ticket the epic filter keeps,
    /// otherwise those that also pass [`search_matches`], in column order. Empty (rather than panicking) if
    /// `col` is out of bounds. `columns` stays the unfiltered source of
    /// truth; selection, movement and rendering all go through this view.
    pub fn tickets_in_col(&self, col: usize) -> Vec<&TicketSummary> {
        let Some(column) = self.columns.get(col) else {
            return Vec::new();
        };
        let query = self.board_search_query.to_lowercase();
        column
            .tickets
            .iter()
            .filter(|t| self.board_view == BoardView::Epics || self.epic_filter.matches(t))
            .filter(|t| query.is_empty() || search_matches(t, &query))
            .collect()
    }

    /// The currently highlighted ticket on [`Screen::Rank`], if any.
    pub fn rank_selected_ticket(&self) -> Option<&TicketSummary> {
        self.rank_tickets.get(self.rank_selected)
    }

    /// Whether a ticket is currently grabbed on [`Screen::Rank`].
    pub fn is_rank_grabbed(&self) -> bool {
        self.rank_grab_origin.is_some()
    }

    /// The currently highlighted row on [`Screen::Retro`], if any.
    pub fn retro_selected_ticket(&self) -> Option<&RetroRow> {
        self.retro_tickets.get(self.retro_selected)
    }

    /// The assignee filter picker's options, in display order: `Me`,
    /// `Unassigned`, `Everyone`, then each cached assignable user.
    pub fn filter_options(&self) -> Vec<AssigneeFilter> {
        let mut options = vec![
            AssigneeFilter::Me,
            AssigneeFilter::Unassigned,
            AssigneeFilter::Everyone,
        ];
        if let Some(users) = &self.assignable_users {
            options.extend(users.iter().cloned().map(AssigneeFilter::User));
        }
        options
    }

    /// The epic filter picker's options, in display order: `All epics`, `No
    /// epic`, then each distinct epic among the loaded cards, sorted by key.
    /// Built from the loaded cards (not an epics query) so it never offers
    /// an epic with no cards on the board; the exceptions are the active
    /// epic, kept even after a refetch empties it so the picker can still
    /// mark it, and the autopilot priority epic (GitHub issue #237), listed
    /// by key alone when no card names it, so `P` can still clear it.
    pub fn epic_options(&self) -> Vec<EpicFilter> {
        let mut epics: Vec<ParentRef> = self
            .columns
            .iter()
            .flat_map(|c| &c.tickets)
            .filter_map(|t| t.epic.clone())
            .collect();
        if let EpicFilter::Epic(active) = &self.epic_filter {
            epics.push(active.clone());
        }
        // Pushed last so the stable sort keeps a card's titled copy first
        // and the dedup drops this key-only one.
        for key in [self.autopilot_epic(), self.merge_epic()]
            .into_iter()
            .flatten()
        {
            epics.push(ParentRef {
                key: key.to_string(),
                summary: String::new(),
            });
        }
        epics.sort_by(|a, b| a.key.cmp(&b.key));
        epics.dedup_by(|a, b| a.key == b.key);

        let mut options = vec![EpicFilter::All, EpicFilter::NoEpic];
        options.extend(epics.into_iter().map(EpicFilter::Epic));
        options
    }

    /// The board scope's autopilot priority epic, from the latest loaded
    /// autopilot status (GitHub issue #237).
    pub fn autopilot_epic(&self) -> Option<&str> {
        let scope = self.autopilot_scope.as_deref()?;
        crate::tui::autopilot::status_for(self, scope)?
            .priority_epic
            .as_deref()
    }

    /// The board scope's merge epic (GitHub issue #247), as last loaded
    /// with the autopilot status.
    pub fn merge_epic(&self) -> Option<&str> {
        let scope = self.autopilot_scope.as_deref()?;
        crate::tui::autopilot::status_for(self, scope)?
            .merge_epic
            .as_deref()
    }

    /// The assign picker's option list: `Me` and `Unassign` always, then
    /// every cached assignable user (the same lazily fetched
    /// [`App::assignable_users`] cache the filter picker uses).
    pub fn assign_options(&self) -> Vec<AssignChoice> {
        let mut options = vec![AssignChoice::Me, AssignChoice::Unassign];
        if let Some(users) = &self.assignable_users {
            options.extend(users.iter().cloned().map(AssignChoice::User));
        }
        options
    }

    /// The run cards in `self.runs` whose status is `RUN_COLUMNS[col]` and
    /// which pass the active kind/scope view filters (GitHub issue #25),
    /// preserving `self.runs`' order. Empty (rather than panicking) if `col`
    /// is out of bounds.
    pub fn runs_in_col(&self, col: usize) -> Vec<&RunCard> {
        let Some(status) = RUN_COLUMNS.get(col) else {
            return Vec::new();
        };
        self.runs
            .iter()
            .filter(|c| c.status == *status)
            .filter(|c| {
                self.runs_kind_filter
                    .as_deref()
                    .is_none_or(|kind| c.kind == kind)
            })
            .filter(|c| {
                self.runs_scope_filter
                    .as_deref()
                    .is_none_or(|scope| c.scope == scope)
            })
            .collect()
    }

    /// Indices into [`App::overview_rows`] of the rows in `stage`, in queue
    /// order: one column of [`OverviewLayout::Columns`].
    pub fn overview_rows_in_stage(&self, stage: crate::runs::overview::Stage) -> Vec<usize> {
        (0..self.overview_rows.len())
            .filter(|&i| self.overview_rows[i].stage == stage)
            .collect()
    }

    /// The currently highlighted row on [`Screen::Overview`], if any.
    pub fn selected_overview_row(&self) -> Option<&crate::runs::overview::OverviewRow> {
        self.overview_rows.get(self.overview_selected)
    }

    /// The currently highlighted run card on [`Screen::Runs`], if any.
    pub fn selected_run_card(&self) -> Option<&RunCard> {
        self.runs_in_col(self.runs_selected_col)
            .into_iter()
            .nth(self.runs_selected_row)
    }
}

/// Every event the reducer can react to.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    /// Move the current selection/scroll up.
    Up,
    /// Move the current selection/scroll down.
    Down,
    /// Move the selected board column left. Ignored on non-board screens.
    Left,
    /// Move the selected board column right. Ignored on non-board screens.
    Right,
    /// Activate the current selection.
    Enter,
    /// Go back to the previous screen, or quit from the board.
    Back,
    /// Reload the ticket list.
    Refresh,
    /// Open the selected ticket's URL in a browser directly, with no PR
    /// lookup. Bound to `O` on every screen, and to `o` on every screen
    /// *except* [`Screen::Board`] (where `o` instead maps to
    /// [`Msg::OpenBrowserAction`]) -- see [`crate::tui::keymap::map_key`]'s
    /// doc comment for the full split.
    OpenInBrowser,
    /// The `o` key was pressed on [`Screen::Board`] for the selected ticket:
    /// resolve whether it has an open GitHub PR (via
    /// [`Cmd::ResolvePrForTicket`]) before deciding whether to show the
    /// browser picker or open Jira directly, per
    /// [`browser_options_resolved`]'s precedence. A no-op when no ticket is
    /// selected, mirroring [`Msg::OpenInBrowser`].
    OpenBrowserAction,
    /// [`Cmd::ResolvePrForTicket`] finished: `pr` is `Some` when an open
    /// GitHub PR was found for `key`, `None` otherwise (no PR yet, or `gh`/the
    /// repo couldn't be resolved -- degrading to "no PR" rather than an error,
    /// per [`crate::tui::event::TuiDeps`]'s leniency stance). `jira_url` is
    /// carried through from the keypress rather than re-read off the ticket,
    /// so this resolves correctly even if the selection has moved on by the
    /// time `gh` answers.
    BrowserOptionsResolved {
        /// Ticket key the lookup was for.
        key: String,
        /// The ticket's Jira URL, captured at keypress time.
        jira_url: String,
        /// The resolved PR, if any.
        pr: Option<crate::github::pr::PrInfo>,
        /// A status-line note to surface alongside the resolution, if the
        /// lookup degraded in a way the user should know about (currently:
        /// the bounded `gh pr list` call timed out -- see
        /// [`crate::tui::event::resolve_pr_for_ticket`]). `None` for the
        /// ordinary "found a PR" / "no PR yet" outcomes, which need no
        /// explanation beyond the picker or the direct Jira open itself.
        note: Option<String>,
    },
    /// Move the browser picker's highlighted option up.
    BrowserPickerUp,
    /// Move the browser picker's highlighted option down.
    BrowserPickerDown,
    /// Open the browser picker's highlighted option's URL, and close the
    /// picker.
    BrowserPickerSelect,
    /// Close the browser picker without opening anything.
    BrowserPickerClose,
    /// The `M` key on [`Screen::Board`] (GitHub issue #32): resolve the
    /// selected ticket's open GitHub PR ([`Cmd::ResolvePrForMerge`]) ahead
    /// of the merge confirmation overlay. Like [`Msg::OpenBrowserAction`],
    /// never merges anything directly -- [`Msg::MergePrResolved`] decides
    /// between the confirmation overlay and a status-line "no open PR"
    /// message, and only [`Msg::ConfirmAccept`] can start the merge itself.
    /// A no-op when no ticket is selected. Deliberately ungated by
    /// column/status, like the `a` audit key: the PR resolution itself is
    /// the authority on whether there is anything to merge. With a
    /// non-empty [`App::merge_queue`] it instead opens the batch
    /// confirmation ([`BatchMergeConfirm`], GitHub issue #68) with no lookup.
    MergePrAction,
    /// The `Space` key on [`Screen::Board`] (GitHub issue #68): flip the
    /// selected ticket in or out of [`App::merge_queue`]. A no-op when no
    /// ticket is selected or a confirmation overlay is open; a status-line
    /// message only when the ticket's merge is already in
    /// [`App::pending_merge_launches`].
    ToggleMergeQueue,
    /// [`Cmd::ResolvePrForMerge`] finished: `pr`/`repo_root` are `Some`
    /// when an open GitHub PR was found for `key` (the executor always
    /// sets both or neither), `None` otherwise -- which covers "no PR
    /// yet", "PR already merged or closed" (the lookup only lists open
    /// PRs), and every `gh`/repo-resolution failure, all inert per the
    /// issue's acceptance criteria. `Some` opens the confirmation
    /// overlay; `None` is a status-line message only.
    MergePrResolved {
        /// Ticket key the lookup was for.
        key: String,
        /// The resolved open PR, if any.
        pr: Option<crate::github::pr::PrInfo>,
        /// The repo root the lookup ran against, carried into
        /// [`MergeConfirm`] so the merge targets the same repository.
        repo_root: Option<std::path::PathBuf>,
        /// A status-line note when the lookup degraded in a way the user
        /// should know about (the bounded `gh pr list` call timing out),
        /// mirroring [`Msg::BrowserOptionsResolved`]'s `note`.
        note: Option<String>,
        /// The resolved PR's stack, carried into [`MergeConfirm::chain`].
        chain: Option<crate::work::stack::StackChain>,
    },
    /// Accept whichever confirmation overlay is open: for a pending merge,
    /// close it and start the merge ([`Cmd::LaunchMerge`], `tm merge <key>`
    /// as a watched child -- GitHub issue #61); for a pending blocked lane
    /// launch ([`LaneConfirm`]), close it and launch as `w` would have for
    /// a ready ticket. A no-op when no confirmation is pending.
    ConfirmAccept,
    /// Close whichever confirmation overlay is open without acting;
    /// everything is left untouched.
    ConfirmCancel,
    /// The merge confirmation's second choice (GitHub issue #273): merge
    /// only the selected PR, into its open parent's branch, instead of the
    /// whole stack. A no-op unless a [`MergeConfirm`] with parents is open.
    ConfirmAlternate,
    /// [`Cmd::LaunchMerge`] finished, successfully or not; `message` carries
    /// the full status-line outcome either way (`tm merge`'s own summary --
    /// rebase, push, `gh pr merge`, `status_on_merge` -- on success, or its
    /// stderr snippet on failure, e.g. a conflict handed back to the merge
    /// tmux window). `merged` additionally refetches the board's tickets so
    /// a transitioned ticket moves column (or, on the GitHub backend, a
    /// closed one leaves the board) without waiting for a manual refresh.
    /// Also clears every one of `keys` from [`App::pending_merge_launches`].
    MergePrResult {
        /// Ticket keys the merge was for (more than one for a batch).
        keys: Vec<String>,
        /// Whether the merge itself succeeded.
        merged: bool,
        /// The status-line outcome text.
        message: String,
    },
    /// The outcome of an overview-launched [`Cmd::LaunchMergeIn`] (GitHub
    /// issue #88): [`Msg::MergePrResult`] plus the scope, since the
    /// overview's in-flight set is keyed by `(scope, ticket)`. A merge
    /// reloads the overview.
    OverviewMergeResult {
        /// The scope the merged tickets belong to.
        scope: String,
        /// Ticket keys the `tm merge` child was given.
        keys: Vec<String>,
        /// Whether the merge succeeded.
        merged: bool,
        /// The status-line outcome text.
        message: String,
    },
    /// Toggle the help overlay.
    ToggleHelp,
    /// Quit the application.
    Quit,
    /// Open the assignee filter picker overlay. Only meaningful on
    /// [`Screen::Board`]; [`crate::tui::keymap::map_key`] only ever emits
    /// this from there.
    OpenFilterPicker,
    /// Move the filter picker's highlighted option up.
    FilterPickerUp,
    /// Move the filter picker's highlighted option down.
    FilterPickerDown,
    /// Apply the filter picker's highlighted option and close the picker.
    FilterPickerSelect,
    /// Close the filter picker without changing the active filter.
    FilterPickerClose,
    /// Open the epic filter picker overlay (GitHub issue #199). Only
    /// meaningful on [`Screen::Board`]; [`crate::tui::keymap::map_key`] only
    /// ever emits this from there.
    OpenEpicPicker,
    /// Move the epic picker's highlighted option up.
    EpicPickerUp,
    /// Move the epic picker's highlighted option down.
    EpicPickerDown,
    /// Apply the epic picker's highlighted option and close the picker.
    EpicPickerSelect,
    /// Close the epic picker without changing the active epic filter.
    EpicPickerClose,
    /// `P` in the epic picker (GitHub issue #237): mark the highlighted
    /// epic as the board scope's autopilot priority epic, or clear it on
    /// the already-marked epic or `All epics`. Never changes the view
    /// filter or the autopilot flag. See
    /// [`crate::tui::autopilot::prioritize_epic`].
    EpicPickerPrioritize,
    /// `m` in the board's epic picker: set or clear the scope's merge epic
    /// (GitHub issue #247); see [`crate::tui::merge_queue::set_epic_from_picker`].
    EpicPickerMergeEpic,
    /// `Q` on the board or the overview: open [`Screen::MergeQueue`].
    OpenMergeQueue,
    /// `+` on the board or the overview: add the highlighted ticket to the
    /// merge queue, or remove it.
    QueueTicketAction,
    /// `Space`/`Enter` on [`Screen::MergeQueue`]: grab or drop a row.
    MergeQueueGrabToggle,
    /// `x` on [`Screen::MergeQueue`]: remove the highlighted row.
    MergeQueueRemove,
    /// `E` on [`Screen::MergeQueue`]: clear the scope's merge epic.
    MergeQueueClearEpic,
    /// [`Cmd::LoadMergeQueue`] finished.
    MergeQueueLoaded(Result<Vec<crate::tui::merge_queue::ScopeQueue>, String>),
    /// A merge queue write ([`Cmd::ToggleQueuedMerge`],
    /// [`Cmd::MoveQueuedMerge`], [`Cmd::RemoveQueuedMerge`],
    /// [`Cmd::SetMergeEpic`]) finished.
    MergeQueueChanged(Result<crate::tui::merge_queue::Change, String>),
    /// Enter board search mode (GitHub issue #152): every printable key now
    /// edits [`App::board_search_query`] until [`Msg::SearchSubmit`] or
    /// [`Msg::SearchCancel`]. Only meaningful on [`Screen::Board`];
    /// [`crate::tui::keymap::map_key`] only ever emits this from there.
    StartSearch,
    /// Append `char` to the board search query, narrowing the visible cards.
    SearchChar(char),
    /// Remove the last character of the board search query. A no-op (still
    /// in search mode) when the query is already empty.
    SearchBackspace,
    /// Leave search mode, keeping the query applied.
    SearchSubmit,
    /// Leave search mode and clear the query, showing every card again.
    SearchCancel,
    /// Open the board's broadcast input (GitHub issue #225), or report
    /// [`App::broadcast_unavailable`] when broadcasting can't work.
    StartBroadcast,
    /// Append `char` to [`App::broadcast_draft`].
    BroadcastChar(char),
    /// Remove the last character of [`App::broadcast_draft`].
    BroadcastBackspace,
    /// Close the input and send the trimmed draft as [`Cmd::Broadcast`].
    /// An empty draft sends nothing.
    BroadcastSubmit,
    /// Close the input and discard the draft.
    BroadcastCancel,
    /// A [`Cmd::Broadcast`] finished; carries the status-line result (who
    /// received it, or why it failed).
    BroadcastFinished(String),
    /// Assignable users for the picker finished loading.
    AssignableUsersLoaded(Vec<JiraUser>),
    /// Assignable users failed to load.
    AssignableUsersFailed(String),
    /// Open the assign picker overlay on the selected ticket. Only
    /// meaningful on [`Screen::Board`]; a no-op when nothing is selected.
    OpenAssignPicker,
    /// Move the assign picker's highlighted option up.
    AssignPickerUp,
    /// Move the assign picker's highlighted option down.
    AssignPickerDown,
    /// Apply the assign picker's highlighted choice and close the picker.
    AssignPickerSelect,
    /// Close the assign picker without changing the ticket's assignee.
    AssignPickerClose,
    /// The outcome of a successful [`Cmd::AssignTicket`]: `key` is now
    /// assigned to `assignee` (a display name), or unassigned when `None`.
    /// Updates the card in place -- assignee never changes a card's column,
    /// so no refetch is needed.
    AssignApplied {
        /// Key of the ticket that was assigned.
        key: String,
        /// Display name of the new assignee, or `None` when unassigned.
        assignee: Option<String>,
    },
    /// [`Cmd::AssignTicket`] failed; the message goes to the status line.
    AssignFailed(String),
    /// The ticket list finished loading.
    TicketsLoaded(Vec<TicketSummary>),
    /// The ticket list failed to load.
    TicketsFailed(String),
    /// A ticket search hit [`crate::jira::client::MAX_SEARCH_PAGES`] with
    /// more matches still unfetched, so the screen is showing a truncated
    /// list. Emitted alongside (after) the load message rather than folded
    /// into it: truncation is a warning about the results, not a different
    /// kind of result, and every loaded-list handler stays untouched.
    SearchTruncated {
        /// How many tickets were actually fetched and are on screen.
        shown: usize,
    },
    /// A board fetch loaded its tickets, but a readiness input (blockers or
    /// the PR list) couldn't be fetched, so some cards show
    /// [`Readiness::Unknown`], or the epics couldn't be fetched, so no card
    /// shows an epic line. Emitted after the load message, like
    /// [`Msg::SearchTruncated`], and carries the status-line note.
    BoardDegraded(String),
    /// Transitions for the selected ticket finished loading.
    TransitionsLoaded(Vec<Transition>),
    /// Transitions for the selected ticket failed to load.
    TransitionsFailed(String),
    /// A transition was successfully applied.
    TransitionApplied {
        /// Key of the ticket that was transitioned.
        key: String,
        /// New status name after the transition.
        status: String,
        /// New status category key after the transition, used to regroup
        /// the ticket into the right board column.
        status_category: String,
    },
    /// A transition failed to apply.
    TransitionFailed(String),
    /// Open the priority (stack-rank) screen. Only meaningful on
    /// [`Screen::Board`]; [`crate::tui::keymap::map_key`] only ever emits
    /// this from there.
    OpenRank,
    /// The rank screen's ticket list finished loading.
    RankTicketsLoaded(Vec<TicketSummary>),
    /// The rank screen's ticket list failed to load.
    RankTicketsFailed(String),
    /// Grab the highlighted ticket on the rank screen, or drop it if it's
    /// already grabbed. A no-op when the rank list is empty.
    RankGrabToggle,
    /// A rank reorder was successfully applied.
    RankApplied(String),
    /// A rank reorder failed to apply.
    RankFailed(String),
    /// A poll timeout elapsed with no key pressed. Only meaningful on
    /// [`Screen::Runs`]; ignored on every other screen.
    Tick,
    /// The runs kanban board finished loading.
    RunsLoaded(Vec<RunCard>),
    /// The runs kanban board failed to load.
    RunsFailed(String),
    /// The run detail window's data finished loading.
    RunDetailLoaded(Box<RunDetail>),
    /// The run detail window's data failed to load. Closes the overlay if
    /// nothing had loaded yet (`run_detail == None`); a refresh failure
    /// after a successful load leaves the loaded content up.
    RunDetailFailed(String),
    /// The `v` key was pressed on [`Screen::Board`] for the selected ticket:
    /// open the run detail overlay on its latest run (any `kind`), per
    /// `docs/plans/board-run-detail.md`'s "Decisions" section. A no-op when
    /// no ticket is selected. On [`Screen::Overview`] (GitHub issue #87) it
    /// opens the highlighted row's run instead, by id.
    ViewRunAction,
    /// The `L` key was pressed on [`Screen::Board`] for the selected ticket:
    /// open its latest run's log file (see [`Cmd::ViewLogs`]). A no-op when
    /// no ticket is selected. On [`Screen::Overview`] (GitHub issue #87) it
    /// pages the highlighted row's run log instead ([`Cmd::ViewRunLogs`]).
    ViewLogsAction,
    /// The `B` key was pressed on [`Screen::Overview`] (GitHub issue #87,
    /// ADR-0009 decision 6): open `tm board` in the highlighted row's repo
    /// root, in a new tmux window ([`Cmd::OpenBoardWindow`]). Disabled with a
    /// status-line reason when the row's repo root is unresolved.
    OpenBoardAction,
    /// The outcome of [`Cmd::OpenBoardWindow`], as a status-line message.
    OpenBoardResult(String),
    /// The outcome of [`Cmd::ViewLogs`], already rendered to a
    /// human-readable status-line message -- mirrors
    /// [`Msg::AuditActionResult`]'s single-string-variant shape.
    LogsActionResult(String),
    /// The `V` key was pressed on [`Screen::Board`] for the selected ticket:
    /// open its worktree in `vdiff` for review, per
    /// `docs/plans/board-vdiff-review-loop.md`'s "Decisions" section. A
    /// no-op when no ticket is selected; degrades to a status-line message
    /// (via [`view_diff_action`]) when the ticket has no lane run, rather
    /// than emitting [`Cmd::ViewDiff`] with nothing to launch.
    ViewDiffAction,
    /// The outcome of [`Cmd::ViewDiff`], already rendered to a
    /// human-readable status-line message -- mirrors
    /// [`Msg::LogsActionResult`]'s single-string-variant shape.
    DiffActionResult(String),
    /// The `F` key was pressed on [`Screen::Board`] for the selected ticket:
    /// dispatch a fix pass over the review comments captured for it in
    /// `vdiff`, per `docs/plans/board-vdiff-review-loop.md`. A no-op when no
    /// ticket is selected; degrades to a status-line message (via
    /// [`review_fix_action`]) when the ticket has no lane run, rather than
    /// spawning `tm review fix` with no worktree to run it in.
    ReviewFixAction,
    /// The outcome of [`Cmd::LaunchReviewFix`] for `key`: a watched-child
    /// spawn through the same [`crate::tui::launcher::LaneLauncher`] seam
    /// [`Msg::LaneRunLaunchResult`]/[`Msg::BotWatchLaunchResult`] use.
    /// `Ok(())` means `tm review fix <key>` exited zero (the fix pass is
    /// dispatched and detached); `Err` carries its stderr, e.g. "no comments
    /// captured" or "no lane run for `<key>`".
    ReviewFixLaunchResult {
        /// Ticket key the fix pass was dispatched for.
        key: String,
        /// Outcome of the watched launcher child.
        result: Result<(), String>,
    },
    /// A reap pass completed, having reaped `0` reports as a no-op status
    /// line.
    RunsReaped(usize),
    /// The `a` key was pressed on [`Screen::Board`] for the selected ticket:
    /// attach to its `tm-<scope>-<key>` session if its `audit` window is live,
    /// otherwise launch a new one. See [`audit_action`].
    AuditAction,
    /// The `s` key was pressed on [`Screen::Board`]: attach to the selected
    /// ticket's `tm-<scope>-<key>` session, whatever is in it. See [`session_action`].
    SessionAction,
    /// The `m` key was pressed on [`Screen::Board`]: ensure the selected
    /// ticket's session holds the configured `[work.manual]` window layout,
    /// then attach. See [`manual_session_action`].
    ManualSessionAction,
    /// The `s` key was pressed on [`Screen::Runs`]: attach to the
    /// highlighted run card's ticket session, resolving the session slug
    /// from the run's own recorded scope (GitHub issue #25). See
    /// [`run_session_action`].
    RunSessionAction,
    /// `Tab` on [`Screen::Runs`] or [`Screen::Overview`]: switch to the
    /// other one, keeping the highlighted ticket (ADR-0009 decision 2).
    ToggleOverview,
    /// `c` on [`Screen::Overview`]: switch between the attention queue and
    /// lifecycle columns, keeping the highlighted ticket (GitHub issue #85).
    ToggleOverviewLayout,
    /// [`Screen::Overview`]'s rows finished loading. A load failure
    /// reuses [`Msg::RunsFailed`]: both read the same run store.
    OverviewLoaded(Vec<crate::runs::overview::OverviewRow>),
    /// [`Screen::Overview`]'s system header was sampled (GitHub issue #86).
    SystemLoaded(crate::runs::system::SystemHeader),
    /// `P` on [`Screen::Board`] or [`Screen::Overview`]: flip autopilot for
    /// the board's scope or the highlighted row's (GitHub issue #116).
    ToggleAutopilot,
    /// [`Cmd::ToggleAutopilot`] finished.
    AutopilotToggled {
        /// The scope whose flag was written.
        scope: String,
        /// The value written.
        enabled: bool,
        /// The store error, if the write failed.
        result: Result<(), String>,
    },
    /// [`Cmd::SetAutopilotEpic`] finished.
    AutopilotEpicSet {
        /// The scope whose epic was written.
        scope: String,
        /// The epic written; `None` cleared it.
        epic: Option<String>,
        /// The store error, if the write failed.
        result: Result<(), String>,
    },
    /// [`Cmd::LoadAutopilotStatus`] finished, or failed with the store
    /// error.
    AutopilotStatusLoaded(Result<Vec<crate::work::autopilot::AutopilotStatus>, String>),
    /// The autopilot host thread finished one tick.
    AutopilotTicked(crate::work::autopilot::TickOutcome),
    /// The `f` key was pressed on [`Screen::Runs`]: advance the kind view
    /// filter to the next distinct kind among the loaded runs (then back to
    /// unfiltered). See [`cycle_run_kind_filter`].
    CycleRunKindFilter,
    /// The `F` key was pressed on [`Screen::Runs`]: advance the scope view
    /// filter, like [`Msg::CycleRunKindFilter`] but over recorded scopes.
    /// See [`cycle_run_scope_filter`].
    CycleRunScopeFilter,
    /// The outcome of [`Cmd::AttachSession`] when it came from
    /// [`Msg::SessionAction`], as a ready-to-display status line.
    SessionAttachResult(String),
    /// [`Cmd::LoadAuditStatus`] finished loading, replacing
    /// `app.audit_status` wholesale.
    AuditStatusLoaded(HashMap<String, AuditStatusEntry>),
    /// The outcome of [`Cmd::LaunchAudit`] or [`Cmd::AttachSession`], already
    /// rendered to a human-readable status-line message (e.g. `launched
    /// audit for PROJ-1 -- press a to attach`, or `detached from
    /// tm-proj-proj-1`). Kept as a single string variant (mirroring
    /// [`Msg::RankApplied`]/[`Msg::TicketsFailed`]'s reuse pattern) rather
    /// than a dedicated success/failure pair, since every outcome is purely
    /// a status-line update from `update`'s point of view.
    AuditActionResult(String),
    /// The `W` key was pressed on [`Screen::Board`]: open a change
    /// walkthrough of the selected ticket's lane PR (GitHub issue #210). See
    /// [`walkthrough_action`].
    WalkthroughAction,
    /// The outcome of [`Cmd::LaunchWalkthrough`], already rendered as the
    /// status-line text: the launch, or why there was nothing to walk
    /// through. Single-string for the same reason [`Msg::AuditActionResult`]
    /// is.
    WalkthroughActionResult(String),
    /// The `c` key was pressed on [`Screen::Board`]: launch (or re-attach to)
    /// the scope's single ticket-creation session (GitHub issue #15).
    ///
    /// Keyless and unconditional, unlike [`Msg::AuditAction`]: no ticket is
    /// selected into it, and there is no polled per-ticket liveness map to
    /// consult for a keyless session — [`crate::work::create::launch_create`]
    /// resolves already-running from one `list_windows` snapshot at launch
    /// time, and the board answers that outcome by attaching either way.
    CreateAction,
    /// The outcome of [`Cmd::LaunchCreate`], already rendered to a
    /// human-readable status-line message. Kept as a single string variant
    /// for the same reason [`Msg::AuditActionResult`] is.
    CreateActionResult(String),
    /// The `w` key was pressed on [`Screen::Board`] for the selected ticket:
    /// launch a lane run for it, per [`lane_run_action`]'s precedence rule
    /// (already-active guard, zero/one/many configured lanes).
    LaneRunAction,
    /// The `Y` key was pressed on [`Screen::Board`] for the selected ticket:
    /// ask to record a passing audit verdict for it by hand, with no audit
    /// session (GitHub issue #193). See [`mark_audited_action`].
    MarkAuditedAction,
    /// [`Cmd::RecordAudit`] succeeded: report it and refresh the board so
    /// the card's readiness marker reflects the new verdict.
    AuditMarked {
        /// Ticket key the verdict was recorded for.
        key: String,
    },
    /// [`Cmd::RecordAudit`] failed, with the status-line message.
    AuditMarkFailed(String),
    /// Move the lane picker's highlighted lane up.
    LanePickerUp,
    /// Move the lane picker's highlighted lane down.
    LanePickerDown,
    /// Launch a lane run for the selected ticket using the picker's
    /// highlighted lane, and close the picker.
    LanePickerSelect,
    /// Close the lane picker without launching anything.
    LanePickerClose,
    /// The outcome of [`Cmd::LaunchLaneRun`] for `key`: removes it from
    /// `pending_lane_launches` and sets a human-readable status-line message
    /// either way.
    LaneRunLaunchResult {
        /// Ticket key the launch was for.
        key: String,
        /// `Ok(())` if the launcher child exited zero (the run row now
        /// exists; badge polling takes over), `Err` with a status-line
        /// message otherwise.
        result: Result<(), String>,
    },
    /// [`Cmd::LoadLaneRunStatus`] finished loading, replacing
    /// `app.lane_run_status` wholesale.
    LaneRunStatusLoaded(HashMap<String, RunIndicator>),
    /// [`Cmd::LoadBotWatchStatus`] finished loading, replacing
    /// `app.bot_watch_status` wholesale.
    BotWatchStatusLoaded(HashMap<String, BotWatchIndicator>),
    /// [`Cmd::LoadAutoReviewStatus`] finished loading, replacing
    /// `app.auto_review_status` wholesale.
    AutoReviewStatusLoaded(HashMap<String, AutoReviewBadge>),
    /// [`Cmd::LoadCleanupStatus`] finished loading, replacing
    /// `app.cleanup_status` wholesale.
    CleanupStatusLoaded(HashMap<String, AuditStatusEntry>),
    /// The `b` key was pressed on [`Screen::Board`] for the selected ticket:
    /// attach to its live cleanup session, launch one, or arm a PR bot
    /// watcher, per [`bots_action`]'s precedence rule.
    BotsAction,
    /// The outcome of [`Cmd::LaunchCleanup`] or of attaching to a cleanup
    /// session, already rendered to a human-readable status-line message.
    /// Kept as a single string variant for the same reason
    /// [`Msg::AuditActionResult`] is.
    BotsActionResult(String),
    /// The outcome of [`Cmd::LaunchBotWatch`] for `key`: removes it from
    /// `pending_bot_watch_launches` and sets a human-readable status-line
    /// message either way.
    BotWatchLaunchResult {
        /// Ticket key the watcher was armed for.
        key: String,
        /// `Ok(())` if `tm pr watch` exited zero (the watcher is detached and
        /// its run row now exists; badge polling takes over), `Err` with its
        /// stderr otherwise (e.g. no open PR, or already watching).
        result: Result<(), String>,
    },
    /// Switch [`Screen::Board`] between [`BoardView::Tickets`] and
    /// [`BoardView::Epics`], clearing the shown cards and refetching under
    /// the new view.
    ToggleEpicsView,
    /// Open the retro board. Only meaningful on [`Screen::Board`];
    /// [`crate::tui::keymap::map_key`] only ever emits this from there.
    OpenRetro,
    /// The retro board's ticket list finished loading (already filtered
    /// against recorded retro verdicts, and enriched with run cost/model
    /// info -- see [`crate::tui::event::fetch_retro_tickets`]).
    RetroTicketsLoaded(Vec<RetroRow>),
    /// The retro board's ticket list failed to load.
    RetroTicketsFailed(String),
    /// The `d` key was pressed on [`Screen::Retro`] for the highlighted
    /// ticket: begin the defect flow by opening the severity picker. A
    /// no-op when nothing is highlighted.
    RetroDefectStart,
    /// Move the severity picker's highlighted option up.
    RetroSeverityPickerUp,
    /// Move the severity picker's highlighted option down.
    RetroSeverityPickerDown,
    /// Confirm the severity picker's highlighted option and move on to the
    /// (optional) note-entry step.
    RetroSeverityPickerSelect,
    /// Cancel the defect flow from the severity picker, discarding it
    /// entirely -- the ticket stays on the board, no verdict recorded.
    RetroSeverityPickerClose,
    /// Append `char` to the in-progress note.
    RetroNoteChar(char),
    /// Remove the last character of the in-progress note.
    RetroNoteBackspace,
    /// Submit the defect flow: record [`RetroVerdict::Defect`] with the
    /// chosen severity and whatever note text has been typed (empty ->
    /// `None`).
    RetroNoteSubmit,
    /// Cancel the defect flow from the note-entry step, discarding it
    /// entirely -- same effect as [`Msg::RetroSeverityPickerClose`], one
    /// step later.
    RetroNoteCancel,
    /// The `c` key was pressed on [`Screen::Retro`] for the highlighted
    /// ticket: record [`RetroVerdict::Clean`] directly, no picker. A no-op
    /// when nothing is highlighted.
    RetroMarkClean,
    /// [`Cmd::RecordRetro`] succeeded: drop `key` from `retro_tickets` (it
    /// now has a verdict) and report it in the status line.
    RetroRecorded {
        /// Ticket key the verdict was recorded for.
        key: String,
        /// The verdict that was recorded.
        verdict: RetroVerdict,
    },
    /// [`Cmd::RecordRetro`] failed: the ticket stays in `retro_tickets`
    /// (nothing was written), and the error is reported in the status line.
    RetroFailed(String),
}

/// I/O the caller should perform as a result of [`update`].
///
/// `update` itself never performs I/O; it only describes what should happen.
/// The caller (`crate::tui::event`) executes each `Cmd` and feeds the
/// resulting `Msg` back through `update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Fetch tickets matching `query`, built by [`App::board_query`] from the
    /// board's active [`BoardView`] and [`AssigneeFilter`].
    FetchTickets {
        /// The query to search with.
        query: TicketQuery,
    },
    /// Fetch assignable users for `project`, for the filter picker.
    FetchAssignableUsers {
        /// Project key to list assignable users for.
        project: String,
    },
    /// Change `key`'s assignee per `choice`. [`AssignChoice::Me`] is
    /// resolved in the executor via
    /// [`crate::ticketing::provider::TicketProvider::myself`], which is
    /// backend-correct under both Jira and GitHub and yields a display name
    /// for the card; the CLI's cached-accountId fast path is deliberately
    /// not used here.
    AssignTicket {
        /// Ticket key to (un)assign.
        key: String,
        /// Who to assign it to.
        choice: AssignChoice,
    },
    /// Fetch the workflow transitions available on `key`.
    FetchTransitions {
        /// Ticket key to fetch transitions for.
        key: String,
    },
    /// Apply `transition_id` to `key`.
    ApplyTransition {
        /// Ticket key to transition.
        key: String,
        /// ID of the transition to apply.
        transition_id: String,
    },
    /// Open `url` in the user's default browser.
    OpenUrl(String),
    /// Fetch every open ticket in the project, in Jira backlog rank order,
    /// for [`Screen::Rank`].
    FetchRankTickets {
        /// The query to search with, always [`TicketQuery::Ranked`].
        query: TicketQuery,
    },
    /// Re-rank `key` relative to `anchor`.
    RankTicket {
        /// Ticket key to move.
        key: String,
        /// Where to move it to.
        anchor: RankAnchor,
    },
    /// Reload [`Screen::Runs`]'s kanban board from the run store.
    LoadRuns,
    /// Reload [`Screen::Overview`]'s rows from the run store.
    LoadOverview,
    /// Sample [`Screen::Overview`]'s system header (GitHub issue #86).
    LoadSystem,
    /// Read each scope's autopilot status from runs.db (GitHub issue #116).
    LoadAutopilotStatus {
        /// The scopes to read, in display order.
        scopes: Vec<String>,
    },
    /// Write `scope`'s runs.db autopilot flag. Turning it on also asks the
    /// host thread to tick now rather than at its next interval.
    ToggleAutopilot {
        /// The scope to write.
        scope: String,
        /// The value to write.
        enabled: bool,
    },
    /// Write `scope`'s runs.db autopilot priority epic (GitHub issue
    /// #237); `None` clears it. Leaves the on/off flag alone.
    SetAutopilotEpic {
        /// The scope to write.
        scope: String,
        /// The epic key to write, or `None` to clear.
        epic: Option<String>,
    },
    /// Read the merge queues of `scopes` (and, with `all`, every scope
    /// with queued merges); reports [`Msg::MergeQueueLoaded`].
    LoadMergeQueue {
        /// The scopes to read.
        scopes: Vec<String>,
        /// Also read every other scope with queued merges.
        all: bool,
    },
    /// Remove `ticket` from `scope`'s merge queue, or add it (recording
    /// `repo_dir`, else the board's repo, as the scope's checkout);
    /// reports [`Msg::MergeQueueChanged`].
    ToggleQueuedMerge {
        /// The scope.
        scope: String,
        /// Ticket key.
        ticket: String,
        /// The scope's checkout, when the caller knows it.
        repo_dir: Option<std::path::PathBuf>,
    },
    /// Move `ticket` to `index` in `scope`'s merge queue; reports
    /// [`Msg::MergeQueueChanged`].
    MoveQueuedMerge {
        /// The scope.
        scope: String,
        /// Ticket key.
        ticket: String,
        /// Its new 0-based place.
        index: usize,
    },
    /// Remove `ticket` from `scope`'s merge queue; reports
    /// [`Msg::MergeQueueChanged`].
    RemoveQueuedMerge {
        /// The scope.
        scope: String,
        /// Ticket key.
        ticket: String,
    },
    /// Set or clear `scope`'s merge epic; reports
    /// [`Msg::MergeQueueChanged`].
    SetMergeEpic {
        /// The scope.
        scope: String,
        /// The new merge epic, or `None` to clear it.
        epic: Option<String>,
    },
    /// Replace the scopes the autopilot host thread ticks.
    SetAutopilotTargets(Vec<crate::work::autopilot::AutopilotTarget>),
    /// Load the full detail (including its event timeline) of one run, for
    /// the run detail floating window.
    LoadRunDetail {
        /// Row id of the run to load.
        run_id: i64,
    },
    /// Load the full detail of `key`'s latest run (any `kind`), for the run
    /// detail floating window opened from [`Screen::Board`] via
    /// [`Msg::ViewRunAction`]. Unlike [`Cmd::LoadRunDetail`], resolves by
    /// ticket rather than run id, so a refresh always picks up whichever run
    /// is now the latest -- see `docs/plans/board-run-detail.md`'s "Ticket-
    /// keyed load Cmd" decision.
    LoadTicketRunDetail {
        /// Ticket key to load the latest run for.
        key: String,
    },
    /// Reap abandoned runs in the run store.
    ReapRuns,
    /// Reload [`Screen::Board`]'s per-ticket audit status (live `audit`
    /// tmux windows plus the latest `kind = "audit"` run per ticket).
    LoadAuditStatus,
    /// Launch a ticket-audit session for `key` (see
    /// [`crate::work::audit::launch_audit`]).
    LaunchAudit {
        /// Ticket key to launch an audit session for.
        key: String,
    },
    /// Launch the scope's ticket-creation session (see
    /// [`crate::work::create::launch_create`]) and attach to it immediately —
    /// or attach to the already-live one. Handled specially by the board's
    /// event loop, like [`Cmd::AttachSession`], because attaching needs
    /// `&mut Terminal`; unlike [`Cmd::LaunchAudit`], which stays detached and
    /// leaves attaching to a second keypress, the whole point of the create
    /// flow is to start dictating right away (GitHub issue #15).
    LaunchCreate,
    /// Attach the terminal to `session_name` (the ticket's `tm-<scope>-<key>`
    /// session), suspending and restoring the board's terminal state around
    /// the blocking `tmux attach-session` call. Handled specially by the
    /// board's event loop, unlike every other `Cmd` here -- see
    /// `crate::tui::event`'s module docs.
    AttachSession {
        /// Name of the tmux session to attach to.
        session_name: String,
    },
    /// Ensure the ticket's session holds every configured `[work.manual]`
    /// window (see [`crate::work::manual::ensure_manual_session`]), then
    /// attach to it. Handled specially by the board's event loop for the
    /// same `&mut Terminal` reason as [`Cmd::AttachSession`].
    EnsureManualSession {
        /// Ticket key to open a manual session for.
        key: String,
    },
    /// Launch a lane run for `key` on `lane` (see `tm work run <lane>
    /// <key>`, spawned via `std::env::current_exe()` as a watched child
    /// process -- see `docs/plans/board-lane-runs.md`'s "Launch mechanism").
    LaunchLaneRun {
        /// Configured lane name to run on.
        lane: String,
        /// Ticket key to launch a lane run for.
        key: String,
    },
    /// Reload [`Screen::Board`]'s per-ticket lane-run status (the latest
    /// `kind = "lane"` run per ticket, mapped through
    /// [`lane_run_indicator`]).
    LoadLaneRunStatus,
    /// Reload [`Screen::Board`]'s per-ticket PR bot-watch status (the latest
    /// `kind = "review-watch"` run per ticket, mapped through
    /// [`bot_watch_indicator`]).
    LoadBotWatchStatus,
    /// Reload [`Screen::Board`]'s per-ticket bugbot-cleanup session status
    /// (live `bugbot` tmux windows plus the latest
    /// `kind = "bugbot-cleanup"` run per ticket, mapped through the same
    /// [`audit_indicator`] rule audit sessions use).
    LoadCleanupStatus,
    /// Reload [`Screen::Board`]'s per-ticket `tm review auto` status (the
    /// newest `kind = "auto-review"` run per ticket and its latest round
    /// event, mapped through [`auto_review_indicator`]).
    LoadAutoReviewStatus,
    /// Launch a change-walkthrough session in `key`'s lane worktree (see
    /// [`crate::work::walkthrough::launch_walkthrough`]). Executed
    /// in-process like [`Cmd::LaunchAudit`]: the lane run, worktree, and PR
    /// all come from the local runs DB, and the launch only starts a tmux
    /// window.
    LaunchWalkthrough {
        /// Ticket key to walk through.
        key: String,
    },
    /// Launch a bugbot-cleanup session for `key` (see
    /// [`crate::work::bugbot::launch_cleanup`]). Executed in-process, exactly
    /// like [`Cmd::LaunchAudit`]: the launch only pre-registers a run row and
    /// starts a tmux session, so it returns immediately.
    LaunchCleanup {
        /// Ticket key to launch a cleanup session for.
        key: String,
    },
    /// Arm a PR bot watcher for `key` (`tm pr watch <key>`, spawned via
    /// `std::env::current_exe()` as a watched child process through the same
    /// [`crate::tui::launcher::LaneLauncher`] seam [`Cmd::LaunchLaneRun`]
    /// uses -- see `docs/plans/bugbot-watch.md`'s "Board integration").
    LaunchBotWatch {
        /// Ticket key to arm a watcher for.
        key: String,
    },
    /// Open the selected ticket's latest run's log file in a pager,
    /// suspending and restoring the board's terminal state around the
    /// blocking call -- handled specially by the board's event loop, exactly
    /// like [`Cmd::AttachSession`].
    ViewLogs {
        /// Ticket key to view the latest run's log for.
        key: String,
    },
    /// Open run `run_id`'s log file in a pager, for `L` on
    /// [`Screen::Overview`] (GitHub issue #87): [`Cmd::ViewLogs`] by run id
    /// rather than ticket key, so it needs neither a scope nor a repo root.
    /// Intercepted by the watch loop the same way.
    ViewRunLogs {
        /// The run whose log to page.
        run_id: i64,
    },
    /// Open `tm board` with `repo_root` as its working directory in a new
    /// window of the tmux session the overview runs in, for `B` on
    /// [`Screen::Overview`] (GitHub issue #87).
    OpenBoardWindow {
        /// The row's main checkout.
        repo_root: std::path::PathBuf,
    },
    /// Open `key`'s worktree (its latest `kind = "lane"` run's `worktree`)
    /// in `vdiff`, suspending and restoring the board's terminal state
    /// around the blocking call -- handled specially by the board's event
    /// loop, exactly like [`Cmd::ViewLogs`] and [`Cmd::AttachSession`], since
    /// `vdiff` is an interactive GUI/TUI that needs the real TTY (see
    /// `docs/plans/board-vdiff-review-loop.md`'s "Decisions" section for why
    /// this is foreground/suspending rather than the watched-child seam
    /// [`Cmd::LaunchLaneRun`]/[`Cmd::LaunchBotWatch`]/
    /// [`Cmd::LaunchReviewFix`] use).
    ViewDiff {
        /// Ticket key to open the latest lane run's worktree for.
        key: String,
    },
    /// Dispatch a fix pass over `key`'s captured `vdiff` review comments
    /// (`tm review fix <key>`, spawned via `std::env::current_exe()` as a
    /// watched child process through the same
    /// [`crate::tui::launcher::LaneLauncher`] seam [`Cmd::LaunchLaneRun`]/
    /// [`Cmd::LaunchBotWatch`] use -- see
    /// `docs/plans/board-vdiff-review-loop.md`'s "Decisions" section).
    LaunchReviewFix {
        /// Ticket key to dispatch a fix pass for.
        key: String,
    },
    /// Merge `key`'s confirmed PR by running `tm merge <key>` (see `tm
    /// merge`'s own rebase/agent-conflict-window/push/base-sync/cleanup
    /// flow), spawned via `std::env::current_exe()` as a watched child
    /// process through the same [`crate::tui::launcher::LaneLauncher`]
    /// seam [`Cmd::LaunchLaneRun`]/[`Cmd::LaunchBotWatch`]/
    /// [`Cmd::LaunchReviewFix`] use. Only ever emitted by
    /// [`Msg::ConfirmAccept`], so a merge can never run without the
    /// confirmation overlay having been accepted first (GitHub issue #61).
    /// `tm merge` re-resolves the PR itself, so unlike the direct-merge
    /// path this replaced, no PR number rides along.
    LaunchMerge {
        /// Ticket keys whose PRs to merge, in argv order: one for the
        /// single-ticket confirm, the whole merge queue for a batch
        /// (GitHub issue #68).
        keys: Vec<String>,
    },
    /// [`Cmd::ViewDiff`] for [`Screen::Overview`] (GitHub issue #88): the
    /// latest run's worktree is looked up under the row's own `scope`
    /// rather than the invoking repo's.
    ViewDiffInScope {
        /// The row's scope.
        scope: String,
        /// Ticket key.
        key: String,
    },
    /// [`Cmd::LaunchReviewFix`] for [`Screen::Overview`] (GitHub issue
    /// #88): `tm review fix <key>` spawned with `repo_root` as its cwd.
    /// Reports back as [`Msg::ReviewFixLaunchResult`].
    LaunchReviewFixIn {
        /// Ticket key.
        key: String,
        /// The row's repo root.
        repo_root: std::path::PathBuf,
    },
    /// [`Cmd::LaunchMerge`] for [`Screen::Overview`] (GitHub issue #88):
    /// `tm merge <keys...>` spawned with `repo_root` as its cwd, one per
    /// scope. Only emitted by accepting the overview's merge confirmation.
    /// Reports back as [`Msg::OverviewMergeResult`].
    LaunchMergeIn {
        /// The scope every key belongs to.
        scope: String,
        /// That scope's repo root.
        repo_root: std::path::PathBuf,
        /// Ticket keys in argv order.
        keys: Vec<String>,
    },
    /// Resolve whether `key` has an open GitHub pull request, for
    /// [`Msg::OpenBrowserAction`]'s picker-or-direct-open decision. Reports
    /// back as [`Msg::BrowserOptionsResolved`]. One `gh` call, made only on
    /// this keypress -- never prefetched for every card on refresh.
    ResolvePrForTicket {
        /// Ticket key to resolve a PR for.
        key: String,
        /// The ticket's Jira URL, threaded through to
        /// [`Msg::BrowserOptionsResolved`] so it can open Jira directly when
        /// no PR is found without a second lookup.
        jira_url: String,
    },
    /// Resolve whether `key` has an open GitHub pull request, for
    /// [`Msg::MergePrAction`]'s confirmation prompt. Reports back as
    /// [`Msg::MergePrResolved`]. Same single-`gh`-call, on-keypress-only
    /// stance as [`Cmd::ResolvePrForTicket`].
    ResolvePrForMerge {
        /// Ticket key to resolve a PR for.
        key: String,
    },
    /// Fetch shipped tickets matching `query` (always
    /// [`TicketQuery::ShippedAwaitingRetro`]), filter out any that already
    /// have a recorded retro verdict, and enrich the rest with their latest
    /// `kind = "lane"` run's cost/model info, for [`Screen::Retro`].
    FetchRetroTickets {
        /// The query to search with.
        query: TicketQuery,
    },
    /// Record a passing audit verdict for `key`, the same row `tm ticket
    /// audit KEY --record ready` writes (GitHub issue #193).
    RecordAudit {
        /// Ticket key to record the verdict for.
        key: String,
    },
    /// Record a retro verdict for `key`.
    RecordRetro {
        /// Ticket key to record a verdict for.
        key: String,
        /// The verdict.
        verdict: RetroVerdict,
        /// Defect severity; must be `Some` for
        /// [`RetroVerdict::Defect`] and `None` for [`RetroVerdict::Clean`]
        /// (enforced by [`crate::runs::RunStore::record_retro`]).
        severity: Option<RetroSeverity>,
        /// Optional free-text note.
        notes: Option<String>,
    },
    /// Send `message` to every live agent session in the board's project
    /// through `thatch chat broadcast` (GitHub issue #225).
    Broadcast {
        /// The message to send.
        message: String,
    },
}

/// Which class of network action an [`InFlight`] entry tracks: one variant
/// per network [`Cmd`] (see `crate::tui::event`'s `is_net_cmd`). Result
/// [`Msg`]s clear by kind alone -- several failure messages
/// ([`Msg::AssignFailed`], [`Msg::TransitionFailed`], ...) carry no ticket
/// key, so a kind's entries all clear together when any of its results
/// lands. See [`clear_in_flight`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetActionKind {
    /// [`Cmd::FetchTickets`].
    FetchTickets,
    /// [`Cmd::FetchAssignableUsers`].
    FetchAssignableUsers,
    /// [`Cmd::FetchTransitions`].
    FetchTransitions,
    /// [`Cmd::ApplyTransition`].
    ApplyTransition,
    /// [`Cmd::AssignTicket`].
    Assign,
    /// [`Cmd::RankTicket`].
    Rank,
    /// [`Cmd::FetchRankTickets`].
    FetchRankTickets,
    /// [`Cmd::FetchRetroTickets`].
    FetchRetroTickets,
    /// [`Cmd::ResolvePrForTicket`].
    ResolvePrForTicket,
    /// [`Cmd::ResolvePrForMerge`].
    ResolvePrForMerge,
}

/// One network action currently out on the worker thread, tracked in
/// [`App::in_flight`] between [`admit_net_cmds`] (which registers it) and
/// [`clear_in_flight`] (which removes it when the result [`Msg`] lands).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlight {
    /// Which action class this entry is, matched by result `Msg`s.
    pub kind: NetActionKind,
    /// What makes this dispatch distinct within its kind (the ticket key,
    /// or the fetch's query): a new `Cmd` is a duplicate -- and is dropped --
    /// only when both `kind` and `dedup` match an entry already here, so
    /// assigning a *different* ticket, or refetching under a *changed*
    /// filter, still dispatches while an earlier action is out.
    pub dedup: String,
    /// Human-readable description for the status bar's pending indicator,
    /// e.g. `assigning PROJ-1`.
    pub label: String,
}

/// The [`InFlight`] entry `cmd` would register, or `None` for local
/// commands, which are never tracked: only network commands leave the event
/// loop's thread, so only they can be "still out" when the next keypress
/// arrives.
fn net_action(cmd: &Cmd) -> Option<InFlight> {
    let entry = |kind, dedup: String, label: String| Some(InFlight { kind, dedup, label });
    match cmd {
        Cmd::FetchTickets { query } => entry(
            NetActionKind::FetchTickets,
            format!("{query:?}"),
            "refreshing tickets".to_string(),
        ),
        Cmd::FetchAssignableUsers { .. } => entry(
            NetActionKind::FetchAssignableUsers,
            String::new(),
            "loading assignees".to_string(),
        ),
        Cmd::FetchTransitions { key } => entry(
            NetActionKind::FetchTransitions,
            key.clone(),
            format!("loading transitions for {key}"),
        ),
        Cmd::ApplyTransition { key, .. } => entry(
            NetActionKind::ApplyTransition,
            key.clone(),
            format!("moving {key}"),
        ),
        Cmd::AssignTicket { key, .. } => entry(
            NetActionKind::Assign,
            key.clone(),
            format!("assigning {key}"),
        ),
        Cmd::RankTicket { key, .. } => {
            entry(NetActionKind::Rank, key.clone(), format!("ranking {key}"))
        }
        Cmd::FetchRankTickets { .. } => entry(
            NetActionKind::FetchRankTickets,
            String::new(),
            "loading rank list".to_string(),
        ),
        Cmd::FetchRetroTickets { .. } => entry(
            NetActionKind::FetchRetroTickets,
            String::new(),
            "loading retro list".to_string(),
        ),
        Cmd::ResolvePrForTicket { key, .. } => entry(
            NetActionKind::ResolvePrForTicket,
            key.clone(),
            format!("resolving PR for {key}"),
        ),
        Cmd::ResolvePrForMerge { key } => entry(
            NetActionKind::ResolvePrForMerge,
            key.clone(),
            format!("resolving PR for {key}"),
        ),
        _ => None,
    }
}

/// The [`NetActionKind`] whose in-flight entries `msg` completes, or `None`
/// for messages that aren't a network action's result. Both outcomes of each
/// action clear it -- a failure ends the round trip just as finally as a
/// success does.
fn cleared_kind(msg: &Msg) -> Option<NetActionKind> {
    match msg {
        Msg::TicketsLoaded(_) | Msg::TicketsFailed(_) => Some(NetActionKind::FetchTickets),
        Msg::AssignableUsersLoaded(_) | Msg::AssignableUsersFailed(_) => {
            Some(NetActionKind::FetchAssignableUsers)
        }
        Msg::TransitionsLoaded(_) | Msg::TransitionsFailed(_) => {
            Some(NetActionKind::FetchTransitions)
        }
        Msg::TransitionApplied { .. } | Msg::TransitionFailed(_) => {
            Some(NetActionKind::ApplyTransition)
        }
        Msg::AssignApplied { .. } | Msg::AssignFailed(_) => Some(NetActionKind::Assign),
        Msg::RankApplied(_) | Msg::RankFailed(_) => Some(NetActionKind::Rank),
        Msg::RankTicketsLoaded(_) | Msg::RankTicketsFailed(_) => {
            Some(NetActionKind::FetchRankTickets)
        }
        Msg::RetroTicketsLoaded(_) | Msg::RetroTicketsFailed(_) => {
            Some(NetActionKind::FetchRetroTickets)
        }
        Msg::BrowserOptionsResolved { .. } => Some(NetActionKind::ResolvePrForTicket),
        Msg::MergePrResolved { .. } => Some(NetActionKind::ResolvePrForMerge),
        _ => None,
    }
}

/// Remove every [`App::in_flight`] entry of the kind `msg` completes (see
/// [`cleared_kind`]); a no-op for non-result messages.
fn clear_in_flight(app: &mut App, msg: &Msg) {
    if let Some(kind) = cleared_kind(msg) {
        app.in_flight.retain(|entry| entry.kind != kind);
    }
}

/// Gate `cmds` through [`App::in_flight`]: register an entry for every
/// network command admitted, and drop a command whose `kind` + `dedup`
/// already has one out -- re-pressing an action key while that action is in
/// flight must not dispatch a duplicate provider call (GitHub issue #56).
/// Local commands pass through untracked.
///
/// Public (unlike the rest of the in-flight machinery, which [`update`]
/// applies itself) for the event loop's startup dispatch, which builds its
/// initial `Cmd`s directly rather than through `update`.
pub fn admit_net_cmds(app: &mut App, cmds: Vec<Cmd>) -> Vec<Cmd> {
    let mut admitted = cmds;
    admitted.retain(|cmd| {
        let Some(action) = net_action(cmd) else {
            return true;
        };
        if app
            .in_flight
            .iter()
            .any(|entry| entry.kind == action.kind && entry.dedup == action.dedup)
        {
            return false;
        }
        app.in_flight.push(action);
        true
    });
    admitted
}

/// Whether `msg` is a board action that only makes sense on a workable
/// ticket, and so is refused in [`BoardView::Epics`]: launching a lane or a
/// manual session, auditing or marking audited, merging, queueing a merge, and the assignee
/// and epic filters, which the epics view ignores.
fn is_ticket_only_action(msg: &Msg) -> bool {
    matches!(
        msg,
        Msg::LaneRunAction
            | Msg::ManualSessionAction
            | Msg::AuditAction
            | Msg::MarkAuditedAction
            | Msg::MergePrAction
            | Msg::ToggleMergeQueue
            | Msg::OpenFilterPicker
            | Msg::OpenEpicPicker
    )
}

/// Advance `app` in response to `msg`, returning the new state and any
/// commands the caller should execute.
///
/// Pure: performs no I/O. All failure-mode messages (`*Failed`) set
/// `status_line` rather than panicking.
///
/// Wraps [`update_inner`] (the per-`Msg` reducer arms) with the in-flight
/// network-action bookkeeping: a result `Msg` first clears its action's
/// entries ([`clear_in_flight`]), and every emitted network `Cmd` is gated
/// and registered through [`admit_net_cmds`] on the way out.
pub fn update(mut app: App, msg: Msg) -> (App, Vec<Cmd>) {
    clear_in_flight(&mut app, &msg);
    let (mut app, cmds) = update_inner(app, msg);
    let cmds = admit_net_cmds(&mut app, cmds);
    (app, cmds)
}

/// The per-[`Msg`] reducer arms of [`update`], which see already-cleared
/// in-flight state and whose emitted `Cmd`s the wrapper gates afterward.
fn update_inner(mut app: App, msg: Msg) -> (App, Vec<Cmd>) {
    if app.screen == Screen::Board
        && app.board_view == BoardView::Epics
        && is_ticket_only_action(&msg)
    {
        app.status_line = "not available in the epics view; press E for tickets".to_string();
        return (app, Vec::new());
    }
    match msg {
        Msg::Up => {
            move_up(&mut app);
            (app, Vec::new())
        }
        Msg::Down => {
            move_down(&mut app);
            (app, Vec::new())
        }
        Msg::Left => {
            move_left(&mut app);
            (app, Vec::new())
        }
        Msg::Right => {
            move_right(&mut app);
            (app, Vec::new())
        }
        Msg::Refresh => {
            app.status_line = "Refreshing...".to_string();
            if app.screen == Screen::Overview {
                (app, vec![Cmd::LoadOverview, Cmd::LoadSystem])
            } else if app.screen == Screen::Runs {
                let mut cmds = vec![Cmd::LoadRuns];
                if app.show_run_detail
                    && let Some(card) = app.selected_run_card()
                {
                    cmds.push(Cmd::LoadRunDetail { run_id: card.id });
                }
                (app, cmds)
            } else if app.screen == Screen::MergeQueue {
                let cmds = crate::tui::merge_queue::reload_cmd(&app)
                    .into_iter()
                    .collect();
                (app, cmds)
            } else if app.screen == Screen::Rank {
                let query = TicketQuery::Ranked {
                    project_key: app.project_key.clone(),
                };
                (app, vec![Cmd::FetchRankTickets { query }])
            } else {
                let query = app.board_query();
                (app, vec![Cmd::FetchTickets { query }])
            }
        }
        Msg::OpenInBrowser => {
            let ticket = if app.screen == Screen::Rank {
                app.rank_selected_ticket()
            } else {
                app.selected_ticket()
            };
            let cmds = match ticket {
                Some(ticket) => vec![Cmd::OpenUrl(ticket.url.clone())],
                None => Vec::new(),
            };
            (app, cmds)
        }
        Msg::OpenBrowserAction => open_browser_action(app),
        Msg::BrowserOptionsResolved {
            key,
            jira_url,
            pr,
            note,
        } => browser_options_resolved(app, key, jira_url, pr, note),
        Msg::BrowserPickerUp => {
            app.browser_picker_selected = app.browser_picker_selected.saturating_sub(1);
            (app, Vec::new())
        }
        Msg::BrowserPickerDown => {
            let count = app.browser_picker_options.len();
            if count > 0 {
                app.browser_picker_selected = (app.browser_picker_selected + 1).min(count - 1);
            }
            (app, Vec::new())
        }
        Msg::MergePrAction if app.screen == Screen::Overview => {
            crate::tui::overview_actions::merge(app)
        }
        Msg::ToggleMergeQueue if app.screen == Screen::Overview => {
            crate::tui::overview_actions::toggle_merge_queue(app)
        }
        Msg::MergePrAction => merge_pr_action(app),
        Msg::ToggleMergeQueue => toggle_merge_queue(app),
        Msg::MergePrResolved {
            key,
            pr,
            repo_root,
            note,
            chain,
        } => merge_pr_resolved(app, key, pr, repo_root, note, chain),
        Msg::ConfirmAlternate => merge_confirm_alternate(app),
        Msg::ConfirmAccept => {
            if let Some(confirm) = app.lane_confirm.take() {
                launch_lane(app, confirm.key)
            } else if let Some(key) = app.audit_mark_confirm.take() {
                (app, vec![Cmd::RecordAudit { key }])
            } else if let Some(confirm) = app.overview_merge_confirm.take() {
                crate::tui::overview_actions::confirm_accept(app, confirm)
            } else if let Some(confirm) = app.batch_merge_confirm.take() {
                batch_merge_confirm_accept(app, confirm.keys)
            } else {
                merge_confirm_accept(app)
            }
        }
        Msg::ConfirmCancel => {
            if let Some(confirm) = app.lane_confirm.take() {
                app.status_line = format!("lane run for {} cancelled", confirm.key);
            } else if let Some(key) = app.audit_mark_confirm.take() {
                app.status_line = format!("mark audited for {key} cancelled");
            } else if let Some(confirm) = app.overview_merge_confirm.take() {
                app.status_line = format!("merge of {} cancelled", confirm.label());
            } else if let Some(confirm) = app.batch_merge_confirm.take() {
                app.status_line = format!("batch merge of {} cancelled", confirm.keys.join(", "));
            } else if let Some(confirm) = app.merge_confirm.take() {
                app.status_line = format!(
                    "merge of PR #{} for {} cancelled",
                    confirm.pr_number, confirm.key
                );
            }
            (app, Vec::new())
        }
        Msg::MergePrResult {
            keys,
            merged,
            message,
        } => {
            for key in &keys {
                app.pending_merge_launches.remove(key);
            }
            app.status_line = message;
            if merged {
                let query = app.board_query();
                (app, vec![Cmd::FetchTickets { query }])
            } else {
                (app, Vec::new())
            }
        }
        Msg::BrowserPickerSelect => browser_picker_select(app),
        Msg::BrowserPickerClose => {
            app.show_browser_picker = false;
            (app, Vec::new())
        }
        Msg::ToggleHelp => {
            app.show_help = !app.show_help;
            (app, Vec::new())
        }
        Msg::Quit => {
            app.quit = true;
            (app, Vec::new())
        }
        Msg::TicketsLoaded(tickets) => {
            let preferred_key = app.selected_ticket().map(|t| t.key.clone());
            app.columns = group_into_columns(tickets, &app.board_column_order);
            reselect(&mut app, preferred_key);
            (app, Vec::new())
        }
        Msg::TicketsFailed(err) => {
            app.status_line = err;
            (app, Vec::new())
        }
        Msg::SearchTruncated { shown } => {
            app.status_line =
                format!("showing first {shown} tickets -- more matched; narrow the filter");
            (app, Vec::new())
        }
        Msg::BoardDegraded(note) => {
            app.status_line = note;
            (app, Vec::new())
        }
        Msg::Enter => enter(app),
        Msg::Back => {
            back(&mut app);
            (app, Vec::new())
        }
        Msg::TransitionsLoaded(transitions) => {
            app.transitions = transitions;
            app.transition_selected = 0;
            app.screen = Screen::TransitionMenu;
            (app, Vec::new())
        }
        Msg::TransitionsFailed(err) => {
            app.status_line = err;
            (app, Vec::new())
        }
        Msg::TransitionApplied {
            key,
            status,
            status_category,
        } => {
            let mut tickets = flatten(&app.columns);
            if let Some(ticket) = tickets.iter_mut().find(|t| t.key == key) {
                ticket.status = status.clone();
                ticket.status_category = status_category;
            }
            app.columns = group_into_columns(tickets, &app.board_column_order);
            reselect(&mut app, Some(key.clone()));
            app.status_line = format!("{key} -> {status}");
            app.screen = Screen::Detail;
            (app, Vec::new())
        }
        Msg::TransitionFailed(err) => {
            app.status_line = err;
            (app, Vec::new())
        }
        Msg::OpenFilterPicker => open_filter_picker(app),
        Msg::FilterPickerUp => {
            app.filter_picker_selected = app.filter_picker_selected.saturating_sub(1);
            (app, Vec::new())
        }
        Msg::FilterPickerDown => {
            let count = app.filter_options().len();
            if count > 0 {
                app.filter_picker_selected = (app.filter_picker_selected + 1).min(count - 1);
            }
            (app, Vec::new())
        }
        Msg::FilterPickerSelect => filter_picker_select(app),
        Msg::OpenEpicPicker => {
            app.show_epic_picker = true;
            app.epic_picker_selected = app
                .epic_options()
                .iter()
                .position(|option| option == &app.epic_filter)
                .unwrap_or(0);
            (app, Vec::new())
        }
        Msg::EpicPickerUp => {
            app.epic_picker_selected = app.epic_picker_selected.saturating_sub(1);
            (app, Vec::new())
        }
        Msg::EpicPickerDown => {
            let count = app.epic_options().len();
            app.epic_picker_selected = (app.epic_picker_selected + 1).min(count - 1);
            (app, Vec::new())
        }
        Msg::EpicPickerSelect => {
            if let Some(choice) = app.epic_options().get(app.epic_picker_selected).cloned() {
                let preferred_key = app.selected_ticket().map(|t| t.key.clone());
                app.epic_filter = choice;
                reselect(&mut app, preferred_key);
            }
            app.show_epic_picker = false;
            (app, Vec::new())
        }
        Msg::EpicPickerClose => {
            app.show_epic_picker = false;
            (app, Vec::new())
        }
        Msg::EpicPickerPrioritize => crate::tui::autopilot::prioritize_epic(app),
        Msg::EpicPickerMergeEpic => crate::tui::merge_queue::set_epic_from_picker(app),
        Msg::OpenMergeQueue => crate::tui::merge_queue::open(app),
        Msg::QueueTicketAction => crate::tui::merge_queue::toggle_ticket(app),
        Msg::MergeQueueGrabToggle => crate::tui::merge_queue::grab_toggle(app),
        Msg::MergeQueueRemove => crate::tui::merge_queue::remove(app),
        Msg::MergeQueueClearEpic => crate::tui::merge_queue::clear_epic(app),
        Msg::MergeQueueLoaded(result) => (crate::tui::merge_queue::loaded(app, result), Vec::new()),
        Msg::MergeQueueChanged(result) => crate::tui::merge_queue::changed(app, result),
        Msg::StartSearch => {
            app.board_searching = true;
            (app, Vec::new())
        }
        Msg::SearchChar(c) => {
            edit_search_query(&mut app, |query| query.push(c));
            (app, Vec::new())
        }
        Msg::SearchBackspace => {
            edit_search_query(&mut app, |query| {
                query.pop();
            });
            (app, Vec::new())
        }
        Msg::SearchSubmit => {
            app.board_searching = false;
            (app, Vec::new())
        }
        Msg::SearchCancel => {
            app.board_searching = false;
            edit_search_query(&mut app, String::clear);
            (app, Vec::new())
        }
        Msg::StartBroadcast => {
            if let Some(reason) = &app.broadcast_unavailable {
                app.status_line = reason.clone();
            } else {
                app.board_broadcasting = true;
                app.broadcast_draft.clear();
            }
            (app, Vec::new())
        }
        Msg::BroadcastChar(c) => {
            app.broadcast_draft.push(c);
            (app, Vec::new())
        }
        Msg::BroadcastBackspace => {
            app.broadcast_draft.pop();
            (app, Vec::new())
        }
        Msg::BroadcastSubmit => {
            app.board_broadcasting = false;
            let message = std::mem::take(&mut app.broadcast_draft).trim().to_string();
            if message.is_empty() {
                app.status_line = "broadcast cancelled: empty message".to_string();
                (app, Vec::new())
            } else {
                app.status_line = "broadcasting...".to_string();
                (app, vec![Cmd::Broadcast { message }])
            }
        }
        Msg::BroadcastCancel => {
            app.board_broadcasting = false;
            app.broadcast_draft.clear();
            (app, Vec::new())
        }
        Msg::BroadcastFinished(result) => {
            app.status_line = result;
            (app, Vec::new())
        }
        Msg::FilterPickerClose => {
            app.show_filter_picker = false;
            (app, Vec::new())
        }
        Msg::AssignableUsersLoaded(users) => {
            app.assignable_users = Some(users);
            app.filter_picker_error = None;
            app.assign_picker_error = None;
            let count = app.filter_options().len();
            if count > 0 {
                app.filter_picker_selected = app.filter_picker_selected.min(count - 1);
            }
            let count = app.assign_options().len();
            if count > 0 {
                app.assign_picker_selected = app.assign_picker_selected.min(count - 1);
            }
            (app, Vec::new())
        }
        Msg::AssignableUsersFailed(err) => {
            app.filter_picker_error = Some(err.clone());
            app.assign_picker_error = Some(err);
            (app, Vec::new())
        }
        Msg::OpenAssignPicker => open_assign_picker(app),
        Msg::AssignPickerUp => {
            app.assign_picker_selected = app.assign_picker_selected.saturating_sub(1);
            (app, Vec::new())
        }
        Msg::AssignPickerDown => {
            let count = app.assign_options().len();
            if count > 0 {
                app.assign_picker_selected = (app.assign_picker_selected + 1).min(count - 1);
            }
            (app, Vec::new())
        }
        Msg::AssignPickerSelect => assign_picker_select(app),
        Msg::AssignPickerClose => {
            app.show_assign_picker = false;
            (app, Vec::new())
        }
        Msg::AssignApplied { key, assignee } => {
            for column in &mut app.columns {
                for ticket in &mut column.tickets {
                    if ticket.key == key {
                        ticket.assignee = assignee.clone();
                    }
                }
            }
            app.status_line = match &assignee {
                Some(name) => format!("{key} -> assigned to {name}"),
                None => format!("{key} -> unassigned"),
            };
            // The board's assignee filter (`f`) is applied server-side, so an
            // assign/unassign can move the card out from under the active
            // filter (e.g. assigning away from yourself under the default
            // `Me` filter). Refetch under the current filter so a
            // now-non-matching card doesn't linger until a manual `r`; the
            // local patch above still keeps the card visually correct in the
            // meantime.
            let query = app.board_query();
            (app, vec![Cmd::FetchTickets { query }])
        }
        Msg::AssignFailed(err) => {
            app.status_line = err;
            (app, Vec::new())
        }
        Msg::OpenRank => open_rank(app),
        Msg::RankTicketsLoaded(tickets) => {
            rank_tickets_loaded(&mut app, tickets);
            (app, Vec::new())
        }
        Msg::RankTicketsFailed(err) => {
            app.status_line = err;
            (app, Vec::new())
        }
        Msg::RankGrabToggle => rank_grab_toggle(app),
        Msg::RankApplied(message) => {
            app.status_line = message;
            (app, Vec::new())
        }
        Msg::RankFailed(err) => {
            app.status_line = err;
            let query = TicketQuery::Ranked {
                project_key: app.project_key.clone(),
            };
            (app, vec![Cmd::FetchRankTickets { query }])
        }
        Msg::Tick => tick(app),
        Msg::RunsLoaded(cards) => {
            runs_loaded(&mut app, cards);
            (app, Vec::new())
        }
        Msg::RunsFailed(err) => {
            app.status_line = err;
            (app, Vec::new())
        }
        Msg::RunDetailLoaded(detail) => {
            app.run_detail = Some(*detail);
            (app, Vec::new())
        }
        Msg::RunDetailFailed(err) => {
            app.status_line = err;
            // A failed refresh after a successful load leaves the loaded
            // content up; a failure before anything ever loaded closes the
            // overlay rather than leaving the user stuck on "Loading...".
            if app.run_detail.is_none() {
                app.show_run_detail = false;
            }
            (app, Vec::new())
        }
        Msg::ViewRunAction => view_run_action(app),
        Msg::ViewLogsAction => view_logs_action(app),
        Msg::OpenBoardAction => open_board_action(app),
        Msg::OpenBoardResult(message) => {
            app.status_line = message;
            (app, Vec::new())
        }
        Msg::LogsActionResult(message) => {
            app.status_line = message;
            (app, Vec::new())
        }
        Msg::ViewDiffAction if app.screen == Screen::Overview => {
            crate::tui::overview_actions::view_diff(app)
        }
        Msg::ReviewFixAction if app.screen == Screen::Overview => {
            crate::tui::overview_actions::review_fix(app)
        }
        Msg::OverviewMergeResult {
            scope,
            keys,
            merged,
            message,
        } => crate::tui::overview_actions::merge_result(app, scope, keys, merged, message),
        Msg::ViewDiffAction => view_diff_action(app),
        Msg::DiffActionResult(message) => {
            app.status_line = message;
            (app, Vec::new())
        }
        Msg::ReviewFixAction => review_fix_action(app),
        Msg::ReviewFixLaunchResult { key, result } => {
            app.status_line = match result {
                Ok(()) => format!("fix pass dispatched for {key}"),
                Err(err) => format!("fix pass for {key} failed: {err}"),
            };
            (app, Vec::new())
        }
        Msg::RunsReaped(count) => {
            if count > 0 {
                app.status_line = format!("Reaped {count} dead run(s)");
            }
            (app, Vec::new())
        }
        Msg::AuditAction => audit_action(app),
        Msg::SessionAction => session_action(app),
        Msg::ManualSessionAction => manual_session_action(app),
        Msg::RunSessionAction => run_session_action(app),
        Msg::ToggleOverview => toggle_overview(app),
        Msg::SystemLoaded(header) => {
            app.system_header = Some(header);
            (app, Vec::new())
        }
        Msg::ToggleAutopilot => crate::tui::autopilot::toggle(app),
        Msg::AutopilotToggled {
            scope,
            enabled,
            result,
        } => crate::tui::autopilot::toggled(app, scope, enabled, result),
        Msg::AutopilotEpicSet {
            scope,
            epic,
            result,
        } => crate::tui::autopilot::epic_set(app, scope, epic, result),
        Msg::AutopilotStatusLoaded(result) => (
            crate::tui::autopilot::status_loaded(app, result),
            Vec::new(),
        ),
        Msg::AutopilotTicked(outcome) => crate::tui::autopilot::ticked(app, outcome),
        Msg::ToggleOverviewLayout => {
            app.overview_layout = match app.overview_layout {
                OverviewLayout::Queue => OverviewLayout::Columns,
                OverviewLayout::Columns => OverviewLayout::Queue,
            };
            (app, Vec::new())
        }
        Msg::OverviewLoaded(rows) => {
            overview_loaded(&mut app, rows);
            let cmds = crate::tui::autopilot::sync_targets(&mut app)
                .into_iter()
                .collect();
            (app, cmds)
        }
        Msg::CycleRunKindFilter => cycle_run_kind_filter(app),
        Msg::CycleRunScopeFilter => cycle_run_scope_filter(app),
        Msg::SessionAttachResult(message) => {
            app.status_line = message;
            (app, Vec::new())
        }
        Msg::AuditStatusLoaded(status) => {
            app.audit_status = status;
            (app, Vec::new())
        }
        Msg::AuditActionResult(message) => {
            app.status_line = message;
            (app, Vec::new())
        }
        Msg::WalkthroughAction => walkthrough_action(app),
        Msg::WalkthroughActionResult(message) => {
            app.status_line = message;
            (app, Vec::new())
        }
        // Keyless and map-free by design -- see Msg::CreateAction's doc
        // comment for why there is no attach-or-launch split here.
        Msg::CreateAction => (app, vec![Cmd::LaunchCreate]),
        Msg::CreateActionResult(message) => {
            app.status_line = message;
            (app, Vec::new())
        }
        Msg::LaneRunAction => lane_run_action(app),
        Msg::MarkAuditedAction => mark_audited_action(app),
        Msg::AuditMarked { key } => {
            app.status_line = format!(
                "Recorded audit for {key}: {}",
                crate::cli::ready::PASSING_AUDIT_VERDICT
            );
            let query = query_for_filter(&app.filter, &app.project_key);
            (app, vec![Cmd::FetchTickets { query }])
        }
        Msg::AuditMarkFailed(err) => {
            app.status_line = err;
            (app, Vec::new())
        }
        Msg::LanePickerUp => {
            app.lane_picker_selected = app.lane_picker_selected.saturating_sub(1);
            (app, Vec::new())
        }
        Msg::LanePickerDown => {
            let count = app.lane_names.len();
            if count > 0 {
                app.lane_picker_selected = (app.lane_picker_selected + 1).min(count - 1);
            }
            (app, Vec::new())
        }
        Msg::LanePickerSelect => lane_picker_select(app),
        Msg::LanePickerClose => {
            app.show_lane_picker = false;
            (app, Vec::new())
        }
        Msg::LaneRunLaunchResult { key, result } => {
            app.pending_lane_launches.remove(&key);
            app.status_line = match result {
                Ok(()) => format!("launched lane run for {key}"),
                Err(err) => format!("lane run launch failed for {key}: {err}"),
            };
            (app, Vec::new())
        }
        Msg::LaneRunStatusLoaded(mut status) => {
            // The executor's `load_lane_run_status` has no access to
            // `pending_lane_launches` (see its doc comment), so a ticket
            // whose launcher child is still in flight but has no run row
            // yet would otherwise drop out of `lane_run_status` -- and thus
            // its badge, which `ui.rs` reads only from this map -- on every
            // refresh. Overlay `Starting` for any such ticket here;
            // `or_insert` leaves an already-loaded run row's real status
            // untouched.
            for key in &app.pending_lane_launches {
                status.entry(key.clone()).or_insert(RunIndicator::Starting);
            }
            app.lane_run_status = status;
            (app, Vec::new())
        }
        Msg::BotWatchStatusLoaded(status) => {
            app.bot_watch_status = status;
            (app, Vec::new())
        }
        Msg::CleanupStatusLoaded(status) => {
            app.cleanup_status = status;
            (app, Vec::new())
        }
        Msg::AutoReviewStatusLoaded(status) => {
            app.auto_review_status = status;
            (app, Vec::new())
        }
        Msg::BotsAction => bots_action(app),
        Msg::BotsActionResult(message) => {
            app.status_line = message;
            (app, Vec::new())
        }
        Msg::BotWatchLaunchResult { key, result } => {
            app.pending_bot_watch_launches.remove(&key);
            app.status_line = match result {
                Ok(()) => format!("watching PR for {key}"),
                Err(err) => format!("PR watch failed for {key}: {err}"),
            };
            (app, Vec::new())
        }
        Msg::ToggleEpicsView => {
            app.board_view = match app.board_view {
                BoardView::Tickets => BoardView::Epics,
                BoardView::Epics => BoardView::Tickets,
            };
            app.columns.clear();
            app.selected_col = 0;
            app.selected_row = 0;
            app.status_line = "Refreshing...".to_string();
            let query = app.board_query();
            (app, vec![Cmd::FetchTickets { query }])
        }
        Msg::OpenRetro => open_retro(app),
        Msg::RetroTicketsLoaded(tickets) => {
            retro_tickets_loaded(&mut app, tickets);
            (app, Vec::new())
        }
        Msg::RetroTicketsFailed(err) => {
            app.status_line = err;
            (app, Vec::new())
        }
        Msg::RetroDefectStart => retro_defect_start(app),
        Msg::RetroSeverityPickerUp => {
            app.retro_severity_selected = app.retro_severity_selected.saturating_sub(1);
            (app, Vec::new())
        }
        Msg::RetroSeverityPickerDown => {
            app.retro_severity_selected =
                (app.retro_severity_selected + 1).min(RETRO_SEVERITIES.len() - 1);
            (app, Vec::new())
        }
        Msg::RetroSeverityPickerSelect => retro_severity_picker_select(app),
        Msg::RetroSeverityPickerClose => {
            retro_cancel_defect_flow(&mut app);
            (app, Vec::new())
        }
        Msg::RetroNoteChar(c) => {
            app.retro_note_draft.push(c);
            (app, Vec::new())
        }
        Msg::RetroNoteBackspace => {
            app.retro_note_draft.pop();
            (app, Vec::new())
        }
        Msg::RetroNoteSubmit => retro_note_submit(app),
        Msg::RetroNoteCancel => {
            retro_cancel_defect_flow(&mut app);
            (app, Vec::new())
        }
        Msg::RetroMarkClean => retro_mark_clean(app),
        Msg::RetroRecorded { key, verdict } => {
            retro_recorded(&mut app, &key, verdict);
            (app, Vec::new())
        }
        Msg::RetroFailed(err) => {
            app.status_line = err;
            (app, Vec::new())
        }
    }
}

/// Handle [`Msg::OpenBrowserAction`]: the `o` key's browser-open entry point
/// on [`Screen::Board`], per the feature's "Target behavior" decisions. A
/// no-op when no ticket is selected, mirroring [`Msg::OpenInBrowser`]. Only
/// meaningful on [`Screen::Board`] -- [`crate::tui::keymap::map_key`] only
/// ever emits this from there, but (like [`view_run_action`]) the check is
/// kept explicit rather than relying solely on that gating.
///
/// Never opens anything directly: it always defers to
/// [`Cmd::ResolvePrForTicket`], whose result ([`Msg::BrowserOptionsResolved`])
/// is what actually decides between the picker and a direct Jira open. This
/// keeps the PR lookup a single `gh` call made only on this keypress, per the
/// feature's "on keypress only" requirement -- no board refresh ever
/// prefetches PR data for every card.
///
/// Sets `status_line` to `resolving PR for <key>...` before returning the
/// `Cmd` -- the lookup runs on the network worker thread (GitHub issue
/// #56), so this message is on screen for the whole (bounded) wait via the
/// event loop's ordinary draws.
fn open_browser_action(mut app: App) -> (App, Vec<Cmd>) {
    if app.screen != Screen::Board {
        return (app, Vec::new());
    }
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    let jira_url = ticket.url.clone();
    app.status_line = format!("resolving PR for {key}...");
    (app, vec![Cmd::ResolvePrForTicket { key, jira_url }])
}

/// Handle [`Msg::BrowserOptionsResolved`]: [`Cmd::ResolvePrForTicket`]'s
/// result decides between showing the browser picker and opening Jira
/// directly, mirroring [`lane_run_action`]'s zero/one/many short-circuit
/// precedent (see `src/tui/app.rs:1298`, "Key existing code" in the feature
/// brief) -- here the split is binary: found a PR, or didn't.
///
/// - `pr` is `Some` -> build the picker's two options (Jira first, then
///   GitHub) and show it, highlighting the first entry.
/// - `pr` is `None` -> skip the picker entirely and open `jira_url` directly,
///   the same "ticket not yet in code review, or no PR resolves to it"
///   fallback the feature brief specifies. This also covers `gh` being
///   unavailable, the repo not resolving, or the lookup erroring --
///   [`crate::tui::event::TuiDeps`]'s "a broken dependency degrades one
///   feature, it must never block the Jira board" stance applies here too, so
///   every one of those cases collapses to the same "no PR" case rather than
///   surfacing an error.
///
/// `note`, when `Some`, overwrites `status_line` before the picker/Jira
/// decision -- currently only set when the lookup timed out (see
/// [`crate::tui::event::resolve_pr_for_ticket`]), so the user landing on Jira
/// unexpectedly (rather than the picker) has a visible reason why, instead of
/// it looking like the ticket simply has no PR.
fn browser_options_resolved(
    mut app: App,
    key: String,
    jira_url: String,
    pr: Option<crate::github::pr::PrInfo>,
    note: Option<String>,
) -> (App, Vec<Cmd>) {
    if let Some(note) = note {
        app.status_line = note;
    }
    match pr {
        Some(pr) => {
            app.browser_picker_options = vec![
                BrowserPickerOption::Jira { key, url: jira_url },
                BrowserPickerOption::GitHub {
                    number: pr.number,
                    url: pr.url,
                },
            ];
            app.browser_picker_selected = 0;
            app.show_browser_picker = true;
            (app, Vec::new())
        }
        None => (app, vec![Cmd::OpenUrl(jira_url)]),
    }
}

/// Handle [`Msg::BrowserPickerSelect`]: open the browser picker's highlighted
/// option's URL, and close the picker.
///
/// A no-op (picker stays open) when `browser_picker_selected` is out of
/// range, mirroring [`filter_picker_select`]/[`lane_picker_select`]'s
/// out-of-range behavior -- which in practice only happens if the option list
/// were ever empty, since [`browser_options_resolved`] always seeds exactly
/// two options before showing the picker.
fn browser_picker_select(mut app: App) -> (App, Vec<Cmd>) {
    let Some(option) = app.browser_picker_options.get(app.browser_picker_selected) else {
        return (app, Vec::new());
    };
    let url = option.url().to_string();
    app.show_browser_picker = false;
    (app, vec![Cmd::OpenUrl(url)])
}

/// Handle [`Msg::MergePrAction`]: the `M` key's merge entry point on
/// [`Screen::Board`] (GitHub issue #32). A no-op when no ticket is selected
/// or another merge confirmation is already open. Mirrors
/// [`open_browser_action`]'s shape exactly -- including the explicit screen
/// check and the `resolving PR for <key>...` status line shown while the
/// lookup is out on the worker -- because it reuses the same resolution
/// path; only the follow-up message differs. Additionally inert while a
/// confirmed merge for the same ticket is still in flight (see below).
///
/// With a non-empty [`App::merge_queue`] (GitHub issue #68) it skips the PR
/// lookup entirely and opens the [`BatchMergeConfirm`] overlay over the
/// queued keys instead; the selection plays no part.
fn merge_pr_action(mut app: App) -> (App, Vec<Cmd>) {
    if app.screen != Screen::Board
        || app.merge_confirm.is_some()
        || app.batch_merge_confirm.is_some()
    {
        return (app, Vec::new());
    }
    if !app.merge_queue.is_empty() {
        let keys = merge_queue_in_board_order(&app);
        app.status_line = String::new();
        app.batch_merge_confirm = Some(BatchMergeConfirm { keys });
        return (app, Vec::new());
    }
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    // `pending_merge_launches`, not the `in_flight` net-action registry:
    // the merge itself is a watched `tm merge` child (GitHub issue #61),
    // not a tracked network `Cmd`, while a second `M` press starts a
    // `ResolvePrForMerge` -- a different kind -- whose resolution would
    // re-open the confirmation overlay over a PR that is mid-merge.
    if app.pending_merge_launches.contains(&key) {
        app.status_line = format!("merge for {key} already in flight");
        return (app, Vec::new());
    }
    app.status_line = format!("resolving PR for {key}...");
    (app, vec![Cmd::ResolvePrForMerge { key }])
}

/// Handle [`Msg::ToggleMergeQueue`]: flip the selected board ticket in or
/// out of [`App::merge_queue`] (GitHub issue #68). Inert off the board,
/// with no selection, or while a confirmation overlay is open; refuses a
/// ticket whose merge is already in flight, mirroring [`merge_pr_action`].
fn toggle_merge_queue(mut app: App) -> (App, Vec<Cmd>) {
    if app.screen != Screen::Board
        || app.merge_confirm.is_some()
        || app.lane_confirm.is_some()
        || app.batch_merge_confirm.is_some()
    {
        return (app, Vec::new());
    }
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    if app.pending_merge_launches.contains(&key) {
        app.status_line = format!("merge for {key} already in flight");
        return (app, Vec::new());
    }
    if !app.merge_queue.remove(&key) {
        app.merge_queue.insert(key);
    }
    (app, Vec::new())
}

/// [`App::merge_queue`]'s keys in board order -- column by column, top to
/// bottom -- so `tm merge` receives them the way the operator sees them
/// rather than in the set's lexical order (where `PROJ-10` sorts before
/// `PROJ-9`). Queued keys no longer on the board (filtered out by a
/// refresh) are appended last, in set order.
fn merge_queue_in_board_order(app: &App) -> Vec<String> {
    let mut keys: Vec<String> = app
        .columns
        .iter()
        .flat_map(|column| &column.tickets)
        .filter(|ticket| app.merge_queue.contains(&ticket.key))
        .map(|ticket| ticket.key.clone())
        .collect();
    for key in &app.merge_queue {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys
}

/// Handle [`Msg::MergePrResolved`]: [`Cmd::ResolvePrForMerge`]'s result
/// either opens the merge confirmation overlay (an open PR was found) or
/// reports why nothing will happen. Per the issue's acceptance criteria,
/// every no-PR case -- never opened, already merged or closed (the lookup
/// only lists open PRs), or the lookup failing/timing out -- is inert: a
/// status-line message, no merge and no transition attempt.
///
/// The overlay's `target_status` is captured from `app.status_on_merge`
/// here, at open time, so the prompt always names exactly what confirming
/// will do.
fn merge_pr_resolved(
    mut app: App,
    key: String,
    pr: Option<crate::github::pr::PrInfo>,
    repo_root: Option<std::path::PathBuf>,
    note: Option<String>,
    chain: Option<crate::work::stack::StackChain>,
) -> (App, Vec<Cmd>) {
    match (pr, repo_root) {
        (Some(pr), Some(repo_root)) => {
            app.status_line = String::new();
            app.merge_confirm = Some(MergeConfirm {
                key,
                pr_number: pr.number,
                pr_title: pr.title,
                repo_root,
                target_status: app.status_on_merge.clone(),
                chain,
            });
        }
        _ => {
            app.status_line = note.unwrap_or_else(|| format!("no open PR found for {key}"));
        }
    }
    (app, Vec::new())
}

/// Handle [`Msg::ConfirmAccept`]: close the confirmation overlay and start
/// the merge it was asking about, via [`Cmd::LaunchMerge`] (`tm merge
/// <key>`, spawned as a watched child -- GitHub issue #61). A no-op when no
/// confirmation is pending, which [`crate::tui::keymap::map_key`]'s overlay
/// gating makes unreachable in practice -- kept explicit like
/// [`merge_pr_action`]'s screen check.
///
/// When the PR is stacked on open parents (GitHub issue #273), the parents
/// merge first: one `tm merge` batch of their keys, root first, then the
/// selected key.
fn merge_confirm_accept(mut app: App) -> (App, Vec<Cmd>) {
    let Some(confirm) = app.merge_confirm.take() else {
        return (app, Vec::new());
    };
    let mut keys: Vec<String> = confirm
        .parents()
        .iter()
        .filter_map(|parent| parent.key.clone())
        .collect();
    keys.push(confirm.key);
    launch_confirmed_merge(app, keys)
}

/// Handle [`Msg::ConfirmAlternate`]: with a [`MergeConfirm`] whose PR has
/// open parents open, merge only the selected PR, into its parent's branch
/// (GitHub issue #273). A no-op for any other overlay, or a PR with no
/// parents, where `y` already means exactly that.
fn merge_confirm_alternate(mut app: App) -> (App, Vec<Cmd>) {
    let has_parents = app
        .merge_confirm
        .as_ref()
        .is_some_and(|confirm| !confirm.parents().is_empty());
    if !has_parents {
        return (app, Vec::new());
    }
    let Some(confirm) = app.merge_confirm.take() else {
        return (app, Vec::new());
    };
    launch_confirmed_merge(app, vec![confirm.key])
}

/// Mark `keys` in flight and launch one `tm merge` child for them.
fn launch_confirmed_merge(mut app: App, keys: Vec<String>) -> (App, Vec<Cmd>) {
    app.status_line = format!("merging {} via tm merge...", keys.join(", "));
    app.pending_merge_launches.extend(keys.iter().cloned());
    (app, vec![Cmd::LaunchMerge { keys }])
}

/// Handle [`Msg::ConfirmAccept`] for an open [`BatchMergeConfirm`]: move
/// every queued key into [`App::pending_merge_launches`], clear
/// [`App::merge_queue`], and launch one `tm merge KEY1 KEY2 ...` child
/// (GitHub issue #68).
fn batch_merge_confirm_accept(mut app: App, keys: Vec<String>) -> (App, Vec<Cmd>) {
    app.status_line = format!("merging {} via tm merge...", keys.join(", "));
    app.pending_merge_launches.extend(keys.iter().cloned());
    app.merge_queue.clear();
    (app, vec![Cmd::LaunchMerge { keys }])
}

/// Handle [`Msg::BotsAction`]: the `b` key's attach-or-launch-or-arm
/// precedence for the selected board ticket, per
/// `docs/plans/bugbot-watch.md`'s "Board integration" section. Mirrors
/// [`audit_action`]'s shape, with two more steps in front of the launch.
///
/// A no-op when no ticket is selected. Otherwise, in order:
///
/// 1. A live `bugbot` window exists -> attach to the ticket's session
///    ([`Cmd::AttachSession`], which takes a session name rather than anything
///    audit-specific).
/// 2. No live window but the latest watcher run is
///    [`BotWatchIndicator::Ready`] (the bots reviewed and left unresolved
///    findings) -> [`Cmd::LaunchCleanup`].
/// 3. The latest watcher run is [`BotWatchIndicator::Watching`], or a
///    watcher launch is still in flight -> a status-line message only; there
///    is nothing to act on until the bots finish.
/// 4. Otherwise (no watcher, or the last one is `Clean`/`Failed`) -> arm a new
///    one ([`Cmd::LaunchBotWatch`]), marking the ticket pending so the badge
///    reads as starting until the launcher child reports back.
fn bots_action(mut app: App) -> (App, Vec<Cmd>) {
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();

    let window_live = app
        .cleanup_status
        .get(&key)
        .is_some_and(|entry| entry.window_live);
    if window_live {
        let session_name = crate::work::naming::ticket_session_name(&app.session_slug, &key);
        return (app, vec![Cmd::AttachSession { session_name }]);
    }

    match app.bot_watch_status.get(&key) {
        Some(BotWatchIndicator::Ready) => (app, vec![Cmd::LaunchCleanup { key }]),
        Some(BotWatchIndicator::Watching) => {
            app.status_line = format!("watching PR for {key} -- bots not done yet");
            (app, Vec::new())
        }
        _ if app.pending_bot_watch_launches.contains(&key) => {
            app.status_line = format!("arming PR watcher for {key}");
            (app, Vec::new())
        }
        _ => {
            app.pending_bot_watch_launches.insert(key.clone());
            (app, vec![Cmd::LaunchBotWatch { key }])
        }
    }
}

/// Handle [`Msg::LaneRunAction`]: launch a lane run for the selected board
/// ticket, per `docs/plans/board-lane-runs.md`'s "Decisions" section.
///
/// A no-op when no ticket is selected. If the ticket already has an active
/// lane run (pending launch, or [`RunIndicator::Starting`]/`Running`/
/// `Waiting` in `lane_run_status`), sets a status message instead of
/// launching another one -- terminal indicators (`Done`/`Failed`) don't
/// block a relaunch. A [`RunIndicator::Blocked`] run also refuses a
/// relaunch, so its escalation is answered first. Its message says the run
/// is blocked, not active, and names `tm runs finish` as the command that
/// ends it. Otherwise: zero configured (repo-compatible) lanes sets
/// a status message -- noting how many lanes were hidden for a backend
/// mismatch (`hidden_lane_count`) when that's why the list is empty, rather
/// than claiming nothing is configured at all; exactly one lane launches
/// directly (marking the ticket pending); more than one opens the lane
/// picker, highlighting the first lane.
///
/// A ticket whose readiness is [`Readiness::Blocked`] asks first (GitHub
/// issue #62): once the guards above pass, the blocked-launch confirmation
/// overlay ([`LaneConfirm`]) opens naming its blockers, and only
/// [`Msg::ConfirmAccept`] goes on to [`launch_lane`]. Ready, stackable, and
/// unknown tickets launch as before -- unknown deliberately so, since a
/// flaky readiness lookup must not turn every launch into a prompt.
fn lane_run_action(mut app: App) -> (App, Vec<Cmd>) {
    if app.lane_confirm.is_some() {
        return (app, Vec::new());
    }
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    let blocker_keys = ticket.readiness.blocker_labels();

    if matches!(
        app.lane_run_status.get(&key),
        Some(RunIndicator::Blocked { .. })
    ) {
        app.status_line = format!(
            "lane run for {key} is blocked: answer its escalation, then end the run \
             with `tm runs finish RUN_ID --status failed`"
        );
        return (app, Vec::new());
    }
    let active = app.pending_lane_launches.contains(&key)
        || matches!(
            app.lane_run_status.get(&key),
            Some(RunIndicator::Starting | RunIndicator::Running | RunIndicator::Waiting)
        );
    if active {
        app.status_line = format!("lane run already active for {key}");
        return (app, Vec::new());
    }

    if app.lane_names.is_empty() {
        app.status_line = if app.hidden_lane_count > 0 {
            format!(
                "no compatible lanes ({} hidden: backend mismatch)",
                app.hidden_lane_count
            )
        } else {
            "no lanes configured".to_string()
        };
        return (app, Vec::new());
    }

    if let Some(blocker_keys) = blocker_keys {
        app.lane_confirm = Some(LaneConfirm { key, blocker_keys });
        return (app, Vec::new());
    }
    launch_lane(app, key)
}

/// Handle [`Msg::MarkAuditedAction`]: open the mark-audited confirmation
/// for the selected ticket (GitHub issue #193). Only [`Msg::ConfirmAccept`]
/// goes on to [`Cmd::RecordAudit`], so a stray `Y` records nothing. A no-op
/// with no selection or while another confirmation is open.
fn mark_audited_action(mut app: App) -> (App, Vec<Cmd>) {
    if app.confirm_open() {
        return (app, Vec::new());
    }
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    app.audit_mark_confirm = Some(ticket.key.clone());
    (app, Vec::new())
}

/// Launch a lane run for `key` past [`lane_run_action`]'s guards (and, for
/// a blocked ticket, its confirmation): exactly one configured lane
/// launches directly, marking the ticket pending; more than one opens the
/// lane picker, highlighting the first lane.
fn launch_lane(mut app: App, key: String) -> (App, Vec<Cmd>) {
    match app.lane_names.len() {
        1 => {
            let lane = app.lane_names[0].clone();
            app.pending_lane_launches.insert(key.clone());
            (app, vec![Cmd::LaunchLaneRun { lane, key }])
        }
        _ => {
            app.show_lane_picker = true;
            app.lane_picker_selected = 0;
            (app, Vec::new())
        }
    }
}

/// Handle [`Msg::LanePickerSelect`]: launch a lane run for the selected board
/// ticket using the picker's highlighted lane, and close the picker.
///
/// A no-op (picker stays open) when `lane_picker_selected` is out of range,
/// mirroring [`filter_picker_select`]'s out-of-range behavior. If somehow no
/// ticket is selected, closes the picker without launching anything.
fn lane_picker_select(mut app: App) -> (App, Vec<Cmd>) {
    let Some(lane) = app.lane_names.get(app.lane_picker_selected).cloned() else {
        return (app, Vec::new());
    };
    let Some(ticket) = app.selected_ticket() else {
        app.show_lane_picker = false;
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    app.show_lane_picker = false;
    app.pending_lane_launches.insert(key.clone());
    (app, vec![Cmd::LaunchLaneRun { lane, key }])
}

/// Handle [`Msg::AuditAction`]: for the selected board ticket, attach to its
/// `tm-<scope>-<key>` session if [`App::audit_status`] reports a live `audit`
/// window, otherwise launch a new one. A no-op when no ticket is selected.
fn audit_action(app: App) -> (App, Vec<Cmd>) {
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    let window_live = app
        .audit_status
        .get(&key)
        .is_some_and(|entry| entry.window_live);
    let cmd = if window_live {
        Cmd::AttachSession {
            session_name: crate::work::naming::ticket_session_name(&app.session_slug, &key),
        }
    } else {
        Cmd::LaunchAudit { key }
    };
    (app, vec![cmd])
}

/// Handle [`Msg::WalkthroughAction`]: launch a change walkthrough for the
/// selected board ticket. A no-op when no ticket is selected.
///
/// No gating here: whether the ticket has a lane run, a PR, and a worktree
/// is read from the runs DB by
/// [`crate::work::walkthrough::launch_walkthrough`], whose refusal becomes
/// the status line. Unlike [`audit_action`] there is no attach-if-live
/// branch; a second press reports the live window and points at `s`.
fn walkthrough_action(app: App) -> (App, Vec<Cmd>) {
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    (app, vec![Cmd::LaunchWalkthrough { key }])
}

/// Handle [`Msg::SessionAction`]: attach to the selected board ticket's
/// `tm-<scope>-<key>` session. A no-op when no ticket is selected.
///
/// Deliberately unconditional, unlike [`audit_action`]'s attach-or-launch.
/// Two reasons:
///
/// - **There is nothing to launch.** A ticket's session is created by
///   whichever action happens to run first; `s` means "show me this ticket's
///   session", not "start something". Launching an action as a side effect of
///   asking to look would be a surprise.
/// - **No new liveness map is needed.** `audit_status`/`cleanup_status`
///   report whether a *specific action's window* is live, which is not the
///   same question as "does the session exist" — a session holding only a
///   `work` window, or only a `shell`, is perfectly attachable. Answering the
///   session question properly would mean another polled map on the board;
///   instead `tmux attach-session` answers it, and its failure becomes the
///   status line (see [`crate::tui::event`]'s `attach_session`). Cheaper, and
///   it cannot go stale between poll and keypress.
fn session_action(app: App) -> (App, Vec<Cmd>) {
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let session_name = crate::work::naming::ticket_session_name(&app.session_slug, &ticket.key);
    (app, vec![Cmd::AttachSession { session_name }])
}

/// Handle [`Msg::RunSessionAction`]: attach to the highlighted run card's
/// `tm-<slug>-<key>` session on [`Screen::Runs`] (GitHub issue #25), or the
/// highlighted row's on [`Screen::Overview`] (GitHub issue #83). A no-op
/// when nothing is highlighted.
///
/// Unconditional like [`session_action`] (no liveness pre-check: a dead or
/// never-created session surfaces as the `tmux` failure in the status line,
/// which cannot go stale between poll and keypress). The slug comes from the
/// *run's own* recorded scope via
/// [`crate::config::BackendIdentity::session_slug_for_scope`] — the watch
/// list is machine-wide, so `app.session_slug` (the invoking repo's slug)
/// would name the wrong session for another repo's run. Legacy unscoped rows
/// fall back to `app.session_slug`; when that is empty too (no repo config
/// loaded), the status line explains and no attach is attempted.
fn run_session_action(mut app: App) -> (App, Vec<Cmd>) {
    let selected = if app.screen == Screen::Overview {
        app.selected_overview_row()
            .map(|row| (row.key.scope.clone(), row.key.ticket.clone()))
    } else {
        app.selected_run_card()
            .map(|card| (card.scope.clone(), card.ticket.clone()))
    };
    let Some((scope, ticket)) = selected else {
        return (app, Vec::new());
    };
    let slug = match crate::config::BackendIdentity::session_slug_for_scope(&scope) {
        Some(slug) => slug,
        None if !app.session_slug.is_empty() => app.session_slug.clone(),
        None => {
            app.status_line =
                format!("cannot resolve a session for {ticket}: run has no recorded scope");
            return (app, Vec::new());
        }
    };
    let session_name = crate::work::naming::ticket_session_name(&slug, &ticket);
    (app, vec![Cmd::AttachSession { session_name }])
}

/// Handle [`Msg::ToggleOverview`]: switch between [`Screen::Runs`] and
/// [`Screen::Overview`] (ADR-0009 decision 2), handing the highlighted
/// ticket over as [`App::view_focus`] and loading the target view fresh, so
/// the focus lands on current data rather than whatever the target view
/// last showed (the overview also samples its system header). Closes the
/// run detail window if one is open. A no-op on any other screen.
fn toggle_overview(mut app: App) -> (App, Vec<Cmd>) {
    use crate::runs::overview::TicketKey;
    let (screen, focus, cmds) = match app.screen {
        Screen::Runs => (
            Screen::Overview,
            app.selected_run_card().map(|card| ViewFocus {
                key: TicketKey::new(&card.scope, &card.ticket),
                run_id: Some(card.id),
            }),
            vec![Cmd::LoadOverview, Cmd::LoadSystem],
        ),
        Screen::Overview => (
            Screen::Runs,
            app.selected_overview_row().map(|row| ViewFocus {
                key: row.key.clone(),
                run_id: row.run_id,
            }),
            vec![Cmd::LoadRuns],
        ),
        _ => return (app, Vec::new()),
    };
    app.screen = screen;
    app.view_focus = focus;
    app.show_run_detail = false;
    app.run_detail = None;
    (app, cmds)
}

/// Handle [`Msg::OverviewLoaded`]: replace `app.overview_rows`, keeping the
/// highlighted ticket highlighted by key — or, on the first load after
/// [`Msg::ToggleOverview`], highlighting the ticket it handed over — and
/// otherwise clamping the selection into bounds.
fn overview_loaded(app: &mut App, rows: Vec<crate::runs::overview::OverviewRow>) {
    let preferred = match app.view_focus.take() {
        Some(focus) => Some(focus.key),
        None => app.selected_overview_row().map(|row| row.key.clone()),
    };
    app.overview_rows = rows;
    if let Some(index) =
        preferred.and_then(|key| app.overview_rows.iter().position(|row| row.key == key))
    {
        app.overview_selected = index;
    } else if app.overview_selected >= app.overview_rows.len() {
        app.overview_selected = app.overview_rows.len().saturating_sub(1);
    }
}

/// The value after `current` in a cycle over `values` plus "no filter":
/// `None` steps to the first value, the last value steps back to `None`, and
/// a `current` no longer present in `values` (its runs vanished between
/// keypresses) restarts from the first value.
fn next_cycle_value(values: &[String], current: Option<&str>) -> Option<String> {
    match current {
        None => values.first().cloned(),
        Some(current) => match values.iter().position(|v| v == current) {
            Some(index) => values.get(index + 1).cloned(),
            None => values.first().cloned(),
        },
    }
}

/// The distinct non-empty values `field` takes across the loaded run cards,
/// sorted — the cycle order for the watch screen's view filters.
fn distinct_run_values(app: &App, field: impl Fn(&RunCard) -> &str) -> Vec<String> {
    let mut values: Vec<String> = app
        .runs
        .iter()
        .map(|card| field(card).to_string())
        .filter(|value| !value.is_empty())
        .collect();
    values.sort();
    values.dedup();
    values
}

/// Handle [`Msg::CycleRunKindFilter`] (GitHub issue #25 view controls):
/// advance `runs_kind_filter` through the distinct kinds among the loaded
/// runs, then back to unfiltered, reporting the new state on the status
/// line. The selection is re-clamped because the highlighted column may
/// have just lost cards.
fn cycle_run_kind_filter(mut app: App) -> (App, Vec<Cmd>) {
    let kinds = distinct_run_values(&app, |card| &card.kind);
    app.runs_kind_filter = next_cycle_value(&kinds, app.runs_kind_filter.as_deref());
    app.status_line = match &app.runs_kind_filter {
        Some(kind) => format!("showing kind: {kind}"),
        None => "kind filter cleared".to_string(),
    };
    clamp_runs_row(&mut app);
    (app, Vec::new())
}

/// Handle [`Msg::CycleRunScopeFilter`]: like [`cycle_run_kind_filter`], over
/// the runs' recorded scopes. Unscoped rows ([`crate::runs::is_unscoped`])
/// are not a meaningful bucket, so the cycle skips them; they are visible
/// only while no scope filter is active.
fn cycle_run_scope_filter(mut app: App) -> (App, Vec<Cmd>) {
    let mut scopes = distinct_run_values(&app, |card| &card.scope);
    scopes.retain(|scope| !crate::runs::is_unscoped(scope));
    app.runs_scope_filter = next_cycle_value(&scopes, app.runs_scope_filter.as_deref());
    app.status_line = match &app.runs_scope_filter {
        Some(scope) => format!("showing scope: {scope}"),
        None => "scope filter cleared".to_string(),
    };
    clamp_runs_row(&mut app);
    (app, Vec::new())
}

/// Handle [`Msg::ManualSessionAction`]: ensure the selected board ticket's
/// session holds the configured `[work.manual]` window layout, then attach.
/// A no-op when no ticket is selected.
///
/// Unlike [`session_action`], there *is* something to launch here — but only
/// the missing pieces of the operator's own default layout, never a driver
/// process, so no liveness map or run row is involved (see
/// [`crate::work::manual`]'s module docs). The config gate ("[work.manual]
/// unset disables the key") lives in
/// [`crate::work::manual::ensure_manual_session`], whose `NotConfigured`
/// error becomes the status line, mirroring [`audit_action`]'s posture.
fn manual_session_action(app: App) -> (App, Vec<Cmd>) {
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    (app, vec![Cmd::EnsureManualSession { key }])
}

/// Handle [`Msg::ViewRunAction`]: open the run detail overlay on
/// [`Screen::Board`] for the selected ticket's latest run, per
/// `docs/plans/board-run-detail.md`. A no-op when no ticket is selected or
/// off [`Screen::Board`] -- [`crate::tui::keymap::map_key`] only ever emits
/// this from there, but the check is kept explicit (rather than relying
/// solely on that gating, unlike [`audit_action`]/[`lane_run_action`]) so
/// this stays independently testable.
fn view_run_action(mut app: App) -> (App, Vec<Cmd>) {
    if app.screen == Screen::Overview {
        return view_overview_run_action(app);
    }
    if app.screen != Screen::Board {
        return (app, Vec::new());
    }
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    app.show_run_detail = true;
    app.run_detail = None;
    app.run_detail_scroll = 0;
    (app, vec![Cmd::LoadTicketRunDetail { key }])
}

/// The highlighted overview row's run, for the overview's by-run actions
/// (`v`, `L`). A not-started row has no run: the status line says so and
/// this returns `None`, as it does with no row at all.
fn overview_run_id(app: &mut App) -> Option<i64> {
    let row = app.selected_overview_row()?;
    let run_id = row.run_id;
    if run_id.is_none() {
        app.status_line = format!("no run recorded for {}", row.key.ticket);
    }
    run_id
}

/// [`view_run_action`] on [`Screen::Overview`] (GitHub issue #87, ADR-0009
/// decision 6): open the run detail overlay on the highlighted row's own
/// run, by id, so it needs no repo root.
fn view_overview_run_action(mut app: App) -> (App, Vec<Cmd>) {
    let Some(run_id) = overview_run_id(&mut app) else {
        return (app, Vec::new());
    };
    app.show_run_detail = true;
    app.run_detail = None;
    app.run_detail_scroll = 0;
    (app, vec![Cmd::LoadRunDetail { run_id }])
}

/// Handle [`Msg::OpenBoardAction`]: open `tm board` in the highlighted
/// overview row's repo root. A row whose root resolved neither from
/// `runs.repo_root` nor its worktree keeps the action disabled and says why
/// (ADR-0009 decision 5). A no-op off [`Screen::Overview`] or with no row.
fn open_board_action(mut app: App) -> (App, Vec<Cmd>) {
    if app.screen != Screen::Overview {
        return (app, Vec::new());
    }
    let Some(row) = app.selected_overview_row() else {
        return (app, Vec::new());
    };
    match row.repo_root.path() {
        Some(path) => {
            let repo_root = path.to_path_buf();
            (app, vec![Cmd::OpenBoardWindow { repo_root }])
        }
        None => {
            app.status_line = format!(
                "B disabled for {}: repo root unknown (no recorded repo_root and no worktree left)",
                row.key.ticket
            );
            (app, Vec::new())
        }
    }
}

/// Handle [`Msg::ViewLogsAction`]: open the selected ticket's latest run's
/// log file in a pager. A no-op (off [`Screen::Board`], or with no ticket
/// selected) mirroring [`view_run_action`]'s guard shape; actually resolving
/// a run/log path and shelling out happens in
/// [`crate::tui::event::run_cmds`]'s [`Cmd::ViewLogs`] interception, since
/// that needs the run store and a real terminal, neither of which `update`
/// has access to (it stays pure, per this module's doc comment).
///
/// On [`Screen::Overview`] (GitHub issue #87) it pages the highlighted row's
/// run log instead, by id ([`Cmd::ViewRunLogs`]).
fn view_logs_action(mut app: App) -> (App, Vec<Cmd>) {
    if app.screen == Screen::Overview {
        let cmds = overview_run_id(&mut app)
            .map(|run_id| Cmd::ViewRunLogs { run_id })
            .into_iter()
            .collect();
        return (app, cmds);
    }
    if app.screen != Screen::Board {
        return (app, Vec::new());
    }
    let Some(key) = app.selected_ticket().map(|ticket| ticket.key.clone()) else {
        return (app, Vec::new());
    };
    (app, vec![Cmd::ViewLogs { key }])
}

/// Handle [`Msg::ViewDiffAction`]: open the selected board ticket's worktree
/// in `vdiff`, per `docs/plans/board-vdiff-review-loop.md`'s "Decisions"
/// section.
///
/// A no-op (off [`Screen::Board`], or with no ticket selected) mirroring
/// [`view_logs_action`]'s guard shape. Gating is otherwise state-driven, not
/// column/status-driven (matching `a`/`w`, which have no per-status gating
/// either): a ticket with no entry in `lane_run_status` has no lane run at
/// all -- [`lane_run_indicator`] maps every possible run row to `Some`, so a
/// missing entry can only mean "no run row exists" -- and thus no worktree
/// for `vdiff` to open, so this sets a status-line message instead of
/// emitting [`Cmd::ViewDiff`]. A ticket whose lane run is still
/// [`RunIndicator::Starting`] (launcher child in flight, no run row yet)
/// gets the same treatment: there is no worktree path to resolve until the
/// run row exists. Every other indicator has a real run row -- and thus a
/// `worktree` column to resolve -- so [`Cmd::ViewDiff`]'s own resolution
/// (see [`crate::tui::event::resolve_vdiff_worktree`]) is left to catch the
/// rarer case of a worktree that was since removed (`tm work remove`).
fn view_diff_action(mut app: App) -> (App, Vec<Cmd>) {
    if app.screen != Screen::Board {
        return (app, Vec::new());
    }
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    match app.lane_run_status.get(&key) {
        None => {
            app.status_line = format!("no lane run for {key} -- press w first");
            (app, Vec::new())
        }
        Some(RunIndicator::Starting) => {
            app.status_line = format!("lane run for {key} is still starting");
            (app, Vec::new())
        }
        Some(_) => (app, vec![Cmd::ViewDiff { key }]),
    }
}

/// Handle [`Msg::ReviewFixAction`]: dispatch a fix pass over `key`'s
/// captured `vdiff` review comments, per
/// `docs/plans/board-vdiff-review-loop.md`'s "Decisions" section.
///
/// A no-op (off [`Screen::Board`], or with no ticket selected), and the same
/// "no lane run at all" gate [`view_diff_action`] uses -- for the identical
/// reason: `tm review fix` needs the ticket's existing worktree and branch,
/// which only exist once a lane run has provisioned them. Unlike
/// `view_diff_action`, a `RunIndicator::Starting` ticket is *not* blocked
/// here: the fix pass is a watched-child launch (like `w`/`b`), so it is
/// fine to queue it up even before the lane run's own preflight finishes --
/// `tm review fix`'s own preflight (see the module doc comment on
/// `docs/plans/board-vdiff-review-loop.md`) will simply fail fast with a
/// clear stderr message if the worktree still doesn't exist by the time it
/// runs, which [`Msg::ReviewFixLaunchResult`] surfaces in the status line.
fn review_fix_action(mut app: App) -> (App, Vec<Cmd>) {
    if app.screen != Screen::Board {
        return (app, Vec::new());
    }
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    if !app.lane_run_status.contains_key(&key) {
        app.status_line = format!("no lane run for {key} -- press w first");
        return (app, Vec::new());
    }
    app.status_line = format!("dispatching fix pass for {key}");
    (app, vec![Cmd::LaunchReviewFix { key }])
}

/// Handle [`Msg::Tick`]: a no-op off [`Screen::Runs`]/[`Screen::Board`].
///
/// On [`Screen::Runs`], increments `watch_tick` and emits [`Cmd::LoadRuns`]
/// every 2nd tick (plus [`Cmd::LoadRunDetail`] when the detail window is
/// open) and [`Cmd::ReapRuns`] every 120th tick (~30s at the 250ms poll
/// interval).
///
/// On [`Screen::Board`], increments the same counter and emits
/// [`Cmd::LoadAuditStatus`], [`Cmd::LoadLaneRunStatus`],
/// [`Cmd::LoadBotWatchStatus`], [`Cmd::LoadCleanupStatus`] and
/// [`Cmd::LoadAutoReviewStatus`] every 8th tick (~2s) -- the board polls every
/// badge source on its own clock while leaving the Jira ticket list itself on
/// manual refresh (`r`). The five polls stay separate `Cmd`s (not merged into
/// one query) since a ticket can legitimately carry all five badges at once,
/// each keyed off a different run `kind`.
/// Additionally, while the run detail overlay is open (`show_run_detail`),
/// emits [`Cmd::LoadTicketRunDetail`] for the selected ticket every 2nd tick
/// (~500ms), matching the watch screen's detail refresh cadence.
fn tick(mut app: App) -> (App, Vec<Cmd>) {
    match app.screen {
        Screen::Overview => {
            app.watch_tick += 1;
            let mut cmds = Vec::new();
            if app.watch_tick.is_multiple_of(2) {
                cmds.push(Cmd::LoadOverview);
                if app.show_run_detail
                    && let Some(run_id) = app.selected_overview_row().and_then(|row| row.run_id)
                {
                    cmds.push(Cmd::LoadRunDetail { run_id });
                }
            }
            // ~2s: long enough for a steady CPU percentage, and the tree
            // walk behind it stays cheap.
            if app.watch_tick.is_multiple_of(8) {
                cmds.push(Cmd::LoadSystem);
                cmds.extend(crate::tui::autopilot::status_cmd(&app));
            }
            if app.watch_tick.is_multiple_of(120) {
                cmds.push(Cmd::ReapRuns);
            }
            (app, cmds)
        }
        Screen::Runs => {
            app.watch_tick += 1;
            let mut cmds = Vec::new();

            if app.watch_tick.is_multiple_of(2) {
                cmds.push(Cmd::LoadRuns);
                if app.show_run_detail
                    && let Some(card) = app.selected_run_card()
                {
                    cmds.push(Cmd::LoadRunDetail { run_id: card.id });
                }
            }

            if app.watch_tick.is_multiple_of(120) {
                cmds.push(Cmd::ReapRuns);
            }

            (app, cmds)
        }
        Screen::Board => {
            app.watch_tick += 1;
            let mut cmds = Vec::new();
            if app.watch_tick.is_multiple_of(8) {
                // Reap before the status loads so a run whose process or
                // tmux session died surfaces as terminal on this very poll,
                // unblocking the lane guard without a staleness wait
                // (GitHub issue #26).
                cmds.push(Cmd::ReapRuns);
                cmds.push(Cmd::LoadAuditStatus);
                cmds.push(Cmd::LoadLaneRunStatus);
                cmds.push(Cmd::LoadBotWatchStatus);
                cmds.push(Cmd::LoadCleanupStatus);
                cmds.push(Cmd::LoadAutoReviewStatus);
                cmds.extend(crate::tui::autopilot::status_cmd(&app));
            }
            if app.watch_tick.is_multiple_of(2)
                && app.show_run_detail
                && let Some(ticket) = app.selected_ticket()
            {
                cmds.push(Cmd::LoadTicketRunDetail {
                    key: ticket.key.clone(),
                });
            }
            (app, cmds)
        }
        // ~2s, like the board's badges: row states follow the sweep.
        Screen::MergeQueue => {
            app.watch_tick += 1;
            let cmds = if app.watch_tick.is_multiple_of(8) {
                crate::tui::merge_queue::reload_cmd(&app)
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
            (app, cmds)
        }
        _ => (app, Vec::new()),
    }
}

/// Handle [`Msg::RunsLoaded`]: replace `app.runs` with server truth,
/// preferring to keep the previously selected run card selected (by id) if
/// it still exists, otherwise clamping the row within the current column
/// (mirroring [`clamp_row`]'s board behavior). On the first load after
/// [`Msg::ToggleOverview`] the handed-over ticket wins instead: its focused
/// run if that card is visible, else any visible card of the ticket. Runs
/// load on a worker thread (GitHub issue #290), so a load can land after
/// `Tab` moved to another screen; that load leaves the focus for the
/// screen it was handed to.
fn runs_loaded(app: &mut App, cards: Vec<RunCard>) {
    let preferred_id = app.selected_run_card().map(|c| c.id);
    let focus = if app.screen == Screen::Runs {
        app.view_focus.take()
    } else {
        None
    };
    app.runs = cards;

    let found = match focus {
        Some(focus) => select_focused_run(app, &focus),
        None => preferred_id.is_some_and(|id| select_run_by_id(app, id)),
    };
    if !found {
        clamp_runs_row(app);
    }
}

/// Select the run card with id `id`, if it exists in `app.runs`. Returns
/// whether it was found.
fn select_run_by_id(app: &mut App, id: i64) -> bool {
    for col in 0..RUN_COLUMNS.len() {
        if let Some(row) = app.runs_in_col(col).iter().position(|c| c.id == id) {
            app.runs_selected_col = col;
            app.runs_selected_row = row;
            return true;
        }
    }
    false
}

/// Select `focus`'s run card if visible, else the first visible card of
/// `focus`'s ticket. Returns whether either was found.
fn select_focused_run(app: &mut App, focus: &ViewFocus) -> bool {
    if focus.run_id.is_some_and(|id| select_run_by_id(app, id)) {
        return true;
    }
    for col in 0..RUN_COLUMNS.len() {
        if let Some(row) = app
            .runs_in_col(col)
            .iter()
            .position(|c| c.scope == focus.key.scope && c.ticket == focus.key.ticket)
        {
            app.runs_selected_col = col;
            app.runs_selected_row = row;
            return true;
        }
    }
    false
}

/// Clamp `runs_selected_row` into the bounds of the currently selected run
/// column, resetting to `0` when that column is empty.
fn clamp_runs_row(app: &mut App) {
    match app.runs_in_col(app.runs_selected_col).len() {
        0 => app.runs_selected_row = 0,
        len if app.runs_selected_row >= len => app.runs_selected_row = len - 1,
        _ => {}
    }
}

/// Handle [`Msg::OpenRank`]: switch to [`Screen::Rank`], reset any stale
/// selection/grab state, and fetch the project's full ranked ticket list.
fn open_rank(mut app: App) -> (App, Vec<Cmd>) {
    app.screen = Screen::Rank;
    app.rank_selected = 0;
    app.rank_grab_origin = None;
    app.rank_snapshot = None;
    app.status_line = "Loading priority list...".to_string();
    let query = TicketQuery::Ranked {
        project_key: app.project_key.clone(),
    };
    (app, vec![Cmd::FetchRankTickets { query }])
}

/// Handle [`Msg::RankTicketsLoaded`]: replace `rank_tickets` with server
/// truth, clearing any in-progress grab (a fresh load always reflects the
/// current server state) and preferring to keep the previously highlighted
/// ticket selected if it still exists.
fn rank_tickets_loaded(app: &mut App, tickets: Vec<TicketSummary>) {
    let preferred_key = app.rank_selected_ticket().map(|t| t.key.clone());
    app.rank_tickets = tickets;
    app.rank_grab_origin = None;
    app.rank_snapshot = None;
    let found =
        preferred_key.is_some_and(
            |key| match app.rank_tickets.iter().position(|t| t.key == key) {
                Some(pos) => {
                    app.rank_selected = pos;
                    true
                }
                None => false,
            },
        );
    if !found {
        clamp_rank_selected(app);
    }
}

/// Clamp `rank_selected` into the bounds of `rank_tickets`, resetting to `0`
/// when the list is empty.
fn clamp_rank_selected(app: &mut App) {
    match app.rank_tickets.len() {
        0 => app.rank_selected = 0,
        len if app.rank_selected >= len => app.rank_selected = len - 1,
        _ => {}
    }
}

/// Handle [`Msg::RankGrabToggle`]: grab the highlighted ticket if nothing is
/// grabbed, or drop it (emitting [`Cmd::RankTicket`] if its position
/// changed) if it is. A no-op on an empty list.
fn rank_grab_toggle(mut app: App) -> (App, Vec<Cmd>) {
    if app.rank_tickets.is_empty() {
        return (app, Vec::new());
    }

    match app.rank_grab_origin {
        None => {
            app.rank_grab_origin = Some(app.rank_selected);
            app.rank_snapshot = Some(app.rank_tickets.clone());
            (app, Vec::new())
        }
        Some(origin) => {
            app.rank_grab_origin = None;
            app.rank_snapshot = None;
            if app.rank_selected == origin {
                return (app, Vec::new());
            }
            let key = app.rank_tickets[app.rank_selected].key.clone();
            // Invariant: reaching the `None` arm below means `rank_selected`
            // is the last index (no ticket below), so `Before` isn't taken;
            // the `rank_selected == origin` check above guarantees the
            // ticket actually moved, so there must be a ticket above it too
            // (a single-item list can't move away from its own origin). Use
            // `.get` with a wrapping subtraction anyway rather than direct
            // indexing, so a future change to that invariant can't turn this
            // into a subtract-with-overflow panic.
            let anchor = match app.rank_tickets.get(app.rank_selected + 1) {
                Some(next) => Some(RankAnchor::Before(next.key.clone())),
                None => app
                    .rank_tickets
                    .get(app.rank_selected.wrapping_sub(1))
                    .map(|prev| RankAnchor::After(prev.key.clone())),
            };
            let Some(anchor) = anchor else {
                return (app, Vec::new());
            };
            (app, vec![Cmd::RankTicket { key, anchor }])
        }
    }
}

/// Handle [`Msg::Back`] while a ticket is grabbed on the rank screen: restore
/// the pre-grab order and selection, cancelling the in-progress move.
fn rank_cancel_grab(app: &mut App) {
    if let Some(origin) = app.rank_grab_origin.take()
        && let Some(snapshot) = app.rank_snapshot.take()
    {
        app.rank_tickets = snapshot;
        app.rank_selected = origin;
    }
}

/// Handle [`Msg::OpenRetro`]: switch to [`Screen::Retro`] and fetch its
/// ticket list. Resets every piece of in-progress defect-flow state, mostly
/// as defense in depth -- normal navigation can't reach `Board` with any of
/// it still set, since [`retro_recorded`]/[`retro_cancel_defect_flow`] always
/// clear it first.
fn open_retro(mut app: App) -> (App, Vec<Cmd>) {
    app.screen = Screen::Retro;
    app.retro_selected = 0;
    app.show_retro_severity_picker = false;
    app.show_retro_note_entry = false;
    app.retro_note_draft.clear();
    app.retro_action_key = None;
    app.retro_pending_severity = None;
    app.status_line = "Loading retro board...".to_string();
    let query = TicketQuery::ShippedAwaitingRetro {
        project_key: app.project_key.clone(),
    };
    (app, vec![Cmd::FetchRetroTickets { query }])
}

/// Handle [`Msg::RetroTicketsLoaded`]: replace `retro_tickets` with server
/// truth, preferring to keep the previously highlighted ticket selected if
/// it still exists, otherwise clamping into the new bounds.
fn retro_tickets_loaded(app: &mut App, tickets: Vec<RetroRow>) {
    let preferred_key = app.retro_selected_ticket().map(|t| t.key.clone());
    app.retro_tickets = tickets;
    let found = preferred_key.is_some_and(|key| {
        match app.retro_tickets.iter().position(|t| t.key == key) {
            Some(pos) => {
                app.retro_selected = pos;
                true
            }
            None => false,
        }
    });
    if !found {
        clamp_retro_selected(app);
    }
}

/// Clamp `retro_selected` into the bounds of `retro_tickets`, resetting to
/// `0` when the list is empty.
fn clamp_retro_selected(app: &mut App) {
    match app.retro_tickets.len() {
        0 => app.retro_selected = 0,
        len if app.retro_selected >= len => app.retro_selected = len - 1,
        _ => {}
    }
}

/// Handle [`Msg::RetroDefectStart`]: capture the highlighted ticket's key
/// and open the severity picker, highlighting [`RetroSeverity::Minor`]
/// first. A no-op when nothing is highlighted.
fn retro_defect_start(mut app: App) -> (App, Vec<Cmd>) {
    let Some(ticket) = app.retro_selected_ticket() else {
        return (app, Vec::new());
    };
    app.retro_action_key = Some(ticket.key.clone());
    app.show_retro_severity_picker = true;
    app.retro_severity_selected = 0;
    (app, Vec::new())
}

/// Handle [`Msg::RetroSeverityPickerSelect`]: record the highlighted
/// severity and move on to the note-entry step. A no-op (picker stays open)
/// if `retro_action_key` is somehow unset -- defense in depth, since
/// [`retro_defect_start`] is the only way to set `show_retro_severity_picker`
/// and always sets it alongside `retro_action_key`.
fn retro_severity_picker_select(mut app: App) -> (App, Vec<Cmd>) {
    if app.retro_action_key.is_none() {
        return (app, Vec::new());
    }
    let severity = RETRO_SEVERITIES[app.retro_severity_selected.min(RETRO_SEVERITIES.len() - 1)];
    app.retro_pending_severity = Some(severity);
    app.show_retro_severity_picker = false;
    app.show_retro_note_entry = true;
    app.retro_note_draft.clear();
    (app, Vec::new())
}

/// Discard an in-progress defect flow (from either the severity picker or
/// the note-entry step): the ticket stays on the board, nothing is recorded.
fn retro_cancel_defect_flow(app: &mut App) {
    app.show_retro_severity_picker = false;
    app.show_retro_note_entry = false;
    app.retro_note_draft.clear();
    app.retro_action_key = None;
    app.retro_pending_severity = None;
}

/// Handle [`Msg::RetroNoteSubmit`]: record [`RetroVerdict::Defect`] with the
/// severity chosen earlier in the flow and whatever note text has been
/// typed (trimmed; empty becomes `None` rather than recording a blank
/// note). A no-op (clears the flow with nothing recorded) if
/// `retro_action_key`/`retro_pending_severity` are somehow unset --
/// [`retro_severity_picker_select`] always sets both before
/// `show_retro_note_entry` goes up.
fn retro_note_submit(mut app: App) -> (App, Vec<Cmd>) {
    let key = app.retro_action_key.take();
    let severity = app.retro_pending_severity.take();
    let notes = std::mem::take(&mut app.retro_note_draft);
    app.show_retro_note_entry = false;

    let (Some(key), Some(severity)) = (key, severity) else {
        return (app, Vec::new());
    };
    let notes = {
        let trimmed = notes.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };
    (
        app,
        vec![Cmd::RecordRetro {
            key,
            verdict: RetroVerdict::Defect,
            severity: Some(severity),
            notes,
        }],
    )
}

/// Handle [`Msg::RetroMarkClean`]: record [`RetroVerdict::Clean`] for the
/// highlighted ticket directly, no picker. A no-op when nothing is
/// highlighted.
fn retro_mark_clean(app: App) -> (App, Vec<Cmd>) {
    let Some(ticket) = app.retro_selected_ticket() else {
        return (app, Vec::new());
    };
    let key = ticket.key.clone();
    (
        app,
        vec![Cmd::RecordRetro {
            key,
            verdict: RetroVerdict::Clean,
            severity: None,
            notes: None,
        }],
    )
}

/// Handle [`Msg::RetroRecorded`]: drop `key` from `retro_tickets` (it now
/// has a verdict, so it's no longer awaiting one) and report it in the
/// status line. Clamps `retro_selected` into the shrunk list's bounds.
fn retro_recorded(app: &mut App, key: &str, verdict: RetroVerdict) {
    app.retro_tickets.retain(|t| t.key != key);
    clamp_retro_selected(app);
    app.status_line = format!("Recorded {} for {key}", verdict.as_str());
}

/// Handle [`Msg::OpenFilterPicker`]: show the picker, highlight the currently
/// active filter, and fetch assignable users if they haven't been cached yet.
fn open_filter_picker(mut app: App) -> (App, Vec<Cmd>) {
    app.show_filter_picker = true;
    app.filter_picker_error = None;
    app.filter_picker_selected = app
        .filter_options()
        .iter()
        .position(|option| option == &app.filter)
        .unwrap_or(0);

    let cmds = if app.assignable_users.is_none() {
        vec![Cmd::FetchAssignableUsers {
            project: app.project_key.clone(),
        }]
    } else {
        Vec::new()
    };
    (app, cmds)
}

/// Handle [`Msg::FilterPickerSelect`]: apply the highlighted option as the
/// active filter, close the picker, and refetch tickets under the new
/// filter.
fn filter_picker_select(mut app: App) -> (App, Vec<Cmd>) {
    let Some(filter) = app
        .filter_options()
        .get(app.filter_picker_selected)
        .cloned()
    else {
        return (app, Vec::new());
    };
    app.filter = filter;
    app.show_filter_picker = false;
    app.status_line = "Refreshing...".to_string();
    let query = app.board_query();
    (app, vec![Cmd::FetchTickets { query }])
}

/// Handle [`Msg::OpenAssignPicker`]: show the picker for the selected card,
/// and fetch assignable users if they haven't been cached yet. A no-op if no
/// ticket is selected (e.g. an empty board).
fn open_assign_picker(mut app: App) -> (App, Vec<Cmd>) {
    let Some(ticket) = app.selected_ticket() else {
        return (app, Vec::new());
    };
    app.assign_picker_key = Some(ticket.key.clone());
    app.show_assign_picker = true;
    app.assign_picker_error = None;
    app.assign_picker_selected = 0;

    let cmds = if app.assignable_users.is_none() {
        vec![Cmd::FetchAssignableUsers {
            project: app.project_key.clone(),
        }]
    } else {
        Vec::new()
    };
    (app, cmds)
}

/// Handle [`Msg::AssignPickerSelect`]: apply the highlighted choice to the
/// ticket the picker was opened on, and close the picker. A no-op if the
/// selection is out of range or the picker's target ticket is somehow unset.
fn assign_picker_select(mut app: App) -> (App, Vec<Cmd>) {
    let Some(choice) = app
        .assign_options()
        .get(app.assign_picker_selected)
        .cloned()
    else {
        return (app, Vec::new());
    };
    let Some(key) = app.assign_picker_key.take() else {
        return (app, Vec::new());
    };
    app.show_assign_picker = false;
    app.status_line = format!("Assigning {key}...");
    (app, vec![Cmd::AssignTicket { key, choice }])
}

/// Handle [`Msg::Enter`]: activate whatever is selected on the current
/// screen.
fn enter(mut app: App) -> (App, Vec<Cmd>) {
    match app.screen {
        Screen::Board => {
            if app.selected_ticket().is_some() {
                app.screen = Screen::Detail;
            }
            (app, Vec::new())
        }
        Screen::Detail => match app.selected_ticket() {
            Some(ticket) => {
                let key = ticket.key.clone();
                (app, vec![Cmd::FetchTransitions { key }])
            }
            None => (app, Vec::new()),
        },
        Screen::TransitionMenu => {
            let cmd = match (
                app.selected_ticket(),
                app.transitions.get(app.transition_selected),
            ) {
                (Some(ticket), Some(transition)) => Some(Cmd::ApplyTransition {
                    key: ticket.key.clone(),
                    transition_id: transition.id.clone(),
                }),
                _ => None,
            };
            (app, cmd.into_iter().collect())
        }
        // `map_key` routes Enter/Space on the rank screen to
        // `Msg::RankGrabToggle`, never `Msg::Enter`; kept as a no-op so
        // `Screen` stays exhaustively matched here.
        Screen::Rank => (app, Vec::new()),
        // `map_key` never emits `Msg::Enter` while `show_run_detail` is set,
        // so this only fires with the detail window closed.
        Screen::Runs => match app.selected_run_card() {
            Some(card) => {
                let run_id = card.id;
                app.show_run_detail = true;
                app.run_detail = None;
                app.run_detail_scroll = 0;
                (app, vec![Cmd::LoadRunDetail { run_id }])
            }
            None => (app, Vec::new()),
        },
        // `d`/`c` are the retro board's actions; `Enter` has nothing to
        // drill into here, kept as a no-op so `Screen` stays exhaustively
        // matched.
        Screen::Retro => (app, Vec::new()),
        // The overview opens run detail with `v` (GitHub issue #87), not
        // `Enter`, matching the board.
        Screen::Overview => (app, Vec::new()),
        // `map_key` routes Enter on the merge queue to
        // `Msg::MergeQueueGrabToggle`.
        Screen::MergeQueue => (app, Vec::new()),
    }
}

/// Handle [`Msg::Back`]: step back a screen, or quit from the board. On the
/// rank screen, cancels an in-progress grab instead of leaving the screen if
/// one is active (so `Esc`/`q` can never quit or navigate away mid-grab). On
/// the runs screen, closes the detail window if one is open instead of
/// quitting (`tm runs watch` has no screen to fall back to, so `Back` quits
/// only once the window is already closed). The board mirrors that: if the
/// run detail overlay ([`Msg::ViewRunAction`]) is open, `Back` closes it
/// instead of quitting. Likewise, with a board search query applied
/// (GitHub issue #152), `Back` clears it instead of quitting.
fn back(app: &mut App) {
    match app.screen {
        Screen::Board => {
            if app.show_run_detail {
                app.show_run_detail = false;
                app.run_detail = None;
            } else if !app.board_search_query.is_empty() {
                edit_search_query(app, String::clear);
            } else {
                app.quit = true;
            }
        }
        Screen::Detail => app.screen = Screen::Board,
        Screen::TransitionMenu => app.screen = Screen::Detail,
        Screen::Rank => {
            if app.is_rank_grabbed() {
                rank_cancel_grab(app);
            } else {
                app.screen = Screen::Board;
            }
        }
        Screen::Runs => {
            if app.show_run_detail {
                app.show_run_detail = false;
                app.run_detail = None;
            } else {
                app.quit = true;
            }
        }
        // `map_key` routes Esc/`q` to `Msg::RetroSeverityPickerClose`/
        // `Msg::RetroNoteCancel` while either overlay is open, so `Back`
        // only ever fires here with both closed.
        Screen::Retro => app.screen = Screen::Board,
        // `tm overview` has no screen to fall back to: like the runs
        // screen, it closes an open run detail window first.
        Screen::Overview => {
            if app.show_run_detail {
                app.show_run_detail = false;
                app.run_detail = None;
            } else {
                app.quit = true;
            }
        }
        Screen::MergeQueue => crate::tui::merge_queue::back(app),
    }
}

/// Move the current selection/scroll up by one, saturating at the top. On
/// the rank screen, moves the grabbed ticket itself (cursor follows it)
/// instead of just the cursor while a grab is active.
fn move_up(app: &mut App) {
    match app.screen {
        Screen::Board => {
            if app.show_run_detail {
                app.run_detail_scroll = app.run_detail_scroll.saturating_sub(1);
            } else {
                app.selected_row = app.selected_row.saturating_sub(1);
            }
        }
        Screen::Detail => app.detail_scroll = app.detail_scroll.saturating_sub(1),
        Screen::TransitionMenu => {
            app.transition_selected = app.transition_selected.saturating_sub(1);
        }
        Screen::Rank => {
            if app.is_rank_grabbed() {
                rank_swap_up(app);
            } else {
                app.rank_selected = app.rank_selected.saturating_sub(1);
            }
        }
        Screen::Runs => {
            if app.show_run_detail {
                app.run_detail_scroll = app.run_detail_scroll.saturating_sub(1);
            } else {
                app.runs_selected_row = app.runs_selected_row.saturating_sub(1);
            }
        }
        Screen::Retro => {
            app.retro_selected = app.retro_selected.saturating_sub(1);
        }
        Screen::Overview if app.show_run_detail => {
            app.run_detail_scroll = app.run_detail_scroll.saturating_sub(1);
        }
        Screen::Overview => match app.overview_layout {
            OverviewLayout::Queue => {
                app.overview_selected = app.overview_selected.saturating_sub(1);
            }
            OverviewLayout::Columns => move_overview_in_column(app, -1),
        },
        Screen::MergeQueue => crate::tui::merge_queue::move_by(app, -1),
    }
}

/// Move the current selection/scroll down by one, clamping at the bottom of
/// the relevant list. Detail scroll has no known upper bound at this layer,
/// so it is left to increase; the detail view clamps what it displays.
fn move_down(app: &mut App) {
    match app.screen {
        Screen::Board => {
            if app.show_run_detail {
                app.run_detail_scroll = app.run_detail_scroll.saturating_add(1);
            } else if let Some(len) = current_column_len(app) {
                app.selected_row = (app.selected_row + 1).min(len - 1);
            }
        }
        Screen::Detail => app.detail_scroll = app.detail_scroll.saturating_add(1),
        Screen::TransitionMenu => {
            if !app.transitions.is_empty() {
                app.transition_selected =
                    (app.transition_selected + 1).min(app.transitions.len() - 1);
            }
        }
        Screen::Rank => {
            if app.is_rank_grabbed() {
                rank_swap_down(app);
            } else if !app.rank_tickets.is_empty() {
                app.rank_selected = (app.rank_selected + 1).min(app.rank_tickets.len() - 1);
            }
        }
        Screen::Runs => {
            if app.show_run_detail {
                app.run_detail_scroll = app.run_detail_scroll.saturating_add(1);
            } else {
                let len = app.runs_in_col(app.runs_selected_col).len();
                if len > 0 {
                    app.runs_selected_row = (app.runs_selected_row + 1).min(len - 1);
                }
            }
        }
        Screen::Retro => {
            if !app.retro_tickets.is_empty() {
                app.retro_selected = (app.retro_selected + 1).min(app.retro_tickets.len() - 1);
            }
        }
        Screen::Overview if app.show_run_detail => {
            app.run_detail_scroll = app.run_detail_scroll.saturating_add(1);
        }
        Screen::Overview => match app.overview_layout {
            OverviewLayout::Queue => {
                if !app.overview_rows.is_empty() {
                    app.overview_selected =
                        (app.overview_selected + 1).min(app.overview_rows.len() - 1);
                }
            }
            OverviewLayout::Columns => move_overview_in_column(app, 1),
        },
        Screen::MergeQueue => crate::tui::merge_queue::move_by(app, 1),
    }
}

/// Swap the grabbed ticket with its upstairs neighbor and follow it with the
/// cursor, clamping (no-op) at the top of the list.
fn rank_swap_up(app: &mut App) {
    if app.rank_selected == 0 {
        return;
    }
    app.rank_tickets
        .swap(app.rank_selected, app.rank_selected - 1);
    app.rank_selected -= 1;
}

/// Swap the grabbed ticket with its downstairs neighbor and follow it with
/// the cursor, clamping (no-op) at the bottom of the list.
fn rank_swap_down(app: &mut App) {
    if app.rank_tickets.is_empty() || app.rank_selected >= app.rank_tickets.len() - 1 {
        return;
    }
    app.rank_tickets
        .swap(app.rank_selected, app.rank_selected + 1);
    app.rank_selected += 1;
}

/// Move the selected column left by one, saturating at the first column. A
/// no-op outside [`Screen::Board`]/[`Screen::Runs`], on an empty board, or
/// while the run detail window is open.
fn move_left(app: &mut App) {
    match app.screen {
        Screen::Board if !app.columns.is_empty() => {
            app.selected_col = app.selected_col.saturating_sub(1);
            clamp_row(app);
        }
        Screen::Runs if !app.show_run_detail => {
            app.runs_selected_col = app.runs_selected_col.saturating_sub(1);
            clamp_runs_row(app);
        }
        Screen::Overview if app.overview_layout == OverviewLayout::Columns => {
            move_overview_column(app, -1);
        }
        _ => {}
    }
}

/// Move the selected column right by one, clamping at the last column. A
/// no-op outside [`Screen::Board`]/[`Screen::Runs`], on an empty board, or
/// while the run detail window is open.
fn move_right(app: &mut App) {
    match app.screen {
        Screen::Board if !app.columns.is_empty() => {
            app.selected_col = (app.selected_col + 1).min(app.columns.len() - 1);
            clamp_row(app);
        }
        Screen::Runs if !app.show_run_detail => {
            app.runs_selected_col = (app.runs_selected_col + 1).min(RUN_COLUMNS.len() - 1);
            clamp_runs_row(app);
        }
        Screen::Overview if app.overview_layout == OverviewLayout::Columns => {
            move_overview_column(app, 1);
        }
        _ => {}
    }
}

/// [`OverviewLayout::Columns`]' `j`/`k`: move the selection `step` cards
/// within the highlighted row's column, clamping at its ends.
fn move_overview_in_column(app: &mut App, step: isize) {
    let Some(stage) = app.selected_overview_row().map(|row| row.stage) else {
        return;
    };
    let column = app.overview_rows_in_stage(stage);
    let Some(pos) = column.iter().position(|&i| i == app.overview_selected) else {
        return;
    };
    let target = pos.saturating_add_signed(step).min(column.len() - 1);
    app.overview_selected = column[target];
}

/// [`OverviewLayout::Columns`]' `h`/`l`: move the selection to the nearest
/// non-empty column in direction `step` (`-1` left, `1` right), keeping the
/// card position where that column has one and clamping to its last card
/// otherwise. A no-op at the outermost non-empty column.
fn move_overview_column(app: &mut App, step: isize) {
    use crate::runs::overview::LIFECYCLE_COLUMNS;
    let Some(stage) = app.selected_overview_row().map(|row| row.stage) else {
        return;
    };
    let pos = app
        .overview_rows_in_stage(stage)
        .iter()
        .position(|&i| i == app.overview_selected)
        .unwrap_or(0);
    let Some(mut col) = LIFECYCLE_COLUMNS.iter().position(|&s| s == stage) else {
        return;
    };
    while let Some(next) = col
        .checked_add_signed(step)
        .filter(|&c| c < LIFECYCLE_COLUMNS.len())
    {
        col = next;
        let column = app.overview_rows_in_stage(LIFECYCLE_COLUMNS[col]);
        if let Some(&index) = column.get(pos).or(column.last()) {
            app.overview_selected = index;
            return;
        }
    }
}

/// The number of search-visible tickets in the currently selected column,
/// or `None` if there are no columns.
fn current_column_len(app: &App) -> Option<usize> {
    app.columns
        .get(app.selected_col)
        .map(|_| app.tickets_in_col(app.selected_col).len())
}

/// Apply `edit` to [`App::board_search_query`], then re-establish the
/// selection on a visible card: the same one if it still matches, otherwise
/// clamped within the filtered column.
fn edit_search_query(app: &mut App, edit: impl FnOnce(&mut String)) {
    let preferred_key = app.selected_ticket().map(|t| t.key.clone());
    edit(&mut app.board_search_query);
    reselect(app, preferred_key);
}

/// Clamp `selected_row` into the bounds of the currently selected column's
/// visible tickets, resetting to `0` when none are visible.
fn clamp_row(app: &mut App) {
    match current_column_len(app) {
        Some(0) | None => app.selected_row = 0,
        Some(len) if app.selected_row >= len => app.selected_row = len - 1,
        Some(_) => {}
    }
}

/// Flatten every column's tickets back into a single list, in column then
/// fetch order.
fn flatten(columns: &[Column]) -> Vec<TicketSummary> {
    columns.iter().flat_map(|c| c.tickets.clone()).collect()
}

/// Select the ticket with key `key`, if it is visible under the board
/// search query. Returns whether it was found.
fn select_by_key(app: &mut App, key: &str) -> bool {
    for col_index in 0..app.columns.len() {
        let tickets = app.tickets_in_col(col_index);
        if let Some(row_index) = tickets.iter().position(|t| t.key == key) {
            app.selected_col = col_index;
            app.selected_row = row_index;
            return true;
        }
    }
    false
}

/// Re-establish selection after `app.columns` has been rebuilt: prefer
/// keeping `preferred_key` selected if it still exists, otherwise clamp the
/// existing indices into the new bounds.
fn reselect(app: &mut App, preferred_key: Option<String>) {
    let found = preferred_key.is_some_and(|key| select_by_key(app, &key));
    if !found {
        clamp_selection(app);
    }
}

/// Clamp `selected_col`/`selected_row` into the bounds of `columns`,
/// resetting both to `0` when `columns` is empty.
fn clamp_selection(app: &mut App) {
    if app.columns.is_empty() {
        app.selected_col = 0;
        app.selected_row = 0;
        return;
    }
    if app.selected_col >= app.columns.len() {
        app.selected_col = app.columns.len() - 1;
    }
    clamp_row(app);
}

/// Whether `ticket` matches the board search `query` (GitHub issues #152,
/// #198): its key, its summary, its parent epic's key, or its parent epic's
/// title contains `query`. `query` must already be lowercased; the ticket
/// side is lowercased here, so the match ignores case. A ticket with no epic
/// matches on its own key and summary only.
fn search_matches(ticket: &TicketSummary, query: &str) -> bool {
    let contains = |text: &str| text.to_lowercase().contains(query);
    contains(&ticket.key)
        || contains(&ticket.summary)
        || ticket
            .epic
            .as_ref()
            .is_some_and(|epic| contains(&epic.key) || contains(&epic.summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(key: &str) -> TicketSummary {
        TicketSummary {
            key: key.to_string(),
            summary: format!("Summary for {key}"),
            status: "To Do".to_string(),
            url: format!("https://example.atlassian.net/browse/{key}"),
            description: format!("Description for {key}"),
            status_category: "new".to_string(),
            assignee: None,
            readiness: Readiness::Unknown,
            epic: None,
        }
    }

    fn ticket_with(key: &str, status: &str, status_category: &str) -> TicketSummary {
        TicketSummary {
            status: status.to_string(),
            status_category: status_category.to_string(),
            ..ticket(key)
        }
    }

    fn board_with(tickets: Vec<TicketSummary>, selected_row: usize) -> App {
        App {
            columns: group_into_columns(tickets, &[]),
            selected_col: 0,
            selected_row,
            // The canonical test scope slug: attach-path reducers build
            // session names as `tm-proj-<lowercased key>`.
            session_slug: "proj".to_string(),
            ..App::new()
        }
    }

    /// A ticket with `summary`, whose status category follows `status` (so
    /// `group_into_columns` orders "To Do" before "Done").
    fn titled(key: &str, status: &str, summary: &str) -> TicketSummary {
        let category = if status == "Done" { "done" } else { "new" };
        TicketSummary {
            summary: summary.to_string(),
            ..ticket_with(key, status, category)
        }
    }

    /// A two-column board (To Do: PROJ-1 "Fix login", PROJ-2 "Add search",
    /// PROJ-3 "Login copy"; Done: PROJ-4 "Search docs") for the search tests.
    fn search_board() -> App {
        board_with(
            vec![
                titled("PROJ-1", "To Do", "Fix login"),
                titled("PROJ-2", "To Do", "Add search"),
                titled("PROJ-3", "To Do", "Login copy"),
                titled("PROJ-4", "Done", "Search docs"),
            ],
            0,
        )
    }

    fn type_query(mut app: App, query: &str) -> App {
        (app, _) = update(app, Msg::StartSearch);
        for c in query.chars() {
            (app, _) = update(app, Msg::SearchChar(c));
        }
        app
    }

    fn keys_in_col(app: &App, col: usize) -> Vec<String> {
        app.tickets_in_col(col)
            .iter()
            .map(|t| t.key.clone())
            .collect()
    }

    #[test]
    fn tickets_in_col_matches_key_or_summary_case_insensitively() {
        let mut app = search_board();
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1", "PROJ-2", "PROJ-3"]);
        app.board_search_query = "LOGIN".to_string();
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1", "PROJ-3"]);
        assert!(keys_in_col(&app, 1).is_empty());
        app.board_search_query = "proj-4".to_string();
        assert!(keys_in_col(&app, 0).is_empty());
        assert_eq!(keys_in_col(&app, 1), ["PROJ-4"]);
        assert!(keys_in_col(&app, 9).is_empty());
    }

    /// The search board with epics (GitHub issue #198): PROJ-1 and PROJ-4
    /// sit under PROJ-90 "Checkout revamp", PROJ-3 under PROJ-80 "Onboarding",
    /// and PROJ-2 has no epic.
    fn epic_search_board() -> App {
        let checkout = epic("PROJ-90", "Checkout revamp");
        let onboarding = epic("PROJ-80", "Onboarding");
        board_with(
            vec![
                under(&checkout, titled("PROJ-1", "To Do", "Fix login")),
                titled("PROJ-2", "To Do", "Add search"),
                under(&onboarding, titled("PROJ-3", "To Do", "Login copy")),
                under(&checkout, titled("PROJ-4", "Done", "Search docs")),
            ],
            0,
        )
    }

    #[test]
    fn tickets_in_col_matches_the_epic_key_case_insensitively() {
        let mut app = epic_search_board();
        app.board_search_query = "proj-90".to_string();
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1"]);
        assert_eq!(keys_in_col(&app, 1), ["PROJ-4"]);
    }

    #[test]
    fn tickets_in_col_matches_the_epic_title_case_insensitively() {
        let mut app = epic_search_board();
        app.board_search_query = "ONBOARD".to_string();
        assert_eq!(keys_in_col(&app, 0), ["PROJ-3"]);
        assert!(keys_in_col(&app, 1).is_empty());
    }

    #[test]
    fn tickets_in_col_keeps_own_matches_for_cards_without_an_epic() {
        let mut app = epic_search_board();
        app.board_search_query = "add".to_string();
        assert_eq!(keys_in_col(&app, 0), ["PROJ-2"]);
        app.board_search_query = "revamp".to_string();
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1"]);
    }

    #[test]
    fn start_search_enters_search_mode_with_the_query_kept() {
        let mut app = search_board();
        app.board_search_query = "login".to_string();
        let (app, cmds) = update(app, Msg::StartSearch);
        assert!(app.board_searching);
        assert_eq!(app.board_search_query, "login");
        assert!(cmds.is_empty());
    }

    #[test]
    fn typing_narrows_the_cards_and_keeps_selection_visible() {
        let mut app = search_board();
        app.selected_row = 1; // PROJ-2 "Add search", filtered out by "login"
        let app = type_query(app, "login");
        assert!(app.board_searching);
        assert_eq!(app.board_search_query, "login");
        assert_eq!(
            app.selected_ticket().map(|t| t.key.as_str()),
            Some("PROJ-3")
        );
    }

    #[test]
    fn query_change_keeps_the_same_card_when_it_stays_visible() {
        let mut app = search_board();
        app.selected_row = 2; // PROJ-3 "Login copy"
        let app = type_query(app, "login");
        assert_eq!(app.selected_row, 1);
        assert_eq!(
            app.selected_ticket().map(|t| t.key.as_str()),
            Some("PROJ-3")
        );
    }

    #[test]
    fn movement_stays_within_the_filtered_column() {
        let app = type_query(search_board(), "login");
        let (app, _) = update(app, Msg::SearchSubmit);
        let (app, _) = update(app, Msg::Down);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(
            app.selected_ticket().map(|t| t.key.as_str()),
            Some("PROJ-3")
        );
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.selected_col, 1);
        assert!(app.selected_ticket().is_none());
    }

    #[test]
    fn no_matches_leaves_nothing_selected() {
        let app = type_query(search_board(), "zzz");
        assert!(app.selected_ticket().is_none());
        let (app, _) = update(app, Msg::SearchSubmit);
        let (app, cmds) = update(app, Msg::Enter);
        assert_eq!(app.screen, Screen::Board);
        assert!(cmds.is_empty());
    }

    #[test]
    fn search_backspace_widens_and_is_a_noop_when_empty() {
        let app = type_query(search_board(), "lx");
        assert!(app.selected_ticket().is_none());
        let (app, _) = update(app, Msg::SearchBackspace);
        assert_eq!(app.board_search_query, "l");
        assert!(app.selected_ticket().is_some());
        let (app, _) = update(app, Msg::SearchBackspace);
        let (app, _) = update(app, Msg::SearchBackspace);
        assert_eq!(app.board_search_query, "");
        assert!(app.board_searching);
    }

    #[test]
    fn search_submit_keeps_the_query_and_leaves_search_mode() {
        let app = type_query(search_board(), "login");
        let (app, _) = update(app, Msg::SearchSubmit);
        assert!(!app.board_searching);
        assert_eq!(app.board_search_query, "login");
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1", "PROJ-3"]);
    }

    #[test]
    fn search_cancel_clears_the_query_and_leaves_search_mode() {
        let mut app = type_query(search_board(), "login");
        app.selected_row = 1; // PROJ-3 within the filtered column
        let (app, _) = update(app, Msg::SearchCancel);
        assert!(!app.board_searching);
        assert!(app.board_search_query.is_empty());
        assert_eq!(
            app.selected_ticket().map(|t| t.key.as_str()),
            Some("PROJ-3")
        );
        assert!(!app.quit);
    }

    #[test]
    fn back_clears_an_applied_query_instead_of_quitting() {
        let app = type_query(search_board(), "login");
        let (app, _) = update(app, Msg::SearchSubmit);
        let (app, _) = update(app, Msg::Back);
        assert!(!app.quit);
        assert!(app.board_search_query.is_empty());
        let (app, _) = update(app, Msg::Back);
        assert!(app.quit);
    }

    #[test]
    fn quit_still_quits_with_a_query_applied() {
        let app = type_query(search_board(), "login");
        let (app, _) = update(app, Msg::SearchSubmit);
        let (app, _) = update(app, Msg::Quit);
        assert!(app.quit);
    }

    #[test]
    fn tickets_loaded_keeps_the_query_and_reselects_a_visible_card() {
        let app = type_query(search_board(), "login");
        let (mut app, _) = update(app, Msg::SearchSubmit);
        app.selected_row = 1; // PROJ-3
        // The refetch drops PROJ-3 and adds a new matching card.
        let (app, _) = update(
            app,
            Msg::TicketsLoaded(vec![
                titled("PROJ-1", "To Do", "Fix login"),
                titled("PROJ-2", "To Do", "Add search"),
                titled("PROJ-5", "To Do", "Login audit"),
            ]),
        );
        assert_eq!(app.board_search_query, "login");
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1", "PROJ-5"]);
        assert_eq!(
            app.selected_ticket().map(|t| t.key.as_str()),
            Some("PROJ-5")
        );
    }

    #[test]
    fn transition_applied_reselects_within_the_filter() {
        let app = type_query(search_board(), "login");
        let (app, _) = update(app, Msg::SearchSubmit);
        let (app, _) = update(
            app,
            Msg::TransitionApplied {
                key: "PROJ-3".to_string(),
                status: "Done".to_string(),
                status_category: "done".to_string(),
            },
        );
        assert_eq!(
            app.selected_ticket().map(|t| t.key.as_str()),
            Some("PROJ-3")
        );
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1"]);
    }

    #[test]
    fn merge_queue_ignores_the_search_filter() {
        let mut app = search_board();
        app.merge_queue.insert("PROJ-2".to_string());
        app.merge_queue.insert("PROJ-1".to_string());
        app.board_search_query = "login".to_string();
        assert_eq!(merge_queue_in_board_order(&app), ["PROJ-1", "PROJ-2"]);
    }

    fn everyone_board() -> App {
        App {
            project_key: "PROJ".to_string(),
            filter: AssigneeFilter::Everyone,
            ..board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 1)
        }
    }

    fn open_epics() -> Cmd {
        Cmd::FetchTickets {
            query: TicketQuery::OpenEpics {
                project_key: "PROJ".to_string(),
            },
        }
    }

    #[test]
    fn toggle_epics_view_clears_the_board_and_fetches_open_epics() {
        let (app, cmds) = update(everyone_board(), Msg::ToggleEpicsView);
        assert_eq!(app.board_view, BoardView::Epics);
        assert!(app.columns.is_empty(), "ticket cards must not linger");
        assert_eq!((app.selected_col, app.selected_row), (0, 0));
        assert_eq!(cmds, vec![open_epics()]);
    }

    #[test]
    fn toggling_back_refetches_tickets_under_the_kept_filter() {
        let (app, _) = update(everyone_board(), Msg::ToggleEpicsView);
        let (app, cmds) = update(app, Msg::ToggleEpicsView);
        assert_eq!(app.board_view, BoardView::Tickets);
        assert_eq!(app.filter, AssigneeFilter::Everyone);
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::Everyone {
                    project_key: "PROJ".to_string()
                }
            }]
        );
    }

    #[test]
    fn refresh_in_the_epics_view_refetches_open_epics() {
        let app = App {
            board_view: BoardView::Epics,
            ..everyone_board()
        };
        let (_, cmds) = update(app, Msg::Refresh);
        assert_eq!(cmds, vec![open_epics()]);
    }

    #[test]
    fn transition_moves_an_epic_into_its_new_column_in_the_epics_view() {
        let app = App {
            board_view: BoardView::Epics,
            screen: Screen::TransitionMenu,
            ..board_with(
                vec![ticket("PROJ-9"), ticket_with("PROJ-8", "Done", "done")],
                0,
            )
        };
        let (app, _) = update(
            app,
            Msg::TransitionApplied {
                key: "PROJ-9".to_string(),
                status: "In Progress".to_string(),
                status_category: "indeterminate".to_string(),
            },
        );
        assert_eq!(app.board_view, BoardView::Epics);
        let moved = app.selected_ticket().expect("the epic stays selected");
        assert_eq!(
            (moved.key.as_str(), moved.status.as_str()),
            ("PROJ-9", "In Progress")
        );
    }

    #[test]
    fn ticket_only_actions_do_nothing_in_the_epics_view() {
        for msg in [
            Msg::LaneRunAction,
            Msg::ManualSessionAction,
            Msg::AuditAction,
            Msg::MarkAuditedAction,
            Msg::MergePrAction,
            Msg::ToggleMergeQueue,
            Msg::OpenFilterPicker,
            Msg::OpenEpicPicker,
        ] {
            let app = App {
                board_view: BoardView::Epics,
                lane_names: vec!["main".to_string()],
                ..everyone_board()
            };
            let (app, cmds) = update(app, msg.clone());
            assert!(cmds.is_empty(), "{msg:?} must not dispatch: {cmds:?}");
            assert!(app.merge_queue.is_empty(), "{msg:?}");
            assert!(
                !app.show_filter_picker && !app.show_epic_picker && !app.show_lane_picker,
                "{msg:?}"
            );
            assert!(
                app.merge_confirm.is_none() && app.lane_confirm.is_none(),
                "{msg:?}"
            );
            assert!(
                app.status_line.contains("epics view"),
                "{msg:?} should explain itself: {:?}",
                app.status_line
            );
        }
    }

    #[test]
    fn merge_action_on_the_overview_ignores_the_board_view() {
        let app = App {
            board_view: BoardView::Epics,
            screen: Screen::Overview,
            ..App::new()
        };
        let (app, _) = update(app, Msg::MergePrAction);
        assert!(!app.status_line.contains("epics view"));
    }

    fn epic(key: &str, summary: &str) -> ParentRef {
        ParentRef {
            key: key.to_string(),
            summary: summary.to_string(),
        }
    }

    fn under(epic_ref: &ParentRef, ticket: TicketSummary) -> TicketSummary {
        TicketSummary {
            epic: Some(epic_ref.clone()),
            ..ticket
        }
    }

    /// A two-column board for the epic filter tests (GitHub issue #199). To
    /// Do: PROJ-1 "Fix login" (epic PROJ-90), PROJ-2 "Add search" (no epic),
    /// PROJ-3 "Login copy" (epic PROJ-80); Done: PROJ-4 "Search docs" (epic
    /// PROJ-90).
    fn epic_board() -> App {
        let auth = epic("PROJ-90", "Auth revamp");
        let copy = epic("PROJ-80", "Copy pass");
        board_with(
            vec![
                under(&auth, titled("PROJ-1", "To Do", "Fix login")),
                titled("PROJ-2", "To Do", "Add search"),
                under(&copy, titled("PROJ-3", "To Do", "Login copy")),
                under(&auth, titled("PROJ-4", "Done", "Search docs")),
            ],
            0,
        )
    }

    #[test]
    fn epic_options_list_all_none_then_each_loaded_epic_once_by_key() {
        let app = epic_board();
        assert_eq!(
            app.epic_options(),
            [
                EpicFilter::All,
                EpicFilter::NoEpic,
                EpicFilter::Epic(epic("PROJ-80", "Copy pass")),
                EpicFilter::Epic(epic("PROJ-90", "Auth revamp")),
            ]
        );
    }

    #[test]
    fn epic_options_on_an_empty_board_are_all_and_none() {
        let app = board_with(vec![], 0);
        assert_eq!(app.epic_options(), [EpicFilter::All, EpicFilter::NoEpic]);
    }

    #[test]
    fn epic_options_keep_an_active_epic_with_no_loaded_cards() {
        let mut app = board_with(vec![titled("PROJ-2", "To Do", "Add search")], 0);
        app.epic_filter = EpicFilter::Epic(epic("PROJ-90", "Auth revamp"));
        assert_eq!(
            app.epic_options(),
            [
                EpicFilter::All,
                EpicFilter::NoEpic,
                EpicFilter::Epic(epic("PROJ-90", "Auth revamp")),
            ]
        );
    }

    #[test]
    fn epic_filter_labels_show_key_and_title() {
        assert_eq!(EpicFilter::All.label(), "All epics");
        assert_eq!(EpicFilter::NoEpic.label(), "No epic");
        assert_eq!(
            EpicFilter::Epic(epic("PROJ-90", "Auth revamp")).label(),
            "PROJ-90  Auth revamp"
        );
    }

    #[test]
    fn epic_filter_narrows_every_column_to_the_epics_children() {
        let mut app = epic_board();
        app.epic_filter = EpicFilter::Epic(epic("PROJ-90", "Auth revamp"));
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1"]);
        assert_eq!(keys_in_col(&app, 1), ["PROJ-4"]);
    }

    #[test]
    fn no_epic_filter_shows_only_cards_without_a_parent() {
        let mut app = epic_board();
        app.epic_filter = EpicFilter::NoEpic;
        assert_eq!(keys_in_col(&app, 0), ["PROJ-2"]);
        assert!(keys_in_col(&app, 1).is_empty());
    }

    #[test]
    fn epic_filter_combines_with_the_search_query() {
        let mut app = epic_board();
        app.epic_filter = EpicFilter::Epic(epic("PROJ-90", "Auth revamp"));
        app.board_search_query = "search".to_string();
        assert!(keys_in_col(&app, 0).is_empty());
        assert_eq!(keys_in_col(&app, 1), ["PROJ-4"]);
    }

    #[test]
    fn open_epic_picker_highlights_the_active_choice() {
        let mut app = epic_board();
        app.epic_filter = EpicFilter::Epic(epic("PROJ-90", "Auth revamp"));
        let (app, cmds) = update(app, Msg::OpenEpicPicker);
        assert!(app.show_epic_picker);
        assert_eq!(app.epic_picker_selected, 3);
        assert!(cmds.is_empty());
    }

    #[test]
    fn epic_picker_up_and_down_navigate_and_clamp() {
        let (app, _) = update(epic_board(), Msg::OpenEpicPicker);
        let (app, _) = update(app, Msg::EpicPickerUp);
        assert_eq!(app.epic_picker_selected, 0);
        let mut app = app;
        for _ in 0..10 {
            (app, _) = update(app, Msg::EpicPickerDown);
        }
        assert_eq!(app.epic_picker_selected, 3);
    }

    #[test]
    fn epic_picker_select_applies_the_choice_and_reselects_a_visible_card() {
        let mut app = epic_board();
        app.selected_row = 1; // PROJ-2, which has no epic
        let (app, _) = update(app, Msg::OpenEpicPicker);
        let (app, _) = update(app, Msg::EpicPickerDown);
        let (app, _) = update(app, Msg::EpicPickerDown); // PROJ-80
        let (app, cmds) = update(app, Msg::EpicPickerSelect);
        assert!(!app.show_epic_picker);
        assert_eq!(
            app.epic_filter,
            EpicFilter::Epic(epic("PROJ-80", "Copy pass"))
        );
        assert_eq!(
            app.selected_ticket().map(|t| t.key.as_str()),
            Some("PROJ-3")
        );
        assert!(cmds.is_empty(), "the epic filter is client-side");
    }

    #[test]
    fn epic_picker_select_all_clears_the_filter() {
        let mut app = epic_board();
        app.epic_filter = EpicFilter::NoEpic;
        let (app, _) = update(app, Msg::OpenEpicPicker);
        let (app, _) = update(app, Msg::EpicPickerUp);
        let (app, _) = update(app, Msg::EpicPickerSelect);
        assert_eq!(app.epic_filter, EpicFilter::All);
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1", "PROJ-2", "PROJ-3"]);
    }

    #[test]
    fn epic_picker_close_keeps_the_active_filter() {
        let mut app = epic_board();
        app.epic_filter = EpicFilter::NoEpic;
        let (app, _) = update(app, Msg::OpenEpicPicker);
        let (app, _) = update(app, Msg::EpicPickerDown);
        let (app, _) = update(app, Msg::EpicPickerClose);
        assert!(!app.show_epic_picker);
        assert_eq!(app.epic_filter, EpicFilter::NoEpic);
    }

    // --- autopilot priority epic from the picker (GitHub issue #237) ---

    /// [`epic_board`] in scope `s`, whose autopilot status names `epic` as
    /// the priority epic.
    fn epic_board_prioritizing(epic: Option<&str>) -> App {
        App {
            autopilot_scope: Some("s".to_string()),
            autopilot: vec![crate::work::autopilot::AutopilotStatus {
                scope: "s".to_string(),
                enabled: true,
                running_lanes: Vec::new(),
                max_lanes: 2,
                last_refusal: None,
                blocked_age_secs: None,
                last_launch_age_secs: None,
                priority_epic: epic.map(str::to_string),
                merge_epic: None,
            }],
            ..epic_board()
        }
    }

    /// Opens the picker on `app`, moves down `downs` rows, presses `P`.
    fn prioritize_row(app: App, downs: usize) -> (App, Vec<Cmd>) {
        let (mut app, _) = update(app, Msg::OpenEpicPicker);
        for _ in 0..downs {
            (app, _) = update(app, Msg::EpicPickerDown);
        }
        update(app, Msg::EpicPickerPrioritize)
    }

    #[test]
    fn epic_picker_p_sets_the_highlighted_epic_without_touching_the_view_filter() {
        let (app, cmds) = prioritize_row(epic_board_prioritizing(None), 2); // PROJ-80
        assert_eq!(
            cmds,
            [Cmd::SetAutopilotEpic {
                scope: "s".to_string(),
                epic: Some("PROJ-80".to_string()),
            }]
        );
        assert!(app.show_epic_picker, "the picker stays open");
        assert_eq!(app.epic_filter, EpicFilter::All);
    }

    #[test]
    fn epic_picker_p_on_the_marked_epic_clears_it() {
        let (_, cmds) = prioritize_row(epic_board_prioritizing(Some("PROJ-80")), 2);
        assert_eq!(
            cmds,
            [Cmd::SetAutopilotEpic {
                scope: "s".to_string(),
                epic: None,
            }]
        );
    }

    #[test]
    fn epic_picker_p_on_all_epics_clears_it() {
        let (_, cmds) = prioritize_row(epic_board_prioritizing(Some("PROJ-80")), 0);
        assert_eq!(
            cmds,
            [Cmd::SetAutopilotEpic {
                scope: "s".to_string(),
                epic: None,
            }]
        );
    }

    #[test]
    fn epic_picker_p_on_no_epic_explains_and_writes_nothing() {
        let (app, cmds) = prioritize_row(epic_board_prioritizing(None), 1);
        assert!(cmds.is_empty());
        assert!(
            app.status_line.contains("pick an epic"),
            "{}",
            app.status_line
        );
    }

    #[test]
    fn epic_picker_p_without_a_scope_explains_and_writes_nothing() {
        let app = App {
            autopilot_scope: None,
            ..epic_board_prioritizing(None)
        };
        let (app, cmds) = prioritize_row(app, 2);
        assert!(cmds.is_empty());
        assert!(app.status_line.contains("config"), "{}", app.status_line);
    }

    #[test]
    fn a_written_autopilot_epic_shows_at_once_and_keeps_the_flag() {
        let mut app = epic_board_prioritizing(None);
        app.autopilot[0].enabled = false;
        let (app, cmds) = update(
            app,
            Msg::AutopilotEpicSet {
                scope: "s".to_string(),
                epic: Some("PROJ-80".to_string()),
                result: Ok(()),
            },
        );
        assert_eq!(app.status_line, "autopilot epic PROJ-80 for s");
        assert_eq!(app.autopilot[0].priority_epic.as_deref(), Some("PROJ-80"));
        assert!(!app.autopilot[0].enabled);
        assert_eq!(
            cmds,
            [Cmd::LoadAutopilotStatus {
                scopes: vec!["s".to_string()],
            }]
        );

        let (app, _) = update(
            app,
            Msg::AutopilotEpicSet {
                scope: "s".to_string(),
                epic: None,
                result: Ok(()),
            },
        );
        assert_eq!(app.status_line, "autopilot epic cleared for s");
        assert_eq!(app.autopilot[0].priority_epic, None);
    }

    #[test]
    fn a_failed_autopilot_epic_write_says_so() {
        let (app, cmds) = update(
            epic_board_prioritizing(None),
            Msg::AutopilotEpicSet {
                scope: "s".to_string(),
                epic: Some("PROJ-80".to_string()),
                result: Err("disk I/O error".to_string()),
            },
        );
        assert!(cmds.is_empty());
        assert_eq!(
            app.status_line,
            "could not set the autopilot epic for s: disk I/O error"
        );
        assert_eq!(app.autopilot[0].priority_epic, None);
    }

    #[test]
    fn epic_options_keep_the_autopilot_epic_with_no_loaded_cards() {
        let app = App {
            columns: board_with(vec![titled("PROJ-2", "To Do", "Add search")], 0).columns,
            ..epic_board_prioritizing(Some("PROJ-70"))
        };
        assert_eq!(
            app.epic_options(),
            [
                EpicFilter::All,
                EpicFilter::NoEpic,
                EpicFilter::Epic(epic("PROJ-70", "")),
            ]
        );
        let app = epic_board_prioritizing(Some("PROJ-90"));
        assert_eq!(app.epic_options().len(), 4, "a loaded epic is listed once");
    }

    #[test]
    fn epic_filter_survives_a_refetch_that_leaves_it_empty() {
        let mut app = epic_board();
        app.epic_filter = EpicFilter::Epic(epic("PROJ-90", "Auth revamp"));
        let (app, _) = update(app, Msg::Refresh);
        assert_eq!(
            app.epic_filter,
            EpicFilter::Epic(epic("PROJ-90", "Auth revamp"))
        );
        let (app, _) = update(
            app,
            Msg::TicketsLoaded(vec![titled("PROJ-2", "To Do", "Add search")]),
        );
        assert_eq!(
            app.epic_filter,
            EpicFilter::Epic(epic("PROJ-90", "Auth revamp"))
        );
        assert!(keys_in_col(&app, 0).is_empty());
        assert!(app.selected_ticket().is_none());
    }

    #[test]
    fn epics_view_ignores_the_epic_filter() {
        let mut app = epic_board();
        app.epic_filter = EpicFilter::NoEpic;
        app.board_view = BoardView::Epics;
        assert_eq!(keys_in_col(&app, 0), ["PROJ-1", "PROJ-2", "PROJ-3"]);
    }

    #[test]
    fn assignee_filter_change_keeps_the_epic_filter() {
        let mut app = epic_board();
        app.epic_filter = EpicFilter::NoEpic;
        let (app, _) = update(app, Msg::OpenFilterPicker);
        let (app, _) = update(app, Msg::FilterPickerSelect);
        assert_eq!(app.epic_filter, EpicFilter::NoEpic);
    }

    /// Type `text` into the board's broadcast input, one key at a time.
    fn type_broadcast(mut app: App, text: &str) -> App {
        for c in text.chars() {
            (app, _) = update(app, Msg::BroadcastChar(c));
        }
        app
    }

    #[test]
    fn start_broadcast_opens_an_empty_input() {
        let mut app = search_board();
        app.broadcast_draft = "stale".to_string();
        let (app, cmds) = update(app, Msg::StartBroadcast);
        assert!(app.board_broadcasting);
        assert!(app.broadcast_draft.is_empty());
        assert!(cmds.is_empty());
    }

    #[test]
    fn start_broadcast_reports_why_when_unavailable() {
        let mut app = search_board();
        app.broadcast_unavailable = Some("thatch not found on PATH".to_string());
        let (app, cmds) = update(app, Msg::StartBroadcast);
        assert!(!app.board_broadcasting);
        assert_eq!(app.status_line, "thatch not found on PATH");
        assert!(cmds.is_empty());
    }

    #[test]
    fn broadcast_typing_edits_the_draft_not_the_search() {
        let (app, _) = update(search_board(), Msg::StartBroadcast);
        let app = type_broadcast(app, "main moved");
        let (app, _) = update(app, Msg::BroadcastBackspace);
        assert_eq!(app.broadcast_draft, "main move");
        assert!(app.board_search_query.is_empty());
    }

    #[test]
    fn broadcast_submit_sends_the_trimmed_message() {
        let (app, _) = update(search_board(), Msg::StartBroadcast);
        let app = type_broadcast(app, "  rebase on main ");
        let (app, cmds) = update(app, Msg::BroadcastSubmit);
        assert!(!app.board_broadcasting);
        assert!(app.broadcast_draft.is_empty());
        assert_eq!(
            cmds,
            vec![Cmd::Broadcast {
                message: "rebase on main".to_string()
            }]
        );
        assert_eq!(app.status_line, "broadcasting...");
    }

    #[test]
    fn broadcast_submit_of_an_empty_message_sends_nothing() {
        let (app, _) = update(search_board(), Msg::StartBroadcast);
        let app = type_broadcast(app, "   ");
        let (app, cmds) = update(app, Msg::BroadcastSubmit);
        assert!(!app.board_broadcasting);
        assert!(cmds.is_empty());
        assert_eq!(app.status_line, "broadcast cancelled: empty message");
    }

    #[test]
    fn broadcast_cancel_discards_the_draft() {
        let (app, _) = update(search_board(), Msg::StartBroadcast);
        let app = type_broadcast(app, "oops");
        let (app, cmds) = update(app, Msg::BroadcastCancel);
        assert!(!app.board_broadcasting);
        assert!(app.broadcast_draft.is_empty());
        assert!(cmds.is_empty());
    }

    #[test]
    fn broadcast_finished_shows_the_result_in_the_status_line() {
        let (app, cmds) = update(
            search_board(),
            Msg::BroadcastFinished("broadcast delivered to 1 session (a)".to_string()),
        );
        assert_eq!(app.status_line, "broadcast delivered to 1 session (a)");
        assert!(cmds.is_empty());
    }

    #[test]
    fn up_on_board_is_a_noop_when_empty() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::Up);
        assert_eq!(app.selected_row, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn down_on_board_is_a_noop_when_empty() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::Down);
        assert_eq!(app.selected_row, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn up_clamps_at_zero() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 0);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.selected_row, 0);
    }

    #[test]
    fn down_clamps_at_last_index() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 1);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.selected_row, 1);
    }

    #[test]
    fn up_and_down_move_selection_within_bounds() {
        let app = board_with(
            vec![ticket("PROJ-1"), ticket("PROJ-2"), ticket("PROJ-3")],
            1,
        );
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.selected_row, 2);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.selected_row, 1);
    }

    #[test]
    fn left_and_right_are_noops_when_board_has_one_column() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 1);
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.selected_col, 0);
        assert_eq!(app.selected_row, 1);
        let (app, _) = update(app, Msg::Left);
        assert_eq!(app.selected_col, 0);
        assert_eq!(app.selected_row, 1);
    }

    #[test]
    fn left_and_right_move_between_columns_and_clamp() {
        let tickets = vec![
            ticket_with("PROJ-1", "To Do", "new"),
            ticket_with("PROJ-2", "In Progress", "indeterminate"),
            ticket_with("PROJ-3", "In Progress", "indeterminate"),
            ticket_with("PROJ-4", "Done", "done"),
        ];
        let app = App {
            columns: group_into_columns(tickets, &[]),
            selected_col: 0,
            selected_row: 0,
            ..App::new()
        };

        // To Do (1 ticket) -> In Progress (2 tickets): row stays 0.
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.selected_col, 1);
        assert_eq!(app.selected_row, 0);

        // Move to the second ticket in In Progress, then right into Done
        // (1 ticket): row must clamp down to 0.
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.selected_row, 1);
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.selected_col, 2);
        assert_eq!(app.selected_row, 0);

        // Right again clamps at the last column.
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.selected_col, 2);

        // Left steps back through columns.
        let (app, _) = update(app, Msg::Left);
        assert_eq!(app.selected_col, 1);
        let (app, _) = update(app, Msg::Left);
        assert_eq!(app.selected_col, 0);
        let (app, _) = update(app, Msg::Left);
        assert_eq!(app.selected_col, 0);
    }

    #[test]
    fn left_and_right_are_noops_when_board_is_empty() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::Right);
        assert_eq!(app.selected_col, 0);
        assert!(cmds.is_empty());
        let (app, cmds) = update(app, Msg::Left);
        assert_eq!(app.selected_col, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn left_and_right_are_ignored_off_the_board_screen() {
        let app = App {
            screen: Screen::Detail,
            detail_scroll: 3,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.selected_col, 0);
        assert_eq!(app.detail_scroll, 3);
    }

    #[test]
    fn refresh_sets_status_line_and_emits_fetch_tickets() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::Refresh);
        assert_eq!(app.status_line, "Refreshing...");
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::MyOpen
            }]
        );
    }

    #[test]
    fn tickets_loaded_replaces_list_and_clamps_selected() {
        let app = board_with(
            vec![ticket("PROJ-1"), ticket("PROJ-2"), ticket("PROJ-3")],
            2,
        );
        let (app, cmds) = update(app, Msg::TicketsLoaded(vec![ticket("PROJ-9")]));
        assert_eq!(
            app.columns,
            vec![Column {
                title: "To Do".to_string(),
                tickets: vec![ticket("PROJ-9")],
            }]
        );
        assert_eq!(app.selected_col, 0);
        assert_eq!(app.selected_row, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn tickets_loaded_with_empty_list_resets_selected_to_zero() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, _) = update(app, Msg::TicketsLoaded(vec![]));
        assert_eq!(app.selected_col, 0);
        assert_eq!(app.selected_row, 0);
        assert!(app.columns.is_empty());
    }

    #[test]
    fn tickets_loaded_preserves_selection_by_key_when_still_present() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 1);
        let (app, _) = update(
            app,
            Msg::TicketsLoaded(vec![ticket("PROJ-0"), ticket("PROJ-2"), ticket("PROJ-3")]),
        );
        assert_eq!(app.selected_ticket().unwrap().key, "PROJ-2");
    }

    #[test]
    fn tickets_failed_sets_status_line() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::TicketsFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert!(cmds.is_empty());
    }

    #[test]
    fn readiness_degraded_puts_its_note_on_the_status_line() {
        let (app, cmds) = update(
            App::new(),
            Msg::BoardDegraded("readiness unknown: boom".to_string()),
        );
        assert_eq!(app.status_line, "readiness unknown: boom");
        assert!(cmds.is_empty());
    }

    #[test]
    fn search_truncated_warns_in_the_status_line_with_the_count_shown() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::SearchTruncated { shown: 500 });
        assert!(
            app.status_line.contains("500"),
            "status line should name how many tickets are shown, got {:?}",
            app.status_line
        );
        assert!(
            app.status_line.contains("narrow"),
            "status line should tell the user what to do about it, got {:?}",
            app.status_line
        );
        assert!(cmds.is_empty());
    }

    #[test]
    fn quit_sets_quit_flag() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::Quit);
        assert!(app.quit);
        assert!(cmds.is_empty());
    }

    #[test]
    fn open_in_browser_emits_open_url_for_selected_ticket() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 1);
        let (_, cmds) = update(app, Msg::OpenInBrowser);
        assert_eq!(
            cmds,
            vec![Cmd::OpenUrl(
                "https://example.atlassian.net/browse/PROJ-2".to_string()
            )]
        );
    }

    #[test]
    fn open_in_browser_with_no_tickets_emits_nothing() {
        let app = board_with(vec![], 0);
        let (_, cmds) = update(app, Msg::OpenInBrowser);
        assert!(cmds.is_empty());
    }

    fn pr_info(number: u64, url: &str) -> crate::github::pr::PrInfo {
        crate::github::pr::PrInfo {
            number,
            url: url.to_string(),
            title: format!("[PROJ-1] PR {number}"),
            body: String::new(),
            head_ref_name: "proj-1-fix".to_string(),
            base_ref_name: "main".to_string(),
        }
    }

    #[test]
    fn open_browser_action_emits_resolve_pr_for_selected_ticket() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 1);
        let (_, cmds) = update(app, Msg::OpenBrowserAction);
        assert_eq!(
            cmds,
            vec![Cmd::ResolvePrForTicket {
                key: "PROJ-2".to_string(),
                jira_url: "https://example.atlassian.net/browse/PROJ-2".to_string(),
            }]
        );
    }

    #[test]
    fn open_browser_action_sets_resolving_status_line() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 1);
        let (app, _) = update(app, Msg::OpenBrowserAction);
        assert_eq!(app.status_line, "resolving PR for PROJ-2...");
    }

    #[test]
    fn open_browser_action_with_no_tickets_emits_nothing() {
        let app = board_with(vec![], 0);
        let (_, cmds) = update(app, Msg::OpenBrowserAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn open_browser_action_off_board_is_a_noop() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (_, cmds) = update(app, Msg::OpenBrowserAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn browser_options_resolved_with_no_pr_opens_jira_directly() {
        let app = App::new();
        let (app, cmds) = update(
            app,
            Msg::BrowserOptionsResolved {
                key: "PROJ-1".to_string(),
                jira_url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
                pr: None,
                note: None,
            },
        );
        assert!(!app.show_browser_picker);
        assert_eq!(
            cmds,
            vec![Cmd::OpenUrl(
                "https://example.atlassian.net/browse/PROJ-1".to_string()
            )]
        );
    }

    #[test]
    fn browser_options_resolved_with_timeout_note_opens_jira_and_sets_status_line() {
        let app = App::new();
        let (app, cmds) = update(
            app,
            Msg::BrowserOptionsResolved {
                key: "PROJ-1".to_string(),
                jira_url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
                pr: None,
                note: Some("PR lookup for PROJ-1 timed out; opening Jira".to_string()),
            },
        );
        assert!(!app.show_browser_picker);
        assert_eq!(
            app.status_line,
            "PR lookup for PROJ-1 timed out; opening Jira"
        );
        assert_eq!(
            cmds,
            vec![Cmd::OpenUrl(
                "https://example.atlassian.net/browse/PROJ-1".to_string()
            )]
        );
    }

    #[test]
    fn browser_options_resolved_with_pr_shows_picker_with_both_options() {
        let app = App::new();
        let (app, cmds) = update(
            app,
            Msg::BrowserOptionsResolved {
                key: "PROJ-1".to_string(),
                jira_url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
                pr: Some(pr_info(42, "https://github.com/example/repo/pull/42")),
                note: None,
            },
        );
        assert!(app.show_browser_picker);
        assert_eq!(app.browser_picker_selected, 0);
        assert_eq!(
            app.browser_picker_options,
            vec![
                BrowserPickerOption::Jira {
                    key: "PROJ-1".to_string(),
                    url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
                },
                BrowserPickerOption::GitHub {
                    number: 42,
                    url: "https://github.com/example/repo/pull/42".to_string(),
                },
            ]
        );
        assert!(cmds.is_empty());
    }

    #[test]
    fn browser_picker_option_labels() {
        let jira = BrowserPickerOption::Jira {
            key: "PROJ-1".to_string(),
            url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
        };
        assert_eq!(jira.label(), "Jira (PROJ-1)");
        let github = BrowserPickerOption::GitHub {
            number: 42,
            url: "https://github.com/example/repo/pull/42".to_string(),
        };
        assert_eq!(github.label(), "GitHub (#42)");
    }

    fn merge_confirm_fixture() -> MergeConfirm {
        MergeConfirm {
            key: "PROJ-1".to_string(),
            pr_number: 42,
            pr_title: "[PROJ-1] PR 42".to_string(),
            repo_root: std::path::PathBuf::from("/repo"),
            target_status: Some("Done".to_string()),
            chain: None,
        }
    }

    fn stack_pr(number: u64, key: &str, base: &str) -> crate::work::stack::StackPr {
        crate::work::stack::StackPr {
            number,
            key: Some(key.to_string()),
            branch: format!("{}-fix", key.to_lowercase()),
            base: base.to_string(),
            target: base.to_string(),
        }
    }

    /// [`merge_confirm_fixture`] with `PROJ-1` stacked on open `PROJ-0`.
    fn stacked_merge_confirm() -> MergeConfirm {
        MergeConfirm {
            chain: Some(crate::work::stack::StackChain {
                pr: stack_pr(42, "PROJ-1", "proj-0-fix"),
                ancestors: vec![stack_pr(41, "PROJ-0", "main")],
            }),
            ..merge_confirm_fixture()
        }
    }

    #[test]
    fn accepting_a_stacked_merge_merges_the_parents_first() {
        let app = App {
            merge_confirm: Some(stacked_merge_confirm()),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::ConfirmAccept);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchMerge {
                keys: vec!["PROJ-0".to_string(), "PROJ-1".to_string()],
            }]
        );
        assert!(app.pending_merge_launches.contains("PROJ-0"));
        assert!(app.pending_merge_launches.contains("PROJ-1"));
    }

    #[test]
    fn the_alternate_choice_merges_only_the_stacked_pr() {
        let app = App {
            merge_confirm: Some(stacked_merge_confirm()),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::ConfirmAlternate);
        assert_eq!(app.merge_confirm, None);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchMerge {
                keys: vec!["PROJ-1".to_string()],
            }]
        );
    }

    #[test]
    fn the_alternate_choice_without_parents_does_nothing() {
        let app = App {
            merge_confirm: Some(merge_confirm_fixture()),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::ConfirmAlternate);
        assert!(cmds.is_empty());
        assert_eq!(app.merge_confirm, Some(merge_confirm_fixture()));
    }

    #[test]
    fn merge_pr_action_emits_resolve_for_selected_ticket() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 1);
        let (app, cmds) = update(app, Msg::MergePrAction);
        assert_eq!(
            cmds,
            vec![Cmd::ResolvePrForMerge {
                key: "PROJ-2".to_string(),
            }]
        );
        assert_eq!(app.status_line, "resolving PR for PROJ-2...");
    }

    #[test]
    fn merge_pr_action_with_no_tickets_emits_nothing() {
        let app = board_with(vec![], 0);
        let (_, cmds) = update(app, Msg::MergePrAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn merge_pr_action_off_board_is_a_noop() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (_, cmds) = update(app, Msg::MergePrAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn merge_pr_action_while_a_confirmation_is_open_is_a_noop() {
        let app = App {
            merge_confirm: Some(merge_confirm_fixture()),
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::MergePrAction);
        assert!(cmds.is_empty());
        assert_eq!(app.merge_confirm, Some(merge_confirm_fixture()));
    }

    #[test]
    fn merge_pr_resolved_with_pr_opens_confirmation_with_target_status() {
        let app = App::new().with_status_on_merge(Some("Done".to_string()));
        let (app, cmds) = update(
            app,
            Msg::MergePrResolved {
                key: "PROJ-1".to_string(),
                pr: Some(pr_info(42, "https://github.com/example/repo/pull/42")),
                repo_root: Some(std::path::PathBuf::from("/repo")),
                note: None,
                chain: None,
            },
        );
        assert_eq!(app.merge_confirm, Some(merge_confirm_fixture()));
        assert!(cmds.is_empty());
    }

    #[test]
    fn merge_pr_resolved_without_status_on_merge_confirmation_has_no_target() {
        let app = App::new();
        let (app, _) = update(
            app,
            Msg::MergePrResolved {
                key: "PROJ-1".to_string(),
                pr: Some(pr_info(42, "https://github.com/example/repo/pull/42")),
                repo_root: Some(std::path::PathBuf::from("/repo")),
                note: None,
                chain: None,
            },
        );
        assert_eq!(
            app.merge_confirm
                .expect("confirmation should open")
                .target_status,
            None
        );
    }

    #[test]
    fn merge_pr_resolved_without_pr_reports_no_open_pr() {
        let app = App::new();
        let (app, cmds) = update(
            app,
            Msg::MergePrResolved {
                key: "PROJ-1".to_string(),
                pr: None,
                repo_root: None,
                note: None,
                chain: None,
            },
        );
        assert_eq!(app.merge_confirm, None);
        assert_eq!(app.status_line, "no open PR found for PROJ-1");
        assert!(cmds.is_empty());
    }

    #[test]
    fn merge_pr_resolved_without_pr_prefers_the_note() {
        let app = App::new();
        let (app, _) = update(
            app,
            Msg::MergePrResolved {
                key: "PROJ-1".to_string(),
                pr: None,
                repo_root: None,
                note: Some("PR lookup for PROJ-1 timed out after 8s; nothing merged".to_string()),
                chain: None,
            },
        );
        assert_eq!(
            app.status_line,
            "PR lookup for PROJ-1 timed out after 8s; nothing merged"
        );
    }

    #[test]
    fn merge_confirm_emits_launch_merge_and_closes_the_overlay() {
        let app = App {
            merge_confirm: Some(merge_confirm_fixture()),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::ConfirmAccept);
        assert_eq!(app.merge_confirm, None);
        assert_eq!(app.status_line, "merging PROJ-1 via tm merge...");
        assert!(app.pending_merge_launches.contains("PROJ-1"));
        assert_eq!(
            cmds,
            vec![Cmd::LaunchMerge {
                keys: vec!["PROJ-1".to_string()],
            }]
        );
    }

    #[test]
    fn merge_confirm_with_nothing_pending_is_a_noop() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::ConfirmAccept);
        assert_eq!(app.merge_confirm, None);
        assert!(cmds.is_empty());
    }

    #[test]
    fn merge_cancel_closes_the_overlay_and_merges_nothing() {
        let app = App {
            merge_confirm: Some(merge_confirm_fixture()),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::ConfirmCancel);
        assert_eq!(app.merge_confirm, None);
        assert_eq!(app.status_line, "merge of PR #42 for PROJ-1 cancelled");
        assert!(cmds.is_empty());
    }

    #[test]
    fn merge_pr_result_merged_sets_status_line_and_refetches_tickets() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.pending_merge_launches.insert("PROJ-1".to_string());
        let (app, cmds) = update(
            app,
            Msg::MergePrResult {
                keys: vec!["PROJ-1".to_string()],
                merged: true,
                message: "merged PROJ-1 via tm merge".to_string(),
            },
        );
        assert_eq!(app.status_line, "merged PROJ-1 via tm merge");
        assert!(!app.pending_merge_launches.contains("PROJ-1"));
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: query_for_filter(&app.filter, &app.project_key),
            }]
        );
    }

    #[test]
    fn merge_pr_result_clears_every_batch_key_from_pending_merge_launches() {
        let mut app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 0);
        app.pending_merge_launches.insert("PROJ-1".to_string());
        app.pending_merge_launches.insert("PROJ-2".to_string());
        let (app, _) = update(
            app,
            Msg::MergePrResult {
                keys: vec!["PROJ-1".to_string(), "PROJ-2".to_string()],
                merged: false,
                message: "conflicts handed back".to_string(),
            },
        );
        assert!(app.pending_merge_launches.is_empty());
    }

    #[test]
    fn merge_pr_result_failed_sets_status_line_without_refetching() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.pending_merge_launches.insert("PROJ-1".to_string());
        let (app, cmds) = update(
            app,
            Msg::MergePrResult {
                keys: vec!["PROJ-1".to_string()],
                merged: false,
                message: "conflicts handed back for PROJ-1: resolve in the merge tmux window, \
                          then rerun `tm merge PROJ-1`"
                    .to_string(),
            },
        );
        assert_eq!(
            app.status_line,
            "conflicts handed back for PROJ-1: resolve in the merge tmux window, then rerun \
             `tm merge PROJ-1`"
        );
        assert!(!app.pending_merge_launches.contains("PROJ-1"));
        assert!(cmds.is_empty());
    }

    // --- Msg::ToggleMergeQueue (GitHub issue #68) ---

    #[test]
    fn toggle_merge_queue_adds_the_hovered_ticket() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 1);
        let (app, cmds) = update(app, Msg::ToggleMergeQueue);
        assert_eq!(
            app.merge_queue,
            std::collections::BTreeSet::from(["PROJ-2".to_string()])
        );
        assert!(cmds.is_empty());
    }

    #[test]
    fn toggle_merge_queue_removes_an_already_queued_ticket() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.merge_queue.insert("PROJ-1".to_string());
        let (app, cmds) = update(app, Msg::ToggleMergeQueue);
        assert!(app.merge_queue.is_empty());
        assert!(cmds.is_empty());
    }

    #[test]
    fn toggle_merge_queue_on_an_in_flight_merge_is_a_noop_with_a_status_line() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.pending_merge_launches.insert("PROJ-1".to_string());
        let (app, cmds) = update(app, Msg::ToggleMergeQueue);
        assert!(app.merge_queue.is_empty());
        assert_eq!(app.status_line, "merge for PROJ-1 already in flight");
        assert!(cmds.is_empty());
    }

    #[test]
    fn toggle_merge_queue_with_no_ticket_is_a_noop() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::ToggleMergeQueue);
        assert!(app.merge_queue.is_empty());
        assert!(cmds.is_empty());
    }

    #[test]
    fn toggle_merge_queue_while_a_confirmation_is_open_is_a_noop() {
        let app = App {
            merge_confirm: Some(merge_confirm_fixture()),
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::ToggleMergeQueue);
        assert!(app.merge_queue.is_empty());
    }

    #[test]
    fn toggle_merge_queue_off_board_is_a_noop() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::ToggleMergeQueue);
        assert!(app.merge_queue.is_empty());
    }

    #[test]
    fn toggle_merge_queue_while_the_batch_confirmation_is_open_is_a_noop() {
        let app = App {
            batch_merge_confirm: Some(BatchMergeConfirm {
                keys: vec!["PROJ-2".to_string()],
            }),
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::ToggleMergeQueue);
        assert!(app.merge_queue.is_empty());
    }

    // --- queue-aware Msg::MergePrAction / batch confirm (GitHub issue #68) ---

    #[test]
    fn confirm_open_covers_the_batch_merge_overlay() {
        let app = App {
            batch_merge_confirm: Some(BatchMergeConfirm {
                keys: vec!["PROJ-1".to_string()],
            }),
            ..App::new()
        };
        assert!(app.confirm_open());
        assert!(!App::new().confirm_open());
    }

    fn board_with_queue(keys: &[&str]) -> App {
        let mut app = board_with(vec![ticket("PROJ-9"), ticket("PROJ-10")], 0);
        app.merge_queue = keys.iter().map(|k| k.to_string()).collect();
        app
    }

    #[test]
    fn merge_pr_action_with_a_queue_opens_the_batch_confirmation_without_resolving_a_pr() {
        let app = board_with_queue(&["PROJ-9", "PROJ-10"]);
        let (app, cmds) = update(app, Msg::MergePrAction);
        assert!(cmds.is_empty());
        assert_eq!(app.merge_confirm, None);
        assert_eq!(
            app.batch_merge_confirm,
            Some(BatchMergeConfirm {
                // Board order, not the BTreeSet's lexical PROJ-10 < PROJ-9.
                keys: vec!["PROJ-9".to_string(), "PROJ-10".to_string()],
            })
        );
    }

    #[test]
    fn merge_pr_action_batch_keeps_queued_keys_no_longer_on_the_board() {
        let app = board_with_queue(&["PROJ-10", "PROJ-77"]);
        let (app, _) = update(app, Msg::MergePrAction);
        assert_eq!(
            app.batch_merge_confirm.map(|c| c.keys),
            Some(vec!["PROJ-10".to_string(), "PROJ-77".to_string()])
        );
    }

    #[test]
    fn merge_pr_action_while_the_batch_confirmation_is_open_is_a_noop() {
        let mut app = board_with_queue(&["PROJ-9"]);
        app.batch_merge_confirm = Some(BatchMergeConfirm {
            keys: vec!["PROJ-9".to_string()],
        });
        let (app, cmds) = update(app, Msg::MergePrAction);
        assert!(cmds.is_empty());
        assert_eq!(
            app.batch_merge_confirm,
            Some(BatchMergeConfirm {
                keys: vec!["PROJ-9".to_string()],
            })
        );
    }

    #[test]
    fn batch_confirm_accept_launches_one_merge_and_moves_the_queue_in_flight() {
        let app = board_with_queue(&["PROJ-9", "PROJ-10"]);
        let (app, _) = update(app, Msg::MergePrAction);
        let (app, cmds) = update(app, Msg::ConfirmAccept);
        assert_eq!(app.batch_merge_confirm, None);
        assert!(app.merge_queue.is_empty());
        assert!(app.pending_merge_launches.contains("PROJ-9"));
        assert!(app.pending_merge_launches.contains("PROJ-10"));
        assert_eq!(app.status_line, "merging PROJ-9, PROJ-10 via tm merge...");
        assert_eq!(
            cmds,
            vec![Cmd::LaunchMerge {
                keys: vec!["PROJ-9".to_string(), "PROJ-10".to_string()],
            }]
        );
    }

    #[test]
    fn batch_confirm_cancel_closes_the_overlay_and_keeps_the_queue() {
        let app = board_with_queue(&["PROJ-9", "PROJ-10"]);
        let (app, _) = update(app, Msg::MergePrAction);
        let (app, cmds) = update(app, Msg::ConfirmCancel);
        assert_eq!(app.batch_merge_confirm, None);
        assert_eq!(app.merge_queue.len(), 2);
        assert!(app.pending_merge_launches.is_empty());
        assert_eq!(app.status_line, "batch merge of PROJ-9, PROJ-10 cancelled");
        assert!(cmds.is_empty());
    }

    fn app_with_browser_picker(options: Vec<BrowserPickerOption>, selected: usize) -> App {
        App {
            show_browser_picker: true,
            browser_picker_options: options,
            browser_picker_selected: selected,
            ..App::new()
        }
    }

    #[test]
    fn browser_picker_up_and_down_move_within_bounds() {
        let app = app_with_browser_picker(
            vec![
                BrowserPickerOption::Jira {
                    key: "PROJ-1".to_string(),
                    url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
                },
                BrowserPickerOption::GitHub {
                    number: 42,
                    url: "https://github.com/example/repo/pull/42".to_string(),
                },
            ],
            0,
        );
        let (app, _) = update(app, Msg::BrowserPickerDown);
        assert_eq!(app.browser_picker_selected, 1);
        let (app, _) = update(app, Msg::BrowserPickerDown);
        assert_eq!(app.browser_picker_selected, 1);
        let (app, _) = update(app, Msg::BrowserPickerUp);
        assert_eq!(app.browser_picker_selected, 0);
        let (app, _) = update(app, Msg::BrowserPickerUp);
        assert_eq!(app.browser_picker_selected, 0);
    }

    #[test]
    fn browser_picker_select_opens_highlighted_option_and_closes_picker() {
        let app = app_with_browser_picker(
            vec![
                BrowserPickerOption::Jira {
                    key: "PROJ-1".to_string(),
                    url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
                },
                BrowserPickerOption::GitHub {
                    number: 42,
                    url: "https://github.com/example/repo/pull/42".to_string(),
                },
            ],
            1,
        );
        let (app, cmds) = update(app, Msg::BrowserPickerSelect);
        assert!(!app.show_browser_picker);
        assert_eq!(
            cmds,
            vec![Cmd::OpenUrl(
                "https://github.com/example/repo/pull/42".to_string()
            )]
        );
    }

    #[test]
    fn browser_picker_select_out_of_range_is_a_noop() {
        let app = app_with_browser_picker(vec![], 0);
        let (app, cmds) = update(app, Msg::BrowserPickerSelect);
        assert!(app.show_browser_picker);
        assert!(cmds.is_empty());
    }

    #[test]
    fn browser_picker_close_hides_picker_without_a_cmd() {
        let app = app_with_browser_picker(
            vec![BrowserPickerOption::Jira {
                key: "PROJ-1".to_string(),
                url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
            }],
            0,
        );
        let (app, cmds) = update(app, Msg::BrowserPickerClose);
        assert!(!app.show_browser_picker);
        assert!(cmds.is_empty());
    }

    #[test]
    fn toggle_help_flips_show_help() {
        let app = App::new();
        let (app, _) = update(app, Msg::ToggleHelp);
        assert!(app.show_help);
        let (app, _) = update(app, Msg::ToggleHelp);
        assert!(!app.show_help);
    }

    fn transition(id: &str, name: &str) -> Transition {
        use crate::ticketing::types::{Status, StatusCategory};

        Transition {
            id: id.to_string(),
            name: name.to_string(),
            to: Status {
                name: name.to_string(),
                status_category: StatusCategory {
                    key: "indeterminate".to_string(),
                },
            },
        }
    }

    #[test]
    fn enter_on_board_with_selection_opens_detail() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::Enter);
        assert_eq!(app.screen, Screen::Detail);
        assert!(cmds.is_empty());
    }

    #[test]
    fn enter_on_board_with_no_tickets_stays_on_board() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::Enter);
        assert_eq!(app.screen, Screen::Board);
        assert!(cmds.is_empty());
    }

    #[test]
    fn enter_on_detail_emits_fetch_transitions_and_stays_on_detail() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::Enter);
        assert_eq!(app.screen, Screen::Detail);
        assert_eq!(
            cmds,
            vec![Cmd::FetchTransitions {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn transitions_loaded_moves_to_transition_menu() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(
            app,
            Msg::TransitionsLoaded(vec![transition("11", "Start Progress")]),
        );
        assert_eq!(app.screen, Screen::TransitionMenu);
        assert_eq!(app.transitions, vec![transition("11", "Start Progress")]);
        assert_eq!(app.transition_selected, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn transitions_failed_sets_status_line_and_stays_on_detail() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::TransitionsFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert_eq!(app.screen, Screen::Detail);
        assert!(cmds.is_empty());
    }

    #[test]
    fn enter_on_transition_menu_emits_apply_transition() {
        let app = App {
            screen: Screen::TransitionMenu,
            transitions: vec![transition("11", "Start Progress")],
            transition_selected: 0,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (_, cmds) = update(app, Msg::Enter);
        assert_eq!(
            cmds,
            vec![Cmd::ApplyTransition {
                key: "PROJ-1".to_string(),
                transition_id: "11".to_string()
            }]
        );
    }

    #[test]
    fn transition_applied_updates_ticket_status_and_returns_to_detail() {
        let app = App {
            screen: Screen::TransitionMenu,
            transitions: vec![transition("11", "In Progress")],
            ..board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 0)
        };
        let (app, cmds) = update(
            app,
            Msg::TransitionApplied {
                key: "PROJ-1".to_string(),
                status: "In Progress".to_string(),
                status_category: "indeterminate".to_string(),
            },
        );
        assert_eq!(app.screen, Screen::Detail);
        assert_eq!(app.status_line, "PROJ-1 -> In Progress");
        assert_eq!(
            flatten(&app.columns)
                .iter()
                .find(|t| t.key == "PROJ-1")
                .unwrap()
                .status,
            "In Progress"
        );
        assert!(cmds.is_empty());
    }

    #[test]
    fn transition_applied_moves_ticket_across_columns_and_selection_follows_it() {
        let tickets = vec![
            ticket_with("PROJ-1", "To Do", "new"),
            ticket_with("PROJ-2", "To Do", "new"),
        ];
        let app = App {
            screen: Screen::TransitionMenu,
            transitions: vec![transition("11", "Done")],
            columns: group_into_columns(tickets, &[]),
            selected_col: 0,
            selected_row: 0,
            ..App::new()
        };

        let (app, _) = update(
            app,
            Msg::TransitionApplied {
                key: "PROJ-1".to_string(),
                status: "Done".to_string(),
                status_category: "done".to_string(),
            },
        );

        // PROJ-1 leaves the "To Do" column (now down to just PROJ-2) and lands
        // in a new "Done" column, ordered after "To Do" (new < done).
        assert_eq!(
            app.columns,
            vec![
                Column {
                    title: "To Do".to_string(),
                    tickets: vec![ticket_with("PROJ-2", "To Do", "new")],
                },
                Column {
                    title: "Done".to_string(),
                    tickets: vec![ticket_with("PROJ-1", "Done", "done")],
                },
            ]
        );
        // Selection follows PROJ-1 into its new column.
        assert_eq!(app.selected_col, 1);
        assert_eq!(app.selected_row, 0);
        assert_eq!(app.selected_ticket().unwrap().key, "PROJ-1");
    }

    #[test]
    fn transition_failed_sets_status_line() {
        let app = App {
            screen: Screen::TransitionMenu,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::TransitionFailed("nope".to_string()));
        assert_eq!(app.status_line, "nope");
        assert!(cmds.is_empty());
    }

    #[test]
    fn back_on_transition_menu_returns_to_detail() {
        let app = App {
            screen: Screen::TransitionMenu,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::Back);
        assert_eq!(app.screen, Screen::Detail);
    }

    #[test]
    fn back_on_detail_returns_to_board() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::Back);
        assert_eq!(app.screen, Screen::Board);
    }

    #[test]
    fn back_on_board_quits() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, _) = update(app, Msg::Back);
        assert!(app.quit);
    }

    #[test]
    fn back_on_board_with_run_detail_open_closes_it_without_quitting() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail(1)),
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::Back);
        assert!(!app.show_run_detail);
        assert_eq!(app.run_detail, None);
        assert!(!app.quit);
    }

    #[test]
    fn back_on_board_closes_overlay_then_quits_on_next_back() {
        let app = App {
            show_run_detail: true,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::Back);
        assert!(!app.quit);
        let (app, _) = update(app, Msg::Back);
        assert!(app.quit);
    }

    #[test]
    fn up_and_down_on_board_scroll_run_detail_when_open() {
        let app = App {
            show_run_detail: true,
            run_detail_scroll: 2,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.run_detail_scroll, 3);
        assert_eq!(app.selected_row, 0);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.run_detail_scroll, 2);
        assert_eq!(app.selected_row, 0);
    }

    #[test]
    fn up_on_detail_scrolls_up_clamped_at_zero() {
        let app = App {
            screen: Screen::Detail,
            detail_scroll: 0,
            ..App::new()
        };
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.detail_scroll, 0);
    }

    #[test]
    fn down_on_detail_scrolls_down() {
        let app = App {
            screen: Screen::Detail,
            detail_scroll: 2,
            ..App::new()
        };
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.detail_scroll, 3);
    }

    #[test]
    fn up_and_down_on_transition_menu_move_selection_clamped() {
        let app = App {
            screen: Screen::TransitionMenu,
            transitions: vec![transition("11", "A"), transition("21", "B")],
            transition_selected: 0,
            ..App::new()
        };
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.transition_selected, 0);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.transition_selected, 1);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.transition_selected, 1);
    }

    #[test]
    fn group_into_columns_orders_by_category_then_name() {
        struct Case {
            name: &'static str,
            tickets: Vec<TicketSummary>,
            expected: Vec<(&'static str, Vec<&'static str>)>,
        }

        let cases = vec![
            Case {
                name: "empty input produces no columns",
                tickets: vec![],
                expected: vec![],
            },
            Case {
                name: "single status produces a single column",
                tickets: vec![ticket_with("PROJ-1", "To Do", "new")],
                expected: vec![("To Do", vec!["PROJ-1"])],
            },
            Case {
                name: "categories ordered new < indeterminate < done",
                tickets: vec![
                    ticket_with("PROJ-1", "Done", "done"),
                    ticket_with("PROJ-2", "In Progress", "indeterminate"),
                    ticket_with("PROJ-3", "To Do", "new"),
                ],
                expected: vec![
                    ("To Do", vec!["PROJ-3"]),
                    ("In Progress", vec!["PROJ-2"]),
                    ("Done", vec!["PROJ-1"]),
                ],
            },
            Case {
                name: "same category sorts alphabetically by status name",
                tickets: vec![
                    ticket_with("PROJ-1", "In Review", "indeterminate"),
                    ticket_with("PROJ-2", "In Progress", "indeterminate"),
                ],
                expected: vec![
                    ("In Progress", vec!["PROJ-2"]),
                    ("In Review", vec!["PROJ-1"]),
                ],
            },
            Case {
                name: "unknown category sorts after done",
                tickets: vec![
                    ticket_with("PROJ-1", "Done", "done"),
                    ticket_with("PROJ-2", "Weird", "some-unknown-category"),
                ],
                expected: vec![("Done", vec!["PROJ-1"]), ("Weird", vec!["PROJ-2"])],
            },
            Case {
                name: "ticket order within a column is preserved",
                tickets: vec![
                    ticket_with("PROJ-1", "To Do", "new"),
                    ticket_with("PROJ-2", "To Do", "new"),
                    ticket_with("PROJ-3", "To Do", "new"),
                ],
                expected: vec![("To Do", vec!["PROJ-1", "PROJ-2", "PROJ-3"])],
            },
        ];

        for case in cases {
            let columns = group_into_columns(case.tickets, &[]);
            let actual: Vec<(&str, Vec<&str>)> = columns
                .iter()
                .map(|c| {
                    (
                        c.title.as_str(),
                        c.tickets.iter().map(|t| t.key.as_str()).collect(),
                    )
                })
                .collect();
            assert_eq!(actual, case.expected, "case: {}", case.name);
        }
    }

    #[test]
    fn group_into_columns_empty_order_is_unchanged() {
        let tickets = vec![
            ticket_with("PROJ-1", "Code Review", "indeterminate"),
            ticket_with("PROJ-2", "In Progress", "indeterminate"),
        ];
        let columns = group_into_columns(tickets, &[]);
        let titles: Vec<&str> = columns.iter().map(|c| c.title.as_str()).collect();
        // Same category, so falls back to alphabetical: Code Review < In Progress.
        assert_eq!(titles, vec!["Code Review", "In Progress"]);
    }

    #[test]
    fn group_into_columns_respects_configured_order() {
        let tickets = vec![
            ticket_with("PROJ-1", "Code Review", "indeterminate"),
            ticket_with("PROJ-2", "In Progress", "indeterminate"),
            ticket_with("PROJ-3", "To Do", "new"),
        ];
        let order = vec!["To Do".to_string(), "In Progress".to_string()];
        let columns = group_into_columns(tickets, &order);
        let titles: Vec<&str> = columns.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["To Do", "In Progress", "Code Review"]);
    }

    #[test]
    fn group_into_columns_unlisted_columns_keep_category_then_name_order() {
        let tickets = vec![
            ticket_with("PROJ-1", "Backlog", "new"),
            ticket_with("PROJ-2", "Done", "done"),
            ticket_with("PROJ-3", "Code Review", "indeterminate"),
            ticket_with("PROJ-4", "In Progress", "indeterminate"),
        ];
        // Only "In Progress" is listed; everything else keeps the default
        // category-then-name ordering and sorts after it.
        let order = vec!["In Progress".to_string()];
        let columns = group_into_columns(tickets, &order);
        let titles: Vec<&str> = columns.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["In Progress", "Backlog", "Code Review", "Done"]
        );
    }

    #[test]
    fn group_into_columns_matches_configured_order_case_insensitively() {
        let tickets = vec![
            ticket_with("PROJ-1", "Code Review", "indeterminate"),
            ticket_with("PROJ-2", "In Progress", "indeterminate"),
        ];
        let order = vec!["in progress".to_string()];
        let columns = group_into_columns(tickets, &order);
        let titles: Vec<&str> = columns.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["In Progress", "Code Review"]);
    }

    fn jira_user(account_id: &str, display_name: &str) -> JiraUser {
        JiraUser {
            account_id: account_id.to_string(),
            display_name: display_name.to_string(),
        }
    }

    #[test]
    fn open_filter_picker_shows_it_and_fetches_users_when_uncached() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::OpenFilterPicker);
        assert!(app.show_filter_picker);
        assert_eq!(
            cmds,
            vec![Cmd::FetchAssignableUsers {
                project: String::new()
            }]
        );
    }

    #[test]
    fn open_filter_picker_does_not_refetch_when_users_already_cached() {
        let app = App {
            assignable_users: Some(vec![jira_user("acct-1", "Jane Doe")]),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::OpenFilterPicker);
        assert!(app.show_filter_picker);
        assert!(cmds.is_empty());
    }

    #[test]
    fn open_filter_picker_highlights_the_active_filter() {
        let app = App {
            filter: AssigneeFilter::Everyone,
            ..App::new()
        };
        let (app, _) = update(app, Msg::OpenFilterPicker);
        assert_eq!(app.filter_picker_selected, 2);
    }

    #[test]
    fn open_filter_picker_highlights_active_user_filter_when_cached() {
        let app = App {
            filter: AssigneeFilter::User(jira_user("acct-2", "John Roe")),
            assignable_users: Some(vec![
                jira_user("acct-1", "Jane Doe"),
                jira_user("acct-2", "John Roe"),
            ]),
            ..App::new()
        };
        let (app, _) = update(app, Msg::OpenFilterPicker);
        assert_eq!(app.filter_picker_selected, 4);
    }

    #[test]
    fn filter_picker_up_and_down_navigate_and_clamp() {
        let app = App {
            show_filter_picker: true,
            filter_picker_selected: 0,
            assignable_users: Some(vec![jira_user("acct-1", "Jane Doe")]),
            ..App::new()
        };
        // 4 options: Me, Unassigned, Everyone, Jane Doe.
        let (app, _) = update(app, Msg::FilterPickerUp);
        assert_eq!(app.filter_picker_selected, 0);
        let (app, _) = update(app, Msg::FilterPickerDown);
        assert_eq!(app.filter_picker_selected, 1);
        let (app, _) = update(app, Msg::FilterPickerDown);
        let (app, _) = update(app, Msg::FilterPickerDown);
        assert_eq!(app.filter_picker_selected, 3);
        let (app, _) = update(app, Msg::FilterPickerDown);
        assert_eq!(app.filter_picker_selected, 3);
        let (app, _) = update(app, Msg::FilterPickerUp);
        assert_eq!(app.filter_picker_selected, 2);
    }

    #[test]
    fn filter_picker_select_unassigned_applies_filter_and_fetches_scoped_jql() {
        let app = App {
            show_filter_picker: true,
            filter_picker_selected: 1,
            project_key: "PROJ".to_string(),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::FilterPickerSelect);
        assert!(!app.show_filter_picker);
        assert_eq!(app.filter, AssigneeFilter::Unassigned);
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::Unassigned {
                    project_key: "PROJ".to_string()
                }
            }]
        );
    }

    #[test]
    fn filter_picker_select_everyone_applies_filter_and_fetches_scoped_jql() {
        let app = App {
            show_filter_picker: true,
            filter_picker_selected: 2,
            project_key: "PROJ".to_string(),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::FilterPickerSelect);
        assert_eq!(app.filter, AssigneeFilter::Everyone);
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::Everyone {
                    project_key: "PROJ".to_string()
                }
            }]
        );
    }

    #[test]
    fn filter_picker_select_specific_user_applies_filter_and_fetches_scoped_jql() {
        let app = App {
            show_filter_picker: true,
            filter_picker_selected: 3,
            project_key: "PROJ".to_string(),
            assignable_users: Some(vec![jira_user("acct-1", "Jane Doe")]),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::FilterPickerSelect);
        assert_eq!(
            app.filter,
            AssigneeFilter::User(jira_user("acct-1", "Jane Doe"))
        );
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::Assignee {
                    project_key: "PROJ".to_string(),
                    account_id: "acct-1".to_string()
                }
            }]
        );
    }

    #[test]
    fn filter_picker_select_me_ignores_project_key() {
        let app = App {
            show_filter_picker: true,
            filter_picker_selected: 0,
            project_key: "PROJ".to_string(),
            filter: AssigneeFilter::Everyone,
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::FilterPickerSelect);
        assert_eq!(app.filter, AssigneeFilter::Me);
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::MyOpen
            }]
        );
    }

    #[test]
    fn filter_picker_select_out_of_range_is_a_noop() {
        let app = App {
            show_filter_picker: true,
            filter_picker_selected: 10,
            filter: AssigneeFilter::Me,
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::FilterPickerSelect);
        assert!(app.show_filter_picker);
        assert_eq!(app.filter, AssigneeFilter::Me);
        assert!(cmds.is_empty());
    }

    #[test]
    fn filter_picker_close_leaves_filter_unchanged() {
        let app = App {
            show_filter_picker: true,
            filter: AssigneeFilter::Me,
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::FilterPickerClose);
        assert!(!app.show_filter_picker);
        assert_eq!(app.filter, AssigneeFilter::Me);
        assert!(cmds.is_empty());
    }

    #[test]
    fn assignable_users_loaded_caches_users_and_clears_error() {
        let app = App {
            filter_picker_error: Some("boom".to_string()),
            ..App::new()
        };
        let (app, cmds) = update(
            app,
            Msg::AssignableUsersLoaded(vec![jira_user("acct-1", "Jane Doe")]),
        );
        assert_eq!(
            app.assignable_users,
            Some(vec![jira_user("acct-1", "Jane Doe")])
        );
        assert_eq!(app.filter_picker_error, None);
        assert!(cmds.is_empty());
    }

    #[test]
    fn assignable_users_failed_sets_picker_error_without_touching_cache() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::AssignableUsersFailed("boom".to_string()));
        assert_eq!(app.filter_picker_error, Some("boom".to_string()));
        assert_eq!(app.assignable_users, None);
        assert!(cmds.is_empty());
    }

    #[test]
    fn open_assign_picker_shows_it_and_fetches_users_when_uncached() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::OpenAssignPicker);
        assert!(app.show_assign_picker);
        assert_eq!(app.assign_picker_key, Some("PROJ-1".to_string()));
        assert_eq!(
            cmds,
            vec![Cmd::FetchAssignableUsers {
                project: String::new()
            }]
        );
    }

    #[test]
    fn open_assign_picker_does_not_refetch_when_users_already_cached() {
        let app = App {
            assignable_users: Some(vec![jira_user("acct-1", "Jane Doe")]),
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::OpenAssignPicker);
        assert!(app.show_assign_picker);
        assert!(cmds.is_empty());
    }

    #[test]
    fn open_assign_picker_is_a_noop_on_an_empty_board() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::OpenAssignPicker);
        assert!(!app.show_assign_picker);
        assert_eq!(app.assign_picker_key, None);
        assert!(cmds.is_empty());
    }

    #[test]
    fn assign_picker_up_and_down_navigate_and_clamp() {
        let app = App {
            show_assign_picker: true,
            assign_picker_selected: 0,
            assignable_users: Some(vec![jira_user("acct-1", "Jane Doe")]),
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        // 3 options: Me, Unassign, Jane Doe.
        let (app, _) = update(app, Msg::AssignPickerUp);
        assert_eq!(app.assign_picker_selected, 0);
        let (app, _) = update(app, Msg::AssignPickerDown);
        assert_eq!(app.assign_picker_selected, 1);
        let (app, _) = update(app, Msg::AssignPickerDown);
        assert_eq!(app.assign_picker_selected, 2);
        let (app, _) = update(app, Msg::AssignPickerDown);
        assert_eq!(app.assign_picker_selected, 2);
        let (app, _) = update(app, Msg::AssignPickerUp);
        assert_eq!(app.assign_picker_selected, 1);
    }

    #[test]
    fn assign_picker_select_me_emits_assign_ticket_and_closes_picker() {
        let app = App {
            show_assign_picker: true,
            assign_picker_key: Some("PROJ-1".to_string()),
            assign_picker_selected: 0,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::AssignPickerSelect);
        assert!(!app.show_assign_picker);
        assert_eq!(app.assign_picker_key, None);
        assert_eq!(
            cmds,
            vec![Cmd::AssignTicket {
                key: "PROJ-1".to_string(),
                choice: AssignChoice::Me,
            }]
        );
    }

    #[test]
    fn assign_picker_select_unassign_emits_assign_ticket() {
        let app = App {
            show_assign_picker: true,
            assign_picker_key: Some("PROJ-1".to_string()),
            assign_picker_selected: 1,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::AssignPickerSelect);
        assert!(!app.show_assign_picker);
        assert_eq!(
            cmds,
            vec![Cmd::AssignTicket {
                key: "PROJ-1".to_string(),
                choice: AssignChoice::Unassign,
            }]
        );
    }

    #[test]
    fn assign_picker_select_user_emits_assign_ticket() {
        let app = App {
            show_assign_picker: true,
            assign_picker_key: Some("PROJ-1".to_string()),
            assign_picker_selected: 2,
            assignable_users: Some(vec![jira_user("acct-1", "Jane Doe")]),
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::AssignPickerSelect);
        assert!(!app.show_assign_picker);
        assert_eq!(
            cmds,
            vec![Cmd::AssignTicket {
                key: "PROJ-1".to_string(),
                choice: AssignChoice::User(jira_user("acct-1", "Jane Doe")),
            }]
        );
    }

    #[test]
    fn assign_picker_select_out_of_range_is_a_noop() {
        let app = App {
            show_assign_picker: true,
            assign_picker_key: Some("PROJ-1".to_string()),
            assign_picker_selected: 10,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::AssignPickerSelect);
        assert!(app.show_assign_picker);
        assert_eq!(app.assign_picker_key, Some("PROJ-1".to_string()));
        assert!(cmds.is_empty());
    }

    #[test]
    fn assign_applied_updates_card_assignee_and_status_line() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(
            app,
            Msg::AssignApplied {
                key: "PROJ-1".to_string(),
                assignee: Some("Jane Doe".to_string()),
            },
        );
        assert_eq!(
            app.selected_ticket().unwrap().assignee,
            Some("Jane Doe".to_string())
        );
        assert_eq!(app.status_line, "PROJ-1 -> assigned to Jane Doe");
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::MyOpen
            }]
        );
    }

    #[test]
    fn assign_applied_with_none_unassigns_card_and_sets_status_line() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(
            app,
            Msg::AssignApplied {
                key: "PROJ-1".to_string(),
                assignee: None,
            },
        );
        assert_eq!(app.selected_ticket().unwrap().assignee, None);
        assert_eq!(app.status_line, "PROJ-1 -> unassigned");
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::MyOpen
            }]
        );
    }

    #[test]
    fn assign_applied_refetches_under_the_active_non_me_filter() {
        let app = App {
            filter: AssigneeFilter::Everyone,
            project_key: "PROJ".to_string(),
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(
            app,
            Msg::AssignApplied {
                key: "PROJ-1".to_string(),
                assignee: Some("Jane Doe".to_string()),
            },
        );
        assert_eq!(app.status_line, "PROJ-1 -> assigned to Jane Doe");
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::Everyone {
                    project_key: "PROJ".to_string()
                }
            }]
        );
    }

    #[test]
    fn assign_applied_then_refetch_missing_the_assigned_card_does_not_panic() {
        let app = board_with(vec![ticket("PROJ-1"), ticket("PROJ-2")], 0);
        let (app, cmds) = update(
            app,
            Msg::AssignApplied {
                key: "PROJ-1".to_string(),
                assignee: Some("Jane Doe".to_string()),
            },
        );
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::MyOpen
            }]
        );
        // Simulate the refetch resolving under the still-active `Me` filter:
        // PROJ-1 was assigned away, so it no longer matches and drops out of
        // the result set. Reselecting must not panic and should land on
        // whatever is left.
        let (app, _) = update(app, Msg::TicketsLoaded(vec![ticket("PROJ-2")]));
        let remaining: Vec<&str> = app
            .columns
            .iter()
            .flat_map(|c| c.tickets.iter().map(|t| t.key.as_str()))
            .collect();
        assert_eq!(remaining, vec!["PROJ-2"]);
        assert_eq!(app.selected_ticket().unwrap().key, "PROJ-2");
    }

    #[test]
    fn assign_failed_sets_status_line() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::AssignFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert!(cmds.is_empty());
    }

    #[test]
    fn assignable_users_loaded_clears_assign_picker_error_and_clamps_selection() {
        let app = App {
            assign_picker_error: Some("boom".to_string()),
            assign_picker_selected: 10,
            ..App::new()
        };
        let (app, _) = update(
            app,
            Msg::AssignableUsersLoaded(vec![jira_user("acct-1", "Jane Doe")]),
        );
        assert_eq!(app.assign_picker_error, None);
        // 3 options: Me, Unassign, Jane Doe.
        assert_eq!(app.assign_picker_selected, 2);
    }

    #[test]
    fn assignable_users_failed_sets_assign_picker_error() {
        let app = App::new();
        let (app, _) = update(app, Msg::AssignableUsersFailed("boom".to_string()));
        assert_eq!(app.assign_picker_error, Some("boom".to_string()));
    }

    #[test]
    fn filter_options_lists_me_unassigned_everyone_then_cached_users() {
        let app = App {
            assignable_users: Some(vec![
                jira_user("acct-1", "Jane Doe"),
                jira_user("acct-2", "John Roe"),
            ]),
            ..App::new()
        };
        assert_eq!(
            app.filter_options(),
            vec![
                AssigneeFilter::Me,
                AssigneeFilter::Unassigned,
                AssigneeFilter::Everyone,
                AssigneeFilter::User(jira_user("acct-1", "Jane Doe")),
                AssigneeFilter::User(jira_user("acct-2", "John Roe")),
            ]
        );
    }

    #[test]
    fn filter_options_without_cached_users_lists_only_the_three_builtins() {
        let app = App::new();
        assert_eq!(
            app.filter_options(),
            vec![
                AssigneeFilter::Me,
                AssigneeFilter::Unassigned,
                AssigneeFilter::Everyone,
            ]
        );
    }

    fn rank_app(keys: &[&str], selected: usize) -> App {
        App {
            screen: Screen::Rank,
            project_key: "PROJ".to_string(),
            rank_tickets: keys.iter().map(|k| ticket(k)).collect(),
            rank_selected: selected,
            ..App::new()
        }
    }

    #[test]
    fn open_rank_switches_screen_resets_state_and_fetches_ranked_jql() {
        let app = App {
            project_key: "PROJ".to_string(),
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::OpenRank);
        assert_eq!(app.screen, Screen::Rank);
        assert_eq!(app.rank_selected, 0);
        assert!(app.rank_grab_origin.is_none());
        assert_eq!(
            cmds,
            vec![Cmd::FetchRankTickets {
                query: TicketQuery::Ranked {
                    project_key: "PROJ".to_string()
                }
            }]
        );
    }

    #[test]
    fn refresh_on_rank_screen_fetches_ranked_jql() {
        let app = rank_app(&["PROJ-1"], 0);
        let (app, cmds) = update(app, Msg::Refresh);
        assert_eq!(app.status_line, "Refreshing...");
        assert_eq!(
            cmds,
            vec![Cmd::FetchRankTickets {
                query: TicketQuery::Ranked {
                    project_key: "PROJ".to_string()
                }
            }]
        );
    }

    #[test]
    fn refresh_on_board_screen_still_fetches_board_jql() {
        // Regression guard: adding the rank branch to Refresh must not change
        // the board's existing behavior.
        let app = App::new();
        let (_app, cmds) = update(app, Msg::Refresh);
        assert_eq!(
            cmds,
            vec![Cmd::FetchTickets {
                query: TicketQuery::MyOpen
            }]
        );
    }

    #[test]
    fn open_in_browser_on_rank_screen_uses_rank_selection() {
        let app = rank_app(&["PROJ-1", "PROJ-2"], 1);
        let (_, cmds) = update(app, Msg::OpenInBrowser);
        assert_eq!(
            cmds,
            vec![Cmd::OpenUrl(
                "https://example.atlassian.net/browse/PROJ-2".to_string()
            )]
        );
    }

    #[test]
    fn open_in_browser_on_rank_screen_with_empty_list_emits_nothing() {
        let app = rank_app(&[], 0);
        let (_, cmds) = update(app, Msg::OpenInBrowser);
        assert!(cmds.is_empty());
    }

    #[test]
    fn rank_tickets_loaded_replaces_list_and_clamps_selection() {
        let app = rank_app(&["PROJ-1", "PROJ-2", "PROJ-3"], 2);
        let (app, cmds) = update(app, Msg::RankTicketsLoaded(vec![ticket("PROJ-9")]));
        assert_eq!(app.rank_tickets, vec![ticket("PROJ-9")]);
        assert_eq!(app.rank_selected, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn rank_tickets_loaded_preserves_selection_by_key_when_still_present() {
        let app = rank_app(&["PROJ-1", "PROJ-2"], 1);
        let (app, _) = update(
            app,
            Msg::RankTicketsLoaded(vec![ticket("PROJ-0"), ticket("PROJ-2"), ticket("PROJ-3")]),
        );
        assert_eq!(app.rank_selected_ticket().unwrap().key, "PROJ-2");
    }

    #[test]
    fn rank_tickets_loaded_clears_any_in_progress_grab() {
        let app = rank_app(&["PROJ-1", "PROJ-2"], 0);
        let (app, _) = update(app, Msg::RankGrabToggle);
        assert!(app.is_rank_grabbed());
        let (app, _) = update(app, Msg::RankTicketsLoaded(vec![ticket("PROJ-1")]));
        assert!(!app.is_rank_grabbed());
    }

    #[test]
    fn rank_tickets_failed_sets_status_line() {
        let app = rank_app(&["PROJ-1"], 0);
        let (app, cmds) = update(app, Msg::RankTicketsFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert!(cmds.is_empty());
    }

    #[test]
    fn rank_grab_toggle_on_empty_list_is_a_noop() {
        let app = rank_app(&[], 0);
        let (app, cmds) = update(app, Msg::RankGrabToggle);
        assert!(!app.is_rank_grabbed());
        assert!(cmds.is_empty());
    }

    #[test]
    fn rank_grab_toggle_grabs_the_highlighted_ticket() {
        let app = rank_app(&["PROJ-1", "PROJ-2"], 1);
        let (app, cmds) = update(app, Msg::RankGrabToggle);
        assert_eq!(app.rank_grab_origin, Some(1));
        assert_eq!(
            app.rank_snapshot,
            Some(vec![ticket("PROJ-1"), ticket("PROJ-2")])
        );
        assert!(cmds.is_empty());
    }

    #[test]
    fn dropping_with_no_next_and_no_prev_is_defensive_and_does_not_panic() {
        // This state is unreachable through normal grab/move/drop flow (a
        // single-item list can never move away from its origin, so the
        // `rank_selected == origin` no-op catches it first) but the drop
        // branch's index arithmetic must stay panic-safe even if that
        // invariant is ever broken by a future change to clamping. Construct
        // the contrived state directly to exercise it.
        let app = App {
            screen: Screen::Rank,
            rank_tickets: vec![ticket("PROJ-1")],
            rank_selected: 0,
            rank_grab_origin: Some(1),
            rank_snapshot: Some(vec![ticket("PROJ-1")]),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::RankGrabToggle);
        assert!(!app.is_rank_grabbed());
        assert!(cmds.is_empty());
    }

    #[test]
    fn dropping_without_moving_emits_nothing() {
        let app = rank_app(&["PROJ-1", "PROJ-2"], 0);
        let (app, _) = update(app, Msg::RankGrabToggle); // grab
        let (app, cmds) = update(app, Msg::RankGrabToggle); // drop, unmoved
        assert!(!app.is_rank_grabbed());
        assert!(cmds.is_empty());
    }

    #[test]
    fn dropping_mid_list_emits_before_next() {
        let app = rank_app(&["PROJ-1", "PROJ-2", "PROJ-3"], 0);
        let (app, _) = update(app, Msg::RankGrabToggle); // grab PROJ-1
        let (app, _) = update(app, Msg::Down); // swap with PROJ-2: order [2, 1, 3], selected=1
        let (app, cmds) = update(app, Msg::RankGrabToggle); // drop at index 1
        assert!(!app.is_rank_grabbed());
        assert_eq!(
            app.rank_tickets
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>(),
            vec!["PROJ-2", "PROJ-1", "PROJ-3"]
        );
        assert_eq!(
            cmds,
            vec![Cmd::RankTicket {
                key: "PROJ-1".to_string(),
                anchor: RankAnchor::Before("PROJ-3".to_string())
            }]
        );
    }

    #[test]
    fn dropping_at_bottom_emits_after_prev() {
        let app = rank_app(&["PROJ-1", "PROJ-2", "PROJ-3"], 0);
        let (app, _) = update(app, Msg::RankGrabToggle); // grab PROJ-1
        let (app, _) = update(app, Msg::Down); // [2,1,3] selected=1
        let (app, _) = update(app, Msg::Down); // [2,3,1] selected=2
        let (app, cmds) = update(app, Msg::RankGrabToggle); // drop at bottom
        assert_eq!(
            app.rank_tickets
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>(),
            vec!["PROJ-2", "PROJ-3", "PROJ-1"]
        );
        assert_eq!(
            cmds,
            vec![Cmd::RankTicket {
                key: "PROJ-1".to_string(),
                anchor: RankAnchor::After("PROJ-3".to_string())
            }]
        );
    }

    #[test]
    fn dropping_at_top_emits_before_old_first() {
        let app = rank_app(&["PROJ-1", "PROJ-2", "PROJ-3"], 2);
        let (app, _) = update(app, Msg::RankGrabToggle); // grab PROJ-3
        let (app, _) = update(app, Msg::Up); // [1,3,2] selected=1
        let (app, _) = update(app, Msg::Up); // [3,1,2] selected=0
        let (app, cmds) = update(app, Msg::RankGrabToggle); // drop at top
        assert_eq!(
            app.rank_tickets
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>(),
            vec!["PROJ-3", "PROJ-1", "PROJ-2"]
        );
        assert_eq!(
            cmds,
            vec![Cmd::RankTicket {
                key: "PROJ-3".to_string(),
                anchor: RankAnchor::Before("PROJ-1".to_string())
            }]
        );
    }

    #[test]
    fn grabbed_move_up_clamps_at_top_as_a_noop() {
        let app = rank_app(&["PROJ-1", "PROJ-2"], 0);
        let (app, _) = update(app, Msg::RankGrabToggle);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.rank_selected, 0);
        assert_eq!(
            app.rank_tickets
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>(),
            vec!["PROJ-1", "PROJ-2"]
        );
    }

    #[test]
    fn grabbed_move_down_clamps_at_bottom_as_a_noop() {
        let app = rank_app(&["PROJ-1", "PROJ-2"], 1);
        let (app, _) = update(app, Msg::RankGrabToggle);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.rank_selected, 1);
        assert_eq!(
            app.rank_tickets
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>(),
            vec!["PROJ-1", "PROJ-2"]
        );
    }

    #[test]
    fn ungrabbed_up_and_down_only_move_the_cursor() {
        let app = rank_app(&["PROJ-1", "PROJ-2", "PROJ-3"], 0);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.rank_selected, 1);
        assert_eq!(
            app.rank_tickets
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>(),
            vec!["PROJ-1", "PROJ-2", "PROJ-3"]
        );
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.rank_selected, 0);
    }

    #[test]
    fn ungrabbed_up_and_down_are_noops_on_an_empty_list() {
        let app = rank_app(&[], 0);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.rank_selected, 0);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.rank_selected, 0);
    }

    #[test]
    fn back_while_grabbed_cancels_and_restores_original_order_and_selection() {
        let app = rank_app(&["PROJ-1", "PROJ-2", "PROJ-3"], 0);
        let (app, _) = update(app, Msg::RankGrabToggle); // grab PROJ-1
        let (app, _) = update(app, Msg::Down); // [2,1,3] selected=1
        let (app, _) = update(app, Msg::Down); // [2,3,1] selected=2
        let (app, cmds) = update(app, Msg::Back); // cancel
        assert!(!app.is_rank_grabbed());
        assert_eq!(app.screen, Screen::Rank, "cancel stays on the rank screen");
        assert_eq!(app.rank_selected, 0, "selection restored to its origin");
        assert_eq!(
            app.rank_tickets
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>(),
            vec!["PROJ-1", "PROJ-2", "PROJ-3"],
            "original order restored"
        );
        assert!(cmds.is_empty());
    }

    #[test]
    fn back_while_not_grabbed_returns_to_board_without_quitting() {
        let app = rank_app(&["PROJ-1"], 0);
        let (app, _) = update(app, Msg::Back);
        assert_eq!(app.screen, Screen::Board);
        assert!(!app.quit);
    }

    #[test]
    fn back_never_quits_from_the_rank_screen_grabbed_or_not() {
        // q and Esc both map to Msg::Back; the rank screen must never let
        // either quit the app outright (unlike the board, where Back quits).
        let grabbed = {
            let app = rank_app(&["PROJ-1"], 0);
            let (app, _) = update(app, Msg::RankGrabToggle);
            app
        };
        let (grabbed, _) = update(grabbed, Msg::Back);
        assert!(!grabbed.quit);

        let not_grabbed = rank_app(&["PROJ-1"], 0);
        let (not_grabbed, _) = update(not_grabbed, Msg::Back);
        assert!(!not_grabbed.quit);
    }

    #[test]
    fn rank_applied_sets_status_line_and_keeps_the_reordered_list() {
        let app = rank_app(&["PROJ-2", "PROJ-1", "PROJ-3"], 1);
        let (app, cmds) = update(
            app,
            Msg::RankApplied("Ranked PROJ-1 above PROJ-3".to_string()),
        );
        assert_eq!(app.status_line, "Ranked PROJ-1 above PROJ-3");
        assert_eq!(
            app.rank_tickets
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>(),
            vec!["PROJ-2", "PROJ-1", "PROJ-3"]
        );
        assert!(cmds.is_empty());
    }

    #[test]
    fn rank_failed_sets_status_line_and_refetches_rank_list() {
        let app = rank_app(&["PROJ-1"], 0);
        let (app, cmds) = update(app, Msg::RankFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert_eq!(
            cmds,
            vec![Cmd::FetchRankTickets {
                query: TicketQuery::Ranked {
                    project_key: "PROJ".to_string()
                }
            }]
        );
    }

    fn run_card(id: i64, ticket: &str, status: crate::runs::RunStatus) -> RunCard {
        RunCard {
            id,
            ticket: ticket.to_string(),
            lane: "backend".to_string(),
            kind: "lane".to_string(),
            status,
            age_secs: 10,
            heartbeat_age_secs: Some(5),
            last_event_kind: None,
            last_event_age_secs: None,
            awaiting_input: false,
            checklist: None,
            scope: String::new(),
        }
    }

    fn runs_app(cards: Vec<RunCard>, col: usize, row: usize) -> App {
        App {
            screen: Screen::Runs,
            runs: cards,
            runs_selected_col: col,
            runs_selected_row: row,
            ..App::new()
        }
    }

    /// GitHub issue #25: `s` on the watch screen attaches to the highlighted
    /// run card's ticket session, resolving the session slug from the run's
    /// own recorded scope — the watch list is machine-wide, so the invoking
    /// repo's slug would be wrong for another repo's run.
    #[test]
    fn run_session_action_attaches_using_the_cards_own_scope() {
        let mut card = run_card(1, "GH-25", crate::runs::RunStatus::Running);
        card.scope = "github:jowi-dev/tskmstr".to_string();
        let app = runs_app(vec![card], 1, 0);

        let (_app, cmds) = update(app, Msg::RunSessionAction);

        assert_eq!(
            cmds,
            vec![Cmd::AttachSession {
                session_name: "tm-jowi-dev-tskmstr-gh-25".to_string()
            }]
        );
    }

    /// Legacy rows recorded before scoping (issue #10) have `scope = ""`;
    /// they fall back to the invoking repo's own slug, matching
    /// `list_runs_filtered`'s stance that unscoped rows belong to everyone.
    #[test]
    fn run_session_action_falls_back_to_the_invoking_repos_slug_for_legacy_rows() {
        let card = run_card(1, "PROJ-1", crate::runs::RunStatus::Running);
        let mut app = runs_app(vec![card], 1, 0);
        app.session_slug = "proj".to_string();

        let (_app, cmds) = update(app, Msg::RunSessionAction);

        assert_eq!(
            cmds,
            vec![Cmd::AttachSession {
                session_name: "tm-proj-proj-1".to_string()
            }]
        );
    }

    #[test]
    fn run_session_action_degrades_to_the_status_line_when_no_slug_resolves() {
        let card = run_card(1, "PROJ-1", crate::runs::RunStatus::Running);
        let app = runs_app(vec![card], 1, 0);

        let (app, cmds) = update(app, Msg::RunSessionAction);

        assert!(cmds.is_empty());
        assert!(
            app.status_line.contains("PROJ-1"),
            "status line should name the ticket: {}",
            app.status_line
        );
    }

    #[test]
    fn run_session_action_is_a_no_op_with_no_card_selected() {
        let app = runs_app(Vec::new(), 1, 0);

        let (_app, cmds) = update(app, Msg::RunSessionAction);

        assert!(cmds.is_empty());
    }

    /// GitHub issue #25 view controls: `f`/`F` cycle a kind/scope filter so
    /// a wall of cards stays readable. Filtering happens in `runs_in_col`,
    /// the single point every render/selection path already flows through.
    #[test]
    fn runs_in_col_applies_the_kind_filter() {
        let lane = run_card(1, "GH-1", crate::runs::RunStatus::Running);
        let mut audit = run_card(2, "GH-2", crate::runs::RunStatus::Running);
        audit.kind = "audit".to_string();
        let mut app = runs_app(vec![lane, audit], 1, 0);
        app.runs_kind_filter = Some("audit".to_string());

        let cards = app.runs_in_col(1);

        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].id, 2);
    }

    #[test]
    fn runs_in_col_applies_the_scope_filter() {
        let mut here = run_card(1, "GH-1", crate::runs::RunStatus::Running);
        here.scope = "github:a/b".to_string();
        let mut there = run_card(2, "GH-2", crate::runs::RunStatus::Running);
        there.scope = "github:c/d".to_string();
        let mut app = runs_app(vec![here, there], 1, 0);
        app.runs_scope_filter = Some("github:c/d".to_string());

        let cards = app.runs_in_col(1);

        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].id, 2);
    }

    #[test]
    fn cycle_run_kind_filter_walks_each_kind_then_clears() {
        let lane = run_card(1, "GH-1", crate::runs::RunStatus::Running);
        let mut audit = run_card(2, "GH-2", crate::runs::RunStatus::Running);
        audit.kind = "audit".to_string();
        let app = runs_app(vec![lane, audit], 1, 0);

        let (app, _) = update(app, Msg::CycleRunKindFilter);
        assert_eq!(app.runs_kind_filter.as_deref(), Some("audit"));
        assert!(app.status_line.contains("audit"), "{}", app.status_line);

        let (app, _) = update(app, Msg::CycleRunKindFilter);
        assert_eq!(app.runs_kind_filter.as_deref(), Some("lane"));

        let (app, _) = update(app, Msg::CycleRunKindFilter);
        assert_eq!(app.runs_kind_filter, None);
    }

    /// Unscoped rows (`""` or [`crate::runs::LEGACY_UNSCOPED`]) are not a
    /// meaningful bucket to filter on, so the cycle skips them; they are only
    /// visible with no scope filter active.
    #[test]
    fn cycle_run_scope_filter_skips_unscoped_rows() {
        let legacy = run_card(1, "GH-1", crate::runs::RunStatus::Running);
        let mut sentinel = run_card(3, "GH-3", crate::runs::RunStatus::Running);
        sentinel.scope = crate::runs::LEGACY_UNSCOPED.to_string();
        let mut scoped = run_card(2, "GH-2", crate::runs::RunStatus::Running);
        scoped.scope = "github:a/b".to_string();
        let app = runs_app(vec![legacy, sentinel, scoped], 1, 0);

        let (app, _) = update(app, Msg::CycleRunScopeFilter);
        assert_eq!(app.runs_scope_filter.as_deref(), Some("github:a/b"));

        let (app, _) = update(app, Msg::CycleRunScopeFilter);
        assert_eq!(app.runs_scope_filter, None);
    }

    #[test]
    fn cycling_a_filter_reclamps_the_selection() {
        let lane_a = run_card(1, "GH-1", crate::runs::RunStatus::Running);
        let lane_b = run_card(2, "GH-2", crate::runs::RunStatus::Running);
        let mut audit = run_card(3, "GH-3", crate::runs::RunStatus::Running);
        audit.kind = "audit".to_string();
        let app = runs_app(vec![lane_a, lane_b, audit], 1, 2);

        // First cycle lands on "audit" (sorted first), leaving one card in
        // the column; row 2 must clamp back into bounds.
        let (app, _) = update(app, Msg::CycleRunKindFilter);
        assert_eq!(app.runs_kind_filter.as_deref(), Some("audit"));
        assert_eq!(app.runs_selected_row, 0);
    }

    #[test]
    fn tick_is_a_noop_off_the_runs_screen() {
        // `App::new()` defaults to `Screen::Board`, which (unlike when this
        // test was written) now also reacts to `Msg::Tick` -- see
        // `tick_on_board_emits_load_audit_status_every_8th_tick`. Pick a
        // screen that reacts to neither, to keep testing the true off-both
        // case.
        let app = App {
            screen: Screen::Detail,
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::Tick);
        assert_eq!(app.watch_tick, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn tick_on_runs_screen_increments_but_only_loads_every_second_tick() {
        let app = App {
            screen: Screen::Runs,
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::Tick);
        assert_eq!(app.watch_tick, 1);
        assert!(cmds.is_empty());

        let (app, cmds) = update(app, Msg::Tick);
        assert_eq!(app.watch_tick, 2);
        assert_eq!(cmds, vec![Cmd::LoadRuns]);
    }

    #[test]
    fn tick_reaps_every_120th_tick() {
        let app = App {
            screen: Screen::Runs,
            watch_tick: 119,
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::Tick);
        assert_eq!(app.watch_tick, 120);
        assert_eq!(cmds, vec![Cmd::LoadRuns, Cmd::ReapRuns]);
    }

    #[test]
    fn tick_also_loads_run_detail_when_the_detail_window_is_open() {
        let app = App {
            show_run_detail: true,
            ..runs_app(
                vec![run_card(1, "PROJ-1", crate::runs::RunStatus::Running)],
                1,
                0,
            )
        };
        let (app, _) = update(app, Msg::Tick);
        let (app, cmds) = update(app, Msg::Tick);
        assert_eq!(app.watch_tick, 2);
        assert_eq!(cmds, vec![Cmd::LoadRuns, Cmd::LoadRunDetail { run_id: 1 }]);
    }

    #[test]
    fn runs_loaded_preserves_selection_by_id_across_reload() {
        let app = runs_app(
            vec![
                run_card(1, "PROJ-1", crate::runs::RunStatus::Running),
                run_card(2, "PROJ-2", crate::runs::RunStatus::Running),
            ],
            1,
            1,
        );
        let (app, cmds) = update(
            app,
            Msg::RunsLoaded(vec![
                run_card(2, "PROJ-2", crate::runs::RunStatus::Running),
                run_card(3, "PROJ-3", crate::runs::RunStatus::Running),
            ]),
        );
        assert_eq!(app.selected_run_card().unwrap().id, 2);
        assert!(cmds.is_empty());
    }

    #[test]
    fn runs_loaded_clamps_row_when_selected_id_disappears() {
        let app = runs_app(
            vec![
                run_card(1, "PROJ-1", crate::runs::RunStatus::Running),
                run_card(2, "PROJ-2", crate::runs::RunStatus::Running),
            ],
            1,
            1,
        );
        let (app, _) = update(
            app,
            Msg::RunsLoaded(vec![run_card(3, "PROJ-3", crate::runs::RunStatus::Running)]),
        );
        assert_eq!(app.runs_selected_row, 0);
        assert_eq!(app.selected_run_card().unwrap().id, 3);
    }

    #[test]
    fn runs_loaded_with_empty_column_resets_row_to_zero() {
        let app = runs_app(
            vec![run_card(1, "PROJ-1", crate::runs::RunStatus::Running)],
            1,
            0,
        );
        let (app, _) = update(app, Msg::RunsLoaded(vec![]));
        assert_eq!(app.runs_selected_row, 0);
        assert!(app.selected_run_card().is_none());
    }

    /// GitHub issue #290: runs load on a worker thread, so a load can land
    /// after `Tab` moved to the overview. It must leave the ticket handed
    /// to the overview for the overview's own load.
    #[test]
    fn a_runs_load_landing_on_the_overview_keeps_the_overview_focus() {
        let focus = ViewFocus {
            key: crate::runs::overview::TicketKey::new("github:a/b", "GH-1"),
            run_id: Some(1),
        };
        let app = App {
            screen: Screen::Overview,
            view_focus: Some(focus.clone()),
            ..App::new()
        };

        let (app, _) = update(
            app,
            Msg::RunsLoaded(vec![run_card(1, "GH-1", crate::runs::RunStatus::Running)]),
        );

        assert_eq!(app.view_focus, Some(focus));
    }

    #[test]
    fn runs_failed_sets_status_line() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::RunsFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert!(cmds.is_empty());
    }

    #[test]
    fn run_detail_failed_sets_status_line() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::RunDetailFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert!(cmds.is_empty());
    }

    fn run_detail(id: i64) -> RunDetail {
        RunDetail {
            id,
            ticket: "PROJ-1".to_string(),
            lane: "backend".to_string(),
            kind: "lane".to_string(),
            status: crate::runs::RunStatus::Running,
            worktree: "/tmp/wt".to_string(),
            branch: None,
            pid: None,
            session_id: None,
            cost_usd: None,
            num_turns: None,
            pr_url: None,
            blocker: None,
            started_at: "2020-01-01T00:00:00.000Z".to_string(),
            ended_at: None,
            events: vec![],
            checklist: None,
            tool_counts: vec![],
            model_usage: None,
            agent_usage: vec![],
            mem_current_bytes: None,
            mem_peak_bytes: None,
            chat: None,
        }
    }

    #[test]
    fn run_detail_loaded_sets_detail() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::RunDetailLoaded(Box::new(run_detail(1))));
        assert_eq!(app.run_detail, Some(run_detail(1)));
        assert!(cmds.is_empty());
    }

    #[test]
    fn run_detail_failed_with_nothing_loaded_yet_closes_the_overlay() {
        let app = App {
            show_run_detail: true,
            run_detail: None,
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::RunDetailFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert!(!app.show_run_detail);
        assert!(cmds.is_empty());
    }

    #[test]
    fn run_detail_failed_after_a_successful_load_leaves_the_overlay_open() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail(1)),
            ..App::new()
        };
        let (app, cmds) = update(app, Msg::RunDetailFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert!(app.show_run_detail);
        assert_eq!(app.run_detail, Some(run_detail(1)));
        assert!(cmds.is_empty());
    }

    #[test]
    fn runs_reaped_zero_is_a_noop() {
        let app = App::new();
        let (app, cmds) = update(app, Msg::RunsReaped(0));
        assert_eq!(app.status_line, "");
        assert!(cmds.is_empty());
    }

    #[test]
    fn runs_reaped_nonzero_sets_status_line() {
        let app = App::new();
        let (app, _) = update(app, Msg::RunsReaped(2));
        assert_eq!(app.status_line, "Reaped 2 dead run(s)");
    }

    #[test]
    fn h_and_l_move_between_run_columns_and_clamp() {
        let app = runs_app(
            vec![run_card(1, "PROJ-1", crate::runs::RunStatus::Running)],
            1,
            0,
        );
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.runs_selected_col, 2);
        let (app, _) = update(app, Msg::Left);
        assert_eq!(app.runs_selected_col, 1);
    }

    #[test]
    fn l_clamps_at_the_last_run_column() {
        let app = runs_app(vec![], RUN_COLUMNS.len() - 1, 0);
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.runs_selected_col, RUN_COLUMNS.len() - 1);
    }

    #[test]
    fn h_clamps_at_the_first_run_column() {
        let app = runs_app(vec![], 0, 0);
        let (app, _) = update(app, Msg::Left);
        assert_eq!(app.runs_selected_col, 0);
    }

    #[test]
    fn moving_columns_clamps_row_into_the_new_columns_bounds() {
        let app = runs_app(
            vec![
                run_card(1, "PROJ-1", crate::runs::RunStatus::Running),
                run_card(2, "PROJ-2", crate::runs::RunStatus::Running),
            ],
            1,
            1,
        );
        // Column 2 (Blocked) is empty; moving into it must clamp the row.
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.runs_selected_col, 2);
        assert_eq!(app.runs_selected_row, 0);
    }

    #[test]
    fn j_and_k_move_the_row_within_a_run_column_and_clamp() {
        let app = runs_app(
            vec![
                run_card(1, "PROJ-1", crate::runs::RunStatus::Running),
                run_card(2, "PROJ-2", crate::runs::RunStatus::Running),
            ],
            1,
            0,
        );
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.runs_selected_row, 1);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.runs_selected_row, 1);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.runs_selected_row, 0);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.runs_selected_row, 0);
    }

    #[test]
    fn j_and_k_are_noops_on_an_empty_run_column() {
        let app = runs_app(vec![], 0, 0);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.runs_selected_row, 0);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.runs_selected_row, 0);
    }

    #[test]
    fn enter_on_runs_screen_opens_detail_and_emits_load_run_detail() {
        let app = runs_app(
            vec![run_card(7, "PROJ-7", crate::runs::RunStatus::Running)],
            1,
            0,
        );
        let (app, cmds) = update(app, Msg::Enter);
        assert!(app.show_run_detail);
        assert_eq!(app.run_detail, None);
        assert_eq!(app.run_detail_scroll, 0);
        assert_eq!(cmds, vec![Cmd::LoadRunDetail { run_id: 7 }]);
    }

    #[test]
    fn enter_on_empty_run_column_is_a_noop() {
        let app = runs_app(vec![], 0, 0);
        let (app, cmds) = update(app, Msg::Enter);
        assert!(!app.show_run_detail);
        assert!(cmds.is_empty());
    }

    #[test]
    fn back_closes_the_detail_window_without_quitting() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail(1)),
            ..runs_app(
                vec![run_card(1, "PROJ-1", crate::runs::RunStatus::Running)],
                1,
                0,
            )
        };
        let (app, _) = update(app, Msg::Back);
        assert!(!app.show_run_detail);
        assert_eq!(app.run_detail, None);
        assert!(!app.quit);
    }

    #[test]
    fn back_with_no_detail_open_quits() {
        let app = runs_app(vec![], 0, 0);
        let (app, _) = update(app, Msg::Back);
        assert!(app.quit);
    }

    #[test]
    fn j_and_k_scroll_the_detail_window_when_open() {
        let app = App {
            show_run_detail: true,
            run_detail_scroll: 2,
            ..runs_app(vec![], 0, 0)
        };
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.run_detail_scroll, 3);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.run_detail_scroll, 2);
    }

    #[test]
    fn refresh_on_runs_screen_emits_load_runs() {
        let app = runs_app(vec![], 0, 0);
        let (app, cmds) = update(app, Msg::Refresh);
        assert_eq!(app.status_line, "Refreshing...");
        assert_eq!(cmds, vec![Cmd::LoadRuns]);
    }

    #[test]
    fn refresh_on_runs_screen_with_detail_open_also_reloads_detail() {
        let app = App {
            show_run_detail: true,
            ..runs_app(
                vec![run_card(4, "PROJ-4", crate::runs::RunStatus::Running)],
                1,
                0,
            )
        };
        let (_app, cmds) = update(app, Msg::Refresh);
        assert_eq!(cmds, vec![Cmd::LoadRuns, Cmd::LoadRunDetail { run_id: 4 }]);
    }

    // --- audit_indicator ---

    #[test]
    fn audit_indicator_running_and_awaiting_is_waiting() {
        assert_eq!(
            audit_indicator(true, Some((RunStatus::Running, true))),
            Some(AuditIndicator::Waiting)
        );
        // Session existence is irrelevant once there's a running run: the
        // run itself is the signal.
        assert_eq!(
            audit_indicator(false, Some((RunStatus::Running, true))),
            Some(AuditIndicator::Waiting)
        );
    }

    #[test]
    fn audit_indicator_running_not_awaiting_is_running() {
        assert_eq!(
            audit_indicator(true, Some((RunStatus::Running, false))),
            Some(AuditIndicator::Running)
        );
        assert_eq!(
            audit_indicator(false, Some((RunStatus::Running, false))),
            Some(AuditIndicator::Running)
        );
    }

    #[test]
    fn audit_indicator_session_with_no_run_is_starting() {
        assert_eq!(audit_indicator(true, None), Some(AuditIndicator::Starting));
    }

    #[test]
    fn audit_indicator_no_session_and_no_run_is_none() {
        assert_eq!(audit_indicator(false, None), None);
    }

    #[test]
    fn audit_indicator_done_with_live_session_is_done() {
        assert_eq!(
            audit_indicator(true, Some((RunStatus::Done, false))),
            Some(AuditIndicator::Done)
        );
    }

    #[test]
    fn audit_indicator_done_without_session_is_none() {
        assert_eq!(audit_indicator(false, Some((RunStatus::Done, false))), None);
    }

    #[test]
    fn audit_indicator_failed_with_live_session_is_failed() {
        assert_eq!(
            audit_indicator(true, Some((RunStatus::Failed, false))),
            Some(AuditIndicator::Failed)
        );
    }

    #[test]
    fn audit_indicator_failed_without_session_is_none() {
        assert_eq!(
            audit_indicator(false, Some((RunStatus::Failed, false))),
            None
        );
    }

    #[test]
    fn audit_indicator_other_statuses_are_none_regardless_of_session() {
        for status in [RunStatus::Queued, RunStatus::Blocked, RunStatus::Review] {
            assert_eq!(audit_indicator(true, Some((status, false))), None);
            assert_eq!(audit_indicator(false, Some((status, false))), None);
        }
    }

    #[test]
    fn audit_indicator_interrupted_with_live_session_is_interrupted() {
        assert_eq!(
            audit_indicator(true, Some((RunStatus::Interrupted, false))),
            Some(AuditIndicator::Interrupted)
        );
    }

    #[test]
    fn audit_indicator_interrupted_without_session_is_none() {
        assert_eq!(
            audit_indicator(false, Some((RunStatus::Interrupted, false))),
            None
        );
    }

    // --- lane_run_indicator ---

    #[test]
    fn lane_run_indicator_running_and_awaiting_is_waiting() {
        assert_eq!(
            lane_run_indicator(true, Some((RunStatus::Running, true, None))),
            Some(RunIndicator::Waiting)
        );
        assert_eq!(
            lane_run_indicator(false, Some((RunStatus::Running, true, None))),
            Some(RunIndicator::Waiting)
        );
    }

    #[test]
    fn lane_run_indicator_hibernated_is_its_own_badge() {
        assert_eq!(
            lane_run_indicator(true, Some((RunStatus::Hibernated, false, None))),
            Some(RunIndicator::Hibernated)
        );
    }

    #[test]
    fn lane_run_indicator_blocked_is_its_own_badge_with_its_age() {
        assert_eq!(
            lane_run_indicator(true, Some((RunStatus::Blocked, false, Some(7200)))),
            Some(RunIndicator::Blocked { age_secs: 7200 })
        );
        assert_eq!(
            lane_run_indicator(false, Some((RunStatus::Blocked, false, None))),
            Some(RunIndicator::Blocked { age_secs: 0 })
        );
    }

    #[test]
    fn lane_run_indicator_running_not_awaiting_is_running() {
        assert_eq!(
            lane_run_indicator(true, Some((RunStatus::Running, false, None))),
            Some(RunIndicator::Running)
        );
        assert_eq!(
            lane_run_indicator(false, Some((RunStatus::Running, false, None))),
            Some(RunIndicator::Running)
        );
    }

    #[test]
    fn lane_run_indicator_queued_is_running() {
        assert_eq!(
            lane_run_indicator(false, Some((RunStatus::Queued, false, None))),
            Some(RunIndicator::Running)
        );
    }

    #[test]
    fn lane_run_indicator_review_and_done_are_done() {
        assert_eq!(
            lane_run_indicator(false, Some((RunStatus::Review, false, None))),
            Some(RunIndicator::Done)
        );
        assert_eq!(
            lane_run_indicator(false, Some((RunStatus::Done, false, None))),
            Some(RunIndicator::Done)
        );
    }

    #[test]
    fn lane_run_indicator_failed_is_failed() {
        assert_eq!(
            lane_run_indicator(false, Some((RunStatus::Failed, false, None))),
            Some(RunIndicator::Failed)
        );
    }

    #[test]
    fn lane_run_indicator_interrupted_is_interrupted() {
        assert_eq!(
            lane_run_indicator(false, Some((RunStatus::Interrupted, false, None))),
            Some(RunIndicator::Interrupted)
        );
    }

    #[test]
    fn lane_run_indicator_pending_with_no_run_is_starting() {
        assert_eq!(lane_run_indicator(true, None), Some(RunIndicator::Starting));
    }

    #[test]
    fn lane_run_indicator_no_pending_and_no_run_is_none() {
        assert_eq!(lane_run_indicator(false, None), None);
    }

    #[test]
    fn lane_run_indicator_prefers_run_row_over_pending() {
        // A run row exists (Done) even though a launch is still marked
        // pending: the row is fresher truth, so the terminal indicator wins
        // rather than Starting.
        assert_eq!(
            lane_run_indicator(true, Some((RunStatus::Done, false, None))),
            Some(RunIndicator::Done)
        );
    }

    // --- bot_watch_indicator ---

    #[test]
    fn bot_watch_indicator_maps_every_status_to_its_badge() {
        let cases = [
            (RunStatus::Running, Some(BotWatchIndicator::Watching)),
            (RunStatus::Review, Some(BotWatchIndicator::Ready)),
            (RunStatus::Done, Some(BotWatchIndicator::Clean)),
            (RunStatus::Failed, Some(BotWatchIndicator::Failed)),
            (RunStatus::Queued, None),
            (RunStatus::Blocked, None),
        ];
        for (status, expected) in cases {
            assert_eq!(
                bot_watch_indicator(Some(status)),
                expected,
                "unexpected indicator for {status:?}"
            );
        }
    }

    #[test]
    fn bot_watch_indicator_with_no_run_is_none() {
        assert_eq!(bot_watch_indicator(None), None);
    }

    // --- auto_review_indicator ---

    fn review_badge(indicator: AutoReviewIndicator, rounds: Option<&str>) -> AutoReviewBadge {
        AutoReviewBadge {
            indicator,
            rounds: rounds.map(str::to_string),
        }
    }

    #[test]
    fn auto_review_indicator_running_with_a_live_loop_is_reviewing() {
        assert_eq!(
            auto_review_indicator(RunStatus::Running, Some("1/3 fix"), true),
            review_badge(AutoReviewIndicator::Reviewing, Some("1/3"))
        );
        assert_eq!(
            auto_review_indicator(RunStatus::Running, None, true),
            review_badge(AutoReviewIndicator::Reviewing, None)
        );
    }

    /// GitHub issue #150: an interactive round's row stays running while
    /// its window's agent is alive, so a running row whose loop died is no
    /// longer being reviewed.
    #[test]
    fn auto_review_indicator_running_with_a_dead_loop_needs_you() {
        assert_eq!(
            auto_review_indicator(RunStatus::Running, None, false),
            review_badge(AutoReviewIndicator::NeedsYou, None)
        );
    }

    #[test]
    fn auto_review_indicator_clean_round_is_clean() {
        assert_eq!(
            auto_review_indicator(RunStatus::Done, Some("1/3 clean"), false),
            review_badge(AutoReviewIndicator::Clean, Some("1/3"))
        );
    }

    #[test]
    fn auto_review_indicator_clean_wins_even_while_the_loop_is_alive() {
        assert_eq!(
            auto_review_indicator(RunStatus::Done, Some("2/3 clean"), true),
            review_badge(AutoReviewIndicator::Clean, Some("2/3"))
        );
    }

    #[test]
    fn auto_review_indicator_capped_needs_you() {
        assert_eq!(
            auto_review_indicator(RunStatus::Review, Some("3/3 capped"), true),
            review_badge(AutoReviewIndicator::NeedsYou, Some("3/3"))
        );
    }

    #[test]
    fn auto_review_indicator_fix_failed_needs_you() {
        assert_eq!(
            auto_review_indicator(RunStatus::Done, Some("1/3 fix-failed"), true),
            review_badge(AutoReviewIndicator::NeedsYou, Some("1/3"))
        );
    }

    #[test]
    fn auto_review_indicator_fix_with_a_live_loop_is_reviewing() {
        assert_eq!(
            auto_review_indicator(RunStatus::Done, Some("1/3 fix"), true),
            review_badge(AutoReviewIndicator::Reviewing, Some("1/3"))
        );
    }

    #[test]
    fn auto_review_indicator_fix_with_a_dead_loop_needs_you() {
        assert_eq!(
            auto_review_indicator(RunStatus::Done, Some("1/3 fix"), false),
            review_badge(AutoReviewIndicator::NeedsYou, Some("1/3"))
        );
    }

    #[test]
    fn auto_review_indicator_no_event_with_a_live_loop_is_reviewing() {
        assert_eq!(
            auto_review_indicator(RunStatus::Done, None, true),
            review_badge(AutoReviewIndicator::Reviewing, None)
        );
    }

    #[test]
    fn auto_review_indicator_no_event_with_a_dead_loop_needs_you() {
        for status in [RunStatus::Done, RunStatus::Failed, RunStatus::Interrupted] {
            assert_eq!(
                auto_review_indicator(status, None, false),
                review_badge(AutoReviewIndicator::NeedsYou, None),
                "unexpected badge for {status:?}"
            );
        }
    }

    // --- Msg::BotsAction precedence ---

    #[test]
    fn bots_action_with_no_selected_ticket_is_a_noop() {
        let app = board_with(vec![], 0);
        let (_app, cmds) = update(app, Msg::BotsAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn bots_action_with_live_cleanup_session_attaches() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.cleanup_status.insert(
            "PROJ-1".to_string(),
            audit_entry(AuditIndicator::Running, true),
        );
        // A `Ready` watcher must not win over a live cleanup session.
        app.bot_watch_status
            .insert("PROJ-1".to_string(), BotWatchIndicator::Ready);
        let (_app, cmds) = update(app, Msg::BotsAction);
        assert_eq!(
            cmds,
            vec![Cmd::AttachSession {
                session_name: "tm-proj-proj-1".to_string()
            }]
        );
    }

    /// Issue #2 phase 5: `s` attaches to the selected ticket's session
    /// unconditionally — it is the whole ticket's session, not any one
    /// action's, so there is nothing to launch and no liveness to consult.
    #[test]
    fn session_action_attaches_to_the_selected_tickets_session() {
        let app = board_with(vec![ticket("PROJ-1")], 0);

        let (_app, cmds) = update(app, Msg::SessionAction);

        assert_eq!(
            cmds,
            vec![Cmd::AttachSession {
                session_name: "tm-proj-proj-1".to_string()
            }]
        );
    }

    /// No audit/cleanup status is consulted: a ticket whose session holds
    /// only a `work` window (or only a `shell`) is still attachable, and a
    /// session that does not exist reports its own failure from `tmux
    /// attach-session` rather than needing a board-side liveness map.
    #[test]
    fn session_action_does_not_depend_on_any_action_badge() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.audit_status.clear();
        app.cleanup_status.clear();

        let (_app, cmds) = update(app, Msg::SessionAction);

        assert_eq!(cmds.len(), 1);
    }

    #[test]
    fn session_action_is_a_no_op_with_no_ticket_selected() {
        let app = App::new();

        let (_app, cmds) = update(app, Msg::SessionAction);

        assert!(cmds.is_empty());
    }

    /// GitHub issue #14: `m` opens the selected ticket's session with the
    /// operator's configured manual layout. The `update` layer only names the
    /// ticket; layout, gating, and attach live behind
    /// [`Cmd::EnsureManualSession`].
    #[test]
    fn manual_session_action_targets_the_selected_ticket() {
        let app = board_with(vec![ticket("PROJ-1")], 0);

        let (_app, cmds) = update(app, Msg::ManualSessionAction);

        assert_eq!(
            cmds,
            vec![Cmd::EnsureManualSession {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn manual_session_action_is_a_no_op_with_no_ticket_selected() {
        let app = App::new();

        let (_app, cmds) = update(app, Msg::ManualSessionAction);

        assert!(cmds.is_empty());
    }

    #[test]
    fn session_attach_result_reports_on_the_status_line() {
        let app = App::new();

        let (app, cmds) = update(app, Msg::SessionAttachResult("detached from x".to_string()));

        assert!(cmds.is_empty());
        assert_eq!(app.status_line, "detached from x");
    }

    #[test]
    fn bots_action_with_ready_watcher_and_no_session_launches_cleanup() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.bot_watch_status
            .insert("PROJ-1".to_string(), BotWatchIndicator::Ready);
        let (_app, cmds) = update(app, Msg::BotsAction);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchCleanup {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn bots_action_with_running_watcher_only_reports_status() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.bot_watch_status
            .insert("PROJ-1".to_string(), BotWatchIndicator::Watching);
        let (app, cmds) = update(app, Msg::BotsAction);
        assert!(cmds.is_empty());
        assert_eq!(
            app.status_line,
            "watching PR for PROJ-1 -- bots not done yet"
        );
        assert!(app.pending_bot_watch_launches.is_empty());
    }

    #[test]
    fn bots_action_with_no_watcher_arms_one_and_marks_pending() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::BotsAction);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchBotWatch {
                key: "PROJ-1".to_string()
            }]
        );
        assert!(app.pending_bot_watch_launches.contains("PROJ-1"));
    }

    #[test]
    fn bots_action_with_terminal_watcher_rearms() {
        for indicator in [BotWatchIndicator::Clean, BotWatchIndicator::Failed] {
            let mut app = board_with(vec![ticket("PROJ-1")], 0);
            app.bot_watch_status.insert("PROJ-1".to_string(), indicator);
            let (_app, cmds) = update(app, Msg::BotsAction);
            assert_eq!(
                cmds,
                vec![Cmd::LaunchBotWatch {
                    key: "PROJ-1".to_string()
                }],
                "{indicator:?} should re-arm a watcher"
            );
        }
    }

    #[test]
    fn bots_action_with_a_pending_launch_reports_instead_of_relaunching() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.pending_bot_watch_launches.insert("PROJ-1".to_string());
        let (app, cmds) = update(app, Msg::BotsAction);
        assert!(cmds.is_empty());
        assert_eq!(app.status_line, "arming PR watcher for PROJ-1");
    }

    #[test]
    fn bots_action_with_cleanup_entry_but_no_live_session_falls_through() {
        // `Done`/`Failed` with `window_live: false` never reaches the map (see
        // `audit_indicator`), but `Running` without a live session can -- and
        // must not attach to something that isn't there.
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.cleanup_status.insert(
            "PROJ-1".to_string(),
            audit_entry(AuditIndicator::Running, false),
        );
        app.bot_watch_status
            .insert("PROJ-1".to_string(), BotWatchIndicator::Ready);
        let (_app, cmds) = update(app, Msg::BotsAction);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchCleanup {
                key: "PROJ-1".to_string()
            }]
        );
    }

    // --- Msg::BotsActionResult / Msg::BotWatchLaunchResult ---

    #[test]
    fn bots_action_result_sets_status_line() {
        let app = App::new();
        let (app, cmds) = update(
            app,
            Msg::BotsActionResult("launched bugbot cleanup for PROJ-1".to_string()),
        );
        assert_eq!(app.status_line, "launched bugbot cleanup for PROJ-1");
        assert!(cmds.is_empty());
    }

    #[test]
    fn bot_watch_launch_result_ok_removes_pending_and_sets_message() {
        let mut app = App::new();
        app.pending_bot_watch_launches.insert("PROJ-1".to_string());
        let (app, cmds) = update(
            app,
            Msg::BotWatchLaunchResult {
                key: "PROJ-1".to_string(),
                result: Ok(()),
            },
        );
        assert!(app.pending_bot_watch_launches.is_empty());
        assert_eq!(app.status_line, "watching PR for PROJ-1");
        assert!(cmds.is_empty());
    }

    #[test]
    fn bot_watch_launch_result_err_removes_pending_and_sets_message() {
        let mut app = App::new();
        app.pending_bot_watch_launches.insert("PROJ-1".to_string());
        let (app, cmds) = update(
            app,
            Msg::BotWatchLaunchResult {
                key: "PROJ-1".to_string(),
                result: Err("no open pull request found for PROJ-1".to_string()),
            },
        );
        assert!(app.pending_bot_watch_launches.is_empty());
        assert_eq!(
            app.status_line,
            "PR watch failed for PROJ-1: no open pull request found for PROJ-1"
        );
        assert!(cmds.is_empty());
    }

    // --- Msg::BotWatchStatusLoaded / Msg::AutoReviewStatusLoaded / Msg::CleanupStatusLoaded ---

    #[test]
    fn bot_watch_status_loaded_replaces_bot_watch_status() {
        let app = App::new();
        let mut status = HashMap::new();
        status.insert("PROJ-1".to_string(), BotWatchIndicator::Ready);
        let (app, cmds) = update(app, Msg::BotWatchStatusLoaded(status.clone()));
        assert_eq!(app.bot_watch_status, status);
        assert!(cmds.is_empty());
    }

    #[test]
    fn auto_review_status_loaded_replaces_auto_review_status() {
        let mut app = App::new();
        app.auto_review_status.insert(
            "PROJ-9".to_string(),
            AutoReviewBadge {
                indicator: AutoReviewIndicator::Clean,
                rounds: None,
            },
        );
        let mut status = HashMap::new();
        status.insert(
            "PROJ-1".to_string(),
            AutoReviewBadge {
                indicator: AutoReviewIndicator::NeedsYou,
                rounds: Some("3/3".to_string()),
            },
        );
        let (app, cmds) = update(app, Msg::AutoReviewStatusLoaded(status.clone()));
        assert_eq!(app.auto_review_status, status);
        assert!(cmds.is_empty());
    }

    #[test]
    fn cleanup_status_loaded_replaces_cleanup_status() {
        let app = App::new();
        let mut status = HashMap::new();
        status.insert(
            "PROJ-1".to_string(),
            audit_entry(AuditIndicator::Running, true),
        );
        let (app, cmds) = update(app, Msg::CleanupStatusLoaded(status.clone()));
        assert_eq!(app.cleanup_status, status);
        assert!(cmds.is_empty());
    }

    // --- Msg::AuditAction / Msg::AuditStatusLoaded / Msg::AuditActionResult ---

    fn audit_entry(indicator: AuditIndicator, window_live: bool) -> AuditStatusEntry {
        AuditStatusEntry {
            indicator,
            window_live,
        }
    }

    #[test]
    fn audit_action_with_no_selected_ticket_is_a_noop() {
        let app = board_with(vec![], 0);
        let (_app, cmds) = update(app, Msg::AuditAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn audit_action_with_no_status_entry_launches() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (_app, cmds) = update(app, Msg::AuditAction);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchAudit {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn audit_action_with_live_session_attaches() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.audit_status.insert(
            "PROJ-1".to_string(),
            audit_entry(AuditIndicator::Running, true),
        );
        let (_app, cmds) = update(app, Msg::AuditAction);
        assert_eq!(
            cmds,
            vec![Cmd::AttachSession {
                session_name: "tm-proj-proj-1".to_string()
            }]
        );
    }

    #[test]
    fn audit_action_with_terminal_status_but_no_session_launches() {
        // Running/Waiting/Done/Failed with `window_live: false` must still
        // launch, not attach: there's nothing live to attach to.
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.audit_status.insert(
            "PROJ-1".to_string(),
            audit_entry(AuditIndicator::Done, false),
        );
        let (_app, cmds) = update(app, Msg::AuditAction);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchAudit {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn audit_status_loaded_replaces_audit_status() {
        let app = App::new();
        let mut status = HashMap::new();
        status.insert(
            "PROJ-1".to_string(),
            audit_entry(AuditIndicator::Starting, true),
        );
        let (app, cmds) = update(app, Msg::AuditStatusLoaded(status.clone()));
        assert_eq!(app.audit_status, status);
        assert!(cmds.is_empty());
    }

    #[test]
    fn audit_action_result_sets_status_line() {
        let app = App::new();
        let (app, cmds) = update(
            app,
            Msg::AuditActionResult("launched audit for PROJ-1 -- press a to attach".to_string()),
        );
        assert_eq!(
            app.status_line,
            "launched audit for PROJ-1 -- press a to attach"
        );
        assert!(cmds.is_empty());
    }

    // --- Msg::WalkthroughAction (GitHub issue #210) ---

    #[test]
    fn walkthrough_action_with_no_selected_ticket_is_a_noop() {
        let app = board_with(vec![], 0);
        let (_app, cmds) = update(app, Msg::WalkthroughAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn walkthrough_action_launches_for_the_selected_ticket() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (_app, cmds) = update(app, Msg::WalkthroughAction);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchWalkthrough {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn walkthrough_action_result_sets_status_line() {
        let (app, cmds) = update(
            App::new(),
            Msg::WalkthroughActionResult("no lane run for PROJ-1 -- press w first".to_string()),
        );
        assert_eq!(app.status_line, "no lane run for PROJ-1 -- press w first");
        assert!(cmds.is_empty());
    }

    // --- Msg::CreateAction (GitHub issue #15) ---

    #[test]
    fn create_action_emits_launch_create_with_no_ticket_selected() {
        // Keyless: unlike every other board action, creating a ticket needs
        // no selection -- an empty board must still be able to launch.
        let app = board_with(vec![], 0);
        let (_app, cmds) = update(app, Msg::CreateAction);
        assert_eq!(cmds, vec![Cmd::LaunchCreate]);
    }

    #[test]
    fn create_action_emits_launch_create_regardless_of_selection() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (_app, cmds) = update(app, Msg::CreateAction);
        assert_eq!(cmds, vec![Cmd::LaunchCreate]);
    }

    #[test]
    fn create_action_result_sets_status_line() {
        let app = App::new();
        let (app, cmds) = update(
            app,
            Msg::CreateActionResult("detached from tm-proj-create".to_string()),
        );
        assert_eq!(app.status_line, "detached from tm-proj-create");
        assert!(cmds.is_empty());
    }

    // --- Msg::ViewRunAction ---

    #[test]
    fn view_run_action_with_no_selected_ticket_is_a_noop() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::ViewRunAction);
        assert!(!app.show_run_detail);
        assert!(cmds.is_empty());
    }

    #[test]
    fn view_run_action_opens_overlay_and_emits_load_ticket_run_detail() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::ViewRunAction);
        assert!(app.show_run_detail);
        assert_eq!(app.run_detail, None);
        assert_eq!(app.run_detail_scroll, 0);
        assert_eq!(
            cmds,
            vec![Cmd::LoadTicketRunDetail {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn view_run_action_off_the_board_screen_is_a_noop() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::ViewRunAction);
        assert!(!app.show_run_detail);
        assert!(cmds.is_empty());
    }

    // --- Msg::ViewLogsAction / Msg::LogsActionResult ---

    #[test]
    fn view_logs_action_with_no_selected_ticket_is_a_noop() {
        let app = board_with(vec![], 0);
        let (_app, cmds) = update(app, Msg::ViewLogsAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn view_logs_action_emits_view_logs_for_the_selected_ticket() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (_app, cmds) = update(app, Msg::ViewLogsAction);
        assert_eq!(
            cmds,
            vec![Cmd::ViewLogs {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn view_logs_action_off_the_board_screen_is_a_noop() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (_app, cmds) = update(app, Msg::ViewLogsAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn logs_action_result_sets_status_line() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::LogsActionResult("no log for PROJ-1".to_string()));
        assert_eq!(app.status_line, "no log for PROJ-1");
        assert!(cmds.is_empty());
    }

    // --- Msg::ViewDiffAction / Msg::DiffActionResult ---

    #[test]
    fn view_diff_action_with_no_selected_ticket_is_a_noop() {
        let app = board_with(vec![], 0);
        let (_app, cmds) = update(app, Msg::ViewDiffAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn view_diff_action_off_the_board_screen_is_a_noop() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (_app, cmds) = update(app, Msg::ViewDiffAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn view_diff_action_with_no_lane_run_sets_status_message_and_no_launch() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::ViewDiffAction);
        assert_eq!(app.status_line, "no lane run for PROJ-1 -- press w first");
        assert!(cmds.is_empty());
    }

    #[test]
    fn view_diff_action_with_starting_lane_run_sets_status_message_and_no_launch() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.lane_run_status
            .insert("PROJ-1".to_string(), RunIndicator::Starting);
        let (app, cmds) = update(app, Msg::ViewDiffAction);
        assert_eq!(app.status_line, "lane run for PROJ-1 is still starting");
        assert!(cmds.is_empty());
    }

    #[test]
    fn view_diff_action_with_a_lane_run_emits_view_diff() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.lane_run_status
            .insert("PROJ-1".to_string(), RunIndicator::Done);
        let (_app, cmds) = update(app, Msg::ViewDiffAction);
        assert_eq!(
            cmds,
            vec![Cmd::ViewDiff {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn diff_action_result_sets_status_line() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(
            app,
            Msg::DiffActionResult("reviewed PROJ-1 in vdiff".to_string()),
        );
        assert_eq!(app.status_line, "reviewed PROJ-1 in vdiff");
        assert!(cmds.is_empty());
    }

    // --- Msg::ReviewFixAction / Msg::ReviewFixLaunchResult ---

    #[test]
    fn review_fix_action_with_no_selected_ticket_is_a_noop() {
        let app = board_with(vec![], 0);
        let (_app, cmds) = update(app, Msg::ReviewFixAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn review_fix_action_off_the_board_screen_is_a_noop() {
        let app = App {
            screen: Screen::Detail,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (_app, cmds) = update(app, Msg::ReviewFixAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn review_fix_action_with_no_lane_run_sets_status_message_and_no_launch() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::ReviewFixAction);
        assert_eq!(app.status_line, "no lane run for PROJ-1 -- press w first");
        assert!(cmds.is_empty());
    }

    #[test]
    fn review_fix_action_with_a_lane_run_emits_launch_review_fix() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.lane_run_status
            .insert("PROJ-1".to_string(), RunIndicator::Done);
        let (app, cmds) = update(app, Msg::ReviewFixAction);
        assert_eq!(app.status_line, "dispatching fix pass for PROJ-1");
        assert_eq!(
            cmds,
            vec![Cmd::LaunchReviewFix {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn review_fix_action_with_a_starting_lane_run_still_launches() {
        // Unlike `Msg::ViewDiffAction`, `Starting` doesn't block `F`: it's a
        // watched-child launch, so it's fine to queue it before the lane
        // run's own preflight finishes -- `tm review fix` fails fast with
        // its own stderr if the worktree still doesn't exist by the time it
        // runs.
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.lane_run_status
            .insert("PROJ-1".to_string(), RunIndicator::Starting);
        let (_app, cmds) = update(app, Msg::ReviewFixAction);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchReviewFix {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn review_fix_launch_result_ok_sets_status_line() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(
            app,
            Msg::ReviewFixLaunchResult {
                key: "PROJ-1".to_string(),
                result: Ok(()),
            },
        );
        assert_eq!(app.status_line, "fix pass dispatched for PROJ-1");
        assert!(cmds.is_empty());
    }

    #[test]
    fn review_fix_launch_result_err_sets_status_line_with_stderr() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(
            app,
            Msg::ReviewFixLaunchResult {
                key: "PROJ-1".to_string(),
                result: Err("no comments captured".to_string()),
            },
        );
        assert_eq!(
            app.status_line,
            "fix pass for PROJ-1 failed: no comments captured"
        );
        assert!(cmds.is_empty());
    }

    // --- Msg::Tick on Screen::Board ---

    #[test]
    fn tick_on_board_is_a_noop_before_the_8th_tick() {
        let mut app = board_with(vec![], 0);
        let mut cmds = Vec::new();
        for _ in 0..7 {
            let (next_app, next_cmds) = update(app, Msg::Tick);
            app = next_app;
            cmds = next_cmds;
        }
        assert!(cmds.is_empty());
        assert_eq!(app.watch_tick, 7);
    }

    #[test]
    fn tick_on_board_emits_load_audit_status_every_8th_tick() {
        let mut app = board_with(vec![], 0);
        let mut cmds = Vec::new();
        for _ in 0..8 {
            let (next_app, next_cmds) = update(app, Msg::Tick);
            app = next_app;
            cmds = next_cmds;
        }
        assert_eq!(
            cmds,
            vec![
                Cmd::ReapRuns,
                Cmd::LoadAuditStatus,
                Cmd::LoadLaneRunStatus,
                Cmd::LoadBotWatchStatus,
                Cmd::LoadCleanupStatus,
                Cmd::LoadAutoReviewStatus,
            ]
        );
    }

    #[test]
    fn tick_on_board_loads_ticket_run_detail_every_2nd_tick_while_open() {
        let mut app = App {
            show_run_detail: true,
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (next_app, cmds) = update(app, Msg::Tick);
        app = next_app;
        assert!(cmds.is_empty());

        let (app, cmds) = update(app, Msg::Tick);
        assert_eq!(app.watch_tick, 2);
        assert_eq!(
            cmds,
            vec![Cmd::LoadTicketRunDetail {
                key: "PROJ-1".to_string()
            }]
        );
    }

    #[test]
    fn tick_on_board_does_not_load_run_detail_when_overlay_is_closed() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, _) = update(app, Msg::Tick);
        let (_app, cmds) = update(app, Msg::Tick);
        assert!(cmds.is_empty());
    }

    // --- lane_names / with_lane_names ---

    #[test]
    fn with_lane_names_sets_lane_names() {
        let app = App::new().with_lane_names(vec!["backend".to_string(), "frontend".to_string()]);
        assert_eq!(app.lane_names, vec!["backend", "frontend"]);
    }

    #[test]
    fn app_defaults_to_no_lane_names() {
        assert!(App::new().lane_names.is_empty());
    }

    #[test]
    fn with_hidden_lane_count_sets_hidden_lane_count() {
        let app = App::new().with_hidden_lane_count(3);
        assert_eq!(app.hidden_lane_count, 3);
    }

    #[test]
    fn app_defaults_to_zero_hidden_lane_count() {
        assert_eq!(App::new().hidden_lane_count, 0);
    }

    // --- Msg::LaneRunAction / Msg::LanePicker* / Msg::LaneRunLaunchResult / Msg::LaneRunStatusLoaded ---

    // --- Blocked-launch confirmation (GitHub issue #62) ---

    fn blocked_ticket(key: &str, blockers: &[&str]) -> TicketSummary {
        TicketSummary {
            readiness: Readiness::Blocked {
                blocker_keys: blockers.iter().map(|b| b.to_string()).collect(),
                via_epic: None,
            },
            ..ticket(key)
        }
    }

    #[test]
    fn lane_run_action_on_a_blocked_ticket_asks_first_naming_the_blockers() {
        let app = board_with(vec![blocked_ticket("PROJ-1", &["PROJ-8", "PROJ-9"])], 0)
            .with_lane_names(vec!["backend".to_string()]);
        let (app, cmds) = update(app, Msg::LaneRunAction);
        assert!(cmds.is_empty(), "nothing launches before confirming");
        assert_eq!(
            app.lane_confirm,
            Some(LaneConfirm {
                key: "PROJ-1".to_string(),
                blocker_keys: vec!["PROJ-8".to_string(), "PROJ-9".to_string()],
            })
        );
        assert!(app.pending_lane_launches.is_empty());
    }

    #[test]
    fn confirming_a_blocked_launch_launches_it() {
        let app = board_with(vec![blocked_ticket("PROJ-1", &["PROJ-8"])], 0)
            .with_lane_names(vec!["backend".to_string()]);
        let (app, _) = update(app, Msg::LaneRunAction);
        let (app, cmds) = update(app, Msg::ConfirmAccept);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchLaneRun {
                lane: "backend".to_string(),
                key: "PROJ-1".to_string(),
            }]
        );
        assert!(app.lane_confirm.is_none());
        assert!(app.pending_lane_launches.contains("PROJ-1"));
    }

    #[test]
    fn confirming_a_blocked_launch_with_several_lanes_opens_the_picker() {
        let app = board_with(vec![blocked_ticket("PROJ-1", &["PROJ-8"])], 0)
            .with_lane_names(vec!["backend".to_string(), "frontend".to_string()]);
        let (app, _) = update(app, Msg::LaneRunAction);
        let (app, cmds) = update(app, Msg::ConfirmAccept);
        assert!(cmds.is_empty());
        assert!(app.show_lane_picker);
        assert!(app.lane_confirm.is_none());
    }

    #[test]
    fn declining_a_blocked_launch_launches_nothing() {
        let app = board_with(vec![blocked_ticket("PROJ-1", &["PROJ-8"])], 0)
            .with_lane_names(vec!["backend".to_string()]);
        let (app, _) = update(app, Msg::LaneRunAction);
        let (app, cmds) = update(app, Msg::ConfirmCancel);
        assert!(cmds.is_empty());
        assert!(app.lane_confirm.is_none());
        assert!(app.pending_lane_launches.is_empty());
        assert!(app.status_line.contains("PROJ-1"), "{}", app.status_line);
    }

    #[test]
    fn ready_and_stackable_tickets_launch_without_a_prompt() {
        for readiness in [
            Readiness::Ready,
            Readiness::Stackable {
                blocker_key: "PROJ-8".to_string(),
            },
        ] {
            let ticket = TicketSummary {
                readiness: readiness.clone(),
                ..ticket("PROJ-1")
            };
            let app = board_with(vec![ticket], 0).with_lane_names(vec!["backend".to_string()]);
            let (app, cmds) = update(app, Msg::LaneRunAction);
            assert!(app.lane_confirm.is_none(), "{readiness:?}");
            assert_eq!(cmds.len(), 1, "{readiness:?} should launch directly");
        }
    }

    #[test]
    fn mark_audited_action_asks_before_recording_anything() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::MarkAuditedAction);
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(app.audit_mark_confirm.as_deref(), Some("PROJ-1"));
        assert!(app.confirm_open());
    }

    #[test]
    fn confirming_mark_audited_records_a_ready_verdict_and_starts_no_session() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, _) = update(app, Msg::MarkAuditedAction);
        let (app, cmds) = update(app, Msg::ConfirmAccept);
        assert_eq!(
            cmds,
            vec![Cmd::RecordAudit {
                key: "PROJ-1".to_string()
            }]
        );
        assert!(app.audit_mark_confirm.is_none());
    }

    #[test]
    fn cancelling_mark_audited_records_nothing() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, _) = update(app, Msg::MarkAuditedAction);
        let (app, cmds) = update(app, Msg::ConfirmCancel);
        assert!(cmds.is_empty(), "{cmds:?}");
        assert!(app.audit_mark_confirm.is_none());
        assert_eq!(app.status_line, "mark audited for PROJ-1 cancelled");
    }

    #[test]
    fn mark_audited_action_with_no_selected_ticket_is_a_noop() {
        let app = board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::MarkAuditedAction);
        assert!(cmds.is_empty());
        assert!(app.audit_mark_confirm.is_none());
    }

    #[test]
    fn audit_marked_reports_it_and_refreshes_the_board() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(
            app,
            Msg::AuditMarked {
                key: "PROJ-1".to_string(),
            },
        );
        assert_eq!(app.status_line, "Recorded audit for PROJ-1: ready");
        assert!(
            matches!(cmds.as_slice(), [Cmd::FetchTickets { .. }]),
            "{cmds:?}"
        );
    }

    #[test]
    fn audit_mark_failed_reports_the_error() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::AuditMarkFailed("disk full".to_string()));
        assert!(cmds.is_empty());
        assert_eq!(app.status_line, "disk full");
    }

    #[test]
    fn lane_run_action_is_inert_while_a_lane_confirmation_is_open() {
        let app = board_with(vec![blocked_ticket("PROJ-1", &["PROJ-8"])], 0)
            .with_lane_names(vec!["backend".to_string()]);
        let (app, _) = update(app, Msg::LaneRunAction);
        let (app, cmds) = update(app, Msg::LaneRunAction);
        assert!(cmds.is_empty());
        assert!(app.lane_confirm.is_some());
    }

    #[test]
    fn lane_run_action_with_no_selected_ticket_is_a_noop() {
        let app = board_with(vec![], 0).with_lane_names(vec!["backend".to_string()]);
        let (_app, cmds) = update(app, Msg::LaneRunAction);
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_action_with_zero_lanes_sets_status_message() {
        let app = board_with(vec![ticket("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::LaneRunAction);
        assert_eq!(app.status_line, "no lanes configured");
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_action_with_zero_lanes_and_hidden_lanes_notes_the_backend_mismatch() {
        // GitHub issue #5 phase 2: when every configured lane was filtered
        // out for a backend mismatch, the status line should say so rather
        // than claim nothing is configured at all.
        let app = board_with(vec![ticket("PROJ-1")], 0).with_hidden_lane_count(2);
        let (app, cmds) = update(app, Msg::LaneRunAction);
        assert_eq!(
            app.status_line,
            "no compatible lanes (2 hidden: backend mismatch)"
        );
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_action_with_one_lane_launches_directly_and_marks_pending() {
        let app =
            board_with(vec![ticket("PROJ-1")], 0).with_lane_names(vec!["backend".to_string()]);
        let (app, cmds) = update(app, Msg::LaneRunAction);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchLaneRun {
                lane: "backend".to_string(),
                key: "PROJ-1".to_string(),
            }]
        );
        assert!(app.pending_lane_launches.contains("PROJ-1"));
        assert!(!app.show_lane_picker);
    }

    #[test]
    fn lane_run_action_with_multiple_lanes_opens_picker() {
        let app = board_with(vec![ticket("PROJ-1")], 0)
            .with_lane_names(vec!["backend".to_string(), "frontend".to_string()]);
        let (app, cmds) = update(app, Msg::LaneRunAction);
        assert!(app.show_lane_picker);
        assert_eq!(app.lane_picker_selected, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_action_with_pending_launch_sets_message_and_no_picker() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0)
            .with_lane_names(vec!["backend".to_string(), "frontend".to_string()]);
        app.pending_lane_launches.insert("PROJ-1".to_string());
        let (app, cmds) = update(app, Msg::LaneRunAction);
        assert_eq!(app.status_line, "lane run already active for PROJ-1");
        assert!(!app.show_lane_picker);
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_action_with_active_indicator_sets_message_and_no_picker() {
        for indicator in [
            RunIndicator::Starting,
            RunIndicator::Running,
            RunIndicator::Waiting,
        ] {
            let mut app = board_with(vec![ticket("PROJ-1")], 0)
                .with_lane_names(vec!["backend".to_string(), "frontend".to_string()]);
            app.lane_run_status.insert("PROJ-1".to_string(), indicator);
            let (app, cmds) = update(app, Msg::LaneRunAction);
            assert_eq!(app.status_line, "lane run already active for PROJ-1");
            assert!(!app.show_lane_picker);
            assert!(cmds.is_empty());
        }
    }

    #[test]
    fn lane_run_action_with_blocked_indicator_names_the_unblock_command() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0)
            .with_lane_names(vec!["backend".to_string(), "frontend".to_string()]);
        app.lane_run_status
            .insert("PROJ-1".to_string(), RunIndicator::Blocked { age_secs: 60 });
        let (app, cmds) = update(app, Msg::LaneRunAction);
        assert_eq!(
            app.status_line,
            "lane run for PROJ-1 is blocked: answer its escalation, then end the run \
             with `tm runs finish RUN_ID --status failed`"
        );
        assert!(!app.show_lane_picker);
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_action_with_terminal_indicator_relaunches() {
        for indicator in [RunIndicator::Done, RunIndicator::Failed] {
            let mut app =
                board_with(vec![ticket("PROJ-1")], 0).with_lane_names(vec!["backend".to_string()]);
            app.lane_run_status.insert("PROJ-1".to_string(), indicator);
            let (_app, cmds) = update(app, Msg::LaneRunAction);
            assert_eq!(
                cmds,
                vec![Cmd::LaunchLaneRun {
                    lane: "backend".to_string(),
                    key: "PROJ-1".to_string(),
                }]
            );
        }
    }

    #[test]
    fn lane_picker_up_and_down_navigate_and_clamp() {
        let app = App {
            show_lane_picker: true,
            lane_picker_selected: 0,
            lane_names: vec!["backend".to_string(), "frontend".to_string()],
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, _) = update(app, Msg::LanePickerUp);
        assert_eq!(app.lane_picker_selected, 0);
        let (app, _) = update(app, Msg::LanePickerDown);
        assert_eq!(app.lane_picker_selected, 1);
        let (app, _) = update(app, Msg::LanePickerDown);
        assert_eq!(app.lane_picker_selected, 1);
        let (app, _) = update(app, Msg::LanePickerUp);
        assert_eq!(app.lane_picker_selected, 0);
    }

    #[test]
    fn lane_picker_select_launches_chosen_lane_and_closes_picker() {
        let app = App {
            show_lane_picker: true,
            lane_picker_selected: 1,
            lane_names: vec!["backend".to_string(), "frontend".to_string()],
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::LanePickerSelect);
        assert!(!app.show_lane_picker);
        assert_eq!(
            cmds,
            vec![Cmd::LaunchLaneRun {
                lane: "frontend".to_string(),
                key: "PROJ-1".to_string(),
            }]
        );
        assert!(app.pending_lane_launches.contains("PROJ-1"));
    }

    #[test]
    fn lane_picker_select_out_of_range_is_a_noop() {
        let app = App {
            show_lane_picker: true,
            lane_picker_selected: 10,
            lane_names: vec!["backend".to_string()],
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::LanePickerSelect);
        assert!(app.show_lane_picker);
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_picker_close_leaves_state_unchanged() {
        let app = App {
            show_lane_picker: true,
            lane_names: vec!["backend".to_string()],
            ..board_with(vec![ticket("PROJ-1")], 0)
        };
        let (app, cmds) = update(app, Msg::LanePickerClose);
        assert!(!app.show_lane_picker);
        assert!(app.pending_lane_launches.is_empty());
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_launch_result_ok_removes_pending_and_sets_message() {
        let mut app = App::new();
        app.pending_lane_launches.insert("PROJ-1".to_string());
        let (app, cmds) = update(
            app,
            Msg::LaneRunLaunchResult {
                key: "PROJ-1".to_string(),
                result: Ok(()),
            },
        );
        assert!(!app.pending_lane_launches.contains("PROJ-1"));
        assert_eq!(app.status_line, "launched lane run for PROJ-1");
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_launch_result_err_removes_pending_and_sets_message() {
        let mut app = App::new();
        app.pending_lane_launches.insert("PROJ-1".to_string());
        let (app, cmds) = update(
            app,
            Msg::LaneRunLaunchResult {
                key: "PROJ-1".to_string(),
                result: Err("boom".to_string()),
            },
        );
        assert!(!app.pending_lane_launches.contains("PROJ-1"));
        assert_eq!(app.status_line, "lane run launch failed for PROJ-1: boom");
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_status_loaded_replaces_lane_run_status() {
        let app = App::new();
        let mut status = HashMap::new();
        status.insert("PROJ-1".to_string(), RunIndicator::Running);
        let (app, cmds) = update(app, Msg::LaneRunStatusLoaded(status.clone()));
        assert_eq!(app.lane_run_status, status);
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_status_loaded_overlays_starting_for_pending_with_no_run_row() {
        // The executor's `load_lane_run_status` has no access to
        // `pending_lane_launches` (it only sees `TuiDeps`), so a ticket
        // whose launcher child is still in flight but has no run row yet
        // would otherwise vanish from `lane_run_status` -- and therefore
        // from the board's badge, which reads only that map (see
        // `crate::tui::ui`) -- on every `Cmd::LoadLaneRunStatus` refresh.
        // `update` overlays `RunIndicator::Starting` here instead.
        let mut app = App::new();
        app.pending_lane_launches.insert("PROJ-1".to_string());
        let status = HashMap::new();
        let (app, cmds) = update(app, Msg::LaneRunStatusLoaded(status));
        assert_eq!(
            app.lane_run_status.get("PROJ-1"),
            Some(&RunIndicator::Starting)
        );
        assert!(cmds.is_empty());
    }

    #[test]
    fn lane_run_status_loaded_prefers_loaded_run_row_over_pending_overlay() {
        // Once the run row exists, its real status wins over the
        // pending-launch overlay -- the ticket stays pending only until its
        // launch result arrives, but the badge should reflect the run row
        // as soon as one shows up.
        let mut app = App::new();
        app.pending_lane_launches.insert("PROJ-1".to_string());
        let mut status = HashMap::new();
        status.insert("PROJ-1".to_string(), RunIndicator::Running);
        let (app, _cmds) = update(app, Msg::LaneRunStatusLoaded(status));
        assert_eq!(
            app.lane_run_status.get("PROJ-1"),
            Some(&RunIndicator::Running)
        );
    }

    fn retro_row(key: &str) -> RetroRow {
        RetroRow {
            key: key.to_string(),
            summary: format!("Summary for {key}"),
            url: format!("https://example.atlassian.net/browse/{key}"),
            run: None,
        }
    }

    fn retro_board_with(rows: Vec<RetroRow>, selected: usize) -> App {
        App {
            screen: Screen::Retro,
            retro_tickets: rows,
            retro_selected: selected,
            ..App::new()
        }
    }

    #[test]
    fn open_retro_switches_screen_and_fetches_shipped_jql() {
        let mut app = App::new();
        app.project_key = "PROJ".to_string();
        let (app, cmds) = update(app, Msg::OpenRetro);
        assert_eq!(app.screen, Screen::Retro);
        assert_eq!(
            cmds,
            vec![Cmd::FetchRetroTickets {
                query: TicketQuery::ShippedAwaitingRetro {
                    project_key: "PROJ".to_string()
                }
            }]
        );
    }

    #[test]
    fn open_retro_resets_defect_flow_state() {
        let mut app = App::new();
        app.show_retro_severity_picker = true;
        app.show_retro_note_entry = true;
        app.retro_note_draft = "leftover".to_string();
        app.retro_action_key = Some("PROJ-1".to_string());
        app.retro_pending_severity = Some(RetroSeverity::Major);
        let (app, _cmds) = update(app, Msg::OpenRetro);
        assert!(!app.show_retro_severity_picker);
        assert!(!app.show_retro_note_entry);
        assert!(app.retro_note_draft.is_empty());
        assert_eq!(app.retro_action_key, None);
        assert_eq!(app.retro_pending_severity, None);
    }

    #[test]
    fn retro_tickets_loaded_replaces_list_and_clamps_selection() {
        let app = retro_board_with(vec![retro_row("PROJ-1"), retro_row("PROJ-2")], 1);
        let (app, cmds) = update(app, Msg::RetroTicketsLoaded(vec![retro_row("PROJ-3")]));
        assert_eq!(app.retro_tickets, vec![retro_row("PROJ-3")]);
        assert_eq!(app.retro_selected, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn retro_tickets_loaded_preserves_selection_by_key_when_still_present() {
        let app = retro_board_with(vec![retro_row("PROJ-1"), retro_row("PROJ-2")], 1);
        let (app, _) = update(
            app,
            Msg::RetroTicketsLoaded(vec![
                retro_row("PROJ-2"),
                retro_row("PROJ-1"),
                retro_row("PROJ-3"),
            ]),
        );
        assert_eq!(app.retro_selected, 0);
    }

    #[test]
    fn retro_tickets_failed_sets_status_line() {
        let app = retro_board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::RetroTicketsFailed("boom".to_string()));
        assert_eq!(app.status_line, "boom");
        assert!(cmds.is_empty());
    }

    #[test]
    fn move_up_and_down_navigate_the_retro_list() {
        let app = retro_board_with(vec![retro_row("PROJ-1"), retro_row("PROJ-2")], 0);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.retro_selected, 1);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.retro_selected, 1, "should clamp at the last row");
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.retro_selected, 0);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.retro_selected, 0, "should clamp at the first row");
    }

    #[test]
    fn back_on_retro_screen_returns_to_board() {
        let app = retro_board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::Back);
        assert_eq!(app.screen, Screen::Board);
        assert!(cmds.is_empty());
    }

    #[test]
    fn enter_on_retro_screen_is_a_noop() {
        let app = retro_board_with(vec![retro_row("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::Enter);
        assert_eq!(app.screen, Screen::Retro);
        assert!(cmds.is_empty());
    }

    #[test]
    fn retro_defect_start_captures_key_and_opens_severity_picker() {
        let app = retro_board_with(vec![retro_row("PROJ-1"), retro_row("PROJ-2")], 1);
        let (app, cmds) = update(app, Msg::RetroDefectStart);
        assert_eq!(app.retro_action_key, Some("PROJ-2".to_string()));
        assert!(app.show_retro_severity_picker);
        assert_eq!(app.retro_severity_selected, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn retro_defect_start_with_no_selection_is_a_noop() {
        let app = retro_board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::RetroDefectStart);
        assert!(!app.show_retro_severity_picker);
        assert_eq!(app.retro_action_key, None);
        assert!(cmds.is_empty());
    }

    #[test]
    fn retro_severity_picker_navigation_clamps_at_bounds() {
        let mut app = retro_board_with(vec![retro_row("PROJ-1")], 0);
        app.show_retro_severity_picker = true;
        let (app, _) = update(app, Msg::RetroSeverityPickerUp);
        assert_eq!(app.retro_severity_selected, 0, "should clamp at zero");
        let (app, _) = update(app, Msg::RetroSeverityPickerDown);
        let (app, _) = update(app, Msg::RetroSeverityPickerDown);
        let (app, _) = update(app, Msg::RetroSeverityPickerDown);
        assert_eq!(
            app.retro_severity_selected,
            RETRO_SEVERITIES.len() - 1,
            "should clamp at the last severity"
        );
    }

    #[test]
    fn retro_severity_picker_select_moves_to_note_entry() {
        let mut app = retro_board_with(vec![retro_row("PROJ-1")], 0);
        app.retro_action_key = Some("PROJ-1".to_string());
        app.show_retro_severity_picker = true;
        app.retro_severity_selected = 1;
        let (app, cmds) = update(app, Msg::RetroSeverityPickerSelect);
        assert!(!app.show_retro_severity_picker);
        assert!(app.show_retro_note_entry);
        assert_eq!(app.retro_pending_severity, Some(RetroSeverity::Major));
        assert!(app.retro_note_draft.is_empty());
        assert!(cmds.is_empty());
    }

    #[test]
    fn retro_severity_picker_select_with_no_action_key_is_a_noop() {
        let mut app = retro_board_with(vec![], 0);
        app.show_retro_severity_picker = true;
        let (app, _) = update(app, Msg::RetroSeverityPickerSelect);
        assert!(app.show_retro_severity_picker, "picker should stay open");
        assert!(!app.show_retro_note_entry);
    }

    #[test]
    fn retro_severity_picker_close_discards_the_flow() {
        let mut app = retro_board_with(vec![], 0);
        app.show_retro_severity_picker = true;
        app.retro_action_key = Some("PROJ-1".to_string());
        let (app, cmds) = update(app, Msg::RetroSeverityPickerClose);
        assert!(!app.show_retro_severity_picker);
        assert_eq!(app.retro_action_key, None);
        assert!(cmds.is_empty());
    }

    #[test]
    fn retro_note_char_and_backspace_edit_the_draft() {
        let app = retro_board_with(vec![], 0);
        let (app, _) = update(app, Msg::RetroNoteChar('h'));
        let (app, _) = update(app, Msg::RetroNoteChar('i'));
        assert_eq!(app.retro_note_draft, "hi");
        let (app, _) = update(app, Msg::RetroNoteBackspace);
        assert_eq!(app.retro_note_draft, "h");
    }

    #[test]
    fn retro_note_submit_with_text_records_defect_with_note() {
        let mut app = retro_board_with(vec![], 0);
        app.retro_action_key = Some("PROJ-1".to_string());
        app.retro_pending_severity = Some(RetroSeverity::Critical);
        app.show_retro_note_entry = true;
        app.retro_note_draft = "  it broke prod  ".to_string();
        let (app, cmds) = update(app, Msg::RetroNoteSubmit);
        assert!(!app.show_retro_note_entry);
        assert_eq!(app.retro_action_key, None);
        assert_eq!(app.retro_pending_severity, None);
        assert_eq!(
            cmds,
            vec![Cmd::RecordRetro {
                key: "PROJ-1".to_string(),
                verdict: RetroVerdict::Defect,
                severity: Some(RetroSeverity::Critical),
                notes: Some("it broke prod".to_string()),
            }]
        );
    }

    #[test]
    fn retro_note_submit_with_blank_text_records_no_note() {
        let mut app = retro_board_with(vec![], 0);
        app.retro_action_key = Some("PROJ-1".to_string());
        app.retro_pending_severity = Some(RetroSeverity::Minor);
        app.show_retro_note_entry = true;
        app.retro_note_draft = "   ".to_string();
        let (_app, cmds) = update(app, Msg::RetroNoteSubmit);
        assert_eq!(
            cmds,
            vec![Cmd::RecordRetro {
                key: "PROJ-1".to_string(),
                verdict: RetroVerdict::Defect,
                severity: Some(RetroSeverity::Minor),
                notes: None,
            }]
        );
    }

    #[test]
    fn retro_note_submit_with_missing_flow_state_is_a_noop() {
        let app = retro_board_with(vec![], 0);
        let (app, cmds) = update(app, Msg::RetroNoteSubmit);
        assert!(cmds.is_empty());
        assert!(!app.show_retro_note_entry);
    }

    #[test]
    fn retro_note_cancel_discards_the_flow() {
        let mut app = retro_board_with(vec![], 0);
        app.show_retro_note_entry = true;
        app.retro_action_key = Some("PROJ-1".to_string());
        app.retro_pending_severity = Some(RetroSeverity::Major);
        app.retro_note_draft = "typed something".to_string();
        let (app, cmds) = update(app, Msg::RetroNoteCancel);
        assert!(!app.show_retro_note_entry);
        assert_eq!(app.retro_action_key, None);
        assert_eq!(app.retro_pending_severity, None);
        assert!(app.retro_note_draft.is_empty());
        assert!(cmds.is_empty());
    }

    #[test]
    fn retro_mark_clean_emits_record_retro_with_no_severity() {
        let app = retro_board_with(vec![retro_row("PROJ-1")], 0);
        let (_app, cmds) = update(app, Msg::RetroMarkClean);
        assert_eq!(
            cmds,
            vec![Cmd::RecordRetro {
                key: "PROJ-1".to_string(),
                verdict: RetroVerdict::Clean,
                severity: None,
                notes: None,
            }]
        );
    }

    #[test]
    fn retro_mark_clean_with_no_selection_is_a_noop() {
        let app = retro_board_with(vec![], 0);
        let (_app, cmds) = update(app, Msg::RetroMarkClean);
        assert!(cmds.is_empty());
    }

    #[test]
    fn retro_recorded_drops_the_ticket_and_sets_status_line() {
        let app = retro_board_with(vec![retro_row("PROJ-1"), retro_row("PROJ-2")], 1);
        let (app, cmds) = update(
            app,
            Msg::RetroRecorded {
                key: "PROJ-2".to_string(),
                verdict: RetroVerdict::Clean,
            },
        );
        assert_eq!(app.retro_tickets, vec![retro_row("PROJ-1")]);
        assert_eq!(app.retro_selected, 0);
        assert_eq!(app.status_line, "Recorded clean for PROJ-2");
        assert!(cmds.is_empty());
    }

    #[test]
    fn retro_failed_sets_status_line_and_keeps_the_ticket() {
        let app = retro_board_with(vec![retro_row("PROJ-1")], 0);
        let (app, cmds) = update(app, Msg::RetroFailed("db locked".to_string()));
        assert_eq!(app.status_line, "db locked");
        assert_eq!(app.retro_tickets, vec![retro_row("PROJ-1")]);
        assert!(cmds.is_empty());
    }

    // In-flight network-action tracking (GitHub issue #56): `update` registers
    // every network `Cmd` it emits, drops duplicates while one is out, and
    // clears the registration when the action's result `Msg` lands.

    #[test]
    fn update_registers_an_in_flight_entry_for_a_network_cmd() {
        let (app, cmds) = update(App::new(), Msg::Refresh);
        assert!(matches!(cmds.as_slice(), [Cmd::FetchTickets { .. }]));
        assert_eq!(app.in_flight.len(), 1);
        assert_eq!(app.in_flight[0].kind, NetActionKind::FetchTickets);
        assert_eq!(app.in_flight[0].label, "refreshing tickets");
    }

    #[test]
    fn duplicate_network_cmd_is_dropped_while_in_flight() {
        let (app, first) = update(App::new(), Msg::Refresh);
        assert_eq!(first.len(), 1);
        let (app, second) = update(app, Msg::Refresh);
        assert!(
            second.is_empty(),
            "an identical fetch must not dispatch twice, got {second:?}"
        );
        assert_eq!(app.in_flight.len(), 1);
    }

    #[test]
    fn result_msg_clears_the_in_flight_entry_and_allows_redispatch() {
        let (app, _) = update(App::new(), Msg::Refresh);
        let (app, _) = update(app, Msg::TicketsLoaded(Vec::new()));
        assert!(app.in_flight.is_empty());
        let (app, cmds) = update(app, Msg::Refresh);
        assert!(matches!(cmds.as_slice(), [Cmd::FetchTickets { .. }]));
        assert_eq!(app.in_flight.len(), 1);
    }

    #[test]
    fn failure_msg_clears_the_in_flight_entry_too() {
        let (app, _) = update(App::new(), Msg::Refresh);
        let (app, _) = update(app, Msg::TicketsFailed("boom".to_string()));
        assert!(app.in_flight.is_empty());
    }

    #[test]
    fn fetch_with_a_different_query_still_dispatches() {
        let mut app = App::new();
        let cmds = admit_net_cmds(
            &mut app,
            vec![Cmd::FetchTickets {
                query: TicketQuery::MyOpen,
            }],
        );
        assert_eq!(cmds.len(), 1);
        let cmds = admit_net_cmds(
            &mut app,
            vec![Cmd::FetchTickets {
                query: TicketQuery::Unassigned {
                    project_key: "PROJ".to_string(),
                },
            }],
        );
        assert_eq!(
            cmds.len(),
            1,
            "a fetch under a changed filter must not be deduplicated away"
        );
        assert_eq!(app.in_flight.len(), 2);
    }

    #[test]
    fn same_action_on_a_different_ticket_still_dispatches() {
        let mut app = App::new();
        let assign = |key: &str| Cmd::AssignTicket {
            key: key.to_string(),
            choice: AssignChoice::Unassign,
        };
        assert_eq!(admit_net_cmds(&mut app, vec![assign("PROJ-1")]).len(), 1);
        assert!(admit_net_cmds(&mut app, vec![assign("PROJ-1")]).is_empty());
        assert_eq!(
            admit_net_cmds(&mut app, vec![assign("PROJ-2")]).len(),
            1,
            "a different ticket's assign is not a duplicate"
        );
        assert_eq!(app.in_flight.len(), 2);
        assert_eq!(app.in_flight[0].label, "assigning PROJ-1");
    }

    #[test]
    fn every_network_result_msg_clears_its_kind() {
        let cases: Vec<(Cmd, Msg)> = vec![
            (
                Cmd::FetchAssignableUsers {
                    project: "PROJ".to_string(),
                },
                Msg::AssignableUsersFailed("x".to_string()),
            ),
            (
                Cmd::FetchTransitions {
                    key: "PROJ-1".to_string(),
                },
                Msg::TransitionsLoaded(Vec::new()),
            ),
            (
                Cmd::ApplyTransition {
                    key: "PROJ-1".to_string(),
                    transition_id: "2".to_string(),
                },
                Msg::TransitionFailed("x".to_string()),
            ),
            (
                Cmd::AssignTicket {
                    key: "PROJ-1".to_string(),
                    choice: AssignChoice::Unassign,
                },
                Msg::AssignFailed("x".to_string()),
            ),
            (
                Cmd::RankTicket {
                    key: "PROJ-1".to_string(),
                    anchor: RankAnchor::Before("PROJ-2".to_string()),
                },
                Msg::RankFailed("x".to_string()),
            ),
            (
                Cmd::FetchRankTickets {
                    query: TicketQuery::Ranked {
                        project_key: "PROJ".to_string(),
                    },
                },
                Msg::RankTicketsFailed("x".to_string()),
            ),
            (
                Cmd::FetchRetroTickets {
                    query: TicketQuery::MyOpen,
                },
                Msg::RetroTicketsFailed("x".to_string()),
            ),
            (
                Cmd::ResolvePrForTicket {
                    key: "PROJ-1".to_string(),
                    jira_url: "url".to_string(),
                },
                Msg::BrowserOptionsResolved {
                    key: "PROJ-1".to_string(),
                    jira_url: "url".to_string(),
                    pr: None,
                    note: None,
                },
            ),
            (
                Cmd::ResolvePrForMerge {
                    key: "PROJ-1".to_string(),
                },
                Msg::MergePrResolved {
                    key: "PROJ-1".to_string(),
                    pr: None,
                    repo_root: None,
                    note: None,
                    chain: None,
                },
            ),
        ];
        for (cmd, result) in cases {
            let mut app = App::new();
            let admitted = admit_net_cmds(&mut app, vec![cmd.clone()]);
            assert_eq!(admitted.len(), 1, "{cmd:?} should be a network cmd");
            assert_eq!(app.in_flight.len(), 1, "{cmd:?} should register");
            let kind = app.in_flight[0].kind;
            let (app, _) = update(app, result.clone());
            // Some result arms legitimately dispatch a *new* network action
            // (e.g. `RankFailed` refetches the rank list to resync with the
            // server), so assert the completed kind cleared rather than the
            // registry being empty.
            assert!(
                app.in_flight.iter().all(|entry| entry.kind != kind),
                "{result:?} should clear {cmd:?}'s in-flight entry"
            );
        }
    }

    /// A second `M` press while the confirmed merge itself is still out as
    /// a watched `tm merge` child must not start a fresh PR resolution:
    /// with the overlay already closed, that lookup would re-open the
    /// confirmation over a PR that is mid-merge, teeing up a double merge.
    #[test]
    fn merge_action_is_inert_while_a_merge_for_the_ticket_is_in_flight() {
        let mut app = board_with(vec![ticket("PROJ-1")], 0);
        app.pending_merge_launches.insert("PROJ-1".to_string());

        let (app, cmds) = update(app, Msg::MergePrAction);
        assert!(
            cmds.is_empty(),
            "no PR resolution may start while the merge is out, got {cmds:?}"
        );
        assert_eq!(app.status_line, "merge for PROJ-1 already in flight");
    }

    #[test]
    fn local_cmds_are_never_tracked_or_deduplicated() {
        let mut app = App::new();
        let cmds = admit_net_cmds(
            &mut app,
            vec![Cmd::LoadAuditStatus, Cmd::OpenUrl("u".to_string())],
        );
        assert_eq!(cmds.len(), 2);
        assert!(app.in_flight.is_empty());
    }

    // --- Screen::Overview (GitHub issue #83) ---

    fn overview_row(
        scope: &str,
        ticket: &str,
        stage: crate::runs::overview::Stage,
        run_id: Option<i64>,
    ) -> crate::runs::overview::OverviewRow {
        crate::runs::overview::OverviewRow {
            key: crate::runs::overview::TicketKey::new(scope, ticket),
            stage,
            stage_age_secs: 60,
            run_id,
            run_status: run_id.map(|_| crate::runs::RunStatus::Running),
            kind: run_id.map(|_| "lane".to_string()),
            pr_url: None,
            worktree: None,
            tmux_session: None,
            repo_root: crate::runs::overview::RepoRoot::Unresolved,
            auto_review_round: None,
            review_import: None,
            fix_rounds: 0,
            awaiting_reply: false,
        }
    }

    fn overview_app(rows: Vec<crate::runs::overview::OverviewRow>, selected: usize) -> App {
        App {
            screen: Screen::Overview,
            overview_rows: rows,
            overview_selected: selected,
            ..App::new()
        }
    }

    #[test]
    fn tick_on_overview_loads_every_second_tick_samples_every_eighth_and_reaps_every_120th() {
        let app = overview_app(Vec::new(), 0);
        let (app, cmds) = update(app, Msg::Tick);
        assert!(cmds.is_empty());
        let (app, cmds) = update(app, Msg::Tick);
        assert_eq!(cmds, vec![Cmd::LoadOverview]);

        let app = App {
            watch_tick: 119,
            ..app
        };
        let (_, cmds) = update(app, Msg::Tick);
        assert_eq!(
            cmds,
            vec![Cmd::LoadOverview, Cmd::LoadSystem, Cmd::ReapRuns]
        );
    }

    #[test]
    fn refresh_on_overview_reloads_the_overview() {
        let (_, cmds) = update(overview_app(Vec::new(), 0), Msg::Refresh);
        assert_eq!(cmds, vec![Cmd::LoadOverview, Cmd::LoadSystem]);
    }

    #[test]
    fn tick_on_overview_samples_the_system_header_every_eighth_tick() {
        let app = App {
            watch_tick: 7,
            ..overview_app(Vec::new(), 0)
        };
        let (_, cmds) = update(app, Msg::Tick);
        assert_eq!(cmds, vec![Cmd::LoadOverview, Cmd::LoadSystem]);
    }

    #[test]
    fn system_loaded_replaces_the_header() {
        use crate::runs::footprint::MemoryPressure;
        use crate::runs::system::SystemHeader;
        let header = SystemHeader {
            lanes: 2,
            lane_cpu_percent: None,
            lane_mem_bytes: None,
            host_cores: 4,
            host_mem_bytes: None,
            pressure: MemoryPressure::Unknown,
            budget: None,
            build_slots: None,
        };
        let (app, cmds) = update(
            overview_app(Vec::new(), 0),
            Msg::SystemLoaded(header.clone()),
        );
        assert!(cmds.is_empty());
        assert_eq!(app.system_header, Some(header));
    }

    #[test]
    fn overview_up_down_move_the_selection_within_bounds() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![
                overview_row("github:a/b", "GH-1", Stage::NeedsInput, Some(1)),
                overview_row("github:a/b", "GH-2", Stage::Running, Some(2)),
            ],
            0,
        );
        let (app, _) = update(app, Msg::Down);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.overview_selected, 1);
        let (app, _) = update(app, Msg::Up);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.overview_selected, 0);
    }

    #[test]
    fn overview_loaded_keeps_the_selected_ticket_selected() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![
                overview_row("github:a/b", "GH-1", Stage::NeedsInput, Some(1)),
                overview_row("github:a/b", "GH-2", Stage::Running, Some(2)),
            ],
            1,
        );
        let (app, _) = update(
            app,
            Msg::OverviewLoaded(vec![
                overview_row("github:a/b", "GH-3", Stage::NeedsInput, Some(3)),
                overview_row("github:a/b", "GH-1", Stage::Stuck, Some(1)),
                overview_row("github:a/b", "GH-2", Stage::Stuck, Some(2)),
            ]),
        );
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-2");
    }

    #[test]
    fn overview_loaded_clamps_when_the_selected_ticket_disappears() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![
                overview_row("github:a/b", "GH-1", Stage::NeedsInput, Some(1)),
                overview_row("github:a/b", "GH-2", Stage::Running, Some(2)),
            ],
            1,
        );
        let (app, _) = update(
            app,
            Msg::OverviewLoaded(vec![overview_row(
                "github:a/b",
                "GH-1",
                Stage::NeedsInput,
                Some(1),
            )]),
        );
        assert_eq!(app.overview_selected, 0);
    }

    #[test]
    fn back_on_overview_quits() {
        let (app, _) = update(overview_app(Vec::new(), 0), Msg::Back);
        assert!(app.quit);
    }

    /// `s` on the overview attaches by the row's own scope, exactly like the
    /// watch screen (#25): the overview is machine-wide too.
    #[test]
    fn run_session_action_on_overview_attaches_using_the_rows_scope() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![overview_row(
                "github:jowi-dev/tskmstr",
                "GH-83",
                Stage::NeedsInput,
                Some(1),
            )],
            0,
        );
        let (_, cmds) = update(app, Msg::RunSessionAction);
        let slug =
            crate::config::BackendIdentity::session_slug_for_scope("github:jowi-dev/tskmstr")
                .unwrap();
        assert_eq!(
            cmds,
            vec![Cmd::AttachSession {
                session_name: crate::work::naming::ticket_session_name(&slug, "GH-83"),
            }]
        );
    }

    #[test]
    fn toggle_from_watch_opens_the_overview_on_the_highlighted_ticket() {
        use crate::runs::overview::Stage;
        let mut card = run_card(7, "GH-2", crate::runs::RunStatus::Running);
        card.scope = "github:a/b".to_string();
        let app = runs_app(vec![card], 1, 0);

        let (app, cmds) = update(app, Msg::ToggleOverview);
        assert_eq!(app.screen, Screen::Overview);
        assert_eq!(cmds, vec![Cmd::LoadOverview, Cmd::LoadSystem]);

        let (app, _) = update(
            app,
            Msg::OverviewLoaded(vec![
                overview_row("github:a/b", "GH-1", Stage::NeedsInput, Some(1)),
                overview_row("github:a/b", "GH-2", Stage::Running, Some(7)),
            ]),
        );
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-2");
    }

    #[test]
    fn toggle_from_overview_opens_watch_on_the_rows_run() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![overview_row("github:a/b", "GH-2", Stage::Stuck, Some(7))],
            0,
        );

        let (app, cmds) = update(app, Msg::ToggleOverview);
        assert_eq!(app.screen, Screen::Runs);
        assert_eq!(cmds, vec![Cmd::LoadRuns]);

        let mut other = run_card(1, "GH-1", crate::runs::RunStatus::Running);
        other.scope = "github:a/b".to_string();
        let mut target = run_card(7, "GH-2", crate::runs::RunStatus::Failed);
        target.scope = "github:a/b".to_string();
        let (app, _) = update(app, Msg::RunsLoaded(vec![other, target]));
        assert_eq!(app.selected_run_card().unwrap().id, 7);
    }

    // --- Screen::Overview read actions (GitHub issue #87) ---

    #[test]
    fn view_run_action_on_overview_opens_the_rows_run_detail() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![overview_row("github:a/b", "GH-2", Stage::Stuck, Some(7))],
            0,
        );
        let (app, cmds) = update(app, Msg::ViewRunAction);
        assert!(app.show_run_detail);
        assert_eq!(cmds, vec![Cmd::LoadRunDetail { run_id: 7 }]);
    }

    #[test]
    fn view_run_action_on_a_not_started_row_explains_why_on_the_status_line() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![overview_row("github:a/b", "GH-2", Stage::NotStarted, None)],
            0,
        );
        let (app, cmds) = update(app, Msg::ViewRunAction);
        assert!(!app.show_run_detail);
        assert!(cmds.is_empty());
        assert_eq!(app.status_line, "no run recorded for GH-2");
    }

    #[test]
    fn view_run_action_on_an_empty_overview_is_a_noop() {
        let (app, cmds) = update(overview_app(Vec::new(), 0), Msg::ViewRunAction);
        assert!(!app.show_run_detail);
        assert!(cmds.is_empty());
    }

    #[test]
    fn view_logs_action_on_overview_pages_the_rows_run_log() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![overview_row("github:a/b", "GH-2", Stage::Stuck, Some(7))],
            0,
        );
        let (_, cmds) = update(app, Msg::ViewLogsAction);
        assert_eq!(cmds, vec![Cmd::ViewRunLogs { run_id: 7 }]);
    }

    #[test]
    fn view_logs_action_on_a_not_started_row_explains_why_on_the_status_line() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![overview_row("github:a/b", "GH-2", Stage::NotStarted, None)],
            0,
        );
        let (app, cmds) = update(app, Msg::ViewLogsAction);
        assert!(cmds.is_empty());
        assert_eq!(app.status_line, "no run recorded for GH-2");
    }

    #[test]
    fn open_board_action_on_overview_opens_the_board_in_the_rows_repo_root() {
        use crate::runs::overview::{RepoRoot, Stage};
        let mut row = overview_row("github:a/b", "GH-2", Stage::Stuck, Some(7));
        row.repo_root = RepoRoot::FromWorktree("/repos/b".into());
        let (_, cmds) = update(overview_app(vec![row], 0), Msg::OpenBoardAction);
        assert_eq!(
            cmds,
            vec![Cmd::OpenBoardWindow {
                repo_root: "/repos/b".into()
            }]
        );
    }

    /// ADR-0009 decision 5: a row whose repo root resolves neither way stays
    /// visible with its repo-routed actions disabled, and says why.
    #[test]
    fn open_board_action_with_an_unresolved_repo_root_explains_why() {
        use crate::runs::overview::Stage;
        let app = overview_app(
            vec![overview_row("github:a/b", "GH-2", Stage::Stuck, Some(7))],
            0,
        );
        let (app, cmds) = update(app, Msg::OpenBoardAction);
        assert!(cmds.is_empty());
        assert_eq!(
            app.status_line,
            "B disabled for GH-2: repo root unknown (no recorded repo_root and no worktree left)"
        );
    }

    #[test]
    fn open_board_action_off_the_overview_is_a_noop() {
        let (app, cmds) = update(App::new(), Msg::OpenBoardAction);
        assert!(cmds.is_empty());
        assert!(app.status_line.is_empty());
    }

    #[test]
    fn back_on_overview_closes_an_open_run_detail_instead_of_quitting() {
        let app = App {
            show_run_detail: true,
            ..overview_app(Vec::new(), 0)
        };
        let (app, _) = update(app, Msg::Back);
        assert!(!app.show_run_detail);
        assert!(!app.quit);
    }

    #[test]
    fn up_down_on_overview_scroll_an_open_run_detail() {
        use crate::runs::overview::Stage;
        let app = App {
            show_run_detail: true,
            ..overview_app(
                vec![
                    overview_row("github:a/b", "GH-1", Stage::NeedsInput, Some(1)),
                    overview_row("github:a/b", "GH-2", Stage::Running, Some(2)),
                ],
                0,
            )
        };
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.run_detail_scroll, 1);
        assert_eq!(app.overview_selected, 0);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.run_detail_scroll, 0);
    }

    #[test]
    fn tick_on_overview_refreshes_an_open_run_detail() {
        use crate::runs::overview::Stage;
        let app = App {
            show_run_detail: true,
            watch_tick: 1,
            ..overview_app(
                vec![overview_row("github:a/b", "GH-2", Stage::Running, Some(7))],
                0,
            )
        };
        let (_, cmds) = update(app, Msg::Tick);
        assert_eq!(
            cmds,
            vec![Cmd::LoadOverview, Cmd::LoadRunDetail { run_id: 7 }]
        );
    }

    /// The focus is a one-shot hand-off: once a load has tried to honor it,
    /// later reloads go back to keeping whatever the operator has moved to.
    #[test]
    fn toggle_focus_is_consumed_by_the_first_load() {
        use crate::runs::overview::Stage;
        let mut card = run_card(7, "GH-9", crate::runs::RunStatus::Running);
        card.scope = "github:a/b".to_string();
        let (app, _) = update(runs_app(vec![card], 1, 0), Msg::ToggleOverview);

        let rows = vec![
            overview_row("github:a/b", "GH-1", Stage::NeedsInput, Some(1)),
            overview_row("github:a/b", "GH-2", Stage::Running, Some(2)),
        ];
        let (app, _) = update(app, Msg::OverviewLoaded(rows.clone()));
        assert_eq!(app.overview_selected, 0);
        let (app, _) = update(app, Msg::Down);
        let (app, _) = update(app, Msg::OverviewLoaded(rows));
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-2");
    }

    // --- Screen::Overview lifecycle columns (GitHub issue #85) ---

    /// Rows in queue order: two needs-input, one stuck, one running.
    fn columns_app(selected: usize) -> App {
        use crate::runs::overview::Stage;
        App {
            overview_layout: OverviewLayout::Columns,
            ..overview_app(
                vec![
                    overview_row("github:a/b", "GH-1", Stage::NeedsInput, Some(1)),
                    overview_row("github:a/b", "GH-2", Stage::NeedsInput, Some(2)),
                    overview_row("github:a/b", "GH-3", Stage::Stuck, Some(3)),
                    overview_row("github:a/b", "GH-4", Stage::Running, Some(4)),
                ],
                selected,
            )
        }
    }

    #[test]
    fn toggle_overview_layout_flips_between_queue_and_columns() {
        let app = overview_app(Vec::new(), 0);
        assert_eq!(app.overview_layout, OverviewLayout::Queue);
        let (app, cmds) = update(app, Msg::ToggleOverviewLayout);
        assert_eq!(app.overview_layout, OverviewLayout::Columns);
        assert!(cmds.is_empty(), "the toggle is presentation only");
        let (app, _) = update(app, Msg::ToggleOverviewLayout);
        assert_eq!(app.overview_layout, OverviewLayout::Queue);
    }

    #[test]
    fn toggle_overview_layout_keeps_the_selected_ticket() {
        let app = App {
            overview_layout: OverviewLayout::Queue,
            ..columns_app(2)
        };
        let (app, _) = update(app, Msg::ToggleOverviewLayout);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-3");
    }

    #[test]
    fn columns_up_down_stay_within_the_selected_column() {
        let (app, _) = update(columns_app(0), Msg::Down);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-2");
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-2");
        let (app, _) = update(app, Msg::Up);
        let (app, _) = update(app, Msg::Up);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-1");
    }

    /// Columns run in lifecycle order (not started, running, needs input,
    /// needs review, conflicted, ready to merge, stuck); left/right skip
    /// empty columns and stop at the outermost non-empty one.
    #[test]
    fn columns_left_right_move_between_non_empty_columns() {
        let (app, _) = update(columns_app(0), Msg::Left);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-4");
        let (app, _) = update(app, Msg::Left);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-4");
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-1");
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-3");
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-3");
    }

    /// Moving across keeps the row position where the target column has
    /// one, and clamps to its last card otherwise.
    #[test]
    fn columns_left_right_clamp_the_row_to_the_target_column() {
        let (app, _) = update(columns_app(1), Msg::Right);
        assert_eq!(app.selected_overview_row().unwrap().key.ticket, "GH-3");
    }

    #[test]
    fn queue_layout_ignores_left_right() {
        let app = App {
            overview_layout: OverviewLayout::Queue,
            ..columns_app(1)
        };
        let (app, _) = update(app, Msg::Right);
        assert_eq!(app.overview_selected, 1);
    }

    #[test]
    fn columns_navigation_on_an_empty_overview_is_a_no_op() {
        let app = App {
            overview_layout: OverviewLayout::Columns,
            ..overview_app(Vec::new(), 0)
        };
        let (app, _) = update(app, Msg::Right);
        let (app, _) = update(app, Msg::Down);
        assert_eq!(app.overview_selected, 0);
    }
}
