//! `gh` CLI wrapper for looking up, creating, and editing GitHub pull
//! requests.
//!
//! [`GhCli`] is the trait callers depend on; [`ShellGhCli`] is the
//! `gh`/`git`-shelling-out implementation used in production. [`FakeGhCli`]
//! is a test double for use by tests that don't want to shell out.
//!
//! `pr_create` and `pr_edit` shell out and then re-interpret exit
//! code/stderr through small pure helpers, the same pattern used by
//! `pr_view` and `current_branch`, so the interesting logic is unit
//! testable without a real `gh` binary. There is no automated end-to-end
//! test of [`ShellGhCli`] itself: `gh` requires a real GitHub repository and
//! an open pull request to exercise meaningfully, so that coverage is
//! deliberately left to manual/E2E verification rather than an `#[ignore]`d
//! test here.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;

use super::bot_findings::{FindingDetail, PrReview, ReviewThread};
use super::pr::PrInfo;
use super::review_threads::{
    ADD_THREAD_REPLY_MUTATION, PrReviewThreads, RESOLVE_THREAD_MUTATION, REVIEW_THREADS_FULL_QUERY,
    parse_review_threads_full,
};

/// Errors that can occur while shelling out to `gh` or `git`.
#[derive(Debug, Clone, Error)]
pub enum GhError {
    /// The `gh` or `git` binary could not be spawned.
    #[error("failed to run `{command}`: {message}")]
    Spawn {
        /// The command that could not be spawned, e.g. `gh pr view`.
        command: String,
        /// The underlying spawn error message.
        message: String,
    },

    /// The command ran but exited with a failure not otherwise categorized.
    #[error("`{command}` failed (exit {exit_code:?}): {stderr}")]
    Command {
        /// The command that failed, e.g. `gh pr view`.
        command: String,
        /// The process exit code, if the process was not terminated by a signal.
        exit_code: Option<i32>,
        /// Captured stderr.
        stderr: String,
    },

    /// The command succeeded but its output could not be parsed.
    #[error("failed to parse `{command}` output: {message}")]
    Parse {
        /// The command whose output failed to parse.
        command: String,
        /// The underlying parse error message.
        message: String,
    },

    /// The command did not finish within its bounded wait and was killed.
    ///
    /// Only ever produced by the bounded methods, [`GhCli::pr_list_bounded`]
    /// and [`GhCli::pr_merge`] (see their doc comments for why those are the
    /// methods on this trait with a bound at all) -- every other method here
    /// shells out with an ordinary unbounded `.output()` call, matching
    /// `tm`'s existing "a CLI command taking longer than usual is annoying
    /// but not board-freezing" tolerance.
    #[error("`{command}` did not finish within {seconds}s and was killed")]
    Timeout {
        /// The command that timed out, e.g. `gh pr list`.
        command: String,
        /// The bound that was exceeded, in seconds.
        seconds: u64,
    },
}

impl GhError {
    /// Whether this is a **permanent** failure — a bug in how *tm* itself
    /// calls `gh` (an invalid `--json` field, an unknown flag, an unknown
    /// subcommand) — as opposed to a **transient** environmental condition
    /// (network error, rate limit, a `5xx`, expired auth, `gh` missing, a
    /// timeout).
    ///
    /// This distinction exists because of a real incident: an earlier
    /// version of this code requested an invalid `--json` field
    /// (`"merged"`, see [`PrLifecycle`]'s doc comment) and every call failed
    /// identically, forever, with `Unknown JSON field: "merged"` on stderr —
    /// a permanent, code-level defect. But callers that catch a `gh` error
    /// and fall back rather than fail (e.g.
    /// [`crate::work::run::resolve_blocker_stacking`], designed to tolerate
    /// a *transient* network hiccup) had no way to tell that failure apart
    /// from an ordinary blip, so the permanent bug was silently swallowed as
    /// a "warning" that went nowhere visible — six autonomous lane runs were
    /// dispatched against the wrong (unstacked) base as a result, each
    /// burning real cost. `is_permanent` is what lets those call sites
    /// refuse to pretend a permanent failure is a transient one.
    ///
    /// Detection is narrow and stderr-driven, matching only wording `gh`
    /// itself uses to say "you asked me something nonsensical" — see
    /// [`is_permanent_stderr`]. It only ever inspects [`GhError::Command`];
    /// [`GhError::Spawn`] (couldn't even launch `gh` — e.g. not installed,
    /// which is an environment problem) and [`GhError::Parse`] (`gh`
    /// succeeded but its output didn't parse — ambiguous, could be either)
    /// always classify as transient.
    ///
    /// Deliberately biased toward **transient by default**: every case not
    /// explicitly matched — including every `Command` error whose stderr
    /// doesn't hit one of the known markers — is transient. A misclassified
    /// transient error only costs an unnecessary warn-and-fallback; a
    /// misclassified permanent error would wrongly hard-fail a run over an
    /// ordinary network blip, which is the failure mode this default avoids.
    pub fn is_permanent(&self) -> bool {
        match self {
            GhError::Command { stderr, .. } => is_permanent_stderr(stderr),
            GhError::Spawn { .. } | GhError::Parse { .. } | GhError::Timeout { .. } => false,
        }
    }

    /// Whether this is a `gh pr merge` rejection because the PR's head is
    /// behind its base (GitHub issue #109): branch protection's "require
    /// branches to be up to date", or the base moving between `gh`'s
    /// mergeability check and the merge itself. Unlike every other merge
    /// failure, a rebase onto the current base fixes it, which is what
    /// [`crate::work::merge`] does before retrying once.
    ///
    /// Narrow and stderr-driven like [`GhError::is_permanent`]: only
    /// [`GhError::Command`] is inspected, and only `gh`'s own `BEHIND`
    /// wording or GitHub's out-of-date/base-modified GraphQL rejections
    /// match. Anything else stays an ordinary failure.
    pub fn is_out_of_date_base(&self) -> bool {
        match self {
            GhError::Command { stderr, .. } => {
                let lower = stderr.to_lowercase();
                lower.contains("head branch is not up to date with the base branch")
                    || lower.contains("head branch is out of date")
                    || lower.contains("base branch was modified")
            }
            GhError::Spawn { .. } | GhError::Parse { .. } | GhError::Timeout { .. } => false,
        }
    }
}

/// Narrow, case-insensitive check for the specific wording `gh` uses when
/// *tm* itself called it wrong, rather than when the environment
/// misbehaved:
///
/// - `Unknown JSON field: "..."` — an invalid `--json` field name (the
///   incident this whole distinction exists for).
/// - `unknown flag: ...` / `unknown shorthand flag: ...` — a flag `gh`'s
///   version doesn't recognize.
/// - `unknown command "..." for "..."` — a subcommand `gh` doesn't
///   recognize.
///
/// Kept intentionally narrow (see [`GhError::is_permanent`]'s doc comment
/// for why): anything not matching one of these falls through to transient,
/// which is the safe default.
fn is_permanent_stderr(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("unknown json field")
        || lower.contains("unknown flag")
        || lower.contains("unknown shorthand flag")
        || lower.contains("unknown command")
}

/// A short, appendable clause flagging a permanent [`GhError`] loudly in a
/// warning line, empty for a transient one.
///
/// For every best-effort "catch a `gh` error and degrade to a fallback"
/// call site that isn't important enough to hard-fail on (unlike
/// [`crate::work::run::resolve_blocker_stacking`] or
/// [`crate::work::review_watch::run_poll_loop`], which do), this is the
/// minimum fix for the other half of the incident this whole
/// permanent/transient distinction exists for: a warning that reads exactly
/// the same for "the network hiccuped" and "tm has had a code-level bug for
/// months" is not "surfaced prominently" — see
/// [`GhError::is_permanent`]'s doc comment. Appending this clause is enough
/// to tell a reader "this isn't going to fix itself; someone should file an
/// issue" without changing what the call site does (still prints a warning
/// and continues on the happy path — these are advisory annotations on an
/// otherwise-successful command, not an autonomous run's only chance to
/// notice the failure, so a hard fail here would be disproportionate).
pub fn permanence_note(err: &GhError) -> &'static str {
    if err.is_permanent() {
        " (this looks like a bug in tm itself, not a network/gh issue — it will not resolve on retry)"
    } else {
        ""
    }
}

/// How often [`spawn_with_timeout`]'s poll loop checks whether the child has
/// exited. Small enough that the loop's own overhead never meaningfully
/// stretches the timeout bound it's enforcing, large enough not to spin the
/// CPU while waiting on a slow `gh` call.
const POLL_STEP: Duration = Duration::from_millis(25);

/// Run `command` to completion, but kill it and return
/// `Err(GhError::Timeout)` if it hasn't exited within `timeout`.
///
/// `label` is a human-readable name for the command (e.g. `"gh pr list"`),
/// used only in the error variants' messages -- `command` itself isn't
/// `Debug`, so it can't be interpolated directly.
///
/// stdout/stderr are drained on background threads *while* the poll loop
/// runs, not read afterward: `gh pr list` on a repository with many open PRs
/// can produce enough JSON to fill a pipe's OS buffer, and reading it only
/// after the child exits (the way [`std::process::Command::output`] would
/// look if reimplemented naively here) would deadlock a child that's blocked
/// writing to a full pipe while this function is blocked waiting for it to
/// exit. This mirrors what `Command::output`/`wait_with_output` already do
/// internally; the only reason this function exists instead of calling
/// `wait_with_output` on a spawned child is that `wait_with_output` has no
/// bound and can't be interrupted once called.
///
/// Used only by [`GhCli::pr_list_bounded`] and [`GhCli::pr_merge`], but
/// kept generic over `Command`
/// (rather than hardcoded to build the `gh pr list` invocation itself) so it
/// can be unit-tested directly against ordinary subprocesses (`sleep`,
/// `echo`) without needing a real `gh` binary or network -- see this
/// module's tests.
fn spawn_with_timeout(
    mut command: Command,
    label: &str,
    timeout: Duration,
) -> Result<std::process::Output, GhError> {
    use std::io::Read;
    use std::process::Stdio;

    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|err| GhError::Spawn {
        command: label.to_string(),
        message: err.to_string(),
    })?;

    let mut stdout_pipe = child.stdout.take().expect("stdout was piped above");
    let mut stderr_pipe = child.stderr.take().expect("stderr was piped above");
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|err| GhError::Spawn {
            command: label.to_string(),
            message: err.to_string(),
        })? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(GhError::Timeout {
                command: label.to_string(),
                seconds: timeout.as_secs(),
            });
        }
        std::thread::sleep(POLL_STEP);
    };

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// The lifecycle state of a pull request, as reported by `gh pr view --json
/// state`.
///
/// `gh`'s `state` field reports `OPEN`, `CLOSED`, or `MERGED` directly (there
/// is no separate `merged` boolean field on `gh pr view`/`gh pr list` — an
/// earlier version of this code requested one and every call failed with
/// `Unknown JSON field: "merged"`), so `state` alone is sufficient to tell
/// "closed because merged" apart from "closed unmerged".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrLifecycle {
    /// The pull request is open.
    Open,
    /// The pull request was merged.
    Merged,
    /// The pull request was closed without merging.
    Closed,
}

/// Request body for creating a pull request via `gh pr create`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrCreateRequest {
    /// Pull request title.
    pub title: String,
    /// Pull request body (description).
    pub body: String,
    /// Base branch to open the PR against, if not the repository default.
    pub base: Option<String>,
}

/// A pull request associated with a commit, as reported by
/// [`GhCli::commit_pulls`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPull {
    /// Pull request number.
    pub number: u64,
    /// Pull request title.
    pub title: String,
    /// Pull request body (description); empty when the PR has none.
    pub body: String,
}

/// Request body for editing a pull request via `gh pr edit`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrEditRequest {
    /// New title, if it should change.
    pub title: Option<String>,
    /// New body, if it should change.
    pub body: Option<String>,
}

/// Behavior tskmstr needs from the `gh` CLI (and `git`, for branch lookup).
pub trait GhCli {
    /// Look up the pull request open for the current branch
    /// (`gh pr view --json ...`).
    ///
    /// Returns `Ok(None)` when there is no pull request for the current
    /// branch, rather than treating that as an error.
    fn pr_view(&self) -> Result<Option<PrInfo>, GhError>;

    /// Create a pull request (`gh pr create`).
    fn pr_create(&self, req: &PrCreateRequest) -> Result<PrInfo, GhError>;

    /// Edit an existing pull request (`gh pr edit`).
    fn pr_edit(&self, number: u64, req: &PrEditRequest) -> Result<(), GhError>;

    /// Change pull request `number`'s base branch to `base` (`gh pr edit
    /// <number> --base <base>`), run from the repo root `dir` like
    /// [`GhCli::pr_list`].
    ///
    /// `tm merge` uses it to move a stacked PR off a parent branch whose PR
    /// already merged (GitHub issue #273). GitHub never moves the base on
    /// its own while the parent's branch still exists.
    fn pr_edit_base(&self, dir: &Path, number: u64, base: &str) -> Result<(), GhError>;

    /// Post a comment to a pull request (`gh pr comment <number> --body
    /// <text>`).
    ///
    /// `body` is plain (GitHub-flavored) Markdown, unlike
    /// [`crate::jira::client::JiraClient::add_comment`]'s ADF body — GitHub
    /// comments are Markdown natively, so no conversion happens on this path.
    fn pr_comment(&self, number: u64, body: &str) -> Result<(), GhError>;

    /// The name of the currently checked out branch (`git branch --show-current`).
    fn current_branch(&self) -> Result<String, GhError>;

    /// List the review threads on pull request `number`, including each
    /// thread's resolution state and first-comment author.
    ///
    /// Thread resolution state is only exposed via GitHub's GraphQL API, not
    /// the REST endpoints `gh` otherwise wraps, so this shells out to
    /// `gh api graphql`. Only the first 100 review threads are fetched;
    /// pagination is not followed. This mirrors the single-page limitation
    /// documented on [`crate::jira::client::JiraClient::search`] and is
    /// sufficient for tskmstr's current use (bot review findings rarely
    /// exceed one page of threads).
    ///
    /// `dir` is an explicit repo root, shelled out against via
    /// `.current_dir(dir)`, for the same reason documented on
    /// [`GhCli::pr_list_all`]: callers (`tm pr status`, `tm ready`, and `tm pr
    /// watch`'s poll loop) don't all run with the target repo as the ambient
    /// cwd, and this method's own `gh repo view` owner/repo resolution would
    /// silently resolve the wrong repository (or fail outright) otherwise.
    fn pr_review_threads(&self, dir: &Path, number: u64) -> Result<Vec<ReviewThread>, GhError>;

    /// List the review submissions on pull request `number`, one entry per
    /// review regardless of how many comments (if any) it left.
    ///
    /// Unlike [`GhCli::pr_review_threads`] (GraphQL-only, unsuffixed bot
    /// logins), this shells out to `gh api
    /// repos/{owner}/{repo}/pulls/{number}/reviews` (REST), which reports bot
    /// logins *with* the `[bot]` suffix. This is the only way to see that a
    /// bot has run at all: a bot that finds nothing posts a review with zero
    /// comments, leaving no trace in review-thread data.
    ///
    /// `dir` is an explicit repo root, same rationale as
    /// [`GhCli::pr_review_threads`]'s doc comment — this method's `tm pr
    /// watch` poll-loop caller runs detached, not necessarily inside the
    /// target repo.
    fn pr_reviews(&self, dir: &Path, number: u64) -> Result<Vec<PrReview>, GhError>;

    /// The lifecycle state of pull request `number` (`gh pr view <number>
    /// --json state`).
    ///
    /// `dir` is an explicit repo root, same rationale as
    /// [`GhCli::pr_review_threads`]'s doc comment.
    fn pr_state(&self, dir: &Path, number: u64) -> Result<PrLifecycle, GhError>;

    /// The lifecycle state of the pull request whose head is `branch`
    /// (`gh pr view <branch> --json state`), whatever its state: unlike
    /// [`GhCli::pr_url_for_branch`], a merged or closed PR is found too. The
    /// closed-PR sweep ([`crate::work::closed_lanes::sweep`]) uses it for a
    /// live lane run that recorded its branch but no PR URL, since `tm pr
    /// create` does not write the URL onto an interactive run. A branch
    /// with no PR is a [`GhError::Command`].
    ///
    /// `dir` is an explicit repo root, same rationale as
    /// [`GhCli::pr_review_threads`]'s doc comment.
    fn pr_state_for_branch(&self, dir: &Path, branch: &str) -> Result<PrLifecycle, GhError>;

    /// The lifecycle, head commit, and per-check results of pull request
    /// `number` (`gh pr view <number> --json
    /// state,headRefOid,statusCheckRollup`).
    ///
    /// `dir` is an explicit repo root, same rationale as
    /// [`GhCli::pr_review_threads`]'s doc comment.
    fn pr_checks(&self, dir: &Path, number: u64) -> Result<PrChecks, GhError>;

    /// The commit `git_ref` (a branch name such as a PR's base) points at on
    /// GitHub, with its check results (`gh api graphql` over
    /// [`COMMIT_CHECKS_QUERY`]). `dir` picks the repository: `gh` fills the
    /// `{owner}`/`{repo}` placeholders from it, same rationale as
    /// [`GhCli::pr_review_threads`]'s doc comment.
    fn commit_checks(&self, dir: &Path, git_ref: &str) -> Result<CommitChecks, GhError>;

    /// The logs of the failed steps of GitHub Actions run `run_id` (`gh run
    /// view <run_id> --log-failed`), returned as `gh` prints them.
    ///
    /// `run_id` comes from [`CheckResult::run_id`]. `dir` is an explicit
    /// repo root, same rationale as [`GhCli::pr_review_threads`]'s doc
    /// comment.
    fn run_failed_log(&self, dir: &Path, run_id: u64) -> Result<String, GhError>;

    /// The logs of the failed steps of one GitHub Actions job `job_id`
    /// (`gh run view --job <job_id> --log-failed`), returned as `gh` prints
    /// them. Unlike [`GhCli::run_failed_log`], this leaves out the other
    /// failed jobs of the same run.
    ///
    /// `job_id` comes from [`CheckResult::job_id`]. `dir` is an explicit
    /// repo root, same rationale as [`GhCli::pr_review_threads`]'s doc
    /// comment.
    fn job_failed_log(&self, dir: &Path, job_id: u64) -> Result<String, GhError>;

    /// The pull requests associated with commit `sha` (`gh api
    /// repos/{owner}/{repo}/commits/{sha}/pulls`): for a commit on the base
    /// branch, the PR that merged it.
    ///
    /// `dir` is an explicit repo root, same rationale as
    /// [`GhCli::pr_review_threads`]'s doc comment.
    fn commit_pulls(&self, dir: &Path, sha: &str) -> Result<Vec<CommitPull>, GhError>;

    /// List the review threads on pull request `number`, same as
    /// [`GhCli::pr_review_threads`] but with each thread's first comment's
    /// full body/path/line/URL, for handing bot findings to a cleanup
    /// session prompt. A separate GraphQL query from
    /// [`GhCli::pr_review_threads`]'s: that counting path never needed
    /// comment bodies/locations, so this doesn't touch it.
    ///
    /// `dir` is an explicit repo root, same rationale as
    /// [`GhCli::pr_review_threads`]'s doc comment.
    fn pr_bot_finding_details(
        &self,
        dir: &Path,
        number: u64,
    ) -> Result<Vec<FindingDetail>, GhError>;

    /// Every review thread on pull request `number` with all of its
    /// comments, ids and anchors, plus the PR's author, for importing a
    /// GitHub review into the vdiff comment store (GitHub issue #120). See
    /// [`super::review_threads`] for why this is its own query.
    ///
    /// `dir` is an explicit repo root, same rationale as
    /// [`GhCli::pr_review_threads`]'s doc comment.
    fn pr_review_threads_full(&self, dir: &Path, number: u64) -> Result<PrReviewThreads, GhError>;

    /// Reply `body` on review thread `thread_id` (a GraphQL node id), then
    /// resolve it. Two `gh api graphql` mutations, in that order, so a
    /// failed resolve still leaves the reply explaining what happened.
    ///
    /// `dir` is an explicit repo root, same rationale as
    /// [`GhCli::pr_review_threads`]'s doc comment.
    fn reply_and_resolve_thread(
        &self,
        dir: &Path,
        thread_id: &str,
        body: &str,
    ) -> Result<(), GhError>;

    /// List open pull requests in the repository rooted at `dir`, fetching
    /// the same fields as [`GhCli::pr_view`] (`gh pr list --state open
    /// --limit 200 --json number,url,title,body,headRefName,baseRefName`) so one
    /// [`PrInfo`] parser serves both and callers like
    /// [`super::pr::find_pr_for_ticket`] have the title/body/branch data they
    /// need to resolve a ticket key without a second lookup.
    ///
    /// `dir` is an explicit repo root, shelled out against via
    /// `.current_dir(dir)`, same rationale as [`GhCli::pr_list_all`]'s doc
    /// comment: `tm pr watch`'s ticket-to-PR resolution is the original
    /// motivating case — the board and the detached `--foreground` child both
    /// run with an ambient cwd that is not reliably the ticket's repo. `tm
    /// ready` and `tm pr status` pass their own process cwd, unaffected in
    /// the normal case of running `tm` from inside the repo. `--limit 200`
    /// (rather than `gh`'s default of 30) so a repo with more than 30 open
    /// PRs doesn't silently hide the one being searched for.
    fn pr_list(&self, dir: &Path) -> Result<Vec<PrInfo>, GhError>;

    /// Same as [`GhCli::pr_list`], but bounded by `timeout`: if the `gh`
    /// child process hasn't finished within it, it is killed and
    /// `Err(GhError::Timeout)` is returned instead of blocking forever.
    ///
    /// Exists for exactly one caller: `crate::tui::event::resolve_pr_for_ticket`,
    /// the board's `o`-key PR lookup. That call runs synchronously inside the
    /// terminal event loop with no way to cancel a hung child -- a dead
    /// network or expired `gh` auth would otherwise freeze the whole board
    /// indefinitely (no redraw, no key input, not even quit). Every other
    /// caller of PR data (`tm pr watch`, `tm pr status`, `tm ready`) keeps
    /// calling the unbounded [`GhCli::pr_list`] unchanged: those are batch CLI
    /// commands where a slow `gh` call is merely annoying, not a frozen UI, so
    /// there is no reason to newly bound them.
    fn pr_list_bounded(&self, dir: &Path, timeout: Duration) -> Result<Vec<PrInfo>, GhError>;

    /// List open pull requests in the repository rooted at `dir` with their
    /// review decision, merge state, and checks folded into one verdict
    /// (`gh pr list --state open --limit 200 --json` with
    /// [`PR_REVIEW_STATE_JSON_FIELDS`]): one batched call per repo, for the
    /// cross-project overview's background poller (ADR-0009 decision 3).
    ///
    /// Bounded by `timeout` like [`GhCli::pr_list_bounded`]: the poller runs
    /// off the render thread, but a hung `gh` would otherwise stall every
    /// later refresh of every repo behind it.
    fn pr_list_review_state(
        &self,
        dir: &Path,
        timeout: Duration,
    ) -> Result<Vec<PrReviewState>, GhError>;

    /// The login of the currently authenticated `gh` user
    /// (`gh api user -q .login`), used by `tm work run`'s branch-owner
    /// resolution (see `crate::work::run`).
    ///
    /// Returns `Ok(None)` when `gh` isn't authenticated, isn't installed, or
    /// otherwise fails to resolve a login — this is a "best effort" lookup
    /// with fallbacks above it in the branch-owner chain, not a hard
    /// dependency, so a failure here is not an error condition.
    fn current_user_login(&self) -> Result<Option<String>, GhError>;

    /// The URL of the open pull request for `branch`, if any (`gh pr list
    /// --head <branch> --json url -q '.[0].url'`), used by `tm work run`'s
    /// post-run PR-URL resolution (see `crate::work::run::run_agent_and_finish`).
    ///
    /// Returns `Ok(None)` when there is no open pull request for `branch`,
    /// `gh` isn't installed, or the lookup otherwise fails — a missing PR is
    /// normal (most runs don't open one), not an error condition, mirroring
    /// `work.ml`'s tolerant `gh pr list ... 2>>'log'` call.
    fn pr_url_for_branch(&self, branch: &str) -> Result<Option<String>, GhError>;

    /// List every pull request in the current repository, open *or* merged
    /// (`gh pr list --state all --limit 1000 --json
    /// number,headRefName,headRefOid,state,updatedAt`). The limit lifts
    /// `gh`'s default of the 30 most recent PRs.
    ///
    /// Used by `tm work run`'s blocked-ticket branch-off logic (see
    /// [`crate::work::run::resolve_blocker_stacking`]) to find and classify
    /// the PR (if any) for a blocking ticket's lane branch. Unlike
    /// [`GhCli::pr_list`] (open-only, used elsewhere for ticket-branch
    /// discovery), this must include merged PRs too — a blocker's PR being
    /// merged is exactly the "already in staging, nothing to stack on"
    /// outcome that logic needs to distinguish from "still open, unmerged".
    /// No head-branch filter is applied server-side (`gh pr list` has none
    /// for "starts with"); callers filter the returned list themselves.
    ///
    /// Unlike this trait's other methods (all of which shell out with the
    /// tm process's ambient cwd, since they're only ever called from `tm`
    /// subcommands already running inside the target repo), `dir` is an
    /// explicit repo root: `tm work run` resolves blockers for
    /// `lane_config.repo`, which is generally *not* the invoking process's
    /// cwd (e.g. running a lane from another directory, or from the board).
    /// Shelling out with the ambient cwd would silently list PRs for the
    /// wrong repository — or fail outright with "not a git repository" —
    /// corrupting blocker resolution without any obviously-related error.
    fn pr_list_all(&self, dir: &Path) -> Result<Vec<PrSummary>, GhError>;

    /// List pull requests already merged into `base` in the repository
    /// rooted at `dir` (`gh pr list --state merged --base <base> --limit 200
    /// --json number,url,title,body,headRefName,baseRefName`), with the same
    /// [`PrInfo`] fields as [`GhCli::pr_list`] so callers can resolve each
    /// one's ticket key.
    ///
    /// Used by `tm merge` to find stacked PRs merged into the branch it just
    /// merged (GitHub issue #94): GitHub only honours a closing keyword on a
    /// PR into the default branch, so those PRs' tickets are otherwise never
    /// moved. `dir` is an explicit repo root, same rationale as
    /// [`GhCli::pr_list_all`]'s doc comment.
    fn pr_list_merged_into(&self, dir: &Path, base: &str) -> Result<Vec<PrInfo>, GhError>;

    /// Merge open pull request `number` (`gh pr merge <number>
    /// --merge|--squash|--rebase`), run from `dir` like [`GhCli::pr_list`].
    ///
    /// Uses the repository's default merge method: `gh pr merge` refuses to
    /// run non-interactively without an explicit strategy flag, so the
    /// method is first derived from the repo's own allowed-method settings
    /// (`gh repo view --json`, see [`REPO_MERGE_SETTINGS_JSON_FIELDS`]),
    /// picking the first enabled of merge commit, squash, rebase -- the
    /// order GitHub's own merge button uses. A per-repo strategy override
    /// is deliberately out of scope (GitHub issue #32's NOTES).
    ///
    /// Each of the two underlying `gh` calls is bounded by `timeout`, for
    /// the same board-freezing reason as [`GhCli::pr_list_bounded`]: the
    /// board's merge key blocks the event loop while this runs.
    fn pr_merge(&self, dir: &Path, number: u64, timeout: Duration) -> Result<(), GhError>;

    /// The merge method [`GhCli::pr_merge`] would use for the repository
    /// containing `dir`, read the same way (`gh repo view --json`), or
    /// `None` when the repository allows none. `tm merge`'s `squash`
    /// strategy reads it to warn when the repo merges with a merge commit
    /// (GitHub issue #244). Bounded by `timeout` like `pr_merge`.
    fn repo_merge_method(
        &self,
        dir: &Path,
        timeout: Duration,
    ) -> Result<Option<RepoMergeMethod>, GhError>;

    // --- Issue operations (phase 4 of the GitHub-Issues-as-a-backend work,
    // docs/plans/github-issues-backend.md) ---
    //
    // Every method below takes `repo: &str`, an `"owner/name"` slug, rather
    // than a `dir: &Path` the way the `pr_*` methods above do. That's a
    // deliberate departure: the `pr_*` methods resolve their target
    // repository from a git checkout (`dir`'s remote, via `gh repo view`),
    // because a PR only exists relative to a branch that's actually checked
    // out somewhere. `GithubProvider` (phase 5/6) has no such checkout to
    // anchor on — it's driven entirely by `[backend].repo` from config
    // (`docs/plans/github-issues-backend.md`'s "Carry-forward decisions"),
    // and the board or a lane run may target that repo without it being the
    // invoking process's cwd, or checked out locally at all. Passing the
    // slug straight through as `-R owner/name` sidesteps needing a checkout
    // for every issue read/write, which `dir`-based `gh repo view`
    // resolution would otherwise require.

    /// Look up issue `number` in `repo` (`gh issue view <number> -R <repo>
    /// --json ...`).
    fn issue_view(&self, repo: &str, number: u64) -> Result<IssueInfo, GhError>;

    /// List issues in `repo` matching `filter` (`gh issue list -R <repo>
    /// --state ... --json ...`).
    ///
    /// `filter.limit` is always passed explicitly as `--limit`: `gh issue
    /// list`, like `gh pr list`, defaults to 30, which would silently hide
    /// issues in a busy repo.
    fn issue_list(&self, repo: &str, filter: &IssueListFilter) -> Result<Vec<IssueInfo>, GhError>;

    /// Create an issue in `repo` (`gh issue create -R <repo> --title ...
    /// --body ...`).
    ///
    /// `gh issue create` prints only the created issue's URL on success (no
    /// `--json` support, same as `gh pr create`); the returned [`IssueInfo`]
    /// is fetched with a follow-up [`GhCli::issue_view`] call, the same
    /// two-step pattern [`GhCli::pr_create`] uses via [`GhCli::pr_view`].
    fn issue_create(&self, repo: &str, req: &IssueCreateRequest) -> Result<IssueInfo, GhError>;

    /// Edit issue `number` in `repo`: label/assignee changes via `gh issue
    /// edit -R <repo> --add-label/--remove-label/--add-assignee/
    /// --remove-assignee`, and, if `req.state` is set, a follow-up `gh issue
    /// close`/`gh issue reopen -R <repo>`.
    ///
    /// These are two separate `gh` subcommands under the hood (`gh issue
    /// edit` has no close/reopen flag), issued in that order when both a
    /// label/assignee change and a state change are requested. This mirrors
    /// the design doc's transition model: "a label swap ... plus, for
    /// Done/Reopen, a close/reopen" is exactly two `gh` calls, not one.
    fn issue_edit(&self, repo: &str, number: u64, req: &IssueEditRequest) -> Result<(), GhError>;

    /// Post a comment to issue `number` in `repo` (`gh issue comment
    /// <number> -R <repo> --body <text>`).
    ///
    /// `body` is plain (GitHub-flavored) Markdown, same as
    /// [`GhCli::pr_comment`] — no ADF conversion happens on this path.
    fn issue_comment(&self, repo: &str, number: u64, body: &str) -> Result<(), GhError>;

    /// Fetch issue `number`'s native GitHub issue dependencies in `repo`:
    /// the issues it's blocked by, and the issues it blocks.
    ///
    /// Like [`GhCli::pr_review_threads`], this data is only exposed via
    /// GraphQL, not the REST endpoints `gh` otherwise wraps, so this shells
    /// out to `gh api graphql`. Only the first 100 issues on each side are
    /// fetched, the same single-page limitation as
    /// [`GhCli::pr_review_threads`].
    fn issue_dependencies(&self, repo: &str, number: u64) -> Result<IssueDependencies, GhError>;

    /// Fetch the `blockedBy` side of [`GhCli::issue_dependencies`] for every
    /// issue in `numbers` in **one** `gh api graphql` call (one aliased
    /// `issue(number:)` field per number, see [`issues_blocked_by_query`]),
    /// keyed by issue number. The board's per-refresh readiness lookup
    /// (GitHub issue #62) uses this so its `gh` call count stays bounded
    /// regardless of how many tickets are listed. An empty `numbers` makes
    /// no call at all. Same 100-per-issue single-page limit as
    /// [`GhCli::issue_dependencies`].
    fn issues_blocked_by(
        &self,
        repo: &str,
        numbers: &[u64],
    ) -> Result<HashMap<u64, Vec<IssueRef>>, GhError>;

    /// Fetch both dependency sides of [`GhCli::issue_dependencies`] (the
    /// issues each one is blocked by, and the issues it blocks) for every
    /// issue in `numbers` in **one** `gh api graphql` call (one aliased
    /// `issue(number:)` field per number, see [`issues_dependencies_query`]),
    /// keyed by issue number. `tm graph` (GitHub issue #154) uses this to
    /// find which epics unlock which without one call per epic. Each
    /// result's [`IssueDependencies::parent`] is always `None`: the parent
    /// is not fetched here (see [`GhCli::issues_parents`]). An empty
    /// `numbers` makes no call at all. Same 100-per-side single-page limit
    /// as [`GhCli::issue_dependencies`].
    fn issues_dependencies(
        &self,
        repo: &str,
        numbers: &[u64],
    ) -> Result<HashMap<u64, IssueDependencies>, GhError>;

    // --- Phase 6 additions (GithubProvider write path,
    // docs/plans/github-issues-backend.md) ---

    /// Record that `blocker_number` blocks `blocked_number` in `repo`, via
    /// GitHub's native issue dependencies GraphQL mutation.
    ///
    /// Two `gh api graphql` round trips: first resolving both issues'
    /// GraphQL node ids (the `addBlockedBy`/`removeBlockedBy` mutations take
    /// opaque node ids, not issue numbers), then running the mutation
    /// itself. Confirmed live against the schema via `gh api graphql`
    /// introspection during phase 6 (the feature GA'd August 2025, after
    /// [`GhCli::issue_dependencies`]'s own query-side introspection in phase
    /// 4) — `addBlockedBy(input: { issueId, blockingIssueId })` is the
    /// mutation, where `issueId` is the *blocked* issue and
    /// `blockingIssueId` is the *blocker*.
    fn create_issue_dependency(
        &self,
        repo: &str,
        blocker_number: u64,
        blocked_number: u64,
    ) -> Result<(), GhError>;

    /// Remove the dependency recorded by [`GhCli::create_issue_dependency`],
    /// via the `removeBlockedBy` mutation (same node-id resolution, same two
    /// round trips).
    fn delete_issue_dependency(
        &self,
        repo: &str,
        blocker_number: u64,
        blocked_number: u64,
    ) -> Result<(), GhError>;

    // --- Sub-issues (GitHub issue #158) ---

    /// Fetch the parent of every issue in `numbers` in **one** `gh api
    /// graphql` call (one aliased `issue(number:)` field per number, see
    /// [`issues_parents_query`]), keyed by issue number; `None` for an
    /// issue with no parent. The batched counterpart of
    /// [`IssueDependencies::parent`], for a whole board at once. An empty
    /// `numbers` makes no call at all.
    fn issues_parents(
        &self,
        repo: &str,
        numbers: &[u64],
    ) -> Result<HashMap<u64, Option<IssueParent>>, GhError>;

    /// Fetch issue `number`'s sub-issues in `repo`, in GitHub's order. A
    /// sub-issue may live in another repository; [`SubIssue::repo`] says
    /// which. Only the first 100 are fetched, the same single-page limit
    /// as [`GhCli::issue_dependencies`].
    fn sub_issues(&self, repo: &str, number: u64) -> Result<Vec<SubIssue>, GhError>;

    /// Make `child_number` a sub-issue of `parent_number`, both in `repo`,
    /// via the `addSubIssue` mutation with `replaceParent: true`: a child
    /// that already has a parent moves to the new one in the same call.
    ///
    /// Two `gh api graphql` round trips, the same as
    /// [`GhCli::create_issue_dependency`]: resolve both node ids, then run
    /// the mutation.
    fn add_sub_issue(
        &self,
        repo: &str,
        parent_number: u64,
        child_number: u64,
    ) -> Result<(), GhError>;

    /// Take `child_number` (in `repo`) out from under `parent`, via the
    /// `removeSubIssue` mutation. `parent` comes from
    /// [`IssueDependencies::parent`] and already carries its node id, so
    /// only the child's needs resolving: two round trips.
    fn remove_sub_issue(
        &self,
        repo: &str,
        child_number: u64,
        parent: &IssueParent,
    ) -> Result<(), GhError>;

    // --- Phase 5 additions (GithubProvider read path,
    // docs/plans/github-issues-backend.md) ---

    /// List the logins eligible to be assigned an issue in `repo` (`gh api
    /// repos/{repo}/assignees`).
    ///
    /// GitHub has no `assignable_users`-style endpoint scoped by anything
    /// narrower than the repo itself, unlike Jira's per-project assignable
    /// users list — [`super::super::ticketing::github_provider::GithubProvider::assignable_users`]
    /// ignores its `project` argument for this reason.
    fn repo_assignees(&self, repo: &str) -> Result<Vec<String>, GhError>;

    /// Idempotently create (or update, if it already exists) a label in
    /// `repo` (`gh label create <name> -R <repo> --color <color>
    /// --description <description> --force`).
    ///
    /// `--force` is what makes this idempotent: `gh label create` without it
    /// fails outright if the label already exists, which would make `tm
    /// backend init-labels` unsafe to re-run.
    fn label_create(
        &self,
        repo: &str,
        name: &str,
        color: &str,
        description: &str,
    ) -> Result<(), GhError>;
}

/// A summary of one pull request — its number, head branch and commit, lifecycle state,
/// and last-updated timestamp — as returned by [`GhCli::pr_list_all`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSummary {
    /// The pull request's number.
    pub number: u64,
    /// The pull request's head branch name.
    pub head_ref_name: String,
    /// The SHA of the pull request's head commit (`gh`'s `headRefOid`).
    /// [`crate::blocker_stacking`] checks it against the lane's base branch
    /// to tell a closed PR whose commits landed anyway (merged locally and
    /// pushed) from an abandoned one.
    pub head_ref_oid: String,
    /// The branch the pull request merges (or merged) into. `tm merge`
    /// follows a merged parent PR's base to find where its stacked child
    /// should land (GitHub issue #273, [`crate::work::stack`]).
    pub base_ref_name: String,
    /// The pull request's lifecycle state.
    pub lifecycle: PrLifecycle,
    /// `gh`'s reported `updatedAt`, an ISO-8601 timestamp. Only used to break
    /// ties when more than one PR matches the same head-branch prefix (see
    /// [`crate::work::run::resolve_blocker_stacking`]'s "most recently
    /// updated" tiebreak) — lexical string comparison is sufficient since
    /// ISO-8601 timestamps sort chronologically as strings.
    pub updated_at: String,
}

/// An open pull request's review and merge state, as returned by
/// [`GhCli::pr_list_review_state`]: the [`PrInfo`] fields (so callers can
/// resolve its ticket key with [`super::pr::find_issue_key`]) plus what the
/// cross-project overview needs to tell "needs review" from "ready to
/// merge" from "conflicted" (ADR-0009 decision 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrReviewState {
    /// The pull request's identifying fields.
    pub pr: PrInfo,
    /// `gh`'s `reviewDecision`.
    pub review_decision: ReviewDecision,
    /// `gh`'s raw `mergeStateStatus` (`CLEAN`, `DIRTY`, `BLOCKED`,
    /// `BEHIND`, `UNSTABLE`, `DRAFT`, `HAS_HOOKS`, or `UNKNOWN`).
    pub merge_state_status: String,
    /// `statusCheckRollup` folded into one verdict.
    pub checks: ChecksState,
}

impl PrReviewState {
    /// Whether the PR has merge conflicts with its base
    /// (`mergeStateStatus == DIRTY`).
    pub fn is_conflicting(&self) -> bool {
        self.merge_state_status == "DIRTY"
    }
}

/// A pull request's `reviewDecision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDecision {
    /// Approved by the required reviewers.
    Approved,
    /// A reviewer requested changes.
    ChangesRequested,
    /// A review is required and hasn't been given.
    ReviewRequired,
    /// No decision: the repo requires no review, or `gh` reported none.
    None,
}

/// A pull request's checks (`statusCheckRollup`), folded into one verdict.
/// Failing wins over pending, which wins over passing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksState {
    /// The PR has no checks.
    None,
    /// Every check finished without failing (skipped and neutral count).
    Passing,
    /// At least one check is still queued or running, and none failed.
    Pending,
    /// At least one check failed, errored, timed out, was cancelled, or
    /// needs action.
    Failing,
}

/// A pull request's lifecycle, head commit, and individual checks, as
/// returned by [`GhCli::pr_checks`].
///
/// Unlike [`PrReviewState::checks`], which folds the rollup into one
/// verdict, this keeps every check separately so a caller can tell which
/// ones failed and fetch their logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrChecks {
    /// The pull request's lifecycle state.
    pub lifecycle: PrLifecycle,
    /// The SHA of the pull request's head commit (`gh`'s `headRefOid`), so
    /// a caller can tell which push the checks ran against.
    pub head_sha: String,
    /// One entry per `statusCheckRollup` entry, in `gh`'s order. Empty when
    /// the PR has no checks.
    pub checks: Vec<CheckResult>,
}

impl PrChecks {
    /// The checks whose verdict is [`ChecksState::Failing`].
    pub fn failing(&self) -> impl Iterator<Item = &CheckResult> {
        self.checks
            .iter()
            .filter(|check| check.state == ChecksState::Failing)
    }
}

/// A commit's check results, as returned by [`GhCli::commit_checks`]: the
/// checks GitHub ran on whatever commit a ref (such as a base branch) points
/// at (GitHub issue #242).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitChecks {
    /// The full SHA of the commit the ref resolved to.
    pub sha: String,
    /// One entry per `statusCheckRollup` context, in GitHub's order. Empty
    /// when the commit has no checks.
    pub checks: Vec<CheckResult>,
}

impl CommitChecks {
    /// The checks whose verdict is [`ChecksState::Failing`].
    pub fn failing(&self) -> impl Iterator<Item = &CheckResult> {
        self.checks
            .iter()
            .filter(|check| check.state == ChecksState::Failing)
    }
}

/// One `statusCheckRollup` entry on a pull request: a GitHub `CheckRun` or a
/// commit `StatusContext`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    /// The check's display name: a `CheckRun`'s `name` or a
    /// `StatusContext`'s `context`.
    pub name: String,
    /// The check's verdict, by the same rules [`PrReviewState::checks`]
    /// folds. Never [`ChecksState::None`].
    pub state: ChecksState,
    /// The GitHub Actions run id from [`CheckResult::details_url`], when the
    /// check is an Actions job (`.../actions/runs/<run_id>[/job/<job_id>]`).
    /// `None` for checks posted by other CI systems. This is what
    /// [`GhCli::run_failed_log`] takes.
    pub run_id: Option<u64>,
    /// The GitHub Actions job id from [`CheckResult::details_url`], when the
    /// link names one (`.../actions/runs/<run_id>/job/<job_id>`). This is
    /// what [`GhCli::job_failed_log`] takes.
    pub job_id: Option<u64>,
    /// The check's link: a `CheckRun`'s `detailsUrl` or a `StatusContext`'s
    /// `targetUrl`.
    pub details_url: Option<String>,
    /// The raw verdict `gh` reported: a `CheckRun`'s `conclusion` or a
    /// `StatusContext`'s `state`, such as `FAILURE` or `CANCELLED`. `None`
    /// while a check run has no conclusion yet.
    pub conclusion: Option<String>,
}

impl CheckResult {
    /// Whether this check failed in a way a code fix can address: its
    /// conclusion is `FAILURE`, `ERROR`, `TIMED_OUT`, or `STARTUP_FAILURE`.
    ///
    /// Narrower than [`ChecksState::Failing`], which also counts `CANCELLED`
    /// and `ACTION_REQUIRED`. A cancelled run or one waiting for approval
    /// is red on the overview, but its log holds no error to fix.
    pub fn failed_for_fix(&self) -> bool {
        self.state == ChecksState::Failing
            && matches!(
                self.conclusion.as_deref(),
                Some("FAILURE" | "ERROR" | "TIMED_OUT" | "STARTUP_FAILURE")
            )
    }
}

/// The open/closed state of a GitHub issue, as reported by `state` in `gh
/// issue view`/`gh issue list --json` output (`"OPEN"` or `"CLOSED"`).
///
/// Unlike [`PrLifecycle`], there is no third `Merged` state — issues only
/// ever open or close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueState {
    /// The issue is open.
    Open,
    /// The issue is closed.
    Closed,
}

/// A GitHub issue, as returned by [`GhCli::issue_view`] or [`GhCli::issue_list`].
///
/// `labels` and `assignees` are flattened to plain name/login strings from
/// `gh`'s richer `{name: ...}`/`{login: ...}` object shape — nothing in `tm`
/// needs a label's color or an assignee's display name, only the label
/// namespace strings (`tm:status/*`) and login used to join against
/// `runs.db`/branch naming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueInfo {
    /// Issue number.
    pub number: u64,
    /// Web URL of the issue.
    pub url: String,
    /// Issue title.
    pub title: String,
    /// Issue body (description), plain Markdown.
    pub body: String,
    /// Open/closed state.
    pub state: IssueState,
    /// Label names attached to the issue.
    pub labels: Vec<String>,
    /// Logins of the issue's assignees.
    pub assignees: Vec<String>,
}

/// Which of an issue's open/closed state to request via `gh issue list
/// --state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueListState {
    /// Only open issues.
    Open,
    /// Only closed issues.
    Closed,
    /// Both open and closed issues.
    All,
}

impl IssueListState {
    /// The `--state` value `gh issue list` expects.
    fn as_gh_arg(self) -> &'static str {
        match self {
            IssueListState::Open => "open",
            IssueListState::Closed => "closed",
            IssueListState::All => "all",
        }
    }
}

/// Filter for [`GhCli::issue_list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueListFilter {
    /// Which open/closed state to list.
    pub state: IssueListState,
    /// Restrict to issues carrying all of these labels. Empty means no
    /// label filter.
    pub labels: Vec<String>,
    /// Restrict to issues assigned to this login (`gh issue list
    /// --assignee`). `None` means no assignee filter.
    pub assignee: Option<String>,
    /// `--limit` passed to `gh issue list`. Always set explicitly (see
    /// [`GhCli::issue_list`]'s doc comment on why `gh`'s own default of 30
    /// isn't safe to rely on).
    pub limit: u32,
}

impl Default for IssueListFilter {
    /// Open issues, no label/assignee filter, `--limit 200` — the same
    /// bound [`GhCli::pr_list`] uses for the equivalent PR listing.
    fn default() -> Self {
        Self {
            state: IssueListState::Open,
            labels: Vec::new(),
            assignee: None,
            limit: 200,
        }
    }
}

/// Request body for creating an issue via [`GhCli::issue_create`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IssueCreateRequest {
    /// Issue title.
    pub title: String,
    /// Issue body (description), plain Markdown.
    pub body: String,
    /// Labels to attach at creation time.
    pub labels: Vec<String>,
    /// Logins to assign at creation time.
    pub assignees: Vec<String>,
}

/// A close/reopen state change requested as part of [`IssueEditRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStateChange {
    /// Close the issue (`gh issue close`).
    Close,
    /// Reopen the issue (`gh issue reopen`).
    Reopen,
}

/// Request body for editing an issue via [`GhCli::issue_edit`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IssueEditRequest {
    /// Labels to add.
    pub add_labels: Vec<String>,
    /// Labels to remove.
    pub remove_labels: Vec<String>,
    /// Logins to add as assignees.
    pub add_assignees: Vec<String>,
    /// Logins to remove as assignees.
    pub remove_assignees: Vec<String>,
    /// Close or reopen the issue, if it should change.
    pub state: Option<IssueStateChange>,
    /// Replace the issue body, if it should change (`gh issue edit --body`).
    /// Added in phase 6 (`docs/plans/github-issues-backend.md`) for
    /// [`super::super::ticketing::github_provider::GithubProvider::update_description`] —
    /// phase 4 only wired the label/assignee/state flags, since nothing
    /// needed to replace a body until the write path existed.
    pub body: Option<String>,
}

/// A minimal reference to another issue, as returned inside
/// [`IssueDependencies`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueRef {
    /// The referenced issue's number.
    pub number: u64,
    /// The referenced issue's title.
    pub title: String,
    /// The referenced issue's open/closed state.
    pub state: IssueState,
    /// Web URL of the referenced issue.
    pub url: String,
}

/// The result of [`GhCli::issue_dependencies`]: the issues an issue is
/// blocked by, and the issues it blocks, via GitHub's native issue
/// dependencies feature, plus its sub-issue parent.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IssueDependencies {
    /// Issues blocking this one.
    pub blocked_by: Vec<IssueRef>,
    /// Issues this one blocks.
    pub blocking: Vec<IssueRef>,
    /// The issue this one is a sub-issue of, if any. Fetched by the same
    /// query as the dependencies so reading an issue's parent costs no
    /// extra call.
    pub parent: Option<IssueParent>,
}

/// The parent of a sub-issue, as returned by [`GhCli::issue_dependencies`]
/// and [`GhCli::issues_parents`]. The parent may live in another
/// repository, so it carries its own `repo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueParent {
    /// The parent's GraphQL node id, which [`GhCli::remove_sub_issue`]
    /// needs and would otherwise have to look up again.
    pub node_id: String,
    /// The parent's `"owner/name"` repo slug.
    pub repo: String,
    /// The parent's issue number within `repo`.
    pub number: u64,
    /// The parent's title.
    pub title: String,
}

/// One child returned by [`GhCli::sub_issues`]: the issue itself plus the
/// `"owner/name"` repo it lives in, since a sub-issue may live in a
/// different repository from its parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubIssue {
    /// The child's `"owner/name"` repo slug.
    pub repo: String,
    /// The child issue.
    pub info: IssueInfo,
}

/// Fields requested from `gh pr view --json`; shared so the flag and the
/// [`PrInfo`] deserialization stay in lockstep.
const PR_VIEW_JSON_FIELDS: &str = "number,url,title,body,headRefName,baseRefName";

/// Fields requested from `gh pr view <number> --json` in [`GhCli::pr_state`];
/// shared so the flag and [`RawPrState`] deserialization stay in lockstep.
/// Deliberately just `state`, not `state,merged`: `gh pr view` has no
/// `merged` JSON field (see [`PrLifecycle`]'s doc comment), and requesting it
/// makes every call fail with `Unknown JSON field: "merged"`.
const PR_STATE_JSON_FIELDS: &str = "state";

/// The argument list [`GhCli::pr_state`] and [`GhCli::pr_state_for_branch`]
/// pass to `gh`: `selector` is a PR number or a head branch, both of which
/// `gh pr view` accepts.
fn pr_state_args(selector: &str) -> [&str; 5] {
    ["pr", "view", selector, "--json", PR_STATE_JSON_FIELDS]
}

/// Runs `gh pr view <selector> --json state` in `dir`: the shared body of
/// [`GhCli::pr_state`] and [`GhCli::pr_state_for_branch`].
fn view_pr_state(dir: &Path, selector: &str) -> Result<PrLifecycle, GhError> {
    let output = Command::new("gh")
        .args(pr_state_args(selector))
        .current_dir(dir)
        .output()
        .map_err(|err| GhError::Spawn {
            command: "gh pr view".to_string(),
            message: err.to_string(),
        })?;

    interpret_pr_state_output(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

/// Fields requested from `gh pr view <number> --json` in
/// [`GhCli::pr_checks`]; shared so the flag and [`RawPrChecks`]
/// deserialization stay in lockstep.
const PR_CHECKS_JSON_FIELDS: &str = "state,headRefOid,statusCheckRollup";

/// [`GhCli::commit_checks`]'s query: the commit a ref expression resolves
/// to and its check rollup, selecting the same `CheckRun`/`StatusContext`
/// fields `gh pr view --json statusCheckRollup` reports, so [`RawCheck`]
/// reads both.
const COMMIT_CHECKS_QUERY: &str = "query($owner: String!, $name: String!, $ref: String!) {
  repository(owner: $owner, name: $name) {
    object(expression: $ref) {
      ... on Commit {
        oid
        statusCheckRollup {
          contexts(first: 100) {
            nodes {
              __typename
              ... on CheckRun { name status conclusion detailsUrl }
              ... on StatusContext { context state targetUrl }
            }
          }
        }
      }
    }
  }
}";

/// Fields requested from `gh pr list --state all --json` in
/// [`GhCli::pr_list_all`]; shared so the flag and [`RawPrListAllEntry`]
/// deserialization stay in lockstep. Same `merged`-field pitfall as
/// [`PR_STATE_JSON_FIELDS`] applies here.
const PR_LIST_ALL_JSON_FIELDS: &str = "number,headRefName,headRefOid,baseRefName,state,updatedAt";

/// How many PRs [`GhCli::pr_list_all`] asks `gh` for. `gh pr list`
/// returns only the 30 most recent by default, which made every older
/// merged PR look missing to kill-safety and to the sweep's `--merged`
/// mark (GitHub issue #253). `gh` pages through the API for larger limits.
const PR_LIST_ALL_LIMIT: &str = "1000";

/// The argument list [`GhCli::pr_list_all`] passes to `gh`.
fn pr_list_all_args() -> [&'static str; 8] {
    [
        "pr",
        "list",
        "--state",
        "all",
        "--limit",
        PR_LIST_ALL_LIMIT,
        "--json",
        PR_LIST_ALL_JSON_FIELDS,
    ]
}

/// Fields requested from `gh pr list --json` in
/// [`GhCli::pr_list_review_state`]: [`PR_VIEW_JSON_FIELDS`] plus review,
/// merge, and check state. Shared so the flag and [`RawPrReviewState`]
/// deserialization stay in lockstep.
const PR_REVIEW_STATE_JSON_FIELDS: &str = "number,url,title,body,headRefName,baseRefName,\
     reviewDecision,mergeStateStatus,statusCheckRollup";

/// Fields requested from `gh repo view --json` in [`GhCli::pr_merge`] to
/// derive the repository's default merge method; shared so the flag and
/// [`RawRepoMergeSettings`] deserialization stay in lockstep. The same
/// invalid-field pitfall as [`PR_STATE_JSON_FIELDS`] applies: a field `gh
/// repo view` doesn't recognize fails every call, forever.
const REPO_MERGE_SETTINGS_JSON_FIELDS: &str =
    "mergeCommitAllowed,squashMergeAllowed,rebaseMergeAllowed";

/// Which merge methods a repository allows, as reported by `gh repo view
/// --json` (see [`REPO_MERGE_SETTINGS_JSON_FIELDS`]).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRepoMergeSettings {
    merge_commit_allowed: bool,
    squash_merge_allowed: bool,
    rebase_merge_allowed: bool,
}

/// Interpret the result of a `gh repo view --json
/// mergeCommitAllowed,squashMergeAllowed,rebaseMergeAllowed` invocation.
/// Pure over the exit code and captured stdout/stderr for the same
/// testability reasons as [`interpret_pr_view_output`].
fn interpret_repo_merge_settings_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<RawRepoMergeSettings, GhError> {
    interpret_success_or_command_error("gh repo view", exit_code, stderr)?;
    serde_json::from_str(stdout).map_err(|err| GhError::Parse {
        command: "gh repo view".to_string(),
        message: err.to_string(),
    })
}

/// A GitHub pull request merge method, as [`GhCli::pr_merge`] picks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoMergeMethod {
    /// A merge commit (`gh pr merge --merge`).
    MergeCommit,
    /// Squash and merge (`gh pr merge --squash`).
    Squash,
    /// Rebase and merge (`gh pr merge --rebase`).
    Rebase,
}

impl RepoMergeMethod {
    /// The `gh pr merge` flag selecting this method.
    pub fn flag(self) -> &'static str {
        match self {
            RepoMergeMethod::MergeCommit => "--merge",
            RepoMergeMethod::Squash => "--squash",
            RepoMergeMethod::Rebase => "--rebase",
        }
    }
}

/// The first repo-allowed merge method, in the order GitHub's own merge
/// button offers them (merge commit, then squash, then rebase), or `None`
/// when the repository allows none at all (only reachable through
/// API-level settings drift; the web UI refuses to save that state).
fn repo_merge_method(settings: &RawRepoMergeSettings) -> Option<RepoMergeMethod> {
    if settings.merge_commit_allowed {
        Some(RepoMergeMethod::MergeCommit)
    } else if settings.squash_merge_allowed {
        Some(RepoMergeMethod::Squash)
    } else if settings.rebase_merge_allowed {
        Some(RepoMergeMethod::Rebase)
    } else {
        None
    }
}

/// The `gh pr merge` strategy flag for [`repo_merge_method`]'s pick.
fn merge_method_flag(settings: &RawRepoMergeSettings) -> Option<&'static str> {
    repo_merge_method(settings).map(RepoMergeMethod::flag)
}

/// Reads the repository's allowed merge methods (`gh repo view --json`,
/// see [`REPO_MERGE_SETTINGS_JSON_FIELDS`]) from `dir`, bounded by
/// `timeout`.
fn read_repo_merge_settings(
    dir: &Path,
    timeout: Duration,
) -> Result<RawRepoMergeSettings, GhError> {
    let mut command = Command::new("gh");
    command
        .args(["repo", "view", "--json", REPO_MERGE_SETTINGS_JSON_FIELDS])
        .current_dir(dir);
    let output = spawn_with_timeout(command, "gh repo view", timeout)?;
    interpret_repo_merge_settings_output(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

/// The argv [`GhCli::pr_merge`] runs once a strategy flag has been derived:
/// `gh pr merge <number> <method_flag>`.
fn pr_merge_args(number: u64, method_flag: &str) -> Vec<String> {
    vec![
        "pr".to_string(),
        "merge".to_string(),
        number.to_string(),
        method_flag.to_string(),
    ]
}

/// Fields requested from `gh issue view`/`gh issue list --json`; shared so
/// the flag and [`RawIssueView`] deserialization stay in lockstep.
const ISSUE_JSON_FIELDS: &str = "number,url,title,body,state,labels,assignees";

/// GraphQL query fetching an issue's native dependencies: the issues it's
/// blocked by, and the issues it blocks (see [`GhCli::issue_dependencies`]).
///
/// Fetches only the first 100 issues per side, same single-page limitation
/// as [`REVIEW_THREADS_QUERY`].
const ISSUE_DEPENDENCIES_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issue(number: $number) {
      blockedBy(first: 100) {
        nodes { number title state url }
      }
      blocking(first: 100) {
        nodes { number title state url }
      }
      parent { id number title repository { nameWithOwner } }
    }
  }
}";

/// Build [`GhCli::issues_blocked_by`]'s batched query: one `i<number>:
/// issue(number: <number>)` alias per requested issue, each selecting the
/// same `blockedBy` connection [`ISSUE_DEPENDENCIES_QUERY`] does. The
/// numbers are interpolated rather than passed as variables because GraphQL
/// has no way to alias a variable-length list of fields; they are `u64`s,
/// so nothing user-controlled reaches the query text.
fn issues_blocked_by_query(numbers: &[u64]) -> String {
    let fields: String = numbers
        .iter()
        .map(|n| {
            format!(
                "    i{n}: issue(number: {n}) {{ blockedBy(first: 100) {{ nodes {{ number title state url }} }} }}\n"
            )
        })
        .collect();
    format!(
        "query($owner: String!, $name: String!) {{\n  repository(owner: $owner, name: $name) {{\n{fields}  }}\n}}"
    )
}

/// Build [`GhCli::issues_dependencies`]'s batched query, aliased the same
/// way as [`issues_blocked_by_query`] (see it for why the numbers are
/// interpolated), each alias selecting both the `blockedBy` and `blocking`
/// connections [`ISSUE_DEPENDENCIES_QUERY`] does.
fn issues_dependencies_query(numbers: &[u64]) -> String {
    let fields: String = numbers
        .iter()
        .map(|n| {
            format!(
                "    i{n}: issue(number: {n}) {{ blockedBy(first: 100) {{ nodes {{ number title state url }} }} blocking(first: 100) {{ nodes {{ number title state url }} }} }}\n"
            )
        })
        .collect();
    format!(
        "query($owner: String!, $name: String!) {{\n  repository(owner: $owner, name: $name) {{\n{fields}  }}\n}}"
    )
}

/// Build [`GhCli::issues_parents`]'s batched query, aliased the same way as
/// [`issues_blocked_by_query`] (see it for why the numbers are
/// interpolated), each alias selecting the same `parent` fields
/// [`ISSUE_DEPENDENCIES_QUERY`] does.
fn issues_parents_query(numbers: &[u64]) -> String {
    let fields: String = numbers
        .iter()
        .map(|n| {
            format!(
                "    i{n}: issue(number: {n}) {{ parent {{ id number title repository {{ nameWithOwner }} }} }}\n"
            )
        })
        .collect();
    format!(
        "query($owner: String!, $name: String!) {{\n  repository(owner: $owner, name: $name) {{\n{fields}  }}\n}}"
    )
}

/// GraphQL query fetching an issue's sub-issues (see
/// [`GhCli::sub_issues`]), with the same fields [`ISSUE_JSON_FIELDS`]
/// requests from `gh issue view` plus each child's repository.
const SUB_ISSUES_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issue(number: $number) {
      subIssues(first: 100) {
        nodes {
          number url title body state
          labels(first: 100) { nodes { name } }
          assignees(first: 100) { nodes { login } }
          repository { nameWithOwner }
        }
      }
    }
  }
}";

/// GraphQL query resolving one issue's node id by number, for
/// [`GhCli::remove_sub_issue`]'s child.
const ISSUE_NODE_ID_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issue(number: $number) { id }
  }
}";

/// GraphQL mutation making `subIssueId` a sub-issue of `issueId`.
/// `replaceParent: true` moves a child that already has a parent instead
/// of failing. Input shape confirmed live via `gh api graphql`
/// introspection (`AddSubIssueInput`).
const ADD_SUB_ISSUE_MUTATION: &str = "mutation($issueId: ID!, $subIssueId: ID!) {
  addSubIssue(input: {issueId: $issueId, subIssueId: $subIssueId, replaceParent: true}) {
    issue { id }
  }
}";

/// GraphQL mutation taking `subIssueId` out from under `issueId`. Input
/// shape confirmed live the same way (`RemoveSubIssueInput`).
const REMOVE_SUB_ISSUE_MUTATION: &str = "mutation($issueId: ID!, $subIssueId: ID!) {
  removeSubIssue(input: {issueId: $issueId, subIssueId: $subIssueId}) {
    issue { id }
  }
}";

/// GraphQL query resolving two issues' GraphQL node ids by number, for
/// [`GhCli::create_issue_dependency`]/[`GhCli::delete_issue_dependency`]:
/// the `addBlockedBy`/`removeBlockedBy` mutations take opaque node ids, not
/// issue numbers, so this is always run before either mutation.
const ISSUE_NODE_IDS_QUERY: &str =
    "query($owner: String!, $name: String!, $blockerNumber: Int!, $blockedNumber: Int!) {
  repository(owner: $owner, name: $name) {
    blocker: issue(number: $blockerNumber) { id }
    blocked: issue(number: $blockedNumber) { id }
  }
}";

/// GraphQL mutation recording that `blockingIssueId` blocks `issueId`, via
/// GitHub's native issue dependencies feature. Confirmed live via `gh api
/// graphql` introspection during phase 6 — `AddBlockedByInput` takes exactly
/// `issueId`/`blockingIssueId`, both required.
const ADD_BLOCKED_BY_MUTATION: &str = "mutation($issueId: ID!, $blockingIssueId: ID!) {
  addBlockedBy(input: {issueId: $issueId, blockingIssueId: $blockingIssueId}) {
    issue { id }
  }
}";

/// GraphQL mutation removing the dependency [`ADD_BLOCKED_BY_MUTATION`]
/// records. Same input shape, confirmed live the same way.
const REMOVE_BLOCKED_BY_MUTATION: &str = "mutation($issueId: ID!, $blockingIssueId: ID!) {
  removeBlockedBy(input: {issueId: $issueId, blockingIssueId: $blockingIssueId}) {
    issue { id }
  }
}";

/// GraphQL query fetching a pull request's review threads: resolution state
/// plus the author of each thread's first comment.
///
/// Fetches only the first 100 threads (see [`GhCli::pr_review_threads`]).
const REVIEW_THREADS_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100) {
        nodes {
          isResolved
          comments(first: 1) { nodes { author { login } } }
        }
      }
    }
  }
}";

/// GraphQL query fetching a pull request's review threads' resolution state
/// plus each thread's first comment in full: author, body, path, line, and
/// URL. A separate query from [`REVIEW_THREADS_QUERY`], not an extension of
/// it (see [`GhCli::pr_bot_finding_details`]).
///
/// Fetches only the first 100 threads, same limitation as
/// [`REVIEW_THREADS_QUERY`] (see [`GhCli::pr_review_threads`]).
const FINDING_DETAILS_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100) {
        nodes {
          isResolved
          comments(first: 1) { nodes { author { login } body path line url } }
        }
      }
    }
  }
}";

/// [`GhCli`] implementation that shells out to the real `gh` and `git`
/// binaries.
pub struct ShellGhCli;

impl ShellGhCli {
    /// Create a new shell-backed `gh` CLI wrapper.
    pub fn new() -> Self {
        Self
    }
}

impl Default for ShellGhCli {
    fn default() -> Self {
        Self::new()
    }
}

impl ShellGhCli {
    /// Resolve `dir`'s repository owner and name (`gh repo view --json
    /// owner,name`), shared by [`GhCli::pr_review_threads`],
    /// [`GhCli::pr_reviews`], and [`GhCli::pr_bot_finding_details`], all of
    /// which need it to build a REST/GraphQL path for the repository. `dir`
    /// is shelled out against via `.current_dir(dir)` rather than the
    /// ambient cwd — see [`GhCli::pr_review_threads`]'s doc comment.
    fn resolve_repo(&self, dir: &Path) -> Result<RepoRef, GhError> {
        let output = Command::new("gh")
            .args(["repo", "view", "--json", "owner,name"])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh repo view".to_string(),
                message: err.to_string(),
            })?;

        interpret_repo_view_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    /// Resolve `blocker_number`/`blocked_number`'s GraphQL node ids in
    /// `repo` (`gh api graphql` running [`ISSUE_NODE_IDS_QUERY`]), shared by
    /// [`GhCli::create_issue_dependency`]/[`GhCli::delete_issue_dependency`]:
    /// the `addBlockedBy`/`removeBlockedBy` mutations take node ids, not
    /// issue numbers.
    fn resolve_issue_node_ids(
        &self,
        repo: &str,
        blocker_number: u64,
        blocked_number: u64,
    ) -> Result<(String, String), GhError> {
        let (owner, name) = split_repo_slug(repo)?;
        let query_arg = format!("query={ISSUE_NODE_IDS_QUERY}");
        let owner_arg = format!("owner={owner}");
        let name_arg = format!("name={name}");
        let blocker_arg = format!("blockerNumber={blocker_number}");
        let blocked_arg = format!("blockedNumber={blocked_number}");
        let output = Command::new("gh")
            .args([
                "api",
                "graphql",
                "-f",
                &query_arg,
                "-F",
                &owner_arg,
                "-F",
                &name_arg,
                "-F",
                &blocker_arg,
                "-F",
                &blocked_arg,
            ])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api graphql".to_string(),
                message: err.to_string(),
            })?;

        interpret_issue_node_ids_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
            blocker_number,
            blocked_number,
        )
    }

    /// Resolve issue `number`'s GraphQL node id in `repo` (`gh api graphql`
    /// running [`ISSUE_NODE_ID_QUERY`]).
    fn resolve_issue_node_id(&self, repo: &str, number: u64) -> Result<String, GhError> {
        let (owner, name) = split_repo_slug(repo)?;
        let output = graphql_command(
            ISSUE_NODE_ID_QUERY,
            &[
                ("owner", owner),
                ("name", name),
                ("number", &number.to_string()),
            ],
        )?;
        interpret_issue_node_id_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
            number,
        )
    }

    /// Run `mutation` (either [`ADD_SUB_ISSUE_MUTATION`] or
    /// [`REMOVE_SUB_ISSUE_MUTATION`]) with the given node ids.
    fn run_sub_issue_mutation(
        &self,
        mutation: &str,
        parent_id: &str,
        child_id: &str,
    ) -> Result<(), GhError> {
        let output = graphql_command(
            mutation,
            &[("issueId", parent_id), ("subIssueId", child_id)],
        )?;
        interpret_success_or_command_error(
            "gh api graphql",
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    /// Run `mutation` (either [`ADD_BLOCKED_BY_MUTATION`] or
    /// [`REMOVE_BLOCKED_BY_MUTATION`]) with the given node ids.
    fn run_blocked_by_mutation(
        &self,
        mutation: &str,
        issue_id: &str,
        blocking_issue_id: &str,
    ) -> Result<(), GhError> {
        let mutation_arg = format!("query={mutation}");
        let issue_id_arg = format!("issueId={issue_id}");
        let blocking_issue_id_arg = format!("blockingIssueId={blocking_issue_id}");
        let output = Command::new("gh")
            .args([
                "api",
                "graphql",
                "-f",
                &mutation_arg,
                "-F",
                &issue_id_arg,
                "-F",
                &blocking_issue_id_arg,
            ])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api graphql".to_string(),
                message: err.to_string(),
            })?;

        interpret_success_or_command_error(
            "gh api graphql",
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }
}

/// Run `gh api graphql` with `query` and each of `vars` as a typed `-F
/// name=value` variable, from the ambient cwd (the repo is named by the
/// variables, never by a checkout), returning the raw output for an
/// `interpret_*` function to classify.
fn graphql_command(query: &str, vars: &[(&str, &str)]) -> Result<std::process::Output, GhError> {
    let mut args = vec![
        "api".to_string(),
        "graphql".to_string(),
        "-f".to_string(),
        format!("query={query}"),
    ];
    for (name, value) in vars {
        args.push("-F".to_string());
        args.push(format!("{name}={value}"));
    }
    Command::new("gh")
        .args(&args)
        .output()
        .map_err(|err| GhError::Spawn {
            command: "gh api graphql".to_string(),
            message: err.to_string(),
        })
}

/// Split an `"owner/name"` repo slug (e.g. `[backend].repo` from config)
/// into its `(owner, name)` parts, for methods that need to pass them as
/// separate `gh api graphql` variables rather than a single `-R` flag (see
/// [`GhCli::issue_dependencies`]).
///
/// A malformed slug (missing or extra `/`, either half empty) is a
/// [`GhError::Parse`] naming the offending string — this is a `tm`-side
/// configuration/caller bug, not something `gh` itself ever reports, so
/// there is no real stderr to attribute it to.
fn split_repo_slug(repo: &str) -> Result<(&str, &str), GhError> {
    match repo.split_once('/') {
        Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
            Ok((owner, name))
        }
        _ => Err(GhError::Parse {
            command: "gh api graphql".to_string(),
            message: format!("expected an \"owner/name\" repo slug, got {repo:?}"),
        }),
    }
}

impl GhCli for ShellGhCli {
    fn pr_view(&self) -> Result<Option<PrInfo>, GhError> {
        let output = Command::new("gh")
            .args(["pr", "view", "--json", PR_VIEW_JSON_FIELDS])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr view".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_view_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn pr_create(&self, req: &PrCreateRequest) -> Result<PrInfo, GhError> {
        let output = Command::new("gh")
            .args(pr_create_args(req))
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr create".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_create_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )?;

        self.pr_view()?.ok_or_else(|| GhError::Command {
            command: "gh pr view".to_string(),
            exit_code: None,
            stderr: "gh pr create succeeded but no PR was found for the current branch".to_string(),
        })
    }

    fn pr_edit(&self, number: u64, req: &PrEditRequest) -> Result<(), GhError> {
        let output = Command::new("gh")
            .args(pr_edit_args(number, req))
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr edit".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_edit_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn pr_edit_base(&self, dir: &Path, number: u64, base: &str) -> Result<(), GhError> {
        let output = Command::new("gh")
            .args(pr_edit_base_args(number, base))
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr edit".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_edit_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn pr_comment(&self, number: u64, body: &str) -> Result<(), GhError> {
        let output = Command::new("gh")
            .args(["pr", "comment", &number.to_string(), "--body", body])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr comment".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_comment_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn current_branch(&self) -> Result<String, GhError> {
        let output = Command::new("git")
            .args(["branch", "--show-current"])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "git branch --show-current".to_string(),
                message: err.to_string(),
            })?;

        interpret_current_branch_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn pr_review_threads(&self, dir: &Path, number: u64) -> Result<Vec<ReviewThread>, GhError> {
        let repo = self.resolve_repo(dir)?;

        let query_arg = format!("query={REVIEW_THREADS_QUERY}");
        let owner_arg = format!("owner={}", repo.owner);
        let name_arg = format!("name={}", repo.name);
        let number_arg = format!("number={number}");
        let output = Command::new("gh")
            .args([
                "api",
                "graphql",
                "-f",
                &query_arg,
                "-F",
                &owner_arg,
                "-F",
                &name_arg,
                "-F",
                &number_arg,
            ])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api graphql".to_string(),
                message: err.to_string(),
            })?;

        interpret_review_threads_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
            number,
        )
    }

    fn pr_reviews(&self, dir: &Path, number: u64) -> Result<Vec<PrReview>, GhError> {
        let repo = self.resolve_repo(dir)?;

        let path = format!("repos/{}/{}/pulls/{number}/reviews", repo.owner, repo.name);
        let output = Command::new("gh")
            .args(["api", &path])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api pulls/reviews".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_reviews_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn pr_state(&self, dir: &Path, number: u64) -> Result<PrLifecycle, GhError> {
        view_pr_state(dir, &number.to_string())
    }

    fn pr_state_for_branch(&self, dir: &Path, branch: &str) -> Result<PrLifecycle, GhError> {
        view_pr_state(dir, branch)
    }

    fn pr_checks(&self, dir: &Path, number: u64) -> Result<PrChecks, GhError> {
        let output = Command::new("gh")
            .args([
                "pr",
                "view",
                &number.to_string(),
                "--json",
                PR_CHECKS_JSON_FIELDS,
            ])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr view".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_checks_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn commit_checks(&self, dir: &Path, git_ref: &str) -> Result<CommitChecks, GhError> {
        let output = Command::new("gh")
            .args([
                "api",
                "graphql",
                "-f",
                &format!("query={COMMIT_CHECKS_QUERY}"),
                "-F",
                "owner={owner}",
                "-F",
                "name={repo}",
                "-f",
                &format!("ref={git_ref}"),
            ])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api graphql".to_string(),
                message: err.to_string(),
            })?;

        interpret_commit_checks_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn run_failed_log(&self, dir: &Path, run_id: u64) -> Result<String, GhError> {
        let output = Command::new("gh")
            .args(["run", "view", &run_id.to_string(), "--log-failed"])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh run view".to_string(),
                message: err.to_string(),
            })?;

        interpret_run_failed_log_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn commit_pulls(&self, dir: &Path, sha: &str) -> Result<Vec<CommitPull>, GhError> {
        let repo = self.resolve_repo(dir)?;

        let path = format!("repos/{}/{}/commits/{sha}/pulls", repo.owner, repo.name);
        let output = Command::new("gh")
            .args(["api", &path])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api commits/pulls".to_string(),
                message: err.to_string(),
            })?;

        interpret_commit_pulls_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn job_failed_log(&self, dir: &Path, job_id: u64) -> Result<String, GhError> {
        let output = Command::new("gh")
            .args(["run", "view", "--job", &job_id.to_string(), "--log-failed"])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh run view --job".to_string(),
                message: err.to_string(),
            })?;

        interpret_run_failed_log_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn pr_bot_finding_details(
        &self,
        dir: &Path,
        number: u64,
    ) -> Result<Vec<FindingDetail>, GhError> {
        let repo = self.resolve_repo(dir)?;

        let query_arg = format!("query={FINDING_DETAILS_QUERY}");
        let owner_arg = format!("owner={}", repo.owner);
        let name_arg = format!("name={}", repo.name);
        let number_arg = format!("number={number}");
        let output = Command::new("gh")
            .args([
                "api",
                "graphql",
                "-f",
                &query_arg,
                "-F",
                &owner_arg,
                "-F",
                &name_arg,
                "-F",
                &number_arg,
            ])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api graphql".to_string(),
                message: err.to_string(),
            })?;

        interpret_finding_details_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
            number,
        )
    }

    fn pr_review_threads_full(&self, dir: &Path, number: u64) -> Result<PrReviewThreads, GhError> {
        let repo = self.resolve_repo(dir)?;
        let stdout = run_graphql(
            dir,
            REVIEW_THREADS_FULL_QUERY,
            "-F",
            &[
                ("owner", &repo.owner),
                ("name", &repo.name),
                ("number", &number.to_string()),
            ],
        )?;
        parse_review_threads_full(&stdout, number)
    }

    fn reply_and_resolve_thread(
        &self,
        dir: &Path,
        thread_id: &str,
        body: &str,
    ) -> Result<(), GhError> {
        // `-f` (raw string), not `-F`: `-F` would type-convert a body that
        // happens to read as a number or `true`.
        run_graphql(
            dir,
            ADD_THREAD_REPLY_MUTATION,
            "-f",
            &[("threadId", thread_id), ("body", body)],
        )?;
        run_graphql(
            dir,
            RESOLVE_THREAD_MUTATION,
            "-f",
            &[("threadId", thread_id)],
        )?;
        Ok(())
    }

    fn pr_list(&self, dir: &Path) -> Result<Vec<PrInfo>, GhError> {
        let output = Command::new("gh")
            .args([
                "pr",
                "list",
                "--state",
                "open",
                "--limit",
                "200",
                "--json",
                PR_VIEW_JSON_FIELDS,
            ])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr list".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_list_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn pr_list_bounded(&self, dir: &Path, timeout: Duration) -> Result<Vec<PrInfo>, GhError> {
        let mut command = Command::new("gh");
        command
            .args([
                "pr",
                "list",
                "--state",
                "open",
                "--limit",
                "200",
                "--json",
                PR_VIEW_JSON_FIELDS,
            ])
            .current_dir(dir);

        let output = spawn_with_timeout(command, "gh pr list", timeout)?;

        interpret_pr_list_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn pr_list_review_state(
        &self,
        dir: &Path,
        timeout: Duration,
    ) -> Result<Vec<PrReviewState>, GhError> {
        let mut command = Command::new("gh");
        command
            .args([
                "pr",
                "list",
                "--state",
                "open",
                "--limit",
                "200",
                "--json",
                PR_REVIEW_STATE_JSON_FIELDS,
            ])
            .current_dir(dir);

        let output = spawn_with_timeout(command, "gh pr list", timeout)?;

        interpret_pr_review_state_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn current_user_login(&self) -> Result<Option<String>, GhError> {
        let output = Command::new("gh")
            .args(["api", "user", "-q", ".login"])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api user".to_string(),
                message: err.to_string(),
            })?;

        Ok(interpret_current_user_login_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
        ))
    }

    fn pr_url_for_branch(&self, branch: &str) -> Result<Option<String>, GhError> {
        let output = Command::new("gh")
            .args(["pr", "list", "--head", branch, "--json", "url"])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr list".to_string(),
                message: err.to_string(),
            })?;

        Ok(interpret_pr_url_for_branch_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
        ))
    }

    fn pr_list_all(&self, dir: &Path) -> Result<Vec<PrSummary>, GhError> {
        let output = Command::new("gh")
            .args(pr_list_all_args())
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr list".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_list_all_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn pr_list_merged_into(&self, dir: &Path, base: &str) -> Result<Vec<PrInfo>, GhError> {
        let output = Command::new("gh")
            .args([
                "pr",
                "list",
                "--state",
                "merged",
                "--base",
                base,
                "--limit",
                "200",
                "--json",
                PR_VIEW_JSON_FIELDS,
            ])
            .current_dir(dir)
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh pr list".to_string(),
                message: err.to_string(),
            })?;

        interpret_pr_list_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn repo_merge_method(
        &self,
        dir: &Path,
        timeout: Duration,
    ) -> Result<Option<RepoMergeMethod>, GhError> {
        Ok(repo_merge_method(&read_repo_merge_settings(dir, timeout)?))
    }

    fn pr_merge(&self, dir: &Path, number: u64, timeout: Duration) -> Result<(), GhError> {
        let settings = read_repo_merge_settings(dir, timeout)?;
        let method_flag = merge_method_flag(&settings).ok_or_else(|| GhError::Command {
            command: "gh pr merge".to_string(),
            exit_code: None,
            stderr: "the repository has no merge method enabled".to_string(),
        })?;

        let mut merge_command = Command::new("gh");
        merge_command
            .args(pr_merge_args(number, method_flag))
            .current_dir(dir);
        let output = spawn_with_timeout(merge_command, "gh pr merge", timeout)?;
        interpret_success_or_command_error(
            "gh pr merge",
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn issue_view(&self, repo: &str, number: u64) -> Result<IssueInfo, GhError> {
        let output = Command::new("gh")
            .args([
                "issue",
                "view",
                &number.to_string(),
                "-R",
                repo,
                "--json",
                ISSUE_JSON_FIELDS,
            ])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh issue view".to_string(),
                message: err.to_string(),
            })?;

        interpret_issue_view_output(
            "gh issue view",
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn issue_list(&self, repo: &str, filter: &IssueListFilter) -> Result<Vec<IssueInfo>, GhError> {
        let output = Command::new("gh")
            .args(issue_list_args(repo, filter))
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh issue list".to_string(),
                message: err.to_string(),
            })?;

        interpret_issue_list_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn issue_create(&self, repo: &str, req: &IssueCreateRequest) -> Result<IssueInfo, GhError> {
        let output = Command::new("gh")
            .args(issue_create_args(repo, req))
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh issue create".to_string(),
                message: err.to_string(),
            })?;

        let number = interpret_issue_create_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )?;

        self.issue_view(repo, number)
    }

    fn issue_edit(&self, repo: &str, number: u64, req: &IssueEditRequest) -> Result<(), GhError> {
        if let Some(args) = issue_edit_args(repo, number, req) {
            let output = Command::new("gh")
                .args(args)
                .output()
                .map_err(|err| GhError::Spawn {
                    command: "gh issue edit".to_string(),
                    message: err.to_string(),
                })?;

            interpret_success_or_command_error(
                "gh issue edit",
                output.status.code(),
                &String::from_utf8_lossy(&output.stderr),
            )?;
        }

        if let Some(state) = req.state {
            let subcommand = match state {
                IssueStateChange::Close => "close",
                IssueStateChange::Reopen => "reopen",
            };
            let output = Command::new("gh")
                .args(["issue", subcommand, &number.to_string(), "-R", repo])
                .output()
                .map_err(|err| GhError::Spawn {
                    command: format!("gh issue {subcommand}"),
                    message: err.to_string(),
                })?;

            interpret_success_or_command_error(
                &format!("gh issue {subcommand}"),
                output.status.code(),
                &String::from_utf8_lossy(&output.stderr),
            )?;
        }

        Ok(())
    }

    fn issue_comment(&self, repo: &str, number: u64, body: &str) -> Result<(), GhError> {
        let output = Command::new("gh")
            .args([
                "issue",
                "comment",
                &number.to_string(),
                "-R",
                repo,
                "--body",
                body,
            ])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh issue comment".to_string(),
                message: err.to_string(),
            })?;

        interpret_success_or_command_error(
            "gh issue comment",
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn issue_dependencies(&self, repo: &str, number: u64) -> Result<IssueDependencies, GhError> {
        let (owner, name) = split_repo_slug(repo)?;

        let query_arg = format!("query={ISSUE_DEPENDENCIES_QUERY}");
        let owner_arg = format!("owner={owner}");
        let name_arg = format!("name={name}");
        let number_arg = format!("number={number}");
        let output = Command::new("gh")
            .args([
                "api",
                "graphql",
                "-f",
                &query_arg,
                "-F",
                &owner_arg,
                "-F",
                &name_arg,
                "-F",
                &number_arg,
            ])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api graphql".to_string(),
                message: err.to_string(),
            })?;

        interpret_issue_dependencies_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
            number,
        )
    }

    fn issues_blocked_by(
        &self,
        repo: &str,
        numbers: &[u64],
    ) -> Result<HashMap<u64, Vec<IssueRef>>, GhError> {
        if numbers.is_empty() {
            return Ok(HashMap::new());
        }
        let (owner, name) = split_repo_slug(repo)?;

        let query_arg = format!("query={}", issues_blocked_by_query(numbers));
        let owner_arg = format!("owner={owner}");
        let name_arg = format!("name={name}");
        let output = Command::new("gh")
            .args([
                "api", "graphql", "-f", &query_arg, "-F", &owner_arg, "-F", &name_arg,
            ])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api graphql".to_string(),
                message: err.to_string(),
            })?;

        interpret_issues_blocked_by_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn issues_dependencies(
        &self,
        repo: &str,
        numbers: &[u64],
    ) -> Result<HashMap<u64, IssueDependencies>, GhError> {
        if numbers.is_empty() {
            return Ok(HashMap::new());
        }
        let (owner, name) = split_repo_slug(repo)?;
        let output = graphql_command(
            &issues_dependencies_query(numbers),
            &[("owner", owner), ("name", name)],
        )?;
        interpret_issues_dependencies_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn create_issue_dependency(
        &self,
        repo: &str,
        blocker_number: u64,
        blocked_number: u64,
    ) -> Result<(), GhError> {
        let (blocker_id, blocked_id) =
            self.resolve_issue_node_ids(repo, blocker_number, blocked_number)?;
        self.run_blocked_by_mutation(ADD_BLOCKED_BY_MUTATION, &blocked_id, &blocker_id)
    }

    fn delete_issue_dependency(
        &self,
        repo: &str,
        blocker_number: u64,
        blocked_number: u64,
    ) -> Result<(), GhError> {
        let (blocker_id, blocked_id) =
            self.resolve_issue_node_ids(repo, blocker_number, blocked_number)?;
        self.run_blocked_by_mutation(REMOVE_BLOCKED_BY_MUTATION, &blocked_id, &blocker_id)
    }

    fn issues_parents(
        &self,
        repo: &str,
        numbers: &[u64],
    ) -> Result<HashMap<u64, Option<IssueParent>>, GhError> {
        if numbers.is_empty() {
            return Ok(HashMap::new());
        }
        let (owner, name) = split_repo_slug(repo)?;
        let output = graphql_command(
            &issues_parents_query(numbers),
            &[("owner", owner), ("name", name)],
        )?;
        interpret_issues_parents_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn sub_issues(&self, repo: &str, number: u64) -> Result<Vec<SubIssue>, GhError> {
        let (owner, name) = split_repo_slug(repo)?;
        let output = graphql_command(
            SUB_ISSUES_QUERY,
            &[
                ("owner", owner),
                ("name", name),
                ("number", &number.to_string()),
            ],
        )?;
        interpret_sub_issues_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
            number,
        )
    }

    fn add_sub_issue(
        &self,
        repo: &str,
        parent_number: u64,
        child_number: u64,
    ) -> Result<(), GhError> {
        let (parent_id, child_id) =
            self.resolve_issue_node_ids(repo, parent_number, child_number)?;
        self.run_sub_issue_mutation(ADD_SUB_ISSUE_MUTATION, &parent_id, &child_id)
    }

    fn remove_sub_issue(
        &self,
        repo: &str,
        child_number: u64,
        parent: &IssueParent,
    ) -> Result<(), GhError> {
        let child_id = self.resolve_issue_node_id(repo, child_number)?;
        self.run_sub_issue_mutation(REMOVE_SUB_ISSUE_MUTATION, &parent.node_id, &child_id)
    }

    fn repo_assignees(&self, repo: &str) -> Result<Vec<String>, GhError> {
        let path = format!("repos/{repo}/assignees");
        let output = Command::new("gh")
            .args(["api", &path])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh api repos/{repo}/assignees".to_string(),
                message: err.to_string(),
            })?;

        interpret_repo_assignees_output(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn label_create(
        &self,
        repo: &str,
        name: &str,
        color: &str,
        description: &str,
    ) -> Result<(), GhError> {
        let output = Command::new("gh")
            .args([
                "label",
                "create",
                name,
                "-R",
                repo,
                "--color",
                color,
                "--description",
                description,
                "--force",
            ])
            .output()
            .map_err(|err| GhError::Spawn {
                command: "gh label create".to_string(),
                message: err.to_string(),
            })?;

        interpret_success_or_command_error(
            "gh label create",
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }
}

/// Interpret `gh api user -q .login` output: a non-zero exit or empty
/// stdout is tolerated as "no login resolved" rather than an error — see
/// [`GhCli::current_user_login`]'s doc comment.
fn interpret_current_user_login_output(exit_code: Option<i32>, stdout: &str) -> Option<String> {
    if exit_code != Some(0) {
        return None;
    }
    let login = stdout.trim();
    if login.is_empty() {
        None
    } else {
        Some(login.to_string())
    }
}

/// Raw shape of one entry in `gh pr list --head <branch> --json url` output,
/// for deserialization only.
#[derive(Debug, Deserialize)]
struct RawPrListUrlEntry {
    url: String,
}

/// Interpret the result of a `gh pr list --head <branch> --json url`
/// invocation. Tolerant by design (see [`GhCli::pr_url_for_branch`]): any
/// non-zero exit, unparseable output, or empty array is `None` rather than
/// an error — a missing/absent PR for a branch is the normal case, not a
/// failure.
fn interpret_pr_url_for_branch_output(exit_code: Option<i32>, stdout: &str) -> Option<String> {
    if exit_code != Some(0) {
        return None;
    }
    let entries = serde_json::from_str::<Vec<RawPrListUrlEntry>>(stdout).ok()?;
    entries.into_iter().next().map(|entry| entry.url)
}

/// An `owner`/`name` repository reference, as returned by
/// `gh repo view --json owner,name`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RepoRef {
    owner: String,
    name: String,
}

/// Raw shape of `gh repo view --json owner,name` output, for deserialization
/// only; [`RepoRef`] is the flattened shape callers use.
#[derive(Debug, Deserialize)]
struct RawRepoView {
    owner: RawRepoOwner,
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawRepoOwner {
    login: String,
}

/// Interpret the result of a `gh repo view --json owner,name` invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`].
fn interpret_repo_view_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<RepoRef, GhError> {
    match exit_code {
        Some(0) => serde_json::from_str::<RawRepoView>(stdout)
            .map(|raw| RepoRef {
                owner: raw.owner.login,
                name: raw.name,
            })
            .map_err(|err| GhError::Parse {
                command: "gh repo view".to_string(),
                message: err.to_string(),
            }),
        Some(code) => Err(GhError::Command {
            command: "gh repo view".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh repo view".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Runs `gh api graphql` in `dir` with `query`, passing each of `vars` as
/// `<var_flag> name=value` (`-F` typed, `-f` raw string), and returns stdout
/// on exit `0`.
fn run_graphql(
    dir: &Path,
    query: &str,
    var_flag: &str,
    vars: &[(&str, &str)],
) -> Result<String, GhError> {
    let mut args = vec![
        "api".to_string(),
        "graphql".to_string(),
        "-f".to_string(),
        format!("query={query}"),
    ];
    for (name, value) in vars {
        args.push(var_flag.to_string());
        args.push(format!("{name}={value}"));
    }
    let output = Command::new("gh")
        .args(&args)
        .current_dir(dir)
        .output()
        .map_err(|err| GhError::Spawn {
            command: "gh api graphql".to_string(),
            message: err.to_string(),
        })?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }
}

/// Raw shape of the `gh api graphql` response body for
/// [`REVIEW_THREADS_QUERY`], for deserialization only.
#[derive(Debug, Deserialize)]
struct RawGraphQlResponse {
    data: Option<RawGraphQlData>,
}

#[derive(Debug, Deserialize)]
struct RawGraphQlData {
    repository: Option<RawGraphQlRepository>,
}

#[derive(Debug, Deserialize)]
struct RawGraphQlRepository {
    #[serde(rename = "pullRequest")]
    pull_request: Option<RawGraphQlPullRequest>,
}

#[derive(Debug, Deserialize)]
struct RawGraphQlPullRequest {
    #[serde(rename = "reviewThreads")]
    review_threads: RawGraphQlReviewThreads,
}

#[derive(Debug, Deserialize)]
struct RawGraphQlReviewThreads {
    nodes: Vec<RawGraphQlReviewThreadNode>,
}

#[derive(Debug, Deserialize)]
struct RawGraphQlReviewThreadNode {
    #[serde(rename = "isResolved")]
    is_resolved: bool,
    comments: RawGraphQlComments,
}

#[derive(Debug, Deserialize)]
struct RawGraphQlComments {
    nodes: Vec<RawGraphQlComment>,
}

#[derive(Debug, Deserialize)]
struct RawGraphQlComment {
    author: Option<RawGraphQlAuthor>,
}

#[derive(Debug, Deserialize)]
struct RawGraphQlAuthor {
    login: String,
}

/// Interpret the result of a `gh api graphql ...` invocation running
/// [`REVIEW_THREADS_QUERY`] for pull request `number`.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. A null
/// `data.repository.pullRequest` (pull request not found) is treated as a
/// [`GhError::Parse`] naming `number`.
fn interpret_review_threads_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    number: u64,
) -> Result<Vec<ReviewThread>, GhError> {
    match exit_code {
        Some(0) => {
            let response = serde_json::from_str::<RawGraphQlResponse>(stdout).map_err(|err| {
                GhError::Parse {
                    command: "gh api graphql".to_string(),
                    message: err.to_string(),
                }
            })?;

            let pull_request = response
                .data
                .and_then(|data| data.repository)
                .and_then(|repo| repo.pull_request)
                .ok_or_else(|| GhError::Parse {
                    command: "gh api graphql".to_string(),
                    message: format!("pull request #{number} not found"),
                })?;

            Ok(pull_request
                .review_threads
                .nodes
                .into_iter()
                .map(|node| ReviewThread {
                    is_resolved: node.is_resolved,
                    author_login: node
                        .comments
                        .nodes
                        .into_iter()
                        .next()
                        .and_then(|comment| comment.author)
                        .map(|author| author.login),
                })
                .collect())
        }
        Some(code) => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of the `gh api graphql` response body for
/// [`FINDING_DETAILS_QUERY`], for deserialization only. Deliberately not
/// shared with [`RawGraphQlResponse`]'s types (see
/// [`GhCli::pr_bot_finding_details`]).
#[derive(Debug, Deserialize)]
struct RawFindingGraphQlResponse {
    data: Option<RawFindingGraphQlData>,
}

#[derive(Debug, Deserialize)]
struct RawFindingGraphQlData {
    repository: Option<RawFindingGraphQlRepository>,
}

#[derive(Debug, Deserialize)]
struct RawFindingGraphQlRepository {
    #[serde(rename = "pullRequest")]
    pull_request: Option<RawFindingGraphQlPullRequest>,
}

#[derive(Debug, Deserialize)]
struct RawFindingGraphQlPullRequest {
    #[serde(rename = "reviewThreads")]
    review_threads: RawFindingGraphQlReviewThreads,
}

#[derive(Debug, Deserialize)]
struct RawFindingGraphQlReviewThreads {
    nodes: Vec<RawFindingGraphQlReviewThreadNode>,
}

#[derive(Debug, Deserialize)]
struct RawFindingGraphQlReviewThreadNode {
    #[serde(rename = "isResolved")]
    is_resolved: bool,
    comments: RawFindingGraphQlComments,
}

#[derive(Debug, Deserialize)]
struct RawFindingGraphQlComments {
    nodes: Vec<RawFindingGraphQlComment>,
}

#[derive(Debug, Deserialize)]
struct RawFindingGraphQlComment {
    author: Option<RawGraphQlAuthor>,
    body: String,
    path: Option<String>,
    line: Option<i64>,
    url: String,
}

/// Interpret the result of a `gh api graphql ...` invocation running
/// [`FINDING_DETAILS_QUERY`] for pull request `number`.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. A review thread with
/// no first comment (shouldn't happen in practice — a thread always starts
/// with a comment) degrades to empty `body`/`url` and `None` `path`/`line`/
/// `author_login` rather than erroring. A null `data.repository.pullRequest`
/// (pull request not found) is a [`GhError::Parse`] naming `number`, same as
/// [`interpret_review_threads_output`].
fn interpret_finding_details_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    number: u64,
) -> Result<Vec<FindingDetail>, GhError> {
    match exit_code {
        Some(0) => {
            let response =
                serde_json::from_str::<RawFindingGraphQlResponse>(stdout).map_err(|err| {
                    GhError::Parse {
                        command: "gh api graphql".to_string(),
                        message: err.to_string(),
                    }
                })?;

            let pull_request = response
                .data
                .and_then(|data| data.repository)
                .and_then(|repo| repo.pull_request)
                .ok_or_else(|| GhError::Parse {
                    command: "gh api graphql".to_string(),
                    message: format!("pull request #{number} not found"),
                })?;

            Ok(pull_request
                .review_threads
                .nodes
                .into_iter()
                .map(|node| {
                    let comment = node.comments.nodes.into_iter().next();
                    FindingDetail {
                        author_login: comment
                            .as_ref()
                            .and_then(|comment| comment.author.as_ref())
                            .map(|author| author.login.clone()),
                        is_resolved: node.is_resolved,
                        path: comment.as_ref().and_then(|comment| comment.path.clone()),
                        line: comment.as_ref().and_then(|comment| comment.line),
                        body: comment
                            .as_ref()
                            .map(|comment| comment.body.clone())
                            .unwrap_or_default(),
                        url: comment.map(|comment| comment.url).unwrap_or_default(),
                    }
                })
                .collect())
        }
        Some(code) => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of one entry in `gh api repos/{owner}/{repo}/pulls/{number}/reviews`
/// output, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawPrReviewEntry {
    user: Option<RawPrReviewUser>,
}

#[derive(Debug, Deserialize)]
struct RawPrReviewUser {
    login: String,
}

/// Interpret the result of a `gh api repos/{owner}/{repo}/pulls/{number}/reviews`
/// invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`].
fn interpret_pr_reviews_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Vec<PrReview>, GhError> {
    match exit_code {
        Some(0) => serde_json::from_str::<Vec<RawPrReviewEntry>>(stdout)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| PrReview {
                        author_login: entry.user.map(|user| user.login),
                    })
                    .collect()
            })
            .map_err(|err| GhError::Parse {
                command: "gh api pulls/reviews".to_string(),
                message: err.to_string(),
            }),
        Some(code) => Err(GhError::Command {
            command: "gh api pulls/reviews".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh api pulls/reviews".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of `gh pr view --json state` output, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawPrState {
    state: String,
}

/// Interpret the result of a `gh pr view <number> --json state` invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. `gh` reports `state`
/// as `OPEN`, `CLOSED`, or `MERGED` directly (see [`PrLifecycle`]'s doc
/// comment), so no other field is needed to classify it.
fn interpret_pr_state_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<PrLifecycle, GhError> {
    match exit_code {
        Some(0) => {
            let raw = serde_json::from_str::<RawPrState>(stdout).map_err(|err| GhError::Parse {
                command: "gh pr view".to_string(),
                message: err.to_string(),
            })?;
            Ok(lifecycle_from_state(&raw.state))
        }
        Some(code) => Err(GhError::Command {
            command: "gh pr view".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh pr view".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Classify `gh`'s PR `state` field (`OPEN`, `CLOSED`, or `MERGED`, see
/// [`PrLifecycle`]'s doc comment), case-insensitively. Anything else reads
/// as open.
fn lifecycle_from_state(state: &str) -> PrLifecycle {
    if state.eq_ignore_ascii_case("merged") {
        PrLifecycle::Merged
    } else if state.eq_ignore_ascii_case("closed") {
        PrLifecycle::Closed
    } else {
        PrLifecycle::Open
    }
}

/// Raw shape of `gh pr view --json` [`PR_CHECKS_JSON_FIELDS`] output, for
/// deserialization only; [`PrChecks`] is the shape callers use.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPrChecks {
    state: String,
    #[serde(default)]
    head_ref_oid: String,
    #[serde(default)]
    status_check_rollup: Option<Vec<RawCheck>>,
}

/// Interpret the result of a `gh pr view <number> --json
/// state,headRefOid,statusCheckRollup` invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. A `null` rollup
/// (a PR with no checks) reads as an empty [`PrChecks::checks`].
fn interpret_pr_checks_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<PrChecks, GhError> {
    match exit_code {
        Some(0) => {
            let raw =
                serde_json::from_str::<RawPrChecks>(stdout).map_err(|err| GhError::Parse {
                    command: "gh pr view".to_string(),
                    message: err.to_string(),
                })?;
            Ok(PrChecks {
                lifecycle: lifecycle_from_state(&raw.state),
                head_sha: raw.head_ref_oid,
                checks: raw
                    .status_check_rollup
                    .unwrap_or_default()
                    .into_iter()
                    .map(RawCheck::into_result)
                    .collect(),
            })
        }
        code => Err(GhError::Command {
            command: "gh pr view".to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of [`COMMIT_CHECKS_QUERY`]'s response, for deserialization
/// only; [`CommitChecks`] is the shape callers use.
#[derive(Debug, Deserialize)]
struct RawCommitChecksResponse {
    data: RawCommitChecksData,
}

#[derive(Debug, Deserialize)]
struct RawCommitChecksData {
    repository: RawCommitChecksRepository,
}

#[derive(Debug, Deserialize)]
struct RawCommitChecksRepository {
    object: Option<RawCommitChecksObject>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCommitChecksObject {
    oid: String,
    #[serde(default)]
    status_check_rollup: Option<RawCommitRollup>,
}

#[derive(Debug, Deserialize)]
struct RawCommitRollup {
    contexts: RawCommitRollupContexts,
}

#[derive(Debug, Deserialize)]
struct RawCommitRollupContexts {
    #[serde(default)]
    nodes: Vec<RawCheck>,
}

/// Interpret the result of a `gh api graphql` [`COMMIT_CHECKS_QUERY`]
/// invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. A `null` rollup (a
/// commit with no checks) reads as an empty [`CommitChecks::checks`]; a
/// `null` object (the ref does not resolve to a commit) is a
/// [`GhError::Parse`].
fn interpret_commit_checks_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<CommitChecks, GhError> {
    const COMMAND: &str = "gh api graphql (commit checks)";
    match exit_code {
        Some(0) => {
            let raw = serde_json::from_str::<RawCommitChecksResponse>(stdout).map_err(|err| {
                GhError::Parse {
                    command: COMMAND.to_string(),
                    message: err.to_string(),
                }
            })?;
            let object = raw.data.repository.object.ok_or_else(|| GhError::Parse {
                command: COMMAND.to_string(),
                message: "ref did not resolve to a commit".to_string(),
            })?;
            Ok(CommitChecks {
                sha: object.oid,
                checks: object
                    .status_check_rollup
                    .map(|rollup| rollup.contexts.nodes)
                    .unwrap_or_default()
                    .into_iter()
                    .map(RawCheck::into_result)
                    .collect(),
            })
        }
        code => Err(GhError::Command {
            command: COMMAND.to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// The GitHub Actions run id in a check's details URL, from either
/// `https://github.com/<owner>/<repo>/actions/runs/<run_id>` or the same
/// with a trailing `/job/<job_id>`. `None` for any other URL, such as one
/// from an external CI system.
fn actions_run_id(url: &str) -> Option<u64> {
    let (_, rest) = url.split_once("/actions/runs/")?;
    rest.split(['/', '?', '#']).next()?.parse().ok()
}

/// The GitHub Actions job id in a check's details URL of the form
/// `https://github.com/<owner>/<repo>/actions/runs/<run_id>/job/<job_id>`.
/// `None` for a run-level link or any other URL.
fn actions_job_id(url: &str) -> Option<u64> {
    let (_, rest) = url.split_once("/actions/runs/")?;
    let (_, job) = rest.split_once("/job/")?;
    job.split(['/', '?', '#']).next()?.parse().ok()
}

/// Interpret the result of a `gh run view <run_id> --log-failed`
/// invocation: stdout unchanged on success, a [`GhError::Command`]
/// otherwise.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`].
/// Raw shape of one entry in `gh api repos/{owner}/{repo}/commits/{sha}/pulls`
/// output, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawCommitPull {
    number: u64,
    title: String,
    body: Option<String>,
}

/// Parses [`GhCli::commit_pulls`]'s `gh api` output: a JSON array of pull
/// requests on exit 0, a [`GhError::Command`] otherwise.
fn interpret_commit_pulls_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Vec<CommitPull>, GhError> {
    match exit_code {
        Some(0) => serde_json::from_str::<Vec<RawCommitPull>>(stdout)
            .map(|pulls| {
                pulls
                    .into_iter()
                    .map(|raw| CommitPull {
                        number: raw.number,
                        title: raw.title,
                        body: raw.body.unwrap_or_default(),
                    })
                    .collect()
            })
            .map_err(|err| GhError::Parse {
                command: "gh api commits/pulls".to_string(),
                message: err.to_string(),
            }),
        code => Err(GhError::Command {
            command: "gh api commits/pulls".to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

fn interpret_run_failed_log_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<String, GhError> {
    match exit_code {
        Some(0) => Ok(stdout.to_string()),
        code => Err(GhError::Command {
            command: "gh run view".to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Interpret the result of a `gh pr list --state open --json
/// number,url,title,body,headRefName,baseRefName` invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. Shares [`PrInfo`]'s
/// deserialization with [`interpret_pr_view_output`] since both commands
/// request the same field set ([`PR_VIEW_JSON_FIELDS`]).
fn interpret_pr_list_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Vec<PrInfo>, GhError> {
    match exit_code {
        Some(0) => serde_json::from_str::<Vec<PrInfo>>(stdout).map_err(|err| GhError::Parse {
            command: "gh pr list".to_string(),
            message: err.to_string(),
        }),
        Some(code) => Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of one entry in `gh pr list --json` with
/// [`PR_REVIEW_STATE_JSON_FIELDS`], for deserialization only;
/// [`PrReviewState`] is the folded shape callers use.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPrReviewState {
    #[serde(flatten)]
    pr: PrInfo,
    #[serde(default)]
    review_decision: Option<String>,
    #[serde(default)]
    merge_state_status: Option<String>,
    #[serde(default)]
    status_check_rollup: Option<Vec<RawCheck>>,
}

/// One `statusCheckRollup` entry: a `CheckRun` (`name`, `status`,
/// `conclusion`, `detailsUrl`) or a commit `StatusContext` (`context`,
/// `state`, `targetUrl`). Both shapes deserialize here, with the other
/// shape's fields absent.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCheck {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    details_url: Option<String>,
    #[serde(default)]
    target_url: Option<String>,
}

impl RawCheck {
    /// This entry as a [`CheckResult`], with its verdict from
    /// [`RawCheck::verdict`] and its run id from [`actions_run_id`].
    fn into_result(self) -> CheckResult {
        let state = self.verdict();
        let conclusion = self
            .state
            .clone()
            .or(self.conclusion.clone())
            .filter(|value| !value.is_empty());
        let details_url = self
            .details_url
            .or(self.target_url)
            .filter(|url| !url.is_empty());
        CheckResult {
            name: self.name.or(self.context).unwrap_or_default(),
            state,
            run_id: details_url.as_deref().and_then(actions_run_id),
            job_id: details_url.as_deref().and_then(actions_job_id),
            details_url,
            conclusion,
        }
    }

    /// This entry's verdict. Never [`ChecksState::None`].
    fn verdict(&self) -> ChecksState {
        let failed = |value: &str| {
            matches!(
                value,
                "FAILURE"
                    | "ERROR"
                    | "TIMED_OUT"
                    | "CANCELLED"
                    | "ACTION_REQUIRED"
                    | "STARTUP_FAILURE"
            )
        };
        if let Some(state) = self.state.as_deref() {
            return match state {
                s if failed(s) => ChecksState::Failing,
                "PENDING" | "EXPECTED" => ChecksState::Pending,
                _ => ChecksState::Passing,
            };
        }
        match self.conclusion.as_deref().filter(|c| !c.is_empty()) {
            Some(conclusion) if failed(conclusion) => ChecksState::Failing,
            Some(_) => ChecksState::Passing,
            None if self.status.as_deref() == Some("COMPLETED") => ChecksState::Passing,
            None => ChecksState::Pending,
        }
    }
}

impl From<RawPrReviewState> for PrReviewState {
    fn from(raw: RawPrReviewState) -> Self {
        let review_decision = match raw.review_decision.as_deref() {
            Some("APPROVED") => ReviewDecision::Approved,
            Some("CHANGES_REQUESTED") => ReviewDecision::ChangesRequested,
            Some("REVIEW_REQUIRED") => ReviewDecision::ReviewRequired,
            _ => ReviewDecision::None,
        };
        let verdicts: Vec<ChecksState> = raw
            .status_check_rollup
            .unwrap_or_default()
            .iter()
            .map(RawCheck::verdict)
            .collect();
        let checks = if verdicts.is_empty() {
            ChecksState::None
        } else if verdicts.contains(&ChecksState::Failing) {
            ChecksState::Failing
        } else if verdicts.contains(&ChecksState::Pending) {
            ChecksState::Pending
        } else {
            ChecksState::Passing
        };
        PrReviewState {
            pr: raw.pr,
            review_decision,
            merge_state_status: raw.merge_state_status.unwrap_or_default(),
            checks,
        }
    }
}

/// Interpret `gh pr list --json` [`PR_REVIEW_STATE_JSON_FIELDS`] output,
/// the same exit-code handling as [`interpret_pr_list_output`].
fn interpret_pr_review_state_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Vec<PrReviewState>, GhError> {
    match exit_code {
        Some(0) => serde_json::from_str::<Vec<RawPrReviewState>>(stdout)
            .map(|raws| raws.into_iter().map(PrReviewState::from).collect())
            .map_err(|err| GhError::Parse {
                command: "gh pr list".to_string(),
                message: err.to_string(),
            }),
        code => Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of one entry in `gh pr list --state all --json
/// number,headRefName,headRefOid,state,updatedAt` output, for deserialization only;
/// [`PrSummary`] is the flattened shape callers use.
#[derive(Debug, Deserialize)]
struct RawPrListAllEntry {
    number: u64,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
    #[serde(rename = "headRefOid", default)]
    head_ref_oid: String,
    #[serde(rename = "baseRefName", default)]
    base_ref_name: String,
    state: String,
    #[serde(rename = "updatedAt")]
    updated_at: String,
}

/// Interpret the result of a `gh pr list --state all --json
/// number,headRefName,headRefOid,baseRefName,state,updatedAt` invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. `gh` reports `state`
/// as `OPEN`, `CLOSED`, or `MERGED` directly, same as
/// [`interpret_pr_state_output`], so no other field is needed to classify
/// [`PrLifecycle`].
fn interpret_pr_list_all_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Vec<PrSummary>, GhError> {
    match exit_code {
        Some(0) => serde_json::from_str::<Vec<RawPrListAllEntry>>(stdout)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| PrSummary {
                        number: entry.number,
                        head_ref_name: entry.head_ref_name,
                        head_ref_oid: entry.head_ref_oid,
                        base_ref_name: entry.base_ref_name,
                        lifecycle: lifecycle_from_state(&entry.state),
                        updated_at: entry.updated_at,
                    })
                    .collect()
            })
            .map_err(|err| GhError::Parse {
                command: "gh pr list".to_string(),
                message: err.to_string(),
            }),
        Some(code) => Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Interpret the result of a `gh pr view --json ...` invocation.
///
/// Pure over the exit code and captured stdout/stderr so parsing can be unit
/// tested without shelling out. `gh` exits non-zero with a "no pull requests
/// found" style message on stderr when the current branch has no PR; that
/// case is mapped to `Ok(None)` rather than an error. Any other non-zero
/// exit, or output that doesn't parse as [`PrInfo`], is an error.
fn interpret_pr_view_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Option<PrInfo>, GhError> {
    match exit_code {
        Some(0) => serde_json::from_str::<PrInfo>(stdout)
            .map(Some)
            .map_err(|err| GhError::Parse {
                command: "gh pr view".to_string(),
                message: err.to_string(),
            }),
        Some(_) if no_pr_found(stderr) => Ok(None),
        Some(code) => Err(GhError::Command {
            command: "gh pr view".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh pr view".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Whether `gh`'s stderr indicates there is no pull request for the current
/// branch.
fn no_pr_found(stderr: &str) -> bool {
    stderr.to_lowercase().contains("no pull requests found")
}

/// Build the argument list for `gh pr create --title ... --body ... [--base ...]`.
fn pr_create_args(req: &PrCreateRequest) -> Vec<String> {
    let mut args = vec![
        "pr".to_string(),
        "create".to_string(),
        "--title".to_string(),
        req.title.clone(),
        "--body".to_string(),
        req.body.clone(),
    ];
    if let Some(base) = &req.base {
        args.push("--base".to_string());
        args.push(base.clone());
    }
    args
}

/// Interpret the result of a `gh pr create ...` invocation.
///
/// Pure over the exit code and captured stderr; the created PR's fields are
/// not parsed from this command's output, so only success/failure matters
/// here.
fn interpret_pr_create_output(exit_code: Option<i32>, stderr: &str) -> Result<(), GhError> {
    interpret_success_or_command_error("gh pr create", exit_code, stderr)
}

/// Build the argument list for `gh pr edit <number> [--title ...] [--body ...]`.
fn pr_edit_args(number: u64, req: &PrEditRequest) -> Vec<String> {
    let mut args = vec!["pr".to_string(), "edit".to_string(), number.to_string()];
    if let Some(title) = &req.title {
        args.push("--title".to_string());
        args.push(title.clone());
    }
    if let Some(body) = &req.body {
        args.push("--body".to_string());
        args.push(body.clone());
    }
    args
}

/// The `gh` arguments for [`GhCli::pr_edit_base`].
fn pr_edit_base_args(number: u64, base: &str) -> Vec<String> {
    vec![
        "pr".to_string(),
        "edit".to_string(),
        number.to_string(),
        "--base".to_string(),
        base.to_string(),
    ]
}

/// Interpret the result of a `gh pr edit ...` invocation.
///
/// Pure over the exit code and captured stderr, for the same reasons as
/// [`interpret_pr_create_output`].
fn interpret_pr_edit_output(exit_code: Option<i32>, stderr: &str) -> Result<(), GhError> {
    interpret_success_or_command_error("gh pr edit", exit_code, stderr)
}

/// Interpret the result of a `gh pr comment ...` invocation.
///
/// Pure over the exit code and captured stderr, for the same reasons as
/// [`interpret_pr_create_output`].
fn interpret_pr_comment_output(exit_code: Option<i32>, stderr: &str) -> Result<(), GhError> {
    interpret_success_or_command_error("gh pr comment", exit_code, stderr)
}

/// Shared success/failure interpretation for commands whose output carries
/// no information beyond "it worked": exit 0 is `Ok(())`, anything else is a
/// [`GhError::Command`] tagged with `command`.
fn interpret_success_or_command_error(
    command: &str,
    exit_code: Option<i32>,
    stderr: &str,
) -> Result<(), GhError> {
    match exit_code {
        Some(0) => Ok(()),
        Some(code) => Err(GhError::Command {
            command: command.to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: command.to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Interpret the result of a `git branch --show-current` invocation.
///
/// Pure over the exit code and captured stdout/stderr for the same
/// testability reasons as [`interpret_pr_view_output`].
fn interpret_current_branch_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<String, GhError> {
    match exit_code {
        Some(0) => Ok(stdout.trim().to_string()),
        Some(code) => Err(GhError::Command {
            command: "git branch --show-current".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "git branch --show-current".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of one label entry in `gh issue view`/`gh issue list --json
/// labels` output, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawIssueLabel {
    name: String,
}

/// Raw shape of one assignee entry in `gh issue view`/`gh issue list --json
/// assignees` output, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawIssueAssignee {
    login: String,
}

/// Raw shape of `gh issue view`/one entry of `gh issue list --json
/// {ISSUE_JSON_FIELDS}` output, for deserialization only; [`IssueInfo`] is
/// the flattened shape callers use.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawIssueView {
    number: u64,
    url: String,
    title: String,
    body: String,
    state: String,
    labels: Vec<RawIssueLabel>,
    assignees: Vec<RawIssueAssignee>,
}

impl From<RawIssueView> for IssueInfo {
    fn from(raw: RawIssueView) -> Self {
        IssueInfo {
            number: raw.number,
            url: raw.url,
            title: raw.title,
            body: raw.body,
            state: if raw.state.eq_ignore_ascii_case("closed") {
                IssueState::Closed
            } else {
                IssueState::Open
            },
            labels: raw.labels.into_iter().map(|label| label.name).collect(),
            assignees: raw
                .assignees
                .into_iter()
                .map(|assignee| assignee.login)
                .collect(),
        }
    }
}

/// Interpret the result of a `gh issue view <number> -R <repo> --json
/// {ISSUE_JSON_FIELDS}` invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. Unlike
/// [`GhCli::pr_view`], there is no "not found" tolerance here: a missing
/// issue number is always an error, since (unlike a branch's PR) an issue
/// number is always supplied explicitly by the caller and "not found" is
/// exactly as much a caller mistake as any other non-zero exit.
fn interpret_issue_view_output(
    command: &str,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<IssueInfo, GhError> {
    match exit_code {
        Some(0) => serde_json::from_str::<RawIssueView>(stdout)
            .map(IssueInfo::from)
            .map_err(|err| GhError::Parse {
                command: command.to_string(),
                message: err.to_string(),
            }),
        Some(code) => Err(GhError::Command {
            command: command.to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: command.to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Build the argument list for `gh issue list -R <repo> --state ... --limit
/// ... [--label ...] [--assignee ...] --json {ISSUE_JSON_FIELDS}`.
fn issue_list_args(repo: &str, filter: &IssueListFilter) -> Vec<String> {
    let mut args = vec![
        "issue".to_string(),
        "list".to_string(),
        "-R".to_string(),
        repo.to_string(),
        "--state".to_string(),
        filter.state.as_gh_arg().to_string(),
        "--limit".to_string(),
        filter.limit.to_string(),
        "--json".to_string(),
        ISSUE_JSON_FIELDS.to_string(),
    ];
    if !filter.labels.is_empty() {
        args.push("--label".to_string());
        args.push(filter.labels.join(","));
    }
    if let Some(assignee) = &filter.assignee {
        args.push("--assignee".to_string());
        args.push(assignee.clone());
    }
    args
}

/// Interpret the result of a `gh issue list ...` invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`].
fn interpret_issue_list_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Vec<IssueInfo>, GhError> {
    match exit_code {
        Some(0) => serde_json::from_str::<Vec<RawIssueView>>(stdout)
            .map(|entries| entries.into_iter().map(IssueInfo::from).collect())
            .map_err(|err| GhError::Parse {
                command: "gh issue list".to_string(),
                message: err.to_string(),
            }),
        Some(code) => Err(GhError::Command {
            command: "gh issue list".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh issue list".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Build the argument list for `gh issue create -R <repo> --title ... --body
/// ... [--label ...] [--assignee ...]`.
fn issue_create_args(repo: &str, req: &IssueCreateRequest) -> Vec<String> {
    let mut args = vec![
        "issue".to_string(),
        "create".to_string(),
        "-R".to_string(),
        repo.to_string(),
        "--title".to_string(),
        req.title.clone(),
        "--body".to_string(),
        req.body.clone(),
    ];
    if !req.labels.is_empty() {
        args.push("--label".to_string());
        args.push(req.labels.join(","));
    }
    if !req.assignees.is_empty() {
        args.push("--assignee".to_string());
        args.push(req.assignees.join(","));
    }
    args
}

/// Extract an issue number from a `gh issue create`-printed URL
/// (`https://github.com/<owner>/<repo>/issues/<number>`).
///
/// Pure so it can be unit tested without shelling out. Returns `None` if the
/// last path segment isn't a valid number (a URL shape `gh` isn't expected
/// to ever actually produce, but this avoids a panic if it somehow did).
fn parse_issue_number_from_url(url: &str) -> Option<u64> {
    url.trim().rsplit('/').next()?.parse().ok()
}

/// Interpret the result of a `gh issue create ...` invocation, returning the
/// created issue's number.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. Unlike [`GhCli::pr_create`]
/// (which re-resolves the PR via `pr_view` against the current branch),
/// there is no "current issue" to look up by ambient state, so the number is
/// parsed directly out of the URL `gh issue create` prints to stdout on
/// success (see [`parse_issue_number_from_url`]).
fn interpret_issue_create_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<u64, GhError> {
    match exit_code {
        Some(0) => parse_issue_number_from_url(stdout).ok_or_else(|| GhError::Parse {
            command: "gh issue create".to_string(),
            message: format!("could not parse an issue number out of {stdout:?}"),
        }),
        Some(code) => Err(GhError::Command {
            command: "gh issue create".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh issue create".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Build the argument list for `gh issue edit <number> -R <repo>
/// [--add-label ...] [--remove-label ...] [--add-assignee ...]
/// [--remove-assignee ...] [--body ...]`, or `None` if `req` carries no
/// label/assignee/body change at all (in which case [`GhCli::issue_edit`]
/// skips this `gh` call entirely — `gh issue edit` errors if given no flags,
/// and a state-change-only edit is a legitimate, common request, e.g.
/// `Done`).
fn issue_edit_args(repo: &str, number: u64, req: &IssueEditRequest) -> Option<Vec<String>> {
    if req.add_labels.is_empty()
        && req.remove_labels.is_empty()
        && req.add_assignees.is_empty()
        && req.remove_assignees.is_empty()
        && req.body.is_none()
    {
        return None;
    }

    let mut args = vec![
        "issue".to_string(),
        "edit".to_string(),
        number.to_string(),
        "-R".to_string(),
        repo.to_string(),
    ];
    if !req.add_labels.is_empty() {
        args.push("--add-label".to_string());
        args.push(req.add_labels.join(","));
    }
    if !req.remove_labels.is_empty() {
        args.push("--remove-label".to_string());
        args.push(req.remove_labels.join(","));
    }
    if !req.add_assignees.is_empty() {
        args.push("--add-assignee".to_string());
        args.push(req.add_assignees.join(","));
    }
    if !req.remove_assignees.is_empty() {
        args.push("--remove-assignee".to_string());
        args.push(req.remove_assignees.join(","));
    }
    if let Some(body) = &req.body {
        args.push("--body".to_string());
        args.push(body.clone());
    }
    Some(args)
}

/// Raw shape of one issue node (`{number, title, state, url}`) inside
/// [`ISSUE_DEPENDENCIES_QUERY`]'s response, for deserialization only.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDependencyIssueNode {
    number: u64,
    title: String,
    state: String,
    url: String,
}

impl From<RawDependencyIssueNode> for IssueRef {
    fn from(raw: RawDependencyIssueNode) -> Self {
        IssueRef {
            number: raw.number,
            title: raw.title,
            state: if raw.state.eq_ignore_ascii_case("closed") {
                IssueState::Closed
            } else {
                IssueState::Open
            },
            url: raw.url,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawDependencyConnection {
    nodes: Vec<RawDependencyIssueNode>,
}

/// Raw shape of the `gh api graphql` response body for
/// [`ISSUE_DEPENDENCIES_QUERY`], for deserialization only.
#[derive(Debug, Deserialize)]
struct RawIssueDependenciesResponse {
    data: Option<RawIssueDependenciesData>,
}

#[derive(Debug, Deserialize)]
struct RawIssueDependenciesData {
    repository: Option<RawIssueDependenciesRepository>,
}

#[derive(Debug, Deserialize)]
struct RawIssueDependenciesRepository {
    issue: Option<RawIssueDependenciesIssue>,
}

#[derive(Debug, Deserialize)]
struct RawIssueDependenciesIssue {
    #[serde(rename = "blockedBy")]
    blocked_by: RawDependencyConnection,
    blocking: RawDependencyConnection,
    #[serde(default)]
    parent: Option<RawIssueParent>,
}

/// Raw shape of an issue's `parent { id number title repository {
/// nameWithOwner } }` selection, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawIssueParent {
    id: String,
    number: u64,
    title: String,
    repository: RawRepositoryName,
}

/// Raw shape of a `repository { nameWithOwner }` selection.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRepositoryName {
    name_with_owner: String,
}

impl From<RawIssueParent> for IssueParent {
    fn from(raw: RawIssueParent) -> Self {
        IssueParent {
            node_id: raw.id,
            repo: raw.repository.name_with_owner,
            number: raw.number,
            title: raw.title,
        }
    }
}

/// Interpret the result of a `gh api graphql ...` invocation running
/// [`ISSUE_DEPENDENCIES_QUERY`] for issue `number`.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. A null
/// `data.repository.issue` (issue not found) is a [`GhError::Parse`] naming
/// `number`, the same convention as [`interpret_review_threads_output`].
fn interpret_issue_dependencies_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    number: u64,
) -> Result<IssueDependencies, GhError> {
    match exit_code {
        Some(0) => {
            let response =
                serde_json::from_str::<RawIssueDependenciesResponse>(stdout).map_err(|err| {
                    GhError::Parse {
                        command: "gh api graphql".to_string(),
                        message: err.to_string(),
                    }
                })?;

            let issue = response
                .data
                .and_then(|data| data.repository)
                .and_then(|repo| repo.issue)
                .ok_or_else(|| GhError::Parse {
                    command: "gh api graphql".to_string(),
                    message: format!("issue #{number} not found"),
                })?;

            Ok(IssueDependencies {
                blocked_by: issue
                    .blocked_by
                    .nodes
                    .into_iter()
                    .map(IssueRef::from)
                    .collect(),
                blocking: issue
                    .blocking
                    .nodes
                    .into_iter()
                    .map(IssueRef::from)
                    .collect(),
                parent: issue.parent.map(IssueParent::from),
            })
        }
        Some(code) => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of one aliased `i<number>` field in
/// [`issues_blocked_by_query`]'s response, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawBlockedByIssue {
    #[serde(rename = "blockedBy")]
    blocked_by: RawDependencyConnection,
}

#[derive(Debug, Deserialize)]
struct RawIssuesBlockedByData {
    repository: Option<HashMap<String, Option<RawBlockedByIssue>>>,
}

#[derive(Debug, Deserialize)]
struct RawIssuesBlockedByResponse {
    data: Option<RawIssuesBlockedByData>,
}

/// Interpret the result of a `gh api graphql ...` invocation running
/// [`issues_blocked_by_query`], keyed by the issue number parsed back out of
/// each `i<number>` alias. A null aliased issue (listed moments ago, gone
/// now) is a [`GhError::Parse`] naming it rather than an empty entry: an
/// empty entry would read as "no blockers", the false-ready outcome
/// GitHub issue #62 forbids.
fn interpret_issues_blocked_by_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<HashMap<u64, Vec<IssueRef>>, GhError> {
    let parse_err = |message: String| GhError::Parse {
        command: "gh api graphql".to_string(),
        message,
    };
    match exit_code {
        Some(0) => {
            let response = serde_json::from_str::<RawIssuesBlockedByResponse>(stdout)
                .map_err(|err| parse_err(err.to_string()))?;
            let repository = response
                .data
                .and_then(|data| data.repository)
                .ok_or_else(|| parse_err("repository not found".to_string()))?;
            repository
                .into_iter()
                .map(|(alias, issue)| {
                    let number = alias
                        .strip_prefix('i')
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or_else(|| parse_err(format!("unexpected alias `{alias}`")))?;
                    let issue =
                        issue.ok_or_else(|| parse_err(format!("issue #{number} not found")))?;
                    let refs = issue
                        .blocked_by
                        .nodes
                        .into_iter()
                        .map(IssueRef::from)
                        .collect();
                    Ok((number, refs))
                })
                .collect()
        }
        code => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of one aliased `i<number>` field in
/// [`issues_dependencies_query`]'s response, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawBothDependenciesIssue {
    #[serde(rename = "blockedBy")]
    blocked_by: RawDependencyConnection,
    blocking: RawDependencyConnection,
}

#[derive(Debug, Deserialize)]
struct RawIssuesDependenciesData {
    repository: Option<HashMap<String, Option<RawBothDependenciesIssue>>>,
}

#[derive(Debug, Deserialize)]
struct RawIssuesDependenciesResponse {
    data: Option<RawIssuesDependenciesData>,
}

/// Interpret the result of a `gh api graphql ...` invocation running
/// [`issues_dependencies_query`], keyed by the issue number parsed back out
/// of each `i<number>` alias, with [`IssueDependencies::parent`] left
/// `None`. A null aliased issue is a [`GhError::Parse`] naming it, for the
/// same reason as [`interpret_issues_blocked_by_output`]: an empty entry
/// would read as "no dependencies".
fn interpret_issues_dependencies_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<HashMap<u64, IssueDependencies>, GhError> {
    let parse_err = |message: String| GhError::Parse {
        command: "gh api graphql".to_string(),
        message,
    };
    match exit_code {
        Some(0) => {
            let response = serde_json::from_str::<RawIssuesDependenciesResponse>(stdout)
                .map_err(|err| parse_err(err.to_string()))?;
            let repository = response
                .data
                .and_then(|data| data.repository)
                .ok_or_else(|| parse_err("repository not found".to_string()))?;
            repository
                .into_iter()
                .map(|(alias, issue)| {
                    let number = alias
                        .strip_prefix('i')
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or_else(|| parse_err(format!("unexpected alias `{alias}`")))?;
                    let issue =
                        issue.ok_or_else(|| parse_err(format!("issue #{number} not found")))?;
                    let to_refs = |connection: RawDependencyConnection| {
                        connection.nodes.into_iter().map(IssueRef::from).collect()
                    };
                    let deps = IssueDependencies {
                        blocked_by: to_refs(issue.blocked_by),
                        blocking: to_refs(issue.blocking),
                        parent: None,
                    };
                    Ok((number, deps))
                })
                .collect()
        }
        code => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of one aliased `issue(number: ...) { id }` field in
/// [`ISSUE_NODE_IDS_QUERY`]'s response, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawIssueNodeId {
    id: String,
}

#[derive(Debug, Deserialize)]
struct RawIssueNodeIdsRepository {
    blocker: Option<RawIssueNodeId>,
    blocked: Option<RawIssueNodeId>,
}

#[derive(Debug, Deserialize)]
struct RawIssueNodeIdsData {
    repository: Option<RawIssueNodeIdsRepository>,
}

/// Raw shape of the `gh api graphql` response body for
/// [`ISSUE_NODE_IDS_QUERY`], for deserialization only.
#[derive(Debug, Deserialize)]
struct RawIssueNodeIdsResponse {
    data: Option<RawIssueNodeIdsData>,
}

/// Raw shape of one aliased `i<number>` field in [`issues_parents_query`]'s
/// response, for deserialization only.
#[derive(Debug, Deserialize)]
struct RawParentOnlyIssue {
    parent: Option<RawIssueParent>,
}

#[derive(Debug, Deserialize)]
struct RawIssuesParentsData {
    repository: Option<HashMap<String, Option<RawParentOnlyIssue>>>,
}

#[derive(Debug, Deserialize)]
struct RawIssuesParentsResponse {
    data: Option<RawIssuesParentsData>,
}

/// Interpret the result of a `gh api graphql ...` invocation running
/// [`issues_parents_query`], keyed by the issue number parsed back out of
/// each `i<number>` alias. A null aliased issue is a [`GhError::Parse`]
/// naming it, as in [`interpret_issues_blocked_by_output`].
fn interpret_issues_parents_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<HashMap<u64, Option<IssueParent>>, GhError> {
    let parse_err = |message: String| GhError::Parse {
        command: "gh api graphql".to_string(),
        message,
    };
    match exit_code {
        Some(0) => {
            let response = serde_json::from_str::<RawIssuesParentsResponse>(stdout)
                .map_err(|err| parse_err(err.to_string()))?;
            let repository = response
                .data
                .and_then(|data| data.repository)
                .ok_or_else(|| parse_err("repository not found".to_string()))?;
            repository
                .into_iter()
                .map(|(alias, issue)| {
                    let number = alias
                        .strip_prefix('i')
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or_else(|| parse_err(format!("unexpected alias `{alias}`")))?;
                    let issue =
                        issue.ok_or_else(|| parse_err(format!("issue #{number} not found")))?;
                    Ok((number, issue.parent.map(IssueParent::from)))
                })
                .collect()
        }
        code => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of one `subIssues` node in [`SUB_ISSUES_QUERY`]'s response,
/// for deserialization only.
#[derive(Debug, Deserialize)]
struct RawSubIssueNode {
    number: u64,
    url: String,
    title: String,
    body: String,
    state: String,
    labels: RawNodes<RawIssueLabel>,
    assignees: RawNodes<RawIssueAssignee>,
    repository: RawRepositoryName,
}

/// A GraphQL connection's `{ nodes: [...] }` wrapper.
#[derive(Debug, Deserialize)]
struct RawNodes<T> {
    nodes: Vec<T>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSubIssuesIssue {
    sub_issues: RawNodes<RawSubIssueNode>,
}

#[derive(Debug, Deserialize)]
struct RawSubIssuesRepository {
    issue: Option<RawSubIssuesIssue>,
}

#[derive(Debug, Deserialize)]
struct RawSubIssuesData {
    repository: Option<RawSubIssuesRepository>,
}

#[derive(Debug, Deserialize)]
struct RawSubIssuesResponse {
    data: Option<RawSubIssuesData>,
}

impl From<RawSubIssueNode> for SubIssue {
    fn from(raw: RawSubIssueNode) -> Self {
        SubIssue {
            repo: raw.repository.name_with_owner,
            info: IssueInfo::from(RawIssueView {
                number: raw.number,
                url: raw.url,
                title: raw.title,
                body: raw.body,
                state: raw.state,
                labels: raw.labels.nodes,
                assignees: raw.assignees.nodes,
            }),
        }
    }
}

/// Interpret the result of a `gh api graphql ...` invocation running
/// [`SUB_ISSUES_QUERY`] for issue `number`. A null issue is a
/// [`GhError::Parse`] naming `number`, the same convention as
/// [`interpret_issue_dependencies_output`].
fn interpret_sub_issues_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    number: u64,
) -> Result<Vec<SubIssue>, GhError> {
    let parse_err = |message: String| GhError::Parse {
        command: "gh api graphql".to_string(),
        message,
    };
    match exit_code {
        Some(0) => {
            let response = serde_json::from_str::<RawSubIssuesResponse>(stdout)
                .map_err(|err| parse_err(err.to_string()))?;
            let issue = response
                .data
                .and_then(|data| data.repository)
                .and_then(|repo| repo.issue)
                .ok_or_else(|| parse_err(format!("issue #{number} not found")))?;
            Ok(issue
                .sub_issues
                .nodes
                .into_iter()
                .map(SubIssue::from)
                .collect())
        }
        code => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

#[derive(Debug, Deserialize)]
struct RawIssueNodeIdRepository {
    issue: Option<RawIssueNodeId>,
}

#[derive(Debug, Deserialize)]
struct RawIssueNodeIdData {
    repository: Option<RawIssueNodeIdRepository>,
}

/// Raw shape of the `gh api graphql` response body for
/// [`ISSUE_NODE_ID_QUERY`], for deserialization only.
#[derive(Debug, Deserialize)]
struct RawIssueNodeIdResponse {
    data: Option<RawIssueNodeIdData>,
}

/// Interpret the result of a `gh api graphql ...` invocation running
/// [`ISSUE_NODE_ID_QUERY`] for issue `number`, returning its node id. A
/// missing issue is a [`GhError::Parse`] naming `number`.
fn interpret_issue_node_id_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    number: u64,
) -> Result<String, GhError> {
    let parse_err = |message: String| GhError::Parse {
        command: "gh api graphql".to_string(),
        message,
    };
    match exit_code {
        Some(0) => serde_json::from_str::<RawIssueNodeIdResponse>(stdout)
            .map_err(|err| parse_err(err.to_string()))?
            .data
            .and_then(|data| data.repository)
            .and_then(|repo| repo.issue)
            .map(|issue| issue.id)
            .ok_or_else(|| parse_err(format!("issue #{number} not found"))),
        code => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: code,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Interpret the result of a `gh api graphql ...` invocation running
/// [`ISSUE_NODE_IDS_QUERY`] for `blocker_number`/`blocked_number`, returning
/// `(blocker_node_id, blocked_node_id)`.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_pr_view_output`]. Either issue missing
/// is a [`GhError::Parse`] naming both numbers, the same convention as
/// [`interpret_issue_dependencies_output`].
fn interpret_issue_node_ids_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    blocker_number: u64,
    blocked_number: u64,
) -> Result<(String, String), GhError> {
    match exit_code {
        Some(0) => {
            let response =
                serde_json::from_str::<RawIssueNodeIdsResponse>(stdout).map_err(|err| {
                    GhError::Parse {
                        command: "gh api graphql".to_string(),
                        message: err.to_string(),
                    }
                })?;

            let repository = response
                .data
                .and_then(|data| data.repository)
                .ok_or_else(|| GhError::Parse {
                    command: "gh api graphql".to_string(),
                    message: format!("issue #{blocker_number} or #{blocked_number} not found"),
                })?;

            let blocker = repository.blocker.ok_or_else(|| GhError::Parse {
                command: "gh api graphql".to_string(),
                message: format!("issue #{blocker_number} not found"),
            })?;
            let blocked = repository.blocked.ok_or_else(|| GhError::Parse {
                command: "gh api graphql".to_string(),
                message: format!("issue #{blocked_number} not found"),
            })?;

            Ok((blocker.id, blocked.id))
        }
        Some(code) => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// Raw shape of one entry in `gh api repos/{repo}/assignees` output, for
/// deserialization only.
#[derive(Debug, Deserialize)]
struct RawAssignee {
    login: String,
}

/// Interpret the result of a `gh api repos/{repo}/assignees` invocation.
///
/// Pure over the exit code and captured stdout/stderr, for the same
/// testability reasons as [`interpret_issue_view_output`].
fn interpret_repo_assignees_output(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Vec<String>, GhError> {
    match exit_code {
        Some(0) => {
            let assignees: Vec<RawAssignee> =
                serde_json::from_str(stdout).map_err(|err| GhError::Parse {
                    command: "gh api repos/{repo}/assignees".to_string(),
                    message: err.to_string(),
                })?;
            Ok(assignees.into_iter().map(|a| a.login).collect())
        }
        Some(code) => Err(GhError::Command {
            command: "gh api repos/{repo}/assignees".to_string(),
            exit_code: Some(code),
            stderr: stderr.trim().to_string(),
        }),
        None => Err(GhError::Command {
            command: "gh api repos/{repo}/assignees".to_string(),
            exit_code: None,
            stderr: stderr.trim().to_string(),
        }),
    }
}

/// A [`GhCli`] test double: returns canned results and records the
/// `pr_create`/`pr_edit` calls made against it, for use by tests (including
/// later ticketing-flow tests) that don't want to shell out to a real `gh`.
///
/// This is a plain public struct (not `#[cfg(test)]`-gated) so other test
/// code in the crate can depend on it directly.
pub struct FakeGhCli {
    pr_view_result: RefCell<Result<Option<PrInfo>, GhError>>,
    current_branch_result: RefCell<Result<String, GhError>>,
    pr_create_result: RefCell<Result<PrInfo, GhError>>,
    pr_edit_result: RefCell<Result<(), GhError>>,
    pr_comment_result: RefCell<Result<(), GhError>>,
    pr_create_calls: RefCell<Vec<PrCreateRequest>>,
    pr_edit_calls: RefCell<Vec<(u64, PrEditRequest)>>,
    pr_edit_base_result: RefCell<Result<(), GhError>>,
    pr_edit_base_calls: RefCell<Vec<(PathBuf, u64, String)>>,
    pr_comment_calls: RefCell<Vec<(u64, String)>>,
    review_threads_results: RefCell<HashMap<u64, Result<Vec<ReviewThread>, GhError>>>,
    review_threads_calls: RefCell<Vec<u64>>,
    pr_reviews_results: RefCell<HashMap<u64, Result<Vec<PrReview>, GhError>>>,
    pr_reviews_calls: RefCell<Vec<u64>>,
    pr_state_results: RefCell<HashMap<u64, Result<PrLifecycle, GhError>>>,
    pr_state_calls: RefCell<Vec<u64>>,
    pr_state_for_branch_results: RefCell<HashMap<String, Result<PrLifecycle, GhError>>>,
    pr_state_for_branch_calls: RefCell<Vec<String>>,
    pr_checks_results: RefCell<HashMap<u64, Result<PrChecks, GhError>>>,
    pr_checks_sequences: RefCell<HashMap<u64, Vec<Result<PrChecks, GhError>>>>,
    pr_checks_calls: RefCell<Vec<u64>>,
    commit_checks_results: RefCell<HashMap<String, Result<CommitChecks, GhError>>>,
    commit_checks_calls: RefCell<Vec<String>>,
    run_failed_log_results: RefCell<HashMap<u64, Result<String, GhError>>>,
    job_failed_log_results: RefCell<HashMap<u64, Result<String, GhError>>>,
    job_failed_log_calls: RefCell<Vec<u64>>,
    run_failed_log_calls: RefCell<Vec<u64>>,
    commit_pulls_results: RefCell<HashMap<String, Result<Vec<CommitPull>, GhError>>>,
    commit_pulls_calls: RefCell<Vec<String>>,
    finding_details_results: RefCell<HashMap<u64, Result<Vec<FindingDetail>, GhError>>>,
    finding_details_calls: RefCell<Vec<u64>>,
    full_threads_results: RefCell<HashMap<u64, Result<PrReviewThreads, GhError>>>,
    full_threads_calls: RefCell<Vec<u64>>,
    resolve_thread_result: RefCell<Result<(), GhError>>,
    resolve_thread_calls: RefCell<Vec<(String, String)>>,
    pr_list_result: RefCell<Result<Vec<PrInfo>, GhError>>,
    pr_list_calls: RefCell<Vec<PathBuf>>,
    pr_list_bounded_result: RefCell<Option<Result<Vec<PrInfo>, GhError>>>,
    pr_list_bounded_calls: RefCell<Vec<PathBuf>>,
    pr_list_review_state_result: RefCell<Result<Vec<PrReviewState>, GhError>>,
    pr_list_review_state_calls: RefCell<Vec<PathBuf>>,
    current_user_login_result: RefCell<Result<Option<String>, GhError>>,
    pr_url_for_branch_result: RefCell<Result<Option<String>, GhError>>,
    pr_url_for_branch_calls: RefCell<Vec<String>>,
    pr_list_all_result: RefCell<Result<Vec<PrSummary>, GhError>>,
    pr_list_all_calls: RefCell<Vec<PathBuf>>,
    pr_list_merged_into_results: RefCell<HashMap<String, Result<Vec<PrInfo>, GhError>>>,
    pr_list_merged_into_calls: RefCell<Vec<(PathBuf, String)>>,
    pr_merge_result: RefCell<Result<(), GhError>>,
    pr_merge_sequence: RefCell<std::collections::VecDeque<Result<(), GhError>>>,
    pr_merge_calls: RefCell<Vec<(PathBuf, u64)>>,
    repo_merge_method_result: RefCell<Result<Option<RepoMergeMethod>, GhError>>,
    issue_view_results: RefCell<HashMap<u64, Result<IssueInfo, GhError>>>,
    issue_view_calls: RefCell<Vec<(String, u64)>>,
    issue_list_result: RefCell<Result<Vec<IssueInfo>, GhError>>,
    issue_list_calls: RefCell<Vec<(String, IssueListFilter)>>,
    issue_create_result: RefCell<Result<IssueInfo, GhError>>,
    issue_create_calls: RefCell<Vec<(String, IssueCreateRequest)>>,
    issue_edit_result: RefCell<Result<(), GhError>>,
    issue_edit_calls: RefCell<Vec<(String, u64, IssueEditRequest)>>,
    issue_comment_result: RefCell<Result<(), GhError>>,
    issue_comment_calls: RefCell<Vec<(String, u64, String)>>,
    issue_dependencies_results: RefCell<HashMap<u64, Result<IssueDependencies, GhError>>>,
    issue_dependencies_calls: RefCell<Vec<(String, u64)>>,
    /// Per-issue `blockedBy` results for `issues_blocked_by`; unconfigured
    /// numbers read as unblocked.
    issues_blocked_by_results: RefCell<HashMap<u64, Vec<IssueRef>>>,
    /// When set, `issues_blocked_by` fails with this instead.
    issues_blocked_by_error: RefCell<Option<GhError>>,
    /// Every `(repo, numbers)` passed to `issues_blocked_by`.
    issues_blocked_by_calls: RefCell<Vec<(String, Vec<u64>)>>,
    /// Per-issue results for `issues_dependencies`; unconfigured numbers
    /// have no dependencies.
    issues_dependencies_results: RefCell<HashMap<u64, IssueDependencies>>,
    /// When set, `issues_dependencies` fails with this instead.
    issues_dependencies_error: RefCell<Option<GhError>>,
    /// Every `(repo, numbers)` passed to `issues_dependencies`.
    issues_dependencies_calls: RefCell<Vec<(String, Vec<u64>)>>,
    create_issue_dependency_result: RefCell<Result<(), GhError>>,
    create_issue_dependency_calls: RefCell<Vec<(String, u64, u64)>>,
    delete_issue_dependency_result: RefCell<Result<(), GhError>>,
    delete_issue_dependency_calls: RefCell<Vec<(String, u64, u64)>>,
    /// Per-issue parents for `issues_parents`; unconfigured numbers have
    /// none.
    issues_parents_results: RefCell<HashMap<u64, IssueParent>>,
    /// When set, `issues_parents` fails with this instead.
    issues_parents_error: RefCell<Option<GhError>>,
    issues_parents_calls: RefCell<Vec<(String, Vec<u64>)>>,
    sub_issues_results: RefCell<HashMap<u64, Vec<SubIssue>>>,
    sub_issues_calls: RefCell<Vec<(String, u64)>>,
    add_sub_issue_result: RefCell<Result<(), GhError>>,
    add_sub_issue_calls: RefCell<Vec<(String, u64, u64)>>,
    remove_sub_issue_result: RefCell<Result<(), GhError>>,
    remove_sub_issue_calls: RefCell<Vec<(String, u64, IssueParent)>>,
    repo_assignees_result: RefCell<Result<Vec<String>, GhError>>,
    repo_assignees_calls: RefCell<Vec<String>>,
    label_create_result: RefCell<Result<(), GhError>>,
    label_create_calls: RefCell<Vec<(String, String, String, String)>>,
}

impl Default for FakeGhCli {
    /// A fake with no PR for the current branch, on branch `main`, and
    /// `pr_create`/`pr_edit` succeeding trivially. Override with the
    /// `with_*` builders as needed.
    fn default() -> Self {
        Self {
            pr_view_result: RefCell::new(Ok(None)),
            current_branch_result: RefCell::new(Ok("main".to_string())),
            pr_create_result: RefCell::new(Ok(PrInfo {
                number: 0,
                url: String::new(),
                title: String::new(),
                body: String::new(),
                head_ref_name: String::new(),
                base_ref_name: "main".to_string(),
            })),
            pr_edit_result: RefCell::new(Ok(())),
            pr_comment_result: RefCell::new(Ok(())),
            pr_create_calls: RefCell::new(Vec::new()),
            pr_edit_calls: RefCell::new(Vec::new()),
            pr_edit_base_result: RefCell::new(Ok(())),
            pr_edit_base_calls: RefCell::new(Vec::new()),
            pr_comment_calls: RefCell::new(Vec::new()),
            review_threads_results: RefCell::new(HashMap::new()),
            review_threads_calls: RefCell::new(Vec::new()),
            pr_reviews_results: RefCell::new(HashMap::new()),
            pr_reviews_calls: RefCell::new(Vec::new()),
            pr_state_results: RefCell::new(HashMap::new()),
            pr_state_calls: RefCell::new(Vec::new()),
            pr_state_for_branch_results: RefCell::new(HashMap::new()),
            pr_state_for_branch_calls: RefCell::new(Vec::new()),
            pr_checks_results: RefCell::new(HashMap::new()),
            pr_checks_sequences: RefCell::new(HashMap::new()),
            pr_checks_calls: RefCell::new(Vec::new()),
            commit_checks_results: RefCell::new(HashMap::new()),
            commit_checks_calls: RefCell::new(Vec::new()),
            run_failed_log_results: RefCell::new(HashMap::new()),
            run_failed_log_calls: RefCell::new(Vec::new()),
            commit_pulls_results: RefCell::new(HashMap::new()),
            commit_pulls_calls: RefCell::new(Vec::new()),
            job_failed_log_results: RefCell::new(HashMap::new()),
            job_failed_log_calls: RefCell::new(Vec::new()),
            finding_details_results: RefCell::new(HashMap::new()),
            finding_details_calls: RefCell::new(Vec::new()),
            full_threads_results: RefCell::new(HashMap::new()),
            full_threads_calls: RefCell::new(Vec::new()),
            resolve_thread_result: RefCell::new(Ok(())),
            resolve_thread_calls: RefCell::new(Vec::new()),
            pr_list_result: RefCell::new(Ok(Vec::new())),
            pr_list_calls: RefCell::new(Vec::new()),
            pr_list_bounded_result: RefCell::new(None),
            pr_merge_result: RefCell::new(Ok(())),
            pr_merge_sequence: RefCell::new(std::collections::VecDeque::new()),
            pr_merge_calls: RefCell::new(Vec::new()),
            repo_merge_method_result: RefCell::new(Ok(Some(RepoMergeMethod::Squash))),
            pr_list_bounded_calls: RefCell::new(Vec::new()),
            pr_list_review_state_result: RefCell::new(Ok(Vec::new())),
            pr_list_review_state_calls: RefCell::new(Vec::new()),
            current_user_login_result: RefCell::new(Ok(None)),
            pr_url_for_branch_result: RefCell::new(Ok(None)),
            pr_url_for_branch_calls: RefCell::new(Vec::new()),
            pr_list_all_result: RefCell::new(Ok(Vec::new())),
            pr_list_all_calls: RefCell::new(Vec::new()),
            pr_list_merged_into_results: RefCell::new(HashMap::new()),
            pr_list_merged_into_calls: RefCell::new(Vec::new()),
            issue_view_results: RefCell::new(HashMap::new()),
            issue_view_calls: RefCell::new(Vec::new()),
            issue_list_result: RefCell::new(Ok(Vec::new())),
            issue_list_calls: RefCell::new(Vec::new()),
            issue_create_result: RefCell::new(Ok(IssueInfo {
                number: 0,
                url: String::new(),
                title: String::new(),
                body: String::new(),
                state: IssueState::Open,
                labels: Vec::new(),
                assignees: Vec::new(),
            })),
            issue_create_calls: RefCell::new(Vec::new()),
            issue_edit_result: RefCell::new(Ok(())),
            issue_edit_calls: RefCell::new(Vec::new()),
            issue_comment_result: RefCell::new(Ok(())),
            issue_comment_calls: RefCell::new(Vec::new()),
            issue_dependencies_results: RefCell::new(HashMap::new()),
            issue_dependencies_calls: RefCell::new(Vec::new()),
            issues_blocked_by_results: RefCell::new(HashMap::new()),
            issues_blocked_by_error: RefCell::new(None),
            issues_blocked_by_calls: RefCell::new(Vec::new()),
            issues_dependencies_results: RefCell::new(HashMap::new()),
            issues_dependencies_error: RefCell::new(None),
            issues_dependencies_calls: RefCell::new(Vec::new()),
            create_issue_dependency_result: RefCell::new(Ok(())),
            create_issue_dependency_calls: RefCell::new(Vec::new()),
            delete_issue_dependency_result: RefCell::new(Ok(())),
            delete_issue_dependency_calls: RefCell::new(Vec::new()),
            issues_parents_results: RefCell::new(HashMap::new()),
            issues_parents_error: RefCell::new(None),
            issues_parents_calls: RefCell::new(Vec::new()),
            sub_issues_results: RefCell::new(HashMap::new()),
            sub_issues_calls: RefCell::new(Vec::new()),
            add_sub_issue_result: RefCell::new(Ok(())),
            add_sub_issue_calls: RefCell::new(Vec::new()),
            remove_sub_issue_result: RefCell::new(Ok(())),
            remove_sub_issue_calls: RefCell::new(Vec::new()),
            repo_assignees_result: RefCell::new(Ok(Vec::new())),
            repo_assignees_calls: RefCell::new(Vec::new()),
            label_create_result: RefCell::new(Ok(())),
            label_create_calls: RefCell::new(Vec::new()),
        }
    }
}

impl FakeGhCli {
    /// Create a fake with the default canned results (see [`Default`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the result `pr_view` will return.
    pub fn with_pr_view(self, result: Result<Option<PrInfo>, GhError>) -> Self {
        *self.pr_view_result.borrow_mut() = result;
        self
    }

    /// Set the result `current_branch` will return.
    pub fn with_current_branch(self, result: Result<String, GhError>) -> Self {
        *self.current_branch_result.borrow_mut() = result;
        self
    }

    /// Set the result `pr_create` will return.
    pub fn with_pr_create_result(self, result: Result<PrInfo, GhError>) -> Self {
        *self.pr_create_result.borrow_mut() = result;
        self
    }

    /// Set the result `pr_edit` will return.
    pub fn with_pr_edit_result(self, result: Result<(), GhError>) -> Self {
        *self.pr_edit_result.borrow_mut() = result;
        self
    }

    /// The requests passed to `pr_create`, in call order.
    pub fn pr_create_calls(&self) -> Vec<PrCreateRequest> {
        self.pr_create_calls.borrow().clone()
    }

    /// The `(number, request)` pairs passed to `pr_edit`, in call order.
    pub fn pr_edit_calls(&self) -> Vec<(u64, PrEditRequest)> {
        self.pr_edit_calls.borrow().clone()
    }

    /// Set the result `pr_edit_base` will return (default `Ok(())`).
    pub fn with_pr_edit_base_result(self, result: Result<(), GhError>) -> Self {
        *self.pr_edit_base_result.borrow_mut() = result;
        self
    }

    /// The `(dir, number, base)` arguments passed to `pr_edit_base`, in
    /// call order.
    pub fn pr_edit_base_calls(&self) -> Vec<(PathBuf, u64, String)> {
        self.pr_edit_base_calls.borrow().clone()
    }

    /// Set the result `pr_comment` will return.
    pub fn with_pr_comment_result(self, result: Result<(), GhError>) -> Self {
        *self.pr_comment_result.borrow_mut() = result;
        self
    }

    /// The `(number, body)` pairs passed to `pr_comment`, in call order.
    pub fn pr_comment_calls(&self) -> Vec<(u64, String)> {
        self.pr_comment_calls.borrow().clone()
    }

    /// Set the result `pr_review_threads` will return for pull request
    /// `number`.
    ///
    /// A PR number with no configured result returns `Ok(vec![])`, mirroring
    /// how [`FakeGhCli::default`] treats unconfigured queries as trivially
    /// empty rather than erroring.
    pub fn with_review_threads(
        self,
        number: u64,
        result: Result<Vec<ReviewThread>, GhError>,
    ) -> Self {
        self.review_threads_results
            .borrow_mut()
            .insert(number, result);
        self
    }

    /// The pull request numbers passed to `pr_review_threads`, in call order.
    pub fn pr_review_threads_calls(&self) -> Vec<u64> {
        self.review_threads_calls.borrow().clone()
    }

    /// Set the result `pr_reviews` will return for pull request `number`.
    ///
    /// A PR number with no configured result returns `Ok(vec![])`, mirroring
    /// [`FakeGhCli::with_review_threads`]'s unconfigured-is-trivially-empty
    /// convention.
    pub fn with_pr_reviews(self, number: u64, result: Result<Vec<PrReview>, GhError>) -> Self {
        self.pr_reviews_results.borrow_mut().insert(number, result);
        self
    }

    /// The pull request numbers passed to `pr_reviews`, in call order.
    pub fn pr_reviews_calls(&self) -> Vec<u64> {
        self.pr_reviews_calls.borrow().clone()
    }

    /// Set the result `pr_state` will return for pull request `number`.
    ///
    /// A PR number with no configured result returns `Ok(PrLifecycle::Open)`
    /// — an unconfigured PR is trivially still open, the same "nothing
    /// interesting configured" default other Fake lookups use.
    pub fn with_pr_state(self, number: u64, result: Result<PrLifecycle, GhError>) -> Self {
        self.pr_state_results.borrow_mut().insert(number, result);
        self
    }

    /// The pull request numbers passed to `pr_state`, in call order.
    pub fn pr_state_calls(&self) -> Vec<u64> {
        self.pr_state_calls.borrow().clone()
    }

    /// Set the result `pr_state_for_branch` will return for `branch`. An
    /// unconfigured branch returns `Ok(PrLifecycle::Open)`, like
    /// [`FakeGhCli::with_pr_state`].
    pub fn with_pr_state_for_branch(
        self,
        branch: &str,
        result: Result<PrLifecycle, GhError>,
    ) -> Self {
        self.pr_state_for_branch_results
            .borrow_mut()
            .insert(branch.to_string(), result);
        self
    }

    /// The branches passed to `pr_state_for_branch`, in call order.
    pub fn pr_state_for_branch_calls(&self) -> Vec<String> {
        self.pr_state_for_branch_calls.borrow().clone()
    }

    /// Set the result `pr_checks` will return for pull request `number`.
    ///
    /// A PR number with no configured result returns an open PR with an
    /// empty head SHA and no checks, the same "nothing interesting
    /// configured" default as [`FakeGhCli::with_pr_state`].
    pub fn with_pr_checks(self, number: u64, result: Result<PrChecks, GhError>) -> Self {
        self.pr_checks_results.borrow_mut().insert(number, result);
        self
    }

    /// Set the results successive `pr_checks` calls return for pull request
    /// `number`, in order; the last one repeats once the rest are used up.
    /// Takes precedence over [`FakeGhCli::with_pr_checks`]. Models checks
    /// that move from pending to finished while `tm merge` polls them.
    pub fn with_pr_checks_sequence(
        self,
        number: u64,
        sequence: Vec<Result<PrChecks, GhError>>,
    ) -> Self {
        self.pr_checks_sequences
            .borrow_mut()
            .insert(number, sequence);
        self
    }

    /// The pull request numbers passed to `pr_checks`, in call order.
    pub fn pr_checks_calls(&self) -> Vec<u64> {
        self.pr_checks_calls.borrow().clone()
    }

    /// Set the result `commit_checks` will return for `git_ref`.
    ///
    /// A ref with no configured result returns a commit with an empty SHA
    /// and no checks, which reads as green.
    pub fn with_commit_checks(self, git_ref: &str, result: Result<CommitChecks, GhError>) -> Self {
        self.commit_checks_results
            .borrow_mut()
            .insert(git_ref.to_string(), result);
        self
    }

    /// The refs passed to `commit_checks`, in call order.
    pub fn commit_checks_calls(&self) -> Vec<String> {
        self.commit_checks_calls.borrow().clone()
    }

    /// Set the result `run_failed_log` will return for Actions run `run_id`.
    ///
    /// A run id with no configured result returns `Ok(String::new())`, an
    /// empty log.
    pub fn with_run_failed_log(self, run_id: u64, result: Result<String, GhError>) -> Self {
        self.run_failed_log_results
            .borrow_mut()
            .insert(run_id, result);
        self
    }

    /// The run ids passed to `run_failed_log`, in call order.
    pub fn run_failed_log_calls(&self) -> Vec<u64> {
        self.run_failed_log_calls.borrow().clone()
    }

    /// Set the result `commit_pulls` will return for commit `sha`.
    ///
    /// A sha with no configured result returns `Ok(vec![])`.
    pub fn with_commit_pulls(self, sha: &str, result: Result<Vec<CommitPull>, GhError>) -> Self {
        self.commit_pulls_results
            .borrow_mut()
            .insert(sha.to_string(), result);
        self
    }

    /// The shas passed to `commit_pulls`, in call order.
    pub fn commit_pulls_calls(&self) -> Vec<String> {
        self.commit_pulls_calls.borrow().clone()
    }

    /// Set the result `job_failed_log` will return for Actions job `job_id`.
    ///
    /// A job id with no configured result returns `Ok(String::new())`, an
    /// empty log.
    pub fn with_job_failed_log(self, job_id: u64, result: Result<String, GhError>) -> Self {
        self.job_failed_log_results
            .borrow_mut()
            .insert(job_id, result);
        self
    }

    /// The job ids passed to `job_failed_log`, in call order.
    pub fn job_failed_log_calls(&self) -> Vec<u64> {
        self.job_failed_log_calls.borrow().clone()
    }

    /// Set the result `pr_bot_finding_details` will return for pull request
    /// `number`.
    ///
    /// A PR number with no configured result returns `Ok(vec![])`, mirroring
    /// [`FakeGhCli::with_review_threads`]'s unconfigured-is-trivially-empty
    /// convention.
    pub fn with_pr_bot_finding_details(
        self,
        number: u64,
        result: Result<Vec<FindingDetail>, GhError>,
    ) -> Self {
        self.finding_details_results
            .borrow_mut()
            .insert(number, result);
        self
    }

    /// The pull request numbers passed to `pr_bot_finding_details`, in call
    /// order.
    pub fn pr_bot_finding_details_calls(&self) -> Vec<u64> {
        self.finding_details_calls.borrow().clone()
    }

    /// Set the result `pr_review_threads_full` will return for pull request
    /// `number`. An unconfigured number returns no threads and no author.
    pub fn with_pr_review_threads_full(
        self,
        number: u64,
        result: Result<PrReviewThreads, GhError>,
    ) -> Self {
        self.full_threads_results
            .borrow_mut()
            .insert(number, result);
        self
    }

    /// The pull request numbers passed to `pr_review_threads_full`, in call
    /// order.
    pub fn pr_review_threads_full_calls(&self) -> Vec<u64> {
        self.full_threads_calls.borrow().clone()
    }

    /// Set the result every `reply_and_resolve_thread` call returns.
    pub fn with_reply_and_resolve_thread(self, result: Result<(), GhError>) -> Self {
        *self.resolve_thread_result.borrow_mut() = result;
        self
    }

    /// Every `(thread_id, body)` passed to `reply_and_resolve_thread`, in
    /// call order.
    pub fn reply_and_resolve_thread_calls(&self) -> Vec<(String, String)> {
        self.resolve_thread_calls.borrow().clone()
    }

    /// Set the result `pr_list` will return.
    pub fn with_pr_list(self, result: Result<Vec<PrInfo>, GhError>) -> Self {
        *self.pr_list_result.borrow_mut() = result;
        self
    }

    /// The `dir` arguments passed to `pr_list`, in call order — lets a test
    /// assert the resolved repo root (not the test process's cwd) is what
    /// gets passed, same rationale as [`FakeGhCli::pr_list_all_calls`].
    pub fn pr_list_calls(&self) -> Vec<PathBuf> {
        self.pr_list_calls.borrow().clone()
    }

    /// Set the result `pr_list_bounded` will return, e.g.
    /// `Err(GhError::Timeout { .. })` to simulate the board's `o`-key lookup
    /// timing out. Unconfigured (the default), `pr_list_bounded` delegates to
    /// whatever `pr_list_result` is set to, mirroring [`FakeGhCli::pr_list`]'s
    /// success case for tests that don't care about the timeout path.
    pub fn with_pr_list_bounded(self, result: Result<Vec<PrInfo>, GhError>) -> Self {
        *self.pr_list_bounded_result.borrow_mut() = Some(result);
        self
    }

    /// Set the result `pr_merge` will return. Unconfigured, `pr_merge`
    /// succeeds trivially.
    pub fn with_pr_merge_result(self, result: Result<(), GhError>) -> Self {
        *self.pr_merge_result.borrow_mut() = result;
        self
    }

    /// Configure `pr_merge` to return each element of `sequence` in order,
    /// one per call, repeating the last element once exhausted. Takes
    /// precedence over [`Self::with_pr_merge_result`]; lets a test reject a
    /// merge for a stale base and then accept the retry.
    pub fn with_pr_merge_sequence(self, sequence: Vec<Result<(), GhError>>) -> Self {
        assert!(
            !sequence.is_empty(),
            "with_pr_merge_sequence requires a non-empty sequence"
        );
        *self.pr_merge_sequence.borrow_mut() = sequence.into();
        self
    }

    /// Set the result `repo_merge_method` will return. Unconfigured, it
    /// reports [`RepoMergeMethod::Squash`].
    pub fn with_repo_merge_method_result(
        self,
        result: Result<Option<RepoMergeMethod>, GhError>,
    ) -> Self {
        *self.repo_merge_method_result.borrow_mut() = result;
        self
    }

    /// The `(dir, number)` arguments passed to `pr_merge`, in call order.
    pub fn pr_merge_calls(&self) -> Vec<(PathBuf, u64)> {
        self.pr_merge_calls.borrow().clone()
    }

    /// The `dir` arguments passed to `pr_list_bounded`, in call order.
    pub fn pr_list_bounded_calls(&self) -> Vec<PathBuf> {
        self.pr_list_bounded_calls.borrow().clone()
    }

    /// Configure the result [`GhCli::pr_list_review_state`] returns.
    pub fn with_pr_list_review_state(self, result: Result<Vec<PrReviewState>, GhError>) -> Self {
        *self.pr_list_review_state_result.borrow_mut() = result;
        self
    }

    /// Every `dir` passed to [`GhCli::pr_list_review_state`].
    pub fn pr_list_review_state_calls(&self) -> Vec<PathBuf> {
        self.pr_list_review_state_calls.borrow().clone()
    }

    /// Set the result `current_user_login` will return.
    pub fn with_current_user_login(self, result: Result<Option<String>, GhError>) -> Self {
        *self.current_user_login_result.borrow_mut() = result;
        self
    }

    /// Set the result `pr_url_for_branch` will return.
    pub fn with_pr_url_for_branch(self, result: Result<Option<String>, GhError>) -> Self {
        *self.pr_url_for_branch_result.borrow_mut() = result;
        self
    }

    /// The branches passed to `pr_url_for_branch`, in call order.
    pub fn pr_url_for_branch_calls(&self) -> Vec<String> {
        self.pr_url_for_branch_calls.borrow().clone()
    }

    /// Set the result `pr_list_all` will return.
    pub fn with_pr_list_all(self, result: Result<Vec<PrSummary>, GhError>) -> Self {
        *self.pr_list_all_result.borrow_mut() = result;
        self
    }

    /// The `dir` arguments passed to `pr_list_all`, in call order. The
    /// count doubles as "was `gh` consulted at all" for blocker-stacking
    /// tests asserting it's skipped (e.g. `--from` given, or no ticket); the
    /// values themselves let a test assert the repo root — not the test
    /// process's cwd — is what gets passed (see [`GhCli::pr_list_all`]'s
    /// doc comment on why that distinction matters).
    pub fn pr_list_all_calls(&self) -> Vec<PathBuf> {
        self.pr_list_all_calls.borrow().clone()
    }

    /// Set the result `pr_list_merged_into` will return for `base`.
    /// Unconfigured bases return an empty list.
    pub fn with_pr_list_merged_into(
        self,
        base: &str,
        result: Result<Vec<PrInfo>, GhError>,
    ) -> Self {
        self.pr_list_merged_into_results
            .borrow_mut()
            .insert(base.to_string(), result);
        self
    }

    /// The `(dir, base)` arguments passed to `pr_list_merged_into`, in call
    /// order.
    pub fn pr_list_merged_into_calls(&self) -> Vec<(PathBuf, String)> {
        self.pr_list_merged_into_calls.borrow().clone()
    }

    /// Set the result `issue_view` will return for issue `number`.
    ///
    /// An issue number with no configured result returns
    /// `Err(GhError::Command { .. })`, unlike this fake's other unconfigured
    /// lookups (which default to trivially empty) — an issue number is
    /// always caller-supplied, so silently returning a blank [`IssueInfo`]
    /// would hide a test's forgotten setup rather than a real "not found"
    /// case.
    pub fn with_issue_view(self, number: u64, result: Result<IssueInfo, GhError>) -> Self {
        self.issue_view_results.borrow_mut().insert(number, result);
        self
    }

    /// The `(repo, number)` pairs passed to `issue_view`, in call order.
    pub fn issue_view_calls(&self) -> Vec<(String, u64)> {
        self.issue_view_calls.borrow().clone()
    }

    /// Set the result `issue_list` will return.
    pub fn with_issue_list(self, result: Result<Vec<IssueInfo>, GhError>) -> Self {
        *self.issue_list_result.borrow_mut() = result;
        self
    }

    /// The `(repo, filter)` pairs passed to `issue_list`, in call order.
    pub fn issue_list_calls(&self) -> Vec<(String, IssueListFilter)> {
        self.issue_list_calls.borrow().clone()
    }

    /// Set the result `issue_create` will return.
    pub fn with_issue_create_result(self, result: Result<IssueInfo, GhError>) -> Self {
        *self.issue_create_result.borrow_mut() = result;
        self
    }

    /// The `(repo, request)` pairs passed to `issue_create`, in call order.
    pub fn issue_create_calls(&self) -> Vec<(String, IssueCreateRequest)> {
        self.issue_create_calls.borrow().clone()
    }

    /// Set the result `issue_edit` will return.
    pub fn with_issue_edit_result(self, result: Result<(), GhError>) -> Self {
        *self.issue_edit_result.borrow_mut() = result;
        self
    }

    /// The `(repo, number, request)` triples passed to `issue_edit`, in call
    /// order.
    pub fn issue_edit_calls(&self) -> Vec<(String, u64, IssueEditRequest)> {
        self.issue_edit_calls.borrow().clone()
    }

    /// Set the result `issue_comment` will return.
    pub fn with_issue_comment_result(self, result: Result<(), GhError>) -> Self {
        *self.issue_comment_result.borrow_mut() = result;
        self
    }

    /// The `(repo, number, body)` triples passed to `issue_comment`, in call
    /// order.
    pub fn issue_comment_calls(&self) -> Vec<(String, u64, String)> {
        self.issue_comment_calls.borrow().clone()
    }

    /// Set the result `issue_dependencies` will return for issue `number`.
    ///
    /// An issue number with no configured result returns
    /// `Ok(IssueDependencies::default())` (no dependencies either way),
    /// mirroring [`FakeGhCli::with_review_threads`]'s
    /// unconfigured-is-trivially-empty convention — unlike
    /// [`FakeGhCli::with_issue_view`], "no dependencies" is a perfectly
    /// normal, common result, not a sign of forgotten test setup.
    pub fn with_issue_dependencies(
        self,
        number: u64,
        result: Result<IssueDependencies, GhError>,
    ) -> Self {
        self.issue_dependencies_results
            .borrow_mut()
            .insert(number, result);
        self
    }

    /// The `(repo, number)` pairs passed to `issue_dependencies`, in call
    /// order.
    pub fn issue_dependencies_calls(&self) -> Vec<(String, u64)> {
        self.issue_dependencies_calls.borrow().clone()
    }

    /// Set the `blockedBy` list `issues_blocked_by` reports for issue
    /// `number`. Unconfigured numbers report no blockers, the same
    /// unconfigured-is-empty convention as
    /// [`FakeGhCli::with_issue_dependencies`].
    pub fn with_issue_blocked_by(self, number: u64, blocked_by: Vec<IssueRef>) -> Self {
        self.issues_blocked_by_results
            .borrow_mut()
            .insert(number, blocked_by);
        self
    }

    /// Make every `issues_blocked_by` call fail with `err`.
    pub fn with_issues_blocked_by_error(self, err: GhError) -> Self {
        *self.issues_blocked_by_error.borrow_mut() = Some(err);
        self
    }

    /// The `(repo, numbers)` pairs passed to `issues_blocked_by`, in call
    /// order -- one entry per batched `gh api graphql` call.
    pub fn issues_blocked_by_calls(&self) -> Vec<(String, Vec<u64>)> {
        self.issues_blocked_by_calls.borrow().clone()
    }

    /// Set the dependencies `issues_dependencies` reports for issue
    /// `number`. Unconfigured numbers report none. Independent of
    /// [`FakeGhCli::with_issue_dependencies`] (the single-issue method) and
    /// [`FakeGhCli::with_issue_blocked_by`].
    pub fn with_issues_dependencies(self, number: u64, deps: IssueDependencies) -> Self {
        self.issues_dependencies_results
            .borrow_mut()
            .insert(number, deps);
        self
    }

    /// Make every `issues_dependencies` call fail with `err`.
    pub fn with_issues_dependencies_error(self, err: GhError) -> Self {
        *self.issues_dependencies_error.borrow_mut() = Some(err);
        self
    }

    /// The `(repo, numbers)` pairs passed to `issues_dependencies`, in call
    /// order -- one entry per batched `gh api graphql` call.
    pub fn issues_dependencies_calls(&self) -> Vec<(String, Vec<u64>)> {
        self.issues_dependencies_calls.borrow().clone()
    }

    /// Set the result `create_issue_dependency` will return.
    pub fn with_create_issue_dependency_result(self, result: Result<(), GhError>) -> Self {
        *self.create_issue_dependency_result.borrow_mut() = result;
        self
    }

    /// The `(repo, blocker_number, blocked_number)` triples passed to
    /// `create_issue_dependency`, in call order.
    pub fn create_issue_dependency_calls(&self) -> Vec<(String, u64, u64)> {
        self.create_issue_dependency_calls.borrow().clone()
    }

    /// Set the result `delete_issue_dependency` will return.
    pub fn with_delete_issue_dependency_result(self, result: Result<(), GhError>) -> Self {
        *self.delete_issue_dependency_result.borrow_mut() = result;
        self
    }

    /// The `(repo, blocker_number, blocked_number)` triples passed to
    /// `delete_issue_dependency`, in call order.
    pub fn delete_issue_dependency_calls(&self) -> Vec<(String, u64, u64)> {
        self.delete_issue_dependency_calls.borrow().clone()
    }

    /// Set the parent `issues_parents` reports for issue `number`.
    /// Independent of [`FakeGhCli::with_issue_dependencies`], whose
    /// [`IssueDependencies::parent`] is configured separately.
    pub fn with_issue_parent(self, number: u64, parent: IssueParent) -> Self {
        self.issues_parents_results
            .borrow_mut()
            .insert(number, parent);
        self
    }

    /// Make every `issues_parents` call fail with `err`.
    pub fn with_issues_parents_error(self, err: GhError) -> Self {
        *self.issues_parents_error.borrow_mut() = Some(err);
        self
    }

    /// The `(repo, numbers)` pairs passed to `issues_parents`, in call
    /// order.
    pub fn issues_parents_calls(&self) -> Vec<(String, Vec<u64>)> {
        self.issues_parents_calls.borrow().clone()
    }

    /// Set the children `sub_issues` returns for issue `number`;
    /// unconfigured numbers have none.
    pub fn with_sub_issues(self, number: u64, children: Vec<SubIssue>) -> Self {
        self.sub_issues_results
            .borrow_mut()
            .insert(number, children);
        self
    }

    /// The `(repo, number)` pairs passed to `sub_issues`, in call order.
    pub fn sub_issues_calls(&self) -> Vec<(String, u64)> {
        self.sub_issues_calls.borrow().clone()
    }

    /// Set the result `add_sub_issue` will return.
    pub fn with_add_sub_issue_result(self, result: Result<(), GhError>) -> Self {
        *self.add_sub_issue_result.borrow_mut() = result;
        self
    }

    /// The `(repo, parent_number, child_number)` triples passed to
    /// `add_sub_issue`, in call order.
    pub fn add_sub_issue_calls(&self) -> Vec<(String, u64, u64)> {
        self.add_sub_issue_calls.borrow().clone()
    }

    /// Set the result `remove_sub_issue` will return.
    pub fn with_remove_sub_issue_result(self, result: Result<(), GhError>) -> Self {
        *self.remove_sub_issue_result.borrow_mut() = result;
        self
    }

    /// The `(repo, child_number, parent)` triples passed to
    /// `remove_sub_issue`, in call order.
    pub fn remove_sub_issue_calls(&self) -> Vec<(String, u64, IssueParent)> {
        self.remove_sub_issue_calls.borrow().clone()
    }

    /// Set the result `repo_assignees` will return.
    pub fn with_repo_assignees(self, result: Result<Vec<String>, GhError>) -> Self {
        *self.repo_assignees_result.borrow_mut() = result;
        self
    }

    /// The repo slugs passed to `repo_assignees`, in call order.
    pub fn repo_assignees_calls(&self) -> Vec<String> {
        self.repo_assignees_calls.borrow().clone()
    }

    /// Set the result `label_create` will return.
    pub fn with_label_create_result(self, result: Result<(), GhError>) -> Self {
        *self.label_create_result.borrow_mut() = result;
        self
    }

    /// The `(repo, name, color, description)` tuples passed to
    /// `label_create`, in call order.
    pub fn label_create_calls(&self) -> Vec<(String, String, String, String)> {
        self.label_create_calls.borrow().clone()
    }
}

impl GhCli for FakeGhCli {
    fn pr_view(&self) -> Result<Option<PrInfo>, GhError> {
        self.pr_view_result.borrow().clone()
    }

    fn pr_create(&self, req: &PrCreateRequest) -> Result<PrInfo, GhError> {
        self.pr_create_calls.borrow_mut().push(req.clone());
        self.pr_create_result.borrow().clone()
    }

    fn pr_edit(&self, number: u64, req: &PrEditRequest) -> Result<(), GhError> {
        self.pr_edit_calls.borrow_mut().push((number, req.clone()));
        self.pr_edit_result.borrow().clone()
    }

    fn pr_edit_base(&self, dir: &Path, number: u64, base: &str) -> Result<(), GhError> {
        self.pr_edit_base_calls
            .borrow_mut()
            .push((dir.to_path_buf(), number, base.to_string()));
        self.pr_edit_base_result.borrow().clone()
    }

    fn pr_comment(&self, number: u64, body: &str) -> Result<(), GhError> {
        self.pr_comment_calls
            .borrow_mut()
            .push((number, body.to_string()));
        self.pr_comment_result.borrow().clone()
    }

    fn current_branch(&self) -> Result<String, GhError> {
        self.current_branch_result.borrow().clone()
    }

    fn pr_review_threads(&self, _dir: &Path, number: u64) -> Result<Vec<ReviewThread>, GhError> {
        self.review_threads_calls.borrow_mut().push(number);
        match self.review_threads_results.borrow().get(&number) {
            Some(result) => result.clone(),
            None => Ok(Vec::new()),
        }
    }

    fn pr_reviews(&self, _dir: &Path, number: u64) -> Result<Vec<PrReview>, GhError> {
        self.pr_reviews_calls.borrow_mut().push(number);
        match self.pr_reviews_results.borrow().get(&number) {
            Some(result) => result.clone(),
            None => Ok(Vec::new()),
        }
    }

    fn pr_state(&self, _dir: &Path, number: u64) -> Result<PrLifecycle, GhError> {
        self.pr_state_calls.borrow_mut().push(number);
        match self.pr_state_results.borrow().get(&number) {
            Some(result) => result.clone(),
            None => Ok(PrLifecycle::Open),
        }
    }

    fn pr_state_for_branch(&self, _dir: &Path, branch: &str) -> Result<PrLifecycle, GhError> {
        self.pr_state_for_branch_calls
            .borrow_mut()
            .push(branch.to_string());
        match self.pr_state_for_branch_results.borrow().get(branch) {
            Some(result) => result.clone(),
            None => Ok(PrLifecycle::Open),
        }
    }

    fn pr_checks(&self, _dir: &Path, number: u64) -> Result<PrChecks, GhError> {
        self.pr_checks_calls.borrow_mut().push(number);
        if let Some(sequence) = self.pr_checks_sequences.borrow_mut().get_mut(&number)
            && let Some(first) = sequence.first()
        {
            return if sequence.len() > 1 {
                sequence.remove(0)
            } else {
                first.clone()
            };
        }
        match self.pr_checks_results.borrow().get(&number) {
            Some(result) => result.clone(),
            None => Ok(PrChecks {
                lifecycle: PrLifecycle::Open,
                head_sha: String::new(),
                checks: Vec::new(),
            }),
        }
    }

    fn commit_checks(&self, _dir: &Path, git_ref: &str) -> Result<CommitChecks, GhError> {
        self.commit_checks_calls
            .borrow_mut()
            .push(git_ref.to_string());
        match self.commit_checks_results.borrow().get(git_ref) {
            Some(result) => result.clone(),
            None => Ok(CommitChecks {
                sha: String::new(),
                checks: Vec::new(),
            }),
        }
    }

    fn run_failed_log(&self, _dir: &Path, run_id: u64) -> Result<String, GhError> {
        self.run_failed_log_calls.borrow_mut().push(run_id);
        match self.run_failed_log_results.borrow().get(&run_id) {
            Some(result) => result.clone(),
            None => Ok(String::new()),
        }
    }

    fn commit_pulls(&self, _dir: &Path, sha: &str) -> Result<Vec<CommitPull>, GhError> {
        self.commit_pulls_calls.borrow_mut().push(sha.to_string());
        match self.commit_pulls_results.borrow().get(sha) {
            Some(result) => result.clone(),
            None => Ok(Vec::new()),
        }
    }

    fn job_failed_log(&self, _dir: &Path, job_id: u64) -> Result<String, GhError> {
        self.job_failed_log_calls.borrow_mut().push(job_id);
        match self.job_failed_log_results.borrow().get(&job_id) {
            Some(result) => result.clone(),
            None => Ok(String::new()),
        }
    }

    fn pr_bot_finding_details(
        &self,
        _dir: &Path,
        number: u64,
    ) -> Result<Vec<FindingDetail>, GhError> {
        self.finding_details_calls.borrow_mut().push(number);
        match self.finding_details_results.borrow().get(&number) {
            Some(result) => result.clone(),
            None => Ok(Vec::new()),
        }
    }

    fn pr_review_threads_full(&self, _dir: &Path, number: u64) -> Result<PrReviewThreads, GhError> {
        self.full_threads_calls.borrow_mut().push(number);
        match self.full_threads_results.borrow().get(&number) {
            Some(result) => result.clone(),
            None => Ok(PrReviewThreads {
                pr_author: None,
                threads: Vec::new(),
            }),
        }
    }

    fn reply_and_resolve_thread(
        &self,
        _dir: &Path,
        thread_id: &str,
        body: &str,
    ) -> Result<(), GhError> {
        self.resolve_thread_calls
            .borrow_mut()
            .push((thread_id.to_string(), body.to_string()));
        self.resolve_thread_result.borrow().clone()
    }

    fn pr_list(&self, dir: &Path) -> Result<Vec<PrInfo>, GhError> {
        self.pr_list_calls.borrow_mut().push(dir.to_path_buf());
        self.pr_list_result.borrow().clone()
    }

    fn pr_list_bounded(&self, dir: &Path, _timeout: Duration) -> Result<Vec<PrInfo>, GhError> {
        self.pr_list_bounded_calls
            .borrow_mut()
            .push(dir.to_path_buf());
        match self.pr_list_bounded_result.borrow().clone() {
            Some(result) => result,
            None => self.pr_list_result.borrow().clone(),
        }
    }

    fn pr_list_review_state(
        &self,
        dir: &Path,
        _timeout: Duration,
    ) -> Result<Vec<PrReviewState>, GhError> {
        self.pr_list_review_state_calls
            .borrow_mut()
            .push(dir.to_path_buf());
        self.pr_list_review_state_result.borrow().clone()
    }

    fn current_user_login(&self) -> Result<Option<String>, GhError> {
        self.current_user_login_result.borrow().clone()
    }

    fn pr_url_for_branch(&self, branch: &str) -> Result<Option<String>, GhError> {
        self.pr_url_for_branch_calls
            .borrow_mut()
            .push(branch.to_string());
        self.pr_url_for_branch_result.borrow().clone()
    }

    fn pr_list_all(&self, dir: &Path) -> Result<Vec<PrSummary>, GhError> {
        self.pr_list_all_calls.borrow_mut().push(dir.to_path_buf());
        self.pr_list_all_result.borrow().clone()
    }

    fn pr_list_merged_into(&self, dir: &Path, base: &str) -> Result<Vec<PrInfo>, GhError> {
        self.pr_list_merged_into_calls
            .borrow_mut()
            .push((dir.to_path_buf(), base.to_string()));
        match self.pr_list_merged_into_results.borrow().get(base) {
            Some(result) => result.clone(),
            None => Ok(Vec::new()),
        }
    }

    fn repo_merge_method(
        &self,
        _dir: &Path,
        _timeout: Duration,
    ) -> Result<Option<RepoMergeMethod>, GhError> {
        self.repo_merge_method_result.borrow().clone()
    }

    fn pr_merge(&self, dir: &Path, number: u64, _timeout: Duration) -> Result<(), GhError> {
        self.pr_merge_calls
            .borrow_mut()
            .push((dir.to_path_buf(), number));
        let mut sequence = self.pr_merge_sequence.borrow_mut();
        match sequence.len() {
            0 => self.pr_merge_result.borrow().clone(),
            1 => sequence[0].clone(),
            _ => sequence.pop_front().expect("non-empty"),
        }
    }

    fn issue_view(&self, repo: &str, number: u64) -> Result<IssueInfo, GhError> {
        self.issue_view_calls
            .borrow_mut()
            .push((repo.to_string(), number));
        match self.issue_view_results.borrow().get(&number) {
            Some(result) => result.clone(),
            None => Err(GhError::Command {
                command: "gh issue view".to_string(),
                exit_code: Some(1),
                stderr: format!("no FakeGhCli issue_view result configured for #{number}"),
            }),
        }
    }

    fn issue_list(&self, repo: &str, filter: &IssueListFilter) -> Result<Vec<IssueInfo>, GhError> {
        self.issue_list_calls
            .borrow_mut()
            .push((repo.to_string(), filter.clone()));
        self.issue_list_result.borrow().clone()
    }

    fn issue_create(&self, repo: &str, req: &IssueCreateRequest) -> Result<IssueInfo, GhError> {
        self.issue_create_calls
            .borrow_mut()
            .push((repo.to_string(), req.clone()));
        self.issue_create_result.borrow().clone()
    }

    fn issue_edit(&self, repo: &str, number: u64, req: &IssueEditRequest) -> Result<(), GhError> {
        self.issue_edit_calls
            .borrow_mut()
            .push((repo.to_string(), number, req.clone()));
        self.issue_edit_result.borrow().clone()
    }

    fn issue_comment(&self, repo: &str, number: u64, body: &str) -> Result<(), GhError> {
        self.issue_comment_calls
            .borrow_mut()
            .push((repo.to_string(), number, body.to_string()));
        self.issue_comment_result.borrow().clone()
    }

    fn issue_dependencies(&self, repo: &str, number: u64) -> Result<IssueDependencies, GhError> {
        self.issue_dependencies_calls
            .borrow_mut()
            .push((repo.to_string(), number));
        match self.issue_dependencies_results.borrow().get(&number) {
            Some(result) => result.clone(),
            None => Ok(IssueDependencies::default()),
        }
    }

    fn issues_blocked_by(
        &self,
        repo: &str,
        numbers: &[u64],
    ) -> Result<HashMap<u64, Vec<IssueRef>>, GhError> {
        self.issues_blocked_by_calls
            .borrow_mut()
            .push((repo.to_string(), numbers.to_vec()));
        if let Some(err) = self.issues_blocked_by_error.borrow().clone() {
            return Err(err);
        }
        let results = self.issues_blocked_by_results.borrow();
        Ok(numbers
            .iter()
            .map(|n| (*n, results.get(n).cloned().unwrap_or_default()))
            .collect())
    }

    fn issues_dependencies(
        &self,
        repo: &str,
        numbers: &[u64],
    ) -> Result<HashMap<u64, IssueDependencies>, GhError> {
        self.issues_dependencies_calls
            .borrow_mut()
            .push((repo.to_string(), numbers.to_vec()));
        if let Some(err) = self.issues_dependencies_error.borrow().clone() {
            return Err(err);
        }
        let results = self.issues_dependencies_results.borrow();
        Ok(numbers
            .iter()
            .map(|n| (*n, results.get(n).cloned().unwrap_or_default()))
            .collect())
    }

    fn create_issue_dependency(
        &self,
        repo: &str,
        blocker_number: u64,
        blocked_number: u64,
    ) -> Result<(), GhError> {
        self.create_issue_dependency_calls.borrow_mut().push((
            repo.to_string(),
            blocker_number,
            blocked_number,
        ));
        self.create_issue_dependency_result.borrow().clone()
    }

    fn delete_issue_dependency(
        &self,
        repo: &str,
        blocker_number: u64,
        blocked_number: u64,
    ) -> Result<(), GhError> {
        self.delete_issue_dependency_calls.borrow_mut().push((
            repo.to_string(),
            blocker_number,
            blocked_number,
        ));
        self.delete_issue_dependency_result.borrow().clone()
    }

    fn issues_parents(
        &self,
        repo: &str,
        numbers: &[u64],
    ) -> Result<HashMap<u64, Option<IssueParent>>, GhError> {
        self.issues_parents_calls
            .borrow_mut()
            .push((repo.to_string(), numbers.to_vec()));
        if let Some(err) = self.issues_parents_error.borrow().clone() {
            return Err(err);
        }
        let results = self.issues_parents_results.borrow();
        Ok(numbers
            .iter()
            .map(|n| (*n, results.get(n).cloned()))
            .collect())
    }

    fn sub_issues(&self, repo: &str, number: u64) -> Result<Vec<SubIssue>, GhError> {
        self.sub_issues_calls
            .borrow_mut()
            .push((repo.to_string(), number));
        Ok(self
            .sub_issues_results
            .borrow()
            .get(&number)
            .cloned()
            .unwrap_or_default())
    }

    fn add_sub_issue(
        &self,
        repo: &str,
        parent_number: u64,
        child_number: u64,
    ) -> Result<(), GhError> {
        self.add_sub_issue_calls
            .borrow_mut()
            .push((repo.to_string(), parent_number, child_number));
        self.add_sub_issue_result.borrow().clone()
    }

    fn remove_sub_issue(
        &self,
        repo: &str,
        child_number: u64,
        parent: &IssueParent,
    ) -> Result<(), GhError> {
        self.remove_sub_issue_calls.borrow_mut().push((
            repo.to_string(),
            child_number,
            parent.clone(),
        ));
        self.remove_sub_issue_result.borrow().clone()
    }

    fn repo_assignees(&self, repo: &str) -> Result<Vec<String>, GhError> {
        self.repo_assignees_calls
            .borrow_mut()
            .push(repo.to_string());
        self.repo_assignees_result.borrow().clone()
    }

    fn label_create(
        &self,
        repo: &str,
        name: &str,
        color: &str,
        description: &str,
    ) -> Result<(), GhError> {
        self.label_create_calls.borrow_mut().push((
            repo.to_string(),
            name.to_string(),
            color.to_string(),
            description.to_string(),
        ));
        self.label_create_result.borrow().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- pr_list_review_state parsing ---

    fn review_state_json(decision: &str, merge: &str, rollup: &str) -> String {
        format!(
            r#"[{{"number":7,"url":"https://github.com/o/r/pull/7","title":"GH-3: thing",
                "body":"","headRefName":"jowi-dev/gh-3-thing","baseRefName":"main",
                "reviewDecision":"{decision}","mergeStateStatus":"{merge}",
                "statusCheckRollup":{rollup}}}]"#
        )
    }

    #[test]
    fn review_state_output_parses_decision_merge_state_and_pr_fields() {
        let states = interpret_pr_review_state_output(
            Some(0),
            &review_state_json("APPROVED", "DIRTY", "[]"),
            "",
        )
        .unwrap();

        assert_eq!(states.len(), 1);
        assert_eq!(states[0].pr.number, 7);
        assert_eq!(states[0].pr.head_ref_name, "jowi-dev/gh-3-thing");
        assert_eq!(states[0].review_decision, ReviewDecision::Approved);
        assert!(states[0].is_conflicting());
        assert_eq!(states[0].checks, ChecksState::None);
    }

    #[test]
    fn review_state_output_reads_an_empty_decision_as_none() {
        let states =
            interpret_pr_review_state_output(Some(0), &review_state_json("", "CLEAN", "[]"), "")
                .unwrap();

        assert_eq!(states[0].review_decision, ReviewDecision::None);
        assert!(!states[0].is_conflicting());
    }

    #[test]
    fn review_state_output_folds_check_runs_and_status_contexts() {
        let passing = r#"[{"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"},
                          {"__typename":"StatusContext","state":"SUCCESS"},
                          {"__typename":"CheckRun","status":"COMPLETED","conclusion":"SKIPPED"}]"#;
        let pending = r#"[{"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"},
                          {"__typename":"CheckRun","status":"IN_PROGRESS","conclusion":""}]"#;
        let failing = r#"[{"__typename":"CheckRun","status":"IN_PROGRESS","conclusion":""},
                          {"__typename":"StatusContext","state":"FAILURE"}]"#;
        let checks = |rollup: &str| {
            interpret_pr_review_state_output(
                Some(0),
                &review_state_json("REVIEW_REQUIRED", "BLOCKED", rollup),
                "",
            )
            .unwrap()[0]
                .checks
        };

        assert_eq!(checks(passing), ChecksState::Passing);
        assert_eq!(checks(pending), ChecksState::Pending);
        assert_eq!(checks(failing), ChecksState::Failing);
        assert_eq!(checks("null"), ChecksState::None);
    }

    #[test]
    fn review_state_output_surfaces_a_nonzero_exit_as_a_command_error() {
        let err = interpret_pr_review_state_output(Some(1), "", "auth required").unwrap_err();

        assert!(matches!(err, GhError::Command { .. }));
    }

    // --- pr_checks parsing ---

    fn pr_checks_json(state: &str, rollup: &str) -> String {
        format!(r#"{{"state":"{state}","headRefOid":"abc123","statusCheckRollup":{rollup}}}"#)
    }

    #[test]
    fn pr_checks_output_parses_a_failing_check_run_with_its_actions_run_id() {
        let rollup = r#"[{"__typename":"CheckRun","name":"test","status":"COMPLETED",
            "conclusion":"FAILURE",
            "detailsUrl":"https://github.com/o/r/actions/runs/123456/job/789"}]"#;

        let checks =
            interpret_pr_checks_output(Some(0), &pr_checks_json("OPEN", rollup), "").unwrap();

        assert_eq!(checks.lifecycle, PrLifecycle::Open);
        assert_eq!(checks.head_sha, "abc123");
        assert_eq!(checks.failing().count(), 1);
        assert_eq!(
            checks.checks,
            vec![CheckResult {
                name: "test".to_string(),
                state: ChecksState::Failing,
                run_id: Some(123456),
                job_id: Some(789),
                details_url: Some("https://github.com/o/r/actions/runs/123456/job/789".to_string()),
                conclusion: Some("FAILURE".to_string()),
            }]
        );
    }

    #[test]
    fn pr_checks_output_reads_an_in_progress_check_run_as_pending() {
        let rollup = r#"[{"__typename":"CheckRun","name":"build","status":"IN_PROGRESS",
            "conclusion":"","detailsUrl":"https://github.com/o/r/actions/runs/5"}]"#;

        let checks =
            interpret_pr_checks_output(Some(0), &pr_checks_json("OPEN", rollup), "").unwrap();

        assert_eq!(checks.checks[0].state, ChecksState::Pending);
        assert_eq!(checks.checks[0].run_id, Some(5));
        assert_eq!(checks.checks[0].conclusion, None);
        assert_eq!(checks.failing().count(), 0);
    }

    #[test]
    fn failed_for_fix_excludes_cancelled_and_approval_waits() {
        let rollup = r#"[
            {"__typename":"CheckRun","name":"a","status":"COMPLETED","conclusion":"FAILURE"},
            {"__typename":"CheckRun","name":"b","status":"COMPLETED","conclusion":"TIMED_OUT"},
            {"__typename":"CheckRun","name":"c","status":"COMPLETED","conclusion":"STARTUP_FAILURE"},
            {"__typename":"StatusContext","context":"d","state":"ERROR"},
            {"__typename":"CheckRun","name":"e","status":"COMPLETED","conclusion":"CANCELLED"},
            {"__typename":"CheckRun","name":"f","status":"COMPLETED","conclusion":"ACTION_REQUIRED"},
            {"__typename":"CheckRun","name":"g","status":"COMPLETED","conclusion":"SUCCESS"}]"#;

        let checks =
            interpret_pr_checks_output(Some(0), &pr_checks_json("OPEN", rollup), "").unwrap();

        let fixable: Vec<&str> = checks
            .checks
            .iter()
            .filter(|check| check.failed_for_fix())
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(fixable, vec!["a", "b", "c", "d"]);
        assert_eq!(checks.failing().count(), 6);
    }

    #[test]
    fn pr_checks_output_names_a_status_context_by_its_context() {
        let rollup = r#"[{"__typename":"StatusContext","context":"ci/external",
            "state":"SUCCESS","targetUrl":"https://ci.example.com/build/9"}]"#;

        let checks =
            interpret_pr_checks_output(Some(0), &pr_checks_json("OPEN", rollup), "").unwrap();

        assert_eq!(
            checks.checks,
            vec![CheckResult {
                name: "ci/external".to_string(),
                state: ChecksState::Passing,
                run_id: None,
                job_id: None,
                details_url: Some("https://ci.example.com/build/9".to_string()),
                conclusion: Some("SUCCESS".to_string()),
            }]
        );
    }

    #[test]
    fn pr_checks_output_reads_a_null_rollup_as_no_checks() {
        let checks =
            interpret_pr_checks_output(Some(0), &pr_checks_json("OPEN", "null"), "").unwrap();

        assert!(checks.checks.is_empty());
    }

    #[test]
    fn pr_checks_output_reads_a_merged_state() {
        let checks =
            interpret_pr_checks_output(Some(0), &pr_checks_json("MERGED", "[]"), "").unwrap();

        assert_eq!(checks.lifecycle, PrLifecycle::Merged);
    }

    #[test]
    fn pr_checks_output_surfaces_a_nonzero_exit_as_a_command_error() {
        let err = interpret_pr_checks_output(Some(1), "", "no pull requests found").unwrap_err();

        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn actions_run_id_parses_job_and_run_urls_and_ignores_other_urls() {
        assert_eq!(
            actions_run_id("https://github.com/o/r/actions/runs/42/job/7"),
            Some(42)
        );
        assert_eq!(
            actions_run_id("https://github.com/o/r/actions/runs/42"),
            Some(42)
        );
        assert_eq!(actions_run_id("https://ci.example.com/build/42"), None);
    }

    #[test]
    fn actions_job_id_parses_only_job_urls() {
        assert_eq!(
            actions_job_id("https://github.com/o/r/actions/runs/42/job/7?pr=3"),
            Some(7)
        );
        assert_eq!(
            actions_job_id("https://github.com/o/r/actions/runs/42"),
            None
        );
        assert_eq!(actions_job_id("https://ci.example.com/job/42"), None);
    }

    // --- commit_pulls ---

    #[test]
    fn commit_pulls_output_parses_number_title_and_body() {
        let stdout = r#"[
            {"number": 12, "title": "Split config", "body": "Why it split", "state": "closed"},
            {"number": 13, "title": "No body", "body": null}
        ]"#;

        assert_eq!(
            interpret_commit_pulls_output(Some(0), stdout, "").unwrap(),
            vec![
                CommitPull {
                    number: 12,
                    title: "Split config".to_string(),
                    body: "Why it split".to_string(),
                },
                CommitPull {
                    number: 13,
                    title: "No body".to_string(),
                    body: String::new(),
                },
            ]
        );
    }

    #[test]
    fn commit_pulls_output_surfaces_a_nonzero_exit_as_a_command_error() {
        let err = interpret_commit_pulls_output(Some(1), "", "Not Found").unwrap_err();

        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn fake_commit_pulls_returns_configured_results_or_empty() {
        let pull = CommitPull {
            number: 7,
            title: "t".to_string(),
            body: "b".to_string(),
        };
        let fake = FakeGhCli::new().with_commit_pulls("abc", Ok(vec![pull.clone()]));
        let dir = Path::new(".");

        assert_eq!(fake.commit_pulls(dir, "abc").unwrap(), vec![pull]);
        assert!(fake.commit_pulls(dir, "def").unwrap().is_empty());
        assert_eq!(fake.commit_pulls_calls(), vec!["abc", "def"]);
    }

    // --- run_failed_log ---

    #[test]
    fn run_failed_log_output_returns_stdout_unchanged() {
        let log = "test\tRun tests\tFAILED: 1 test\n";

        assert_eq!(
            interpret_run_failed_log_output(Some(0), log, "").unwrap(),
            log
        );
    }

    #[test]
    fn run_failed_log_output_surfaces_a_nonzero_exit_as_a_command_error() {
        let err = interpret_run_failed_log_output(Some(1), "", "run not found").unwrap_err();

        assert!(matches!(err, GhError::Command { .. }));
    }

    // --- commit_checks parsing (GitHub issue #242) ---

    fn commit_checks_json(oid: &str, rollup: &str) -> String {
        format!(
            r#"{{"data":{{"repository":{{"object":{{"oid":"{oid}","statusCheckRollup":{rollup}}}}}}}}}"#
        )
    }

    #[test]
    fn commit_checks_query_selects_the_rollup_of_the_ref_expression() {
        assert!(COMMIT_CHECKS_QUERY.contains("object(expression: $ref)"));
        assert!(COMMIT_CHECKS_QUERY.contains("statusCheckRollup"));
        assert!(COMMIT_CHECKS_QUERY.contains("... on CheckRun"));
        assert!(COMMIT_CHECKS_QUERY.contains("... on StatusContext"));
    }

    #[test]
    fn commit_checks_output_parses_the_commit_and_its_failing_checks() {
        let rollup = r#"{"contexts":{"nodes":[
            {"__typename":"CheckRun","name":"test","status":"COMPLETED","conclusion":"FAILURE",
             "detailsUrl":"https://github.com/o/r/actions/runs/5/job/6"},
            {"__typename":"StatusContext","context":"ci/lint","state":"SUCCESS",
             "targetUrl":"https://ci.example/1"},
            {"__typename":"CheckRun","name":"build","status":"IN_PROGRESS","conclusion":null}
        ]}}"#;

        let checks =
            interpret_commit_checks_output(Some(0), &commit_checks_json("deadbeef", rollup), "")
                .unwrap();

        assert_eq!(checks.sha, "deadbeef");
        assert_eq!(checks.checks.len(), 3);
        let failing: Vec<&str> = checks.failing().map(|c| c.name.as_str()).collect();
        assert_eq!(failing, vec!["test"]);
        assert_eq!(checks.checks[1].state, ChecksState::Passing);
        assert_eq!(checks.checks[2].state, ChecksState::Pending);
    }

    #[test]
    fn commit_checks_output_reads_a_null_rollup_as_no_checks() {
        let checks =
            interpret_commit_checks_output(Some(0), &commit_checks_json("abc", "null"), "")
                .unwrap();

        assert_eq!(checks.sha, "abc");
        assert!(checks.checks.is_empty());
    }

    #[test]
    fn commit_checks_output_reads_an_unknown_ref_as_a_parse_error() {
        let stdout = r#"{"data":{"repository":{"object":null}}}"#;

        let err = interpret_commit_checks_output(Some(0), stdout, "").unwrap_err();

        assert!(matches!(err, GhError::Parse { .. }), "{err:?}");
    }

    #[test]
    fn commit_checks_output_surfaces_a_nonzero_exit_as_a_command_error() {
        let err = interpret_commit_checks_output(Some(1), "", "HTTP 401").unwrap_err();

        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn fake_commit_checks_returns_configured_results_or_an_empty_green_commit() {
        let red = CommitChecks {
            sha: "abc".to_string(),
            checks: Vec::new(),
        };
        let fake = FakeGhCli::new().with_commit_checks("main", Ok(red.clone()));
        let dir = Path::new(".");

        assert_eq!(fake.commit_checks(dir, "main").unwrap(), red);
        assert_eq!(
            fake.commit_checks(dir, "develop").unwrap(),
            CommitChecks {
                sha: String::new(),
                checks: Vec::new(),
            }
        );
        assert_eq!(
            fake.commit_checks_calls(),
            vec!["main".to_string(), "develop".to_string()]
        );
    }

    #[test]
    fn fake_pr_checks_sequence_returns_each_result_then_repeats_the_last() {
        let checks = |sha: &str| PrChecks {
            lifecycle: PrLifecycle::Open,
            head_sha: sha.to_string(),
            checks: Vec::new(),
        };
        let fake =
            FakeGhCli::new().with_pr_checks_sequence(3, vec![Ok(checks("a")), Ok(checks("b"))]);
        let dir = Path::new(".");

        assert_eq!(fake.pr_checks(dir, 3).unwrap().head_sha, "a");
        assert_eq!(fake.pr_checks(dir, 3).unwrap().head_sha, "b");
        assert_eq!(fake.pr_checks(dir, 3).unwrap().head_sha, "b");
    }

    #[test]
    fn fake_pr_checks_and_run_failed_log_return_configured_results_or_empty() {
        let expected = PrChecks {
            lifecycle: PrLifecycle::Closed,
            head_sha: "def".to_string(),
            checks: Vec::new(),
        };
        let fake = FakeGhCli::new()
            .with_pr_checks(3, Ok(expected.clone()))
            .with_run_failed_log(9, Ok("boom".to_string()));
        let dir = Path::new(".");

        assert_eq!(fake.pr_checks(dir, 3).unwrap(), expected);
        assert_eq!(
            fake.pr_checks(dir, 4).unwrap(),
            PrChecks {
                lifecycle: PrLifecycle::Open,
                head_sha: String::new(),
                checks: Vec::new(),
            }
        );
        assert_eq!(fake.run_failed_log(dir, 9).unwrap(), "boom");
        assert_eq!(fake.run_failed_log(dir, 10).unwrap(), "");
        assert_eq!(fake.pr_checks_calls(), vec![3, 4]);
        assert_eq!(fake.run_failed_log_calls(), vec![9, 10]);
    }

    // --- GhError::is_permanent ---
    //
    // These pin the permanent-vs-transient distinction the resilience fix
    // depends on: `resolve_blocker_stacking` (src/work/run.rs) and
    // `run_poll_loop` (src/work/review_watch.rs) both need to tell "tm asked
    // gh something nonsensical, and always will" apart from "the network/gh
    // itself hiccuped", so a permanent bug can't masquerade as a retryable
    // blip ever again.

    // --- GhError::is_out_of_date_base: GitHub issue #109 ---
    //
    // The stderr fixtures below are the exact text `gh pr merge` prints
    // (non-TTY, so the failure icon renders as `X`) and the GraphQL
    // rejections GitHub returns when the base moved under a merge.

    fn merge_error(stderr: &str) -> GhError {
        GhError::Command {
            command: "gh pr merge".to_string(),
            exit_code: Some(1),
            stderr: stderr.to_string(),
        }
    }

    #[test]
    fn is_out_of_date_base_true_for_gh_behind_merge_state() {
        let err = merge_error(
            "X Pull request jowi-dev/tskmstr#42 is not mergeable: the head branch is not up to date with the base branch.\n\
             To have the pull request merged after all the requirements have been met, add the `--auto` flag.\n\
             To use administrator privileges to immediately merge the pull request, add the `--admin` flag.",
        );
        assert!(err.is_out_of_date_base());
    }

    #[test]
    fn is_out_of_date_base_true_for_graphql_head_out_of_date() {
        let err = merge_error(
            "GraphQL: Head branch is out of date. Review and try the merge again. (mergePullRequest)",
        );
        assert!(err.is_out_of_date_base());
    }

    #[test]
    fn is_out_of_date_base_true_for_graphql_base_modified() {
        let err = merge_error(
            "GraphQL: Base branch was modified. Review and try the merge again. (mergePullRequest)",
        );
        assert!(err.is_out_of_date_base());
    }

    #[test]
    fn is_out_of_date_base_false_for_other_merge_rejections() {
        for stderr in [
            "X Pull request jowi-dev/tskmstr#42 is not mergeable: the base branch policy prohibits the merge.",
            "X Pull request jowi-dev/tskmstr#42 is not mergeable: the merge commit cannot be cleanly created.",
            "GraphQL: At least 1 approving review is required by reviewers with write access. (mergePullRequest)",
            "GraphQL: Required status check \"test\" is expected. (mergePullRequest)",
            "HTTP 502: Bad Gateway (https://api.github.com/graphql)",
        ] {
            assert!(!merge_error(stderr).is_out_of_date_base(), "{stderr}");
        }
    }

    #[test]
    fn is_out_of_date_base_false_for_non_command_errors() {
        let timeout = GhError::Timeout {
            command: "gh pr merge".to_string(),
            seconds: 30,
        };
        let spawn = GhError::Spawn {
            command: "gh pr merge".to_string(),
            message: "the head branch is not up to date with the base branch".to_string(),
        };
        assert!(!timeout.is_out_of_date_base());
        assert!(!spawn.is_out_of_date_base());
    }

    #[test]
    fn is_permanent_true_for_unknown_json_field() {
        let err = GhError::Command {
            command: "gh pr view".to_string(),
            exit_code: Some(1),
            stderr: r#"unknown JSON field: "merged""#.to_string(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn is_permanent_true_for_unknown_json_field_case_insensitively() {
        let err = GhError::Command {
            command: "gh pr view".to_string(),
            exit_code: Some(1),
            stderr: "Unknown JSON field: \"merged\"".to_string(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn is_permanent_true_for_unknown_flag() {
        let err = GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(1),
            stderr: "unknown flag: --nonexistent".to_string(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn is_permanent_true_for_unknown_command() {
        let err = GhError::Command {
            command: "gh pr frobnicate".to_string(),
            exit_code: Some(1),
            stderr: "unknown command \"frobnicate\" for \"gh pr\"".to_string(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn is_permanent_false_for_network_and_auth_failures() {
        // Every one of these is an environmental condition, not a tm bug —
        // none should ever be classified as permanent.
        for stderr in [
            "not authenticated",
            "connection reset by peer",
            "context deadline exceeded",
            "HTTP 503",
            "gh: rate limit exceeded",
        ] {
            let err = GhError::Command {
                command: "gh pr view".to_string(),
                exit_code: Some(1),
                stderr: stderr.to_string(),
            };
            assert!(
                !err.is_permanent(),
                "expected {stderr:?} to classify as transient"
            );
        }
    }

    #[test]
    fn is_permanent_defaults_to_false_when_unsure() {
        // An error whose stderr matches none of the known permanent markers
        // must default to transient — a misclassified transient error costs
        // a warn-and-fallback, while a misclassified permanent error would
        // wrongly hard-fail a run over an ordinary blip.
        let err = GhError::Command {
            command: "gh pr view".to_string(),
            exit_code: Some(1),
            stderr: "some completely novel gh failure mode".to_string(),
        };
        assert!(!err.is_permanent());
    }

    #[test]
    fn is_permanent_false_for_spawn_and_parse_errors() {
        let spawn = GhError::Spawn {
            command: "gh".to_string(),
            message: "No such file or directory".to_string(),
        };
        let parse = GhError::Parse {
            command: "gh pr view".to_string(),
            message: "invalid JSON".to_string(),
        };
        assert!(!spawn.is_permanent());
        assert!(!parse.is_permanent());
    }

    #[test]
    fn permanence_note_is_non_empty_for_permanent_errors() {
        let err = GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(1),
            stderr: r#"unknown JSON field: "merged""#.to_string(),
        };
        assert!(!permanence_note(&err).is_empty());
    }

    #[test]
    fn permanence_note_is_empty_for_transient_errors() {
        let err = GhError::Command {
            command: "gh pr list".to_string(),
            exit_code: Some(1),
            stderr: "not authenticated".to_string(),
        };
        assert_eq!(permanence_note(&err), "");
    }

    #[test]
    fn current_user_login_parses_trimmed_login() {
        assert_eq!(
            interpret_current_user_login_output(Some(0), "jowi-dev\n"),
            Some("jowi-dev".to_string())
        );
    }

    #[test]
    fn current_user_login_none_on_nonzero_exit() {
        assert_eq!(interpret_current_user_login_output(Some(1), ""), None);
    }

    #[test]
    fn current_user_login_none_on_empty_stdout() {
        assert_eq!(interpret_current_user_login_output(Some(0), "\n"), None);
    }

    #[test]
    fn fake_gh_cli_current_user_login_defaults_to_none() {
        let fake = FakeGhCli::new();
        assert_eq!(fake.current_user_login().unwrap(), None);
    }

    #[test]
    fn fake_gh_cli_current_user_login_is_configurable() {
        let fake = FakeGhCli::new().with_current_user_login(Ok(Some("jowi-dev".to_string())));
        assert_eq!(
            fake.current_user_login().unwrap(),
            Some("jowi-dev".to_string())
        );
    }

    #[test]
    fn pr_view_parses_successful_json() {
        let stdout = r#"{
            "number": 42,
            "url": "https://github.com/example/repo/pull/42",
            "title": "Fix the thing",
            "body": "Resolves PROJ-372",
            "headRefName": "proj-372-fix",
            "baseRefName": "main"
        }"#;
        let result = interpret_pr_view_output(Some(0), stdout, "").unwrap();
        let pr = result.expect("expected a PR");
        assert_eq!(pr.number, 42);
        assert_eq!(pr.head_ref_name, "proj-372-fix");
        assert_eq!(pr.base_ref_name, "main");
    }

    /// Pinned like [`PR_STATE_JSON_FIELDS`]: `gh` silently has different
    /// `--json` field sets per subcommand, and an invalid field fails every
    /// call, forever. `baseRefName` is validated against both `gh pr view
    /// --json` and `gh pr list --json` (gh 2.x), which share this const.
    #[test]
    fn pr_view_json_fields_include_base_ref_name() {
        assert_eq!(
            PR_VIEW_JSON_FIELDS,
            "number,url,title,body,headRefName,baseRefName"
        );
    }

    #[test]
    fn pr_view_no_pr_for_branch_returns_none() {
        let stderr = "no pull requests found for branch \"proj-372-fix\"\n";
        let result = interpret_pr_view_output(Some(1), "", stderr).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn pr_view_no_pr_message_is_matched_case_insensitively() {
        let stderr = "No pull requests found for branch\n";
        let result = interpret_pr_view_output(Some(1), "", stderr).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn pr_view_malformed_json_is_a_parse_error() {
        let err = interpret_pr_view_output(Some(0), "not json", "").unwrap_err();
        assert!(matches!(err, GhError::Parse { .. }));
    }

    #[test]
    fn pr_view_other_failure_is_a_command_error() {
        let err = interpret_pr_view_output(Some(1), "", "gh: authentication required").unwrap_err();
        match err {
            GhError::Command { stderr, .. } => {
                assert!(stderr.contains("authentication required"))
            }
            other => panic!("expected Command error, got {other:?}"),
        }
    }

    #[test]
    fn pr_view_signal_termination_is_a_command_error() {
        let err = interpret_pr_view_output(None, "", "").unwrap_err();
        assert!(matches!(
            err,
            GhError::Command {
                exit_code: None,
                ..
            }
        ));
    }

    #[test]
    fn current_branch_success_returns_trimmed_name() {
        let branch = interpret_current_branch_output(Some(0), "main\n", "").unwrap();
        assert_eq!(branch, "main");
    }

    #[test]
    fn current_branch_failure_is_a_command_error() {
        let err = interpret_current_branch_output(Some(1), "", "fatal: not a git repository")
            .unwrap_err();
        match err {
            GhError::Command { stderr, .. } => {
                assert!(stderr.contains("not a git repository"))
            }
            other => panic!("expected Command error, got {other:?}"),
        }
    }

    #[test]
    fn fake_gh_cli_records_pr_create_and_pr_edit_calls() {
        let fake = FakeGhCli::new();

        let create_req = PrCreateRequest {
            title: "Fix the thing".to_string(),
            body: "Resolves PROJ-372".to_string(),
            base: None,
        };
        fake.pr_create(&create_req).unwrap();

        let edit_req = PrEditRequest {
            title: Some("[PROJ-372] Fix the thing".to_string()),
            body: None,
        };
        fake.pr_edit(42, &edit_req).unwrap();

        assert_eq!(fake.pr_create_calls(), vec![create_req]);
        assert_eq!(fake.pr_edit_calls(), vec![(42, edit_req)]);
    }

    #[test]
    fn fake_gh_cli_records_pr_comment_calls() {
        let fake = FakeGhCli::new();

        fake.pr_comment(42, "Looks good to me.").unwrap();

        assert_eq!(
            fake.pr_comment_calls(),
            vec![(42, "Looks good to me.".to_string())]
        );
    }

    #[test]
    fn fake_gh_cli_pr_comment_seeded_error_is_returned() {
        let fake = FakeGhCli::new().with_pr_comment_result(Err(GhError::Command {
            command: "gh pr comment".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        }));

        let err = fake.pr_comment(42, "body").unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn fake_gh_cli_returns_configured_pr_view_result() {
        let pr = PrInfo {
            number: 1,
            url: "https://github.com/example/repo/pull/1".to_string(),
            title: "Fix the thing".to_string(),
            body: String::new(),
            head_ref_name: "proj-372-fix".to_string(),
            base_ref_name: "main".to_string(),
        };
        let fake = FakeGhCli::new().with_pr_view(Ok(Some(pr.clone())));

        assert_eq!(fake.pr_view().unwrap(), Some(pr));
    }

    #[test]
    fn pr_create_success_is_ok() {
        interpret_pr_create_output(Some(0), "").unwrap();
    }

    #[test]
    fn pr_create_failure_is_a_command_error() {
        let err =
            interpret_pr_create_output(Some(1), "gh: a pull request already exists").unwrap_err();
        match err {
            GhError::Command {
                command, stderr, ..
            } => {
                assert_eq!(command, "gh pr create");
                assert!(stderr.contains("already exists"));
            }
            other => panic!("expected Command error, got {other:?}"),
        }
    }

    #[test]
    fn pr_create_signal_termination_is_a_command_error() {
        let err = interpret_pr_create_output(None, "").unwrap_err();
        assert!(matches!(
            err,
            GhError::Command {
                exit_code: None,
                ..
            }
        ));
    }

    #[test]
    fn pr_edit_success_is_ok() {
        interpret_pr_edit_output(Some(0), "").unwrap();
    }

    #[test]
    fn pr_edit_failure_is_a_command_error() {
        let err = interpret_pr_edit_output(Some(1), "gh: pull request not found").unwrap_err();
        match err {
            GhError::Command {
                command, stderr, ..
            } => {
                assert_eq!(command, "gh pr edit");
                assert!(stderr.contains("not found"));
            }
            other => panic!("expected Command error, got {other:?}"),
        }
    }

    #[test]
    fn pr_edit_signal_termination_is_a_command_error() {
        let err = interpret_pr_edit_output(None, "").unwrap_err();
        assert!(matches!(
            err,
            GhError::Command {
                exit_code: None,
                ..
            }
        ));
    }

    #[test]
    fn pr_comment_success_is_ok() {
        interpret_pr_comment_output(Some(0), "").unwrap();
    }

    #[test]
    fn pr_comment_failure_is_a_command_error() {
        let err = interpret_pr_comment_output(Some(1), "gh: pull request not found").unwrap_err();
        match err {
            GhError::Command {
                command, stderr, ..
            } => {
                assert_eq!(command, "gh pr comment");
                assert!(stderr.contains("not found"));
            }
            other => panic!("expected Command error, got {other:?}"),
        }
    }

    #[test]
    fn pr_comment_signal_termination_is_a_command_error() {
        let err = interpret_pr_comment_output(None, "").unwrap_err();
        assert!(matches!(
            err,
            GhError::Command {
                exit_code: None,
                ..
            }
        ));
    }

    #[test]
    fn pr_list_all_classifies_open_merged_and_closed() {
        let stdout = r#"[
            {"number":1,"headRefName":"jowi-dev/ax-410-open","state":"OPEN","updatedAt":"2026-08-01T00:00:00Z"},
            {"number":2,"headRefName":"jowi-dev/ax-410-merged","state":"MERGED","updatedAt":"2026-08-02T00:00:00Z"},
            {"number":3,"headRefName":"jowi-dev/ax-410-closed","state":"CLOSED","updatedAt":"2026-08-03T00:00:00Z"}
        ]"#;
        let prs = interpret_pr_list_all_output(Some(0), stdout, "").unwrap();
        assert_eq!(prs[0].lifecycle, PrLifecycle::Open);
        assert_eq!(prs[1].lifecycle, PrLifecycle::Merged);
        assert_eq!(prs[2].lifecycle, PrLifecycle::Closed);
    }

    #[test]
    fn pr_list_all_carries_each_head_commit_sha() {
        let stdout = r#"[
            {"number":1,"headRefName":"jowi-dev/ax-410-closed","headRefOid":"abc123","state":"CLOSED","updatedAt":"2026-08-03T00:00:00Z"}
        ]"#;
        let prs = interpret_pr_list_all_output(Some(0), stdout, "").unwrap();
        assert_eq!(prs[0].head_ref_oid, "abc123");
        assert!(
            PR_LIST_ALL_JSON_FIELDS
                .split(',')
                .any(|f| f == "headRefOid")
        );
    }

    /// `tm merge` follows a merged parent's base to find where a stacked
    /// child should land (GitHub issue #273), so each summary carries it.
    #[test]
    fn pr_list_all_carries_each_base_branch() {
        let stdout = r#"[
            {"number":1,"headRefName":"gh-1","baseRefName":"main","state":"MERGED","updatedAt":"2026-08-03T00:00:00Z"}
        ]"#;
        let prs = interpret_pr_list_all_output(Some(0), stdout, "").unwrap();
        assert_eq!(prs[0].base_ref_name, "main");
        assert!(
            PR_LIST_ALL_JSON_FIELDS
                .split(',')
                .any(|f| f == "baseRefName")
        );
    }

    #[test]
    fn pr_edit_base_args_name_the_pr_and_new_base() {
        assert_eq!(
            pr_edit_base_args(42, "main"),
            ["pr", "edit", "42", "--base", "main"]
        );
    }

    /// `gh pr list` returns only the 30 most recent PRs unless told
    /// otherwise, which hid every older merged PR from kill-safety and the
    /// sweep's `--merged` mark (GitHub issue #253).
    #[test]
    fn pr_list_all_lifts_gh_default_thirty_pr_limit() {
        let args = pr_list_all_args();
        let limit_at = args
            .iter()
            .position(|a| *a == "--limit")
            .expect("--limit passed");
        let limit: u32 = args[limit_at + 1].parse().unwrap();
        assert!(limit > 30, "{args:?}");
        assert_eq!(&args[..4], ["pr", "list", "--state", "all"]);
    }

    #[test]
    fn pr_list_all_failure_is_a_command_error() {
        let err =
            interpret_pr_list_all_output(Some(1), "", "gh: authentication required").unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn fake_gh_cli_pr_list_all_records_dir_of_each_call() {
        let fake = FakeGhCli::new();
        fake.pr_list_all(Path::new("/repo-a")).unwrap();
        fake.pr_list_all(Path::new("/repo-b")).unwrap();
        assert_eq!(
            fake.pr_list_all_calls(),
            vec![PathBuf::from("/repo-a"), PathBuf::from("/repo-b")]
        );
    }

    #[test]
    fn repo_view_parses_owner_and_name() {
        let stdout = r#"{"owner":{"login":"example"},"name":"repo"}"#;
        let repo = interpret_repo_view_output(Some(0), stdout, "").unwrap();
        assert_eq!(repo.owner, "example");
        assert_eq!(repo.name, "repo");
    }

    #[test]
    fn repo_view_malformed_json_is_a_parse_error() {
        let err = interpret_repo_view_output(Some(0), "not json", "").unwrap_err();
        assert!(matches!(err, GhError::Parse { .. }));
    }

    #[test]
    fn repo_view_failure_is_a_command_error() {
        let err =
            interpret_repo_view_output(Some(1), "", "gh: authentication required").unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn review_threads_parses_resolved_and_author() {
        let stdout = r#"{
            "data": {
                "repository": {
                    "pullRequest": {
                        "reviewThreads": {
                            "nodes": [
                                {
                                    "isResolved": true,
                                    "comments": { "nodes": [{ "author": { "login": "cursor" } }] }
                                },
                                {
                                    "isResolved": false,
                                    "comments": { "nodes": [{ "author": { "login": "someone" } }] }
                                }
                            ]
                        }
                    }
                }
            }
        }"#;
        let threads = interpret_review_threads_output(Some(0), stdout, "", 42).unwrap();
        assert_eq!(
            threads,
            vec![
                ReviewThread {
                    is_resolved: true,
                    author_login: Some("cursor".to_string()),
                },
                ReviewThread {
                    is_resolved: false,
                    author_login: Some("someone".to_string()),
                },
            ]
        );
    }

    #[test]
    fn review_threads_null_author_becomes_none() {
        let stdout = r#"{
            "data": {
                "repository": {
                    "pullRequest": {
                        "reviewThreads": {
                            "nodes": [
                                {
                                    "isResolved": false,
                                    "comments": { "nodes": [{ "author": null }] }
                                }
                            ]
                        }
                    }
                }
            }
        }"#;
        let threads = interpret_review_threads_output(Some(0), stdout, "", 42).unwrap();
        assert_eq!(threads[0].author_login, None);
    }

    #[test]
    fn review_threads_null_pull_request_is_a_parse_error_naming_number() {
        let stdout = r#"{"data":{"repository":{"pullRequest":null}}}"#;
        let err = interpret_review_threads_output(Some(0), stdout, "", 42).unwrap_err();
        match err {
            GhError::Parse { message, .. } => assert!(message.contains("42")),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn review_threads_failure_is_a_command_error() {
        let err = interpret_review_threads_output(Some(1), "", "gh: not found", 42).unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn finding_details_parses_body_path_line_url_and_author() {
        let stdout = r#"{
            "data": {
                "repository": {
                    "pullRequest": {
                        "reviewThreads": {
                            "nodes": [
                                {
                                    "isResolved": false,
                                    "comments": {
                                        "nodes": [{
                                            "author": { "login": "cursor" },
                                            "body": "This looks off.",
                                            "path": "src/lib.rs",
                                            "line": 42,
                                            "url": "https://github.com/example/repo/pull/1#comment-1"
                                        }]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        }"#;
        let details = interpret_finding_details_output(Some(0), stdout, "", 42).unwrap();
        assert_eq!(
            details,
            vec![FindingDetail {
                author_login: Some("cursor".to_string()),
                is_resolved: false,
                path: Some("src/lib.rs".to_string()),
                line: Some(42),
                body: "This looks off.".to_string(),
                url: "https://github.com/example/repo/pull/1#comment-1".to_string(),
            }]
        );
    }

    #[test]
    fn finding_details_null_author_becomes_none() {
        let stdout = r#"{
            "data": {
                "repository": {
                    "pullRequest": {
                        "reviewThreads": {
                            "nodes": [
                                {
                                    "isResolved": true,
                                    "comments": {
                                        "nodes": [{
                                            "author": null,
                                            "body": "note",
                                            "path": null,
                                            "line": null,
                                            "url": "https://github.com/example/repo/pull/1#comment-2"
                                        }]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        }"#;
        let details = interpret_finding_details_output(Some(0), stdout, "", 42).unwrap();
        assert_eq!(details[0].author_login, None);
        assert_eq!(details[0].path, None);
        assert_eq!(details[0].line, None);
        assert!(details[0].is_resolved);
    }

    #[test]
    fn finding_details_null_pull_request_is_a_parse_error_naming_number() {
        let stdout = r#"{"data":{"repository":{"pullRequest":null}}}"#;
        let err = interpret_finding_details_output(Some(0), stdout, "", 42).unwrap_err();
        match err {
            GhError::Parse { message, .. } => assert!(message.contains("42")),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn finding_details_failure_is_a_command_error() {
        let err = interpret_finding_details_output(Some(1), "", "gh: not found", 42).unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn fake_gh_cli_returns_configured_pr_bot_finding_details_for_pr_number() {
        let details = vec![FindingDetail {
            author_login: Some("cursor".to_string()),
            is_resolved: false,
            path: Some("src/lib.rs".to_string()),
            line: Some(1),
            body: "finding".to_string(),
            url: "https://github.com/example/repo/pull/1#comment-1".to_string(),
        }];
        let fake = FakeGhCli::new().with_pr_bot_finding_details(42, Ok(details.clone()));

        assert_eq!(
            fake.pr_bot_finding_details(Path::new("/repo"), 42).unwrap(),
            details
        );
        assert_eq!(fake.pr_bot_finding_details_calls(), vec![42]);
    }

    #[test]
    fn fake_gh_cli_unconfigured_pr_bot_finding_details_returns_empty() {
        let fake = FakeGhCli::new();
        assert_eq!(
            fake.pr_bot_finding_details(Path::new("/repo"), 99).unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn pr_list_parses_number_url_title_body_and_branch() {
        let stdout = r#"[
            {
                "number": 1,
                "url": "https://github.com/example/repo/pull/1",
                "title": "Fix the thing",
                "body": "Resolves PROJ-372",
                "headRefName": "proj-372-fix",
                "baseRefName": "main"
            },
            {
                "number": 2,
                "url": "https://github.com/example/repo/pull/2",
                "title": "Add the widget",
                "body": "",
                "headRefName": "add-widget",
                "baseRefName": "develop"
            }
        ]"#;
        let prs = interpret_pr_list_output(Some(0), stdout, "").unwrap();
        assert_eq!(
            prs,
            vec![
                PrInfo {
                    number: 1,
                    url: "https://github.com/example/repo/pull/1".to_string(),
                    title: "Fix the thing".to_string(),
                    body: "Resolves PROJ-372".to_string(),
                    head_ref_name: "proj-372-fix".to_string(),
                    base_ref_name: "main".to_string(),
                },
                PrInfo {
                    number: 2,
                    url: "https://github.com/example/repo/pull/2".to_string(),
                    title: "Add the widget".to_string(),
                    body: String::new(),
                    head_ref_name: "add-widget".to_string(),
                    base_ref_name: "develop".to_string(),
                },
            ]
        );
    }

    #[test]
    fn pr_url_for_branch_parses_first_url() {
        let stdout = r#"[{"url":"https://github.com/example/repo/pull/7"}]"#;
        assert_eq!(
            interpret_pr_url_for_branch_output(Some(0), stdout),
            Some("https://github.com/example/repo/pull/7".to_string())
        );
    }

    #[test]
    fn pr_url_for_branch_empty_array_is_none() {
        assert_eq!(interpret_pr_url_for_branch_output(Some(0), "[]"), None);
    }

    #[test]
    fn pr_url_for_branch_nonzero_exit_is_none() {
        assert_eq!(interpret_pr_url_for_branch_output(Some(1), ""), None);
    }

    #[test]
    fn pr_url_for_branch_malformed_json_is_none() {
        assert_eq!(
            interpret_pr_url_for_branch_output(Some(0), "not json"),
            None
        );
    }

    #[test]
    fn fake_gh_cli_pr_url_for_branch_records_call_and_returns_configured_result() {
        let fake = FakeGhCli::new().with_pr_url_for_branch(Ok(Some(
            "https://github.com/example/repo/pull/9".to_string(),
        )));

        assert_eq!(
            fake.pr_url_for_branch("claude/mylane-20260101-090503")
                .unwrap(),
            Some("https://github.com/example/repo/pull/9".to_string())
        );
        assert_eq!(
            fake.pr_url_for_branch_calls(),
            vec!["claude/mylane-20260101-090503".to_string()]
        );
    }

    #[test]
    fn fake_gh_cli_pr_url_for_branch_defaults_to_none() {
        let fake = FakeGhCli::new();
        assert_eq!(fake.pr_url_for_branch("some-branch").unwrap(), None);
    }

    #[test]
    fn pr_list_failure_is_a_command_error() {
        let err = interpret_pr_list_output(Some(1), "", "gh: authentication required").unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn fake_gh_cli_returns_configured_review_threads_for_pr_number() {
        let threads = vec![ReviewThread {
            is_resolved: false,
            author_login: Some("cursor".to_string()),
        }];
        let fake = FakeGhCli::new().with_review_threads(42, Ok(threads.clone()));

        assert_eq!(
            fake.pr_review_threads(Path::new("/repo"), 42).unwrap(),
            threads
        );
        assert_eq!(fake.pr_review_threads_calls(), vec![42]);
    }

    #[test]
    fn fake_gh_cli_unconfigured_review_threads_returns_empty() {
        let fake = FakeGhCli::new();
        assert_eq!(
            fake.pr_review_threads(Path::new("/repo"), 99).unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn pr_reviews_parses_login_and_null_author() {
        let stdout = r#"[
            {"user": {"login": "cursor[bot]"}},
            {"user": null}
        ]"#;
        let reviews = interpret_pr_reviews_output(Some(0), stdout, "").unwrap();
        assert_eq!(
            reviews,
            vec![
                PrReview {
                    author_login: Some("cursor[bot]".to_string()),
                },
                PrReview { author_login: None },
            ]
        );
    }

    #[test]
    fn pr_reviews_empty_array_is_empty_vec() {
        assert_eq!(interpret_pr_reviews_output(Some(0), "[]", "").unwrap(), []);
    }

    #[test]
    fn pr_reviews_malformed_json_is_a_parse_error() {
        let err = interpret_pr_reviews_output(Some(0), "not json", "").unwrap_err();
        assert!(matches!(err, GhError::Parse { .. }));
    }

    #[test]
    fn pr_reviews_failure_is_a_command_error() {
        let err =
            interpret_pr_reviews_output(Some(1), "", "gh: authentication required").unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn pr_state_open_when_state_open() {
        let stdout = r#"{"state":"OPEN"}"#;
        assert_eq!(
            interpret_pr_state_output(Some(0), stdout, "").unwrap(),
            PrLifecycle::Open
        );
    }

    #[test]
    fn pr_state_merged_when_state_merged() {
        let stdout = r#"{"state":"MERGED"}"#;
        assert_eq!(
            interpret_pr_state_output(Some(0), stdout, "").unwrap(),
            PrLifecycle::Merged
        );
    }

    #[test]
    fn pr_state_closed_when_state_closed() {
        let stdout = r#"{"state":"CLOSED"}"#;
        assert_eq!(
            interpret_pr_state_output(Some(0), stdout, "").unwrap(),
            PrLifecycle::Closed
        );
    }

    /// Regression test for a real `gh` failure: `gh pr view` has no `merged`
    /// JSON field (only `gh pr list --json merged` used to exist, and even
    /// that field was removed from newer `gh` — see `PrLifecycle`'s doc
    /// comment). Requesting it made `gh pr view <n> --json state,merged` fail
    /// every call with `Unknown JSON field: "merged"`, which broke every `tm
    /// pr watch` poll tick. Pin the exact field list here so a future edit
    /// can't reintroduce it.
    #[test]
    fn pr_state_requests_only_the_state_field() {
        assert_eq!(PR_STATE_JSON_FIELDS, "state");
    }

    /// Same regression as [`pr_state_requests_only_the_state_field`]: `gh pr
    /// list` also has no `merged` JSON field on this `gh` version, so
    /// [`GhCli::pr_list_all`] must not request one either.
    #[test]
    fn pr_list_all_does_not_request_the_merged_field() {
        assert_eq!(
            PR_LIST_ALL_JSON_FIELDS,
            "number,headRefName,headRefOid,baseRefName,state,updatedAt"
        );
    }

    #[test]
    fn pr_state_args_view_the_selector_with_only_the_state_field() {
        assert_eq!(
            pr_state_args("me/gh-7-work"),
            ["pr", "view", "me/gh-7-work", "--json", "state"]
        );
    }

    #[test]
    fn fake_gh_cli_returns_configured_pr_state_for_branch() {
        let fake = FakeGhCli::new().with_pr_state_for_branch("me/gh-7", Ok(PrLifecycle::Merged));
        assert_eq!(
            fake.pr_state_for_branch(Path::new("/repo"), "me/gh-7")
                .unwrap(),
            PrLifecycle::Merged
        );
        assert_eq!(
            fake.pr_state_for_branch(Path::new("/repo"), "me/other")
                .unwrap(),
            PrLifecycle::Open
        );
        assert_eq!(
            fake.pr_state_for_branch_calls(),
            vec!["me/gh-7", "me/other"]
        );
    }

    #[test]
    fn pr_state_malformed_json_is_a_parse_error() {
        let err = interpret_pr_state_output(Some(0), "not json", "").unwrap_err();
        assert!(matches!(err, GhError::Parse { .. }));
    }

    #[test]
    fn pr_state_failure_is_a_command_error() {
        let err = interpret_pr_state_output(Some(1), "", "gh: not found").unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn fake_gh_cli_returns_configured_pr_reviews_for_pr_number() {
        let reviews = vec![PrReview {
            author_login: Some("cursor[bot]".to_string()),
        }];
        let fake = FakeGhCli::new().with_pr_reviews(42, Ok(reviews.clone()));

        assert_eq!(fake.pr_reviews(Path::new("/repo"), 42).unwrap(), reviews);
        assert_eq!(fake.pr_reviews_calls(), vec![42]);
    }

    #[test]
    fn fake_gh_cli_unconfigured_pr_reviews_returns_empty() {
        let fake = FakeGhCli::new();
        assert_eq!(fake.pr_reviews(Path::new("/repo"), 99).unwrap(), Vec::new());
    }

    #[test]
    fn fake_gh_cli_returns_configured_pr_state_for_pr_number() {
        let fake = FakeGhCli::new().with_pr_state(42, Ok(PrLifecycle::Merged));

        assert_eq!(
            fake.pr_state(Path::new("/repo"), 42).unwrap(),
            PrLifecycle::Merged
        );
        assert_eq!(fake.pr_state_calls(), vec![42]);
    }

    #[test]
    fn fake_gh_cli_unconfigured_pr_state_defaults_to_open() {
        let fake = FakeGhCli::new();
        assert_eq!(
            fake.pr_state(Path::new("/repo"), 99).unwrap(),
            PrLifecycle::Open
        );
    }

    #[test]
    fn fake_gh_cli_returns_configured_pr_list() {
        let prs = vec![PrInfo {
            number: 1,
            url: "https://github.com/example/repo/pull/1".to_string(),
            title: "Fix the thing".to_string(),
            body: String::new(),
            head_ref_name: "proj-372-fix".to_string(),
            base_ref_name: "main".to_string(),
        }];
        let fake = FakeGhCli::new().with_pr_list(Ok(prs.clone()));
        assert_eq!(fake.pr_list(Path::new("/repo")).unwrap(), prs);
    }

    #[test]
    fn fake_gh_cli_pr_list_records_dir_of_each_call() {
        let fake = FakeGhCli::new();
        fake.pr_list(Path::new("/repo-a")).unwrap();
        fake.pr_list(Path::new("/repo-b")).unwrap();
        assert_eq!(
            fake.pr_list_calls(),
            vec![PathBuf::from("/repo-a"), PathBuf::from("/repo-b")]
        );
    }

    #[test]
    fn fake_gh_cli_pr_list_bounded_unconfigured_delegates_to_pr_list() {
        let prs = vec![PrInfo {
            number: 1,
            url: "https://github.com/example/repo/pull/1".to_string(),
            title: "Fix the thing".to_string(),
            body: String::new(),
            head_ref_name: "proj-372-fix".to_string(),
            base_ref_name: "main".to_string(),
        }];
        let fake = FakeGhCli::new().with_pr_list(Ok(prs.clone()));
        assert_eq!(
            fake.pr_list_bounded(Path::new("/repo"), Duration::from_secs(8))
                .unwrap(),
            prs
        );
    }

    #[test]
    fn fake_gh_cli_pr_list_bounded_configured_overrides_pr_list() {
        let fake = FakeGhCli::new()
            .with_pr_list(Ok(vec![]))
            .with_pr_list_bounded(Err(GhError::Timeout {
                command: "gh pr list".to_string(),
                seconds: 8,
            }));
        let err = fake
            .pr_list_bounded(Path::new("/repo"), Duration::from_secs(8))
            .unwrap_err();
        assert!(matches!(err, GhError::Timeout { .. }));
        assert_eq!(fake.pr_list_bounded_calls(), vec![PathBuf::from("/repo")]);
    }

    #[test]
    fn is_permanent_false_for_timeout() {
        let err = GhError::Timeout {
            command: "gh pr list".to_string(),
            seconds: 8,
        };
        assert!(!err.is_permanent());
    }

    // --- spawn_with_timeout ---
    //
    // Tested directly against ordinary subprocesses (not `gh`) so the
    // kill-on-timeout mechanism itself is covered without needing a real `gh`
    // binary or network -- see the function's doc comment.

    #[test]
    fn spawn_with_timeout_returns_output_for_a_fast_command() {
        let mut command = Command::new("echo");
        command.arg("hello");
        let output = spawn_with_timeout(command, "echo", Duration::from_secs(5)).unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hello");
    }

    #[test]
    fn spawn_with_timeout_kills_and_errors_on_a_hanging_command() {
        let mut command = Command::new("sleep");
        command.arg("30");
        let start = std::time::Instant::now();
        let err = spawn_with_timeout(command, "sleep", Duration::from_millis(200)).unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "should time out quickly, not wait for the full sleep"
        );
        match err {
            GhError::Timeout { command, seconds } => {
                assert_eq!(command, "sleep");
                assert_eq!(seconds, 0);
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    // --- issue_view ---

    #[test]
    fn issue_view_parses_successful_json() {
        let stdout = r#"{
            "number": 3,
            "url": "https://github.com/jowi-dev/tskmstr/issues/3",
            "title": "GitHub Issues as a ticket backend",
            "body": "Goal section",
            "state": "OPEN",
            "labels": [{"name": "tm:status/in-progress"}, {"name": "enhancement"}],
            "assignees": [{"login": "jowi-dev"}]
        }"#;
        let issue = interpret_issue_view_output("gh issue view", Some(0), stdout, "").unwrap();
        assert_eq!(issue.number, 3);
        assert_eq!(issue.state, IssueState::Open);
        assert_eq!(
            issue.labels,
            vec![
                "tm:status/in-progress".to_string(),
                "enhancement".to_string()
            ]
        );
        assert_eq!(issue.assignees, vec!["jowi-dev".to_string()]);
    }

    #[test]
    fn issue_view_closed_state_parses() {
        let stdout = r#"{
            "number": 1, "url": "u", "title": "t", "body": "b",
            "state": "CLOSED", "labels": [], "assignees": []
        }"#;
        let issue = interpret_issue_view_output("gh issue view", Some(0), stdout, "").unwrap();
        assert_eq!(issue.state, IssueState::Closed);
    }

    #[test]
    fn issue_view_malformed_json_is_a_parse_error() {
        let err =
            interpret_issue_view_output("gh issue view", Some(0), "not json", "").unwrap_err();
        assert!(matches!(err, GhError::Parse { .. }));
    }

    #[test]
    fn issue_view_failure_is_a_command_error() {
        let err = interpret_issue_view_output("gh issue view", Some(1), "", "gh: issue not found")
            .unwrap_err();
        match err {
            GhError::Command { stderr, .. } => assert!(stderr.contains("not found")),
            other => panic!("expected Command error, got {other:?}"),
        }
    }

    #[test]
    fn issue_view_signal_termination_is_a_command_error() {
        let err = interpret_issue_view_output("gh issue view", None, "", "").unwrap_err();
        assert!(matches!(
            err,
            GhError::Command {
                exit_code: None,
                ..
            }
        ));
    }

    #[test]
    fn fake_gh_cli_issue_view_records_calls_and_returns_configured_result() {
        let issue = IssueInfo {
            number: 3,
            url: "https://github.com/jowi-dev/tskmstr/issues/3".to_string(),
            title: "GitHub Issues as a ticket backend".to_string(),
            body: String::new(),
            state: IssueState::Open,
            labels: vec!["tm:status/todo".to_string()],
            assignees: Vec::new(),
        };
        let fake = FakeGhCli::new().with_issue_view(3, Ok(issue.clone()));

        assert_eq!(fake.issue_view("jowi-dev/tskmstr", 3).unwrap(), issue);
        assert_eq!(
            fake.issue_view_calls(),
            vec![("jowi-dev/tskmstr".to_string(), 3)]
        );
    }

    #[test]
    fn fake_gh_cli_issue_view_unconfigured_number_is_an_error() {
        let fake = FakeGhCli::new();
        let err = fake.issue_view("jowi-dev/tskmstr", 99).unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    // --- issue_list ---

    #[test]
    fn issue_list_args_include_state_limit_and_json_fields() {
        let filter = IssueListFilter::default();
        let args = issue_list_args("jowi-dev/tskmstr", &filter);
        assert_eq!(
            args,
            vec![
                "issue",
                "list",
                "-R",
                "jowi-dev/tskmstr",
                "--state",
                "open",
                "--limit",
                "200",
                "--json",
                ISSUE_JSON_FIELDS,
            ]
        );
    }

    #[test]
    fn issue_list_args_include_labels_and_assignee_when_set() {
        let filter = IssueListFilter {
            state: IssueListState::All,
            labels: vec!["tm:status/todo".to_string(), "bug".to_string()],
            assignee: Some("jowi-dev".to_string()),
            limit: 50,
        };
        let args = issue_list_args("jowi-dev/tskmstr", &filter);
        assert!(args.contains(&"--label".to_string()));
        assert!(args.contains(&"tm:status/todo,bug".to_string()));
        assert!(args.contains(&"--assignee".to_string()));
        assert!(args.contains(&"jowi-dev".to_string()));
        assert!(args.contains(&"all".to_string()));
    }

    #[test]
    fn issue_list_parses_successful_json_array() {
        let stdout = r#"[
            {"number": 1, "url": "u1", "title": "t1", "body": "", "state": "OPEN", "labels": [], "assignees": []},
            {"number": 2, "url": "u2", "title": "t2", "body": "", "state": "CLOSED", "labels": [], "assignees": []}
        ]"#;
        let issues = interpret_issue_list_output(Some(0), stdout, "").unwrap();
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].number, 1);
        assert_eq!(issues[1].state, IssueState::Closed);
    }

    #[test]
    fn issue_list_failure_is_a_command_error() {
        let err = interpret_issue_list_output(Some(1), "", "gh: not authenticated").unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn fake_gh_cli_issue_list_records_calls_and_returns_configured_result() {
        let fake = FakeGhCli::new().with_issue_list(Ok(vec![IssueInfo {
            number: 1,
            url: String::new(),
            title: "t".to_string(),
            body: String::new(),
            state: IssueState::Open,
            labels: Vec::new(),
            assignees: Vec::new(),
        }]));
        let filter = IssueListFilter::default();

        let result = fake.issue_list("jowi-dev/tskmstr", &filter).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(
            fake.issue_list_calls(),
            vec![("jowi-dev/tskmstr".to_string(), filter)]
        );
    }

    // --- issue_create ---

    #[test]
    fn issue_create_args_omit_label_and_assignee_flags_when_empty() {
        let req = IssueCreateRequest {
            title: "Fix the thing".to_string(),
            body: "Details".to_string(),
            labels: Vec::new(),
            assignees: Vec::new(),
        };
        let args = issue_create_args("jowi-dev/tskmstr", &req);
        assert_eq!(
            args,
            vec![
                "issue",
                "create",
                "-R",
                "jowi-dev/tskmstr",
                "--title",
                "Fix the thing",
                "--body",
                "Details",
            ]
        );
    }

    #[test]
    fn issue_create_args_include_labels_and_assignees_when_set() {
        let req = IssueCreateRequest {
            title: "Fix the thing".to_string(),
            body: "Details".to_string(),
            labels: vec!["tm:status/todo".to_string()],
            assignees: vec!["jowi-dev".to_string()],
        };
        let args = issue_create_args("jowi-dev/tskmstr", &req);
        assert!(args.contains(&"--label".to_string()));
        assert!(args.contains(&"tm:status/todo".to_string()));
        assert!(args.contains(&"--assignee".to_string()));
        assert!(args.contains(&"jowi-dev".to_string()));
    }

    #[test]
    fn parse_issue_number_from_url_extracts_trailing_segment() {
        assert_eq!(
            parse_issue_number_from_url("https://github.com/jowi-dev/tskmstr/issues/42\n"),
            Some(42)
        );
    }

    #[test]
    fn parse_issue_number_from_url_none_for_non_numeric_segment() {
        assert_eq!(
            parse_issue_number_from_url("https://github.com/jowi-dev/tskmstr"),
            None
        );
    }

    #[test]
    fn issue_create_success_returns_parsed_number() {
        let number = interpret_issue_create_output(
            Some(0),
            "https://github.com/jowi-dev/tskmstr/issues/42\n",
            "",
        )
        .unwrap();
        assert_eq!(number, 42);
    }

    #[test]
    fn issue_create_failure_is_a_command_error() {
        let err = interpret_issue_create_output(Some(1), "", "gh: validation failed").unwrap_err();
        match err {
            GhError::Command { stderr, .. } => assert!(stderr.contains("validation failed")),
            other => panic!("expected Command error, got {other:?}"),
        }
    }

    #[test]
    fn issue_create_unparseable_url_is_a_parse_error() {
        let err = interpret_issue_create_output(Some(0), "not a url", "").unwrap_err();
        assert!(matches!(err, GhError::Parse { .. }));
    }

    #[test]
    fn fake_gh_cli_issue_create_records_calls_and_returns_configured_result() {
        let created = IssueInfo {
            number: 42,
            url: "https://github.com/jowi-dev/tskmstr/issues/42".to_string(),
            title: "Fix the thing".to_string(),
            body: String::new(),
            state: IssueState::Open,
            labels: Vec::new(),
            assignees: Vec::new(),
        };
        let fake = FakeGhCli::new().with_issue_create_result(Ok(created.clone()));
        let req = IssueCreateRequest {
            title: "Fix the thing".to_string(),
            body: "Details".to_string(),
            labels: Vec::new(),
            assignees: Vec::new(),
        };

        let result = fake.issue_create("jowi-dev/tskmstr", &req).unwrap();
        assert_eq!(result, created);
        assert_eq!(
            fake.issue_create_calls(),
            vec![("jowi-dev/tskmstr".to_string(), req)]
        );
    }

    // --- pr_merge ---

    #[test]
    fn repo_merge_settings_json_fields_stay_valid() {
        // Pinned like `PR_STATE_JSON_FIELDS`: `gh` silently has different
        // `--json` field sets per subcommand, and an invalid field fails
        // every call, forever. These three are validated against
        // `gh repo view --json` (gh 2.x).
        assert_eq!(
            REPO_MERGE_SETTINGS_JSON_FIELDS,
            "mergeCommitAllowed,squashMergeAllowed,rebaseMergeAllowed"
        );
    }

    #[test]
    fn interpret_repo_merge_settings_output_parses_allowed_methods() {
        let settings = interpret_repo_merge_settings_output(
            Some(0),
            r#"{"mergeCommitAllowed":false,"squashMergeAllowed":true,"rebaseMergeAllowed":false}"#,
            "",
        )
        .expect("should parse");
        assert!(!settings.merge_commit_allowed);
        assert!(settings.squash_merge_allowed);
        assert!(!settings.rebase_merge_allowed);
    }

    #[test]
    fn interpret_repo_merge_settings_output_nonzero_exit_is_command_error() {
        let err = interpret_repo_merge_settings_output(Some(1), "", "boom").unwrap_err();
        match err {
            GhError::Command { command, .. } => assert_eq!(command, "gh repo view"),
            other => panic!("expected Command error, got {other:?}"),
        }
    }

    #[test]
    fn repo_merge_method_prefers_merge_commit_then_squash_then_rebase() {
        let settings = |merge, squash, rebase| RawRepoMergeSettings {
            merge_commit_allowed: merge,
            squash_merge_allowed: squash,
            rebase_merge_allowed: rebase,
        };
        assert_eq!(
            repo_merge_method(&settings(true, true, true)),
            Some(RepoMergeMethod::MergeCommit)
        );
        assert_eq!(
            repo_merge_method(&settings(false, true, true)),
            Some(RepoMergeMethod::Squash)
        );
        assert_eq!(
            repo_merge_method(&settings(false, false, true)),
            Some(RepoMergeMethod::Rebase)
        );
        assert_eq!(repo_merge_method(&settings(false, false, false)), None);
    }

    #[test]
    fn merge_method_flag_prefers_merge_then_squash_then_rebase() {
        let all = RawRepoMergeSettings {
            merge_commit_allowed: true,
            squash_merge_allowed: true,
            rebase_merge_allowed: true,
        };
        assert_eq!(merge_method_flag(&all), Some("--merge"));

        let squash_and_rebase = RawRepoMergeSettings {
            merge_commit_allowed: false,
            ..all
        };
        assert_eq!(merge_method_flag(&squash_and_rebase), Some("--squash"));

        let rebase_only = RawRepoMergeSettings {
            merge_commit_allowed: false,
            squash_merge_allowed: false,
            rebase_merge_allowed: true,
        };
        assert_eq!(merge_method_flag(&rebase_only), Some("--rebase"));
    }

    #[test]
    fn merge_method_flag_none_when_no_method_enabled() {
        let none = RawRepoMergeSettings {
            merge_commit_allowed: false,
            squash_merge_allowed: false,
            rebase_merge_allowed: false,
        };
        assert_eq!(merge_method_flag(&none), None);
    }

    #[test]
    fn pr_merge_args_pass_number_and_method_flag() {
        assert_eq!(
            pr_merge_args(42, "--squash"),
            ["pr", "merge", "42", "--squash"]
        );
    }

    #[test]
    fn fake_pr_merge_records_dir_and_number() {
        let fake = FakeGhCli::new();
        fake.pr_merge(Path::new("/repo"), 7, Duration::from_secs(1))
            .expect("default fake pr_merge succeeds");
        assert_eq!(fake.pr_merge_calls(), vec![(PathBuf::from("/repo"), 7)]);
    }

    // --- issue_edit ---

    #[test]
    fn issue_edit_args_none_when_no_label_or_assignee_change() {
        let req = IssueEditRequest {
            state: Some(IssueStateChange::Close),
            ..Default::default()
        };
        assert_eq!(issue_edit_args("jowi-dev/tskmstr", 3, &req), None);
    }

    #[test]
    fn issue_edit_args_body_only_change_builds_body_flag() {
        let req = IssueEditRequest {
            body: Some("new body".to_string()),
            ..Default::default()
        };
        let args = issue_edit_args("jowi-dev/tskmstr", 3, &req).unwrap();
        assert_eq!(
            args,
            vec![
                "issue",
                "edit",
                "3",
                "-R",
                "jowi-dev/tskmstr",
                "--body",
                "new body",
            ]
        );
    }

    #[test]
    fn issue_edit_args_build_add_and_remove_flags() {
        let req = IssueEditRequest {
            add_labels: vec!["tm:status/in-progress".to_string()],
            remove_labels: vec!["tm:status/todo".to_string()],
            add_assignees: vec!["jowi-dev".to_string()],
            remove_assignees: vec!["other-dev".to_string()],
            state: None,
            body: None,
        };
        let args = issue_edit_args("jowi-dev/tskmstr", 3, &req).unwrap();
        assert_eq!(
            args,
            vec![
                "issue",
                "edit",
                "3",
                "-R",
                "jowi-dev/tskmstr",
                "--add-label",
                "tm:status/in-progress",
                "--remove-label",
                "tm:status/todo",
                "--add-assignee",
                "jowi-dev",
                "--remove-assignee",
                "other-dev",
            ]
        );
    }

    #[test]
    fn fake_gh_cli_issue_edit_records_calls() {
        let fake = FakeGhCli::new();
        let req = IssueEditRequest {
            add_labels: vec!["tm:status/in-progress".to_string()],
            state: Some(IssueStateChange::Close),
            ..Default::default()
        };

        fake.issue_edit("jowi-dev/tskmstr", 3, &req).unwrap();

        assert_eq!(
            fake.issue_edit_calls(),
            vec![("jowi-dev/tskmstr".to_string(), 3, req)]
        );
    }

    #[test]
    fn fake_gh_cli_issue_edit_seeded_error_is_returned() {
        let fake = FakeGhCli::new().with_issue_edit_result(Err(GhError::Command {
            command: "gh issue edit".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        }));

        let err = fake
            .issue_edit("jowi-dev/tskmstr", 3, &IssueEditRequest::default())
            .unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    // --- issue_comment ---

    #[test]
    fn fake_gh_cli_records_issue_comment_calls() {
        let fake = FakeGhCli::new();

        fake.issue_comment("jowi-dev/tskmstr", 3, "Looks good.")
            .unwrap();

        assert_eq!(
            fake.issue_comment_calls(),
            vec![("jowi-dev/tskmstr".to_string(), 3, "Looks good.".to_string())]
        );
    }

    #[test]
    fn fake_gh_cli_issue_comment_seeded_error_is_returned() {
        let fake = FakeGhCli::new().with_issue_comment_result(Err(GhError::Command {
            command: "gh issue comment".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        }));

        let err = fake
            .issue_comment("jowi-dev/tskmstr", 3, "body")
            .unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    // --- issue_dependencies ---

    #[test]
    fn split_repo_slug_splits_owner_and_name() {
        assert_eq!(
            split_repo_slug("jowi-dev/tskmstr").unwrap(),
            ("jowi-dev", "tskmstr")
        );
    }

    #[test]
    fn split_repo_slug_rejects_malformed_slugs() {
        assert!(split_repo_slug("no-slash").is_err());
        assert!(split_repo_slug("/tskmstr").is_err());
        assert!(split_repo_slug("jowi-dev/").is_err());
        assert!(split_repo_slug("jowi-dev/tskmstr/extra").is_err());
    }

    #[test]
    fn issue_dependencies_parses_blocked_by_and_blocking() {
        let stdout = r#"{
            "data": {
                "repository": {
                    "issue": {
                        "blockedBy": {
                            "nodes": [
                                {"number": 1, "title": "Provider trait", "state": "CLOSED", "url": "u1"}
                            ]
                        },
                        "blocking": {
                            "nodes": [
                                {"number": 5, "title": "Dogfood", "state": "OPEN", "url": "u5"}
                            ]
                        }
                    }
                }
            }
        }"#;
        let deps = interpret_issue_dependencies_output(Some(0), stdout, "", 3).unwrap();
        assert_eq!(deps.blocked_by.len(), 1);
        assert_eq!(deps.blocked_by[0].number, 1);
        assert_eq!(deps.blocked_by[0].state, IssueState::Closed);
        assert_eq!(deps.blocking.len(), 1);
        assert_eq!(deps.blocking[0].number, 5);
    }

    #[test]
    fn issue_dependencies_null_issue_is_a_parse_error_naming_the_number() {
        let stdout = r#"{"data": {"repository": {"issue": null}}}"#;
        let err = interpret_issue_dependencies_output(Some(0), stdout, "", 3).unwrap_err();
        match err {
            GhError::Parse { message, .. } => assert!(message.contains('3')),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn issue_dependencies_failure_is_a_command_error() {
        let err = interpret_issue_dependencies_output(Some(1), "", "gh: rate limit exceeded", 3)
            .unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn fake_gh_cli_issue_dependencies_defaults_to_empty() {
        let fake = FakeGhCli::new();
        let deps = fake.issue_dependencies("jowi-dev/tskmstr", 3).unwrap();
        assert_eq!(deps, IssueDependencies::default());
        assert_eq!(
            fake.issue_dependencies_calls(),
            vec![("jowi-dev/tskmstr".to_string(), 3)]
        );
    }

    #[test]
    fn fake_gh_cli_issue_dependencies_returns_configured_result() {
        let deps = IssueDependencies {
            blocked_by: vec![IssueRef {
                number: 1,
                title: "Provider trait".to_string(),
                state: IssueState::Closed,
                url: "u1".to_string(),
            }],
            blocking: Vec::new(),
            parent: None,
        };
        let fake = FakeGhCli::new().with_issue_dependencies(3, Ok(deps.clone()));

        assert_eq!(
            fake.issue_dependencies("jowi-dev/tskmstr", 3).unwrap(),
            deps
        );
    }

    // --- issues_blocked_by (batched, GitHub issue #62) ---

    #[test]
    fn issues_blocked_by_query_aliases_one_issue_field_per_number() {
        let query = issues_blocked_by_query(&[3, 17]);
        assert!(query.contains("i3: issue(number: 3)"), "{query}");
        assert!(query.contains("i17: issue(number: 17)"), "{query}");
        assert_eq!(query.matches("blockedBy(first: 100)").count(), 2);
    }

    #[test]
    fn issues_blocked_by_parses_each_aliased_issue() {
        let stdout = r#"{
            "data": {
                "repository": {
                    "i3": {"blockedBy": {"nodes": [
                        {"number": 1, "title": "Provider trait", "state": "OPEN", "url": "u1"}
                    ]}},
                    "i17": {"blockedBy": {"nodes": []}}
                }
            }
        }"#;
        let map = interpret_issues_blocked_by_output(Some(0), stdout, "").unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map[&3].len(), 1);
        assert_eq!(map[&3][0].number, 1);
        assert_eq!(map[&3][0].state, IssueState::Open);
        assert!(map[&17].is_empty());
    }

    #[test]
    fn issues_blocked_by_null_issue_is_a_parse_error_naming_the_number() {
        let stdout = r#"{"data": {"repository": {"i3": null}}}"#;
        let err = interpret_issues_blocked_by_output(Some(0), stdout, "").unwrap_err();
        match err {
            GhError::Parse { message, .. } => assert!(message.contains("#3"), "{message}"),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn issues_blocked_by_failure_is_a_command_error() {
        let err =
            interpret_issues_blocked_by_output(Some(1), "", "gh: rate limit exceeded").unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn shell_issues_blocked_by_with_no_numbers_makes_no_call() {
        // An empty alias list would be an invalid GraphQL selection set; the
        // empty case must short-circuit before ever spawning `gh`.
        let map = ShellGhCli
            .issues_blocked_by("jowi-dev/tskmstr", &[])
            .unwrap();
        assert!(map.is_empty());
    }

    #[test]
    fn fake_gh_cli_issues_blocked_by_defaults_each_number_to_empty_and_logs_one_call() {
        let blocker = IssueRef {
            number: 1,
            title: "Provider trait".to_string(),
            state: IssueState::Open,
            url: "u1".to_string(),
        };
        let fake = FakeGhCli::new().with_issue_blocked_by(3, vec![blocker.clone()]);

        let map = fake.issues_blocked_by("jowi-dev/tskmstr", &[3, 4]).unwrap();

        assert_eq!(map[&3], vec![blocker]);
        assert!(map[&4].is_empty());
        assert_eq!(
            fake.issues_blocked_by_calls(),
            vec![("jowi-dev/tskmstr".to_string(), vec![3, 4])]
        );
    }

    #[test]
    fn fake_gh_cli_issues_blocked_by_returns_configured_error() {
        let fake = FakeGhCli::new().with_issues_blocked_by_error(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        });
        assert!(fake.issues_blocked_by("jowi-dev/tskmstr", &[3]).is_err());
    }

    // --- issues_dependencies (batched, both directions, GitHub issue #154) ---

    #[test]
    fn issues_dependencies_query_aliases_one_issue_field_per_number_with_both_sides() {
        let query = issues_dependencies_query(&[3, 17]);
        assert!(query.contains("i3: issue(number: 3)"), "{query}");
        assert!(query.contains("i17: issue(number: 17)"), "{query}");
        assert_eq!(query.matches("blockedBy(first: 100)").count(), 2);
        assert_eq!(query.matches("blocking(first: 100)").count(), 2);
    }

    #[test]
    fn issues_dependencies_parses_both_sides_of_each_aliased_issue() {
        let stdout = r#"{
            "data": {
                "repository": {
                    "i3": {
                        "blockedBy": {"nodes": [
                            {"number": 1, "title": "Provider trait", "state": "OPEN", "url": "u1"}
                        ]},
                        "blocking": {"nodes": []}
                    },
                    "i17": {
                        "blockedBy": {"nodes": []},
                        "blocking": {"nodes": [
                            {"number": 20, "title": "Board", "state": "CLOSED", "url": "u20"}
                        ]}
                    }
                }
            }
        }"#;
        let map = interpret_issues_dependencies_output(Some(0), stdout, "").unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map[&3].blocked_by.len(), 1);
        assert_eq!(map[&3].blocked_by[0].number, 1);
        assert!(map[&3].blocking.is_empty());
        assert!(map[&17].blocked_by.is_empty());
        assert_eq!(map[&17].blocking.len(), 1);
        assert_eq!(map[&17].blocking[0].number, 20);
        assert_eq!(map[&17].blocking[0].state, IssueState::Closed);
        assert!(map[&3].parent.is_none());
        assert!(map[&17].parent.is_none());
    }

    #[test]
    fn issues_dependencies_null_issue_is_a_parse_error_naming_the_number() {
        let stdout = r#"{"data": {"repository": {"i3": null}}}"#;
        let err = interpret_issues_dependencies_output(Some(0), stdout, "").unwrap_err();
        match err {
            GhError::Parse { message, .. } => assert!(message.contains("#3"), "{message}"),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn issues_dependencies_failure_is_a_command_error() {
        let err = interpret_issues_dependencies_output(Some(1), "", "gh: rate limit exceeded")
            .unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn shell_issues_dependencies_with_no_numbers_makes_no_call() {
        // An empty alias list would be an invalid GraphQL selection set; the
        // empty case must short-circuit before ever spawning `gh`.
        let map = ShellGhCli
            .issues_dependencies("jowi-dev/tskmstr", &[])
            .unwrap();
        assert!(map.is_empty());
    }

    #[test]
    fn fake_gh_cli_issues_dependencies_defaults_each_number_to_empty_and_logs_one_call() {
        let deps = IssueDependencies {
            blocking: vec![IssueRef {
                number: 9,
                title: "Unlocked".to_string(),
                state: IssueState::Open,
                url: "u9".to_string(),
            }],
            ..Default::default()
        };
        let fake = FakeGhCli::new().with_issues_dependencies(3, deps.clone());

        let map = fake
            .issues_dependencies("jowi-dev/tskmstr", &[3, 4])
            .unwrap();

        assert_eq!(map[&3], deps);
        assert_eq!(map[&4], IssueDependencies::default());
        assert_eq!(
            fake.issues_dependencies_calls(),
            vec![("jowi-dev/tskmstr".to_string(), vec![3, 4])]
        );
    }

    #[test]
    fn fake_gh_cli_issues_dependencies_returns_configured_error() {
        let fake = FakeGhCli::new().with_issues_dependencies_error(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        });
        assert!(fake.issues_dependencies("jowi-dev/tskmstr", &[3]).is_err());
    }

    // --- issue dependency mutations (phase 6) ---

    #[test]
    fn interpret_issue_node_ids_output_parses_both_ids() {
        let stdout = r#"{"data":{"repository":{"blocker":{"id":"I_1"},"blocked":{"id":"I_2"}}}}"#;
        let (blocker_id, blocked_id) =
            interpret_issue_node_ids_output(Some(0), stdout, "", 1, 2).unwrap();
        assert_eq!(blocker_id, "I_1");
        assert_eq!(blocked_id, "I_2");
    }

    #[test]
    fn interpret_issue_node_ids_output_missing_blocker_is_a_parse_error() {
        let stdout = r#"{"data":{"repository":{"blocker":null,"blocked":{"id":"I_2"}}}}"#;
        let err = interpret_issue_node_ids_output(Some(0), stdout, "", 1, 2).unwrap_err();
        assert!(matches!(err, GhError::Parse { message, .. } if message.contains('1')));
    }

    #[test]
    fn interpret_issue_node_ids_output_missing_repository_is_a_parse_error() {
        let stdout = r#"{"data":{"repository":null}}"#;
        let err = interpret_issue_node_ids_output(Some(0), stdout, "", 1, 2).unwrap_err();
        assert!(matches!(err, GhError::Parse { .. }));
    }

    #[test]
    fn interpret_issue_node_ids_output_failure_is_a_command_error() {
        let err = interpret_issue_node_ids_output(Some(1), "", "boom", 1, 2).unwrap_err();
        assert!(matches!(
            err,
            GhError::Command {
                exit_code: Some(1),
                ..
            }
        ));
    }

    #[test]
    fn fake_gh_cli_create_issue_dependency_records_calls() {
        let fake = FakeGhCli::new();

        fake.create_issue_dependency("jowi-dev/tskmstr", 1, 2)
            .unwrap();

        assert_eq!(
            fake.create_issue_dependency_calls(),
            vec![("jowi-dev/tskmstr".to_string(), 1, 2)]
        );
    }

    #[test]
    fn fake_gh_cli_delete_issue_dependency_records_calls() {
        let fake = FakeGhCli::new();

        fake.delete_issue_dependency("jowi-dev/tskmstr", 1, 2)
            .unwrap();

        assert_eq!(
            fake.delete_issue_dependency_calls(),
            vec![("jowi-dev/tskmstr".to_string(), 1, 2)]
        );
    }

    #[test]
    fn fake_gh_cli_create_issue_dependency_seeded_error_is_returned() {
        let fake = FakeGhCli::new().with_create_issue_dependency_result(Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        }));

        let err = fake.create_issue_dependency("jowi-dev/tskmstr", 1, 2);

        assert!(err.is_err());
    }

    // --- sub-issues (GitHub issue #158) ---

    fn parent_ref(number: u64, repo: &str) -> IssueParent {
        IssueParent {
            node_id: format!("I_{number}"),
            repo: repo.to_string(),
            number,
            title: "Epic".to_string(),
        }
    }

    #[test]
    fn issue_dependencies_parses_the_parent_issue() {
        let stdout = r#"{"data": {"repository": {"issue": {
            "blockedBy": {"nodes": []},
            "blocking": {"nodes": []},
            "parent": {"id": "I_1", "number": 1, "title": "Epic",
                       "repository": {"nameWithOwner": "jowi-dev/tskmstr"}}
        }}}}"#;
        let deps = interpret_issue_dependencies_output(Some(0), stdout, "", 3).unwrap();
        assert_eq!(deps.parent, Some(parent_ref(1, "jowi-dev/tskmstr")));
    }

    #[test]
    fn issue_dependencies_null_parent_is_none() {
        let stdout = r#"{"data": {"repository": {"issue": {
            "blockedBy": {"nodes": []},
            "blocking": {"nodes": []},
            "parent": null
        }}}}"#;
        let deps = interpret_issue_dependencies_output(Some(0), stdout, "", 3).unwrap();
        assert_eq!(deps.parent, None);
    }

    #[test]
    fn issue_dependencies_query_selects_the_parent() {
        assert!(ISSUE_DEPENDENCIES_QUERY.contains("parent {"));
    }

    #[test]
    fn issues_parents_query_aliases_one_issue_field_per_number() {
        let query = issues_parents_query(&[3, 17]);
        assert!(query.contains("i3: issue(number: 3)"), "{query}");
        assert!(query.contains("i17: issue(number: 17)"), "{query}");
        assert_eq!(query.matches("parent {").count(), 2);
    }

    #[test]
    fn issues_parents_parses_each_aliased_issue() {
        let stdout = r#"{"data": {"repository": {
            "i3": {"parent": {"id": "I_1", "number": 1, "title": "Epic",
                              "repository": {"nameWithOwner": "jowi-dev/tskmstr"}}},
            "i17": {"parent": null}
        }}}"#;
        let map = interpret_issues_parents_output(Some(0), stdout, "").unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map[&3], Some(parent_ref(1, "jowi-dev/tskmstr")));
        assert_eq!(map[&17], None);
    }

    #[test]
    fn issues_parents_null_issue_is_a_parse_error_naming_the_number() {
        let stdout = r#"{"data": {"repository": {"i3": null}}}"#;
        let err = interpret_issues_parents_output(Some(0), stdout, "").unwrap_err();
        match err {
            GhError::Parse { message, .. } => assert!(message.contains("#3"), "{message}"),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn issues_parents_failure_is_a_command_error() {
        let err =
            interpret_issues_parents_output(Some(1), "", "gh: rate limit exceeded").unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn shell_issues_parents_with_no_numbers_makes_no_call() {
        let map = ShellGhCli.issues_parents("jowi-dev/tskmstr", &[]).unwrap();
        assert!(map.is_empty());
    }

    #[test]
    fn sub_issues_parses_each_child_with_its_repo() {
        let stdout = r#"{"data": {"repository": {"issue": {"subIssues": {"nodes": [
            {"number": 2, "url": "u2", "title": "Child", "body": "b", "state": "OPEN",
             "labels": {"nodes": [{"name": "tm:status/in-progress"}]},
             "assignees": {"nodes": [{"login": "jowi-dev"}]},
             "repository": {"nameWithOwner": "jowi-dev/tskmstr"}},
            {"number": 7, "url": "u7", "title": "Elsewhere", "body": "", "state": "CLOSED",
             "labels": {"nodes": []},
             "assignees": {"nodes": []},
             "repository": {"nameWithOwner": "jowi-dev/devtools"}}
        ]}}}}}"#;
        let children = interpret_sub_issues_output(Some(0), stdout, "", 1).unwrap();
        assert_eq!(
            children,
            vec![
                SubIssue {
                    repo: "jowi-dev/tskmstr".to_string(),
                    info: IssueInfo {
                        number: 2,
                        url: "u2".to_string(),
                        title: "Child".to_string(),
                        body: "b".to_string(),
                        state: IssueState::Open,
                        labels: vec!["tm:status/in-progress".to_string()],
                        assignees: vec!["jowi-dev".to_string()],
                    },
                },
                SubIssue {
                    repo: "jowi-dev/devtools".to_string(),
                    info: IssueInfo {
                        number: 7,
                        url: "u7".to_string(),
                        title: "Elsewhere".to_string(),
                        body: String::new(),
                        state: IssueState::Closed,
                        labels: Vec::new(),
                        assignees: Vec::new(),
                    },
                },
            ]
        );
    }

    #[test]
    fn sub_issues_null_issue_is_a_parse_error_naming_the_number() {
        let stdout = r#"{"data": {"repository": {"issue": null}}}"#;
        let err = interpret_sub_issues_output(Some(0), stdout, "", 1).unwrap_err();
        match err {
            GhError::Parse { message, .. } => assert!(message.contains("#1"), "{message}"),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn sub_issues_failure_is_a_command_error() {
        let err = interpret_sub_issues_output(Some(1), "", "boom", 1).unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }

    #[test]
    fn issue_node_id_parses_the_id() {
        let stdout = r#"{"data": {"repository": {"issue": {"id": "I_2"}}}}"#;
        assert_eq!(
            interpret_issue_node_id_output(Some(0), stdout, "", 2).unwrap(),
            "I_2"
        );
    }

    #[test]
    fn issue_node_id_null_issue_is_a_parse_error_naming_the_number() {
        let stdout = r#"{"data": {"repository": {"issue": null}}}"#;
        let err = interpret_issue_node_id_output(Some(0), stdout, "", 2).unwrap_err();
        match err {
            GhError::Parse { message, .. } => assert!(message.contains("#2"), "{message}"),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn add_sub_issue_mutation_replaces_an_existing_parent() {
        assert!(ADD_SUB_ISSUE_MUTATION.contains("replaceParent: true"));
    }

    #[test]
    fn fake_gh_cli_issues_parents_defaults_to_none_and_logs_one_call() {
        let fake = FakeGhCli::new().with_issue_parent(3, parent_ref(1, "jowi-dev/tskmstr"));

        let map = fake.issues_parents("jowi-dev/tskmstr", &[3, 4]).unwrap();

        assert_eq!(map[&3], Some(parent_ref(1, "jowi-dev/tskmstr")));
        assert_eq!(map[&4], None);
        assert_eq!(
            fake.issues_parents_calls(),
            vec![("jowi-dev/tskmstr".to_string(), vec![3, 4])]
        );
    }

    #[test]
    fn fake_gh_cli_issues_parents_returns_configured_error() {
        let fake = FakeGhCli::new().with_issues_parents_error(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        });
        assert!(fake.issues_parents("jowi-dev/tskmstr", &[3]).is_err());
    }

    #[test]
    fn fake_gh_cli_sub_issues_defaults_to_empty_and_returns_configured_children() {
        let child = SubIssue {
            repo: "jowi-dev/tskmstr".to_string(),
            info: IssueInfo {
                number: 2,
                url: "u2".to_string(),
                title: "Child".to_string(),
                body: String::new(),
                state: IssueState::Open,
                labels: Vec::new(),
                assignees: Vec::new(),
            },
        };
        let fake = FakeGhCli::new().with_sub_issues(1, vec![child.clone()]);

        assert_eq!(fake.sub_issues("jowi-dev/tskmstr", 1).unwrap(), vec![child]);
        assert!(fake.sub_issues("jowi-dev/tskmstr", 5).unwrap().is_empty());
        assert_eq!(
            fake.sub_issues_calls(),
            vec![
                ("jowi-dev/tskmstr".to_string(), 1),
                ("jowi-dev/tskmstr".to_string(), 5)
            ]
        );
    }

    #[test]
    fn fake_gh_cli_add_and_remove_sub_issue_record_calls() {
        let fake = FakeGhCli::new();
        let parent = parent_ref(1, "jowi-dev/tskmstr");

        fake.add_sub_issue("jowi-dev/tskmstr", 1, 2).unwrap();
        fake.remove_sub_issue("jowi-dev/tskmstr", 2, &parent)
            .unwrap();

        assert_eq!(
            fake.add_sub_issue_calls(),
            vec![("jowi-dev/tskmstr".to_string(), 1, 2)]
        );
        assert_eq!(
            fake.remove_sub_issue_calls(),
            vec![("jowi-dev/tskmstr".to_string(), 2, parent)]
        );
    }

    #[test]
    fn fake_gh_cli_add_sub_issue_seeded_error_is_returned() {
        let fake = FakeGhCli::new().with_add_sub_issue_result(Err(GhError::Command {
            command: "gh api graphql".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        }));
        assert!(fake.add_sub_issue("jowi-dev/tskmstr", 1, 2).is_err());
    }

    // --- repo_assignees / label_create (phase 5) ---

    #[test]
    fn interpret_repo_assignees_output_parses_logins() {
        let stdout = r#"[{"login":"jowi-dev","id":1},{"login":"octocat","id":2}]"#;
        let logins = interpret_repo_assignees_output(Some(0), stdout, "").unwrap();
        assert_eq!(logins, vec!["jowi-dev".to_string(), "octocat".to_string()]);
    }

    #[test]
    fn interpret_repo_assignees_output_empty_list() {
        let logins = interpret_repo_assignees_output(Some(0), "[]", "").unwrap();
        assert!(logins.is_empty());
    }

    #[test]
    fn interpret_repo_assignees_output_command_failure() {
        let err = interpret_repo_assignees_output(Some(1), "", "not found").unwrap_err();
        assert!(matches!(
            err,
            GhError::Command {
                exit_code: Some(1),
                ..
            }
        ));
    }

    #[test]
    fn interpret_repo_assignees_output_parse_failure() {
        let err = interpret_repo_assignees_output(Some(0), "not json", "").unwrap_err();
        assert!(matches!(err, GhError::Parse { .. }));
    }

    #[test]
    fn fake_gh_cli_repo_assignees_defaults_to_empty() {
        let fake = FakeGhCli::new();
        assert_eq!(
            fake.repo_assignees("jowi-dev/tskmstr").unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            fake.repo_assignees_calls(),
            vec!["jowi-dev/tskmstr".to_string()]
        );
    }

    #[test]
    fn fake_gh_cli_repo_assignees_returns_configured_result() {
        let fake = FakeGhCli::new()
            .with_repo_assignees(Ok(vec!["jowi-dev".to_string(), "octocat".to_string()]));
        assert_eq!(
            fake.repo_assignees("jowi-dev/tskmstr").unwrap(),
            vec!["jowi-dev".to_string(), "octocat".to_string()]
        );
    }

    #[test]
    fn fake_gh_cli_label_create_records_call_and_succeeds_by_default() {
        let fake = FakeGhCli::new();
        fake.label_create(
            "jowi-dev/tskmstr",
            "tm:status/todo",
            "ededed",
            "To Do (tskmstr)",
        )
        .unwrap();
        assert_eq!(
            fake.label_create_calls(),
            vec![(
                "jowi-dev/tskmstr".to_string(),
                "tm:status/todo".to_string(),
                "ededed".to_string(),
                "To Do (tskmstr)".to_string(),
            )]
        );
    }

    #[test]
    fn fake_gh_cli_label_create_returns_configured_error() {
        let fake = FakeGhCli::new().with_label_create_result(Err(GhError::Command {
            command: "gh label create".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        }));
        let err = fake
            .label_create("jowi-dev/tskmstr", "tm:status/todo", "ededed", "")
            .unwrap_err();
        assert!(matches!(err, GhError::Command { .. }));
    }
}
