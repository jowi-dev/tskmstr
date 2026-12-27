//! Rendering: pure functions from [`App`] state to widgets on a [`Frame`].
//!
//! Nothing here reads events or performs I/O; `crate::tui::event` is the only
//! module that touches a real terminal. That split is what lets rendering be
//! smoke-tested with ratatui's `TestBackend`.
//!
//! The board is always drawn first, one bordered column per status. The
//! detail and transition-menu screens layer centered floating windows on top
//! of it (via [`Clear`]), so the board stays visible behind them.

use std::collections::HashMap;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};

use crate::agent::AgentRunner;
use crate::blocker_stacking::Readiness;
use crate::cli::runs::format_age;
use crate::runs::overview::{LIFECYCLE_COLUMNS, Stage};
use crate::runs::system::SystemHeader;
use crate::runs::{RetroSeverity, RunStatus};
use crate::tui::app::{
    App, AssignChoice, AssigneeFilter, AuditStatusEntry, AutoReviewBadge, BoardView,
    BotWatchIndicator, Column, EpicFilter, OverviewLayout, RETRO_SEVERITIES, RUN_COLUMNS, RunCard,
    RunIndicator, Screen, TicketSummary,
};
use crate::tui::theme;

/// Maximum number of wrapped summary lines shown on a single ticket card.
/// Longer summaries are truncated with a trailing ellipsis so that one long
/// ticket cannot push the rest of the column out of view. Combined with the
/// card's top/bottom border, this caps a single card at 5 rows tall.
const MAX_SUMMARY_LINES: usize = 3;

/// Border rows (top + bottom) added to every card in addition to its wrapped
/// summary lines.
const CARD_BORDER_ROWS: u16 = 2;

/// A board ticket's badge-worthy status maps, bundled so [`draw_column`],
/// [`draw_card`], and [`card_height`] can each take one reference instead of
/// five -- keeping their arity down now that a ticket can carry an audit
/// badge, a lane-run badge (see `docs/plans/board-lane-runs.md`'s "Badges"
/// decision), a bot-watch badge, a cleanup badge (see
/// `docs/plans/bugbot-watch.md`'s "Board integration") and an auto-review
/// `review:` badge (GitHub issue #153) all at once.
struct BoardBadges<'a> {
    /// Per-ticket audit badge state, from [`App::audit_status`].
    audit_status: &'a HashMap<String, AuditStatusEntry>,
    /// Per-ticket lane-run badge state, from [`App::lane_run_status`].
    lane_run_status: &'a HashMap<String, RunIndicator>,
    /// Per-ticket PR bot-watch badge state, from [`App::bot_watch_status`].
    bot_watch_status: &'a HashMap<String, BotWatchIndicator>,
    /// Ticket keys with a `tm pr watch` launcher child in flight, from
    /// [`App::pending_bot_watch_launches`]. Renders a starting-style `bots:`
    /// badge for any ticket that has no `bot_watch_status` entry yet -- unlike
    /// lane runs, whose pending state is overlaid reducer-side, because
    /// [`BotWatchIndicator`] deliberately has no `Starting` variant (no watcher
    /// run status maps to one).
    pending_bot_watch: &'a std::collections::HashSet<String>,
    /// Per-ticket bugbot-cleanup badge state, from [`App::cleanup_status`].
    cleanup_status: &'a HashMap<String, AuditStatusEntry>,
    /// Per-ticket `tm review auto` badge state, from
    /// [`App::auto_review_status`].
    auto_review_status: &'a HashMap<String, AutoReviewBadge>,
    /// Ticket keys marked for a batch merge, from [`App::merge_queue`]
    /// (GitHub issue #68); a queued card gets [`theme::MERGE_QUEUED_GLYPH`]
    /// in its title.
    merge_queue: &'a std::collections::BTreeSet<String>,
}

/// The `bots:` badge to render for `ticket_key`, if any: its loaded
/// [`BotWatchIndicator`], or the starting overlay when a launcher child is
/// still in flight with no run row recorded yet. A loaded run row always wins,
/// for the same "the row is fresher truth than the pending flag" reason
/// [`crate::tui::app::lane_run_indicator`] documents.
fn bot_watch_badge<'a>(badges: &BoardBadges<'a>, ticket_key: &str) -> Option<(&'a str, Style)> {
    match badges.bot_watch_status.get(ticket_key) {
        Some(indicator) => Some((
            theme::bot_watch_indicator_label(*indicator),
            theme::bot_watch_indicator_style(*indicator),
        )),
        None if badges.pending_bot_watch.contains(ticket_key) => {
            Some((theme::BOT_WATCH_STARTING_LABEL, theme::DIM))
        }
        None => None,
    }
}

/// Draw the current screen (and the help overlay, if shown) into `frame`.
/// `runner` is only consulted by the run-detail window's event timeline
/// (see [`draw_events_panel`]), which shortens model names via
/// [`crate::agent::AgentRunner::display_model_name`].
pub fn draw(frame: &mut Frame, app: &App, runner: &dyn AgentRunner) {
    let (body, status_area) = split_body_and_status(frame.area());

    match app.screen {
        Screen::Rank => draw_rank_list(frame, app, body),
        Screen::Runs => draw_runs_board(frame, app, body),
        Screen::Overview => draw_overview(frame, app, body),
        Screen::Retro => draw_retro_list(frame, app, body),
        Screen::MergeQueue => draw_merge_queue(frame, app, body),
        _ => draw_board_columns(frame, app, body),
    }

    match app.screen {
        Screen::Board => {
            if app.show_run_detail {
                draw_run_detail_window(frame, app, runner);
            }
        }
        Screen::Rank => {}
        Screen::Detail => draw_detail_window(frame, app),
        Screen::TransitionMenu => {
            draw_detail_window(frame, app);
            draw_transition_window(frame, app);
        }
        Screen::Runs | Screen::Overview => {
            if app.show_run_detail {
                draw_run_detail_window(frame, app, runner);
            }
        }
        Screen::Retro | Screen::MergeQueue => {}
    }

    draw_status_bar(
        frame,
        status_area,
        &status_line_text(app),
        if app.screen == Screen::Board && app.board_broadcasting {
            BROADCAST_HINT
        } else if app.screen == Screen::Board && app.board_searching {
            SEARCH_HINT
        } else if app.screen == Screen::Board
            && app.board_view == BoardView::Epics
            && !app.show_run_detail
        {
            EPICS_HINT
        } else {
            hint_for(app.screen, app.show_run_detail)
        },
    );

    if app.show_help {
        draw_help_overlay(frame);
    }

    if app.show_filter_picker {
        draw_filter_picker(frame, app);
    }

    if app.show_epic_picker {
        draw_epic_picker(frame, app);
    }

    if app.show_assign_picker {
        draw_assign_picker(frame, app);
    }

    if app.show_lane_picker {
        draw_lane_picker(frame, app);
    }

    if app.show_browser_picker {
        draw_browser_picker(frame, app);
    }

    if app.merge_confirm.is_some() {
        draw_merge_confirm(frame, app);
    }

    if app.batch_merge_confirm.is_some() {
        draw_batch_merge_confirm(frame, app);
    }

    if app.overview_merge_confirm.is_some() {
        draw_overview_merge_confirm(frame, app);
    }

    if app.lane_confirm.is_some() {
        draw_lane_confirm(frame, app);
    }

    if app.audit_mark_confirm.is_some() {
        draw_audit_mark_confirm(frame, app);
    }

    if app.show_retro_severity_picker {
        draw_retro_severity_picker(frame, app);
    }

    if app.show_retro_note_entry {
        draw_retro_note_entry(frame, app);
    }
}

/// The status bar's left-hand text: the active filter — the board's
/// assignee filter (when it isn't `Me`) and epic filter (when it isn't
/// `All epics`), or the watch screen's kind/scope
/// view filters (GitHub issue #25) — prefixed onto `app.status_line`, with
/// the pending indicator for in-flight network actions (GitHub issue #56)
/// appended after both.
fn status_line_text(app: &App) -> String {
    let base = with_autopilot(app, status_line_with_filter(app));
    if app.in_flight.is_empty() {
        return base;
    }
    let labels: Vec<&str> = app
        .in_flight
        .iter()
        .map(|entry| entry.label.as_str())
        .collect();
    let pending = format!("working: {}", labels.join(", "));
    if base.is_empty() {
        pending
    } else {
        format!("{base}  |  {pending}")
    }
}

/// `base` with the board's autopilot summary in front (GitHub issue #116),
/// once its status has loaded.
fn with_autopilot(app: &App, base: String) -> String {
    let summary = match (&app.screen, &app.autopilot_scope) {
        (Screen::Board, Some(scope)) => crate::tui::autopilot::summary_for(app, scope),
        _ => None,
    };
    match summary {
        Some(summary) if base.is_empty() => summary,
        Some(summary) => format!("{summary}  |  {base}"),
        None => base,
    }
}

/// [`status_line_text`] without the pending indicator: the active view
/// filter (and, on the board, the search query) prefixed onto
/// `app.status_line`. While the board's broadcast input is open, just the
/// draft being typed, with a trailing `_` cursor.
fn status_line_with_filter(app: &App) -> String {
    if app.screen == Screen::Board && app.board_broadcasting {
        return format!("Broadcast: {}_", app.broadcast_draft);
    }
    let filter_text = if app.screen == Screen::Runs {
        let mut parts = Vec::new();
        if let Some(kind) = &app.runs_kind_filter {
            parts.push(format!("kind {kind}"));
        }
        if let Some(scope) = &app.runs_scope_filter {
            parts.push(format!("scope {scope}"));
        }
        if parts.is_empty() {
            return app.status_line.clone();
        }
        format!("Filter: {}", parts.join(", "))
    } else {
        let mut parts = Vec::new();
        if app.screen != Screen::Rank && app.board_view == BoardView::Epics {
            // The epics view ignores the assignee filter, so naming it would
            // mislead.
            parts.push("View: Epics".to_string());
        } else if app.screen != Screen::Rank && app.filter != AssigneeFilter::Me {
            parts.push(format!("Filter: {}", app.filter.label()));
        }
        if app.screen == Screen::Board
            && app.board_view == BoardView::Tickets
            && app.epic_filter != EpicFilter::All
        {
            parts.push(format!("Epic: {}", app.epic_filter.label()));
        }
        if let Some(search) = board_search_text(app) {
            parts.push(search);
        }
        if parts.is_empty() {
            return app.status_line.clone();
        }
        parts.join("  |  ")
    };
    if app.status_line.is_empty() {
        filter_text
    } else {
        format!("{filter_text}  |  {}", app.status_line)
    }
}

/// The board's search segment of the status bar (GitHub issue #152):
/// `Search: <query>`, with a trailing `_` cursor while search mode is on.
/// `None` off the board, or with no query applied and search mode off.
fn board_search_text(app: &App) -> Option<String> {
    if app.screen != Screen::Board {
        return None;
    }
    let query = &app.board_search_query;
    if app.board_searching {
        Some(format!("Search: {query}_"))
    } else if query.is_empty() {
        None
    } else {
        Some(format!("Search: {query}"))
    }
}

/// Split `area` into a main content region and a one-line bottom status bar.
fn split_body_and_status(area: Rect) -> (Rect, Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(area);
    (chunks[0], chunks[1])
}

/// Render the status bar: `status_line` on the left, key hints on the right
/// (hints are dropped if there isn't room for both).
fn draw_status_bar(frame: &mut Frame, area: Rect, status_line: &str, hints: &str) {
    let hint_span = Span::styled(hints.to_string(), theme::DIM);
    let line = if status_line.is_empty() {
        Line::from(hint_span)
    } else {
        Line::from(vec![Span::raw(format!("{status_line}  |  ")), hint_span])
    };
    frame.render_widget(Paragraph::new(line), area);
}

/// The status-bar key hint while board search mode is on, replacing
/// [`hint_for`]'s board hint (every printable key types into the query).
const SEARCH_HINT: &str = "type to search  Backspace delete  Enter keep  Esc clear";

/// The status-bar key hint in the board's epics view, replacing
/// [`hint_for`]'s board hint: only the keys that work on an epic (see
/// `is_ticket_only_action` in `crate::tui::app`), plus `E` to go back.
const EPICS_HINT: &str = "h/l column  j/k move  Enter open/move  r refresh  o browser  O jira  E tickets  i or / search  ? help  q quit";

/// The status-bar key hint while the board's broadcast input is open
/// (GitHub issue #225).
const BROADCAST_HINT: &str =
    "type a message for every lane  Backspace delete  Enter send  Esc cancel";

/// The key-hint text shown in the status bar for `screen`. `show_run_detail`
/// picks the detail-window variant on [`Screen::Board`], [`Screen::Runs`]
/// and [`Screen::Overview`] -- the run-detail overlay's keymap
/// (scroll/close/refresh) is shared between the hosts (see
/// `docs/plans/board-run-detail.md`'s "Key gating" decision).
fn hint_for(screen: Screen, show_run_detail: bool) -> &'static str {
    match screen {
        Screen::Board if show_run_detail => "j/k scroll  Esc/q close  r refresh",
        Screen::Board => {
            "h/l column  j/k move  Enter open  r refresh  o browser  O jira  f filter  e epic  E epics  A assign  p priority  a audit  Y mark audited  s session  m manual  w work  b bots  c create  v view run  L logs  V vdiff  W walkthrough  F fix  M merge  Space batch  + merge queue  Q queue view  R retro  P autopilot  i or / search  C broadcast  ? help  q quit"
        }
        Screen::Detail => "j/k scroll  Enter transitions  Esc back  ? help  q quit",
        Screen::TransitionMenu => "j/k move  Enter apply  Esc back  ? help  q quit",
        Screen::Rank => {
            "j/k move  Enter/Space grab-drop  r refresh  o browser  O jira  Esc back  ? help  q quit"
        }
        Screen::Runs | Screen::Overview if show_run_detail => {
            "j/k scroll  Esc/q close  r refresh  q quit"
        }
        Screen::Runs => {
            "h/l/j/k: move  enter: detail  s: attach  f/F: kind/scope filter  Tab: overview  r: refresh  q: quit"
        }
        Screen::Retro => {
            "j/k move  d defect  c clean  r refresh  o browser  Esc back  ? help  q quit"
        }
        Screen::MergeQueue => {
            "j/k move  Enter/Space grab-drop  x remove  E clear merge epic  r refresh  Esc back  q quit"
        }
        Screen::Overview => {
            "h/l/j/k: move  s: attach  v: view run  L: logs  B: board  V: vdiff  F: fix  M: merge  Space: batch  +: merge queue  Q: queue view  c: columns/queue  P: autopilot  Tab: watch  r: refresh  q: quit"
        }
    }
}

/// The sprint board: one bordered column per status, laid out left to right
/// with equal widths. The selected column is highlighted, as is the
/// selected ticket within it.
fn draw_board_columns(frame: &mut Frame, app: &App, area: Rect) {
    if app.columns.is_empty() {
        frame.render_widget(Block::default().borders(Borders::ALL).title("Board"), area);
        return;
    }

    let column_count = app.columns.len() as u32;
    let constraints: Vec<Constraint> = (0..column_count)
        .map(|_| Constraint::Ratio(1, column_count))
        .collect();
    let areas = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(area);

    let show_assignee = app.filter != AssigneeFilter::Me;
    let badges = BoardBadges {
        audit_status: &app.audit_status,
        lane_run_status: &app.lane_run_status,
        bot_watch_status: &app.bot_watch_status,
        pending_bot_watch: &app.pending_bot_watch_launches,
        cleanup_status: &app.cleanup_status,
        auto_review_status: &app.auto_review_status,
        merge_queue: &app.merge_queue,
    };

    let narrowed = !app.board_search_query.is_empty() || app.epic_filter != EpicFilter::All;
    for (index, column) in app.columns.iter().enumerate() {
        let selected_row = (index == app.selected_col).then_some(app.selected_row);
        let tickets = app.tickets_in_col(index);
        // While a search query or epic filter is applied, the count reads
        // `shown/total`.
        let count = if narrowed {
            format!("{}/{}", tickets.len(), column.tickets.len())
        } else {
            column.tickets.len().to_string()
        };
        let title = Line::from(Span::styled(
            format!("{} ({count})", column.title),
            column_title_style(column),
        ));
        draw_column(
            frame,
            areas[index],
            title,
            &tickets,
            selected_row,
            show_assignee,
            &badges,
        );
    }
}

/// A board column's title style: bold, colored by the status category
/// shared by its tickets (they share a status by construction, so the
/// first ticket's category stands in for the whole column). An empty
/// column has no ticket to derive a category from, so it falls back to the
/// plain [`theme::COLUMN_TITLE`].
fn column_title_style(column: &Column) -> Style {
    match column.tickets.first() {
        Some(ticket) => {
            theme::ticket_status_style(&ticket.status_category).add_modifier(Modifier::BOLD)
        }
        None => theme::COLUMN_TITLE,
    }
}

/// One column of the board: a bordered, titled stack of the search-visible
/// `tickets` cards (see [`App::tickets_in_col`]). `selected_row` is `Some`
/// exactly when this is the selected column.
///
/// Each ticket renders as its own rounded-border card (see [`card_height`]
/// and [`wrapped_summary`]) rather than a single `List` row, since summaries
/// need to wrap across multiple lines. Because cards are variable height,
/// the column can't rely on `ratatui`'s `List`/`ListState` for scrolling; the
/// visible range of cards is instead recomputed on every frame by
/// [`visible_card_range`] so the selected card always stays fully in view.
fn draw_column(
    frame: &mut Frame,
    area: Rect,
    title: Line,
    tickets: &[&TicketSummary],
    selected_row: Option<usize>,
    show_assignee: bool,
    badges: &BoardBadges,
) {
    let border_style = if selected_row.is_some() {
        theme::SELECTED_COLUMN_BORDER
    } else {
        Style::default()
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border_style);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if tickets.is_empty() || inner.width == 0 || inner.height == 0 {
        return;
    }

    let content_width = inner.width.saturating_sub(2).max(1) as usize;
    let heights: Vec<u16> = tickets
        .iter()
        .map(|t| card_height(t, content_width, show_assignee, badges))
        .collect();

    let selected = selected_row.unwrap_or(0).min(tickets.len() - 1);
    let range = visible_card_range(&heights, selected, inner.height);

    let constraints: Vec<Constraint> = heights[range.clone()]
        .iter()
        .map(|h| Constraint::Length(*h))
        .collect();
    let card_areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    for (offset, ticket_index) in range.enumerate() {
        let ticket = tickets[ticket_index];
        let is_selected_card = selected_row == Some(ticket_index);
        draw_card(
            frame,
            card_areas[offset],
            ticket,
            is_selected_card,
            content_width,
            show_assignee,
            badges,
        );
    }
}

/// One ticket's card: a rounded-border block titled with the issue key,
/// containing its word-wrapped summary (capped at [`MAX_SUMMARY_LINES`]
/// lines), then an `epic <KEY>` line when the ticket has a parent epic,
/// then any assignee and badge lines. The selected card is rendered
/// reversed so it's clearly distinguished from its neighbors.
fn draw_card(
    frame: &mut Frame,
    area: Rect,
    ticket: &TicketSummary,
    is_selected: bool,
    content_width: usize,
    show_assignee: bool,
    badges: &BoardBadges,
) {
    let style = if is_selected {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
    };
    let key_style = style.patch(theme::CARD_KEY);

    // The readiness glyph rides in the title beside the key rather than on
    // a badge line of its own, so it costs no card height (GitHub issue #62).
    // The merge-queue glyph follows it the same way (GitHub issue #68).
    let mut title_spans = vec![
        Span::styled(ticket.key.clone(), key_style),
        Span::styled(" ", style),
        Span::styled(
            theme::readiness_glyph(&ticket.readiness),
            style.patch(theme::readiness_style(&ticket.readiness)),
        ),
    ];
    if badges.merge_queue.contains(&ticket.key) {
        title_spans.push(Span::styled(" ", style));
        title_spans.push(Span::styled(
            theme::MERGE_QUEUED_GLYPH,
            style.patch(theme::MERGE_QUEUED),
        ));
    }
    let title = Line::from(title_spans);
    let block = Block::default()
        .border_type(BorderType::Rounded)
        .borders(Borders::ALL)
        .title(title)
        .border_style(style);

    let mut lines: Vec<Line> = wrapped_summary(&ticket.summary, content_width)
        .into_iter()
        .map(Line::from)
        .collect();
    if let Some(epic) = &ticket.epic {
        // Key only: the epic's summary would compete with the ticket's own
        // for card width. The detail overlay shows the summary.
        lines.push(Line::from(Span::styled(
            format!("epic {}", epic.key),
            style.patch(theme::DIM),
        )));
    }
    if show_assignee {
        lines.push(Line::from(Span::styled(assignee_line(ticket), theme::DIM)));
    }
    if let Some(entry) = badges.audit_status.get(&ticket.key) {
        // `style.patch(...)` (mirroring `key_style` above) merges the
        // indicator's fg color/bold onto `style` rather than replacing it,
        // so a selected card's `REVERSED` modifier survives on the badge
        // line too -- the same selection contract every other styled span
        // on this card upholds.
        lines.push(Line::from(Span::styled(
            theme::audit_indicator_label(entry.indicator),
            style.patch(theme::audit_indicator_style(entry.indicator)),
        )));
    }
    if let Some(indicator) = badges.lane_run_status.get(&ticket.key) {
        lines.push(Line::from(Span::styled(
            theme::run_indicator_label(*indicator),
            style.patch(theme::run_indicator_style(*indicator)),
        )));
    }
    if let Some((label, badge_style)) = bot_watch_badge(badges, &ticket.key) {
        lines.push(Line::from(Span::styled(label, style.patch(badge_style))));
    }
    if let Some(entry) = badges.cleanup_status.get(&ticket.key) {
        lines.push(Line::from(Span::styled(
            theme::cleanup_indicator_label(entry.indicator),
            style.patch(theme::cleanup_indicator_style(entry.indicator)),
        )));
    }
    if let Some(badge) = badges.auto_review_status.get(&ticket.key) {
        lines.push(Line::from(Span::styled(
            theme::auto_review_badge_label(badge),
            style.patch(theme::auto_review_indicator_style(badge.indicator)),
        )));
    }

    let paragraph = Paragraph::new(lines).style(style).block(block);
    frame.render_widget(paragraph, area);
}

/// The assignee line shown on a card when the active filter isn't `Me`:
/// `Assignee: <display name>`, or `Assignee: Unassigned` when the ticket has
/// no assignee.
fn assignee_line(ticket: &TicketSummary) -> String {
    format!(
        "Assignee: {}",
        ticket.assignee.as_deref().unwrap_or("Unassigned")
    )
}

/// The rendered height of `ticket`'s card at `content_width`: its wrapped,
/// capped summary plus top/bottom border rows, plus one more row each for
/// the epic line (when `ticket.epic` is set), the assignee line (when
/// `show_assignee` is set), the audit badge line (when `ticket.key` has an
/// entry in `badges.audit_status`), the lane-run badge line (when it has
/// an entry in `badges.lane_run_status`), the bot-watch badge line (when
/// [`bot_watch_badge`] yields one), the bugbot-cleanup badge line (when it
/// has an entry in `badges.cleanup_status`), and the auto-review badge line
/// (when it has an entry in `badges.auto_review_status`) -- every badge
/// line can render on the same card at once.
fn card_height(
    ticket: &TicketSummary,
    content_width: usize,
    show_assignee: bool,
    badges: &BoardBadges,
) -> u16 {
    let lines = wrapped_summary(&ticket.summary, content_width).len() as u16;
    let epic_row = if ticket.epic.is_some() { 1 } else { 0 };
    let assignee_row = if show_assignee { 1 } else { 0 };
    let audit_row = if badges.audit_status.contains_key(&ticket.key) {
        1
    } else {
        0
    };
    let lane_run_row = if badges.lane_run_status.contains_key(&ticket.key) {
        1
    } else {
        0
    };
    let bot_watch_row = if bot_watch_badge(badges, &ticket.key).is_some() {
        1
    } else {
        0
    };
    let cleanup_row = if badges.cleanup_status.contains_key(&ticket.key) {
        1
    } else {
        0
    };
    let auto_review_row = if badges.auto_review_status.contains_key(&ticket.key) {
        1
    } else {
        0
    };
    lines
        + epic_row
        + assignee_row
        + audit_row
        + lane_run_row
        + bot_watch_row
        + cleanup_row
        + auto_review_row
        + CARD_BORDER_ROWS
}

/// Word-wrap `summary` to `width` columns, hard-breaking any single word
/// longer than `width`, then cap the result at [`MAX_SUMMARY_LINES`] lines,
/// truncating the last line with a trailing `…` if anything was cut.
fn wrapped_summary(summary: &str, width: usize) -> Vec<String> {
    cap_lines(wrap_text(summary, width), width)
}

/// Greedy word-wrap of `text` to `width` columns (character count, not
/// display width). Words longer than `width` are hard-broken across lines.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();

    for word in text.split_whitespace() {
        let word_chars: Vec<char> = word.chars().collect();
        let mut remaining: &[char] = &word_chars;
        loop {
            if remaining.is_empty() {
                break;
            }
            if current.is_empty() && remaining.len() > width {
                let (head, tail) = remaining.split_at(width);
                lines.push(head.iter().collect());
                remaining = tail;
                continue;
            }
            let needed = if current.is_empty() {
                remaining.len()
            } else {
                current.chars().count() + 1 + remaining.len()
            };
            if needed <= width {
                if !current.is_empty() {
                    current.push(' ');
                }
                current.push_str(&remaining.iter().collect::<String>());
                remaining = &[];
            } else {
                lines.push(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Truncate `lines` to [`MAX_SUMMARY_LINES`], ellipsizing the last line if
/// anything was cut.
fn cap_lines(lines: Vec<String>, width: usize) -> Vec<String> {
    if lines.len() <= MAX_SUMMARY_LINES {
        return lines;
    }
    let width = width.max(1);
    let mut capped: Vec<String> = lines.into_iter().take(MAX_SUMMARY_LINES).collect();
    let last = capped.last_mut().expect("MAX_SUMMARY_LINES is non-zero");
    let mut chars: Vec<char> = last.chars().collect();
    let keep = width.saturating_sub(1);
    if chars.len() > keep {
        chars.truncate(keep);
    }
    let mut truncated: String = chars.into_iter().collect();
    truncated.push('…');
    *last = truncated;
    capped
}

/// The range of ticket indices to render so that `selected` is fully
/// visible within `available` rows.
///
/// Starts from the top of the column and, if the selected card wouldn't
/// fully fit, advances the start forward just enough that it does (a
/// standard "scroll to keep the cursor visible" viewport). Once the start is
/// fixed, the range is extended forward to fill any remaining space with
/// subsequent cards.
fn visible_card_range(heights: &[u16], selected: usize, available: u16) -> std::ops::Range<usize> {
    if heights.is_empty() {
        return 0..0;
    }
    let selected = selected.min(heights.len() - 1);

    let mut start = 0usize;
    while start < selected {
        let sum: u16 = heights[start..=selected].iter().sum();
        if sum <= available {
            break;
        }
        start += 1;
    }

    let mut end = start;
    let mut used = 0u16;
    for height in &heights[start..] {
        if end > start && used + height > available {
            break;
        }
        used += height;
        end += 1;
        if used >= available {
            break;
        }
    }
    // Always show at least the selected card, even if it alone overflows
    // `available` (a terminal too short for a full card).
    end = end.max(selected + 1);

    start..end
}

/// The priority (stack-rank) screen: every open ticket in the project as a
/// single vertical list, in Jira backlog rank order. Each row shows its rank
/// position, key, status, assignee, and summary. The grabbed row (if any)
/// carries a leading marker distinguishing it from a merely-highlighted row.
fn draw_rank_list(frame: &mut Frame, app: &App, area: Rect) {
    let title = if app.is_rank_grabbed() {
        "Priority (grabbed - j/k move, Enter/Space drop, Esc cancel)"
    } else {
        "Priority"
    };

    let items: Vec<ListItem> = app
        .rank_tickets
        .iter()
        .enumerate()
        .map(|(index, ticket)| {
            let grabbed = app.rank_grab_origin.is_some() && app.rank_selected == index;
            let marker_span = if grabbed {
                Span::styled("><", theme::GRABBED_MARKER)
            } else {
                Span::raw("  ")
            };
            let assignee = ticket.assignee.as_deref().unwrap_or("Unassigned");
            let key_span = Span::styled(
                format!(" {:>3}. {}", index + 1, ticket.key),
                theme::CARD_KEY,
            );
            let rest_span = Span::raw(format!(
                "  [{}]  {}  {}",
                ticket.status, assignee, ticket.summary
            ));
            ListItem::new(Line::from(vec![marker_span, key_span, rest_span]))
        })
        .collect();

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(title))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    if !app.rank_tickets.is_empty() {
        state.select(Some(app.rank_selected.min(app.rank_tickets.len() - 1)));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

/// [`Screen::MergeQueue`] (GitHub issue #247): per scope, a header naming
/// the scope and its merge epic, then its queued tickets in merge order,
/// each with how it got there (`manual`/`autopilot`) and what it is doing
/// ([`crate::work::auto_merge::RowState`]). Only ticket rows are
/// selectable; the grabbed row carries the same `><` marker as
/// [`Screen::Rank`].
fn draw_merge_queue(frame: &mut Frame, app: &App, area: Rect) {
    let view = &app.merge_queue_view;
    let title = if view.is_grabbed() {
        "Merge queue (grabbed - j/k move, Enter/Space drop, Esc cancel)"
    } else {
        "Merge queue"
    };
    let block = Block::default().borders(Borders::ALL).title(title);
    if let Some(err) = &view.error {
        let text = format!("could not read the merge queue: {err}");
        frame.render_widget(Paragraph::new(text).block(block), area);
        return;
    }
    if view.scopes.is_empty() {
        let text = "No merge queue here yet. Press + on a ticket to queue it.";
        frame.render_widget(Paragraph::new(text).block(block), area);
        return;
    }

    let mut items: Vec<ListItem> = Vec::new();
    let mut selected_item = None;
    let mut flat_index = 0;
    for scope in &view.scopes {
        let epic = match &scope.merge_epic {
            Some(epic) => format!("  merge epic {epic}"),
            None => "  no merge epic".to_string(),
        };
        items.push(ListItem::new(Line::from(vec![
            Span::styled(scope.scope.clone(), theme::CARD_KEY),
            Span::styled(epic, theme::DIM),
        ])));
        if scope.rows.is_empty() {
            items.push(ListItem::new(Line::from(Span::styled(
                "     nothing queued",
                theme::DIM,
            ))));
        }
        for (index, row) in scope.rows.iter().enumerate() {
            let selected = flat_index == view.selected;
            if selected {
                selected_item = Some(items.len());
            }
            let marker = if selected && view.is_grabbed() {
                Span::styled("><", theme::GRABBED_MARKER)
            } else {
                Span::raw("  ")
            };
            items.push(ListItem::new(Line::from(vec![
                marker,
                Span::styled(
                    format!(" {:>3}. {}", index + 1, row.ticket),
                    theme::CARD_KEY,
                ),
                Span::raw(format!("  {:<9}  {}", row.source.as_str(), row.state)),
            ])));
            flat_index += 1;
        }
    }

    let list = List::new(items)
        .block(block)
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default();
    state.select(selected_item);
    frame.render_stateful_widget(list, area, &mut state);
}

/// [`Screen::Retro`]: a flat list of shipped tickets awaiting a verdict, one
/// per row, showing each ticket's key, its latest lane run's cost and model
/// mix (or `no run` when it never had one -- see
/// [`crate::tui::app::RetroRunInfo`]'s doc comment for why that's kept
/// visually distinct from a `$0.00` run), and its summary. An empty list
/// renders as a plain "caught up" message rather than an empty bordered box,
/// since an empty retro board is the steady state this screen is meant to
/// reach, not an error or a loading state.
fn draw_retro_list(frame: &mut Frame, app: &App, area: Rect) {
    if app.retro_tickets.is_empty() {
        let paragraph = Paragraph::new("Nothing awaiting a retro verdict -- you're caught up.")
            .block(Block::default().borders(Borders::ALL).title("Retro"));
        frame.render_widget(paragraph, area);
        return;
    }

    let items: Vec<ListItem> = app
        .retro_tickets
        .iter()
        .map(|ticket| {
            let key_span = Span::styled(format!(" {}", ticket.key), theme::CARD_KEY);
            let run_span = match &ticket.run {
                None => Span::styled("  no run".to_string(), theme::DIM),
                Some(run) => {
                    let cost = run
                        .cost_usd
                        .map(|cost| format!("${cost:.2}"))
                        .unwrap_or_else(|| "pending".to_string());
                    let model = run.model_summary.as_deref().unwrap_or("no model usage");
                    Span::raw(format!("  {cost}  {model}"))
                }
            };
            let summary_span = Span::raw(format!("  {}", ticket.summary));
            ListItem::new(Line::from(vec![key_span, run_span, summary_span]))
        })
        .collect();

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title("Retro"))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    state.select(Some(app.retro_selected.min(app.retro_tickets.len() - 1)));
    frame.render_stateful_widget(list, area, &mut state);
}

/// The display label for a [`RetroSeverity`], for
/// [`draw_retro_severity_picker`]'s option list.
fn retro_severity_label(severity: RetroSeverity) -> &'static str {
    match severity {
        RetroSeverity::Minor => "Minor",
        RetroSeverity::Major => "Major",
        RetroSeverity::Critical => "Critical",
    }
}

/// A centered floating window listing [`RETRO_SEVERITIES`], for the defect
/// flow's severity step ([`Msg::RetroDefectStart`]). Structurally identical
/// to [`draw_lane_picker`] -- synchronous, fixed options, no "active" marker.
///
/// [`Msg::RetroDefectStart`]: crate::tui::app::Msg::RetroDefectStart
fn draw_retro_severity_picker(frame: &mut Frame, app: &App) {
    let area = centered_rect(40, 30, frame.area());
    frame.render_widget(Clear, area);

    let items: Vec<ListItem> = RETRO_SEVERITIES
        .iter()
        .map(|severity| ListItem::new(format!("  {}", retro_severity_label(*severity))))
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title("Severity")),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    state.select(Some(
        app.retro_severity_selected.min(RETRO_SEVERITIES.len() - 1),
    ));
    frame.render_stateful_widget(list, area, &mut state);
}

/// A centered floating window for the defect flow's optional note step
/// ([`Msg::RetroSeverityPickerSelect`]): a single line of free text built up
/// character by character (see `Msg::RetroNoteChar`/`Backspace`), `Enter` to
/// submit (empty is fine -- no note gets recorded), `Esc` to cancel the whole
/// defect flow.
///
/// [`Msg::RetroSeverityPickerSelect`]: crate::tui::app::Msg::RetroSeverityPickerSelect
fn draw_retro_note_entry(frame: &mut Frame, app: &App) {
    let area = centered_rect(50, 30, frame.area());
    frame.render_widget(Clear, area);

    let lines = vec![
        Line::from(app.retro_note_draft.clone()),
        Line::from(""),
        Line::from(Span::styled(
            "Enter to submit (blank = no note), Esc to cancel",
            theme::DIM,
        )),
    ];
    let paragraph = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title("Note (optional)")),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, area);
}

/// [`Screen::Overview`] (GitHub issue #83, ADR-0009): a one-line-per-project
/// counts strip above the attention queue, one row per `(scope, ticket)` in
/// [`App::overview_rows`]' order (already the queue order).
fn draw_overview(frame: &mut Frame, app: &App, area: Rect) {
    let strip = project_strip_lines(app);
    let strip_height = u16::try_from(strip.len().max(1))
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let [header_area, strip_area, queue_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(strip_height),
            Constraint::Min(0),
        ])
        .areas(area);

    let autopilot_on = app.autopilot.iter().filter(|status| status.enabled).count();
    frame.render_widget(
        system_header_line(app.system_header.as_ref(), autopilot_on),
        header_area,
    );

    let block = |title: &'static str| {
        Block::default()
            .borders(Borders::ALL)
            .title(bold_title(title))
    };

    if app.overview_rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled("Nothing in flight", theme::DIM)).block(block("Projects")),
            strip_area,
        );
        frame.render_widget(block("Attention"), queue_area);
        return;
    }

    let strip: Vec<Line> = strip.into_iter().map(Line::from).collect();
    frame.render_widget(Paragraph::new(strip).block(block("Projects")), strip_area);

    if app.overview_layout == OverviewLayout::Columns {
        draw_overview_columns(frame, app, queue_area);
        return;
    }

    let project_width = column_width(
        app.overview_rows
            .iter()
            .map(|r| project_label(&r.key.scope)),
    );
    let ticket_width = column_width(app.overview_rows.iter().map(|r| r.key.ticket.as_str()));
    let stage_width = column_width(app.overview_rows.iter().map(|r| stage_label(r.stage)));
    let items: Vec<ListItem> = app
        .overview_rows
        .iter()
        .map(|row| {
            let run = match (&row.kind, row.run_status) {
                (Some(kind), Some(status)) => format!("{kind} {}", status.as_str()),
                _ => "-".to_string(),
            };
            let mut spans = vec![
                Span::styled(
                    format!(" {:<stage_width$}", stage_label(row.stage)),
                    theme::stage_style(row.stage),
                ),
                Span::raw(format!(
                    "  {:<project_width$}  ",
                    project_label(&row.key.scope)
                )),
                Span::styled(row.key.ticket.clone(), theme::CARD_KEY),
                // A fixed two-cell slot for the batch-merge glyph (GitHub
                // issue #88), so queued rows stay aligned with the rest.
                if app.overview_merge_queue.contains_key(&row.key) {
                    Span::styled(
                        format!(" {}", theme::MERGE_QUEUED_GLYPH),
                        theme::MERGE_QUEUED,
                    )
                } else {
                    Span::raw("  ")
                },
                Span::raw(" ".repeat(ticket_width.saturating_sub(row.key.ticket.chars().count()))),
                Span::styled(
                    format!("{run}  {}", format_age(row.stage_age_secs)),
                    theme::DIM,
                ),
            ];
            if row.pr_url.is_some() {
                spans.push(Span::styled("  PR", theme::DIM));
            }
            if let Some(fixes) = fix_rounds_label(row.fix_rounds) {
                spans.push(Span::styled(format!("  {fixes}"), theme::DIM));
            }
            if let Some(round) = &row.auto_review_round {
                spans.push(Span::styled(
                    format!("  review {round}"),
                    auto_review_style(round),
                ));
            }
            if let Some(import) = &row.review_import {
                spans.push(Span::styled(
                    format!("  gh {import}"),
                    auto_review_style(import),
                ));
            }
            if row.awaiting_reply {
                spans.push(Span::styled("  chat?", theme::AWAITING_INPUT));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items)
        .block(block("Attention"))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default();
    state.select(Some(app.overview_selected.min(app.overview_rows.len() - 1)));
    frame.render_stateful_widget(list, queue_area, &mut state);
}

/// An overview row's fix-round count (GitHub issue #119), e.g. `2 fixes`;
/// `None` for a ticket that has had no `review-fix` pass.
fn fix_rounds_label(fix_rounds: usize) -> Option<String> {
    match fix_rounds {
        0 => None,
        1 => Some("1 fix".to_string()),
        n => Some(format!("{n} fixes")),
    }
}

/// An overview row's auto-review round detail (GitHub issue #124): drawn
/// as a warning once the loop stopped short of clean (`capped` or
/// `fix-failed`), dim otherwise.
fn auto_review_style(round: &str) -> Style {
    if round.ends_with("capped") || round.ends_with("fix-failed") {
        theme::STALE_MARKER
    } else {
        theme::DIM
    }
}

/// The overview's system header (GitHub issue #86): the
/// [`SystemHeader::summary`] line, dim normally and drawn as a warning when
/// [`SystemHeader::launch_blocked`] says a new lane would be refused.
/// When `autopilot_on` scopes have autopilot on (GitHub issue #116), the
/// line ends with that count; each scope's detail is on its strip line.
fn system_header_line(header: Option<&SystemHeader>, autopilot_on: usize) -> Paragraph<'static> {
    let mut spans = vec![match header {
        None => Span::styled(" sampling system…", theme::DIM),
        Some(header) if header.launch_blocked() => {
            Span::styled(format!(" {}", header.summary()), theme::STALE_MARKER)
        }
        Some(header) => Span::styled(format!(" {}", header.summary()), theme::DIM),
    }];
    if autopilot_on > 0 {
        spans.push(Span::styled(
            format!(" · autopilot on: {autopilot_on}"),
            theme::DIM,
        ));
    }
    Paragraph::new(Line::from(spans))
}

/// [`OverviewLayout::Columns`] (GitHub issue #85, ADR-0009 layout 1): one
/// bordered column per [`LIFECYCLE_COLUMNS`] stage, always all of them,
/// each a list of two-line cards (ticket and project, then run and age) in
/// queue order. The selected row's column gets the selected border.
fn draw_overview_columns(frame: &mut Frame, app: &App, area: Rect) {
    let count = LIFECYCLE_COLUMNS.len() as u32;
    let areas = Layout::default()
        .direction(Direction::Horizontal)
        .constraints((0..count).map(|_| Constraint::Ratio(1, count)))
        .split(area);
    let selected_stage = app.selected_overview_row().map(|row| row.stage);

    for (stage, &column_area) in LIFECYCLE_COLUMNS.iter().zip(areas.iter()) {
        let indices = app.overview_rows_in_stage(*stage);
        let label = stage_label(*stage);
        let mut chars = label.chars();
        let title = chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect::<String>())
            .unwrap_or_default();
        let is_selected_column = selected_stage == Some(*stage);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Line::from(Span::styled(
                format!("{title} ({})", indices.len()),
                theme::stage_style(*stage).add_modifier(Modifier::BOLD),
            )))
            .border_style(if is_selected_column {
                theme::SELECTED_COLUMN_BORDER
            } else {
                Style::default()
            });

        let items: Vec<ListItem> = indices
            .iter()
            .map(|&i| {
                let row = &app.overview_rows[i];
                let run = match (&row.kind, row.run_status) {
                    (Some(kind), Some(status)) => format!("{kind} {}", status.as_str()),
                    _ => "-".to_string(),
                };
                let mut detail = format!("{run}  {}", format_age(row.stage_age_secs));
                if row.pr_url.is_some() {
                    detail.push_str("  PR");
                }
                if let Some(fixes) = fix_rounds_label(row.fix_rounds) {
                    detail.push_str(&format!("  {fixes}"));
                }
                if let Some(round) = &row.auto_review_round {
                    detail.push_str(&format!("  review {round}"));
                }
                if let Some(import) = &row.review_import {
                    detail.push_str(&format!("  gh {import}"));
                }
                if row.awaiting_reply {
                    detail.push_str("  chat?");
                }
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(row.key.ticket.clone(), theme::CARD_KEY),
                        Span::raw(format!(" {}", project_label(&row.key.scope))),
                    ]),
                    Line::from(Span::styled(detail, theme::DIM)),
                ])
            })
            .collect();

        let list = List::new(items)
            .block(block)
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default();
        if is_selected_column {
            state.select(indices.iter().position(|&i| i == app.overview_selected));
        }
        frame.render_stateful_widget(list, column_area, &mut state);
    }
}

/// The overview's project strip: one `"{project}  {counts}"` line per scope,
/// sorted by scope, labels padded to a common width. Counts list each stage
/// the project has rows in, in queue order, e.g. `1 needs input · 2 running`.
/// A scope with autopilot on ends with its autopilot summary (GitHub issue
/// #116).
fn project_strip_lines(app: &App) -> Vec<String> {
    let rows = &app.overview_rows;
    let mut by_scope: std::collections::BTreeMap<&str, Vec<Stage>> =
        std::collections::BTreeMap::new();
    for row in rows {
        by_scope.entry(&row.key.scope).or_default().push(row.stage);
    }
    let width = column_width(by_scope.keys().map(|scope| project_label(scope)));
    by_scope
        .into_iter()
        .map(|(scope, mut stages)| {
            stages.sort();
            let mut counts: Vec<(Stage, usize)> = Vec::new();
            for stage in stages {
                match counts.last_mut() {
                    Some((last, n)) if *last == stage => *n += 1,
                    _ => counts.push((stage, 1)),
                }
            }
            let counts: Vec<String> = counts
                .into_iter()
                .map(|(stage, n)| format!("{n} {}", stage_label(stage)))
                .collect();
            let line = format!("{:<width$}  {}", project_label(scope), counts.join(" · "));
            let on = crate::tui::autopilot::status_for(app, scope).is_some_and(|s| s.enabled);
            match crate::tui::autopilot::summary_for(app, scope) {
                Some(summary) if on => format!("{line}  · {summary}"),
                _ => line,
            }
        })
        .collect()
}

/// The overview's short name for a stage.
fn stage_label(stage: Stage) -> &'static str {
    match stage {
        Stage::NeedsInput => "needs input",
        Stage::AwaitingReview => "awaiting review",
        Stage::ReadyToMerge => "ready to merge",
        Stage::NeedsReview => "needs review",
        Stage::Conflicted => "conflicted",
        Stage::Stuck => "stuck",
        Stage::Running => "running",
        Stage::NotStarted => "not started",
    }
}

/// A scope's short project name for the overview: the repo of a
/// `github:owner/repo` scope, the project key of a `jira:url:KEY` scope,
/// `(unscoped)` for a row with no project ([`crate::runs::is_unscoped`]),
/// and anything else as-is.
fn project_label(scope: &str) -> &str {
    if crate::runs::is_unscoped(scope) {
        return "(unscoped)";
    }
    if let Some(repo) = scope.strip_prefix("github:") {
        return repo.rsplit('/').next().unwrap_or(repo);
    }
    if scope.starts_with("jira:") {
        return scope.rsplit(':').next().unwrap_or(scope);
    }
    scope
}

/// The display width of the widest of `values`, for padding a column.
fn column_width<'a>(values: impl Iterator<Item = &'a str>) -> usize {
    values.map(|v| v.chars().count()).max().unwrap_or(0)
}

/// How many seconds without a heartbeat before a running card is marked
/// stale with a leading `!`, and before [`Screen::Overview`] counts a
/// running ticket as stuck. Matches `tm runs reap`'s reasoning, though not
/// its default threshold: this is purely a visual warning, not a reap
/// decision.
pub const STALE_HEARTBEAT_SECS: i64 = 600;

/// The runs kanban board: one bordered column per [`RUN_COLUMNS`] entry,
/// always all six, even when empty.
fn draw_runs_board(frame: &mut Frame, app: &App, area: Rect) {
    let column_count = RUN_COLUMNS.len() as u32;
    let constraints: Vec<Constraint> = (0..column_count)
        .map(|_| Constraint::Ratio(1, column_count))
        .collect();
    let areas = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(area);

    for (index, status) in RUN_COLUMNS.iter().enumerate() {
        let cards = app.runs_in_col(index);
        let is_selected_column = index == app.runs_selected_col;
        let selected_row = is_selected_column.then_some(app.runs_selected_row);
        draw_run_column(frame, areas[index], *status, &cards, selected_row);
    }
}

/// One column of the runs board: a bordered, titled stack of run cards.
fn draw_run_column(
    frame: &mut Frame,
    area: Rect,
    status: RunStatus,
    cards: &[&RunCard],
    selected_row: Option<usize>,
) {
    let title_style = theme::run_status_style(status).add_modifier(Modifier::BOLD);
    let title = Line::from(Span::styled(
        format!("{status:?} ({})", cards.len()),
        title_style,
    ));
    let border_style = if selected_row.is_some() {
        theme::SELECTED_COLUMN_BORDER
    } else {
        Style::default()
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border_style);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if cards.is_empty() || inner.width == 0 || inner.height == 0 {
        return;
    }

    let constraints: Vec<Constraint> = cards.iter().map(|_| Constraint::Length(3)).collect();
    let card_areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    for (index, card) in cards.iter().enumerate() {
        let is_selected = selected_row == Some(index);
        draw_run_card(frame, card_areas[index], card, is_selected);
    }
}

/// One run's card: three lines (ticket, lane, age/last-event), reversed when
/// selected. A running card whose heartbeat is older than
/// [`STALE_HEARTBEAT_SECS`] gets a trailing red `!` on its ticket line. A
/// card whose run is awaiting input (see
/// [`crate::runs::is_awaiting_input`]) gets a trailing bold-yellow
/// ` waiting` badge on its lane line.
fn draw_run_card(frame: &mut Frame, area: Rect, card: &RunCard, is_selected: bool) {
    let style = if is_selected {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
    };

    let stale = card.status == RunStatus::Running
        && card
            .heartbeat_age_secs
            .is_some_and(|age| age > STALE_HEARTBEAT_SECS);

    let mut ticket_spans = vec![Span::styled(
        card.ticket.clone(),
        style.patch(theme::CARD_KEY),
    )];
    if stale {
        ticket_spans.push(Span::styled(" !", style.patch(theme::STALE_MARKER)));
    }

    let last_event = match (&card.last_event_kind, card.last_event_age_secs) {
        (Some(kind), Some(age)) => format!("{kind} {}", format_age(age)),
        _ => "-".to_string(),
    };

    let mut lane_line = card.lane.clone();
    if let Some(checklist) = &card.checklist {
        lane_line = format!(
            "{lane_line}  {}/{}",
            checklist.done_count(),
            checklist.items.len()
        );
    }
    let mut lane_spans = vec![Span::styled(lane_line, style)];
    if let Some(badge) = theme::kind_badge(&card.kind) {
        lane_spans.push(Span::styled(badge.content, style.patch(badge.style)));
    }
    if card.awaiting_input {
        lane_spans.push(Span::styled(" waiting", style.patch(theme::AWAITING_INPUT)));
    }

    let lines = vec![
        Line::from(ticket_spans),
        Line::from(lane_spans),
        Line::from(Span::styled(
            format!("{} · {last_event}", format_age(card.age_secs)),
            style.patch(theme::DIM),
        )),
    ];

    frame.render_widget(Paragraph::new(lines).style(style), area);
}

/// Fixed height (in rows) of the run-detail window's middle row -- the
/// side-by-side Usage/Checklist panels. Each panel's border consumes the top
/// and bottom row, leaving `MIDDLE_ROW_HEIGHT - 2` for content before
/// [`truncate_lines`] kicks in.
const MIDDLE_ROW_HEIGHT: u16 = 8;

/// A centered floating window (~90% wide, ~80% tall) showing the selected
/// run's full detail and event timeline, drawn over the runs board (or, per
/// `docs/plans/board-run-detail.md`, the ticket board).
///
/// While `app.run_detail` is still loading (`None`), shows a placeholder
/// instead. Otherwise the window is a header grid (identity/timing/cost
/// facts, see [`draw_header_grid`]), a middle row of Usage/Checklist panels
/// (see [`draw_middle_row`]), and an events panel (see
/// [`draw_events_panel`]) that alone scrolls with `app.run_detail_scroll` --
/// the header and middle row are bounded summaries, the timeline isn't.
fn draw_run_detail_window(frame: &mut Frame, app: &App, runner: &dyn AgentRunner) {
    let area = centered_rect(90, 80, frame.area());
    frame.render_widget(Clear, area);

    let Some(detail) = &app.run_detail else {
        let paragraph = Paragraph::new("Loading...").block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title("Run detail")),
        );
        frame.render_widget(paragraph, area);
        return;
    };

    // fg-only accent (see theme.rs's doctrine): the run's status color on
    // both the outer border and its title, so the window carries the same
    // at-a-glance signal as the card badges that led here.
    let accent = theme::run_status_style(detail.status);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(accent)
        .title(Line::from(Span::styled(
            run_detail_title(detail),
            theme::BOLD.patch(accent),
        )));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chat_height = detail.chat.as_ref().map_or(0, chat_panel_height);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_grid_height(detail)),
            Constraint::Length(MIDDLE_ROW_HEIGHT),
            Constraint::Length(chat_height),
            Constraint::Min(0),
        ])
        .split(inner);

    draw_header_grid(frame, rows[0], detail);
    draw_middle_row(frame, rows[1], detail);
    if let Some(chat) = &detail.chat {
        draw_chat_panel(frame, rows[2], chat);
    }
    draw_events_panel(frame, rows[3], detail, app.run_detail_scroll, runner);
}

/// The most chat messages the run detail window shows; older ones scroll
/// off the top, so the panel never crowds out the event timeline.
const CHAT_PANEL_MAX_MESSAGES: usize = 6;

/// The chat panel's height: one row per shown message (at least one, for
/// the placeholder) plus the top and bottom border.
fn chat_panel_height(chat: &crate::work::thatch_chat::LaneChat) -> u16 {
    chat.messages.len().clamp(1, CHAT_PANEL_MAX_MESSAGES) as u16 + 2
}

/// The chat panel's content (GitHub issue #223): the newest
/// [`CHAT_PANEL_MAX_MESSAGES`] messages, oldest first, each as
/// `HH:MM:SS -> peer: body` for one the lane sent and `HH:MM:SS <- peer:
/// body` for one it received. Times are thatch's UTC timestamps; bodies
/// are flattened to one line.
fn chat_panel_lines(chat: &crate::work::thatch_chat::LaneChat) -> Vec<Line<'static>> {
    if chat.messages.is_empty() {
        return vec![Line::from(Span::styled("no messages", theme::DIM))];
    }
    let skip = chat.messages.len().saturating_sub(CHAT_PANEL_MAX_MESSAGES);
    chat.messages
        .iter()
        .skip(skip)
        .map(|message| {
            let (arrow, peer) = if message.from == chat.name {
                ("->", &message.to)
            } else {
                ("<-", &message.from)
            };
            let time = message.at.get(11..19).unwrap_or(&message.at);
            let body = message
                .body
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            Line::from(vec![
                Span::styled(format!("{time} {arrow} "), theme::DIM),
                Span::styled(format!("{peer}: "), theme::CARD_KEY),
                Span::raw(body),
            ])
        })
        .collect()
}

/// Draws the chat panel: bordered, titled `"Chat {name}"`, with an
/// `(awaiting reply)` marker while the lane has an unanswered message (see
/// [`crate::work::thatch_chat::awaiting_reply`]).
fn draw_chat_panel(frame: &mut Frame, area: Rect, chat: &crate::work::thatch_chat::LaneChat) {
    let mut title = vec![Span::styled(
        format!("Chat {}", chat.name),
        theme::SECTION_HEADER,
    )];
    if chat.awaiting_reply() {
        title.push(Span::styled(" (awaiting reply)", theme::AWAITING_INPUT));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Line::from(title));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(chat_panel_lines(chat)), inner);
}

/// The run-detail window's title: `Run {id}: {ticket}` for the common `lane`
/// kind, `Run {id}: {ticket} ({kind})` for everything else (`audit`,
/// `create`, `review-watch`, ...).
fn run_detail_title(detail: &crate::tui::app::RunDetail) -> String {
    if detail.kind == "lane" {
        format!("Run {}: {}", detail.id, detail.ticket)
    } else {
        format!("Run {}: {} ({})", detail.id, detail.ticket, detail.kind)
    }
}

/// One header-grid line: `"{label}: "` dim, `value` styled `value_style`.
fn label_value_line(label: &str, value: impl Into<String>, value_style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label}: "), theme::DIM),
        Span::styled(value.into(), value_style),
    ])
}

/// The header grid's identity column: lane, kind (colored via
/// [`theme::kind_style`]), and status (colored via
/// [`theme::run_status_style`], with the `(waiting)` marker computed exactly
/// as the pre-redesign window did).
fn identity_lines(detail: &crate::tui::app::RunDetail) -> Vec<Line<'static>> {
    let awaiting_input = crate::runs::is_awaiting_input(
        detail.status,
        detail.events.last().map(|event| event.kind.as_str()),
    );
    let mut status_spans = vec![
        Span::styled("status: ", theme::DIM),
        Span::styled(
            detail.status.as_str().to_string(),
            theme::run_status_style(detail.status),
        ),
    ];
    if awaiting_input {
        status_spans.push(Span::styled(" (waiting)", theme::AWAITING_INPUT));
    }
    vec![
        label_value_line("lane", detail.lane.clone(), Style::default()),
        label_value_line("kind", detail.kind.clone(), theme::kind_style(&detail.kind)),
        Line::from(status_spans),
    ]
}

/// The header grid's timing column: started (always present), ended and
/// turns (only when known).
fn timing_lines(detail: &crate::tui::app::RunDetail) -> Vec<Line<'static>> {
    let mut lines = vec![label_value_line(
        "started",
        detail.started_at.clone(),
        Style::default(),
    )];
    if let Some(ended_at) = &detail.ended_at {
        lines.push(label_value_line(
            "ended",
            ended_at.clone(),
            Style::default(),
        ));
    }
    if let Some(turns) = detail.num_turns {
        lines.push(label_value_line(
            "turns",
            turns.to_string(),
            Style::default(),
        ));
    }
    lines
}

/// The header grid's cost/process column: cost, memory, pid, session -- all
/// optional, omitted when absent.
fn cost_process_lines(detail: &crate::tui::app::RunDetail) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(cost) = detail.cost_usd {
        lines.push(label_value_line(
            "cost",
            format!("${cost:.2}"),
            Style::default(),
        ));
    }
    if let Some(mem) = memory_value(detail) {
        lines.push(label_value_line("mem", mem, Style::default()));
    }
    if let Some(pid) = detail.pid {
        lines.push(label_value_line("pid", pid.to_string(), Style::default()));
    }
    if let Some(session_id) = &detail.session_id {
        lines.push(label_value_line(
            "session",
            session_id.clone(),
            Style::default(),
        ));
    }
    lines
}

/// The run detail's `mem` value (GitHub issue #66): a live run's current
/// footprint with its peak so far, or a finished run's peak. `None` when
/// nothing was sampled.
fn memory_value(detail: &crate::tui::app::RunDetail) -> Option<String> {
    use crate::runs::footprint::format_bytes;
    let peak = detail.mem_peak_bytes?;
    match detail.mem_current_bytes {
        Some(current) if detail.status == crate::runs::RunStatus::Running => Some(format!(
            "{} (peak {})",
            format_bytes(current),
            format_bytes(peak)
        )),
        _ => Some(format!("peak {}", format_bytes(peak))),
    }
}

/// The header grid's full-width lines below the three columns: worktree
/// (always present), branch/pr/blocker (only when present) -- paths too long
/// for a column.
fn full_width_lines(detail: &crate::tui::app::RunDetail) -> Vec<Line<'static>> {
    let mut lines = vec![label_value_line(
        "worktree",
        detail.worktree.clone(),
        Style::default(),
    )];
    if let Some(branch) = &detail.branch {
        lines.push(label_value_line("branch", branch.clone(), Style::default()));
    }
    if let Some(pr_url) = &detail.pr_url {
        lines.push(label_value_line("pr", pr_url.clone(), Style::default()));
    }
    if let Some(blocker) = &detail.blocker {
        lines.push(label_value_line(
            "blocker",
            blocker.clone(),
            Style::default(),
        ));
    }
    lines
}

/// The header grid's total height: its tallest column plus the full-width
/// lines beneath it.
fn header_grid_height(detail: &crate::tui::app::RunDetail) -> u16 {
    let max_col = identity_lines(detail)
        .len()
        .max(timing_lines(detail).len())
        .max(cost_process_lines(detail).len());
    (max_col + full_width_lines(detail).len()) as u16
}

/// Draws the run-detail window's header: three side-by-side label-value
/// columns (identity, timing, cost/process; see [`identity_lines`],
/// [`timing_lines`], [`cost_process_lines`]) over full-width lines (see
/// [`full_width_lines`]).
fn draw_header_grid(frame: &mut Frame, area: Rect, detail: &crate::tui::app::RunDetail) {
    if area.height == 0 {
        return;
    }
    let identity = identity_lines(detail);
    let timing = timing_lines(detail);
    let cost = cost_process_lines(detail);
    let full_width = full_width_lines(detail);
    let grid_height = identity.len().max(timing.len()).max(cost.len()) as u16;

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(grid_height),
            Constraint::Length(full_width.len() as u16),
        ])
        .split(area);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
        ])
        .split(rows[0]);

    frame.render_widget(Paragraph::new(identity), cols[0]);
    frame.render_widget(Paragraph::new(timing), cols[1]);
    frame.render_widget(Paragraph::new(cost), cols[2]);
    frame.render_widget(Paragraph::new(full_width), rows[1]);
}

/// Truncates `lines` to `max_height` rows, replacing the last row with a dim
/// `"... +N more"` marker (ASCII dots, matching the house no-emoji rule) when
/// content overflows. A no-op when `lines` already fits or `max_height` is
/// `0` (nothing would be visible either way).
fn truncate_lines(lines: Vec<Line<'static>>, max_height: usize) -> Vec<Line<'static>> {
    let total = lines.len();
    if max_height == 0 || total <= max_height {
        return lines;
    }
    let keep = max_height - 1;
    let mut out: Vec<Line<'static>> = lines.into_iter().take(keep).collect();
    out.push(Line::from(Span::styled(
        format!("... +{} more", total - keep),
        theme::DIM,
    )));
    out
}

/// The Usage panel's content: model usage lines (if any), then agent usage
/// lines under an inline dim "Agent usage" sub-header, then the tool-counts
/// line (dim) if present. A dim placeholder when none of the three apply, so
/// the panel never collapses across refreshes.
fn usage_panel_lines(detail: &crate::tui::app::RunDetail) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(usage) = &detail.model_usage {
        for line in &usage.lines {
            lines.push(Line::from(line.clone()));
        }
    }
    if !detail.agent_usage.is_empty() {
        lines.push(Line::from(Span::styled("Agent usage", theme::DIM)));
        for line in &detail.agent_usage {
            lines.push(Line::from(line.clone()));
        }
    }
    if let Some(tools_line) = crate::runs::format_tool_counts(&detail.tool_counts) {
        lines.push(Line::from(Span::styled(tools_line, theme::DIM)));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled("no usage yet", theme::DIM)));
    }
    lines
}

/// Draws the Usage panel: bordered, titled with the model usage's label
/// (`"Model usage"` / `"Model usage (live)"`, see [`RunModelUsage`](
/// crate::tui::app::RunModelUsage)) when known, else the generic `"Usage"`.
fn draw_usage_panel(frame: &mut Frame, area: Rect, detail: &crate::tui::app::RunDetail) {
    let title = detail
        .model_usage
        .as_ref()
        .map(|usage| usage.label)
        .unwrap_or("Usage");
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(title, theme::SECTION_HEADER));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = truncate_lines(usage_panel_lines(detail), inner.height as usize);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The Checklist panel's content: `[x]`/`[ ]` items (green/dim, see
/// [`theme::CHECKLIST_DONE`]/[`theme::CHECKLIST_PENDING`]), or a dim
/// placeholder when there's no checklist or it's empty.
fn checklist_panel_lines(detail: &crate::tui::app::RunDetail) -> Vec<Line<'static>> {
    match &detail.checklist {
        Some(checklist) if !checklist.items.is_empty() => checklist
            .items
            .iter()
            .map(|item| {
                let (marker, item_style) = if item.done {
                    ("[x]", theme::CHECKLIST_DONE)
                } else {
                    ("[ ]", theme::CHECKLIST_PENDING)
                };
                Line::from(Span::styled(format!("{marker} {}", item.text), item_style))
            })
            .collect(),
        _ => vec![Line::from(Span::styled("no checklist", theme::DIM))],
    }
}

/// Draws the Checklist panel: bordered, titled `"Checklist {done}/{total}"`
/// when a checklist exists, else the bare `"Checklist"`.
fn draw_checklist_panel(frame: &mut Frame, area: Rect, detail: &crate::tui::app::RunDetail) {
    let title = match &detail.checklist {
        Some(checklist) => format!(
            "Checklist {}/{}",
            checklist.done_count(),
            checklist.items.len()
        ),
        None => "Checklist".to_string(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(title, theme::SECTION_HEADER));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = truncate_lines(checklist_panel_lines(detail), inner.height as usize);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Draws the run-detail window's middle row: the Usage and Checklist panels
/// side by side, ~50/50.
fn draw_middle_row(frame: &mut Frame, area: Rect, detail: &crate::tui::app::RunDetail) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);
    draw_usage_panel(frame, cols[0], detail);
    draw_checklist_panel(frame, cols[1], detail);
}

/// One event timeline line: timestamp (dim), kind (accented via
/// [`theme::event_kind_style`]), then the friendly detail from
/// [`crate::runs::format_event_detail`] (falling back to the raw detail
/// payload, then to nothing) -- the same fallback chain the pre-redesign
/// window used, just with the kind pulled into its own styled span.
fn event_line(event: &crate::tui::app::RunDetailEvent, runner: &dyn AgentRunner) -> Line<'static> {
    let detail_text =
        crate::runs::format_event_detail(&event.kind, event.detail.as_deref(), runner)
            .or_else(|| event.detail.clone());
    let mut spans = vec![
        Span::styled(event.at.clone(), theme::DIM),
        Span::raw("  "),
        Span::styled(event.kind.clone(), theme::event_kind_style(&event.kind)),
    ];
    if let Some(text) = detail_text {
        spans.push(Span::raw(format!("  {text}")));
    }
    Line::from(spans)
}

/// The events panel's content: the timeline, newest first, or a dim
/// `"(no events)"` placeholder.
fn event_lines(
    detail: &crate::tui::app::RunDetail,
    runner: &dyn AgentRunner,
) -> Vec<Line<'static>> {
    if detail.events.is_empty() {
        return vec![Line::from(Span::styled("(no events)", theme::DIM))];
    }
    detail
        .events
        .iter()
        .rev()
        .map(|event| event_line(event, runner))
        .collect()
}

/// Draws the run-detail window's Events panel: bordered, titled "Events",
/// scrolled by `scroll` -- the only part of the window that scrolls, per
/// `docs/plans/board-run-detail.md`'s "Overlay redesign" decision.
fn draw_events_panel(
    frame: &mut Frame,
    area: Rect,
    detail: &crate::tui::app::RunDetail,
    scroll: u16,
    runner: &dyn AgentRunner,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled("Events", theme::SECTION_HEADER));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let paragraph = Paragraph::new(event_lines(detail, runner)).scroll((scroll, 0));
    frame.render_widget(paragraph, inner);
}

/// A centered floating window (~80% wide, ~70% tall) showing the selected
/// ticket's full detail, drawn over the board: its status, its parent epic
/// (`Epic: <KEY>  <summary>`, omitted when it has none), its `Readiness:`
/// line (plus a hint naming the board's audit keys when it needs audit),
/// its URL, then its description.
fn draw_detail_window(frame: &mut Frame, app: &App) {
    let area = centered_rect(80, 70, frame.area());
    frame.render_widget(Clear, area);

    let title = match app.selected_ticket() {
        Some(ticket) => format!("[{}] {}", ticket.key, ticket.summary),
        None => "Detail".to_string(),
    };

    let text = match app.selected_ticket() {
        Some(ticket) => {
            let mut lines = vec![Line::from(vec![
                Span::styled("Status: ", theme::SECTION_HEADER),
                Span::styled(
                    ticket.status.clone(),
                    theme::ticket_status_style(&ticket.status_category),
                ),
            ])];
            if let Some(epic) = &ticket.epic {
                lines.push(Line::from(vec![
                    Span::styled("Epic: ", theme::SECTION_HEADER),
                    Span::raw(format!("{}  {}", epic.key, epic.summary)),
                ]));
            }
            lines.extend(readiness_lines(&ticket.readiness));
            lines.push(Line::from(Span::styled(ticket.url.clone(), theme::DIM)));
            lines.push(Line::from(""));
            // `split('\n')`, not `.lines()`: a trailing blank line in the
            // description (e.g. a trailing hardBreak) should still render as
            // an empty row rather than being silently dropped.
            lines.extend(
                ticket
                    .description
                    .split('\n')
                    .map(|segment| Line::from(segment.to_string())),
            );
            lines
        }
        None => vec![Line::from("No ticket selected")],
    };

    let paragraph = Paragraph::new(text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title(title)),
        )
        .wrap(Wrap { trim: false })
        .scroll((app.detail_scroll, 0));
    frame.render_widget(paragraph, area);
}

/// The detail overlay's `Readiness:` line: why the card carries its marker
/// (GitHub issue #193), in `tm ready`'s words. A needs-audit ticket gets a
/// second line naming the two board keys that clear the gate.
fn readiness_lines(readiness: &Readiness) -> Vec<Line<'static>> {
    let text = match readiness {
        Readiness::Ready => "ready".to_string(),
        Readiness::Stackable { blocker_key } => format!("stackable on {blocker_key}'s PR"),
        Readiness::NeedsAudit { reason } => format!("needs audit ({reason})"),
        Readiness::Blocked { .. } => format!(
            "blocked by {}",
            readiness.blocker_labels().unwrap_or_default().join(", ")
        ),
        Readiness::Unknown => "unknown (blockers could not be checked)".to_string(),
    };
    let mut lines = vec![Line::from(vec![
        Span::styled("Readiness: ", theme::SECTION_HEADER),
        Span::styled(text, theme::readiness_style(readiness)),
    ])];
    if matches!(readiness, Readiness::NeedsAudit { .. }) {
        lines.push(Line::from(Span::styled(
            "  Esc, then a audit session or Y mark audited",
            theme::DIM,
        )));
    }
    lines
}

/// A window title rendered bold, for every floating window's border title.
fn bold_title(title: impl Into<String>) -> Line<'static> {
    Line::from(Span::styled(title.into(), theme::BOLD))
}

/// A smaller centered floating window (~40% wide, ~40% tall), layered on top
/// of the detail window, listing the workflow transitions available on the
/// selected ticket.
fn draw_transition_window(frame: &mut Frame, app: &App) {
    let area = centered_rect(40, 40, frame.area());
    frame.render_widget(Clear, area);

    let items: Vec<ListItem> = app
        .transitions
        .iter()
        .map(|t| ListItem::new(t.name.clone()))
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title("Move to")),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    if !app.transitions.is_empty() {
        state.select(Some(app.transition_selected));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

/// A centered overlay listing every keybinding.
fn draw_help_overlay(frame: &mut Frame) {
    let area = centered_rect(80, 80, frame.area());
    let block = Block::default()
        .borders(Borders::ALL)
        .title(bold_title("Help"));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    // Two columns so the full board action set fits without clipping on a
    // short (24-row) terminal: navigation/general keys on the left, the
    // board's action keys on the right. The right column mirrors the
    // status-bar hint (`hint_for`) key-for-key -- see
    // `help_overlay_documents_every_board_action`.
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(inner);

    let navigation = vec![
        Line::from("j/k ↓/↑     move down / up"),
        Line::from("h/l ←/→     prev / next column"),
        Line::from("Enter       open / apply"),
        Line::from("Esc / q     back / quit"),
        Line::from("i or /      search cards+epics"),
        Line::from("  Enter keep, Esc clear"),
        Line::from("r           refresh tickets"),
        Line::from("o           open in browser"),
        Line::from("O           open Jira directly"),
        Line::from("Enter/Space grab/drop (rank view)"),
        Line::from("?           toggle this help"),
        Line::from("card key markers:"),
        Line::from("  ✓ ready  ✗ blocked  ? unknown"),
        Line::from("  ◐ stackable  ! needs audit"),
        // The `review:` badge (GitHub issue #153) is the one badge whose
        // states aren't self-explanatory. On a 24-row terminal this column
        // fills all 17 of the overlay's inner rows, so adding a line here
        // means removing one.
        Line::from("review: auto-review loop"),
        Line::from("  reviewing/clean/needs you"),
        Line::from("press any key to close"),
    ];
    let actions = vec![
        // Shared line: this column already fills a 24-row terminal.
        Line::from("f/e     filter assignee/epic"),
        Line::from("A       assign ticket"),
        Line::from("p       priority (rank) view"),
        Line::from("a/Y     audit / mark audited"),
        Line::from("s       attach session"),
        Line::from("m       manual session"),
        Line::from("w       work (autonomous run)"),
        Line::from("b       watch review bots"),
        // The column is at the overlay's 17 inner rows on a 24-row
        // terminal, so `C` shares the `c` line.
        Line::from("c/C     create / broadcast"),
        // Shares a row with `L`: the column is at its 17-row budget.
        Line::from("v/L     view run / run logs"),
        // Shares a row with `V`: the column is at its 17-row budget.
        Line::from("V / W   vdiff / walkthrough"),
        Line::from("F       apply review fixes"),
        Line::from("M/Space merge PR / merge batch"),
        Line::from("+/Q     merge queue / view"),
        Line::from("E       toggle epics view"),
        Line::from("R       retro verdict"),
        Line::from("P       toggle autopilot"),
    ];
    frame.render_widget(Paragraph::new(navigation), columns[0]);
    frame.render_widget(Paragraph::new(actions), columns[1]);
}

/// A centered floating window listing the board's assignee filter options
/// (`Me`, `Unassigned`, `Everyone`, then each assignable user). The currently
/// active filter is marked with a leading `*`. While assignable users are
/// still loading, a loading line is shown in place of the user options; if
/// the last fetch failed, the error is shown instead.
fn draw_filter_picker(frame: &mut Frame, app: &App) {
    let area = centered_rect(50, 50, frame.area());
    frame.render_widget(Clear, area);

    let options = app.filter_options();
    let mut items: Vec<ListItem> = options
        .iter()
        .map(|option| {
            let line = if option == &app.filter {
                Line::from(vec![
                    Span::styled("* ", theme::ACTIVE_FILTER_MARKER),
                    Span::raw(option.label()),
                ])
            } else {
                Line::from(format!("  {}", option.label()))
            };
            ListItem::new(line)
        })
        .collect();

    if app.assignable_users.is_none() {
        match &app.filter_picker_error {
            Some(err) => items.push(ListItem::new(format!("Error: {err}"))),
            None => items.push(ListItem::new("Loading users...")),
        }
    }

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title("Filter: assignee")),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    if !options.is_empty() {
        state.select(Some(app.filter_picker_selected.min(options.len() - 1)));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

/// A centered floating window listing the board's epic filter options
/// (GitHub issue #199): `All epics`, `No epic`, then each epic on the loaded
/// cards as `KEY  Title`. The active choice is marked with a leading `*`,
/// like [`draw_filter_picker`]. The board scope's autopilot priority epic
/// (GitHub issue #237), set with `P`, is marked `(autopilot)`, and its
/// merge epic (GitHub issue #247), set with `m`, `(merge)`, apart from the
/// view filter.
fn draw_epic_picker(frame: &mut Frame, app: &App) {
    let area = centered_rect(50, 50, frame.area());
    frame.render_widget(Clear, area);

    let options = app.epic_options();
    let autopilot_epic = app.autopilot_epic();
    let merge_epic = app.merge_epic();
    let items: Vec<ListItem> = options
        .iter()
        .map(|option| {
            let marker = if option == &app.epic_filter {
                Span::styled("* ", theme::ACTIVE_FILTER_MARKER)
            } else {
                Span::raw("  ")
            };
            let mut spans = vec![marker, Span::raw(option.label().trim_end().to_string())];
            if let EpicFilter::Epic(epic) = option
                && autopilot_epic == Some(epic.key.as_str())
            {
                spans.push(Span::styled("  (autopilot)", theme::ACTIVE_FILTER_MARKER));
            }
            if let EpicFilter::Epic(epic) = option
                && merge_epic == Some(epic.key.as_str())
            {
                spans.push(Span::styled("  (merge)", theme::ACTIVE_FILTER_MARKER));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title("Filter: epic  P autopilot  m merge")),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    state.select(Some(app.epic_picker_selected.min(options.len() - 1)));
    frame.render_stateful_widget(list, area, &mut state);
}

/// A centered floating window listing the board assign picker's options
/// (`Me`, `Unassign`, then each cached assignable user) for the ticket named
/// in the title, `app.assign_picker_key`. The option matching the card's
/// *current* assignee is marked with a leading `*` -- a [`AssignChoice::User`]
/// whose display name equals the card's assignee, or `Unassign` when the
/// card has none -- mirroring [`draw_filter_picker`]'s active-filter marker.
/// While assignable users are still loading, a loading line is shown in
/// place of the user options; if the last fetch failed, the error is shown
/// instead.
///
/// [`AssignChoice::User`]: crate::tui::app::AssignChoice::User
fn draw_assign_picker(frame: &mut Frame, app: &App) {
    let area = centered_rect(50, 50, frame.area());
    frame.render_widget(Clear, area);

    let key = app.assign_picker_key.as_deref();
    let title = match key {
        Some(key) => format!("Assign: {key}"),
        None => "Assign".to_string(),
    };
    let current_assignee = key.and_then(|key| {
        app.columns
            .iter()
            .flat_map(|column| &column.tickets)
            .find(|ticket| ticket.key == key)
            .map(|ticket| ticket.assignee.clone())
    });

    let options = app.assign_options();
    let mut items: Vec<ListItem> = options
        .iter()
        .map(|option| {
            let is_current = match (&current_assignee, option) {
                (Some(Some(assignee)), AssignChoice::User(user)) => &user.display_name == assignee,
                (Some(None), AssignChoice::Unassign) => true,
                _ => false,
            };
            let line = if is_current {
                Line::from(vec![
                    Span::styled("* ", theme::ACTIVE_FILTER_MARKER),
                    Span::raw(option.label()),
                ])
            } else {
                Line::from(format!("  {}", option.label()))
            };
            ListItem::new(line)
        })
        .collect();

    if app.assignable_users.is_none() {
        match &app.assign_picker_error {
            Some(err) => items.push(ListItem::new(format!("Error: {err}"))),
            None => items.push(ListItem::new("Loading users...")),
        }
    }

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title(title)),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    if !options.is_empty() {
        state.select(Some(app.assign_picker_selected.min(options.len() - 1)));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

/// A centered floating window listing the board's repo-compatible
/// `[work.lanes]` names (`app.lane_names`, in `BTreeMap` order), for
/// [`Msg::LaneRunAction`]'s lane picker. Unlike [`draw_filter_picker`], the
/// data is synchronous (no lazy fetch, so no loading/error line) and there's
/// no "active lane" to mark -- only the highlighted row, via the list's own
/// `highlight_style`. The title notes how many lanes were hidden for a
/// backend mismatch (`app.hidden_lane_count`), if any -- see GitHub issue
/// #5 phase 2: `docs/plans/issue-5-lane-backend-routing.md`.
///
/// [`Msg::LaneRunAction`]: crate::tui::app::Msg::LaneRunAction
fn draw_lane_picker(frame: &mut Frame, app: &App) {
    let area = centered_rect(50, 50, frame.area());
    frame.render_widget(Clear, area);

    let items: Vec<ListItem> = app
        .lane_names
        .iter()
        .map(|lane| ListItem::new(format!("  {lane}")))
        .collect();

    let title = if app.hidden_lane_count > 0 {
        format!("Lane ({} hidden: backend mismatch)", app.hidden_lane_count)
    } else {
        "Lane".to_string()
    };
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title(title)),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    if !app.lane_names.is_empty() {
        state.select(Some(app.lane_picker_selected.min(app.lane_names.len() - 1)));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

/// A centered floating window listing `app.browser_picker_options`'s two
/// choices (Jira, then the resolved GitHub PR), for [`Msg::OpenBrowserAction`]'s
/// browser picker. Structurally identical to [`draw_lane_picker`] -- the data
/// is synchronous (built once by
/// [`crate::tui::app::browser_options_resolved`], no lazy fetch and so no
/// loading/error line) and there's no "active" option to mark, only the
/// highlighted row via the list's own `highlight_style`.
///
/// [`Msg::OpenBrowserAction`]: crate::tui::app::Msg::OpenBrowserAction
fn draw_browser_picker(frame: &mut Frame, app: &App) {
    let area = centered_rect(50, 50, frame.area());
    frame.render_widget(Clear, area);

    let items: Vec<ListItem> = app
        .browser_picker_options
        .iter()
        .map(|option| ListItem::new(format!("  {}", option.label())))
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title("Open in browser")),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    if !app.browser_picker_options.is_empty() {
        state.select(Some(
            app.browser_picker_selected
                .min(app.browser_picker_options.len() - 1),
        ));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

/// A centered floating window asking to confirm the pending merge
/// ([`crate::tui::app::MergeConfirm`], the board's `M` key -- GitHub issue
/// #32). A paragraph rather than a list: there is nothing to select, only
/// confirm or cancel, and the window's whole job is naming exactly what
/// confirming will do -- the PR (number and title) and the ticket's
/// post-merge status, or "merge only" when `status_on_merge` is unset.
fn draw_merge_confirm(frame: &mut Frame, app: &App) {
    let Some(confirm) = &app.merge_confirm else {
        return;
    };
    let parents = confirm.parents();
    let height = if parents.is_empty() { 40 } else { 60 };
    let area = centered_rect(60, height, frame.area());
    frame.render_widget(Clear, area);

    let target_line = match &confirm.target_status {
        Some(status) => format!("then move {} to {status}", confirm.key),
        None => format!(
            "merge only -- no status_on_merge configured, {} stays put",
            confirm.key
        ),
    };
    let mut lines = vec![
        Line::from(format!(
            "Merge PR #{} for {}?",
            confirm.pr_number, confirm.key
        )),
        Line::from(confirm.pr_title.clone()),
        Line::from(""),
    ];
    // The stack (GitHub issue #273): name each open parent, and show the
    // order and landing branch of every PR either choice merges.
    if parents.is_empty() {
        if let Some(step) = confirm.plan(false).first() {
            lines.push(Line::from(format!(
                "lands on: {}",
                crate::work::merge::describe_step(step)
            )));
            lines.push(Line::from(""));
        }
    } else {
        for parent in parents {
            lines.push(Line::from(format!(
                "Also merge parent PR #{} ({})?",
                parent.number,
                parent.key.as_deref().unwrap_or_default()
            )));
        }
        lines.push(Line::from("y merges, in order:"));
        for (i, step) in confirm.plan(true).iter().enumerate() {
            lines.push(Line::from(format!(
                "  {}. {}",
                i + 1,
                crate::work::merge::describe_step(step)
            )));
        }
        let parent_branch = confirm
            .chain
            .as_ref()
            .map(|chain| chain.pr.target.clone())
            .unwrap_or_default();
        lines.push(Line::from(format!(
            "o merges only PR #{}, into {parent_branch}",
            confirm.pr_number
        )));
        lines.push(Line::from(""));
    }
    lines.push(Line::from(target_line));
    lines.push(Line::from(""));
    lines.push(Line::from(if parents.is_empty() {
        "y/Enter merge   n/Esc cancel"
    } else {
        "y/Enter merge stack   o this PR only   n/Esc cancel"
    }));
    let paragraph = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(bold_title("Merge PR")),
    );
    frame.render_widget(paragraph, area);
}

/// A centered floating window asking to confirm a batch merge
/// ([`crate::tui::app::BatchMergeConfirm`], the board's `M` key with a
/// non-empty merge queue -- GitHub issue #68), listing every queued key one
/// per line in the order `tm merge` will receive them. No PR or target
/// status line: `tm merge` resolves each PR itself, so neither is known
/// here. Same paragraph shape as [`draw_merge_confirm`].
fn draw_batch_merge_confirm(frame: &mut Frame, app: &App) {
    let Some(confirm) = &app.batch_merge_confirm else {
        return;
    };
    let area = centered_rect(60, 40, frame.area());
    frame.render_widget(Clear, area);

    let mut lines = vec![
        Line::from("Merge the batched tickets in one tm merge run?"),
        Line::from(""),
    ];
    lines.extend(
        confirm
            .keys
            .iter()
            .map(|key| Line::from(format!("  {key}"))),
    );
    lines.push(Line::from(""));
    lines.push(Line::from(
        "tm merge merges stacked parents before their children",
    ));
    lines.push(Line::from("y/Enter merge all   n/Esc cancel"));
    let paragraph = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(bold_title("Merge batch")),
    );
    frame.render_widget(paragraph, area);
}

/// A centered floating window asking to confirm the overview's merge
/// ([`crate::tui::overview_actions::OverviewMergeConfirm`], `M` on
/// [`Screen::Overview`] -- GitHub issue #88): one line per repo naming the
/// `tm merge` it will run there, so a cross-repo batch reads as the
/// separate merges it is. Same paragraph shape as
/// [`draw_batch_merge_confirm`].
fn draw_overview_merge_confirm(frame: &mut Frame, app: &App) {
    let Some(confirm) = &app.overview_merge_confirm else {
        return;
    };
    let area = centered_rect(60, 40, frame.area());
    frame.render_widget(Clear, area);

    let mut lines = vec![
        Line::from("Merge via tm merge, one run per repo?"),
        Line::from(""),
    ];
    lines.extend(confirm.batches.iter().map(|batch| {
        Line::from(format!(
            "  {}: tm merge {}",
            project_label(&batch.scope),
            batch.keys.join(" ")
        ))
    }));
    lines.push(Line::from(""));
    lines.push(Line::from("y/Enter merge   n/Esc cancel"));
    let paragraph = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(bold_title("Merge")),
    );
    frame.render_widget(paragraph, area);
}

/// A centered floating window asking to confirm a lane launch on a blocked
/// ticket ([`crate::tui::app::LaneConfirm`], the board's `w` key -- GitHub
/// issue #62), naming every unmerged blocker so declining is an informed
/// choice. Same paragraph shape as [`draw_merge_confirm`].
fn draw_lane_confirm(frame: &mut Frame, app: &App) {
    let Some(confirm) = &app.lane_confirm else {
        return;
    };
    let area = centered_rect(60, 40, frame.area());
    frame.render_widget(Clear, area);

    let lines = vec![
        Line::from(format!("{} is blocked by:", confirm.key)),
        Line::from(confirm.blocker_keys.join(", ")),
        Line::from(""),
        Line::from("A lane run now works against unfinished dependencies."),
        Line::from(""),
        Line::from("y/Enter launch anyway   n/Esc cancel"),
    ];
    let paragraph = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(bold_title("Launch blocked ticket")),
    );
    frame.render_widget(paragraph, area);
}

/// A centered floating window asking to confirm recording a passing audit
/// verdict by hand ([`App::audit_mark_confirm`], the board's `Y` key --
/// GitHub issue #193). Same paragraph shape as [`draw_lane_confirm`].
fn draw_audit_mark_confirm(frame: &mut Frame, app: &App) {
    let Some(key) = &app.audit_mark_confirm else {
        return;
    };
    let area = centered_rect(60, 40, frame.area());
    frame.render_widget(Clear, area);

    let lines = vec![
        Line::from(format!("Record a ready audit for {key}?")),
        Line::from(""),
        Line::from(format!(
            "Same as `tm ticket audit {key} --record ready`; no audit session starts."
        )),
        Line::from(""),
        Line::from("y/Enter record   n/Esc cancel"),
    ];
    let paragraph = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(bold_title("Mark audited")),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, area);
}

/// A `Rect` centered within `area`, `percent_x`/`percent_y` percent of its
/// width/height.
fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::RetroSeverity;
    use crate::runs::overview::OverviewRow;
    use crate::ticketing::types::{ParentRef, Status, StatusCategory, Transition};
    use crate::tui::app::{BrowserPickerOption, EpicFilter};
    use crate::tui::app::{
        Column, RETRO_SEVERITIES, RetroRow, RetroRunInfo, TicketSummary, group_into_columns,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn ticket(key: &str) -> TicketSummary {
        TicketSummary {
            key: key.to_string(),
            summary: "Fix the thing".to_string(),
            status: "In Progress".to_string(),
            url: format!("https://example.atlassian.net/browse/{key}"),
            description: "A longer description of the ticket.".to_string(),
            status_category: "indeterminate".to_string(),
            assignee: None,
            readiness: crate::blocker_stacking::Readiness::Unknown,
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

    fn ticket_with_summary(key: &str, summary: &str) -> TicketSummary {
        TicketSummary {
            summary: summary.to_string(),
            ..ticket(key)
        }
    }

    fn transition(id: &str, name: &str) -> Transition {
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

    fn three_column_app() -> App {
        App {
            columns: group_into_columns(
                vec![
                    ticket_with("PROJ-1", "To Do", "new"),
                    ticket_with("PROJ-2", "In Progress", "indeterminate"),
                    ticket_with("PROJ-3", "Done", "done"),
                ],
                &[],
            ),
            ..App::new()
        }
    }

    fn render(app: &App) -> ratatui::buffer::Buffer {
        render_with_size(app, 80, 24)
    }

    fn render_with_size(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal should build");
        terminal
            .draw(|frame| draw(frame, app, &crate::agent::claude::ClaudeRunner))
            .expect("draw should not panic");
        terminal.backend().buffer().clone()
    }

    fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn draws_board_with_ticket_row_and_status_bar() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            status_line: "Refreshing...".to_string(),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("PROJ-1"));
        assert!(text.contains("In Progress"));
        assert!(text.contains("Fix the thing"));
        assert!(text.contains("Refreshing..."));
    }

    #[test]
    fn draws_a_readiness_glyph_beside_each_card_key() {
        use crate::blocker_stacking::Readiness;
        let with = |key: &str, readiness: Readiness| TicketSummary {
            readiness,
            ..ticket(key)
        };
        let app = App {
            columns: group_into_columns(
                vec![
                    with("PROJ-1", Readiness::Ready),
                    with(
                        "PROJ-2",
                        Readiness::Stackable {
                            blocker_key: "PROJ-9".to_string(),
                        },
                    ),
                    with(
                        "PROJ-3",
                        Readiness::Blocked {
                            blocker_keys: vec!["PROJ-9".to_string()],
                            via_epic: None,
                        },
                    ),
                    with("PROJ-4", Readiness::Unknown),
                ],
                &[],
            ),
            ..App::new()
        };
        let text = buffer_text(&render_with_size(&app, 80, 40));
        assert!(text.contains("PROJ-1 ✓"), "{text}");
        assert!(text.contains("PROJ-2 ◐"), "{text}");
        assert!(text.contains("PROJ-3 ✗"), "{text}");
        assert!(text.contains("PROJ-4 ?"), "{text}");
    }

    #[test]
    fn draws_a_merge_queue_glyph_only_on_queued_cards() {
        use crate::blocker_stacking::Readiness;
        let ready = |key: &str| TicketSummary {
            readiness: Readiness::Ready,
            ..ticket(key)
        };
        let mut app = App {
            columns: group_into_columns(vec![ready("PROJ-1"), ready("PROJ-2")], &[]),
            ..App::new()
        };
        app.merge_queue.insert("PROJ-1".to_string());
        let text = buffer_text(&render_with_size(&app, 80, 40));
        assert!(text.contains("PROJ-1 ✓ +"), "{text}");
        assert!(!text.contains("PROJ-2 ✓ +"), "{text}");
    }

    #[test]
    fn board_hint_lists_every_board_key() {
        let hint = hint_for(Screen::Board, false);
        for key in [
            "h/l",
            "j/k",
            "Enter",
            "r",
            "o browser",
            "O jira",
            "f filter",
            "E epics",
            "e epic",
            "A assign",
            "p priority",
            "a audit",
            "s session",
            "m manual",
            "w work",
            "b bots",
            "c create",
            "v view run",
            "L logs",
            "V vdiff",
            "W walkthrough",
            "F fix",
            "M merge",
            "Space batch",
            "+ merge queue",
            "Q queue view",
            "R retro",
            "i or / search",
            "C broadcast",
            "?",
            "q",
        ] {
            assert!(
                hint.contains(key),
                "board hint should mention `{key}`: {hint}"
            );
        }
    }

    /// A two-column board (In Progress: PROJ-1 "Fix login", PROJ-2 "Add
    /// search", PROJ-3 "Login copy"; Done: PROJ-4 "Docs") for the board
    /// search render tests (GitHub issue #152).
    fn search_board(query: &str, searching: bool) -> App {
        let titled = |key: &str, status: &str, category: &str, summary: &str| TicketSummary {
            summary: summary.to_string(),
            ..ticket_with(key, status, category)
        };
        App {
            columns: group_into_columns(
                vec![
                    titled("PROJ-1", "In Progress", "indeterminate", "Fix login"),
                    titled("PROJ-2", "In Progress", "indeterminate", "Add search"),
                    titled("PROJ-3", "In Progress", "indeterminate", "Login copy"),
                    titled("PROJ-4", "Done", "done", "Docs"),
                ],
                &[],
            ),
            board_search_query: query.to_string(),
            board_searching: searching,
            ..App::new()
        }
    }

    #[test]
    fn board_search_hides_non_matching_cards_and_keeps_empty_columns() {
        let text = buffer_text(&render_with_size(&search_board("login", false), 120, 30));
        assert!(text.contains("PROJ-1"), "{text}");
        assert!(text.contains("PROJ-3"), "{text}");
        assert!(!text.contains("PROJ-2"), "{text}");
        assert!(!text.contains("PROJ-4"), "{text}");
        assert!(text.contains("In Progress (2/3)"), "{text}");
        assert!(text.contains("Done (0/1)"), "{text}");
    }

    #[test]
    fn column_titles_show_the_plain_count_without_a_query() {
        let text = buffer_text(&render_with_size(&search_board("", false), 120, 30));
        assert!(text.contains("In Progress (3)"), "{text}");
        assert!(text.contains("Done (1)"), "{text}");
    }

    #[test]
    fn status_bar_shows_the_applied_search_query() {
        let text = buffer_text(&render_with_size(&search_board("login", false), 120, 30));
        assert!(text.contains("Search: login"), "{text}");
        let text = buffer_text(&render_with_size(&search_board("", false), 120, 30));
        assert!(!text.contains("Search:"), "{text}");
    }

    #[test]
    fn status_bar_combines_the_assignee_filter_and_search_query() {
        let app = App {
            filter: AssigneeFilter::Everyone,
            ..search_board("login", false)
        };
        let text = buffer_text(&render_with_size(&app, 160, 30));
        assert!(
            text.contains("Filter: Everyone  |  Search: login"),
            "{text}"
        );
    }

    /// [`search_board`] with PROJ-1 and PROJ-4 under epic PROJ-90, filtered
    /// by `filter` (GitHub issue #199).
    fn epic_board(filter: EpicFilter) -> App {
        let mut app = search_board("", false);
        for column in &mut app.columns {
            for ticket in &mut column.tickets {
                if ticket.key == "PROJ-1" || ticket.key == "PROJ-4" {
                    ticket.epic = Some(ParentRef {
                        key: "PROJ-90".to_string(),
                        summary: "Auth revamp".to_string(),
                    });
                }
            }
        }
        App {
            epic_filter: filter,
            ..app
        }
    }

    fn auth_epic() -> EpicFilter {
        EpicFilter::Epic(ParentRef {
            key: "PROJ-90".to_string(),
            summary: "Auth revamp".to_string(),
        })
    }

    #[test]
    fn draws_epic_picker_with_key_and_title_and_active_marker() {
        let app = App {
            show_epic_picker: true,
            ..epic_board(auth_epic())
        };
        let text = buffer_text(&render_with_size(&app, 120, 30));
        assert!(text.contains("Filter: epic"), "{text}");
        assert!(text.contains("All epics"), "{text}");
        assert!(text.contains("No epic"), "{text}");
        assert!(text.contains("* PROJ-90  Auth revamp"), "{text}");
    }

    #[test]
    fn epic_picker_marks_the_autopilot_epic_and_names_the_p_key() {
        let mut app = App {
            show_epic_picker: true,
            autopilot_scope: Some("s".to_string()),
            ..epic_board(EpicFilter::All)
        };
        app.autopilot = vec![crate::work::autopilot::AutopilotStatus {
            priority_epic: Some("PROJ-90".to_string()),
            merge_epic: None,
            ..autopilot_status("s", true, None)
        }];
        let text = buffer_text(&render_with_size(&app, 120, 30));
        assert!(text.contains("PROJ-90  Auth revamp  (autopilot)"), "{text}");
        assert!(text.contains("P autopilot"), "{text}");
    }

    #[test]
    fn epic_filter_hides_other_cards_and_counts_shown_over_total() {
        let text = buffer_text(&render_with_size(&epic_board(auth_epic()), 120, 30));
        assert!(text.contains("PROJ-1"), "{text}");
        assert!(!text.contains("PROJ-2"), "{text}");
        assert!(text.contains("In Progress (1/3)"), "{text}");
        assert!(text.contains("Done (1/1)"), "{text}");
    }

    #[test]
    fn status_bar_shows_the_epic_filter_next_to_the_assignee_filter() {
        let app = App {
            filter: AssigneeFilter::Everyone,
            board_search_query: "login".to_string(),
            ..epic_board(auth_epic())
        };
        let text = buffer_text(&render_with_size(&app, 160, 30));
        assert!(
            text.contains("Filter: Everyone  |  Epic: PROJ-90  Auth revamp  |  Search: login"),
            "{text}"
        );
        let text = buffer_text(&render_with_size(&epic_board(EpicFilter::All), 160, 30));
        assert!(!text.contains("Epic:"), "{text}");
    }

    #[test]
    fn search_mode_shows_a_cursor_and_the_search_hint() {
        let text = buffer_text(&render_with_size(&search_board("log", true), 120, 30));
        assert!(text.contains("Search: log_"), "{text}");
        assert!(text.contains("Enter keep"), "{text}");
        assert!(text.contains("Esc clear"), "{text}");
        let text = buffer_text(&render_with_size(&search_board("", true), 120, 30));
        assert!(text.contains("Search: _"), "{text}");
    }

    #[test]
    fn broadcast_input_shows_the_draft_and_its_hint() {
        let app = App {
            board_broadcasting: true,
            broadcast_draft: "rebase".to_string(),
            ..search_board("login", false)
        };
        let text = buffer_text(&render_with_size(&app, 120, 30));
        assert!(text.contains("Broadcast: rebase_"), "{text}");
        assert!(text.contains("Enter send"), "{text}");
        assert!(text.contains("Esc cancel"), "{text}");
    }

    #[test]
    fn help_overlay_lists_the_broadcast_key_within_24_rows() {
        let app = App {
            show_help: true,
            ..App::new()
        };
        let text = buffer_text(&render_with_size(&app, 80, 24));
        for phrase in [
            "broadcast",
            "merge batch",
            "merge queue",
            "retro",
            "autopilot",
        ] {
            assert!(
                text.contains(phrase),
                "help overlay should show `{phrase}` on a 24-row terminal:\n{text}"
            );
        }
    }

    #[test]
    fn draws_board_empty_list_without_panicking() {
        let app = App::new();
        let text = buffer_text(&render(&app));
        assert!(text.contains("Board"));
    }

    #[test]
    fn draws_board_with_three_columns_renders_all_column_titles() {
        let app = three_column_app();
        let text = buffer_text(&render(&app));
        assert!(text.contains("To Do (1)"));
        assert!(text.contains("In Progress (1)"));
        assert!(text.contains("Done (1)"));
    }

    #[test]
    fn board_column_title_carries_its_status_category_color() {
        let app = three_column_app();
        let buffer = render(&app);
        let cell = cell_at(&buffer, "In Progress (1)").expect("column title renders");
        assert_eq!(
            Some(cell.fg),
            theme::ticket_status_style("indeterminate").fg
        );
    }

    #[test]
    fn empty_column_title_falls_back_to_plain_column_title_style() {
        let column = Column {
            title: "Backlog".to_string(),
            tickets: vec![],
        };
        assert_eq!(column_title_style(&column), theme::COLUMN_TITLE);
    }

    #[test]
    fn assignee_line_renders_dim() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            filter: AssigneeFilter::Everyone,
            ..App::new()
        };
        let buffer = render(&app);
        let cell = cell_at(&buffer, "Assignee: Unassigned").expect("assignee line renders");
        assert_eq!(Some(cell.fg), theme::DIM.fg);
    }

    fn with_epic(key: &str, epic_key: &str, epic_summary: &str) -> TicketSummary {
        TicketSummary {
            epic: Some(crate::ticketing::types::ParentRef {
                key: epic_key.to_string(),
                summary: epic_summary.to_string(),
            }),
            ..ticket(key)
        }
    }

    #[test]
    fn card_height_grows_by_one_row_only_when_the_ticket_has_an_epic() {
        let app = App::new();
        let badges = BoardBadges {
            audit_status: &app.audit_status,
            lane_run_status: &app.lane_run_status,
            bot_watch_status: &app.bot_watch_status,
            pending_bot_watch: &app.pending_bot_watch_launches,
            cleanup_status: &app.cleanup_status,
            auto_review_status: &app.auto_review_status,
            merge_queue: &app.merge_queue,
        };
        let plain = card_height(&ticket("PROJ-1"), 30, false, &badges);
        let epic = card_height(&with_epic("PROJ-1", "PROJ-9", "Epic"), 30, false, &badges);
        assert_eq!(plain, 1 + CARD_BORDER_ROWS);
        assert_eq!(epic, plain + 1);
    }

    #[test]
    fn card_with_an_epic_renders_a_dim_epic_line() {
        let app = App {
            columns: group_into_columns(vec![with_epic("PROJ-1", "PROJ-9", "Ship epics")], &[]),
            ..App::new()
        };
        let buffer = render(&app);
        let cell = cell_at(&buffer, "epic PROJ-9").expect("epic line renders");
        assert_eq!(Some(cell.fg), theme::DIM.fg);
    }

    #[test]
    fn card_without_an_epic_renders_no_epic_line() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        assert!(!buffer_text(&render(&app)).contains("epic "));
    }

    #[test]
    fn detail_overlay_status_value_carries_its_status_category_color() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            screen: Screen::Detail,
            ..App::new()
        };
        let buffer = render(&app);
        // Locate the "Status: " label, then check the color of the value
        // cell right after it -- searching for "In Progress" directly would
        // ambiguously match the board's (same-colored) column title, which
        // is still visible behind the overlay.
        let (x, y) = cell_pos(&buffer, "Status: ").expect("status label renders");
        let value_cell = &buffer[(x + "Status: ".chars().count() as u16, y)];
        assert_eq!(
            Some(value_cell.fg),
            theme::ticket_status_style("indeterminate").fg
        );
    }

    #[test]
    fn detail_overlay_shows_the_epic_key_and_summary() {
        let app = App {
            columns: group_into_columns(vec![with_epic("PROJ-1", "PROJ-9", "Ship epics")], &[]),
            screen: Screen::Detail,
            ..App::new()
        };
        assert!(buffer_text(&render(&app)).contains("Epic: PROJ-9  Ship epics"));
    }

    #[test]
    fn detail_overlay_without_an_epic_has_no_epic_line() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            screen: Screen::Detail,
            ..App::new()
        };
        assert!(!buffer_text(&render(&app)).contains("Epic:"));
    }

    #[test]
    fn detail_overlay_url_line_renders_dim() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            screen: Screen::Detail,
            ..App::new()
        };
        let buffer = render(&app);
        let cell = cell_at(&buffer, "https://example.atlassian.net/browse/PROJ-1")
            .expect("url line renders");
        assert_eq!(Some(cell.fg), theme::DIM.fg);
    }

    #[test]
    fn detail_overlay_leaves_board_column_titles_visible_and_shows_key_title() {
        let app = App {
            screen: Screen::Detail,
            ..three_column_app()
        };
        let text = buffer_text(&render(&app));
        // The board is still visible behind the floating detail window.
        assert!(text.contains("To Do (1)"));
        assert!(text.contains("In Progress (1)"));
        assert!(text.contains("Done (1)"));
        // The detail window itself, titled with the selected ticket's key.
        assert!(text.contains("[PROJ-1] Fix the thing"));
    }

    #[test]
    fn draws_detail_with_ticket_fields_and_description() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            screen: Screen::Detail,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("[PROJ-1]"));
        assert!(text.contains("A longer description"));
    }

    #[test]
    fn detail_overlay_explains_a_needs_audit_ticket_and_names_both_keys() {
        use crate::blocker_stacking::Readiness;
        let app = App {
            columns: group_into_columns(
                vec![TicketSummary {
                    readiness: Readiness::NeedsAudit {
                        reason: "last audit was needs-work".to_string(),
                    },
                    ..ticket("PROJ-1")
                }],
                &[],
            ),
            screen: Screen::Detail,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(
            text.contains("Readiness: needs audit (last audit was needs-work)"),
            "{text}"
        );
        assert!(
            text.contains("Esc, then a audit session or Y mark audited"),
            "{text}"
        );
    }

    #[test]
    fn detail_overlay_names_a_blocked_tickets_blockers() {
        use crate::blocker_stacking::Readiness;
        let app = App {
            columns: group_into_columns(
                vec![TicketSummary {
                    readiness: Readiness::Blocked {
                        blocker_keys: vec!["PROJ-8".to_string(), "PROJ-9".to_string()],
                        via_epic: None,
                    },
                    ..ticket("PROJ-1")
                }],
                &[],
            ),
            screen: Screen::Detail,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(
            text.contains("Readiness: blocked by PROJ-8, PROJ-9"),
            "{text}"
        );
    }

    #[test]
    fn detail_overlay_renders_description_paragraphs_on_separate_rows() {
        let app = App {
            columns: group_into_columns(
                vec![TicketSummary {
                    description: "first paragraph\n\nsecond paragraph".to_string(),
                    ..ticket("PROJ-1")
                }],
                &[],
            ),
            screen: Screen::Detail,
            ..App::new()
        };
        let buffer = render(&app);
        let (_, first_y) = cell_pos(&buffer, "first paragraph").expect("first paragraph renders");
        let (_, second_y) =
            cell_pos(&buffer, "second paragraph").expect("second paragraph renders");
        assert_ne!(
            first_y, second_y,
            "paragraphs must render on different rows, not collapse into one blob"
        );
    }

    #[test]
    fn draws_transition_menu_with_transition_names() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            screen: Screen::TransitionMenu,
            transitions: vec![transition("11", "Start Progress"), transition("31", "Done")],
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Start Progress"));
        assert!(text.contains("Done"));
    }

    #[test]
    fn transition_window_has_move_to_title() {
        let app = App {
            screen: Screen::TransitionMenu,
            transitions: vec![transition("11", "Start Progress")],
            ..three_column_app()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Move to"));
    }

    #[test]
    fn draws_help_overlay_on_top_of_board() {
        let app = App {
            show_help: true,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Help"));
        assert!(text.contains("toggle this help"));
    }

    #[test]
    fn help_overlay_documents_every_board_action() {
        let app = App {
            show_help: true,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        // Every board action the status-bar hint advertises should also be
        // documented in the `?` overlay, so the two never drift apart. The
        // merge queue (M / Space, GitHub issues #61/#68) is the most recent
        // addition the overlay had been missing entirely.
        for phrase in [
            "filter",
            "assign",
            "priority",
            "audit",
            "session",
            "manual",
            "work",
            "bots",
            "create",
            "view run",
            "logs",
            "vdiff",
            "fixes",
            "merge",
            "merge batch",
            "merge queue",
            "retro",
            "walkthrough",
            "search cards",
            "epics view",
            "epic",
        ] {
            assert!(
                text.contains(phrase),
                "help overlay should document `{phrase}`:\n{text}"
            );
        }
    }

    #[test]
    fn help_overlay_explains_the_review_badge_within_24_rows() {
        let app = App {
            show_help: true,
            ..App::new()
        };
        let text = buffer_text(&render_with_size(&app, 80, 24));
        for phrase in [
            "review:",
            "reviewing/clean/needs you",
            "press any key to close",
        ] {
            assert!(
                text.contains(phrase),
                "help overlay should show `{phrase}` on a 24-row terminal:\n{text}"
            );
        }
    }

    #[test]
    fn draws_help_overlay_on_top_of_detail() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            screen: Screen::Detail,
            show_help: true,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Help"));
    }

    #[test]
    fn long_ticket_summary_wraps_across_multiple_lines_and_is_capped_with_ellipsis() {
        let app = App {
            columns: group_into_columns(
                vec![ticket_with_summary(
                    "PROJ-1",
                    "Alpha Bravo Charlie Delta Echo Foxtrot Golf Hotel India Juliett Kilo Lima Mike November Oscar",
                )],
                &[],
            ),
            ..App::new()
        };
        // Narrow terminal forces a narrow column, which forces wrapping well
        // before the cap is reached.
        let text = buffer_text(&render_with_size(&app, 30, 24));
        assert!(text.contains("Alpha Bravo"));
        // The cap (3 wrapped lines) is well short of every word, so the
        // last visible line must be truncated with a trailing ellipsis.
        assert!(text.contains("…"));
        assert!(!text.contains("Oscar"));
    }

    #[test]
    fn two_tickets_in_a_column_render_as_visually_separated_cards() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1"), ticket("PROJ-2")], &[]),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        // Each card is a rounded-corner block; two tickets means two
        // top-left corners.
        assert_eq!(text.matches('╭').count(), 2);
        assert!(text.contains("PROJ-1"));
        assert!(text.contains("PROJ-2"));
    }

    /// Find the `(x, y)` position at which `needle` starts rendering
    /// (reading left-to-right, top-to-bottom), verifying the full string
    /// actually matches from that point rather than just its first
    /// character.
    fn cell_pos(buffer: &ratatui::buffer::Buffer, needle: &str) -> Option<(u16, u16)> {
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = &buffer[(x, y)];
                if needle.starts_with(cell.symbol()) && !cell.symbol().trim().is_empty() {
                    let mut found = String::new();
                    for dx in 0..needle.chars().count() as u16 {
                        if x + dx >= buffer.area.width {
                            break;
                        }
                        found.push_str(buffer[(x + dx, y)].symbol());
                    }
                    if found == needle {
                        return Some((x, y));
                    }
                }
            }
        }
        None
    }

    /// The cell at which `needle` starts rendering; see [`cell_pos`].
    fn cell_at<'a>(
        buffer: &'a ratatui::buffer::Buffer,
        needle: &str,
    ) -> Option<&'a ratatui::buffer::Cell> {
        let (x, y) = cell_pos(buffer, needle)?;
        Some(&buffer[(x, y)])
    }

    /// The [`Modifier`] of the cell at which `needle` starts rendering, or
    /// [`Modifier::empty`] if it isn't found.
    fn modifier_at(buffer: &ratatui::buffer::Buffer, needle: &str) -> Modifier {
        cell_at(buffer, needle)
            .map(|cell| cell.modifier)
            .unwrap_or_else(Modifier::empty)
    }

    #[test]
    fn selected_card_is_styled_distinctly_from_unselected_card() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1"), ticket("PROJ-2")], &[]),
            selected_col: 0,
            selected_row: 1,
            ..App::new()
        };
        let buffer = render(&app);

        let selected_modifier = modifier_at(&buffer, "PROJ-2");
        let unselected_modifier = modifier_at(&buffer, "PROJ-1");
        assert!(selected_modifier.contains(Modifier::REVERSED));
        assert!(!unselected_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn card_with_audit_status_renders_the_badge_styled() {
        use crate::tui::app::AuditIndicator;

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.audit_status.insert(
            "PROJ-1".to_string(),
            AuditStatusEntry {
                indicator: AuditIndicator::Waiting,
                window_live: true,
            },
        );
        let buffer = render_with_size(&app, 80, 24);
        let text = buffer_text(&buffer);
        assert!(text.contains("audit: waiting"));
        let cell = cell_at(&buffer, "audit: waiting").expect("audit badge renders");
        assert_eq!(Some(cell.fg), theme::AWAITING_INPUT.fg);
        assert!(cell.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn card_with_no_audit_status_renders_no_badge() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("audit:"));
    }

    #[test]
    fn card_with_lane_run_status_renders_the_badge_styled() {
        use crate::tui::app::RunIndicator;

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.lane_run_status
            .insert("PROJ-1".to_string(), RunIndicator::Waiting);
        let buffer = render_with_size(&app, 80, 24);
        let text = buffer_text(&buffer);
        assert!(text.contains("run: waiting"));
        let cell = cell_at(&buffer, "run: waiting").expect("lane run badge renders");
        assert_eq!(Some(cell.fg), theme::AWAITING_INPUT.fg);
        assert!(cell.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn card_with_no_lane_run_status_renders_no_run_badge() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("run:"));
    }

    #[test]
    fn card_with_both_audit_and_lane_run_status_renders_both_badges() {
        use crate::tui::app::{AuditIndicator, RunIndicator};

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.audit_status.insert(
            "PROJ-1".to_string(),
            AuditStatusEntry {
                indicator: AuditIndicator::Running,
                window_live: true,
            },
        );
        app.lane_run_status
            .insert("PROJ-1".to_string(), RunIndicator::Done);
        let text = buffer_text(&render_with_size(&app, 80, 24));
        assert!(text.contains("audit: running"));
        assert!(text.contains("run: done"));
    }

    #[test]
    fn selected_card_with_lane_run_badge_still_carries_reversed_modifier() {
        use crate::tui::app::RunIndicator;

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            selected_col: 0,
            selected_row: 0,
            ..App::new()
        };
        app.lane_run_status
            .insert("PROJ-1".to_string(), RunIndicator::Running);
        let buffer = render_with_size(&app, 80, 24);
        let modifier = modifier_at(&buffer, "run: running");
        assert!(
            modifier.contains(Modifier::REVERSED),
            "selection contract (REVERSED) must survive on a badged card"
        );
    }

    #[test]
    fn selected_card_with_audit_badge_still_carries_reversed_modifier() {
        use crate::tui::app::AuditIndicator;

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            selected_col: 0,
            selected_row: 0,
            ..App::new()
        };
        app.audit_status.insert(
            "PROJ-1".to_string(),
            AuditStatusEntry {
                indicator: AuditIndicator::Running,
                window_live: true,
            },
        );
        let buffer = render_with_size(&app, 80, 24);
        let modifier = modifier_at(&buffer, "audit: running");
        assert!(
            modifier.contains(Modifier::REVERSED),
            "selection contract (REVERSED) must survive on a badged card"
        );
    }

    #[test]
    fn card_with_bot_watch_status_renders_the_badge_styled() {
        use crate::tui::app::BotWatchIndicator;

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.bot_watch_status
            .insert("PROJ-1".to_string(), BotWatchIndicator::Watching);
        let buffer = render_with_size(&app, 80, 24);
        let cell = cell_at(&buffer, "bots: watching").expect("bots badge renders");
        assert_eq!(
            Some(cell.fg),
            theme::bot_watch_indicator_style(BotWatchIndicator::Watching).fg
        );
    }

    #[test]
    fn card_with_needs_you_auto_review_status_renders_the_badge_styled() {
        use crate::tui::app::{AutoReviewBadge, AutoReviewIndicator};

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.auto_review_status.insert(
            "PROJ-1".to_string(),
            AutoReviewBadge {
                indicator: AutoReviewIndicator::NeedsYou,
                rounds: Some("3/3".to_string()),
            },
        );
        let buffer = render_with_size(&app, 80, 24);
        let cell = cell_at(&buffer, "review: needs you 3/3").expect("review badge renders");
        assert_eq!(Some(cell.fg), theme::STALE_MARKER.fg);
        assert!(cell.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn card_with_no_auto_review_status_renders_no_review_badge() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("review:"));
    }

    #[test]
    fn card_with_ready_bot_watch_status_renders_the_loud_accent() {
        use crate::tui::app::BotWatchIndicator;

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.bot_watch_status
            .insert("PROJ-1".to_string(), BotWatchIndicator::Ready);
        let buffer = render_with_size(&app, 80, 24);
        let cell = cell_at(&buffer, "bots: ready").expect("bots badge renders");
        assert_eq!(Some(cell.fg), theme::AWAITING_INPUT.fg);
        assert!(cell.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn card_with_no_bot_watch_status_renders_no_bots_badge() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("bots:"));
    }

    #[test]
    fn card_with_a_pending_bot_watch_launch_renders_the_starting_overlay() {
        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.pending_bot_watch_launches.insert("PROJ-1".to_string());
        let buffer = render_with_size(&app, 80, 24);
        let cell = cell_at(&buffer, theme::BOT_WATCH_STARTING_LABEL)
            .expect("starting overlay badge renders");
        assert_eq!(Some(cell.fg), theme::DIM.fg);
    }

    #[test]
    fn a_loaded_bot_watch_run_wins_over_a_pending_launch_overlay() {
        use crate::tui::app::BotWatchIndicator;

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.pending_bot_watch_launches.insert("PROJ-1".to_string());
        app.bot_watch_status
            .insert("PROJ-1".to_string(), BotWatchIndicator::Watching);
        let text = buffer_text(&render_with_size(&app, 80, 24));
        assert!(text.contains("bots: watching"));
        assert!(!text.contains("bots: starting"));
    }

    #[test]
    fn card_with_cleanup_status_renders_the_clean_badge_styled() {
        use crate::tui::app::AuditIndicator;

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.cleanup_status.insert(
            "PROJ-1".to_string(),
            AuditStatusEntry {
                indicator: AuditIndicator::Running,
                window_live: true,
            },
        );
        let buffer = render_with_size(&app, 80, 24);
        let cell = cell_at(&buffer, "clean: running").expect("clean badge renders");
        assert_eq!(
            Some(cell.fg),
            theme::cleanup_indicator_style(AuditIndicator::Running).fg
        );
    }

    #[test]
    fn card_with_no_cleanup_status_renders_no_clean_badge() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("clean:"));
    }

    #[test]
    fn card_can_render_every_badge_family_at_once() {
        use crate::tui::app::{
            AuditIndicator, AutoReviewBadge, AutoReviewIndicator, BotWatchIndicator, RunIndicator,
        };

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        app.audit_status.insert(
            "PROJ-1".to_string(),
            AuditStatusEntry {
                indicator: AuditIndicator::Done,
                window_live: true,
            },
        );
        app.lane_run_status
            .insert("PROJ-1".to_string(), RunIndicator::Done);
        app.bot_watch_status
            .insert("PROJ-1".to_string(), BotWatchIndicator::Ready);
        app.cleanup_status.insert(
            "PROJ-1".to_string(),
            AuditStatusEntry {
                indicator: AuditIndicator::Waiting,
                window_live: true,
            },
        );
        app.auto_review_status.insert(
            "PROJ-1".to_string(),
            AutoReviewBadge {
                indicator: AutoReviewIndicator::Clean,
                rounds: Some("1/3".to_string()),
            },
        );
        let text = buffer_text(&render_with_size(&app, 80, 24));
        assert!(text.contains("audit: done"));
        assert!(text.contains("run: done"));
        assert!(text.contains("bots: ready"));
        assert!(text.contains("clean: waiting"));
        // Last badge line: only visible if `card_height` counts its row.
        assert!(text.contains("review: clean 1/3"));
    }

    #[test]
    fn selected_card_with_bots_badge_still_carries_reversed_modifier() {
        use crate::tui::app::BotWatchIndicator;

        let mut app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            selected_col: 0,
            selected_row: 0,
            ..App::new()
        };
        app.bot_watch_status
            .insert("PROJ-1".to_string(), BotWatchIndicator::Watching);
        let buffer = render_with_size(&app, 80, 24);
        let modifier = modifier_at(&buffer, "bots: watching");
        assert!(
            modifier.contains(Modifier::REVERSED),
            "selection contract (REVERSED) must survive on a badged card"
        );
    }

    #[test]
    fn board_hint_documents_the_bots_key() {
        assert!(hint_for(Screen::Board, false).contains("b bots"));
    }

    #[test]
    fn scrolling_keeps_selected_card_visible_near_the_bottom_of_a_long_column() {
        let tickets: Vec<TicketSummary> = (1..=20)
            .map(|n| ticket_with_summary(&format!("T{n}"), "short"))
            .collect();
        let app = App {
            columns: group_into_columns(tickets, &[]),
            selected_col: 0,
            selected_row: 19,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        // The last ticket must be visible...
        assert!(text.contains("T20"));
        // ...which, given how many cards fit, means the column must have
        // scrolled past the first ticket.
        assert!(!text.contains("T1 "));
    }

    #[test]
    fn empty_column_among_populated_columns_renders_without_panicking() {
        let app = App {
            columns: vec![
                Column {
                    title: "To Do".to_string(),
                    tickets: vec![],
                },
                Column {
                    title: "Done".to_string(),
                    tickets: vec![ticket("PROJ-1")],
                },
            ],
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("To Do (0)"));
        assert!(text.contains("Done (1)"));
    }

    #[test]
    fn terminal_too_short_for_a_full_card_does_not_panic() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            ..App::new()
        };
        let _ = render_with_size(&app, 80, 3);
    }

    #[test]
    fn very_narrow_column_does_not_panic() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1"), ticket("PROJ-2")], &[]),
            ..App::new()
        };
        let _ = render_with_size(&app, 4, 24);
    }

    fn jira_user(account_id: &str, display_name: &str) -> crate::ticketing::types::JiraUser {
        crate::ticketing::types::JiraUser {
            account_id: account_id.to_string(),
            display_name: display_name.to_string(),
        }
    }

    #[test]
    fn draws_filter_picker_overlay_with_options_and_active_marker() {
        let app = App {
            show_filter_picker: true,
            filter: AssigneeFilter::Unassigned,
            assignable_users: Some(vec![jira_user("acct-1", "Jane Doe")]),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Filter: assignee"));
        assert!(text.contains("Me"));
        assert!(text.contains("* Unassigned"));
        assert!(text.contains("Everyone"));
        assert!(text.contains("Jane Doe"));
    }

    #[test]
    fn draws_filter_picker_loading_line_when_users_uncached() {
        let app = App {
            show_filter_picker: true,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Loading users"));
    }

    #[test]
    fn draws_filter_picker_error_line_when_last_fetch_failed() {
        let app = App {
            show_filter_picker: true,
            filter_picker_error: Some("boom".to_string()),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Error: boom"));
    }

    #[test]
    fn draws_assign_picker_overlay_with_options_and_current_assignee_marker() {
        let mut assigned = ticket("PROJ-1");
        assigned.assignee = Some("Jane Doe".to_string());
        let app = App {
            columns: group_into_columns(vec![assigned], &[]),
            show_assign_picker: true,
            assign_picker_key: Some("PROJ-1".to_string()),
            assignable_users: Some(vec![jira_user("acct-1", "Jane Doe")]),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Assign: PROJ-1"));
        assert!(text.contains("Me"));
        assert!(text.contains("Unassign"));
        assert!(text.contains("* Jane Doe"));
    }

    #[test]
    fn draws_assign_picker_marks_unassign_when_card_has_no_assignee() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            show_assign_picker: true,
            assign_picker_key: Some("PROJ-1".to_string()),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("* Unassign"));
    }

    #[test]
    fn draws_assign_picker_loading_line_when_users_uncached() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            show_assign_picker: true,
            assign_picker_key: Some("PROJ-1".to_string()),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Loading users"));
    }

    #[test]
    fn draws_assign_picker_error_line_when_last_fetch_failed() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            show_assign_picker: true,
            assign_picker_key: Some("PROJ-1".to_string()),
            assign_picker_error: Some("boom".to_string()),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Error: boom"));
    }

    #[test]
    fn draws_lane_picker_overlay_with_lane_names() {
        let app = App {
            show_lane_picker: true,
            lane_names: vec!["backend".to_string(), "frontend".to_string()],
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Lane"));
        assert!(text.contains("backend"));
        assert!(text.contains("frontend"));
    }

    #[test]
    fn draws_lane_picker_highlights_the_selected_lane() {
        let app = App {
            show_lane_picker: true,
            lane_picker_selected: 1,
            lane_names: vec!["backend".to_string(), "frontend".to_string()],
            ..App::new()
        };
        let buffer = render(&app);
        let modifier = modifier_at(&buffer, "frontend");
        assert!(modifier.contains(Modifier::REVERSED));
        let modifier = modifier_at(&buffer, "backend");
        assert!(!modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn draws_browser_picker_overlay_with_option_labels() {
        let app = App {
            show_browser_picker: true,
            browser_picker_options: vec![
                BrowserPickerOption::Jira {
                    key: "PROJ-1".to_string(),
                    url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
                },
                BrowserPickerOption::GitHub {
                    number: 42,
                    url: "https://github.com/example/repo/pull/42".to_string(),
                },
            ],
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Open in browser"));
        assert!(text.contains("Jira (PROJ-1)"));
        assert!(text.contains("GitHub (#42)"));
    }

    #[test]
    fn draws_merge_confirm_overlay_with_pr_and_target_status() {
        let app = App {
            merge_confirm: Some(crate::tui::app::MergeConfirm {
                key: "PROJ-1".to_string(),
                pr_number: 42,
                pr_title: "[PROJ-1] Fix the thing".to_string(),
                repo_root: std::path::PathBuf::from("/repo"),
                target_status: Some("Done".to_string()),
                chain: None,
            }),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Merge PR"));
        assert!(text.contains("Merge PR #42 for PROJ-1?"));
        assert!(text.contains("[PROJ-1] Fix the thing"));
        assert!(text.contains("then move PROJ-1 to Done"));
        assert!(text.contains("y/Enter merge"));
    }

    #[test]
    fn draws_merge_confirm_overlay_with_the_stack_plan_and_both_choices() {
        let link = |number: u64, key: &str, branch: &str, base: &str| crate::work::stack::StackPr {
            number,
            key: Some(key.to_string()),
            branch: branch.to_string(),
            base: base.to_string(),
            target: base.to_string(),
        };
        let app = App {
            merge_confirm: Some(crate::tui::app::MergeConfirm {
                key: "PROJ-1".to_string(),
                pr_number: 42,
                pr_title: "[PROJ-1] Fix the thing".to_string(),
                repo_root: std::path::PathBuf::from("/repo"),
                target_status: None,
                chain: Some(crate::work::stack::StackChain {
                    pr: link(42, "PROJ-1", "proj-1-fix", "proj-0-fix"),
                    ancestors: vec![link(41, "PROJ-0", "proj-0-fix", "main")],
                }),
            }),
            ..App::new()
        };
        let text = buffer_text(&render_with_size(&app, 160, 48));
        assert!(
            text.contains("Also merge parent PR #41 (PROJ-0)?"),
            "{text}"
        );
        assert!(text.contains("1. PROJ-0 PR #41 -> main (parent)"), "{text}");
        assert!(
            text.contains("2. PROJ-1 PR #42 -> main (base switches from proj-0-fix)"),
            "{text}"
        );
        assert!(
            text.contains("o merges only PR #42, into proj-0-fix"),
            "{text}"
        );
        assert!(text.contains("o this PR only"), "{text}");
    }

    #[test]
    fn draws_batch_merge_confirm_overlay_listing_every_queued_key() {
        let app = App {
            batch_merge_confirm: Some(crate::tui::app::BatchMergeConfirm {
                keys: vec!["PROJ-9".to_string(), "PROJ-10".to_string()],
            }),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Merge batch"), "{text}");
        assert!(
            text.contains("Merge the batched tickets in one tm merge run?"),
            "{text}"
        );
        assert!(text.contains("PROJ-9"), "{text}");
        assert!(text.contains("PROJ-10"), "{text}");
        assert!(text.contains("y/Enter merge all"), "{text}");
    }

    #[test]
    fn draws_mark_audited_confirm_overlay() {
        let app = App {
            audit_mark_confirm: Some("PROJ-1".to_string()),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Record a ready audit for PROJ-1?"), "{text}");
        assert!(text.contains("y/Enter record   n/Esc cancel"), "{text}");
    }

    #[test]
    fn board_hint_and_help_list_the_mark_audited_key_and_marker() {
        assert!(hint_for(Screen::Board, false).contains("Y mark audited"));
        let app = App {
            show_help: true,
            ..App::new()
        };
        let text = buffer_text(&render_with_size(&app, 80, 24));
        assert!(text.contains("mark audited"), "{text}");
        assert!(text.contains("✓ ready  ✗ blocked  ? unknown"), "{text}");
        assert!(text.contains("◐ stackable  ! needs audit"), "{text}");
        assert!(text.contains("press any key to close"), "{text}");
    }

    #[test]
    fn draws_lane_confirm_overlay_naming_every_blocker() {
        let app = App {
            lane_confirm: Some(crate::tui::app::LaneConfirm {
                key: "PROJ-1".to_string(),
                blocker_keys: vec!["PROJ-8".to_string(), "PROJ-9".to_string()],
            }),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("PROJ-1 is blocked"), "{text}");
        assert!(text.contains("PROJ-8, PROJ-9"), "{text}");
        assert!(text.contains("y/Enter launch anyway"), "{text}");
    }

    #[test]
    fn draws_merge_confirm_overlay_merge_only_without_target_status() {
        let app = App {
            merge_confirm: Some(crate::tui::app::MergeConfirm {
                key: "PROJ-1".to_string(),
                pr_number: 42,
                pr_title: "[PROJ-1] Fix the thing".to_string(),
                repo_root: std::path::PathBuf::from("/repo"),
                target_status: None,
                chain: None,
            }),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("merge only"));
        assert!(text.contains("no status_on_merge configured"));
    }

    #[test]
    fn draws_browser_picker_highlights_the_selected_option() {
        let app = App {
            show_browser_picker: true,
            browser_picker_selected: 1,
            browser_picker_options: vec![
                BrowserPickerOption::Jira {
                    key: "PROJ-1".to_string(),
                    url: "https://example.atlassian.net/browse/PROJ-1".to_string(),
                },
                BrowserPickerOption::GitHub {
                    number: 42,
                    url: "https://github.com/example/repo/pull/42".to_string(),
                },
            ],
            ..App::new()
        };
        let buffer = render(&app);
        let modifier = modifier_at(&buffer, "GitHub (#42)");
        assert!(modifier.contains(Modifier::REVERSED));
        let modifier = modifier_at(&buffer, "Jira (PROJ-1)");
        assert!(!modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn rank_hint_documents_the_o_and_capital_o_split() {
        let hint = hint_for(Screen::Rank, false);
        assert!(hint.contains("o browser"));
        assert!(hint.contains("O jira"));
    }

    #[test]
    fn status_bar_shows_active_filter_when_not_me() {
        let app = App {
            filter: AssigneeFilter::Everyone,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Filter: Everyone"));
    }

    #[test]
    fn status_bar_omits_filter_when_me() {
        let app = App::new();
        let text = buffer_text(&render(&app));
        assert!(!text.contains("Filter:"));
    }

    #[test]
    fn card_shows_assignee_line_when_filter_is_not_me() {
        let assigned = TicketSummary {
            assignee: Some("Jane Doe".to_string()),
            ..ticket("PROJ-1")
        };
        let unassigned = TicketSummary {
            key: "PROJ-2".to_string(),
            ..ticket("PROJ-2")
        };
        let app = App {
            columns: group_into_columns(vec![assigned, unassigned], &[]),
            filter: AssigneeFilter::Everyone,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Assignee: Jane Doe"));
        assert!(text.contains("Assignee: Unassigned"));
    }

    #[test]
    fn card_omits_assignee_line_when_filter_is_me() {
        let app = App {
            columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
            filter: AssigneeFilter::Me,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("Assignee:"));
    }

    fn ranked_ticket(key: &str, status: &str, assignee: Option<&str>) -> TicketSummary {
        TicketSummary {
            status: status.to_string(),
            assignee: assignee.map(str::to_string),
            ..ticket(key)
        }
    }

    #[test]
    fn draws_rank_screen_with_position_key_status_assignee_and_summary() {
        let app = App {
            screen: Screen::Rank,
            rank_tickets: vec![
                ranked_ticket("PROJ-1", "To Do", Some("Jane Doe")),
                ranked_ticket("PROJ-2", "In Progress", None),
            ],
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Priority"));
        assert!(text.contains("1."));
        assert!(text.contains("PROJ-1"));
        assert!(text.contains("To Do"));
        assert!(text.contains("Jane Doe"));
        assert!(text.contains("2."));
        assert!(text.contains("PROJ-2"));
        assert!(text.contains("In Progress"));
        assert!(text.contains("Unassigned"));
        assert!(text.contains("Fix the thing"));
    }

    #[test]
    fn rank_screen_does_not_show_board_columns_behind_it() {
        let app = App {
            screen: Screen::Rank,
            rank_tickets: vec![ranked_ticket("PROJ-1", "To Do", None)],
            ..three_column_app()
        };
        let text = buffer_text(&render(&app));
        // The board columns from `three_column_app` must not leak through;
        // the rank screen is a full replacement, not an overlay.
        assert!(!text.contains("To Do (1)"));
        assert!(!text.contains("In Progress (1)"));
        assert!(!text.contains("Done (1)"));
    }

    #[test]
    fn draws_rank_screen_empty_list_without_panicking() {
        let app = App {
            screen: Screen::Rank,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Priority"));
    }

    #[test]
    fn grabbed_row_shows_a_distinct_marker_and_title() {
        let app = App {
            screen: Screen::Rank,
            rank_tickets: vec![
                ranked_ticket("PROJ-1", "To Do", None),
                ranked_ticket("PROJ-2", "To Do", None),
            ],
            rank_selected: 0,
            rank_grab_origin: Some(0),
            rank_snapshot: Some(vec![
                ranked_ticket("PROJ-1", "To Do", None),
                ranked_ticket("PROJ-2", "To Do", None),
            ]),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("><"));
        assert!(text.contains("grabbed"));
    }

    #[test]
    fn epics_view_status_bar_names_the_view_instead_of_the_filter() {
        for screen in [Screen::Board, Screen::Detail] {
            let app = App {
                screen,
                board_view: BoardView::Epics,
                filter: AssigneeFilter::Everyone,
                columns: group_into_columns(vec![ticket("PROJ-1")], &[]),
                ..App::new()
            };
            let text = buffer_text(&render_with_size(&app, 200, 20));
            assert!(text.contains("View: Epics"), "{screen:?}:\n{text}");
            assert!(!text.contains("Filter:"), "{screen:?}:\n{text}");
        }
    }

    #[test]
    fn epics_view_hint_offers_the_way_back_and_no_ticket_only_keys() {
        let app = App {
            board_view: BoardView::Epics,
            ..App::new()
        };
        let text = buffer_text(&render_with_size(&app, 200, 20));
        assert!(text.contains("E tickets"), "{text}");
        for key in ["w work", "a audit", "m manual", "M merge", "f filter"] {
            assert!(
                !text.contains(key),
                "`{key}` is refused in the epics view:\n{text}"
            );
        }
    }

    #[test]
    fn rank_screen_status_bar_never_shows_the_board_filter_label() {
        let app = App {
            screen: Screen::Rank,
            filter: AssigneeFilter::Everyone,
            rank_tickets: vec![ranked_ticket("PROJ-1", "To Do", None)],
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("Filter:"));
    }

    fn retro_row(key: &str, run: Option<RetroRunInfo>) -> RetroRow {
        RetroRow {
            key: key.to_string(),
            summary: "Fix the thing".to_string(),
            url: format!("https://example.atlassian.net/browse/{key}"),
            run,
        }
    }

    #[test]
    fn draws_retro_list_with_run_shows_cost_and_model_mix() {
        let app = App {
            screen: Screen::Retro,
            retro_tickets: vec![retro_row(
                "PROJ-1",
                Some(RetroRunInfo {
                    cost_usd: Some(4.5),
                    model_summary: Some("fable-5 58.6k out".to_string()),
                }),
            )],
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("PROJ-1"));
        assert!(text.contains("$4.50"));
        assert!(text.contains("fable-5 58.6k out"));
        assert!(text.contains("Fix the thing"));
    }

    #[test]
    fn draws_retro_list_with_no_run_shows_no_run_not_dollar_zero() {
        let app = App {
            screen: Screen::Retro,
            retro_tickets: vec![retro_row("PROJ-1", None)],
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("no run"));
        assert!(!text.contains("$0.00"));
    }

    #[test]
    fn draws_retro_empty_list_shows_a_caught_up_message_not_a_blank_box() {
        let app = App {
            screen: Screen::Retro,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Nothing awaiting a retro verdict"));
    }

    #[test]
    fn retro_screen_does_not_show_board_columns_behind_it() {
        let app = App {
            screen: Screen::Retro,
            retro_tickets: vec![retro_row("PROJ-1", None)],
            ..three_column_app()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("To Do (1)"));
        assert!(!text.contains("In Progress (1)"));
        assert!(!text.contains("Done (1)"));
    }

    #[test]
    fn retro_hint_documents_its_keys() {
        let hint = hint_for(Screen::Retro, false);
        for key in [
            "j/k",
            "d defect",
            "c clean",
            "r refresh",
            "Esc back",
            "q quit",
        ] {
            assert!(
                hint.contains(key),
                "retro hint should mention `{key}`: {hint}"
            );
        }
    }

    #[test]
    fn draws_retro_severity_picker_lists_every_severity() {
        let app = App {
            screen: Screen::Retro,
            show_retro_severity_picker: true,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Severity"));
        assert!(text.contains("Minor"));
        assert!(text.contains("Major"));
        assert!(text.contains("Critical"));
    }

    #[test]
    fn retro_severity_label_covers_every_variant() {
        for severity in RETRO_SEVERITIES {
            assert!(!retro_severity_label(severity).is_empty());
        }
        assert_eq!(retro_severity_label(RetroSeverity::Minor), "Minor");
        assert_eq!(retro_severity_label(RetroSeverity::Major), "Major");
        assert_eq!(retro_severity_label(RetroSeverity::Critical), "Critical");
    }

    #[test]
    fn draws_retro_note_entry_shows_the_draft_and_instructions() {
        let app = App {
            screen: Screen::Retro,
            show_retro_note_entry: true,
            retro_note_draft: "it broke prod".to_string(),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Note"));
        assert!(text.contains("it broke prod"));
        assert!(text.contains("Enter to submit"));
    }

    #[test]
    fn help_overlay_documents_priority_view_keys() {
        let app = App {
            show_help: true,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("priority"));
        assert!(text.contains("grab"));
    }

    #[test]
    fn help_overlay_documents_assign_key() {
        let app = App {
            show_help: true,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("assign ticket"));
    }

    fn run_card(id: i64, ticket: &str, lane: &str, status: RunStatus) -> RunCard {
        RunCard {
            id,
            ticket: ticket.to_string(),
            lane: lane.to_string(),
            kind: "lane".to_string(),
            status,
            age_secs: 90,
            heartbeat_age_secs: Some(30),
            last_event_kind: Some("tool_use".to_string()),
            last_event_age_secs: Some(5),
            awaiting_input: false,
            checklist: None,
            scope: String::new(),
        }
    }

    fn runs_app(cards: Vec<RunCard>) -> App {
        App {
            screen: Screen::Runs,
            runs: cards,
            ..App::new()
        }
    }

    /// GitHub issue #25 view controls: active kind/scope filters stay
    /// GitHub issue #56: while network actions are out on the worker
    /// thread, the status bar shows a pending indicator naming each one, so
    /// an in-flight assign/transition/refresh is visible rather than
    /// looking like a dropped keypress. It clears with the in-flight
    /// entries themselves (see `crate::tui::app::clear_in_flight`).
    #[test]
    fn status_line_appends_pending_indicator_while_actions_are_in_flight() {
        let mut app = App::new();
        app.status_line = "Refreshing...".to_string();
        app.in_flight = vec![
            crate::tui::app::InFlight {
                kind: crate::tui::app::NetActionKind::FetchTickets,
                dedup: String::new(),
                label: "refreshing tickets".to_string(),
            },
            crate::tui::app::InFlight {
                kind: crate::tui::app::NetActionKind::Assign,
                dedup: "PROJ-1".to_string(),
                label: "assigning PROJ-1".to_string(),
            },
        ];

        assert_eq!(
            status_line_text(&app),
            "Refreshing...  |  working: refreshing tickets, assigning PROJ-1"
        );
    }

    #[test]
    fn pending_indicator_stands_alone_when_the_status_line_is_empty() {
        let mut app = App::new();
        app.in_flight = vec![crate::tui::app::InFlight {
            kind: crate::tui::app::NetActionKind::Assign,
            dedup: "PROJ-1".to_string(),
            label: "assigning PROJ-1".to_string(),
        }];

        assert_eq!(status_line_text(&app), "working: assigning PROJ-1");
    }

    /// visible as a status-bar prefix, mirroring the board's assignee-filter
    /// prefix, so the operator never mistakes a filtered view for the whole.
    #[test]
    fn status_line_prefixes_active_run_view_filters_on_the_runs_screen() {
        let mut app = runs_app(vec![]);
        app.status_line = "Reaped 1 dead run(s)".to_string();
        app.runs_kind_filter = Some("lane".to_string());
        app.runs_scope_filter = Some("github:a/b".to_string());

        assert_eq!(
            status_line_text(&app),
            "Filter: kind lane, scope github:a/b  |  Reaped 1 dead run(s)"
        );
    }

    #[test]
    fn status_line_is_unprefixed_with_no_run_view_filters() {
        let mut app = runs_app(vec![]);
        app.status_line = "Reaped 1 dead run(s)".to_string();

        assert_eq!(status_line_text(&app), "Reaped 1 dead run(s)");
    }

    #[test]
    fn draws_runs_board_with_all_six_column_titles() {
        let app = runs_app(vec![]);
        // Seven columns (Queued/Running/Blocked/Review/Done/Failed/
        // Interrupted) no longer fit the 80-column default without
        // truncating a title -- widen the terminal like the other
        // board-with-titles tests below. "Interrupted (0)" is the longest
        // title, so this one needs more room than the rest.
        let text = buffer_text(&render_with_size(&app, 140, 24));
        assert!(text.contains("Queued (0)"));
        assert!(text.contains("Running (0)"));
        assert!(text.contains("Blocked (0)"));
        assert!(text.contains("Review (0)"));
        assert!(text.contains("Done (0)"));
        assert!(text.contains("Failed (0)"));
        assert!(text.contains("Interrupted (0)"));
    }

    #[test]
    fn draws_runs_board_with_a_cards_ticket_and_lane_visible() {
        let app = runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)]);
        let text = buffer_text(&render_with_size(&app, 112, 24));
        assert!(text.contains("Running (1)"));
        assert!(text.contains("PROJ-1"));
        assert!(text.contains("backend"));
    }

    #[test]
    fn running_column_title_carries_its_status_color() {
        let app = runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)]);
        let buffer = render_with_size(&app, 112, 24);
        let cell = cell_at(&buffer, "Running (1)").expect("Running column title renders");
        assert_eq!(
            Some(cell.fg),
            theme::run_status_style(RunStatus::Running).fg
        );
    }

    #[test]
    fn non_lane_run_card_renders_its_kind_badge_styled() {
        let card = RunCard {
            kind: "audit".to_string(),
            ..run_card(1, "PROJ-1", "backend", RunStatus::Running)
        };
        // A wide terminal so the kanban columns are wide enough for the lane
        // name plus the appended kind badge to render unclipped.
        let buffer = render_with_size(&runs_app(vec![card]), 160, 24);
        let text = buffer_text(&buffer);
        assert!(text.contains("backend audit"));
        let cell = cell_at(&buffer, "audit").expect("kind badge text renders");
        assert_eq!(Some(cell.fg), theme::kind_style("audit").fg);
    }

    #[test]
    fn lane_run_card_renders_no_kind_badge() {
        let card = run_card(1, "PROJ-1", "backend", RunStatus::Running);
        assert_eq!(card.kind, "lane");
        let text = buffer_text(&render_with_size(&runs_app(vec![card]), 160, 24));
        let lane_line = text
            .lines()
            .find(|line| line.contains("backend"))
            .expect("expected a line with the card's lane");
        assert!(!lane_line.contains("audit"));
        assert!(!lane_line.contains("create"));
    }

    #[test]
    fn stale_running_card_shows_a_marker() {
        let stale = RunCard {
            heartbeat_age_secs: Some(601),
            ..run_card(1, "PROJ-1", "backend", RunStatus::Running)
        };
        let text = buffer_text(&render(&runs_app(vec![stale])));
        assert!(text.contains('!'));
    }

    #[test]
    fn fresh_running_card_shows_no_stale_marker() {
        let fresh = RunCard {
            heartbeat_age_secs: Some(30),
            ..run_card(1, "PROJ-1", "backend", RunStatus::Running)
        };
        let text = buffer_text(&render(&runs_app(vec![fresh])));
        assert!(!text.contains('!'));
    }

    #[test]
    fn awaiting_run_card_shows_waiting_marker_styled_bold_yellow() {
        let card = RunCard {
            awaiting_input: true,
            ..run_card(1, "PROJ-1", "backend", RunStatus::Running)
        };
        let buffer = render_with_size(&runs_app(vec![card]), 160, 24);
        let text = buffer_text(&buffer);
        assert!(text.contains("waiting"));
        let cell = cell_at(&buffer, "waiting").expect("waiting marker renders");
        assert_eq!(Some(cell.fg), theme::AWAITING_INPUT.fg);
        assert!(cell.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn non_awaiting_run_card_shows_no_waiting_marker() {
        let card = run_card(1, "PROJ-1", "backend", RunStatus::Running);
        assert!(!card.awaiting_input);
        let text = buffer_text(&render(&runs_app(vec![card])));
        assert!(!text.contains("waiting"));
    }

    #[test]
    fn selected_awaiting_run_card_still_carries_reversed_modifier() {
        let card = RunCard {
            awaiting_input: true,
            ..run_card(1, "PROJ-1", "backend", RunStatus::Running)
        };
        // RunStatus::Running is RUN_COLUMNS[1]; selecting its only row picks
        // this card.
        let app = App {
            runs_selected_col: 1,
            runs_selected_row: 0,
            ..runs_app(vec![card])
        };
        // A wide terminal so the lane name plus the appended waiting badge
        // renders unclipped, per non_lane_run_card_renders_its_kind_badge_styled.
        let buffer = render_with_size(&app, 160, 24);
        let modifier = modifier_at(&buffer, "waiting");
        assert!(
            modifier.contains(Modifier::REVERSED),
            "selection contract (REVERSED) must survive on a waiting card"
        );
    }

    #[test]
    fn run_detail_overlay_leaves_column_titles_visible() {
        let app = App {
            show_run_detail: true,
            run_detail: None,
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render_with_size(&app, 112, 24));
        assert!(text.contains("Running (1)"));
        assert!(text.contains("Loading..."));
    }

    #[test]
    fn run_detail_overlay_shows_loaded_fields_and_events() {
        let detail = crate::tui::app::RunDetail {
            id: 1,
            ticket: "PROJ-1".to_string(),
            lane: "backend".to_string(),
            kind: "lane".to_string(),
            status: RunStatus::Running,
            worktree: "/tmp/wt".to_string(),
            branch: Some("proj-1".to_string()),
            pid: Some(4242),
            session_id: Some("sess-abc".to_string()),
            cost_usd: Some(1.5),
            num_turns: Some(3),
            pr_url: None,
            blocker: None,
            started_at: "2020-01-01T00:00:00.000Z".to_string(),
            ended_at: None,
            events: vec![crate::tui::app::RunDetailEvent {
                at: "2020-01-01T00:00:01.000Z".to_string(),
                kind: "tool_use".to_string(),
                detail: None,
            }],
            checklist: None,
            tool_counts: vec![],
            model_usage: None,
            agent_usage: vec![],
            mem_current_bytes: None,
            mem_peak_bytes: None,
            chat: None,
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Run 1: PROJ-1"));
        assert!(text.contains("sess-abc"));
        assert!(text.contains("tool_use"));
    }

    fn run_detail_with_last_event(
        status: RunStatus,
        last_event_kind: &str,
    ) -> crate::tui::app::RunDetail {
        crate::tui::app::RunDetail {
            id: 1,
            ticket: "PROJ-1".to_string(),
            lane: "backend".to_string(),
            kind: "lane".to_string(),
            status,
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
            events: vec![crate::tui::app::RunDetailEvent {
                at: "2020-01-01T00:00:01.000Z".to_string(),
                kind: last_event_kind.to_string(),
                detail: None,
            }],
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
    fn run_detail_overlay_shows_waiting_next_to_status_when_awaiting_input() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail_with_last_event(RunStatus::Running, "await")),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        // The identity column is roughly a third of the window's width; a
        // narrow terminal clips "status: running (waiting)" before the
        // marker, same as non_lane_run_card_renders_its_kind_badge_styled's
        // rationale for widening its render.
        let buffer = render_with_size(&app, 160, 24);
        let text = buffer_text(&buffer);
        assert!(text.contains("(waiting)"));
        let cell = cell_at(&buffer, "(waiting)").expect("waiting marker renders");
        assert_eq!(Some(cell.fg), theme::AWAITING_INPUT.fg);
    }

    #[test]
    fn run_detail_overlay_omits_waiting_when_last_event_is_not_await() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail_with_last_event(RunStatus::Running, "tool")),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("(waiting)"));
    }

    #[test]
    fn run_detail_overlay_omits_waiting_for_a_finished_run_with_trailing_await() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail_with_last_event(RunStatus::Done, "await")),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("(waiting)"));
    }

    #[test]
    fn run_detail_overlay_renders_events_newest_first() {
        let detail = crate::tui::app::RunDetail {
            events: vec![
                crate::tui::app::RunDetailEvent {
                    at: "2020-01-01T00:00:01.000Z".to_string(),
                    kind: "first".to_string(),
                    detail: None,
                },
                crate::tui::app::RunDetailEvent {
                    at: "2020-01-01T00:00:02.000Z".to_string(),
                    kind: "second".to_string(),
                    detail: None,
                },
            ],
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        let first_pos = text.find("second").expect("second event present");
        let second_pos = text.find("first").expect("first event present");
        assert!(
            first_pos < second_pos,
            "expected newest event (second) to render before oldest event (first): {text}"
        );
    }

    fn checklist(items: &[(&str, bool)]) -> crate::runs::ChecklistState {
        crate::runs::ChecklistState {
            items: items
                .iter()
                .map(|(text, done)| crate::runs::ChecklistItem {
                    text: text.to_string(),
                    done: *done,
                })
                .collect(),
        }
    }

    #[test]
    fn run_detail_overlay_renders_checklist_section_above_events() {
        let detail = crate::tui::app::RunDetail {
            checklist: Some(checklist(&[
                ("write tests", true),
                ("implement", true),
                ("review", false),
            ])),
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Checklist 2/3"));
        assert!(text.contains("[x] write tests"));
        assert!(text.contains("[x] implement"));
        assert!(text.contains("[ ] review"));
    }

    #[test]
    fn checklist_done_line_is_green_and_pending_line_is_dim() {
        let detail = crate::tui::app::RunDetail {
            checklist: Some(checklist(&[("write tests", true), ("review", false)])),
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let buffer = render(&app);
        let done_cell = cell_at(&buffer, "[x] write tests").expect("done item renders");
        let pending_cell = cell_at(&buffer, "[ ] review").expect("pending item renders");
        assert_eq!(Some(done_cell.fg), theme::CHECKLIST_DONE.fg);
        assert_eq!(Some(pending_cell.fg), theme::CHECKLIST_PENDING.fg);
    }

    #[test]
    fn run_detail_overlay_with_no_checklist_shows_a_placeholder() {
        // Rewritten for the panel-grid redesign: the Checklist panel always
        // renders (a stable frame across refreshes), so an absent checklist
        // now means a placeholder, not a missing section.
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail_fixture()),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let buffer = render(&app);
        let text = buffer_text(&buffer);
        assert!(text.contains("Checklist"));
        assert!(text.contains("no checklist"));
        let cell = cell_at(&buffer, "no checklist").expect("placeholder renders");
        assert_eq!(Some(cell.fg), theme::DIM.fg);
    }

    #[test]
    fn run_detail_overlay_renders_friendly_tool_event_detail() {
        let detail = crate::tui::app::RunDetail {
            events: vec![crate::tui::app::RunDetailEvent {
                at: "2020-01-01T00:00:01.000Z".to_string(),
                kind: "tool".to_string(),
                detail: Some(r#"{"tool":"Bash","summary":"cargo test"}"#.to_string()),
            }],
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Bash — cargo test"));
        assert!(!text.contains("\"tool\":\"Bash\""));
    }

    #[test]
    fn run_detail_overlay_shows_tools_summary_line() {
        let detail = crate::tui::app::RunDetail {
            tool_counts: vec![("Bash".to_string(), 2), ("Edit".to_string(), 1)],
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Tools: Bash \u{d7}2, Edit \u{d7}1"));
    }

    #[test]
    fn run_detail_overlay_renders_model_usage_section() {
        let detail = crate::tui::app::RunDetail {
            model_usage: Some(crate::tui::app::RunModelUsage {
                label: "Model usage",
                lines: vec!["claude-fable-5  $13.00  out 58.6k, in 146".to_string()],
            }),
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Model usage"));
        assert!(text.contains("$13.00"));
    }

    #[test]
    fn run_detail_overlay_with_no_model_usage_has_no_model_usage_section() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail_fixture()),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("Model usage"));
    }

    #[test]
    fn run_detail_overlay_renders_agent_usage_section() {
        let detail = crate::tui::app::RunDetail {
            agent_usage: vec!["elixir-implementer  3x, out 1.1k, in 2, cache-read 87.5k, cache-write 3.0k, tools 38".to_string()],
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Agent usage"));
        assert!(text.contains("elixir-implementer"));
    }

    #[test]
    fn run_detail_overlay_with_no_agent_usage_has_no_agent_usage_section() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail_fixture()),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("Agent usage"));
    }

    fn chat_message(
        id: i64,
        at: &str,
        from: &str,
        to: &str,
        body: &str,
    ) -> crate::work::thatch_chat::ChatMessage {
        crate::work::thatch_chat::ChatMessage {
            id,
            at: at.to_string(),
            from: from.to_string(),
            to: to.to_string(),
            body: body.to_string(),
            broadcast: false,
            read: false,
        }
    }

    #[test]
    fn run_detail_overlay_renders_the_lanes_chat_with_time_and_peer() {
        let detail = crate::tui::app::RunDetail {
            chat: Some(crate::work::thatch_chat::LaneChat {
                name: "lane-00007".to_string(),
                messages: vec![
                    chat_message(
                        1,
                        "2026-11-19T10:00:05Z",
                        "lane-00007",
                        "coord-00001",
                        "which base?",
                    ),
                    chat_message(
                        2,
                        "2026-11-19T10:02:09Z",
                        "coord-00001",
                        "lane-00007",
                        "main",
                    ),
                ],
            }),
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Chat lane-00007"));
        assert!(
            !text.contains("awaiting reply"),
            "the lane's question was answered"
        );
        assert!(
            text.contains("10:00:05 -> coord-00001: which base?"),
            "{text}"
        );
        assert!(text.contains("10:02:09 <- coord-00001: main"), "{text}");
    }

    #[test]
    fn run_detail_overlay_titles_the_chat_awaiting_reply_when_unanswered() {
        let detail = crate::tui::app::RunDetail {
            chat: Some(crate::work::thatch_chat::LaneChat {
                name: "lane-00007".to_string(),
                messages: vec![chat_message(
                    1,
                    "2026-11-19T10:00:05Z",
                    "lane-00007",
                    "coord-00001",
                    "which base?",
                )],
            }),
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Chat lane-00007 (awaiting reply)"), "{text}");
    }

    #[test]
    fn run_detail_overlay_with_an_empty_chat_says_no_messages() {
        let detail = crate::tui::app::RunDetail {
            chat: Some(crate::work::thatch_chat::LaneChat {
                name: "lane-00007".to_string(),
                messages: vec![],
            }),
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Chat lane-00007"));
        assert!(text.contains("no messages"));
    }

    #[test]
    fn run_detail_overlay_without_chat_has_no_chat_section() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail_fixture()),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("Chat "));
    }

    #[test]
    fn run_detail_overlay_with_no_tool_events_has_no_tools_line() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail_fixture()),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("Tools:"));
    }

    fn run_detail_fixture() -> crate::tui::app::RunDetail {
        crate::tui::app::RunDetail {
            id: 1,
            ticket: "PROJ-1".to_string(),
            lane: "backend".to_string(),
            kind: "lane".to_string(),
            status: RunStatus::Running,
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
    fn run_detail_overlay_shows_a_live_runs_current_and_peak_memory() {
        let detail = crate::tui::app::RunDetail {
            mem_current_bytes: Some(1536 * 1024 * 1024),
            mem_peak_bytes: Some(2048 * 1024 * 1024),
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render_with_size(&app, 120, 40));
        assert!(text.contains("1.5 GB (peak 2.0 GB)"), "{text}");
    }

    #[test]
    fn run_detail_overlay_shows_a_finished_runs_peak_memory() {
        let detail = crate::tui::app::RunDetail {
            status: RunStatus::Done,
            mem_current_bytes: Some(100 * 1024 * 1024),
            mem_peak_bytes: Some(2048 * 1024 * 1024),
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Done)])
        };
        let text = buffer_text(&render_with_size(&app, 120, 40));
        assert!(text.contains("peak 2.0 GB"), "{text}");
        assert!(!text.contains("100 MB"), "{text}");
    }

    #[test]
    fn run_detail_overlay_with_no_usage_shows_a_placeholder() {
        let app = App {
            show_run_detail: true,
            run_detail: Some(run_detail_fixture()),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let buffer = render(&app);
        let text = buffer_text(&buffer);
        assert!(text.contains("Usage"));
        assert!(text.contains("no usage yet"));
        let cell = cell_at(&buffer, "no usage yet").expect("placeholder renders");
        assert_eq!(Some(cell.fg), theme::DIM.fg);
    }

    #[test]
    fn run_detail_overlay_truncates_an_overflowing_checklist_with_a_more_marker() {
        let items: Vec<(&str, bool)> = (0..20).map(|_| ("task", false)).collect();
        let detail = crate::tui::app::RunDetail {
            checklist: Some(checklist(&items)),
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render_with_size(&app, 100, 40));
        assert!(
            text.contains("more"),
            "20 checklist items must overflow the fixed-height panel: {text}"
        );
        assert!(
            !text.contains("\u{2026}"),
            "house rule is ASCII dots, not an ellipsis"
        );
        assert!(text.contains("..."));
    }

    #[test]
    fn run_detail_overlay_truncates_overflowing_agent_usage_with_a_more_marker() {
        let agent_usage: Vec<String> = (0..20).map(|n| format!("agent-{n} usage")).collect();
        let detail = crate::tui::app::RunDetail {
            agent_usage,
            ..run_detail_fixture()
        };
        let app = App {
            show_run_detail: true,
            run_detail: Some(detail),
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };
        let text = buffer_text(&render_with_size(&app, 100, 40));
        assert!(
            text.contains("... +"),
            "20 agent usage lines must overflow the fixed-height panel: {text}"
        );
    }

    #[test]
    fn run_detail_overlay_scroll_moves_events_but_leaves_header_intact() {
        let events: Vec<crate::tui::app::RunDetailEvent> = (0..8)
            .map(|n| crate::tui::app::RunDetailEvent {
                at: format!("2020-01-01T00:00:{n:02}.000Z"),
                kind: format!("event-{n}"),
                detail: None,
            })
            .collect();
        let detail = crate::tui::app::RunDetail {
            events,
            ..run_detail_fixture()
        };
        let app_at = |scroll: u16| App {
            show_run_detail: true,
            run_detail: Some(detail.clone()),
            run_detail_scroll: scroll,
            ..runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)])
        };

        let unscrolled = render_with_size(&app_at(0), 100, 40);
        let scrolled = render_with_size(&app_at(1), 100, 40);

        // The header's "lane: backend" line does not move when only the
        // events panel scrolls.
        let lane_before = cell_pos(&unscrolled, "backend").expect("lane value renders");
        let lane_after = cell_pos(&scrolled, "backend").expect("lane value renders after scroll");
        assert_eq!(lane_before, lane_after);

        // Newest-first events: unscrolled shows "event-7" as the topmost
        // event line; scrolling by one row drops it off the top.
        assert!(buffer_text(&unscrolled).contains("event-7"));
        assert!(!buffer_text(&scrolled).contains("event-7"));
    }

    #[test]
    fn run_detail_overlay_renders_on_board_when_show_run_detail() {
        let app = App {
            screen: Screen::Board,
            show_run_detail: true,
            run_detail: Some(run_detail_fixture()),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("Run 1: PROJ-1"));
    }

    #[test]
    fn run_detail_overlay_does_not_render_on_board_when_show_run_detail_is_false() {
        let app = App {
            screen: Screen::Board,
            show_run_detail: false,
            run_detail: Some(run_detail_fixture()),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("Run 1: PROJ-1"));
    }

    #[test]
    fn run_detail_overlay_does_not_render_on_rank_even_when_show_run_detail() {
        let app = App {
            screen: Screen::Rank,
            show_run_detail: true,
            run_detail: Some(run_detail_fixture()),
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(!text.contains("Run 1: PROJ-1"));
    }

    #[test]
    fn board_hint_switches_to_the_overlay_variant_while_open() {
        let closed = hint_for(Screen::Board, false);
        let open = hint_for(Screen::Board, true);
        assert!(closed.contains("v view run"));
        assert!(open.contains("Esc/q close"));
        assert!(open.contains("j/k scroll"));
        assert!(open.contains("r refresh"));
        assert_ne!(closed, open);
    }

    #[test]
    fn runs_board_card_shows_checklist_progress() {
        let card = RunCard {
            checklist: Some(checklist(&[
                ("a", true),
                ("b", true),
                ("c", true),
                ("d", false),
            ])),
            ..run_card(1, "PROJ-1", "backend", RunStatus::Running)
        };
        let text = buffer_text(&render_with_size(&runs_app(vec![card]), 112, 24));
        assert!(text.contains("3/4"));
    }

    #[test]
    fn runs_board_card_with_no_checklist_shows_no_progress_marker() {
        let app = runs_app(vec![run_card(1, "PROJ-1", "backend", RunStatus::Running)]);
        let text = buffer_text(&render(&app));
        let lane_line = text
            .lines()
            .find(|line| line.contains("backend"))
            .expect("expected a line with the card's lane");
        assert!(!lane_line.contains('/'));
    }

    #[test]
    fn runs_hint_mentions_detail_and_refresh() {
        let hint = hint_for(Screen::Runs, false);
        assert!(hint.contains("enter"));
        assert!(hint.contains("refresh"));
    }

    // --- Screen::Overview (GitHub issue #83) ---

    fn overview_row(scope: &str, ticket: &str, stage: Stage) -> OverviewRow {
        OverviewRow {
            key: crate::runs::overview::TicketKey::new(scope, ticket),
            stage,
            stage_age_secs: 120,
            run_id: Some(1),
            run_status: Some(RunStatus::Running),
            kind: Some("lane".to_string()),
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

    fn overview_app(rows: Vec<OverviewRow>) -> App {
        App {
            screen: Screen::Overview,
            overview_rows: rows,
            ..App::new()
        }
    }

    fn line_of(text: &str, needle: &str) -> Option<usize> {
        text.lines().position(|line| line.contains(needle))
    }

    #[test]
    fn overview_lists_the_queue_in_order_with_stage_and_project() {
        let app = overview_app(vec![
            overview_row("github:me/alpha", "GH-1", Stage::NeedsInput),
            overview_row("github:me/beta", "GH-2", Stage::Running),
        ]);
        let text = buffer_text(&render_with_size(&app, 100, 24));

        let first = line_of(&text, "GH-1").expect("GH-1 row renders");
        let second = line_of(&text, "GH-2").expect("GH-2 row renders");
        assert!(first < second, "{text}");
        let first_line = text.lines().nth(first).unwrap();
        assert!(first_line.contains("needs input"), "{first_line}");
        assert!(first_line.contains("alpha"), "{first_line}");
    }

    #[test]
    fn awaiting_review_rows_show_the_stage_and_fix_rounds_in_both_layouts() {
        let row = OverviewRow {
            fix_rounds: 2,
            ..overview_row("github:me/alpha", "GH-1", Stage::AwaitingReview)
        };
        let app = overview_app(vec![row.clone()]);
        let text = buffer_text(&render_with_size(&app, 120, 24));
        let line = text.lines().nth(line_of(&text, "GH-1").unwrap()).unwrap();
        assert!(line.contains("awaiting review"), "{line}");
        assert!(line.contains("2 fixes"), "{line}");

        let app = App {
            overview_layout: OverviewLayout::Columns,
            ..overview_app(vec![row])
        };
        let text = buffer_text(&render_with_size(&app, 320, 24));
        assert!(text.contains("Awaiting review (1)"), "{text}");
        assert!(text.contains("2 fixes"), "{text}");
    }

    #[test]
    fn rows_without_fix_rounds_show_no_fix_count() {
        let app = overview_app(vec![overview_row(
            "github:me/alpha",
            "GH-1",
            Stage::AwaitingReview,
        )]);
        let text = buffer_text(&render_with_size(&app, 120, 24));
        let line = text.lines().nth(line_of(&text, "GH-1").unwrap()).unwrap();
        assert!(!line.contains("fix"), "{line}");
    }

    #[test]
    fn overview_rows_show_the_auto_review_round_in_both_layouts() {
        let row = OverviewRow {
            auto_review_round: Some("2/2 capped".to_string()),
            ..overview_row("github:me/alpha", "GH-1", Stage::NeedsReview)
        };
        let app = overview_app(vec![row.clone()]);
        let text = buffer_text(&render_with_size(&app, 120, 24));
        let line = text.lines().nth(line_of(&text, "GH-1").unwrap()).unwrap();
        assert!(line.contains("review 2/2 capped"), "{line}");

        let app = App {
            overview_layout: OverviewLayout::Columns,
            ..overview_app(vec![row])
        };
        let text = buffer_text(&render_with_size(&app, 240, 24));
        assert!(text.contains("review 2/2"), "{text}");
    }

    #[test]
    fn overview_rows_show_the_github_review_import_in_both_layouts() {
        let row = OverviewRow {
            review_import: Some("fix".to_string()),
            ..overview_row("github:me/alpha", "GH-1", Stage::NeedsReview)
        };
        let app = overview_app(vec![row.clone()]);
        let text = buffer_text(&render_with_size(&app, 120, 24));
        let line = text.lines().nth(line_of(&text, "GH-1").unwrap()).unwrap();
        assert!(line.contains("gh fix"), "{line}");

        let app = App {
            overview_layout: OverviewLayout::Columns,
            ..overview_app(vec![row])
        };
        let text = buffer_text(&render_with_size(&app, 240, 24));
        assert!(text.contains("gh fix"), "{text}");
    }

    #[test]
    fn overview_rows_show_a_chat_badge_while_awaiting_a_reply_in_both_layouts() {
        let row = OverviewRow {
            awaiting_reply: true,
            ..overview_row("github:me/alpha", "GH-1", Stage::NeedsInput)
        };
        let app = overview_app(vec![row.clone()]);
        let text = buffer_text(&render_with_size(&app, 120, 24));
        let line = text.lines().nth(line_of(&text, "GH-1").unwrap()).unwrap();
        assert!(line.contains("chat?"), "{line}");

        let app = App {
            overview_layout: OverviewLayout::Columns,
            ..overview_app(vec![row])
        };
        let text = buffer_text(&render_with_size(&app, 240, 24));
        assert!(text.contains("chat?"), "{text}");
    }

    #[test]
    fn overview_rows_have_no_chat_badge_when_not_awaiting_a_reply() {
        let app = overview_app(vec![overview_row(
            "github:me/alpha",
            "GH-1",
            Stage::Running,
        )]);
        let text = buffer_text(&render_with_size(&app, 120, 24));
        assert!(!text.contains("chat?"), "{text}");
    }

    #[test]
    fn overview_strip_counts_each_projects_rows_by_stage() {
        let app = overview_app(vec![
            overview_row("github:me/alpha", "GH-1", Stage::NeedsInput),
            overview_row("github:me/alpha", "GH-2", Stage::Running),
            overview_row("github:me/alpha", "GH-3", Stage::Running),
            overview_row("github:me/beta", "GH-4", Stage::Stuck),
        ]);
        let text = buffer_text(&render_with_size(&app, 100, 24));

        assert!(text.contains("alpha  1 needs input · 2 running"), "{text}");
        assert!(text.contains("beta   1 stuck"), "{text}");
    }

    // --- autopilot (GitHub issue #116) ---

    fn autopilot_status(
        scope: &str,
        enabled: bool,
        refusal: Option<&str>,
    ) -> crate::work::autopilot::AutopilotStatus {
        crate::work::autopilot::AutopilotStatus {
            scope: scope.to_string(),
            enabled,
            running_lanes: vec!["GH-1".to_string()],
            max_lanes: 2,
            last_refusal: refusal.map(str::to_string),
            blocked_age_secs: None,
            last_launch_age_secs: None,
            priority_epic: None,
            merge_epic: None,
        }
    }

    #[test]
    fn overview_strip_shows_each_scopes_autopilot_and_its_refusal() {
        let mut app = overview_app(vec![
            overview_row("github:me/alpha", "GH-1", Stage::Running),
            overview_row("github:me/beta", "GH-4", Stage::Stuck),
        ]);
        app.autopilot = vec![
            autopilot_status("github:me/alpha", true, Some("paused: usage 87%")),
            autopilot_status("github:me/beta", false, None),
        ];
        let text = buffer_text(&render_with_size(&app, 120, 24));

        let alpha = text.lines().find(|l| l.contains("alpha  1 running"));
        assert!(
            alpha
                .unwrap()
                .contains("autopilot on · lanes 1/2 (GH-1) · paused: usage 87%"),
            "{text}"
        );
        let beta = text.lines().find(|l| l.contains("beta   1 stuck"));
        assert!(!beta.unwrap().contains("autopilot"), "{text}");
    }

    #[test]
    fn overview_header_counts_the_scopes_with_autopilot_on() {
        let mut app = App {
            system_header: Some(system_header(
                crate::runs::footprint::MemoryPressure::Normal,
            )),
            ..overview_app(vec![overview_row(
                "github:me/alpha",
                "GH-1",
                Stage::Running,
            )])
        };
        app.autopilot = vec![autopilot_status("github:me/alpha", true, None)];
        let text = buffer_text(&render_with_size(&app, 160, 24));
        let header = text.lines().next().unwrap();
        assert!(header.contains("autopilot on: 1"), "{header}");
    }

    #[test]
    fn board_status_bar_shows_its_scopes_autopilot() {
        let mut app = App {
            autopilot_scope: Some("github:me/alpha".to_string()),
            ..App::new()
        };
        app.autopilot = vec![autopilot_status("github:me/alpha", false, None)];
        assert!(status_line_text(&app).starts_with("autopilot off"));

        app.autopilot = vec![autopilot_status("github:me/alpha", true, None)];
        app.autopilot_errors
            .insert("github:me/alpha".to_string(), "gh: timed out".to_string());
        app.status_line = "loaded".to_string();
        assert_eq!(
            status_line_text(&app),
            "autopilot on · lanes 1/2 (GH-1) · tick failed: gh: timed out  |  loaded"
        );
    }

    #[test]
    fn help_and_hints_name_the_autopilot_key() {
        let app = App {
            show_help: true,
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        assert!(text.contains("toggle autopilot"), "{text}");
        assert!(hint_for(Screen::Board, false).contains("P autopilot"));
        assert!(hint_for(Screen::Overview, false).contains("P: autopilot"));
    }

    fn system_header(pressure: crate::runs::footprint::MemoryPressure) -> SystemHeader {
        SystemHeader {
            lanes: 2,
            lane_cpu_percent: Some(150.0),
            lane_mem_bytes: None,
            host_cores: 8,
            host_mem_bytes: None,
            pressure,
            budget: None,
            build_slots: None,
        }
    }

    #[test]
    fn overview_shows_the_system_header_above_the_projects() {
        let app = App {
            system_header: Some(system_header(
                crate::runs::footprint::MemoryPressure::Normal,
            )),
            ..overview_app(vec![overview_row(
                "github:me/alpha",
                "GH-1",
                Stage::Running,
            )])
        };
        let text = buffer_text(&render_with_size(&app, 140, 24));

        let header = line_of(&text, "2 lanes · cpu 150% of 8 cores").expect("header renders");
        let projects = line_of(&text, "Projects").unwrap();
        assert!(header < projects, "{text}");
    }

    #[test]
    fn overview_header_says_sampling_before_the_first_load() {
        let text = buffer_text(&render_with_size(&overview_app(Vec::new()), 100, 24));
        assert!(text.contains("sampling system"), "{text}");
    }

    #[test]
    fn overview_header_warns_when_a_launch_would_be_refused() {
        let app = App {
            system_header: Some(system_header(crate::runs::footprint::MemoryPressure::Warn)),
            ..overview_app(Vec::new())
        };
        let buffer = render_with_size(&app, 140, 24);
        let row = line_of(&buffer_text(&buffer), "2 lanes").unwrap() as u16;
        let cell = (0..buffer.area.width)
            .map(|x| &buffer[(x, row)])
            .find(|cell| cell.symbol() == "2")
            .unwrap();
        assert_eq!(cell.fg, theme::STALE_MARKER.fg.unwrap());
    }

    #[test]
    fn overview_with_no_rows_says_nothing_is_in_flight() {
        let text = buffer_text(&render_with_size(&overview_app(Vec::new()), 100, 24));
        assert!(text.contains("Nothing in flight"), "{text}");
    }

    #[test]
    fn overview_stage_label_carries_its_stage_color() {
        let app = overview_app(vec![overview_row("github:me/alpha", "GH-1", Stage::Stuck)]);
        let buffer = render_with_size(&app, 100, 24);
        let row = line_of(&buffer_text(&buffer), "GH-1").unwrap() as u16;
        let cell = (0..buffer.area.width)
            .map(|x| &buffer[(x, row)])
            .find(|cell| cell.symbol() == "s")
            .expect("stage label renders");
        assert_eq!(cell.fg, theme::stage_style(Stage::Stuck).fg.unwrap());
    }

    #[test]
    fn overview_and_watch_hints_name_the_switch_key() {
        assert!(hint_for(Screen::Overview, false).contains("Tab: watch"));
        assert!(hint_for(Screen::Overview, false).contains("s: attach"));
        assert!(hint_for(Screen::Runs, false).contains("Tab: overview"));
    }

    /// GitHub issue #247: the merge queue view lists each scope's merge
    /// epic and rows in order with their source and state.
    #[test]
    fn merge_queue_view_lists_rows_with_source_and_state() {
        use crate::runs::merge_queue::QueueSource;
        use crate::tui::merge_queue::{MergeQueueView, QueueRow, ScopeQueue};
        use crate::work::auto_merge::RowState;
        let app = App {
            screen: Screen::MergeQueue,
            merge_queue_view: MergeQueueView {
                scopes: vec![ScopeQueue {
                    scope: "github:o/r".to_string(),
                    merge_epic: Some("GH-100".to_string()),
                    rows: vec![
                        QueueRow {
                            ticket: "GH-2".to_string(),
                            source: QueueSource::Manual,
                            state: RowState::Waiting(Some("checks pending".to_string())),
                        },
                        QueueRow {
                            ticket: "GH-1".to_string(),
                            source: QueueSource::Autopilot,
                            state: RowState::Held("conflicts".to_string()),
                        },
                    ],
                }],
                ..MergeQueueView::default()
            },
            ..App::new()
        };
        let text = buffer_text(&render(&app));
        for phrase in [
            "Merge queue",
            "github:o/r",
            "merge epic GH-100",
            "1. GH-2",
            "manual",
            "waiting: checks pending",
            "2. GH-1",
            "autopilot",
            "held: conflicts",
        ] {
            assert!(text.contains(phrase), "missing `{phrase}`:\n{text}");
        }
    }

    /// GitHub issue #88.
    #[test]
    fn overview_hint_names_the_write_actions() {
        let hint = hint_for(Screen::Overview, false);
        for key in [
            "V: vdiff",
            "F: fix",
            "M: merge",
            "Space: batch",
            "+: merge queue",
            "Q: queue view",
        ] {
            assert!(hint.contains(key), "{hint}");
        }
    }

    /// A row queued for a batch merge carries the board's queued glyph,
    /// matched by `(scope, ticket)`: the same key in another repo isn't
    /// queued.
    #[test]
    fn overview_marks_only_the_queued_scopes_row() {
        let mut app = overview_app(vec![
            overview_row("github:me/alpha", "GH-1", Stage::ReadyToMerge),
            overview_row("github:me/beta", "GH-1", Stage::ReadyToMerge),
        ]);
        app.overview_merge_queue.insert(
            crate::runs::overview::TicketKey::new("github:me/beta", "GH-1"),
            std::path::PathBuf::from("/repos/beta"),
        );
        let text = buffer_text(&render_with_size(&app, 100, 24));
        let alpha = text
            .lines()
            .find(|l| l.contains("alpha ") && l.contains("GH-1"));
        let beta = text
            .lines()
            .find(|l| l.contains("beta ") && l.contains("GH-1"));
        let marker = format!("GH-1 {}", theme::MERGE_QUEUED_GLYPH);
        assert!(!alpha.unwrap().contains(&marker), "{text}");
        assert!(beta.unwrap().contains(&marker), "{text}");
    }

    #[test]
    fn overview_merge_confirm_lists_each_repos_tm_merge() {
        use crate::tui::overview_actions::{OverviewMergeBatch, OverviewMergeConfirm};
        let mut app = overview_app(Vec::new());
        app.overview_merge_confirm = Some(OverviewMergeConfirm {
            batches: vec![
                OverviewMergeBatch {
                    scope: "github:me/alpha".to_string(),
                    repo_root: std::path::PathBuf::from("/repos/alpha"),
                    keys: vec!["GH-1".to_string(), "GH-2".to_string()],
                },
                OverviewMergeBatch {
                    scope: "github:me/beta".to_string(),
                    repo_root: std::path::PathBuf::from("/repos/beta"),
                    keys: vec!["GH-7".to_string()],
                },
            ],
        });
        let text = buffer_text(&render_with_size(&app, 100, 30));
        assert!(text.contains("Merge"), "{text}");
        assert!(text.contains("alpha: tm merge GH-1 GH-2"), "{text}");
        assert!(text.contains("beta: tm merge GH-7"), "{text}");
        assert!(text.contains("y/Enter merge"), "{text}");
        assert!(text.contains("n/Esc cancel"), "{text}");
    }

    /// GitHub issue #87: `v` opens the same run detail window the watch
    /// screen uses, over the overview.
    #[test]
    fn run_detail_overlay_draws_over_the_overview() {
        let app = App {
            show_run_detail: true,
            run_detail: None,
            ..overview_app(vec![overview_row("github:me/alpha", "GH-1", Stage::Stuck)])
        };
        let text = buffer_text(&render_with_size(&app, 100, 24));
        assert!(text.contains("Loading..."));
    }

    #[test]
    fn overview_hints_name_the_read_actions() {
        let hint = hint_for(Screen::Overview, false);
        assert!(hint.contains("v: view run"));
        assert!(hint.contains("L: logs"));
        assert!(hint.contains("B: board"));
        assert_eq!(
            hint_for(Screen::Overview, true),
            hint_for(Screen::Runs, true)
        );
    }

    #[test]
    fn project_label_shortens_known_scopes() {
        assert_eq!(project_label("github:jowi-dev/tskmstr"), "tskmstr");
        assert_eq!(
            project_label("jira:https://acme.atlassian.net:PROJ"),
            "PROJ"
        );
        assert_eq!(project_label(""), "(unscoped)");
        assert_eq!(project_label(crate::runs::LEGACY_UNSCOPED), "(unscoped)");
        assert_eq!(project_label("other"), "other");
    }

    // --- Screen::Overview lifecycle columns (GitHub issue #85) ---

    fn columns_app(rows: Vec<OverviewRow>) -> App {
        App {
            overview_layout: crate::tui::app::OverviewLayout::Columns,
            ..overview_app(rows)
        }
    }

    #[test]
    fn overview_columns_title_every_stage_in_lifecycle_order() {
        let app = columns_app(vec![overview_row(
            "github:me/alpha",
            "GH-1",
            Stage::Running,
        )]);
        let text = buffer_text(&render_with_size(&app, 210, 24));
        let titles = text
            .lines()
            .find(|line| line.contains("Not started"))
            .expect("column titles render");
        let order = [
            "Not started",
            "Running",
            "Needs input",
            "Needs review",
            "Conflicted",
            "Ready to merge",
            "Stuck",
        ];
        let positions: Vec<usize> = order
            .iter()
            .map(|t| titles.find(t).unwrap_or_else(|| panic!("{t} in {titles}")))
            .collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{titles}");
    }

    #[test]
    fn overview_columns_put_project_tagged_cards_under_their_stage() {
        let app = columns_app(vec![
            overview_row("github:me/alpha", "GH-1", Stage::NeedsInput),
            overview_row("github:me/beta", "GH-2", Stage::Stuck),
        ]);
        let text = buffer_text(&render_with_size(&app, 210, 24));
        let titles = text.lines().find(|l| l.contains("Not started")).unwrap();
        let column = |line: &str, needle: &str| line[..line.find(needle).unwrap()].chars().count();
        let needs_input_x = column(titles, "Needs input");
        let stuck_x = column(titles, "Stuck");

        let card = text.lines().find(|l| l.contains("GH-1")).unwrap();
        let x = column(card, "GH-1");
        assert!(needs_input_x <= x && x < stuck_x, "{text}");
        assert!(card.contains("alpha"), "{card}");
        let card = text.lines().find(|l| l.contains("GH-2")).unwrap();
        assert!(column(card, "GH-2") >= stuck_x, "{text}");
        assert!(card.contains("beta"), "{card}");
    }

    #[test]
    fn overview_columns_keep_the_project_strip() {
        let app = columns_app(vec![overview_row(
            "github:me/alpha",
            "GH-1",
            Stage::Running,
        )]);
        let text = buffer_text(&render_with_size(&app, 210, 24));
        assert!(text.contains("alpha  1 running"), "{text}");
    }

    #[test]
    fn overview_hint_names_the_layout_key() {
        assert!(hint_for(Screen::Overview, false).contains("c: columns/queue"));
    }
}
