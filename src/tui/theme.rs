//! Named style constants for the TUI.
//!
//! Everything here is a `const` [`Style`] (or a `const fn` mapping a value to
//! one), so the rest of `tui` never writes an inline `Style::default()...`
//! for anything covered here. The palette is deliberately restrained:
//! colored accents laid over an otherwise default-colored UI, never a
//! background color, so the TUI still respects the user's terminal theme
//! (light or dark) instead of fighting it.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

use crate::blocker_stacking::Readiness;
use crate::runs::RunStatus;
use crate::runs::overview::Stage;
use crate::tui::app::{
    AuditIndicator, AutoReviewBadge, AutoReviewIndicator, BotWatchIndicator, RunIndicator,
};

/// Bold, default color. Used for board/runs column titles and every other
/// floating window's border title.
pub const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);

/// A board/runs column's title: bold, default color. Alias of [`BOLD`].
pub const COLUMN_TITLE: Style = BOLD;

/// The selected board column's border: bold yellow. Predates this module;
/// kept exactly as it was so its cell-level test contract is unchanged.
pub const SELECTED_COLUMN_BORDER: Style =
    Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);

/// A ticket or run card's key/id: bold, default color.
pub const CARD_KEY: Style = Style::new().add_modifier(Modifier::BOLD);

/// Secondary, low-emphasis text: timestamps, ages, hints. Dark gray so it
/// recedes without disappearing against either a light or dark terminal
/// background.
pub const DIM: Style = Style::new().fg(Color::DarkGray);

/// A completed checklist item (`[x]`): green.
pub const CHECKLIST_DONE: Style = Style::new().fg(Color::Green);

/// A pending checklist item (`[ ]`): dim, matching [`DIM`].
pub const CHECKLIST_PENDING: Style = DIM;

/// A detail window's section header (`Checklist`, `Model usage`, `Agent
/// usage`, `Tools`): bold cyan.
pub const SECTION_HEADER: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);

/// The stale-heartbeat marker (`!`) on a running run card whose heartbeat has
/// gone quiet: bold red. Predates this module; kept exactly as it was.
pub const STALE_MARKER: Style = Style::new().fg(Color::Red).add_modifier(Modifier::BOLD);

/// The waiting-for-input marker on a running run card whose most recent
/// event is `await` (see [`crate::runs::is_awaiting_input`]): bold yellow,
/// the loud one — an idling session that looks identical to a hung one
/// otherwise.
pub const AWAITING_INPUT: Style = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);

/// The active filter's leading `*` marker in the assignee filter picker:
/// yellow.
pub const ACTIVE_FILTER_MARKER: Style = Style::new().fg(Color::Yellow);

/// The rank screen's grabbed-row marker (`><`): bold yellow.
pub const GRABBED_MARKER: Style = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);

/// The style for a run's status: the color used for its kanban column title
/// and its cards' status accent.
///
/// Queued is dim gray (waiting, nothing happening yet), running is cyan
/// (active), blocked is red (needs attention), review is magenta (needs a
/// human), done is green (success), failed is red (needs attention),
/// interrupted is yellow (ambiguous outcome, needs a human to look but isn't
/// a confirmed failure — the same "look at me" hue as [`AWAITING_INPUT`],
/// without stealing red from a genuine failure), hibernated is blue (parked,
/// resumes on attach — GitHub issue #64).
pub const fn run_status_style(status: RunStatus) -> Style {
    let color = match status {
        RunStatus::Queued => Color::DarkGray,
        RunStatus::Running => Color::Cyan,
        RunStatus::Blocked => Color::Red,
        RunStatus::Review => Color::Magenta,
        RunStatus::Done => Color::Green,
        RunStatus::Failed => Color::Red,
        RunStatus::Interrupted => Color::Yellow,
        RunStatus::Hibernated => Color::Blue,
    };
    Style::new().fg(color)
}

/// An overview row's stage label (GitHub issue #83, ADR-0009): the stages
/// the operator acts on get the loud colors (needs input yellow bold,
/// awaiting review light green bold, the
/// PR stages green/magenta/red, stuck red), a running row the same cyan as
/// a running run, and a not-started row recedes.
pub const fn stage_style(stage: Stage) -> Style {
    match stage {
        Stage::NeedsInput => AWAITING_INPUT,
        Stage::AwaitingReview => Style::new()
            .fg(Color::LightGreen)
            .add_modifier(Modifier::BOLD),
        Stage::ReadyToMerge => Style::new().fg(Color::Green),
        Stage::NeedsReview => Style::new().fg(Color::Magenta),
        Stage::Conflicted => Style::new().fg(Color::LightRed),
        Stage::Stuck => Style::new().fg(Color::Red),
        Stage::Running => Style::new().fg(Color::Cyan),
        Stage::NotStarted => DIM,
    }
}

/// The style for a run's `kind` badge (e.g. `audit`, `create`, `lane`).
///
/// `audit` is yellow, `create` is blue, `merge-conflict` is light red (the
/// same red as [`Stage::Conflicted`], since that is the state it resolves),
/// `setup` is magenta, and anything else (including the default `lane`)
/// gets the terminal's default color: `lane` runs are the common case and
/// shouldn't compete visually with the session kinds this badge exists to
/// call out.
pub fn kind_style(kind: &str) -> Style {
    match kind {
        "audit" => Style::new().fg(Color::Yellow),
        "create" => Style::new().fg(Color::Blue),
        "merge-conflict" => Style::new().fg(Color::LightRed),
        "setup" => Style::new().fg(Color::Magenta),
        _ => Style::new(),
    }
}

/// A run's `kind` rendered as a badge span (` <kind>`, leading space so it
/// reads naturally appended to another line), styled with [`kind_style`].
/// Returns `None` for the default `lane` kind, which gets no badge.
pub fn kind_badge(kind: &str) -> Option<Span<'static>> {
    if kind == "lane" {
        return None;
    }
    Some(Span::styled(format!(" {kind}"), kind_style(kind)))
}

/// The style for a Jira ticket's status *category* (the stable `new` /
/// `indeterminate` / `done` key, not the free-text status name): board
/// column titles and the detail overlay's status value share this.
///
/// `new` is blue (not started), `indeterminate` is cyan (in progress),
/// `done` is green (finished); any other category (Jira allows custom
/// ones) gets the terminal's default color rather than guessing.
pub fn ticket_status_style(status_category: &str) -> Style {
    match status_category {
        "new" => Style::new().fg(Color::Blue),
        "indeterminate" => Style::new().fg(Color::Cyan),
        "done" => Style::new().fg(Color::Green),
        _ => Style::new(),
    }
}

/// The style for a board ticket's [`AuditIndicator`] badge: `Waiting` is the
/// loud one (bold yellow, matching [`AWAITING_INPUT`] -- an idling audit
/// session looks identical to a hung one otherwise), `Running` cyan
/// (active), `Starting` dim (not live yet), `Done` green (success), `Failed`
/// red (needs attention).
pub fn audit_indicator_style(indicator: AuditIndicator) -> Style {
    match indicator {
        AuditIndicator::Waiting => AWAITING_INPUT,
        AuditIndicator::Running => Style::new().fg(Color::Cyan),
        AuditIndicator::Starting => DIM,
        AuditIndicator::Done => Style::new().fg(Color::Green),
        AuditIndicator::Failed => Style::new().fg(Color::Red),
        AuditIndicator::Interrupted => Style::new().fg(Color::Yellow),
    }
}

/// Short label text for `indicator`, rendered as a board ticket card's audit
/// badge line (see [`audit_indicator_style`] for its color).
pub fn audit_indicator_label(indicator: AuditIndicator) -> &'static str {
    match indicator {
        AuditIndicator::Starting => "audit: starting",
        AuditIndicator::Running => "audit: running",
        AuditIndicator::Waiting => "audit: waiting",
        AuditIndicator::Done => "audit: done",
        AuditIndicator::Failed => "audit: failed",
        AuditIndicator::Interrupted => "audit: interrupted",
    }
}

/// The style for a board ticket's [`RunIndicator`] badge: identical per-state
/// colors to [`audit_indicator_style`] (`Waiting` bold yellow, `Running`
/// cyan, `Starting` dim, `Done` green, `Failed` red, `Interrupted` yellow;
/// `Hibernated`, which has no audit counterpart, is dim like `Starting`;
/// `Blocked`, also lane-only, is bold magenta so an escalated run never
/// reads as a live agent waiting for input),
/// since both badges signal the same underlying run lifecycle -- just for
/// different `kind`s of run.
pub fn run_indicator_style(indicator: RunIndicator) -> Style {
    match indicator {
        RunIndicator::Waiting => AWAITING_INPUT,
        RunIndicator::Running => Style::new().fg(Color::Cyan),
        RunIndicator::Starting => DIM,
        RunIndicator::Done => Style::new().fg(Color::Green),
        RunIndicator::Failed => Style::new().fg(Color::Red),
        RunIndicator::Interrupted => Style::new().fg(Color::Yellow),
        RunIndicator::Hibernated => DIM,
        RunIndicator::Blocked { .. } => {
            Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD)
        }
    }
}

/// Short label text for `indicator`, rendered as a board ticket card's
/// lane-run badge line (see [`run_indicator_style`] for its color). A
/// blocked run's label carries how long ago it ended, e.g.
/// `run: blocked 3d2h`.
pub fn run_indicator_label(indicator: RunIndicator) -> String {
    let label = match indicator {
        RunIndicator::Starting => "run: starting",
        RunIndicator::Running => "run: running",
        RunIndicator::Waiting => "run: waiting",
        RunIndicator::Done => "run: done",
        RunIndicator::Failed => "run: failed",
        RunIndicator::Interrupted => "run: interrupted",
        RunIndicator::Hibernated => "run: hibernated",
        RunIndicator::Blocked { age_secs } => {
            return format!("run: blocked {}", crate::cli::runs::format_age(age_secs));
        }
    };
    label.to_string()
}

/// The single-column glyph drawn beside a board card's key for its
/// worker-lane [`Readiness`] (GitHub issue #62). Deliberately not emoji:
/// most emoji render two columns wide and misalign cards across terminals.
pub fn readiness_glyph(readiness: &Readiness) -> &'static str {
    match readiness {
        Readiness::Ready => "✓",
        Readiness::Stackable { .. } => "◐",
        Readiness::NeedsAudit { .. } => "!",
        Readiness::Blocked { .. } => "✗",
        Readiness::Unknown => "?",
    }
}

/// The single-column glyph drawn after a board card's readiness glyph when
/// the ticket is in the board's merge queue (`Space`, GitHub issue #68).
pub const MERGE_QUEUED_GLYPH: &str = "+";

/// The style for [`MERGE_QUEUED_GLYPH`]: bold magenta, distinct from every
/// readiness color so a queued card never reads as a readiness change.
pub const MERGE_QUEUED: Style = Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD);

/// The color for [`readiness_glyph`]: green ready, cyan stackable (workable,
/// on top of another branch), yellow needs audit (fine to work, but
/// autopilot won't until it's audited), red blocked, dim unknown -- never
/// green, since an unknown ticket must not read as launchable.
pub fn readiness_style(readiness: &Readiness) -> Style {
    match readiness {
        Readiness::Ready => Style::new().fg(Color::Green),
        Readiness::Stackable { .. } => Style::new().fg(Color::Cyan),
        Readiness::NeedsAudit { .. } => Style::new().fg(Color::Yellow),
        Readiness::Blocked { .. } => Style::new().fg(Color::Red),
        Readiness::Unknown => DIM,
    }
}

/// The style for a board ticket's [`BotWatchIndicator`] badge: `Ready` is the
/// loud one (bold yellow, matching [`AWAITING_INPUT`] -- it is the state that
/// wants a keypress, exactly like an audit session waiting on input),
/// `Watching` cyan (active), `Clean` green (nothing to do), `Failed` red
/// (needs attention).
pub fn bot_watch_indicator_style(indicator: BotWatchIndicator) -> Style {
    match indicator {
        BotWatchIndicator::Ready => AWAITING_INPUT,
        BotWatchIndicator::Watching => Style::new().fg(Color::Cyan),
        BotWatchIndicator::Clean => Style::new().fg(Color::Green),
        BotWatchIndicator::Failed => Style::new().fg(Color::Red),
    }
}

/// Short label text for `indicator`, rendered as a board ticket card's
/// bot-watch badge line (see [`bot_watch_indicator_style`] for its color).
pub fn bot_watch_indicator_label(indicator: BotWatchIndicator) -> &'static str {
    match indicator {
        BotWatchIndicator::Watching => "bots: watching",
        BotWatchIndicator::Ready => "bots: ready",
        BotWatchIndicator::Clean => "bots: clean",
        BotWatchIndicator::Failed => "bots: failed",
    }
}

/// The style for a board ticket's `review:` badge (GitHub issue #153):
/// `NeedsYou` is the loud one ([`STALE_MARKER`]'s bold red -- the loop has
/// stopped without a clean verdict), `Reviewing` cyan (active, like
/// [`audit_indicator_style`]'s running state), `Clean` [`DIM`] (nothing to
/// do).
pub fn auto_review_indicator_style(indicator: AutoReviewIndicator) -> Style {
    match indicator {
        AutoReviewIndicator::NeedsYou => STALE_MARKER,
        AutoReviewIndicator::Reviewing => Style::new().fg(Color::Cyan),
        AutoReviewIndicator::Clean => DIM,
    }
}

/// Label text for a board ticket card's `review:` badge line (see
/// [`auto_review_indicator_style`] for its color): the state, then the round
/// count when one is known, e.g. `review: needs you 3/3`.
pub fn auto_review_badge_label(badge: &AutoReviewBadge) -> String {
    let state = match badge.indicator {
        AutoReviewIndicator::Reviewing => "review: reviewing",
        AutoReviewIndicator::Clean => "review: clean",
        AutoReviewIndicator::NeedsYou => "review: needs you",
    };
    match &badge.rounds {
        Some(rounds) => format!("{state} {rounds}"),
        None => state.to_string(),
    }
}

/// The `bots:` badge shown while a `tm pr watch` launcher child is still in
/// flight, before any `review-watch` run row exists (see
/// [`crate::tui::app::App::pending_bot_watch_launches`]). Styled [`DIM`], the
/// same not-live-yet treatment [`crate::tui::app::RunIndicator::Starting`]
/// gets. Its own constant rather than a [`BotWatchIndicator`] variant because
/// no watcher run status ever maps to it -- it exists only ahead of the run
/// row.
pub const BOT_WATCH_STARTING_LABEL: &str = "bots: starting";

/// The style for a board ticket's bugbot-cleanup badge. Takes an
/// [`AuditIndicator`] because a cleanup session *is* an audit-shaped
/// tmux-hosted session (see `docs/plans/bugbot-watch.md`'s "Board
/// integration"), but gets its own accent for the active state -- magenta
/// rather than [`audit_indicator_style`]'s cyan -- so the two badges stay
/// tellable apart on a card carrying both. `Waiting` is loud
/// ([`AWAITING_INPUT`]) for the same reason it is on an audit.
pub fn cleanup_indicator_style(indicator: AuditIndicator) -> Style {
    match indicator {
        AuditIndicator::Waiting => AWAITING_INPUT,
        AuditIndicator::Running => Style::new().fg(Color::Magenta),
        AuditIndicator::Starting => DIM,
        AuditIndicator::Done => Style::new().fg(Color::Green),
        AuditIndicator::Failed => Style::new().fg(Color::Red),
        // Plain (non-bold) yellow, matching the rest of the theme's
        // Interrupted treatment (see `run_status_style`) -- distinct from
        // `Waiting`'s bold yellow.
        AuditIndicator::Interrupted => Style::new().fg(Color::LightYellow),
    }
}

/// Short label text for `indicator`, rendered as a board ticket card's
/// bugbot-cleanup badge line (see [`cleanup_indicator_style`] for its color).
pub fn cleanup_indicator_label(indicator: AuditIndicator) -> &'static str {
    match indicator {
        AuditIndicator::Starting => "clean: starting",
        AuditIndicator::Running => "clean: running",
        AuditIndicator::Waiting => "clean: waiting",
        AuditIndicator::Done => "clean: done",
        AuditIndicator::Failed => "clean: failed",
        AuditIndicator::Interrupted => "clean: interrupted",
    }
}

/// The style for a run-detail event's `kind` token in the events panel,
/// keyed on the exact kinds emitted by the hook scripts
/// (`hooks/tm-session-state.sh`, `hooks/tm-event.sh`, `hooks/tm-usage.sh`,
/// `hooks/tm-checklist.sh`) and by `src/work/review_watch.rs`: `await` is the
/// loud one (bold yellow, matching [`AWAITING_INPUT`] -- the same
/// idling-vs-hung ambiguity a card's waiting marker calls out), `bots_done`
/// (bugbot-watch's clean-finish terminal event) green, `give_up` and
/// `poll_error` (bugbot-watch's two failure terminal events) red. Every
/// other kind (`tool`, `agent_usage`, `checklist`, `usage`, `resume`,
/// `bot_poll`, `pr_closed`, ...) gets the terminal's default color rather
/// than guessing at a substring match.
pub fn event_kind_style(kind: &str) -> Style {
    match kind {
        "await" => AWAITING_INPUT,
        "bots_done" => Style::new().fg(Color::Green),
        "give_up" | "poll_error" => Style::new().fg(Color::Red),
        _ => Style::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_readiness() -> [Readiness; 5] {
        [
            Readiness::Ready,
            Readiness::Stackable {
                blocker_key: "PROJ-9".to_string(),
            },
            Readiness::NeedsAudit {
                reason: "not audited".to_string(),
            },
            Readiness::Blocked {
                blocker_keys: vec!["PROJ-9".to_string()],
                via_epic: None,
            },
            Readiness::Unknown,
        ]
    }

    #[test]
    fn readiness_glyphs_are_distinct_and_one_column_wide() {
        let glyphs: Vec<&str> = every_readiness().iter().map(readiness_glyph).collect();
        for glyph in &glyphs {
            assert_eq!(
                ratatui::text::Span::raw(*glyph).width(),
                1,
                "{glyph:?} must render one column wide to keep cards aligned"
            );
        }
        let mut unique = glyphs.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), glyphs.len(), "{glyphs:?}");
    }

    #[test]
    fn needs_audit_readiness_never_shares_a_launchable_color() {
        let needs_audit = readiness_style(&Readiness::NeedsAudit {
            reason: "not audited".to_string(),
        });
        assert_ne!(needs_audit, readiness_style(&Readiness::Ready));
        assert_ne!(
            needs_audit,
            readiness_style(&Readiness::Stackable {
                blocker_key: "PROJ-9".to_string(),
            })
        );
    }

    #[test]
    fn unknown_readiness_never_shares_ready_color() {
        assert_ne!(
            readiness_style(&Readiness::Unknown),
            readiness_style(&Readiness::Ready)
        );
    }

    #[test]
    fn ticket_status_style_maps_every_known_category_to_its_color() {
        assert_eq!(ticket_status_style("new").fg, Some(Color::Blue));
        assert_eq!(ticket_status_style("indeterminate").fg, Some(Color::Cyan));
        assert_eq!(ticket_status_style("done").fg, Some(Color::Green));
        assert_eq!(ticket_status_style("something-else").fg, None);
    }

    #[test]
    fn run_status_style_maps_every_status_to_its_color() {
        assert_eq!(
            run_status_style(RunStatus::Queued).fg,
            Some(Color::DarkGray)
        );
        assert_eq!(run_status_style(RunStatus::Running).fg, Some(Color::Cyan));
        assert_eq!(run_status_style(RunStatus::Blocked).fg, Some(Color::Red));
        assert_eq!(run_status_style(RunStatus::Review).fg, Some(Color::Magenta));
        assert_eq!(run_status_style(RunStatus::Done).fg, Some(Color::Green));
        assert_eq!(run_status_style(RunStatus::Failed).fg, Some(Color::Red));
        assert_eq!(
            run_status_style(RunStatus::Interrupted).fg,
            Some(Color::Yellow)
        );
    }

    #[test]
    fn stage_style_makes_needs_input_loud_and_not_started_quiet() {
        assert_eq!(stage_style(Stage::NeedsInput), AWAITING_INPUT);
        assert_eq!(stage_style(Stage::Stuck).fg, Some(Color::Red));
        assert_eq!(stage_style(Stage::Running).fg, Some(Color::Cyan));
        assert_eq!(stage_style(Stage::NotStarted), DIM);
    }

    #[test]
    fn kind_style_colors_audit_and_create_distinctly() {
        assert_eq!(kind_style("audit").fg, Some(Color::Yellow));
        assert_eq!(kind_style("create").fg, Some(Color::Blue));
        assert_eq!(kind_style("lane").fg, None);
        assert_eq!(kind_style("something-else").fg, None);
    }

    #[test]
    fn kind_style_colors_merge_conflict_and_setup_distinctly() {
        assert_eq!(kind_style("merge-conflict").fg, Some(Color::LightRed));
        assert_eq!(kind_style("setup").fg, Some(Color::Magenta));
        let session_kinds = ["audit", "create", "merge-conflict", "setup"];
        for (i, a) in session_kinds.iter().enumerate() {
            for b in &session_kinds[i + 1..] {
                assert_ne!(kind_style(a), kind_style(b), "{a} vs {b}");
            }
        }
    }

    #[test]
    fn kind_badge_is_none_for_lane() {
        assert!(kind_badge("lane").is_none());
    }

    #[test]
    fn kind_badge_renders_leading_space_and_kind_style() {
        let badge = kind_badge("audit").expect("audit gets a badge");
        assert_eq!(badge.content.as_ref(), " audit");
        assert_eq!(badge.style.fg, Some(Color::Yellow));
    }

    #[test]
    fn awaiting_input_is_bold_yellow() {
        assert_eq!(AWAITING_INPUT.fg, Some(Color::Yellow));
        assert!(AWAITING_INPUT.add_modifier.contains(Modifier::BOLD));
        // fg-accent-only doctrine: no background color anywhere in the
        // theme, including this new marker.
        assert_eq!(AWAITING_INPUT.bg, None);
    }

    #[test]
    fn audit_indicator_style_maps_every_indicator_to_its_color() {
        let waiting = audit_indicator_style(AuditIndicator::Waiting);
        assert_eq!(waiting.fg, Some(Color::Yellow));
        assert!(waiting.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            audit_indicator_style(AuditIndicator::Running).fg,
            Some(Color::Cyan)
        );
        assert_eq!(
            audit_indicator_style(AuditIndicator::Starting).fg,
            Some(Color::DarkGray)
        );
        assert_eq!(
            audit_indicator_style(AuditIndicator::Done).fg,
            Some(Color::Green)
        );
        assert_eq!(
            audit_indicator_style(AuditIndicator::Failed).fg,
            Some(Color::Red)
        );
        assert_eq!(
            audit_indicator_style(AuditIndicator::Interrupted).fg,
            Some(Color::Yellow)
        );
    }

    #[test]
    fn audit_indicator_style_never_sets_a_background() {
        for indicator in [
            AuditIndicator::Starting,
            AuditIndicator::Running,
            AuditIndicator::Waiting,
            AuditIndicator::Done,
            AuditIndicator::Failed,
            AuditIndicator::Interrupted,
        ] {
            assert_eq!(audit_indicator_style(indicator).bg, None);
        }
    }

    #[test]
    fn audit_indicator_label_is_short_and_distinct() {
        let labels = [
            audit_indicator_label(AuditIndicator::Starting),
            audit_indicator_label(AuditIndicator::Running),
            audit_indicator_label(AuditIndicator::Waiting),
            audit_indicator_label(AuditIndicator::Done),
            audit_indicator_label(AuditIndicator::Failed),
            audit_indicator_label(AuditIndicator::Interrupted),
        ];
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len(), "labels must be distinct");
        for label in labels {
            assert!(label.starts_with("audit: "));
        }
    }

    #[test]
    fn run_indicator_style_maps_every_indicator_to_its_color() {
        let waiting = run_indicator_style(RunIndicator::Waiting);
        assert_eq!(waiting.fg, Some(Color::Yellow));
        assert!(waiting.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            run_indicator_style(RunIndicator::Running).fg,
            Some(Color::Cyan)
        );
        assert_eq!(
            run_indicator_style(RunIndicator::Starting).fg,
            Some(Color::DarkGray)
        );
        assert_eq!(
            run_indicator_style(RunIndicator::Done).fg,
            Some(Color::Green)
        );
        assert_eq!(
            run_indicator_style(RunIndicator::Failed).fg,
            Some(Color::Red)
        );
        assert_eq!(
            run_indicator_style(RunIndicator::Interrupted).fg,
            Some(Color::Yellow)
        );
        let blocked = run_indicator_style(RunIndicator::Blocked { age_secs: 0 });
        assert_eq!(blocked.fg, Some(Color::Magenta));
        assert!(blocked.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn run_indicator_label_shows_how_long_a_run_has_been_blocked() {
        assert_eq!(
            run_indicator_label(RunIndicator::Blocked {
                age_secs: 3 * 86400 + 7200
            }),
            "run: blocked 3d2h"
        );
    }

    #[test]
    fn run_indicator_style_never_sets_a_background() {
        for indicator in [
            RunIndicator::Starting,
            RunIndicator::Running,
            RunIndicator::Waiting,
            RunIndicator::Done,
            RunIndicator::Failed,
            RunIndicator::Interrupted,
            RunIndicator::Hibernated,
            RunIndicator::Blocked { age_secs: 0 },
        ] {
            assert_eq!(run_indicator_style(indicator).bg, None);
        }
    }

    #[test]
    fn bot_watch_indicator_style_maps_every_indicator_to_a_distinct_color() {
        let ready = bot_watch_indicator_style(BotWatchIndicator::Ready);
        assert_eq!(ready.fg, Some(Color::Yellow));
        assert!(
            ready.add_modifier.contains(Modifier::BOLD),
            "Ready is the act-on-me state and must be loud"
        );
        assert_eq!(
            bot_watch_indicator_style(BotWatchIndicator::Watching).fg,
            Some(Color::Cyan)
        );
        assert_eq!(
            bot_watch_indicator_style(BotWatchIndicator::Clean).fg,
            Some(Color::Green)
        );
        assert_eq!(
            bot_watch_indicator_style(BotWatchIndicator::Failed).fg,
            Some(Color::Red)
        );
        let colors: std::collections::HashSet<_> = [
            BotWatchIndicator::Watching,
            BotWatchIndicator::Ready,
            BotWatchIndicator::Clean,
            BotWatchIndicator::Failed,
        ]
        .iter()
        .map(|i| bot_watch_indicator_style(*i).fg)
        .collect();
        assert_eq!(colors.len(), 4, "each variant needs its own fg");
    }

    #[test]
    fn bot_watch_indicator_style_never_sets_a_background() {
        for indicator in [
            BotWatchIndicator::Watching,
            BotWatchIndicator::Ready,
            BotWatchIndicator::Clean,
            BotWatchIndicator::Failed,
        ] {
            assert_eq!(bot_watch_indicator_style(indicator).bg, None);
        }
    }

    #[test]
    fn bot_watch_indicator_label_is_short_and_distinct() {
        let labels = [
            bot_watch_indicator_label(BotWatchIndicator::Watching),
            bot_watch_indicator_label(BotWatchIndicator::Ready),
            bot_watch_indicator_label(BotWatchIndicator::Clean),
            bot_watch_indicator_label(BotWatchIndicator::Failed),
        ];
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len(), "labels must be distinct");
        for label in labels {
            assert!(label.starts_with("bots: "));
        }
        assert!(BOT_WATCH_STARTING_LABEL.starts_with("bots: "));
    }

    #[test]
    fn auto_review_indicator_style_maps_every_indicator_to_a_distinct_style() {
        assert_eq!(
            auto_review_indicator_style(AutoReviewIndicator::NeedsYou),
            STALE_MARKER
        );
        assert_eq!(
            auto_review_indicator_style(AutoReviewIndicator::Reviewing).fg,
            Some(Color::Cyan)
        );
        assert_eq!(auto_review_indicator_style(AutoReviewIndicator::Clean), DIM);
    }

    #[test]
    fn auto_review_indicator_style_never_sets_a_background() {
        for indicator in [
            AutoReviewIndicator::Reviewing,
            AutoReviewIndicator::Clean,
            AutoReviewIndicator::NeedsYou,
        ] {
            assert_eq!(auto_review_indicator_style(indicator).bg, None);
        }
    }

    #[test]
    fn auto_review_badge_label_names_the_state_and_appends_known_rounds() {
        let badge = |indicator, rounds: Option<&str>| AutoReviewBadge {
            indicator,
            rounds: rounds.map(str::to_string),
        };
        assert_eq!(
            auto_review_badge_label(&badge(AutoReviewIndicator::Reviewing, None)),
            "review: reviewing"
        );
        assert_eq!(
            auto_review_badge_label(&badge(AutoReviewIndicator::Clean, Some("1/3"))),
            "review: clean 1/3"
        );
        assert_eq!(
            auto_review_badge_label(&badge(AutoReviewIndicator::NeedsYou, Some("3/3"))),
            "review: needs you 3/3"
        );
    }

    #[test]
    fn cleanup_indicator_style_maps_every_indicator_to_a_distinct_color() {
        let waiting = cleanup_indicator_style(AuditIndicator::Waiting);
        assert_eq!(waiting.fg, Some(Color::Yellow));
        assert!(waiting.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            cleanup_indicator_style(AuditIndicator::Running).fg,
            Some(Color::Magenta),
            "a cleanup session gets its own accent, not audit's cyan"
        );
        assert_eq!(
            cleanup_indicator_style(AuditIndicator::Starting).fg,
            Some(Color::DarkGray)
        );
        assert_eq!(
            cleanup_indicator_style(AuditIndicator::Done).fg,
            Some(Color::Green)
        );
        assert_eq!(
            cleanup_indicator_style(AuditIndicator::Failed).fg,
            Some(Color::Red)
        );
        assert_eq!(
            cleanup_indicator_style(AuditIndicator::Interrupted).fg,
            Some(Color::LightYellow)
        );
        let colors: std::collections::HashSet<_> = [
            AuditIndicator::Starting,
            AuditIndicator::Running,
            AuditIndicator::Waiting,
            AuditIndicator::Done,
            AuditIndicator::Failed,
            AuditIndicator::Interrupted,
        ]
        .iter()
        .map(|i| cleanup_indicator_style(*i).fg)
        .collect();
        assert_eq!(colors.len(), 6, "each variant needs its own fg");
    }

    #[test]
    fn cleanup_indicator_style_never_sets_a_background() {
        for indicator in [
            AuditIndicator::Starting,
            AuditIndicator::Running,
            AuditIndicator::Waiting,
            AuditIndicator::Done,
            AuditIndicator::Failed,
            AuditIndicator::Interrupted,
        ] {
            assert_eq!(cleanup_indicator_style(indicator).bg, None);
        }
    }

    #[test]
    fn cleanup_indicator_label_is_short_and_distinct() {
        let labels = [
            cleanup_indicator_label(AuditIndicator::Starting),
            cleanup_indicator_label(AuditIndicator::Running),
            cleanup_indicator_label(AuditIndicator::Waiting),
            cleanup_indicator_label(AuditIndicator::Done),
            cleanup_indicator_label(AuditIndicator::Failed),
            cleanup_indicator_label(AuditIndicator::Interrupted),
        ];
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len(), "labels must be distinct");
        for label in labels {
            assert!(label.starts_with("clean: "));
        }
    }

    #[test]
    fn event_kind_style_maps_known_kinds_to_distinct_colors() {
        let await_style = event_kind_style("await");
        assert_eq!(await_style.fg, Some(Color::Yellow));
        assert!(await_style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(event_kind_style("bots_done").fg, Some(Color::Green));
        assert_eq!(event_kind_style("give_up").fg, Some(Color::Red));
        assert_eq!(event_kind_style("poll_error").fg, Some(Color::Red));
        assert_eq!(
            event_kind_style("tool").fg,
            None,
            "unmapped kinds stay default"
        );
        assert_eq!(event_kind_style("agent_usage").fg, None);
    }

    #[test]
    fn event_kind_style_never_sets_a_background() {
        for kind in [
            "await",
            "bots_done",
            "give_up",
            "poll_error",
            "tool",
            "resume",
        ] {
            assert_eq!(event_kind_style(kind).bg, None);
        }
    }

    #[test]
    fn run_indicator_label_is_short_and_distinct() {
        let labels = [
            run_indicator_label(RunIndicator::Starting),
            run_indicator_label(RunIndicator::Running),
            run_indicator_label(RunIndicator::Waiting),
            run_indicator_label(RunIndicator::Done),
            run_indicator_label(RunIndicator::Failed),
            run_indicator_label(RunIndicator::Interrupted),
            run_indicator_label(RunIndicator::Hibernated),
            run_indicator_label(RunIndicator::Blocked { age_secs: 0 }),
        ];
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len(), "labels must be distinct");
        for label in labels {
            assert!(label.starts_with("run: "));
        }
    }
}
