//! Finishing the runs of a ticket whose pull request is merged or closed
//! (GitHub issues #107 and #283).
//!
//! `tm merge` finishes a merged ticket's live runs itself. A PR merged or
//! closed anywhere else (the GitHub UI, `gh pr merge`) used to leave the
//! lane run `running` forever: an interactive lane waits for input after
//! opening its PR, and nothing told it about the merge. [`sweep`] closes
//! that gap from the dispatcher tick. It asks `gh` for the state of each
//! live lane run's PR and finishes the ticket's live runs when the PR is
//! merged (`done`) or closed (`interrupted`).
//!
//! [`finish_live_runs`] holds the finishing rules both paths share: which
//! runs it marks finished, and when it stops a run's agent.

use std::io::{self, Write};
use std::path::Path;

use crate::config::session_slug_from_scope;
use crate::github::gh_cli::{GhCli, PrLifecycle};
use crate::github::pr::pr_number_from_url;
use crate::runs::overview::OverviewRun;
use crate::runs::{FinishRun, Run, RunStatus, RunStore, RunStoreError};
use crate::work::auto_merge::AUTO_MERGE_KIND;
use crate::work::merge::MERGE_CONFLICT_KIND;
use crate::work::naming::ticket_session_name;
use crate::work::tmux::TmuxOps;

/// How [`finish_live_runs`] stops a finished run's agent.
pub struct AgentStopper<'a> {
    /// Reads the tmux session tm itself runs in, so tm never kills the
    /// agent of the session it runs inside.
    pub tmux: &'a dyn TmuxOps,
    /// Stops an agent process. Production sends `SIGKILL`
    /// ([`crate::runs::pid::kill_pid`]).
    pub kill_pid: &'a dyn Fn(u32),
    /// Whether a recorded pid still names a live process
    /// ([`crate::runs::pid::pid_alive`]).
    pub pid_alive: &'a dyn Fn(u32) -> bool,
}

/// Whether a run in `status` still counts as live: queued, running, or
/// hibernated.
pub fn is_live(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Queued | RunStatus::Running | RunStatus::Hibernated
    )
}

/// Whether a run of `kind` belongs to a `tm merge` process: the
/// [`AUTO_MERGE_KIND`] row whose pid is a detached `tm merge
/// --auto-merge-run`, or the [`MERGE_CONFLICT_KIND`] row of its conflict
/// session. `tm merge` finishes these rows itself.
fn is_merge_run(kind: &str) -> bool {
    kind == AUTO_MERGE_KIND || kind == MERGE_CONFLICT_KIND
}

/// Finishes each live run in `runs` (all of ticket `key`'s) as `status`,
/// then stops the agent of each one that was `running` with a live pid.
/// Returns the ids of the runs it finished.
///
/// A merge run ([`is_merge_run`]) is finished but never signalled. Under
/// `tm merge --auto-merge-run`, the `auto-merge` row's pid is the process
/// calling this, and killing it would stop the merge before its cleanup.
/// The row still has to be finished, or session GC would see it as a live
/// run and keep the ticket's session open; [`crate::work::auto_merge::finish`]
/// then records the merge's real outcome on it.
///
/// Runs that are not live are left alone. A hibernated run has no agent
/// process, so its pid is never signalled. When tm runs inside `session`
/// (the ticket's `tm-<scope>-<key>` session), or tmux cannot say which
/// session tm runs in, the agent is left running with a warning, so tm
/// never kills its own host. A run that fails to finish gets a warning
/// naming the `tm runs finish` command to run instead.
///
/// # Errors
///
/// Only a failed write to `out`.
pub fn finish_live_runs(
    store: &RunStore,
    stopper: &AgentStopper<'_>,
    session: &str,
    key: &str,
    runs: Vec<Run>,
    status: RunStatus,
    out: &mut dyn Write,
) -> io::Result<Vec<i64>> {
    let live: Vec<_> = runs.into_iter().filter(|run| is_live(run.status)).collect();
    if live.is_empty() {
        return Ok(Vec::new());
    }
    let inside_session = !matches!(
        stopper.tmux.current_session_name(),
        Ok(ref current) if current.as_deref() != Some(session)
    );
    let finish = FinishRun {
        status,
        ..Default::default()
    };
    let status_name = status.as_str();
    let mut finished = Vec::new();
    for run in live {
        if let Err(err) = store.finish_run(run.id, &finish) {
            writeln!(
                out,
                "warning: failed to finish run {} ({} {key}): {err} (run: tm runs finish {} --status {status_name})",
                run.id, run.kind, run.id
            )?;
            continue;
        }
        finished.push(run.id);
        writeln!(
            out,
            "finished run {} ({} {key}) as {status_name}",
            run.id, run.kind
        )?;
        if run.status != RunStatus::Running || is_merge_run(&run.kind) {
            continue;
        }
        let Some(pid) = run.pid.filter(|pid| (stopper.pid_alive)(*pid)) else {
            continue;
        };
        if inside_session {
            writeln!(
                out,
                "warning: run {} left its agent (pid {pid}) running; tm is running inside {session} (run: kill {pid} once you leave it)",
                run.id
            )?;
        } else {
            (stopper.kill_pid)(pid);
        }
    }
    Ok(finished)
}

/// What [`sweep`] needs besides the runs it inspects.
pub struct SweepDeps<'a> {
    /// The run store holding the runs and their events.
    pub store: &'a RunStore,
    /// Reads each PR's state.
    pub gh: &'a dyn GhCli,
    /// Where `gh` runs: a checkout of the scope's repo.
    pub repo_dir: &'a Path,
    /// Stops the finished runs' agents.
    pub stopper: AgentStopper<'a>,
}

/// What [`sweep`] did for one ticket. Tickets whose PR is open, or that
/// have no live lane run, have none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClosedLaneAction {
    /// The ticket's PR was merged or closed, so its live runs were
    /// finished.
    Finished {
        /// Ticket key.
        ticket: String,
        /// `merged` or `closed`: the reason recorded on the lane run's
        /// `pr_closed` event.
        reason: &'static str,
        /// The status the runs were finished as: `done` for a merged PR,
        /// `interrupted` for a closed one.
        status: RunStatus,
        /// The ids of the runs finished.
        runs: Vec<i64>,
        /// Warnings [`finish_live_runs`] printed: a run that failed to
        /// finish, or an agent left running because tm runs inside the
        /// ticket's session.
        warnings: Vec<String>,
    },
    /// `gh` could not read the PR's state; retried next sweep.
    CheckFailed {
        /// Ticket key.
        ticket: String,
        /// The `gh` error.
        error: String,
    },
}

/// One dispatch tick's closed-PR pass over `scope` (GitHub issue #283):
/// finishes the live runs of each ticket whose live lane run's PR is
/// merged or closed.
///
/// `runs` is [`RunStore::overview_runs`] output. For each ticket in
/// `scope` with a live lane run, the newest such run picks the PR: by the
/// number in its recorded PR URL, else by its branch
/// ([`GhCli::pr_state_for_branch`]), since `tm pr create` does not record
/// the URL on an interactive run. A lane run with neither is skipped, and
/// so is a ticket with a live merge run ([`is_merge_run`]), because that
/// `tm merge` finishes the runs itself. An open PR changes nothing. A merged PR records a `pr_closed` event with
/// reason `merged` on that lane run, then finishes every live run of the
/// ticket as `done` through [`finish_live_runs`], the rules `tm merge`
/// uses. A closed PR does the same with reason `closed` and status
/// `interrupted`. Ticket status, the tmux session, and the worktree are
/// left alone.
///
/// # Errors
///
/// Any run-store failure. A `gh` failure is a
/// [`ClosedLaneAction::CheckFailed`] for that ticket and does not stop the
/// sweep.
pub fn sweep(
    deps: &SweepDeps<'_>,
    runs: &[OverviewRun],
    scope: &str,
) -> Result<Vec<ClosedLaneAction>, RunStoreError> {
    let mut tickets: Vec<&str> = Vec::new();
    for run in runs {
        if run.scope == scope
            && run.kind == "lane"
            && is_live(run.status)
            && !tickets.contains(&run.ticket.as_str())
        {
            tickets.push(&run.ticket);
        }
    }

    let mut actions = Vec::new();
    for ticket in tickets {
        let ticket_runs = deps.store.runs_for_ticket(Some(scope), ticket)?;
        // A `tm merge` that is still running owns this ticket's cleanup. Its
        // `gh pr merge` makes the PR merged before it syncs the base, finishes
        // the runs, collects the session, and moves the ticket, so finishing
        // its rows here would stop that cleanup partway.
        if ticket_runs
            .iter()
            .any(|run| is_live(run.status) && is_merge_run(&run.kind))
        {
            continue;
        }
        // Oldest first, so the last live lane run is the newest.
        let Some(lane) = ticket_runs
            .iter()
            .rev()
            .find(|run| run.kind == "lane" && is_live(run.status))
        else {
            continue;
        };
        let number = lane.pr_url.as_deref().and_then(pr_number_from_url);
        let state = match (number, lane.branch.as_deref()) {
            (Some(number), _) => deps.gh.pr_state(deps.repo_dir, number),
            (None, Some(branch)) => deps.gh.pr_state_for_branch(deps.repo_dir, branch),
            (None, None) => continue,
        };
        let (reason, status) = match state {
            Ok(PrLifecycle::Open) => continue,
            Ok(PrLifecycle::Merged) => ("merged", RunStatus::Done),
            Ok(PrLifecycle::Closed) => ("closed", RunStatus::Interrupted),
            Err(err) => {
                actions.push(ClosedLaneAction::CheckFailed {
                    ticket: ticket.to_string(),
                    error: err.to_string(),
                });
                continue;
            }
        };

        let detail = serde_json::json!({ "reason": reason }).to_string();
        deps.store.add_event(lane.id, "pr_closed", Some(&detail))?;
        let session = session_slug_from_scope(scope)
            .map(|slug| ticket_session_name(&slug, ticket))
            .unwrap_or_default();
        let mut out = Vec::new();
        let finished = finish_live_runs(
            deps.store,
            &deps.stopper,
            &session,
            ticket,
            ticket_runs,
            status,
            &mut out,
        )
        .expect("writing to a Vec cannot fail");
        let warnings = String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|line| line.strip_prefix("warning: "))
            .map(str::to_string)
            .collect();
        actions.push(ClosedLaneAction::Finished {
            ticket: ticket.to_string(),
            reason,
            status,
            runs: finished,
            warnings,
        });
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::gh_cli::{FakeGhCli, GhError};
    use crate::runs::StartRun;
    use crate::work::auto_merge::AUTO_MERGE_KIND;
    use crate::work::merge::MERGE_CONFLICT_KIND;
    use crate::work::tmux::FakeTmuxOps;
    use std::cell::RefCell;
    use tempfile::TempDir;

    const SCOPE: &str = "github:o/r";
    const PID: u32 = 4242;

    struct Fixture {
        _tmp: TempDir,
        store: RunStore,
        tmux: FakeTmuxOps,
        killed: RefCell<Vec<u32>>,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let store = RunStore::open(&tmp.path().join("runs.db")).unwrap();
            Self {
                _tmp: tmp,
                store,
                tmux: FakeTmuxOps::new(),
                killed: RefCell::new(Vec::new()),
            }
        }

        fn start(&self, scope: &str, ticket: &str, kind: &str) -> i64 {
            self.store
                .start_run(&StartRun {
                    ticket: ticket.to_string(),
                    scope: scope.to_string(),
                    lane: "backend".to_string(),
                    worktree: format!("/wt/{ticket}"),
                    branch: Some(format!("me/{}", ticket.to_lowercase())),
                    pid: Some(PID),
                    kind: kind.to_string(),
                    log_path: None,
                })
                .unwrap()
        }

        /// A live lane run for `ticket` that recorded PR `number`'s URL.
        fn live_lane_with_pr_url(&self, ticket: &str, number: u64) -> i64 {
            let id = self.start(SCOPE, ticket, "lane");
            self.store
                .finish_run(
                    id,
                    &FinishRun {
                        status: RunStatus::Done,
                        pr_url: Some(format!("https://github.com/o/r/pull/{number}")),
                        ..FinishRun::default()
                    },
                )
                .unwrap();
            self.store.reopen_run(id, RunStatus::Running).unwrap();
            id
        }

        fn status(&self, id: i64) -> RunStatus {
            self.store.run_by_id(id).unwrap().unwrap().status
        }

        fn pr_closed_details(&self, id: i64) -> Vec<String> {
            self.store
                .events_for_run(id)
                .unwrap()
                .into_iter()
                .filter(|event| event.kind == "pr_closed")
                .filter_map(|event| event.detail)
                .collect()
        }

        fn sweep(&self, gh: &FakeGhCli) -> Vec<ClosedLaneAction> {
            let runs = self.store.overview_runs().unwrap();
            let kill = |pid: u32| self.killed.borrow_mut().push(pid);
            let deps = SweepDeps {
                store: &self.store,
                gh,
                repo_dir: Path::new("/repo"),
                stopper: AgentStopper {
                    tmux: &self.tmux,
                    kill_pid: &kill,
                    pid_alive: &|_| true,
                },
            };
            sweep(&deps, &runs, SCOPE).unwrap()
        }
    }

    #[test]
    fn a_merged_pr_finishes_the_tickets_live_runs_as_done_and_stops_their_agents() {
        let fx = Fixture::new();
        let lane = fx.start(SCOPE, "GH-1", "lane");
        let fix = fx.start(SCOPE, "GH-1", "review-fix");
        let gh = FakeGhCli::new().with_pr_state_for_branch("me/gh-1", Ok(PrLifecycle::Merged));

        let actions = fx.sweep(&gh);

        assert_eq!(fx.status(lane), RunStatus::Done);
        assert_eq!(fx.status(fix), RunStatus::Done);
        assert_eq!(fx.pr_closed_details(lane), vec![r#"{"reason":"merged"}"#]);
        assert_eq!(*fx.killed.borrow(), vec![PID, PID]);
        assert_eq!(
            actions,
            vec![ClosedLaneAction::Finished {
                ticket: "GH-1".to_string(),
                reason: "merged",
                status: RunStatus::Done,
                runs: vec![lane, fix],
                warnings: Vec::new(),
            }]
        );
    }

    #[test]
    fn a_closed_pr_finishes_the_lane_run_as_interrupted() {
        let fx = Fixture::new();
        let lane = fx.start(SCOPE, "GH-2", "lane");
        let gh = FakeGhCli::new().with_pr_state_for_branch("me/gh-2", Ok(PrLifecycle::Closed));

        let actions = fx.sweep(&gh);

        assert_eq!(fx.status(lane), RunStatus::Interrupted);
        assert_eq!(fx.pr_closed_details(lane), vec![r#"{"reason":"closed"}"#]);
        assert!(matches!(
            actions.as_slice(),
            [ClosedLaneAction::Finished {
                reason: "closed",
                status: RunStatus::Interrupted,
                ..
            }]
        ));
    }

    #[test]
    fn an_open_pr_leaves_the_lane_running_and_its_agent_alone() {
        let fx = Fixture::new();
        let lane = fx.start(SCOPE, "GH-3", "lane");
        let gh = FakeGhCli::new();

        let actions = fx.sweep(&gh);

        assert_eq!(fx.status(lane), RunStatus::Running);
        assert!(fx.pr_closed_details(lane).is_empty());
        assert!(fx.killed.borrow().is_empty());
        assert!(actions.is_empty());
        assert_eq!(gh.pr_state_for_branch_calls(), vec!["me/gh-3"]);
    }

    #[test]
    fn a_recorded_pr_url_is_looked_up_by_number() {
        let fx = Fixture::new();
        let lane = fx.live_lane_with_pr_url("GH-4", 40);
        let gh = FakeGhCli::new().with_pr_state(40, Ok(PrLifecycle::Merged));

        fx.sweep(&gh);

        assert_eq!(gh.pr_state_calls(), vec![40]);
        assert!(gh.pr_state_for_branch_calls().is_empty());
        assert_eq!(fx.status(lane), RunStatus::Done);
    }

    #[test]
    fn tickets_without_a_live_lane_run_and_other_scopes_cost_no_gh_call() {
        let fx = Fixture::new();
        let done = fx.start(SCOPE, "GH-5", "lane");
        fx.store
            .finish_run(
                done,
                &FinishRun {
                    status: RunStatus::Done,
                    ..FinishRun::default()
                },
            )
            .unwrap();
        fx.start(SCOPE, "GH-6", "review-fix");
        fx.start("github:o/other", "GH-7", "lane");
        let gh = FakeGhCli::new();

        let actions = fx.sweep(&gh);

        assert!(actions.is_empty());
        assert!(gh.pr_state_calls().is_empty());
        assert!(gh.pr_state_for_branch_calls().is_empty());
    }

    #[test]
    fn a_gh_failure_is_reported_and_leaves_the_run_live() {
        let fx = Fixture::new();
        let lane = fx.start(SCOPE, "GH-8", "lane");
        let gh = FakeGhCli::new().with_pr_state_for_branch(
            "me/gh-8",
            Err(GhError::Command {
                command: "gh pr view".to_string(),
                exit_code: Some(1),
                stderr: "no pull requests found".to_string(),
            }),
        );

        let actions = fx.sweep(&gh);

        assert_eq!(fx.status(lane), RunStatus::Running);
        assert!(matches!(
            actions.as_slice(),
            [ClosedLaneAction::CheckFailed { ticket, .. }] if ticket == "GH-8"
        ));
    }

    #[test]
    fn a_ticket_with_a_live_merge_run_is_left_to_tm_merge() {
        // `tm merge` finishes the ticket's runs itself once its cleanup
        // runs; a sweep landing between `gh pr merge` and that cleanup must
        // not finish its rows or kill it.
        for kind in [AUTO_MERGE_KIND, MERGE_CONFLICT_KIND] {
            let fx = Fixture::new();
            let lane = fx.start(SCOPE, "GH-10", "lane");
            let merge = fx.start(SCOPE, "GH-10", kind);
            let gh = FakeGhCli::new().with_pr_state_for_branch("me/gh-10", Ok(PrLifecycle::Merged));

            let actions = fx.sweep(&gh);

            assert!(actions.is_empty(), "{kind}: {actions:?}");
            assert_eq!(fx.status(lane), RunStatus::Running, "{kind}");
            assert_eq!(fx.status(merge), RunStatus::Running, "{kind}");
            assert!(fx.killed.borrow().is_empty(), "{kind}");
            assert!(gh.pr_state_for_branch_calls().is_empty(), "{kind}");
        }
    }

    #[test]
    fn finish_live_runs_finishes_merge_runs_without_signalling_them() {
        // An `auto-merge` row's pid is the `tm merge --auto-merge-run`
        // calling this from `finish_ticket_runs`; signalling it would kill
        // that merge before its cleanup.
        for kind in [AUTO_MERGE_KIND, MERGE_CONFLICT_KIND] {
            let fx = Fixture::new();
            let merge = fx.start(SCOPE, "GH-11", kind);
            let runs = fx.store.runs_for_ticket(Some(SCOPE), "GH-11").unwrap();
            let kill = |pid: u32| fx.killed.borrow_mut().push(pid);
            let stopper = AgentStopper {
                tmux: &fx.tmux,
                kill_pid: &kill,
                pid_alive: &|_| true,
            };

            let finished = finish_live_runs(
                &fx.store,
                &stopper,
                "tm-o-r-gh-11",
                "GH-11",
                runs,
                RunStatus::Done,
                &mut Vec::new(),
            )
            .unwrap();

            assert_eq!(finished, vec![merge], "{kind}");
            assert_eq!(fx.status(merge), RunStatus::Done, "{kind}");
            assert!(fx.killed.borrow().is_empty(), "{kind}");
        }
    }

    #[test]
    fn inside_the_tickets_session_the_agent_is_left_running_with_a_warning() {
        let mut fx = Fixture::new();
        fx.tmux = FakeTmuxOps::new().with_current_session_name(Ok(Some("tm-o-r-gh-9".to_string())));
        let lane = fx.start(SCOPE, "GH-9", "lane");
        let gh = FakeGhCli::new().with_pr_state_for_branch("me/gh-9", Ok(PrLifecycle::Merged));

        let actions = fx.sweep(&gh);

        assert_eq!(fx.status(lane), RunStatus::Done);
        assert!(fx.killed.borrow().is_empty());
        let [ClosedLaneAction::Finished { warnings, .. }] = actions.as_slice() else {
            panic!("{actions:?}");
        };
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("tm-o-r-gh-9"), "{warnings:?}");
    }
}
