//! `tm dispatch`: host the autopilot dispatcher from the command line, so a
//! systemd timer (or launchd agent) keeps autopilot running with no TUI open
//! (GitHub issue #117).
//!
//! - `tm dispatch tick` runs one [`crate::work::dispatch::tick`] per scope.
//!   A refusal or a skip is a normal outcome, not an error.
//! - `tm dispatch on|off` writes the scope's runs.db `autopilot` flag, the
//!   same flag the TUI toggle writes. `on` in a repo also records the repo's
//!   main checkout, which is how `tick --all` finds the repo's config later
//!   from any directory.
//! - `tm dispatch status` lists every scope runs.db knows about.
//!
//! Every command takes a scope selector: the current repo by default,
//! `--scope S`, or `--all` (every scope with an `autopilot` row). `tick
//! --all` visits scopes that are on, plus scopes with queued merges (GitHub
//! issue #247), and each tick re-reads the flag under the scope lock, so
//! `off --all` stops the next tick from launching anything; a scope that is
//! off only drains the merges queued by hand. The lock is the one the TUI
//! host takes too.
//!
//! `src/main.rs` builds the real per-scope dependencies behind
//! [`ScopeTicker`]; this module only selects scopes and prints results.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::json;
use thiserror::Error;

use crate::cli::runs::format_age;
use crate::config::{BackendIdentity, BackendIdentityResolver, Config, compatible_lane_names};
use crate::runs::{AutopilotScope, RunStatus, RunStore, RunStoreError};
use crate::work::auto_merge::{AUTO_MERGE_KIND, AutoMergeAction};
use crate::work::ci_fix::CiFixAction;
use crate::work::closed_lanes::ClosedLaneAction;
use crate::work::dispatch::{LaneChoice, Skip, TickReport, dispatch_state};

/// Which scopes a `tm dispatch` command acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeSelector {
    /// The current repo's scope.
    Current,
    /// One named scope, e.g. `github:o/r`.
    Scope(String),
    /// Every scope with an `autopilot` row.
    All,
}

impl ScopeSelector {
    /// The selector for `--scope S` / `--all` / neither. clap rejects both
    /// flags together.
    pub fn from_flags(scope: Option<String>, all: bool) -> Self {
        match (scope, all) {
            (_, true) => ScopeSelector::All,
            (Some(scope), false) => ScopeSelector::Scope(scope),
            (None, false) => ScopeSelector::Current,
        }
    }
}

/// The repo `tm dispatch` runs in: its scope and main checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentRepo {
    /// [`BackendIdentity::scope`] of the repo's config.
    pub scope: String,
    /// The main checkout's root.
    pub repo_dir: PathBuf,
}

/// One scope a tick will visit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The scope.
    pub scope: String,
    /// The repo to load its config from and launch lanes in. `None` when
    /// runs.db has no repo for the scope.
    pub repo_dir: Option<PathBuf>,
}

/// Runs one tick for a scope with real dependencies. `src/main.rs`
/// implements it; tests use a fake.
pub trait ScopeTicker {
    /// Ticks `scope`, loading config from `repo_dir`.
    fn tick(&self, scope: &str, repo_dir: &Path) -> Result<TickReport, String>;
}

/// Errors that stop a `tm dispatch` command.
#[derive(Debug, Error)]
pub enum DispatchCliError {
    /// The run store couldn't be read or written.
    #[error(transparent)]
    Store(#[from] RunStoreError),
    /// Writing output failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The command needs the current repo, and there is none.
    #[error("not in a tskmstr repo: run this inside a repo, or pass --scope or --all")]
    NoCurrentRepo,
}

/// The scopes `tm dispatch tick` visits for `selector`. `--all` takes the
/// scopes that are on, plus those in `queued` (scopes with queued merges,
/// [`RunStore::merge_queue_scopes`]), whose queue drains with autopilot
/// off; the tick itself re-checks the flag under the lock. A named scope
/// that is the current repo's uses the current checkout; any other uses the
/// repo runs.db recorded for it.
pub fn tick_targets(
    rows: &[AutopilotScope],
    queued: &[String],
    selector: &ScopeSelector,
    current: Option<&CurrentRepo>,
) -> Result<Vec<Target>, DispatchCliError> {
    let recorded = |scope: &str| {
        rows.iter()
            .find(|row| row.scope == scope)
            .and_then(|row| row.repo_dir.as_ref())
            .map(PathBuf::from)
    };
    Ok(match selector {
        ScopeSelector::Current => {
            let current = current.ok_or(DispatchCliError::NoCurrentRepo)?;
            vec![Target {
                scope: current.scope.clone(),
                repo_dir: Some(current.repo_dir.clone()),
            }]
        }
        ScopeSelector::Scope(scope) => {
            let repo_dir = match current {
                Some(current) if current.scope == *scope => Some(current.repo_dir.clone()),
                _ => recorded(scope),
            };
            vec![Target {
                scope: scope.clone(),
                repo_dir,
            }]
        }
        ScopeSelector::All => rows
            .iter()
            .filter(|row| row.enabled || queued.contains(&row.scope))
            .map(|row| Target {
                scope: row.scope.clone(),
                repo_dir: row.repo_dir.as_ref().map(PathBuf::from),
            })
            .collect(),
    })
}

/// What happened to one scope in `tm dispatch tick`.
enum TickOutcome {
    Ran(Box<TickReport>),
    Failed(String),
}

/// `tm dispatch tick`: ticks each target in order and prints what each one
/// did, as text or (`json`) one JSON array. A scope that fails (its config
/// won't load, runs.db has no repo for it) is reported and the rest still
/// tick. Returns whether every scope ticked; refusals and skips count as
/// ticked.
pub fn tick(
    targets: &[Target],
    ticker: &dyn ScopeTicker,
    json: bool,
    out: &mut dyn Write,
) -> io::Result<bool> {
    let outcomes: Vec<(&str, TickOutcome)> = targets
        .iter()
        .map(|target| {
            let outcome = match &target.repo_dir {
                None => TickOutcome::Failed(format!(
                    "no repo recorded for {}; run `tm dispatch on` inside it once",
                    target.scope
                )),
                Some(dir) => match ticker.tick(&target.scope, dir) {
                    Ok(report) => TickOutcome::Ran(Box::new(report)),
                    Err(err) => TickOutcome::Failed(err),
                },
            };
            (target.scope.as_str(), outcome)
        })
        .collect();
    let all_ok = outcomes
        .iter()
        .all(|(_, outcome)| matches!(outcome, TickOutcome::Ran(_)));

    if json {
        let rows: Vec<_> = outcomes
            .iter()
            .map(|(scope, outcome)| tick_json(scope, outcome))
            .collect();
        writeln!(out, "{}", serde_json::Value::Array(rows))?;
        return Ok(all_ok);
    }
    if outcomes.is_empty() {
        writeln!(out, "no scope has autopilot on")?;
    }
    for (scope, outcome) in &outcomes {
        write_tick_text(scope, outcome, out)?;
    }
    Ok(all_ok)
}

fn skip_name(skip: Skip) -> &'static str {
    match skip {
        Skip::Locked => "locked",
        Skip::Disabled => "disabled",
    }
}

fn tick_json(scope: &str, outcome: &TickOutcome) -> serde_json::Value {
    match outcome {
        TickOutcome::Ran(report) => json!({
            "scope": scope,
            "launched": report.launched.iter().map(|launch| json!({
                "ticket": launch.ticket,
                "lane": launch.lane,
                "runner": launch.runner,
                "stacked_on": launch.stacked_on,
            })).collect::<Vec<_>>(),
            "refused": report.refused.as_ref().map(ToString::to_string),
            "idle": report.idle,
            "skipped": report.skipped.map(skip_name),
            "notified": report.notified,
            "ci_fixes": report.ci_fixes.iter().map(ci_fix_json).collect::<Vec<_>>(),
            "auto_merges": report.auto_merges.iter().map(auto_merge_json).collect::<Vec<_>>(),
            "chat_wakes": report.chat_wakes.iter().map(|wake| json!({
                "ticket": wake.ticket,
                "run_id": wake.run_id,
            })).collect::<Vec<_>>(),
            "closed_lanes": report.closed_lanes.iter().map(closed_lane_json).collect::<Vec<_>>(),
            "error": null,
        }),
        TickOutcome::Failed(err) => json!({
            "scope": scope,
            "launched": [],
            "refused": null,
            "idle": null,
            "skipped": null,
            "notified": [],
            "ci_fixes": [],
            "auto_merges": [],
            "chat_wakes": [],
            "closed_lanes": [],
            "error": err,
        }),
    }
}

/// One closed-PR sweep action as `tm dispatch tick --json` reports it.
fn closed_lane_json(action: &ClosedLaneAction) -> serde_json::Value {
    match action {
        ClosedLaneAction::Finished {
            ticket,
            reason,
            status,
            runs,
            warnings,
        } => json!({
            "ticket": ticket,
            "action": "finished",
            "reason": reason,
            "status": status.as_str(),
            "runs": runs,
            "warnings": warnings,
            "error": null,
        }),
        ClosedLaneAction::CheckFailed { ticket, error } => json!({
            "ticket": ticket,
            "action": "pr_unavailable",
            "reason": null,
            "status": null,
            "runs": [],
            "warnings": [],
            "error": error,
        }),
    }
}

/// The `tm dispatch tick` lines for one closed-PR sweep action: what it
/// finished, then each warning.
fn closed_lane_lines(action: &ClosedLaneAction) -> Vec<String> {
    match action {
        ClosedLaneAction::Finished {
            ticket,
            reason,
            status,
            runs,
            warnings,
        } => {
            let ids: Vec<String> = runs.iter().map(ToString::to_string).collect();
            let noun = if runs.len() == 1 { "run" } else { "runs" };
            let mut lines = vec![format!(
                "{ticket} PR {reason}: finished {noun} {} as {}",
                ids.join(", "),
                status.as_str()
            )];
            lines.extend(warnings.iter().map(|warning| format!("warning: {warning}")));
            lines
        }
        ClosedLaneAction::CheckFailed { ticket, error } => {
            vec![format!("{ticket} PR state unavailable: {error}")]
        }
    }
}

/// One CI-fix sweep action as `tm dispatch tick --json` reports it.
fn ci_fix_json(action: &CiFixAction) -> serde_json::Value {
    let (ticket, name, sha, error) = match action {
        CiFixAction::Started { ticket, sha } => (ticket, "started", Some(sha), None),
        CiFixAction::Capped { ticket, sha } => (ticket, "capped", Some(sha), None),
        CiFixAction::LaunchFailed { ticket, sha, error } => {
            (ticket, "launch_failed", Some(sha), Some(error))
        }
        CiFixAction::CheckFailed { ticket, error } => {
            (ticket, "checks_unavailable", None, Some(error))
        }
    };
    json!({"ticket": ticket, "action": name, "sha": sha, "error": error})
}

/// One CI-fix sweep action as a `tm dispatch tick` line, after the scope.
fn ci_fix_text(action: &CiFixAction) -> String {
    let short = |sha: &str| sha.chars().take(7).collect::<String>();
    match action {
        CiFixAction::Started { ticket, sha } => {
            format!("ci-fix {ticket} started ({})", short(sha))
        }
        CiFixAction::Capped { ticket, sha } => format!("ci-fix {ticket} capped ({})", short(sha)),
        CiFixAction::LaunchFailed { ticket, error, .. } => {
            format!("ci-fix {ticket} launch failed: {error}")
        }
        CiFixAction::CheckFailed { ticket, error } => {
            format!("ci-fix {ticket} checks unavailable: {error}")
        }
    }
}

/// One automerge sweep action as `tm dispatch tick --json` reports it. A
/// scope-wide `gh` failure has a `null` ticket.
fn auto_merge_json(action: &AutoMergeAction) -> serde_json::Value {
    let (ticket, name, sha, run_id, error) = match action {
        AutoMergeAction::Started {
            ticket,
            sha,
            run_id,
        } => (Some(ticket), "started", Some(sha), Some(*run_id), None),
        AutoMergeAction::LaunchFailed { ticket, sha, error } => {
            (Some(ticket), "launch_failed", Some(sha), None, Some(error))
        }
        AutoMergeAction::Queued { ticket, sha } => (Some(ticket), "queued", Some(sha), None, None),
        AutoMergeAction::Dropped { ticket, reason } => {
            (Some(ticket), "dropped", None, None, Some(reason))
        }
        AutoMergeAction::CheckFailed { ticket, error } => (
            Some(ticket).filter(|t| !t.is_empty()),
            "prs_unavailable",
            None,
            None,
            Some(error),
        ),
    };
    json!({"ticket": ticket, "action": name, "sha": sha, "run_id": run_id, "error": error})
}

/// One automerge sweep action as a `tm dispatch tick` line, after the
/// scope.
fn auto_merge_text(action: &AutoMergeAction) -> String {
    match action {
        AutoMergeAction::Started {
            ticket,
            sha,
            run_id,
        } => format!(
            "automerge {ticket} started ({}, run {run_id})",
            sha.chars().take(7).collect::<String>()
        ),
        AutoMergeAction::LaunchFailed { ticket, error, .. } => {
            format!("automerge {ticket} launch failed: {error}")
        }
        AutoMergeAction::Queued { ticket, sha } => format!(
            "automerge {ticket} queued ({})",
            sha.chars().take(7).collect::<String>()
        ),
        AutoMergeAction::Dropped { ticket, reason } => {
            format!("automerge {ticket} left the queue: {reason}")
        }
        AutoMergeAction::CheckFailed { ticket, error } if ticket.is_empty() => {
            format!("automerge PRs unavailable: {error}")
        }
        AutoMergeAction::CheckFailed { ticket, error } => {
            format!("automerge {ticket} PR unavailable: {error}")
        }
    }
}

fn write_tick_text(scope: &str, outcome: &TickOutcome, out: &mut dyn Write) -> io::Result<()> {
    let report = match outcome {
        TickOutcome::Failed(err) => return writeln!(out, "{scope}: error: {err}"),
        TickOutcome::Ran(report) => report,
    };
    for action in &report.closed_lanes {
        for line in closed_lane_lines(action) {
            writeln!(out, "{scope}: {line}")?;
        }
    }
    match report.skipped {
        Some(Skip::Locked) => {
            return writeln!(out, "{scope}: skipped: another host is ticking this scope");
        }
        Some(Skip::Disabled) if report.auto_merges.is_empty() => {
            return writeln!(out, "{scope}: skipped: autopilot is off");
        }
        Some(Skip::Disabled) => {
            writeln!(
                out,
                "{scope}: autopilot is off; draining queued merges only"
            )?;
            for action in &report.auto_merges {
                writeln!(out, "{scope}: {}", auto_merge_text(action))?;
            }
            return Ok(());
        }
        None => {}
    }
    for launch in &report.launched {
        match &launch.stacked_on {
            Some(base) => writeln!(
                out,
                "{scope}: launched {} in lane {} on {} (stacked on {base})",
                launch.ticket, launch.lane, launch.runner
            )?,
            None => writeln!(
                out,
                "{scope}: launched {} in lane {} on {}",
                launch.ticket, launch.lane, launch.runner
            )?,
        }
    }
    if let Some(refusal) = &report.refused {
        writeln!(out, "{scope}: {refusal}")?;
    } else if report.launched.is_empty() {
        let idle = report.idle.as_deref().unwrap_or("nothing to launch");
        writeln!(out, "{scope}: {idle}")?;
    }
    for action in &report.ci_fixes {
        writeln!(out, "{scope}: {}", ci_fix_text(action))?;
    }
    for action in &report.auto_merges {
        writeln!(out, "{scope}: {}", auto_merge_text(action))?;
    }
    for wake in &report.chat_wakes {
        writeln!(
            out,
            "{scope}: woke {} (run {}) for unread chat mail",
            wake.ticket, wake.run_id
        )?;
    }
    for title in &report.notified {
        writeln!(out, "{scope}: notified: {title}")?;
    }
    Ok(())
}

/// `tm dispatch on|off`: sets the autopilot flag for the selected scopes.
/// For the current repo it also records the repo's main checkout. `--all`
/// covers every scope with an `autopilot` row, so `off --all` is the kill
/// switch.
pub fn set(
    store: &RunStore,
    selector: &ScopeSelector,
    enabled: bool,
    current: Option<&CurrentRepo>,
    out: &mut dyn Write,
) -> Result<(), DispatchCliError> {
    let word = if enabled { "on" } else { "off" };
    match selector {
        ScopeSelector::Current => {
            let current = current.ok_or(DispatchCliError::NoCurrentRepo)?;
            let dir = current.repo_dir.to_string_lossy();
            store.set_autopilot_in(&current.scope, enabled, Some(&dir))?;
            writeln!(out, "autopilot {word} for {} ({dir})", current.scope)?;
        }
        ScopeSelector::Scope(scope) => {
            store.set_autopilot(scope, enabled)?;
            writeln!(out, "autopilot {word} for {scope}")?;
        }
        ScopeSelector::All => {
            let rows = store.autopilot_scopes()?;
            if rows.is_empty() {
                writeln!(out, "no scopes registered; run `tm dispatch on` in a repo")?;
            }
            for row in rows {
                store.set_autopilot(&row.scope, enabled)?;
                writeln!(out, "autopilot {word} for {}", row.scope)?;
            }
        }
    }
    Ok(())
}

/// `tm dispatch status`: one line per scope with an `autopilot` row: on or
/// off, its running lanes (the ones `max_lanes` caps, named by ticket; see
/// [`RunStore::running_lane_tickets`]), when it last ticked, and how long ago it last
/// launched. A scope whose newest tick refused also gets the refusal and how
/// long refusals for that reason have lasted, a scope whose newest tick had
/// nothing to launch gets why and for how long (GitHub issue #263), and a
/// scope with an automerge
/// (GitHub issue #243) gets its newest one: running, merged, or failed with
/// the reason. `now` is unix seconds.
pub fn status(store: &RunStore, now: i64, out: &mut dyn Write) -> Result<(), DispatchCliError> {
    let rows = store.autopilot_scopes()?;
    let runs = store.overview_runs()?;
    if rows.is_empty() {
        writeln!(out, "no scopes registered; run `tm dispatch on` in a repo")?;
        return Ok(());
    }
    for row in rows {
        let running = running_lanes_text(&store.running_lane_tickets(&row.scope)?);
        let state = if row.enabled { "on" } else { "off" };
        let last_tick = row
            .last_tick_at
            .as_deref()
            .map(trim_timestamp)
            .unwrap_or("never");
        let state_now = dispatch_state(store, &row.scope)?;
        let last_launch = match state_now.last_launch_unix {
            Some(at) => format!("last launch {} ago", format_age(now - at)),
            None => "never launched".to_string(),
        };
        writeln!(
            out,
            "{}: {state}, {running}, last tick {last_tick}, {last_launch}",
            row.scope
        )?;
        if let Some(repo_dir) = &row.repo_dir {
            writeln!(out, "  repo: {repo_dir}")?;
        }
        if let Some(blocked) = &state_now.blocked {
            writeln!(
                out,
                "  blocked for {}: {}",
                format_age(now - blocked.since_unix),
                blocked.detail
            )?;
        }
        if let Some(idle) = &state_now.idle {
            writeln!(
                out,
                "  idle for {}: {}",
                format_age(now - idle.since_unix),
                idle.detail
            )?;
        }
        let newest_merge = runs
            .iter()
            .find(|run| run.scope == row.scope && run.kind == AUTO_MERGE_KIND);
        if let Some(merge) = newest_merge {
            writeln!(out, "  {}", auto_merge_status(store, merge)?)?;
        }
        super::merge_queue::write_queue(store, &row.scope, &runs, out)?;
    }
    Ok(())
}

/// `tm dispatch status`'s line for a scope's newest automerge run.
fn auto_merge_status(
    store: &RunStore,
    merge: &crate::runs::overview::OverviewRun,
) -> Result<String, DispatchCliError> {
    let (ticket, id) = (&merge.ticket, merge.id);
    Ok(match merge.status {
        RunStatus::Running | RunStatus::Queued | RunStatus::Hibernated => {
            format!("automerge running: {ticket} (run {id})")
        }
        RunStatus::Done => format!("last automerge: {ticket} merged (run {id})"),
        status => {
            let blocker = store.run_by_id(id)?.and_then(|run| run.blocker);
            match blocker {
                Some(reason) => format!(
                    "last automerge: {ticket} {} (run {id}): {reason}",
                    status.as_str()
                ),
                None => format!("last automerge: {ticket} {} (run {id})", status.as_str()),
            }
        }
    })
}

/// `N lanes running`, then the counted lanes' tickets in parentheses when
/// there are any: `2 lanes running (GH-1, GH-2)`.
fn running_lanes_text(tickets: &[String]) -> String {
    if tickets.is_empty() {
        "0 lanes running".to_string()
    } else {
        format!("{} lanes running ({})", tickets.len(), tickets.join(", "))
    }
}

/// A runs.db timestamp (`2026-10-18T14:03:22.123Z`) without its fraction
/// of a second.
fn trim_timestamp(ts: &str) -> &str {
    ts.split_once('.').map_or(ts, |(whole, _)| whole)
}

/// The lanes a tick in `config`'s repo may launch into: the configured
/// lanes whose repo resolves to the same backend as `config`, in lane-name
/// order, with each lane's memory-admission repo key.
pub fn lane_choices(config: &Config, resolver: &dyn BackendIdentityResolver) -> Vec<LaneChoice> {
    let current = BackendIdentity::from_config(config);
    let (names, _hidden) = compatible_lane_names(&current, &config.work.lanes, resolver);
    names
        .into_iter()
        .map(|name| {
            let repo = crate::work::run::lane_repo_key(&name, &config.work.lanes[&name]);
            LaneChoice { name, repo }
        })
        .collect()
}

/// The runners an unattended launch from `config` may use, in fallback
/// order, with every metered runner dropped unless `[dispatch]
/// allow_paid_fallback` is set. Empty when none may. Matches what `tm work
/// run --unattended` walks (GitHub issue #192).
pub fn unattended_runners(config: &Config) -> Vec<&'static str> {
    crate::agent::routing::configured_unattended_order(
        config.agent,
        &config.agent_fallbacks,
        &config.usage,
        &config.dispatch,
    )
    .into_iter()
    .map(|kind| kind.as_str())
    .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::cli::ready::ListDecision;
    use crate::config::{Billing, FakeBackendIdentityResolver, LaneConfig, MemoryConfig};
    use crate::runs::StartRun;
    use crate::work::admission::UsageProber;
    use crate::work::auto_merge::AUTO_MERGE_KIND;
    use crate::work::dispatch::{
        Candidate, CandidateSource, FileScopeLock, IDLE_EVENT, LAUNCH_EVENT, Launch, Launcher,
        Refusal, ScopeLock, TickConfig, TickDeps,
    };
    use tempfile::{TempDir, tempdir};

    const ONE: &str = "github:o/one";
    const TWO: &str = "github:o/two";

    fn store() -> (TempDir, RunStore) {
        let dir = tempdir().unwrap();
        let store = RunStore::open(&dir.path().join("runs.db")).unwrap();
        (dir, store)
    }

    fn row(scope: &str, enabled: bool, repo_dir: Option<&str>) -> AutopilotScope {
        AutopilotScope {
            scope: scope.to_string(),
            enabled,
            repo_dir: repo_dir.map(str::to_string),
            updated_at: String::new(),
            last_tick_at: None,
        }
    }

    fn current(scope: &str, dir: &str) -> CurrentRepo {
        CurrentRepo {
            scope: scope.to_string(),
            repo_dir: PathBuf::from(dir),
        }
    }

    fn text(f: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut out = Vec::new();
        f(&mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn selector_from_flags() {
        assert_eq!(
            ScopeSelector::from_flags(None, false),
            ScopeSelector::Current
        );
        assert_eq!(ScopeSelector::from_flags(None, true), ScopeSelector::All);
        assert_eq!(
            ScopeSelector::from_flags(Some(ONE.to_string()), false),
            ScopeSelector::Scope(ONE.to_string())
        );
    }

    // --- tick_targets ---

    #[test]
    fn the_current_selector_needs_a_current_repo() {
        let err = tick_targets(&[], &[], &ScopeSelector::Current, None).unwrap_err();
        assert!(matches!(err, DispatchCliError::NoCurrentRepo));
    }

    #[test]
    fn the_current_selector_ticks_the_current_checkout() {
        let here = current(ONE, "/repos/one");
        let targets = tick_targets(&[], &[], &ScopeSelector::Current, Some(&here)).unwrap();
        assert_eq!(
            targets,
            vec![Target {
                scope: ONE.to_string(),
                repo_dir: Some(PathBuf::from("/repos/one")),
            }]
        );
    }

    #[test]
    fn all_visits_only_scopes_that_are_on() {
        let rows = [
            row(ONE, true, Some("/repos/one")),
            row(TWO, false, Some("/repos/two")),
            row("github:o/three", true, None),
        ];
        let targets = tick_targets(&rows, &[], &ScopeSelector::All, None).unwrap();
        assert_eq!(
            targets,
            vec![
                Target {
                    scope: ONE.to_string(),
                    repo_dir: Some(PathBuf::from("/repos/one")),
                },
                Target {
                    scope: "github:o/three".to_string(),
                    repo_dir: None,
                },
            ]
        );
    }

    #[test]
    fn all_also_visits_a_scope_that_is_off_with_queued_merges() {
        let rows = [
            row(ONE, false, Some("/repos/one")),
            row(TWO, false, Some("/repos/two")),
        ];
        let targets = tick_targets(&rows, &[TWO.to_string()], &ScopeSelector::All, None).unwrap();
        assert_eq!(
            targets,
            vec![Target {
                scope: TWO.to_string(),
                repo_dir: Some(PathBuf::from("/repos/two")),
            }]
        );
    }

    #[test]
    fn a_named_scope_prefers_the_current_checkout_then_the_recorded_repo() {
        let rows = [
            row(ONE, true, Some("/old/one")),
            row(TWO, true, Some("/repos/two")),
        ];
        let here = current(ONE, "/repos/one");

        let mine = tick_targets(
            &rows,
            &[],
            &ScopeSelector::Scope(ONE.to_string()),
            Some(&here),
        );
        let other = tick_targets(
            &rows,
            &[],
            &ScopeSelector::Scope(TWO.to_string()),
            Some(&here),
        );

        assert_eq!(mine.unwrap()[0].repo_dir, Some(PathBuf::from("/repos/one")));
        assert_eq!(
            other.unwrap()[0].repo_dir,
            Some(PathBuf::from("/repos/two"))
        );
    }

    // --- tick output, with a canned ticker ---

    struct CannedTicker {
        reports: Vec<(&'static str, Result<TickReport, String>)>,
        calls: RefCell<Vec<(String, PathBuf)>>,
    }

    impl ScopeTicker for CannedTicker {
        fn tick(&self, scope: &str, repo_dir: &Path) -> Result<TickReport, String> {
            self.calls
                .borrow_mut()
                .push((scope.to_string(), repo_dir.to_path_buf()));
            self.reports
                .iter()
                .find(|(s, _)| *s == scope)
                .map(|(_, r)| r.clone())
                .unwrap()
        }
    }

    fn target(scope: &str, dir: Option<&str>) -> Target {
        Target {
            scope: scope.to_string(),
            repo_dir: dir.map(PathBuf::from),
        }
    }

    fn launched_report() -> TickReport {
        TickReport {
            launched: vec![
                Launch {
                    ticket: "GH-1".to_string(),
                    lane: "backend".to_string(),
                    runner: "claude".to_string(),
                    stacked_on: None,
                },
                Launch {
                    ticket: "GH-2".to_string(),
                    lane: "backend".to_string(),
                    runner: "opencode".to_string(),
                    stacked_on: Some("gh-1-branch".to_string()),
                },
            ],
            refused: Some(Refusal::MaxLanes {
                running: vec!["GH-7".to_string(), "GH-8".to_string()],
                max: 2,
            }),
            idle: None,
            skipped: None,
            notified: vec!["tm: GH-0 is awaiting your review".to_string()],
            ci_fixes: vec![
                CiFixAction::Started {
                    ticket: "GH-3".to_string(),
                    sha: "abc1234def5678".to_string(),
                },
                CiFixAction::Capped {
                    ticket: "GH-4".to_string(),
                    sha: "bcd2345".to_string(),
                },
                CiFixAction::LaunchFailed {
                    ticket: "GH-5".to_string(),
                    sha: "cde3456".to_string(),
                    error: "no such file".to_string(),
                },
                CiFixAction::CheckFailed {
                    ticket: "GH-6".to_string(),
                    error: "rate limited".to_string(),
                },
            ],
            auto_merges: vec![
                AutoMergeAction::Started {
                    ticket: "GH-9".to_string(),
                    sha: "fed9876543".to_string(),
                    run_id: 41,
                },
                AutoMergeAction::LaunchFailed {
                    ticket: "GH-10".to_string(),
                    sha: "edc8765".to_string(),
                    error: "no tm".to_string(),
                },
                AutoMergeAction::CheckFailed {
                    ticket: String::new(),
                    error: "gh down".to_string(),
                },
                AutoMergeAction::CheckFailed {
                    ticket: "GH-11".to_string(),
                    error: "rate limited".to_string(),
                },
            ],
            chat_wakes: vec![crate::work::chat_wake::ChatWake {
                run_id: 41,
                ticket: "GH-9".to_string(),
            }],
            closed_lanes: vec![
                ClosedLaneAction::Finished {
                    ticket: "GH-12".to_string(),
                    reason: "merged",
                    status: RunStatus::Done,
                    runs: vec![50, 51],
                    warnings: vec!["run 50 left its agent (pid 7) running".to_string()],
                },
                ClosedLaneAction::CheckFailed {
                    ticket: "GH-13".to_string(),
                    error: "no pull requests found".to_string(),
                },
            ],
        }
    }

    #[test]
    fn tick_prints_launches_refusals_skips_and_errors_per_scope() {
        let ticker = CannedTicker {
            reports: vec![
                (ONE, Ok(launched_report())),
                (
                    TWO,
                    Ok(TickReport {
                        skipped: Some(Skip::Locked),
                        ..TickReport::default()
                    }),
                ),
                ("github:o/idle", Ok(TickReport::default())),
                ("github:o/broken", Err("config did not load".to_string())),
            ],
            calls: RefCell::new(Vec::new()),
        };
        let targets = [
            target(ONE, Some("/r/one")),
            target(TWO, Some("/r/two")),
            target("github:o/idle", Some("/r/idle")),
            target("github:o/broken", Some("/r/broken")),
            target("github:o/norepo", None),
        ];

        let mut ok = true;
        let out = text(|out| ok = tick(&targets, &ticker, false, out).unwrap());

        assert!(!ok);
        assert_eq!(
            out,
            "github:o/one: GH-12 PR merged: finished runs 50, 51 as done\n\
             github:o/one: warning: run 50 left its agent (pid 7) running\n\
             github:o/one: GH-13 PR state unavailable: no pull requests found\n\
             github:o/one: launched GH-1 in lane backend on claude\n\
             github:o/one: launched GH-2 in lane backend on opencode (stacked on gh-1-branch)\n\
             github:o/one: not launching: 2 lanes running (GH-7, GH-8), [dispatch] max_lanes is 2\n\
             github:o/one: ci-fix GH-3 started (abc1234)\n\
             github:o/one: ci-fix GH-4 capped (bcd2345)\n\
             github:o/one: ci-fix GH-5 launch failed: no such file\n\
             github:o/one: ci-fix GH-6 checks unavailable: rate limited\n\
             github:o/one: automerge GH-9 started (fed9876, run 41)\n\
             github:o/one: automerge GH-10 launch failed: no tm\n\
             github:o/one: automerge PRs unavailable: gh down\n\
             github:o/one: automerge GH-11 PR unavailable: rate limited\n\
             github:o/one: woke GH-9 (run 41) for unread chat mail\n\
             github:o/one: notified: tm: GH-0 is awaiting your review\n\
             github:o/two: skipped: another host is ticking this scope\n\
             github:o/idle: nothing to launch\n\
             github:o/broken: error: config did not load\n\
             github:o/norepo: error: no repo recorded for github:o/norepo; run `tm dispatch on` inside it once\n"
        );
        assert_eq!(ticker.calls.borrow().len(), 4, "no tick without a repo");
    }

    #[test]
    fn a_refused_or_skipped_tick_still_counts_as_ticked() {
        let ticker = CannedTicker {
            reports: vec![(
                ONE,
                Ok(TickReport {
                    skipped: Some(Skip::Disabled),
                    ..TickReport::default()
                }),
            )],
            calls: RefCell::new(Vec::new()),
        };
        let mut ok = false;
        let out = text(|out| ok = tick(&[target(ONE, Some("/r"))], &ticker, false, out).unwrap());

        assert!(ok);
        assert_eq!(out, "github:o/one: skipped: autopilot is off\n");
    }

    #[test]
    fn a_disabled_tick_still_prints_its_automerges() {
        let ticker = CannedTicker {
            reports: vec![(
                ONE,
                Ok(TickReport {
                    skipped: Some(Skip::Disabled),
                    auto_merges: vec![AutoMergeAction::Started {
                        ticket: "GH-3".to_string(),
                        sha: "abcdef0123".to_string(),
                        run_id: 8,
                    }],
                    ..TickReport::default()
                }),
            )],
            calls: RefCell::new(Vec::new()),
        };
        let out = text(|out| {
            tick(&[target(ONE, Some("/r"))], &ticker, false, out).unwrap();
        });

        assert_eq!(
            out,
            "github:o/one: autopilot is off; draining queued merges only\n\
             github:o/one: automerge GH-3 started (abcdef0, run 8)\n"
        );
    }

    #[test]
    fn a_disabled_tick_still_prints_its_closed_lanes() {
        let ticker = CannedTicker {
            reports: vec![(
                ONE,
                Ok(TickReport {
                    skipped: Some(Skip::Disabled),
                    closed_lanes: vec![ClosedLaneAction::Finished {
                        ticket: "GH-3".to_string(),
                        reason: "closed",
                        status: RunStatus::Interrupted,
                        runs: vec![8],
                        warnings: Vec::new(),
                    }],
                    ..TickReport::default()
                }),
            )],
            calls: RefCell::new(Vec::new()),
        };
        let out = text(|out| {
            tick(&[target(ONE, Some("/r"))], &ticker, false, out).unwrap();
        });

        assert_eq!(
            out,
            "github:o/one: GH-3 PR closed: finished run 8 as interrupted\n\
             github:o/one: skipped: autopilot is off\n"
        );
    }

    #[test]
    fn tick_with_no_targets_says_so() {
        let ticker = CannedTicker {
            reports: Vec::new(),
            calls: RefCell::new(Vec::new()),
        };
        let out = text(|out| assert!(tick(&[], &ticker, false, out).unwrap()));
        assert_eq!(out, "no scope has autopilot on\n");
        let out = text(|out| assert!(tick(&[], &ticker, true, out).unwrap()));
        assert_eq!(out, "[]\n");
    }

    #[test]
    fn tick_json_has_one_object_per_scope() {
        let ticker = CannedTicker {
            reports: vec![(ONE, Ok(launched_report()))],
            calls: RefCell::new(Vec::new()),
        };
        let targets = [target(ONE, Some("/r/one")), target(TWO, None)];
        let out = text(|out| {
            tick(&targets, &ticker, true, out).unwrap();
        });

        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            value,
            json!([
                {
                    "scope": ONE,
                    "launched": [
                        {"ticket": "GH-1", "lane": "backend", "runner": "claude", "stacked_on": null},
                        {"ticket": "GH-2", "lane": "backend", "runner": "opencode", "stacked_on": "gh-1-branch"},
                    ],
                    "refused": "not launching: 2 lanes running (GH-7, GH-8), [dispatch] max_lanes is 2",
                    "idle": null,
                    "skipped": null,
                    "notified": ["tm: GH-0 is awaiting your review"],
                    "ci_fixes": [
                        {"ticket": "GH-3", "action": "started", "sha": "abc1234def5678", "error": null},
                        {"ticket": "GH-4", "action": "capped", "sha": "bcd2345", "error": null},
                        {"ticket": "GH-5", "action": "launch_failed", "sha": "cde3456", "error": "no such file"},
                        {"ticket": "GH-6", "action": "checks_unavailable", "sha": null, "error": "rate limited"},
                    ],
                    "auto_merges": [
                        {"ticket": "GH-9", "action": "started", "sha": "fed9876543", "run_id": 41, "error": null},
                        {"ticket": "GH-10", "action": "launch_failed", "sha": "edc8765", "run_id": null, "error": "no tm"},
                        {"ticket": null, "action": "prs_unavailable", "sha": null, "run_id": null, "error": "gh down"},
                        {"ticket": "GH-11", "action": "prs_unavailable", "sha": null, "run_id": null, "error": "rate limited"},
                    ],
                    "chat_wakes": [{"ticket": "GH-9", "run_id": 41}],
                    "closed_lanes": [
                        {"ticket": "GH-12", "action": "finished", "reason": "merged", "status": "done", "runs": [50, 51], "warnings": ["run 50 left its agent (pid 7) running"], "error": null},
                        {"ticket": "GH-13", "action": "pr_unavailable", "reason": null, "status": null, "runs": [], "warnings": [], "error": "no pull requests found"},
                    ],
                    "error": null,
                },
                {
                    "scope": TWO,
                    "launched": [],
                    "refused": null,
                    "idle": null,
                    "skipped": null,
                    "notified": [],
                    "ci_fixes": [],
                    "auto_merges": [],
                    "chat_wakes": [],
                    "closed_lanes": [],
                    "error": "no repo recorded for github:o/two; run `tm dispatch on` inside it once",
                },
            ])
        );
    }

    // --- tick --all against the real dispatcher core ---

    struct OneReady;

    impl CandidateSource for OneReady {
        fn candidates(&self, _with_epics: bool) -> Result<Vec<Candidate>, String> {
            Ok(vec![Candidate {
                key: "GH-1".to_string(),
                decision: ListDecision::Ready,
                unblocks: 0,
                epic: None,
            }])
        }
    }

    struct RecordingLauncher<'a> {
        store: &'a RunStore,
        scope: String,
        launched: &'a RefCell<Vec<String>>,
    }

    impl Launcher for RecordingLauncher<'_> {
        fn launch(&self, lane: &str, ticket: &str) -> Result<(), String> {
            self.store
                .start_run(&StartRun {
                    ticket: ticket.to_string(),
                    scope: self.scope.clone(),
                    lane: lane.to_string(),
                    worktree: format!("/wt/{ticket}"),
                    branch: None,
                    pid: None,
                    kind: "lane".to_string(),
                    log_path: None,
                })
                .unwrap();
            self.launched
                .borrow_mut()
                .push(format!("{}/{ticket}", self.scope));
            Ok(())
        }
    }

    struct NoProbe;

    impl UsageProber for NoProbe {
        fn supports(&self, _agent: &str) -> bool {
            false
        }

        fn probe(&self, _agent: &str) -> Result<crate::agent::UsageSnapshot, String> {
            unreachable!("no probe expected")
        }
    }

    /// Runs the real [`crate::work::dispatch::tick`] with one ready ticket
    /// per scope and a launcher that records what it launched.
    struct CoreTicker<'a> {
        store: &'a RunStore,
        lock: &'a FileScopeLock,
        launched: RefCell<Vec<String>>,
    }

    impl ScopeTicker for CoreTicker<'_> {
        fn tick(&self, scope: &str, _repo_dir: &Path) -> Result<TickReport, String> {
            let launcher = RecordingLauncher {
                store: self.store,
                scope: scope.to_string(),
                launched: &self.launched,
            };
            let pressure = || crate::runs::footprint::MemoryPressure::Normal;
            let deps = TickDeps {
                store: self.store,
                lock: self.lock,
                candidates: &OneReady,
                launcher: &launcher,
                memory_pressure: &pressure,
                usage_prober: &NoProbe,
                now: 1_000_000,
                notifier: &crate::work::notify::NoNotifier,
                ci: None,
                base_watch: None,
                merge: None,
                chat_wake: None,
                closed_lanes: None,
            };
            let lanes = [LaneChoice {
                name: "backend".to_string(),
                repo: "r".to_string(),
            }];
            let memory = MemoryConfig::default();
            let usage = crate::config::UsageConfig::default();
            let cfg = TickConfig {
                scope,
                max_lanes: 10,
                max_launches_per_day: 100,
                max_fix_rounds: 3,
                stall_notify_mins: 30,
                fix_failing_ci: false,
                auto_merge: crate::config::AutoMerge::Off,
                wake_on_chat_mail: false,
                lanes: &lanes,
                runners: &["claude"],
                memory: &memory,
                usage: &usage,
            };
            crate::work::dispatch::tick(&deps, &cfg).map_err(|err| err.to_string())
        }
    }

    fn tick_all(store: &RunStore, ticker: &CoreTicker) -> String {
        let targets = tick_targets(
            &store.autopilot_scopes().unwrap(),
            &store.merge_queue_scopes().unwrap(),
            &ScopeSelector::All,
            None,
        )
        .unwrap();
        text(|out| {
            tick(&targets, ticker, false, out).unwrap();
        })
    }

    #[test]
    fn tick_all_respects_each_scopes_flag_and_the_shared_lock() {
        let (dir, store) = store();
        store.set_autopilot_in(ONE, true, Some("/r/one")).unwrap();
        store.set_autopilot_in(TWO, true, Some("/r/two")).unwrap();
        store
            .set_autopilot_in("github:o/off", false, Some("/r/off"))
            .unwrap();
        let lock = FileScopeLock {
            dir: dir.path().join("locks"),
        };
        // The TUI host is mid-tick on TWO.
        let held = lock.try_lock(TWO).unwrap().unwrap();
        let ticker = CoreTicker {
            store: &store,
            lock: &lock,
            launched: RefCell::new(Vec::new()),
        };

        let out = tick_all(&store, &ticker);

        assert_eq!(*ticker.launched.borrow(), vec![format!("{ONE}/GH-1")]);
        assert_eq!(
            out,
            "github:o/one: launched GH-1 in lane backend on claude\n\
             github:o/two: skipped: another host is ticking this scope\n"
        );
        drop(held);
    }

    #[test]
    fn off_all_is_a_kill_switch_for_the_next_tick() {
        let (dir, store) = store();
        store.set_autopilot_in(ONE, true, Some("/r/one")).unwrap();
        store.set_autopilot_in(TWO, true, Some("/r/two")).unwrap();
        let lock = FileScopeLock {
            dir: dir.path().join("locks"),
        };
        let ticker = CoreTicker {
            store: &store,
            lock: &lock,
            launched: RefCell::new(Vec::new()),
        };

        text(|out| set(&store, &ScopeSelector::All, false, None, out).unwrap());
        let out = tick_all(&store, &ticker);
        // A tick already holding a target list still re-reads the flag.
        let stale = [target(ONE, Some("/r/one"))];
        let stale_out = text(|out| {
            tick(&stale, &ticker, false, out).unwrap();
        });

        assert!(ticker.launched.borrow().is_empty());
        assert_eq!(out, "no scope has autopilot on\n");
        assert_eq!(stale_out, "github:o/one: skipped: autopilot is off\n");
    }

    // --- on / off ---

    #[test]
    fn on_in_a_repo_records_its_checkout() {
        let (_dir, store) = store();
        let here = current(ONE, "/repos/one");

        let out = text(|out| set(&store, &ScopeSelector::Current, true, Some(&here), out).unwrap());

        assert_eq!(out, "autopilot on for github:o/one (/repos/one)\n");
        let rows = store.autopilot_scopes().unwrap();
        assert!(rows[0].enabled);
        assert_eq!(rows[0].repo_dir.as_deref(), Some("/repos/one"));
    }

    #[test]
    fn on_outside_a_repo_needs_a_selector() {
        let (_dir, store) = store();
        let err = set(&store, &ScopeSelector::Current, true, None, &mut Vec::new()).unwrap_err();
        assert!(matches!(err, DispatchCliError::NoCurrentRepo));
    }

    #[test]
    fn a_named_scope_toggles_only_that_scope() {
        let (_dir, store) = store();
        store.set_autopilot_in(ONE, true, Some("/r/one")).unwrap();
        store.set_autopilot(TWO, true).unwrap();

        let out = text(|out| {
            set(
                &store,
                &ScopeSelector::Scope(ONE.to_string()),
                false,
                None,
                out,
            )
            .unwrap()
        });

        assert_eq!(out, "autopilot off for github:o/one\n");
        assert!(!store.autopilot_enabled(ONE).unwrap());
        assert!(store.autopilot_enabled(TWO).unwrap());
        assert_eq!(
            store.autopilot_scopes().unwrap()[0].repo_dir.as_deref(),
            Some("/r/one")
        );
    }

    #[test]
    fn off_all_turns_every_scope_off() {
        let (_dir, store) = store();
        store.set_autopilot(ONE, true).unwrap();
        store.set_autopilot(TWO, true).unwrap();

        let out = text(|out| set(&store, &ScopeSelector::All, false, None, out).unwrap());

        assert_eq!(
            out,
            "autopilot off for github:o/one\nautopilot off for github:o/two\n"
        );
        assert!(!store.autopilot_enabled(ONE).unwrap());
        assert!(!store.autopilot_enabled(TWO).unwrap());
    }

    // --- status ---

    #[test]
    fn status_with_no_scopes_says_how_to_start() {
        let (_dir, store) = store();
        let out = text(|out| status(&store, 0, out).unwrap());
        assert_eq!(
            out,
            "no scopes registered; run `tm dispatch on` in a repo\n"
        );
    }

    #[test]
    fn status_lists_each_scope_with_lanes_last_tick_last_launch_and_block() {
        let (_dir, store) = store();
        store.set_autopilot_in(ONE, true, Some("/r/one")).unwrap();
        store.set_autopilot(TWO, false).unwrap();
        store.stamp_autopilot_tick(ONE).unwrap();
        store
            .start_run(&StartRun {
                ticket: "GH-1".to_string(),
                scope: ONE.to_string(),
                lane: "backend".to_string(),
                worktree: "/wt/gh-1".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store
            .record_dispatch_event(ONE, Some("GH-1"), LAUNCH_EVENT, "lane backend")
            .unwrap();
        store
            .record_dispatch_refusal(ONE, None, "max_lanes", "not launching: max lanes")
            .unwrap();
        let now = store.dispatch_events(ONE, 1).unwrap()[0].created_unix + 300;

        let out = text(|out| status(&store, now, out).unwrap());

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 4, "{out}");
        assert!(
            lines[0].starts_with("github:o/one: on, 1 lanes running (GH-1), last tick 20"),
            "{out}"
        );
        assert!(lines[0].ends_with(", last launch 5m ago"), "{out}");
        assert!(
            !lines[0].contains('.'),
            "timestamps lose their fraction: {out}"
        );
        assert_eq!(lines[1], "  repo: /r/one");
        assert_eq!(lines[2], "  blocked for 5m: not launching: max lanes");
        assert_eq!(
            lines[3],
            "github:o/two: off, 0 lanes running, last tick never, never launched"
        );
    }

    #[test]
    fn status_says_why_an_idle_scope_launched_nothing() {
        let (_dir, store) = store();
        store.set_autopilot(ONE, true).unwrap();
        store
            .record_dispatch_event(ONE, None, IDLE_EVENT, "nothing to launch: no ready tickets")
            .unwrap();
        let now = store.dispatch_events(ONE, 1).unwrap()[0].created_unix + 120;

        let out = text(|out| status(&store, now, out).unwrap());

        assert_eq!(
            out.lines().nth(1),
            Some("  idle for 2m: nothing to launch: no ready tickets"),
            "{out}"
        );
    }

    #[test]
    fn status_counts_the_lanes_max_lanes_caps() {
        let (_dir, store) = store();
        store.set_autopilot(ONE, true).unwrap();
        let lane = |ticket: &str, scope: &str| {
            store
                .start_run(&StartRun {
                    ticket: ticket.to_string(),
                    scope: scope.to_string(),
                    lane: "backend".to_string(),
                    worktree: format!("/wt/{ticket}"),
                    branch: None,
                    pid: None,
                    kind: "lane".to_string(),
                    log_path: None,
                })
                .unwrap()
        };
        lane("GH-1", ONE);
        lane("AX-809", "jira:AX");
        lane("GH-OLD", crate::runs::LEGACY_UNSCOPED);

        let out = text(|out| status(&store, 0, out).unwrap());

        assert!(
            out.starts_with("github:o/one: on, 1 lanes running (GH-1), "),
            "{out}"
        );
    }

    #[test]
    fn status_shows_a_running_or_the_last_automerge() {
        let (_dir, store) = store();
        store.set_autopilot(ONE, true).unwrap();
        store.set_autopilot(TWO, true).unwrap();
        let merge = |ticket: &str, scope: &str| {
            store
                .start_run(&StartRun {
                    ticket: ticket.to_string(),
                    scope: scope.to_string(),
                    lane: AUTO_MERGE_KIND.to_string(),
                    worktree: format!("/wt/{ticket}"),
                    branch: None,
                    pid: None,
                    kind: AUTO_MERGE_KIND.to_string(),
                    log_path: None,
                })
                .unwrap()
        };
        let running = merge("GH-3", ONE);
        let failed = merge("GH-4", TWO);
        crate::work::auto_merge::finish(&store, failed, &Err("checks failed".to_string())).unwrap();

        let out = text(|out| status(&store, 0, out).unwrap());

        assert!(
            out.contains(&format!("\n  automerge running: GH-3 (run {running})\n")),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "\n  last automerge: GH-4 failed (run {failed}): checks failed\n"
            )),
            "{out}"
        );
    }

    #[test]
    fn status_shows_a_landed_automerge_as_merged() {
        let (_dir, store) = store();
        store.set_autopilot(ONE, true).unwrap();
        let merged = store
            .start_run(&StartRun {
                ticket: "GH-3".to_string(),
                scope: ONE.to_string(),
                lane: AUTO_MERGE_KIND.to_string(),
                worktree: "/wt/GH-3".to_string(),
                branch: None,
                pid: None,
                kind: AUTO_MERGE_KIND.to_string(),
                log_path: None,
            })
            .unwrap();
        crate::work::auto_merge::finish(
            &store,
            merged,
            &Ok(crate::work::merge::MergeFlowOutcome::Merged),
        )
        .unwrap();

        let out = text(|out| status(&store, 0, out).unwrap());

        assert!(
            out.ends_with(&format!("  last automerge: GH-3 merged (run {merged})\n")),
            "{out}"
        );
    }

    #[test]
    fn status_lists_the_merge_queue_of_a_scope_that_is_off() {
        let (_dir, store) = store();
        store.record_autopilot_repo(ONE, "/repos/one").unwrap();
        store
            .enqueue_merge(ONE, "GH-5", crate::runs::merge_queue::QueueSource::Manual)
            .unwrap();

        let out = text(|out| status(&store, 0, out).unwrap());

        assert!(out.starts_with("github:o/one: off,"), "{out}");
        assert!(
            out.ends_with("  merge queue:\n    1. GH-5 (manual) waiting\n"),
            "{out}"
        );
    }

    // --- TickConfig parts ---

    fn config(repo: &str) -> Config {
        Config {
            backend: crate::config::BackendKind::Github,
            jira_base_url: String::new(),
            jira_email: String::new(),
            default_project_key: String::new(),
            epic_issue_type: String::new(),
            github_repo: Some(repo.to_string()),
            default_assignee_account_id: None,
            status_on_pr: None,
            status_on_create: None,
            status_on_merge: None,
            status_on_run_start: None,
            run_db_path: None,
            review_bots: Vec::new(),
            board_column_order: Vec::new(),
            work: crate::config::WorkConfig::default(),
            agent: crate::config::AgentKind::Claude,
            agent_fallbacks: Vec::new(),
            require_audit: true,
            inherit_epic_blockers: true,
            usage: Default::default(),
            models: Default::default(),
            dispatch: Default::default(),
            review: Default::default(),
        }
    }

    fn lane(repo: &str) -> LaneConfig {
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

    #[test]
    fn lane_choices_keep_lanes_on_the_same_backend_with_their_repo_keys() {
        let mut cfg = config("o/one");
        cfg.work
            .lanes
            .insert("a-other".to_string(), lane("/repos/two"));
        cfg.work
            .lanes
            .insert("b-main".to_string(), lane("/repos/one"));
        cfg.work
            .lanes
            .insert("c-also".to_string(), lane("/repos/one-too"));
        let github = |repo: &str| BackendIdentity::Github {
            repo: repo.to_string(),
        };
        let resolver = FakeBackendIdentityResolver::new()
            .with_identity("/repos/one", github("o/one"))
            .with_identity("/repos/one-too", github("o/one"))
            .with_identity("/repos/two", github("o/two"));

        let lanes = lane_choices(&cfg, &resolver);

        assert_eq!(
            lanes,
            vec![
                LaneChoice {
                    name: "b-main".to_string(),
                    repo: "one".to_string(),
                },
                LaneChoice {
                    name: "c-also".to_string(),
                    repo: "one-too".to_string(),
                },
            ]
        );
    }

    #[test]
    fn unattended_runners_lists_every_runner_and_skips_metered_ones() {
        let mut cfg = config("o/one");
        cfg.agent_fallbacks = vec![crate::config::AgentKind::Opencode];
        assert_eq!(unattended_runners(&cfg), vec!["claude"]);

        cfg.usage.opencode.billing = Billing::Subscription;
        assert_eq!(unattended_runners(&cfg), vec!["claude", "opencode"]);

        cfg.usage.claude.billing = Billing::Metered;
        assert_eq!(unattended_runners(&cfg), vec!["opencode"]);

        cfg.usage.opencode.billing = Billing::Metered;
        assert!(unattended_runners(&cfg).is_empty());

        cfg.dispatch.allow_paid_fallback = true;
        assert_eq!(unattended_runners(&cfg), vec!["claude", "opencode"]);
    }
}
