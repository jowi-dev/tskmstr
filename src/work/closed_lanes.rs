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

use crate::runs::{FinishRun, Run, RunStatus, RunStore};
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

/// Finishes each live run in `runs` (all of ticket `key`'s) as `status`,
/// then stops the agent of each one that was `running` with a live pid.
/// Returns the ids of the runs it finished.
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
        if run.status != RunStatus::Running {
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
