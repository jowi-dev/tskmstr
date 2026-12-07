//! `tm runs`, `tm runs start`, and `tm runs finish`.
//!
//! Thin wrappers around [`crate::runs::RunStore`] that format its output for
//! the terminal. `start` and `finish` are meant to be invoked by a runner
//! (or its hooks) rather than typed interactively, so `start` prints only
//! the bare run id — easy for a shell to capture into a variable.

use std::io::Write;
use std::path::Path;

use thiserror::Error;

use crate::agent::AgentRunner;
use crate::runs::session::{SessionEnv, register_session};
use crate::runs::{
    FinishRun, Run, RunEvent, RunStatus, RunStore, RunStoreError, RunSummary, StartRun,
};

/// `tm runs kill-safety <SESSION>`: classify how dangerous killing tmux
/// session `session` would be, for the session picker's kill confirmation
/// (GitHub issue #26, consumed by devtools#15).
///
/// Output contract (pinned in
/// `docs/decisions/0005-kill-safety-classification.md`): the first stdout
/// line is exactly one of `live-run`, `root-session`, `safe`, or `unknown`;
/// the second is a human-readable reason. A non-zero exit (a broken runs
/// DB) means the caller should treat the session as `unknown`.
pub fn kill_safety(
    store: &RunStore,
    tmux: &dyn crate::work::tmux::TmuxOps,
    gh: &dyn crate::github::gh_cli::GhCli,
    pid_alive: &dyn Fn(u32) -> bool,
    session: &str,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    let verdict = crate::work::kill_safety::classify_session(session, store, tmux, gh, pid_alive)?;
    writeln!(out, "{}", verdict.tier.as_str())?;
    writeln!(out, "{}", verdict.detail)?;
    Ok(())
}

/// `tm runs reap`: mark abandoned runs (dead pid, killed tmux session,
/// stale heartbeat) as terminal — see [`RunStore::reap`] for the exact
/// rules.
///
/// Prints `Reaped run {id} ({ticket}): {reason}` for each reaped run, or
/// `Nothing to reap.` when none qualified.
pub fn reap(
    store: &RunStore,
    stale_after_mins: u64,
    pid_alive: &dyn Fn(u32) -> bool,
    session_alive: &dyn Fn(&str) -> bool,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    let reaped = store.reap(stale_after_mins, pid_alive, session_alive)?;

    if reaped.is_empty() {
        writeln!(out, "Nothing to reap.")?;
        return Ok(());
    }

    for run in &reaped {
        writeln!(
            out,
            "Reaped run {} ({}): {}",
            run.id,
            run.ticket,
            run.reason.as_str()
        )?;
    }
    Ok(())
}

/// The idle-hibernation half of `tm runs reap` (GitHub issue #64): stop
/// interactive runs idle past `idle_mins` via
/// [`crate::work::hibernate::sweep_idle`], printing `Hibernated run {id}
/// ({ticket}): idle past {idle_mins}m` for each. Prints nothing when none
/// qualified (the reap half already reports its own nothing-to-do line), and
/// is a no-op when `idle_mins` is `0`.
pub fn hibernate_idle(
    store: &RunStore,
    tmux: &dyn crate::work::tmux::TmuxOps,
    idle_mins: u64,
    pid_alive: &dyn Fn(u32) -> bool,
    kill_pid: &dyn Fn(u32),
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    for run in crate::work::hibernate::sweep_idle(store, tmux, idle_mins, pid_alive, kill_pid)? {
        writeln!(
            out,
            "Hibernated run {} ({}): idle past {idle_mins}m",
            run.id, run.ticket
        )?;
    }
    Ok(())
}

/// Errors surfaced by `tm runs` subcommands.
#[derive(Debug, Error)]
pub enum RunsCliError {
    /// A [`RunStore`] operation failed.
    #[error(transparent)]
    Store(#[from] RunStoreError),

    /// Writing output failed.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// `--detail` was given but isn't valid JSON.
    #[error("--detail is not valid JSON: {0}")]
    InvalidDetailJson(#[from] serde_json::Error),

    /// `--model-usage` was given but isn't a JSON object.
    #[error("--model-usage is not a valid JSON object: {0}")]
    InvalidModelUsageJson(String),

    /// `tm runs show`/`resume` was given a ticket with no recorded runs.
    #[error("no runs recorded for {ticket}")]
    NoRunForTicket {
        /// The ticket key that was looked up.
        ticket: String,
    },

    /// `tm runs resume` was given a ticket whose latest run has no session id.
    #[error(
        "latest run {run_id} for {ticket} has no session id; was it finished with --session-id?"
    )]
    NoSessionId {
        /// The ticket key that was looked up.
        ticket: String,
        /// The run id that has no session id.
        run_id: i64,
    },

    /// `tm runs finish` was pointed at a hibernated run without `--force`.
    #[error(
        "run {0} is hibernated (its idle agent was stopped and resumes on attach); \
         pass --force to finish it anyway"
    )]
    Hibernated(i64),

    /// `tm runs reopen` was given a numeric id with no matching run row.
    #[error("no run with id {0}")]
    NoRunWithId(i64),

    /// `tm runs logs` resolved a run with no recorded `log_path`, no
    /// by-convention fallback for its `kind` (see [`fallback_log_path`]),
    /// no recorded transcript, and no Claude Code transcript findable by
    /// its session id (see [`crate::agent::Transcripts::locate`]).
    #[error(
        "run {id} ({ticket}) has no recorded log path or transcript, and its kind has no \
         by-convention fallback; see `tm runs show {ticket}` for its event timeline"
    )]
    NoLogPath {
        /// The ticket key the run belongs to.
        ticket: String,
        /// The run's row id.
        id: i64,
    },

    /// `tm runs logs` resolved a log path or a recorded transcript path,
    /// but nothing exists there (also `tm runs scrollback` for an archive
    /// file that was deleted).
    #[error("{path} does not exist")]
    LogFileMissing {
        /// The path that was resolved but not found.
        path: std::path::PathBuf,
    },

    /// `tm runs scrollback` found no archived scrollback for the ticket (or
    /// for the requested window).
    #[error("no archived scrollback for {what}; see `tm runs scrollback {ticket}`")]
    NoScrollback {
        /// The ticket key that was looked up.
        ticket: String,
        /// What was missing: the ticket, or `<ticket> window <name>`.
        what: String,
    },
}

/// `tm runs start`: record the start of a lane run, printing only the new
/// run id (and a trailing newline) so shells can capture it directly.
pub fn start(store: &RunStore, params: &StartRun, out: &mut dyn Write) -> Result<(), RunsCliError> {
    let id = store.start_run(params)?;
    writeln!(out, "{id}")?;
    Ok(())
}

/// Conditions on [`finish`], from `tm runs finish`'s `--if-running` and
/// `--if-kind` flags. The default (no conditions) finishes unconditionally;
/// with any condition set, a missing run is a no-op too rather than
/// [`crate::runs::RunStoreError::RunNotFound`].
///
/// They exist for the SessionEnd hook's create fallback (GitHub issue
/// #156): a board create session that never created a ticket has no marker,
/// so the hook finishes the pre-registered row named by
/// `TSKMSTR_SESSION_RUN_ID` instead, and must neither reopen a row something
/// else already finished nor close a row of another kind (an audit session
/// that never recorded a verdict is not `done`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinishGuard {
    /// Only finish a run that is currently `running`; a missing run counts
    /// as not running.
    pub if_running: bool,
    /// Only finish a run of this kind.
    pub if_kind: Option<String>,
    /// A run that has already ended ([`RunStatus::has_ended`]) keeps its
    /// status; the rest of the outcome (usage, session id, ...) is still
    /// recorded. A run flagged while in flight
    /// ([`RunStore::flag_for_review`]) ends as `review`. The SessionEnd
    /// hooks pass this so the user exiting a session never turns the
    /// auto-review loop's flag into `done` (GitHub issue #150).
    pub keep_status: bool,
}

/// `tm runs finish`: record a run's terminal outcome.
///
/// Prints `Finished run {id}: {status}` with `status` lowercased, matching
/// the string [`crate::runs::RunStatus::as_str`] stores in the database.
///
/// A [`RunStatus::Hibernated`] run is refused with
/// [`RunsCliError::Hibernated`] unless `force` is set (`--force`): the only
/// automated callers are the agents' session-end hooks, and a hibernated
/// run's agent ending is tm stopping it on purpose, not the run finishing
/// (GitHub issue #64).
///
/// `guard` makes the finish conditional (`--if-running`, `--if-kind`): when
/// a condition fails the run is left untouched, `Left run {id} alone: ...`
/// is printed, and `Ok(())` returned, so a hook can fire it blind. The
/// guard is checked before the hibernation refusal, so a guarded finish of a
/// hibernated run is a quiet no-op rather than an error. With
/// [`FinishGuard::keep_status`] (`--keep-status`), an already-ended run
/// keeps its status and its first `ended_at`, in one statement
/// ([`RunStore::finish_keeping_status`]).
pub fn finish(
    store: &RunStore,
    run_id: i64,
    outcome: &FinishRun,
    force: bool,
    guard: &FinishGuard,
    runner: &dyn crate::agent::AgentRunner,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    if guard.if_running || guard.if_kind.is_some() {
        let run = store.run_by_id(run_id)?;
        let skip = match &run {
            None => Some("no such run".to_string()),
            Some(run) if guard.if_running && run.status != RunStatus::Running => {
                Some(format!("not running ({})", run.status.as_str()))
            }
            Some(run) => guard
                .if_kind
                .as_deref()
                .filter(|kind| *kind != run.kind)
                .map(|kind| format!("kind {} is not {kind}", run.kind)),
        };
        if let Some(reason) = skip {
            writeln!(out, "Left run {run_id} alone: {reason}")?;
            return Ok(());
        }
    }

    let existing = store.run_by_id(run_id)?.map(|run| run.status);
    if !force && existing == Some(RunStatus::Hibernated) {
        return Err(RunsCliError::Hibernated(run_id));
    }

    let mut outcome = outcome.clone();

    if let Some(model_usage) = &outcome.model_usage {
        let value: serde_json::Value = serde_json::from_str(model_usage)
            .map_err(|e| RunsCliError::InvalidModelUsageJson(e.to_string()))?;
        if !value.is_object() {
            return Err(RunsCliError::InvalidModelUsageJson(
                "expected a JSON object".to_string(),
            ));
        }

        // Interactive audit/create sessions have no authoritative cost the
        // way a lane run's claude -p result does (see
        // crate::runs::pricing's module docs) — a bare `--model-usage` map
        // with no costUSD (as tm-session-end.sh reports) gets an ESTIMATED
        // one filled in here, and rolled up into `cost_usd` when the caller
        // didn't already provide one explicitly. A lane run's map already
        // carries costUSD for every model, so estimate_missing_costs is a
        // no-op there.
        if let Some(mut map) = crate::runs::parse_model_usage(model_usage) {
            crate::runs::estimate_missing_costs(&mut map, runner);
            outcome.model_usage = Some(
                serde_json::to_string(&map).expect("a parsed ModelUsageMap always re-serializes"),
            );
            if outcome.cost_usd.is_none() {
                outcome.cost_usd = crate::runs::total_cost_usd(&map);
            }
        }
    }

    let status = if guard.keep_status {
        store.finish_keeping_status(run_id, &outcome)?
    } else {
        store.finish_run(run_id, &outcome)?;
        outcome.status
    };
    writeln!(out, "Finished run {run_id}: {}", status.as_str())?;
    Ok(())
}

/// `tm runs event`: append a telemetry event to a run and bump its
/// heartbeat.
///
/// If `detail` is given, it is validated as JSON before the store is
/// touched at all, so an invalid `--detail` never results in a partially
/// recorded event. Prints `Recorded {kind} for run {run_id}` on success.
///
/// A running run with a recorded pid also gets a footprint sample (GitHub
/// issue #66) via `footprint` (production:
/// [`crate::runs::footprint::tree_footprint`]). Hooks call this on every
/// tool use, so it is the most frequent sampling point a lane has; the
/// sample is best-effort and never fails the event.
pub fn event(
    store: &RunStore,
    run_id: i64,
    footprint: &dyn Fn(u32) -> Option<u64>,
    kind: &str,
    detail: Option<&str>,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    if let Some(detail) = detail {
        serde_json::from_str::<serde_json::Value>(detail)?;
    }

    store.add_event(run_id, kind, detail)?;
    if let Ok(Some(run)) = store.run_by_id(run_id)
        && run.status == RunStatus::Running
        && let Some(bytes) = run.pid.and_then(footprint)
    {
        let _ = store.record_footprint(run_id, bytes);
    }
    writeln!(out, "Recorded {kind} for run {run_id}")?;
    Ok(())
}

/// `tm runs` (no subcommand): list recorded runs in an aligned table,
/// restricted to `kind` when given (see [`RunStore::list_runs_filtered`]).
///
/// Prints `No runs recorded.` instead of an empty table when there are none.
///
/// Samples every live run's footprint first (see
/// [`RunStore::sample_footprints`]; production passes
/// [`crate::runs::footprint::tree_footprint`]), so the `MEM` column shows a
/// live run's current footprint and a finished run's peak.
pub fn list(
    store: &RunStore,
    kind: Option<&str>,
    footprint: &dyn Fn(u32) -> Option<u64>,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    store.sample_footprints(footprint)?;
    // Deliberately unscoped: a bare `tm runs` is the machine-wide dashboard
    // (and must work with no config at all), unlike the ticket-keyed
    // lookups below, which scope to the invoking repo when one resolves.
    let runs = store.list_runs_filtered(None, kind)?;

    if runs.is_empty() {
        writeln!(out, "No runs recorded.")?;
        return Ok(());
    }

    let rows: Vec<[String; 7]> = runs
        .iter()
        .map(|run| {
            [
                run.ticket.clone(),
                run.lane.clone(),
                run.kind.clone(),
                run.status.as_str().to_string(),
                format_age(run.age_secs),
                mem_column(run.status, run.mem_current_bytes, run.mem_peak_bytes),
                last_event_column(run),
            ]
        })
        .collect();

    let headers = [
        "TICKET",
        "LANE",
        "KIND",
        "STATUS",
        "AGE",
        "MEM",
        "LAST EVENT",
    ];
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }

    writeln!(out, "{}", format_row(&headers.map(str::to_string), &widths))?;
    for row in &rows {
        writeln!(out, "{}", format_row(row, &widths))?;
    }

    Ok(())
}

/// `tm runs --by-outcome`: print a cost-vs-outcome summary joining
/// [`crate::runs::RunStore::cost_by_findings_outcome`]'s three buckets
/// (not measured / clean / findings), restricted to `kind` when given.
///
/// Always prints all three rows, even ones with zero runs, so "not
/// measured" stays visible rather than silently vanishing from the
/// comparison -- collapsing it into "clean" is exactly the miscount this
/// view exists to avoid. A bucket with no `cost_usd` data (no runs, or
/// runs whose cost was never recorded) renders `-` for its cost columns
/// rather than `$0.00`, which would misrepresent "unknown" as "free".
pub fn list_by_outcome(
    store: &RunStore,
    kind: Option<&str>,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    let summary = store.cost_by_findings_outcome(kind)?;

    let rows: Vec<[String; 4]> = summary
        .iter()
        .map(|s| {
            [
                s.outcome.as_str().to_string(),
                s.run_count.to_string(),
                format_optional_cost(s.total_cost_usd),
                format_optional_cost(s.avg_cost_usd),
            ]
        })
        .collect();

    let headers = ["OUTCOME", "RUNS", "TOTAL COST", "AVG COST"];
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }

    writeln!(
        out,
        "{}",
        format_outcome_row(&headers.map(str::to_string), &widths)
    )?;
    for row in &rows {
        writeln!(out, "{}", format_outcome_row(row, &widths))?;
    }

    Ok(())
}

/// `tm runs --by-retro`: print a cost-vs-retro-verdict summary joining
/// [`crate::runs::RunStore::cost_by_retro_verdict`]'s two buckets (clean /
/// defect), restricted to `kind` when given.
///
/// Always prints both rows, even ones with zero tickets, same
/// stable-shape/visibility rationale as [`list_by_outcome`]. A `TICKETS W/O
/// RUN` column reports, per bucket, how many of its tickets have no
/// recorded run at all -- those tickets are excluded from the cost columns
/// entirely rather than folded in as a `$0` run, since a shipped ticket with
/// no run usually means the work was done manually rather than by a lane.
pub fn list_by_retro(
    store: &RunStore,
    kind: Option<&str>,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    let summary = store.cost_by_retro_verdict(kind)?;

    let rows: Vec<[String; 6]> = summary
        .iter()
        .map(|s| {
            [
                s.verdict.as_str().to_string(),
                s.ticket_count.to_string(),
                s.tickets_without_run.to_string(),
                s.run_count.to_string(),
                format_optional_cost(s.total_cost_usd),
                format_optional_cost(s.avg_cost_usd),
            ]
        })
        .collect();

    let headers = [
        "VERDICT",
        "TICKETS",
        "TICKETS W/O RUN",
        "RUNS",
        "TOTAL COST",
        "AVG COST",
    ];
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }

    writeln!(
        out,
        "{}",
        format_retro_row(&headers.map(str::to_string), &widths)
    )?;
    for row in &rows {
        writeln!(out, "{}", format_retro_row(row, &widths))?;
    }

    Ok(())
}

/// Same left-padding-except-last-column rule as [`format_row`], for
/// [`list_by_retro`]'s 6-column table.
fn format_retro_row(row: &[String; 6], widths: &[usize; 6]) -> String {
    let mut parts = Vec::with_capacity(row.len());
    for (i, cell) in row.iter().enumerate() {
        if i + 1 == row.len() {
            parts.push(cell.clone());
        } else {
            parts.push(format!("{cell:<width$}", width = widths[i]));
        }
    }
    parts.join("  ")
}

/// Renders an optional cost as `$N.NN`, or `-` when there's no cost data to
/// report -- distinct from `$0.00`, which would claim a known zero cost.
fn format_optional_cost(cost_usd: Option<f64>) -> String {
    cost_usd
        .map(|c| format!("${c:.2}"))
        .unwrap_or_else(|| "-".to_string())
}

/// Same left-padding-except-last-column rule as [`format_row`], for
/// [`list_by_outcome`]'s 4-column table.
fn format_outcome_row(row: &[String; 4], widths: &[usize; 4]) -> String {
    let mut parts = Vec::with_capacity(row.len());
    for (i, cell) in row.iter().enumerate() {
        if i + 1 == row.len() {
            parts.push(cell.clone());
        } else {
            parts.push(format!("{cell:<width$}", width = widths[i]));
        }
    }
    parts.join("  ")
}

/// Format `row` as space-padded columns per `widths`, except the last
/// column, which is left unpadded (no trailing whitespace on each line).
fn format_row(row: &[String; 7], widths: &[usize; 7]) -> String {
    let mut parts = Vec::with_capacity(row.len());
    for (i, cell) in row.iter().enumerate() {
        if i + 1 == row.len() {
            parts.push(cell.clone());
        } else {
            parts.push(format!("{cell:<width$}", width = widths[i]));
        }
    }
    parts.join("  ")
}

/// Renders a run's `findings_count` for [`show`]'s human-oriented output,
/// keeping "not measured" (`None`), "measured, clean" (`Some(0)`), and a
/// nonzero tally visually distinct so a NULL never reads as a clean run.
fn format_findings_count(findings_count: Option<i64>) -> String {
    match findings_count {
        None => "not measured".to_string(),
        Some(0) => "0 (clean)".to_string(),
        Some(n) => n.to_string(),
    }
}

/// Render a [`RunSummary`]'s last-event column: `{kind} {age} ago`, or `-`
/// when the run has no recorded events.
/// The `MEM` cell for a run: its current footprint while it runs, its peak
/// once it has finished, `-` when nothing was ever sampled.
fn mem_column(status: RunStatus, current: Option<u64>, peak: Option<u64>) -> String {
    let bytes = if status == RunStatus::Running {
        current
    } else {
        peak
    };
    bytes
        .map(crate::runs::footprint::format_bytes)
        .unwrap_or_else(|| "-".to_string())
}

fn last_event_column(run: &RunSummary) -> String {
    match (&run.last_event_kind, run.last_event_age_secs) {
        (Some(kind), Some(age_secs)) => format!("{kind} {} ago", format_age(age_secs)),
        _ => "-".to_string(),
    }
}

/// Resolves `ticket_or_id` to a [`Run`] for `tm runs reopen`: a value that
/// parses as an `i64` is looked up by row id ([`RunStore::run_by_id`]),
/// disambiguating multiple runs sharing a ticket the same way `tm runs
/// watch`'s detail window does; anything else is uppercased and resolved as
/// a ticket key via [`RunStore::latest_run_for_ticket_kind`] -- the same
/// ticket/`--kind` resolution `tm runs show` uses -- restricted to `kind`
/// when given (`kind` is ignored for a numeric id, since a row id is already
/// unambiguous).
///
/// # Errors
///
/// Returns [`RunsCliError::NoRunWithId`] for an unmatched numeric id, or
/// [`RunsCliError::NoRunForTicket`] for a ticket with no recorded runs (of
/// `kind`, if given).
pub(crate) fn resolve_run(
    store: &RunStore,
    scope: Option<&str>,
    ticket_or_id: &str,
    kind: Option<&str>,
) -> Result<Run, RunsCliError> {
    if let Ok(id) = ticket_or_id.parse::<i64>() {
        return store.run_by_id(id)?.ok_or(RunsCliError::NoRunWithId(id));
    }

    let ticket = ticket_or_id.to_uppercase();
    store
        .latest_run_for_ticket_kind(scope, &ticket, kind)?
        .ok_or(RunsCliError::NoRunForTicket { ticket })
}

/// `tm runs show`: print the latest run for `ticket` and its event timeline.
///
/// When `kind` is given, restricts to the latest run of that kind (see
/// [`RunStore::latest_run_for_ticket_kind`]) instead of the latest run of
/// any kind — disambiguates a session run shadowing a lane run for the same
/// ticket. When `json` is `true`, prints a single pretty-printed JSON object
/// instead of the human-oriented rendering (see [`show_json`] for the
/// schema) and nothing else.
///
/// # Errors
///
/// Returns [`RunsCliError::NoRunForTicket`] if `ticket` has no recorded runs
/// (of `kind`, if given).
pub fn show(
    store: &RunStore,
    scope: Option<&str>,
    ticket: &str,
    kind: Option<&str>,
    json: bool,
    runner: &dyn AgentRunner,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    if json {
        return show_json(store, scope, ticket, kind, out);
    }

    let ticket = ticket.to_uppercase();
    let run = store
        .latest_run_for_ticket_kind(scope, &ticket, kind)?
        .ok_or_else(|| RunsCliError::NoRunForTicket {
            ticket: ticket.clone(),
        })?;

    writeln!(
        out,
        "Run {}: {} [{}/{}] {}",
        run.id,
        run.ticket,
        run.lane,
        run.kind,
        run.status.as_str()
    )?;
    writeln!(out, "started {}", run.started_at)?;
    if let Some(ended_at) = &run.ended_at {
        writeln!(out, "ended {ended_at}")?;
    }
    if let Some(session_id) = &run.session_id {
        writeln!(out, "session {session_id}")?;
    }
    if let Some(pr_url) = &run.pr_url {
        writeln!(out, "pr {pr_url}")?;
    }
    if let Some(blocker) = &run.blocker {
        writeln!(out, "blocker {blocker}")?;
    }
    let authoritative_usage = run
        .model_usage
        .as_deref()
        .and_then(crate::runs::parse_model_usage);
    let cost_is_estimated = authoritative_usage
        .as_ref()
        .is_some_and(crate::runs::model_usage_is_estimated);

    if run.cost_usd.is_some() || run.num_turns.is_some() {
        let cost = run
            .cost_usd
            .map(|c| {
                if cost_is_estimated {
                    format!("~${c:.2}")
                } else {
                    format!("${c:.2}")
                }
            })
            .unwrap_or_else(|| "?".to_string());
        let turns = run
            .num_turns
            .map(|t| t.to_string())
            .unwrap_or_else(|| "?".to_string());
        writeln!(out, "cost {cost} / {turns} turns")?;
    }
    writeln!(
        out,
        "findings {}",
        format_findings_count(run.findings_count)
    )?;

    let events = store.events_for_run(run.id)?;

    if let Some(tools_line) = crate::runs::format_tool_counts(&crate::runs::tool_counts(&events)) {
        writeln!(out, "{tools_line}")?;
    }

    let (usage, usage_label) = match authoritative_usage {
        Some(usage) if cost_is_estimated => (Some(usage), "Model usage (estimated)"),
        Some(usage) => (Some(usage), "Model usage"),
        None if run.status == crate::runs::RunStatus::Running => {
            (crate::runs::latest_usage(&events), "Model usage (live)")
        }
        None => (None, ""),
    };
    if let Some(usage) = usage {
        writeln!(out)?;
        writeln!(out, "{usage_label}")?;
        for line in crate::runs::format_model_usage(&usage) {
            writeln!(out, "{line}")?;
        }
    }

    let agent_usage_events = crate::runs::collect_agent_usage(&events);
    if !agent_usage_events.is_empty() {
        let agent_usage = crate::runs::aggregate_agent_usage(&agent_usage_events);
        writeln!(out)?;
        writeln!(out, "Agent usage")?;
        for line in crate::runs::format_agent_usage(&agent_usage) {
            writeln!(out, "{line}")?;
        }
    }

    if let Some(checklist) = crate::runs::latest_checklist(&events) {
        writeln!(out)?;
        writeln!(
            out,
            "Checklist ({}/{} done)",
            checklist.done_count(),
            checklist.items.len()
        )?;
        for item in &checklist.items {
            let marker = if item.done { "[x]" } else { "[ ]" };
            writeln!(out, "{marker} {}", item.text)?;
        }
    }

    writeln!(out)?;
    if events.is_empty() {
        writeln!(out, "(no events)")?;
    } else {
        for event in events.iter().rev() {
            writeln!(out, "{}", format_event_line(event, runner))?;
        }
    }

    Ok(())
}

/// JSON projection of [`crate::runs::Run`] for [`show_json`]. Every field is
/// present (`null` rather than omitted) so downstream tooling can rely on a
/// stable schema regardless of which optionals happen to be set.
#[derive(serde::Serialize)]
struct RunJson<'a> {
    id: i64,
    ticket: &'a str,
    lane: &'a str,
    kind: &'a str,
    status: &'a str,
    session_id: Option<&'a str>,
    worktree: &'a str,
    branch: Option<&'a str>,
    pid: Option<u32>,
    transcript: Option<&'a str>,
    started_at: &'a str,
    heartbeat_at: Option<&'a str>,
    ended_at: Option<&'a str>,
    exit_code: Option<i32>,
    num_turns: Option<i64>,
    cost_usd: Option<f64>,
    blocker: Option<&'a str>,
    pr_url: Option<&'a str>,
    age_secs: i64,
    /// Number of unresolved bot review findings tallied for this run; see
    /// [`crate::runs::FinishRun::findings_count`] for why `null` and `0`
    /// carry distinct meanings and neither is ever collapsed into the
    /// other here.
    findings_count: Option<i64>,
}

/// JSON projection of one [`crate::runs::ChecklistItem`] for [`show_json`].
#[derive(serde::Serialize)]
struct ChecklistItemJson<'a> {
    text: &'a str,
    done: bool,
}

/// JSON projection of [`crate::runs::ChecklistState`] for [`show_json`].
#[derive(serde::Serialize)]
struct ChecklistJson<'a> {
    done: usize,
    total: usize,
    items: Vec<ChecklistItemJson<'a>>,
}

/// JSON projection of a run's model usage for [`show_json`]: the parsed
/// usage map alongside whether it came from the authoritative
/// `runs.model_usage` column (`"final"`) or a live `usage` event snapshot
/// (`"live"`) — the same distinction [`show`] labels "Model usage" vs.
/// "Model usage (live)".
#[derive(serde::Serialize)]
struct ModelUsageJson<'a> {
    source: &'static str,
    models: &'a crate::runs::ModelUsageMap,
}

/// JSON projection of one [`crate::runs::tool_counts`] entry for
/// [`show_json`].
#[derive(serde::Serialize)]
struct ToolCountJson<'a> {
    tool: &'a str,
    count: usize,
}

/// JSON projection of one `(agent_type, model)` -> [`crate::runs::AgentUsageTotals`]
/// aggregate for [`show_json`]. Field naming mirrors [`ModelUsageJson`]'s
/// token fields; unlike [`ModelUsageJson`] there is no `source`/`costUSD` —
/// per-agent cost is never available (see `docs/plans/per-agent-usage.md`).
/// Deliberately omits any derived "orchestrator" remainder row; consumers
/// can compute `model_usage total - sum(agent_usage)` themselves.
#[derive(serde::Serialize)]
struct AgentUsageJson<'a> {
    agent_type: &'a str,
    model: &'a str,
    invocations: u64,
    #[serde(rename = "outputTokens")]
    output_tokens: u64,
    #[serde(rename = "inputTokens")]
    input_tokens: u64,
    #[serde(rename = "cacheReadInputTokens")]
    cache_read_input_tokens: u64,
    #[serde(rename = "cacheCreationInputTokens")]
    cache_creation_input_tokens: u64,
    #[serde(rename = "totalToolUseCount")]
    total_tool_use_count: u64,
    #[serde(rename = "durationMs")]
    duration_ms: u64,
}

/// JSON projection of one [`RunEvent`] for [`show_json`]: `detail` is the
/// raw stored string verbatim, never the friendly rendering [`show`] uses.
#[derive(serde::Serialize)]
struct EventJson<'a> {
    at: &'a str,
    kind: &'a str,
    detail: Option<&'a str>,
}

/// Top-level JSON payload printed by `tm runs show --json`.
#[derive(serde::Serialize)]
struct ShowJson<'a> {
    run: RunJson<'a>,
    checklist: Option<ChecklistJson<'a>>,
    model_usage: Option<ModelUsageJson<'a>>,
    tool_counts: Vec<ToolCountJson<'a>>,
    agent_usage: Vec<AgentUsageJson<'a>>,
    events: Vec<EventJson<'a>>,
}

/// `tm runs show --json`: print the latest run for `ticket` (restricted to
/// `kind` when given, same as [`show`]), its checklist, model usage, tool
/// counts, and full event timeline as a single pretty-printed JSON object,
/// and nothing else.
///
/// Unlike [`show`]'s human-oriented rendering, `events` is
/// **oldest-first** (chronological order, matching
/// [`RunStore::events_for_run`]) and each event's `detail` is the raw stored
/// string verbatim — the newest-first ordering and friendly rendering
/// `show` uses are display-only concerns that don't belong in a stable,
/// machine-readable schema.
///
/// # Errors
///
/// Returns [`RunsCliError::NoRunForTicket`] if `ticket` has no recorded runs
/// (of `kind`, if given).
fn show_json(
    store: &RunStore,
    scope: Option<&str>,
    ticket: &str,
    kind: Option<&str>,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    let ticket = ticket.to_uppercase();
    let run = store
        .latest_run_for_ticket_kind(scope, &ticket, kind)?
        .ok_or_else(|| RunsCliError::NoRunForTicket {
            ticket: ticket.clone(),
        })?;

    let events = store.events_for_run(run.id)?;

    let checklist_state = crate::runs::latest_checklist(&events);
    let checklist = checklist_state.as_ref().map(|checklist| ChecklistJson {
        done: checklist.done_count(),
        total: checklist.items.len(),
        items: checklist
            .items
            .iter()
            .map(|item| ChecklistItemJson {
                text: &item.text,
                done: item.done,
            })
            .collect(),
    });

    let authoritative_usage = run
        .model_usage
        .as_deref()
        .and_then(crate::runs::parse_model_usage);
    // Both branches must produce an owned `ModelUsageMap` so they unify:
    // the authoritative branch already owns one from `parse_model_usage`,
    // and the live branch owns one from `latest_usage`.
    let model_usage_data: Option<(crate::runs::ModelUsageMap, &'static str)> =
        match authoritative_usage {
            // A "final" (authoritative) column can still hold an ESTIMATED
            // cost -- see crate::runs::pricing's module docs -- so this
            // checks per-model `estimated` rather than assuming the column
            // always means fully authoritative. Never conflate the two.
            Some(models) if crate::runs::model_usage_is_estimated(&models) => {
                Some((models, "estimated"))
            }
            Some(models) => Some((models, "final")),
            None if run.status == crate::runs::RunStatus::Running => {
                crate::runs::latest_usage(&events).map(|models| (models, "live"))
            }
            None => None,
        };
    let model_usage = model_usage_data
        .as_ref()
        .map(|(models, source)| ModelUsageJson { source, models });

    let tool_counts_data = crate::runs::tool_counts(&events);
    let tool_counts: Vec<ToolCountJson> = tool_counts_data
        .iter()
        .map(|(tool, count)| ToolCountJson {
            tool,
            count: *count,
        })
        .collect();

    let agent_usage_events = crate::runs::collect_agent_usage(&events);
    let agent_usage_totals = crate::runs::aggregate_agent_usage(&agent_usage_events);
    let agent_usage: Vec<AgentUsageJson> = agent_usage_totals
        .iter()
        .map(|((agent_type, model), totals)| AgentUsageJson {
            agent_type,
            model,
            invocations: totals.invocations,
            output_tokens: totals.output_tokens,
            input_tokens: totals.input_tokens,
            cache_read_input_tokens: totals.cache_read_input_tokens,
            cache_creation_input_tokens: totals.cache_creation_input_tokens,
            total_tool_use_count: totals.total_tool_use_count,
            duration_ms: totals.duration_ms,
        })
        .collect();

    let events_json: Vec<EventJson> = events
        .iter()
        .map(|event| EventJson {
            at: &event.at,
            kind: &event.kind,
            detail: event.detail.as_deref(),
        })
        .collect();

    let payload = ShowJson {
        run: RunJson {
            id: run.id,
            ticket: &run.ticket,
            lane: &run.lane,
            kind: &run.kind,
            status: run.status.as_str(),
            session_id: run.session_id.as_deref(),
            worktree: &run.worktree,
            branch: run.branch.as_deref(),
            pid: run.pid,
            transcript: run.transcript.as_deref(),
            started_at: &run.started_at,
            heartbeat_at: run.heartbeat_at.as_deref(),
            ended_at: run.ended_at.as_deref(),
            exit_code: run.exit_code,
            num_turns: run.num_turns,
            cost_usd: run.cost_usd,
            blocker: run.blocker.as_deref(),
            pr_url: run.pr_url.as_deref(),
            age_secs: run.age_secs,
            findings_count: run.findings_count,
        },
        checklist,
        model_usage,
        tool_counts,
        agent_usage,
        events: events_json,
    };

    let rendered = serde_json::to_string_pretty(&payload)
        .map_err(|e| RunsCliError::Io(std::io::Error::other(e.to_string())))?;
    writeln!(out, "{rendered}")?;
    Ok(())
}

/// Format one [`RunEvent`] as `{at}  {kind}  {detail}`, omitting the detail
/// segment when there is none. When [`crate::runs::format_event_detail`]
/// recognizes the event's kind and detail shape, the friendly rendering is
/// used in place of the raw detail JSON.
fn format_event_line(event: &RunEvent, runner: &dyn AgentRunner) -> String {
    match crate::runs::format_event_detail(&event.kind, event.detail.as_deref(), runner) {
        Some(friendly) => format!("{}  {}  {}", event.at, event.kind, friendly),
        None => match &event.detail {
            Some(detail) => format!("{}  {}  {}", event.at, event.kind, detail),
            None => format!("{}  {}", event.at, event.kind),
        },
    }
}

/// `tm runs scrollback`: read back a ticket's archived tmux scrollback
/// (GitHub issue #78; see [`crate::work::session_gc`]).
///
/// With no `window`, lists every archived window oldest first, one line
/// each: `<captured_at>  <window>  <path>`. With `window`, prints that
/// window's newest archive file verbatim.
///
/// # Errors
///
/// [`RunsCliError::NoScrollback`] when nothing (or nothing for `window`) is
/// archived for `ticket`; [`RunsCliError::LogFileMissing`] when the
/// recorded file has since been deleted.
pub fn scrollback(
    store: &RunStore,
    scope: Option<&str>,
    ticket: &str,
    window: Option<&str>,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    let ticket = ticket.to_uppercase();
    let archives = store.session_archives_for_ticket(scope, &ticket)?;

    let Some(window) = window else {
        if archives.is_empty() {
            return Err(RunsCliError::NoScrollback {
                what: ticket.clone(),
                ticket,
            });
        }
        for archive in &archives {
            writeln!(
                out,
                "{}  {}  {}",
                archive.captured_at, archive.window, archive.path
            )?;
        }
        return Ok(());
    };

    let newest = archives
        .iter()
        .rev()
        .find(|archive| archive.window == window)
        .ok_or_else(|| RunsCliError::NoScrollback {
            what: format!("{ticket} window {window}"),
            ticket: ticket.clone(),
        })?;
    let path = std::path::PathBuf::from(&newest.path);
    if !path.exists() {
        return Err(RunsCliError::LogFileMissing { path });
    }
    out.write_all(&std::fs::read(&path)?)?;
    Ok(())
}

/// `tm runs resume`: print the session id of the latest run of `ticket`, for
/// `claude --resume $(tm runs resume PROJ-1)`.
///
/// # Errors
///
/// Returns [`RunsCliError::NoRunForTicket`] if `ticket` has no recorded
/// runs, or [`RunsCliError::NoSessionId`] if its latest run has no session
/// id.
pub fn resume(
    store: &RunStore,
    scope: Option<&str>,
    ticket: &str,
    runner: &dyn AgentRunner,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), RunsCliError> {
    let ticket = ticket.to_uppercase();
    let run = store
        .latest_run_for_ticket(scope, &ticket)?
        .ok_or_else(|| RunsCliError::NoRunForTicket {
            ticket: ticket.clone(),
        })?;

    let session_id = run.session_id.as_ref().ok_or(RunsCliError::NoSessionId {
        ticket: ticket.clone(),
        run_id: run.id,
    })?;

    // Doesn't block resuming (that would be a regression -- resuming a
    // finished session to keep chatting is normal usage), just points at
    // `tm runs reopen` for anyone who actually wants the run row itself
    // treated as live again (e.g. after the run.rs classification bug that
    // motivated RunStatus::Interrupted marked an in-flight run terminal).
    if run.status.is_terminal() {
        writeln!(
            err,
            "warning: run {} for {ticket} is already {} — `{} --resume` will work, \
             but the run row will still look finished. Run `tm runs reopen {ticket}` first \
             if you want it to look active again.",
            run.id,
            run.status.as_str(),
            runner.name()
        )?;
    }

    writeln!(out, "{session_id}")?;
    Ok(())
}

/// `tm runs reopen <ticket-or-run-id> [--kind <kind>] [--to <status>]`:
/// reopen a finished run so it can be worked (or resumed) again.
///
/// Resolves `ticket_or_id`/`kind` via [`resolve_run`] (same rules as `tm
/// runs show`, plus numeric ids), then reopens the resolved row via
/// [`RunStore::reopen_run`]. Prints `Reopened run {id} ({ticket}): {old} ->
/// {new}` on success.
///
/// # Errors
///
/// Returns [`RunsCliError::NoRunWithId`]/[`RunsCliError::NoRunForTicket`] if
/// nothing resolves, or the wrapped [`RunStoreError::NotTerminal`] if the
/// resolved run's status isn't terminal.
pub fn reopen(
    store: &RunStore,
    scope: Option<&str>,
    ticket_or_id: &str,
    kind: Option<&str>,
    to: RunStatus,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    let run = resolve_run(store, scope, ticket_or_id, kind)?;
    let reopened = store.reopen_run(run.id, to)?;

    writeln!(
        out,
        "Reopened run {} ({}): {} -> {}",
        reopened.id,
        reopened.ticket,
        reopened.old_status.as_str(),
        reopened.new_status.as_str()
    )?;
    Ok(())
}

/// Default number of trailing lines [`logs`] prints when `--tail` isn't
/// given and `--follow` isn't set: generous enough to see a whole failed
/// `tm pr watch` run's worth of poll ticks (the default `poll_secs`/
/// `max_wait_mins` combination produces well under this many lines) without
/// dumping an unbounded file to the terminal.
pub const DEFAULT_LOG_TAIL_LINES: usize = 200;

/// The by-convention log path for a run with no recorded `log_path` column
/// (every run started before that column existed, including any `kind =
/// "review-watch"` run from before this fix — exactly what let the owner's
/// failed bugbot crons go undiagnosed).
///
/// Only `review-watch` has a convention derivable from `kind` + `ticket`
/// alone ([`crate::cli::pr::watch_log_dir`]): a lane run's log filename also
/// bears a worktree name and timestamp neither of which survive into the
/// `runs` row anywhere [`logs`] can recover them, so this returns `None` for
/// every other kind rather than guessing.
fn fallback_log_path(home: &Path, kind: &str, ticket: &str) -> Option<std::path::PathBuf> {
    if kind == "review-watch" {
        Some(crate::cli::pr::watch_log_dir(home).join(format!("{}.log", ticket.to_lowercase())))
    } else {
        None
    }
}

/// Resolves the log file path for `run`: its own `log_path` column if set,
/// otherwise [`fallback_log_path`]. `None` means there is truly no way to
/// find this run's log.
pub(crate) fn resolve_log_path(run: &Run, home: &Path) -> Option<std::path::PathBuf> {
    run.log_path
        .as_deref()
        .map(std::path::PathBuf::from)
        .or_else(|| fallback_log_path(home, &run.kind, &run.ticket))
}

/// Returns the last `n` lines of `content`, in original order. `n == 0`
/// yields an empty slice, and `content` shorter than `n` lines returns all
/// of it.
fn tail_lines(content: &str, n: usize) -> Vec<&str> {
    // `lines()` drops a trailing empty element from a final `\n`, matching
    // `wc -l`/`tail`'s idea of "how many lines" a file has.
    let all: Vec<&str> = content.lines().collect();
    let start = all.len().saturating_sub(n);
    all[start..].to_vec()
}

/// What [`read_appended`] found past a followed file's offset.
struct Appended {
    /// The raw bytes read, which may end mid-line or mid-character.
    bytes: Vec<u8>,
    /// The offset just past `bytes`: the next call's `offset`.
    offset: u64,
    /// The file had shrunk below `offset`, so `bytes` start at 0.
    truncated: bool,
}

/// Reads whatever bytes have been appended to `path` since `offset`. The
/// next offset counts only the bytes actually read, so a write landing
/// mid-read is picked up next time rather than read twice. A file shorter
/// than `offset` was truncated and re-created (a headless run's fallback
/// attempt re-creates its output stream), so it is read from the start.
/// Used by [`logs`]'s `--follow` loop; pulled out as its own function so
/// the "what's new since last time" logic is testable without an actual
/// infinite polling loop.
fn read_appended(path: &Path, offset: u64) -> std::io::Result<Appended> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path)?;
    let truncated = file.metadata()?.len() < offset;
    let start = if truncated { 0 } else { offset };
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Appended {
        offset: start + bytes.len() as u64,
        bytes,
        truncated,
    })
}

/// Where `run`'s agent output stream lives, for `tm runs logs
/// --transcript` (GitHub issue #184): its recorded `transcript` column when
/// set (a headless lane records it only at finish), else `log_path` with its
/// `.log` extension swapped for `.json`. A headless lane names both files
/// from one `<wt>-<ts>` stem ([`crate::work::run::run_log_path`] and
/// `PreparedRun::out_json_path`), so that sibling is the stream a running
/// lane is still writing. `None` when neither applies.
fn transcript_path(transcript: Option<&str>, log_path: &Path) -> Option<std::path::PathBuf> {
    match transcript {
        Some(path) => Some(std::path::PathBuf::from(path)),
        None => (log_path.extension()? == "log").then(|| log_path.with_extension("json")),
    }
}

/// The runner that wrote a run's output stream, from the row's `agent`
/// column; the default runner when it's unrecorded or names no known agent,
/// the same default an absent `[agent]` table resolves to.
fn runner_for_agent(agent: Option<&str>) -> &'static dyn AgentRunner {
    let kind = agent
        .and_then(crate::config::AgentKind::parse)
        .unwrap_or_default();
    crate::agent::routing::runner_for(kind)
}

/// Appends `appended` to `pending` and drains every complete (newline
/// terminated) line from it, leaving any trailing partial line in
/// `pending` for the next call. A followed stream can be read mid-write,
/// and half a JSON line renders as nothing, so `tm runs logs --follow
/// --transcript` only renders a line once its newline has landed. Only
/// complete lines are decoded, so a multibyte character split across two
/// reads decodes whole.
fn split_complete_lines(pending: &mut Vec<u8>, appended: &[u8]) -> Vec<String> {
    pending.extend_from_slice(appended);
    let Some(last_newline) = pending.iter().rposition(|&byte| byte == b'\n') else {
        return Vec::new();
    };
    let rest = pending.split_off(last_newline + 1);
    let complete = std::mem::replace(pending, rest);
    String::from_utf8_lossy(&complete)
        .lines()
        .map(str::to_string)
        .collect()
}

/// Renders stream `lines` through `runner`'s
/// [`AgentRunner::progress_lines`].
fn render_progress(runner: &dyn AgentRunner, lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .flat_map(|line| runner.progress_lines(line))
        .collect()
}

/// `tm runs logs <ticket-or-run-id> [--kind <kind>] [--tail <N>] [--follow]
/// [--transcript]`: print (or follow) a run's detached-process log file,
/// with `transcript` the agent's own output stream too, or, for an
/// interactive run that has none, its Claude Code transcript rendered as
/// readable text (GitHub issue #155).
///
/// Resolves `ticket_or_id`/`kind` via [`resolve_run`] (same rules as `tm
/// runs reopen`), then what to show, first match wins:
/// 1. The log path via [`resolve_log_path`] — the recorded `log_path`
///    column, or [`fallback_log_path`] for the many pre-migration rows
///    (including the failed bugbot runs this whole feature exists for) that
///    predate it.
/// 2. The recorded `transcript` column (filled by the SessionEnd hook's
///    `tm runs finish --transcript`).
/// 3. The run's session id looked up via the transcript reader. This
///    covers runs whose SessionEnd hook never fired, such as those
///    hibernated by the idle sweep or cleaned up by `tm merge`: Claude
///    Code's transcript file outlives the killed session.
///
/// Steps 2 and 3 read through the [`crate::agent::Transcripts`] that
/// `transcripts_for` returns for the run's recorded
/// [`Run::agent`] (`None` when the run recorded
/// none; the caller then picks the configured agent). It is called only
/// once step 1 fails, and an agent with no transcript reader (`None`) skips
/// straight to [`RunsCliError::NoLogPath`]. A
/// transcript is printed through [`crate::agent::Transcripts::render`]
/// (user/assistant messages, tool calls and results in brief), with `tail`
/// applied to the rendered lines rather than the raw file.
///
/// Three distinct "nothing to show" outcomes, each worded differently so the
/// caller knows which one they hit:
/// - [`RunsCliError::NoLogPath`]: no log path, no fallback for this run's
///   `kind`, and no transcript by column or session id.
/// - [`RunsCliError::LogFileMissing`]: a log or recorded transcript path
///   was resolved but nothing exists there on disk.
/// - An empty (zero-byte) log file, or a transcript with no messages to
///   render, is not an error: prints an explanatory line pointing at `tm
///   runs show` (see this module's doc comment) and returns `Ok`, unless
///   `--follow` is set, in which case it keeps watching for content to
///   appear.
///
/// `transcript` (GitHub issue #184) adds the agent's output stream at
/// [`transcript_path`], each line rendered through the run's runner's
/// [`AgentRunner::progress_lines`]: for a headless run, tm's log holds only
/// its own status lines and the agent's messages and tool calls are all in
/// that stream. After the log tail it prints the last `tail` rendered
/// lines. A stream that doesn't exist yet prints nothing rather than
/// erroring, since a run may not have produced output; under `--follow` it
/// is polled for until it appears, and a stream a fallback attempt
/// re-created is read again from its start through the renderer of the
/// agent the row now names ([`RunStore::update_agent`]). The headless viewer window runs this
/// with `--follow --transcript` (`crate::work::viewer::viewer_command`).
///
/// `--follow`'s live loop is real (`sleeper.sleep`/re-reading the files
/// forever) and, like [`crate::work::detach::RealDetachSpawner`]'s actual
/// process spawn, is not itself unit-tested — only the pure pieces it's
/// built from ([`read_appended`], [`tail_lines`], [`split_complete_lines`],
/// [`render_appended_transcript`]) are. It never returns on its own; the
/// caller (a real terminal) is expected to Ctrl-C out, same as `tail -f`.
#[allow(clippy::too_many_arguments)]
pub fn logs(
    store: &RunStore,
    scope: Option<&str>,
    home: &Path,
    transcripts_for: &crate::agent::TranscriptsFor,
    ticket_or_id: &str,
    kind: Option<&str>,
    tail: usize,
    follow: bool,
    transcript: bool,
    sleeper: &dyn crate::work::review_watch::Sleeper,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    let run = resolve_run(store, scope, ticket_or_id, kind)?;
    if let Some(path) = resolve_log_path(&run, home) {
        return print_log(store, &run, &path, tail, follow, transcript, sleeper, out);
    }
    let no_log = || RunsCliError::NoLogPath {
        ticket: run.ticket.clone(),
        id: run.id,
    };
    let transcripts = transcripts_for(run.agent.as_deref()).ok_or_else(no_log)?;
    let path = run
        .transcript
        .as_deref()
        .map(std::path::PathBuf::from)
        .or_else(|| {
            run.session_id
                .as_deref()
                .and_then(|sid| transcripts.locate(sid))
        })
        .ok_or_else(no_log)?;
    print_transcript(
        &run,
        &path,
        transcripts.as_ref(),
        tail,
        follow,
        sleeper,
        out,
    )
}

/// [`logs`] for a resolved detached-process log file at `path`: prints its
/// last `tail` lines (or the empty-file note), then the agent's stream when
/// `transcript` is set, then follows both if asked.
#[allow(clippy::too_many_arguments)]
fn print_log(
    store: &RunStore,
    run: &Run,
    path: &Path,
    tail: usize,
    follow: bool,
    transcript: bool,
    sleeper: &dyn crate::work::review_watch::Sleeper,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    if !path.exists() {
        return Err(RunsCliError::LogFileMissing {
            path: path.to_path_buf(),
        });
    }

    let raw = std::fs::read(path)?;
    let mut offset = raw.len() as u64;
    let content = String::from_utf8_lossy(&raw);

    if content.is_empty() {
        writeln!(
            out,
            "log file {} is empty (no runtime output was captured for run {}); \
             see `tm runs show {}` for the recorded event timeline.",
            path.display(),
            run.id,
            run.ticket
        )?;
    } else {
        for line in tail_lines(&content, tail) {
            writeln!(out, "{line}")?;
        }
    }

    // The agent's stream, when asked for: its path, its runner, how far it
    // has been read, and the partial line a mid-write read left behind.
    let stream_path = if transcript {
        transcript_path(run.transcript.as_deref(), path)
    } else {
        None
    };
    let mut runner = runner_for_agent(run.agent.as_deref());
    let mut stream_offset = 0;
    let mut pending = Vec::new();
    if let Some(stream_path) = &stream_path
        && let Ok(bytes) = std::fs::read(stream_path)
    {
        stream_offset = bytes.len() as u64;
        let rendered = render_progress(runner, &split_complete_lines(&mut pending, &bytes));
        for line in &rendered[rendered.len().saturating_sub(tail)..] {
            writeln!(out, "{line}")?;
        }
    }

    if follow {
        loop {
            sleeper.sleep(2);
            let appended = read_appended(path, offset)?;
            out.write_all(&appended.bytes)?;
            offset = appended.offset;
            // A stream not written yet is skipped this tick and retried on
            // the next. A truncated one is a fallback attempt starting
            // over in another agent's format, which the row now names.
            if let Some(stream_path) = &stream_path
                && let Ok(appended) = read_appended(stream_path, stream_offset)
            {
                if appended.truncated {
                    pending.clear();
                    if let Ok(Some(now)) = store.run_by_id(run.id) {
                        runner = runner_for_agent(now.agent.as_deref());
                    }
                }
                stream_offset = appended.offset;
                for line in
                    render_progress(runner, &split_complete_lines(&mut pending, &appended.bytes))
                {
                    writeln!(out, "{line}")?;
                }
            }
        }
    }

    Ok(())
}

/// [`logs`] for a Claude Code transcript at `path`: prints the last `tail`
/// rendered lines (or a no-messages note), then follows it if asked,
/// rendering only complete JSONL lines as they are appended.
fn print_transcript(
    run: &Run,
    path: &Path,
    transcripts: &dyn crate::agent::Transcripts,
    tail: usize,
    follow: bool,
    sleeper: &dyn crate::work::review_watch::Sleeper,
    out: &mut dyn Write,
) -> Result<(), RunsCliError> {
    if !path.exists() {
        return Err(RunsCliError::LogFileMissing {
            path: path.to_path_buf(),
        });
    }

    let content = std::fs::read_to_string(path)?;
    let mut offset = content.len() as u64;
    // Only a followed transcript can still be mid-write: hold back its
    // partial last line for the loop. A one-shot read renders everything.
    let mut pending = String::new();
    let rendered = if follow {
        render_appended_transcript(transcripts, &mut pending, &content)
    } else {
        transcripts.render(&content)
    };

    if rendered.is_empty() {
        writeln!(
            out,
            "transcript {} has no messages yet for run {}; \
             see `tm runs show {}` for the recorded event timeline.",
            path.display(),
            run.id,
            run.ticket
        )?;
        if !follow {
            return Ok(());
        }
    } else {
        let start = rendered.len().saturating_sub(tail);
        for line in &rendered[start..] {
            writeln!(out, "{line}")?;
        }
    }

    if follow {
        loop {
            sleeper.sleep(2);
            let appended = read_appended(path, offset)?;
            offset = appended.offset;
            let appended = String::from_utf8_lossy(&appended.bytes);
            for line in render_appended_transcript(transcripts, &mut pending, &appended) {
                writeln!(out, "{line}")?;
            }
        }
    }

    Ok(())
}

/// Renders the complete lines of `pending` plus newly `appended` transcript
/// text via [`crate::agent::Transcripts::render`], leaving any trailing
/// partial line (one the agent has not finished writing) in `pending` for
/// the next call. Used by [`logs`]'s transcript `--follow` loop so an entry
/// split across two reads is rendered once, whole.
fn render_appended_transcript(
    transcripts: &dyn crate::agent::Transcripts,
    pending: &mut String,
    appended: &str,
) -> Vec<String> {
    pending.push_str(appended);
    let Some(end) = pending.rfind('\n') else {
        return Vec::new();
    };
    let complete: String = pending.drain(..=end).collect();
    transcripts.render(&complete)
}

/// `tm runs register --kind <KIND> <KEY>`: a thin wrapper around
/// [`register_session`], letting a skill invoked directly (e.g.
/// `/bugbot-triage`, which has no reason to call `tm ticket audit`/`create`)
/// adopt the same session-registration path those Rust commands already
/// call as their own first turn. See `docs/plans/bugbot-watch.md`'s
/// "Adoption" section.
///
/// No new logic beyond uppercasing `key` into a ticket: a no-op (does
/// nothing, prints nothing) when `env.session_id` is absent, matching
/// [`register_session`]'s own no-op contract. Registration failures are
/// swallowed here too, matching every existing call site
/// (`tm ticket audit`/`create`): a broken runs DB or marker directory must
/// never fail this command, since registration is pure telemetry.
pub fn register(
    store: &RunStore,
    scope: Option<&str>,
    sessions_dir: &Path,
    env: &SessionEnv,
    kind: &str,
    key: &str,
) {
    let ticket = key.to_uppercase();
    let _ = register_session(store, scope, sessions_dir, env, kind, &ticket);
}

/// Format `secs` as a short human-readable age.
///
/// Buckets: under a minute as `{s}s`; under an hour as `{m}m`; under a day
/// as `{h}h{mm:02}m`; otherwise `{d}d{h}h`. Negative values (clock skew)
/// clamp to `0s`.
pub fn format_age(secs: i64) -> String {
    let secs = secs.max(0);

    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h{m:02}m")
    } else {
        let d = secs / 86400;
        let h = (secs % 86400) / 3600;
        format!("{d}d{h}h")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::claude::ClaudeRunner;
    use crate::agent::claude::transcript::ClaudeTranscripts;
    use tempfile::tempdir;

    fn open_store(dir: &std::path::Path) -> RunStore {
        RunStore::open(&dir.join("runs.db")).expect("open should succeed")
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

    #[test]
    fn start_prints_only_the_run_id() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        start(&store, &start_params("PROJ-1"), &mut out).expect("should succeed");

        assert_eq!(String::from_utf8(out).unwrap(), "1\n");
    }

    #[test]
    fn finish_prints_run_id_and_lowercase_status() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                ..FinishRun::default()
            },
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Finished run {id}: done\n")
        );
    }

    #[test]
    fn hibernate_idle_prints_each_hibernated_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store
            .start_run(&StartRun {
                pid: Some(4242),
                ..start_params("PROJ-1")
            })
            .unwrap();
        store.update_session_id(id, "sess-1").unwrap();
        store.update_tmux_session(id, "tm-proj-proj-1").unwrap();
        crate::work::hibernate::record_launch(
            &store,
            id,
            &crate::work::hibernate::LaunchRecord {
                window: "work".to_string(),
                resume: ClaudeRunner.resume_spec(&crate::agent::AgentInvocation {
                    program: "claude".to_string(),
                    args: vec!["prompt".to_string()],
                    env_set: Vec::new(),
                    env_remove: Vec::new(),
                }),
            },
        )
        .unwrap();
        store.backdate_heartbeat_for_tests(id, 200);
        let tmux = crate::work::tmux::FakeTmuxOps::new();
        let mut out = Vec::new();

        hibernate_idle(&store, &tmux, 120, &|_| true, &|_| {}, &mut out).unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Hibernated run {id} (PROJ-1): idle past 120m\n")
        );
    }

    #[test]
    fn hibernate_idle_prints_nothing_when_nothing_is_idle() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        hibernate_idle(
            &store,
            &crate::work::tmux::FakeTmuxOps::new(),
            120,
            &|_| true,
            &|_| {},
            &mut out,
        )
        .unwrap();

        assert!(out.is_empty(), "reap already prints the nothing-to-do line");
    }

    fn done() -> FinishRun {
        FinishRun {
            status: RunStatus::Done,
            ..FinishRun::default()
        }
    }

    /// `--keep-status` (GitHub issue #150): a SessionEnd after the
    /// auto-review loop flagged its round for review records the session's
    /// usage but leaves the flag in place.
    #[test]
    fn finish_keep_status_keeps_a_flagged_runs_status_and_records_its_usage() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.flag_for_review(id).unwrap();
        let guard = FinishGuard {
            keep_status: true,
            ..FinishGuard::default()
        };
        let outcome = FinishRun {
            status: RunStatus::Done,
            session_id: Some("sess-1".to_string()),
            ..FinishRun::default()
        };
        let mut out = Vec::new();

        finish(&store, id, &outcome, false, &guard, &ClaudeRunner, &mut out).unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Review);
        assert_eq!(run.session_id.as_deref(), Some("sess-1"));
        assert!(run.ended_at.is_some(), "the flagged row is now ended");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Finished run {id}: review\n")
        );
    }

    #[test]
    fn finish_keep_status_keeps_a_blocked_runs_status() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let blocked = FinishRun {
            status: RunStatus::Blocked,
            ..FinishRun::default()
        };
        store.finish_run(id, &blocked).unwrap();
        let guard = FinishGuard {
            keep_status: true,
            ..FinishGuard::default()
        };
        let mut out = Vec::new();

        finish(&store, id, &done(), false, &guard, &ClaudeRunner, &mut out).unwrap();

        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Blocked
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Finished run {id}: blocked\n")
        );
    }

    #[test]
    fn finish_keep_status_still_finishes_a_running_run_with_the_given_status() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let guard = FinishGuard {
            keep_status: true,
            ..FinishGuard::default()
        };
        let mut out = Vec::new();

        finish(&store, id, &done(), false, &guard, &ClaudeRunner, &mut out).unwrap();

        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Done
        );
    }

    #[test]
    fn finish_keep_status_still_refuses_a_hibernated_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.hibernate_run(id).unwrap();
        let guard = FinishGuard {
            keep_status: true,
            ..FinishGuard::default()
        };
        let mut out = Vec::new();

        let err = finish(&store, id, &done(), false, &guard, &ClaudeRunner, &mut out)
            .expect_err("a hibernated run is not finished");

        assert!(matches!(err, RunsCliError::Hibernated(run) if run == id));
    }

    /// `--if-running`: the SessionEnd hook's create fallback must not
    /// overwrite a row merge or an in-session `tm ticket create` already
    /// finished (GitHub issue #156).
    #[test]
    fn finish_if_running_leaves_an_already_finished_run_alone() {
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
        let guard = FinishGuard {
            if_running: true,
            if_kind: None,
            ..FinishGuard::default()
        };
        let mut out = Vec::new();

        finish(&store, id, &done(), false, &guard, &ClaudeRunner, &mut out)
            .expect("a guarded no-op is not an error");

        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Failed
        );
        assert!(String::from_utf8(out).unwrap().contains("not running"));
    }

    #[test]
    fn finish_if_running_treats_a_missing_run_as_not_running() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let guard = FinishGuard {
            if_running: true,
            if_kind: None,
            ..FinishGuard::default()
        };
        let mut out = Vec::new();

        finish(&store, 42, &done(), false, &guard, &ClaudeRunner, &mut out)
            .expect("a guarded no-op is not an error");
    }

    #[test]
    fn finish_if_running_finishes_a_running_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let guard = FinishGuard {
            if_running: true,
            if_kind: None,
            ..FinishGuard::default()
        };
        let mut out = Vec::new();

        finish(&store, id, &done(), false, &guard, &ClaudeRunner, &mut out).unwrap();

        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Done
        );
    }

    /// `--if-kind`: an audit session that never recorded a verdict must not
    /// be marked `done` by the create fallback (GitHub issue #156).
    #[test]
    fn finish_if_kind_leaves_a_run_of_another_kind_alone() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut params = start_params("PROJ-1");
        params.kind = "audit".to_string();
        let id = store.start_run(&params).unwrap();
        let guard = FinishGuard {
            if_running: false,
            if_kind: Some("create".to_string()),
            ..FinishGuard::default()
        };
        let mut out = Vec::new();

        finish(&store, id, &done(), false, &guard, &ClaudeRunner, &mut out).unwrap();

        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Running
        );
    }

    #[test]
    fn finish_if_kind_finishes_a_run_of_that_kind() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut params = start_params("new-ticket");
        params.kind = "create".to_string();
        let id = store.start_run(&params).unwrap();
        let guard = FinishGuard {
            if_running: true,
            if_kind: Some("create".to_string()),
            ..FinishGuard::default()
        };
        let mut out = Vec::new();

        finish(&store, id, &done(), false, &guard, &ClaudeRunner, &mut out).unwrap();

        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Done
        );
    }

    /// The session-end hooks finish with `--status done` and swallow
    /// errors; refusing here is what keeps an agent stopped for
    /// hibernation from closing its own run (GitHub issue #64).
    #[test]
    fn finish_refuses_a_hibernated_run_unless_forced() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.hibernate_run(id).unwrap();
        let done = FinishRun {
            status: RunStatus::Done,
            ..FinishRun::default()
        };
        let mut out = Vec::new();

        let err = finish(
            &store,
            id,
            &done,
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut out,
        )
        .expect_err("a hibernated run is not finished by default");
        assert!(matches!(err, RunsCliError::Hibernated(run) if run == id));
        assert!(out.is_empty());
        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Hibernated
        );

        finish(
            &store,
            id,
            &done,
            true,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut out,
        )
        .expect("forced finish");
        assert_eq!(
            store.run_by_id(id).unwrap().unwrap().status,
            RunStatus::Done
        );
    }

    #[test]
    fn finish_unknown_run_id_errors_and_prints_nothing() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        let err = finish(
            &store,
            999,
            &FinishRun::default(),
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(
            err,
            RunsCliError::Store(RunStoreError::RunNotFound(999))
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn finish_stores_valid_model_usage_json_verbatim_for_an_unpriced_model() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                model_usage: Some(r#"{"claude-unpriced-model":{"inputTokens":146}}"#.to_string()),
                ..FinishRun::default()
            },
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut out,
        )
        .expect("should succeed");

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        let usage = crate::runs::parse_model_usage(run.model_usage.as_deref().unwrap())
            .expect("stored model_usage should parse");
        let unpriced = &usage["claude-unpriced-model"];
        assert_eq!(unpriced.input_tokens, 146);
        assert_eq!(
            unpriced.cost_usd, None,
            "a model absent from the price table gets no estimate injected"
        );
        assert!(!unpriced.estimated);
    }

    #[test]
    fn finish_estimates_missing_cost_for_a_priced_model_and_marks_it_estimated() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                model_usage: Some(
                    r#"{"claude-sonnet-5":{"inputTokens":1000000,"outputTokens":0,"cacheReadInputTokens":0,"cacheCreationInputTokens":0}}"#
                        .to_string(),
                ),
                ..FinishRun::default()
            },
            false, &FinishGuard::default(), &ClaudeRunner,
            &mut out,
        )
        .expect("should succeed");

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        let usage = crate::runs::parse_model_usage(run.model_usage.as_deref().unwrap())
            .expect("stored model_usage should parse");
        let sonnet = &usage["claude-sonnet-5"];
        assert_eq!(sonnet.cost_usd, Some(3.00));
        assert!(sonnet.estimated);
        assert_eq!(
            run.cost_usd,
            Some(3.00),
            "finish should roll the estimated cost up into runs.cost_usd when none was given explicitly"
        );
    }

    #[test]
    fn finish_never_overwrites_an_explicitly_given_cost_usd_with_the_rollup() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                cost_usd: Some(42.0),
                model_usage: Some(
                    r#"{"claude-sonnet-5":{"inputTokens":1000000,"outputTokens":0,"cacheReadInputTokens":0,"cacheCreationInputTokens":0}}"#
                        .to_string(),
                ),
                ..FinishRun::default()
            },
            false, &FinishGuard::default(), &ClaudeRunner,
            &mut out,
        )
        .expect("should succeed");

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.cost_usd, Some(42.0));
    }

    #[test]
    fn finish_rejects_malformed_model_usage_json_and_stores_nothing() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        let err = finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                model_usage: Some("not json".to_string()),
                ..FinishRun::default()
            },
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(err, RunsCliError::InvalidModelUsageJson(_)));
        assert!(out.is_empty());

        let run = store.run_by_id(id).unwrap().expect("expected a run");
        assert_eq!(run.model_usage, None);
        assert_eq!(run.status, RunStatus::Running);
    }

    #[test]
    fn finish_rejects_model_usage_json_that_is_not_an_object() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        let err = finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                model_usage: Some("[1,2,3]".to_string()),
                ..FinishRun::default()
            },
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(err, RunsCliError::InvalidModelUsageJson(_)));
    }

    #[test]
    fn event_prints_confirmation_and_records_kind() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        event(
            &store,
            id,
            &no_footprint,
            "tool_use",
            Some(r#"{"file":"a.rs"}"#),
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Recorded tool_use for run {id}\n")
        );

        let mut list_out = Vec::new();
        list(&store, None, &no_footprint, &mut list_out).unwrap();
        let list_output = String::from_utf8(list_out).unwrap();
        assert!(
            list_output.contains("tool_use"),
            "list output should show the recorded event kind: {list_output}"
        );
    }

    #[test]
    fn event_without_detail_succeeds() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        event(&store, id, &no_footprint, "stop", None, &mut out).expect("should succeed");

        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Recorded stop for run {id}\n")
        );
    }

    #[test]
    fn event_invalid_json_detail_errors_and_inserts_nothing() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        let err = event(
            &store,
            id,
            &no_footprint,
            "tool_use",
            Some("not json"),
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(err, RunsCliError::InvalidDetailJson(_)));
        assert!(out.is_empty());

        let mut list_out = Vec::new();
        list(&store, None, &no_footprint, &mut list_out).unwrap();
        let list_output = String::from_utf8(list_out).unwrap();
        assert!(
            !list_output.contains("tool_use"),
            "no event should have been recorded: {list_output}"
        );
    }

    #[test]
    fn event_agent_usage_kind_rejects_non_json_detail() {
        // Pins that `--kind agent_usage` goes through the same generic
        // JSON validation as every other kind (see `event`'s doc comment)
        // rather than some kind-specific check, so a future refactor that
        // special-cases kinds can't silently drop this validation for
        // agent_usage.
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        let err = event(
            &store,
            id,
            &no_footprint,
            "agent_usage",
            Some("not json"),
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(err, RunsCliError::InvalidDetailJson(_)));
        assert!(out.is_empty());

        let mut list_out = Vec::new();
        list(&store, None, &no_footprint, &mut list_out).unwrap();
        let list_output = String::from_utf8(list_out).unwrap();
        assert!(
            !list_output.contains("agent_usage"),
            "no event should have been recorded: {list_output}"
        );
    }

    #[test]
    fn event_unknown_run_id_errors() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        let err =
            event(&store, 999, &no_footprint, "tool_use", None, &mut out).expect_err("should fail");

        assert!(matches!(
            err,
            RunsCliError::Store(RunStoreError::RunNotFound(999))
        ));
        assert!(out.is_empty());
    }

    fn no_footprint(_pid: u32) -> Option<u64> {
        None
    }

    #[test]
    fn event_samples_the_runs_footprint() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store
            .start_run(&StartRun {
                pid: Some(7),
                ..start_params("PROJ-1")
            })
            .unwrap();
        let mut out = Vec::new();

        event(&store, id, &|_| Some(4096), "tool_use", None, &mut out).unwrap();

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.mem_peak_bytes, Some(4096));
    }

    #[test]
    fn list_samples_live_runs_and_shows_their_current_footprint() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store
            .start_run(&StartRun {
                pid: Some(7),
                ..start_params("PROJ-1")
            })
            .unwrap();
        let mut out = Vec::new();

        list(
            &store,
            None,
            &|_| Some(3 * 1024 * 1024 * 1024 / 2),
            &mut out,
        )
        .unwrap();

        let output = String::from_utf8(out).unwrap();
        assert!(output.lines().next().unwrap().contains("MEM"), "{output}");
        assert!(output.contains("1.5 GB"), "{output}");
    }

    #[test]
    fn list_shows_the_peak_footprint_of_a_finished_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.record_footprint(id, 2 * 1024 * 1024 * 1024).unwrap();
        store.record_footprint(id, 100 * 1024 * 1024).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        let mut out = Vec::new();

        list(&store, None, &no_footprint, &mut out).unwrap();

        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("2.0 GB"), "{output}");
        assert!(!output.contains("100 MB"), "{output}");
    }

    #[test]
    fn list_with_no_runs_prints_no_runs_recorded() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        list(&store, None, &no_footprint, &mut out).expect("should succeed");

        assert_eq!(String::from_utf8(out).unwrap(), "No runs recorded.\n");
    }

    #[test]
    fn list_by_outcome_prints_a_row_per_bucket_including_empty_ones() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        list_by_outcome(&store, None, &mut out).expect("should succeed");

        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("not measured"), "got: {output:?}");
        assert!(output.contains("clean"), "got: {output:?}");
        assert!(output.contains("findings"), "got: {output:?}");
    }

    #[test]
    fn list_by_outcome_reports_run_counts_and_total_cost_per_bucket() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let clean_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                clean_id,
                &FinishRun {
                    status: RunStatus::Done,
                    cost_usd: Some(2.5),
                    findings_count: Some(0),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let dirty_id = store.start_run(&start_params("PROJ-2")).unwrap();
        store
            .finish_run(
                dirty_id,
                &FinishRun {
                    status: RunStatus::Review,
                    cost_usd: Some(4.0),
                    findings_count: Some(2),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let unmeasured_id = store.start_run(&start_params("PROJ-3")).unwrap();
        store
            .finish_run(
                unmeasured_id,
                &FinishRun {
                    status: RunStatus::Done,
                    cost_usd: Some(1.0),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let mut out = Vec::new();
        list_by_outcome(&store, None, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        let clean_line = output
            .lines()
            .find(|l| l.starts_with("clean"))
            .expect("expected a clean row");
        assert!(clean_line.contains('1'), "got: {clean_line:?}");
        assert!(clean_line.contains("2.50"), "got: {clean_line:?}");

        let findings_line = output
            .lines()
            .find(|l| l.starts_with("findings"))
            .expect("expected a findings row");
        assert!(findings_line.contains('1'), "got: {findings_line:?}");
        assert!(findings_line.contains("4.00"), "got: {findings_line:?}");

        let not_measured_line = output
            .lines()
            .find(|l| l.starts_with("not measured"))
            .expect("expected a not measured row");
        assert!(
            not_measured_line.contains('1'),
            "got: {not_measured_line:?}"
        );
        assert!(
            not_measured_line.contains("1.00"),
            "got: {not_measured_line:?}"
        );
    }

    #[test]
    fn list_by_outcome_renders_dash_for_a_bucket_with_no_cost_data() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        list_by_outcome(&store, None, &mut out).expect("should succeed");

        let output = String::from_utf8(out).unwrap();
        let clean_line = output
            .lines()
            .find(|l| l.starts_with("clean"))
            .expect("expected a clean row");
        assert!(clean_line.contains('-'), "got: {clean_line:?}");
    }

    #[test]
    fn list_by_retro_prints_a_row_per_bucket_including_empty_ones() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        list_by_retro(&store, None, &mut out).expect("should succeed");

        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("clean"), "got: {output:?}");
        assert!(output.contains("defect"), "got: {output:?}");
    }

    #[test]
    fn list_by_retro_reports_ticket_and_run_costs_and_excludes_ticket_with_no_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let clean_id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                clean_id,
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
                crate::runs::RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();

        let defect_id = store.start_run(&start_params("PROJ-2")).unwrap();
        store
            .finish_run(
                defect_id,
                &FinishRun {
                    status: RunStatus::Done,
                    cost_usd: Some(10.0),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-2",
                crate::runs::RetroVerdict::Defect,
                Some(crate::runs::RetroSeverity::Major),
                None,
            )
            .unwrap();

        // PROJ-3 shipped a defect but has no recorded run at all.
        store
            .record_retro(
                crate::runs::TEST_SCOPE,
                "PROJ-3",
                crate::runs::RetroVerdict::Defect,
                Some(crate::runs::RetroSeverity::Minor),
                None,
            )
            .unwrap();

        let mut out = Vec::new();
        list_by_retro(&store, None, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        let clean_line = output
            .lines()
            .find(|l| l.starts_with("clean"))
            .expect("expected a clean row");
        assert!(clean_line.contains("5.00"), "got: {clean_line:?}");

        let defect_line = output
            .lines()
            .find(|l| l.starts_with("defect"))
            .expect("expected a defect row");
        assert!(defect_line.contains("10.00"), "got: {defect_line:?}");
        assert!(
            !defect_line.contains("20.00"),
            "PROJ-3's missing run must not be counted as $0: {defect_line:?}"
        );
    }

    #[test]
    fn list_by_retro_respects_kind_filter() {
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
                crate::runs::RetroVerdict::Clean,
                None,
                None,
            )
            .unwrap();

        let mut out = Vec::new();
        list_by_retro(&store, Some("lane"), &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        let clean_line = output
            .lines()
            .find(|l| l.starts_with("clean"))
            .expect("expected a clean row");
        assert!(clean_line.contains("5.00"), "got: {clean_line:?}");
        assert!(!clean_line.contains("1.00"), "got: {clean_line:?}");
    }

    #[test]
    fn list_prints_header_and_row_for_a_run_with_no_events() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        list(&store, None, &no_footprint, &mut out).expect("should succeed");

        let output = String::from_utf8(out).unwrap();
        let mut lines = output.lines();
        assert_eq!(
            lines.next(),
            Some("TICKET  LANE     KIND  STATUS   AGE  MEM  LAST EVENT")
        );
        let row = lines.next().expect("should have a data row");
        assert_eq!(row, "PROJ-1  backend  lane  running  0s   -    -");
        assert!(lines.next().is_none());
    }

    #[test]
    fn list_kind_filter_restricts_rows() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .start_run(&StartRun {
                kind: "audit".to_string(),
                ..start_params("PROJ-2")
            })
            .unwrap();
        let mut out = Vec::new();

        list(&store, Some("audit"), &no_footprint, &mut out).expect("should succeed");

        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("PROJ-2"));
        assert!(!output.contains("PROJ-1"));
    }

    #[test]
    fn last_event_column_formats_kind_and_age_when_present() {
        let run = RunSummary {
            id: 1,
            ticket: "PROJ-1".to_string(),
            lane: "backend".to_string(),
            kind: "lane".to_string(),
            status: RunStatus::Running,
            age_secs: 120,
            ended_age_secs: None,
            heartbeat_age_secs: Some(5),
            last_event_kind: Some("tool_use".to_string()),
            last_event_age_secs: Some(45),
            awaiting_input: false,
            scope: String::new(),
            mem_current_bytes: None,
            mem_peak_bytes: None,
        };

        assert_eq!(last_event_column(&run), "tool_use 45s ago");
    }

    #[test]
    fn last_event_column_is_dash_when_absent() {
        let run = RunSummary {
            id: 1,
            ticket: "PROJ-1".to_string(),
            lane: "backend".to_string(),
            kind: "lane".to_string(),
            status: RunStatus::Running,
            age_secs: 120,
            ended_age_secs: None,
            heartbeat_age_secs: Some(5),
            last_event_kind: None,
            last_event_age_secs: None,
            awaiting_input: false,
            scope: String::new(),
            mem_current_bytes: None,
            mem_peak_bytes: None,
        };

        assert_eq!(last_event_column(&run), "-");
    }

    #[test]
    fn format_age_seconds_bucket() {
        assert_eq!(format_age(0), "0s");
        assert_eq!(format_age(45), "45s");
        assert_eq!(format_age(59), "59s");
    }

    #[test]
    fn format_age_minutes_bucket() {
        assert_eq!(format_age(60), "1m");
        assert_eq!(format_age(180), "3m");
        assert_eq!(format_age(3599), "59m");
    }

    #[test]
    fn format_age_hours_bucket() {
        assert_eq!(format_age(3600), "1h00m");
        assert_eq!(format_age(7505), "2h05m");
        assert_eq!(format_age(86399), "23h59m");
    }

    #[test]
    fn format_age_days_bucket() {
        assert_eq!(format_age(86400), "1d0h");
        assert_eq!(format_age(86400 + 4 * 3600), "1d4h");
    }

    #[test]
    fn format_age_negative_clamps_to_zero_seconds() {
        assert_eq!(format_age(-5), "0s");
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

    /// The picker contract: line 1 is the machine token, line 2 the reason.
    #[test]
    fn kill_safety_prints_the_tier_token_first_then_the_reason() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store.update_tmux_session(id, "tm-x-proj-1").unwrap();
        let tmux = crate::work::tmux::FakeTmuxOps::new();
        let gh = crate::github::gh_cli::FakeGhCli::new();
        let mut out = Vec::new();

        kill_safety(&store, &tmux, &gh, &always_alive, "tm-x-proj-1", &mut out)
            .expect("should succeed");

        let printed = String::from_utf8(out).unwrap();
        let mut lines = printed.lines();
        assert_eq!(lines.next(), Some("live-run"));
        assert!(lines.next().unwrap_or_default().contains("PROJ-1"));
    }

    #[test]
    fn kill_safety_prints_unknown_for_a_foreign_session() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let tmux = crate::work::tmux::FakeTmuxOps::new();
        let gh = crate::github::gh_cli::FakeGhCli::new();
        let mut out = Vec::new();

        kill_safety(&store, &tmux, &gh, &always_alive, "scratch", &mut out)
            .expect("should succeed");

        assert!(String::from_utf8(out).unwrap().starts_with("unknown\n"));
    }

    #[test]
    fn reap_prints_nothing_to_reap_when_none_qualify() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        reap(&store, 10, &always_alive, &session_alive, &mut out).expect("should succeed");

        assert_eq!(String::from_utf8(out).unwrap(), "Nothing to reap.\n");
    }

    #[test]
    fn reap_prints_a_line_per_reaped_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        // `RunStore` keeps its connection private, so this test can't
        // backdate the heartbeat directly (see runs::tests for that kind of
        // coverage). Instead, let a moment of real time pass and reap with
        // `--stale-after 0`, so the freshly-started run's `started_at` is
        // already "stale" relative to "now".
        std::thread::sleep(std::time::Duration::from_millis(10));
        let mut out = Vec::new();

        reap(&store, 0, &always_dead, &session_alive, &mut out).expect("should succeed");

        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Reaped run {id} (PROJ-1): stale\n")
        );
    }

    #[test]
    fn show_prints_header_and_events_for_latest_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    session_id: Some("sess-abc".to_string()),
                    cost_usd: Some(1.5),
                    num_turns: Some(3),
                    pr_url: Some("https://example.invalid/pr/1".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "tool_use",
            Some(r#"{"file":"a.rs"}"#),
            &mut Vec::new(),
        )
        .unwrap();
        event(&store, id, &no_footprint, "stop", None, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        show(&store, None, "proj-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.starts_with(&format!("Run {id}: PROJ-1 [backend/lane] done\n")));
        assert!(output.contains("session sess-abc\n"));
        assert!(output.contains("pr https://example.invalid/pr/1\n"));
        assert!(output.contains("cost $1.50 / 3 turns\n"));
        assert!(output.contains("tool_use  {\"file\":\"a.rs\"}"));
        assert!(output.contains("  stop\n") || output.ends_with("  stop\n"));
        assert!(!output.contains("blocker"));
    }

    #[test]
    fn show_renders_not_measured_when_findings_count_is_null() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let mut out = Vec::new();
        show(&store, None, "proj-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(
            output.contains("findings not measured\n"),
            "got: {output:?}"
        );
    }

    #[test]
    fn show_renders_zero_findings_as_clean_not_bare_zero() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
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

        let mut out = Vec::new();
        show(&store, None, "proj-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("findings 0 (clean)\n"), "got: {output:?}");
    }

    #[test]
    fn show_renders_a_nonzero_findings_count() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Review,
                    findings_count: Some(4),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let mut out = Vec::new();
        show(&store, None, "proj-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("findings 4\n"), "got: {output:?}");
    }

    #[test]
    fn show_renders_friendly_tool_event_detail() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "tool",
            Some(r#"{"tool":"Bash","summary":"cargo test"}"#),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("tool  Bash — cargo test"));
        assert!(!output.contains("\"tool\":\"Bash\""));
    }

    #[test]
    fn show_falls_back_to_raw_detail_for_unrecognized_shape() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "tool_use",
            Some(r#"{"file":"a.rs"}"#),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("tool_use  {\"file\":\"a.rs\"}"));
    }

    #[test]
    fn show_prints_tools_summary_line_before_checklist() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "tool",
            Some(r#"{"tool":"Bash"}"#),
            &mut Vec::new(),
        )
        .unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "tool",
            Some(r#"{"tool":"Bash"}"#),
            &mut Vec::new(),
        )
        .unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "tool",
            Some(r#"{"tool":"Edit"}"#),
            &mut Vec::new(),
        )
        .unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "checklist",
            Some(r#"{"items":[{"text":"write tests","done":true}]}"#),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("Tools: Bash \u{d7}2, Edit \u{d7}1"));
        let tools_pos = output.find("Tools:").unwrap();
        let checklist_pos = output.find("Checklist").unwrap();
        assert!(
            tools_pos < checklist_pos,
            "expected Tools summary before checklist section: {output}"
        );
    }

    #[test]
    fn show_with_no_tool_events_has_no_tools_line() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(&store, id, &no_footprint, "stop", None, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(!output.contains("Tools:"));
    }

    #[test]
    fn show_prints_events_newest_first() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(&store, id, &no_footprint, "first", None, &mut Vec::new()).unwrap();
        event(&store, id, &no_footprint, "second", None, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        let first_pos = output.find("second").expect("second event present");
        let second_pos = output.find("first").expect("first event present");
        assert!(
            first_pos < second_pos,
            "expected newest event (second) to print before oldest event (first): {output}"
        );
    }

    #[test]
    fn show_prints_checklist_section_above_events() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "checklist",
            Some(r#"{"items":[{"text":"write tests","done":true},{"text":"implement","done":false}]}"#),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("Checklist (1/2 done)"));
        assert!(output.contains("[x] write tests"));
        assert!(output.contains("[ ] implement"));
        let checklist_pos = output.find("Checklist").unwrap();
        let event_pos = output.find("checklist  1/2 done").unwrap();
        assert!(
            checklist_pos < event_pos,
            "expected checklist section before event timeline: {output}"
        );
    }

    #[test]
    fn show_with_no_checklist_has_no_checklist_section() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(&store, id, &no_footprint, "tool_use", None, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(!output.contains("Checklist"));
    }

    #[test]
    fn show_prefers_authoritative_model_usage_over_live_events() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "usage",
            Some(r#"{"models":{"claude-fable-5":{"outputTokens":1}}}"#),
            &mut Vec::new(),
        )
        .unwrap();
        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                model_usage: Some(
                    r#"{"claude-fable-5":{"outputTokens":58564,"costUSD":12.996}}"#.to_string(),
                ),
                ..FinishRun::default()
            },
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("Model usage"));
        assert!(!output.contains("Model usage (live)"));
        assert!(output.contains("$13.00"));
        assert!(output.contains("out 58.6k"));
    }

    #[test]
    fn show_falls_back_to_live_usage_events_while_running() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "usage",
            Some(r#"{"models":{"claude-fable-5":{"outputTokens":58564}}}"#),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("Model usage (live)"));
        assert!(output.contains("out 58.6k"));
        assert!(!output.contains('$'));
    }

    #[test]
    fn show_with_no_model_usage_has_no_model_usage_section() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                ..FinishRun::default()
            },
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(!output.contains("Model usage"));
    }

    const AGENT_USAGE_FIXTURE: &str = r#"{"agentType": "elixir-implementer", "description": "Implement AX-404 UI threading", "model": "claude-sonnet-5", "outputTokens": 1143, "inputTokens": 2, "cacheReadInputTokens": 87519, "cacheCreationInputTokens": 3012, "totalToolUseCount": 38, "durationMs": 193659}"#;

    #[test]
    fn show_prints_agent_usage_section_after_model_usage() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                model_usage: Some(
                    r#"{"claude-sonnet-5":{"outputTokens":58564,"costUSD":12.996}}"#.to_string(),
                ),
                ..FinishRun::default()
            },
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut Vec::new(),
        )
        .unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "agent_usage",
            Some(AGENT_USAGE_FIXTURE),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("Agent usage"));
        assert!(output.contains("elixir-implementer"));
        assert!(output.contains("out 1.1k"));

        let model_usage_pos = output.find("Model usage").unwrap();
        let agent_usage_pos = output.find("Agent usage").unwrap();
        assert!(
            model_usage_pos < agent_usage_pos,
            "expected Agent usage section after Model usage: {output}"
        );
    }

    #[test]
    fn show_with_no_agent_usage_events_has_no_agent_usage_section() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(&store, id, &no_footprint, "tool_use", None, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(!output.contains("Agent usage"));
    }

    #[test]
    fn show_with_no_events_prints_placeholder() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("(no events)"));
        assert!(!output.contains("ended "));
        assert!(!output.contains("session "));
    }

    #[test]
    fn show_unknown_ticket_errors() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        let err = show(
            &store,
            None,
            "PROJ-404",
            None,
            false,
            &ClaudeRunner,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(
            err,
            RunsCliError::NoRunForTicket { ticket } if ticket == "PROJ-404"
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn show_json_unknown_ticket_errors_and_prints_nothing() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        let err = show(
            &store,
            None,
            "PROJ-404",
            None,
            true,
            &ClaudeRunner,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(
            err,
            RunsCliError::NoRunForTicket { ticket } if ticket == "PROJ-404"
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn show_kind_filter_disambiguates_shadowing_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        store
            .start_run(&StartRun {
                kind: "audit".to_string(),
                ..start_params("PROJ-1")
            })
            .unwrap();
        let mut out = Vec::new();

        show(
            &store,
            None,
            "PROJ-1",
            Some("lane"),
            false,
            &ClaudeRunner,
            &mut out,
        )
        .expect("should succeed");

        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("[backend/lane]"));
    }

    #[test]
    fn show_kind_filter_errors_when_no_run_of_that_kind() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap();
        let mut out = Vec::new();

        let err = show(
            &store,
            None,
            "PROJ-1",
            Some("audit"),
            false,
            &ClaudeRunner,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(
            err,
            RunsCliError::NoRunForTicket { ticket } if ticket == "PROJ-1"
        ));
    }

    #[test]
    fn show_json_kind_filter_disambiguates_shadowing_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        store
            .start_run(&StartRun {
                kind: "audit".to_string(),
                ..start_params("PROJ-1")
            })
            .unwrap();
        let mut out = Vec::new();

        show(
            &store,
            None,
            "PROJ-1",
            Some("lane"),
            true,
            &ClaudeRunner,
            &mut out,
        )
        .expect("should succeed");

        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");
        assert_eq!(value["run"]["kind"], "lane");
    }

    #[test]
    fn show_json_happy_path_has_expected_fields() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    session_id: Some("sess-abc".to_string()),
                    cost_usd: Some(1.5),
                    num_turns: Some(3),
                    pr_url: Some("https://example.invalid/pr/1".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "tool",
            Some(r#"{"tool":"Bash"}"#),
            &mut Vec::new(),
        )
        .unwrap();
        event(&store, id, &no_footprint, "stop", None, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        show(&store, None, "proj-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        let value: serde_json::Value =
            serde_json::from_str(&output).expect("output should be valid JSON");

        assert_eq!(value["run"]["id"], id);
        assert_eq!(value["run"]["ticket"], "PROJ-1");
        assert_eq!(value["run"]["lane"], "backend");
        assert_eq!(value["run"]["kind"], "lane");
        assert_eq!(value["run"]["status"], "done");
        assert_eq!(value["run"]["session_id"], "sess-abc");
        assert_eq!(value["run"]["worktree"], "/tmp/wt");
        assert_eq!(value["run"]["branch"], serde_json::Value::Null);
        assert_eq!(value["run"]["pid"], serde_json::Value::Null);
        assert_eq!(value["run"]["cost_usd"], 1.5);
        assert_eq!(value["run"]["num_turns"], 3);
        assert_eq!(value["run"]["pr_url"], "https://example.invalid/pr/1");
        assert_eq!(value["run"]["blocker"], serde_json::Value::Null);
        assert_eq!(value["run"]["findings_count"], serde_json::Value::Null);
        assert!(value["run"]["started_at"].is_string());
        assert!(value["run"]["age_secs"].is_number());

        assert_eq!(
            value["tool_counts"],
            serde_json::json!([{"tool": "Bash", "count": 1}])
        );

        let events = value["events"].as_array().expect("events should be array");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["kind"], "tool");
        assert_eq!(events[0]["detail"], r#"{"tool":"Bash"}"#);
        assert_eq!(events[1]["kind"], "stop");
        assert_eq!(events[1]["detail"], serde_json::Value::Null);
    }

    #[test]
    fn show_json_distinguishes_zero_findings_from_null() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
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

        let mut out = Vec::new();
        show(&store, None, "proj-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        assert_eq!(value["run"]["findings_count"], 0);
    }

    #[test]
    fn show_json_checklist_and_model_usage_are_null_when_absent() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        assert_eq!(value["checklist"], serde_json::Value::Null);
        assert_eq!(value["model_usage"], serde_json::Value::Null);
        assert_eq!(value["tool_counts"], serde_json::json!([]));
        assert_eq!(value["events"], serde_json::json!([]));
    }

    #[test]
    fn show_json_includes_checklist_done_total_and_items() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "checklist",
            Some(r#"{"items":[{"text":"write tests","done":true},{"text":"implement","done":false}]}"#),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        assert_eq!(value["checklist"]["done"], 1);
        assert_eq!(value["checklist"]["total"], 2);
        assert_eq!(
            value["checklist"]["items"],
            serde_json::json!([
                {"text": "write tests", "done": true},
                {"text": "implement", "done": false},
            ])
        );
    }

    #[test]
    fn show_json_model_usage_source_is_final_when_authoritative() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "usage",
            Some(r#"{"models":{"claude-fable-5":{"outputTokens":1}}}"#),
            &mut Vec::new(),
        )
        .unwrap();
        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                model_usage: Some(
                    r#"{"claude-fable-5":{"outputTokens":58564,"costUSD":12.996}}"#.to_string(),
                ),
                ..FinishRun::default()
            },
            false,
            &FinishGuard::default(),
            &ClaudeRunner,
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        assert_eq!(value["model_usage"]["source"], "final");
        assert_eq!(
            value["model_usage"]["models"]["claude-fable-5"]["outputTokens"],
            58564
        );
        assert_eq!(
            value["model_usage"]["models"]["claude-fable-5"]["costUSD"],
            12.996
        );
    }

    #[test]
    fn show_json_model_usage_source_is_live_while_running() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "usage",
            Some(r#"{"models":{"claude-fable-5":{"outputTokens":58564}}}"#),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        assert_eq!(value["model_usage"]["source"], "live");
        assert_eq!(
            value["model_usage"]["models"]["claude-fable-5"]["outputTokens"],
            58564
        );
        assert!(
            value["model_usage"]["models"]["claude-fable-5"]
                .get("costUSD")
                .is_none()
        );
    }

    #[test]
    fn show_json_model_usage_source_is_estimated_when_the_authoritative_column_holds_a_derived_cost()
     {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                model_usage: Some(
                    r#"{"claude-sonnet-5":{"inputTokens":1000000,"outputTokens":0,"cacheReadInputTokens":0,"cacheCreationInputTokens":0}}"#
                        .to_string(),
                ),
                ..FinishRun::default()
            },
            false, &FinishGuard::default(), &ClaudeRunner,
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        assert_eq!(value["model_usage"]["source"], "estimated");
        assert_eq!(
            value["model_usage"]["models"]["claude-sonnet-5"]["costUSD"],
            3.00
        );
        assert_eq!(
            value["model_usage"]["models"]["claude-sonnet-5"]["estimated"],
            true
        );
    }

    #[test]
    fn show_marks_an_estimated_cost_with_a_tilde_and_labels_the_usage_section() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        finish(
            &store,
            id,
            &FinishRun {
                status: RunStatus::Done,
                model_usage: Some(
                    r#"{"claude-sonnet-5":{"inputTokens":1000000,"outputTokens":0,"cacheReadInputTokens":0,"cacheCreationInputTokens":0}}"#
                        .to_string(),
                ),
                ..FinishRun::default()
            },
            false, &FinishGuard::default(), &ClaudeRunner,
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, false, &ClaudeRunner, &mut out).expect("should succeed");
        let output = String::from_utf8(out).unwrap();

        assert!(
            output.contains("cost ~$3.00"),
            "estimated cost must be tilde-marked in the header: {output}"
        );
        assert!(
            output.contains("Model usage (estimated)"),
            "estimated usage section must say so: {output}"
        );
    }

    #[test]
    fn show_json_agent_usage_is_empty_array_when_absent() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        assert_eq!(value["agent_usage"], serde_json::json!([]));
    }

    #[test]
    fn show_json_agent_usage_has_expected_shape() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "agent_usage",
            Some(AGENT_USAGE_FIXTURE),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        let agent_usage = value["agent_usage"]
            .as_array()
            .expect("agent_usage should be an array");
        assert_eq!(agent_usage.len(), 1);
        let row = &agent_usage[0];
        assert_eq!(row["agent_type"], "elixir-implementer");
        assert_eq!(row["model"], "claude-sonnet-5");
        assert_eq!(row["invocations"], 1);
        assert_eq!(row["outputTokens"], 1143);
        assert_eq!(row["inputTokens"], 2);
        assert_eq!(row["cacheReadInputTokens"], 87519);
        assert_eq!(row["cacheCreationInputTokens"], 3012);
        assert_eq!(row["totalToolUseCount"], 38);
        assert_eq!(row["durationMs"], 193659);
        // No derived orchestrator remainder row per the plan.
        assert!(
            agent_usage
                .iter()
                .all(|row| row["agent_type"] != "orchestrator")
        );
    }

    #[test]
    fn show_json_agent_usage_matches_human_aggregation_for_repeated_agent_type() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "agent_usage",
            Some(AGENT_USAGE_FIXTURE),
            &mut Vec::new(),
        )
        .unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "agent_usage",
            Some(AGENT_USAGE_FIXTURE),
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        let agent_usage = value["agent_usage"].as_array().unwrap();
        assert_eq!(
            agent_usage.len(),
            1,
            "two invocations of the same (agent_type, model) should aggregate to one row"
        );
        assert_eq!(agent_usage[0]["invocations"], 2);
        assert_eq!(agent_usage[0]["outputTokens"], 1143 * 2);

        let mut human_out = Vec::new();
        show(
            &store,
            None,
            "PROJ-1",
            None,
            false,
            &ClaudeRunner,
            &mut human_out,
        )
        .expect("should succeed");
        let human_output = String::from_utf8(human_out).unwrap();
        assert!(human_output.contains("2x"));
        assert!(human_output.contains("out 2.3k"));
    }

    #[test]
    fn show_json_events_are_oldest_first_with_raw_detail() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        event(
            &store,
            id,
            &no_footprint,
            "tool",
            Some(r#"{"tool":"Bash","summary":"cargo test"}"#),
            &mut Vec::new(),
        )
        .unwrap();
        event(&store, id, &no_footprint, "second", None, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        show(&store, None, "PROJ-1", None, true, &ClaudeRunner, &mut out).expect("should succeed");
        let value: serde_json::Value = serde_json::from_str(&String::from_utf8(out).unwrap())
            .expect("output should be valid JSON");

        let events = value["events"].as_array().unwrap();
        assert_eq!(events[0]["kind"], "tool");
        assert_eq!(
            events[0]["detail"],
            r#"{"tool":"Bash","summary":"cargo test"}"#
        );
        assert_eq!(events[1]["kind"], "second");
    }

    // --- scrollback (GitHub issue #78) ---

    /// Archives `window` of `GH-78` to a real file holding `text`.
    fn archive_window(
        store: &RunStore,
        dir: &std::path::Path,
        file: &str,
        window: &str,
        text: &str,
    ) -> std::path::PathBuf {
        let path = dir.join(file);
        std::fs::write(&path, text).unwrap();
        store
            .record_session_archive(&crate::runs::NewSessionArchive {
                scope: "github:acme".to_string(),
                ticket: "GH-78".to_string(),
                session: "tm-acme-gh-78".to_string(),
                window: window.to_string(),
                path: path.to_string_lossy().into_owned(),
            })
            .unwrap();
        path
    }

    #[test]
    fn scrollback_lists_every_archived_window() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let work = archive_window(&store, dir.path(), "a-work.log", "work", "w\n");
        let shell = archive_window(&store, dir.path(), "a-shell.log", "shell", "s\n");

        let mut out = Vec::new();
        scrollback(&store, Some("github:acme"), "gh-78", None, &mut out).unwrap();

        let printed = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = printed.lines().collect();
        assert_eq!(lines.len(), 2, "{printed}");
        assert!(lines[0].contains("work"), "{printed}");
        assert!(lines[0].contains(&*work.to_string_lossy()), "{printed}");
        assert!(lines[1].contains("shell"), "{printed}");
        assert!(lines[1].contains(&*shell.to_string_lossy()), "{printed}");
    }

    #[test]
    fn scrollback_with_a_window_prints_its_newest_archive() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        archive_window(&store, dir.path(), "1-work.log", "work", "old\n");
        archive_window(&store, dir.path(), "2-work.log", "work", "new\n");
        archive_window(&store, dir.path(), "2-shell.log", "shell", "shell\n");

        let mut out = Vec::new();
        scrollback(&store, None, "GH-78", Some("work"), &mut out).unwrap();

        assert_eq!(String::from_utf8(out).unwrap(), "new\n");
    }

    #[test]
    fn scrollback_errors_when_nothing_is_archived() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());

        let err = scrollback(&store, None, "GH-78", None, &mut Vec::new()).unwrap_err();

        assert!(matches!(err, RunsCliError::NoScrollback { .. }), "{err}");
    }

    #[test]
    fn scrollback_errors_for_an_unarchived_window() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        archive_window(&store, dir.path(), "a-work.log", "work", "w\n");

        let err = scrollback(&store, None, "GH-78", Some("nope"), &mut Vec::new()).unwrap_err();

        assert!(matches!(err, RunsCliError::NoScrollback { .. }), "{err}");
    }

    #[test]
    fn scrollback_errors_when_the_archive_file_is_gone() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let path = archive_window(&store, dir.path(), "a-work.log", "work", "w\n");
        std::fs::remove_file(&path).unwrap();

        let err = scrollback(&store, None, "GH-78", Some("work"), &mut Vec::new()).unwrap_err();

        assert!(matches!(err, RunsCliError::LogFileMissing { .. }), "{err}");
    }

    #[test]
    fn resume_prints_only_the_session_id() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    session_id: Some("sess-abc".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let mut out = Vec::new();
        let mut stderr = Vec::new();
        resume(&store, None, "proj-1", &ClaudeRunner, &mut out, &mut stderr)
            .expect("should succeed");

        assert_eq!(String::from_utf8(out).unwrap(), "sess-abc\n");
    }

    #[test]
    fn resume_warns_on_stderr_when_run_is_terminal() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    session_id: Some("sess-abc".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let mut out = Vec::new();
        let mut stderr = Vec::new();
        resume(&store, None, "proj-1", &ClaudeRunner, &mut out, &mut stderr)
            .expect("should succeed");

        let warning = String::from_utf8(stderr).unwrap();
        assert!(warning.contains("PROJ-1"));
        assert!(warning.contains("done"));
        assert!(warning.contains("tm runs reopen"));
        // Still resumable -- the warning must not have touched stdout.
        assert_eq!(String::from_utf8(out).unwrap(), "sess-abc\n");
    }

    #[test]
    fn resume_does_not_warn_when_run_is_running() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store
            .update_session_id(
                store.start_run(&start_params("PROJ-1")).unwrap(),
                "sess-live",
            )
            .unwrap();

        let mut out = Vec::new();
        let mut stderr = Vec::new();
        resume(&store, None, "proj-1", &ClaudeRunner, &mut out, &mut stderr)
            .expect("should succeed");

        assert!(stderr.is_empty());
        assert_eq!(String::from_utf8(out).unwrap(), "sess-live\n");
    }

    #[test]
    fn resume_unknown_ticket_errors() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();
        let mut stderr = Vec::new();

        let err = resume(
            &store,
            None,
            "PROJ-404",
            &ClaudeRunner,
            &mut out,
            &mut stderr,
        )
        .expect_err("should fail");

        assert!(matches!(
            err,
            RunsCliError::NoRunForTicket { ticket } if ticket == "PROJ-404"
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn resume_no_session_id_errors_with_run_id_in_message() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = store.start_run(&start_params("PROJ-1")).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();

        let mut out = Vec::new();
        let mut stderr = Vec::new();
        let err = resume(&store, None, "PROJ-1", &ClaudeRunner, &mut out, &mut stderr)
            .expect_err("should fail");

        match &err {
            RunsCliError::NoSessionId { ticket, run_id } => {
                assert_eq!(ticket, "PROJ-1");
                assert_eq!(*run_id, id);
            }
            other => panic!("expected NoSessionId, got {other:?}"),
        }
        assert_eq!(
            err.to_string(),
            format!(
                "latest run {id} for PROJ-1 has no session id; was it finished with --session-id?"
            )
        );
        assert!(out.is_empty());
    }

    // --- reopen ---

    fn finished_run(store: &RunStore, ticket: &str, status: RunStatus) -> i64 {
        let id = store.start_run(&start_params(ticket)).unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status,
                    session_id: Some("sess-abc".to_string()),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        id
    }

    #[test]
    fn reopen_by_ticket_moves_it_to_queued_by_default() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = finished_run(&store, "PROJ-1", RunStatus::Done);

        let mut out = Vec::new();
        reopen(&store, None, "proj-1", None, RunStatus::Queued, &mut out).expect("should succeed");

        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Reopened run {id} (PROJ-1): done -> queued\n")
        );
        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Queued);
    }

    #[test]
    fn reopen_by_numeric_id_ignores_kind() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let id = finished_run(&store, "PROJ-1", RunStatus::Interrupted);

        let mut out = Vec::new();
        reopen(
            &store,
            None,
            &id.to_string(),
            Some("audit"),
            RunStatus::Running,
            &mut out,
        )
        .expect("should succeed");

        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Running);
    }

    #[test]
    fn reopen_errors_on_unknown_numeric_id() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        let err = reopen(&store, None, "999", None, RunStatus::Queued, &mut out)
            .expect_err("should fail");

        assert!(matches!(err, RunsCliError::NoRunWithId(999)));
        assert!(out.is_empty());
    }

    #[test]
    fn reopen_errors_on_unknown_ticket() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let mut out = Vec::new();

        let err = reopen(&store, None, "PROJ-404", None, RunStatus::Queued, &mut out)
            .expect_err("should fail");

        assert!(matches!(
            err,
            RunsCliError::NoRunForTicket { ticket } if ticket == "PROJ-404"
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn reopen_errors_on_non_terminal_run() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store.start_run(&start_params("PROJ-1")).unwrap(); // left running

        let mut out = Vec::new();
        let err = reopen(&store, None, "proj-1", None, RunStatus::Queued, &mut out)
            .expect_err("should fail");

        assert!(matches!(
            err,
            RunsCliError::Store(RunStoreError::NotTerminal { .. })
        ));
        assert!(out.is_empty());
    }

    // --- logs ---

    struct NoopSleeper;
    impl crate::work::review_watch::Sleeper for NoopSleeper {
        fn sleep(&self, _secs: u64) {}
    }

    #[test]
    fn logs_prints_the_tail_of_the_recorded_log_path() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let log_file = dir.path().join("mylane.log");
        std::fs::write(&log_file, "line1\nline2\nline3\n").unwrap();
        store
            .start_run(&StartRun {
                log_path: Some(log_file.to_string_lossy().into_owned()),
                ..start_params("PROJ-1")
            })
            .unwrap();
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "proj-1",
            None,
            2,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(String::from_utf8(out).unwrap(), "line2\nline3\n");
    }

    #[test]
    fn logs_falls_back_to_the_review_watch_convention_when_log_path_is_null() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store
            .start_run(&StartRun {
                ticket: "AX-408".to_string(),
                lane: "review-watch".to_string(),
                kind: "review-watch".to_string(),
                log_path: None,
                ..start_params("AX-408")
            })
            .unwrap();
        let expected_path = crate::cli::pr::watch_log_dir(dir.path()).join("ax-408.log");
        std::fs::create_dir_all(expected_path.parent().unwrap()).unwrap();
        std::fs::write(&expected_path, "watch_started\n").unwrap();
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "ax-408",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(String::from_utf8(out).unwrap(), "watch_started\n");
    }

    #[test]
    fn logs_reports_the_empty_case_distinctly_and_points_at_show() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let log_file = dir.path().join("ax-408.log");
        std::fs::write(&log_file, "").unwrap();
        let id = store
            .start_run(&StartRun {
                ticket: "AX-408".to_string(),
                log_path: Some(log_file.to_string_lossy().into_owned()),
                ..start_params("AX-408")
            })
            .unwrap();
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "ax-408",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("is empty"), "got: {printed:?}");
        assert!(printed.contains("tm runs show AX-408"), "got: {printed:?}");
        assert!(printed.contains(&id.to_string()), "got: {printed:?}");
    }

    #[test]
    fn logs_errors_distinctly_when_no_log_path_and_no_fallback_for_kind() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store
            .start_run(&StartRun {
                ticket: "PROJ-1".to_string(),
                kind: "lane".to_string(),
                log_path: None,
                ..start_params("PROJ-1")
            })
            .unwrap();
        let mut out = Vec::new();

        let err = logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(err, RunsCliError::NoLogPath { .. }));
    }

    #[test]
    fn logs_errors_distinctly_when_the_resolved_file_is_missing() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        store
            .start_run(&StartRun {
                log_path: Some(dir.path().join("gone.log").to_string_lossy().into_owned()),
                ..start_params("PROJ-1")
            })
            .unwrap();
        let mut out = Vec::new();

        let err = logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(err, RunsCliError::LogFileMissing { .. }));
    }

    /// One claude stream-json assistant line carrying a text block, for
    /// the `--transcript` tests below.
    fn assistant_text_line(text: &str) -> String {
        serde_json::json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": text}]},
        })
        .to_string()
    }

    /// A lane row whose log is `<dir>/wt-1.log` holding `log`, with the
    /// sibling `wt-1.json` holding `transcript` when given, driven by
    /// `agent`.
    fn lane_with_transcript(
        dir: &Path,
        store: &RunStore,
        log: &str,
        transcript: Option<&str>,
        agent: &str,
    ) {
        let log_file = dir.join("wt-1.log");
        std::fs::write(&log_file, log).unwrap();
        if let Some(transcript) = transcript {
            std::fs::write(dir.join("wt-1.json"), transcript).unwrap();
        }
        let id = store
            .start_run(&StartRun {
                log_path: Some(log_file.to_string_lossy().into_owned()),
                ..start_params("PROJ-1")
            })
            .unwrap();
        store.update_agent_repo(id, agent, "repo").unwrap();
    }

    fn logs_output(dir: &Path, store: &RunStore, tail: usize, transcript: bool) -> String {
        let mut out = Vec::new();
        logs(
            store,
            None,
            dir,
            &no_transcripts,
            "proj-1",
            None,
            tail,
            false,
            transcript,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn logs_with_transcript_prints_the_log_tail_then_the_rendered_transcript_tail() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let stream = format!(
            "{}\n{}\n{}\n{}\n",
            r#"{"type":"system","subtype":"init","session_id":"s"}"#,
            assistant_text_line("first"),
            assistant_text_line("second"),
            assistant_text_line("third"),
        );
        lane_with_transcript(dir.path(), &store, "a\nb\nc\n", Some(&stream), "claude");

        assert_eq!(
            logs_output(dir.path(), &store, 2, true),
            "b\nc\nsecond\nthird\n"
        );
    }

    #[test]
    fn logs_without_transcript_ignores_the_agent_stream() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let stream = format!("{}\n", assistant_text_line("hidden"));
        lane_with_transcript(dir.path(), &store, "a\n", Some(&stream), "claude");

        assert_eq!(logs_output(dir.path(), &store, 200, false), "a\n");
    }

    #[test]
    fn logs_with_transcript_prints_nothing_extra_when_the_stream_is_missing() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        lane_with_transcript(dir.path(), &store, "a\n", None, "claude");

        assert_eq!(logs_output(dir.path(), &store, 200, true), "a\n");
    }

    #[test]
    fn logs_with_transcript_still_shows_the_stream_when_the_log_is_empty() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let stream = format!("{}\n", assistant_text_line("working"));
        lane_with_transcript(dir.path(), &store, "", Some(&stream), "claude");

        let printed = logs_output(dir.path(), &store, 200, true);
        assert!(printed.contains("is empty"), "got: {printed:?}");
        assert!(printed.ends_with("working\n"), "got: {printed:?}");
    }

    #[test]
    fn transcript_path_prefers_the_recorded_transcript_column() {
        assert_eq!(
            transcript_path(Some("/state/x.jsonl"), Path::new("/state/wt-1.log")),
            Some(std::path::PathBuf::from("/state/x.jsonl"))
        );
    }

    #[test]
    fn transcript_path_swaps_the_log_extension_for_json() {
        assert_eq!(
            transcript_path(None, Path::new("/state/gh-1-20261102-144757.log")),
            Some(std::path::PathBuf::from("/state/gh-1-20261102-144757.json"))
        );
        assert_eq!(transcript_path(None, Path::new("/state/watch")), None);
    }

    #[test]
    fn runner_for_agent_parses_the_row_agent_and_falls_back_to_the_default() {
        assert_eq!(runner_for_agent(Some("opencode")).name(), "opencode");
        assert_eq!(runner_for_agent(Some("claude")).name(), "claude");
        let default = crate::agent::routing::runner_for(crate::config::AgentKind::default());
        assert_eq!(runner_for_agent(Some("nonsense")).name(), default.name());
        assert_eq!(runner_for_agent(None).name(), default.name());
    }

    #[test]
    fn split_complete_lines_buffers_a_trailing_partial_line() {
        let mut pending = Vec::new();
        assert_eq!(
            split_complete_lines(&mut pending, b"one\ntw"),
            vec!["one".to_string()]
        );
        assert_eq!(pending, b"tw");
        assert!(split_complete_lines(&mut pending, b"o-and-a-bit").is_empty());
        assert_eq!(
            split_complete_lines(&mut pending, b"\nthree\n"),
            vec!["two-and-a-bit".to_string(), "three".to_string()]
        );
        assert!(pending.is_empty());
        assert!(split_complete_lines(&mut pending, b"").is_empty());
    }

    /// A read can end inside a multibyte character; its bytes wait in
    /// `pending` and decode whole once the rest arrives.
    #[test]
    fn split_complete_lines_keeps_a_split_multibyte_character_intact() {
        let line = "caf\u{e9} \u{2192} done\n".as_bytes();
        let cut = line.iter().position(|&b| b == 0xe2).unwrap() + 1;
        let mut pending = Vec::new();

        assert!(split_complete_lines(&mut pending, &line[..cut]).is_empty());
        assert_eq!(
            split_complete_lines(&mut pending, &line[cut..]),
            vec!["caf\u{e9} \u{2192} done".to_string()]
        );
    }

    /// A two-message Claude Code transcript as JSONL, plus a non-message
    /// entry the renderer must skip.
    fn sample_transcript() -> String {
        [
            serde_json::json!({ "type": "summary", "summary": "s" }),
            serde_json::json!({ "type": "user", "message": { "content": "fix it" } }),
            serde_json::json!({
                "type": "assistant",
                "message": { "content": [
                    { "type": "text", "text": "on it" },
                    { "type": "tool_use", "name": "Bash", "input": { "command": "cargo test" } }
                ] }
            }),
        ]
        .iter()
        .map(|entry| format!("{entry}\n"))
        .collect()
    }

    /// A `transcripts_for` for [`logs`] that hands out Claude Code
    /// transcripts under `config_dir` whatever the run's agent.
    fn claude_transcripts(
        config_dir: std::path::PathBuf,
    ) -> impl Fn(Option<&str>) -> Option<Box<dyn crate::agent::Transcripts>> {
        move |_| Some(Box::new(ClaudeTranscripts::new(config_dir.clone())))
    }

    /// A `transcripts_for` for [`logs`] modelling an agent with no
    /// transcript reader.
    fn no_transcripts(_agent: Option<&str>) -> Option<Box<dyn crate::agent::Transcripts>> {
        None
    }

    /// Starts an interactive-style run for `ticket` (no `log_path`) and
    /// finishes it with `transcript` recorded, returning its id.
    fn start_run_with_transcript(store: &RunStore, ticket: &str, transcript: &Path) -> i64 {
        let id = store
            .start_run(&StartRun {
                kind: "audit".to_string(),
                ..start_params(ticket)
            })
            .unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    transcript: Some(transcript.to_string_lossy().into_owned()),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        id
    }

    #[test]
    fn logs_renders_the_recorded_transcript_when_there_is_no_log_path() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let transcript = dir.path().join("sess-1.jsonl");
        std::fs::write(&transcript, sample_transcript()).unwrap();
        start_run_with_transcript(&store, "PROJ-1", &transcript);
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "user: fix it\nassistant: on it\n  -> Bash cargo test\n"
        );
    }

    #[test]
    fn logs_applies_tail_to_the_rendered_transcript_lines() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let transcript = dir.path().join("sess-1.jsonl");
        std::fs::write(&transcript, sample_transcript()).unwrap();
        start_run_with_transcript(&store, "PROJ-1", &transcript);
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "proj-1",
            None,
            2,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "assistant: on it\n  -> Bash cargo test\n"
        );
    }

    #[test]
    fn logs_finds_the_transcript_by_session_id_when_none_is_recorded() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let claude_dir = dir.path().join("claude");
        let project = claude_dir.join("projects/-tmp-wt");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("sess-9.jsonl"), sample_transcript()).unwrap();
        let id = store
            .start_run(&StartRun {
                kind: "audit".to_string(),
                ..start_params("PROJ-1")
            })
            .unwrap();
        store.update_session_id(id, "sess-9").unwrap();
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(claude_dir.clone()),
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "user: fix it\nassistant: on it\n  -> Bash cargo test\n"
        );
    }

    #[test]
    fn logs_prefers_the_log_path_over_a_recorded_transcript() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let log_file = dir.path().join("lane.log");
        std::fs::write(&log_file, "from the log\n").unwrap();
        let transcript = dir.path().join("sess-1.jsonl");
        std::fs::write(&transcript, sample_transcript()).unwrap();
        let id = store
            .start_run(&StartRun {
                log_path: Some(log_file.to_string_lossy().into_owned()),
                ..start_params("PROJ-1")
            })
            .unwrap();
        store
            .finish_run(
                id,
                &FinishRun {
                    status: RunStatus::Done,
                    transcript: Some(transcript.to_string_lossy().into_owned()),
                    ..FinishRun::default()
                },
            )
            .unwrap();
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(String::from_utf8(out).unwrap(), "from the log\n");
    }

    #[test]
    fn logs_reports_a_transcript_with_no_messages_and_points_at_show() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let transcript = dir.path().join("sess-1.jsonl");
        std::fs::write(&transcript, "{\"type\":\"summary\"}\n").unwrap();
        let id = start_run_with_transcript(&store, "PROJ-1", &transcript);
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("no messages yet"), "got: {printed:?}");
        assert!(printed.contains("tm runs show PROJ-1"), "got: {printed:?}");
        assert!(printed.contains(&id.to_string()), "got: {printed:?}");
    }

    #[test]
    fn logs_errors_when_the_recorded_transcript_is_missing() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let transcript = dir.path().join("gone.jsonl");
        start_run_with_transcript(&store, "PROJ-1", &transcript);
        let mut out = Vec::new();

        let err = logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(dir.path().join("claude")),
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect_err("should fail");

        assert!(
            matches!(&err, RunsCliError::LogFileMissing { path } if *path == transcript),
            "{err}"
        );
    }

    #[test]
    fn logs_errors_with_no_log_path_when_the_session_has_no_transcript_file() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let claude_dir = dir.path().join("claude");
        std::fs::create_dir_all(claude_dir.join("projects/-tmp-wt")).unwrap();
        let id = store
            .start_run(&StartRun {
                kind: "audit".to_string(),
                ..start_params("PROJ-1")
            })
            .unwrap();
        store.update_session_id(id, "sess-9").unwrap();
        let mut out = Vec::new();

        let err = logs(
            &store,
            None,
            dir.path(),
            &claude_transcripts(claude_dir.clone()),
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(err, RunsCliError::NoLogPath { .. }), "{err}");
    }

    #[test]
    fn logs_errors_with_no_log_path_when_the_agent_has_no_transcript_reader() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let transcript = dir.path().join("sess-1.jsonl");
        std::fs::write(&transcript, sample_transcript()).unwrap();
        start_run_with_transcript(&store, "PROJ-1", &transcript);
        let mut out = Vec::new();

        let err = logs(
            &store,
            None,
            dir.path(),
            &no_transcripts,
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect_err("should fail");

        assert!(matches!(err, RunsCliError::NoLogPath { .. }), "{err}");
    }

    #[test]
    fn logs_picks_the_transcript_reader_by_the_run_s_recorded_agent() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let transcript = dir.path().join("sess-1.jsonl");
        std::fs::write(&transcript, sample_transcript()).unwrap();
        let id = start_run_with_transcript(&store, "PROJ-1", &transcript);
        store.update_agent_repo(id, "claude", "repo").unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        let transcripts_for = |agent: Option<&str>| {
            asked.borrow_mut().push(agent.map(str::to_string));
            claude_transcripts(dir.path().join("claude"))(agent)
        };
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &transcripts_for,
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(*asked.borrow(), [Some("claude".to_string())]);
        assert!(String::from_utf8(out).unwrap().contains("user: fix it"));
    }

    #[test]
    fn logs_passes_no_agent_when_the_run_recorded_none() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let transcript = dir.path().join("sess-1.jsonl");
        std::fs::write(&transcript, sample_transcript()).unwrap();
        start_run_with_transcript(&store, "PROJ-1", &transcript);
        let asked = std::cell::RefCell::new(Vec::new());
        let transcripts_for = |agent: Option<&str>| {
            asked.borrow_mut().push(agent.map(str::to_string));
            claude_transcripts(dir.path().join("claude"))(agent)
        };
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &transcripts_for,
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(*asked.borrow(), [None]);
    }

    #[test]
    fn logs_does_not_ask_for_a_transcript_reader_when_a_log_resolves() {
        let dir = tempdir().unwrap();
        let store = open_store(dir.path());
        let log_file = dir.path().join("lane.log");
        std::fs::write(&log_file, "from the log\n").unwrap();
        store
            .start_run(&StartRun {
                log_path: Some(log_file.to_string_lossy().into_owned()),
                ..start_params("PROJ-1")
            })
            .unwrap();
        let transcripts_for = |_: Option<&str>| -> Option<Box<dyn crate::agent::Transcripts>> {
            panic!("transcript reader requested although a log resolved")
        };
        let mut out = Vec::new();

        logs(
            &store,
            None,
            dir.path(),
            &transcripts_for,
            "proj-1",
            None,
            200,
            false,
            false,
            &NoopSleeper,
            &mut out,
        )
        .expect("should succeed");

        assert_eq!(String::from_utf8(out).unwrap(), "from the log\n");
    }

    #[test]
    fn log_file_missing_reads_neutrally_for_a_transcript_path() {
        let err = RunsCliError::LogFileMissing {
            path: std::path::PathBuf::from("/x/sess-1.jsonl"),
        };
        assert_eq!(err.to_string(), "/x/sess-1.jsonl does not exist");
    }

    #[test]
    fn render_appended_transcript_holds_back_a_partial_trailing_line() {
        let transcripts = ClaudeTranscripts::new(std::path::PathBuf::from("/unused"));
        let mut pending = String::new();
        let full = sample_transcript();
        let (head, rest) = full.split_at(full.len() - 10);

        assert_eq!(
            render_appended_transcript(&transcripts, &mut pending, head),
            ["user: fix it"]
        );
        assert_eq!(
            render_appended_transcript(&transcripts, &mut pending, rest),
            ["assistant: on it", "  -> Bash cargo test"]
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn tail_lines_returns_all_when_shorter_than_n() {
        assert_eq!(tail_lines("a\nb\n", 5), vec!["a", "b"]);
    }

    #[test]
    fn tail_lines_returns_the_last_n_lines() {
        assert_eq!(tail_lines("a\nb\nc\nd\n", 2), vec!["c", "d"]);
    }

    #[test]
    fn tail_lines_zero_returns_empty() {
        assert!(tail_lines("a\nb\n", 0).is_empty());
    }

    #[test]
    fn read_appended_returns_only_bytes_written_after_the_offset() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("f.log");
        std::fs::write(&path, "first\n").unwrap();
        let offset = std::fs::metadata(&path).unwrap().len();
        std::fs::write(&path, "first\nsecond\n").unwrap();

        let appended = read_appended(&path, offset).unwrap();

        assert_eq!(appended.bytes, b"second\n");
        assert_eq!(appended.offset, "first\nsecond\n".len() as u64);
        assert!(!appended.truncated);
    }

    /// A headless run that falls back to another agent re-creates its
    /// output stream, so a follower past the new end starts over at 0.
    #[test]
    fn read_appended_starts_over_on_a_truncated_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("f.json");
        std::fs::write(&path, "a long first attempt\n").unwrap();
        let offset = std::fs::metadata(&path).unwrap().len();
        std::fs::write(&path, "new\n").unwrap();

        let appended = read_appended(&path, offset).unwrap();

        assert!(appended.truncated);
        assert_eq!(appended.bytes, b"new\n");
        assert_eq!(appended.offset, 4);
    }

    #[test]
    fn read_appended_returns_empty_when_nothing_new() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("f.log");
        std::fs::write(&path, "first\n").unwrap();
        let offset = std::fs::metadata(&path).unwrap().len();

        let appended = read_appended(&path, offset).unwrap();

        assert!(appended.bytes.is_empty());
        assert_eq!(appended.offset, offset);
        assert!(!appended.truncated);
    }

    // --- register ---

    fn env_with_session(session_id: &str) -> SessionEnv {
        SessionEnv {
            session_id: Some(session_id.to_string()),
            agent_pid: Some(4242),
            lane_run_id: None,
            session_run_id: None,
            cwd: std::path::PathBuf::from("/tmp/wt"),
        }
    }

    #[test]
    fn register_is_a_noop_without_a_session_id() {
        let db_dir = tempdir().unwrap();
        let markers_dir = tempdir().unwrap();
        let store = open_store(db_dir.path());
        let env = SessionEnv {
            session_id: None,
            agent_pid: None,
            lane_run_id: None,
            session_run_id: None,
            cwd: std::path::PathBuf::from("/tmp/wt"),
        };

        register(
            &store,
            Some(crate::runs::TEST_SCOPE),
            markers_dir.path(),
            &env,
            "bugbot-cleanup",
            "PROJ-1",
        );

        assert!(store.list_runs().unwrap().is_empty());
    }

    #[test]
    fn register_adopts_when_session_id_is_set() {
        let db_dir = tempdir().unwrap();
        let markers_dir = tempdir().unwrap();
        let store = open_store(db_dir.path());
        let env = env_with_session("sess-1");

        register(
            &store,
            Some(crate::runs::TEST_SCOPE),
            markers_dir.path(),
            &env,
            "bugbot-cleanup",
            "proj-1",
        );

        let runs = store.list_runs().unwrap();
        assert_eq!(runs.len(), 1, "expected exactly one registered run");
        let run = &runs[0];
        assert_eq!(run.ticket, "PROJ-1", "key should be uppercased");
        assert_eq!(run.kind, "bugbot-cleanup");
        assert_eq!(run.status, RunStatus::Running);

        let marker = markers_dir.path().join("sess-1");
        assert!(marker.exists());
    }

    #[test]
    fn register_adopts_a_preregistered_run_matching_kind_and_ticket() {
        let db_dir = tempdir().unwrap();
        let markers_dir = tempdir().unwrap();
        let store = open_store(db_dir.path());

        let pre_id = store
            .start_run(&StartRun {
                scope: crate::runs::TEST_SCOPE.to_string(),
                ticket: "PROJ-1".to_string(),
                lane: "bugbot-cleanup".to_string(),
                worktree: "/repo/axiom".to_string(),
                branch: None,
                pid: None,
                kind: "bugbot-cleanup".to_string(),
                log_path: None,
            })
            .unwrap();

        let mut env = env_with_session("sess-1");
        env.session_run_id = Some(pre_id);

        register(
            &store,
            Some(crate::runs::TEST_SCOPE),
            markers_dir.path(),
            &env,
            "bugbot-cleanup",
            "PROJ-1",
        );

        assert_eq!(store.list_runs().unwrap().len(), 1, "no new run created");
        let run = store.run_by_id(pre_id).unwrap().expect("run row exists");
        assert_eq!(run.session_id, Some("sess-1".to_string()));
        assert_eq!(run.status, RunStatus::Running);
    }
}
