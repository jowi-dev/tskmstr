//! `tm overview --json` (GitHub issue #284): print the overview's rows once
//! as a versioned JSON document, so tools outside tm can read each ticket's
//! [`Stage`] instead of re-deriving it from `runs.db`.
//!
//! [`load_rows`] is the one place the overview's rows are built: the
//! interactive `tm overview` screen calls it every refresh, and [`run`]
//! calls it once. The two can therefore never disagree about a stage.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use thiserror::Error;

use crate::runs::overview::{self, OverviewRow, OverviewRun, Stage};
use crate::runs::{RunStatus, RunStore, RunStoreError};
use crate::work::comment_store::iso8601_utc;
use crate::work::thatch_chat::{ThatchRunner, lanes_awaiting_reply};

/// The version of the JSON format [`OverviewDocument`] serializes to.
/// Adding an optional field keeps it; removing, renaming, or changing the
/// meaning of a field bumps it.
pub const OVERVIEW_SCHEMA_VERSION: u32 = 1;

/// A `running` run whose heartbeat is older than this many seconds reads as
/// [`Stage::Stuck`] (see [`overview::join_rows`]).
pub const STALE_HEARTBEAT_SECS: i64 = crate::tui::ui::STALE_HEARTBEAT_SECS;

/// Builds the overview's rows from `store`, in attention order: one row per
/// `(scope, ticket)` for the tickets still in flight (see
/// [`RunStore::active_overview_runs`]). Older runs are never read, so a
/// refresh costs the same however much history the store holds (GitHub
/// issue #291).
///
/// Runs-only for now (GitHub issue #83): the tracker signals are empty, so
/// no row reaches a PR stage or Not started. A row's repo root comes from
/// `runs.repo_root`, falling back to `from_worktree` over the row's
/// worktree.
///
/// Running runs with a session id are checked against thatch chat (GitHub
/// issue #223): one awaiting a reply reads as [`Stage::NeedsInput`].
/// Without `thatch` on `PATH`, `thatch` reports no run as waiting.
pub fn load_rows(
    store: &RunStore,
    thatch: &dyn ThatchRunner,
    from_worktree: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Result<Vec<OverviewRow>, RunStoreError> {
    let mut runs = store.active_overview_runs(overview::ACTIVE_SCOPE_WINDOW_SECS)?;
    flag_runs_awaiting_reply(thatch, &mut runs);
    Ok(overview::join_rows(
        &runs,
        &overview::TrackerSignals::default(),
        STALE_HEARTBEAT_SECS,
        from_worktree,
    ))
}

/// Sets [`OverviewRun::awaiting_reply`] on each running run whose thatch
/// chat session is waiting on an answer.
fn flag_runs_awaiting_reply(thatch: &dyn ThatchRunner, runs: &mut [OverviewRun]) {
    let session_ids: Vec<String> = runs
        .iter()
        .filter(|run| run.status == RunStatus::Running)
        .filter_map(|run| run.session_id.clone())
        .collect();
    let waiting = lanes_awaiting_reply(thatch, &session_ids);
    for run in runs.iter_mut() {
        run.awaiting_reply = run.status == RunStatus::Running
            && run
                .session_id
                .as_ref()
                .is_some_and(|id| waiting.contains(id));
    }
}

/// The `tm overview --json` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverviewDocument {
    /// Always [`OVERVIEW_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// When the rows were built, as `YYYY-MM-DDTHH:MM:SSZ`.
    pub generated_at: String,
    /// One row per ticket, in attention order (most urgent first).
    pub rows: Vec<OverviewJsonRow>,
}

impl OverviewDocument {
    /// Wraps `rows`, built at `now_secs` seconds since the Unix epoch.
    pub fn new(rows: &[OverviewRow], now_secs: i64) -> Self {
        Self {
            schema_version: OVERVIEW_SCHEMA_VERSION,
            generated_at: iso8601_utc(now_secs),
            rows: rows.iter().map(OverviewJsonRow::from).collect(),
        }
    }
}

/// One [`OverviewRow`] as `tm overview --json` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverviewJsonRow {
    /// The ticket's scope, e.g. `github:owner/repo`.
    pub scope: String,
    /// The ticket key, e.g. `GH-284`.
    pub ticket: String,
    /// The ticket's stage, as [`stage_id`] names it.
    pub stage: &'static str,
    /// Seconds in that stage; `0` when unknown.
    pub stage_age_secs: i64,
    /// The run the stage was derived from.
    pub run_id: Option<i64>,
    /// That run's status, as stored in `runs.db` (e.g. `running`).
    pub run_status: Option<&'static str>,
    /// That run's kind (e.g. `lane`, `review-fix`).
    pub kind: Option<String>,
    /// The tmux session hosting that run; `null` for a headless run.
    pub tmux_session: Option<String>,
    /// That run's worktree.
    pub worktree: Option<String>,
    /// The main checkout of the ticket's repo; `null` when unresolved.
    pub repo_root: Option<String>,
    /// The newest PR URL any of the ticket's runs recorded.
    pub pr_url: Option<String>,
    /// Whether that run is waiting on a thatch chat reply.
    pub awaiting_reply: bool,
}

impl From<&OverviewRow> for OverviewJsonRow {
    fn from(row: &OverviewRow) -> Self {
        Self {
            scope: row.key.scope.clone(),
            ticket: row.key.ticket.clone(),
            stage: stage_id(row.stage),
            stage_age_secs: row.stage_age_secs,
            run_id: row.run_id,
            run_status: row.run_status.map(RunStatus::as_str),
            kind: row.kind.clone(),
            tmux_session: row.tmux_session.clone(),
            worktree: row.worktree.clone(),
            repo_root: row
                .repo_root
                .path()
                .map(|path| path.to_string_lossy().into_owned()),
            pr_url: row.pr_url.clone(),
            awaiting_reply: row.awaiting_reply,
        }
    }
}

/// The stable JSON name of `stage`.
pub fn stage_id(stage: Stage) -> &'static str {
    match stage {
        Stage::NeedsInput => "needs_input",
        Stage::AwaitingReview => "awaiting_review",
        Stage::ReadyToMerge => "ready_to_merge",
        Stage::NeedsReview => "needs_review",
        Stage::Conflicted => "conflicted",
        Stage::Stuck => "stuck",
        Stage::Running => "running",
        Stage::NotStarted => "not_started",
    }
}

/// Errors from [`run`].
#[derive(Debug, Error)]
pub enum OverviewCliError {
    /// Reading the run store failed.
    #[error(transparent)]
    Store(#[from] RunStoreError),

    /// Writing the output failed.
    #[error(transparent)]
    Io(#[from] io::Error),

    /// Serializing the document failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// `tm overview --json`: build the rows with [`load_rows`] and write them to
/// `out` as a pretty-printed [`OverviewDocument`] stamped with `now_secs`.
pub fn run(
    store: &RunStore,
    thatch: &dyn ThatchRunner,
    from_worktree: &dyn Fn(&Path) -> Option<PathBuf>,
    now_secs: i64,
    out: &mut dyn Write,
) -> Result<(), OverviewCliError> {
    let rows = load_rows(store, thatch, from_worktree)?;
    serde_json::to_writer_pretty(&mut *out, &OverviewDocument::new(&rows, now_secs))?;
    writeln!(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::StartRun;
    use crate::work::thatch_chat::{FakeThatchRunner, ThatchError, roster_args};

    const SCOPE: &str = "github:me/proj";

    fn start(store: &RunStore, ticket: &str) -> i64 {
        store
            .start_run(&StartRun {
                scope: SCOPE.to_string(),
                ticket: ticket.to_string(),
                lane: "backend".to_string(),
                worktree: format!("/wt/{ticket}"),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap()
    }

    fn no_worktree(_: &Path) -> Option<PathBuf> {
        None
    }

    fn render(store: &RunStore, thatch: &dyn ThatchRunner) -> serde_json::Value {
        let mut out = Vec::new();
        run(store, thatch, &no_worktree, 0, &mut out).unwrap();
        serde_json::from_slice(&out).unwrap()
    }

    /// Answers the roster lookup with one chat session, `lane-1` for host
    /// id `sess-1`, and the `--from lane-1` tail with an unanswered
    /// question. Every other call prints nothing.
    struct LaneAsked;

    impl ThatchRunner for LaneAsked {
        fn available(&self) -> bool {
            true
        }

        fn run(&self, args: &[String]) -> Result<String, ThatchError> {
            if args == roster_args(&["sess-1".to_string()]).as_slice() {
                return Ok(r#"{"name":"lane-1","host_id":"sess-1"}"#.to_string() + "\n");
            }
            if args.ends_with(&["--from".to_string(), "lane-1".to_string()]) {
                return Ok(concat!(
                    r#"{"event":"sent","at":"t1","id":1,"from":"lane-1","from_topic":null,"#,
                    r#""to":"coord","to_topic":null,"broadcast":false,"body":"q?"}"#,
                    "\n"
                )
                .to_string());
            }
            Ok(String::new())
        }
    }

    #[test]
    fn the_document_carries_its_schema_version_and_time() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::open(&dir.path().join("runs.db")).unwrap();

        let json = render(&store, &FakeThatchRunner::missing());

        assert_eq!(json["schema_version"], OVERVIEW_SCHEMA_VERSION);
        assert_eq!(json["generated_at"], "1970-01-01T00:00:00Z");
        assert_eq!(json["rows"], serde_json::json!([]));
    }

    #[test]
    fn a_row_names_its_stage_session_worktree_and_repo_root() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::open(&dir.path().join("runs.db")).unwrap();
        let id = start(&store, "GH-7");
        store.update_tmux_session(id, "tm-proj-gh-7").unwrap();
        store.update_repo_root(id, "/src/proj").unwrap();

        let json = render(&store, &FakeThatchRunner::missing());
        let row = &json["rows"][0];

        assert_eq!(row["scope"], SCOPE);
        assert_eq!(row["ticket"], "GH-7");
        assert_eq!(row["stage"], "running");
        assert_eq!(row["run_id"], id);
        assert_eq!(row["run_status"], "running");
        assert_eq!(row["kind"], "lane");
        assert_eq!(row["tmux_session"], "tm-proj-gh-7");
        assert_eq!(row["worktree"], "/wt/GH-7");
        assert_eq!(row["repo_root"], "/src/proj");
        assert_eq!(row["awaiting_reply"], false);
    }

    #[test]
    fn a_running_lane_awaiting_a_chat_reply_reads_as_needs_input() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::open(&dir.path().join("runs.db")).unwrap();
        let id = start(&store, "GH-7");
        store.update_session_id(id, "sess-1").unwrap();

        let json = render(&store, &LaneAsked);
        let row = &json["rows"][0];

        assert_eq!(row["stage"], "needs_input");
        assert_eq!(row["run_status"], "running");
        assert_eq!(row["awaiting_reply"], true);
    }

    #[test]
    fn rows_come_in_attention_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::open(&dir.path().join("runs.db")).unwrap();
        start(&store, "GH-1");
        let asking = start(&store, "GH-2");
        store.add_event(asking, "await", None).unwrap();

        let json = render(&store, &FakeThatchRunner::missing());
        let order: Vec<&str> = json["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["ticket"].as_str().unwrap())
            .collect();

        assert_eq!(order, ["GH-2", "GH-1"], "needs input outranks running");
    }

    #[test]
    fn every_stage_has_a_distinct_id() {
        let ids: std::collections::HashSet<&str> = overview::LIFECYCLE_COLUMNS
            .iter()
            .map(|&stage| stage_id(stage))
            .collect();
        assert_eq!(ids.len(), overview::LIFECYCLE_COLUMNS.len());
    }
}
