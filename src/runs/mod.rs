//! SQLite-backed run store for lane execution state.
//!
//! `tskmstr` does not spawn or supervise processes (see
//! `docs/decisions/0001-run-state.md`). This module only persists what a
//! runner and its hooks report: run rows and their events. Ticket data
//! stays in the configured ticket provider; this store never mirrors it.
//!
//! The one deliberate exception is the `ticket_rank` table (phase 6 of
//! `docs/plans/github-issues-backend.md`, GitHub issue #3): GitHub Issues
//! has no backlog-rank concept to mirror, so under the GitHub backend this
//! store is the *authoritative* source for rank, not a cache of something
//! else — the same non-mirroring status audit/retro verdicts already have.
//! [`RunStore::set_ticket_rank`]/[`RunStore::ticket_rank`]/[`RunStore::all_ticket_ranks`]
//! back [`crate::ticketing::provider::TicketProvider::rank`] and the
//! `Ranked`/`ReadyCandidates` [`crate::ticketing::provider::TicketQuery`]
//! variants for [`crate::ticketing::github_provider::GithubProvider`] only —
//! Jira has its own native rank field and never touches this table.
//!
//! All timestamps are written by SQLite itself (see [`NOW_SQL`]) rather
//! than a Rust time crate, so every row's `started_at`/`ended_at`/etc. and
//! every computed age is consistent with the database's own clock.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

pub mod cpu;
pub mod footprint;
pub mod merge_queue;
pub mod overview;
pub mod pid;
pub mod pricing;
pub mod session;
pub mod system;

/// A SQL expression yielding the current UTC time as
/// `YYYY-MM-DDTHH:MM:SS.sssZ`. Takes no user input, so it is safe to splice
/// directly into statement text; all user-supplied values still go through
/// bound `?` parameters.
const NOW_SQL: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now')";

/// Schema migrations, indexed by `PRAGMA user_version`. `MIGRATIONS[0]` is
/// applied to take a fresh database from version 0 to version 1, and so on.
/// Future schema changes append here rather than editing existing entries.
const MIGRATIONS: &[&str] = &[
    r#"
    CREATE TABLE runs (
      id           INTEGER PRIMARY KEY,
      ticket       TEXT    NOT NULL,
      lane         TEXT    NOT NULL,
      status       TEXT    NOT NULL,
      session_id   TEXT,
      worktree     TEXT    NOT NULL,
      branch       TEXT,
      pid          INTEGER,
      transcript   TEXT,
      started_at   TEXT    NOT NULL,
      heartbeat_at TEXT,
      ended_at     TEXT,
      exit_code    INTEGER,
      num_turns    INTEGER,
      cost_usd     REAL,
      blocker      TEXT,
      pr_url       TEXT
    );
    CREATE TABLE run_events (
      id      INTEGER PRIMARY KEY,
      run_id  INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
      at      TEXT    NOT NULL,
      kind    TEXT    NOT NULL,
      detail  TEXT
    );
    CREATE INDEX idx_events_run ON run_events(run_id, at);
    CREATE INDEX idx_runs_status ON runs(status);
    "#,
    r#"
    CREATE TABLE ticket_audits (
      id INTEGER PRIMARY KEY,
      ticket_key TEXT NOT NULL,
      verdict TEXT NOT NULL,
      notes TEXT,
      audited_at TEXT NOT NULL
    );
    CREATE INDEX idx_ticket_audits_key ON ticket_audits(ticket_key, audited_at);
    "#,
    r#"
    ALTER TABLE runs ADD COLUMN model_usage TEXT;
    "#,
    r#"
    ALTER TABLE runs ADD COLUMN kind TEXT NOT NULL DEFAULT 'lane';
    "#,
    r#"
    ALTER TABLE runs ADD COLUMN log_path TEXT;
    "#,
    r#"
    ALTER TABLE runs ADD COLUMN findings_count INTEGER;
    "#,
    r#"
    CREATE TABLE ticket_retros (
      id INTEGER PRIMARY KEY,
      ticket_key TEXT NOT NULL,
      verdict TEXT NOT NULL,
      severity TEXT,
      notes TEXT,
      recorded_at TEXT NOT NULL
    );
    CREATE INDEX idx_ticket_retros_key ON ticket_retros(ticket_key, recorded_at);
    "#,
    r#"
    CREATE TABLE ticket_rank (
      ticket_key TEXT PRIMARY KEY,
      rank REAL NOT NULL
    );
    "#,
    // GitHub issue #10: a bare ticket key is only unique within its ticket
    // namespace (GitHub issue numbers restart at 1 per repo), so every
    // ticket-keyed table gains a `scope` column holding
    // `crate::config::BackendIdentity::scope()`. `''` marks rows recorded
    // before scoping existed (or by a caller with no loadable config); such
    // legacy rows stay visible to lookups from every scope — they all
    // predate the second GitHub-backend repo, so they cannot actually be
    // ambiguous. `ticket_rank`'s primary key becomes (scope, ticket_key),
    // which requires a rebuild — SQLite cannot alter a primary key in place.
    r#"
    ALTER TABLE runs ADD COLUMN scope TEXT NOT NULL DEFAULT '';
    ALTER TABLE ticket_audits ADD COLUMN scope TEXT NOT NULL DEFAULT '';
    ALTER TABLE ticket_retros ADD COLUMN scope TEXT NOT NULL DEFAULT '';
    CREATE TABLE ticket_rank_scoped (
      scope      TEXT NOT NULL DEFAULT '',
      ticket_key TEXT NOT NULL,
      rank       REAL NOT NULL,
      PRIMARY KEY (scope, ticket_key)
    );
    INSERT INTO ticket_rank_scoped (scope, ticket_key, rank)
      SELECT '', ticket_key, rank FROM ticket_rank;
    DROP TABLE ticket_rank;
    ALTER TABLE ticket_rank_scoped RENAME TO ticket_rank;
    "#,
    // GitHub issue #26: runs whose agent lives in a tmux window record the
    // hosting session's name, so liveness sweeps can treat a killed session
    // as terminal without waiting out the staleness window. NULL for runs
    // with no tmux host (headless supervisors, `--fg`), and for rows
    // predating this column.
    r#"
    ALTER TABLE runs ADD COLUMN tmux_session TEXT;
    "#,
    // GitHub issue #54: priority routing between agent harnesses needs to
    // remember, per agent, when a usage-limit window was last hit and when
    // it's expected to reopen, so a subsequent run can skip a still-
    // exhausted agent without re-probing it. `agent` is
    // `AgentRunner::name()` (e.g. "claude"); `exhausted_until` is a unix
    // timestamp (seconds). See `docs/plans/gh-54-priority-routing.md`'s
    // "Window persistence" section.
    r#"
    CREATE TABLE agent_windows (
      agent            TEXT    PRIMARY KEY,
      exhausted_until  INTEGER NOT NULL
    );
    "#,
    // GitHub issue #66: memory footprint of a run's whole process tree, in
    // bytes. `mem_current_bytes` is the latest sample, `mem_peak_bytes` the
    // largest seen; both NULL until a sample lands. `agent` and `repo` key
    // the per-lane cost estimate that memory-budget admission uses
    // (`AgentRunner::name()` and the lane repo's directory name). All four
    // are NULL for rows predating the columns.
    r#"
    ALTER TABLE runs ADD COLUMN mem_current_bytes INTEGER;
    ALTER TABLE runs ADD COLUMN mem_peak_bytes INTEGER;
    ALTER TABLE runs ADD COLUMN agent TEXT;
    ALTER TABLE runs ADD COLUMN repo TEXT;
    "#,
    // GitHub issue #78: a ticket session's per-window scrollback, captured
    // to a plain file just before tm kills the session (`tm merge`, `tm
    // work clean`). One row per archived window; `path` is the file, which
    // outlives the tmux server. Keyed by ticket rather than run, since a
    // window (`shell`, a manual one) need not belong to any run. See
    // `docs/decisions/0009-session-scrollback-archive.md`.
    r#"
    CREATE TABLE session_archives (
      id          INTEGER PRIMARY KEY,
      scope       TEXT NOT NULL DEFAULT '',
      ticket      TEXT NOT NULL,
      session     TEXT NOT NULL,
      window      TEXT NOT NULL,
      path        TEXT NOT NULL,
      captured_at TEXT NOT NULL
    );
    CREATE INDEX idx_session_archives_ticket ON session_archives(ticket, captured_at);
    "#,
    // GitHub issue #82 (ADR-0009 decision 5): the absolute path of the
    // lane repo's main checkout, so the cross-project overview can route an
    // action to the row's own repo. `repo` is only the directory name and
    // `worktree` is removed by `tm merge`, so neither can stand in. Stamped
    // at run start next to `agent`/`repo`; NULL for rows predating the
    // column (no backfill) and for run shapes that don't stamp it.
    r#"
    ALTER TABLE runs ADD COLUMN repo_root TEXT;
    "#,
    // GitHub issue #129: the latest observed subscription utilization per
    // agent and window (`five_hour`, `seven_day`, ...). `utilization` is a
    // fraction that may exceed 1.0 under overage; `resets_at` and
    // `observed_at` are unix seconds; `source` is `stream` | `probe` |
    // `statusline`; `status` is the server's verdict (stream/probe only).
    // One row per window, newest observation wins. See
    // `docs/plans/gh-113-proactive-usage-signal.md`.
    r#"
    CREATE TABLE usage_snapshots (
      agent       TEXT    NOT NULL,
      window      TEXT    NOT NULL,
      utilization REAL    NOT NULL,
      resets_at   INTEGER NOT NULL,
      observed_at INTEGER NOT NULL,
      source      TEXT    NOT NULL,
      status      TEXT,
      PRIMARY KEY (agent, window)
    );
    "#,
    // GitHub issue #114: when usage admission last claimed a probe for an
    // agent, in unix seconds. Concurrent `tm` processes (dispatch ticks,
    // manual runs) race on this row so only one of them probes per
    // snapshot max-age window. See `RunStore::claim_usage_probe`.
    r#"
    CREATE TABLE usage_probes (
      agent      TEXT    PRIMARY KEY,
      claimed_at INTEGER NOT NULL
    );
    "#,
    // GitHub issue #115: the autopilot dispatcher's per-scope on/off flag,
    // shared by every host that runs `dispatch::tick` (the TUI toggle, the
    // `tm dispatch` timer), and its log: one `launch` row per lane it
    // started and one `refused` row per tick that stopped short, for
    // display. `ticket` is NULL on a refusal that isn't about one ticket.
    r#"
    CREATE TABLE autopilot (
      scope      TEXT    PRIMARY KEY,
      enabled    INTEGER NOT NULL,
      updated_at TEXT    NOT NULL
    );
    CREATE TABLE dispatch_events (
      id         INTEGER PRIMARY KEY,
      scope      TEXT    NOT NULL,
      ticket     TEXT,
      kind       TEXT    NOT NULL,
      detail     TEXT    NOT NULL,
      created_at TEXT    NOT NULL
    );
    CREATE INDEX idx_dispatch_events_scope ON dispatch_events(scope, id);
    "#,
    // GitHub issue #117: `tm dispatch` needs to find each scope's repo from
    // anywhere (a systemd timer runs in $HOME), and to show when a scope
    // was last ticked. `repo_dir` is the main checkout `tm dispatch on` ran
    // in; `last_tick_at` is stamped by every tick that got past the lock
    // and the flag.
    r#"
    ALTER TABLE autopilot ADD COLUMN repo_dir TEXT;
    ALTER TABLE autopilot ADD COLUMN last_tick_at TEXT;
    "#,
    // GitHub issue #121: autopilot guardrails and notifications. `reason`
    // is a refusal's stable code (`max_lanes`, `memory`, ...), so a stall
    // can tell "refused for the same reason" apart from a refusal whose
    // detail text changed; NULL on launches and older rows.
    // `notifications` holds, per scope, ticket ('' for scope-wide) and
    // reason, the key of the last transition a desktop notification went
    // out for, so each transition notifies once however many ticks see it.
    r#"
    ALTER TABLE dispatch_events ADD COLUMN reason TEXT;
    CREATE TABLE notifications (
      scope   TEXT NOT NULL,
      ticket  TEXT NOT NULL,
      reason  TEXT NOT NULL,
      key     TEXT NOT NULL,
      sent_at TEXT NOT NULL,
      PRIMARY KEY (scope, ticket, reason)
    );
    "#,
    // GitHub issue #237: the epic autopilot launches first, per scope, so
    // every host of the scope (both TUIs and the `tm dispatch` timer)
    // orders its candidates the same way. NULL when none is chosen.
    r#"
    ALTER TABLE autopilot ADD COLUMN priority_epic TEXT;
    "#,
    // GitHub issue #263: an empty scope used to match every scope, so a
    // new GitHub-backend repo inherited other repos' `GH-N` runs and
    // audits. Give every legacy row a real scope where runs.db itself can
    // name one, and the `legacy:unscoped` sentinel (which matches nothing)
    // where it can't; lookups no longer special-case `''`. A run whose
    // `repo_root` matches exactly one scoped run's takes that scope. A
    // Jira-style key whose prefix matches exactly one known
    // `jira:<url>:<PREFIX>` scope takes it. Rows already scoped (including
    // ones set to the sentinel by hand) are left alone. On a `ticket_rank`
    // primary-key clash the already-scoped row wins and the legacy one
    // falls to the sentinel; a legacy rank already in the sentinel wins
    // over a second one, which is dropped.
    r#"
    CREATE TEMP TABLE legacy_known_scopes AS
      SELECT scope FROM runs
      UNION SELECT scope FROM ticket_audits
      UNION SELECT scope FROM ticket_retros
      UNION SELECT scope FROM ticket_rank
      UNION SELECT scope FROM session_archives
      UNION SELECT scope FROM autopilot;
    DELETE FROM legacy_known_scopes WHERE scope IN ('', 'legacy:unscoped');
    UPDATE runs SET scope = (
        SELECT r.scope FROM runs r
         WHERE r.repo_root = runs.repo_root AND r.scope NOT IN ('', 'legacy:unscoped'))
     WHERE scope = '' AND repo_root IS NOT NULL
       AND (SELECT COUNT(DISTINCT r.scope) FROM runs r
             WHERE r.repo_root = runs.repo_root AND r.scope NOT IN ('', 'legacy:unscoped')) = 1;
    UPDATE runs SET scope = (
        SELECT k.scope FROM legacy_known_scopes k
         WHERE k.scope LIKE 'jira:%'
           AND substr(k.scope, -instr(runs.ticket, '-')) = ':' || substr(runs.ticket, 1, instr(runs.ticket, '-') - 1))
     WHERE scope = '' AND instr(ticket, '-') > 1
       AND (SELECT COUNT(*) FROM legacy_known_scopes k
             WHERE k.scope LIKE 'jira:%'
               AND substr(k.scope, -instr(runs.ticket, '-')) = ':' || substr(runs.ticket, 1, instr(runs.ticket, '-') - 1)) = 1;
    UPDATE ticket_audits SET scope = (
        SELECT k.scope FROM legacy_known_scopes k
         WHERE k.scope LIKE 'jira:%'
           AND substr(k.scope, -instr(ticket_audits.ticket_key, '-')) = ':' || substr(ticket_audits.ticket_key, 1, instr(ticket_audits.ticket_key, '-') - 1))
     WHERE scope = '' AND instr(ticket_key, '-') > 1
       AND (SELECT COUNT(*) FROM legacy_known_scopes k
             WHERE k.scope LIKE 'jira:%'
               AND substr(k.scope, -instr(ticket_audits.ticket_key, '-')) = ':' || substr(ticket_audits.ticket_key, 1, instr(ticket_audits.ticket_key, '-') - 1)) = 1;
    UPDATE ticket_retros SET scope = (
        SELECT k.scope FROM legacy_known_scopes k
         WHERE k.scope LIKE 'jira:%'
           AND substr(k.scope, -instr(ticket_retros.ticket_key, '-')) = ':' || substr(ticket_retros.ticket_key, 1, instr(ticket_retros.ticket_key, '-') - 1))
     WHERE scope = '' AND instr(ticket_key, '-') > 1
       AND (SELECT COUNT(*) FROM legacy_known_scopes k
             WHERE k.scope LIKE 'jira:%'
               AND substr(k.scope, -instr(ticket_retros.ticket_key, '-')) = ':' || substr(ticket_retros.ticket_key, 1, instr(ticket_retros.ticket_key, '-') - 1)) = 1;
    UPDATE OR IGNORE ticket_rank SET scope = (
        SELECT k.scope FROM legacy_known_scopes k
         WHERE k.scope LIKE 'jira:%'
           AND substr(k.scope, -instr(ticket_rank.ticket_key, '-')) = ':' || substr(ticket_rank.ticket_key, 1, instr(ticket_rank.ticket_key, '-') - 1))
     WHERE scope = '' AND instr(ticket_key, '-') > 1
       AND (SELECT COUNT(*) FROM legacy_known_scopes k
             WHERE k.scope LIKE 'jira:%'
               AND substr(k.scope, -instr(ticket_rank.ticket_key, '-')) = ':' || substr(ticket_rank.ticket_key, 1, instr(ticket_rank.ticket_key, '-') - 1)) = 1;
    UPDATE session_archives SET scope = (
        SELECT k.scope FROM legacy_known_scopes k
         WHERE k.scope LIKE 'jira:%'
           AND substr(k.scope, -instr(session_archives.ticket, '-')) = ':' || substr(session_archives.ticket, 1, instr(session_archives.ticket, '-') - 1))
     WHERE scope = '' AND instr(ticket, '-') > 1
       AND (SELECT COUNT(*) FROM legacy_known_scopes k
             WHERE k.scope LIKE 'jira:%'
               AND substr(k.scope, -instr(session_archives.ticket, '-')) = ':' || substr(session_archives.ticket, 1, instr(session_archives.ticket, '-') - 1)) = 1;
    UPDATE runs SET scope = 'legacy:unscoped' WHERE scope = '';
    UPDATE ticket_audits SET scope = 'legacy:unscoped' WHERE scope = '';
    UPDATE ticket_retros SET scope = 'legacy:unscoped' WHERE scope = '';
    UPDATE OR IGNORE ticket_rank SET scope = 'legacy:unscoped' WHERE scope = '';
    DELETE FROM ticket_rank WHERE scope = '';
    UPDATE session_archives SET scope = 'legacy:unscoped' WHERE scope = '';
    DROP TABLE legacy_known_scopes;
    "#,
    // GitHub issue #247: the merge queue the automerge sweep drains, one
    // row per (scope, ticket), first to merge at the lowest `position`.
    // `source` is `manual` or `autopilot`. `head_sha` is the PR head the
    // last merge started on; a non-NULL `held` is why it did not land, and
    // holds the row until the head changes. `waiting` is why the last
    // sweep passed over the row ("checks pending"), for display; NULL once
    // it starts merging or before any sweep looked. `merge_epic` limits what the
    // sweep enqueues on its own; NULL when none is chosen.
    r#"
    CREATE TABLE merge_queue (
      scope    TEXT    NOT NULL,
      ticket   TEXT    NOT NULL,
      position INTEGER NOT NULL,
      source   TEXT    NOT NULL,
      head_sha TEXT,
      held     TEXT,
      waiting  TEXT,
      added_at TEXT    NOT NULL,
      PRIMARY KEY (scope, ticket)
    );
    ALTER TABLE autopilot ADD COLUMN merge_epic TEXT;
    "#,
];

/// The scope of a row recorded before scoping existed (GitHub issue #10)
/// whose real scope the migration to version 21 could not work out (GitHub
/// issue #263). No [`crate::config::BackendIdentity::scope`] produces it, so
/// such rows match no scope's lookups: their history is kept but hidden,
/// rather than shared by every repo that reuses the ticket key.
pub const LEGACY_UNSCOPED: &str = "legacy:unscoped";

/// Whether `scope` names no project: empty, or [`LEGACY_UNSCOPED`]. Such a
/// row can't be routed to a repo, filtered on, or ticked.
pub fn is_unscoped(scope: &str) -> bool {
    scope.is_empty() || scope == LEGACY_UNSCOPED
}

/// The scope test fixtures record under: the
/// [`crate::config::BackendIdentity::scope`] of the `PROJ` Jira identity
/// most tests build their deps from.
#[cfg(test)]
pub(crate) const TEST_SCOPE: &str = "jira:https://x.atlassian.net:PROJ";

/// How many recent finished lane runs [`RunStore::lane_peak_estimate`] looks
/// back over. Small enough that the estimate follows a repo whose builds got
/// heavier, large enough that one unusually light run doesn't hide the
/// usual peak.
pub const LANE_ESTIMATE_WINDOW: i64 = 5;

/// The run kinds whose rows stand for a running agent process, which
/// memory admission counts against the budget (GitHub issue #149).
/// `review-watch` is left out: it is a small `gh` poller, not an agent.
pub const AGENT_KINDS: &[&str] = &[
    "lane",
    "review-fix",
    "auto-review",
    "audit",
    "create",
    "bugbot-cleanup",
    "merge-conflict",
    "setup",
    "walkthrough",
    "coordinator",
];

/// A handle to the run-state SQLite database.
///
/// Opened once per process via [`RunStore::open`]; safe to hold for the
/// lifetime of a command since PRAGMAs are set to tolerate concurrent
/// writers (WAL journal mode, a 5s busy timeout).
pub struct RunStore {
    conn: Connection,
}

/// Errors returned by [`RunStore`] operations.
#[derive(Debug, Error)]
pub enum RunStoreError {
    /// A write named no scope (GitHub issue #263). Ticket keys are only
    /// unique within a scope, so a row without one would belong to no
    /// project, or, as it once did, to every project.
    #[error("refusing to record a ticket row with an empty scope")]
    EmptyScope,

    /// The parent directory of the database file could not be created.
    #[error("failed to create run db directory {path}: {source}")]
    CreateDir {
        /// Directory that could not be created.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The database file could not be opened.
    #[error("failed to open run db {path}: {source}")]
    Open {
        /// Path that could not be opened.
        path: PathBuf,
        /// Underlying rusqlite error.
        #[source]
        source: rusqlite::Error,
    },

    /// A SQLite operation failed.
    #[error("run db error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// [`RunStore::finish_run`] was called with an id that has no matching row.
    #[error("no run with id {0}")]
    RunNotFound(i64),

    /// [`RunStore::reopen_run`] was called on a run whose status isn't
    /// terminal (see [`RunStatus::is_terminal`]) — reopening only makes sense
    /// for a run that has already finished.
    #[error(
        "run {id} is not in a terminal state (status: {status}); only done/failed/interrupted runs can be reopened"
    )]
    NotTerminal {
        /// Row id that was rejected.
        id: i64,
        /// Its current (non-terminal) status string.
        status: String,
    },

    /// [`RunStore::record_retro`] was called with [`RetroVerdict::Defect`]
    /// but no severity -- severity is mandatory for a defect, since "how bad
    /// was it" is the whole point of recording one.
    #[error("--severity is required when recording a defect retro")]
    RetroSeverityRequired,

    /// [`RunStore::record_retro`] was called with [`RetroVerdict::Clean`] and
    /// a severity -- severity is only meaningful for a defect, so pairing it
    /// with a clean verdict is rejected rather than silently ignored (see
    /// [`RunStore::record_retro`]'s doc comment for the rationale).
    #[error("severity must not be set for a clean retro verdict")]
    RetroSeverityNotAllowedForClean,
}

/// Lifecycle status of a run, stored in `runs.status` as its lowercase name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    /// Queued to run but not yet started.
    Queued,
    /// Currently executing.
    Running,
    /// Waiting on an external dependency or escalation.
    Blocked,
    /// Finished and awaiting human review.
    Review,
    /// Finished successfully.
    Done,
    /// Finished with an error: the agent ran and concluded it failed (a
    /// non-zero `claude` exit, or an explicit `is_error: true` in its result
    /// JSON).
    Failed,
    /// Ended abnormally, or its outcome could not be determined — distinct
    /// from [`RunStatus::Failed`]. `Failed` means the agent tried and
    /// reported failure; `Interrupted` means the run's terminal JSON was
    /// unparseable, or the `is_error` field was entirely absent (rather than
    /// explicitly `false`), which is exactly the shape a mid-run event like a
    /// usage-limit model switch can produce. Treating that as `Done` is the
    /// bug this variant exists to avoid — see
    /// [`crate::agent::AgentRunner::parse_outcome`]'s doc comment. Terminal
    /// for board/ordering purposes, same as `Done`/`Failed`.
    Interrupted,
    /// An interactive run whose agent process tm stopped because it sat idle
    /// past `[work] idle_hibernate_mins` (GitHub issue #64). Not terminal:
    /// the conversation is intact on disk under the run's `session_id`, and
    /// attaching to the ticket's session resumes it and returns the row to
    /// [`RunStatus::Running`]. [`RunStore::reap`] never touches it (it only
    /// sweeps `running` rows), which is what keeps a hibernated run from
    /// reading as interrupted or failed.
    Hibernated,
}

impl RunStatus {
    /// Returns the lowercase string stored in the database for this status.
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Queued => "queued",
            RunStatus::Running => "running",
            RunStatus::Blocked => "blocked",
            RunStatus::Review => "review",
            RunStatus::Done => "done",
            RunStatus::Failed => "failed",
            RunStatus::Interrupted => "interrupted",
            RunStatus::Hibernated => "hibernated",
        }
    }

    /// Parses a status string as stored in the database. Returns `None` for
    /// unrecognized values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(RunStatus::Queued),
            "running" => Some(RunStatus::Running),
            "blocked" => Some(RunStatus::Blocked),
            "review" => Some(RunStatus::Review),
            "done" => Some(RunStatus::Done),
            "failed" => Some(RunStatus::Failed),
            "interrupted" => Some(RunStatus::Interrupted),
            "hibernated" => Some(RunStatus::Hibernated),
            _ => None,
        }
    }

    /// Whether this status is terminal: the run has finished (successfully
    /// or not) and isn't going to progress on its own. Used by [`RunStore`]'s
    /// list ordering and by `tm runs reopen`'s precondition — a run must be
    /// terminal before it can be reopened.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunStatus::Done | RunStatus::Failed | RunStatus::Interrupted
        )
    }

    /// Whether the run has ended: [`RunStatus::is_terminal`], or set aside
    /// for a human as [`RunStatus::Blocked`] or [`RunStatus::Review`]. Only
    /// `queued`, `running` and `hibernated` runs are still in flight. See
    /// [`ENDED_STATUSES_SQL`] for the same set in SQL.
    pub fn has_ended(self) -> bool {
        self.is_terminal() || matches!(self, RunStatus::Blocked | RunStatus::Review)
    }
}

/// `run_events.kind` of the event [`RunStore::flag_for_review`] records on
/// a run still in flight, applied when the run ends.
pub const REVIEW_FLAG_EVENT: &str = "review_flag";

/// The `blocker` text the run store records when a run becomes
/// [`RunStatus::Blocked`] without any (GitHub issue #277). The escalation
/// itself then lives only where the agent posted it, so this points a human
/// there instead of leaving the column empty.
pub const NO_BLOCKER_TEXT: &str =
    "no blocker text recorded; see the ticket's latest comment and the run transcript";

/// [`RunStatus::has_ended`]'s statuses, as an SQL list for `status IN (...)`.
const ENDED_STATUSES_SQL: &str = "('blocked', 'review', 'done', 'failed', 'interrupted')";

/// Refuses an empty `scope` with [`RunStoreError::EmptyScope`]: every row
/// in a ticket-keyed table records the project its key belongs to (GitHub
/// issue #263).
fn require_scope(scope: &str) -> Result<(), RunStoreError> {
    if scope.is_empty() {
        Err(RunStoreError::EmptyScope)
    } else {
        Ok(())
    }
}

/// Parameters for starting a new run.
#[derive(Debug, Clone)]
pub struct StartRun {
    /// Jira ticket key the run is working, e.g. `PROJ-123`.
    pub ticket: String,
    /// The ticket namespace `ticket` is unique within: the invoking repo's
    /// [`crate::config::BackendIdentity::scope`] (GitHub issue #10). Never
    /// empty; [`RunStore::start_run`] refuses `""` with
    /// [`RunStoreError::EmptyScope`] (GitHub issue #263).
    pub scope: String,
    /// Lane name the run executed in.
    pub lane: String,
    /// Filesystem path of the git worktree the run used.
    pub worktree: String,
    /// Branch checked out in the worktree, if known.
    pub branch: Option<String>,
    /// PID of the runner process, if known.
    pub pid: Option<u32>,
    /// Discriminates what kind of run this is, e.g. `lane`, `audit`,
    /// `create` (see `docs/plans/session-usage.md`). Free-form text at this
    /// layer, same stance as `lane` and event `kind`; existing `tm work run`
    /// callers pass `"lane"`.
    pub kind: String,
    /// Path of the log file this run's detached process (if any) writes its
    /// stdout/stderr to, e.g. `~/.local/state/tskmstr/review-watch/proj-1.log`.
    /// `None` for runs with no detached process (interactive sessions,
    /// `tm work run --fg`) or wherever the caller doesn't yet know the path
    /// at `start_run` time — see [`RunStore::update_log_path`] for that case.
    pub log_path: Option<String>,
}

/// One `dispatch_events` row (GitHub issue #115), written by
/// [`RunStore::record_dispatch_event`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchEvent {
    /// Row id; higher is newer.
    pub id: i64,
    /// The scope the tick ran for.
    pub scope: String,
    /// The ticket the event is about, if any.
    pub ticket: Option<String>,
    /// `launch` or `refused`.
    pub kind: String,
    /// Human-readable detail, e.g. the lane launched or the refusal reason.
    pub detail: String,
    /// A refusal's stable reason code (GitHub issue #121), from
    /// [`RunStore::record_dispatch_refusal`]. `None` on launches and on
    /// rows written before the code was recorded.
    pub reason: Option<String>,
    /// When the row was written, as [`NOW_SQL`] renders it.
    pub created_at: String,
    /// `created_at` in unix seconds.
    pub created_unix: i64,
}

/// The `dispatch_events` columns [`dispatch_event_from_row`] reads, in order.
const DISPATCH_EVENT_COLUMNS: &str = "id, scope, ticket, kind, detail, reason, created_at, \
     CAST(strftime('%s', created_at) AS INTEGER)";

fn dispatch_event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DispatchEvent> {
    Ok(DispatchEvent {
        id: row.get(0)?,
        scope: row.get(1)?,
        ticket: row.get(2)?,
        kind: row.get(3)?,
        detail: row.get(4)?,
        reason: row.get(5)?,
        created_at: row.get(6)?,
        created_unix: row.get(7)?,
    })
}

/// The run of consecutive refusals with one reason that a scope's newest
/// dispatch event belongs to (GitHub issue #121). See
/// [`RunStore::refusal_streak`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusalStreak {
    /// The refusals' shared reason code.
    pub reason: String,
    /// The id of the streak's first refusal. A new streak has a new id, so
    /// it doubles as a notification key.
    pub first_id: i64,
    /// When the first refusal was written, in unix seconds.
    pub since_unix: i64,
    /// The newest refusal's detail.
    pub detail: String,
}

/// One `autopilot` row (GitHub issues #115, #117): a scope's dispatcher
/// flag and what `tm dispatch` knows about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutopilotScope {
    /// The scope ([`crate::config::BackendIdentity::scope`]).
    pub scope: String,
    /// Whether the dispatcher is on.
    pub enabled: bool,
    /// The main checkout `tm dispatch on` ran in, so a tick can load that
    /// repo's config from anywhere. `None` for a scope only ever toggled
    /// without one (the TUI, or `tm dispatch on --scope`).
    pub repo_dir: Option<String>,
    /// When the flag last changed, as [`NOW_SQL`] renders it.
    pub updated_at: String,
    /// When a tick last ran past the lock and the flag, as [`NOW_SQL`]
    /// renders it.
    pub last_tick_at: Option<String>,
}

/// One `usage_snapshots` row: the latest observed utilization of one usage
/// window for one agent. Written by [`RunStore::upsert_usage_snapshot`].
#[derive(Debug, Clone, PartialEq)]
pub struct UsageSnapshotRow {
    /// `AgentRunner::name()`, e.g. `claude`.
    pub agent: String,
    /// The window's name, e.g. `five_hour` or `seven_day`.
    pub window: String,
    /// Fraction of the window used; may exceed 1.0 under overage.
    pub utilization: f64,
    /// Unix seconds the window resets at.
    pub resets_at: i64,
    /// Unix seconds tm observed the value at.
    pub observed_at: i64,
    /// Where the value came from: `stream`, `probe` or `statusline`.
    pub source: String,
    /// The server's verdict (`allowed`, `allowed_warning`, `rejected`), when
    /// the source reports one.
    pub status: Option<String>,
}

/// Outcome fields recorded when a run finishes.
///
/// Every field besides `status` is optional; a `None` leaves the existing
/// column value untouched rather than clearing it.
#[derive(Debug, Clone)]
pub struct FinishRun {
    /// Final status of the run.
    pub status: RunStatus,
    /// Process exit code, if the run exited normally.
    pub exit_code: Option<i32>,
    /// `claude -p` session id, enabling `claude --resume`.
    pub session_id: Option<String>,
    /// Reported cost of the run in USD.
    pub cost_usd: Option<f64>,
    /// Number of turns the run took.
    pub num_turns: Option<i64>,
    /// Escalation text, set when `status` is [`RunStatus::Blocked`]. A
    /// blocked run finished without it (or with only whitespace) records
    /// [`NO_BLOCKER_TEXT`] instead, so a blocked row never has an empty
    /// `blocker` column.
    pub blocker: Option<String>,
    /// URL of the pull request the run opened, if any.
    pub pr_url: Option<String>,
    /// Filesystem path of the full transcript, if one was captured.
    pub transcript: Option<String>,
    /// Per-model token/cost usage, as a JSON object string keyed by model
    /// name (see [`ModelUsage`]). Verbatim from `claude -p`'s `modelUsage`
    /// map. Validated as JSON by the CLI layer before it reaches here.
    pub model_usage: Option<String>,
    /// Number of unresolved bot review findings tallied for this run (see
    /// `crate::github::bot_findings::count_bot_findings`), if measured.
    /// `None` means "not measured" (the default for every run kind other
    /// than `review-watch`, and for `review-watch` runs finished before
    /// this field existed); `Some(0)` means "measured, clean" — that
    /// distinction must never collapse, so this is never defaulted to `0`.
    pub findings_count: Option<i64>,
}

impl Default for FinishRun {
    /// Defaults to [`RunStatus::Failed`] with no other fields set. There is
    /// no meaningful "default" run outcome, but a run that gets finished
    /// with an unpopulated outcome should read as a failure rather than
    /// silently ending up in a state ([`RunStatus::Queued`], say) implying
    /// it never ran.
    fn default() -> Self {
        FinishRun {
            status: RunStatus::Failed,
            exit_code: None,
            session_id: None,
            cost_usd: None,
            num_turns: None,
            blocker: None,
            pr_url: None,
            transcript: None,
            model_usage: None,
            findings_count: None,
        }
    }
}

/// A run reopened by [`RunStore::reopen_run`].
#[derive(Debug, Clone)]
pub struct ReopenedRun {
    /// Row id.
    pub id: i64,
    /// Jira ticket key.
    pub ticket: String,
    /// The status it had before being reopened.
    pub old_status: RunStatus,
    /// The status it was moved to.
    pub new_status: RunStatus,
}

/// Why [`RunStore::reap`] declared a run dead. Determines the terminal
/// status the row is moved to: positive proof of death (a killed process or
/// a killed tmux session) reads as an interruption from outside, while a
/// mere lack of heartbeats keeps the pre-issue-#26 `failed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapReason {
    /// The recorded pid is no longer alive.
    PidDead,
    /// The recorded tmux session no longer exists.
    SessionGone,
    /// No liveness signal was recorded and the heartbeat went stale.
    Stale,
}

impl ReapReason {
    /// The lowercase token stored in the `reaped` event's detail JSON and
    /// printed by `tm runs reap`.
    pub fn as_str(self) -> &'static str {
        match self {
            ReapReason::PidDead => "pid-dead",
            ReapReason::SessionGone => "session-gone",
            ReapReason::Stale => "stale",
        }
    }

    /// The terminal status a run reaped for this reason is moved to.
    fn status(self) -> RunStatus {
        match self {
            ReapReason::PidDead | ReapReason::SessionGone => RunStatus::Interrupted,
            ReapReason::Stale => RunStatus::Failed,
        }
    }
}

/// A run marked terminal by [`RunStore::reap`].
#[derive(Debug, Clone)]
pub struct ReapedRun {
    /// Row id.
    pub id: i64,
    /// Jira ticket key.
    pub ticket: String,
    /// PID recorded for the run, if any.
    pub pid: Option<u32>,
    /// Why the run was declared dead.
    pub reason: ReapReason,
}

/// The statuses a run never leaves on its own, quoted for an SQL `IN`
/// list. [`RunStore::list_runs`] sorts them after every other status, and
/// [`RunStore::watch_runs`] limits how many of them it loads.
const FINISHED_STATUSES: &str = "'done', 'failed', 'interrupted'";

/// The `SELECT ... FROM runs r` that [`RunStore::query_run_summaries`]
/// maps to a [`RunSummary`]; callers append a `WHERE` and
/// [`RUN_SUMMARY_ORDER`].
const RUN_SUMMARY_SELECT: &str = "SELECT
                r.id,
                r.ticket,
                r.lane,
                r.kind,
                r.status,
                CAST((julianday('now') - julianday(r.started_at)) * 86400 AS INTEGER) AS age_secs,
                CASE WHEN r.ended_at IS NULL THEN
                    CAST((julianday('now') - julianday(COALESCE(r.heartbeat_at, r.started_at))) * 86400 AS INTEGER)
                ELSE NULL END AS heartbeat_age_secs,
                (SELECT e.kind FROM run_events e WHERE e.run_id = r.id ORDER BY e.at DESC, e.id DESC LIMIT 1) AS last_event_kind,
                (SELECT CAST((julianday('now') - julianday(e.at)) * 86400 AS INTEGER)
                    FROM run_events e WHERE e.run_id = r.id ORDER BY e.at DESC, e.id DESC LIMIT 1) AS last_event_age_secs,
                r.scope,
                r.mem_current_bytes,
                r.mem_peak_bytes,
                CAST((julianday('now') - julianday(r.ended_at)) * 86400 AS INTEGER) AS ended_age_secs
             FROM runs r";

/// [`RunStore::list_runs`]'s order: unfinished runs first, then finished
/// ones, newest start first within each group.
const RUN_SUMMARY_ORDER: &str = "ORDER BY
                CASE r.status WHEN 'done' THEN 1 WHEN 'failed' THEN 1 WHEN 'interrupted' THEN 1 ELSE 0 END ASC,
                r.started_at DESC";

/// How far back `tm runs watch` loads finished runs: one week, like
/// `tm overview`'s window (GitHub issue #290).
pub const WATCH_FINISHED_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;

/// The most finished runs `tm runs watch` loads, newest first, so a busy
/// week still costs a bounded load (GitHub issue #290).
pub const WATCH_FINISHED_LIMIT: usize = 200;

/// A single row from [`RunStore::list_runs`], with ages precomputed in SQL.
#[derive(Debug, Clone)]
pub struct RunSummary {
    /// Row id.
    pub id: i64,
    /// Jira ticket key.
    pub ticket: String,
    /// Lane name.
    pub lane: String,
    /// Discriminates what kind of run this is; see [`StartRun::kind`].
    pub kind: String,
    /// Current status.
    pub status: RunStatus,
    /// Seconds since `started_at`.
    pub age_secs: i64,
    /// Seconds since `ended_at`, or `None` while the run has not ended.
    /// Every ended run has it, including one reopened to an ended status
    /// such as blocked. The board shows it as how long a blocked run has
    /// waited (GitHub issue #277).
    pub ended_age_secs: Option<i64>,
    /// Seconds since the last heartbeat (or `started_at` if none), or
    /// `None` if the run has already ended.
    pub heartbeat_age_secs: Option<i64>,
    /// `kind` of the most recent `run_events` row for this run, if any.
    pub last_event_kind: Option<String>,
    /// Seconds since the most recent event, if any.
    pub last_event_age_secs: Option<i64>,
    /// Whether the run is currently awaiting user input; see
    /// [`is_awaiting_input`].
    pub awaiting_input: bool,
    /// The ticket namespace the run was recorded under (see
    /// [`StartRun::scope`]); `""` for legacy rows recorded before scoping
    /// existed.
    pub scope: String,
    /// Latest footprint sample, in bytes; see [`Run::mem_current_bytes`].
    pub mem_current_bytes: Option<u64>,
    /// Largest footprint sample, in bytes; see [`Run::mem_peak_bytes`].
    pub mem_peak_bytes: Option<u64>,
}

/// A ticket's newest run of one kind with its latest round verdict, from
/// [`RunStore::latest_round_runs`]; backs the board's `review:` badge
/// (GitHub issue #153).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundRun {
    /// Ticket key.
    pub ticket: String,
    /// Current status of the newest run.
    pub status: RunStatus,
    /// PID recorded for the run: the round loop's for a headless round, the
    /// agent's for an interactive one.
    pub pid: Option<u32>,
    /// The round loop's pid, from the run's latest `auto_review_loop_pid`
    /// event, or `None` for a run from before that event (GitHub issue
    /// #150).
    pub loop_pid: Option<u32>,
    /// Detail of the run's latest `auto_review_round` event
    /// (`"<round>/<max> <verdict>"`), or `None` before its first round ends.
    pub round: Option<String>,
}

/// One ticket scope's recent runs, from [`RunStore::recent_scope_activity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeActivity {
    /// The ticket scope (see [`StartRun::scope`]).
    pub scope: String,
    /// Tickets of the scope's live or recently ended runs, newest first.
    pub tickets: Vec<String>,
    /// Worktrees of those runs, newest first.
    pub worktrees: Vec<String>,
}

/// A running agent as seen by memory-budget admission (GitHub issues #66
/// and #149) and the overview's system header (GitHub issue #86); see
/// [`RunStore::running_agents`] and [`RunStore::running_lanes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningAgent {
    /// Row id.
    pub id: i64,
    /// See [`Run::kind`].
    pub kind: String,
    /// See [`Run::agent`].
    pub agent: Option<String>,
    /// See [`Run::repo`].
    pub repo: Option<String>,
    /// See [`Run::mem_peak_bytes`].
    pub mem_peak_bytes: Option<u64>,
    /// See [`Run::mem_current_bytes`].
    pub mem_current_bytes: Option<u64>,
    /// The run's root process, whose tree the overview samples for CPU.
    pub pid: Option<u32>,
}

/// A run's bot-findings outcome bucket, as measured by `findings_count`; see
/// [`RunStore::cost_by_findings_outcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FindingsOutcome {
    /// `findings_count IS NULL` -- never measured.
    NotMeasured,
    /// `findings_count = 0` -- measured, no unresolved findings.
    Clean,
    /// `findings_count > 0` -- measured, came back with findings.
    Findings,
}

impl FindingsOutcome {
    /// Short label used by `tm runs --by-outcome`'s table.
    pub fn as_str(self) -> &'static str {
        match self {
            FindingsOutcome::NotMeasured => "not measured",
            FindingsOutcome::Clean => "clean",
            FindingsOutcome::Findings => "findings",
        }
    }
}

/// One bucket's cost aggregate from [`RunStore::cost_by_findings_outcome`].
#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeCostSummary {
    /// Which bucket this row summarizes.
    pub outcome: FindingsOutcome,
    /// Number of runs in this bucket.
    pub run_count: i64,
    /// Sum of `cost_usd` over runs in this bucket that have one recorded;
    /// `None` if none do.
    pub total_cost_usd: Option<f64>,
    /// Average of `cost_usd` over runs in this bucket that have one
    /// recorded; `None` if none do.
    pub avg_cost_usd: Option<f64>,
}

/// Derives whether a run is currently awaiting user input: `status` is
/// [`RunStatus::Running`] and its most recent event is `await` (emitted by
/// `hooks/tm-session-state.sh` on `Stop`/`Notification` for a registered
/// interactive session). This is a pure, read-side derivation — no schema
/// change and no new [`RunStatus`] variant (ADR-0001) — so any later event
/// with a different `kind` (`resume` from `UserPromptSubmit`, or a plain
/// `tool`/`usage` event) flips it back to `false` by replacing
/// `last_event_kind`, and a run that has already finished is never
/// "awaiting" even if `await` happened to be its last recorded event.
pub fn is_awaiting_input(status: RunStatus, last_event_kind: Option<&str>) -> bool {
    status == RunStatus::Running && last_event_kind == Some("await")
}

/// Full row from `runs`, used by `tm runs show`/`resume` and (later) the
/// watch detail view.
#[derive(Debug, Clone)]
pub struct Run {
    /// Row id.
    pub id: i64,
    /// Jira ticket key.
    pub ticket: String,
    /// Lane name.
    pub lane: String,
    /// Discriminates what kind of run this is; see [`StartRun::kind`].
    pub kind: String,
    /// Current status.
    pub status: RunStatus,
    /// `claude -p` session id, if recorded.
    pub session_id: Option<String>,
    /// Filesystem path of the git worktree the run used.
    pub worktree: String,
    /// Branch checked out in the worktree, if known.
    pub branch: Option<String>,
    /// PID of the runner process, if known.
    pub pid: Option<u32>,
    /// Filesystem path of the full transcript, if one was captured.
    pub transcript: Option<String>,
    /// When the run started.
    pub started_at: String,
    /// Last heartbeat time, if any.
    pub heartbeat_at: Option<String>,
    /// When the run ended, if it has.
    pub ended_at: Option<String>,
    /// Process exit code, if the run exited normally.
    pub exit_code: Option<i32>,
    /// Number of turns the run took, if known.
    pub num_turns: Option<i64>,
    /// Reported cost of the run in USD, if known.
    pub cost_usd: Option<f64>,
    /// Escalation text, set when `status` is [`RunStatus::Blocked`].
    pub blocker: Option<String>,
    /// URL of the pull request the run opened, if any.
    pub pr_url: Option<String>,
    /// Seconds since `started_at`, computed in SQL like [`RunSummary::age_secs`].
    pub age_secs: i64,
    /// Per-model token/cost usage recorded at `finish`, as raw JSON (see
    /// [`FinishRun::model_usage`]), if known. Parse with
    /// [`parse_model_usage`].
    pub model_usage: Option<String>,
    /// Path of this run's detached-process log file, if recorded; see
    /// [`StartRun::log_path`]. `None` for runs with no detached process, and
    /// for any run started before this column existed — `tm runs logs`
    /// falls back to the by-convention path for `kind` in that case.
    pub log_path: Option<String>,
    /// Number of unresolved bot review findings tallied for this run, if
    /// measured; see [`FinishRun::findings_count`] for the `None` vs
    /// `Some(0)` distinction, which this field preserves verbatim.
    pub findings_count: Option<i64>,
    /// The ticket namespace this run was recorded under (see
    /// [`StartRun::scope`]); `""` for legacy rows recorded before scoping
    /// existed or by a config-less caller.
    pub scope: String,
    /// Name of the tmux session hosting this run's agent process, if the
    /// launcher recorded one (see [`RunStore::update_tmux_session`]). `None`
    /// for headless runs and rows predating the column. A recorded session
    /// that no longer exists is treated as proof of death by
    /// [`RunStore::reap`].
    pub tmux_session: Option<String>,
    /// Latest footprint sample of the run's process tree, in bytes; see
    /// [`RunStore::record_footprint`]. `None` until a sample lands.
    pub mem_current_bytes: Option<u64>,
    /// Largest footprint sample seen for the run's process tree, in bytes.
    pub mem_peak_bytes: Option<u64>,
    /// [`crate::agent::AgentRunner::name`] of the agent driving the run, if
    /// recorded; see [`RunStore::update_agent_repo`].
    pub agent: Option<String>,
    /// Directory name of the repo the run works in (the lane's repo for a
    /// lane, review-fix or auto-review row; the configured directory for an
    /// audit, bugbot-cleanup or setup row), if recorded; see
    /// [`RunStore::update_agent_repo`].
    pub repo: Option<String>,
    /// Absolute path of the lane repo's main checkout, if recorded; see
    /// [`RunStore::update_repo_root`]. `None` for rows predating the column.
    pub repo_root: Option<String>,
}

/// A recorded audit verdict for a ticket, from [`RunStore::record_audit`]
/// and [`RunStore::latest_audit_for_ticket`].
#[derive(Debug, Clone)]
pub struct TicketAudit {
    /// Jira ticket key the audit was recorded for.
    pub ticket_key: String,
    /// Audit verdict, e.g. `ready` or `needs-work`.
    pub verdict: String,
    /// Optional free-text notes attached to the verdict.
    pub notes: Option<String>,
    /// When the audit was recorded, per [`NOW_SQL`].
    pub audited_at: String,
}

/// One window's archived scrollback to record via
/// [`RunStore::record_session_archive`] (GitHub issue #78).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSessionArchive {
    /// [`crate::config::BackendIdentity::scope`] of the ticket's repo.
    pub scope: String,
    /// Ticket key the session belonged to.
    pub ticket: String,
    /// The killed tmux session's name, e.g. `tm-<slug>-<key>`.
    pub session: String,
    /// The archived window's name within `session`.
    pub window: String,
    /// The file the scrollback was written to.
    pub path: String,
}

/// A recorded session archive row, from
/// [`RunStore::session_archives_for_ticket`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionArchive {
    /// Row id.
    pub id: i64,
    /// Scope the row was recorded under (`''` for none).
    pub scope: String,
    /// Ticket key.
    pub ticket: String,
    /// The tmux session the window was in.
    pub session: String,
    /// The window's name.
    pub window: String,
    /// The scrollback file.
    pub path: String,
    /// When the row was recorded, per [`NOW_SQL`].
    pub captured_at: String,
}

/// Whether a shipped ticket turned out defective in production; see
/// [`RunStore::record_retro`].
///
/// Distinct from [`FindingsOutcome`]: `FindingsOutcome` records what
/// automated review bots caught pre-merge, while `RetroVerdict` records what
/// production revealed post-ship. The two are allowed to disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RetroVerdict {
    /// Shipped with no known production defect.
    Clean,
    /// Shipped and turned out to be defective in production.
    Defect,
}

impl RetroVerdict {
    /// Returns the lowercase string stored in the database for this verdict.
    pub fn as_str(self) -> &'static str {
        match self {
            RetroVerdict::Clean => "clean",
            RetroVerdict::Defect => "defect",
        }
    }

    /// Parses a verdict string as stored in the database. Returns `None` for
    /// unrecognized values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "clean" => Some(RetroVerdict::Clean),
            "defect" => Some(RetroVerdict::Defect),
            _ => None,
        }
    }
}

/// Severity of a [`RetroVerdict::Defect`], meaningful only alongside that
/// verdict; see [`RunStore::record_retro`] for how the pairing is enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RetroSeverity {
    /// Low-impact defect.
    Minor,
    /// Significant defect, but not critical.
    Major,
    /// Severe defect (e.g. an outage or data issue).
    Critical,
}

impl RetroSeverity {
    /// Returns the lowercase string stored in the database for this severity.
    pub fn as_str(self) -> &'static str {
        match self {
            RetroSeverity::Minor => "minor",
            RetroSeverity::Major => "major",
            RetroSeverity::Critical => "critical",
        }
    }

    /// Parses a severity string as stored in the database. Returns `None`
    /// for unrecognized values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "minor" => Some(RetroSeverity::Minor),
            "major" => Some(RetroSeverity::Major),
            "critical" => Some(RetroSeverity::Critical),
            _ => None,
        }
    }
}

/// A recorded retro verdict for a ticket, from [`RunStore::record_retro`],
/// [`RunStore::latest_retro_for_ticket`], and
/// [`RunStore::retro_verdicts_for_tickets`].
#[derive(Debug, Clone)]
pub struct TicketRetro {
    /// Jira ticket key the retro was recorded for.
    pub ticket_key: String,
    /// Recorded verdict.
    pub verdict: RetroVerdict,
    /// Defect severity; always `None` for [`RetroVerdict::Clean`], always
    /// `Some` for [`RetroVerdict::Defect`] (see [`RunStore::record_retro`]).
    pub severity: Option<RetroSeverity>,
    /// Optional free-text notes attached to the verdict.
    pub notes: Option<String>,
    /// When the retro was recorded, per [`NOW_SQL`].
    pub recorded_at: String,
}

/// One bucket's cost aggregate from [`RunStore::cost_by_retro_verdict`].
#[derive(Debug, Clone, PartialEq)]
pub struct RetroCostSummary {
    /// Which verdict this row summarizes.
    pub verdict: RetroVerdict,
    /// Number of distinct tickets carrying this verdict (their latest
    /// recorded retro).
    pub ticket_count: i64,
    /// Of `ticket_count`, how many have no recorded run at all -- excluded
    /// from `total_cost_usd`/`avg_cost_usd` rather than counted as $0.
    pub tickets_without_run: i64,
    /// Number of runs across all tickets carrying this verdict.
    pub run_count: i64,
    /// Sum of `cost_usd` over those runs that have one recorded; `None` if
    /// none do.
    pub total_cost_usd: Option<f64>,
    /// Average of `cost_usd` over those runs that have one recorded; `None`
    /// if none do.
    pub avg_cost_usd: Option<f64>,
}

/// One `run_events` row.
#[derive(Debug, Clone)]
pub struct RunEvent {
    /// Row id.
    pub id: i64,
    /// When the event was recorded.
    pub at: String,
    /// Event kind, e.g. `tool_use` or `stop`.
    pub kind: String,
    /// Optional detail payload, stored as-is.
    pub detail: Option<String>,
}

/// One item in a run's checklist snapshot.
///
/// Mirrors the shape a runner emits via
/// `tm runs event <ID> --kind checklist --detail '{"items":[...]}'`: see
/// [`latest_checklist`] for the full convention. Unknown extra JSON fields
/// on an item are ignored rather than rejected, so the convention can grow
/// without breaking older `tm` builds.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct ChecklistItem {
    /// The checklist item's text, e.g. `"write tests"`.
    pub text: String,
    /// Whether the item is complete.
    pub done: bool,
}

/// A run's checklist, as of its most recent `checklist` event.
///
/// Every `checklist` event carries a full snapshot rather than a diff
/// against the previous one, so this is simply the parsed detail of the
/// newest event that parsed successfully; see [`latest_checklist`].
#[derive(Debug, Clone, PartialEq)]
pub struct ChecklistState {
    /// Checklist items, in emitted order.
    pub items: Vec<ChecklistItem>,
}

impl ChecklistState {
    /// Number of items marked done.
    pub fn done_count(&self) -> usize {
        self.items.iter().filter(|item| item.done).count()
    }
}

/// The JSON shape of a `checklist` event's `detail`: `{"items":[{"text":
/// "...","done":false}, ...]}`. Kept private; callers only ever see the
/// parsed [`ChecklistState`].
#[derive(serde::Deserialize)]
struct ChecklistDetail {
    items: Vec<ChecklistItem>,
}

/// Scans `events` (as returned by [`RunStore::events_for_run`], oldest
/// first) for the newest event with `kind == "checklist"` whose `detail`
/// parses as the documented shape, and returns it.
///
/// This is the convention a Claude Code "lane" run uses to report
/// fine-grained progress: `tm runs event <ID> --kind checklist --detail
/// '{"items":[{"text":"write tests","done":true},{"text":"implement",
/// "done":false}]}'`. Each `checklist` event is a full snapshot — latest
/// wins, there is no diffing against earlier ones.
///
/// Tolerant by design: an event with kind `checklist` but missing or
/// malformed `detail` (not valid JSON, or valid JSON that doesn't match the
/// shape) is skipped in favor of the next-newest `checklist` event that does
/// parse, rather than erroring or panicking. Returns `None` if no event
/// parses.
pub fn latest_checklist(events: &[RunEvent]) -> Option<ChecklistState> {
    events
        .iter()
        .rev()
        .filter(|event| event.kind == "checklist")
        .find_map(|event| parse_checklist(event.detail.as_deref()?))
}

/// Parse a `checklist` event's `detail`, or `None` when it is not the
/// documented shape (see [`latest_checklist`]).
fn parse_checklist(detail: &str) -> Option<ChecklistState> {
    let parsed: ChecklistDetail = serde_json::from_str(detail).ok()?;
    Some(ChecklistState {
        items: parsed.items,
    })
}

/// Per-model token/cost usage, as reported verbatim in a `claude -p`
/// result's `modelUsage` map. All token fields default to `0` when absent
/// so a live snapshot (which never carries `costUSD`) still parses cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Deserialize, serde::Serialize)]
pub struct ModelUsage {
    /// Input tokens (excluding cache reads/writes).
    #[serde(rename = "inputTokens", default)]
    pub input_tokens: u64,
    /// Output tokens generated.
    #[serde(rename = "outputTokens", default)]
    pub output_tokens: u64,
    /// Tokens read from the prompt cache.
    #[serde(rename = "cacheReadInputTokens", default)]
    pub cache_read_input_tokens: u64,
    /// Tokens written to the prompt cache.
    #[serde(rename = "cacheCreationInputTokens", default)]
    pub cache_creation_input_tokens: u64,
    /// Cost in USD, present in the authoritative `runs.model_usage` column
    /// (recorded at `tm runs finish --model-usage`) and absent from live
    /// `usage` event snapshots, UNLESS [`Self::estimated`] is `true` (see
    /// [`estimate_missing_costs`]).
    #[serde(rename = "costUSD", default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// `true` when [`Self::cost_usd`] was derived from [`crate::runs::pricing`]'s
    /// per-token price table rather than reported verbatim by `claude -p`.
    /// Interactive sessions (`tm ticket audit`/`create`) have no
    /// authoritative cost source at all, so their rolled-up usage is always
    /// estimated this way — see [`estimate_missing_costs`]. Always `false`
    /// for a lane run's authoritative `modelUsage`. Omitted from JSON when
    /// `false`, so existing authoritative snapshots serialize unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub estimated: bool,
}

/// `serde`'s `skip_serializing_if` helper for [`ModelUsage::estimated`]:
/// omit the field entirely rather than always writing `"estimated":false`.
fn is_false(b: &bool) -> bool {
    !*b
}

/// Fills in an ESTIMATED `cost_usd` for every entry in `map` that doesn't
/// already carry one, using `runner`'s [`crate::agent::AgentRunner::price_for_model`]
/// and [`pricing::estimate_cost_usd`], and marks each one
/// [`ModelUsage::estimated`]. Entries that already have a `cost_usd` (the
/// authoritative case, from `claude -p`'s `modelUsage`) are left completely
/// untouched — this never overwrites an authoritative figure. Entries for a
/// model `runner` has no price entry for are also left alone (no estimate
/// rather than a wrong one).
pub fn estimate_missing_costs(map: &mut ModelUsageMap, runner: &dyn crate::agent::AgentRunner) {
    for (model, usage) in map.iter_mut() {
        if usage.cost_usd.is_some() {
            continue;
        }
        if let Some(price) = runner.price_for_model(model) {
            usage.cost_usd = Some(pricing::estimate_cost_usd(&price, usage));
            usage.estimated = true;
        }
    }
}

/// Sums every entry's `cost_usd` in `map` (authoritative or estimated
/// alike). `None` when no entry carries a cost at all — the caller
/// shouldn't record a `0.0` total when cost is simply unknown.
pub fn total_cost_usd(map: &ModelUsageMap) -> Option<f64> {
    let costs: Vec<f64> = map.values().filter_map(|usage| usage.cost_usd).collect();
    if costs.is_empty() {
        None
    } else {
        Some(costs.iter().sum())
    }
}

/// `true` when any entry in `map` carries an [`ModelUsage::estimated`] cost
/// rather than one reported verbatim by `claude -p`. Renderers use this to
/// mark a run's cost as approximate — see `crate::runs::pricing`'s module
/// docs on why an estimated and an authoritative cost must never be
/// presented identically.
pub fn model_usage_is_estimated(map: &ModelUsageMap) -> bool {
    map.values().any(|usage| usage.estimated)
}

/// A model name (e.g. `claude-fable-5`) to its [`ModelUsage`]. A
/// [`std::collections::BTreeMap`] rather than a `HashMap` so
/// [`format_model_usage`] renders models in a deterministic order.
pub type ModelUsageMap = std::collections::BTreeMap<String, ModelUsage>;

/// The JSON shape of a `usage` event's `detail`: `{"models":{"<model>":
/// {...}}}`. Kept private; callers only see the parsed [`ModelUsageMap`].
#[derive(serde::Deserialize)]
struct UsageDetail {
    models: ModelUsageMap,
}

/// Scans `events` (as returned by [`RunStore::events_for_run`], oldest
/// first) for the newest event with `kind == "usage"` whose `detail` parses
/// as `{"models":{...}}`, and returns the parsed map.
///
/// This is the convention a Claude Code "lane" run's Stop hook uses to
/// report live per-model token usage: `tm runs event <ID> --kind usage
/// --detail '{"models":{"claude-fable-5":{"inputTokens":146,
/// "outputTokens":58564,"cacheReadInputTokens":6535803,
/// "cacheCreationInputTokens":203983}}}'`. Each `usage` event is a full
/// snapshot, not a diff — latest wins, same convention as
/// [`latest_checklist`], and garbage-tolerant in the same way: an event
/// with kind `usage` but missing or malformed `detail` is skipped in favor
/// of the next-newest one that does parse.
///
/// `costUSD` is never present on these live events (it's only known once
/// the run finishes); see [`RunStore::finish_run`]'s `model_usage` column
/// for the authoritative, cost-bearing snapshot.
pub fn latest_usage(events: &[RunEvent]) -> Option<ModelUsageMap> {
    events
        .iter()
        .rev()
        .filter(|event| event.kind == "usage")
        .find_map(|event| {
            let detail = event.detail.as_deref()?;
            let parsed: UsageDetail = serde_json::from_str(detail).ok()?;
            Some(parsed.models)
        })
}

/// Parses the `runs.model_usage` column: a bare JSON object mapping model
/// name to [`ModelUsage`] (no `"models"` wrapper, unlike [`latest_usage`]'s
/// event `detail`), as passed verbatim to `tm runs finish --model-usage`.
/// Returns `None` if `json` doesn't parse as that shape.
pub fn parse_model_usage(json: &str) -> Option<ModelUsageMap> {
    serde_json::from_str(json).ok()
}

/// One completed `Agent`/`Task` invocation, as reported by an `agent_usage`
/// event's `detail`: `{"agentType": "elixir-implementer", "description":
/// "...", "model": "claude-sonnet-5", "outputTokens": 1143, "inputTokens": 2,
/// "cacheReadInputTokens": 87519, "cacheCreationInputTokens": 3012,
/// "totalToolUseCount": 38, "durationMs": 193659}`.
///
/// Unlike `checklist`/`usage` events, each `agent_usage` event is a discrete,
/// finished unit of work rather than a mutable snapshot — see
/// [`collect_agent_usage`] for why every event is kept rather than only the
/// newest. The token fields are `#[serde(flatten)]`ed from [`ModelUsage`] so
/// this struct reuses its field naming (`inputTokens`/`outputTokens`/
/// `cacheReadInputTokens`/`cacheCreationInputTokens`) rather than duplicating
/// it; `ModelUsage::cost_usd` is always `None` here since no per-agent cost
/// is ever available (see `docs/plans/per-agent-usage.md`).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct AgentUsageEvent {
    /// The subagent type invoked, e.g. `elixir-implementer` or `Explore`.
    #[serde(rename = "agentType")]
    pub agent_type: String,
    /// The free-text description passed to the `Agent`/`Task` call, if any.
    #[serde(default)]
    pub description: Option<String>,
    /// The model the agent resolved to, e.g. `claude-sonnet-5`.
    pub model: String,
    /// Token usage for this invocation.
    #[serde(flatten)]
    pub usage: ModelUsage,
    /// Total tool calls the agent made during this invocation.
    #[serde(rename = "totalToolUseCount", default)]
    pub total_tool_use_count: u64,
    /// Wall-clock duration of the invocation, in milliseconds.
    #[serde(rename = "durationMs", default)]
    pub duration_ms: u64,
}

/// Scans `events` (as returned by [`RunStore::events_for_run`], oldest
/// first) for every event with `kind == "agent_usage"` whose `detail` parses
/// as [`AgentUsageEvent`], and returns them **in the same oldest-first
/// order** — deliberately not named `latest_*` like [`latest_checklist`]/
/// [`latest_usage`]: each `agent_usage` event is a discrete, finished
/// invocation rather than a snapshot of a mutable total, so repeat
/// invocations of the same agent type must all be kept rather than
/// collapsed to the newest one.
///
/// Tolerant by design, same as [`latest_checklist`]: an event with kind
/// `agent_usage` but missing or malformed `detail` is skipped rather than
/// erroring. Returns an empty `Vec` if no event parses.
pub fn collect_agent_usage(events: &[RunEvent]) -> Vec<AgentUsageEvent> {
    events
        .iter()
        .filter(|event| event.kind == "agent_usage")
        .filter_map(|event| {
            let detail = event.detail.as_deref()?;
            serde_json::from_str(detail).ok()
        })
        .collect()
}

/// Summed usage for one `(agent_type, model)` pair, across every invocation
/// captured by [`collect_agent_usage`]. See [`aggregate_agent_usage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AgentUsageTotals {
    /// Number of `agent_usage` events folded into this total.
    pub invocations: u64,
    /// Summed output tokens.
    pub output_tokens: u64,
    /// Summed input tokens (excluding cache reads/writes).
    pub input_tokens: u64,
    /// Summed tokens read from the prompt cache.
    pub cache_read_input_tokens: u64,
    /// Summed tokens written to the prompt cache.
    pub cache_creation_input_tokens: u64,
    /// Summed tool calls across all invocations.
    pub total_tool_use_count: u64,
    /// Summed wall-clock duration, in milliseconds.
    pub duration_ms: u64,
}

/// Groups `events` by `(agent_type, model)` and sums their token/tool-use/
/// duration fields, counting invocations per group.
///
/// Keyed by the compound `(agent_type, model)` pair, not `agent_type` alone
/// — per `docs/plans/per-agent-usage.md`'s "cross-model agents" hard part,
/// an agent type (e.g. `general-purpose`) can resolve to different models
/// across invocations, and merging their tokens under one row would make a
/// cost-conscious read of "which agent is expensive" wrong. Returns an
/// empty map for empty input. Uses a [`std::collections::BTreeMap`] rather
/// than a `HashMap` so renderers get a deterministic iteration order, same
/// rationale as [`ModelUsageMap`].
pub fn aggregate_agent_usage(
    events: &[AgentUsageEvent],
) -> std::collections::BTreeMap<(String, String), AgentUsageTotals> {
    let mut totals: std::collections::BTreeMap<(String, String), AgentUsageTotals> =
        std::collections::BTreeMap::new();

    for event in events {
        let key = (event.agent_type.clone(), event.model.clone());
        let entry = totals.entry(key).or_default();
        entry.invocations += 1;
        entry.output_tokens += event.usage.output_tokens;
        entry.input_tokens += event.usage.input_tokens;
        entry.cache_read_input_tokens += event.usage.cache_read_input_tokens;
        entry.cache_creation_input_tokens += event.usage.cache_creation_input_tokens;
        entry.total_tool_use_count += event.total_tool_use_count;
        entry.duration_ms += event.duration_ms;
    }

    totals
}

/// Renders [`aggregate_agent_usage`]'s output as one line per `agent_type`,
/// mirroring [`format_model_usage`]'s column layout (padded name column
/// followed by a comma-separated detail string).
///
/// [`aggregate_agent_usage`] keys by the compound `(agent_type, model)` pair
/// (see its doc comment for why), but most agent types only ever resolve to
/// one model, so this collapses each `agent_type` to a single line when it
/// has exactly one model. Only when an `agent_type` spans more than one
/// model does it expand into one line per model, named `{agent_type}
/// ({model})` — see `docs/plans/per-agent-usage.md`'s "cross-model agents"
/// hard part.
///
/// Unlike [`format_model_usage`], there is no cost column and no trailing
/// `total` line: `model_usage` and `agent_usage` are overlapping slices of
/// the same underlying tokens (subagent usage is already folded into the
/// authoritative per-model total), not additive line items, so summing
/// agent rows and presenting a total would misrepresent the run's cost.
///
/// Returns an empty `Vec` for an empty map.
pub fn format_agent_usage(
    totals: &std::collections::BTreeMap<(String, String), AgentUsageTotals>,
) -> Vec<String> {
    if totals.is_empty() {
        return Vec::new();
    }

    // BTreeMap iteration order sorts by (agent_type, model), so entries for
    // the same agent_type are already adjacent — a single pass groups them.
    let mut groups: Vec<(&str, Vec<(&str, &AgentUsageTotals)>)> = Vec::new();
    for ((agent_type, model), agent_totals) in totals {
        match groups.last_mut() {
            Some((last_type, models)) if *last_type == agent_type => {
                models.push((model.as_str(), agent_totals));
            }
            _ => groups.push((agent_type.as_str(), vec![(model.as_str(), agent_totals)])),
        }
    }

    let rows: Vec<(String, &AgentUsageTotals)> = groups
        .into_iter()
        .flat_map(|(agent_type, models)| {
            if models.len() == 1 {
                let (_, agent_totals) = models[0];
                vec![(agent_type.to_string(), agent_totals)]
            } else {
                models
                    .into_iter()
                    .map(|(model, agent_totals)| (format!("{agent_type} ({model})"), agent_totals))
                    .collect()
            }
        })
        .collect();

    let name_w = rows
        .iter()
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or(0)
        + 2;

    rows.into_iter()
        .map(|(name, agent_totals)| {
            let detail = format!(
                "{}x, out {}, in {}, cache-read {}, cache-write {}, tools {}",
                agent_totals.invocations,
                format_token_count(agent_totals.output_tokens),
                format_token_count(agent_totals.input_tokens),
                format_token_count(agent_totals.cache_read_input_tokens),
                format_token_count(agent_totals.cache_creation_input_tokens),
                agent_totals.total_tool_use_count,
            );
            format!("{name:<name_w$}{detail}")
        })
        .collect()
}

/// Formats a token count human-readably: under 1,000 as a plain integer,
/// under 1,000,000 as `{n.n}k`, otherwise as `{n.n}M`. E.g. `58564` ->
/// `"58.6k"`, `6535803` -> `"6.5M"`.
fn format_token_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Formats one model's cost for [`format_model_usage`]: `$12.99` when
/// [`ModelUsage::estimated`] is `false` (authoritative, from `claude -p`),
/// `~$12.99` when `true` — the `~` is this codebase's one visual marker for
/// "derived, not authoritative"; never omit it, or an estimate reads as if
/// it were real billed cost. See `crate::runs::pricing`'s module docs.
fn format_cost(cost: f64, estimated: bool) -> String {
    if estimated {
        format!("~${cost:.2}")
    } else {
        format!("${cost:.2}")
    }
}

/// Renders [`latest_usage`]/[`parse_model_usage`]'s output as one line per
/// model, plus a trailing `total` line when any model carries a `costUSD`
/// (i.e. the map came from the authoritative `runs.model_usage` column
/// rather than a live event snapshot). Cache tokens are always shown
/// alongside input/output — they dominate real cost on a cached-heavy run
/// and hiding them would misrepresent it.
///
/// Any [`ModelUsage::estimated`] cost is rendered with a leading `~` (see
/// [`format_cost`]), including the `total` line whenever at least one model
/// contributing to it was estimated — a mix of authoritative and estimated
/// costs must never be presented as if the total were fully authoritative.
///
/// Returns an empty `Vec` for an empty map.
pub fn format_model_usage(map: &ModelUsageMap) -> Vec<String> {
    if map.is_empty() {
        return Vec::new();
    }

    let any_cost = map.values().any(|usage| usage.cost_usd.is_some());
    let any_estimated = model_usage_is_estimated(map);
    let name_width = map
        .keys()
        .map(|name| name.chars().count())
        .max()
        .unwrap_or(0);
    let cost_width = map
        .values()
        .filter_map(|usage| {
            usage
                .cost_usd
                .map(|cost| format_cost(cost, usage.estimated))
        })
        .map(|s| s.chars().count())
        .max()
        .unwrap_or(0);
    let name_w = name_width + 2;
    let cost_w = cost_width + 2;

    let mut lines = Vec::new();
    let mut total_cost = 0.0_f64;
    let mut have_cost = false;

    for (name, usage) in map {
        let detail = format!(
            "out {}, in {}, cache-read {}, cache-write {}",
            format_token_count(usage.output_tokens),
            format_token_count(usage.input_tokens),
            format_token_count(usage.cache_read_input_tokens),
            format_token_count(usage.cache_creation_input_tokens),
        );
        if any_cost {
            let cost_str = match usage.cost_usd {
                Some(cost) => {
                    total_cost += cost;
                    have_cost = true;
                    format_cost(cost, usage.estimated)
                }
                None => String::new(),
            };
            lines.push(format!("{name:<name_w$}{cost_str:<cost_w$}{detail}"));
        } else {
            lines.push(format!("{name:<name_w$}{detail}"));
        }
    }

    if have_cost {
        let total_label = "total";
        let total_str = format_cost(total_cost, any_estimated);
        lines.push(format!("{total_label:<name_w$}{total_str}"));
    }

    lines
}

/// The JSON shape of a `tool` event's `detail`: `{"tool":"Bash","summary":
/// "...","agent":"..."}`. `summary` and `agent` are optional; older events
/// carry only `tool`. Kept private; callers only see the formatted or
/// counted results.
#[derive(serde::Deserialize)]
struct ToolDetail {
    tool: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    agent: Option<String>,
}

/// Renders a [`ModelUsageMap`] as one compact line, e.g. `fable-5 58.6k out
/// / sonnet-5 30.7k out`: one `{model} {out} out` segment per model, joined
/// by ` / `, with each model name shortened via `runner`'s
/// [`crate::agent::AgentRunner::display_model_name`] (`claude` strips a
/// leading `claude-`) for brevity. Returns `None` for an empty map.
///
/// Shared by [`format_event_detail`]'s `"usage"` rendering and `tm ticket
/// audit`'s `Last audit usage:` line (see
/// `docs/plans/session-usage.md`'s "Surfaces" section).
pub fn format_model_usage_compact(
    map: &ModelUsageMap,
    runner: &dyn crate::agent::AgentRunner,
) -> Option<String> {
    if map.is_empty() {
        return None;
    }
    let parts: Vec<String> = map
        .iter()
        .map(|(name, usage)| {
            let short = runner.display_model_name(name);
            format!("{short} {} out", format_token_count(usage.output_tokens))
        })
        .collect();
    Some(parts.join(" / "))
}

/// Renders a human-friendly one-line summary of a `run_events` row's
/// `detail`, for the known conventions a lane-run hook emits:
///
/// - `kind == "tool"`: the tool name, prefixed with `[<agent>]` when an
///   `agent` is present, suffixed with ` — <summary>` when a non-empty
///   `summary` is present. E.g. `{"tool":"Bash","summary":"cargo
///   test"}` -> `Bash — cargo test`.
/// - `kind == "checklist"`: `N/M done`, reusing the same detail shape as
///   [`latest_checklist`].
/// - `kind == "usage"`: one `{model} {out} out` segment per model, joined
///   by ` / `, e.g. `fable-5 89.2k out / sonnet-5 30.7k out`. A leading
///   `claude-` is stripped from each model name for brevity.
///
/// Returns `None` for any other kind, missing `detail`, or `detail` that
/// doesn't parse as the expected shape, so callers can fall back to
/// rendering the raw detail JSON.
pub fn format_event_detail(
    kind: &str,
    detail: Option<&str>,
    runner: &dyn crate::agent::AgentRunner,
) -> Option<String> {
    let detail = detail?;
    match kind {
        "tool" => {
            let parsed: ToolDetail = serde_json::from_str(detail).ok()?;
            let base = match parsed.agent.as_deref() {
                Some(agent) if !agent.is_empty() => format!("[{agent}] {}", parsed.tool),
                _ => parsed.tool,
            };
            Some(match parsed.summary.as_deref() {
                Some(summary) if !summary.is_empty() => format!("{base} — {summary}"),
                _ => base,
            })
        }
        "checklist" => {
            let parsed: ChecklistDetail = serde_json::from_str(detail).ok()?;
            let done = parsed.items.iter().filter(|item| item.done).count();
            Some(format!("{done}/{} done", parsed.items.len()))
        }
        "usage" => {
            let parsed: UsageDetail = serde_json::from_str(detail).ok()?;
            format_model_usage_compact(&parsed.models, runner)
        }
        _ => None,
    }
}

/// Counts `tool` events in `events` by their `"tool"` name, skipping events
/// that aren't `kind == "tool"` or whose `detail` is missing or doesn't
/// parse as the [`ToolDetail`] shape.
///
/// Sorted by count descending, then tool name ascending, so the most-used
/// tools lead and ties are stable.
pub fn tool_counts(events: &[RunEvent]) -> Vec<(String, usize)> {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for event in events {
        if event.kind != "tool" {
            continue;
        }
        let Some(detail) = event.detail.as_deref() else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<ToolDetail>(detail) else {
            continue;
        };
        *counts.entry(parsed.tool).or_insert(0) += 1;
    }

    let mut counts: Vec<(String, usize)> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts
}

/// Renders [`tool_counts`]'s output as a single summary line, e.g. `Tools:
/// Bash \u{d7}34, Edit \u{d7}8, Read \u{d7}10`. Returns `None` when `counts`
/// is empty so callers can omit the line entirely.
pub fn format_tool_counts(counts: &[(String, usize)]) -> Option<String> {
    if counts.is_empty() {
        return None;
    }
    let parts: Vec<String> = counts
        .iter()
        .map(|(name, n)| format!("{name} \u{d7}{n}"))
        .collect();
    Some(format!("Tools: {}", parts.join(", ")))
}

impl RunStore {
    /// Opens (creating if necessary) the run database at `path`, applying
    /// any pending migrations.
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::CreateDir`] if `path`'s parent directory
    /// does not exist and cannot be created, or [`RunStoreError::Open`] if
    /// the database file itself cannot be opened.
    pub fn open(path: &Path) -> Result<Self, RunStoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| RunStoreError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let conn = Connection::open(path).map_err(|source| RunStoreError::Open {
            path: path.to_path_buf(),
            source,
        })?;

        conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        })?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;

        let store = RunStore { conn };
        store.migrate()?;
        Ok(store)
    }

    /// Applies any migrations in [`MIGRATIONS`] not yet reflected in
    /// `PRAGMA user_version`.
    fn migrate(&self) -> Result<(), RunStoreError> {
        let current: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let current = current as usize;

        for (i, migration) in MIGRATIONS.iter().enumerate().skip(current) {
            let version = i + 1;
            self.conn.execute_batch(migration)?;
            self.conn
                .execute_batch(&format!("PRAGMA user_version = {version}"))?;
        }

        Ok(())
    }

    /// Inserts a new run row with status `running` and `started_at` set to
    /// the database's current time, returning the new row id.
    pub fn start_run(&self, params: &StartRun) -> Result<i64, RunStoreError> {
        require_scope(&params.scope)?;
        self.conn.execute(
            &format!(
                "INSERT INTO runs (ticket, scope, lane, status, worktree, branch, pid, kind, log_path, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, {NOW_SQL})"
            ),
            params![
                params.ticket,
                params.scope,
                params.lane,
                RunStatus::Running.as_str(),
                params.worktree,
                params.branch,
                params.pid,
                params.kind,
                params.log_path,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Updates a run row's recorded `log_path` in place, without touching
    /// status or any other column.
    ///
    /// Exists for callers (`tm work run`'s detached path) that only know the
    /// log file's path *after* [`RunStore::start_run`] has already returned
    /// a row id — mirrors [`RunStore::update_pid`]'s shape for the same
    /// reason (the supervisor only learns its own pid after it starts).
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn update_log_path(&self, run_id: i64, log_path: &str) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            "UPDATE runs SET log_path = ?1 WHERE id = ?2",
            params![log_path, run_id],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        Ok(())
    }

    /// Records the outcome of a finished run.
    ///
    /// `outcome.status` always overwrites the row's status; every other
    /// field is only written when `Some`, so partial outcomes (e.g. just a
    /// blocker message) don't clobber previously recorded values.
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn finish_run(&self, run_id: i64, outcome: &FinishRun) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            &format!(
                "UPDATE runs SET
                    status = ?1,
                    ended_at = {NOW_SQL},
                    exit_code = COALESCE(?2, exit_code),
                    session_id = COALESCE(?3, session_id),
                    cost_usd = COALESCE(?4, cost_usd),
                    num_turns = COALESCE(?5, num_turns),
                    blocker = COALESCE(?6, blocker),
                    pr_url = COALESCE(?7, pr_url),
                    transcript = COALESCE(?8, transcript),
                    model_usage = COALESCE(?9, model_usage),
                    findings_count = COALESCE(?10, findings_count)
                 WHERE id = ?11"
            ),
            params![
                outcome.status.as_str(),
                outcome.exit_code,
                outcome.session_id,
                outcome.cost_usd,
                outcome.num_turns,
                outcome.blocker,
                outcome.pr_url,
                outcome.transcript,
                outcome.model_usage,
                outcome.findings_count,
                run_id,
            ],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        self.ensure_blocker_text(run_id)
    }

    /// Records the outcome of a finished run the way `tm work run`'s
    /// supervisor does (see [`crate::work::run::run_agent_and_finish`]),
    /// without letting the supervisor's own inferred status clobber one the
    /// in-session agent already set by calling `tm runs finish` itself
    /// (e.g. `tm runs finish <id> --status blocked --blocker "..."` before
    /// `claude -p` exits).
    ///
    /// This is deliberately a *separate* method from [`RunStore::finish_run`]
    /// rather than a change to it: other callers (the session/audit
    /// registration path in `crate::runs::session`, and `tm ticket audit
    /// --record` followed by the `SessionEnd` hook) rely on `finish_run`
    /// always writing the status they pass, and a double-finish there is
    /// deliberately tolerated by design. Scoping the precondition to this
    /// method keeps that behavior untouched.
    ///
    /// `force_status` must be `true` for an unambiguous crash signal -- a
    /// non-zero `claude -p` exit or an explicit `is_error: true` in its
    /// result JSON -- in which case this behaves exactly like `finish_run`:
    /// `status` and `ended_at` are overwritten unconditionally, because a
    /// crashed run is not "blocked" or "done" no matter what the session
    /// claimed. Otherwise (the supervisor's own inferred `Done` or
    /// `Interrupted`), `status` and `ended_at` are left untouched when the
    /// row has already been finished (`ended_at IS NOT NULL`) -- the
    /// in-session agent's deliberate status wins. Deliberately keyed off
    /// `ended_at` rather than [`RunStatus::is_terminal`]: `finish_run`
    /// stamps `ended_at` for *every* status it writes, including
    /// [`RunStatus::Blocked`], which `is_terminal` does not consider
    /// terminal (it isn't reopenable via [`RunStore::reopen_run`]) but which
    /// is exactly the status this method exists to protect. Every other field
    /// (`exit_code`, `session_id`, `cost_usd`, `num_turns`, `pr_url`,
    /// `transcript`, `model_usage`, `findings_count`) is still recorded via the same
    /// COALESCE-a-null-doesn't-clobber semantics as `finish_run`, since the
    /// supervisor is often the only source of that telemetry -- losing it
    /// would be a regression even though the status write is suppressed.
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn finish_run_from_supervisor(
        &self,
        run_id: i64,
        outcome: &FinishRun,
        force_status: bool,
    ) -> Result<(), RunStoreError> {
        if force_status {
            return self.finish_run(run_id, outcome);
        }

        let changes = self.conn.execute(
            &format!(
                "UPDATE runs SET
                    status = CASE
                        WHEN ended_at IS NOT NULL THEN status
                        ELSE ?1
                    END,
                    ended_at = CASE
                        WHEN ended_at IS NULL THEN {NOW_SQL}
                        ELSE ended_at
                    END,
                    exit_code = COALESCE(?2, exit_code),
                    session_id = COALESCE(?3, session_id),
                    cost_usd = COALESCE(?4, cost_usd),
                    num_turns = COALESCE(?5, num_turns),
                    blocker = COALESCE(?6, blocker),
                    pr_url = COALESCE(?7, pr_url),
                    transcript = COALESCE(?8, transcript),
                    model_usage = COALESCE(?9, model_usage),
                    findings_count = COALESCE(?10, findings_count)
                 WHERE id = ?11"
            ),
            params![
                outcome.status.as_str(),
                outcome.exit_code,
                outcome.session_id,
                outcome.cost_usd,
                outcome.num_turns,
                outcome.blocker,
                outcome.pr_url,
                outcome.transcript,
                outcome.model_usage,
                outcome.findings_count,
                run_id,
            ],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        self.ensure_blocker_text(run_id)
    }

    /// Finishes run `run_id` with `outcome`, except that a run that has
    /// already ended ([`RunStatus::has_ended`]) keeps its status and its
    /// first `ended_at`, and a run [`RunStore::flag_for_review`] flagged
    /// while it was in flight ends as `review`. One `UPDATE`, so a status another writer sets
    /// between a read and the finish is never overwritten. Returns the
    /// status the row ends with. `tm runs finish --keep-status` (the
    /// SessionEnd hooks, GitHub issue #150).
    ///
    /// # Errors
    ///
    /// [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn finish_keeping_status(
        &self,
        run_id: i64,
        outcome: &FinishRun,
    ) -> Result<RunStatus, RunStoreError> {
        let status: Option<String> = self
            .conn
            .query_row(
                &format!(
                    "UPDATE runs SET
                        status = CASE
                            WHEN status IN {ENDED_STATUSES_SQL} THEN status
                            WHEN EXISTS (
                                SELECT 1 FROM run_events e
                                 WHERE e.run_id = runs.id AND e.kind = '{REVIEW_FLAG_EVENT}'
                            ) THEN 'review'
                            ELSE ?1
                        END,
                        ended_at = COALESCE(ended_at, {NOW_SQL}),
                        exit_code = COALESCE(?2, exit_code),
                        session_id = COALESCE(?3, session_id),
                        cost_usd = COALESCE(?4, cost_usd),
                        num_turns = COALESCE(?5, num_turns),
                        blocker = COALESCE(?6, blocker),
                        pr_url = COALESCE(?7, pr_url),
                        transcript = COALESCE(?8, transcript),
                        model_usage = COALESCE(?9, model_usage),
                        findings_count = COALESCE(?10, findings_count)
                     WHERE id = ?11
                     RETURNING status"
                ),
                params![
                    outcome.status.as_str(),
                    outcome.exit_code,
                    outcome.session_id,
                    outcome.cost_usd,
                    outcome.num_turns,
                    outcome.blocker,
                    outcome.pr_url,
                    outcome.transcript,
                    outcome.model_usage,
                    outcome.findings_count,
                    run_id,
                ],
                |row| row.get(0),
            )
            .optional()?;
        let status = status.ok_or(RunStoreError::RunNotFound(run_id))?;
        self.ensure_blocker_text(run_id)?;
        Ok(RunStatus::parse(&status).unwrap_or(RunStatus::Interrupted))
    }

    /// Records [`NO_BLOCKER_TEXT`] on run `run_id` when it is
    /// [`RunStatus::Blocked`] and its `blocker` column is empty or only
    /// whitespace. Every write that can leave a run blocked calls this
    /// after its own `UPDATE`, so no path ends a run as blocked without
    /// saying where the escalation went (GitHub issue #277).
    fn ensure_blocker_text(&self, run_id: i64) -> Result<(), RunStoreError> {
        self.conn.execute(
            "UPDATE runs SET blocker = ?1
              WHERE id = ?2 AND status = 'blocked' AND TRIM(COALESCE(blocker, '')) = ''",
            params![NO_BLOCKER_TEXT, run_id],
        )?;
        Ok(())
    }

    /// Flags run `run_id` for a human as [`RunStatus::Review`]: `tm review
    /// auto` (GitHub issue #124) flags a round that hit its cap, a failed
    /// fix pass, or a step that never signalled, so the overview shows the
    /// ticket as needing a human.
    ///
    /// A run that has ended moves to `review` now, keeping its `ended_at`.
    /// A run still in flight (`queued`, `running`, `hibernated`) keeps its
    /// status, so the idle sweep and admission still see its live agent
    /// (GitHub issue #150): the flag is recorded as a [`REVIEW_FLAG_EVENT`]
    /// instead, and [`RunStore::finish_keeping_status`] ends the run as
    /// `review` when its agent exits. Both in one transaction, so a run
    /// ending in between is still flagged.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn flag_for_review(&self, run_id: i64) -> Result<(), RunStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM runs WHERE id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        tx.execute(
            &format!(
                "INSERT INTO run_events (run_id, at, kind, detail) VALUES (?1, {NOW_SQL}, ?2, NULL)"
            ),
            params![run_id, REVIEW_FLAG_EVENT],
        )?;
        tx.execute(
            "UPDATE runs SET status = ?1
              WHERE id = ?2 AND status NOT IN ('queued', 'running', 'hibernated')",
            params![RunStatus::Review.as_str(), run_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Reopens a finished run, moving it back to `to` so it can be worked
    /// (or resumed) again.
    ///
    /// The precondition — the run's current status must be terminal (see
    /// [`RunStatus::is_terminal`]) — is enforced in the `UPDATE`'s `WHERE`
    /// clause itself, not just checked beforehand, so a concurrent writer
    /// can't race a non-terminal row past this guard. Resets `ended_at`, and
    /// clears `pid` and `heartbeat_at`. `ended_at` becomes now when `to` is
    /// an ended status ([`RunStatus::has_ended`], such as blocked), so the
    /// board ages the reopened run from the reopen. Otherwise it is cleared,
    /// because the reopened run hasn't ended. `pid` and `heartbeat_at` are
    /// cleared because the process that owned them is
    /// long gone — a stale pid or heartbeat from the *original* run would
    /// otherwise make the reopened row look like a live (or reapable) run
    /// that it isn't.
    ///
    /// Callers choosing `to`: [`RunStore::reap`] only ever touches
    /// `status = 'running'` rows, and reaps a `running` row with no pid on
    /// staleness alone (see `reap`'s doc comment) — since this method always
    /// clears `pid`, reopening straight to [`RunStatus::Running`] leaves the
    /// row one `tm runs reap` away from being marked failed again the moment
    /// its (inherited, already-old) `started_at` looks stale. Reopening to
    /// [`RunStatus::Queued`] avoids that trap; `tm runs reopen` defaults to
    /// it for exactly this reason.
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching
    /// row, or [`RunStoreError::NotTerminal`] if it exists but its status
    /// isn't terminal.
    pub fn reopen_run(&self, run_id: i64, to: RunStatus) -> Result<ReopenedRun, RunStoreError> {
        let existing = self
            .run_by_id(run_id)?
            .ok_or(RunStoreError::RunNotFound(run_id))?;

        let changes = self.conn.execute(
            &format!(
                "UPDATE runs SET
                    status = ?1,
                    ended_at = CASE WHEN ?3 THEN {NOW_SQL} ELSE NULL END,
                    pid = NULL,
                    heartbeat_at = NULL
                 WHERE id = ?2
                   AND status IN ('done', 'failed', 'interrupted')"
            ),
            params![to.as_str(), run_id, to.has_ended()],
        )?;

        if changes == 0 {
            return Err(RunStoreError::NotTerminal {
                id: run_id,
                status: existing.status.as_str().to_string(),
            });
        }
        self.ensure_blocker_text(run_id)?;

        Ok(ReopenedRun {
            id: run_id,
            ticket: existing.ticket,
            old_status: existing.status,
            new_status: to,
        })
    }

    /// Updates a run row's recorded `pid` in place, without touching status,
    /// heartbeat, or any other column.
    ///
    /// Exists for the detached `tm work run` supervisor (see
    /// `docs/plans/runner-port.md` step 10): the row is created by the
    /// foreground `tm work run` invocation before it re-execs itself into a
    /// detached supervisor process, so the pid recorded at [`start_run`]
    /// time (if any) is the *parent's*, not the long-lived supervisor's.
    /// The supervisor calls this with its own `pid` immediately on startup
    /// so [`RunStore::reap`]'s liveness check (and any other pid-based
    /// tooling) probes the process that's actually still running the lane,
    /// not one that's already exited.
    ///
    /// [`start_run`]: RunStore::start_run
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn update_pid(&self, run_id: i64, pid: u32) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            "UPDATE runs SET pid = ?1 WHERE id = ?2",
            params![pid, run_id],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        Ok(())
    }

    /// Updates a run row's recorded `session_id` in place, without touching
    /// status, heartbeat, or any other column.
    ///
    /// Exists for [`crate::runs::session::register_session`]
    /// (`docs/plans/session-usage.md`): [`StartRun`] has no `session_id`
    /// field (it's normally only known at [`RunStore::finish_run`] time, via
    /// `claude -p`'s result), but a session run's id is known up front — it's
    /// the marker filename — so this stamps it onto the row [`start_run`]
    /// just created.
    ///
    /// [`start_run`]: RunStore::start_run
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn update_session_id(&self, run_id: i64, session_id: &str) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            "UPDATE runs SET session_id = ?1 WHERE id = ?2",
            params![session_id, run_id],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        Ok(())
    }

    /// Records the name of the tmux session hosting `run_id`'s agent
    /// process, without touching status, heartbeat, or any other column.
    ///
    /// Exists for tmux-hosted interactive launches (GitHub issue #26):
    /// [`StartRun`] has no `tmux_session` field because most callers have no
    /// tmux host, but an interactive work/fix launch knows its
    /// [`crate::work::interactive::ActionWindow`] before it spawns anything,
    /// so this stamps the session name onto the row [`start_run`] just
    /// created. A recorded session that later disappears lets
    /// [`RunStore::reap`] declare the run dead immediately instead of
    /// waiting out the staleness window.
    ///
    /// [`start_run`]: RunStore::start_run
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn update_tmux_session(&self, run_id: i64, session: &str) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            "UPDATE runs SET tmux_session = ?1 WHERE id = ?2",
            params![session, run_id],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        Ok(())
    }

    /// Appends an event to a run and bumps the run's heartbeat, atomically.
    ///
    /// `detail` is stored as-is; validating it (e.g. as JSON) is the CLI
    /// layer's responsibility. Returns the new event row's id.
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching
    /// row; no event row is inserted in that case.
    pub fn add_event(
        &self,
        run_id: i64,
        kind: &str,
        detail: Option<&str>,
    ) -> Result<i64, RunStoreError> {
        let tx = self.conn.unchecked_transaction()?;

        let changes = tx.execute(
            &format!("UPDATE runs SET heartbeat_at = {NOW_SQL} WHERE id = ?1"),
            params![run_id],
        )?;
        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }

        tx.execute(
            &format!(
                "INSERT INTO run_events (run_id, at, kind, detail) VALUES (?1, {NOW_SQL}, ?2, ?3)"
            ),
            params![run_id, kind, detail],
        )?;
        let event_id = tx.last_insert_rowid();

        tx.commit()?;
        Ok(event_id)
    }

    /// Records one footprint sample (in bytes) for `run_id`: it becomes the
    /// run's `mem_current_bytes`, and its `mem_peak_bytes` if larger than any
    /// earlier sample (GitHub issue #66).
    ///
    /// Does not bump `heartbeat_at`, for the same reason [`RunStore::reap`]
    /// doesn't: a sample is taken by an outside observer (a poll), not
    /// reported by the run itself, so it says nothing about the run being
    /// active.
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn record_footprint(&self, run_id: i64, bytes: u64) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            "UPDATE runs
                SET mem_current_bytes = ?1,
                    mem_peak_bytes = MAX(COALESCE(mem_peak_bytes, 0), ?1)
              WHERE id = ?2",
            params![bytes, run_id],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        Ok(())
    }

    /// Samples the footprint of every `running` run that has a recorded pid
    /// and records it via [`RunStore::record_footprint`], returning how many
    /// runs were sampled.
    ///
    /// `footprint` is the measurement seam, like [`RunStore::reap`]'s
    /// `pid_alive`: production passes
    /// [`footprint::tree_footprint`], which sums the pid's whole process
    /// tree; a `None` (process gone, or no footprint API) skips the run. It
    /// rides the existing liveness polls (`tm runs`, the board) rather than a
    /// sampling daemon, so a peak is only as fine-grained as those polls.
    pub fn sample_footprints(
        &self,
        footprint: &dyn Fn(u32) -> Option<u64>,
    ) -> Result<usize, RunStoreError> {
        let candidates: Vec<(i64, u32)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, pid FROM runs WHERE status = 'running' AND pid IS NOT NULL")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut sampled = 0;
        for (id, pid) in candidates {
            if let Some(bytes) = footprint(pid) {
                self.record_footprint(id, bytes)?;
                sampled += 1;
            }
        }
        Ok(sampled)
    }

    /// Records which agent drives `run_id` and which repo it runs against,
    /// the key [`RunStore::lane_peak_estimate`] groups by. Every path that
    /// starts an agent row stamps it right after [`RunStore::start_run`]
    /// (GitHub issue #156); rows that are not agents, such as a review-watch
    /// poller, leave both `NULL`. A separate update rather than [`StartRun`]
    /// fields because most `start_run` callers (tests, pollers, adoption)
    /// have no agent to name.
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn update_agent_repo(
        &self,
        run_id: i64,
        agent: &str,
        repo: &str,
    ) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            "UPDATE runs SET agent = ?1, repo = ?2 WHERE id = ?3",
            params![agent, repo, run_id],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        Ok(())
    }

    /// Re-stamps only `run_id`'s `agent`: a headless run that falls back to
    /// another agent mid-run (GitHub issue #54) names the one now writing
    /// its output stream, which is how `tm runs logs --transcript` picks
    /// its renderer.
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn update_agent(&self, run_id: i64, agent: &str) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            "UPDATE runs SET agent = ?1 WHERE id = ?2",
            params![agent, run_id],
        )?;
        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        Ok(())
    }

    /// Re-stamps `run_id`'s `ticket`. Exists for board create sessions
    /// (GitHub issue #156): their row is pre-registered under
    /// [`crate::runs::session::CREATE_PLACEHOLDER_TICKET`] because no ticket
    /// exists at launch, and the first in-session `tm ticket create` swaps
    /// in the key it created (see
    /// [`crate::runs::session::register_session`]).
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn update_ticket(&self, run_id: i64, ticket: &str) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            "UPDATE runs SET ticket = ?1 WHERE id = ?2",
            params![ticket, run_id],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        Ok(())
    }

    /// Records `repo_root`, the absolute path of the lane repo's main
    /// checkout, on run `run_id` (GitHub issue #82, ADR-0009 decision 5).
    /// The cross-project overview routes a row's actions by it; stamped next
    /// to [`RunStore::update_agent_repo`] for the same reason that is a
    /// separate update.
    ///
    /// # Errors
    ///
    /// Returns [`RunStoreError::RunNotFound`] if `run_id` has no matching row.
    pub fn update_repo_root(&self, run_id: i64, repo_root: &str) -> Result<(), RunStoreError> {
        let changes = self.conn.execute(
            "UPDATE runs SET repo_root = ?1 WHERE id = ?2",
            params![repo_root, run_id],
        )?;

        if changes == 0 {
            return Err(RunStoreError::RunNotFound(run_id));
        }
        Ok(())
    }

    /// The expected peak footprint, in bytes, of a new `kind` run for
    /// `agent` against `repo`: the largest recorded peak among the
    /// [`LANE_ESTIMATE_WINDOW`] most recent finished runs with that key, or
    /// `None` with no such history.
    ///
    /// Uses the peak, not an average, because admission has to hold room
    /// for a run's worst moment (a build), not its typical one.
    pub fn peak_estimate(
        &self,
        kind: &str,
        agent: &str,
        repo: &str,
    ) -> Result<Option<u64>, RunStoreError> {
        self.conn
            .query_row(
                "SELECT MAX(mem_peak_bytes) FROM (
                    SELECT mem_peak_bytes FROM runs
                     WHERE kind = ?1 AND agent = ?2 AND repo = ?3
                       AND status NOT IN ('running', 'queued')
                       AND mem_peak_bytes IS NOT NULL
                     ORDER BY started_at DESC, id DESC
                     LIMIT ?4
                 )",
                params![kind, agent, repo, LANE_ESTIMATE_WINDOW],
                |row| row.get(0),
            )
            .map_err(RunStoreError::from)
    }

    /// [`RunStore::peak_estimate`] for lane runs.
    pub fn lane_peak_estimate(
        &self,
        agent: &str,
        repo: &str,
    ) -> Result<Option<u64>, RunStoreError> {
        self.peak_estimate("lane", agent, repo)
    }

    /// Every `running` lane-kind run, across every scope. The overview's
    /// system header reads it; memory admission counts every agent kind
    /// through [`RunStore::running_agents`], and `max_lanes` counts per
    /// scope through [`RunStore::running_lane_tickets`].
    pub fn running_lanes(&self) -> Result<Vec<RunningAgent>, RunStoreError> {
        self.running_of_kinds(&["lane"])
    }

    /// The tickets of `scope`'s `running` lane-kind runs, oldest first: what
    /// `[dispatch] max_lanes` caps (GitHub issue #170, ADR-0011).
    pub fn running_lane_tickets(&self, scope: &str) -> Result<Vec<String>, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT ticket FROM runs
              WHERE status = 'running' AND kind = 'lane' AND scope = ?1
              ORDER BY started_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![scope], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(RunStoreError::from)
    }

    /// Every `running` run of an [`AGENT_KINDS`] kind, across every scope,
    /// for memory-budget admission to total up (GitHub issue #149).
    ///
    /// Only `running` rows count, so a run moved to any other status (a
    /// hibernated run included) frees its share of the budget. A
    /// pre-registered row with no pid yet is `running` and counts: its
    /// agent is booting.
    pub fn running_agents(&self) -> Result<Vec<RunningAgent>, RunStoreError> {
        self.running_of_kinds(AGENT_KINDS)
    }

    fn running_of_kinds(&self, kinds: &[&str]) -> Result<Vec<RunningAgent>, RunStoreError> {
        let placeholders = vec!["?"; kinds.len()].join(", ");
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, kind, agent, repo, mem_peak_bytes, mem_current_bytes, pid FROM runs
              WHERE status = 'running' AND kind IN ({placeholders})
              ORDER BY started_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(kinds), |row| {
            Ok(RunningAgent {
                id: row.get(0)?,
                kind: row.get(1)?,
                agent: row.get(2)?,
                repo: row.get(3)?,
                mem_peak_bytes: row.get(4)?,
                mem_current_bytes: row.get(5)?,
                pid: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(RunStoreError::from)
    }

    /// Lists all runs, ordered with active runs (queued/running/blocked/
    /// review) before terminal ones (done/failed), and by `started_at`
    /// descending within each group.
    ///
    /// Delegates to [`RunStore::list_runs_filtered`] with no scope or kind
    /// filter.
    pub fn list_runs(&self) -> Result<Vec<RunSummary>, RunStoreError> {
        self.list_runs_filtered(None, None)
    }

    /// Like [`RunStore::list_runs`], restricted to runs whose `kind` column
    /// equals `kind` when `Some` (`None` lists every kind) and to the
    /// caller's ticket namespace when `scope` is `Some` (like
    /// [`RunStore::latest_run_for_ticket`]; `None` doesn't filter — a bare `tm runs` is the machine-wide
    /// dashboard, while the board passes its own scope so another repo's
    /// same-numbered tickets never light up its badges).
    pub fn list_runs_filtered(
        &self,
        scope: Option<&str>,
        kind: Option<&str>,
    ) -> Result<Vec<RunSummary>, RunStoreError> {
        let sql = format!(
            "{RUN_SUMMARY_SELECT}
             WHERE (?1 IS NULL OR r.kind = ?1)
                AND (?2 IS NULL OR r.scope = ?2)
             {RUN_SUMMARY_ORDER}"
        );
        self.query_run_summaries(&sql, params![kind, scope])
    }

    /// The runs `tm runs watch` shows (GitHub issue #290), ordered like
    /// [`RunStore::list_runs`]: every run that has not finished (any status
    /// but done, failed or interrupted, however old), plus the newest
    /// `finished_limit` finished runs that ended (or started, if they never
    /// recorded an end) within `finished_window_secs`.
    ///
    /// The ids are picked first, so the per-row `run_events` subqueries run
    /// only for the picked runs. Long-finished runs are never read, so one
    /// call costs the same however much history the store holds.
    pub fn watch_runs(
        &self,
        finished_window_secs: i64,
        finished_limit: usize,
    ) -> Result<Vec<RunSummary>, RunStoreError> {
        let sql = format!(
            "WITH picked(id) AS (
                SELECT id FROM runs WHERE status NOT IN ({FINISHED_STATUSES})
                UNION ALL
                SELECT id FROM (
                    SELECT id FROM runs
                     WHERE status IN ({FINISHED_STATUSES})
                       AND (julianday('now') - julianday(COALESCE(ended_at, started_at))) * 86400
                            <= ?1
                     ORDER BY started_at DESC, id DESC
                     LIMIT ?2
                )
             )
             {RUN_SUMMARY_SELECT}
             WHERE r.id IN (SELECT id FROM picked)
             {RUN_SUMMARY_ORDER}"
        );
        let limit = i64::try_from(finished_limit).unwrap_or(i64::MAX);
        self.query_run_summaries(&sql, params![finished_window_secs, limit])
    }

    /// The newest `checklist` event of each run in `run_ids` whose detail
    /// parses, keyed by run id, in one query (GitHub issue #290). Same
    /// selection rule as [`latest_checklist`]: a malformed newer checklist
    /// falls back to the next-newest one that parses. Runs with no such
    /// event are absent from the map.
    pub fn latest_checklists(
        &self,
        run_ids: &[i64],
    ) -> Result<std::collections::HashMap<i64, ChecklistState>, RunStoreError> {
        let mut out = std::collections::HashMap::new();
        if run_ids.is_empty() {
            return Ok(out);
        }
        let ids = serde_json::to_string(run_ids).expect("a list of integers serializes");
        let mut stmt = self.conn.prepare(
            "SELECT run_id, detail FROM run_events
              WHERE kind = 'checklist'
                AND run_id IN (SELECT value FROM json_each(?1))
              ORDER BY run_id, at DESC, id DESC",
        )?;
        let rows = stmt.query_map(params![ids], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (run_id, detail) = row?;
            if out.contains_key(&run_id) {
                continue;
            }
            if let Some(state) = detail.as_deref().and_then(parse_checklist) {
                out.insert(run_id, state);
            }
        }
        Ok(out)
    }

    /// Run `sql` (a query over [`RUN_SUMMARY_SELECT`]'s columns) and map
    /// each row to a [`RunSummary`].
    fn query_run_summaries<P: rusqlite::Params>(
        &self,
        sql: &str,
        params: P,
    ) -> Result<Vec<RunSummary>, RunStoreError> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params, |row| {
            let status_str: String = row.get(4)?;
            // Forward-compat fallback: a status string this binary doesn't
            // recognize (e.g. written by a newer binary sharing the same DB)
            // is ambiguous, not a known failure — Interrupted, not Failed.
            let status = RunStatus::parse(&status_str).unwrap_or(RunStatus::Interrupted);
            let last_event_kind: Option<String> = row.get(7)?;
            let awaiting_input = is_awaiting_input(status, last_event_kind.as_deref());
            Ok(RunSummary {
                id: row.get(0)?,
                ticket: row.get(1)?,
                lane: row.get(2)?,
                kind: row.get(3)?,
                status,
                age_secs: row.get(5)?,
                ended_age_secs: row.get(12)?,
                heartbeat_age_secs: row.get(6)?,
                last_event_kind,
                last_event_age_secs: row.get(8)?,
                awaiting_input,
                scope: row.get(9)?,
                mem_current_bytes: row.get(10)?,
                mem_peak_bytes: row.get(11)?,
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The newest run of `kind` per ticket, with the detail of its latest
    /// `auto_review_round` event and the pid of its latest
    /// `auto_review_loop_pid` event, for the board's `review:` badge (GitHub
    /// issues #153, #150). `scope` filters like [`RunStore::list_runs_filtered`].
    ///
    /// "Newest" is strictly `started_at DESC, id DESC`: unlike
    /// [`RunStore::list_runs_filtered`], status never affects the order, so
    /// an older capped (`review`) run can't outrank a newer clean one.
    pub fn latest_round_runs(
        &self,
        scope: Option<&str>,
        kind: &str,
    ) -> Result<Vec<RoundRun>, RunStoreError> {
        let sql = "SELECT
                r.ticket,
                r.status,
                r.pid,
                (SELECT e.detail FROM run_events e
                    WHERE e.run_id = r.id AND e.kind = 'auto_review_round'
                    ORDER BY e.at DESC, e.id DESC LIMIT 1) AS round,
                (SELECT e.detail FROM run_events e
                    WHERE e.run_id = r.id AND e.kind = 'auto_review_loop_pid'
                    ORDER BY e.at DESC, e.id DESC LIMIT 1) AS loop_pid
             FROM runs r
             WHERE r.kind = ?1
                AND (?2 IS NULL OR r.scope = ?2)
                AND NOT EXISTS (
                    SELECT 1 FROM runs n
                    WHERE n.ticket = r.ticket
                        AND n.kind = ?1
                        AND (?2 IS NULL OR n.scope = ?2)
                        AND (n.started_at > r.started_at
                            OR (n.started_at = r.started_at AND n.id > r.id))
                )
             ORDER BY r.started_at DESC, r.id DESC";

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![kind, scope], |row| {
            let status_str: String = row.get(1)?;
            // Same forward-compat fallback as list_runs_filtered.
            let status = RunStatus::parse(&status_str).unwrap_or(RunStatus::Interrupted);
            let loop_pid: Option<String> = row.get(4)?;
            Ok(RoundRun {
                ticket: row.get(0)?,
                status,
                pid: row.get(2)?,
                loop_pid: loop_pid.and_then(|pid| pid.trim().parse().ok()),
                round: row.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(RunStoreError::from)
    }

    /// Returns cost aggregates grouped by bot-findings outcome, restricted
    /// to `kind` when given (same filter as [`RunStore::list_runs_filtered`]),
    /// for `tm runs --by-outcome`.
    ///
    /// Always returns exactly three rows, in a fixed order
    /// ([`FindingsOutcome::NotMeasured`], [`FindingsOutcome::Clean`],
    /// [`FindingsOutcome::Findings`]), even when a bucket has no matching
    /// runs -- a stable shape is easier for a caller to render as a table
    /// than a variable-length one. `total_cost_usd`/`avg_cost_usd` are
    /// computed only over runs in the bucket that also have a recorded
    /// `cost_usd`; both are `None` for an empty bucket.
    ///
    /// [`FindingsOutcome::NotMeasured`] (`findings_count IS NULL`) is its
    /// own bucket, never folded into `Clean` -- a run whose findings were
    /// never measured must not silently read as "came back clean" in a
    /// cost comparison.
    pub fn cost_by_findings_outcome(
        &self,
        kind: Option<&str>,
    ) -> Result<Vec<OutcomeCostSummary>, RunStoreError> {
        let sql = "SELECT
                CASE
                    WHEN findings_count IS NULL THEN 0
                    WHEN findings_count = 0 THEN 1
                    ELSE 2
                END AS bucket,
                COUNT(*) AS run_count,
                SUM(cost_usd) AS total_cost_usd,
                AVG(cost_usd) AS avg_cost_usd
             FROM runs
             WHERE ?1 IS NULL OR kind = ?1
             GROUP BY bucket";

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![kind], |row| {
            let bucket: i64 = row.get(0)?;
            let outcome = match bucket {
                0 => FindingsOutcome::NotMeasured,
                1 => FindingsOutcome::Clean,
                _ => FindingsOutcome::Findings,
            };
            Ok(OutcomeCostSummary {
                outcome,
                run_count: row.get(1)?,
                total_cost_usd: row.get(2)?,
                avg_cost_usd: row.get(3)?,
            })
        })?;

        let mut by_outcome = std::collections::HashMap::new();
        for row in rows {
            let row = row?;
            by_outcome.insert(row.outcome, row);
        }

        Ok([
            FindingsOutcome::NotMeasured,
            FindingsOutcome::Clean,
            FindingsOutcome::Findings,
        ]
        .into_iter()
        .map(|outcome| {
            by_outcome.remove(&outcome).unwrap_or(OutcomeCostSummary {
                outcome,
                run_count: 0,
                total_cost_usd: None,
                avg_cost_usd: None,
            })
        })
        .collect())
    }

    /// Marks abandoned runs as terminal.
    ///
    /// Every `running` row is a candidate. A recorded liveness signal
    /// governs absolutely, no staleness window applied (GitHub issue #26 —
    /// a killed ticket session must not block its lane for 10 minutes):
    ///
    /// - A recorded pid that is alive (per `pid_alive`) keeps the run, even
    ///   when stale; a dead one reaps it as [`RunStatus::Interrupted`]
    ///   immediately.
    /// - Failing that, a recorded tmux session (see
    ///   [`RunStore::update_tmux_session`]) that no longer exists (per
    ///   `session_alive`) reaps the run as [`RunStatus::Interrupted`]
    ///   immediately. Session *presence* proves nothing — the session holds
    ///   the ticket's whole action history — so it never protects a row.
    /// - Rows with no signal telling either way are reaped as
    ///   [`RunStatus::Failed`] once their last heartbeat (falling back to
    ///   `started_at`) is older than `stale_after_mins`.
    ///
    /// Each reaped run gets `ended_at` set and a `reaped` event appended
    /// whose detail records the [`ReapReason`].
    ///
    /// Deliberately does not go through [`RunStore::add_event`]: that bumps
    /// `heartbeat_at`, which would be wrong to do for a run just declared
    /// dead.
    pub fn reap(
        &self,
        stale_after_mins: u64,
        pid_alive: &dyn Fn(u32) -> bool,
        session_alive: &dyn Fn(&str) -> bool,
    ) -> Result<Vec<ReapedRun>, RunStoreError> {
        // stale_after_mins is a plain integer, not user-supplied text, so
        // it's safe to format directly into the modifier string rather than
        // trying to bind it inside strftime's modifier argument.
        let modifier = format!("-{stale_after_mins} minutes");

        type Candidate = (i64, String, Option<u32>, Option<String>, bool);
        let candidates: Vec<Candidate> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, ticket, pid, tmux_session,
                        COALESCE(heartbeat_at, started_at)
                          < strftime('%Y-%m-%dT%H:%M:%fZ','now',?1) AS stale
                 FROM runs
                 WHERE status = 'running'",
            )?;
            let rows = stmt.query_map(params![modifier], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let mut reaped = Vec::new();
        for (id, ticket, pid, tmux_session, stale) in candidates {
            let reason = match pid {
                Some(p) if pid_alive(p) => continue,
                Some(_) => ReapReason::PidDead,
                None => match tmux_session {
                    Some(ref session) if !session_alive(session) => ReapReason::SessionGone,
                    _ if stale => ReapReason::Stale,
                    _ => continue,
                },
            };

            let tx = self.conn.unchecked_transaction()?;
            tx.execute(
                &format!("UPDATE runs SET status = ?2, ended_at = {NOW_SQL} WHERE id = ?1"),
                params![id, reason.status().as_str()],
            )?;
            tx.execute(
                &format!(
                    "INSERT INTO run_events (run_id, at, kind, detail) VALUES (?1, {NOW_SQL}, 'reaped', ?2)"
                ),
                params![id, format!(r#"{{"reason":"{}"}}"#, reason.as_str())],
            )?;
            tx.commit()?;

            reaped.push(ReapedRun {
                id,
                ticket,
                pid,
                reason,
            });
        }

        Ok(reaped)
    }

    /// Returns the `running` rows that are candidates for hibernation
    /// (GitHub issue #64): hosted in tmux (`tmux_session` recorded — headless
    /// `-p` runs never are), resumable (`session_id` recorded), and quiet for
    /// longer than `idle_mins` (last heartbeat, falling back to
    /// `started_at`). Every hook event bumps the heartbeat, so its age is the
    /// time since the agent last did anything.
    ///
    /// Liveness and the presence of a recorded resume recipe are the
    /// caller's to check (see [`crate::work::hibernate::sweep_idle`]): this
    /// is only the SQL-expressible part of the rule.
    pub fn idle_interactive_runs(&self, idle_mins: u64) -> Result<Vec<Run>, RunStoreError> {
        // idle_mins is a plain integer, not user-supplied text; same
        // reasoning as `reap`'s modifier.
        let modifier = format!("-{idle_mins} minutes");
        let mut stmt = self.conn.prepare(
            "SELECT
                id, ticket, lane, kind, status, session_id, worktree, branch, pid, transcript,
                started_at, heartbeat_at, ended_at, exit_code, num_turns, cost_usd,
                blocker, pr_url, model_usage, log_path, findings_count, scope, tmux_session,
                CAST((julianday('now') - julianday(started_at)) * 86400 AS INTEGER) AS age_secs,
                mem_current_bytes, mem_peak_bytes, agent, repo, repo_root
             FROM runs
             WHERE status = 'running'
               AND tmux_session IS NOT NULL
               AND session_id IS NOT NULL
               AND COALESCE(heartbeat_at, started_at)
                     < strftime('%Y-%m-%dT%H:%M:%fZ','now',?1)
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![modifier], Self::row_to_run)?;
        rows.collect::<rusqlite::Result<Vec<Run>>>()
            .map_err(RunStoreError::from)
    }

    /// Moves a `running` row to [`RunStatus::Hibernated`] and appends a
    /// `hibernated` event, atomically. Returns `false` (changing nothing)
    /// when the row is not `running` — a run that finished or was reaped
    /// between the caller's candidate query and this call must not be
    /// resurrected into a resumable state.
    ///
    /// `ended_at` stays `NULL`: hibernation is a pause, not an ending. The
    /// event is inserted directly rather than through [`RunStore::add_event`]
    /// so the heartbeat keeps recording when the agent was last active.
    pub fn hibernate_run(&self, run_id: i64) -> Result<bool, RunStoreError> {
        self.transition_with_event(run_id, "running", RunStatus::Hibernated, "hibernated", None)
    }

    /// Moves a [`RunStatus::Hibernated`] row back to `running`, recording the
    /// resumed agent's `pid` and bumping the heartbeat (without the bump the
    /// next sweep would find the row still idle and hibernate it again), and
    /// appends a `woke` event. Returns `false` (changing nothing) when the
    /// row is not hibernated, so two concurrent wakers cannot both claim it.
    pub fn wake_run(&self, run_id: i64, pid: Option<u32>) -> Result<bool, RunStoreError> {
        self.transition_with_event(run_id, "hibernated", RunStatus::Running, "woke", Some(pid))
    }

    /// Shared body of [`RunStore::hibernate_run`]/[`RunStore::wake_run`]: a
    /// compare-and-set on `status`, plus an event row, in one transaction.
    /// `pid` of `Some(_)` overwrites the row's pid and bumps its heartbeat.
    fn transition_with_event(
        &self,
        run_id: i64,
        from: &str,
        to: RunStatus,
        event_kind: &str,
        pid: Option<Option<u32>>,
    ) -> Result<bool, RunStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = match pid {
            Some(pid) => tx.execute(
                &format!(
                    "UPDATE runs SET status = ?1, pid = ?2, heartbeat_at = {NOW_SQL}
                     WHERE id = ?3 AND status = ?4"
                ),
                params![to.as_str(), pid, run_id, from],
            )?,
            None => tx.execute(
                "UPDATE runs SET status = ?1 WHERE id = ?2 AND status = ?3",
                params![to.as_str(), run_id, from],
            )?,
        };
        if changed == 0 {
            return Ok(false);
        }
        tx.execute(
            &format!(
                "INSERT INTO run_events (run_id, at, kind, detail) VALUES (?1, {NOW_SQL}, ?2, NULL)"
            ),
            params![run_id, event_kind],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Test-only: set `run_id`'s heartbeat to `minutes_ago` minutes in the
    /// past, for tests outside this module that need an idle run (the
    /// connection is private here).
    #[cfg(test)]
    pub(crate) fn backdate_heartbeat_for_tests(&self, run_id: i64, minutes_ago: i64) {
        self.conn
            .execute(
                &format!(
                    "UPDATE runs SET heartbeat_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-{minutes_ago} minutes') WHERE id = ?1"
                ),
                params![run_id],
            )
            .expect("backdate heartbeat");
    }

    /// Test-only: move `run_id`'s start and end to `days_ago` days in the
    /// past, for tests outside this module that need a run long finished.
    #[cfg(test)]
    pub(crate) fn backdate_end_for_tests(&self, run_id: i64, days_ago: i64) {
        self.conn
            .execute(
                "UPDATE runs SET
                    started_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2),
                    ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2)
                 WHERE id = ?1",
                params![run_id, format!("-{days_ago} days")],
            )
            .expect("backdate end");
    }

    /// Returns the latest run for `ticket` (by `started_at`, breaking ties
    /// by `id`, both descending), or `None` if it has no runs.
    ///
    /// `scope` restricts the lookup to the caller's own ticket namespace
    /// (see [`StartRun::scope`]): `Some` matches only rows recorded under
    /// that scope, `None` doesn't filter at all — the stance of config-less
    /// callers like a bare `tm runs`.
    ///
    /// Delegates to [`RunStore::latest_run_for_ticket_kind`] with
    /// `kind: None`.
    pub fn latest_run_for_ticket(
        &self,
        scope: Option<&str>,
        ticket: &str,
    ) -> Result<Option<Run>, RunStoreError> {
        self.latest_run_for_ticket_kind(scope, ticket, None)
    }

    /// Every run recorded for `ticket`, of every kind, **oldest first** (by
    /// `started_at`, breaking ties by `id`). `scope` filters like
    /// [`RunStore::latest_run_for_ticket`].
    ///
    /// Chronological, unlike every other query here, because its consumer is
    /// [`crate::work::session::plan_session`]: a ticket's tmux windows are
    /// append-only and their order *is* its action history, so the rows have
    /// to arrive in the order the actions happened.
    pub fn runs_for_ticket(
        &self,
        scope: Option<&str>,
        ticket: &str,
    ) -> Result<Vec<Run>, RunStoreError> {
        let sql = "SELECT
                id, ticket, lane, kind, status, session_id, worktree, branch, pid, transcript,
                started_at, heartbeat_at, ended_at, exit_code, num_turns, cost_usd,
                blocker, pr_url, model_usage, log_path, findings_count, scope, tmux_session,
                CAST((julianday('now') - julianday(started_at)) * 86400 AS INTEGER) AS age_secs,
                mem_current_bytes, mem_peak_bytes, agent, repo, repo_root
             FROM runs
             WHERE ticket = ?1 AND (?2 IS NULL OR scope = ?2)
             ORDER BY started_at ASC, id ASC";

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![ticket, scope], Self::row_to_run)?;
        rows.collect::<rusqlite::Result<Vec<Run>>>()
            .map_err(RunStoreError::from)
    }

    /// Every run of `kind` stamped with `session_id` (see
    /// [`RunStore::update_session_id`]), for any ticket and any status,
    /// **oldest first** (by `started_at`, breaking ties by `id`).
    ///
    /// Unscoped on purpose: a session id names one conversation, so its rows
    /// cannot collide across projects. Exists for
    /// [`crate::runs::session`]'s one-audit-run-per-ticket rule: the first
    /// row names the ticket the session audits, and a `done` row means that
    /// ticket's verdict is already recorded.
    pub fn session_runs(&self, session_id: &str, kind: &str) -> Result<Vec<Run>, RunStoreError> {
        let sql = "SELECT
                id, ticket, lane, kind, status, session_id, worktree, branch, pid, transcript,
                started_at, heartbeat_at, ended_at, exit_code, num_turns, cost_usd,
                blocker, pr_url, model_usage, log_path, findings_count, scope, tmux_session,
                CAST((julianday('now') - julianday(started_at)) * 86400 AS INTEGER) AS age_secs,
                mem_current_bytes, mem_peak_bytes, agent, repo, repo_root
             FROM runs
             WHERE session_id = ?1 AND kind = ?2
             ORDER BY started_at ASC, id ASC";

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![session_id, kind], Self::row_to_run)?;
        rows.collect::<rusqlite::Result<Vec<Run>>>()
            .map_err(RunStoreError::from)
    }

    /// Like [`RunStore::latest_run_for_ticket`], restricted to runs whose
    /// `kind` column equals `kind` when `Some`; `None` matches every kind
    /// (identical to [`RunStore::latest_run_for_ticket`]).
    pub fn latest_run_for_ticket_kind(
        &self,
        scope: Option<&str>,
        ticket: &str,
        kind: Option<&str>,
    ) -> Result<Option<Run>, RunStoreError> {
        let sql = "SELECT
                id, ticket, lane, kind, status, session_id, worktree, branch, pid, transcript,
                started_at, heartbeat_at, ended_at, exit_code, num_turns, cost_usd,
                blocker, pr_url, model_usage, log_path, findings_count, scope, tmux_session,
                CAST((julianday('now') - julianday(started_at)) * 86400 AS INTEGER) AS age_secs,
                mem_current_bytes, mem_peak_bytes, agent, repo, repo_root
             FROM runs
             WHERE ticket = ?1 AND (?2 IS NULL OR kind = ?2)
                AND (?3 IS NULL OR scope = ?3)
             ORDER BY started_at DESC, id DESC
             LIMIT 1";

        self.conn
            .query_row(sql, params![ticket, kind, scope], Self::row_to_run)
            .optional()
            .map_err(RunStoreError::from)
    }

    /// Returns the latest **finished** run for `ticket` with kind `kind`
    /// (status anything other than `queued`/`running`), by `started_at`
    /// breaking ties by `id`, both descending — or `None` if there is no
    /// such run.
    ///
    /// Used to find a ticket's most recent completed audit/create session
    /// once one is running concurrently (see `docs/plans/session-usage.md`'s
    /// "reap hazard" and "`tm runs show` resolves the latest run of any
    /// kind" ground truth): a still-running run of the same kind must not
    /// shadow the last *completed* one.
    pub fn latest_finished_run_for_ticket_kind(
        &self,
        scope: Option<&str>,
        ticket: &str,
        kind: &str,
    ) -> Result<Option<Run>, RunStoreError> {
        let sql = "SELECT
                id, ticket, lane, kind, status, session_id, worktree, branch, pid, transcript,
                started_at, heartbeat_at, ended_at, exit_code, num_turns, cost_usd,
                blocker, pr_url, model_usage, log_path, findings_count, scope, tmux_session,
                CAST((julianday('now') - julianday(started_at)) * 86400 AS INTEGER) AS age_secs,
                mem_current_bytes, mem_peak_bytes, agent, repo, repo_root
             FROM runs
             WHERE ticket = ?1 AND kind = ?2 AND status NOT IN ('running', 'queued')
                AND (?3 IS NULL OR scope = ?3)
             ORDER BY started_at DESC, id DESC
             LIMIT 1";

        self.conn
            .query_row(sql, params![ticket, kind, scope], Self::row_to_run)
            .optional()
            .map_err(RunStoreError::from)
    }

    /// Every recorded run, across every scope and kind, newest first (by
    /// `started_at`, breaking ties by `id`, both descending).
    ///
    /// Exists for the kill-safety classifier (GitHub issue #26), which maps
    /// an arbitrary tmux session name onto whatever runs it may host — it
    /// cannot pre-filter by ticket or scope because the session name is the
    /// input, not the row key.
    pub fn all_runs(&self) -> Result<Vec<Run>, RunStoreError> {
        let sql = "SELECT
                id, ticket, lane, kind, status, session_id, worktree, branch, pid, transcript,
                started_at, heartbeat_at, ended_at, exit_code, num_turns, cost_usd,
                blocker, pr_url, model_usage, log_path, findings_count, scope, tmux_session,
                CAST((julianday('now') - julianday(started_at)) * 86400 AS INTEGER) AS age_secs,
                mem_current_bytes, mem_peak_bytes, agent, repo, repo_root
             FROM runs
             ORDER BY started_at DESC, id DESC";

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], Self::row_to_run)?;
        rows.collect::<rusqlite::Result<Vec<Run>>>()
            .map_err(RunStoreError::from)
    }

    /// Every ticket scope with a live run (no `ended_at`) or a run that
    /// ended within the last `within_days` days, newest activity first,
    /// with the tickets and worktrees of exactly those runs (each newest
    /// first, deduplicated).
    ///
    /// This is the cross-project overview's poll set (ADR-0009 decision
    /// 3): a repo the operator stopped working in drops out on its own.
    /// The tickets are the keys whose tracker status the poller fetches;
    /// the worktrees let it resolve the repo root while `runs.repo_root`
    /// is not yet recorded. [`LEGACY_UNSCOPED`] rows are skipped, since they
    /// can't name a repo.
    pub fn recent_scope_activity(
        &self,
        within_days: u32,
    ) -> Result<Vec<ScopeActivity>, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT scope, ticket, worktree FROM runs
             WHERE scope NOT IN ('', ?2)
               AND (ended_at IS NULL OR julianday('now') - julianday(ended_at) <= ?1)
             ORDER BY started_at DESC, id DESC",
        )?;
        let rows = stmt
            .query_map(params![within_days, LEGACY_UNSCOPED], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut activity: Vec<ScopeActivity> = Vec::new();
        for (scope, ticket, worktree) in rows {
            let index = match activity.iter().position(|a| a.scope == scope) {
                Some(index) => index,
                None => {
                    activity.push(ScopeActivity {
                        scope,
                        tickets: Vec::new(),
                        worktrees: Vec::new(),
                    });
                    activity.len() - 1
                }
            };
            let entry = &mut activity[index];
            if !entry.tickets.contains(&ticket) {
                entry.tickets.push(ticket);
            }
            if !entry.worktrees.contains(&worktree) {
                entry.worktrees.push(worktree);
            }
        }
        Ok(activity)
    }

    /// Every recorded run, across every scope and kind, newest first (by
    /// `started_at`, breaking ties by `id`), projected for the
    /// cross-project overview's per-ticket join
    /// ([`overview::join_rows`], GitHub issue #82). Computes the same
    /// `awaiting_input`/`heartbeat_age_secs` [`RunStore::list_runs_filtered`]
    /// does, plus [`overview::OverviewRun::state_age_secs`].
    pub fn overview_runs(&self) -> Result<Vec<overview::OverviewRun>, RunStoreError> {
        self.query_overview_runs("", [])
    }

    /// [`RunStore::overview_runs`] limited to the tickets still in flight,
    /// for `tm overview`'s refresh (GitHub issue #291): every run of each
    /// `(scope, ticket)` that has a live run (`running`, `queued`,
    /// `hibernated`, as [`overview::is_live`]) or a run that ended, or
    /// started if it never ended, within `window_secs`. A ticket's older
    /// runs come along, so its row still sees its whole history (fix
    /// rounds, PR URL, the latest review watch). Runs of tickets idle
    /// longer than the window are never read, nor are their events.
    pub fn active_overview_runs(
        &self,
        window_secs: i64,
    ) -> Result<Vec<overview::OverviewRun>, RunStoreError> {
        self.query_overview_runs(
            "WHERE (r.scope, r.ticket) IN (
                SELECT a.scope, a.ticket FROM runs a
                WHERE a.status IN ('running', 'queued', 'hibernated')
                   OR (julianday('now') - julianday(COALESCE(a.ended_at, a.started_at))) * 86400
                        <= ?1
             )",
            params![window_secs],
        )
    }

    /// The query behind [`RunStore::overview_runs`] and
    /// [`RunStore::active_overview_runs`]: `filter` is a `WHERE` clause over
    /// `runs r` (or empty), and `params` binds its placeholders.
    fn query_overview_runs<P: rusqlite::Params>(
        &self,
        filter: &str,
        params: P,
    ) -> Result<Vec<overview::OverviewRun>, RunStoreError> {
        let select = "SELECT
                r.id, r.scope, r.ticket, r.kind, r.status, r.worktree, r.pr_url, r.repo_root,
                CASE WHEN r.ended_at IS NULL THEN
                    CAST((julianday('now') - julianday(COALESCE(r.heartbeat_at, r.started_at))) * 86400 AS INTEGER)
                ELSE NULL END AS heartbeat_age_secs,
                CAST((julianday('now') - julianday(COALESCE(r.ended_at, r.started_at))) * 86400 AS INTEGER)
                    AS since_end_or_start_secs,
                (SELECT e.kind FROM run_events e WHERE e.run_id = r.id ORDER BY e.at DESC, e.id DESC LIMIT 1)
                    AS last_event_kind,
                (SELECT CAST((julianday('now') - julianday(e.at)) * 86400 AS INTEGER)
                    FROM run_events e WHERE e.run_id = r.id ORDER BY e.at DESC, e.id DESC LIMIT 1)
                    AS last_event_age_secs,
                (SELECT e.detail FROM run_events e
                    WHERE e.run_id = r.id AND e.kind = 'auto_review_round'
                    ORDER BY e.at DESC, e.id DESC LIMIT 1)
                    AS auto_review_round,
                EXISTS (SELECT 1 FROM run_events e WHERE e.run_id = r.id AND e.kind = 'pr_closed')
                    AS pr_closed,
                (SELECT e.detail FROM run_events e
                    WHERE e.run_id = r.id AND e.kind = 'review_import'
                    ORDER BY e.at DESC, e.id DESC LIMIT 1)
                    AS review_import,
                r.session_id, r.tmux_session
             FROM runs r";
        let sql = format!("{select} {filter} ORDER BY r.started_at DESC, r.id DESC");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params, |row| {
            let status_str: String = row.get(4)?;
            // Same forward-compat fallback as list_runs_filtered.
            let status = RunStatus::parse(&status_str).unwrap_or(RunStatus::Interrupted);
            let last_event_kind: Option<String> = row.get(10)?;
            let awaiting_input = is_awaiting_input(status, last_event_kind.as_deref());
            let since_end_or_start: i64 = row.get(9)?;
            let last_event_age: Option<i64> = row.get(11)?;
            Ok(overview::OverviewRun {
                id: row.get(0)?,
                scope: row.get(1)?,
                ticket: row.get(2)?,
                kind: row.get(3)?,
                status,
                worktree: row.get(5)?,
                pr_url: row.get(6)?,
                repo_root: row.get(7)?,
                heartbeat_age_secs: row.get(8)?,
                auto_review_round: row.get(12)?,
                pr_closed: row.get(13)?,
                review_import: row.get(14)?,
                session_id: row.get(15)?,
                tmux_session: row.get(16)?,
                awaiting_reply: false,
                awaiting_input,
                state_age_secs: match last_event_age {
                    Some(age) if awaiting_input => age,
                    _ => since_end_or_start,
                },
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(RunStoreError::from)
    }

    /// Returns the run with id `run_id`, or `None` if no such row exists.
    ///
    /// Used by `tm runs watch`'s detail window, which navigates by row id
    /// rather than ticket key (unlike [`RunStore::latest_run_for_ticket`],
    /// multiple runs can share a ticket key).
    pub fn run_by_id(&self, run_id: i64) -> Result<Option<Run>, RunStoreError> {
        let sql = "SELECT
                id, ticket, lane, kind, status, session_id, worktree, branch, pid, transcript,
                started_at, heartbeat_at, ended_at, exit_code, num_turns, cost_usd,
                blocker, pr_url, model_usage, log_path, findings_count, scope, tmux_session,
                CAST((julianday('now') - julianday(started_at)) * 86400 AS INTEGER) AS age_secs,
                mem_current_bytes, mem_peak_bytes, agent, repo, repo_root
             FROM runs
             WHERE id = ?1";

        self.conn
            .query_row(sql, params![run_id], Self::row_to_run)
            .optional()
            .map_err(RunStoreError::from)
    }

    /// Maps one row of the `id, ticket, lane, kind, status, session_id,
    /// worktree, branch, pid, transcript, started_at, heartbeat_at,
    /// ended_at, exit_code, num_turns, cost_usd, blocker, pr_url,
    /// model_usage, log_path, findings_count, scope, tmux_session, age_secs,
    /// mem_current_bytes, mem_peak_bytes, agent, repo, repo_root` projection (shared
    /// by [`RunStore::run_by_id`], [`RunStore::latest_run_for_ticket_kind`],
    /// and [`RunStore::latest_finished_run_for_ticket_kind`]) to a [`Run`].
    fn row_to_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
        let status_str: String = row.get(4)?;
        // Same forward-compat reasoning as list_runs_filtered: an
        // unrecognized status string is ambiguous, not a known failure.
        let status = RunStatus::parse(&status_str).unwrap_or(RunStatus::Interrupted);
        Ok(Run {
            id: row.get(0)?,
            ticket: row.get(1)?,
            lane: row.get(2)?,
            kind: row.get(3)?,
            status,
            session_id: row.get(5)?,
            worktree: row.get(6)?,
            branch: row.get(7)?,
            pid: row.get(8)?,
            transcript: row.get(9)?,
            started_at: row.get(10)?,
            heartbeat_at: row.get(11)?,
            ended_at: row.get(12)?,
            exit_code: row.get(13)?,
            num_turns: row.get(14)?,
            cost_usd: row.get(15)?,
            blocker: row.get(16)?,
            pr_url: row.get(17)?,
            model_usage: row.get(18)?,
            log_path: row.get(19)?,
            findings_count: row.get(20)?,
            scope: row.get(21)?,
            tmux_session: row.get(22)?,
            age_secs: row.get(23)?,
            mem_current_bytes: row.get(24)?,
            mem_peak_bytes: row.get(25)?,
            agent: row.get(26)?,
            repo: row.get(27)?,
            repo_root: row.get(28)?,
        })
    }

    /// Returns all events for `run_id`, oldest first.
    pub fn events_for_run(&self, run_id: i64) -> Result<Vec<RunEvent>, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, at, kind, detail FROM run_events
             WHERE run_id = ?1
             ORDER BY at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![run_id], |row| {
            Ok(RunEvent {
                id: row.get(0)?,
                at: row.get(1)?,
                kind: row.get(2)?,
                detail: row.get(3)?,
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Records an audit verdict for `ticket_key`, with `audited_at` set to
    /// the database's current time (see [`NOW_SQL`]).
    ///
    /// Keeps full history rather than upserting: every call inserts a new
    /// row, so [`RunStore::latest_audit_for_ticket`] can report the most
    /// recent verdict while earlier ones remain queryable directly against
    /// the `ticket_audits` table.
    ///
    /// Refuses an empty `scope` with [`RunStoreError::EmptyScope`].
    pub fn record_audit(
        &self,
        scope: &str,
        ticket_key: &str,
        verdict: &str,
        notes: Option<&str>,
    ) -> Result<(), RunStoreError> {
        require_scope(scope)?;
        self.conn.execute(
            &format!(
                "INSERT INTO ticket_audits (ticket_key, scope, verdict, notes, audited_at)
                 VALUES (?1, ?2, ?3, ?4, {NOW_SQL})"
            ),
            params![ticket_key, scope, verdict, notes],
        )?;
        Ok(())
    }

    /// Returns the most recently recorded audit for `ticket_key` (newest by
    /// `audited_at`, which is lexicographically sortable, breaking ties by
    /// `id`), or `None` if it has never been audited. `scope` filters like
    /// [`RunStore::latest_run_for_ticket`]: a verdict recorded in one repo
    /// must never surface on another repo's board (GitHub issue #10).
    pub fn latest_audit_for_ticket(
        &self,
        scope: Option<&str>,
        ticket_key: &str,
    ) -> Result<Option<TicketAudit>, RunStoreError> {
        self.conn
            .query_row(
                "SELECT ticket_key, verdict, notes, audited_at
                 FROM ticket_audits
                 WHERE ticket_key = ?1 AND (?2 IS NULL OR scope = ?2)
                 ORDER BY audited_at DESC, id DESC
                 LIMIT 1",
                params![ticket_key, scope],
                |row| {
                    Ok(TicketAudit {
                        ticket_key: row.get(0)?,
                        verdict: row.get(1)?,
                        notes: row.get(2)?,
                        audited_at: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(RunStoreError::from)
    }

    /// Records one archived window of a ticket session (GitHub issue #78),
    /// with `captured_at` set to the database's current time. Returns the
    /// new row id. Append-only: re-archiving a session adds rows.
    ///
    /// Refuses an empty `scope` with [`RunStoreError::EmptyScope`].
    pub fn record_session_archive(
        &self,
        archive: &NewSessionArchive,
    ) -> Result<i64, RunStoreError> {
        require_scope(&archive.scope)?;
        self.conn.execute(
            &format!(
                "INSERT INTO session_archives (scope, ticket, session, window, path, captured_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, {NOW_SQL})"
            ),
            params![
                archive.scope,
                archive.ticket,
                archive.session,
                archive.window,
                archive.path
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Every archived window recorded for `ticket`, oldest first. `scope`
    /// filters like [`RunStore::latest_run_for_ticket`]: `None` sees every
    /// scope, `Some` sees only that scope.
    pub fn session_archives_for_ticket(
        &self,
        scope: Option<&str>,
        ticket: &str,
    ) -> Result<Vec<SessionArchive>, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, scope, ticket, session, window, path, captured_at
             FROM session_archives
             WHERE ticket = ?1 AND (?2 IS NULL OR scope = ?2)
             ORDER BY captured_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![ticket, scope], |row| {
            Ok(SessionArchive {
                id: row.get(0)?,
                scope: row.get(1)?,
                ticket: row.get(2)?,
                session: row.get(3)?,
                window: row.get(4)?,
                path: row.get(5)?,
                captured_at: row.get(6)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(RunStoreError::from)
    }

    /// Records a shipped-ticket retro verdict for `ticket_key`, with
    /// `recorded_at` set to the database's current time (see [`NOW_SQL`]).
    ///
    /// Keeps full history rather than upserting, same choice as
    /// [`RunStore::record_audit`]: a ticket may be re-recorded (marked clean,
    /// then later found defective once a bug surfaces), and every call
    /// inserts a new row so [`RunStore::latest_retro_for_ticket`] can report
    /// the current verdict while earlier ones remain queryable directly
    /// against the `ticket_retros` table.
    ///
    /// Enforces, in this one place so every caller (CLI or otherwise) gets
    /// the same guarantee, the pairing between `verdict` and `severity`:
    /// [`RetroVerdict::Defect`] requires `Some` severity
    /// ([`RunStoreError::RetroSeverityRequired`] otherwise) and
    /// [`RetroVerdict::Clean`] rejects any severity
    /// ([`RunStoreError::RetroSeverityNotAllowedForClean`]) rather than
    /// silently dropping it -- a caller that thought it was recording a
    /// severity should be told it didn't, not have it vanish.
    ///
    /// Refuses an empty `scope` with [`RunStoreError::EmptyScope`].
    pub fn record_retro(
        &self,
        scope: &str,
        ticket_key: &str,
        verdict: RetroVerdict,
        severity: Option<RetroSeverity>,
        notes: Option<&str>,
    ) -> Result<(), RunStoreError> {
        require_scope(scope)?;
        match (verdict, severity) {
            (RetroVerdict::Defect, None) => return Err(RunStoreError::RetroSeverityRequired),
            (RetroVerdict::Clean, Some(_)) => {
                return Err(RunStoreError::RetroSeverityNotAllowedForClean);
            }
            _ => {}
        }

        self.conn.execute(
            &format!(
                "INSERT INTO ticket_retros (ticket_key, scope, verdict, severity, notes, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, {NOW_SQL})"
            ),
            params![
                ticket_key,
                scope,
                verdict.as_str(),
                severity.map(RetroSeverity::as_str),
                notes
            ],
        )?;
        Ok(())
    }

    /// Returns the most recently recorded retro for `ticket_key` (newest by
    /// `recorded_at`, which is lexicographically sortable, breaking ties by
    /// `id`), or `None` if no retro has ever been recorded for it.
    ///
    /// A row whose stored `verdict`/`severity` string doesn't parse (written
    /// by a newer binary sharing the same DB) is skipped in favor of the
    /// next most recent row that does, the same forward-compat stance
    /// [`RunStore::list_runs_filtered`] takes for an unrecognized `status`.
    pub fn latest_retro_for_ticket(
        &self,
        scope: Option<&str>,
        ticket_key: &str,
    ) -> Result<Option<TicketRetro>, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT ticket_key, verdict, severity, notes, recorded_at
             FROM ticket_retros
             WHERE ticket_key = ?1 AND (?2 IS NULL OR scope = ?2)
             ORDER BY recorded_at DESC, id DESC",
        )?;
        let mut rows = stmt.query(params![ticket_key, scope])?;
        while let Some(row) = rows.next()? {
            if let Some(retro) = parse_ticket_retro_row(row)? {
                return Ok(Some(retro));
            }
        }
        Ok(None)
    }

    /// Batch form of [`RunStore::latest_retro_for_ticket`]: returns the
    /// current verdict for each key in `ticket_keys` that has one recorded,
    /// keyed by ticket key. Keys with no recorded retro are simply absent
    /// from the result rather than mapped to `None`.
    ///
    /// Exists so a caller filtering a Jira result list (the board screen's
    /// use case) can do it in one query instead of one
    /// [`RunStore::latest_retro_for_ticket`] call per ticket. Returns an
    /// empty map without touching the database when `ticket_keys` is empty.
    pub fn retro_verdicts_for_tickets(
        &self,
        scope: Option<&str>,
        ticket_keys: &[String],
    ) -> Result<std::collections::HashMap<String, TicketRetro>, RunStoreError> {
        if ticket_keys.is_empty() {
            return Ok(std::collections::HashMap::new());
        }

        let placeholders = (1..=ticket_keys.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let scope_param = ticket_keys.len() + 1;
        let sql = format!(
            "SELECT ticket_key, verdict, severity, notes, recorded_at
             FROM ticket_retros
             WHERE ticket_key IN ({placeholders})
                AND (?{scope_param} IS NULL OR scope = ?{scope_param})
             ORDER BY ticket_key, recorded_at DESC, id DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let params = rusqlite::params_from_iter(
            ticket_keys
                .iter()
                .map(|key| Some(key.as_str()))
                .chain(std::iter::once(scope)),
        );
        let mut rows = stmt.query(params)?;

        let mut by_ticket = std::collections::HashMap::new();
        while let Some(row) = rows.next()? {
            if let Some(retro) = parse_ticket_retro_row(row)? {
                // Rows arrive ordered newest-first per ticket, so the first
                // one seen for a given key is its current verdict; later
                // rows for the same key are older history and are skipped.
                by_ticket.entry(retro.ticket_key.clone()).or_insert(retro);
            }
        }
        Ok(by_ticket)
    }

    /// Sets (inserting or overwriting) `ticket_key`'s rank *within `scope`*
    /// in the local `ticket_rank` table. Unlike [`RunStore::record_audit`]/
    /// [`RunStore::record_retro`], this upserts rather than appending
    /// history: rank is a single current position, not an event log.
    ///
    /// The primary key is `(scope, ticket_key)`, so ranking `GH-3` in one
    /// repo can never overwrite another repo's rank for *its* `GH-3` — the
    /// data-corrupting case of GitHub issue #10.
    ///
    /// See the module doc comment for why this table exists and is
    /// authoritative rather than a mirror.
    ///
    /// Refuses an empty `scope` with [`RunStoreError::EmptyScope`].
    pub fn set_ticket_rank(
        &self,
        scope: &str,
        ticket_key: &str,
        rank: f64,
    ) -> Result<(), RunStoreError> {
        require_scope(scope)?;
        self.conn.execute(
            "INSERT INTO ticket_rank (scope, ticket_key, rank) VALUES (?1, ?2, ?3)
             ON CONFLICT(scope, ticket_key) DO UPDATE SET rank = excluded.rank",
            params![scope, ticket_key, rank],
        )?;
        Ok(())
    }

    /// Returns `ticket_key`'s current rank within `scope`, or `None` if it
    /// has never been ranked there.
    pub fn ticket_rank(&self, scope: &str, ticket_key: &str) -> Result<Option<f64>, RunStoreError> {
        self.conn
            .query_row(
                "SELECT rank FROM ticket_rank WHERE ticket_key = ?1 AND scope = ?2",
                params![ticket_key, scope],
                |row| row.get(0),
            )
            .optional()
            .map_err(RunStoreError::from)
    }

    /// Returns every ranked ticket's `(ticket_key, rank)` pair within
    /// `scope`, ordered ascending by rank. Tickets with no recorded
    /// rank are simply absent — callers (`GithubProvider::search`'s
    /// `Ranked`/`ReadyCandidates` handling) sort those to the end by issue
    /// number themselves, per the design doc.
    pub fn all_ticket_ranks(&self, scope: &str) -> Result<Vec<(String, f64)>, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT ticket_key, rank FROM ticket_rank WHERE scope = ?1 ORDER BY rank ASC",
        )?;
        let rows = stmt.query_map(params![scope], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<(String, f64)>>>()
            .map_err(RunStoreError::from)
    }

    /// Sets (inserting or overwriting) `agent`'s exhausted-until timestamp
    /// (unix seconds) in the `agent_windows` table, so a subsequent run
    /// knows to skip `agent` until its usage-limit window is expected to
    /// reopen. GitHub issue #54; see the module doc comment's
    /// "agent_windows" migration entry.
    ///
    /// Upserts rather than appending history, exactly like
    /// [`RunStore::set_ticket_rank`]: an agent has a single current window,
    /// not an event log.
    pub fn set_agent_exhausted_until(&self, agent: &str, until: i64) -> Result<(), RunStoreError> {
        self.conn.execute(
            "INSERT INTO agent_windows (agent, exhausted_until) VALUES (?1, ?2)
             ON CONFLICT(agent) DO UPDATE SET exhausted_until = excluded.exhausted_until",
            params![agent, until],
        )?;
        Ok(())
    }

    /// Returns `agent`'s recorded exhausted-until timestamp (unix seconds),
    /// or `None` if it has never been recorded (or has been cleared by
    /// [`RunStore::clear_agent_window`]).
    pub fn agent_exhausted_until(&self, agent: &str) -> Result<Option<i64>, RunStoreError> {
        self.conn
            .query_row(
                "SELECT exhausted_until FROM agent_windows WHERE agent = ?1",
                params![agent],
                |row| row.get(0),
            )
            .optional()
            .map_err(RunStoreError::from)
    }

    /// Clears `agent`'s recorded window, if any. Called on a successful
    /// (zero-exit, non-failed) outcome so stale exhausted state self-heals
    /// rather than sticking around after the agent's window has actually
    /// reopened.
    pub fn clear_agent_window(&self, agent: &str) -> Result<(), RunStoreError> {
        self.conn
            .execute("DELETE FROM agent_windows WHERE agent = ?1", params![agent])?;
        Ok(())
    }

    /// Upserts one `usage_snapshots` row, but only when `row.observed_at` is
    /// strictly newer than the stored row for the same agent and window.
    /// Concurrent runs finish out of order, so the last writer may hold the
    /// older observation. Returns whether the row was written.
    pub fn upsert_usage_snapshot(&self, row: &UsageSnapshotRow) -> Result<bool, RunStoreError> {
        let changed = self.conn.execute(
            "INSERT INTO usage_snapshots
                (agent, window, utilization, resets_at, observed_at, source, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(agent, window) DO UPDATE SET
                utilization = excluded.utilization,
                resets_at = excluded.resets_at,
                observed_at = excluded.observed_at,
                source = excluded.source,
                status = excluded.status
             WHERE excluded.observed_at > usage_snapshots.observed_at",
            params![
                row.agent,
                row.window,
                row.utilization,
                row.resets_at,
                row.observed_at,
                row.source,
                row.status,
            ],
        )?;
        Ok(changed > 0)
    }

    /// Returns `agent`'s stored usage snapshots, one per window, ordered by
    /// window name.
    pub fn usage_snapshots(&self, agent: &str) -> Result<Vec<UsageSnapshotRow>, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT agent, window, utilization, resets_at, observed_at, source, status
             FROM usage_snapshots WHERE agent = ?1 ORDER BY window",
        )?;
        let rows = stmt.query_map(params![agent], usage_snapshot_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(RunStoreError::from)
    }

    /// Returns every agent's stored usage snapshots, ordered by agent then
    /// window name, for `tm usage`.
    pub fn all_usage_snapshots(&self) -> Result<Vec<UsageSnapshotRow>, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT agent, window, utilization, resets_at, observed_at, source, status
             FROM usage_snapshots ORDER BY agent, window",
        )?;
        let rows = stmt.query_map([], usage_snapshot_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(RunStoreError::from)
    }

    /// Claims the right to probe `agent`'s usage at `now` (unix seconds).
    /// Returns `true` when no claim exists for `agent` or the last one is at
    /// least `min_gap_secs` old, recording `now` as the new claim. One SQL
    /// statement, so of two processes racing for the same gap exactly one
    /// wins (GitHub issue #114).
    pub fn claim_usage_probe(
        &self,
        agent: &str,
        now: i64,
        min_gap_secs: i64,
    ) -> Result<bool, RunStoreError> {
        let changed = self.conn.execute(
            "INSERT INTO usage_probes (agent, claimed_at) VALUES (?1, ?2)
             ON CONFLICT(agent) DO UPDATE SET claimed_at = excluded.claimed_at
             WHERE excluded.claimed_at >= usage_probes.claimed_at + ?3",
            params![agent, now, min_gap_secs],
        )?;
        Ok(changed > 0)
    }

    /// Turns the autopilot dispatcher on or off for `scope` (GitHub issue
    /// #115). Upserts: a scope has one current flag. Keeps any `repo_dir`
    /// already recorded; see [`RunStore::set_autopilot_in`].
    pub fn set_autopilot(&self, scope: &str, enabled: bool) -> Result<(), RunStoreError> {
        self.set_autopilot_in(scope, enabled, None)
    }

    /// [`RunStore::set_autopilot`] that also records the scope's main
    /// checkout (GitHub issue #117), so `tm dispatch tick --all` can load
    /// its config from any directory. `None` keeps the recorded one.
    pub fn set_autopilot_in(
        &self,
        scope: &str,
        enabled: bool,
        repo_dir: Option<&str>,
    ) -> Result<(), RunStoreError> {
        self.conn.execute(
            &format!(
                "INSERT INTO autopilot (scope, enabled, updated_at, repo_dir)
                 VALUES (?1, ?2, {NOW_SQL}, ?3)
                 ON CONFLICT(scope) DO UPDATE SET
                    enabled = excluded.enabled,
                    updated_at = excluded.updated_at,
                    repo_dir = COALESCE(excluded.repo_dir, autopilot.repo_dir)"
            ),
            params![scope, enabled, repo_dir],
        )?;
        Ok(())
    }

    /// Records that a tick just ran for `scope` (GitHub issue #117). A
    /// scope with no `autopilot` row is left alone.
    pub fn stamp_autopilot_tick(&self, scope: &str) -> Result<(), RunStoreError> {
        self.conn.execute(
            &format!("UPDATE autopilot SET last_tick_at = {NOW_SQL} WHERE scope = ?1"),
            params![scope],
        )?;
        Ok(())
    }

    /// Every scope with an `autopilot` row, by scope name (GitHub issue
    /// #117).
    pub fn autopilot_scopes(&self) -> Result<Vec<AutopilotScope>, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT scope, enabled, repo_dir, updated_at, last_tick_at FROM autopilot
              ORDER BY scope",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(AutopilotScope {
                scope: row.get(0)?,
                enabled: row.get(1)?,
                repo_dir: row.get(2)?,
                updated_at: row.get(3)?,
                last_tick_at: row.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(RunStoreError::from)
    }

    /// Whether the autopilot dispatcher is on for `scope`. Off for a scope
    /// that was never set.
    pub fn autopilot_enabled(&self, scope: &str) -> Result<bool, RunStoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT enabled FROM autopilot WHERE scope = ?1",
                params![scope],
                |row| row.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// Sets or, with `None`, clears the epic whose tickets `scope`'s
    /// autopilot launches first (GitHub issue #237). Never changes the
    /// scope's on/off flag: a scope with no `autopilot` row gets one that
    /// is off.
    pub fn set_autopilot_epic(&self, scope: &str, epic: Option<&str>) -> Result<(), RunStoreError> {
        self.conn.execute(
            &format!(
                "INSERT INTO autopilot (scope, enabled, updated_at, priority_epic)
                 VALUES (?1, 0, {NOW_SQL}, ?2)
                 ON CONFLICT(scope) DO UPDATE SET priority_epic = excluded.priority_epic"
            ),
            params![scope, epic],
        )?;
        Ok(())
    }

    /// The epic `scope`'s autopilot launches first, or `None` when none is
    /// set (GitHub issue #237).
    pub fn autopilot_epic(&self, scope: &str) -> Result<Option<String>, RunStoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT priority_epic FROM autopilot WHERE scope = ?1",
                params![scope],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Appends one `dispatch_events` row for `scope` (GitHub issue #115).
    pub fn record_dispatch_event(
        &self,
        scope: &str,
        ticket: Option<&str>,
        kind: &str,
        detail: &str,
    ) -> Result<(), RunStoreError> {
        self.conn.execute(
            &format!(
                "INSERT INTO dispatch_events (scope, ticket, kind, detail, created_at)
                 VALUES (?1, ?2, ?3, ?4, {NOW_SQL})"
            ),
            params![scope, ticket, kind, detail],
        )?;
        Ok(())
    }

    /// The newest `limit` `dispatch_events` rows for `scope`, newest first.
    pub fn dispatch_events(
        &self,
        scope: &str,
        limit: usize,
    ) -> Result<Vec<DispatchEvent>, RunStoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {DISPATCH_EVENT_COLUMNS} FROM dispatch_events
                  WHERE scope = ?1 ORDER BY id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![scope, limit as i64], dispatch_event_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(RunStoreError::from)
    }

    /// The newest `dispatch_events` row of `kind` for `scope`, e.g. the
    /// last refusal `tm dispatch status` shows (GitHub issue #117).
    pub fn last_dispatch_event(
        &self,
        scope: &str,
        kind: &str,
    ) -> Result<Option<DispatchEvent>, RunStoreError> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {DISPATCH_EVENT_COLUMNS} FROM dispatch_events
                      WHERE scope = ?1 AND kind = ?2 ORDER BY id DESC LIMIT 1"
                ),
                params![scope, kind],
                dispatch_event_from_row,
            )
            .optional()?)
    }

    /// Appends one `refused` `dispatch_events` row for `scope` with its
    /// stable `reason` code (GitHub issue #121), which
    /// [`RunStore::refusal_streak`] groups by.
    pub fn record_dispatch_refusal(
        &self,
        scope: &str,
        ticket: Option<&str>,
        reason: &str,
        detail: &str,
    ) -> Result<(), RunStoreError> {
        self.conn.execute(
            &format!(
                "INSERT INTO dispatch_events (scope, ticket, kind, detail, reason, created_at)
                 VALUES (?1, ?2, 'refused', ?3, ?4, {NOW_SQL})"
            ),
            params![scope, ticket, detail, reason],
        )?;
        Ok(())
    }

    /// How many `launch` events `scope` recorded at or after `since` (unix
    /// seconds), for the daily launch cap (GitHub issue #121).
    pub fn dispatch_launches_since(&self, scope: &str, since: i64) -> Result<usize, RunStoreError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM dispatch_events
              WHERE scope = ?1 AND kind = 'launch'
                AND CAST(strftime('%s', created_at) AS INTEGER) >= ?2",
            params![scope, since],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    /// The streak of refusals `scope`'s newest dispatch event belongs to
    /// (GitHub issue #121): the refusals since the newest launch, or since
    /// the newest refusal with a different (or no) reason code. `None` when
    /// the newest event is not a coded refusal. A tick with nothing to
    /// launch writes an `idle` event (GitHub issue #263), which ends a
    /// streak: the dispatcher is no longer stuck on a refusal.
    pub fn refusal_streak(&self, scope: &str) -> Result<Option<RefusalStreak>, RunStoreError> {
        let Some(newest) = self.dispatch_events(scope, 1)?.into_iter().next() else {
            return Ok(None);
        };
        let Some(reason) = newest.reason.filter(|_| newest.kind == "refused") else {
            return Ok(None);
        };
        let (first_id, since_unix) = self.conn.query_row(
            "SELECT id, CAST(strftime('%s', created_at) AS INTEGER) FROM dispatch_events
              WHERE scope = ?1
                AND id > COALESCE((SELECT MAX(id) FROM dispatch_events
                                    WHERE scope = ?1
                                      AND (kind != 'refused' OR reason IS NOT ?2)), 0)
              ORDER BY id LIMIT 1",
            params![scope, reason],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(Some(RefusalStreak {
            reason,
            first_id,
            since_unix,
            detail: newest.detail,
        }))
    }

    /// Records that a notification for `scope`, `ticket` ('' for a
    /// scope-wide one) and `reason` went out for the transition `key`
    /// (GitHub issue #121). Returns `true` when `key` differs from the last
    /// one recorded, so the caller should send it, and `false` when this
    /// transition was already notified.
    pub fn claim_notification(
        &self,
        scope: &str,
        ticket: &str,
        reason: &str,
        key: &str,
    ) -> Result<bool, RunStoreError> {
        let changed = self.conn.execute(
            &format!(
                "INSERT INTO notifications (scope, ticket, reason, key, sent_at)
                 VALUES (?1, ?2, ?3, ?4, {NOW_SQL})
                 ON CONFLICT(scope, ticket, reason) DO UPDATE
                   SET key = excluded.key, sent_at = excluded.sent_at
                   WHERE notifications.key != excluded.key"
            ),
            params![scope, ticket, reason, key],
        )?;
        Ok(changed > 0)
    }

    /// Sums the input and output tokens recorded in `model_usage` across
    /// `agent`'s runs that started at or after `since` (unix seconds), for
    /// usage admission's token budget (GitHub issue #114). Cache reads and
    /// writes are left out. Runs with no recorded usage count as zero.
    pub fn agent_tokens_since(&self, agent: &str, since: i64) -> Result<u64, RunStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT model_usage FROM runs
              WHERE agent = ?1 AND model_usage IS NOT NULL
                AND started_at >= strftime('%Y-%m-%dT%H:%M:%fZ', ?2, 'unixepoch')",
        )?;
        let rows = stmt.query_map(params![agent, since], |row| row.get::<_, String>(0))?;
        let mut total = 0u64;
        for json in rows {
            if let Some(map) = parse_model_usage(&json?) {
                total += map
                    .values()
                    .map(|usage| usage.input_tokens + usage.output_tokens)
                    .sum::<u64>();
            }
        }
        Ok(total)
    }

    /// Returns cost aggregates grouped by retro verdict (clean / defect),
    /// restricted to `kind` when given (same filter as
    /// [`RunStore::list_runs_filtered`]), for `tm runs --by-retro`.
    ///
    /// Always returns exactly two rows, in a fixed order
    /// ([`RetroVerdict::Clean`], [`RetroVerdict::Defect`]), even when a
    /// bucket has no matching tickets -- same stable-shape rationale as
    /// [`RunStore::cost_by_findings_outcome`]. Buckets on each ticket's
    /// *current* verdict (see [`RunStore::latest_retro_for_ticket`]), then
    /// joins in every run recorded for that ticket (filtered by `kind`).
    ///
    /// A ticket with a recorded verdict but no matching run contributes to
    /// `ticket_count`/`tickets_without_run` but nothing to
    /// `run_count`/`total_cost_usd`/`avg_cost_usd` -- it is excluded from
    /// the cost aggregates entirely rather than counted as a $0 run, exactly
    /// as [`RunStore::cost_by_findings_outcome`]'s "not measured" bucket is
    /// never folded into "clean".
    pub fn cost_by_retro_verdict(
        &self,
        kind: Option<&str>,
    ) -> Result<Vec<RetroCostSummary>, RunStoreError> {
        // The latest-verdict subquery and the run join are both keyed per
        // (scope, ticket_key): two repos' same-numbered tickets are distinct
        // tickets, so one's verdict must not bucket the other's runs.
        let sql = "WITH latest_retro AS (
                SELECT t1.ticket_key AS ticket_key, t1.scope AS scope, t1.verdict AS verdict
                FROM ticket_retros t1
                WHERE t1.id = (
                    SELECT t2.id FROM ticket_retros t2
                    WHERE t2.ticket_key = t1.ticket_key AND t2.scope = t1.scope
                    ORDER BY t2.recorded_at DESC, t2.id DESC
                    LIMIT 1
                )
            )
            SELECT
                latest_retro.verdict AS verdict,
                COUNT(DISTINCT latest_retro.scope || ':' || latest_retro.ticket_key)
                    AS ticket_count,
                COUNT(DISTINCT CASE WHEN r.id IS NULL
                    THEN latest_retro.scope || ':' || latest_retro.ticket_key END)
                    AS tickets_without_run,
                COUNT(r.id) AS run_count,
                SUM(r.cost_usd) AS total_cost_usd,
                AVG(r.cost_usd) AS avg_cost_usd
             FROM latest_retro
             LEFT JOIN runs r
                ON r.ticket = latest_retro.ticket_key
                AND r.scope = latest_retro.scope
                AND (?1 IS NULL OR r.kind = ?1)
             GROUP BY latest_retro.verdict";

        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query(params![kind])?;
        let mut by_verdict = std::collections::HashMap::new();
        while let Some(row) = rows.next()? {
            let verdict_str: String = row.get(0)?;
            let Some(verdict) = RetroVerdict::parse(&verdict_str) else {
                continue;
            };
            by_verdict.insert(
                verdict,
                RetroCostSummary {
                    verdict,
                    ticket_count: row.get(1)?,
                    tickets_without_run: row.get(2)?,
                    run_count: row.get(3)?,
                    total_cost_usd: row.get(4)?,
                    avg_cost_usd: row.get(5)?,
                },
            );
        }

        Ok([RetroVerdict::Clean, RetroVerdict::Defect]
            .into_iter()
            .map(|verdict| {
                by_verdict.remove(&verdict).unwrap_or(RetroCostSummary {
                    verdict,
                    ticket_count: 0,
                    tickets_without_run: 0,
                    run_count: 0,
                    total_cost_usd: None,
                    avg_cost_usd: None,
                })
            })
            .collect())
    }
}

/// Maps a `usage_snapshots` row selected as `agent, window, utilization,
/// resets_at, observed_at, source, status` into a [`UsageSnapshotRow`].
fn usage_snapshot_from_row(row: &rusqlite::Row) -> Result<UsageSnapshotRow, rusqlite::Error> {
    Ok(UsageSnapshotRow {
        agent: row.get(0)?,
        window: row.get(1)?,
        utilization: row.get(2)?,
        resets_at: row.get(3)?,
        observed_at: row.get(4)?,
        source: row.get(5)?,
        status: row.get(6)?,
    })
}

/// Parses a `ticket_retros` row (`ticket_key, verdict, severity, notes,
/// recorded_at`) into a [`TicketRetro`], returning `Ok(None)` rather than an
/// error for a `verdict`/`severity` string this binary doesn't recognize --
/// see [`RunStore::latest_retro_for_ticket`]'s forward-compat note.
fn parse_ticket_retro_row(row: &rusqlite::Row) -> Result<Option<TicketRetro>, rusqlite::Error> {
    let ticket_key: String = row.get(0)?;
    let verdict_str: String = row.get(1)?;
    let severity_str: Option<String> = row.get(2)?;
    let notes: Option<String> = row.get(3)?;
    let recorded_at: String = row.get(4)?;

    let Some(verdict) = RetroVerdict::parse(&verdict_str) else {
        return Ok(None);
    };
    let severity = match severity_str {
        Some(s) => match RetroSeverity::parse(&s) {
            Some(sev) => Some(sev),
            None => return Ok(None),
        },
        None => None,
    };

    Ok(Some(TicketRetro {
        ticket_key,
        verdict,
        severity,
        notes,
        recorded_at,
    }))
}

/// Returns the default path for the run database: `$XDG_DATA_HOME/tskmstr/runs.db`
/// when `xdg_data_home` is set, otherwise `home/.local/share/tskmstr/runs.db`.
pub fn default_db_path(home: &Path, xdg_data_home: Option<&Path>) -> PathBuf {
    match xdg_data_home {
        Some(xdg) => xdg.join("tskmstr").join("runs.db"),
        None => home
            .join(".local")
            .join("share")
            .join("tskmstr")
            .join("runs.db"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::claude::ClaudeRunner;
    use regex::Regex;
    use tempfile::tempdir;

    fn open_store(dir: &Path) -> RunStore {
        RunStore::open(&dir.join("nested").join("runs.db")).expect("open should succeed")
    }

    #[test]
    fn run_status_interrupted_round_trips_through_as_str_and_parse() {
        assert_eq!(RunStatus::Interrupted.as_str(), "interrupted");
        assert_eq!(
            RunStatus::parse("interrupted"),
            Some(RunStatus::Interrupted)
        );
    }

    #[test]
    fn run_status_hibernated_round_trips_and_is_not_terminal() {
        assert_eq!(RunStatus::Hibernated.as_str(), "hibernated");
        assert_eq!(RunStatus::parse("hibernated"), Some(RunStatus::Hibernated));
        assert!(!RunStatus::Hibernated.is_terminal());
    }

    #[test]
    fn run_status_is_terminal_matches_done_failed_interrupted_only() {
        assert!(RunStatus::Done.is_terminal());
        assert!(RunStatus::Failed.is_terminal());
        assert!(RunStatus::Interrupted.is_terminal());
        assert!(!RunStatus::Queued.is_terminal());
        assert!(!RunStatus::Running.is_terminal());
        assert!(!RunStatus::Blocked.is_terminal());
        assert!(!RunStatus::Review.is_terminal());
    }

    #[test]
    fn open_creates_file_and_parent_dirs() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("nested").join("deep").join("runs.db");
        assert!(!db_path.exists());

        RunStore::open(&db_path).expect("open should succeed");

        assert!(db_path.exists());
    }

    #[test]
    fn open_sets_expected_pragmas() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let journal_mode: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode, "wal");

        let busy_timeout: i64 = store
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 5000);

        let foreign_keys: i64 = store
            .conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(foreign_keys, 1);
    }

    #[test]
    fn reopen_of_existing_db_is_idempotent() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");

        {
            let store = RunStore::open(&db_path).unwrap();
            let version: i64 = store
                .conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(version, MIGRATIONS.len() as i64);
        }

        let store = RunStore::open(&db_path).expect("reopen should succeed");
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
    }

    #[test]
    fn open_migrates_a_fresh_db_to_user_version_22() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 22);
    }

    /// Builds a database at schema version 8 (the last pre-scope version)
    /// and seeds it with one row per ticket-keyed table, so migration tests
    /// can assert what [`RunStore::open`]'s migration to 9 does to
    /// pre-existing data.
    fn seed_version_8_db(db_path: &Path) {
        let conn = Connection::open(db_path).unwrap();
        for migration in &MIGRATIONS[..8] {
            conn.execute_batch(migration).unwrap();
        }
        conn.execute_batch("PRAGMA user_version = 8").unwrap();
        conn.execute_batch(
            "INSERT INTO runs (ticket, lane, status, worktree, started_at)
             VALUES ('GH-3', 'tskmstr', 'done', '/wt/gh-3', '2026-08-01T00:00:00.000Z');
             INSERT INTO ticket_audits (ticket_key, verdict, audited_at)
             VALUES ('GH-3', 'ready', '2026-08-01T00:00:00.000Z');
             INSERT INTO ticket_retros (ticket_key, verdict, recorded_at)
             VALUES ('GH-3', 'clean', '2026-08-01T00:00:00.000Z');
             INSERT INTO ticket_rank (ticket_key, rank) VALUES ('GH-3', 500.0);",
        )
        .unwrap();
    }

    #[test]
    fn pre_scope_rows_with_no_resolvable_scope_match_no_scope() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");
        seed_version_8_db(&db_path);

        let store = RunStore::open(&db_path).unwrap();

        // A pre-#10 `GH-3` row could belong to any GitHub-backend repo, so
        // it lands in the sentinel scope and no repo's lookup sees it
        // (GitHub issue #263).
        let scope = Some("github:jowi-dev/tskmstr");
        assert!(
            store
                .latest_run_for_ticket(scope, "GH-3")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .latest_audit_for_ticket(scope, "GH-3")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .latest_retro_for_ticket(scope, "GH-3")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .ticket_rank("github:jowi-dev/tskmstr", "GH-3")
                .unwrap(),
            None
        );
        let run = store
            .latest_run_for_ticket(None, "GH-3")
            .unwrap()
            .expect("the legacy run is kept, just unscoped");
        assert_eq!(run.scope, LEGACY_UNSCOPED);
    }

    /// Builds a database at schema version 20 (the last version that left
    /// empty-scope rows in place) and runs `seed` against it, so tests can
    /// assert what [`RunStore::open`]'s migration to 21 does to them.
    fn seed_version_20_db(db_path: &Path, seed: &str) {
        let conn = Connection::open(db_path).unwrap();
        for migration in &MIGRATIONS[..20] {
            conn.execute_batch(migration).unwrap();
        }
        conn.execute_batch("PRAGMA user_version = 20").unwrap();
        conn.execute_batch(seed).unwrap();
    }

    /// Every `(table, ticket, scope)` row in the ticket-keyed tables,
    /// sorted, for asserting a migration's outcome in one comparison.
    fn scoped_rows(store: &RunStore) -> Vec<(String, String, String)> {
        let mut stmt = store
            .conn
            .prepare(
                "SELECT 'runs', ticket, scope FROM runs
                 UNION ALL SELECT 'ticket_audits', ticket_key, scope FROM ticket_audits
                 UNION ALL SELECT 'ticket_retros', ticket_key, scope FROM ticket_retros
                 UNION ALL SELECT 'ticket_rank', ticket_key, scope FROM ticket_rank
                 UNION ALL SELECT 'session_archives', ticket, scope FROM session_archives
                 ORDER BY 1, 2, 3",
            )
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    fn row(table: &str, ticket: &str, scope: &str) -> (String, String, String) {
        (table.to_string(), ticket.to_string(), scope.to_string())
    }

    const AX: &str = "jira:https://x.atlassian.net:AX";

    #[test]
    fn migration_to_21_scopes_legacy_jira_rows_by_their_key_prefix() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");
        seed_version_20_db(
            &db_path,
            &format!(
                "INSERT INTO runs (ticket, lane, status, worktree, started_at, scope)
                 VALUES ('AX-1', 'ax', 'done', '/wt/ax-1', '2026-08-01T00:00:00.000Z', '{AX}'),
                        ('AX-2', 'ax', 'done', '/wt/ax-2', '2026-08-01T00:00:00.000Z', '');
                 INSERT INTO ticket_audits (ticket_key, verdict, audited_at, scope)
                 VALUES ('AX-2', 'ready', '2026-08-01T00:00:00.000Z', '');
                 INSERT INTO ticket_retros (ticket_key, verdict, recorded_at, scope)
                 VALUES ('AX-2', 'clean', '2026-08-01T00:00:00.000Z', '');
                 INSERT INTO ticket_rank (scope, ticket_key, rank) VALUES ('', 'AX-2', 1.0);
                 INSERT INTO session_archives (scope, ticket, session, window, path, captured_at)
                 VALUES ('', 'AX-2', 's', 'w', '/p', '2026-08-01T00:00:00.000Z');"
            ),
        );

        let store = RunStore::open(&db_path).unwrap();

        assert_eq!(
            scoped_rows(&store),
            vec![
                row("runs", "AX-1", AX),
                row("runs", "AX-2", AX),
                row("session_archives", "AX-2", AX),
                row("ticket_audits", "AX-2", AX),
                row("ticket_rank", "AX-2", AX),
                row("ticket_retros", "AX-2", AX),
            ]
        );
    }

    #[test]
    fn migration_to_21_scopes_a_legacy_run_by_its_repo_root() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");
        seed_version_20_db(
            &db_path,
            "INSERT INTO runs (ticket, lane, status, worktree, started_at, scope, repo_root)
             VALUES ('GH-1', 'a', 'done', '/wt/1', '2026-08-01T00:00:00.000Z', 'github:o/a', '/src/a'),
                    ('GH-3', 'a', 'done', '/wt/3', '2026-08-01T00:00:00.000Z', '', '/src/a'),
                    ('GH-4', 'b', 'done', '/wt/4', '2026-08-01T00:00:00.000Z', '', '/src/b');",
        );

        let store = RunStore::open(&db_path).unwrap();

        assert_eq!(
            scoped_rows(&store),
            vec![
                row("runs", "GH-1", "github:o/a"),
                row("runs", "GH-3", "github:o/a"),
                row("runs", "GH-4", LEGACY_UNSCOPED),
            ]
        );
    }

    #[test]
    fn migration_to_21_leaves_an_ambiguous_jira_prefix_unscoped() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");
        seed_version_20_db(
            &db_path,
            "INSERT INTO ticket_audits (ticket_key, verdict, audited_at, scope)
             VALUES ('AX-1', 'ready', '2026-08-01T00:00:00.000Z', 'jira:https://a:AX'),
                    ('AX-2', 'ready', '2026-08-01T00:00:00.000Z', 'jira:https://b:AX'),
                    ('AX-3', 'ready', '2026-08-01T00:00:00.000Z', '');",
        );

        let store = RunStore::open(&db_path).unwrap();

        assert_eq!(
            scoped_rows(&store),
            vec![
                row("ticket_audits", "AX-1", "jira:https://a:AX"),
                row("ticket_audits", "AX-2", "jira:https://b:AX"),
                row("ticket_audits", "AX-3", LEGACY_UNSCOPED),
            ]
        );
    }

    #[test]
    fn migration_to_21_leaves_already_scoped_rows_alone() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");
        seed_version_20_db(
            &db_path,
            &format!(
                "INSERT INTO runs (ticket, lane, status, worktree, started_at, scope)
                 VALUES ('GH-3', 'a', 'done', '/wt/3', '2026-08-01T00:00:00.000Z', 'legacy:unscoped'),
                        ('AX-9', 'a', 'done', '/wt/9', '2026-08-01T00:00:00.000Z', 'legacy:unscoped'),
                        ('AX-1', 'a', 'done', '/wt/1', '2026-08-01T00:00:00.000Z', '{AX}');"
            ),
        );

        let store = RunStore::open(&db_path).unwrap();

        assert_eq!(
            scoped_rows(&store),
            vec![
                row("runs", "AX-1", AX),
                row("runs", "AX-9", LEGACY_UNSCOPED),
                row("runs", "GH-3", LEGACY_UNSCOPED),
            ]
        );
    }

    #[test]
    fn migration_to_21_keeps_the_scoped_rank_when_a_legacy_one_clashes() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");
        seed_version_20_db(
            &db_path,
            &format!(
                "INSERT INTO ticket_rank (scope, ticket_key, rank)
                 VALUES ('{AX}', 'AX-1', 1.0), ('', 'AX-1', 2.0),
                        ('legacy:unscoped', 'GH-3', 3.0), ('', 'GH-3', 4.0);"
            ),
        );

        let store = RunStore::open(&db_path).unwrap();

        assert_eq!(store.ticket_rank(AX, "AX-1").unwrap(), Some(1.0));
        assert_eq!(
            scoped_rows(&store),
            vec![
                row("ticket_rank", "AX-1", AX),
                row("ticket_rank", "AX-1", LEGACY_UNSCOPED),
                row("ticket_rank", "GH-3", LEGACY_UNSCOPED),
            ]
        );
    }

    #[test]
    fn latest_run_for_ticket_scoped_ignores_other_scopes() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .start_run(&StartRun {
                scope: "github:jowi-dev/other".to_string(),
                ..start_params("GH-3")
            })
            .unwrap();

        assert!(
            store
                .latest_run_for_ticket(Some("github:jowi-dev/tskmstr"), "GH-3")
                .unwrap()
                .is_none(),
            "a run recorded under another repo's scope must not surface here"
        );
    }

    #[test]
    fn latest_run_for_ticket_scope_none_matches_every_scope() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .start_run(&StartRun {
                scope: "github:jowi-dev/other".to_string(),
                ..start_params("GH-3")
            })
            .unwrap();

        assert!(store.latest_run_for_ticket(None, "GH-3").unwrap().is_some());
    }

    #[test]
    fn runs_for_ticket_scoped_keeps_matching_rows_only() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ..start_params("GH-3")
            })
            .unwrap();
        store
            .start_run(&StartRun {
                scope: "github:jowi-dev/tskmstr".to_string(),
                ..start_params("GH-3")
            })
            .unwrap();
        store
            .start_run(&StartRun {
                scope: "github:jowi-dev/other".to_string(),
                ..start_params("GH-3")
            })
            .unwrap();

        let runs = store
            .runs_for_ticket(Some("github:jowi-dev/tskmstr"), "GH-3")
            .unwrap();
        assert_eq!(runs.len(), 1, "own scope only, never another scope");
    }

    #[test]
    fn rank_in_one_scope_leaves_same_key_in_another_scope_untouched() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_ticket_rank("github:jowi-dev/tskmstr", "GH-3", 100.0)
            .unwrap();
        store
            .set_ticket_rank("github:jowi-dev/other", "GH-3", 900.0)
            .unwrap();

        assert_eq!(
            store
                .ticket_rank("github:jowi-dev/tskmstr", "GH-3")
                .unwrap(),
            Some(100.0)
        );
        assert_eq!(
            store.ticket_rank("github:jowi-dev/other", "GH-3").unwrap(),
            Some(900.0)
        );
    }

    #[test]
    fn ticket_rank_ignores_a_legacy_rank() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");
        seed_version_8_db(&db_path); // legacy GH-3 @ 500.0
        let store = RunStore::open(&db_path).unwrap();

        assert_eq!(
            store.ticket_rank("github:jowi-dev/other", "GH-3").unwrap(),
            None
        );
        store
            .set_ticket_rank("github:jowi-dev/tskmstr", "GH-3", 250.0)
            .unwrap();
        assert_eq!(
            store
                .ticket_rank("github:jowi-dev/tskmstr", "GH-3")
                .unwrap(),
            Some(250.0)
        );
    }

    #[test]
    fn all_ticket_ranks_lists_only_the_scope_s_own_rows() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");
        seed_version_8_db(&db_path); // legacy GH-3 @ 500.0
        let store = RunStore::open(&db_path).unwrap();

        store
            .set_ticket_rank("github:jowi-dev/tskmstr", "GH-1", 100.0)
            .unwrap();
        store
            .set_ticket_rank("github:jowi-dev/other", "GH-2", 200.0)
            .unwrap();

        assert_eq!(
            store.all_ticket_ranks("github:jowi-dev/tskmstr").unwrap(),
            vec![("GH-1".to_string(), 100.0)]
        );
        assert_eq!(
            store.all_ticket_ranks("github:jowi-dev/other").unwrap(),
            vec![("GH-2".to_string(), 200.0)]
        );
    }

    #[test]
    fn audits_and_retros_are_scoped_to_their_repo() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_audit("github:jowi-dev/other", "GH-3", "ready", None)
            .unwrap();
        store
            .record_retro(
                "github:jowi-dev/other",
                "GH-3",
                RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();

        assert!(
            store
                .latest_audit_for_ticket(Some("github:jowi-dev/tskmstr"), "GH-3")
                .unwrap()
                .is_none(),
            "an audit recorded in another repo must not show on this board"
        );
        assert!(
            store
                .latest_retro_for_ticket(Some("github:jowi-dev/tskmstr"), "GH-3")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .retro_verdicts_for_tickets(Some("github:jowi-dev/tskmstr"), &["GH-3".to_string()])
                .unwrap()
                .is_empty()
        );

        // The recording repo itself sees them.
        assert!(
            store
                .latest_audit_for_ticket(Some("github:jowi-dev/other"), "GH-3")
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .latest_retro_for_ticket(Some("github:jowi-dev/other"), "GH-3")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn list_runs_filtered_reports_ended_age_only_for_ended_runs() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let live = store.start_run(&start_params("GH-1")).unwrap();
        let ended = store.start_run(&start_params("GH-2")).unwrap();
        store
            .finish_run(
                ended,
                &FinishRun {
                    status: RunStatus::Blocked,
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let runs = store.list_runs_filtered(None, None).unwrap();
        let age = |id| runs.iter().find(|r| r.id == id).unwrap().ended_age_secs;
        assert_eq!(age(live), None);
        assert!(age(ended).is_some_and(|secs| (0..5).contains(&secs)));
    }

    #[test]
    fn list_runs_filtered_scoped_hides_other_repos_runs() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .start_run(&StartRun {
                scope: "github:jowi-dev/other".to_string(),
                ..start_params("GH-3")
            })
            .unwrap();
        store
            .start_run(&StartRun {
                scope: "github:jowi-dev/tskmstr".to_string(),
                ..start_params("GH-4")
            })
            .unwrap();

        let runs = store
            .list_runs_filtered(Some("github:jowi-dev/tskmstr"), None)
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].ticket, "GH-4");

        let all = store.list_runs_filtered(None, None).unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn log_path_column_defaults_to_null_for_rows_inserted_without_it() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "review-watch".to_string(),
                worktree: "/irrelevant".to_string(),
                branch: None,
                pid: None,
                kind: "review-watch".to_string(),
                log_path: None,
            })
            .unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.log_path, None);
    }

    #[test]
    fn start_run_round_trips_log_path() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "review-watch".to_string(),
                worktree: "/irrelevant".to_string(),
                branch: None,
                pid: None,
                kind: "review-watch".to_string(),
                log_path: Some(
                    "/home/user/.local/state/tskmstr/review-watch/proj-1.log".to_string(),
                ),
            })
            .unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(
            run.log_path.as_deref(),
            Some("/home/user/.local/state/tskmstr/review-watch/proj-1.log")
        );
    }

    #[test]
    fn update_log_path_overwrites_the_recorded_log_path_and_leaves_other_columns_alone() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: Some("owner/backend-20260101".to_string()),
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        store
            .update_log_path(
                id,
                "/home/user/.local/state/tskmstr/work/backend-20260101.log",
            )
            .unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(
            run.log_path.as_deref(),
            Some("/home/user/.local/state/tskmstr/work/backend-20260101.log")
        );
        assert_eq!(run.branch.as_deref(), Some("owner/backend-20260101"));
    }

    #[test]
    fn update_log_path_unknown_id_returns_run_not_found() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store
            .update_log_path(999, "/irrelevant.log")
            .expect_err("expected RunNotFound");

        match err {
            RunStoreError::RunNotFound(id) => assert_eq!(id, 999),
            other => panic!("expected RunNotFound, got {other:?}"),
        }
    }

    #[test]
    fn kind_column_defaults_to_lane_for_rows_inserted_without_it() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        // Bypass start_run to insert a row the way a pre-migration-4 writer
        // would have (no `kind` column in its INSERT), proving the `ALTER
        // TABLE ... DEFAULT 'lane'` migration backfills existing-shaped rows
        // rather than only ever being satisfied by start_run's explicit
        // value.
        store
            .conn
            .execute(
                &format!(
                    "INSERT INTO runs (ticket, lane, status, worktree, started_at)
                     VALUES ('PROJ-1', 'backend', 'running', '/tmp/wt1', {NOW_SQL})"
                ),
                [],
            )
            .unwrap();

        let kind: String = store
            .conn
            .query_row("SELECT kind FROM runs WHERE ticket = 'PROJ-1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kind, "lane");
    }

    #[test]
    fn start_run_returns_incrementing_ids_and_round_trips() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id1 = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: Some("proj-1".to_string()),
                pid: Some(1234),
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let id2 = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-2".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt2".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        assert_eq!(id1, 1);
        assert_eq!(id2, 2);

        let (status, started_at): (String, String) = store
            .conn
            .query_row(
                "SELECT status, started_at FROM runs WHERE id = ?1",
                params![id1],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();

        assert_eq!(status, "running");
        assert!(!started_at.is_empty());
        let re = Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
        assert!(
            re.is_match(&started_at),
            "started_at {started_at:?} did not match expected format"
        );
    }

    #[test]
    fn start_run_round_trips_kind_for_lane_and_audit_runs() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let lane_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let audit_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-2".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt2".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();

        let lane_run = store.run_by_id(lane_id).unwrap().expect("expected a run");
        let audit_run = store.run_by_id(audit_id).unwrap().expect("expected a run");
        assert_eq!(lane_run.kind, "lane");
        assert_eq!(audit_run.kind, "audit");
    }

    #[test]
    fn finish_run_sets_status_ended_at_and_optionals() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    exit_code: Some(0),
                    session_id: Some("sess-abc".to_string()),
                    cost_usd: Some(1.23),
                    num_turns: Some(7),
                    blocker: None,
                    pr_url: Some("https://example.invalid/pr/1".to_string()),
                    transcript: Some("/tmp/transcript.log".to_string()),
                    model_usage: Some(r#"{"claude-fable-5":{"inputTokens":146}}"#.to_string()),
                    findings_count: None,
                },
            )
            .unwrap();

        type FinishedRunRow = (
            String,
            Option<String>,
            Option<i32>,
            Option<String>,
            Option<f64>,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<String>,
        );

        let (status, ended_at, exit_code, session_id, cost_usd, num_turns, pr_url, transcript, model_usage): FinishedRunRow = store
            .conn
            .query_row(
                "SELECT status, ended_at, exit_code, session_id, cost_usd, num_turns, pr_url, transcript, model_usage
                 FROM runs WHERE id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .unwrap();

        assert_eq!(status, "done");
        assert!(ended_at.is_some());
        assert_eq!(exit_code, Some(0));
        assert_eq!(session_id, Some("sess-abc".to_string()));
        assert_eq!(cost_usd, Some(1.23));
        assert_eq!(num_turns, Some(7));
        assert_eq!(pr_url, Some("https://example.invalid/pr/1".to_string()));
        assert_eq!(transcript, Some("/tmp/transcript.log".to_string()));
        assert_eq!(
            model_usage,
            Some(r#"{"claude-fable-5":{"inputTokens":146}}"#.to_string())
        );
    }

    #[test]
    fn finish_run_leaves_model_usage_untouched_when_none() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    model_usage: Some(r#"{"claude-fable-5":{"inputTokens":1}}"#.to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    model_usage: None,
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(
            run.model_usage,
            Some(r#"{"claude-fable-5":{"inputTokens":1}}"#.to_string())
        );
    }

    #[test]
    fn finish_run_records_findings_count_and_distinguishes_zero_from_unset() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "review-watch".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "review-watch".to_string(),
                log_path: None,
            })
            .unwrap();

        // Freshly started, never finished: findings_count is NULL ("not
        // measured"), not 0.
        let fresh = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(fresh.findings_count, None);

        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Review,
                    findings_count: Some(3),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.findings_count, Some(3));
    }

    #[test]
    fn finish_run_leaves_findings_count_untouched_when_none() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "review-watch".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "review-watch".to_string(),
                log_path: None,
            })
            .unwrap();

        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Review,
                    findings_count: Some(2),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        // A later finish_run call (e.g. `finish_run_from_supervisor`'s
        // re-finish path) that doesn't set findings_count must not clobber
        // the recorded value back to NULL.
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Review,
                    findings_count: None,
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.findings_count, Some(2));
    }

    #[test]
    fn finish_run_records_zero_findings_as_clean_not_null() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "review-watch".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "review-watch".to_string(),
                log_path: None,
            })
            .unwrap();

        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    findings_count: Some(0),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.findings_count, Some(0));
    }

    #[test]
    fn finish_run_from_supervisor_does_not_clobber_a_session_set_blocked_status() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Blocked,
                    blocker: Some("waiting on PROJ-0".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        store
            .finish_run_from_supervisor(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    exit_code: Some(0),
                    session_id: Some("sess-abc".to_string()),
                    cost_usd: Some(1.23),
                    num_turns: Some(7),
                    ..FinishRun::default()
                },
                false,
            )
            .unwrap();

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.status, RunStatus::Blocked);
        assert_eq!(run.blocker.as_deref(), Some("waiting on PROJ-0"));
        // Telemetry only the supervisor knows still gets recorded.
        assert_eq!(run.session_id.as_deref(), Some("sess-abc"));
        assert_eq!(run.cost_usd, Some(1.23));
        assert_eq!(run.num_turns, Some(7));
    }

    #[test]
    fn every_blocked_finish_without_blocker_text_records_the_pointer() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let blocked = FinishRun {
            status: RunStatus::Blocked,
            ..FinishRun::default()
        };
        let empty = FinishRun {
            blocker: Some("  ".to_string()),
            ..blocked.clone()
        };

        let plain = store.start_run(&start_params("PROJ-1")).unwrap();
        store.finish_run(plain, &blocked).unwrap();
        let blank = store.start_run(&start_params("PROJ-2")).unwrap();
        store.finish_run(blank, &empty).unwrap();
        let supervised = store.start_run(&start_params("PROJ-3")).unwrap();
        store
            .finish_run_from_supervisor(supervised, &blocked, false)
            .unwrap();
        let kept = store.start_run(&start_params("PROJ-4")).unwrap();
        store.finish_keeping_status(kept, &blocked).unwrap();
        let reopened = store.start_run(&start_params("PROJ-5")).unwrap();
        store
            .finish_run(
                reopened,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        store.reopen_run(reopened, RunStatus::Blocked).unwrap();

        for id in [plain, blank, supervised, kept, reopened] {
            let run = store.run_by_id(id).unwrap().expect("expected a run");
            assert_eq!(run.status, RunStatus::Blocked, "run {id}");
            assert_eq!(run.blocker.as_deref(), Some(NO_BLOCKER_TEXT), "run {id}");
        }
    }

    #[test]
    fn reopen_to_an_ended_status_stamps_ended_at() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let done = FinishRun {
            status: RunStatus::Done,
            ..FinishRun::default()
        };
        let blocked = store.start_run(&start_params("PROJ-1")).unwrap();
        store.finish_run(blocked, &done).unwrap();
        store.reopen_run(blocked, RunStatus::Blocked).unwrap();
        let queued = store.start_run(&start_params("PROJ-2")).unwrap();
        store.finish_run(queued, &done).unwrap();
        store.reopen_run(queued, RunStatus::Queued).unwrap();

        let blocked = store.run_by_id(blocked).unwrap().expect("expected a run");
        assert!(
            blocked.ended_at.is_some(),
            "a reopened blocked run has ended"
        );
        let queued = store.run_by_id(queued).unwrap().expect("expected a run");
        assert_eq!(queued.ended_at, None, "a reopened queued run has not ended");
    }

    #[test]
    fn blocked_finish_keeps_given_blocker_text() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Blocked,
                    blocker: Some("premise gone, see comment".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.blocker.as_deref(), Some("premise gone, see comment"));
    }

    #[test]
    fn non_blocked_finish_records_no_blocker() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Failed,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.blocker, None);
    }

    #[test]
    fn finish_run_from_supervisor_force_status_overwrites_a_session_set_status() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Blocked,
                    blocker: Some("waiting on PROJ-0".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        store
            .finish_run_from_supervisor(
                id,
                &FinishRun {
                    status: RunStatus::Failed,
                    exit_code: Some(1),
                    ..FinishRun::default()
                },
                true,
            )
            .unwrap();

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.status, RunStatus::Failed);
    }

    #[test]
    fn finish_run_from_supervisor_writes_status_on_a_still_running_row() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        store
            .finish_run_from_supervisor(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
                false,
            )
            .unwrap();

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.status, RunStatus::Done);
        assert!(run.ended_at.is_some());
    }

    #[test]
    fn finish_keeping_status_keeps_every_ended_status_and_finishes_the_rest() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let done = FinishRun {
            status: RunStatus::Done,
            session_id: Some("sess".to_string()),
            ..FinishRun::default()
        };
        for status in [
            RunStatus::Blocked,
            RunStatus::Review,
            RunStatus::Done,
            RunStatus::Failed,
            RunStatus::Interrupted,
        ] {
            assert!(status.has_ended(), "{status:?}");
            let id = store.start_run(&start_params("PROJ-1")).unwrap();
            store
                .conn
                .execute(
                    "UPDATE runs SET status = ?1 WHERE id = ?2",
                    params![status.as_str(), id],
                )
                .unwrap();

            assert_eq!(store.finish_keeping_status(id, &done).unwrap(), status);
            let run = store.run_by_id(id).unwrap().unwrap();
            assert_eq!(run.status, status);
            assert_eq!(run.session_id.as_deref(), Some("sess"));
            assert!(run.ended_at.is_some());
        }
        for status in [RunStatus::Queued, RunStatus::Running, RunStatus::Hibernated] {
            assert!(!status.has_ended(), "{status:?}");
        }
        let running = store.start_run(&start_params("PROJ-2")).unwrap();
        assert_eq!(
            store.finish_keeping_status(running, &done).unwrap(),
            RunStatus::Done
        );
        assert!(matches!(
            store.finish_keeping_status(999, &done),
            Err(RunStoreError::RunNotFound(999))
        ));
    }

    #[test]
    fn finish_run_from_supervisor_unknown_id_returns_run_not_found() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store
            .finish_run_from_supervisor(999, &FinishRun::default(), false)
            .unwrap_err();
        assert!(matches!(err, RunStoreError::RunNotFound(999)));
    }

    #[test]
    fn finish_run_unknown_id_returns_run_not_found() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store
            .finish_run(999, &FinishRun::default())
            .expect_err("expected RunNotFound");

        match err {
            RunStoreError::RunNotFound(id) => assert_eq!(id, 999),
            other => panic!("expected RunNotFound, got {other:?}"),
        }
    }

    /// Starts and finishes a run at `status`, returning its id.
    fn finished_run(store: &RunStore, status: RunStatus) -> i64 {
        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: Some(4242),
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        id
    }

    #[test]
    fn reopen_run_succeeds_from_each_terminal_status() {
        for status in [RunStatus::Done, RunStatus::Failed, RunStatus::Interrupted] {
            let dir = tempdir().unwrap();
            let store = open_store(dir.path());
            let id = finished_run(&store, status);

            let reopened = store.reopen_run(id, RunStatus::Queued).unwrap();

            assert_eq!(reopened.id, id);
            assert_eq!(reopened.ticket, "PROJ-1");
            assert_eq!(reopened.old_status, status);
            assert_eq!(reopened.new_status, RunStatus::Queued);

            let run = store.run_by_id(id).unwrap().unwrap();
            assert_eq!(run.status, RunStatus::Queued);
            assert_eq!(run.ended_at, None);
            assert_eq!(run.pid, None);
            assert_eq!(run.heartbeat_at, None);
        }
    }

    #[test]
    fn flag_for_review_moves_a_finished_run_to_review_and_keeps_it_ended() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = finished_run(&store, RunStatus::Done);
        let ended_at = store.run_by_id(id).unwrap().unwrap().ended_at;

        store.flag_for_review(id).unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Review);
        assert_eq!(run.ended_at, ended_at);
    }

    /// GitHub issue #150: flagging an interactive step whose agent is still
    /// in its window must leave the row where the idle sweep and admission
    /// see it, and apply when the agent exits.
    #[test]
    fn flag_for_review_defers_on_a_run_in_flight_until_it_finishes() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let running = store.start_run(&start_params("PROJ-1")).unwrap();
        let hibernated = store.start_run(&start_params("PROJ-2")).unwrap();
        store.hibernate_run(hibernated).unwrap();

        store.flag_for_review(running).unwrap();
        store.flag_for_review(hibernated).unwrap();

        let status = |id| store.run_by_id(id).unwrap().unwrap().status;
        assert_eq!(status(running), RunStatus::Running);
        assert_eq!(status(hibernated), RunStatus::Hibernated);
        let done = FinishRun {
            status: RunStatus::Done,
            ..FinishRun::default()
        };
        assert_eq!(
            store.finish_keeping_status(running, &done).unwrap(),
            RunStatus::Review
        );
        assert_eq!(status(running), RunStatus::Review);
    }

    #[test]
    fn flag_for_review_errors_on_an_unknown_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        assert!(matches!(
            store.flag_for_review(999),
            Err(RunStoreError::RunNotFound(999))
        ));
    }

    #[test]
    fn reopen_run_can_target_running() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = finished_run(&store, RunStatus::Done);

        let reopened = store.reopen_run(id, RunStatus::Running).unwrap();

        assert_eq!(reopened.new_status, RunStatus::Running);
        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Running);
    }

    #[test]
    fn reopen_run_errors_on_non_terminal_status() {
        for status in [RunStatus::Queued, RunStatus::Running, RunStatus::Blocked] {
            let dir = tempdir().unwrap();
            let store = open_store(dir.path());
            let id = store
                .start_run(&StartRun {
                    scope: crate::runs::TEST_SCOPE.to_string(),
                    ticket: "PROJ-1".to_string(),
                    lane: "backend".to_string(),
                    worktree: "/tmp/wt1".to_string(),
                    branch: None,
                    pid: None,
                    kind: "lane".to_string(),
                    log_path: None,
                })
                .unwrap();
            if status != RunStatus::Running {
                store
                    .finish_run(
                        id,
                        &FinishRun {
                            status,
                            ..FinishRun::default()
                        },
                    )
                    .unwrap();
            }

            let err = store
                .reopen_run(id, RunStatus::Queued)
                .expect_err("expected NotTerminal");

            match err {
                RunStoreError::NotTerminal {
                    id: err_id,
                    status: err_status,
                } => {
                    assert_eq!(err_id, id);
                    assert_eq!(err_status, status.as_str());
                }
                other => panic!("expected NotTerminal, got {other:?}"),
            }

            // Nothing changed.
            let run = store.run_by_id(id).unwrap().unwrap();
            assert_eq!(run.status, status);
        }
    }

    #[test]
    fn reopen_run_unknown_id_returns_run_not_found() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store
            .reopen_run(999, RunStatus::Queued)
            .expect_err("expected RunNotFound");

        match err {
            RunStoreError::RunNotFound(id) => assert_eq!(id, 999),
            other => panic!("expected RunNotFound, got {other:?}"),
        }
    }

    #[test]
    fn update_pid_overwrites_the_recorded_pid_and_leaves_other_columns_alone() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: Some("owner/backend-20260101".to_string()),
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        store.update_pid(id, 9999).unwrap();

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.pid, Some(9999));
        assert_eq!(run.status, RunStatus::Running);
        assert_eq!(run.branch, Some("owner/backend-20260101".to_string()));
    }

    #[test]
    fn update_pid_unknown_id_returns_run_not_found() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store.update_pid(999, 1).expect_err("expected RunNotFound");

        match err {
            RunStoreError::RunNotFound(id) => assert_eq!(id, 999),
            other => panic!("expected RunNotFound, got {other:?}"),
        }
    }

    #[test]
    fn update_session_id_overwrites_the_recorded_session_id_and_leaves_other_columns_alone() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();

        store.update_session_id(id, "sess-abc").unwrap();

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.session_id, Some("sess-abc".to_string()));
        assert_eq!(run.ticket, "PROJ-1");
        assert_eq!(run.status, RunStatus::Running);
    }

    #[test]
    fn update_session_id_unknown_id_returns_run_not_found() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store
            .update_session_id(999, "sess-abc")
            .expect_err("expected RunNotFound");

        match err {
            RunStoreError::RunNotFound(id) => assert_eq!(id, 999),
            other => panic!("expected RunNotFound, got {other:?}"),
        }
    }

    #[test]
    fn recent_scope_activity_keeps_scopes_with_a_live_or_recently_ended_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let start = |scope: &str, ticket: &str, worktree: &str| {
            store
                .start_run(&StartRun {
                    scope: scope.to_string(),
                    ticket: ticket.to_string(),
                    lane: "backend".to_string(),
                    worktree: worktree.to_string(),
                    branch: None,
                    pid: None,
                    kind: "lane".to_string(),
                    log_path: None,
                })
                .unwrap()
        };
        let end_days_ago = |run_id: i64, days: i64| {
            store
                .conn
                .execute(
                    &format!(
                        "UPDATE runs SET status = 'done', ended_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-{days} days') WHERE id = ?1"
                    ),
                    params![run_id],
                )
                .unwrap();
        };
        start("github:o/live", "GH-1", "/wt/live-1");
        let old = start("github:o/live", "GH-2", "/wt/live-2");
        end_days_ago(old, 30);
        let recent = start("github:o/recent", "GH-5", "/wt/recent");
        end_days_ago(recent, 3);
        let stale = start("github:o/stale", "GH-9", "/wt/stale");
        end_days_ago(stale, 10);
        start(LEGACY_UNSCOPED, "GH-7", "/wt/unscoped");

        let activity = store.recent_scope_activity(7).unwrap();

        assert_eq!(
            activity,
            vec![
                ScopeActivity {
                    scope: "github:o/recent".to_string(),
                    tickets: vec!["GH-5".to_string()],
                    worktrees: vec!["/wt/recent".to_string()],
                },
                ScopeActivity {
                    scope: "github:o/live".to_string(),
                    tickets: vec!["GH-1".to_string()],
                    worktrees: vec!["/wt/live-1".to_string()],
                },
            ],
            "stale and unscoped rows drop out; only recent runs' tickets are tracked"
        );
    }

    #[test]
    fn all_runs_returns_every_scope_newest_first() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let first = store
            .start_run(&StartRun {
                scope: "github:a/b".to_string(),
                ticket: "GH-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let second = store
            .start_run(&StartRun {
                scope: "github:c/d".to_string(),
                ticket: "GH-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt2".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();

        let runs = store.all_runs().unwrap();

        assert_eq!(
            runs.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![second, first],
            "every scope and kind, newest first"
        );
    }

    #[test]
    fn update_tmux_session_records_the_hosting_session_and_leaves_other_columns_alone() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        let before = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(before.tmux_session, None);

        store.update_tmux_session(id, "tm-proj-proj-1").unwrap();

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.tmux_session, Some("tm-proj-proj-1".to_string()));
        assert_eq!(run.ticket, "PROJ-1");
        assert_eq!(run.status, RunStatus::Running);
        assert_eq!(run.pid, None);
    }

    #[test]
    fn update_tmux_session_unknown_id_returns_run_not_found() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store
            .update_tmux_session(999, "tm-proj-proj-1")
            .expect_err("expected RunNotFound");

        match err {
            RunStoreError::RunNotFound(id) => assert_eq!(id, 999),
            other => panic!("expected RunNotFound, got {other:?}"),
        }
    }

    #[test]
    fn list_runs_orders_active_before_terminal_then_by_started_at_desc() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let done_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-DONE".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-done".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                done_id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();

        // Backdate the done run so it would otherwise sort first by started_at.
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
                params![done_id],
            )
            .unwrap();

        let running_older_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-OLDER".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-older".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1",
                params![running_older_id],
            )
            .unwrap();

        let running_newer_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-NEWER".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-newer".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = '2020-06-01T00:00:00.000Z' WHERE id = ?1",
                params![running_newer_id],
            )
            .unwrap();

        let runs = store.list_runs().unwrap();
        let ids: Vec<i64> = runs.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![running_newer_id, running_older_id, done_id]);

        for run in &runs {
            assert!(run.age_secs >= 0, "age_secs should be non-negative");
        }

        let running_newer = runs.iter().find(|r| r.id == running_newer_id).unwrap();
        assert!(running_newer.last_event_kind.is_none());
        assert!(running_newer.last_event_age_secs.is_none());
        assert!(running_newer.heartbeat_age_secs.is_some());

        let done = runs.iter().find(|r| r.id == done_id).unwrap();
        assert!(done.heartbeat_age_secs.is_none());
    }

    #[test]
    fn list_runs_reports_last_event() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-EVT".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-evt".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        store
            .conn
            .execute(
                &format!(
                    "INSERT INTO run_events (run_id, at, kind, detail) VALUES (?1, {NOW_SQL}, 'tool_use', NULL)"
                ),
                params![id],
            )
            .unwrap();

        let runs = store.list_runs().unwrap();
        let run = runs.iter().find(|r| r.id == id).unwrap();
        assert_eq!(run.last_event_kind.as_deref(), Some("tool_use"));
        assert!(run.last_event_age_secs.is_some());
        assert!(run.last_event_age_secs.unwrap() >= 0);
    }

    #[test]
    fn list_runs_surfaces_kind() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let lane_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-LANE".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-lane".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let audit_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-AUDIT".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-audit".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();

        let runs = store.list_runs().unwrap();
        let lane_run = runs.iter().find(|r| r.id == lane_id).unwrap();
        let audit_run = runs.iter().find(|r| r.id == audit_id).unwrap();
        assert_eq!(lane_run.kind, "lane");
        assert_eq!(audit_run.kind, "audit");
    }

    #[test]
    fn list_runs_surfaces_scope() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let scoped_id = store
            .start_run(&StartRun {
                scope: "github:jowi-dev/tskmstr".to_string(),
                ticket: "GH-25".to_string(),
                lane: "tskmstr".to_string(),
                worktree: "/tmp/wt-gh25".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let legacy_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-legacy".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        let runs = store.list_runs().unwrap();
        let scoped = runs.iter().find(|r| r.id == scoped_id).unwrap();
        let legacy = runs.iter().find(|r| r.id == legacy_id).unwrap();
        assert_eq!(scoped.scope, "github:jowi-dev/tskmstr");
        assert_eq!(legacy.scope, crate::runs::TEST_SCOPE);
    }

    #[test]
    fn list_runs_filtered_returns_only_matching_kind() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let lane_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-LANE".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-lane".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let audit_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-AUDIT".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-audit".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();

        let audit_only = store.list_runs_filtered(None, Some("audit")).unwrap();
        assert_eq!(audit_only.len(), 1);
        assert_eq!(audit_only[0].id, audit_id);

        let all = store.list_runs_filtered(None, None).unwrap();
        let ids: Vec<i64> = all.iter().map(|r| r.id).collect();
        assert!(ids.contains(&lane_id));
        assert!(ids.contains(&audit_id));
    }

    fn start_params(ticket: &str) -> StartRun {
        StartRun {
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

    fn finish_with_cost_and_findings(
        store: &RunStore,
        id: i64,
        cost_usd: Option<f64>,
        findings_count: Option<i64>,
    ) {
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    cost_usd,
                    findings_count,
                    ..FinishRun::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn cost_by_findings_outcome_groups_null_zero_and_positive_separately() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        // Not measured: findings_count NULL.
        let not_measured = store.start_run(&start_params("PROJ-1")).unwrap();
        finish_with_cost_and_findings(&store, not_measured, Some(10.0), None);

        // Clean: findings_count 0, two runs.
        let clean_a = store.start_run(&start_params("PROJ-2")).unwrap();
        finish_with_cost_and_findings(&store, clean_a, Some(2.0), Some(0));
        let clean_b = store.start_run(&start_params("PROJ-3")).unwrap();
        finish_with_cost_and_findings(&store, clean_b, Some(4.0), Some(0));

        // Findings: findings_count > 0.
        let dirty = store.start_run(&start_params("PROJ-4")).unwrap();
        finish_with_cost_and_findings(&store, dirty, Some(9.0), Some(3));

        let summary = store.cost_by_findings_outcome(None).unwrap();
        assert_eq!(summary.len(), 3);

        let not_measured_row = summary
            .iter()
            .find(|s| s.outcome == FindingsOutcome::NotMeasured)
            .unwrap();
        assert_eq!(not_measured_row.run_count, 1);
        assert_eq!(not_measured_row.total_cost_usd, Some(10.0));

        let clean_row = summary
            .iter()
            .find(|s| s.outcome == FindingsOutcome::Clean)
            .unwrap();
        assert_eq!(clean_row.run_count, 2);
        assert_eq!(clean_row.total_cost_usd, Some(6.0));
        assert_eq!(clean_row.avg_cost_usd, Some(3.0));

        let findings_row = summary
            .iter()
            .find(|s| s.outcome == FindingsOutcome::Findings)
            .unwrap();
        assert_eq!(findings_row.run_count, 1);
        assert_eq!(findings_row.total_cost_usd, Some(9.0));
    }

    #[test]
    fn cost_by_findings_outcome_returns_all_three_buckets_even_when_empty() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let summary = store.cost_by_findings_outcome(None).unwrap();

        assert_eq!(summary.len(), 3);
        for row in &summary {
            assert_eq!(row.run_count, 0);
            assert_eq!(row.total_cost_usd, None);
            assert_eq!(row.avg_cost_usd, None);
        }
    }

    #[test]
    fn cost_by_findings_outcome_respects_kind_filter() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let lane_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        finish_with_cost_and_findings(&store, lane_id, Some(5.0), Some(0));

        let audit_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-2".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt2".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        finish_with_cost_and_findings(&store, audit_id, Some(1.0), Some(2));

        let lane_only = store.cost_by_findings_outcome(Some("lane")).unwrap();
        let clean_row = lane_only
            .iter()
            .find(|s| s.outcome == FindingsOutcome::Clean)
            .unwrap();
        assert_eq!(clean_row.run_count, 1);
        let findings_row = lane_only
            .iter()
            .find(|s| s.outcome == FindingsOutcome::Findings)
            .unwrap();
        assert_eq!(findings_row.run_count, 0);
    }

    #[test]
    fn is_awaiting_input_true_only_for_running_with_last_event_await() {
        assert!(is_awaiting_input(RunStatus::Running, Some("await")));
        assert!(!is_awaiting_input(RunStatus::Running, Some("resume")));
        assert!(!is_awaiting_input(RunStatus::Running, Some("tool")));
        assert!(!is_awaiting_input(RunStatus::Running, None));
        assert!(!is_awaiting_input(RunStatus::Done, Some("await")));
        assert!(!is_awaiting_input(RunStatus::Failed, Some("await")));
        assert!(!is_awaiting_input(RunStatus::Blocked, Some("await")));
        assert!(!is_awaiting_input(RunStatus::Queued, Some("await")));
        assert!(!is_awaiting_input(RunStatus::Review, Some("await")));
    }

    #[test]
    fn list_runs_filtered_marks_running_run_awaiting_after_await_event() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-AWAIT".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-await".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        store.add_event(id, "await", None).unwrap();

        let run = store
            .list_runs_filtered(None, None)
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap();
        assert_eq!(run.last_event_kind.as_deref(), Some("await"));
        assert!(run.awaiting_input, "await should flip awaiting_input on");
    }

    #[test]
    fn list_runs_filtered_clears_awaiting_after_resume_event() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-RESUME".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-resume".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        store.add_event(id, "await", None).unwrap();
        store.add_event(id, "resume", None).unwrap();

        let run = store
            .list_runs_filtered(None, None)
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap();
        assert_eq!(run.last_event_kind.as_deref(), Some("resume"));
        assert!(!run.awaiting_input, "resume should flip awaiting_input off");
    }

    #[test]
    fn list_runs_filtered_clears_awaiting_after_later_tool_event() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-TOOL".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-tool".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        store.add_event(id, "await", None).unwrap();
        store.add_event(id, "tool", None).unwrap();

        let run = store
            .list_runs_filtered(None, None)
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap();
        assert_eq!(run.last_event_kind.as_deref(), Some("tool"));
        assert!(
            !run.awaiting_input,
            "a later non-await event should flip awaiting_input off"
        );
    }

    #[test]
    fn list_runs_filtered_never_marks_a_finished_run_awaiting() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-DONE".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-done".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        store.add_event(id, "await", None).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    exit_code: None,
                    session_id: None,
                    cost_usd: None,
                    num_turns: None,
                    blocker: None,
                    pr_url: None,
                    transcript: None,
                    model_usage: None,
                    findings_count: None,
                },
            )
            .unwrap();

        let run = store
            .list_runs_filtered(None, None)
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap();
        assert_eq!(run.last_event_kind.as_deref(), Some("await"));
        assert!(
            !run.awaiting_input,
            "a finished run must never read as awaiting input, even with a trailing await event"
        );
    }

    #[test]
    fn add_event_writes_row_and_bumps_heartbeat() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let run_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        let event_id = store
            .add_event(run_id, "tool_use", Some(r#"{"file":"a.rs"}"#))
            .unwrap();
        assert_eq!(event_id, 1);

        let (kind, detail, at): (String, Option<String>, String) = store
            .conn
            .query_row(
                "SELECT kind, detail, at FROM run_events WHERE id = ?1",
                params![event_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();

        assert_eq!(kind, "tool_use");
        assert_eq!(detail, Some(r#"{"file":"a.rs"}"#.to_string()));
        let re = Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
        assert!(re.is_match(&at), "at {at:?} did not match expected format");

        let heartbeat_at: Option<String> = store
            .conn
            .query_row(
                "SELECT heartbeat_at FROM runs WHERE id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(heartbeat_at.is_some());
    }

    #[test]
    fn add_event_orders_two_events_by_at() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let run_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        let first_id = store.add_event(run_id, "first", None).unwrap();
        store
            .conn
            .execute(
                "UPDATE run_events SET at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
                params![first_id],
            )
            .unwrap();
        let second_id = store.add_event(run_id, "second", None).unwrap();

        let mut stmt = store
            .conn
            .prepare("SELECT id FROM run_events WHERE run_id = ?1 ORDER BY at ASC")
            .unwrap();
        let ids: Vec<i64> = stmt
            .query_map(params![run_id], |row| row.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        assert_eq!(ids, vec![first_id, second_id]);
    }

    #[test]
    fn add_event_unknown_run_id_returns_run_not_found_and_inserts_nothing() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store
            .add_event(999, "tool_use", None)
            .expect_err("expected RunNotFound");

        match err {
            RunStoreError::RunNotFound(id) => assert_eq!(id, 999),
            other => panic!("expected RunNotFound, got {other:?}"),
        }

        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM run_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn add_event_is_safe_under_concurrent_writers() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");

        let run_id = {
            let store = RunStore::open(&db_path).unwrap();
            store
                .start_run(&StartRun {
                    scope: crate::runs::TEST_SCOPE.to_string(),
                    ticket: "PROJ-1".to_string(),
                    lane: "backend".to_string(),
                    worktree: "/tmp/wt1".to_string(),
                    branch: None,
                    pid: None,
                    kind: "lane".to_string(),
                    log_path: None,
                })
                .unwrap()
        };

        let mut handles = Vec::new();
        for _ in 0..2 {
            let db_path = db_path.clone();
            handles.push(std::thread::spawn(move || {
                let store = RunStore::open(&db_path).expect("open should succeed");
                for i in 0..250 {
                    store
                        .add_event(run_id, "tool_use", Some(&i.to_string()))
                        .expect("add_event should succeed");
                }
            }));
        }

        for handle in handles {
            handle.join().expect("thread should not panic");
        }

        let store = RunStore::open(&db_path).unwrap();
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM run_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 500);
    }

    #[test]
    fn default_db_path_uses_xdg_data_home_when_set() {
        let home = Path::new("/home/user");
        let xdg = Path::new("/custom/data");

        let path = default_db_path(home, Some(xdg));

        assert_eq!(path, PathBuf::from("/custom/data/tskmstr/runs.db"));
    }

    #[test]
    fn default_db_path_falls_back_to_home_local_share() {
        let home = Path::new("/home/user");

        let path = default_db_path(home, None);

        assert_eq!(
            path,
            PathBuf::from("/home/user/.local/share/tskmstr/runs.db")
        );
    }

    /// Backdates `run_id`'s heartbeat (falling back to `started_at` if there
    /// is none yet) to `minutes_ago` minutes in the past, so [`RunStore::reap`]
    /// sees it as stale.
    fn backdate_heartbeat(store: &RunStore, run_id: i64, minutes_ago: i64) {
        store
            .conn
            .execute(
                &format!(
                    "UPDATE runs SET heartbeat_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-{minutes_ago} minutes') WHERE id = ?1"
                ),
                params![run_id],
            )
            .unwrap();
    }

    fn always_alive(_pid: u32) -> bool {
        true
    }

    fn always_dead(_pid: u32) -> bool {
        false
    }

    fn session_alive(_name: &str) -> bool {
        true
    }

    fn session_gone(_name: &str) -> bool {
        false
    }

    /// A killed process is proof of death on its own: no staleness window
    /// applies when the recorded pid is gone (GitHub issue #26).
    #[test]
    fn reap_marks_fresh_run_with_dead_pid_interrupted() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: Some(4242),
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        let reaped = store.reap(10, &always_dead, &session_alive).unwrap();

        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].id, id);
        assert_eq!(reaped[0].ticket, "PROJ-1");
        assert_eq!(reaped[0].pid, Some(4242));
        assert_eq!(reaped[0].reason, ReapReason::PidDead);

        let (status, ended_at): (String, Option<String>) = store
            .conn
            .query_row(
                "SELECT status, ended_at FROM runs WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "interrupted");
        assert!(ended_at.is_some());

        let (event_kind, detail): (String, Option<String>) = store
            .conn
            .query_row(
                "SELECT kind, detail FROM run_events WHERE run_id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(event_kind, "reaped");
        assert_eq!(detail.as_deref(), Some(r#"{"reason":"pid-dead"}"#));
    }

    /// A run whose recorded tmux session no longer exists was killed from
    /// outside (e.g. the session picker); reap it immediately rather than
    /// waiting out the staleness window (GitHub issue #26).
    #[test]
    fn reap_marks_fresh_run_with_dead_tmux_session_interrupted() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store.update_tmux_session(id, "tm-proj-proj-1").unwrap();

        let reaped = store.reap(10, &always_alive, &session_gone).unwrap();

        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].id, id);
        assert_eq!(reaped[0].reason, ReapReason::SessionGone);

        let status: String = store
            .conn
            .query_row(
                "SELECT status FROM runs WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "interrupted");

        let detail: Option<String> = store
            .conn
            .query_row(
                "SELECT detail FROM run_events WHERE run_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(detail.as_deref(), Some(r#"{"reason":"session-gone"}"#));
    }

    /// Session *presence* proves nothing (the session holds the ticket's
    /// whole action history), so a fresh pid-less row rides on staleness
    /// exactly as before.
    #[test]
    fn reap_leaves_fresh_pidless_run_with_live_tmux_session_untouched() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store.update_tmux_session(id, "tm-proj-proj-1").unwrap();

        let reaped = store.reap(10, &always_alive, &session_alive).unwrap();

        assert!(reaped.is_empty());
    }

    /// The staleness fallback still applies to a pid-less row whose recorded
    /// session is alive: an abandoned pre-adoption row must not ride a
    /// long-lived ticket session forever.
    #[test]
    fn reap_marks_stale_pidless_run_failed_even_when_its_session_is_alive() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store.update_tmux_session(id, "tm-proj-proj-1").unwrap();
        backdate_heartbeat(&store, id, 20);

        let reaped = store.reap(10, &always_alive, &session_alive).unwrap();

        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].reason, ReapReason::Stale);

        let status: String = store
            .conn
            .query_row(
                "SELECT status FROM runs WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "failed");
    }

    /// An alive recorded pid outranks every other signal, including a
    /// missing tmux session: never reap a process that is still running.
    #[test]
    fn reap_leaves_run_with_alive_pid_untouched_even_when_its_session_is_gone() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: Some(4242),
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store.update_tmux_session(id, "tm-proj-proj-1").unwrap();
        backdate_heartbeat(&store, id, 20);

        let reaped = store.reap(10, &always_alive, &session_gone).unwrap();

        assert!(reaped.is_empty());
        let status: String = store
            .conn
            .query_row(
                "SELECT status FROM runs WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "running");
    }

    #[test]
    fn reap_leaves_stale_run_with_alive_pid_untouched() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: Some(4242),
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        backdate_heartbeat(&store, id, 20);

        let reaped = store.reap(10, &always_alive, &session_alive).unwrap();

        assert!(reaped.is_empty());
        let status: String = store
            .conn
            .query_row(
                "SELECT status FROM runs WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "running");
    }

    /// A running, tmux-hosted, session-registered run whose heartbeat is
    /// `idle_mins` old: the shape [`RunStore::idle_interactive_runs`] picks.
    fn idle_interactive_run(store: &RunStore, ticket: &str, idle_mins: i64) -> i64 {
        let id = store
            .start_run(&StartRun {
                pid: Some(4242),
                ..start_params(ticket)
            })
            .unwrap();
        store.update_session_id(id, "sess-1").unwrap();
        store.update_tmux_session(id, "tm-proj-proj-1").unwrap();
        backdate_heartbeat(store, id, idle_mins);
        id
    }

    #[test]
    fn idle_interactive_runs_returns_only_quiet_tmux_hosted_resumable_runs() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let idle = idle_interactive_run(&store, "PROJ-1", 90);
        let fresh = idle_interactive_run(&store, "PROJ-2", 5);
        let no_session_id = store.start_run(&start_params("PROJ-3")).unwrap();
        store
            .update_tmux_session(no_session_id, "tm-proj-proj-3")
            .unwrap();
        backdate_heartbeat(&store, no_session_id, 90);
        let headless = store.start_run(&start_params("PROJ-4")).unwrap();
        store.update_session_id(headless, "sess-4").unwrap();
        backdate_heartbeat(&store, headless, 90);
        let finished = idle_interactive_run(&store, "PROJ-5", 90);
        store
            .conn
            .execute(
                "UPDATE runs SET status = 'done' WHERE id = ?1",
                params![finished],
            )
            .unwrap();

        let ids: Vec<i64> = store
            .idle_interactive_runs(60)
            .unwrap()
            .iter()
            .map(|run| run.id)
            .collect();

        assert_eq!(ids, vec![idle]);
        let _ = fresh;
    }

    #[test]
    fn hibernate_run_moves_a_running_row_and_records_an_event() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = idle_interactive_run(&store, "PROJ-1", 90);

        assert!(store.hibernate_run(id).unwrap());

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Hibernated);
        assert_eq!(run.ended_at, None, "hibernation is not an ending");
        let events = store.events_for_run(id).unwrap();
        assert_eq!(events.last().unwrap().kind, "hibernated");
    }

    #[test]
    fn hibernate_run_refuses_a_row_that_is_not_running() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = idle_interactive_run(&store, "PROJ-1", 90);
        store
            .conn
            .execute("UPDATE runs SET status = 'done' WHERE id = ?1", params![id])
            .unwrap();

        assert!(!store.hibernate_run(id).unwrap());
        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Done
        );
    }

    #[test]
    fn hibernated_runs_are_never_reaped() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = idle_interactive_run(&store, "PROJ-1", 90);
        store.hibernate_run(id).unwrap();

        let reaped = store.reap(10, &|_| false, &|_| false).unwrap();

        assert!(reaped.is_empty());
        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Hibernated
        );
    }

    #[test]
    fn wake_run_returns_a_hibernated_row_to_running_with_a_fresh_pid_and_heartbeat() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = idle_interactive_run(&store, "PROJ-1", 90);
        store.hibernate_run(id).unwrap();

        assert!(store.wake_run(id, Some(5151)).unwrap());

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Running);
        assert_eq!(run.pid, Some(5151));
        assert!(
            store.idle_interactive_runs(60).unwrap().is_empty(),
            "waking must bump the heartbeat, or the next sweep re-hibernates it"
        );
        assert_eq!(
            store.events_for_run(id).unwrap().last().unwrap().kind,
            "woke"
        );
    }

    #[test]
    fn wake_run_refuses_a_row_that_is_not_hibernated() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = idle_interactive_run(&store, "PROJ-1", 90);

        assert!(!store.wake_run(id, Some(5151)).unwrap());
        assert_eq!(store.run_by_id(id).unwrap().unwrap().pid, Some(4242));
    }

    #[test]
    fn reap_marks_stale_run_with_no_pid_as_failed() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        backdate_heartbeat(&store, id, 20);

        let reaped = store.reap(10, &always_alive, &session_alive).unwrap();

        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].pid, None);
    }

    #[test]
    fn reap_ignores_non_running_statuses_even_when_stale() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let blocked_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-BLOCKED".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                blocked_id,
                &FinishRun {
                    status: RunStatus::Blocked,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        // finish_run sets ended_at; reset it so this looks like a
        // long-running-but-blocked row rather than a finished one.
        store
            .conn
            .execute(
                "UPDATE runs SET ended_at = NULL WHERE id = ?1",
                params![blocked_id],
            )
            .unwrap();
        backdate_heartbeat(&store, blocked_id, 20);

        let done_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-DONE".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt2".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                done_id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        backdate_heartbeat(&store, done_id, 20);

        let reaped = store.reap(10, &always_dead, &session_alive).unwrap();

        assert!(reaped.is_empty());
    }

    #[test]
    fn latest_run_for_ticket_returns_none_when_no_runs() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(
            store
                .latest_run_for_ticket(None, "PROJ-1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn latest_run_for_ticket_picks_most_recent_started_at() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let older_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-older".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1",
                params![older_id],
            )
            .unwrap();

        let newer_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-newer".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = '2020-06-01T00:00:00.000Z' WHERE id = ?1",
                params![newer_id],
            )
            .unwrap();

        let run = store
            .latest_run_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected a run");
        assert_eq!(run.id, newer_id);
        assert_eq!(run.ticket, "PROJ-1");
        assert_eq!(run.worktree, "/tmp/wt-newer");
        assert!(run.age_secs >= 0);
    }

    #[test]
    fn latest_run_for_ticket_breaks_started_at_tie_by_id() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let first_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-first".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let second_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-second".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        let same_started_at = "2020-06-01T00:00:00.000Z";
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = ?1 WHERE id IN (?2, ?3)",
                params![same_started_at, first_id, second_id],
            )
            .unwrap();

        let run = store
            .latest_run_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected a run");
        assert_eq!(run.id, second_id);
    }

    #[test]
    fn runs_for_ticket_returns_every_kind_oldest_first() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let audit_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-audit".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        let lane_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-lane".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-2".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-other".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        let runs = store.runs_for_ticket(None, "PROJ-1").unwrap();

        assert_eq!(
            runs.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![audit_id, lane_id],
            "window order is the action history, so rows must arrive in the \
             order the actions happened"
        );
    }

    #[test]
    fn runs_for_ticket_is_empty_for_an_untouched_ticket() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(store.runs_for_ticket(None, "PROJ-404").unwrap().is_empty());
    }

    #[test]
    fn session_runs_returns_one_sessions_runs_of_one_kind_oldest_first() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let start = |ticket: &str, kind: &str, session: &str| {
            let id = store
                .start_run(&StartRun {
                    scope: crate::runs::TEST_SCOPE.to_string(),
                    ticket: ticket.to_string(),
                    lane: kind.to_string(),
                    worktree: "/tmp/wt".to_string(),
                    branch: None,
                    pid: None,
                    kind: kind.to_string(),
                    log_path: None,
                })
                .unwrap();
            store.update_session_id(id, session).unwrap();
            id
        };
        let first = start("PROJ-1", "audit", "sess-1");
        start("PROJ-1", "create", "sess-1");
        start("PROJ-1", "audit", "sess-2");
        let fourth = start("PROJ-2", "audit", "sess-1");

        let runs = store.session_runs("sess-1", "audit").unwrap();

        assert_eq!(
            runs.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![first, fourth]
        );
    }

    #[test]
    fn latest_run_for_ticket_kind_none_matches_latest_run_for_ticket() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-lane".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let audit_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-audit".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();

        let via_kind_none = store
            .latest_run_for_ticket_kind(None, "PROJ-1", None)
            .unwrap()
            .expect("expected a run");
        let via_plain = store
            .latest_run_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected a run");
        assert_eq!(via_kind_none.id, audit_id);
        assert_eq!(via_kind_none.id, via_plain.id);
    }

    #[test]
    fn latest_run_for_ticket_kind_filters_to_the_given_kind() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let lane_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-lane".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        // Started after the lane run, but a different kind, so it must not
        // shadow the lane-kind lookup below.
        store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-audit".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();

        let run = store
            .latest_run_for_ticket_kind(None, "PROJ-1", Some("lane"))
            .unwrap()
            .expect("expected a run");
        assert_eq!(run.id, lane_id);
        assert_eq!(run.kind, "lane");
    }

    #[test]
    fn review_watch_and_bugbot_cleanup_kinds_round_trip_with_no_migration() {
        // `kind` is unconstrained free text (`TEXT NOT NULL DEFAULT 'lane'`,
        // no `CHECK`), so the two new kinds bugbot-watch introduces
        // (`review-watch` for the watcher, `bugbot-cleanup` for the triage
        // session) need no migration — this confirms it end to end through
        // start_run, list_runs, and latest_run_for_ticket_kind, mirroring
        // latest_run_for_ticket_kind_filters_to_the_given_kind above.
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let watch_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "review-watch".to_string(),
                worktree: "/tmp/wt-watch".to_string(),
                branch: None,
                pid: None,
                kind: "review-watch".to_string(),
                log_path: None,
            })
            .unwrap();
        let cleanup_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "bugbot-cleanup".to_string(),
                worktree: "/tmp/wt-cleanup".to_string(),
                branch: None,
                pid: None,
                kind: "bugbot-cleanup".to_string(),
                log_path: None,
            })
            .unwrap();

        let watch_run = store.run_by_id(watch_id).unwrap().expect("expected a run");
        let cleanup_run = store
            .run_by_id(cleanup_id)
            .unwrap()
            .expect("expected a run");
        assert_eq!(watch_run.kind, "review-watch");
        assert_eq!(cleanup_run.kind, "bugbot-cleanup");

        let kinds_in_list: Vec<String> = store
            .list_runs()
            .unwrap()
            .into_iter()
            .map(|r| r.kind)
            .collect();
        assert!(kinds_in_list.contains(&"review-watch".to_string()));
        assert!(kinds_in_list.contains(&"bugbot-cleanup".to_string()));

        let latest_watch = store
            .latest_run_for_ticket_kind(None, "PROJ-1", Some("review-watch"))
            .unwrap()
            .expect("expected a run");
        assert_eq!(latest_watch.id, watch_id);

        let latest_cleanup = store
            .latest_run_for_ticket_kind(None, "PROJ-1", Some("bugbot-cleanup"))
            .unwrap()
            .expect("expected a run");
        assert_eq!(latest_cleanup.id, cleanup_id);
    }

    #[test]
    fn latest_finished_run_for_ticket_kind_ignores_running_and_other_kinds() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        // A still-running audit run for the ticket: must be ignored in
        // favor of the finished one below, per the "reap hazard" / "show
        // shadowing" ground truth in docs/plans/session-usage.md.
        store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-running".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();

        // A finished run of a different kind: must also be ignored.
        let create_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "create".to_string(),
                worktree: "/tmp/wt-create".to_string(),
                branch: None,
                pid: None,
                kind: "create".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                create_id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();

        // An older finished audit run.
        let older_audit_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-older".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                older_audit_id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1",
                params![older_audit_id],
            )
            .unwrap();

        // The latest finished audit run.
        let newer_audit_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-newer".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                newer_audit_id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = '2020-06-01T00:00:00.000Z' WHERE id = ?1",
                params![newer_audit_id],
            )
            .unwrap();

        let run = store
            .latest_finished_run_for_ticket_kind(None, "PROJ-1", "audit")
            .unwrap()
            .expect("expected a finished audit run");
        assert_eq!(run.id, newer_audit_id);
        assert_eq!(run.kind, "audit");
        assert_eq!(run.status, RunStatus::Done);
    }

    #[test]
    fn latest_finished_run_for_ticket_kind_returns_none_when_none_finished() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt-running".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();

        assert!(
            store
                .latest_finished_run_for_ticket_kind(None, "PROJ-1", "audit")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn run_by_id_returns_none_when_no_such_row() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(store.run_by_id(999).unwrap().is_none());
    }

    #[test]
    fn run_by_id_returns_the_matching_row() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let other_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-other".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        let id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt-target".to_string(),
                branch: Some("proj-1".to_string()),
                pid: Some(4242),
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        assert_ne!(other_id, id);

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.id, id);
        assert_eq!(run.worktree, "/tmp/wt-target");
        assert_eq!(run.branch, Some("proj-1".to_string()));
        assert_eq!(run.pid, Some(4242));
        assert!(run.age_secs >= 0);
    }

    #[test]
    fn events_for_run_returns_empty_vec_when_none() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let run_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        let events = store.events_for_run(run_id).unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn events_for_run_orders_oldest_first() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let run_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();

        let second_id = store.add_event(run_id, "second", None).unwrap();
        store
            .conn
            .execute(
                "UPDATE run_events SET at = '2020-06-01T00:00:00.000Z' WHERE id = ?1",
                params![second_id],
            )
            .unwrap();
        let first_id = store.add_event(run_id, "first", Some("detail")).unwrap();
        store
            .conn
            .execute(
                "UPDATE run_events SET at = '2020-01-01T00:00:00.000Z' WHERE id = ?1",
                params![first_id],
            )
            .unwrap();

        let events = store.events_for_run(run_id).unwrap();
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, vec!["first", "second"]);
        assert_eq!(events[0].detail.as_deref(), Some("detail"));
    }

    #[test]
    fn latest_audit_for_ticket_returns_none_when_never_audited() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(
            store
                .latest_audit_for_ticket(None, "PROJ-1")
                .unwrap()
                .is_none()
        );
    }

    // --- session archives (GitHub issue #78) ---

    fn archive(scope: &str, ticket: &str, window: &str, path: &str) -> NewSessionArchive {
        NewSessionArchive {
            scope: scope.to_string(),
            ticket: ticket.to_string(),
            session: format!("tm-x-{}", ticket.to_lowercase()),
            window: window.to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn session_archives_round_trip_oldest_first_and_survive_a_reopen() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("runs.db");
        {
            let store = RunStore::open(&db_path).unwrap();
            store
                .record_session_archive(&archive("s", "GH-1", "work", "/a/work.log"))
                .unwrap();
            store
                .record_session_archive(&archive("s", "GH-1", "shell", "/a/shell.log"))
                .unwrap();
        }

        let store = RunStore::open(&db_path).unwrap();
        let rows = store
            .session_archives_for_ticket(Some("s"), "GH-1")
            .unwrap();

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].window, "work");
        assert_eq!(rows[0].path, "/a/work.log");
        assert_eq!(rows[0].session, "tm-x-gh-1");
        assert_eq!(rows[0].scope, "s");
        assert_eq!(rows[1].window, "shell");
        assert!(!rows[0].captured_at.is_empty());
    }

    #[test]
    fn session_archives_are_filtered_by_scope_and_ticket() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store
            .record_session_archive(&archive("repo-a", "GH-1", "work", "/a"))
            .unwrap();
        store
            .record_session_archive(&archive("repo-b", "GH-1", "work", "/b"))
            .unwrap();
        store
            .record_session_archive(&archive("repo-a", "GH-2", "work", "/c"))
            .unwrap();

        let rows = store
            .session_archives_for_ticket(Some("repo-a"), "GH-1")
            .unwrap();
        assert_eq!(
            rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            vec!["/a"]
        );
        assert_eq!(
            store
                .session_archives_for_ticket(None, "GH-1")
                .unwrap()
                .len(),
            2,
            "no scope sees every repo's rows"
        );
    }

    #[test]
    fn record_audit_round_trips_verdict_and_notes() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_audit(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                "ready",
                Some("looks good"),
            )
            .unwrap();

        let audit = store
            .latest_audit_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected an audit");
        assert_eq!(audit.ticket_key, "PROJ-1");
        assert_eq!(audit.verdict, "ready");
        assert_eq!(audit.notes.as_deref(), Some("looks good"));
        let re = Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
        assert!(
            re.is_match(&audit.audited_at),
            "audited_at {:?} did not match expected format",
            audit.audited_at
        );
    }

    #[test]
    fn record_audit_notes_are_optional() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_audit(crate::runs::TEST_SCOPE, "PROJ-1", "needs-work", None)
            .unwrap();

        let audit = store
            .latest_audit_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected an audit");
        assert_eq!(audit.verdict, "needs-work");
        assert_eq!(audit.notes, None);
    }

    #[test]
    fn ticket_rank_returns_none_when_never_ranked() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(
            store
                .ticket_rank(crate::runs::TEST_SCOPE, "GH-1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn set_ticket_rank_round_trips() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_ticket_rank(crate::runs::TEST_SCOPE, "GH-1", 500.0)
            .unwrap();

        assert_eq!(
            store.ticket_rank(crate::runs::TEST_SCOPE, "GH-1").unwrap(),
            Some(500.0)
        );
    }

    #[test]
    fn set_ticket_rank_overwrites_existing_rank() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_ticket_rank(crate::runs::TEST_SCOPE, "GH-1", 500.0)
            .unwrap();
        store
            .set_ticket_rank(crate::runs::TEST_SCOPE, "GH-1", 250.0)
            .unwrap();

        assert_eq!(
            store.ticket_rank(crate::runs::TEST_SCOPE, "GH-1").unwrap(),
            Some(250.0)
        );
    }

    #[test]
    fn all_ticket_ranks_orders_ascending_and_omits_unranked() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_ticket_rank(crate::runs::TEST_SCOPE, "GH-3", 300.0)
            .unwrap();
        store
            .set_ticket_rank(crate::runs::TEST_SCOPE, "GH-1", 100.0)
            .unwrap();
        store
            .set_ticket_rank(crate::runs::TEST_SCOPE, "GH-2", 200.0)
            .unwrap();

        assert_eq!(
            store.all_ticket_ranks(crate::runs::TEST_SCOPE).unwrap(),
            vec![
                ("GH-1".to_string(), 100.0),
                ("GH-2".to_string(), 200.0),
                ("GH-3".to_string(), 300.0),
            ]
        );
    }

    #[test]
    fn all_ticket_ranks_empty_when_nothing_ranked() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(
            store
                .all_ticket_ranks(crate::runs::TEST_SCOPE)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn agent_exhausted_until_returns_none_when_never_recorded() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(store.agent_exhausted_until("claude").unwrap().is_none());
    }

    #[test]
    fn set_agent_exhausted_until_round_trips() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_agent_exhausted_until("claude", 1_000_000)
            .unwrap();

        assert_eq!(
            store.agent_exhausted_until("claude").unwrap(),
            Some(1_000_000)
        );
    }

    #[test]
    fn set_agent_exhausted_until_upserts_overwriting_existing_value() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_agent_exhausted_until("claude", 1_000_000)
            .unwrap();
        store
            .set_agent_exhausted_until("claude", 2_000_000)
            .unwrap();

        assert_eq!(
            store.agent_exhausted_until("claude").unwrap(),
            Some(2_000_000)
        );
    }

    #[test]
    fn agent_windows_are_tracked_independently_per_agent() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_agent_exhausted_until("claude", 1_000_000)
            .unwrap();
        store
            .set_agent_exhausted_until("opencode", 2_000_000)
            .unwrap();

        assert_eq!(
            store.agent_exhausted_until("claude").unwrap(),
            Some(1_000_000)
        );
        assert_eq!(
            store.agent_exhausted_until("opencode").unwrap(),
            Some(2_000_000)
        );
    }

    #[test]
    fn clear_agent_window_removes_the_recorded_window() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_agent_exhausted_until("claude", 1_000_000)
            .unwrap();
        store.clear_agent_window("claude").unwrap();

        assert!(store.agent_exhausted_until("claude").unwrap().is_none());
    }

    // --- autopilot + dispatch_events (GitHub issue #115) ---

    #[test]
    fn autopilot_is_off_for_a_scope_never_set() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(!store.autopilot_enabled("github:o/r").unwrap());
    }

    #[test]
    fn set_autopilot_toggles_one_scope_only() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store.set_autopilot("github:o/r", true).unwrap();
        assert!(store.autopilot_enabled("github:o/r").unwrap());
        assert!(!store.autopilot_enabled("github:o/other").unwrap());

        store.set_autopilot("github:o/r", false).unwrap();
        assert!(!store.autopilot_enabled("github:o/r").unwrap());
    }

    // --- autopilot priority epic (GitHub issue #237) ---

    #[test]
    fn a_scope_never_given_an_epic_has_none() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert_eq!(store.autopilot_epic("github:o/r").unwrap(), None);
    }

    #[test]
    fn set_autopilot_epic_sets_and_clears_one_scope_only() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_autopilot_epic("github:o/r", Some("GH-176"))
            .unwrap();
        assert_eq!(
            store.autopilot_epic("github:o/r").unwrap().as_deref(),
            Some("GH-176")
        );
        assert_eq!(store.autopilot_epic("github:o/other").unwrap(), None);

        store.set_autopilot_epic("github:o/r", None).unwrap();
        assert_eq!(store.autopilot_epic("github:o/r").unwrap(), None);
    }

    #[test]
    fn setting_the_epic_never_changes_the_autopilot_flag() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_autopilot_epic("github:o/new", Some("GH-1"))
            .unwrap();
        assert!(!store.autopilot_enabled("github:o/new").unwrap());

        store.set_autopilot("github:o/on", true).unwrap();
        store
            .set_autopilot_epic("github:o/on", Some("GH-1"))
            .unwrap();
        assert!(store.autopilot_enabled("github:o/on").unwrap());
        store.set_autopilot_epic("github:o/on", None).unwrap();
        assert!(store.autopilot_enabled("github:o/on").unwrap());
    }

    #[test]
    fn toggling_autopilot_keeps_the_epic() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_autopilot_epic("github:o/r", Some("GH-176"))
            .unwrap();
        store.set_autopilot("github:o/r", true).unwrap();
        store.set_autopilot("github:o/r", false).unwrap();

        assert_eq!(
            store.autopilot_epic("github:o/r").unwrap().as_deref(),
            Some("GH-176")
        );
    }

    #[test]
    fn dispatch_events_are_listed_newest_first_per_scope() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_dispatch_event("s", Some("GH-1"), "launch", "lane backend")
            .unwrap();
        store
            .record_dispatch_event("s", None, "refused", "max lanes")
            .unwrap();
        store
            .record_dispatch_event("other", Some("GH-9"), "launch", "lane x")
            .unwrap();

        let events = store.dispatch_events("s", 10).unwrap();
        let summary: Vec<(Option<&str>, &str, &str)> = events
            .iter()
            .map(|e| (e.ticket.as_deref(), e.kind.as_str(), e.detail.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (None, "refused", "max lanes"),
                (Some("GH-1"), "launch", "lane backend"),
            ]
        );
        assert_eq!(store.dispatch_events("s", 1).unwrap().len(), 1);
    }

    // --- autopilot guardrails and notifications (GitHub issue #121) ---

    /// Moves `scope`'s dispatch event `id` to unix second `at`.
    fn backdate_dispatch_event(store: &RunStore, id: i64, at: i64) {
        store
            .conn
            .execute(
                "UPDATE dispatch_events
                    SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ', ?2, 'unixepoch')
                  WHERE id = ?1",
                params![id, at],
            )
            .unwrap();
    }

    fn newest_event_id(store: &RunStore, scope: &str) -> i64 {
        store.dispatch_events(scope, 1).unwrap()[0].id
    }

    #[test]
    fn a_dispatch_refusal_records_its_reason_code() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_dispatch_refusal("s", Some("GH-1"), "max_lanes", "max lanes")
            .unwrap();
        store
            .record_dispatch_event("s", Some("GH-2"), "launch", "lane backend")
            .unwrap();

        let events = store.dispatch_events("s", 10).unwrap();
        assert_eq!(events[0].reason, None);
        assert_eq!(events[1].kind, "refused");
        assert_eq!(events[1].reason.as_deref(), Some("max_lanes"));
        assert_eq!(events[1].detail, "max lanes");
    }

    #[test]
    fn a_dispatch_event_carries_its_unix_time() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store
            .record_dispatch_event("s", None, "launch", "lane backend")
            .unwrap();
        backdate_dispatch_event(&store, newest_event_id(&store, "s"), 1_000_000);

        assert_eq!(
            store.dispatch_events("s", 1).unwrap()[0].created_unix,
            1_000_000
        );
    }

    #[test]
    fn launches_since_counts_only_this_scopes_launches_in_the_window() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        for _ in 0..3 {
            store
                .record_dispatch_event("s", Some("GH-1"), "launch", "lane backend")
                .unwrap();
        }
        backdate_dispatch_event(&store, newest_event_id(&store, "s") - 2, 1_000);
        store
            .record_dispatch_refusal("s", None, "max_lanes", "max lanes")
            .unwrap();
        store
            .record_dispatch_event("other", Some("GH-9"), "launch", "lane x")
            .unwrap();

        assert_eq!(store.dispatch_launches_since("s", 2_000).unwrap(), 2);
        assert_eq!(store.dispatch_launches_since("s", 0).unwrap(), 3);
    }

    #[test]
    fn the_refusal_streak_runs_back_to_a_launch_or_another_reason() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        assert_eq!(store.refusal_streak("s").unwrap(), None);

        store
            .record_dispatch_refusal("s", None, "memory", "memory")
            .unwrap();
        store
            .record_dispatch_event("s", Some("GH-1"), "launch", "lane backend")
            .unwrap();
        assert_eq!(store.refusal_streak("s").unwrap(), None, "a launch ends it");

        store
            .record_dispatch_refusal("s", None, "usage", "usage 1")
            .unwrap();
        store
            .record_dispatch_refusal("s", None, "max_lanes", "max lanes 1")
            .unwrap();
        let first = newest_event_id(&store, "s");
        backdate_dispatch_event(&store, first, 5_000);
        store
            .record_dispatch_refusal("s", None, "max_lanes", "max lanes 2")
            .unwrap();
        store
            .record_dispatch_refusal("other", None, "usage", "usage")
            .unwrap();

        let streak = store.refusal_streak("s").unwrap().unwrap();
        assert_eq!(streak.reason, "max_lanes");
        assert_eq!(streak.first_id, first);
        assert_eq!(streak.since_unix, 5_000);
        assert_eq!(streak.detail, "max lanes 2", "the newest refusal's detail");
    }

    #[test]
    fn a_notification_is_claimed_once_per_key() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(
            store
                .claim_notification("s", "GH-1", "awaiting_review", "7")
                .unwrap()
        );
        assert!(
            !store
                .claim_notification("s", "GH-1", "awaiting_review", "7")
                .unwrap()
        );
        assert!(
            store
                .claim_notification("s", "GH-1", "fix_cap", "7")
                .unwrap(),
            "another reason"
        );
        assert!(
            store
                .claim_notification("s", "GH-2", "awaiting_review", "7")
                .unwrap(),
            "another ticket"
        );
        assert!(
            store
                .claim_notification("t", "GH-1", "awaiting_review", "7")
                .unwrap(),
            "another scope"
        );
        assert!(
            store
                .claim_notification("s", "GH-1", "awaiting_review", "9")
                .unwrap(),
            "a new transition"
        );
        assert!(
            !store
                .claim_notification("s", "GH-1", "awaiting_review", "9")
                .unwrap()
        );
    }

    // --- autopilot registry for `tm dispatch` (GitHub issue #117) ---

    #[test]
    fn autopilot_scopes_lists_every_scope_with_its_repo_and_last_tick() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_autopilot_in("github:o/r", true, Some("/repos/r"))
            .unwrap();
        store.set_autopilot("github:o/other", false).unwrap();
        store.stamp_autopilot_tick("github:o/r").unwrap();

        let scopes = store.autopilot_scopes().unwrap();
        let summary: Vec<(&str, bool, Option<&str>, bool)> = scopes
            .iter()
            .map(|s| {
                (
                    s.scope.as_str(),
                    s.enabled,
                    s.repo_dir.as_deref(),
                    s.last_tick_at.is_some(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("github:o/other", false, None, false),
                ("github:o/r", true, Some("/repos/r"), true),
            ]
        );
    }

    #[test]
    fn set_autopilot_keeps_a_registered_repo_dir() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .set_autopilot_in("github:o/r", true, Some("/repos/r"))
            .unwrap();
        store.set_autopilot("github:o/r", false).unwrap();

        let scopes = store.autopilot_scopes().unwrap();
        assert_eq!(scopes[0].repo_dir.as_deref(), Some("/repos/r"));
        assert!(!scopes[0].enabled);
    }

    #[test]
    fn last_dispatch_event_finds_the_newest_of_one_kind() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(store.last_dispatch_event("s", "refused").unwrap().is_none());
        store
            .record_dispatch_event("s", None, "refused", "first")
            .unwrap();
        store
            .record_dispatch_event("s", None, "refused", "second")
            .unwrap();
        store
            .record_dispatch_event("s", Some("GH-1"), "launch", "lane x")
            .unwrap();
        store
            .record_dispatch_event("other", None, "refused", "elsewhere")
            .unwrap();

        let event = store.last_dispatch_event("s", "refused").unwrap().unwrap();
        assert_eq!(event.detail, "second");
    }

    // --- usage_snapshots (GitHub issue #129) ---

    fn snapshot(window: &str, utilization: f64, observed_at: i64) -> UsageSnapshotRow {
        UsageSnapshotRow {
            agent: "claude".to_string(),
            window: window.to_string(),
            utilization,
            resets_at: 1_792_365_600,
            observed_at,
            source: "stream".to_string(),
            status: Some("allowed".to_string()),
        }
    }

    #[test]
    fn usage_snapshots_are_empty_before_any_upsert() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(store.usage_snapshots("claude").unwrap().is_empty());
    }

    #[test]
    fn upsert_usage_snapshot_round_trips_one_row_per_window() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(
            store
                .upsert_usage_snapshot(&snapshot("seven_day", 0.07, 100))
                .unwrap()
        );
        assert!(
            store
                .upsert_usage_snapshot(&snapshot("five_hour", 0.31, 100))
                .unwrap()
        );

        assert_eq!(
            store.usage_snapshots("claude").unwrap(),
            vec![
                snapshot("five_hour", 0.31, 100),
                snapshot("seven_day", 0.07, 100)
            ]
        );
    }

    #[test]
    fn upsert_usage_snapshot_replaces_an_older_observation() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .upsert_usage_snapshot(&snapshot("five_hour", 0.31, 100))
            .unwrap();
        assert!(
            store
                .upsert_usage_snapshot(&snapshot("five_hour", 0.5, 200))
                .unwrap()
        );

        assert_eq!(
            store.usage_snapshots("claude").unwrap(),
            vec![snapshot("five_hour", 0.5, 200)]
        );
    }

    #[test]
    fn upsert_usage_snapshot_never_overwrites_a_newer_observation() {
        // Concurrent runs finish out of order: the one that finishes last
        // may carry the older observation.
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .upsert_usage_snapshot(&snapshot("five_hour", 0.5, 200))
            .unwrap();
        assert!(
            !store
                .upsert_usage_snapshot(&snapshot("five_hour", 0.31, 100))
                .unwrap()
        );
        assert!(
            !store
                .upsert_usage_snapshot(&snapshot("five_hour", 0.4, 200))
                .unwrap()
        );

        assert_eq!(
            store.usage_snapshots("claude").unwrap(),
            vec![snapshot("five_hour", 0.5, 200)]
        );
    }

    #[test]
    fn usage_snapshots_are_kept_per_agent() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .upsert_usage_snapshot(&snapshot("five_hour", 0.31, 100))
            .unwrap();
        store
            .upsert_usage_snapshot(&UsageSnapshotRow {
                agent: "other".to_string(),
                ..snapshot("five_hour", 0.9, 100)
            })
            .unwrap();

        assert_eq!(
            store.usage_snapshots("claude").unwrap(),
            vec![snapshot("five_hour", 0.31, 100)]
        );
    }

    // --- usage admission support (GitHub issue #114) ---

    #[test]
    fn claim_usage_probe_grants_one_claim_per_gap() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(store.claim_usage_probe("claude", 1_000, 600).unwrap());
        assert!(
            !store.claim_usage_probe("claude", 1_000, 600).unwrap(),
            "a concurrent caller loses the claim"
        );
        assert!(!store.claim_usage_probe("claude", 1_599, 600).unwrap());
        assert!(
            store.claim_usage_probe("other", 1_000, 600).unwrap(),
            "claims are per agent"
        );
        assert!(store.claim_usage_probe("claude", 1_600, 600).unwrap());
    }

    #[test]
    fn agent_tokens_since_sums_input_and_output_of_runs_started_in_the_window() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let usage = r#"{"m":{"inputTokens":100,"outputTokens":20,"cacheReadInputTokens":5000}}"#;
        for agent in ["opencode", "opencode", "claude"] {
            let id = store.start_run(&start_params("GH-1")).unwrap();
            store.update_agent_repo(id, agent, "repo").unwrap();
            store
                .finish_run(
                    id,
                    &FinishRun {
                        status: RunStatus::Done,
                        model_usage: Some(usage.to_string()),
                        ..FinishRun::default()
                    },
                )
                .unwrap();
        }
        // A run with no recorded usage counts as zero.
        let id = store.start_run(&start_params("GH-2")).unwrap();
        store.update_agent_repo(id, "opencode", "repo").unwrap();

        assert_eq!(store.agent_tokens_since("opencode", 0).unwrap(), 240);
        assert_eq!(store.agent_tokens_since("claude", 0).unwrap(), 120);
        assert_eq!(
            store.agent_tokens_since("opencode", 4_102_444_800).unwrap(),
            0,
            "nothing started after 2100-01-01"
        );
    }

    #[test]
    fn all_usage_snapshots_lists_every_agent_ordered_by_agent_then_window() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let other = |window: &str| UsageSnapshotRow {
            agent: "aaa".to_string(),
            ..snapshot(window, 0.9, 100)
        };

        for row in [
            snapshot("seven_day", 0.07, 100),
            other("seven_day"),
            snapshot("five_hour", 0.31, 100),
            other("five_hour"),
        ] {
            store.upsert_usage_snapshot(&row).unwrap();
        }

        assert_eq!(
            store.all_usage_snapshots().unwrap(),
            vec![
                other("five_hour"),
                other("seven_day"),
                snapshot("five_hour", 0.31, 100),
                snapshot("seven_day", 0.07, 100),
            ]
        );
    }

    #[test]
    fn clear_agent_window_on_never_recorded_agent_is_a_no_op() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store.clear_agent_window("claude").unwrap();

        assert!(store.agent_exhausted_until("claude").unwrap().is_none());
    }

    #[test]
    fn latest_audit_for_ticket_prefers_most_recently_recorded() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_audit(crate::runs::TEST_SCOPE, "PROJ-1", "needs-work", None)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE ticket_audits SET audited_at = '2000-01-01T00:00:00.000Z' WHERE ticket_key = 'PROJ-1'",
                [],
            )
            .unwrap();
        store
            .record_audit(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                "ready",
                Some("second pass"),
            )
            .unwrap();

        let audit = store
            .latest_audit_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected an audit");
        assert_eq!(audit.verdict, "ready");
        assert_eq!(audit.notes.as_deref(), Some("second pass"));
    }

    fn checklist_event(id: i64, detail: Option<&str>) -> RunEvent {
        RunEvent {
            id,
            at: format!("2020-01-01T00:00:{id:02}.000Z"),
            kind: "checklist".to_string(),
            detail: detail.map(str::to_string),
        }
    }

    fn make_event(id: i64, kind: &str, detail: Option<&str>) -> RunEvent {
        RunEvent {
            id,
            at: format!("2020-01-01T00:00:{id:02}.000Z"),
            kind: kind.to_string(),
            detail: detail.map(str::to_string),
        }
    }

    #[test]
    fn format_event_detail_renders_tool_with_summary() {
        let rendered = format_event_detail(
            "tool",
            Some(r#"{"tool":"Bash","summary":"cargo test"}"#),
            &ClaudeRunner,
        );
        assert_eq!(rendered, Some("Bash — cargo test".to_string()));
    }

    #[test]
    fn format_event_detail_renders_tool_with_agent_and_summary() {
        let rendered = format_event_detail(
            "tool",
            Some(r#"{"tool":"Read","summary":"src/main.rs","agent":"Explore"}"#),
            &ClaudeRunner,
        );
        assert_eq!(rendered, Some("[Explore] Read — src/main.rs".to_string()));
    }

    #[test]
    fn format_event_detail_renders_tool_name_only() {
        let rendered = format_event_detail("tool", Some(r#"{"tool":"Bash"}"#), &ClaudeRunner);
        assert_eq!(rendered, Some("Bash".to_string()));
    }

    #[test]
    fn format_event_detail_ignores_empty_summary_and_agent() {
        let rendered = format_event_detail(
            "tool",
            Some(r#"{"tool":"Bash","summary":"","agent":""}"#),
            &ClaudeRunner,
        );
        assert_eq!(rendered, Some("Bash".to_string()));
    }

    #[test]
    fn format_event_detail_renders_checklist_progress() {
        let rendered = format_event_detail(
            "checklist",
            Some(r#"{"items":[{"text":"a","done":true},{"text":"b","done":false}]}"#),
            &ClaudeRunner,
        );
        assert_eq!(rendered, Some("1/2 done".to_string()));
    }

    #[test]
    fn format_event_detail_returns_none_for_unknown_kind() {
        let rendered = format_event_detail("stop", Some(r#"{"tool":"Bash"}"#), &ClaudeRunner);
        assert_eq!(rendered, None);
    }

    #[test]
    fn format_event_detail_returns_none_for_malformed_tool_detail() {
        let rendered = format_event_detail("tool", Some("not json"), &ClaudeRunner);
        assert_eq!(rendered, None);
    }

    #[test]
    fn format_event_detail_returns_none_for_missing_detail() {
        assert_eq!(format_event_detail("tool", None, &ClaudeRunner), None);
        assert_eq!(format_event_detail("checklist", None, &ClaudeRunner), None);
    }

    #[test]
    fn tool_counts_counts_and_sorts_by_count_desc_then_name_asc() {
        let events = vec![
            make_event(1, "tool", Some(r#"{"tool":"Read"}"#)),
            make_event(2, "tool", Some(r#"{"tool":"Bash"}"#)),
            make_event(3, "tool", Some(r#"{"tool":"Bash"}"#)),
            make_event(4, "tool", Some(r#"{"tool":"Edit"}"#)),
            make_event(5, "tool", Some(r#"{"tool":"Bash"}"#)),
        ];

        let counts = tool_counts(&events);

        assert_eq!(
            counts,
            vec![
                ("Bash".to_string(), 3),
                ("Edit".to_string(), 1),
                ("Read".to_string(), 1),
            ]
        );
    }

    #[test]
    fn tool_counts_skips_non_tool_events_and_malformed_detail() {
        let events = vec![
            make_event(1, "tool", Some(r#"{"tool":"Bash"}"#)),
            make_event(2, "checklist", Some(r#"{"items":[]}"#)),
            make_event(3, "tool", Some("not json")),
            make_event(4, "tool", None),
        ];

        assert_eq!(tool_counts(&events), vec![("Bash".to_string(), 1)]);
    }

    #[test]
    fn tool_counts_returns_empty_vec_when_no_tool_events() {
        let events = vec![make_event(1, "stop", None)];

        assert_eq!(tool_counts(&events), Vec::<(String, usize)>::new());
    }

    #[test]
    fn format_tool_counts_renders_multiplication_sign_line() {
        let counts = vec![
            ("Bash".to_string(), 34),
            ("Edit".to_string(), 8),
            ("Read".to_string(), 10),
        ];

        assert_eq!(
            format_tool_counts(&counts),
            Some("Tools: Bash \u{d7}34, Edit \u{d7}8, Read \u{d7}10".to_string())
        );
    }

    #[test]
    fn format_tool_counts_returns_none_for_empty() {
        assert_eq!(format_tool_counts(&[]), None);
    }

    #[test]
    fn latest_checklist_parses_happy_path() {
        let events = vec![checklist_event(
            1,
            Some(
                r#"{"items":[{"text":"write tests","done":true},{"text":"implement","done":false}]}"#,
            ),
        )];

        let state = latest_checklist(&events).expect("expected a checklist");
        assert_eq!(state.items.len(), 2);
        assert_eq!(state.items[0].text, "write tests");
        assert!(state.items[0].done);
        assert_eq!(state.items[1].text, "implement");
        assert!(!state.items[1].done);
        assert_eq!(state.done_count(), 1);
    }

    #[test]
    fn latest_checklist_prefers_the_newest_event() {
        let events = vec![
            checklist_event(1, Some(r#"{"items":[{"text":"old","done":false}]}"#)),
            checklist_event(2, Some(r#"{"items":[{"text":"new","done":true}]}"#)),
        ];

        let state = latest_checklist(&events).expect("expected a checklist");
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].text, "new");
        assert!(state.items[0].done);
    }

    #[test]
    fn latest_checklist_falls_back_when_the_newest_detail_is_malformed() {
        let events = vec![
            checklist_event(1, Some(r#"{"items":[{"text":"good","done":true}]}"#)),
            checklist_event(2, Some("not json at all")),
        ];

        let state = latest_checklist(&events).expect("expected a fallback checklist");
        assert_eq!(state.items[0].text, "good");
    }

    #[test]
    fn latest_checklist_falls_back_when_the_newest_detail_is_missing() {
        let events = vec![
            checklist_event(1, Some(r#"{"items":[{"text":"good","done":false}]}"#)),
            checklist_event(2, None),
        ];

        let state = latest_checklist(&events).expect("expected a fallback checklist");
        assert_eq!(state.items[0].text, "good");
    }

    #[test]
    fn latest_checklist_returns_none_when_no_checklist_events() {
        let events = vec![RunEvent {
            id: 1,
            at: "2020-01-01T00:00:01.000Z".to_string(),
            kind: "tool_use".to_string(),
            detail: None,
        }];

        assert!(latest_checklist(&events).is_none());
    }

    #[test]
    fn latest_checklist_returns_none_when_every_checklist_event_is_malformed() {
        let events = vec![
            checklist_event(1, Some("garbage")),
            checklist_event(2, None),
        ];

        assert!(latest_checklist(&events).is_none());
    }

    #[test]
    fn latest_checklist_ignores_unknown_extra_json_fields() {
        let events = vec![checklist_event(
            1,
            Some(r#"{"items":[{"text":"a","done":true,"note":"extra"}],"schema_version":2}"#),
        )];

        let state = latest_checklist(&events).expect("expected a checklist");
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].text, "a");
    }

    #[test]
    fn latest_checklist_handles_empty_items() {
        let events = vec![checklist_event(1, Some(r#"{"items":[]}"#))];

        let state = latest_checklist(&events).expect("expected a checklist");
        assert!(state.items.is_empty());
        assert_eq!(state.done_count(), 0);
    }

    fn usage_event(id: i64, detail: Option<&str>) -> RunEvent {
        RunEvent {
            id,
            at: format!("2020-01-01T00:00:{id:02}.000Z"),
            kind: "usage".to_string(),
            detail: detail.map(str::to_string),
        }
    }

    #[test]
    fn latest_usage_parses_happy_path() {
        let events = vec![usage_event(
            1,
            Some(
                r#"{"models":{"claude-fable-5":{"inputTokens":146,"outputTokens":58564,"cacheReadInputTokens":6535803,"cacheCreationInputTokens":203983}}}"#,
            ),
        )];

        let usage = latest_usage(&events).expect("expected usage");
        let fable = usage.get("claude-fable-5").expect("expected fable-5 entry");
        assert_eq!(fable.input_tokens, 146);
        assert_eq!(fable.output_tokens, 58564);
        assert_eq!(fable.cache_read_input_tokens, 6535803);
        assert_eq!(fable.cache_creation_input_tokens, 203983);
        assert_eq!(fable.cost_usd, None);
    }

    #[test]
    fn latest_usage_prefers_the_newest_event() {
        let events = vec![
            usage_event(
                1,
                Some(r#"{"models":{"claude-fable-5":{"outputTokens":1}}}"#),
            ),
            usage_event(
                2,
                Some(r#"{"models":{"claude-fable-5":{"outputTokens":2}}}"#),
            ),
        ];

        let usage = latest_usage(&events).expect("expected usage");
        assert_eq!(usage.get("claude-fable-5").unwrap().output_tokens, 2);
    }

    #[test]
    fn latest_usage_falls_back_when_the_newest_detail_is_malformed() {
        let events = vec![
            usage_event(
                1,
                Some(r#"{"models":{"claude-fable-5":{"outputTokens":1}}}"#),
            ),
            usage_event(2, Some("not json")),
        ];

        let usage = latest_usage(&events).expect("expected a fallback usage");
        assert_eq!(usage.get("claude-fable-5").unwrap().output_tokens, 1);
    }

    #[test]
    fn latest_usage_returns_none_when_no_usage_events() {
        let events = vec![make_event(1, "tool_use", None)];
        assert!(latest_usage(&events).is_none());
    }

    #[test]
    fn latest_usage_returns_none_when_every_usage_event_is_malformed() {
        let events = vec![usage_event(1, Some("garbage")), usage_event(2, None)];
        assert!(latest_usage(&events).is_none());
    }

    #[test]
    fn parse_model_usage_parses_bare_map() {
        let usage =
            parse_model_usage(r#"{"claude-fable-5":{"outputTokens":58564,"costUSD":12.996}}"#)
                .expect("expected a map");
        let fable = usage.get("claude-fable-5").unwrap();
        assert_eq!(fable.output_tokens, 58564);
        assert_eq!(fable.cost_usd, Some(12.996));
    }

    #[test]
    fn parse_model_usage_returns_none_for_malformed_json() {
        assert!(parse_model_usage("not json").is_none());
    }

    fn agent_usage_event(id: i64, detail: Option<&str>) -> RunEvent {
        RunEvent {
            id,
            at: format!("2020-01-01T00:00:{id:02}.000Z"),
            kind: "agent_usage".to_string(),
            detail: detail.map(str::to_string),
        }
    }

    /// The plan's example `agent_usage` detail JSON
    /// (`docs/plans/per-agent-usage.md`, "Schema/event design").
    const AGENT_USAGE_FIXTURE: &str = r#"{"agentType": "elixir-implementer", "description": "Implement AX-404 UI threading", "model": "claude-sonnet-5", "outputTokens": 1143, "inputTokens": 2, "cacheReadInputTokens": 87519, "cacheCreationInputTokens": 3012, "totalToolUseCount": 38, "durationMs": 193659}"#;

    #[test]
    fn collect_agent_usage_parses_happy_path() {
        let events = vec![agent_usage_event(1, Some(AGENT_USAGE_FIXTURE))];

        let collected = collect_agent_usage(&events);

        assert_eq!(collected.len(), 1);
        let event = &collected[0];
        assert_eq!(event.agent_type, "elixir-implementer");
        assert_eq!(
            event.description.as_deref(),
            Some("Implement AX-404 UI threading")
        );
        assert_eq!(event.model, "claude-sonnet-5");
        assert_eq!(event.usage.output_tokens, 1143);
        assert_eq!(event.usage.input_tokens, 2);
        assert_eq!(event.usage.cache_read_input_tokens, 87519);
        assert_eq!(event.usage.cache_creation_input_tokens, 3012);
        assert_eq!(event.usage.cost_usd, None);
        assert_eq!(event.total_tool_use_count, 38);
        assert_eq!(event.duration_ms, 193659);
    }

    #[test]
    fn collect_agent_usage_skips_malformed_detail() {
        let events = vec![
            agent_usage_event(1, Some(AGENT_USAGE_FIXTURE)),
            agent_usage_event(2, Some("not json")),
            agent_usage_event(3, None),
            agent_usage_event(4, Some(r#"{"description":"missing required fields"}"#)),
        ];

        let collected = collect_agent_usage(&events);

        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].agent_type, "elixir-implementer");
    }

    #[test]
    fn collect_agent_usage_preserves_order_oldest_first() {
        let events = vec![
            agent_usage_event(
                1,
                Some(r#"{"agentType":"Explore","model":"claude-fable-5","outputTokens":1}"#),
            ),
            agent_usage_event(
                2,
                Some(
                    r#"{"agentType":"elixir-implementer","model":"claude-sonnet-5","outputTokens":2}"#,
                ),
            ),
        ];

        let collected = collect_agent_usage(&events);

        assert_eq!(collected.len(), 2);
        assert_eq!(collected[0].agent_type, "Explore");
        assert_eq!(collected[1].agent_type, "elixir-implementer");
    }

    #[test]
    fn collect_agent_usage_returns_empty_when_no_agent_usage_events() {
        let events = vec![make_event(1, "tool", None), checklist_event(2, None)];

        assert_eq!(collect_agent_usage(&events), Vec::new());
    }

    #[test]
    fn collect_agent_usage_picks_real_event_out_of_mixed_kinds() {
        let events = vec![
            make_event(1, "tool", Some(r#"{"tool":"Bash","summary":"cargo test"}"#)),
            usage_event(
                2,
                Some(r#"{"models":{"claude-fable-5":{"outputTokens":1}}}"#),
            ),
            checklist_event(3, Some(r#"{"items":[{"text":"a","done":true}]}"#)),
            agent_usage_event(4, Some(AGENT_USAGE_FIXTURE)),
        ];

        let collected = collect_agent_usage(&events);

        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].agent_type, "elixir-implementer");
        assert_eq!(collected[0].model, "claude-sonnet-5");
    }

    #[test]
    fn aggregate_agent_usage_sums_a_single_invocation() {
        let events = collect_agent_usage(&[agent_usage_event(1, Some(AGENT_USAGE_FIXTURE))]);

        let totals = aggregate_agent_usage(&events);

        let key = (
            "elixir-implementer".to_string(),
            "claude-sonnet-5".to_string(),
        );
        let entry = totals.get(&key).expect("expected an entry");
        assert_eq!(totals.len(), 1);
        assert_eq!(entry.invocations, 1);
        assert_eq!(entry.output_tokens, 1143);
        assert_eq!(entry.input_tokens, 2);
        assert_eq!(entry.cache_read_input_tokens, 87519);
        assert_eq!(entry.cache_creation_input_tokens, 3012);
        assert_eq!(entry.total_tool_use_count, 38);
        assert_eq!(entry.duration_ms, 193659);
    }

    #[test]
    fn aggregate_agent_usage_sums_repeated_same_type_invocations() {
        let events = collect_agent_usage(&[
            agent_usage_event(
                1,
                Some(
                    r#"{"agentType":"elixir-implementer","model":"claude-sonnet-5","outputTokens":100,"totalToolUseCount":5,"durationMs":1000}"#,
                ),
            ),
            agent_usage_event(
                2,
                Some(
                    r#"{"agentType":"elixir-implementer","model":"claude-sonnet-5","outputTokens":200,"totalToolUseCount":7,"durationMs":2000}"#,
                ),
            ),
        ]);

        let totals = aggregate_agent_usage(&events);

        let key = (
            "elixir-implementer".to_string(),
            "claude-sonnet-5".to_string(),
        );
        let entry = totals.get(&key).expect("expected an entry");
        assert_eq!(totals.len(), 1);
        assert_eq!(entry.invocations, 2);
        assert_eq!(entry.output_tokens, 300);
        assert_eq!(entry.total_tool_use_count, 12);
        assert_eq!(entry.duration_ms, 3000);
    }

    #[test]
    fn aggregate_agent_usage_keeps_same_agent_type_under_two_models_separate() {
        let events = collect_agent_usage(&[
            agent_usage_event(
                1,
                Some(
                    r#"{"agentType":"general-purpose","model":"claude-haiku-5","outputTokens":10}"#,
                ),
            ),
            agent_usage_event(
                2,
                Some(
                    r#"{"agentType":"general-purpose","model":"claude-sonnet-5","outputTokens":20}"#,
                ),
            ),
        ]);

        let totals = aggregate_agent_usage(&events);

        assert_eq!(totals.len(), 2);
        let haiku_key = ("general-purpose".to_string(), "claude-haiku-5".to_string());
        let sonnet_key = ("general-purpose".to_string(), "claude-sonnet-5".to_string());
        assert_eq!(totals.get(&haiku_key).unwrap().output_tokens, 10);
        assert_eq!(totals.get(&sonnet_key).unwrap().output_tokens, 20);
    }

    #[test]
    fn aggregate_agent_usage_returns_empty_map_for_empty_input() {
        let totals = aggregate_agent_usage(&[]);
        assert!(totals.is_empty());
    }

    #[test]
    fn format_model_usage_returns_empty_vec_for_empty_map() {
        assert_eq!(
            format_model_usage(&ModelUsageMap::new()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn format_model_usage_omits_cost_column_when_none_present() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-fable-5".to_string(),
            ModelUsage {
                input_tokens: 146,
                output_tokens: 58564,
                cache_read_input_tokens: 6535803,
                cache_creation_input_tokens: 203983,
                cost_usd: None,
                estimated: false,
            },
        );

        let lines = format_model_usage(&map);
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains('$'));
        assert!(lines[0].contains("out 58.6k"));
        assert!(lines[0].contains("in 146"));
        assert!(lines[0].contains("cache-read 6.5M"));
        assert!(lines[0].contains("cache-write 204.0k"));
    }

    #[test]
    fn format_model_usage_renders_cost_and_total_when_present() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-fable-5".to_string(),
            ModelUsage {
                input_tokens: 146,
                output_tokens: 58564,
                cache_read_input_tokens: 6535803,
                cache_creation_input_tokens: 203983,
                cost_usd: Some(12.996),
                estimated: false,
            },
        );
        map.insert(
            "claude-sonnet-5".to_string(),
            ModelUsage {
                input_tokens: 150,
                output_tokens: 30722,
                cache_read_input_tokens: 5400000,
                cache_creation_input_tokens: 191000,
                cost_usd: Some(2.81),
                estimated: false,
            },
        );

        let lines = format_model_usage(&map);
        assert_eq!(
            lines.len(),
            3,
            "expected two model lines plus a total: {lines:?}"
        );
        assert!(lines[0].starts_with("claude-fable-5"));
        assert!(lines[0].contains("$13.00"));
        assert!(lines[1].starts_with("claude-sonnet-5"));
        assert!(lines[1].contains("$2.81"));
        assert_eq!(lines[2], format!("total{}${:.2}", " ".repeat(12), 15.806));
    }

    #[test]
    fn format_model_usage_marks_an_estimated_cost_and_total_with_a_tilde() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-sonnet-5".to_string(),
            ModelUsage {
                input_tokens: 0,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cost_usd: Some(3.00),
                estimated: true,
            },
        );

        let lines = format_model_usage(&map);
        assert_eq!(lines.len(), 2, "one model line plus a total: {lines:?}");
        assert!(
            lines[0].contains("~$3.00"),
            "estimated cost should be tilde-marked: {lines:?}"
        );
        assert!(
            lines[1].contains("~$3.00"),
            "total derived solely from an estimate should be tilde-marked too: {lines:?}"
        );
    }

    #[test]
    fn format_model_usage_marks_a_mixed_total_when_only_some_models_are_estimated() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-sonnet-5".to_string(),
            ModelUsage {
                cost_usd: Some(3.00),
                estimated: false,
                ..ModelUsage::default()
            },
        );
        map.insert(
            "claude-opus-5".to_string(),
            ModelUsage {
                cost_usd: Some(2.00),
                estimated: true,
                ..ModelUsage::default()
            },
        );

        let lines = format_model_usage(&map);
        let total_line = lines.last().unwrap();
        assert!(
            total_line.contains("~$5.00"),
            "a total mixing an estimate must not read as fully authoritative: {total_line}"
        );
    }

    #[test]
    fn estimate_missing_costs_fills_in_cost_for_priced_model_with_no_cost() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-sonnet-5".to_string(),
            ModelUsage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cost_usd: None,
                estimated: false,
            },
        );

        estimate_missing_costs(&mut map, &ClaudeRunner);

        let usage = &map["claude-sonnet-5"];
        assert_eq!(usage.cost_usd, Some(3.00));
        assert!(usage.estimated);
    }

    #[test]
    fn estimate_missing_costs_never_overwrites_an_authoritative_cost() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-sonnet-5".to_string(),
            ModelUsage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cost_usd: Some(999.0),
                estimated: false,
            },
        );

        estimate_missing_costs(&mut map, &ClaudeRunner);

        let usage = &map["claude-sonnet-5"];
        assert_eq!(
            usage.cost_usd,
            Some(999.0),
            "authoritative cost must survive untouched"
        );
        assert!(!usage.estimated);
    }

    #[test]
    fn estimate_missing_costs_leaves_unpriced_models_alone() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-unknown-model".to_string(),
            ModelUsage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cost_usd: None,
                estimated: false,
            },
        );

        estimate_missing_costs(&mut map, &ClaudeRunner);

        let usage = &map["claude-unknown-model"];
        assert_eq!(usage.cost_usd, None);
        assert!(!usage.estimated);
    }

    #[test]
    fn total_cost_usd_sums_authoritative_and_estimated_costs_alike() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-sonnet-5".to_string(),
            ModelUsage {
                input_tokens: 0,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cost_usd: Some(1.5),
                estimated: false,
            },
        );
        map.insert(
            "claude-opus-5".to_string(),
            ModelUsage {
                input_tokens: 0,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cost_usd: Some(2.5),
                estimated: true,
            },
        );

        assert_eq!(total_cost_usd(&map), Some(4.0));
    }

    #[test]
    fn total_cost_usd_is_none_when_no_entry_has_a_cost() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-sonnet-5".to_string(),
            ModelUsage {
                input_tokens: 1,
                output_tokens: 1,
                cache_read_input_tokens: 1,
                cache_creation_input_tokens: 1,
                cost_usd: None,
                estimated: false,
            },
        );

        assert_eq!(total_cost_usd(&map), None);
    }

    #[test]
    fn model_usage_is_estimated_is_true_when_any_entry_is_estimated() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-sonnet-5".to_string(),
            ModelUsage {
                cost_usd: Some(1.0),
                estimated: false,
                ..ModelUsage::default()
            },
        );
        map.insert(
            "claude-opus-5".to_string(),
            ModelUsage {
                cost_usd: Some(2.0),
                estimated: true,
                ..ModelUsage::default()
            },
        );

        assert!(model_usage_is_estimated(&map));
    }

    #[test]
    fn model_usage_is_estimated_is_false_when_every_entry_is_authoritative() {
        let mut map = ModelUsageMap::new();
        map.insert(
            "claude-sonnet-5".to_string(),
            ModelUsage {
                cost_usd: Some(1.0),
                estimated: false,
                ..ModelUsage::default()
            },
        );

        assert!(!model_usage_is_estimated(&map));
    }

    #[test]
    fn format_agent_usage_returns_empty_vec_for_empty_map() {
        assert_eq!(
            format_agent_usage(&std::collections::BTreeMap::new()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn format_agent_usage_renders_single_row() {
        let mut totals = std::collections::BTreeMap::new();
        totals.insert(
            (
                "elixir-implementer".to_string(),
                "claude-sonnet-5".to_string(),
            ),
            AgentUsageTotals {
                invocations: 3,
                output_tokens: 1143,
                input_tokens: 2,
                cache_read_input_tokens: 87519,
                cache_creation_input_tokens: 3012,
                total_tool_use_count: 38,
                duration_ms: 193659,
            },
        );

        let lines = format_agent_usage(&totals);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("elixir-implementer"));
        assert!(!lines[0].contains("claude-sonnet-5"));
        assert!(lines[0].contains("3x"));
        assert!(lines[0].contains("out 1.1k"));
        assert!(lines[0].contains("in 2"));
        assert!(lines[0].contains("cache-read 87.5k"));
        assert!(lines[0].contains("cache-write 3.0k"));
        assert!(lines[0].contains("tools 38"));
    }

    #[test]
    fn format_agent_usage_renders_multiple_rows_aligned() {
        let mut totals = std::collections::BTreeMap::new();
        totals.insert(
            ("Explore".to_string(), "claude-haiku-5".to_string()),
            AgentUsageTotals {
                invocations: 1,
                output_tokens: 10,
                input_tokens: 1,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                total_tool_use_count: 4,
                duration_ms: 100,
            },
        );
        totals.insert(
            (
                "elixir-implementer".to_string(),
                "claude-sonnet-5".to_string(),
            ),
            AgentUsageTotals {
                invocations: 3,
                output_tokens: 1143,
                input_tokens: 2,
                cache_read_input_tokens: 87519,
                cache_creation_input_tokens: 3012,
                total_tool_use_count: 38,
                duration_ms: 193659,
            },
        );

        let lines = format_agent_usage(&totals);
        assert_eq!(lines.len(), 2);
        // Both name columns padded to the same width before the detail text
        // starts, mirroring format_model_usage's alignment.
        let detail_start = |line: &str| line.find("1x,").or_else(|| line.find("3x,")).unwrap();
        assert_eq!(detail_start(&lines[0]), detail_start(&lines[1]));
    }

    #[test]
    fn format_agent_usage_expands_agent_type_with_two_models_into_two_lines() {
        let mut totals = std::collections::BTreeMap::new();
        totals.insert(
            ("general-purpose".to_string(), "claude-haiku-5".to_string()),
            AgentUsageTotals {
                invocations: 1,
                output_tokens: 10,
                input_tokens: 1,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                total_tool_use_count: 2,
                duration_ms: 50,
            },
        );
        totals.insert(
            ("general-purpose".to_string(), "claude-sonnet-5".to_string()),
            AgentUsageTotals {
                invocations: 1,
                output_tokens: 20,
                input_tokens: 2,
                cache_read_input_tokens: 5,
                cache_creation_input_tokens: 1,
                total_tool_use_count: 6,
                duration_ms: 75,
            },
        );

        let lines = format_agent_usage(&totals);
        assert_eq!(lines.len(), 2, "expected one line per model: {lines:?}");
        assert!(lines[0].starts_with("general-purpose (claude-haiku-5)"));
        assert!(lines[1].starts_with("general-purpose (claude-sonnet-5)"));
    }

    #[test]
    fn format_event_detail_renders_usage_compactly() {
        let rendered = format_event_detail(
            "usage",
            Some(
                r#"{"models":{"claude-fable-5":{"outputTokens":89200},"claude-sonnet-5":{"outputTokens":30700}}}"#,
            ),
            &ClaudeRunner,
        );
        assert_eq!(
            rendered,
            Some("fable-5 89.2k out / sonnet-5 30.7k out".to_string())
        );
    }

    #[test]
    fn format_event_detail_returns_none_for_malformed_usage_detail() {
        assert_eq!(
            format_event_detail("usage", Some("not json"), &ClaudeRunner),
            None
        );
    }

    #[test]
    fn latest_audit_for_ticket_is_scoped_to_the_given_key() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_audit(crate::runs::TEST_SCOPE, "PROJ-1", "ready", None)
            .unwrap();
        store
            .record_audit(crate::runs::TEST_SCOPE, "PROJ-2", "needs-work", None)
            .unwrap();

        let audit = store
            .latest_audit_for_ticket(None, "PROJ-2")
            .unwrap()
            .expect("expected an audit");
        assert_eq!(audit.ticket_key, "PROJ-2");
        assert_eq!(audit.verdict, "needs-work");
    }

    #[test]
    fn retro_verdict_round_trips_through_as_str_and_parse() {
        assert_eq!(RetroVerdict::Clean.as_str(), "clean");
        assert_eq!(RetroVerdict::parse("clean"), Some(RetroVerdict::Clean));
        assert_eq!(RetroVerdict::Defect.as_str(), "defect");
        assert_eq!(RetroVerdict::parse("defect"), Some(RetroVerdict::Defect));
        assert_eq!(RetroVerdict::parse("bogus"), None);
    }

    #[test]
    fn retro_severity_round_trips_through_as_str_and_parse() {
        assert_eq!(RetroSeverity::Minor.as_str(), "minor");
        assert_eq!(RetroSeverity::parse("minor"), Some(RetroSeverity::Minor));
        assert_eq!(RetroSeverity::Major.as_str(), "major");
        assert_eq!(RetroSeverity::parse("major"), Some(RetroSeverity::Major));
        assert_eq!(RetroSeverity::Critical.as_str(), "critical");
        assert_eq!(
            RetroSeverity::parse("critical"),
            Some(RetroSeverity::Critical)
        );
        assert_eq!(RetroSeverity::parse("bogus"), None);
    }

    #[test]
    fn latest_retro_for_ticket_returns_none_when_never_recorded() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(
            store
                .latest_retro_for_ticket(None, "PROJ-1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn record_retro_round_trips_clean_verdict() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();

        let retro = store
            .latest_retro_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected a retro");
        assert_eq!(retro.ticket_key, "PROJ-1");
        assert_eq!(retro.verdict, RetroVerdict::Clean);
        assert_eq!(retro.severity, None);
        assert_eq!(retro.notes, None);
        let re = Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
        assert!(
            re.is_match(&retro.recorded_at),
            "recorded_at {:?} did not match expected format",
            retro.recorded_at
        );
    }

    #[test]
    fn record_retro_round_trips_defect_with_severity_and_notes() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Defect,
                Some(RetroSeverity::Critical),
                Some("took down prod"),
            )
            .unwrap();

        let retro = store
            .latest_retro_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected a retro");
        assert_eq!(retro.verdict, RetroVerdict::Defect);
        assert_eq!(retro.severity, Some(RetroSeverity::Critical));
        assert_eq!(retro.notes.as_deref(), Some("took down prod"));
    }

    #[test]
    fn record_retro_rejects_defect_without_severity() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Defect,
                None,
                None,
            )
            .expect_err("should fail");
        assert!(matches!(err, RunStoreError::RetroSeverityRequired));
        assert!(
            store
                .latest_retro_for_ticket(None, "PROJ-1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn record_retro_rejects_clean_with_severity() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Clean,
                Some(RetroSeverity::Minor),
                None,
            )
            .expect_err("should fail");
        assert!(matches!(
            err,
            RunStoreError::RetroSeverityNotAllowedForClean
        ));
        assert!(
            store
                .latest_retro_for_ticket(None, "PROJ-1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn latest_retro_for_ticket_prefers_most_recently_recorded() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE ticket_retros SET recorded_at = '2000-01-01T00:00:00.000Z' WHERE ticket_key = 'PROJ-1'",
                [],
            )
            .unwrap();
        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Defect,
                Some(RetroSeverity::Major),
                Some("regressed later"),
            )
            .unwrap();

        let retro = store
            .latest_retro_for_ticket(None, "PROJ-1")
            .unwrap()
            .expect("expected a retro");
        assert_eq!(retro.verdict, RetroVerdict::Defect);
        assert_eq!(retro.notes.as_deref(), Some("regressed later"));
    }

    #[test]
    fn retro_verdicts_for_tickets_returns_current_verdict_per_key() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();
        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-2",
                RetroVerdict::Defect,
                Some(RetroSeverity::Minor),
                None,
            )
            .unwrap();
        // PROJ-3 never recorded -- should be absent from the result.

        let keys = vec![
            "PROJ-1".to_string(),
            "PROJ-2".to_string(),
            "PROJ-3".to_string(),
        ];
        let result = store.retro_verdicts_for_tickets(None, &keys).unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result["PROJ-1"].verdict, RetroVerdict::Clean);
        assert_eq!(result["PROJ-2"].verdict, RetroVerdict::Defect);
        assert!(!result.contains_key("PROJ-3"));
    }

    #[test]
    fn retro_verdicts_for_tickets_prefers_most_recent_per_key() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE ticket_retros SET recorded_at = '2000-01-01T00:00:00.000Z' WHERE ticket_key = 'PROJ-1'",
                [],
            )
            .unwrap();
        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Defect,
                Some(RetroSeverity::Critical),
                None,
            )
            .unwrap();

        let keys = vec!["PROJ-1".to_string()];
        let result = store.retro_verdicts_for_tickets(None, &keys).unwrap();

        assert_eq!(result["PROJ-1"].verdict, RetroVerdict::Defect);
    }

    #[test]
    fn retro_verdicts_for_tickets_returns_empty_map_for_empty_input() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let result = store.retro_verdicts_for_tickets(None, &[]).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn cost_by_retro_verdict_returns_both_buckets_even_when_empty() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let summary = store.cost_by_retro_verdict(None).unwrap();

        assert_eq!(summary.len(), 2);
        for row in &summary {
            assert_eq!(row.ticket_count, 0);
            assert_eq!(row.tickets_without_run, 0);
            assert_eq!(row.run_count, 0);
            assert_eq!(row.total_cost_usd, None);
            assert_eq!(row.avg_cost_usd, None);
        }
    }

    #[test]
    fn cost_by_retro_verdict_sums_cost_per_bucket_and_excludes_ticket_with_no_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        // PROJ-1: clean, one run with cost.
        let run1 = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                run1,
                &FinishRun {
                    status: RunStatus::Done,
                    cost_usd: Some(5.0),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();

        // PROJ-2: defect, two runs with cost.
        let run2 = store.start_run(&start_params("PROJ-2")).unwrap();
        store
            .finish_run(
                run2,
                &FinishRun {
                    status: RunStatus::Done,
                    cost_usd: Some(10.0),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        let run3 = store.start_run(&start_params("PROJ-2")).unwrap();
        store
            .finish_run(
                run3,
                &FinishRun {
                    status: RunStatus::Done,
                    cost_usd: Some(20.0),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-2",
                RetroVerdict::Defect,
                Some(RetroSeverity::Major),
                None,
            )
            .unwrap();

        // PROJ-3: defect, but no run at all -- must not count as $0.
        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-3",
                RetroVerdict::Defect,
                Some(RetroSeverity::Minor),
                None,
            )
            .unwrap();

        let summary = store.cost_by_retro_verdict(None).unwrap();

        let clean = summary
            .iter()
            .find(|s| s.verdict == RetroVerdict::Clean)
            .unwrap();
        assert_eq!(clean.ticket_count, 1);
        assert_eq!(clean.tickets_without_run, 0);
        assert_eq!(clean.run_count, 1);
        assert_eq!(clean.total_cost_usd, Some(5.0));

        let defect = summary
            .iter()
            .find(|s| s.verdict == RetroVerdict::Defect)
            .unwrap();
        assert_eq!(defect.ticket_count, 2);
        assert_eq!(defect.tickets_without_run, 1);
        assert_eq!(defect.run_count, 2);
        assert_eq!(defect.total_cost_usd, Some(30.0));
        assert_eq!(defect.avg_cost_usd, Some(15.0));
    }

    #[test]
    fn cost_by_retro_verdict_respects_kind_filter() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let lane_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                lane_id,
                &FinishRun {
                    status: RunStatus::Done,
                    cost_usd: Some(5.0),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let audit_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "audit".to_string(),
                worktree: "/tmp/wt2".to_string(),
                branch: None,
                pid: None,
                kind: "audit".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .finish_run(
                audit_id,
                &FinishRun {
                    status: RunStatus::Done,
                    cost_usd: Some(1.0),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-1",
                RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();

        let lane_only = store.cost_by_retro_verdict(Some("lane")).unwrap();
        let clean = lane_only
            .iter()
            .find(|s| s.verdict == RetroVerdict::Clean)
            .unwrap();
        assert_eq!(clean.run_count, 1);
        assert_eq!(clean.total_cost_usd, Some(5.0));
    }

    // --- memory footprint (GitHub issue #66) ---

    fn start_lane_with_pid(store: &RunStore, ticket: &str, pid: Option<u32>) -> i64 {
        store
            .start_run(&StartRun {
                pid,
                ..start_params(ticket)
            })
            .unwrap()
    }

    #[test]
    fn record_footprint_keeps_the_peak_and_the_latest_sample() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "PROJ-1", Some(1));

        store.record_footprint(id, 300).unwrap();
        store.record_footprint(id, 900).unwrap();
        store.record_footprint(id, 500).unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.mem_peak_bytes, Some(900));
        assert_eq!(run.mem_current_bytes, Some(500));
        let summary = &store.list_runs().unwrap()[0];
        assert_eq!(summary.mem_peak_bytes, Some(900));
        assert_eq!(summary.mem_current_bytes, Some(500));
    }

    #[test]
    fn record_footprint_does_not_bump_the_heartbeat() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "PROJ-1", Some(1));

        store.record_footprint(id, 300).unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.heartbeat_at, None);
    }

    #[test]
    fn record_footprint_on_an_unknown_run_is_an_error() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        assert!(matches!(
            store.record_footprint(99, 1),
            Err(RunStoreError::RunNotFound(99))
        ));
    }

    #[test]
    fn sample_footprints_measures_running_runs_with_a_pid_only() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let live = start_lane_with_pid(&store, "PROJ-1", Some(11));
        let gone = start_lane_with_pid(&store, "PROJ-2", Some(22));
        let pidless = start_lane_with_pid(&store, "PROJ-3", None);
        let finished = start_lane_with_pid(&store, "PROJ-4", Some(11));
        store
            .finish_run(
                finished,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let sampled = store
            .sample_footprints(&|pid| (pid == 11).then_some(4096))
            .unwrap();

        assert_eq!(sampled, 1);
        let mem = |id| store.run_by_id(id).unwrap().unwrap().mem_peak_bytes;
        assert_eq!(mem(live), Some(4096));
        assert_eq!(mem(gone), None);
        assert_eq!(mem(pidless), None);
        assert_eq!(mem(finished), None);
    }

    #[test]
    fn update_agent_repo_stamps_the_estimate_key() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "PROJ-1", None);

        store.update_agent_repo(id, "opencode", "lemma").unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.agent.as_deref(), Some("opencode"));
        assert_eq!(run.repo.as_deref(), Some("lemma"));
    }

    #[test]
    fn update_agent_restamps_only_the_agent() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "PROJ-1", None);
        store.update_agent_repo(id, "claude", "lemma").unwrap();

        store.update_agent(id, "opencode").unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.agent.as_deref(), Some("opencode"));
        assert_eq!(run.repo.as_deref(), Some("lemma"));
        assert!(matches!(
            store.update_agent(id + 100, "opencode"),
            Err(RunStoreError::RunNotFound(_))
        ));
    }

    #[test]
    fn update_ticket_restamps_the_rows_ticket() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "new-ticket", None);

        store.update_ticket(id, "GH-7").unwrap();

        assert_eq!(store.run_by_id(id).unwrap().unwrap().ticket, "GH-7");
    }

    #[test]
    fn update_ticket_errors_for_a_missing_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store.update_ticket(99, "GH-7").unwrap_err();

        assert!(matches!(err, RunStoreError::RunNotFound(99)));
    }

    // --- repo root (GitHub issue #82, ADR-0009 decision 5) ---

    #[test]
    fn update_repo_root_stamps_the_main_checkout_path() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "PROJ-1", None);

        store
            .update_repo_root(id, "/home/me/Projects/lemma")
            .unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.repo_root.as_deref(), Some("/home/me/Projects/lemma"));
    }

    #[test]
    fn repo_root_is_none_for_an_unstamped_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "PROJ-1", None);

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.repo_root, None);
    }

    // --- overview_runs (GitHub issue #82) ---

    /// Backdates run `id`'s timestamps by whole hours (`None` leaves a
    /// column as is), so age-derived fields are distinguishable in tests.
    fn backdate(store: &RunStore, id: i64, started_h: i64, ended_h: Option<i64>) {
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1),
                                 heartbeat_at = NULL
                 WHERE id = ?2",
                params![format!("-{started_h} hours"), id],
            )
            .unwrap();
        if let Some(h) = ended_h {
            store
                .conn
                .execute(
                    "UPDATE runs SET ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1)
                     WHERE id = ?2",
                    params![format!("-{h} hours"), id],
                )
                .unwrap();
        }
    }

    #[test]
    fn overview_runs_lists_every_scope_newest_first() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let older = store
            .start_run(&StartRun {
                scope: "gh:me/a".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();
        let newer = store
            .start_run(&StartRun {
                scope: "gh:me/b".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();

        let runs = store.overview_runs().unwrap();

        let ids: Vec<_> = runs.iter().map(|r| (r.id, r.scope.as_str())).collect();
        assert_eq!(ids, vec![(newer, "gh:me/b"), (older, "gh:me/a")]);
    }

    /// Insert `count` finished lane runs on tickets `OLD-1..=OLD-count`, all
    /// started and ended `days_ago` days ago, each with one event, in one
    /// statement so a test can seed thousands quickly.
    fn seed_old_runs(store: &RunStore, count: i64, days_ago: i64) {
        store
            .conn
            .execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
                 INSERT INTO runs (ticket, lane, status, worktree, started_at, ended_at, scope, kind)
                 SELECT 'OLD-' || i, 'backend', 'failed', '/tmp/wt',
                        strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-{days_ago} days'),
                        strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-{days_ago} days'),
                        '{scope}', 'lane'
                 FROM n;
                 INSERT INTO run_events (run_id, at, kind)
                 SELECT id, started_at, 'start' FROM runs WHERE ticket LIKE 'OLD-%';",
                scope = crate::runs::TEST_SCOPE,
            ))
            .unwrap();
    }

    #[test]
    fn active_overview_runs_skips_thousands_of_old_runs() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        seed_old_runs(&store, 3000, 30);
        let recent = start_lane_with_pid(&store, "GH-1", None);
        store
            .finish_run(
                recent,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        let running = start_lane_with_pid(&store, "GH-2", None);

        let ids: Vec<i64> = store
            .active_overview_runs(overview::ACTIVE_SCOPE_WINDOW_SECS)
            .unwrap()
            .iter()
            .map(|run| run.id)
            .collect();

        assert_eq!(ids, vec![running, recent]);
    }

    #[test]
    fn active_overview_runs_keeps_a_live_run_however_old() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let hibernated = start_lane_with_pid(&store, "GH-1", None);
        store
            .conn
            .execute(
                "UPDATE runs SET status = 'hibernated',
                    started_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-30 days')
                 WHERE id = ?1",
                params![hibernated],
            )
            .unwrap();

        let runs = store
            .active_overview_runs(overview::ACTIVE_SCOPE_WINDOW_SECS)
            .unwrap();

        assert_eq!(
            runs.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![hibernated]
        );
    }

    #[test]
    fn active_overview_runs_keeps_every_run_of_an_active_ticket() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let old_attempt = start_lane_with_pid(&store, "GH-1", None);
        store
            .finish_run(
                old_attempt,
                &FinishRun {
                    status: RunStatus::Failed,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        store.backdate_end_for_tests(old_attempt, 30);
        let retry = start_lane_with_pid(&store, "GH-1", None);

        let ids: Vec<i64> = store
            .active_overview_runs(overview::ACTIVE_SCOPE_WINDOW_SECS)
            .unwrap()
            .iter()
            .map(|run| run.id)
            .collect();

        assert_eq!(ids, vec![retry, old_attempt]);
    }

    #[test]
    fn active_overview_runs_matches_tickets_within_their_scope() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let stale = store
            .start_run(&StartRun {
                scope: "gh:me/a".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();
        store
            .finish_run(
                stale,
                &FinishRun {
                    status: RunStatus::Failed,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        store.backdate_end_for_tests(stale, 30);
        let live = store
            .start_run(&StartRun {
                scope: "gh:me/b".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();

        let ids: Vec<i64> = store
            .active_overview_runs(overview::ACTIVE_SCOPE_WINDOW_SECS)
            .unwrap()
            .iter()
            .map(|run| run.id)
            .collect();

        assert_eq!(ids, vec![live]);
    }

    #[test]
    fn overview_runs_carries_the_routing_fields() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "GH-7", None);
        store.update_repo_root(id, "/src/proj").unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Review,
                    pr_url: Some("https://github.com/me/proj/pull/9".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let run = &store.overview_runs().unwrap()[0];

        assert_eq!(run.ticket, "GH-7");
        assert_eq!(run.kind, "lane");
        assert_eq!(run.status, RunStatus::Review);
        assert_eq!(run.worktree, "/tmp/wt");
        assert_eq!(run.repo_root.as_deref(), Some("/src/proj"));
        assert_eq!(
            run.pr_url.as_deref(),
            Some("https://github.com/me/proj/pull/9")
        );
        assert_eq!(
            run.heartbeat_age_secs, None,
            "an ended run has no heartbeat age"
        );
    }

    #[test]
    fn overview_runs_carries_the_session_id_and_no_chat_signal() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "GH-7", None);
        store.update_session_id(id, "sess-1").unwrap();

        let run = &store.overview_runs().unwrap()[0];

        assert_eq!(run.session_id.as_deref(), Some("sess-1"));
        assert!(!run.awaiting_reply, "only the overview loader sets it");
    }

    #[test]
    fn overview_runs_carries_the_tmux_session() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let hosted = start_lane_with_pid(&store, "GH-7", None);
        store.update_tmux_session(hosted, "tm-proj-gh-7").unwrap();
        start_lane_with_pid(&store, "GH-8", None);

        let runs = store.overview_runs().unwrap();
        let session_of = |ticket: &str| {
            runs.iter()
                .find(|run| run.ticket == ticket)
                .and_then(|run| run.tmux_session.clone())
        };

        assert_eq!(session_of("GH-7").as_deref(), Some("tm-proj-gh-7"));
        assert_eq!(session_of("GH-8"), None, "a headless run has none");
    }

    #[test]
    fn overview_runs_carries_the_latest_auto_review_round_detail() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store
            .start_run(&StartRun {
                kind: "auto-review".to_string(),
                ..start_params("GH-1")
            })
            .unwrap();
        let plain = start_lane_with_pid(&store, "GH-2", None);
        store
            .add_event(id, "auto_review_round", Some("1/2 fix"))
            .unwrap();
        store
            .add_event(id, "auto_review_round", Some("1/2 fix-failed"))
            .unwrap();

        let runs = store.overview_runs().unwrap();

        let round = runs.iter().find(|r| r.id == id).unwrap();
        assert_eq!(round.auto_review_round.as_deref(), Some("1/2 fix-failed"));
        let plain = runs.iter().find(|r| r.id == plain).unwrap();
        assert_eq!(plain.auto_review_round, None);
    }

    #[test]
    fn latest_round_runs_returns_the_newest_run_per_ticket_with_its_round() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let auto_review = |ticket: &str, scope: &str| StartRun {
            kind: "auto-review".to_string(),
            scope: scope.to_string(),
            pid: Some(42),
            ..start_params(ticket)
        };
        let capped = store.start_run(&auto_review("GH-1", "me/proj")).unwrap();
        store
            .add_event(capped, "auto_review_round", Some("3/3 capped"))
            .unwrap();
        store.flag_for_review(capped).unwrap();
        let newer = store.start_run(&auto_review("GH-1", "me/proj")).unwrap();
        store
            .add_event(newer, "auto_review_round", Some("1/3 fix"))
            .unwrap();
        store
            .add_event(newer, "auto_review_round", Some("1/3 clean"))
            .unwrap();
        let interactive = store.start_run(&auto_review("GH-2", "me/proj")).unwrap();
        store
            .add_event(interactive, "auto_review_loop_pid", Some("4242"))
            .unwrap();
        store.start_run(&auto_review("GH-3", "other/repo")).unwrap();
        store
            .start_run(&StartRun {
                scope: "me/proj".to_string(),
                ..start_params("GH-4")
            })
            .unwrap();

        let mut runs = store
            .latest_round_runs(Some("me/proj"), "auto-review")
            .unwrap();
        runs.sort_by(|a, b| a.ticket.cmp(&b.ticket));

        assert_eq!(
            runs,
            vec![
                RoundRun {
                    ticket: "GH-1".to_string(),
                    status: RunStatus::Running,
                    pid: Some(42),
                    loop_pid: None,
                    round: Some("1/3 clean".to_string()),
                },
                RoundRun {
                    ticket: "GH-2".to_string(),
                    status: RunStatus::Running,
                    pid: Some(42),
                    loop_pid: Some(4242),
                    round: None,
                },
            ],
            "the older capped GH-1 run must not beat the newer clean one"
        );
    }

    #[test]
    fn overview_runs_carries_the_latest_review_import_detail() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "GH-1", None);
        let plain = start_lane_with_pid(&store, "GH-2", None);
        store
            .add_event(id, "review_import", Some("2 imported"))
            .unwrap();
        store.add_event(id, "review_import", Some("fix")).unwrap();

        let runs = store.overview_runs().unwrap();

        let imported = runs.iter().find(|r| r.id == id).unwrap();
        assert_eq!(imported.review_import.as_deref(), Some("fix"));
        let plain = runs.iter().find(|r| r.id == plain).unwrap();
        assert_eq!(plain.review_import, None);
    }

    #[test]
    fn overview_runs_flags_a_run_with_a_pr_closed_event() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let closed = start_lane_with_pid(&store, "GH-1", None);
        let open = start_lane_with_pid(&store, "GH-2", None);
        store
            .add_event(closed, "pr_closed", Some(r#"{"reason":"merged"}"#))
            .unwrap();

        let runs = store.overview_runs().unwrap();

        assert!(runs.iter().find(|r| r.id == closed).unwrap().pr_closed);
        assert!(!runs.iter().find(|r| r.id == open).unwrap().pr_closed);
    }

    #[test]
    fn overview_runs_ages_a_running_run_from_its_start() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "GH-1", None);
        backdate(&store, id, 2, None);

        let run = &store.overview_runs().unwrap()[0];

        assert!(!run.awaiting_input);
        assert!(
            (7190..=7210).contains(&run.state_age_secs),
            "{}",
            run.state_age_secs
        );
        assert!(run.heartbeat_age_secs.is_some_and(|age| age >= 7190));
    }

    #[test]
    fn overview_runs_ages_an_ended_run_from_its_end() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "GH-1", None);
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Failed,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        backdate(&store, id, 5, Some(1));

        let run = &store.overview_runs().unwrap()[0];

        assert!(
            (3590..=3610).contains(&run.state_age_secs),
            "{}",
            run.state_age_secs
        );
    }

    #[test]
    fn overview_runs_ages_an_awaiting_run_from_its_await_event() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = start_lane_with_pid(&store, "GH-1", None);
        store.add_event(id, "await", None).unwrap();
        backdate(&store, id, 3, None);

        let run = &store.overview_runs().unwrap()[0];

        assert!(run.awaiting_input);
        assert!(run.state_age_secs < 60, "{}", run.state_age_secs);
    }

    #[test]
    fn update_repo_root_rejects_an_unknown_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = store.update_repo_root(999, "/repo").unwrap_err();
        assert!(matches!(err, RunStoreError::RunNotFound(999)));
    }

    fn finished_lane_with_peak(store: &RunStore, agent: &str, repo: &str, peak: u64) -> i64 {
        let id = start_lane_with_pid(store, "PROJ-1", Some(1));
        store.update_agent_repo(id, agent, repo).unwrap();
        store.record_footprint(id, peak).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        id
    }

    #[test]
    fn lane_peak_estimate_is_the_largest_recent_peak_for_the_agent_and_repo() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        finished_lane_with_peak(&store, "opencode", "lemma", 2_000);
        finished_lane_with_peak(&store, "opencode", "lemma", 3_000);
        finished_lane_with_peak(&store, "claude", "lemma", 9_000);
        finished_lane_with_peak(&store, "opencode", "other", 9_000);

        assert_eq!(
            store.lane_peak_estimate("opencode", "lemma").unwrap(),
            Some(3_000)
        );
        assert_eq!(store.lane_peak_estimate("claude", "nowhere").unwrap(), None);
    }

    #[test]
    fn lane_peak_estimate_only_looks_at_the_most_recent_runs() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let old = finished_lane_with_peak(&store, "claude", "tskmstr", 50_000);
        store
            .conn
            .execute(
                "UPDATE runs SET started_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1",
                params![old],
            )
            .unwrap();
        for _ in 0..LANE_ESTIMATE_WINDOW {
            finished_lane_with_peak(&store, "claude", "tskmstr", 1_000);
        }

        assert_eq!(
            store.lane_peak_estimate("claude", "tskmstr").unwrap(),
            Some(1_000)
        );
    }

    #[test]
    fn running_lanes_lists_only_running_lane_kind_runs() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let running = start_lane_with_pid(&store, "PROJ-1", Some(1));
        store
            .update_agent_repo(running, "claude", "tskmstr")
            .unwrap();
        store.record_footprint(running, 700).unwrap();
        finished_lane_with_peak(&store, "claude", "tskmstr", 900);
        store
            .start_run(&StartRun {
                kind: "review-watch".to_string(),
                ..start_params("PROJ-2")
            })
            .unwrap();

        let lanes = store.running_lanes().unwrap();

        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].id, running);
        assert_eq!(lanes[0].agent.as_deref(), Some("claude"));
        assert_eq!(lanes[0].repo.as_deref(), Some("tskmstr"));
        assert_eq!(lanes[0].mem_peak_bytes, Some(700));
        assert_eq!(lanes[0].mem_current_bytes, Some(700));
        assert_eq!(lanes[0].pid, Some(1));
    }

    #[test]
    fn running_lane_tickets_counts_only_the_scope_s_own_lanes() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let scoped = |ticket: &str, scope: &str, kind: &str| {
            store
                .start_run(&StartRun {
                    scope: scope.to_string(),
                    kind: kind.to_string(),
                    ..start_params(ticket)
                })
                .unwrap()
        };
        scoped("GH-1", "github:jowi-dev/tskmstr", "lane");
        scoped("AX-809", "jira:AX", "lane");
        scoped("GH-2", LEGACY_UNSCOPED, "lane");
        scoped("GH-3", "github:jowi-dev/tskmstr", "audit");
        let ended = scoped("GH-4", "github:jowi-dev/tskmstr", "lane");
        finish_done(&store, ended);

        assert_eq!(
            store
                .running_lane_tickets("github:jowi-dev/tskmstr")
                .unwrap(),
            vec!["GH-1"]
        );
        assert_eq!(
            store.running_lane_tickets("jira:AX").unwrap(),
            vec!["AX-809"]
        );
    }

    #[test]
    fn is_unscoped_covers_empty_and_the_legacy_sentinel_only() {
        assert!(is_unscoped(""));
        assert!(is_unscoped(LEGACY_UNSCOPED));
        assert!(!is_unscoped("github:o/r"));
    }

    /// GitHub issue #263: an empty scope would read as "some project, no
    /// telling which", so the store refuses to write one.
    #[test]
    fn writes_with_an_empty_scope_are_refused() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let empty = |result: Result<(), RunStoreError>| {
            assert!(
                matches!(result, Err(RunStoreError::EmptyScope)),
                "{result:?}"
            );
        };

        empty(
            store
                .start_run(&StartRun {
                    scope: String::new(),
                    ..start_params("GH-3")
                })
                .map(|_| ()),
        );
        empty(store.record_audit("", "GH-3", "ready", None));
        empty(store.record_retro("", "GH-3", RetroVerdict::Clean, None, None));
        empty(store.set_ticket_rank("", "GH-3", 1.0));
        empty(
            store
                .record_session_archive(&archive("", "GH-3", "w", "/p"))
                .map(|_| ()),
        );
        assert!(store.all_runs().unwrap().is_empty());
    }

    /// GitHub issue #263: an empty scope is not a wildcard. No code path
    /// writes one any more, so the rows are inserted directly, standing in
    /// for a database a migration somehow missed.
    #[test]
    fn an_empty_scope_row_matches_no_scoped_lookup() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store
            .conn
            .execute_batch(
                "INSERT INTO runs (ticket, lane, status, worktree, started_at, scope, kind, pr_url)
                 VALUES ('GH-3', 'a', 'running', '/wt', '2026-08-01T00:00:00.000Z', '', 'lane', NULL),
                        ('GH-3', 'a', 'done', '/wt', '2026-07-01T00:00:00.000Z', '', 'lane', 'u');
                 INSERT INTO ticket_audits (ticket_key, verdict, audited_at, scope)
                 VALUES ('GH-3', 'ready', '2026-08-01T00:00:00.000Z', '');
                 INSERT INTO ticket_retros (ticket_key, verdict, recorded_at, scope)
                 VALUES ('GH-3', 'clean', '2026-08-01T00:00:00.000Z', '');
                 INSERT INTO ticket_rank (scope, ticket_key, rank) VALUES ('', 'GH-3', 1.0);
                 INSERT INTO session_archives (scope, ticket, session, window, path, captured_at)
                 VALUES ('', 'GH-3', 's', 'w', '/p', '2026-08-01T00:00:00.000Z');",
            )
            .unwrap();
        let scope = "github:o/new";
        let some = Some(scope);

        assert!(store.latest_run_for_ticket(some, "GH-3").unwrap().is_none());
        assert!(store.runs_for_ticket(some, "GH-3").unwrap().is_empty());
        assert!(
            store
                .latest_finished_run_for_ticket_kind(some, "GH-3", "lane")
                .unwrap()
                .is_none()
        );
        assert!(store.list_runs_filtered(some, None).unwrap().is_empty());
        assert!(store.latest_round_runs(some, "lane").unwrap().is_empty());
        assert!(store.running_lane_tickets(scope).unwrap().is_empty());
        assert!(
            store
                .latest_audit_for_ticket(some, "GH-3")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .latest_retro_for_ticket(some, "GH-3")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .retro_verdicts_for_tickets(some, &["GH-3".to_string()])
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .session_archives_for_ticket(some, "GH-3")
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.ticket_rank(scope, "GH-3").unwrap(), None);
        assert!(store.all_ticket_ranks(scope).unwrap().is_empty());
    }

    fn start_kind(store: &RunStore, kind: &str, agent: &str, repo: &str) -> i64 {
        let id = store
            .start_run(&StartRun {
                kind: kind.to_string(),
                ..start_params("PROJ-1")
            })
            .unwrap();
        store.update_agent_repo(id, agent, repo).unwrap();
        id
    }

    fn finish_done(store: &RunStore, id: i64) {
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn peak_estimate_keys_on_kind_as_well_as_agent_and_repo() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        finished_lane_with_peak(&store, "claude", "tskmstr", 3_000);
        let audit = start_kind(&store, "audit", "claude", "tskmstr");
        store.record_footprint(audit, 800).unwrap();
        finish_done(&store, audit);

        assert_eq!(
            store.peak_estimate("lane", "claude", "tskmstr").unwrap(),
            Some(3_000)
        );
        assert_eq!(
            store.peak_estimate("audit", "claude", "tskmstr").unwrap(),
            Some(800)
        );
        assert_eq!(
            store.peak_estimate("create", "claude", "tskmstr").unwrap(),
            None
        );
    }

    #[test]
    fn running_agents_lists_every_running_agent_kind_but_not_review_watch() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut expected = Vec::new();
        for kind in AGENT_KINDS {
            expected.push((
                start_kind(&store, kind, "claude", "tskmstr"),
                kind.to_string(),
            ));
        }
        start_kind(&store, "review-watch", "claude", "tskmstr");
        let finished = start_kind(&store, "audit", "claude", "tskmstr");
        finish_done(&store, finished);

        let running: Vec<(i64, String)> = store
            .running_agents()
            .unwrap()
            .into_iter()
            .map(|run| (run.id, run.kind))
            .collect();

        assert_eq!(running, expected);
        assert_eq!(
            AGENT_KINDS,
            &[
                "lane",
                "review-fix",
                "auto-review",
                "audit",
                "create",
                "bugbot-cleanup",
                "merge-conflict",
                "setup",
                "walkthrough",
                "coordinator"
            ]
        );
    }

    // --- tm runs watch loading (GitHub issue #290) ---

    /// Insert `count` runs with `status` on tickets `{prefix}-1..=count`,
    /// all started and ended `days_ago` days ago, each with one `checklist`
    /// event, in one statement so a test can seed thousands quickly.
    fn seed_ended_runs(store: &RunStore, prefix: &str, status: &str, count: i64, days_ago: i64) {
        store
            .conn
            .execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
                 INSERT INTO runs (ticket, lane, status, worktree, started_at, ended_at, scope, kind)
                 SELECT '{prefix}-' || i, 'backend', '{status}', '/tmp/wt',
                        strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-{days_ago} days'),
                        strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-{days_ago} days'),
                        '{scope}', 'lane'
                 FROM n;
                 INSERT INTO run_events (run_id, at, kind, detail)
                 SELECT id, started_at, 'checklist', '{{\"items\":[]}}'
                   FROM runs WHERE ticket LIKE '{prefix}-%';",
                scope = TEST_SCOPE,
            ))
            .unwrap();
    }

    fn finish_as(store: &RunStore, id: i64, status: RunStatus) {
        store
            .finish_run(
                id,
                &FinishRun {
                    status,
                    ..FinishRun::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn watch_runs_skips_thousands_of_long_finished_runs() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        seed_ended_runs(&store, "OLD", "done", 3000, 30);
        seed_ended_runs(&store, "WAIT", "blocked", 1, 30);
        let recent = start_lane_with_pid(&store, "GH-1", None);
        finish_as(&store, recent, RunStatus::Done);
        start_lane_with_pid(&store, "GH-2", None);

        let tickets: Vec<String> = store
            .watch_runs(WATCH_FINISHED_WINDOW_SECS, WATCH_FINISHED_LIMIT)
            .unwrap()
            .into_iter()
            .map(|run| run.ticket)
            .collect();

        assert_eq!(tickets, vec!["GH-2", "WAIT-1", "GH-1"]);
    }

    #[test]
    fn watch_runs_keeps_only_the_newest_finished_runs_up_to_the_limit() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let oldest = start_lane_with_pid(&store, "GH-1", None);
        finish_as(&store, oldest, RunStatus::Failed);
        backdate(&store, oldest, 3, Some(2));
        let middle = start_lane_with_pid(&store, "GH-2", None);
        finish_as(&store, middle, RunStatus::Interrupted);
        backdate(&store, middle, 2, Some(1));
        let newest = start_lane_with_pid(&store, "GH-3", None);
        finish_as(&store, newest, RunStatus::Done);

        let ids: Vec<i64> = store
            .watch_runs(WATCH_FINISHED_WINDOW_SECS, 2)
            .unwrap()
            .into_iter()
            .map(|run| run.id)
            .collect();

        assert_eq!(ids, vec![newest, middle]);
    }

    #[test]
    fn latest_checklists_returns_each_runs_newest_checklist_that_parses() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let first = start_lane_with_pid(&store, "GH-1", None);
        let second = start_lane_with_pid(&store, "GH-2", None);
        let unasked = start_lane_with_pid(&store, "GH-3", None);
        let bare = start_lane_with_pid(&store, "GH-4", None);
        let item =
            |text: &str, done: bool| format!(r#"{{"items":[{{"text":"{text}","done":{done}}}]}}"#);
        store
            .add_event(first, "checklist", Some(&item("old", false)))
            .unwrap();
        store
            .add_event(first, "checklist", Some(&item("new", true)))
            .unwrap();
        store
            .add_event(second, "checklist", Some(&item("good", false)))
            .unwrap();
        store
            .add_event(second, "checklist", Some("not json"))
            .unwrap();
        store
            .add_event(unasked, "checklist", Some(&item("skip", false)))
            .unwrap();
        store.add_event(bare, "start", None).unwrap();

        let checklists = store.latest_checklists(&[first, second, bare]).unwrap();

        assert_eq!(checklists.len(), 2);
        assert_eq!(checklists[&first].items[0].text, "new");
        assert!(checklists[&first].items[0].done);
        assert_eq!(checklists[&second].items[0].text, "good");
    }

    #[test]
    fn latest_checklists_of_no_runs_is_empty() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        assert!(store.latest_checklists(&[]).unwrap().is_empty());
    }
}
