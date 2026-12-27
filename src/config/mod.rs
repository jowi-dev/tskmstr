//! Configuration loading with global/repo override precedence.
//!
//! tskmstr reads a global config file (`~/.config/tskmstr/config.toml`) and,
//! optionally, a repo-local override file (`.tskmstr.toml`) in the current
//! repository root. Fields present in the repo file take precedence over the
//! global file. The merged result must supply all required fields or
//! [`ConfigError::MissingField`] is returned.
//!
//! An optional `[backend]` table selects which ticket provider a config
//! uses (see [`BackendKind`]); it defaults to Jira when absent, so an
//! existing config with no `[backend]` table keeps working unchanged.
//! [`merge`] validates the selected provider's own required fields — for
//! Jira, the top-level `jira_base_url`/`jira_email`/`default_project_key`
//! fields, unconditionally required before `[backend]` existed and now
//! required only when Jira is the selected provider. A provider name that
//! doesn't parse into a [`BackendKind`] at all is
//! [`ConfigError::InvalidProvider`]; a recognized name with no adapter
//! implementation yet (currently `"github"`, see GitHub issue #3) is
//! [`ConfigError::ProviderNotImplemented`] — [`load`]/[`merge`] never
//! panics or silently falls back to Jira for either case.
//!
//! An optional `[agent]` table selects which AI coding agent a config uses
//! (see [`AgentKind`]); it defaults to Claude when absent, so an existing
//! config with no `[agent]` table keeps working unchanged. A runner name
//! that doesn't parse into an [`AgentKind`] is [`ConfigError::InvalidRunner`].
//! See GitHub issue #17 and `docs/plans/agent-runner.md`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

mod backend_identity;
pub mod manifest;
pub use backend_identity::{
    BackendIdentity, BackendIdentityResolver, FakeBackendIdentityResolver,
    FsBackendIdentityResolver, compatible_lane_names, resolve_audit_host_dir,
    session_slug_from_scope,
};

/// Default for [`Config::epic_issue_type`]: Jira Cloud's stock epic type.
pub const DEFAULT_EPIC_ISSUE_TYPE: &str = "Epic";

/// Raw, partially-specified configuration as parsed directly from TOML.
///
/// Every field is optional because either the global or the repo file alone
/// may omit any given setting; the two are merged by [`merge`].
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawConfig {
    /// Base URL of the Jira instance, e.g. `https://example.atlassian.net`.
    pub jira_base_url: Option<String>,
    /// Email address used for Jira basic auth.
    pub jira_email: Option<String>,
    /// Default Jira project key used when none is specified explicitly.
    pub default_project_key: Option<String>,
    /// Jira issue type name `tm` creates epics as and recognizes epics by.
    /// Defaults to `"Epic"`; set it for a project whose epic type is named
    /// something else.
    pub epic_issue_type: Option<String>,
    /// Default Jira account ID to assign new tickets to.
    pub default_assignee_account_id: Option<String>,
    /// Workflow status name to transition an auto-created ticket to, e.g.
    /// `"In Review"`.
    ///
    /// Applies to tickets auto-created by `tm pr create` /
    /// `tm pr status --auto-ticket`, and to a pre-existing ticket that
    /// `tm pr create` associates with a newly opened PR (unless that ticket
    /// is already in the target status). Also applied advisorily by
    /// `tm work run` when a finished lane run has a PR, however it was
    /// opened (GitHub issue #92). `tm ticket <KEY>` never
    /// transitions a ticket's status. When unset, tickets are left in
    /// whatever status they're already in.
    pub status_on_pr: Option<String>,
    /// Workflow status name to transition a ticket to right after
    /// `tm ticket create` makes it, e.g. `"In Progress"`.
    ///
    /// Jira's create-issue API can't set status directly, so without this
    /// setting a newly created ticket is left in the workflow's initial
    /// status.
    pub status_on_create: Option<String>,
    /// Workflow status name to transition a ticket to after its PR is
    /// merged from the board, e.g. `"Done"`.
    ///
    /// Applied advisorily after a successful merge, exactly like
    /// `status_on_pr`. When unset, a merge moves no ticket: there is no
    /// safe universal default (in some repos a merged PR means the work
    /// shipped; in others the root branch is a staging branch and a human
    /// moves the ticket when it actually ships), so absence means "merge
    /// only".
    pub status_on_merge: Option<String>,
    /// Workflow status name to transition a ticket to when a tracked run
    /// starts against it, e.g. `"In Progress"`.
    ///
    /// Applied advisorily by `tm work run` (both the interactive and the
    /// detached headless path) around the moment its run row is created —
    /// the point tm *knows* work is beginning — exactly like `status_on_pr`:
    /// a provider failure warns and the run proceeds, and a ticket already in
    /// the target status is a silent no-op. A lane-only (ticketless) run has
    /// nothing to move and skips it. When unset, a run starts without moving
    /// its ticket (the pre-`status_on_run_start` behavior).
    pub status_on_run_start: Option<String>,
    /// Override path for the run-state SQLite database used by `tm runs`.
    ///
    /// When unset, `tm runs` falls back to
    /// [`crate::runs::default_db_path`]. Set here (typically in a repo-local
    /// `.tskmstr.toml`) so that a project's runs stay in the project rather
    /// than the shared per-user default.
    pub run_db_path: Option<String>,
    /// GitHub bot logins whose PR review threads count as "bot findings",
    /// e.g. `cursor[bot]`.
    ///
    /// When unset in both global and repo config, defaults to
    /// `["cursor[bot]"]`.
    pub review_bots: Option<Vec<String>>,
    /// Workflow status names, in the order the board's columns should show
    /// them, e.g. `["To Do", "In Progress", "Code Review"]`.
    ///
    /// Matching against a ticket's status name is case-insensitive.
    /// Statuses not listed here keep the board's default ordering (status
    /// category, then alphabetically) and are shown after every listed
    /// column. When unset in both global and repo config, the board uses
    /// the default ordering for every column.
    pub board_column_order: Option<Vec<String>>,
    /// `[ready]` settings: what `tm ready` requires of a ticket beyond
    /// having no blockers. See [`RawReadyConfig`].
    pub ready: Option<RawReadyConfig>,
    /// `tm work` settings: worktree/session defaults and per-lane
    /// definitions. See [`RawWorkConfig`].
    ///
    /// When unset in both global and repo config, `tm work` has no lanes to
    /// run and no defaults beyond its own hardcoded fallbacks.
    pub work: Option<RawWorkConfig>,
    /// `[backend]` settings: which ticket provider this config selects. See
    /// [`RawBackendConfig`].
    ///
    /// When unset in both global and repo config, defaults to
    /// [`BackendKind::Jira`], and the top-level `jira_base_url`/`jira_email`/
    /// `default_project_key` fields above are required exactly as before
    /// `[backend]` existed.
    pub backend: Option<RawBackendConfig>,
    /// `[agent]` settings: which AI coding agent this config selects. See
    /// [`RawAgentConfig`].
    ///
    /// When unset in both global and repo config, defaults to
    /// [`AgentKind::Claude`], so an existing config with no `[agent]` table
    /// at all keeps working unchanged. See GitHub issue #17 and
    /// `docs/plans/agent-runner.md`.
    pub agent: Option<RawAgentConfig>,
    /// `[dispatch]` settings for unattended launches. See
    /// [`RawDispatchConfig`] and GitHub issue #114.
    pub dispatch: Option<RawDispatchConfig>,
    /// `[review]` settings for importing GitHub review threads. See
    /// [`RawReviewConfig`] and GitHub issue #120.
    pub review: Option<RawReviewConfig>,
    /// The asset/config schema revision this file was last stamped with by
    /// `tm init`, i.e. what [`crate::config::manifest::CURRENT_SCHEMA_VERSION`]
    /// was when `tm init` last wrote this file.
    ///
    /// Repo-local metadata only: it describes *this file's* provenance, not
    /// a setting either the global or repo config contributes to running
    /// behavior, so [`merge`] never reads it and [`Config`] doesn't carry it
    /// forward. `tm init` writes it (see `src/cli/init.rs`); `tm check`
    /// (added separately) reads it via
    /// [`crate::config::manifest::stamp_status`] to decide whether a repo is
    /// up to date with the tskmstr binary running against it.
    pub schema_version: Option<i64>,
}

/// Raw, partially-specified `[ready]` section as parsed directly from TOML
/// (GitHub issue #112).
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawReadyConfig {
    /// Whether `tm ready` only counts a ticket as ready once its latest
    /// recorded audit verdict is `ready` (see `tm ticket audit --record` and
    /// `tm ticket create --audited`). Audits live in the local runs DB, so
    /// the gate is per-machine. Defaults to `true`; `false` restores the
    /// blockers-only check.
    pub require_audit: Option<bool>,
    /// Whether a ticket inherits its parent epic's unsatisfied blockers, so
    /// a child of an epic still waiting on another epic is not ready in
    /// `tm ready`, lane runs, or the board (GitHub issue #178). Defaults to
    /// `true`; `false` judges each ticket by its own links only.
    pub inherit_epic_blockers: Option<bool>,
}

/// Raw, partially-specified `[backend]` section as parsed directly from
/// TOML.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawBackendConfig {
    /// Which ticket provider to use: `"jira"` (default) or `"github"`. An
    /// unrecognized value is [`ConfigError::InvalidProvider`]; a recognized
    /// value with no adapter implementation yet (currently `"github"`) is
    /// [`ConfigError::ProviderNotImplemented`].
    pub provider: Option<String>,
    /// `[backend.jira]`: the canonical (but not yet required) location for
    /// Jira's own fields. See [`RawJiraBackendConfig`] — `merge` reads these
    /// fields here first, falling back to the legacy flat top-level
    /// `jira_base_url`/`jira_email`/`default_project_key` on [`RawConfig`]
    /// when this section (or the specific field within it) is absent, so an
    /// existing flat config keeps working bit-for-bit.
    pub jira: Option<RawJiraBackendConfig>,
    /// `[backend.github]`: settings for the GitHub Issues provider. See
    /// [`RawGithubBackendConfig`].
    pub github: Option<RawGithubBackendConfig>,
}

/// Raw, partially-specified `[backend.jira]` section as parsed directly from
/// TOML — the canonical location for Jira's fields (see
/// [`RawBackendConfig::jira`]'s doc comment for why the legacy flat keys on
/// [`RawConfig`] still work too).
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawJiraBackendConfig {
    /// Base URL of the Jira instance, e.g. `https://example.atlassian.net`.
    pub jira_base_url: Option<String>,
    /// Email address used for Jira basic auth.
    pub jira_email: Option<String>,
    /// Default Jira project key used when none is specified explicitly.
    pub default_project_key: Option<String>,
    /// See [`RawConfig::epic_issue_type`].
    pub epic_issue_type: Option<String>,
}

/// Raw, partially-specified `[backend.github]` section as parsed directly
/// from TOML.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawGithubBackendConfig {
    /// The `"owner/name"` GitHub repo slug the GitHub provider targets.
    ///
    /// When absent, [`load`] (not [`merge`], which stays a pure function of
    /// its `RawConfig` arguments) falls back to the checked-out repo's
    /// `origin` remote, per GitHub issue #3's design ("defaults to the
    /// origin remote"). See [`detect_origin_repo`].
    pub repo: Option<String>,
}

/// Which ticket provider a config selects.
///
/// This is the one enum a new adapter extends: add a variant here, add its
/// config validation as a new arm of the `match` in [`merge`], add its
/// [`crate::ticketing::provider::TicketProvider`] implementation, and wire
/// it into whichever construction site builds the live provider (currently
/// `main.rs`, unconditionally Jira until a later phase branches on this
/// enum). Nothing else — no board code, no `tm ticket`/`tm ready` command,
/// no other `match` on provider kind — needs to change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    /// Jira, via [`crate::ticketing::provider::JiraProvider`]. The only
    /// adapter implemented so far, and the default when `[backend]` is
    /// absent.
    #[default]
    Jira,
    /// GitHub Issues. Recognized as a valid `provider` value (per GitHub
    /// issue #3's design) but not yet implemented — selecting it is
    /// [`ConfigError::ProviderNotImplemented`], not [`ConfigError::InvalidProvider`].
    Github,
}

impl BackendKind {
    /// The lowercase string stored in config for this provider.
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Jira => "jira",
            BackendKind::Github => "github",
        }
    }

    /// Parses a config `provider` string. Returns `None` for unrecognized
    /// values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "jira" => Some(BackendKind::Jira),
            "github" => Some(BackendKind::Github),
            _ => None,
        }
    }
}

/// Raw, partially-specified `[agent]` section as parsed directly from TOML.
///
/// `default` plus `available` (GitHub issue #192) name the runner a launch
/// prefers and the runners routing may fall back to. The legacy keys still
/// load: single-runner mode (`runner` alone, GitHub issue #17) or priority
/// mode (`strategy = "priority"` plus `order`, GitHub issue #54). `tm
/// check` reports them and `tm update` rewrites them to `default` /
/// `available`. [`merge_agent`] validates which form applies and rejects
/// any mixing.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawAgentConfig {
    /// The runner a launch prefers, e.g. `"claude"`. Must be in
    /// `available` when both are set ([`ConfigError::DefaultNotAvailable`]).
    /// Unset with `available` set, it is `available`'s first entry.
    pub default: Option<String>,
    /// The runners routing may use, in fallback order, e.g. `["claude",
    /// "opencode"]`. Unset with `default` set, `default` is the only one.
    /// Each entry must parse via [`AgentKind::parse`] and appear once.
    pub available: Option<Vec<String>>,
    /// Which AI coding agent to use: `"claude"` (default) or `"opencode"`.
    /// An unrecognized value is [`ConfigError::InvalidRunner`]. Only legal
    /// when `strategy` is unset — setting it alongside `strategy = "priority"`
    /// is [`ConfigError::RunnerConflictsWithOrder`].
    pub runner: Option<String>,
    /// Selects priority-routing mode when set to `"priority"` — the only
    /// currently accepted value; anything else is
    /// [`ConfigError::InvalidStrategy`]. Requires [`RawAgentConfig::order`]
    /// to be set too.
    pub strategy: Option<String>,
    /// The agent preference order for priority mode, e.g. `["claude",
    /// "opencode"]`. Each entry must parse via [`AgentKind::parse`]
    /// ([`ConfigError::InvalidOrderEntry`] otherwise) and appear at most once
    /// ([`ConfigError::DuplicateOrderEntry`] otherwise). Present without
    /// `strategy = "priority"` is [`ConfigError::OrderRequiresPriorityStrategy`]
    /// — the key must not be silently inert.
    pub order: Option<Vec<String>>,
    /// `[agent.claude]`: per-runner settings for the claude runner. See
    /// [`RawRunnerConfig`]. Independent of the routing mode above: setting
    /// only these keys selects no mode.
    pub claude: Option<RawRunnerConfig>,
    /// `[agent.opencode]`: per-runner settings for the opencode runner. See
    /// [`RawRunnerConfig`].
    pub opencode: Option<RawRunnerConfig>,
}

/// Raw `[agent.<runner>]` settings: usage admission (GitHub issue #114) and
/// the runner's models (GitHub issue #143). Each key merges repo-over-global
/// on its own. See [`RunnerUsageConfig`] and [`RunnerModels`] for what each
/// one means once validated.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawRunnerConfig {
    /// See [`RunnerModels::default_model`].
    pub default_model: Option<String>,
    /// See [`RunnerModels::usage_probe_model`].
    pub usage_probe_model: Option<String>,
    /// `"process"` or `"server"`. See [`RunnerMode`].
    pub mode: Option<String>,
    /// See [`RunnerUsageConfig::five_hour_ceiling`].
    pub five_hour_ceiling: Option<f64>,
    /// See [`RunnerUsageConfig::seven_day_ceiling`].
    pub seven_day_ceiling: Option<f64>,
    /// See [`RunnerUsageConfig::snapshot_max_age_secs`].
    pub snapshot_max_age_secs: Option<u64>,
    /// `"subscription"` or `"metered"`. See [`Billing`].
    pub billing: Option<String>,
    /// Tokens allowed per rolling window. See [`TokenBudget`].
    pub token_budget: Option<u64>,
    /// The token budget's rolling window, in hours. Defaults to
    /// [`DEFAULT_TOKEN_BUDGET_WINDOW_HOURS`]; ignored without
    /// `token_budget`.
    pub token_budget_window_hours: Option<u64>,
}

/// Raw `[dispatch]` section (GitHub issues #114 and #115).
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawDispatchConfig {
    /// See [`DispatchConfig::allow_paid_fallback`].
    pub allow_paid_fallback: Option<bool>,
    /// `"off"`, `"approved"` or `"reviewed"`. See [`AutoMerge`].
    pub auto_merge: Option<String>,
    /// See [`DispatchConfig::fix_failing_ci`].
    pub fix_failing_ci: Option<bool>,
    /// See [`DispatchConfig::max_fix_rounds`].
    pub max_fix_rounds: Option<u32>,
    /// See [`DispatchConfig::max_launches_per_day`].
    pub max_launches_per_day: Option<usize>,
    /// See [`DispatchConfig::max_lanes`].
    pub max_lanes: Option<usize>,
    /// See [`DispatchConfig::stall_notify_mins`].
    pub stall_notify_mins: Option<u64>,
    /// See [`DispatchConfig::tick_secs`].
    pub tick_secs: Option<u64>,
}

/// Raw `[review]` section (GitHub issue #120).
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawReviewConfig {
    /// See [`ReviewConfig::resolve_imported`].
    pub resolve_imported: Option<bool>,
}

/// Which AI coding agent a config selects.
///
/// This is the one enum a new agent adapter extends: add a variant here (and
/// its name to [`AgentKind::names`]), add its config validation as a new arm
/// of the `match` in [`merge_with_repo_dir`] (mirroring how [`BackendKind`]
/// is handled), add its `AgentRunner` implementation (see
/// `docs/plans/agent-runner.md`, GitHub issue #17), and wire it into
/// `agent_runner_for` in `main.rs`. Nothing else needs to change — `tm
/// init`'s runner question picks the new name up from [`AgentKind::names`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentKind {
    /// Claude Code, via the Claude agent adapter. The default when `[agent]`
    /// is absent.
    #[default]
    Claude,
    /// The opencode CLI, via the opencode agent adapter (GitHub issue #41).
    Opencode,
}

impl AgentKind {
    /// The lowercase string stored in config for this runner.
    pub fn as_str(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Opencode => "opencode",
        }
    }

    /// Parses a config `runner` string. Returns `None` for unrecognized
    /// values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude" => Some(AgentKind::Claude),
            "opencode" => Some(AgentKind::Opencode),
            _ => None,
        }
    }

    /// Every recognized runner name, for `tm init`'s runner question and its
    /// "expected one of" re-prompt (the wizard lives outside `src/agent/`,
    /// where a literal runner name is off-limits — see
    /// `no_agent_literals_outside_the_adapter_module`). Keep in sync with
    /// [`AgentKind::parse`]: every entry must parse.
    pub fn names() -> &'static [&'static str] {
        &["claude", "opencode"]
    }

    /// The models tm launches on this runner when nothing in config names
    /// one. This is the only place a launch model is written into the
    /// source: every launch resolves through
    /// `crate::work::model::resolve_model`, which ends here (GitHub issue
    /// #143).
    pub fn builtin_models(self) -> BuiltinModels {
        match self {
            AgentKind::Claude => BuiltinModels {
                default_model: "opus",
                usage_probe_model: Some("haiku"),
            },
            AgentKind::Opencode => BuiltinModels {
                default_model: "venice/z-ai-glm-5-3-flash",
                usage_probe_model: None,
            },
        }
    }

    /// Whether this runner can run headless lanes as sessions on a shared
    /// server (`[agent.<runner>] mode = "server"`, GitHub issue #194).
    pub fn has_server_mode(self) -> bool {
        match self {
            AgentKind::Claude => false,
            AgentKind::Opencode => true,
        }
    }

    /// How this runner is paid for unless `[agent.<runner>] billing` says
    /// otherwise: claude rides a subscription, and opencode is
    /// pay-per-token (ADR-0008's Venice fallback).
    pub fn default_billing(self) -> Billing {
        match self {
            AgentKind::Claude => Billing::Subscription,
            AgentKind::Opencode => Billing::Metered,
        }
    }
}

/// One runner's built-in models. See [`AgentKind::builtin_models`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinModels {
    /// The model every launch on this runner falls back to last.
    pub default_model: &'static str,
    /// The model the usage probe runs, or `None` for a runner with no
    /// probe (`crate::agent::AgentRunner::usage_probe_invocation`).
    pub usage_probe_model: Option<&'static str>,
}

/// Default for [`RawWorkConfig::idle_hibernate_mins`]: two hours. Generous
/// on purpose: heartbeat age is a proxy for idleness, and a user reading a
/// long agent reply without typing looks idle too. A wrong guess costs one
/// attach, which resumes the conversation.
pub const DEFAULT_IDLE_HIBERNATE_MINS: u64 = 120;

/// Raw, partially-specified `[work]` section as parsed directly from TOML.
///
/// Mirrors [`RawConfig`]'s optional-everything shape: either the global or
/// the repo file may set any subset of these fields, merged by [`merge`].
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawWorkConfig {
    /// Root directory under which `tm work` creates git worktrees for lanes,
    /// e.g. `~/Worktrees`. Tilde is not expanded by this module (consistent
    /// with [`RawConfig::run_db_path`]); expansion, if any, is the
    /// responsibility of the `tm work` caller.
    pub worktree_root: Option<String>,
    /// The model every launch falls back to when its own key is unset: lane
    /// runs and review fix/auto (after [`RawLaneConfig::model`]), merge
    /// conflict, audit, create and cleanup sessions (after their `model`),
    /// and the setup session. Skipped on a runner that rejects its
    /// spelling. See `crate::work::model` (GitHub issue #143).
    pub default_model: Option<String>,
    /// Default max-turns budget for a lane's driver process when the lane
    /// itself doesn't set [`RawLaneConfig::max_turns`].
    pub default_max_turns: Option<u32>,
    /// Default permission mode for a lane's driver process when the lane
    /// itself doesn't set [`RawLaneConfig::permission_mode`].
    pub default_permission_mode: Option<String>,
    /// How many `cargo` builds may run at once across every lane on this
    /// machine (GitHub issue #65). A positive N puts tm's `cargo` wrapper
    /// first on each launched lane's `PATH`, so extra builds queue for one
    /// of N shared slots and each running build gets about cores / N jobs.
    /// `0` or unset leaves `PATH` untouched. See
    /// [`crate::work::build_slots`].
    pub build_slots: Option<u32>,
    /// Extra tmux window names created alongside the primary window when a
    /// lane's session is provisioned.
    pub tmux_windows: Option<Vec<String>>,
    /// Name of the tmux window considered "primary" (e.g. where the driver
    /// process runs) when a lane's session is provisioned.
    pub tmux_primary_window: Option<String>,
    /// Minutes an interactive run may sit idle (no hook events) before
    /// tm hibernates it: stops its agent process and resumes it the next
    /// time its ticket session is attached (GitHub issue #64). `0` turns
    /// hibernation off. Defaults to [`DEFAULT_IDLE_HIBERNATE_MINS`] when
    /// unset in both global and repo config.
    pub idle_hibernate_mins: Option<u64>,
    /// Whether the dispatch tick types a short prompt into an idle Claude
    /// Code lane that has unread thatch chat mail, so the agent reads it
    /// (GitHub issue #224). `false` turns waking off. Defaults to on when
    /// unset in both global and repo config.
    pub wake_on_chat_mail: Option<bool>,
    /// Per-lane definitions, keyed by lane name.
    ///
    /// Merge precedence: a repo-local lane entry replaces the corresponding
    /// global lane entry *as a whole* rather than being merged field by
    /// field. There's no existing precedent in this module for deep-merging
    /// nested structures, and lanes are small enough that whole-lane
    /// replacement is the simplest rule a config author can reason about
    /// ("the repo-local `.tskmstr.toml` fully owns any lane it names").
    #[serde(default)]
    pub lanes: BTreeMap<String, RawLaneConfig>,
    /// `[work.audit]` settings for board-launched ticket-audit sessions. See
    /// [`RawAuditConfig`].
    ///
    /// When unset in both global and repo config, launching an audit session
    /// is disabled (see `docs/plans/board-audits.md`'s "Launch" design):
    /// [`AuditConfig::dir`] is required for [`crate::work::audit::launch_audit`]
    /// to do anything.
    pub audit: Option<RawAuditConfig>,
    /// `[work.create]` settings for board-launched ticket-creation sessions.
    /// See [`RawCreateConfig`].
    ///
    /// When unset in both global and repo config, launching a create session
    /// is disabled (GitHub issue #15): [`CreateConfig::dir`] is required for
    /// [`crate::work::create::launch_create`] to do anything.
    pub create: Option<RawCreateConfig>,
    /// `[work.merge]` settings for the agent conflict-resolution session
    /// `tm merge` opens on a rebase conflict. See [`RawMergeConfig`].
    ///
    /// When unset in both global and repo config, `tm merge` falls back to
    /// its built-in conflict prompt and the runner's default model.
    pub merge: Option<RawMergeConfig>,
    /// `[work.retro]` settings for the session `tm ticket retro --defect`
    /// offers or starts (GitHub issue #227). See [`RawRetroConfig`].
    ///
    /// When unset in both global and repo config, recording a defect asks
    /// before starting the session.
    pub retro: Option<RawRetroConfig>,
    /// `[work.walkthrough]` settings for the board's change-walkthrough
    /// session (GitHub issue #210). See [`RawWalkthroughConfig`].
    ///
    /// When unset in both global and repo config, the walkthrough key still
    /// works: it falls back to the runner's built-in walkthrough prompt and
    /// the rest of the model chain.
    pub walkthrough: Option<RawWalkthroughConfig>,
    /// `[work.coordinator]` settings for the epic coordinator session
    /// `tm work coordinator start` opens (GitHub issue #209). See
    /// [`RawCoordinatorConfig`].
    ///
    /// When unset in both global and repo config, the coordinator still
    /// starts: it falls back to the runner's built-in coordinator prompt and
    /// the rest of the model chain.
    pub coordinator: Option<RawCoordinatorConfig>,
    /// `[work.review_watch]` settings for the bugbot-follow-through watcher
    /// and cleanup session. See [`RawReviewWatchConfig`].
    pub review_watch: Option<RawReviewWatchConfig>,
    /// `[work.auto_review]` settings for `tm review auto` (GitHub issue
    /// #124). See [`RawAutoReviewConfig`].
    pub auto_review: Option<RawAutoReviewConfig>,
    /// `[work.manual]` settings for the board's manual-session key. See
    /// [`RawManualConfig`].
    ///
    /// When unset in both global and repo config, the manual-session board
    /// action is disabled: [`ManualConfig::windows`] must be non-empty for
    /// `crate::work::manual::ensure_manual_session` to do anything.
    pub manual: Option<RawManualConfig>,
    /// Memory budget, in gigabytes, that running lanes' estimated peak
    /// footprints must fit within for a new lane to launch (GitHub issue
    /// #66). Setting it turns on memory admission, including the kernel
    /// memory-pressure gate; leaving it unset in both global and repo config
    /// launches lanes exactly as before. Footprint tracking is always on.
    pub memory_budget_gb: Option<f64>,
    /// Estimated peak footprint, in gigabytes, of a lane with no recorded
    /// history for its agent and repo. Defaults to 2 when unset. Only used
    /// when [`RawWorkConfig::memory_budget_gb`] is set.
    pub lane_memory_estimate_gb: Option<f64>,
    /// How long, in minutes, an agent launch tm starts with no human present
    /// (an autopilot review round or fix pass, a `tm pr watch` bugbot
    /// cleanup) waits for memory or usage admission before giving up
    /// (GitHub issue #149). Defaults to 60.
    pub admission_wait_mins: Option<u64>,
    /// Directories copied from the main checkout into each new worktree
    /// (GitHub issues #255 and #259), e.g. `copy_dirs = ["deps", "_build"]`,
    /// so a lane starts with its dependencies and their build output
    /// instead of downloading and compiling them again. Paths are
    /// relative to the checkout root and may not leave it. On macOS the
    /// copy is a copy-on-write clone that uses no extra disk until a file is
    /// rewritten. A repo list replaces the global one as a whole. Unset or
    /// empty provisions worktrees exactly as before. See
    /// [`crate::work::copy_dirs`].
    pub copy_dirs: Option<Vec<String>>,
    /// Environment variables set on every agent process tm launches
    /// (GitHub issue #274), as a `[work.agent_env]` table, e.g.
    /// `TMPDIR = "@system-tmp"`. The `@system-tmp` value resolves to the
    /// user's system temp directory at launch time. Repo entries override
    /// global entries key by key. Keys starting with `TSKMSTR_` and any
    /// other `@` value are rejected. Unset leaves the agent environment as
    /// tm's own. See [`crate::work::agent_env`].
    pub agent_env: Option<BTreeMap<String, String>>,
    /// Per-worktree environment variables tm writes into each worktree it
    /// creates (GitHub issue #288), as a `[work.worktree_env]` table of
    /// variable name to template, e.g.
    /// `AXIOM_TEST_DATABASE_NAME = "axiom_test_{worktree_hash}"`. The
    /// templates may use `{worktree_hash}` and `{worktree_name}`. Repo
    /// entries override global entries key by key. Unset provisions
    /// worktrees exactly as before. See [`crate::work::worktree_env`].
    pub worktree_env: Option<BTreeMap<String, String>>,
    /// The file, relative to the worktree root, that
    /// [`RawWorkConfig::worktree_env`] is written to. Defaults to
    /// `.env.local.override`. May not leave the worktree.
    pub worktree_env_file: Option<String>,
}

/// Raw, partially-specified `[work.audit]` subsection as parsed directly from
/// TOML. See `docs/plans/board-audits.md`'s "Launch" design.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawAuditConfig {
    /// Directory a launched ticket-audit session runs in (the repo whose
    /// `.claude/` provides the audit skill and hook settings), e.g.
    /// `~/Projects/axiom`. Tilde is not expanded by this module, matching
    /// [`RawWorkConfig::worktree_root`); expansion is the launching caller's
    /// responsibility. Required to enable launching at all.
    pub dir: Option<String>,
    /// Prompt template fed to `claude` on launch, with `{key}` replaced by
    /// the ticket key, e.g. `/ticket-audit {key}`. Defaults to the agent
    /// runner's audit template when unset (see
    /// [`crate::agent::AgentRunner::default_audit_prompt_template`]).
    pub prompt: Option<String>,
    /// Model the launched session passes as `--model`, e.g. `opus`. Takes
    /// precedence over [`RawWorkConfig::default_model`] for audits: an
    /// audit is an interactive digging session whose model choice is worth
    /// setting independently of the lane default.
    ///
    /// When unset, the session falls back to [`RawWorkConfig::default_model`],
    /// then `[agent.<runner>] default_model`, then the runner's built-in
    /// default (GitHub issue #143, `crate::work::model`). `--model` is
    /// always passed, so an enterprise-managed model pin never applies.
    pub model: Option<String>,
    /// Path to a prompt file whose contents become the session's opening
    /// prompt in place of [`RawAuditConfig::prompt`], with the same `{key}`
    /// substitution applied to the file contents that the string form gets.
    /// Setting both `prompt` and `prompt_file` in the merged section is a
    /// [`ConfigError::PromptSourceConflict`] — no silent precedence between
    /// the two.
    ///
    /// A relative path is resolved at merge time against the defining repo
    /// directory via [`resolve_repo_path`] (so relative values are only
    /// legal in a repo-local `.tskmstr.toml`); a `~`-prefixed or absolute
    /// path passes through unchanged, matching [`RawAuditConfig::dir`].
    pub prompt_file: Option<String>,
}

/// Raw, partially-specified `[work.create]` subsection as parsed directly
/// from TOML. Mirrors [`RawAuditConfig`]'s shape (GitHub issue #15): a
/// board-launched ticket-creation session is the same kind of tmux-hosted
/// interactive `claude` conversation an audit is, just keyless — no ticket
/// exists yet when it launches.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawCreateConfig {
    /// Directory a launched ticket-creation session runs in (the repo whose
    /// `.claude/` provides the ticket-create skill and hook settings), e.g.
    /// `~/Projects/axiom`. Tilde is not expanded by this module, matching
    /// [`RawAuditConfig::dir`]; expansion is the launching caller's
    /// responsibility. Required to enable launching at all.
    ///
    /// Deliberately does *not* fall back to [`RawAuditConfig::dir`] the way
    /// [`RawReviewWatchConfig::dir`] does: absence of this field is the
    /// switch that disables the board's create key entirely, and a silent
    /// audit-dir inheritance would defeat that gate.
    pub dir: Option<String>,
    /// Prompt fed to `claude` on launch. Defaults to `/ticket-create` when
    /// unset. Unlike [`RawAuditConfig::prompt`], no `{key}` substitution
    /// applies — there is no ticket key yet.
    pub prompt: Option<String>,
    /// Model the launched session passes as `--model`. Same precedence and
    /// fallback as [`RawAuditConfig::model`].
    pub model: Option<String>,
    /// Path to a prompt file whose contents become the session's opening
    /// prompt in place of [`RawCreateConfig::prompt`]. Setting both `prompt`
    /// and `prompt_file` in the merged section is a
    /// [`ConfigError::PromptSourceConflict`] — no silent precedence between
    /// the two.
    ///
    /// A relative path is resolved at merge time against the defining repo
    /// directory via [`resolve_repo_path`] (so relative values are only
    /// legal in a repo-local `.tskmstr.toml`); a `~`-prefixed or absolute
    /// path passes through unchanged, matching [`RawCreateConfig::dir`].
    pub prompt_file: Option<String>,
}

/// Raw, partially-specified `[work.merge]` subsection as parsed directly
/// from TOML. Mirrors [`RawCreateConfig`]'s shape (GitHub issue #55):
/// configures the agent conflict-resolution session that `tm merge` opens
/// when a rebase hits conflicts.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawMergeConfig {
    /// Prompt fed to the launched conflict-resolution session. Defaults to
    /// a built-in conflict prompt when unset. Supports `{key}`, `{branch}`,
    /// `{base}`, and `{upstream_context}` placeholders, substituted with the
    /// ticket key, the branch being merged, the branch it's being merged
    /// onto, and the pull requests merged into that base that changed the
    /// conflicted files (GitHub issue #246).
    pub prompt: Option<String>,
    /// Path to a prompt file whose contents become the session's opening
    /// prompt in place of [`RawMergeConfig::prompt`]. Setting both `prompt`
    /// and `prompt_file` in the merged section is a
    /// [`ConfigError::PromptSourceConflict`] — no silent precedence between
    /// the two.
    ///
    /// A relative path is resolved at merge time against the defining repo
    /// directory via [`resolve_repo_path`] (so relative values are only
    /// legal in a repo-local `.tskmstr.toml`); a `~`-prefixed or absolute
    /// path passes through unchanged, matching [`RawCreateConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// Model the launched conflict-resolution session passes as `--model`.
    /// Same precedence and fallback as [`RawAuditConfig::model`].
    pub model: Option<String>,
    /// Prompt template for the single combined conflict-resolution session
    /// a batch `tm merge KEY1 KEY2 ...` opens when two or more of its
    /// tickets stop on rebase conflicts. Defaults to the runner's built-in
    /// batch template when unset. Supports `{ticket_list}`, substituted with
    /// a newline-separated list of each conflicting ticket's key, branch,
    /// base, and checkout directory, and `{upstream_context}`, one section
    /// per ticket listing the pull requests that changed its conflicted
    /// files.
    ///
    /// Independent of [`RawMergeConfig::prompt`]/
    /// [`RawMergeConfig::prompt_file`], which stay single-ticket only:
    /// setting this alongside either is not a
    /// [`ConfigError::PromptSourceConflict`].
    pub batch_conflict_prompt: Option<String>,
    /// Whether a successful `tm merge` starts a short headless agent
    /// session that consolidates the merged branches' thatch memories into
    /// an archived record (GitHub issue #208). Defaults to `true` when unset.
    pub consolidate_memories: Option<bool>,
    /// How `tm merge` brings the branch up to date with its base before
    /// merging (GitHub issue #244): `"rebase"` (the default) rebases the
    /// branch's commits onto the base, `"squash"` squashes them into one
    /// commit first so every conflict comes up in a single pass, and
    /// `"merge"` merges the base into the branch instead of rewriting it.
    /// Any other value is a [`ConfigError::InvalidMergeStrategy`].
    pub strategy: Option<String>,
    /// Whether `tm merge` waits for the PR's checks to pass on the head
    /// commit before merging it (GitHub issue #241). After a rebase and
    /// push, the checks must run on the new head; a failing check stops
    /// the merge. Defaults to `true` when unset.
    pub wait_for_checks: Option<bool>,
    /// Seconds `tm merge` waits for pending checks before handing the
    /// ticket back unmerged (see [`RawMergeConfig::wait_for_checks`]).
    /// Defaults to [`DEFAULT_CHECKS_TIMEOUT_SECS`] when unset.
    pub checks_timeout_secs: Option<u64>,
    /// Shell command (run with `sh -c`) `tm merge` runs in the branch's
    /// checkout after a rebase and before pushing, such as `cargo test`. A
    /// non-zero exit stops the merge with nothing pushed. Unset runs
    /// nothing.
    pub verify_command: Option<String>,
}

/// Default for [`RawMergeConfig::checks_timeout_secs`]: 30 minutes.
pub const DEFAULT_CHECKS_TIMEOUT_SECS: u64 = 1800;

/// Raw, partially-specified `[work.retro]` subsection as parsed directly
/// from TOML (GitHub issue #227): configures the short headless session
/// `tm ticket retro --defect` uses to save the defect's lesson as a thatch
/// project memory.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawRetroConfig {
    /// Whether recording a `--defect` retro starts the session: `"ask"`
    /// (the default) confirms first, `"start"` starts it without asking,
    /// and `"off"` never starts it. Any other value is a
    /// [`ConfigError::InvalidDefectSession`].
    pub defect_session: Option<String>,
    /// Model the session passes as `--model`, ahead of `[work]
    /// default_model` (see `crate::work::model`).
    pub model: Option<String>,
}

/// Raw, partially-specified `[work.walkthrough]` subsection as parsed
/// directly from TOML. Mirrors [`RawMergeConfig`]'s shape minus the batch
/// template (GitHub issue #210): configures the interactive session the
/// board's walkthrough key opens in a lane's worktree to explain its PR.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawWalkthroughConfig {
    /// Prompt fed to the launched walkthrough session. Defaults to the
    /// runner's built-in walkthrough prompt when unset. Supports `{key}` and
    /// `{pr}` placeholders, substituted with the ticket key and the lane
    /// run's PR URL.
    pub prompt: Option<String>,
    /// Path to a prompt file whose contents become the session's opening
    /// prompt in place of [`RawWalkthroughConfig::prompt`], with the same
    /// placeholders. Setting both `prompt` and `prompt_file` in the merged
    /// section is a [`ConfigError::PromptSourceConflict`].
    ///
    /// A relative path is resolved at merge time against the defining repo
    /// directory via [`resolve_repo_path`], matching
    /// [`RawMergeConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// Model the launched walkthrough session passes as `--model`. Same
    /// precedence and fallback as [`RawAuditConfig::model`].
    pub model: Option<String>,
}

/// Raw, partially-specified `[work.coordinator]` subsection as parsed
/// directly from TOML (GitHub issue #209). Same shape as
/// [`RawWalkthroughConfig`]: configures the interactive session that
/// supervises an epic's lanes, dispatching through `tm`.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawCoordinatorConfig {
    /// Prompt fed to the launched coordinator session. Defaults to the
    /// runner's built-in coordinator prompt when unset. Supports `{epic}`
    /// and `{children}` placeholders, substituted with the epic key and one
    /// `KEY  STATUS  SUMMARY` line per child ticket.
    pub prompt: Option<String>,
    /// Path to a prompt file whose contents become the session's opening
    /// prompt in place of [`RawCoordinatorConfig::prompt`], with the same
    /// placeholders. Setting both `prompt` and `prompt_file` in the merged
    /// section is a [`ConfigError::PromptSourceConflict`].
    ///
    /// A relative path is resolved at merge time against the defining repo
    /// directory via [`resolve_repo_path`], matching
    /// [`RawWalkthroughConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// Model the launched coordinator session passes as `--model`. Same
    /// precedence and fallback as [`RawAuditConfig::model`].
    pub model: Option<String>,
}

/// Raw, partially-specified `[work.manual]` subsection as parsed directly
/// from TOML.
///
/// Configures the board's manual-session key: the operator's default tmux
/// window layout for hand-working a ticket (e.g. code, fish, claude, server)
/// without any Claude-driven flow.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawManualConfig {
    /// Working directory the manual windows open in. Tilde is not expanded
    /// by this module, matching [`RawAuditConfig::dir`]; expansion is the
    /// launching caller's responsibility. Required for the manual-session
    /// action to launch (alongside a non-empty `windows` list).
    pub dir: Option<String>,
    /// Windows to ensure in the ticket's tmux session, in order. Merge
    /// precedence: a repo-local list replaces the global list *as a whole*
    /// (like [`RawWorkConfig::tmux_windows`] and lanes), never element by
    /// element. Required (non-empty) to enable the action at all.
    pub windows: Option<Vec<RawManualWindow>>,
}

/// One window entry in [`RawManualConfig::windows`]: a window name plus an
/// optional command to run in it (absent = plain shell window).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RawManualWindow {
    /// tmux window name, e.g. `code`.
    pub name: String,
    /// Command run in the window, handed to `$SHELL -c` by tmux. When unset,
    /// the window is a plain interactive shell.
    pub command: Option<String>,
}

/// Raw, partially-specified `[work.review_watch]` subsection as parsed
/// directly from TOML. See `docs/plans/bugbot-watch.md`'s "Config" design.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawReviewWatchConfig {
    /// Directory the launched bugbot-cleanup session runs in. When unset,
    /// falls back to [`RawAuditConfig::dir`] (applied in [`merge_work`],
    /// not here — see [`ReviewWatchConfig::dir`]).
    pub dir: Option<String>,
    /// Prompt template fed to `claude` on cleanup-session launch, with
    /// `{key}` and `{findings_file}` replaced. Defaults to
    /// `/bugbot-triage {key} {findings_file}` when unset.
    pub prompt: Option<String>,
    /// Path to a prompt file whose contents become the cleanup session's
    /// opening prompt in place of [`RawReviewWatchConfig::prompt`], with the
    /// same `{key}`/`{findings_file}` substitution applied to the file
    /// contents that the string form gets. Setting both `prompt` and
    /// `prompt_file` in the merged section is a
    /// [`ConfigError::PromptSourceConflict`] — no silent precedence between
    /// the two.
    ///
    /// A relative path is resolved at merge time against the defining repo
    /// directory via [`resolve_repo_path`] (so relative values are only
    /// legal in a repo-local `.tskmstr.toml`); a `~`-prefixed or absolute
    /// path passes through unchanged, matching [`RawReviewWatchConfig::dir`].
    pub prompt_file: Option<String>,
    /// Model the launched cleanup session passes as `--model`. When unset,
    /// falls back to [`RawAuditConfig::model`] (applied in [`merge_work`],
    /// not here — see [`ReviewWatchConfig::model`]), then to the rest of
    /// [`RawAuditConfig::model`]'s chain.
    pub model: Option<String>,
    /// Seconds between PR polls while watching. Defaults to 45 when unset.
    pub poll_secs: Option<u64>,
    /// Minutes to keep watching before giving up. Defaults to 1440 (24h)
    /// when unset.
    pub max_wait_mins: Option<u64>,
    /// What to do once every configured bot has reviewed and left
    /// unresolved findings: `"notify"` or `"launch"`. Defaults to
    /// `"notify"` when unset; an unrecognized value is a [`ConfigError`].
    pub on_bots_done: Option<String>,
    /// Whether a lane run, or a `tm review fix` pass, that finishes with a
    /// PR arms `tm pr watch` for its ticket on its own (GitHub issue #118).
    /// Defaults to `false` when unset: the watcher then only starts when
    /// someone runs `tm pr watch` or presses `b` on the board.
    pub auto_arm: Option<bool>,
}

/// Raw, partially-specified `[work.auto_review]` subsection as parsed
/// directly from TOML. See `docs/plans/gh-124-auto-review.md`.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawAutoReviewConfig {
    /// Prompt template for each review round, with `{key}`, `{round}`,
    /// `{skill}` (see [`RawAutoReviewConfig::first_round_skill`]),
    /// `{findings_file}` and `{archive}` replaced. Defaults to
    /// the built-in `crate::work::auto_review::DEFAULT_PROMPT` when unset.
    pub prompt: Option<String>,
    /// File form of [`RawAutoReviewConfig::prompt`], resolved like
    /// [`RawReviewWatchConfig::prompt_file`]. Setting both is a
    /// [`ConfigError::PromptSourceConflict`].
    pub prompt_file: Option<String>,
    /// Lowest finding severity that triggers a `tm review fix` round:
    /// `"low"`, `"medium"`, `"high"` or `"blocking"`. Defaults to
    /// `"medium"`; an unrecognized value is a [`ConfigError`].
    pub fix_threshold: Option<String>,
    /// Review rounds before the loop stops and flags the row. Defaults to 2.
    pub max_review_rounds: Option<u32>,
    /// Whether each round's comments are posted to the PR with
    /// `vdiff --publish-comments <pr>`. Defaults to `false`.
    pub publish: Option<bool>,
    /// Whether a finished `tm pr watch` launches `tm review auto` on its
    /// own. Defaults to `false`.
    pub auto: Option<bool>,
    /// Minutes the loop waits for one review round's findings file, or one
    /// fix pass's marker file, before it flags the step's run for review and
    /// stops (GitHub issue #150). Applies to each round and each fix pass
    /// separately. `0` means no timeout, like `idle_hibernate_mins = 0`: the
    /// loop then waits until the step signals, its agent is hibernated, or
    /// its row ends. Defaults to 60.
    pub round_timeout_mins: Option<u64>,
    /// Skill or command a first review round runs, filling the prompt's
    /// `{skill}` (GitHub issue #203). Pins the entry point for every
    /// runner. Defaults to the lane runner's own
    /// [`crate::agent::AgentRunner::auto_review_skill`] when unset.
    pub first_round_skill: Option<String>,
}

/// Raw, partially-specified `[work.lanes.<name>]` subsection as parsed
/// directly from TOML.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RawLaneConfig {
    /// Filesystem path to the repository this lane operates on. Required:
    /// a lane without a `repo` fails validation in [`merge`] rather than
    /// panicking later when `tm work` tries to use it.
    pub repo: Option<String>,
    /// Path to the prompt file fed to this lane's driver process.
    ///
    /// When unset, callers default to `~/.claude/prompts/<lane>.md`; that
    /// defaulting convention belongs to the `tm work` module, not config —
    /// this module only stores what was written.
    pub prompt_file: Option<String>,
    /// Base branch new lane branches are created from, overriding whatever
    /// default (e.g. `origin/HEAD`) the caller would otherwise use.
    pub base_branch: Option<String>,
    /// Model for this lane's driver process, its usage-limit fallbacks and
    /// its review fix/auto runs, overriding [`RawWorkConfig::default_model`].
    /// Spelled for one runner; an attempt on a runner that rejects the
    /// spelling skips it (GitHub issue #143, `crate::work::model`).
    pub model: Option<String>,
    /// Max-turns budget for this lane's driver process, overriding
    /// [`RawWorkConfig::default_max_turns`].
    pub max_turns: Option<u32>,
    /// Permission mode for this lane's driver process, overriding
    /// [`RawWorkConfig::default_permission_mode`].
    pub permission_mode: Option<String>,
    /// Name of the delegation subagent this lane's prompt delegates to
    /// (GitHub issue #52). A reference to a scaffolded agent *definition*
    /// (opencode's `.opencode/agent/<name>.md` or claude's
    /// `.claude/agents/<name>.md`, which carries the subagent's own `model`),
    /// not a driver model setting. `tm init`/`tm check`/`tm update` read it
    /// from the raw config document to detect and additively fix a missing
    /// definition, and a lane run exports it as
    /// [`crate::agent::TSKMSTR_SUBAGENT`] so the delegation guard hook names
    /// the agent to delegate to (GitHub issue #144).
    pub subagent: Option<String>,
}

/// Fully validated configuration ready for use by the rest of the
/// application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Which ticket provider this config selects. See [`BackendKind`];
    /// defaults to [`BackendKind::Jira`] when `[backend]` is absent from
    /// both global and repo config. Since only the Jira adapter is
    /// implemented so far, this is always [`BackendKind::Jira`] on any
    /// [`Config`] that successfully merged — selecting a not-yet-implemented
    /// provider fails merging outright with [`ConfigError::ProviderNotImplemented`].
    pub backend: BackendKind,
    /// Base URL of the Jira instance, e.g. `https://example.atlassian.net`.
    /// Empty when `backend` is [`BackendKind::Github`] — this field, and the
    /// two below it, are Jira-only and only ever populated (and required) by
    /// [`merge`]'s [`BackendKind::Jira`] arm. See [`Config::github_repo`] for
    /// the GitHub-only counterpart.
    pub jira_base_url: String,
    /// Email address used for Jira basic auth. Empty under the GitHub
    /// backend — see [`Config::jira_base_url`].
    pub jira_email: String,
    /// Default Jira project key used when none is specified explicitly.
    /// Empty under the GitHub backend — see [`Config::jira_base_url`].
    pub default_project_key: String,
    /// Jira issue type name epics are created as and recognized by,
    /// [`DEFAULT_EPIC_ISSUE_TYPE`] unless configured. Empty under the GitHub
    /// backend — see [`Config::jira_base_url`].
    pub epic_issue_type: String,
    /// The `"owner/name"` GitHub repo slug the GitHub provider targets.
    /// `None` when `backend` is [`BackendKind::Jira`]; always `Some` when
    /// `backend` is [`BackendKind::Github`], since [`merge`]'s
    /// [`BackendKind::Github`] arm requires it (explicitly configured, or
    /// defaulted from the origin remote by [`load`] — see
    /// [`RawGithubBackendConfig::repo`]).
    pub github_repo: Option<String>,
    /// Default Jira account ID to assign new tickets to, if configured.
    pub default_assignee_account_id: Option<String>,
    /// Workflow status name to transition an auto-created or pre-existing
    /// ticket to on `tm pr create`, if configured. See
    /// [`RawConfig::status_on_pr`] for semantics.
    pub status_on_pr: Option<String>,
    /// Workflow status name to transition a `tm ticket create`d ticket to,
    /// if configured. See [`RawConfig::status_on_create`] for semantics.
    pub status_on_create: Option<String>,
    /// Workflow status name to transition a ticket to after its PR is
    /// merged from the board, if configured. See
    /// [`RawConfig::status_on_merge`] for semantics.
    pub status_on_merge: Option<String>,
    /// Workflow status name to advisorily transition a ticket to when a
    /// tracked `tm work run` starts against it, if configured. See
    /// [`RawConfig::status_on_run_start`] for semantics.
    pub status_on_run_start: Option<String>,
    /// Override path for the run-state SQLite database, if configured. See
    /// [`RawConfig::run_db_path`] for semantics.
    pub run_db_path: Option<String>,
    /// GitHub bot logins whose PR review threads count as "bot findings".
    /// See [`RawConfig::review_bots`] for semantics; defaults to
    /// `["cursor[bot]"]` when unset in both global and repo config.
    pub review_bots: Vec<String>,
    /// Configured board column order. See [`RawConfig::board_column_order`]
    /// for semantics; empty when unset in both global and repo config,
    /// which leaves the board's default ordering unchanged.
    pub board_column_order: Vec<String>,
    /// Validated `tm work` settings. See [`WorkConfig`]; empty (no lanes, no
    /// defaults set) when the `[work]` section is absent from both global
    /// and repo config.
    pub work: WorkConfig,
    /// Which AI coding agent this config selects. See [`AgentKind`]; defaults
    /// to [`AgentKind::Claude`] when `[agent]` is absent from both global and
    /// repo config. It is `[agent] default` (GitHub issue #192), or in
    /// legacy priority mode (`[agent].strategy = "priority"`) `order[0]`:
    /// the *preferred* agent, so every existing call site
    /// that reads `Config.agent` (interactive sessions, `tm check`, board
    /// display, prompt templates) is unaffected by priority routing. See
    /// GitHub issue #17, GitHub issue #54, and
    /// `docs/plans/gh-54-priority-routing.md`.
    pub agent: AgentKind,
    /// The remaining agents in priority order after [`Config::agent`]: the
    /// rest of `[agent] available`, or of the legacy `order`. Unattended
    /// launches route to them when the preferred agent is over its usage
    /// ceiling (GitHub issue #192), and any run falls back to them when the
    /// preferred agent's usage window is exhausted mid-run. Empty with a
    /// single runner. See GitHub issue #54 and
    /// `docs/plans/gh-54-priority-routing.md`.
    pub agent_fallbacks: Vec<AgentKind>,
    /// Whether `tm ready` requires a passing audit verdict. See
    /// [`RawReadyConfig::require_audit`]; defaults to `true` when `[ready]`
    /// is absent from both global and repo config.
    pub require_audit: bool,
    /// Whether readiness inherits a parent epic's blockers. See
    /// [`RawReadyConfig::inherit_epic_blockers`]; defaults to `true`.
    pub inherit_epic_blockers: bool,
    /// Validated `[agent.<runner>]` usage-admission settings. See
    /// [`UsageConfig`] and GitHub issue #114.
    pub usage: UsageConfig,
    /// Validated `[agent.<runner>]` model settings. See [`ModelsConfig`]
    /// and GitHub issue #143.
    pub models: ModelsConfig,
    /// Validated `[dispatch]` settings. See [`DispatchConfig`].
    pub dispatch: DispatchConfig,
    /// Validated `[review]` settings. See [`ReviewConfig`].
    pub review: ReviewConfig,
}

/// How a runner is paid for (GitHub issue #114). Unattended dispatch never
/// routes to a [`Billing::Metered`] runner unless
/// [`DispatchConfig::allow_paid_fallback`] is set, so a used-up subscription
/// window can't silently turn into real spend. Defaults per runner come
/// from [`AgentKind::default_billing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Billing {
    /// A flat subscription with usage windows.
    Subscription,
    /// Pay-per-token.
    Metered,
}

impl Billing {
    /// Parses a config `billing` string. Returns `None` for unrecognized
    /// values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "subscription" => Some(Billing::Subscription),
            "metered" => Some(Billing::Metered),
            _ => None,
        }
    }
}

/// When the autopilot dispatcher merges a lane's pull request on its own
/// (`[dispatch] auto_merge`, GitHub issue #243). Only applies to a scope
/// with autopilot on; the merge itself is `tm merge`, so its gates apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoMerge {
    /// Never: the operator runs `tm merge`. The default.
    #[default]
    Off,
    /// Once the PR has an explicit approval, no conflicts, and green
    /// checks (the overview's Ready to merge).
    Approved,
    /// Also once the machine is done with the PR and no human has looked
    /// at it (the overview's Awaiting review). Merges with no human
    /// approval.
    Reviewed,
}

impl AutoMerge {
    /// Parses a config `auto_merge` string. Returns `None` for unrecognized
    /// values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(AutoMerge::Off),
            "approved" => Some(AutoMerge::Approved),
            "reviewed" => Some(AutoMerge::Reviewed),
            _ => None,
        }
    }

    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            AutoMerge::Off => "off",
            AutoMerge::Approved => "approved",
            AutoMerge::Reviewed => "reviewed",
        }
    }
}

/// A usage-window ceiling: the utilization fraction at or above which
/// usage admission refuses a launch. [`merge`] only builds finite,
/// positive ceilings, which keeps the `Eq` impl sound. It may exceed 1.0,
/// since utilization can under overage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsageCeiling(f64);

impl Eq for UsageCeiling {}

impl UsageCeiling {
    /// The ceiling as a fraction.
    pub fn get(self) -> f64 {
        self.0
    }
}

/// An opt-in token budget per rolling window for runners that report no
/// usage signal (GitHub issue #114). Usage admission sums the tokens of
/// the runner's runs that started within the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenBudget {
    /// Input plus output tokens allowed per window.
    pub tokens: u64,
    /// The rolling window, in seconds.
    pub window_secs: i64,
}

/// Default for [`RunnerUsageConfig::five_hour_ceiling`]: leaves 20% of the
/// window for interactive work.
pub const DEFAULT_FIVE_HOUR_CEILING: f64 = 0.80;
/// Default for [`RunnerUsageConfig::seven_day_ceiling`].
pub const DEFAULT_SEVEN_DAY_CEILING: f64 = 0.90;
/// Default for [`RunnerUsageConfig::snapshot_max_age_secs`]: ten minutes.
pub const DEFAULT_SNAPSHOT_MAX_AGE_SECS: u64 = 600;
/// Default for [`RawRunnerConfig::token_budget_window_hours`].
pub const DEFAULT_TOKEN_BUDGET_WINDOW_HOURS: u64 = 5;

/// One runner's validated usage-admission settings (GitHub issue #114).
/// See `crate::work::admission::check_usage_admission`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerUsageConfig {
    /// Refuse while the `five_hour` window is at or above this fraction.
    pub five_hour_ceiling: UsageCeiling,
    /// Refuse while the `seven_day` window is at or above this fraction.
    pub seven_day_ceiling: UsageCeiling,
    /// A snapshot older than this is stale, and admission probes for a
    /// fresh one. Also the minimum gap between two probes.
    pub snapshot_max_age_secs: u64,
    /// How this runner is paid for.
    pub billing: Billing,
    /// The token budget for when the runner reports no usage signal, or
    /// `None` when unset (no budget check).
    pub token_budget: Option<TokenBudget>,
}

impl RunnerUsageConfig {
    /// The defaults for `kind`.
    pub fn defaults_for(kind: AgentKind) -> Self {
        RunnerUsageConfig {
            five_hour_ceiling: UsageCeiling(DEFAULT_FIVE_HOUR_CEILING),
            seven_day_ceiling: UsageCeiling(DEFAULT_SEVEN_DAY_CEILING),
            snapshot_max_age_secs: DEFAULT_SNAPSHOT_MAX_AGE_SECS,
            billing: kind.default_billing(),
            token_budget: None,
        }
    }

    /// The ceiling configured for usage window `window` (`five_hour`,
    /// `seven_day`), or `None` for a window with no ceiling.
    pub fn ceiling_for(&self, window: &str) -> Option<UsageCeiling> {
        match window {
            "five_hour" => Some(self.five_hour_ceiling),
            "seven_day" => Some(self.seven_day_ceiling),
            _ => None,
        }
    }
}

/// Validated usage-admission settings for every runner (GitHub issue #114).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageConfig {
    /// `[agent.claude]`.
    pub claude: RunnerUsageConfig,
    /// `[agent.opencode]`.
    pub opencode: RunnerUsageConfig,
}

impl Default for UsageConfig {
    fn default() -> Self {
        UsageConfig {
            claude: RunnerUsageConfig::defaults_for(AgentKind::Claude),
            opencode: RunnerUsageConfig::defaults_for(AgentKind::Opencode),
        }
    }
}

impl UsageConfig {
    /// The settings for `kind`.
    pub fn for_kind(&self, kind: AgentKind) -> &RunnerUsageConfig {
        match kind {
            AgentKind::Claude => &self.claude,
            AgentKind::Opencode => &self.opencode,
        }
    }

    /// The settings for the runner named `name` (`AgentRunner::name()`), or
    /// `None` for a name no [`AgentKind`] parses.
    pub fn for_agent(&self, name: &str) -> Option<&RunnerUsageConfig> {
        AgentKind::parse(name).map(|kind| self.for_kind(kind))
    }
}

/// One runner's configured models (GitHub issue #143) and launch mode
/// (GitHub issue #194), from `[agent.<runner>]`. Either model may be unset;
/// the built-in defaults ([`AgentKind::builtin_models`]) are applied when a
/// launch resolves its model, not here, so `tm check` can tell configured
/// from built-in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunnerModels {
    /// `[agent.<runner>] default_model`: the model a launch on this runner
    /// uses when nothing more specific (`--model`, the surface's own
    /// `model` key, `[work] default_model`) names one the runner accepts.
    pub default_model: Option<String>,
    /// `[agent.<runner>] usage_probe_model`: the model of the one-turn
    /// usage probe (GitHub issue #114). Only legal on a runner with a
    /// probe; see [`ConfigError::UsageProbeModelUnsupported`].
    pub usage_probe_model: Option<String>,
    /// `[agent.<runner>] mode`: how a headless lane run launches this
    /// runner. See [`RunnerMode`].
    pub mode: RunnerMode,
}

/// How a headless lane run launches a runner (GitHub issue #194):
/// `[agent.<runner>] mode`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunnerMode {
    /// One agent CLI process per lane. The default.
    #[default]
    Process,
    /// A session on the user's shared agent server, driven by a small tm
    /// process instead of an agent CLI process per lane. Only legal on a
    /// runner with a server mode ([`AgentKind::has_server_mode`]); see
    /// `docs/plans/gh-194-opencode-server-mode.md`.
    Server,
}

impl RunnerMode {
    /// Parses a config `mode` string. Returns `None` for unrecognized
    /// values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "process" => Some(RunnerMode::Process),
            "server" => Some(RunnerMode::Server),
            _ => None,
        }
    }
}

/// Configured models for every runner. See [`RunnerModels`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelsConfig {
    /// `[agent.claude]`.
    pub claude: RunnerModels,
    /// `[agent.opencode]`.
    pub opencode: RunnerModels,
}

impl ModelsConfig {
    /// No models configured for any runner.
    pub const UNSET: ModelsConfig = ModelsConfig {
        claude: RunnerModels {
            default_model: None,
            usage_probe_model: None,
            mode: RunnerMode::Process,
        },
        opencode: RunnerModels {
            default_model: None,
            usage_probe_model: None,
            mode: RunnerMode::Process,
        },
    };

    /// The models configured for `kind`.
    pub fn for_kind(&self, kind: AgentKind) -> &RunnerModels {
        match kind {
            AgentKind::Claude => &self.claude,
            AgentKind::Opencode => &self.opencode,
        }
    }
}

/// Default for [`DispatchConfig::max_fix_rounds`].
pub const DEFAULT_MAX_FIX_ROUNDS: u32 = 3;

/// [`DispatchConfig::max_lanes`] when `[dispatch] max_lanes` is unset.
pub const DEFAULT_DISPATCH_MAX_LANES: usize = 1;

/// [`DispatchConfig::tick_secs`] when `[dispatch] tick_secs` is unset.
pub const DEFAULT_DISPATCH_TICK_SECS: u64 = 60;

/// [`DispatchConfig::max_launches_per_day`] when `[dispatch]
/// max_launches_per_day` is unset.
pub const DEFAULT_DISPATCH_MAX_LAUNCHES_PER_DAY: usize = 20;

/// [`DispatchConfig::stall_notify_mins`] when `[dispatch] stall_notify_mins`
/// is unset.
pub const DEFAULT_DISPATCH_STALL_NOTIFY_MINS: u64 = 30;

/// The shortest [`DispatchConfig::tick_secs`]. Every tick asks the tracker
/// for ready tickets, so a smaller configured value is raised to this one.
pub const MIN_DISPATCH_TICK_SECS: u64 = 10;

/// Validated `[dispatch]` settings (GitHub issues #114, #115, #120 and #121).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchConfig {
    /// Whether unattended dispatch may route to a [`Billing::Metered`]
    /// runner. Off by default.
    pub allow_paid_fallback: bool,
    /// When the autopilot dispatcher runs `tm merge` on a lane's PR by
    /// itself (GitHub issue #243). Defaults to [`AutoMerge::Off`].
    pub auto_merge: AutoMerge,
    /// Whether the autopilot dispatcher starts a fix pass in a lane's
    /// worktree when the lane's PR checks fail (GitHub issue #226). Each
    /// pass counts against `max_fix_rounds`. Off by default.
    pub fix_failing_ci: bool,
    /// How many `review-fix` runs a ticket may have before tm stops
    /// starting fix passes for it on its own. It counts every fix pass,
    /// whatever triggered it (`tm review auto`, an imported GitHub review,
    /// or `F`), but only the automatic triggers stop at it. Defaults to
    /// [`DEFAULT_MAX_FIX_ROUNDS`].
    pub max_fix_rounds: u32,
    /// The most lane runs the autopilot dispatcher lets run at once in one
    /// scope (`crate::work::dispatch::tick`). Every running lane in the
    /// ticking scope counts, however it was launched; lanes in other scopes
    /// do not (GitHub issue #170, ADR-0011).
    /// Defaults to [`DEFAULT_DISPATCH_MAX_LANES`].
    pub max_lanes: usize,
    /// The most lanes the autopilot dispatcher launches for one scope in
    /// any rolling 24 hours, a backstop against a runaway dispatcher
    /// (GitHub issue #121). A tick at the cap refuses with its own reason.
    /// Defaults to [`DEFAULT_DISPATCH_MAX_LAUNCHES_PER_DAY`].
    pub max_launches_per_day: usize,
    /// How many minutes the dispatcher may keep refusing for the same reason
    /// before a tick sends a desktop notification about the stall (GitHub
    /// issue #121). Defaults to [`DEFAULT_DISPATCH_STALL_NOTIFY_MINS`].
    pub stall_notify_mins: u64,
    /// How often a TUI host runs a dispatch tick for each scope it shows
    /// (GitHub issue #116), in seconds. Defaults to
    /// [`DEFAULT_DISPATCH_TICK_SECS`]; never less than
    /// [`MIN_DISPATCH_TICK_SECS`].
    pub tick_secs: u64,
}

impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            allow_paid_fallback: false,
            auto_merge: AutoMerge::Off,
            fix_failing_ci: false,
            max_fix_rounds: DEFAULT_MAX_FIX_ROUNDS,
            max_lanes: DEFAULT_DISPATCH_MAX_LANES,
            max_launches_per_day: DEFAULT_DISPATCH_MAX_LAUNCHES_PER_DAY,
            stall_notify_mins: DEFAULT_DISPATCH_STALL_NOTIFY_MINS,
            tick_secs: DEFAULT_DISPATCH_TICK_SECS,
        }
    }
}

/// Validated `[review]` settings (GitHub issue #120).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewConfig {
    /// After a fix pass over imported GitHub review threads succeeds, reply
    /// "Addressed in <sha>" on each thread and resolve it. Off by default.
    pub resolve_imported: bool,
}

/// Fully validated `[work]` section.
///
/// Unlike [`Config`]'s top-level required fields, nothing here is required
/// at the `tm work`-defaults level: a config with no `[work]` section at all
/// produces a `WorkConfig` with every default `None` and no lanes. Lane
/// entries, however, must each have a `repo` (see [`LaneConfig`]) — that's
/// enforced at merge time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkConfig {
    /// See [`RawWorkConfig::worktree_root`].
    pub worktree_root: Option<String>,
    /// See [`RawWorkConfig::default_model`].
    pub default_model: Option<String>,
    /// See [`RawWorkConfig::default_max_turns`].
    pub default_max_turns: Option<u32>,
    /// See [`RawWorkConfig::default_permission_mode`].
    pub default_permission_mode: Option<String>,
    /// See [`RawWorkConfig::build_slots`].
    pub build_slots: Option<u32>,
    /// See [`RawWorkConfig::tmux_windows`]. Empty when unset in both global
    /// and repo config.
    pub tmux_windows: Vec<String>,
    /// See [`RawWorkConfig::tmux_primary_window`].
    pub tmux_primary_window: Option<String>,
    /// See [`RawWorkConfig::idle_hibernate_mins`]; already defaulted, so `0`
    /// here always means "off".
    pub idle_hibernate_mins: u64,
    /// See [`RawWorkConfig::wake_on_chat_mail`]; already defaulted.
    pub wake_on_chat_mail: bool,
    /// Validated per-lane definitions, keyed by lane name.
    pub lanes: BTreeMap<String, LaneConfig>,
    /// Validated `[work.audit]` settings. See [`AuditConfig`]; empty (no
    /// `dir`/`prompt` set, launching disabled) when the `[work.audit]`
    /// section is absent from both global and repo config.
    pub audit: AuditConfig,
    /// Validated `[work.create]` settings. See [`CreateConfig`]; empty (no
    /// `dir` set, launching disabled) when the `[work.create]` section is
    /// absent from both global and repo config.
    pub create: CreateConfig,
    /// Validated `[work.merge]` settings. See [`MergeConfig`]; falls back to
    /// the built-in conflict prompt and the rest of the model chain when the
    /// `[work.merge]` section is absent from both global and repo config.
    pub merge: MergeConfig,
    /// Validated `[work.retro]` settings. See [`RetroConfig`].
    pub retro: RetroConfig,
    /// Validated `[work.walkthrough]` settings. See [`WalkthroughConfig`];
    /// falls back to the runner's built-in walkthrough prompt and the rest of
    /// the model chain when the section is absent from both global and repo
    /// config.
    pub walkthrough: WalkthroughConfig,
    /// Validated `[work.coordinator]` settings. See [`CoordinatorConfig`];
    /// falls back to the runner's built-in coordinator prompt and the rest
    /// of the model chain when the section is absent from both global and
    /// repo config.
    pub coordinator: CoordinatorConfig,
    /// Validated `[work.review_watch]` settings. See [`ReviewWatchConfig`].
    pub review_watch: ReviewWatchConfig,
    /// Validated `[work.auto_review]` settings. See [`AutoReviewConfig`].
    pub auto_review: AutoReviewConfig,
    /// Validated `[work.manual]` settings. See [`ManualConfig`]; empty (no
    /// windows, action disabled) when the `[work.manual]` section is absent
    /// from both global and repo config.
    pub manual: ManualConfig,
    /// Validated memory-admission settings. See [`MemoryConfig`].
    pub memory: MemoryConfig,
    /// See [`RawWorkConfig::copy_dirs`]. Empty when unset in both global
    /// and repo config.
    pub copy_dirs: Vec<String>,
    /// See [`RawWorkConfig::agent_env`]: the merged, validated entries,
    /// with sentinels not yet resolved. Empty when unset in both global and
    /// repo config.
    pub agent_env: BTreeMap<String, String>,
    /// See [`RawWorkConfig::worktree_env`] and
    /// [`RawWorkConfig::worktree_env_file`]: the merged, validated
    /// templates and the file they go in. No variables when unset in both
    /// global and repo config.
    pub worktree_env: crate::work::worktree_env::WorktreeEnv,
}

/// Validated memory-admission settings from [`RawWorkConfig::memory_budget_gb`],
/// [`RawWorkConfig::lane_memory_estimate_gb`] and
/// [`RawWorkConfig::admission_wait_mins`], converted to bytes
/// (gigabytes here are [`crate::runs::footprint::GIB`]s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryConfig {
    /// The budget, or `None` when memory admission is off.
    pub budget_bytes: Option<u64>,
    /// The estimate for a lane with no history.
    pub default_lane_estimate_bytes: u64,
    /// See [`RawWorkConfig::admission_wait_mins`].
    pub admission_wait_mins: u64,
}

impl Default for MemoryConfig {
    /// Admission off, with the 2 GB default lane estimate.
    fn default() -> Self {
        MemoryConfig {
            budget_bytes: None,
            default_lane_estimate_bytes: DEFAULT_LANE_ESTIMATE_GB * crate::runs::footprint::GIB,
            admission_wait_mins: DEFAULT_ADMISSION_WAIT_MINS,
        }
    }
}

/// Default for [`RawWorkConfig::lane_memory_estimate_gb`]: an opencode lane
/// measured 0.8-1 GB on its own, with about 1 GB more for the language
/// server it starts, before any build.
const DEFAULT_LANE_ESTIMATE_GB: u64 = 2;

/// Default for [`RawWorkConfig::admission_wait_mins`].
const DEFAULT_ADMISSION_WAIT_MINS: u64 = 60;

/// Converts a configured gigabyte value to bytes, rejecting anything that
/// isn't a positive, finite number.
fn gigabytes_to_bytes(field: &'static str, gb: f64) -> Result<u64, ConfigError> {
    if !gb.is_finite() || gb <= 0.0 {
        return Err(ConfigError::InvalidMemorySize {
            field,
            value: gb.to_string(),
        });
    }
    Ok((gb * crate::runs::footprint::GIB as f64) as u64)
}

/// Merges the memory keys repo-over-global, like every other scalar
/// `[work]` key, then validates and converts them.
fn merge_memory(global: &RawWorkConfig, repo: &RawWorkConfig) -> Result<MemoryConfig, ConfigError> {
    let budget_bytes = repo
        .memory_budget_gb
        .or(global.memory_budget_gb)
        .map(|gb| gigabytes_to_bytes("memory_budget_gb", gb))
        .transpose()?;
    let default_lane_estimate_bytes = match repo
        .lane_memory_estimate_gb
        .or(global.lane_memory_estimate_gb)
    {
        Some(gb) => gigabytes_to_bytes("lane_memory_estimate_gb", gb)?,
        None => MemoryConfig::default().default_lane_estimate_bytes,
    };
    Ok(MemoryConfig {
        budget_bytes,
        default_lane_estimate_bytes,
        admission_wait_mins: repo
            .admission_wait_mins
            .or(global.admission_wait_mins)
            .unwrap_or(DEFAULT_ADMISSION_WAIT_MINS),
    })
}

/// Fully validated `[work.audit]` subsection.
///
/// Unlike [`LaneConfig::repo`], `dir` is not required at merge time — an
/// absent `dir` means audit launching is disabled, which
/// [`crate::work::audit::launch_audit`] reports as a status-line error, not
/// a config-load failure (see `docs/plans/board-audits.md`'s "Launch"
/// design: "Launching without `[work.audit].dir` is a status-line error, not
/// a crash").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditConfig {
    /// See [`RawAuditConfig::dir`].
    pub dir: Option<String>,
    /// See [`RawAuditConfig::prompt`].
    pub prompt: Option<String>,
    /// See [`RawAuditConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// See [`RawAuditConfig::model`].
    pub model: Option<String>,
}

/// Fully validated `[work.create]` subsection.
///
/// Like [`AuditConfig`], `dir` is not required at merge time — an absent
/// `dir` means create-session launching is disabled, which
/// [`crate::work::create::launch_create`] reports as a status-line error,
/// not a config-load failure (GitHub issue #15's "config-gated" acceptance
/// criterion).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateConfig {
    /// See [`RawCreateConfig::dir`].
    pub dir: Option<String>,
    /// See [`RawCreateConfig::prompt`].
    pub prompt: Option<String>,
    /// See [`RawCreateConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// See [`RawCreateConfig::model`].
    pub model: Option<String>,
}

/// Fully validated `[work.merge]` subsection.
///
/// Configures the agent conflict-resolution session that `tm merge` opens
/// when a rebase hits conflicts. `prompt`/`prompt_file` override the
/// built-in conflict prompt — the prompt text supports `{key}` (the ticket
/// key), `{branch}` (the branch being merged), `{base}` (the branch it's
/// being merged onto), and `{upstream_context}` (the upstream pull requests
/// that changed the conflicted files) placeholders. `model` is that session's own model
/// key, ahead of `[work] default_model` (see `crate::work::model`).
/// `batch_conflict_prompt` overrides the built-in template for the combined
/// session a multi-key `tm merge` opens (its placeholders are
/// `{ticket_list}` and `{upstream_context}`). `consolidate_memories` turns the post-merge
/// memory-consolidation session on or off. `strategy` picks how the branch
/// catches up with its base (see [`MergeStrategy`]). `wait_for_checks`,
/// `checks_timeout_secs`, and `verify_command` gate the merge on the PR's
/// checks and a local command (GitHub issue #241). All fields are optional:
/// an absent section falls back to the built-in prompts, the rest of the
/// model chain, consolidation on, the rebase strategy, and waiting for
/// checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConfig {
    /// See [`RawMergeConfig::prompt`].
    pub prompt: Option<String>,
    /// See [`RawMergeConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// See [`RawMergeConfig::model`].
    pub model: Option<String>,
    /// See [`RawMergeConfig::batch_conflict_prompt`].
    pub batch_conflict_prompt: Option<String>,
    /// See [`RawMergeConfig::consolidate_memories`]; `true` when unset.
    pub consolidate_memories: bool,
    /// See [`RawMergeConfig::strategy`]; [`MergeStrategy::Rebase`] when
    /// unset.
    pub strategy: MergeStrategy,
    /// See [`RawMergeConfig::wait_for_checks`]; `true` when unset.
    pub wait_for_checks: bool,
    /// See [`RawMergeConfig::checks_timeout_secs`];
    /// [`DEFAULT_CHECKS_TIMEOUT_SECS`] when unset.
    pub checks_timeout_secs: u64,
    /// See [`RawMergeConfig::verify_command`].
    pub verify_command: Option<String>,
}

/// How `tm merge` brings a branch up to date with its base before merging
/// it. See [`RawMergeConfig::strategy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MergeStrategy {
    /// Rebase the branch's commits onto the base. A rebase stops at every
    /// commit that conflicts.
    #[default]
    Rebase,
    /// Squash the branch's commits since its merge base into one commit,
    /// then rebase that commit, so every conflict comes up in one pass.
    Squash,
    /// Merge the base into the branch: one conflict pass, no rewritten
    /// history, at the cost of a merge commit on the branch.
    Merge,
}

impl MergeStrategy {
    /// Parses a config string. Returns `None` for unrecognized values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "rebase" => Some(MergeStrategy::Rebase),
            "squash" => Some(MergeStrategy::Squash),
            "merge" => Some(MergeStrategy::Merge),
            _ => None,
        }
    }
}

impl Default for MergeConfig {
    fn default() -> Self {
        MergeConfig {
            prompt: None,
            prompt_file: None,
            model: None,
            batch_conflict_prompt: None,
            consolidate_memories: true,
            strategy: MergeStrategy::Rebase,
            wait_for_checks: true,
            checks_timeout_secs: DEFAULT_CHECKS_TIMEOUT_SECS,
            verify_command: None,
        }
    }
}

/// Fully validated `[work.retro]` subsection (GitHub issue #227). An absent
/// section asks before starting the defect session and uses the rest of
/// the model chain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetroConfig {
    /// See [`RawRetroConfig::defect_session`]; [`DefectSession::Ask`] when
    /// unset.
    pub defect_session: DefectSession,
    /// See [`RawRetroConfig::model`].
    pub model: Option<String>,
}

/// Whether `tm ticket retro --defect` starts the session that saves the
/// defect's lesson as a thatch memory. See
/// [`RawRetroConfig::defect_session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DefectSession {
    /// Ask on the terminal first; with no terminal to ask on, start nothing.
    #[default]
    Ask,
    /// Start the session without asking.
    Start,
    /// Never start the session.
    Off,
}

impl DefectSession {
    /// Parses a config string. Returns `None` for unrecognized values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ask" => Some(DefectSession::Ask),
            "start" => Some(DefectSession::Start),
            "off" => Some(DefectSession::Off),
            _ => None,
        }
    }
}

/// Fully validated `[work.walkthrough]` subsection (GitHub issue #210).
///
/// Every field is optional: the walkthrough session runs in the lane's
/// existing worktree, so there is no launch directory to require, and an
/// unset prompt falls back to
/// [`crate::agent::AgentRunner::default_walkthrough_prompt_template`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkthroughConfig {
    /// See [`RawWalkthroughConfig::prompt`].
    pub prompt: Option<String>,
    /// See [`RawWalkthroughConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// See [`RawWalkthroughConfig::model`].
    pub model: Option<String>,
}

/// Fully validated `[work.coordinator]` subsection (GitHub issue #209).
///
/// Every field is optional: the coordinator runs in the invoking repo's
/// checkout, so there is no launch directory to require, and an unset
/// prompt falls back to
/// [`crate::agent::AgentRunner::default_coordinator_prompt_template`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoordinatorConfig {
    /// See [`RawCoordinatorConfig::prompt`].
    pub prompt: Option<String>,
    /// See [`RawCoordinatorConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// See [`RawCoordinatorConfig::model`].
    pub model: Option<String>,
}

/// Fully validated `[work.manual]` subsection.
///
/// Like [`AuditConfig::dir`], nothing here is required at merge time — an
/// empty `windows` list (or an absent `dir`) means the board's
/// manual-session action is disabled, which
/// `crate::work::manual::ensure_manual_session` reports as a status-line
/// error, not a config-load failure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManualConfig {
    /// See [`RawManualConfig::dir`].
    pub dir: Option<String>,
    /// See [`RawManualConfig::windows`]. Empty when unset in both global and
    /// repo config.
    pub windows: Vec<ManualWindow>,
}

/// Validated form of [`RawManualWindow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualWindow {
    /// See [`RawManualWindow::name`].
    pub name: String,
    /// See [`RawManualWindow::command`].
    pub command: Option<String>,
}

/// Fully validated `[work.review_watch]` subsection.
///
/// `dir` resolves through a two-step fallback: `review_watch.dir` then
/// `audit.dir`, applied once in [`merge_work`] after both subsections have
/// been merged (not in [`merge_review_watch`], which stays
/// `review_watch`-only, mirroring [`merge_audit`]'s "single section, no
/// whole-vs-field ambiguity" scoping). `poll_secs`/`max_wait_mins`/
/// `on_bots_done` always carry a concrete value — unlike `dir`/`prompt`,
/// the poll loop needs a usable number no matter what config supplies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewWatchConfig {
    /// See [`RawReviewWatchConfig::dir`]; falls back to [`AuditConfig::dir`]
    /// when unset in both global and repo `[work.review_watch]`.
    pub dir: Option<String>,
    /// See [`RawReviewWatchConfig::prompt`].
    pub prompt: Option<String>,
    /// See [`RawReviewWatchConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// See [`RawReviewWatchConfig::model`]; falls back to
    /// [`AuditConfig::model`] when unset in both global and repo
    /// `[work.review_watch]`.
    pub model: Option<String>,
    /// See [`RawReviewWatchConfig::poll_secs`]. Defaults to 45.
    pub poll_secs: u64,
    /// See [`RawReviewWatchConfig::max_wait_mins`]. Defaults to 1440 (24h).
    pub max_wait_mins: u64,
    /// See [`RawReviewWatchConfig::on_bots_done`]. Defaults to
    /// [`OnBotsDone::Notify`].
    pub on_bots_done: OnBotsDone,
    /// See [`RawReviewWatchConfig::auto_arm`]. Defaults to `false`.
    pub auto_arm: bool,
}

impl Default for ReviewWatchConfig {
    fn default() -> Self {
        ReviewWatchConfig {
            dir: None,
            prompt: None,
            prompt_file: None,
            model: None,
            poll_secs: 45,
            max_wait_mins: 1440,
            on_bots_done: OnBotsDone::Notify,
            auto_arm: false,
        }
    }
}

/// Validated `[work.auto_review]` settings. Every field but the prompt
/// source carries a concrete value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoReviewConfig {
    /// See [`RawAutoReviewConfig::prompt`].
    pub prompt: Option<String>,
    /// See [`RawAutoReviewConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// See [`RawAutoReviewConfig::fix_threshold`]. Defaults to
    /// [`Severity::Medium`].
    pub fix_threshold: Severity,
    /// See [`RawAutoReviewConfig::max_review_rounds`]. Defaults to 2.
    pub max_review_rounds: u32,
    /// See [`RawAutoReviewConfig::publish`]. Defaults to `false`.
    pub publish: bool,
    /// See [`RawAutoReviewConfig::auto`]. Defaults to `false`.
    pub auto: bool,
    /// See [`RawAutoReviewConfig::round_timeout_mins`]. Defaults to 60.
    pub round_timeout_mins: u64,
    /// See [`RawAutoReviewConfig::first_round_skill`]. `None` means the
    /// runner's default.
    pub first_round_skill: Option<String>,
}

impl Default for AutoReviewConfig {
    fn default() -> Self {
        AutoReviewConfig {
            prompt: None,
            prompt_file: None,
            fix_threshold: Severity::Medium,
            max_review_rounds: 2,
            publish: false,
            auto: false,
            round_timeout_mins: 60,
            first_round_skill: None,
        }
    }
}

/// A review finding's severity, thatch's synthesizer scale, ordered low to
/// high so a threshold is a plain `>=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Worth seeing, never worth a fix round on its own by default.
    Low,
    /// The default fix threshold.
    Medium,
    /// A real defect.
    High,
    /// Must be fixed before merge.
    Blocking,
}

impl Severity {
    /// Upper-case label, as written into comment text.
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Low => "LOW",
            Severity::Medium => "MEDIUM",
            Severity::High => "HIGH",
            Severity::Blocking => "BLOCKING",
        }
    }

    /// Parses a severity name, ignoring case. `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "low" => Some(Severity::Low),
            "medium" => Some(Severity::Medium),
            "high" => Some(Severity::High),
            "blocking" => Some(Severity::Blocking),
            _ => None,
        }
    }
}

/// What to do once a `tm pr watch` run finds every configured bot has
/// reviewed and left unresolved findings. See [`RawReviewWatchConfig::on_bots_done`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnBotsDone {
    /// Leave the board badge (`Review` run status) as the only signal; no
    /// cleanup session is launched automatically.
    #[default]
    Notify,
    /// Launch (or attach to) the bugbot-cleanup session automatically.
    Launch,
}

impl OnBotsDone {
    /// Returns the lowercase string stored in config for this value.
    pub fn as_str(self) -> &'static str {
        match self {
            OnBotsDone::Notify => "notify",
            OnBotsDone::Launch => "launch",
        }
    }

    /// Parses a config string. Returns `None` for unrecognized values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "notify" => Some(OnBotsDone::Notify),
            "launch" => Some(OnBotsDone::Launch),
            _ => None,
        }
    }
}

/// Fully validated `[work.lanes.<name>]` subsection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneConfig {
    /// See [`RawLaneConfig::repo`]. Required — validated present at merge
    /// time.
    pub repo: String,
    /// See [`RawLaneConfig::prompt_file`].
    pub prompt_file: Option<String>,
    /// See [`RawLaneConfig::base_branch`].
    pub base_branch: Option<String>,
    /// See [`RawLaneConfig::model`].
    pub model: Option<String>,
    /// See [`RawLaneConfig::max_turns`].
    pub max_turns: Option<u32>,
    /// See [`RawLaneConfig::permission_mode`].
    pub permission_mode: Option<String>,
    /// See [`RawLaneConfig::subagent`]. A lane run exports it to the agent
    /// as [`crate::agent::TSKMSTR_SUBAGENT`] so the delegation guard hook
    /// can name it (GitHub issue #144).
    pub subagent: Option<String>,
}

/// Locations to read configuration from.
///
/// `repo` is optional: a repository-local override file need not exist.
#[derive(Debug, Clone)]
pub struct ConfigPaths {
    /// Path to the global config file (typically under `$HOME/.config`).
    pub global: PathBuf,
    /// Path to an optional repo-local override file.
    pub repo: Option<PathBuf>,
}

/// Errors that can occur while loading or validating configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The global config file could not be read from disk.
    #[error("failed to read global config file {path}: {source}")]
    ReadGlobal {
        /// Path that could not be read.
        path: PathBuf,
        /// Underlying IO error.
        #[source]
        source: std::io::Error,
    },

    /// The repo config file could not be read from disk.
    #[error("failed to read repo config file {path}: {source}")]
    ReadRepo {
        /// Path that could not be read.
        path: PathBuf,
        /// Underlying IO error.
        #[source]
        source: std::io::Error,
    },

    /// A config file's contents were not valid TOML.
    #[error("failed to parse config file {path}: {source}")]
    Parse {
        /// Path whose contents failed to parse.
        path: PathBuf,
        /// Underlying TOML parse error.
        #[source]
        source: toml::de::Error,
    },

    /// A required field was missing after merging global and repo config.
    #[error(
        "missing required config field `{field}`; set it in {expected_path} \
         (or in a repo-local .tskmstr.toml)"
    )]
    MissingField {
        /// Name of the missing field.
        field: &'static str,
        /// Path to the expected global config file, shown to guide the user.
        expected_path: PathBuf,
    },

    /// A `[work.lanes.<name>]` entry was missing its required `repo` field
    /// after merging global and repo config.
    #[error("lane `{lane}` is missing required field `repo`; set it in [work.lanes.{lane}]")]
    MissingLaneField {
        /// Name of the lane missing the field.
        lane: String,
        /// Name of the missing field (currently always `"repo"`).
        field: &'static str,
    },

    /// `[work.review_watch].on_bots_done` was set to something other than
    /// `"notify"` or `"launch"`.
    #[error(
        "invalid [work.review_watch].on_bots_done value `{value}`; expected \"notify\" or \"launch\""
    )]
    InvalidOnBotsDone {
        /// The unrecognized value as written in config.
        value: String,
    },

    /// `[work.retro].defect_session` was set to something other than
    /// `"ask"`, `"start"`, or `"off"`.
    #[error(
        "invalid [work.retro].defect_session value `{value}`; expected \"ask\", \"start\" or \"off\""
    )]
    InvalidDefectSession {
        /// The unrecognized value as written in config.
        value: String,
    },

    /// `[work.merge].strategy` was set to something other than
    /// `"rebase"`, `"squash"`, or `"merge"`.
    #[error(
        "invalid [work.merge].strategy value `{value}`; expected \"rebase\", \"squash\" or \"merge\""
    )]
    InvalidMergeStrategy {
        /// The unrecognized value as written in config.
        value: String,
    },

    /// `[work.auto_review] fix_threshold` was not a known severity.
    #[error(
        "invalid [work.auto_review].fix_threshold value `{value}`; expected \"low\", \"medium\", \"high\" or \"blocking\""
    )]
    InvalidFixThreshold {
        /// The unrecognized value as written in config.
        value: String,
    },

    /// A `[work] copy_dirs` entry was empty, absolute, or climbed out of
    /// the checkout with `..`.
    #[error(
        "invalid [work] copy_dirs entry `{value}`; expected a relative path inside the checkout"
    )]
    InvalidCopyDir {
        /// The offending path.
        value: String,
    },

    /// A `[work.agent_env]` entry had a key no environment can hold, a key
    /// tm reserves, or an unknown `@` sentinel value.
    #[error("invalid [work.agent_env] entry `{key}`: {reason}")]
    InvalidAgentEnv {
        /// The offending key.
        key: String,
        /// Why it was rejected.
        reason: crate::work::agent_env::InvalidEntry,
    },

    /// A `[work.worktree_env]` entry had a key a shell cannot export or a
    /// template with an unknown placeholder.
    #[error("invalid [work.worktree_env] entry `{key}`: {reason}")]
    InvalidWorktreeEnv {
        /// The offending key.
        key: String,
        /// Why it was rejected.
        reason: crate::work::worktree_env::InvalidEntry,
    },

    /// `[work] worktree_env_file` was empty, absolute, or climbed out of
    /// the worktree with `..`.
    #[error(
        "invalid [work] worktree_env_file `{value}`; expected a relative path inside the worktree"
    )]
    InvalidWorktreeEnvFile {
        /// The offending value.
        value: String,
    },

    /// `[work] memory_budget_gb` or `lane_memory_estimate_gb` was not a
    /// positive number.
    #[error("invalid [work] {field} `{value}`; expected a positive number of gigabytes")]
    InvalidMemorySize {
        /// The offending key.
        field: &'static str,
        /// The value as parsed.
        value: String,
    },

    /// An `[agent.<runner>]` usage ceiling was not a positive number
    /// (GitHub issue #114).
    #[error("invalid [agent] {field} `{value}`; expected a positive fraction such as 0.8")]
    InvalidUsageCeiling {
        /// The offending key.
        field: &'static str,
        /// The value as parsed.
        value: String,
    },

    /// `[agent.<runner>] usage_probe_model` was set for a runner that has
    /// no usage probe, so the key would never take effect (GitHub issue
    /// #143).
    #[error("[agent.{runner}] usage_probe_model is set, but {runner} has no usage probe")]
    UsageProbeModelUnsupported {
        /// The runner whose table set the key.
        runner: &'static str,
    },

    /// An `[agent.<runner>] mode` value was not recognized (GitHub issue
    /// #194).
    #[error("invalid [agent] mode `{value}`; expected \"process\" or \"server\"")]
    InvalidRunnerMode {
        /// The value as parsed.
        value: String,
    },

    /// `[agent.<runner>] mode = "server"` was set for a runner that has no
    /// server mode (GitHub issue #194).
    #[error("[agent.{runner}] mode = \"server\" is set, but {runner} has no server mode")]
    ServerModeUnsupported {
        /// The runner whose table set the key.
        runner: &'static str,
    },

    /// An `[agent.<runner>] billing` value was not recognized (GitHub issue
    /// #114).
    #[error("invalid [agent] billing `{value}`; expected \"subscription\" or \"metered\"")]
    InvalidBilling {
        /// The value as parsed.
        value: String,
    },

    /// A `[dispatch] auto_merge` value was not recognized (GitHub issue
    /// #243).
    #[error(
        "invalid [dispatch] auto_merge `{value}`; expected \"off\", \"approved\" or \"reviewed\""
    )]
    InvalidAutoMerge {
        /// The value as parsed.
        value: String,
    },

    /// `[backend].provider` was set to a value that isn't a recognized
    /// provider name at all (contrast [`ConfigError::ProviderNotImplemented`],
    /// for a recognized name with no adapter yet).
    #[error("invalid [backend] provider `{value}`; expected \"jira\" or \"github\"")]
    InvalidProvider {
        /// The unrecognized value as written in config.
        value: String,
    },

    /// `[backend].provider` named a recognized provider that has no
    /// [`crate::ticketing::provider::TicketProvider`] adapter implemented
    /// yet.
    #[error("backend provider `{provider}` is not implemented yet")]
    ProviderNotImplemented {
        /// The recognized-but-unimplemented provider name.
        provider: &'static str,
    },

    /// `[agent].runner` was set to a value that isn't a recognized agent
    /// runner name, mirroring [`ConfigError::InvalidProvider`].
    #[error(
        "invalid [agent] runner `{value}`; expected one of {}",
        agent_runner_names_list()
    )]
    InvalidRunner {
        /// The unrecognized value as written in config.
        value: String,
    },

    /// `[agent].strategy` was set to a value other than the ones this
    /// version recognizes (currently only `"priority"`).
    #[error("invalid [agent] strategy `{value}`; expected \"priority\"")]
    InvalidStrategy {
        /// The unrecognized value as written in config.
        value: String,
    },

    /// `[agent].order` was set without `[agent].strategy = "priority"`. The
    /// key must not be silently inert — priority mode is what makes it take
    /// effect.
    #[error(
        "[agent].order is set but [agent].strategy is not \"priority\"; add strategy = \"priority\" or remove order"
    )]
    OrderRequiresPriorityStrategy,

    /// `[agent].strategy = "priority"` was set without a non-empty
    /// `[agent].order`.
    #[error("[agent].strategy = \"priority\" requires a non-empty [agent].order")]
    PriorityRequiresOrder,

    /// An entry in `[agent].order` isn't a recognized agent runner name.
    #[error(
        "invalid entry `{value}` in [agent].order; expected one of {}",
        agent_runner_names_list()
    )]
    InvalidOrderEntry {
        /// The unrecognized value as written in config.
        value: String,
    },

    /// `[agent].order` listed the same agent more than once.
    #[error("[agent].order lists `{value}` more than once")]
    DuplicateOrderEntry {
        /// The duplicated entry.
        value: String,
    },

    /// `[agent].default`/`[agent].available` were set alongside a legacy
    /// key (`runner`, `strategy`, `order`) in one `[agent]` table.
    #[error(
        "[agent].default/[agent].available conflict with the legacy [agent].runner/strategy/order keys; \
         keep default/available and remove the legacy keys (`tm update` rewrites them)"
    )]
    LegacyAgentKeysMixed,

    /// `[agent].default` names a runner missing from `[agent].available`.
    #[error("[agent].default `{value}` is not in [agent].available")]
    DefaultNotAvailable {
        /// The default runner as written in config.
        value: String,
    },

    /// `[agent].available` was set to an empty list.
    #[error("[agent].available must list at least one runner")]
    AvailableEmpty,

    /// An entry in `[agent].available` isn't a recognized runner name.
    #[error(
        "invalid entry `{value}` in [agent].available; expected one of {}",
        agent_runner_names_list()
    )]
    InvalidAvailableEntry {
        /// The unrecognized value as written in config.
        value: String,
    },

    /// `[agent].available` listed the same runner more than once.
    #[error("[agent].available lists `{value}` more than once")]
    DuplicateAvailableEntry {
        /// The duplicated entry.
        value: String,
    },

    /// `[agent].runner` was set alongside `[agent].strategy`/`[agent].order`
    /// — single-runner mode and priority mode are mutually exclusive.
    #[error(
        "[agent].runner conflicts with [agent].strategy/[agent].order; \
         single-runner mode (`runner`) and priority mode (`strategy`/`order`) are mutually exclusive"
    )]
    RunnerConflictsWithOrder,

    /// A parent directory for a config file could not be created.
    #[error("failed to create config directory {path}: {source}")]
    CreateDir {
        /// Directory that could not be created.
        path: PathBuf,
        /// Underlying IO error.
        #[source]
        source: std::io::Error,
    },

    /// A config file could not be written to disk.
    #[error("failed to write config file {path}: {source}")]
    Write {
        /// Path that could not be written.
        path: PathBuf,
        /// Underlying IO error.
        #[source]
        source: std::io::Error,
    },

    /// A config value could not be serialized to TOML.
    #[error("failed to serialize config for {path}: {source}")]
    Serialize {
        /// Path the value was destined for.
        path: PathBuf,
        /// Underlying TOML serialization error.
        #[source]
        source: toml::ser::Error,
    },

    /// A relative (non-`~`, non-absolute) path was set for `field` by the
    /// *global* config, which has no repo directory of its own to resolve a
    /// relative path against. Only a repo-local `.tskmstr.toml` may use a
    /// relative path for a lane's `repo` or `[work.audit].dir` — see
    /// GitHub issue #5 phase 2: `docs/plans/issue-5-lane-backend-routing.md`.
    #[error(
        "relative path `{value}` for `{field}` is only allowed in a repo-local .tskmstr.toml \
         (the global config has no repo directory to resolve it against)"
    )]
    RelativePathRequiresRepoConfig {
        /// Dotted config path of the field that was set to a relative path,
        /// e.g. `work.lanes.tskmstr.repo` or `work.audit.dir`.
        field: String,
        /// The relative path as written in config.
        value: String,
    },

    /// A `[work.*]` session section sets both `prompt` and `prompt_file`
    /// after merging global and repo config. No silent precedence: the
    /// operator must keep exactly one.
    #[error("[{section}] sets both `prompt` and `prompt_file`; remove one of them")]
    PromptSourceConflict {
        /// The section, e.g. `work.create`.
        section: &'static str,
    },
}

/// Resolves `raw` (a `[work.lanes.<name>].repo` or `[work.audit].dir`
/// value) against `defining_dir` when `raw` is a plain relative path
/// (neither `~`-prefixed nor absolute): `defining_dir` is the repo
/// directory of whichever config file actually set this value, `None` when
/// that was the global config, which has no repo directory of its own.
///
/// A leading `~` (see [`crate::work::naming::expand_tilde`]) and an already
/// absolute path are returned unchanged, exactly as before this function
/// existed — resolution is caller-side for those, same as every other
/// path-shaped config field's convention (see e.g.
/// [`RawWorkConfig::worktree_root`]'s doc comment).
fn resolve_repo_path(
    raw: &str,
    defining_dir: Option<&Path>,
    field: impl Into<String>,
) -> Result<String, ConfigError> {
    if raw.starts_with('~') || Path::new(raw).is_absolute() {
        return Ok(raw.to_string());
    }
    match defining_dir {
        // `raw == "."` is special-cased to avoid a literal trailing `/.`
        // component (`dir.join(".")` would otherwise produce one) — this is
        // the exact case the plan's design calls out: a repo-local
        // `.tskmstr.toml` setting `repo = "."` must resolve to that repo's
        // root, not `<root>/.`.
        Some(dir) if raw == "." => Ok(dir.to_string_lossy().into_owned()),
        Some(dir) => Ok(dir.join(raw).to_string_lossy().into_owned()),
        None => Err(ConfigError::RelativePathRequiresRepoConfig {
            field: field.into(),
            value: raw.to_string(),
        }),
    }
}

/// Seed values used to bootstrap a brand-new global config file.
///
/// Distinct from [`RawConfig`] because it requires every field: a freshly
/// bootstrapped config should never be missing the fields tskmstr can't
/// function without.
#[derive(Debug, Clone, Serialize)]
pub struct GlobalConfigSeed {
    /// Base URL of the Jira instance, e.g. `https://example.atlassian.net`.
    pub jira_base_url: String,
    /// Email address used for Jira basic auth.
    pub jira_email: String,
    /// Default Jira project key used when none is specified explicitly.
    pub default_project_key: String,
}

/// Write a brand-new global config file at `path`, creating parent
/// directories as needed.
///
/// Used by `tm auth login` to bootstrap `~/.config/tskmstr/config.toml` when
/// it doesn't exist yet. Overwrites any existing file at `path`.
pub fn write_global(path: &Path, seed: &GlobalConfigSeed) -> Result<(), ConfigError> {
    write_raw_config(path, &to_raw(seed))
}

/// Convert a [`GlobalConfigSeed`] into the [`RawConfig`] shape written to disk.
fn to_raw(seed: &GlobalConfigSeed) -> RawConfig {
    RawConfig {
        jira_base_url: Some(seed.jira_base_url.clone()),
        jira_email: Some(seed.jira_email.clone()),
        default_project_key: Some(seed.default_project_key.clone()),
        epic_issue_type: None,
        default_assignee_account_id: None,
        status_on_pr: None,
        status_on_create: None,
        status_on_merge: None,
        status_on_run_start: None,
        run_db_path: None,
        review_bots: None,
        board_column_order: None,
        ready: None,
        work: None,
        backend: None,
        agent: None,
        dispatch: None,
        review: None,
        schema_version: None,
    }
}

/// Read the existing global config at `path`, set its
/// `default_assignee_account_id`, and write it back.
///
/// Used by `tm auth login` once a token has been validated against Jira, so
/// subsequent ticket creation has a default assignee without the user having
/// to edit the config file by hand.
pub fn set_assignee_account_id(path: &Path, account_id: &str) -> Result<(), ConfigError> {
    let mut raw = read_raw_config(path, |path, source| ConfigError::ReadGlobal {
        path: path.to_path_buf(),
        source,
    })?;
    raw.default_assignee_account_id = Some(account_id.to_string());
    write_raw_config(path, &raw)
}

/// Serialize `raw` as TOML and write it to `path`, creating parent
/// directories as needed.
fn write_raw_config(path: &Path, raw: &RawConfig) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let contents = toml::to_string_pretty(raw).map_err(|source| ConfigError::Serialize {
        path: path.to_path_buf(),
        source,
    })?;

    std::fs::write(path, contents).map_err(|source| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    })
}

/// Merge a repo-local override on top of a global config, then validate that
/// all required fields are present.
///
/// Fields set in `repo` win over `global`; fields left `None` in `repo` (or
/// when `repo` is absent entirely) fall back to `global`. Does not attempt
/// to default `[backend.github].repo` from a git checkout's origin remote —
/// that's [`load`]'s job via [`merge_with_repo_dir`], since it requires I/O
/// this pure function deliberately doesn't do. Every existing caller of
/// `merge` (including every test that constructs a `RawConfig` by hand) gets
/// exactly the same behavior as before: a `[backend.github]` with no `repo`
/// set is [`ConfigError::MissingField`], full stop.
pub fn merge(global: RawConfig, repo: Option<RawConfig>) -> Result<Config, ConfigError> {
    merge_with_repo_dir(global, repo, None)
}

/// Resolve a Jira field, preferring the canonical `[backend.jira]` location
/// over the legacy flat top-level key, within a single (not-yet-merged)
/// `RawConfig` -- callers then `.or()` the repo-level result over the
/// global-level result the same way every other field does. See the
/// carry-forward decision this implements: `[backend.jira]` is documented as
/// canonical, but the flat keys silently keep working, so a config with only
/// the flat key set behaves identically to before `[backend.jira]` existed.
fn resolved_jira_field(
    raw: &RawConfig,
    canonical: impl Fn(&RawJiraBackendConfig) -> Option<String>,
    flat: &Option<String>,
) -> Option<String> {
    raw.backend
        .as_ref()
        .and_then(|backend| backend.jira.as_ref())
        .and_then(canonical)
        .or_else(|| flat.clone())
}

/// Merge a repo-local override on top of a global config exactly like
/// [`merge`], except a `[backend.github]` with no `repo` field set (in
/// either file) is defaulted from `repo_dir`'s git `origin` remote, if one
/// is given and a remote can be resolved. [`load`] is the only caller that
/// passes `Some`; [`merge`] itself always passes `None`, so its behavior
/// (and every existing test's) is unaffected.
fn merge_with_repo_dir(
    global: RawConfig,
    repo: Option<RawConfig>,
    repo_dir: Option<&Path>,
) -> Result<Config, ConfigError> {
    let repo = repo.unwrap_or_default();

    let backend = merge_backend(global.backend.clone(), repo.backend.clone())?;
    let (agent, agent_fallbacks) = merge_agent(global.agent.clone(), repo.agent.clone())?;

    let jira_base_url = resolved_jira_field(
        &repo,
        |jira| jira.jira_base_url.clone(),
        &repo.jira_base_url,
    )
    .or_else(|| {
        resolved_jira_field(
            &global,
            |jira| jira.jira_base_url.clone(),
            &global.jira_base_url,
        )
    });
    let jira_email = resolved_jira_field(&repo, |jira| jira.jira_email.clone(), &repo.jira_email)
        .or_else(|| {
            resolved_jira_field(&global, |jira| jira.jira_email.clone(), &global.jira_email)
        });
    let default_project_key = resolved_jira_field(
        &repo,
        |jira| jira.default_project_key.clone(),
        &repo.default_project_key,
    )
    .or_else(|| {
        resolved_jira_field(
            &global,
            |jira| jira.default_project_key.clone(),
            &global.default_project_key,
        )
    });
    let epic_issue_type = resolved_jira_field(
        &repo,
        |jira| jira.epic_issue_type.clone(),
        &repo.epic_issue_type,
    )
    .or_else(|| {
        resolved_jira_field(
            &global,
            |jira| jira.epic_issue_type.clone(),
            &global.epic_issue_type,
        )
    });
    let default_assignee_account_id = repo
        .default_assignee_account_id
        .clone()
        .or(global.default_assignee_account_id.clone());
    let status_on_pr = repo.status_on_pr.clone().or(global.status_on_pr.clone());
    let status_on_create = repo
        .status_on_create
        .clone()
        .or(global.status_on_create.clone());
    let status_on_merge = repo
        .status_on_merge
        .clone()
        .or(global.status_on_merge.clone());
    let status_on_run_start = repo
        .status_on_run_start
        .clone()
        .or(global.status_on_run_start.clone());
    let run_db_path = repo.run_db_path.clone().or(global.run_db_path.clone());
    let review_bots = repo
        .review_bots
        .clone()
        .or(global.review_bots.clone())
        .unwrap_or_else(|| vec!["cursor[bot]".to_string()]);
    let board_column_order = repo
        .board_column_order
        .clone()
        .or(global.board_column_order.clone())
        .unwrap_or_default();
    let require_audit = repo
        .ready
        .as_ref()
        .and_then(|ready| ready.require_audit)
        .or(global.ready.as_ref().and_then(|ready| ready.require_audit))
        .unwrap_or(true);
    let inherit_epic_blockers = repo
        .ready
        .as_ref()
        .and_then(|ready| ready.inherit_epic_blockers)
        .or(global
            .ready
            .as_ref()
            .and_then(|ready| ready.inherit_epic_blockers))
        .unwrap_or(true);
    let work = merge_work(global.work.clone(), repo.work.clone(), repo_dir)?;
    let usage = merge_usage(global.agent.as_ref(), repo.agent.as_ref())?;
    let models = merge_models(global.agent.as_ref(), repo.agent.as_ref())?;
    let dispatch = DispatchConfig {
        allow_paid_fallback: repo
            .dispatch
            .as_ref()
            .and_then(|d| d.allow_paid_fallback)
            .or(global.dispatch.as_ref().and_then(|d| d.allow_paid_fallback))
            .unwrap_or(false),
        auto_merge: match repo
            .dispatch
            .as_ref()
            .and_then(|d| d.auto_merge.clone())
            .or(global.dispatch.as_ref().and_then(|d| d.auto_merge.clone()))
        {
            Some(value) => {
                AutoMerge::parse(&value).ok_or(ConfigError::InvalidAutoMerge { value })?
            }
            None => AutoMerge::Off,
        },
        fix_failing_ci: repo
            .dispatch
            .as_ref()
            .and_then(|d| d.fix_failing_ci)
            .or(global.dispatch.as_ref().and_then(|d| d.fix_failing_ci))
            .unwrap_or(false),
        max_fix_rounds: repo
            .dispatch
            .as_ref()
            .and_then(|d| d.max_fix_rounds)
            .or(global.dispatch.as_ref().and_then(|d| d.max_fix_rounds))
            .unwrap_or(DEFAULT_MAX_FIX_ROUNDS),
        max_lanes: repo
            .dispatch
            .as_ref()
            .and_then(|d| d.max_lanes)
            .or(global.dispatch.as_ref().and_then(|d| d.max_lanes))
            .unwrap_or(DEFAULT_DISPATCH_MAX_LANES),
        max_launches_per_day: repo
            .dispatch
            .as_ref()
            .and_then(|d| d.max_launches_per_day)
            .or(global
                .dispatch
                .as_ref()
                .and_then(|d| d.max_launches_per_day))
            .unwrap_or(DEFAULT_DISPATCH_MAX_LAUNCHES_PER_DAY),
        stall_notify_mins: repo
            .dispatch
            .as_ref()
            .and_then(|d| d.stall_notify_mins)
            .or(global.dispatch.as_ref().and_then(|d| d.stall_notify_mins))
            .unwrap_or(DEFAULT_DISPATCH_STALL_NOTIFY_MINS),
        tick_secs: repo
            .dispatch
            .as_ref()
            .and_then(|d| d.tick_secs)
            .or(global.dispatch.as_ref().and_then(|d| d.tick_secs))
            .unwrap_or(DEFAULT_DISPATCH_TICK_SECS)
            .max(MIN_DISPATCH_TICK_SECS),
    };
    let review = ReviewConfig {
        resolve_imported: repo
            .review
            .as_ref()
            .and_then(|r| r.resolve_imported)
            .or(global.review.as_ref().and_then(|r| r.resolve_imported))
            .unwrap_or(false),
    };

    let expected_path = default_global_config_path();

    // The one match on provider kind: each arm validates and assembles the
    // fields that adapter needs. Adding a new adapter means adding a
    // variant to `BackendKind` and a new arm here (and nowhere else in this
    // module, or in the rest of tskmstr) — see `BackendKind`'s doc comment.
    match backend {
        BackendKind::Jira => Ok(Config {
            backend,
            jira_base_url: require_field(jira_base_url, "jira_base_url", &expected_path)?,
            jira_email: require_field(jira_email, "jira_email", &expected_path)?,
            default_project_key: require_field(
                default_project_key,
                "default_project_key",
                &expected_path,
            )?,
            epic_issue_type: epic_issue_type.unwrap_or_else(|| DEFAULT_EPIC_ISSUE_TYPE.to_string()),
            github_repo: None,
            default_assignee_account_id,
            status_on_pr,
            status_on_create,
            status_on_merge,
            status_on_run_start,
            run_db_path,
            review_bots,
            board_column_order,
            work,
            agent,
            agent_fallbacks,
            require_audit,
            inherit_epic_blockers,
            usage,
            models,
            dispatch,
            review,
        }),
        BackendKind::Github => {
            let configured_repo = repo
                .backend
                .as_ref()
                .and_then(|b| b.github.as_ref())
                .and_then(|g| g.repo.clone())
                .or_else(|| {
                    global
                        .backend
                        .as_ref()
                        .and_then(|b| b.github.as_ref())
                        .and_then(|g| g.repo.clone())
                })
                .or_else(|| repo_dir.and_then(detect_origin_repo));

            Ok(Config {
                backend,
                jira_base_url: String::new(),
                jira_email: String::new(),
                default_project_key: String::new(),
                epic_issue_type: String::new(),
                github_repo: Some(require_field(
                    configured_repo,
                    "backend.github.repo",
                    &expected_path,
                )?),
                default_assignee_account_id,
                status_on_pr,
                status_on_create,
                status_on_merge,
                status_on_run_start,
                run_db_path,
                review_bots,
                board_column_order,
                work,
                agent,
                agent_fallbacks,
                require_audit,
                inherit_epic_blockers,
                usage,
                models,
                dispatch,
                review,
            })
        }
    }
}

/// Merges `[agent.<runner>]` usage settings key by key, repo over global,
/// then validates them (GitHub issue #114).
fn merge_usage(
    global: Option<&RawAgentConfig>,
    repo: Option<&RawAgentConfig>,
) -> Result<UsageConfig, ConfigError> {
    let pick = |kind: AgentKind, raw: Option<&RawAgentConfig>| {
        raw.and_then(|agent| match kind {
            AgentKind::Claude => agent.claude.clone(),
            AgentKind::Opencode => agent.opencode.clone(),
        })
        .unwrap_or_default()
    };
    let ceiling = |field: &'static str, value: Option<f64>, default: UsageCeiling| match value {
        Some(value) if value.is_finite() && value > 0.0 => Ok(UsageCeiling(value)),
        Some(value) => Err(ConfigError::InvalidUsageCeiling {
            field,
            value: value.to_string(),
        }),
        None => Ok(default),
    };
    let merge_one = |kind: AgentKind| -> Result<RunnerUsageConfig, ConfigError> {
        let global = pick(kind, global);
        let repo = pick(kind, repo);
        let defaults = RunnerUsageConfig::defaults_for(kind);
        let billing = match repo.billing.or(global.billing) {
            Some(value) => Billing::parse(&value).ok_or(ConfigError::InvalidBilling { value })?,
            None => defaults.billing,
        };
        let window_hours = repo
            .token_budget_window_hours
            .or(global.token_budget_window_hours)
            .unwrap_or(DEFAULT_TOKEN_BUDGET_WINDOW_HOURS);
        Ok(RunnerUsageConfig {
            five_hour_ceiling: ceiling(
                "five_hour_ceiling",
                repo.five_hour_ceiling.or(global.five_hour_ceiling),
                defaults.five_hour_ceiling,
            )?,
            seven_day_ceiling: ceiling(
                "seven_day_ceiling",
                repo.seven_day_ceiling.or(global.seven_day_ceiling),
                defaults.seven_day_ceiling,
            )?,
            snapshot_max_age_secs: repo
                .snapshot_max_age_secs
                .or(global.snapshot_max_age_secs)
                .unwrap_or(defaults.snapshot_max_age_secs),
            billing,
            token_budget: repo
                .token_budget
                .or(global.token_budget)
                .map(|tokens| TokenBudget {
                    tokens,
                    window_secs: (window_hours * 3600) as i64,
                }),
        })
    };
    Ok(UsageConfig {
        claude: merge_one(AgentKind::Claude)?,
        opencode: merge_one(AgentKind::Opencode)?,
    })
}

/// Merges `[agent.<runner>]` model keys key by key, repo over global
/// (GitHub issue #143).
fn merge_models(
    global: Option<&RawAgentConfig>,
    repo: Option<&RawAgentConfig>,
) -> Result<ModelsConfig, ConfigError> {
    let pick = |kind: AgentKind, raw: Option<&RawAgentConfig>| {
        raw.and_then(|agent| match kind {
            AgentKind::Claude => agent.claude.clone(),
            AgentKind::Opencode => agent.opencode.clone(),
        })
        .unwrap_or_default()
    };
    let merge_one = |kind: AgentKind| -> Result<RunnerModels, ConfigError> {
        let global = pick(kind, global);
        let repo = pick(kind, repo);
        let usage_probe_model = repo.usage_probe_model.or(global.usage_probe_model);
        if usage_probe_model.is_some() && kind.builtin_models().usage_probe_model.is_none() {
            return Err(ConfigError::UsageProbeModelUnsupported {
                runner: kind.as_str(),
            });
        }
        let mode = match repo.mode.or(global.mode) {
            None => RunnerMode::Process,
            Some(value) => {
                RunnerMode::parse(&value).ok_or(ConfigError::InvalidRunnerMode { value })?
            }
        };
        if mode == RunnerMode::Server && !kind.has_server_mode() {
            return Err(ConfigError::ServerModeUnsupported {
                runner: kind.as_str(),
            });
        }
        Ok(RunnerModels {
            default_model: repo.default_model.or(global.default_model),
            usage_probe_model,
            mode,
        })
    };
    Ok(ModelsConfig {
        claude: merge_one(AgentKind::Claude)?,
        opencode: merge_one(AgentKind::Opencode)?,
    })
}

/// Merge a repo-local `[backend]` section on top of a global one, field by
/// field, then parse the resulting `provider` string (if any) into a
/// [`BackendKind`].
///
/// Absence in both global and repo config defaults to [`BackendKind::Jira`],
/// so an existing config with no `[backend]` table at all keeps working
/// unchanged. Does not check whether the resulting provider has an adapter
/// implemented yet — that's [`merge`]'s job, since it's the one place that
/// dispatches on provider kind.
fn merge_backend(
    global: Option<RawBackendConfig>,
    repo: Option<RawBackendConfig>,
) -> Result<BackendKind, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    match repo.provider.or(global.provider) {
        Some(value) => BackendKind::parse(&value).ok_or(ConfigError::InvalidProvider { value }),
        None => Ok(BackendKind::default()),
    }
}

/// Formats [`AgentKind::names`] as a quoted, comma-separated list (e.g.
/// `"claude", "opencode"`) for error messages that need to list every
/// accepted runner name.
fn agent_runner_names_list() -> String {
    AgentKind::names()
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Merge a repo-local `[agent]` section on top of a global one by
/// **whole-table replacement** (like lane maps in [`merge_work`], not like
/// [`merge_backend`]'s per-key merge), then validate and resolve the result
/// into a preferred agent plus its fallback order.
///
/// Whole-table replacement because the routing keys form one mode
/// declaration: merging them per key would let a global `runner` leak into
/// a repo that only set `strategy`/`order` and trip the runner-vs-order
/// conflict rule across layers — punishing exactly the common setup of a
/// global single-runner default with one repo opted into priority routing.
/// A repo `[agent]` table that sets any key is the sole source; a repo with
/// no `[agent]` table inherits the global one untouched.
///
/// `default` / `available` (GitHub issue #192) take precedence and must not
/// share a table with the legacy keys
/// ([`ConfigError::LegacyAgentKeysMixed`]); see
/// [`resolve_default_available`]. Otherwise the legacy keys apply.
/// Absence of `strategy` and `order` in both global and repo config is
/// single-runner mode: `runner` behaves exactly as before issue #54, and
/// resolves to [`AgentKind::Claude`] when unset too, so an existing config
/// with no `[agent]` table at all keeps working unchanged. `strategy =
/// "priority"` switches to priority mode, requiring a non-empty `order` and
/// forbidding `runner` (the two modes are mutually exclusive — see
/// [`ConfigError::RunnerConflictsWithOrder`]). `order` present without
/// `strategy = "priority"` is rejected outright
/// ([`ConfigError::OrderRequiresPriorityStrategy`]) rather than silently
/// ignored. See `docs/plans/gh-54-priority-routing.md`'s "Config" section.
fn merge_agent(
    global: Option<RawAgentConfig>,
    repo: Option<RawAgentConfig>,
) -> Result<(AgentKind, Vec<AgentKind>), ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let repo_declares_mode = repo.runner.is_some()
        || repo.strategy.is_some()
        || repo.order.is_some()
        || repo.default.is_some()
        || repo.available.is_some();
    let RawAgentConfig {
        default,
        available,
        runner,
        strategy,
        order,
        ..
    } = if repo_declares_mode { repo } else { global };

    if default.is_some() || available.is_some() {
        if runner.is_some() || strategy.is_some() || order.is_some() {
            return Err(ConfigError::LegacyAgentKeysMixed);
        }
        return resolve_default_available(default, available);
    }

    match strategy {
        None => {
            if order.is_some() {
                return Err(ConfigError::OrderRequiresPriorityStrategy);
            }
            let agent = match runner {
                Some(value) => {
                    AgentKind::parse(&value).ok_or(ConfigError::InvalidRunner { value })?
                }
                None => AgentKind::default(),
            };
            Ok((agent, Vec::new()))
        }
        Some(value) if value == "priority" => {
            if runner.is_some() {
                return Err(ConfigError::RunnerConflictsWithOrder);
            }
            let order = order.ok_or(ConfigError::PriorityRequiresOrder)?;
            if order.is_empty() {
                return Err(ConfigError::PriorityRequiresOrder);
            }
            let mut seen = std::collections::HashSet::new();
            let mut parsed = Vec::with_capacity(order.len());
            for value in order {
                let kind =
                    AgentKind::parse(&value).ok_or_else(|| ConfigError::InvalidOrderEntry {
                        value: value.clone(),
                    })?;
                if !seen.insert(value.clone()) {
                    return Err(ConfigError::DuplicateOrderEntry { value });
                }
                parsed.push(kind);
            }
            let agent = parsed[0];
            let fallbacks = parsed[1..].to_vec();
            Ok((agent, fallbacks))
        }
        Some(value) => Err(ConfigError::InvalidStrategy { value }),
    }
}

/// Resolves `[agent] default` / `available` (GitHub issue #192) into the
/// preferred runner and its fallbacks: `default` first, then the rest of
/// `available` in order. At least one of the two is `Some`.
fn resolve_default_available(
    default: Option<String>,
    available: Option<Vec<String>>,
) -> Result<(AgentKind, Vec<AgentKind>), ConfigError> {
    let default = match default {
        Some(value) => Some(AgentKind::parse(&value).ok_or(ConfigError::InvalidRunner { value })?),
        None => None,
    };
    let Some(available) = available else {
        return Ok((default.unwrap_or_default(), Vec::new()));
    };
    if available.is_empty() {
        return Err(ConfigError::AvailableEmpty);
    }
    let mut parsed: Vec<AgentKind> = Vec::with_capacity(available.len());
    for value in available {
        let kind = AgentKind::parse(&value).ok_or_else(|| ConfigError::InvalidAvailableEntry {
            value: value.clone(),
        })?;
        if parsed.contains(&kind) {
            return Err(ConfigError::DuplicateAvailableEntry { value });
        }
        parsed.push(kind);
    }
    let preferred = default.unwrap_or(parsed[0]);
    if !parsed.contains(&preferred) {
        return Err(ConfigError::DefaultNotAvailable {
            value: preferred.as_str().to_string(),
        });
    }
    let fallbacks = parsed
        .into_iter()
        .filter(|kind| *kind != preferred)
        .collect();
    Ok((preferred, fallbacks))
}

/// Merge a repo-local `[work]` section on top of a global one, field by
/// field, then validate that every resulting lane has a `repo`.
///
/// Lane maps merge by whole-lane replacement: a lane name present in `repo`
/// entirely replaces the global lane of the same name (see
/// [`RawWorkConfig::lanes`] for rationale), rather than being merged field by
/// field the way the top-level `[work]` scalars are.
///
/// `repo_dir`, when given, is the directory of the repo-local `.tskmstr.toml`
/// that `repo` was parsed from (see [`merge_with_repo_dir`]'s own doc
/// comment) — the "defining directory" a lane's `repo` (or
/// `[work.audit].dir`) resolves a relative path against, when that specific
/// value actually came from `repo` rather than falling back to `global` (see
/// [`resolve_repo_path`]). A value that falls back to the global config, and
/// is relative, is a [`ConfigError::RelativePathRequiresRepoConfig`]
/// regardless of `repo_dir` — the global config has no repo directory of its
/// own, no matter what directory happened to be passed in for other
/// purposes (e.g. `[backend.github].repo`'s origin-remote default).
fn merge_work(
    global: Option<RawWorkConfig>,
    repo: Option<RawWorkConfig>,
    repo_dir: Option<&Path>,
) -> Result<WorkConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let memory = merge_memory(&global, &repo)?;
    let copy_dirs = repo.copy_dirs.or(global.copy_dirs).unwrap_or_default();
    if let Some(bad) = copy_dirs
        .iter()
        .find(|dir| !crate::work::copy_dirs::is_contained_relative_path(dir))
    {
        return Err(ConfigError::InvalidCopyDir { value: bad.clone() });
    }
    let mut agent_env = global.agent_env.unwrap_or_default();
    agent_env.extend(repo.agent_env.unwrap_or_default());
    for (key, value) in &agent_env {
        crate::work::agent_env::validate(key, value).map_err(|reason| {
            ConfigError::InvalidAgentEnv {
                key: key.clone(),
                reason,
            }
        })?;
    }
    let mut worktree_env_vars = global.worktree_env.unwrap_or_default();
    worktree_env_vars.extend(repo.worktree_env.unwrap_or_default());
    for (key, template) in &worktree_env_vars {
        crate::work::worktree_env::validate(key, template).map_err(|reason| {
            ConfigError::InvalidWorktreeEnv {
                key: key.clone(),
                reason,
            }
        })?;
    }
    let worktree_env_file = repo
        .worktree_env_file
        .or(global.worktree_env_file)
        .unwrap_or_else(|| crate::work::worktree_env::DEFAULT_FILE.to_string());
    if !crate::work::copy_dirs::is_contained_relative_path(&worktree_env_file) {
        return Err(ConfigError::InvalidWorktreeEnvFile {
            value: worktree_env_file,
        });
    }
    let worktree_env = crate::work::worktree_env::WorktreeEnv {
        file: worktree_env_file,
        vars: worktree_env_vars,
    };
    let worktree_root = repo.worktree_root.or(global.worktree_root);
    let default_model = repo.default_model.or(global.default_model);
    let default_max_turns = repo.default_max_turns.or(global.default_max_turns);
    let build_slots = repo.build_slots.or(global.build_slots);
    let default_permission_mode = repo
        .default_permission_mode
        .or(global.default_permission_mode);
    let tmux_windows = repo
        .tmux_windows
        .or(global.tmux_windows)
        .unwrap_or_default();
    let tmux_primary_window = repo.tmux_primary_window.or(global.tmux_primary_window);
    let idle_hibernate_mins = repo
        .idle_hibernate_mins
        .or(global.idle_hibernate_mins)
        .unwrap_or(DEFAULT_IDLE_HIBERNATE_MINS);
    let wake_on_chat_mail = repo
        .wake_on_chat_mail
        .or(global.wake_on_chat_mail)
        .unwrap_or(true);
    let audit = merge_audit(global.audit, repo.audit.clone(), repo_dir)?;
    let create = merge_create(global.create, repo.create.clone(), repo_dir)?;
    let merge = merge_merge_section(global.merge, repo.merge.clone(), repo_dir)?;
    let retro = merge_retro(global.retro, repo.retro.clone())?;
    let walkthrough = merge_walkthrough(global.walkthrough, repo.walkthrough.clone(), repo_dir)?;
    let coordinator = merge_coordinator(global.coordinator, repo.coordinator.clone(), repo_dir)?;
    let manual = merge_manual(global.manual, repo.manual.clone(), repo_dir)?;
    let mut review_watch = merge_review_watch(global.review_watch, repo.review_watch, repo_dir)?;
    let auto_review = merge_auto_review(global.auto_review, repo.auto_review, repo_dir)?;
    // Fallbacks applied here, not inside merge_review_watch: [work.audit] and
    // [work.review_watch] are otherwise merged independently, field by
    // field, within their own section; only `dir` and `model` reach across
    // sections, and only once both are fully merged.
    if review_watch.dir.is_none() {
        review_watch.dir = audit.dir.clone();
    }
    if review_watch.model.is_none() {
        review_watch.model = audit.model.clone();
    }

    // Captured before `repo.lanes` is consumed below: which lane names this
    // *specific* `repo` config defined, so a lane replaced wholesale from
    // `repo` resolves its relative `repo` path against `repo_dir`, while a
    // lane inherited unchanged from `global` (not present in `repo.lanes`)
    // has no defining repo directory at all — see [`resolve_repo_path`].
    let repo_lane_names: std::collections::BTreeSet<String> = repo.lanes.keys().cloned().collect();

    let mut raw_lanes = global.lanes;
    for (name, lane) in repo.lanes {
        raw_lanes.insert(name, lane);
    }

    let lanes = raw_lanes
        .into_iter()
        .map(|(name, raw)| {
            let repo_path = raw.repo.ok_or_else(|| ConfigError::MissingLaneField {
                lane: name.clone(),
                field: "repo",
            })?;
            let defining_dir = if repo_lane_names.contains(&name) {
                repo_dir
            } else {
                None
            };
            let repo_path =
                resolve_repo_path(&repo_path, defining_dir, format!("work.lanes.{name}.repo"))?;
            Ok((
                name,
                LaneConfig {
                    repo: repo_path,
                    prompt_file: raw.prompt_file,
                    base_branch: raw.base_branch,
                    model: raw.model,
                    max_turns: raw.max_turns,
                    permission_mode: raw.permission_mode,
                    subagent: raw.subagent,
                },
            ))
        })
        .collect::<Result<BTreeMap<String, LaneConfig>, ConfigError>>()?;

    Ok(WorkConfig {
        worktree_root,
        default_model,
        default_max_turns,
        default_permission_mode,
        build_slots,
        tmux_windows,
        tmux_primary_window,
        idle_hibernate_mins,
        wake_on_chat_mail,
        lanes,
        audit,
        create,
        merge,
        retro,
        walkthrough,
        coordinator,
        review_watch,
        auto_review,
        manual,
        memory,
        copy_dirs,
        agent_env,
        worktree_env,
    })
}

/// Merge a repo-local `[work.manual]` section on top of a global one.
/// `dir` merges field by field with relative-path resolution, exactly like
/// [`merge_audit`]'s `dir`; `windows` is replaced as a whole list (like
/// [`RawWorkConfig::tmux_windows`] and lanes) because element-wise merging
/// of an ordered layout has no sensible semantics.
fn merge_manual(
    global: Option<RawManualConfig>,
    repo: Option<RawManualConfig>,
    repo_dir: Option<&Path>,
) -> Result<ManualConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let (dir, defining_dir) = match repo.dir {
        Some(dir) => (Some(dir), repo_dir),
        None => (global.dir, None),
    };
    let dir = match dir {
        Some(dir) => Some(resolve_repo_path(&dir, defining_dir, "work.manual.dir")?),
        None => None,
    };

    let windows = repo
        .windows
        .or(global.windows)
        .unwrap_or_default()
        .into_iter()
        .map(|raw| ManualWindow {
            name: raw.name,
            command: raw.command,
        })
        .collect();

    Ok(ManualConfig { dir, windows })
}

/// Merge a repo-local `[work.audit]` section on top of a global one, field by
/// field — the same scalar-merge rule as [`RawWorkConfig`]'s top-level
/// fields (`default_model`, `tmux_primary_window`, etc.), not the lane map's
/// whole-section replacement: `[work.audit]` is a single section, not a
/// keyed collection, so there's no "which entry" ambiguity for whole-section
/// replacement to resolve.
///
/// `repo_dir` is the defining directory `dir` (and `prompt_file`) resolves a
/// relative path against, but only when the value itself actually came from
/// `repo` (not a fallback to `global`) — see [`merge_work`]'s doc comment and
/// [`resolve_repo_path`]. When the merged section ends up with both `prompt`
/// and `prompt_file` set, returns [`ConfigError::PromptSourceConflict`] — no
/// silent precedence between the two.
fn merge_audit(
    global: Option<RawAuditConfig>,
    repo: Option<RawAuditConfig>,
    repo_dir: Option<&Path>,
) -> Result<AuditConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let (dir, defining_dir) = match repo.dir {
        Some(dir) => (Some(dir), repo_dir),
        None => (global.dir, None),
    };
    let dir = match dir {
        Some(dir) => Some(resolve_repo_path(&dir, defining_dir, "work.audit.dir")?),
        None => None,
    };

    let (prompt_file, prompt_file_dir) = match repo.prompt_file {
        Some(value) => (Some(value), repo_dir),
        None => (global.prompt_file, None),
    };
    let prompt_file = match prompt_file {
        Some(value) => Some(resolve_repo_path(
            &value,
            prompt_file_dir,
            "work.audit.prompt_file",
        )?),
        None => None,
    };

    let prompt = repo.prompt.or(global.prompt);
    if prompt.is_some() && prompt_file.is_some() {
        return Err(ConfigError::PromptSourceConflict {
            section: "work.audit",
        });
    }

    Ok(AuditConfig {
        dir,
        prompt,
        prompt_file,
        model: repo.model.or(global.model),
    })
}

/// Merge a repo-local `[work.create]` section on top of a global one, field
/// by field, exactly like [`merge_audit`] — same "single section, no
/// whole-vs-field ambiguity" rationale, the same `repo_dir` relative-path
/// resolution rule for `dir` and `prompt_file`, and the same
/// [`ConfigError::PromptSourceConflict`] check when both `prompt` and
/// `prompt_file` end up set.
fn merge_create(
    global: Option<RawCreateConfig>,
    repo: Option<RawCreateConfig>,
    repo_dir: Option<&Path>,
) -> Result<CreateConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let (dir, defining_dir) = match repo.dir {
        Some(dir) => (Some(dir), repo_dir),
        None => (global.dir, None),
    };
    let dir = match dir {
        Some(dir) => Some(resolve_repo_path(&dir, defining_dir, "work.create.dir")?),
        None => None,
    };

    let (prompt_file, prompt_file_dir) = match repo.prompt_file {
        Some(value) => (Some(value), repo_dir),
        None => (global.prompt_file, None),
    };
    let prompt_file = match prompt_file {
        Some(value) => Some(resolve_repo_path(
            &value,
            prompt_file_dir,
            "work.create.prompt_file",
        )?),
        None => None,
    };

    let prompt = repo.prompt.or(global.prompt);
    if prompt.is_some() && prompt_file.is_some() {
        return Err(ConfigError::PromptSourceConflict {
            section: "work.create",
        });
    }

    Ok(CreateConfig {
        dir,
        prompt,
        prompt_file,
        model: repo.model.or(global.model),
    })
}

/// Merge a repo-local `[work.merge]` section on top of a global one, field
/// by field, exactly like [`merge_create`] minus `dir` (there is no
/// launch-directory concept for `tm merge`'s conflict-resolution session —
/// it runs in the lane's existing worktree) — same "single section, no
/// whole-vs-field ambiguity" rationale, the same `repo_dir` relative-path
/// resolution rule for `prompt_file`, and the same
/// [`ConfigError::PromptSourceConflict`] check when both `prompt` and
/// `prompt_file` end up set.
fn merge_merge_section(
    global: Option<RawMergeConfig>,
    repo: Option<RawMergeConfig>,
    repo_dir: Option<&Path>,
) -> Result<MergeConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let (prompt_file, prompt_file_dir) = match repo.prompt_file {
        Some(value) => (Some(value), repo_dir),
        None => (global.prompt_file, None),
    };
    let prompt_file = match prompt_file {
        Some(value) => Some(resolve_repo_path(
            &value,
            prompt_file_dir,
            "work.merge.prompt_file",
        )?),
        None => None,
    };

    let prompt = repo.prompt.or(global.prompt);
    if prompt.is_some() && prompt_file.is_some() {
        return Err(ConfigError::PromptSourceConflict {
            section: "work.merge",
        });
    }

    Ok(MergeConfig {
        prompt,
        prompt_file,
        model: repo.model.or(global.model),
        batch_conflict_prompt: repo.batch_conflict_prompt.or(global.batch_conflict_prompt),
        consolidate_memories: repo
            .consolidate_memories
            .or(global.consolidate_memories)
            .unwrap_or(true),
        strategy: match repo.strategy.or(global.strategy) {
            Some(value) => {
                MergeStrategy::parse(&value).ok_or(ConfigError::InvalidMergeStrategy { value })?
            }
            None => MergeStrategy::default(),
        },
        wait_for_checks: repo
            .wait_for_checks
            .or(global.wait_for_checks)
            .unwrap_or(true),
        checks_timeout_secs: repo
            .checks_timeout_secs
            .or(global.checks_timeout_secs)
            .unwrap_or(DEFAULT_CHECKS_TIMEOUT_SECS),
        verify_command: repo.verify_command.or(global.verify_command),
    })
}

/// Merge a repo-local `[work.retro]` section on top of a global one, field
/// by field. An unrecognized `defect_session` is a
/// [`ConfigError::InvalidDefectSession`], like `on_bots_done` in
/// [`merge_review_watch`].
fn merge_retro(
    global: Option<RawRetroConfig>,
    repo: Option<RawRetroConfig>,
) -> Result<RetroConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let defect_session = match repo.defect_session.or(global.defect_session) {
        Some(value) => {
            DefectSession::parse(&value).ok_or(ConfigError::InvalidDefectSession { value })?
        }
        None => DefectSession::default(),
    };

    Ok(RetroConfig {
        defect_session,
        model: repo.model.or(global.model),
    })
}

/// Merge a repo-local `[work.walkthrough]` section on top of a global one,
/// field by field, exactly like [`merge_merge_section`] (GitHub issue #210):
/// the same `repo_dir` relative-path resolution rule for `prompt_file`, and
/// the same [`ConfigError::PromptSourceConflict`] check when both `prompt`
/// and `prompt_file` end up set.
fn merge_walkthrough(
    global: Option<RawWalkthroughConfig>,
    repo: Option<RawWalkthroughConfig>,
    repo_dir: Option<&Path>,
) -> Result<WalkthroughConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let (prompt_file, prompt_file_dir) = match repo.prompt_file {
        Some(value) => (Some(value), repo_dir),
        None => (global.prompt_file, None),
    };
    let prompt_file = match prompt_file {
        Some(value) => Some(resolve_repo_path(
            &value,
            prompt_file_dir,
            "work.walkthrough.prompt_file",
        )?),
        None => None,
    };

    let prompt = repo.prompt.or(global.prompt);
    if prompt.is_some() && prompt_file.is_some() {
        return Err(ConfigError::PromptSourceConflict {
            section: "work.walkthrough",
        });
    }

    Ok(WalkthroughConfig {
        prompt,
        prompt_file,
        model: repo.model.or(global.model),
    })
}

/// Merge a repo-local `[work.coordinator]` section on top of a global one,
/// field by field, exactly like [`merge_walkthrough`] (GitHub issue #209).
fn merge_coordinator(
    global: Option<RawCoordinatorConfig>,
    repo: Option<RawCoordinatorConfig>,
    repo_dir: Option<&Path>,
) -> Result<CoordinatorConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let (prompt_file, prompt_file_dir) = match repo.prompt_file {
        Some(value) => (Some(value), repo_dir),
        None => (global.prompt_file, None),
    };
    let prompt_file = match prompt_file {
        Some(value) => Some(resolve_repo_path(
            &value,
            prompt_file_dir,
            "work.coordinator.prompt_file",
        )?),
        None => None,
    };

    let prompt = repo.prompt.or(global.prompt);
    if prompt.is_some() && prompt_file.is_some() {
        return Err(ConfigError::PromptSourceConflict {
            section: "work.coordinator",
        });
    }

    Ok(CoordinatorConfig {
        prompt,
        prompt_file,
        model: repo.model.or(global.model),
    })
}

/// Merge a repo-local `[work.review_watch]` section on top of a global one,
/// field by field, exactly like [`merge_audit`] — same "single section, no
/// whole-vs-field ambiguity" rationale, and the same `repo_dir`
/// relative-path resolution rule and [`ConfigError::PromptSourceConflict`]
/// check for `prompt`/`prompt_file`. Unlike `merge_audit`, this can also
/// fail on an unrecognized `on_bots_done` value, which is a [`ConfigError`],
/// not a silent default, matching other enum-shaped config values'
/// validation posture.
///
/// Does not apply the `dir`/`model`-fall-back-to-`[work.audit]` rules (nor
/// any such fallback for `prompt_file`); see [`ReviewWatchConfig::dir`],
/// [`ReviewWatchConfig::model`], and [`merge_work`], which applies them once
/// after both subsections are merged.
fn merge_review_watch(
    global: Option<RawReviewWatchConfig>,
    repo: Option<RawReviewWatchConfig>,
    repo_dir: Option<&Path>,
) -> Result<ReviewWatchConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();

    let on_bots_done = match repo.on_bots_done.or(global.on_bots_done) {
        Some(value) => OnBotsDone::parse(&value).ok_or_else(|| ConfigError::InvalidOnBotsDone {
            value: value.clone(),
        })?,
        None => OnBotsDone::default(),
    };

    let (prompt_file, prompt_file_dir) = match repo.prompt_file {
        Some(value) => (Some(value), repo_dir),
        None => (global.prompt_file, None),
    };
    let prompt_file = match prompt_file {
        Some(value) => Some(resolve_repo_path(
            &value,
            prompt_file_dir,
            "work.review_watch.prompt_file",
        )?),
        None => None,
    };

    let prompt = repo.prompt.or(global.prompt);
    if prompt.is_some() && prompt_file.is_some() {
        return Err(ConfigError::PromptSourceConflict {
            section: "work.review_watch",
        });
    }

    Ok(ReviewWatchConfig {
        dir: repo.dir.or(global.dir),
        prompt,
        prompt_file,
        model: repo.model.or(global.model),
        poll_secs: repo
            .poll_secs
            .or(global.poll_secs)
            .unwrap_or(ReviewWatchConfig::default().poll_secs),
        max_wait_mins: repo
            .max_wait_mins
            .or(global.max_wait_mins)
            .unwrap_or(ReviewWatchConfig::default().max_wait_mins),
        on_bots_done,
        auto_arm: repo.auto_arm.or(global.auto_arm).unwrap_or(false),
    })
}

/// Merge a repo-local `[work.auto_review]` section on top of a global one,
/// field by field, with the same `prompt`/`prompt_file` rules as
/// [`merge_review_watch`].
fn merge_auto_review(
    global: Option<RawAutoReviewConfig>,
    repo: Option<RawAutoReviewConfig>,
    repo_dir: Option<&Path>,
) -> Result<AutoReviewConfig, ConfigError> {
    let global = global.unwrap_or_default();
    let repo = repo.unwrap_or_default();
    let defaults = AutoReviewConfig::default();

    let fix_threshold = match repo.fix_threshold.or(global.fix_threshold) {
        Some(value) => Severity::parse(&value).ok_or_else(|| ConfigError::InvalidFixThreshold {
            value: value.clone(),
        })?,
        None => defaults.fix_threshold,
    };

    let (prompt_file, prompt_file_dir) = match repo.prompt_file {
        Some(value) => (Some(value), repo_dir),
        None => (global.prompt_file, None),
    };
    let prompt_file = prompt_file
        .map(|value| resolve_repo_path(&value, prompt_file_dir, "work.auto_review.prompt_file"))
        .transpose()?;

    let prompt = repo.prompt.or(global.prompt);
    if prompt.is_some() && prompt_file.is_some() {
        return Err(ConfigError::PromptSourceConflict {
            section: "work.auto_review",
        });
    }

    Ok(AutoReviewConfig {
        prompt,
        prompt_file,
        fix_threshold,
        max_review_rounds: repo
            .max_review_rounds
            .or(global.max_review_rounds)
            .unwrap_or(defaults.max_review_rounds),
        publish: repo.publish.or(global.publish).unwrap_or(defaults.publish),
        auto: repo.auto.or(global.auto).unwrap_or(defaults.auto),
        round_timeout_mins: repo
            .round_timeout_mins
            .or(global.round_timeout_mins)
            .unwrap_or(defaults.round_timeout_mins),
        first_round_skill: repo.first_round_skill.or(global.first_round_skill),
    })
}

/// Return `value`, or a [`ConfigError::MissingField`] naming `field` and the
/// expected global config path.
fn require_field(
    value: Option<String>,
    field: &'static str,
    expected_path: &Path,
) -> Result<String, ConfigError> {
    value.ok_or_else(|| ConfigError::MissingField {
        field,
        expected_path: expected_path.to_path_buf(),
    })
}

/// The conventional global config path, used only for error messages when a
/// caller didn't go through [`load`]/[`default_paths`].
fn default_global_config_path() -> PathBuf {
    dirs_home().join(".config/tskmstr/config.toml")
}

/// Best-effort home directory lookup for error-message purposes only.
fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"))
}

/// Best-effort default for `[backend.github].repo`: run `git config --get
/// remote.origin.url` in `dir` and parse an `"owner/name"` slug out of
/// whatever URL shape it returns. `None` on any failure (not a git repo, no
/// `origin` remote, `git` not on `PATH`, an unrecognized URL host/shape) --
/// this is a convenience default, not a required capability, so [`merge`]'s
/// own [`ConfigError::MissingField`] is the fallback the caller sees when it
/// doesn't pan out.
///
/// Deliberately does not shell out to `gh repo view` (which
/// [`crate::github::gh_cli::ShellGhCli`]'s private `resolve_repo` already
/// does, for the `pr_*` methods): that requires `gh` to be authenticated,
/// which config loading shouldn't depend on just to resolve a default.
pub(crate) fn detect_origin_repo(dir: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&output.stdout);
    parse_repo_slug_from_git_remote_url(url.trim())
}

/// Parse an `"owner/name"` slug out of a git remote URL, handling the two
/// shapes GitHub hands out: SSH (`git@github.com:owner/name.git`) and HTTPS
/// (`https://github.com/owner/name.git`, with or without the `.git` suffix).
/// `None` for anything else (a non-GitHub host, a malformed URL) rather than
/// guessing.
fn parse_repo_slug_from_git_remote_url(url: &str) -> Option<String> {
    let url = url.strip_suffix(".git").unwrap_or(url);
    if let Some(rest) = url.strip_prefix("git@github.com:") {
        return Some(rest.to_string());
    }
    for prefix in ["https://github.com/", "http://github.com/"] {
        if let Some(rest) = url.strip_prefix(prefix) {
            return Some(rest.to_string());
        }
    }
    None
}

/// Load and merge configuration from the given paths.
///
/// Reads and parses the global file (required to exist) and, if present, the
/// repo file, then merges them via [`merge`].
pub fn load(paths: &ConfigPaths) -> Result<Config, ConfigError> {
    let global = read_raw_config(&paths.global, |path, source| ConfigError::ReadGlobal {
        path: path.to_path_buf(),
        source,
    })?;

    let repo = match &paths.repo {
        Some(repo_path) => match std::fs::read_to_string(repo_path) {
            Ok(contents) => Some(parse_raw_config(repo_path, &contents)?),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => None,
            Err(source) => {
                return Err(ConfigError::ReadRepo {
                    path: repo_path.clone(),
                    source,
                });
            }
        },
        None => None,
    };

    // Prefer the repo-local config file's directory as the git checkout to
    // default `[backend.github].repo` from, since that's the repo whose
    // `.tskmstr.toml` is actually selecting the GitHub backend; fall back to
    // the process's cwd when there's no repo-local config at all (a global
    // config alone can still select `provider = "github"`).
    let repo_dir = paths
        .repo
        .as_ref()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok());

    merge_with_repo_dir(global, repo, repo_dir.as_deref()).map_err(|err| match err {
        ConfigError::MissingField { field, .. } => ConfigError::MissingField {
            field,
            expected_path: paths.global.clone(),
        },
        other => other,
    })
}

/// Read and parse a required config file, mapping IO errors via `on_read_err`.
fn read_raw_config(
    path: &Path,
    on_read_err: impl FnOnce(&Path, std::io::Error) -> ConfigError,
) -> Result<RawConfig, ConfigError> {
    let contents = std::fs::read_to_string(path).map_err(|source| on_read_err(path, source))?;
    parse_raw_config(path, &contents)
}

/// Parse TOML content into a [`RawConfig`], attaching `path` to any error.
fn parse_raw_config(path: &Path, contents: &str) -> Result<RawConfig, ConfigError> {
    toml::from_str(contents).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

/// Build the default [`ConfigPaths`] for a given home directory and optional
/// repository root.
///
/// The global path is `<home>/.config/tskmstr/config.toml`; the repo path,
/// when a repo root is given, is `<repo_root>/.tskmstr.toml`.
pub fn default_paths(home: &Path, repo_root: Option<&Path>) -> ConfigPaths {
    ConfigPaths {
        global: home.join(".config/tskmstr/config.toml"),
        repo: repo_root.map(|root| root.join(".tskmstr.toml")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn raw_full() -> RawConfig {
        RawConfig {
            jira_base_url: Some("https://global.atlassian.net".into()),
            jira_email: Some("global@example.com".into()),
            default_project_key: Some("GLOBAL".into()),
            epic_issue_type: None,
            default_assignee_account_id: Some("acct-global".into()),
            status_on_pr: Some("In Review".into()),
            status_on_create: Some("In Progress".into()),
            status_on_merge: Some("Done".into()),
            status_on_run_start: Some("In Progress".into()),
            run_db_path: Some("/global/runs.db".into()),
            review_bots: Some(vec!["cursor[bot]".into()]),
            board_column_order: Some(vec!["To Do".into(), "In Progress".into()]),
            ready: None,
            work: None,
            backend: None,
            agent: None,
            dispatch: None,
            review: None,
            schema_version: None,
        }
    }

    #[test]
    fn merge_global_only_produces_config() {
        let cfg = merge(raw_full(), None).expect("should merge");
        assert_eq!(cfg.jira_base_url, "https://global.atlassian.net");
        assert_eq!(cfg.jira_email, "global@example.com");
        assert_eq!(cfg.default_project_key, "GLOBAL");
        assert_eq!(cfg.default_assignee_account_id, Some("acct-global".into()));
    }

    #[test]
    fn merge_repo_overrides_global_field_by_field() {
        let repo = RawConfig {
            jira_base_url: None,
            jira_email: None,
            default_project_key: Some("REPO".into()),
            epic_issue_type: None,
            default_assignee_account_id: None,
            status_on_pr: None,
            status_on_create: None,
            status_on_merge: None,
            status_on_run_start: None,
            run_db_path: None,
            review_bots: None,
            board_column_order: None,
            ready: None,
            work: None,
            backend: None,
            agent: None,
            dispatch: None,
            review: None,
            schema_version: None,
        };
        let cfg = merge(raw_full(), Some(repo)).expect("should merge");
        // Overridden field wins.
        assert_eq!(cfg.default_project_key, "REPO");
        // Non-overridden fields fall back to global.
        assert_eq!(cfg.jira_base_url, "https://global.atlassian.net");
        assert_eq!(cfg.jira_email, "global@example.com");
        assert_eq!(cfg.default_assignee_account_id, Some("acct-global".into()));
        assert_eq!(cfg.status_on_pr, Some("In Review".into()));
        assert_eq!(cfg.status_on_create, Some("In Progress".into()));
        assert_eq!(cfg.status_on_merge, Some("Done".into()));
    }

    #[test]
    fn merge_require_audit_defaults_to_true() {
        let cfg = merge(raw_full(), None).expect("should merge");
        assert!(cfg.require_audit);
    }

    #[test]
    fn merge_inherit_epic_blockers_defaults_to_true() {
        let cfg = merge(raw_full(), None).expect("should merge");
        assert!(cfg.inherit_epic_blockers);
    }

    #[test]
    fn merge_repo_ready_inherit_epic_blockers_overrides_global() {
        let global = RawConfig {
            ready: Some(RawReadyConfig {
                inherit_epic_blockers: Some(true),
                ..RawReadyConfig::default()
            }),
            ..raw_full()
        };
        let repo: RawConfig =
            toml::from_str("[ready]\ninherit_epic_blockers = false\n").expect("toml");
        let cfg = merge(global, Some(repo)).expect("should merge");
        assert!(!cfg.inherit_epic_blockers);
        assert!(cfg.require_audit, "the other [ready] key keeps its default");
    }

    #[test]
    fn merge_repo_ready_require_audit_overrides_global() {
        let global = RawConfig {
            ready: Some(RawReadyConfig {
                require_audit: Some(true),
                ..RawReadyConfig::default()
            }),
            ..raw_full()
        };
        let repo: RawConfig = toml::from_str("[ready]\nrequire_audit = false\n").expect("toml");
        let cfg = merge(global, Some(repo)).expect("should merge");
        assert!(!cfg.require_audit);
    }

    #[test]
    fn merge_repo_overrides_status_on_merge() {
        let repo = RawConfig {
            status_on_merge: Some("Ready to Ship".into()),
            ..RawConfig::default()
        };
        let cfg = merge(raw_full(), Some(repo)).expect("should merge");
        assert_eq!(cfg.status_on_merge, Some("Ready to Ship".into()));
    }

    #[test]
    fn merge_status_on_merge_absent_from_both_is_none() {
        let global = RawConfig {
            status_on_merge: None,
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.status_on_merge, None);
    }

    #[test]
    fn merge_repo_overrides_status_on_run_start() {
        let repo = RawConfig {
            status_on_run_start: Some("Doing".into()),
            ..RawConfig::default()
        };
        let cfg = merge(raw_full(), Some(repo)).expect("should merge");
        assert_eq!(cfg.status_on_run_start, Some("Doing".into()));
    }

    #[test]
    fn merge_status_on_run_start_absent_from_both_is_none() {
        let global = RawConfig {
            status_on_run_start: None,
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.status_on_run_start, None);
    }

    #[test]
    fn merge_global_status_on_run_start_used_when_repo_omits_it() {
        let repo = RawConfig::default();
        let cfg = merge(raw_full(), Some(repo)).expect("should merge");
        assert_eq!(cfg.status_on_run_start, Some("In Progress".into()));
    }

    #[test]
    fn merge_repo_overrides_status_on_pr() {
        let repo = RawConfig {
            jira_base_url: None,
            jira_email: None,
            default_project_key: None,
            epic_issue_type: None,
            default_assignee_account_id: None,
            status_on_pr: Some("Ready for Review".into()),
            status_on_create: None,
            status_on_merge: None,
            status_on_run_start: None,
            run_db_path: None,
            review_bots: None,
            board_column_order: None,
            ready: None,
            work: None,
            backend: None,
            agent: None,
            dispatch: None,
            review: None,
            schema_version: None,
        };
        let cfg = merge(raw_full(), Some(repo)).expect("should merge");
        assert_eq!(cfg.status_on_pr, Some("Ready for Review".into()));
    }

    #[test]
    fn merge_status_on_pr_absent_from_both_is_none() {
        let global = RawConfig {
            status_on_pr: None,
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.status_on_pr, None);
    }

    #[test]
    fn merge_repo_overrides_status_on_create() {
        let repo = RawConfig {
            jira_base_url: None,
            jira_email: None,
            default_project_key: None,
            epic_issue_type: None,
            default_assignee_account_id: None,
            status_on_pr: None,
            status_on_create: Some("In Progress".into()),
            status_on_merge: None,
            status_on_run_start: None,
            run_db_path: None,
            review_bots: None,
            board_column_order: None,
            ready: None,
            work: None,
            backend: None,
            agent: None,
            dispatch: None,
            review: None,
            schema_version: None,
        };
        let cfg = merge(raw_full(), Some(repo)).expect("should merge");
        assert_eq!(cfg.status_on_create, Some("In Progress".into()));
    }

    #[test]
    fn merge_status_on_create_absent_from_both_is_none() {
        let global = RawConfig {
            status_on_create: None,
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.status_on_create, None);
    }

    #[test]
    fn merge_repo_overrides_run_db_path() {
        let repo = RawConfig {
            jira_base_url: None,
            jira_email: None,
            default_project_key: None,
            epic_issue_type: None,
            default_assignee_account_id: None,
            status_on_pr: None,
            status_on_create: None,
            status_on_merge: None,
            status_on_run_start: None,
            run_db_path: Some("/repo/runs.db".into()),
            review_bots: None,
            board_column_order: None,
            ready: None,
            work: None,
            backend: None,
            agent: None,
            dispatch: None,
            review: None,
            schema_version: None,
        };
        let cfg = merge(raw_full(), Some(repo)).expect("should merge");
        assert_eq!(cfg.run_db_path, Some("/repo/runs.db".into()));
    }

    #[test]
    fn merge_run_db_path_absent_from_both_is_none() {
        let global = RawConfig {
            run_db_path: None,
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.run_db_path, None);
    }

    #[test]
    fn merge_repo_overrides_review_bots() {
        let repo = RawConfig {
            jira_base_url: None,
            jira_email: None,
            default_project_key: None,
            epic_issue_type: None,
            default_assignee_account_id: None,
            status_on_pr: None,
            status_on_create: None,
            status_on_merge: None,
            status_on_run_start: None,
            run_db_path: None,
            review_bots: Some(vec!["repo-bot[bot]".into()]),
            board_column_order: None,
            ready: None,
            work: None,
            backend: None,
            agent: None,
            dispatch: None,
            review: None,
            schema_version: None,
        };
        let cfg = merge(raw_full(), Some(repo)).expect("should merge");
        assert_eq!(cfg.review_bots, vec!["repo-bot[bot]".to_string()]);
    }

    #[test]
    fn merge_review_bots_absent_from_both_defaults_to_cursor_bot() {
        let global = RawConfig {
            review_bots: None,
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.review_bots, vec!["cursor[bot]".to_string()]);
    }

    #[test]
    fn merge_repo_overrides_board_column_order() {
        let repo = RawConfig {
            jira_base_url: None,
            jira_email: None,
            default_project_key: None,
            epic_issue_type: None,
            default_assignee_account_id: None,
            status_on_pr: None,
            status_on_create: None,
            status_on_merge: None,
            status_on_run_start: None,
            run_db_path: None,
            review_bots: None,
            board_column_order: Some(vec!["Code Review".into()]),
            ready: None,
            work: None,
            backend: None,
            agent: None,
            dispatch: None,
            review: None,
            schema_version: None,
        };
        let cfg = merge(raw_full(), Some(repo)).expect("should merge");
        assert_eq!(cfg.board_column_order, vec!["Code Review".to_string()]);
    }

    #[test]
    fn merge_board_column_order_absent_from_both_is_empty() {
        let global = RawConfig {
            board_column_order: None,
            ready: None,
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.board_column_order, Vec::<String>::new());
    }

    #[test]
    fn merge_missing_required_field_errors_with_field_name_and_path() {
        let global = RawConfig {
            jira_base_url: None,
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        let message = err.to_string();
        assert!(
            message.contains("jira_base_url"),
            "error should name the missing field: {message}"
        );
        assert!(
            message.contains("config.toml"),
            "error should mention the expected config file path: {message}"
        );
    }

    #[test]
    fn load_global_only() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.jira_base_url, "https://only-global.atlassian.net");
        assert_eq!(cfg.default_project_key, "ONLY");
        assert_eq!(cfg.default_assignee_account_id, None);
    }

    #[test]
    fn schema_version_present_parses_and_is_repo_local_metadata_only() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, "schema_version = 1\n").unwrap();

        let paths = ConfigPaths {
            global: global_path.clone(),
            repo: Some(repo_path.clone()),
        };
        // The raw file parses with the stamp present...
        let raw = parse_raw_config(&repo_path, &fs::read_to_string(&repo_path).unwrap())
            .expect("schema_version should parse");
        assert_eq!(raw.schema_version, Some(1));

        // ...and `load`/`merge` succeed exactly as without it: merge doesn't
        // need it, and `Config` carries no such field for it to land in.
        load(&paths).expect("should load with schema_version present");
    }

    #[test]
    fn schema_version_absent_still_parses() {
        let raw: RawConfig = toml::from_str(
            r#"
            jira_base_url = "https://example.atlassian.net"
            jira_email = "person@example.com"
            default_project_key = "KEY"
            "#,
        )
        .expect("config without schema_version should parse");
        assert_eq!(raw.schema_version, None);
    }

    #[test]
    fn load_global_plus_repo_override() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, r#"default_project_key = "REPO""#).unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.default_project_key, "REPO");
        assert_eq!(cfg.jira_base_url, "https://global.atlassian.net");
    }

    #[test]
    fn epic_issue_type_defaults_to_epic() {
        let cfg = merge(raw_full(), None).expect("should merge");
        assert_eq!(cfg.epic_issue_type, "Epic");
    }

    #[test]
    fn epic_issue_type_resolves_global_then_repo() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            epic_issue_type = "Initiative"
            "#,
        )
        .unwrap();
        let global_only = load(&ConfigPaths {
            global: global_path.clone(),
            repo: None,
        })
        .expect("should load");
        assert_eq!(global_only.epic_issue_type, "Initiative");

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, r#"epic_issue_type = "Feature""#).unwrap();
        let with_repo = load(&ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        })
        .expect("should load");
        assert_eq!(with_repo.epic_issue_type, "Feature");
    }

    #[test]
    fn epic_issue_type_reads_backend_jira_section() {
        let raw: RawConfig = toml::from_str(
            r#"
            jira_base_url = "https://example.atlassian.net"
            jira_email = "person@example.com"
            default_project_key = "KEY"

            [backend.jira]
            epic_issue_type = "Saga"
            "#,
        )
        .expect("should parse");
        let cfg = merge(raw, None).expect("should merge");
        assert_eq!(cfg.epic_issue_type, "Saga");
    }

    #[test]
    fn load_global_with_status_on_pr_parses_field() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            status_on_pr = "In Review"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.status_on_pr, Some("In Review".to_string()));
    }

    #[test]
    fn load_global_with_status_on_merge_parses_field() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            status_on_merge = "Done"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.status_on_merge, Some("Done".to_string()));
    }

    #[test]
    fn load_global_with_status_on_run_start_parses_field() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            status_on_run_start = "In Progress"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.status_on_run_start, Some("In Progress".to_string()));
    }

    #[test]
    fn load_repo_overrides_status_on_run_start() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            status_on_run_start = "In Progress"
            "#,
        )
        .unwrap();
        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, r#"status_on_run_start = "Doing""#).unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.status_on_run_start, Some("Doing".to_string()));
    }

    #[test]
    fn load_global_without_status_on_pr_is_none() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.status_on_pr, None);
    }

    #[test]
    fn load_repo_overrides_status_on_pr() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            status_on_pr = "In Review"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, r#"status_on_pr = "Ready for Review""#).unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.status_on_pr, Some("Ready for Review".to_string()));
    }

    #[test]
    fn load_global_with_status_on_create_parses_field() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            status_on_create = "In Progress"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.status_on_create, Some("In Progress".to_string()));
    }

    #[test]
    fn load_global_without_status_on_create_is_none() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.status_on_create, None);
    }

    #[test]
    fn load_repo_overrides_status_on_create() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            status_on_create = "In Progress"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, r#"status_on_create = "Doing""#).unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.status_on_create, Some("Doing".to_string()));
    }

    #[test]
    fn load_global_with_run_db_path_parses_field() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            run_db_path = "/global/runs.db"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.run_db_path, Some("/global/runs.db".to_string()));
    }

    #[test]
    fn load_global_without_run_db_path_is_none() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.run_db_path, None);
    }

    #[test]
    fn load_repo_overrides_run_db_path() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            run_db_path = "/global/runs.db"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, r#"run_db_path = "/repo/runs.db""#).unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.run_db_path, Some("/repo/runs.db".to_string()));
    }

    #[test]
    fn load_global_with_review_bots_parses_field() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            review_bots = ["cursor[bot]", "other[bot]"]
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.review_bots,
            vec!["cursor[bot]".to_string(), "other[bot]".to_string()]
        );
    }

    #[test]
    fn load_global_without_review_bots_defaults_to_cursor_bot() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.review_bots, vec!["cursor[bot]".to_string()]);
    }

    #[test]
    fn load_repo_overrides_review_bots() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            review_bots = ["cursor[bot]"]
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, r#"review_bots = ["repo-bot[bot]"]"#).unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.review_bots, vec!["repo-bot[bot]".to_string()]);
    }

    #[test]
    fn load_global_with_board_column_order_parses_field() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            board_column_order = ["To Do", "In Progress", "Code Review"]
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.board_column_order,
            vec![
                "To Do".to_string(),
                "In Progress".to_string(),
                "Code Review".to_string()
            ]
        );
    }

    #[test]
    fn load_global_without_board_column_order_is_empty() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.board_column_order, Vec::<String>::new());
    }

    #[test]
    fn load_repo_overrides_board_column_order() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            board_column_order = ["To Do", "In Progress"]
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, r#"board_column_order = ["Code Review"]"#).unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.board_column_order, vec!["Code Review".to_string()]);
    }

    #[test]
    fn load_repo_file_absent_is_fine() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(dir.path().join("does-not-exist.toml")),
        };
        let err = load(&paths);
        // Absence of the repo file should NOT cause an error; the loader
        // should treat it the same as `repo: None`.
        assert!(
            err.is_ok(),
            "missing repo file should be treated as absent, got {err:?}"
        );
    }

    #[test]
    fn load_malformed_toml_errors() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(&global_path, "this is not : valid toml ===").unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let err = load(&paths).expect_err("should fail to parse");
        assert!(matches!(err, ConfigError::Parse { .. }));
    }

    #[test]
    fn default_paths_builds_expected_locations() {
        let home = Path::new("/home/alice");
        let repo_root = Path::new("/repo/checkout");
        let paths = default_paths(home, Some(repo_root));
        assert_eq!(
            paths.global,
            PathBuf::from("/home/alice/.config/tskmstr/config.toml")
        );
        assert_eq!(
            paths.repo,
            Some(PathBuf::from("/repo/checkout/.tskmstr.toml"))
        );
    }

    #[test]
    fn default_paths_without_repo_root_has_no_repo_path() {
        let home = Path::new("/home/alice");
        let paths = default_paths(home, None);
        assert_eq!(paths.repo, None);
    }

    #[test]
    fn write_global_creates_parent_dirs_and_writes_loadable_config() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested/tskmstr/config.toml");
        let seed = GlobalConfigSeed {
            jira_base_url: "https://example.atlassian.net".to_string(),
            jira_email: "dev@example.com".to_string(),
            default_project_key: "PROJ".to_string(),
        };

        write_global(&path, &seed).expect("should write");

        let paths = ConfigPaths {
            global: path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load written config");
        assert_eq!(cfg.jira_base_url, "https://example.atlassian.net");
        assert_eq!(cfg.jira_email, "dev@example.com");
        assert_eq!(cfg.default_project_key, "PROJ");
        assert_eq!(cfg.default_assignee_account_id, None);
    }

    #[test]
    fn write_global_overwrites_existing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "jira_base_url = \"https://old.atlassian.net\"").unwrap();

        let seed = GlobalConfigSeed {
            jira_base_url: "https://new.atlassian.net".to_string(),
            jira_email: "new@example.com".to_string(),
            default_project_key: "NEW".to_string(),
        };
        write_global(&path, &seed).expect("should write");

        let paths = ConfigPaths {
            global: path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.jira_base_url, "https://new.atlassian.net");
    }

    #[test]
    fn set_assignee_account_id_updates_field_and_preserves_others() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let seed = GlobalConfigSeed {
            jira_base_url: "https://example.atlassian.net".to_string(),
            jira_email: "dev@example.com".to_string(),
            default_project_key: "PROJ".to_string(),
        };
        write_global(&path, &seed).expect("should write");

        set_assignee_account_id(&path, "acct-123").expect("should update");

        let paths = ConfigPaths {
            global: path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.default_assignee_account_id,
            Some("acct-123".to_string())
        );
        assert_eq!(cfg.jira_base_url, "https://example.atlassian.net");
        assert_eq!(cfg.default_project_key, "PROJ");
    }

    #[test]
    fn set_assignee_account_id_missing_file_errors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("does-not-exist.toml");

        let err = set_assignee_account_id(&path, "acct-123").expect_err("should fail");
        assert!(matches!(err, ConfigError::ReadGlobal { .. }));
    }

    // --- `[backend]` section ---

    #[test]
    fn merge_backend_absent_from_both_defaults_to_jira() {
        let cfg = merge(raw_full(), None).expect("should merge");
        assert_eq!(cfg.backend, BackendKind::Jira);
    }

    #[test]
    fn merge_backend_provider_jira_explicit_succeeds() {
        let global = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("jira".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.backend, BackendKind::Jira);
    }

    #[test]
    fn merge_backend_invalid_provider_errors() {
        let global = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("bogus".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        match err {
            ConfigError::InvalidProvider { value } => assert_eq!(value, "bogus"),
            other => panic!("expected InvalidProvider, got {other:?}"),
        }
    }

    #[test]
    fn merge_backend_github_provider_without_repo_is_missing_field() {
        let global = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("github".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        match err {
            ConfigError::MissingField { field, .. } => {
                assert_eq!(field, "backend.github.repo")
            }
            other => panic!("expected MissingField, got {other:?}"),
        }
    }

    #[test]
    fn merge_backend_github_provider_does_not_require_jira_fields() {
        // Even with every Jira field absent, selecting `github` (with a
        // `repo` configured) succeeds -- demonstrating those fields are
        // validated only under the Jira adapter, not unconditionally.
        let global = RawConfig {
            jira_base_url: None,
            jira_email: None,
            default_project_key: None,
            backend: Some(RawBackendConfig {
                provider: Some("github".to_string()),
                github: Some(RawGithubBackendConfig {
                    repo: Some("jowi-dev/tskmstr".to_string()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge(global, None).expect("should succeed");
        assert_eq!(cfg.backend, BackendKind::Github);
        assert_eq!(cfg.github_repo, Some("jowi-dev/tskmstr".to_string()));
        assert_eq!(cfg.jira_base_url, "");
    }

    #[test]
    fn merge_backend_github_provider_with_repo_configured_succeeds() {
        let global = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("github".to_string()),
                github: Some(RawGithubBackendConfig {
                    repo: Some("jowi-dev/tskmstr".to_string()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge(global, None).expect("should succeed");
        assert_eq!(cfg.github_repo, Some("jowi-dev/tskmstr".to_string()));
    }

    #[test]
    fn merge_backend_github_repo_from_repo_local_overrides_global() {
        let global = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("github".to_string()),
                github: Some(RawGithubBackendConfig {
                    repo: Some("global-owner/global-repo".to_string()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let repo = RawConfig {
            backend: Some(RawBackendConfig {
                github: Some(RawGithubBackendConfig {
                    repo: Some("repo-owner/repo-repo".to_string()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge(global, Some(repo)).expect("should succeed");
        assert_eq!(cfg.github_repo, Some("repo-owner/repo-repo".to_string()));
    }

    #[test]
    fn merge_with_repo_dir_defaults_github_repo_from_origin_remote() {
        let dir = tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "git@github.com:jowi-dev/tskmstr.git",
            ])
            .current_dir(dir.path())
            .status()
            .unwrap();

        let global = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("github".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_with_repo_dir(global, None, Some(dir.path())).expect("should succeed");
        assert_eq!(cfg.github_repo, Some("jowi-dev/tskmstr".to_string()));
    }

    #[test]
    fn merge_without_repo_dir_does_not_default_github_repo() {
        // `merge` itself (as opposed to `merge_with_repo_dir`) never shells
        // out to git, so a config with no explicit repo still fails cleanly
        // even if the test happens to run inside a git checkout.
        let global = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("github".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = merge(global, None).expect_err("should fail");
        assert!(matches!(err, ConfigError::MissingField { .. }));
    }

    #[test]
    fn parse_repo_slug_from_git_remote_url_handles_ssh_and_https() {
        assert_eq!(
            parse_repo_slug_from_git_remote_url("git@github.com:jowi-dev/tskmstr.git"),
            Some("jowi-dev/tskmstr".to_string())
        );
        assert_eq!(
            parse_repo_slug_from_git_remote_url("https://github.com/jowi-dev/tskmstr.git"),
            Some("jowi-dev/tskmstr".to_string())
        );
        assert_eq!(
            parse_repo_slug_from_git_remote_url("https://github.com/jowi-dev/tskmstr"),
            Some("jowi-dev/tskmstr".to_string())
        );
        assert_eq!(
            parse_repo_slug_from_git_remote_url("https://gitlab.com/jowi-dev/tskmstr.git"),
            None
        );
    }

    #[test]
    fn merge_backend_jira_provider_still_requires_jira_fields() {
        let global = RawConfig {
            jira_base_url: None,
            backend: Some(RawBackendConfig {
                provider: Some("jira".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        assert!(matches!(
            err,
            ConfigError::MissingField {
                field: "jira_base_url",
                ..
            }
        ));
    }

    #[test]
    fn merge_backend_repo_overrides_global_provider() {
        let global = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("jira".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let repo = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("github".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        // The repo override does take effect (selecting github over the
        // global jira setting) -- it just then fails on github's own
        // required field, `repo`, which this repo-local override doesn't
        // set either, rather than falling back to jira's validation.
        let err = merge(global, Some(repo)).expect_err("repo override should take effect");
        assert!(matches!(
            err,
            ConfigError::MissingField { field, .. } if field == "backend.github.repo"
        ));
    }

    #[test]
    fn merge_backend_repo_provider_absent_falls_back_to_global() {
        let global = RawConfig {
            backend: Some(RawBackendConfig {
                provider: Some("jira".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let repo = RawConfig {
            default_project_key: Some("REPO".to_string()),
            ..Default::default()
        };
        let cfg = merge(global, Some(repo)).expect("should merge");
        assert_eq!(cfg.backend, BackendKind::Jira);
    }

    #[test]
    fn load_repo_local_tskmstr_toml_can_select_backend_provider() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [backend]
            provider = "github"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        // The tempdir has no `origin` remote to default `repo` from (it
        // isn't even a git checkout), so this fails on the missing
        // `backend.github.repo` field rather than an unimplemented-provider
        // error -- the provider itself is now implemented.
        let err = load(&paths).expect_err("github backend without a repo should fail cleanly");
        assert!(matches!(
            err,
            ConfigError::MissingField { field, .. } if field == "backend.github.repo"
        ));
    }

    #[test]
    fn load_repo_local_tskmstr_toml_can_select_github_backend_with_explicit_repo() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [backend]
            provider = "github"

            [backend.github]
            repo = "jowi-dev/tskmstr"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should succeed");
        assert_eq!(cfg.backend, BackendKind::Github);
        assert_eq!(cfg.github_repo, Some("jowi-dev/tskmstr".to_string()));
    }

    #[test]
    fn load_repo_local_tskmstr_toml_jira_fields_under_backend_jira_table() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            [backend.jira]
            jira_base_url = "https://example.atlassian.net"
            jira_email = "dev@example.com"
            default_project_key = "PROJ"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should succeed reading canonical [backend.jira] fields");
        assert_eq!(cfg.jira_base_url, "https://example.atlassian.net");
        assert_eq!(cfg.jira_email, "dev@example.com");
        assert_eq!(cfg.default_project_key, "PROJ");
    }

    #[test]
    fn backend_jira_table_wins_over_legacy_flat_key_in_the_same_file() {
        let global = RawConfig {
            jira_base_url: Some("https://flat.atlassian.net".to_string()),
            backend: Some(RawBackendConfig {
                jira: Some(RawJiraBackendConfig {
                    jira_base_url: Some("https://canonical.atlassian.net".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should succeed");
        assert_eq!(cfg.jira_base_url, "https://canonical.atlassian.net");
    }

    #[test]
    fn backend_kind_parse_and_as_str_round_trip() {
        assert_eq!(BackendKind::parse("jira"), Some(BackendKind::Jira));
        assert_eq!(BackendKind::parse("github"), Some(BackendKind::Github));
        assert_eq!(BackendKind::parse("nonsense"), None);
        assert_eq!(BackendKind::Jira.as_str(), "jira");
        assert_eq!(BackendKind::Github.as_str(), "github");
    }

    #[test]
    fn backend_kind_default_is_jira() {
        assert_eq!(BackendKind::default(), BackendKind::Jira);
    }

    // --- `[agent]` section ---

    #[test]
    fn agent_kind_parse_and_as_str_round_trip() {
        assert_eq!(AgentKind::parse("claude"), Some(AgentKind::Claude));
        assert_eq!(AgentKind::parse("opencode"), Some(AgentKind::Opencode));
        assert_eq!(AgentKind::parse("nonsense"), None);
        assert_eq!(AgentKind::Claude.as_str(), "claude");
        assert_eq!(AgentKind::Opencode.as_str(), "opencode");
    }

    #[test]
    fn agent_kind_default_is_claude() {
        assert_eq!(AgentKind::default(), AgentKind::Claude);
    }

    #[test]
    fn agent_kind_names_every_entry_parses_and_includes_the_default() {
        for name in AgentKind::names() {
            assert!(
                AgentKind::parse(name).is_some(),
                "names() entry `{name}` must parse"
            );
        }
        assert!(AgentKind::names().contains(&AgentKind::default().as_str()));
    }

    #[test]
    fn merge_agent_absent_from_both_defaults_to_claude() {
        let cfg = merge(raw_full(), None).expect("should merge");
        assert_eq!(cfg.agent, AgentKind::Claude);
    }

    #[test]
    fn merge_agent_runner_claude_explicit_succeeds() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("claude".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.agent, AgentKind::Claude);
    }

    #[test]
    fn merge_agent_runner_opencode_explicit_succeeds() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("opencode".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let cfg = merge(global, None).expect("should merge");
        assert_eq!(cfg.agent, AgentKind::Opencode);
    }

    #[test]
    fn merge_agent_invalid_runner_errors() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("bogus".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        let message = err.to_string();
        assert!(
            message.contains("claude"),
            "error should name the valid runner options: {message}"
        );
        match err {
            ConfigError::InvalidRunner { value } => assert_eq!(value, "bogus"),
            other => panic!("expected InvalidRunner, got {other:?}"),
        }
    }

    #[test]
    fn merge_agent_repo_overrides_global_runner() {
        // `global`'s runner value is invalid on its own; the merge only
        // succeeds because `repo`'s valid `"claude"` wins over it -- proving
        // repo-level precedence the same way
        // `merge_backend_repo_overrides_global_provider` does for `[backend]`.
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("bogus".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let repo = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("claude".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge(global, Some(repo)).expect("repo override should take effect");
        assert_eq!(cfg.agent, AgentKind::Claude);
    }

    #[test]
    fn merge_agent_repo_runner_absent_falls_back_to_global() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("claude".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let repo = RawConfig {
            default_project_key: Some("REPO".to_string()),
            ..Default::default()
        };
        let cfg = merge(global, Some(repo)).expect("should merge");
        assert_eq!(cfg.agent, AgentKind::Claude);
    }

    #[test]
    fn merge_agent_single_mode_has_empty_fallbacks() {
        let cfg = merge(raw_full(), None).expect("should merge");
        assert_eq!(cfg.agent_fallbacks, Vec::<AgentKind>::new());
    }

    #[test]
    fn merge_agent_priority_strategy_happy_path() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                order: Some(vec!["claude".to_string(), "opencode".to_string()]),
                ..Default::default()
            }),
            ..raw_full()
        };
        let cfg = merge(global, None).expect("priority mode should merge");
        assert_eq!(cfg.agent, AgentKind::Claude);
        assert_eq!(cfg.agent_fallbacks, vec![AgentKind::Opencode]);
    }

    #[test]
    fn merge_agent_priority_strategy_missing_order_errors() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        match err {
            ConfigError::PriorityRequiresOrder => {}
            other => panic!("expected PriorityRequiresOrder, got {other:?}"),
        }
    }

    #[test]
    fn merge_agent_priority_strategy_empty_order_errors() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                order: Some(Vec::new()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        match err {
            ConfigError::PriorityRequiresOrder => {}
            other => panic!("expected PriorityRequiresOrder, got {other:?}"),
        }
    }

    #[test]
    fn merge_agent_order_without_priority_strategy_errors() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                order: Some(vec!["claude".to_string()]),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        match err {
            ConfigError::OrderRequiresPriorityStrategy => {}
            other => panic!("expected OrderRequiresPriorityStrategy, got {other:?}"),
        }
    }

    #[test]
    fn merge_agent_invalid_strategy_value_errors_and_lists_accepted_values() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("round_robin".to_string()),
                order: Some(vec!["claude".to_string()]),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        let message = err.to_string();
        assert!(
            message.contains("priority"),
            "error should name accepted strategy values: {message}"
        );
        match err {
            ConfigError::InvalidStrategy { value } => assert_eq!(value, "round_robin"),
            other => panic!("expected InvalidStrategy, got {other:?}"),
        }
    }

    #[test]
    fn merge_agent_priority_order_entry_that_does_not_parse_errors() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                order: Some(vec!["claude".to_string(), "bogus".to_string()]),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        match err {
            ConfigError::InvalidOrderEntry { value } => assert_eq!(value, "bogus"),
            other => panic!("expected InvalidOrderEntry, got {other:?}"),
        }
    }

    #[test]
    fn merge_agent_priority_order_duplicate_entry_errors() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                order: Some(vec!["claude".to_string(), "claude".to_string()]),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        match err {
            ConfigError::DuplicateOrderEntry { value } => assert_eq!(value, "claude"),
            other => panic!("expected DuplicateOrderEntry, got {other:?}"),
        }
    }

    #[test]
    fn merge_agent_runner_alongside_priority_strategy_conflicts() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("claude".to_string()),
                strategy: Some("priority".to_string()),
                order: Some(vec!["claude".to_string(), "opencode".to_string()]),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        match err {
            ConfigError::RunnerConflictsWithOrder => {}
            other => panic!("expected RunnerConflictsWithOrder, got {other:?}"),
        }
    }

    #[test]
    fn merge_agent_repo_over_global_for_strategy_and_order() {
        // Whole-table repo-over-global precedence (see `merge_agent`'s doc
        // comment): both layers declare priority mode, and the repo's order
        // replaces the global one entirely.
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                order: Some(vec!["opencode".to_string(), "claude".to_string()]),
                ..Default::default()
            }),
            ..raw_full()
        };
        let repo = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                order: Some(vec!["claude".to_string(), "opencode".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge(global, Some(repo)).expect("repo override should take effect");
        assert_eq!(cfg.agent, AgentKind::Claude);
        assert_eq!(cfg.agent_fallbacks, vec![AgentKind::Opencode]);
    }

    #[test]
    fn merge_agent_repo_priority_wins_over_global_runner_without_conflict() {
        // The common setup: a global config that names a single runner, and
        // one repo opting into priority routing. The repo's `[agent]` table
        // replaces the global one wholesale, so the global `runner` must not
        // leak across layers and trip the same-file conflict rule.
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("claude".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let repo = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                order: Some(vec!["claude".to_string(), "opencode".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge(global, Some(repo)).expect("repo priority should win cleanly");
        assert_eq!(cfg.agent, AgentKind::Claude);
        assert_eq!(cfg.agent_fallbacks, vec![AgentKind::Opencode]);
    }

    #[test]
    fn merge_agent_repo_runner_opts_out_of_global_priority() {
        // The inverse: global config declares priority routing, a repo pins
        // a single runner. The repo table wins wholesale — single mode, no
        // fallbacks, and no cross-layer conflict.
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                order: Some(vec!["claude".to_string(), "opencode".to_string()]),
                ..Default::default()
            }),
            ..raw_full()
        };
        let repo = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("opencode".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge(global, Some(repo)).expect("repo single-runner should win cleanly");
        assert_eq!(cfg.agent, AgentKind::Opencode);
        assert_eq!(cfg.agent_fallbacks, Vec::new());
    }

    fn agent_table(default: Option<&str>, available: Option<&[&str]>) -> RawConfig {
        RawConfig {
            agent: Some(RawAgentConfig {
                default: default.map(str::to_string),
                available: available.map(|a| a.iter().map(|s| s.to_string()).collect()),
                ..Default::default()
            }),
            ..raw_full()
        }
    }

    #[test]
    fn merge_agent_default_and_available_put_default_first() {
        let cfg = merge(
            agent_table(Some("opencode"), Some(&["claude", "opencode"])),
            None,
        )
        .expect("should merge");
        assert_eq!(cfg.agent, AgentKind::Opencode);
        assert_eq!(cfg.agent_fallbacks, vec![AgentKind::Claude]);
    }

    #[test]
    fn merge_agent_default_alone_is_its_only_runner() {
        let cfg = merge(agent_table(Some("opencode"), None), None).expect("should merge");
        assert_eq!(cfg.agent, AgentKind::Opencode);
        assert_eq!(cfg.agent_fallbacks, Vec::new());
    }

    #[test]
    fn merge_agent_available_alone_defaults_to_its_first_runner() {
        let cfg =
            merge(agent_table(None, Some(&["opencode", "claude"])), None).expect("should merge");
        assert_eq!(cfg.agent, AgentKind::Opencode);
        assert_eq!(cfg.agent_fallbacks, vec![AgentKind::Claude]);
    }

    #[test]
    fn merge_agent_default_missing_from_available_errors() {
        let err =
            merge(agent_table(Some("opencode"), Some(&["claude"])), None).expect_err("should fail");
        assert!(
            matches!(&err, ConfigError::DefaultNotAvailable { value } if value == "opencode"),
            "{err:?}"
        );
    }

    #[test]
    fn merge_agent_available_rejects_bad_empty_and_duplicate_entries() {
        let err = merge(agent_table(None, Some(&["bogus"])), None).expect_err("bogus");
        assert!(
            matches!(&err, ConfigError::InvalidAvailableEntry { value } if value == "bogus"),
            "{err:?}"
        );
        let err = merge(agent_table(None, Some(&[])), None).expect_err("empty");
        assert!(matches!(err, ConfigError::AvailableEmpty), "{err:?}");
        let err = merge(agent_table(None, Some(&["claude", "claude"])), None).expect_err("dup");
        assert!(
            matches!(&err, ConfigError::DuplicateAvailableEntry { value } if value == "claude"),
            "{err:?}"
        );
        let err = merge(agent_table(Some("bogus"), None), None).expect_err("bad default");
        assert!(matches!(err, ConfigError::InvalidRunner { .. }), "{err:?}");
    }

    #[test]
    fn merge_agent_new_keys_alongside_legacy_keys_conflict() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                default: Some("claude".to_string()),
                runner: Some("claude".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        assert!(matches!(err, ConfigError::LegacyAgentKeysMixed), "{err:?}");
    }

    #[test]
    fn merge_agent_repo_default_replaces_global_priority_table() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                strategy: Some("priority".to_string()),
                order: Some(vec!["claude".to_string(), "opencode".to_string()]),
                ..Default::default()
            }),
            ..raw_full()
        };
        let repo = RawConfig {
            agent: Some(RawAgentConfig {
                default: Some("opencode".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge(global, Some(repo)).expect("repo table wins wholesale");
        assert_eq!(cfg.agent, AgentKind::Opencode);
        assert_eq!(cfg.agent_fallbacks, Vec::new());
    }

    #[test]
    fn load_parses_default_available_and_per_runner_tables() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://only-global.atlassian.net"
            jira_email = "only-global@example.com"
            default_project_key = "ONLY"

            [agent]
            default = "claude"
            available = ["claude", "opencode"]

            [agent.opencode]
            default_model = "venice/z-ai-glm-5-3-flash"
            "#,
        )
        .unwrap();

        let cfg = load(&ConfigPaths {
            global: global_path,
            repo: None,
        })
        .expect("should load");
        assert_eq!(cfg.agent, AgentKind::Claude);
        assert_eq!(cfg.agent_fallbacks, vec![AgentKind::Opencode]);
        assert_eq!(
            cfg.models.opencode.default_model.as_deref(),
            Some("venice/z-ai-glm-5-3-flash")
        );
    }

    #[test]
    fn invalid_runner_error_message_lists_agent_kind_names() {
        let global = RawConfig {
            agent: Some(RawAgentConfig {
                runner: Some("bogus".to_string()),
                ..Default::default()
            }),
            ..raw_full()
        };
        let err = merge(global, None).expect_err("should fail");
        let message = err.to_string();
        for name in AgentKind::names() {
            assert!(
                message.contains(name),
                "error should list every AgentKind name, missing `{name}`: {message}"
            );
        }
    }

    // --- `[work]` section ---

    #[test]
    fn idle_hibernate_mins_defaults_to_two_hours_when_unset() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.idle_hibernate_mins, DEFAULT_IDLE_HIBERNATE_MINS);
        assert_eq!(DEFAULT_IDLE_HIBERNATE_MINS, 120);
    }

    #[test]
    fn idle_hibernate_mins_repo_overrides_global_and_zero_is_kept() {
        let global = RawWorkConfig {
            idle_hibernate_mins: Some(60),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            idle_hibernate_mins: Some(0),
            ..Default::default()
        };

        let cfg = merge_work(Some(global.clone()), Some(repo), None).expect("should merge");
        assert_eq!(cfg.idle_hibernate_mins, 0, "0 is the opt-out, not unset");

        let cfg = merge_work(Some(global), None, None).expect("should merge");
        assert_eq!(cfg.idle_hibernate_mins, 60);
    }

    #[test]
    fn wake_on_chat_mail_defaults_on_and_repo_can_turn_it_off() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert!(cfg.wake_on_chat_mail, "waking is on unless opted out");

        let global = RawWorkConfig {
            wake_on_chat_mail: Some(true),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            wake_on_chat_mail: Some(false),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        assert!(!cfg.wake_on_chat_mail);
    }

    #[test]
    fn load_parses_idle_hibernate_mins_from_the_work_section() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work]
            idle_hibernate_mins = 45
            "#,
        )
        .unwrap();

        let cfg = load(&ConfigPaths {
            global: global_path,
            repo: None,
        })
        .expect("should load");

        assert_eq!(cfg.work.idle_hibernate_mins, 45);
    }

    #[test]
    fn merge_work_absent_from_both_produces_empty_defaults() {
        let cfg = merge(raw_full(), None).expect("should merge");
        assert_eq!(cfg.work.worktree_root, None);
        assert_eq!(cfg.work.default_model, None);
        assert_eq!(cfg.work.default_max_turns, None);
        assert_eq!(cfg.work.default_permission_mode, None);
        assert_eq!(cfg.work.tmux_windows, Vec::<String>::new());
        assert_eq!(cfg.work.tmux_primary_window, None);
        assert!(cfg.work.lanes.is_empty());
        assert_eq!(cfg.work.audit, AuditConfig::default());
    }

    #[test]
    fn load_full_work_section_parses_fields_and_lane() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work]
            worktree_root = "~/Worktrees"
            default_model = "fable"
            default_max_turns = 200
            default_permission_mode = "acceptEdits"
            tmux_windows = ["shell"]
            tmux_primary_window = "code"

            [work.audit]
            dir = "~/Projects/axiom"
            prompt = "/ticket-audit {key}"
            model = "opus"

            [work.lanes.partner-integrations]
            repo = "/Users/jowi/Projects/axiom"
            prompt_file = "~/.claude/prompts/partner-integrations.md"
            base_branch = "staging"
            model = "sonnet"
            max_turns = 300
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");

        assert_eq!(cfg.work.worktree_root, Some("~/Worktrees".to_string()));
        assert_eq!(cfg.work.default_model, Some("fable".to_string()));
        assert_eq!(cfg.work.default_max_turns, Some(200));
        assert_eq!(
            cfg.work.default_permission_mode,
            Some("acceptEdits".to_string())
        );
        assert_eq!(cfg.work.tmux_windows, vec!["shell".to_string()]);
        assert_eq!(cfg.work.tmux_primary_window, Some("code".to_string()));
        assert_eq!(cfg.work.audit.dir, Some("~/Projects/axiom".to_string()));
        assert_eq!(
            cfg.work.audit.prompt,
            Some("/ticket-audit {key}".to_string())
        );
        assert_eq!(cfg.work.audit.model, Some("opus".to_string()));

        let lane = cfg
            .work
            .lanes
            .get("partner-integrations")
            .expect("lane should be present");
        assert_eq!(lane.repo, "/Users/jowi/Projects/axiom");
        assert_eq!(
            lane.prompt_file,
            Some("~/.claude/prompts/partner-integrations.md".to_string())
        );
        assert_eq!(lane.base_branch, Some("staging".to_string()));
        assert_eq!(lane.model, Some("sonnet".to_string()));
        assert_eq!(lane.max_turns, Some(300));
        assert_eq!(lane.permission_mode, None);
    }

    #[test]
    fn load_full_work_review_watch_section_parses_all_fields() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work.review_watch]
            dir = "~/Projects/axiom"
            prompt = "/bugbot-triage {key} {findings_file}"
            poll_secs = 30
            max_wait_mins = 600
            on_bots_done = "launch"
            auto_arm = true
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");

        assert_eq!(
            cfg.work.review_watch.dir,
            Some("~/Projects/axiom".to_string())
        );
        assert_eq!(
            cfg.work.review_watch.prompt,
            Some("/bugbot-triage {key} {findings_file}".to_string())
        );
        assert_eq!(cfg.work.review_watch.poll_secs, 30);
        assert_eq!(cfg.work.review_watch.max_wait_mins, 600);
        assert_eq!(cfg.work.review_watch.on_bots_done, OnBotsDone::Launch);
        assert!(cfg.work.review_watch.auto_arm);
    }

    #[test]
    fn load_review_watch_section_absent_uses_defaults() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");

        assert_eq!(cfg.work.review_watch, ReviewWatchConfig::default());
        assert_eq!(cfg.work.review_watch.poll_secs, 45);
        assert_eq!(cfg.work.review_watch.max_wait_mins, 1440);
        assert_eq!(cfg.work.review_watch.on_bots_done, OnBotsDone::Notify);
        assert_eq!(cfg.work.review_watch.prompt, None);
        assert_eq!(cfg.work.review_watch.dir, None);
        assert!(
            !cfg.work.review_watch.auto_arm,
            "auto_arm is off by default"
        );
    }

    #[test]
    fn load_review_watch_bad_on_bots_done_is_a_config_error() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work.review_watch]
            on_bots_done = "sometimes"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let err = load(&paths).expect_err("should reject bad on_bots_done value");
        assert!(matches!(err, ConfigError::InvalidOnBotsDone { .. }));
    }

    fn load_global_toml(body: &str) -> Result<Config, ConfigError> {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            format!(
                r#"
                jira_base_url = "https://global.atlassian.net"
                jira_email = "global@example.com"
                default_project_key = "GLOBAL"
                {body}
                "#
            ),
        )
        .unwrap();
        load(&ConfigPaths {
            global: global_path,
            repo: None,
        })
    }

    #[test]
    fn load_auto_review_section_absent_uses_defaults() {
        let cfg = load_global_toml("").expect("should load");

        let auto = &cfg.work.auto_review;
        assert_eq!(auto, &AutoReviewConfig::default());
        assert_eq!(auto.fix_threshold, Severity::Medium);
        assert_eq!(auto.max_review_rounds, 2);
        assert!(!auto.publish);
        assert!(!auto.auto);
        assert_eq!(auto.round_timeout_mins, 60);
        assert_eq!(auto.prompt, None);
        assert_eq!(auto.prompt_file, None);
        assert_eq!(auto.first_round_skill, None);
    }

    #[test]
    fn load_auto_review_section_parses_every_field() {
        let cfg = load_global_toml(
            r#"
            [work.auto_review]
            prompt = "review {key}"
            fix_threshold = "high"
            max_review_rounds = 3
            publish = true
            auto = true
            round_timeout_mins = 15
            first_round_skill = "my-review"
            "#,
        )
        .expect("should load");

        let auto = &cfg.work.auto_review;
        assert_eq!(auto.round_timeout_mins, 15);
        assert_eq!(auto.first_round_skill.as_deref(), Some("my-review"));
        assert_eq!(auto.prompt.as_deref(), Some("review {key}"));
        assert_eq!(auto.fix_threshold, Severity::High);
        assert_eq!(auto.max_review_rounds, 3);
        assert!(auto.publish);
        assert!(auto.auto);
    }

    #[test]
    fn load_auto_review_bad_fix_threshold_is_a_config_error() {
        let err = load_global_toml(
            r#"
            [work.auto_review]
            fix_threshold = "spicy"
            "#,
        )
        .expect_err("should reject an unknown severity");
        assert!(matches!(err, ConfigError::InvalidFixThreshold { value } if value == "spicy"));
    }

    #[test]
    fn load_auto_review_prompt_and_prompt_file_conflict() {
        let err = load_global_toml(
            r#"
            [work.auto_review]
            prompt = "review {key}"
            prompt_file = "/abs/auto-review.md"
            "#,
        )
        .expect_err("prompt and prompt_file together are ambiguous");
        assert!(matches!(
            err,
            ConfigError::PromptSourceConflict {
                section: "work.auto_review"
            }
        ));
    }

    #[test]
    fn severity_parses_case_insensitively_and_orders_low_to_blocking() {
        assert_eq!(Severity::parse("MEDIUM"), Some(Severity::Medium));
        assert_eq!(Severity::parse("blocking"), Some(Severity::Blocking));
        assert_eq!(Severity::parse("nope"), None);
        assert!(Severity::Low < Severity::Medium);
        assert!(Severity::Medium < Severity::High);
        assert!(Severity::High < Severity::Blocking);
        assert_eq!(Severity::High.as_str(), "HIGH");
    }

    #[test]
    fn lane_with_repo_present_is_valid() {
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "solo".to_string(),
            RawLaneConfig {
                repo: Some("/repo/solo".to_string()),
                ..Default::default()
            },
        );
        let global = RawWorkConfig {
            lanes,
            ..Default::default()
        };
        let cfg = merge_work(Some(global), None, None).expect("lane with repo should be valid");
        assert_eq!(cfg.lanes.get("solo").unwrap().repo, "/repo/solo");
    }

    #[test]
    fn lane_missing_repo_errors() {
        let mut lanes = BTreeMap::new();
        lanes.insert("solo".to_string(), RawLaneConfig::default());
        let global = RawWorkConfig {
            lanes,
            ..Default::default()
        };
        let err = merge_work(Some(global), None, None).expect_err("lane without repo should fail");
        match err {
            ConfigError::MissingLaneField { lane, field } => {
                assert_eq!(lane, "solo");
                assert_eq!(field, "repo");
            }
            other => panic!("expected MissingLaneField, got {other:?}"),
        }
    }

    #[test]
    fn lane_missing_repo_error_message_names_lane() {
        let mut lanes = BTreeMap::new();
        lanes.insert("solo".to_string(), RawLaneConfig::default());
        let global = RawWorkConfig {
            lanes,
            ..Default::default()
        };
        let err = merge_work(Some(global), None, None).expect_err("lane without repo should fail");
        let message = err.to_string();
        assert!(
            message.contains("solo"),
            "error should name the lane: {message}"
        );
        assert!(
            message.contains("repo"),
            "error should name the missing field: {message}"
        );
    }

    #[test]
    fn load_work_build_slots_repo_overrides_global() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work]
            build_slots = 4
            "#,
        )
        .unwrap();
        let paths = ConfigPaths {
            global: global_path.clone(),
            repo: None,
        };
        assert_eq!(load(&paths).expect("should load").work.build_slots, Some(4));

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(&repo_path, "[work]\nbuild_slots = 0\n").unwrap();
        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        assert_eq!(load(&paths).expect("should load").work.build_slots, Some(0));
    }

    #[test]
    fn merge_work_build_slots_unset_in_both_is_none() {
        let cfg = merge(raw_full(), None).expect("should merge");
        assert_eq!(cfg.work.build_slots, None);
    }

    #[test]
    fn merge_work_repo_overrides_global_scalar_fields() {
        let global = RawWorkConfig {
            build_slots: None,
            worktree_root: Some("~/Worktrees".to_string()),
            default_model: Some("fable".to_string()),
            default_max_turns: Some(200),
            default_permission_mode: Some("acceptEdits".to_string()),
            tmux_windows: Some(vec!["shell".to_string()]),
            tmux_primary_window: Some("code".to_string()),
            idle_hibernate_mins: None,
            wake_on_chat_mail: None,
            lanes: BTreeMap::new(),
            audit: None,
            create: None,
            merge: None,
            retro: None,
            walkthrough: None,
            coordinator: None,
            review_watch: None,
            auto_review: None,
            manual: None,
            memory_budget_gb: None,
            lane_memory_estimate_gb: None,
            admission_wait_mins: None,
            copy_dirs: None,
            agent_env: None,
            worktree_env: None,
            worktree_env_file: None,
        };
        let repo = RawWorkConfig {
            build_slots: None,
            worktree_root: Some("/repo/worktrees".to_string()),
            default_model: None,
            default_max_turns: None,
            default_permission_mode: None,
            tmux_windows: None,
            tmux_primary_window: None,
            idle_hibernate_mins: None,
            wake_on_chat_mail: None,
            lanes: BTreeMap::new(),
            audit: None,
            create: None,
            merge: None,
            retro: None,
            walkthrough: None,
            coordinator: None,
            review_watch: None,
            auto_review: None,
            manual: None,
            memory_budget_gb: None,
            lane_memory_estimate_gb: None,
            admission_wait_mins: None,
            copy_dirs: None,
            agent_env: None,
            worktree_env: None,
            worktree_env_file: None,
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        // Overridden field wins.
        assert_eq!(cfg.worktree_root, Some("/repo/worktrees".to_string()));
        // Non-overridden fields fall back to global.
        assert_eq!(cfg.default_model, Some("fable".to_string()));
        assert_eq!(cfg.default_max_turns, Some(200));
        assert_eq!(cfg.default_permission_mode, Some("acceptEdits".to_string()));
        assert_eq!(cfg.tmux_windows, vec!["shell".to_string()]);
        assert_eq!(cfg.tmux_primary_window, Some("code".to_string()));
    }

    #[test]
    fn merge_work_repo_overrides_audit_dir_field_by_field() {
        let global = RawWorkConfig {
            audit: Some(RawAuditConfig {
                dir: Some("~/Projects/axiom".to_string()),
                prompt: Some("/global-audit {key}".to_string()),
                prompt_file: None,
                model: Some("opus".to_string()),
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            audit: Some(RawAuditConfig {
                dir: Some("/repo-local/axiom".to_string()),
                prompt: None,
                prompt_file: None,
                model: None,
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        // Overridden field wins.
        assert_eq!(cfg.audit.dir, Some("/repo-local/axiom".to_string()));
        // Non-overridden fields fall back to global.
        assert_eq!(cfg.audit.prompt, Some("/global-audit {key}".to_string()));
        assert_eq!(cfg.audit.model, Some("opus".to_string()));
    }

    #[test]
    fn merge_work_audit_absent_from_both_is_default() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.audit, AuditConfig::default());
    }

    #[test]
    fn load_full_work_manual_section_parses_dir_and_windows() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work.manual]
            dir = "~/Projects/axiom"
            windows = [
                { name = "code", command = "nvim" },
                { name = "fish" },
                { name = "claude", command = "claude" },
                { name = "server", command = "make server" },
            ]
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");

        assert_eq!(cfg.work.manual.dir, Some("~/Projects/axiom".to_string()));
        assert_eq!(
            cfg.work.manual.windows,
            vec![
                ManualWindow {
                    name: "code".to_string(),
                    command: Some("nvim".to_string()),
                },
                ManualWindow {
                    name: "fish".to_string(),
                    command: None,
                },
                ManualWindow {
                    name: "claude".to_string(),
                    command: Some("claude".to_string()),
                },
                ManualWindow {
                    name: "server".to_string(),
                    command: Some("make server".to_string()),
                },
            ]
        );
    }

    #[test]
    fn merge_work_manual_absent_from_both_is_default() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.manual, ManualConfig::default());
        assert!(cfg.manual.windows.is_empty());
        assert_eq!(cfg.manual.dir, None);
    }

    #[test]
    fn merge_work_manual_dir_merges_field_by_field_windows_replace_wholesale() {
        let global = RawWorkConfig {
            manual: Some(RawManualConfig {
                dir: Some("~/Projects/axiom".to_string()),
                windows: Some(vec![
                    RawManualWindow {
                        name: "code".to_string(),
                        command: Some("nvim".to_string()),
                    },
                    RawManualWindow {
                        name: "fish".to_string(),
                        command: None,
                    },
                ]),
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            manual: Some(RawManualConfig {
                dir: None,
                windows: Some(vec![RawManualWindow {
                    name: "server".to_string(),
                    command: Some("make server".to_string()),
                }]),
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        // dir falls back to global, field by field.
        assert_eq!(cfg.manual.dir, Some("~/Projects/axiom".to_string()));
        // windows are replaced as a whole list, not appended.
        assert_eq!(
            cfg.manual.windows,
            vec![ManualWindow {
                name: "server".to_string(),
                command: Some("make server".to_string()),
            }]
        );
    }

    #[test]
    fn merge_work_manual_relative_dir_resolves_against_repo_dir() {
        let repo = RawWorkConfig {
            manual: Some(RawManualConfig {
                dir: Some("subdir".to_string()),
                windows: None,
            }),
            ..Default::default()
        };
        let cfg =
            merge_work(None, Some(repo), Some(Path::new("/repo/root"))).expect("should merge");
        assert_eq!(cfg.manual.dir, Some("/repo/root/subdir".to_string()));
    }

    #[test]
    fn merge_work_repo_overrides_review_watch_fields_field_by_field() {
        let global = RawWorkConfig {
            review_watch: Some(RawReviewWatchConfig {
                dir: Some("~/Projects/axiom".to_string()),
                prompt: Some("/global-bugbot-triage {key} {findings_file}".to_string()),
                prompt_file: None,
                model: Some("fable".to_string()),
                poll_secs: Some(30),
                max_wait_mins: Some(600),
                on_bots_done: Some("launch".to_string()),
                auto_arm: Some(true),
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            review_watch: Some(RawReviewWatchConfig {
                dir: Some("/repo-local/axiom".to_string()),
                prompt: None,
                prompt_file: None,
                model: None,
                poll_secs: None,
                max_wait_mins: Some(120),
                on_bots_done: None,
                auto_arm: Some(false),
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        // Overridden fields win.
        assert_eq!(cfg.review_watch.dir, Some("/repo-local/axiom".to_string()));
        assert_eq!(cfg.review_watch.max_wait_mins, 120);
        assert!(!cfg.review_watch.auto_arm, "repo auto_arm overrides global");
        // Non-overridden fields fall back to global.
        assert_eq!(
            cfg.review_watch.prompt,
            Some("/global-bugbot-triage {key} {findings_file}".to_string())
        );
        assert_eq!(cfg.review_watch.poll_secs, 30);
        assert_eq!(cfg.review_watch.model, Some("fable".to_string()));
        assert_eq!(cfg.review_watch.on_bots_done, OnBotsDone::Launch);
    }

    #[test]
    fn merge_work_review_watch_absent_from_both_is_default() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.review_watch, ReviewWatchConfig::default());
    }

    #[test]
    fn merge_work_review_watch_dir_falls_back_to_audit_dir_when_unset() {
        let global = RawWorkConfig {
            audit: Some(RawAuditConfig {
                dir: Some("~/Projects/axiom".to_string()),
                prompt: None,
                prompt_file: None,
                model: None,
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), None, None).expect("should merge");
        assert_eq!(
            cfg.review_watch.dir,
            Some("~/Projects/axiom".to_string()),
            "review_watch.dir should fall back to audit.dir when unset"
        );
    }

    #[test]
    fn merge_work_review_watch_dir_set_does_not_fall_back_to_audit_dir() {
        let global = RawWorkConfig {
            audit: Some(RawAuditConfig {
                dir: Some("~/Projects/axiom".to_string()),
                prompt: None,
                prompt_file: None,
                model: None,
            }),
            review_watch: Some(RawReviewWatchConfig {
                dir: Some("~/Projects/other".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), None, None).expect("should merge");
        assert_eq!(cfg.review_watch.dir, Some("~/Projects/other".to_string()));
    }

    #[test]
    fn merge_work_review_watch_model_falls_back_to_audit_model_when_unset() {
        let global = RawWorkConfig {
            audit: Some(RawAuditConfig {
                dir: Some("~/Projects/axiom".to_string()),
                prompt: None,
                prompt_file: None,
                model: Some("fable".to_string()),
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), None, None).expect("should merge");
        assert_eq!(
            cfg.review_watch.model,
            Some("fable".to_string()),
            "review_watch.model should fall back to audit.model when unset"
        );
    }

    #[test]
    fn merge_work_review_watch_model_set_does_not_fall_back_to_audit_model() {
        let global = RawWorkConfig {
            audit: Some(RawAuditConfig {
                dir: Some("~/Projects/axiom".to_string()),
                prompt: None,
                prompt_file: None,
                model: Some("fable".to_string()),
            }),
            review_watch: Some(RawReviewWatchConfig {
                model: Some("sonnet".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), None, None).expect("should merge");
        assert_eq!(cfg.review_watch.model, Some("sonnet".to_string()));
    }

    #[test]
    fn merge_work_repo_overrides_create_dir_field_by_field() {
        let global = RawWorkConfig {
            create: Some(RawCreateConfig {
                dir: Some("~/Projects/axiom".to_string()),
                prompt: Some("/global-ticket-create".to_string()),
                prompt_file: None,
                model: Some("opus".to_string()),
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            create: Some(RawCreateConfig {
                dir: Some("/repo-local/axiom".to_string()),
                prompt: None,
                prompt_file: None,
                model: None,
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        // Overridden field wins.
        assert_eq!(cfg.create.dir, Some("/repo-local/axiom".to_string()));
        // Non-overridden fields fall back to global.
        assert_eq!(cfg.create.prompt, Some("/global-ticket-create".to_string()));
        assert_eq!(cfg.create.model, Some("opus".to_string()));
    }

    #[test]
    fn merge_work_create_absent_from_both_is_default() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.create, CreateConfig::default());
    }

    #[test]
    fn merge_work_create_dir_does_not_fall_back_to_audit_dir() {
        // Unlike review_watch, absence of [work.create].dir means the board's
        // create key is disabled -- it must not silently inherit audit's dir.
        let global = RawWorkConfig {
            audit: Some(RawAuditConfig {
                dir: Some("~/Projects/axiom".to_string()),
                prompt: None,
                prompt_file: None,
                model: None,
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), None, None).expect("should merge");
        assert_eq!(cfg.create.dir, None);
    }

    #[test]
    fn merge_work_relative_create_dir_from_global_only_is_a_config_error() {
        let global = RawWorkConfig {
            create: Some(RawCreateConfig {
                dir: Some("relative/axiom".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), None, None).expect_err("should reject relative path");
        match err {
            ConfigError::RelativePathRequiresRepoConfig { field, value } => {
                assert_eq!(field, "work.create.dir");
                assert_eq!(value, "relative/axiom");
            }
            other => panic!("expected RelativePathRequiresRepoConfig, got {other:?}"),
        }
    }

    #[test]
    fn load_repo_local_relative_create_dir_resolves_against_repo_dir() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [work.create]
            dir = "."
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.create.dir,
            Some(dir.path().to_string_lossy().into_owned())
        );
    }

    #[test]
    fn load_work_create_section_parses_fields() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work.create]
            dir = "~/Projects/axiom"
            prompt = "/ticket-create"
            model = "opus"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.work.create.dir, Some("~/Projects/axiom".to_string()));
        assert_eq!(cfg.work.create.prompt, Some("/ticket-create".to_string()));
        assert_eq!(cfg.work.create.model, Some("opus".to_string()));
    }

    // --- `prompt_file` (GitHub issue #42) ---

    #[test]
    fn load_repo_local_relative_create_prompt_file_resolves_against_repo_dir() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [work.create]
            prompt_file = ".tskmstr/prompts/create.md"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.create.prompt_file,
            Some(
                dir.path()
                    .join(".tskmstr/prompts/create.md")
                    .to_string_lossy()
                    .into_owned()
            )
        );
    }

    #[test]
    fn load_repo_local_relative_review_watch_prompt_file_resolves_against_repo_dir() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [work.review_watch]
            prompt_file = ".tskmstr/prompts/review_watch.md"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.review_watch.prompt_file,
            Some(
                dir.path()
                    .join(".tskmstr/prompts/review_watch.md")
                    .to_string_lossy()
                    .into_owned()
            )
        );
    }

    #[test]
    fn load_repo_local_relative_audit_prompt_file_resolves_against_repo_dir() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [work.audit]
            prompt_file = ".tskmstr/prompts/audit.md"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.audit.prompt_file,
            Some(
                dir.path()
                    .join(".tskmstr/prompts/audit.md")
                    .to_string_lossy()
                    .into_owned()
            )
        );
    }

    #[test]
    fn merge_work_relative_create_prompt_file_from_global_only_is_a_config_error() {
        let global = RawWorkConfig {
            create: Some(RawCreateConfig {
                prompt_file: Some(".tskmstr/prompts/create.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), None, None).expect_err("should reject relative path");
        match err {
            ConfigError::RelativePathRequiresRepoConfig { field, value } => {
                assert_eq!(field, "work.create.prompt_file");
                assert_eq!(value, ".tskmstr/prompts/create.md");
            }
            other => panic!("expected RelativePathRequiresRepoConfig, got {other:?}"),
        }
    }

    #[test]
    fn prompt_file_tilde_and_absolute_paths_pass_through_unchanged() {
        let global = RawWorkConfig {
            create: Some(RawCreateConfig {
                prompt_file: Some("~/.claude/prompts/create.md".to_string()),
                ..Default::default()
            }),
            audit: Some(RawAuditConfig {
                prompt_file: Some("/abs/prompts/audit.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let cfg = merge_work(Some(global), None, None).expect("should merge");
        assert_eq!(
            cfg.create.prompt_file,
            Some("~/.claude/prompts/create.md".to_string())
        );
        assert_eq!(
            cfg.audit.prompt_file,
            Some("/abs/prompts/audit.md".to_string())
        );
    }

    #[test]
    fn merge_work_create_prompt_and_prompt_file_both_set_is_a_config_error() {
        let global = RawWorkConfig {
            create: Some(RawCreateConfig {
                prompt: Some("/ticket-create".to_string()),
                prompt_file: Some("/abs/prompts/create.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), None, None).expect_err("should reject conflict");
        match err {
            ConfigError::PromptSourceConflict { section } => {
                assert_eq!(section, "work.create");
            }
            other => panic!("expected PromptSourceConflict, got {other:?}"),
        }
        let msg = err.to_string();
        assert!(msg.contains("prompt"));
        assert!(msg.contains("prompt_file"));
        assert!(msg.contains("work.create"));
    }

    #[test]
    fn merge_work_audit_prompt_and_prompt_file_both_set_is_a_config_error() {
        let global = RawWorkConfig {
            audit: Some(RawAuditConfig {
                prompt: Some("/ticket-audit {key}".to_string()),
                prompt_file: Some("/abs/prompts/audit.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), None, None).expect_err("should reject conflict");
        match err {
            ConfigError::PromptSourceConflict { section } => {
                assert_eq!(section, "work.audit");
            }
            other => panic!("expected PromptSourceConflict, got {other:?}"),
        }
    }

    #[test]
    fn merge_work_review_watch_prompt_and_prompt_file_both_set_is_a_config_error() {
        let global = RawWorkConfig {
            review_watch: Some(RawReviewWatchConfig {
                prompt: Some("/bugbot-triage {key} {findings_file}".to_string()),
                prompt_file: Some("/abs/prompts/review_watch.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), None, None).expect_err("should reject conflict");
        match err {
            ConfigError::PromptSourceConflict { section } => {
                assert_eq!(section, "work.review_watch");
            }
            other => panic!("expected PromptSourceConflict, got {other:?}"),
        }
    }

    #[test]
    fn merge_work_create_cross_file_prompt_conflict_is_a_config_error() {
        // Global sets `prompt`, repo sets `prompt_file`: no silent
        // precedence between the two, even across files.
        let global = RawWorkConfig {
            create: Some(RawCreateConfig {
                prompt: Some("/ticket-create".to_string()),
                prompt_file: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            create: Some(RawCreateConfig {
                prompt_file: Some("/abs/prompts/create.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), Some(repo), None).expect_err("should reject conflict");
        match err {
            ConfigError::PromptSourceConflict { section } => {
                assert_eq!(section, "work.create");
            }
            other => panic!("expected PromptSourceConflict, got {other:?}"),
        }
    }

    // --- `[work.retro]` (GitHub issue #227) ---

    #[test]
    fn retro_absent_from_both_asks() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.retro, RetroConfig::default());
        assert_eq!(cfg.retro.defect_session, DefectSession::Ask);
        assert_eq!(cfg.retro.model, None);
    }

    #[test]
    fn retro_repo_overrides_global_field_by_field() {
        let global = RawWorkConfig {
            retro: Some(RawRetroConfig {
                defect_session: Some("off".to_string()),
                model: Some("fable".to_string()),
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            retro: Some(RawRetroConfig {
                defect_session: Some("start".to_string()),
                model: None,
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        assert_eq!(cfg.retro.defect_session, DefectSession::Start);
        assert_eq!(cfg.retro.model.as_deref(), Some("fable"));
    }

    #[test]
    fn load_retro_section_parses_defect_session() {
        let cfg = load_global_toml("[work.retro]\ndefect_session = \"off\"\n").expect("load");
        assert_eq!(cfg.work.retro.defect_session, DefectSession::Off);
    }

    #[test]
    fn load_retro_bad_defect_session_is_a_config_error() {
        let err = load_global_toml("[work.retro]\ndefect_session = \"sometimes\"\n")
            .expect_err("should reject bad defect_session value");
        assert!(
            matches!(err, ConfigError::InvalidDefectSession { ref value } if value == "sometimes"),
            "{err:?}"
        );
    }

    // --- `[work.walkthrough]` (GitHub issue #210) ---

    #[test]
    fn merge_work_walkthrough_absent_from_both_is_default() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.walkthrough, WalkthroughConfig::default());
    }

    #[test]
    fn merge_work_repo_overrides_walkthrough_field_by_field() {
        let global = RawWorkConfig {
            walkthrough: Some(RawWalkthroughConfig {
                prompt: Some("walk {key} through {pr}".to_string()),
                prompt_file: None,
                model: Some("opus".to_string()),
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            walkthrough: Some(RawWalkthroughConfig {
                prompt: None,
                prompt_file: None,
                model: Some("sonnet".to_string()),
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        assert_eq!(cfg.walkthrough.model, Some("sonnet".to_string()));
        assert_eq!(
            cfg.walkthrough.prompt,
            Some("walk {key} through {pr}".to_string())
        );
    }

    #[test]
    fn merge_work_walkthrough_prompt_and_prompt_file_conflict() {
        let repo = RawWorkConfig {
            walkthrough: Some(RawWalkthroughConfig {
                prompt: Some("walk {key}".to_string()),
                prompt_file: Some("/abs/walkthrough.md".to_string()),
                model: None,
            }),
            ..Default::default()
        };
        let err = merge_work(None, Some(repo), None).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PromptSourceConflict {
                section: "work.walkthrough"
            }
        ));
    }

    #[test]
    fn merge_work_walkthrough_relative_prompt_file_resolves_against_repo_dir() {
        let repo = RawWorkConfig {
            walkthrough: Some(RawWalkthroughConfig {
                prompt_file: Some("prompts/walkthrough.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(None, Some(repo), Some(Path::new("/repo"))).expect("should merge");
        assert_eq!(
            cfg.walkthrough.prompt_file,
            Some("/repo/prompts/walkthrough.md".to_string())
        );
    }

    #[test]
    fn load_work_walkthrough_section_parses() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work.walkthrough]
            prompt = "walk me through {pr}"
            model = "sonnet"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.walkthrough.prompt,
            Some("walk me through {pr}".to_string())
        );
        assert_eq!(cfg.work.walkthrough.model, Some("sonnet".to_string()));
    }

    // --- `[work.coordinator]` (GitHub issue #209) ---

    #[test]
    fn merge_work_coordinator_absent_from_both_is_default() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.coordinator, CoordinatorConfig::default());
    }

    #[test]
    fn merge_work_repo_overrides_coordinator_field_by_field() {
        let global = RawWorkConfig {
            coordinator: Some(RawCoordinatorConfig {
                prompt: Some("coordinate {epic}".to_string()),
                prompt_file: None,
                model: Some("opus".to_string()),
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            coordinator: Some(RawCoordinatorConfig {
                model: Some("sonnet".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        assert_eq!(cfg.coordinator.model, Some("sonnet".to_string()));
        assert_eq!(
            cfg.coordinator.prompt,
            Some("coordinate {epic}".to_string())
        );
    }

    #[test]
    fn merge_work_coordinator_prompt_and_prompt_file_conflict() {
        let repo = RawWorkConfig {
            coordinator: Some(RawCoordinatorConfig {
                prompt: Some("coordinate {epic}".to_string()),
                prompt_file: Some("/abs/coordinator.md".to_string()),
                model: None,
            }),
            ..Default::default()
        };
        let err = merge_work(None, Some(repo), None).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PromptSourceConflict {
                section: "work.coordinator"
            }
        ));
    }

    #[test]
    fn merge_work_coordinator_relative_prompt_file_resolves_against_repo_dir() {
        let repo = RawWorkConfig {
            coordinator: Some(RawCoordinatorConfig {
                prompt_file: Some(".tskmstr/prompts/coordinator.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(None, Some(repo), Some(Path::new("/repo"))).expect("should merge");
        assert_eq!(
            cfg.coordinator.prompt_file,
            Some("/repo/.tskmstr/prompts/coordinator.md".to_string())
        );
    }

    // --- `[work.merge]` (GitHub issue #55) ---

    #[test]
    fn merge_work_merge_absent_from_both_is_default() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.merge, MergeConfig::default());
    }

    #[test]
    fn merge_work_consolidate_memories_defaults_on() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert!(cfg.merge.consolidate_memories);
    }

    #[test]
    fn merge_work_consolidate_memories_repo_overrides_global() {
        let section = |on: bool| RawWorkConfig {
            merge: Some(RawMergeConfig {
                consolidate_memories: Some(on),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(section(true)), Some(section(false)), None).expect("merge");
        assert!(!cfg.merge.consolidate_memories);

        let cfg = merge_work(Some(section(false)), None, None).expect("merge");
        assert!(!cfg.merge.consolidate_memories);
    }

    // --- `[work.merge] strategy` (GitHub issue #244) ---

    fn merge_strategy_section(value: &str) -> RawWorkConfig {
        RawWorkConfig {
            merge: Some(RawMergeConfig {
                strategy: Some(value.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn merge_work_strategy_defaults_to_rebase() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert_eq!(cfg.merge.strategy, MergeStrategy::Rebase);
    }

    #[test]
    fn merge_work_strategy_parses_every_value_and_repo_overrides_global() {
        for (value, expected) in [
            ("rebase", MergeStrategy::Rebase),
            ("squash", MergeStrategy::Squash),
            ("merge", MergeStrategy::Merge),
        ] {
            let cfg = merge_work(Some(merge_strategy_section(value)), None, None).expect("merge");
            assert_eq!(cfg.merge.strategy, expected, "{value}");
        }
        let cfg = merge_work(
            Some(merge_strategy_section("merge")),
            Some(merge_strategy_section("squash")),
            None,
        )
        .expect("merge");
        assert_eq!(cfg.merge.strategy, MergeStrategy::Squash);
    }

    #[test]
    fn merge_work_strategy_rejects_unknown_value() {
        let err = merge_work(Some(merge_strategy_section("octopus")), None, None)
            .expect_err("unknown strategy");
        assert!(
            matches!(&err, ConfigError::InvalidMergeStrategy { value } if value == "octopus"),
            "{err:?}"
        );
    }

    #[test]
    fn load_merge_section_parses_strategy() {
        let cfg = load_global_toml("[work.merge]\nstrategy = \"squash\"\n").expect("load");
        assert_eq!(cfg.work.merge.strategy, MergeStrategy::Squash);
    }

    #[test]
    fn merge_work_checks_gate_defaults_to_waiting_with_a_timeout_and_no_verify_command() {
        let cfg = merge_work(None, None, None).expect("should merge");
        assert!(cfg.merge.wait_for_checks);
        assert_eq!(cfg.merge.checks_timeout_secs, DEFAULT_CHECKS_TIMEOUT_SECS);
        assert_eq!(cfg.merge.verify_command, None);
    }

    #[test]
    fn merge_work_checks_gate_keys_repo_override_global() {
        let global = RawWorkConfig {
            merge: Some(RawMergeConfig {
                wait_for_checks: Some(true),
                checks_timeout_secs: Some(600),
                verify_command: Some("make test".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            merge: Some(RawMergeConfig {
                wait_for_checks: Some(false),
                verify_command: Some("cargo test".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        assert!(!cfg.merge.wait_for_checks);
        assert_eq!(cfg.merge.checks_timeout_secs, 600);
        assert_eq!(cfg.merge.verify_command, Some("cargo test".to_string()));
    }

    #[test]
    fn load_work_merge_section_parses_the_checks_gate_keys() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work.merge]
            wait_for_checks = false
            checks_timeout_secs = 120
            verify_command = "cargo test"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert!(!cfg.work.merge.wait_for_checks);
        assert_eq!(cfg.work.merge.checks_timeout_secs, 120);
        assert_eq!(
            cfg.work.merge.verify_command,
            Some("cargo test".to_string())
        );
    }

    #[test]
    fn merge_work_batch_conflict_prompt_repo_overrides_global() {
        let global = RawWorkConfig {
            merge: Some(RawMergeConfig {
                batch_conflict_prompt: Some("global {ticket_list}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            merge: Some(RawMergeConfig {
                batch_conflict_prompt: Some("repo {ticket_list}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global.clone()), Some(repo), None).expect("should merge");
        assert_eq!(
            cfg.merge.batch_conflict_prompt,
            Some("repo {ticket_list}".to_string())
        );

        let cfg = merge_work(Some(global), None, None).expect("should merge");
        assert_eq!(
            cfg.merge.batch_conflict_prompt,
            Some("global {ticket_list}".to_string())
        );
    }

    #[test]
    fn merge_work_batch_conflict_prompt_coexists_with_single_ticket_prompt_file() {
        // `batch_conflict_prompt` is a separate template for the combined
        // session, not a third single-ticket prompt source, so it never
        // trips the prompt/prompt_file conflict check.
        let global = RawWorkConfig {
            merge: Some(RawMergeConfig {
                prompt_file: Some("/abs/prompts/merge.md".to_string()),
                batch_conflict_prompt: Some("batch {ticket_list}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), None, None).expect("should merge");
        assert_eq!(
            cfg.merge.prompt_file,
            Some("/abs/prompts/merge.md".to_string())
        );
        assert_eq!(
            cfg.merge.batch_conflict_prompt,
            Some("batch {ticket_list}".to_string())
        );
    }

    #[test]
    fn load_work_merge_section_parses_batch_conflict_prompt() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work.merge]
            batch_conflict_prompt = "resolve these: {ticket_list}"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.merge.batch_conflict_prompt,
            Some("resolve these: {ticket_list}".to_string())
        );
    }

    #[test]
    fn merge_work_repo_overrides_merge_section_field_by_field() {
        let global = RawWorkConfig {
            merge: Some(RawMergeConfig {
                prompt: Some("/merge-conflict {key} {branch} {base}".to_string()),
                prompt_file: None,
                model: Some("opus".to_string()),
                batch_conflict_prompt: None,
                consolidate_memories: None,
                strategy: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            merge: Some(RawMergeConfig {
                prompt: None,
                prompt_file: None,
                model: Some("sonnet".to_string()),
                batch_conflict_prompt: None,
                consolidate_memories: None,
                strategy: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        // Overridden field wins.
        assert_eq!(cfg.merge.model, Some("sonnet".to_string()));
        // Non-overridden fields fall back to global.
        assert_eq!(
            cfg.merge.prompt,
            Some("/merge-conflict {key} {branch} {base}".to_string())
        );
    }

    #[test]
    fn merge_work_merge_prompt_and_prompt_file_both_set_is_a_config_error() {
        let global = RawWorkConfig {
            merge: Some(RawMergeConfig {
                prompt: Some("/merge-conflict {key}".to_string()),
                prompt_file: Some("/abs/prompts/merge.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), None, None).expect_err("should reject conflict");
        match err {
            ConfigError::PromptSourceConflict { section } => {
                assert_eq!(section, "work.merge");
            }
            other => panic!("expected PromptSourceConflict, got {other:?}"),
        }
        let msg = err.to_string();
        assert!(msg.contains("prompt"));
        assert!(msg.contains("prompt_file"));
        assert!(msg.contains("work.merge"));
    }

    #[test]
    fn merge_work_merge_cross_file_prompt_conflict_is_a_config_error() {
        // Global sets `prompt`, repo sets `prompt_file`: no silent
        // precedence between the two, even across files.
        let global = RawWorkConfig {
            merge: Some(RawMergeConfig {
                prompt: Some("/merge-conflict {key}".to_string()),
                prompt_file: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            merge: Some(RawMergeConfig {
                prompt_file: Some("/abs/prompts/merge.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), Some(repo), None).expect_err("should reject conflict");
        match err {
            ConfigError::PromptSourceConflict { section } => {
                assert_eq!(section, "work.merge");
            }
            other => panic!("expected PromptSourceConflict, got {other:?}"),
        }
    }

    #[test]
    fn load_work_merge_section_parses_fields() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work.merge]
            prompt = "/merge-conflict {key} {branch} {base}"
            model = "opus"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: None,
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.merge.prompt,
            Some("/merge-conflict {key} {branch} {base}".to_string())
        );
        assert_eq!(cfg.work.merge.model, Some("opus".to_string()));
    }

    #[test]
    fn load_repo_local_relative_merge_prompt_file_resolves_against_repo_dir() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [work.merge]
            prompt_file = "prompts/merge.md"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.merge.prompt_file,
            Some(
                dir.path()
                    .join("prompts/merge.md")
                    .to_string_lossy()
                    .into_owned()
            )
        );
    }

    #[test]
    fn merge_work_relative_merge_prompt_file_from_global_only_is_a_config_error() {
        let global = RawWorkConfig {
            merge: Some(RawMergeConfig {
                prompt_file: Some("relative/merge.md".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), None, None).expect_err("should reject relative path");
        match err {
            ConfigError::RelativePathRequiresRepoConfig { field, value } => {
                assert_eq!(field, "work.merge.prompt_file");
                assert_eq!(value, "relative/merge.md");
            }
            other => panic!("expected RelativePathRequiresRepoConfig, got {other:?}"),
        }
    }

    #[test]
    fn merge_work_review_watch_bad_on_bots_done_is_a_config_error() {
        let global = RawWorkConfig {
            review_watch: Some(RawReviewWatchConfig {
                on_bots_done: Some("sometimes".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = merge_work(Some(global), None, None).expect_err("should reject bad value");
        match err {
            ConfigError::InvalidOnBotsDone { value } => assert_eq!(value, "sometimes"),
            other => panic!("expected InvalidOnBotsDone, got {other:?}"),
        }
    }

    #[test]
    fn merge_work_repo_lane_replaces_global_lane_whole() {
        let mut global_lanes = BTreeMap::new();
        global_lanes.insert(
            "partner-integrations".to_string(),
            RawLaneConfig {
                repo: Some("/global/axiom".to_string()),
                base_branch: Some("main".to_string()),
                model: Some("fable".to_string()),
                ..Default::default()
            },
        );
        let global = RawWorkConfig {
            lanes: global_lanes,
            ..Default::default()
        };

        // The repo-local lane sets only `repo`; because lanes replace as a
        // whole rather than merging field by field, `base_branch`/`model`
        // from the global lane must NOT leak through.
        let mut repo_lanes = BTreeMap::new();
        repo_lanes.insert(
            "partner-integrations".to_string(),
            RawLaneConfig {
                repo: Some("/repo-local/axiom".to_string()),
                ..Default::default()
            },
        );
        let repo = RawWorkConfig {
            lanes: repo_lanes,
            ..Default::default()
        };

        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        let lane = cfg.lanes.get("partner-integrations").unwrap();
        assert_eq!(lane.repo, "/repo-local/axiom");
        assert_eq!(lane.base_branch, None);
        assert_eq!(lane.model, None);
    }

    #[test]
    fn merge_work_lanes_merge_by_name_keeping_global_lanes_not_overridden() {
        let mut global_lanes = BTreeMap::new();
        global_lanes.insert(
            "lane-a".to_string(),
            RawLaneConfig {
                repo: Some("/global/a".to_string()),
                ..Default::default()
            },
        );
        global_lanes.insert(
            "lane-b".to_string(),
            RawLaneConfig {
                repo: Some("/global/b".to_string()),
                ..Default::default()
            },
        );
        let global = RawWorkConfig {
            lanes: global_lanes,
            ..Default::default()
        };

        let mut repo_lanes = BTreeMap::new();
        repo_lanes.insert(
            "lane-b".to_string(),
            RawLaneConfig {
                repo: Some("/repo-local/b".to_string()),
                ..Default::default()
            },
        );
        let repo = RawWorkConfig {
            lanes: repo_lanes,
            ..Default::default()
        };

        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        assert_eq!(cfg.lanes.get("lane-a").unwrap().repo, "/global/a");
        assert_eq!(cfg.lanes.get("lane-b").unwrap().repo, "/repo-local/b");
    }

    #[test]
    fn load_repo_local_tskmstr_toml_overrides_work_section() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work]
            worktree_root = "~/Worktrees"

            [work.lanes.solo]
            repo = "/global/solo"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [work]
            worktree_root = "/repo/worktrees"

            [work.lanes.solo]
            repo = "/repo-local/solo"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(cfg.work.worktree_root, Some("/repo/worktrees".to_string()));
        assert_eq!(cfg.work.lanes.get("solo").unwrap().repo, "/repo-local/solo");
    }

    // --- memory budget (GitHub issue #66) ---

    fn load_global_work(work_toml: &str) -> Result<Config, ConfigError> {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            format!(
                r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"

            [work]
            {work_toml}
            "#
            ),
        )
        .unwrap();
        load(&ConfigPaths {
            global: global_path,
            repo: None,
        })
    }

    #[test]
    fn copy_dirs_is_empty_by_default() {
        let cfg = load_global_work("").expect("should load");
        assert!(cfg.work.copy_dirs.is_empty());
    }

    #[test]
    fn copy_dirs_parses_a_list_of_relative_paths() {
        let cfg = load_global_work("copy_dirs = [\"deps\", \"assets/node_modules\"]")
            .expect("should load");
        assert_eq!(
            cfg.work.copy_dirs,
            vec!["deps".to_string(), "assets/node_modules".to_string()]
        );
    }

    #[test]
    fn copy_dirs_rejects_paths_that_escape_the_worktree() {
        for bad in ["../deps", "/deps", ""] {
            let err = load_global_work(&format!("copy_dirs = [\"{bad}\"]")).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidCopyDir { .. }),
                "{bad}: {err:?}"
            );
        }
    }

    #[test]
    fn repo_copy_dirs_replace_global_as_a_whole_list() {
        let global = RawWorkConfig {
            copy_dirs: Some(vec!["deps".to_string()]),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            copy_dirs: Some(vec![]),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        assert!(cfg.copy_dirs.is_empty());
    }

    #[test]
    fn agent_env_is_empty_by_default() {
        let cfg = load_global_work("").expect("should load");
        assert!(cfg.work.agent_env.is_empty());
    }

    #[test]
    fn agent_env_parses_a_table_of_variables() {
        let cfg = load_global_work("[work.agent_env]\nTMPDIR = \"@system-tmp\"\nFOO = \"bar\"")
            .expect("should load");
        assert_eq!(
            cfg.work.agent_env,
            BTreeMap::from([
                ("FOO".to_string(), "bar".to_string()),
                ("TMPDIR".to_string(), "@system-tmp".to_string()),
            ])
        );
    }

    #[test]
    fn agent_env_rejects_a_reserved_key_or_an_unknown_sentinel() {
        for entry in ["TSKMSTR_RUN_ID = \"1\"", "TMPDIR = \"@system-temp\""] {
            let err = load_global_work(&format!("[work.agent_env]\n{entry}")).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidAgentEnv { .. }),
                "{entry}: {err:?}"
            );
        }
    }

    #[test]
    fn repo_agent_env_overrides_global_entries_key_by_key() {
        let global = RawWorkConfig {
            agent_env: Some(BTreeMap::from([
                ("TMPDIR".to_string(), "/global".to_string()),
                ("FOO".to_string(), "global".to_string()),
            ])),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            agent_env: Some(BTreeMap::from([(
                "TMPDIR".to_string(),
                "/repo".to_string(),
            )])),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        assert_eq!(
            cfg.agent_env,
            BTreeMap::from([
                ("FOO".to_string(), "global".to_string()),
                ("TMPDIR".to_string(), "/repo".to_string()),
            ])
        );
    }

    #[test]
    fn worktree_env_is_empty_by_default_and_targets_env_local_override() {
        let cfg = load_global_work("").expect("should load");
        assert!(cfg.work.worktree_env.vars.is_empty());
        assert_eq!(cfg.work.worktree_env.file, ".env.local.override");
    }

    #[test]
    fn worktree_env_parses_a_table_of_templates_and_a_file() {
        let cfg = load_global_work(
            "worktree_env_file = \".env.wt\"\n[work.worktree_env]\nDB = \"app_test_{worktree_hash}\"",
        )
        .expect("should load");
        assert_eq!(
            cfg.work.worktree_env.vars,
            BTreeMap::from([("DB".to_string(), "app_test_{worktree_hash}".to_string())])
        );
        assert_eq!(cfg.work.worktree_env.file, ".env.wt");
    }

    #[test]
    fn worktree_env_rejects_a_bad_key_or_an_unknown_placeholder() {
        for entry in ["\"MY-DB\" = \"x\"", "DB = \"x_{ticket}\""] {
            let err = load_global_work(&format!("[work.worktree_env]\n{entry}")).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidWorktreeEnv { .. }),
                "{entry}: {err:?}"
            );
        }
    }

    #[test]
    fn worktree_env_file_rejects_paths_that_escape_the_worktree() {
        for bad in ["../.env", "/tmp/.env", ""] {
            let err = load_global_work(&format!("worktree_env_file = \"{bad}\"")).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidWorktreeEnvFile { .. }),
                "{bad}: {err:?}"
            );
        }
    }

    #[test]
    fn repo_worktree_env_overrides_global_entries_key_by_key() {
        let global = RawWorkConfig {
            worktree_env: Some(BTreeMap::from([
                ("DB".to_string(), "global".to_string()),
                ("FOO".to_string(), "global".to_string()),
            ])),
            worktree_env_file: Some(".env.global".to_string()),
            ..Default::default()
        };
        let repo = RawWorkConfig {
            worktree_env: Some(BTreeMap::from([("DB".to_string(), "repo".to_string())])),
            ..Default::default()
        };
        let cfg = merge_work(Some(global), Some(repo), None).expect("should merge");
        assert_eq!(
            cfg.worktree_env.vars,
            BTreeMap::from([
                ("DB".to_string(), "repo".to_string()),
                ("FOO".to_string(), "global".to_string()),
            ])
        );
        assert_eq!(cfg.worktree_env.file, ".env.global");
    }

    #[test]
    fn memory_admission_is_off_by_default_with_a_two_gigabyte_lane_estimate() {
        let cfg = load_global_work("").expect("should load");
        assert_eq!(cfg.work.memory.budget_bytes, None);
        assert_eq!(
            cfg.work.memory.default_lane_estimate_bytes,
            2 * crate::runs::footprint::GIB
        );
    }

    #[test]
    fn memory_budget_and_lane_estimate_are_read_in_gigabytes() {
        let cfg = load_global_work("memory_budget_gb = 20\nlane_memory_estimate_gb = 1.5")
            .expect("should load");
        assert_eq!(
            cfg.work.memory.budget_bytes,
            Some(20 * crate::runs::footprint::GIB)
        );
        assert_eq!(
            cfg.work.memory.default_lane_estimate_bytes,
            3 * crate::runs::footprint::GIB / 2
        );
    }

    #[test]
    fn admission_wait_defaults_to_60_minutes_and_is_configurable() {
        let cfg = load_global_work("").expect("should load");
        assert_eq!(cfg.work.memory.admission_wait_mins, 60);
        let cfg = load_global_work("admission_wait_mins = 5").expect("should load");
        assert_eq!(cfg.work.memory.admission_wait_mins, 5);
    }

    #[test]
    fn a_non_positive_memory_budget_is_a_config_error() {
        let err = load_global_work("memory_budget_gb = 0").unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::InvalidMemorySize {
                    field: "memory_budget_gb",
                    ..
                }
            ),
            "{err:?}"
        );
        let err = load_global_work("lane_memory_estimate_gb = -1").unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::InvalidMemorySize {
                    field: "lane_memory_estimate_gb",
                    ..
                }
            ),
            "{err:?}"
        );
    }

    // --- usage admission: `[agent.<runner>]` and `[dispatch]` (GitHub
    // issue #114) ---

    /// Loads a global config holding the required Jira fields plus `extra`,
    /// and a repo config of `repo_toml` when given.
    fn load_with(extra: &str, repo_toml: Option<&str>) -> Result<Config, ConfigError> {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            format!(
                "jira_base_url = \"https://global.atlassian.net\"\n\
                 jira_email = \"global@example.com\"\n\
                 default_project_key = \"GLOBAL\"\n{extra}"
            ),
        )
        .unwrap();
        let repo = repo_toml.map(|toml| {
            let path = dir.path().join(".tskmstr.toml");
            fs::write(&path, toml).unwrap();
            path
        });
        load(&ConfigPaths {
            global: global_path,
            repo,
        })
    }

    #[test]
    fn usage_settings_default_to_the_documented_ceilings_and_billing() {
        let cfg = load_with("", None).expect("should load");

        let claude = cfg.usage.for_agent("claude").unwrap();
        assert_eq!(claude.five_hour_ceiling.get(), 0.80);
        assert_eq!(claude.seven_day_ceiling.get(), 0.90);
        assert_eq!(claude.snapshot_max_age_secs, 600);
        assert_eq!(claude.billing, Billing::Subscription);
        assert_eq!(claude.token_budget, None);

        let opencode = cfg.usage.for_agent("opencode").unwrap();
        assert_eq!(opencode.billing, Billing::Metered);
        assert_eq!(opencode.token_budget, None);

        assert!(!cfg.dispatch.allow_paid_fallback);
    }

    #[test]
    fn usage_settings_are_read_per_runner_and_merged_repo_over_global() {
        let cfg = load_with(
            "[agent.claude]\n\
             five_hour_ceiling = 0.7\n\
             seven_day_ceiling = 0.95\n\
             snapshot_max_age_secs = 300\n\
             [agent.opencode]\n\
             billing = \"subscription\"\n\
             token_budget = 2000000\n\
             token_budget_window_hours = 5\n\
             [dispatch]\n\
             allow_paid_fallback = true\n",
            Some("[agent.claude]\nfive_hour_ceiling = 0.6\n"),
        )
        .expect("should load");

        let claude = cfg.usage.for_agent("claude").unwrap();
        assert_eq!(claude.five_hour_ceiling.get(), 0.6, "repo wins");
        assert_eq!(claude.seven_day_ceiling.get(), 0.95, "global kept");
        assert_eq!(claude.snapshot_max_age_secs, 300);

        let opencode = cfg.usage.for_agent("opencode").unwrap();
        assert_eq!(opencode.billing, Billing::Subscription);
        assert_eq!(
            opencode.token_budget,
            Some(TokenBudget {
                tokens: 2_000_000,
                window_secs: 5 * 3600,
            })
        );

        assert!(cfg.dispatch.allow_paid_fallback);
    }

    // --- review import: `[dispatch] max_fix_rounds`, `[review]` (GitHub
    // issue #120) ---

    #[test]
    fn fix_round_cap_and_resolve_imported_default_to_three_and_off() {
        let cfg = load_with("", None).expect("should load");

        assert_eq!(cfg.dispatch.max_fix_rounds, 3);
        assert!(!cfg.review.resolve_imported);
    }

    #[test]
    fn fix_round_cap_and_resolve_imported_merge_repo_over_global() {
        let cfg = load_with(
            "[dispatch]\nmax_fix_rounds = 5\n[review]\nresolve_imported = true\n",
            Some("[dispatch]\nmax_fix_rounds = 1\n"),
        )
        .expect("should load");

        assert_eq!(cfg.dispatch.max_fix_rounds, 1, "repo wins");
        assert!(cfg.review.resolve_imported, "global kept");
    }

    // --- failing-CI fix passes: `[dispatch] fix_failing_ci` (GitHub issue
    // #226) ---

    #[test]
    fn fix_failing_ci_defaults_to_off() {
        let cfg = load_with("", None).expect("should load");

        assert!(!cfg.dispatch.fix_failing_ci);
    }

    #[test]
    fn fix_failing_ci_is_merged_repo_over_global() {
        let cfg = load_with(
            "[dispatch]\nfix_failing_ci = true\n",
            Some("[dispatch]\nfix_failing_ci = false\n"),
        )
        .expect("should load");
        assert!(!cfg.dispatch.fix_failing_ci, "repo wins");

        let cfg = load_with("[dispatch]\nfix_failing_ci = true\n", None).expect("should load");
        assert!(cfg.dispatch.fix_failing_ci, "global kept");
    }

    // --- automerge: `[dispatch] auto_merge` (GitHub issue #243) ---

    #[test]
    fn auto_merge_defaults_to_off() {
        let cfg = load_with("", None).expect("should load");

        assert_eq!(cfg.dispatch.auto_merge, AutoMerge::Off);
    }

    #[test]
    fn auto_merge_parses_each_mode_and_merges_repo_over_global() {
        for (text, mode) in [
            ("off", AutoMerge::Off),
            ("approved", AutoMerge::Approved),
            ("reviewed", AutoMerge::Reviewed),
        ] {
            let cfg = load_with(&format!("[dispatch]\nauto_merge = \"{text}\"\n"), None)
                .expect("should load");
            assert_eq!(cfg.dispatch.auto_merge, mode, "{text}");
        }

        let cfg = load_with(
            "[dispatch]\nauto_merge = \"reviewed\"\n",
            Some("[dispatch]\nauto_merge = \"approved\"\n"),
        )
        .expect("should load");
        assert_eq!(cfg.dispatch.auto_merge, AutoMerge::Approved, "repo wins");
    }

    #[test]
    fn auto_merge_rejects_an_unknown_mode() {
        let err = load_with("[dispatch]\nauto_merge = \"always\"\n", None).unwrap_err();

        assert!(
            matches!(err, ConfigError::InvalidAutoMerge { ref value } if value == "always"),
            "{err:?}"
        );
    }

    #[test]
    fn dispatch_max_lanes_defaults_to_one() {
        let cfg = load_with("", None).expect("should load");
        assert_eq!(cfg.dispatch.max_lanes, DEFAULT_DISPATCH_MAX_LANES);
        assert_eq!(DEFAULT_DISPATCH_MAX_LANES, 1);
    }

    #[test]
    fn dispatch_max_lanes_is_merged_repo_over_global() {
        let cfg = load_with(
            "[dispatch]\nmax_lanes = 3\n",
            Some("[dispatch]\nmax_lanes = 2\n"),
        )
        .expect("should load");
        assert_eq!(cfg.dispatch.max_lanes, 2);

        let cfg = load_with("[dispatch]\nmax_lanes = 3\n", None).expect("should load");
        assert_eq!(cfg.dispatch.max_lanes, 3);
    }

    #[test]
    fn dispatch_tick_secs_defaults_to_a_minute() {
        let cfg = load_with("", None).expect("should load");
        assert_eq!(cfg.dispatch.tick_secs, DEFAULT_DISPATCH_TICK_SECS);
        assert_eq!(DEFAULT_DISPATCH_TICK_SECS, 60);
    }

    #[test]
    fn dispatch_tick_secs_is_merged_repo_over_global() {
        let cfg = load_with(
            "[dispatch]\ntick_secs = 300\n",
            Some("[dispatch]\ntick_secs = 120\n"),
        )
        .expect("should load");
        assert_eq!(cfg.dispatch.tick_secs, 120);
    }

    #[test]
    fn dispatch_tick_secs_below_the_floor_is_raised_to_it() {
        let cfg = load_with("[dispatch]\ntick_secs = 0\n", None).expect("should load");
        assert_eq!(cfg.dispatch.tick_secs, MIN_DISPATCH_TICK_SECS);
    }

    #[test]
    fn dispatch_guardrails_have_defaults() {
        let cfg = load_with("", None).expect("should load");
        assert_eq!(
            cfg.dispatch.max_launches_per_day,
            DEFAULT_DISPATCH_MAX_LAUNCHES_PER_DAY
        );
        assert_eq!(
            cfg.dispatch.stall_notify_mins,
            DEFAULT_DISPATCH_STALL_NOTIFY_MINS
        );
    }

    #[test]
    fn dispatch_guardrails_are_merged_repo_over_global() {
        let cfg = load_with(
            "[dispatch]\nmax_launches_per_day = 9\nstall_notify_mins = 90\n",
            Some("[dispatch]\nmax_launches_per_day = 4\n"),
        )
        .expect("should load");
        assert_eq!(cfg.dispatch.max_launches_per_day, 4, "repo wins");
        assert_eq!(cfg.dispatch.stall_notify_mins, 90, "global fills the gap");
    }

    #[test]
    fn a_token_budget_window_defaults_to_five_hours() {
        let cfg = load_with("[agent.opencode]\ntoken_budget = 1000\n", None).expect("should load");
        assert_eq!(
            cfg.usage.for_agent("opencode").unwrap().token_budget,
            Some(TokenBudget {
                tokens: 1000,
                window_secs: 5 * 3600,
            })
        );
    }

    #[test]
    fn invalid_usage_settings_are_config_errors() {
        let err = load_with("[agent.claude]\nbilling = \"free\"\n", None).unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidBilling { ref value } if value == "free"),
            "{err:?}"
        );

        let err = load_with("[agent.claude]\nfive_hour_ceiling = 0\n", None).unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::InvalidUsageCeiling {
                    field: "five_hour_ceiling",
                    ..
                }
            ),
            "{err:?}"
        );
    }

    // --- per-runner models (GitHub issue #143) ---

    #[test]
    fn builtin_models_are_one_default_per_runner_plus_the_claude_probe() {
        let claude = AgentKind::Claude.builtin_models();
        assert_eq!(claude.default_model, "opus");
        assert_eq!(claude.usage_probe_model, Some("haiku"));

        let opencode = AgentKind::Opencode.builtin_models();
        assert_eq!(opencode.default_model, "venice/z-ai-glm-5-3-flash");
        assert_eq!(opencode.usage_probe_model, None);
    }

    #[test]
    fn runner_models_are_unset_when_no_agent_table_sets_them() {
        let cfg = load_with("", None).expect("should load");

        assert_eq!(
            cfg.models.for_kind(AgentKind::Claude),
            &RunnerModels::default()
        );
        assert_eq!(
            cfg.models.for_kind(AgentKind::Opencode),
            &RunnerModels::default()
        );
    }

    #[test]
    fn runner_models_merge_key_by_key_repo_over_global() {
        let cfg = load_with(
            "[agent.claude]\n\
             default_model = \"sonnet\"\n\
             usage_probe_model = \"haiku-global\"\n\
             [agent.opencode]\n\
             default_model = \"venice/global\"\n",
            Some("[agent.claude]\ndefault_model = \"opus\"\n"),
        )
        .expect("should load");

        let claude = cfg.models.for_kind(AgentKind::Claude);
        assert_eq!(claude.default_model.as_deref(), Some("opus"), "repo wins");
        assert_eq!(
            claude.usage_probe_model.as_deref(),
            Some("haiku-global"),
            "global kept"
        );
        assert_eq!(
            cfg.models
                .for_kind(AgentKind::Opencode)
                .default_model
                .as_deref(),
            Some("venice/global")
        );
    }

    #[test]
    fn a_usage_probe_model_on_a_runner_without_a_probe_is_a_config_error() {
        let err =
            load_with("[agent.opencode]\nusage_probe_model = \"venice/x\"\n", None).unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::UsageProbeModelUnsupported { runner: "opencode" }
            ),
            "{err:?}"
        );
    }

    // --- `[agent.<runner>] mode` (GitHub issue #194) ---

    #[test]
    fn runner_mode_defaults_to_process() {
        let cfg = load_with("", None).expect("should load");
        assert_eq!(
            cfg.models.for_kind(AgentKind::Opencode).mode,
            RunnerMode::Process
        );
        assert_eq!(
            cfg.models.for_kind(AgentKind::Claude).mode,
            RunnerMode::Process
        );
    }

    #[test]
    fn runner_mode_server_parses_and_repo_overrides_global() {
        let cfg = load_with(
            "[agent.opencode]\nmode = \"process\"\n",
            Some("[agent.opencode]\nmode = \"server\"\n"),
        )
        .expect("should load");
        assert_eq!(
            cfg.models.for_kind(AgentKind::Opencode).mode,
            RunnerMode::Server
        );
    }

    #[test]
    fn an_unknown_runner_mode_is_a_config_error() {
        let err = load_with("[agent.opencode]\nmode = \"attach\"\n", None).unwrap_err();
        assert!(
            matches!(&err, ConfigError::InvalidRunnerMode { value } if value == "attach"),
            "{err:?}"
        );
    }

    #[test]
    fn server_mode_on_a_runner_without_one_is_a_config_error() {
        let err = load_with("[agent.claude]\nmode = \"server\"\n", None).unwrap_err();
        assert!(
            matches!(err, ConfigError::ServerModeUnsupported { runner: "claude" }),
            "{err:?}"
        );
    }

    #[test]
    fn an_agent_table_with_only_usage_keys_keeps_the_default_runner() {
        let cfg = load_with("[agent.opencode]\nbilling = \"metered\"\n", None).expect("loads");
        assert_eq!(cfg.agent, AgentKind::Claude);
        assert!(cfg.agent_fallbacks.is_empty());
    }

    // --- relative lane `repo` / `[work.audit].dir` paths (GitHub issue #5
    // phase 2) ---

    #[test]
    fn load_repo_local_relative_lane_repo_resolves_against_repo_dir() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [work.lanes.tskmstr]
            repo = "."
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.lanes.get("tskmstr").unwrap().repo,
            dir.path().to_string_lossy()
        );
    }

    #[test]
    fn load_repo_local_relative_audit_dir_resolves_against_repo_dir() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [work.audit]
            dir = "."
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        assert_eq!(
            cfg.work.audit.dir,
            Some(dir.path().to_string_lossy().into_owned())
        );
    }

    #[test]
    fn load_repo_local_relative_lane_repo_resolves_against_repo_dir_with_subpath() {
        let dir = tempdir().unwrap();
        let global_path = dir.path().join("config.toml");
        fs::write(
            &global_path,
            r#"
            jira_base_url = "https://global.atlassian.net"
            jira_email = "global@example.com"
            default_project_key = "GLOBAL"
            "#,
        )
        .unwrap();

        let repo_path = dir.path().join(".tskmstr.toml");
        fs::write(
            &repo_path,
            r#"
            [work.lanes.sibling]
            repo = "../other-repo"
            "#,
        )
        .unwrap();

        let paths = ConfigPaths {
            global: global_path,
            repo: Some(repo_path),
        };
        let cfg = load(&paths).expect("should load");
        let expected = dir.path().join("../other-repo");
        assert_eq!(
            cfg.work.lanes.get("sibling").unwrap().repo,
            expected.to_string_lossy()
        );
    }

    #[test]
    fn merge_work_relative_lane_repo_from_global_only_is_a_config_error() {
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "solo".to_string(),
            RawLaneConfig {
                repo: Some("relative/solo".to_string()),
                ..Default::default()
            },
        );
        let global = RawWorkConfig {
            lanes,
            ..Default::default()
        };

        let err = merge_work(Some(global), None, None).expect_err("should reject relative path");
        match err {
            ConfigError::RelativePathRequiresRepoConfig { field, value } => {
                assert_eq!(field, "work.lanes.solo.repo");
                assert_eq!(value, "relative/solo");
            }
            other => panic!("expected RelativePathRequiresRepoConfig, got {other:?}"),
        }
    }

    #[test]
    fn merge_work_relative_audit_dir_from_global_only_is_a_config_error() {
        let global = RawWorkConfig {
            audit: Some(RawAuditConfig {
                dir: Some("relative/axiom".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = merge_work(Some(global), None, None).expect_err("should reject relative path");
        match err {
            ConfigError::RelativePathRequiresRepoConfig { field, value } => {
                assert_eq!(field, "work.audit.dir");
                assert_eq!(value, "relative/axiom");
            }
            other => panic!("expected RelativePathRequiresRepoConfig, got {other:?}"),
        }
    }

    #[test]
    fn merge_work_relative_lane_repo_with_repo_dir_resolves_against_it() {
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "solo".to_string(),
            RawLaneConfig {
                repo: Some(".".to_string()),
                ..Default::default()
            },
        );
        let repo = RawWorkConfig {
            lanes,
            ..Default::default()
        };

        let cfg = merge_work(None, Some(repo), Some(Path::new("/repo/solo")))
            .expect("should resolve against repo_dir");
        assert_eq!(cfg.lanes.get("solo").unwrap().repo, "/repo/solo");
    }

    #[test]
    fn merge_work_lane_absolute_repo_is_unaffected_by_repo_dir() {
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "solo".to_string(),
            RawLaneConfig {
                repo: Some("/absolute/solo".to_string()),
                ..Default::default()
            },
        );
        let repo = RawWorkConfig {
            lanes,
            ..Default::default()
        };

        let cfg = merge_work(None, Some(repo), Some(Path::new("/repo/dir")))
            .expect("absolute paths pass through unchanged");
        assert_eq!(cfg.lanes.get("solo").unwrap().repo, "/absolute/solo");
    }

    #[test]
    fn merge_work_lane_tilde_repo_is_unaffected_by_repo_dir() {
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "solo".to_string(),
            RawLaneConfig {
                repo: Some("~/Projects/solo".to_string()),
                ..Default::default()
            },
        );
        let repo = RawWorkConfig {
            lanes,
            ..Default::default()
        };

        let cfg = merge_work(None, Some(repo), Some(Path::new("/repo/dir")))
            .expect("tilde paths pass through unexpanded and unresolved");
        assert_eq!(cfg.lanes.get("solo").unwrap().repo, "~/Projects/solo");
    }

    #[test]
    fn merge_work_relative_lane_inherited_from_global_with_repo_dir_present_still_errors() {
        // Even when merge_work is given a repo_dir (e.g. the repo-local
        // config's own directory, for a *different* section's relative
        // path), a lane that itself came only from the global config still
        // has no defining directory of its own -- repo_dir must not leak
        // across to a value it didn't define.
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "solo".to_string(),
            RawLaneConfig {
                repo: Some("relative/solo".to_string()),
                ..Default::default()
            },
        );
        let global = RawWorkConfig {
            lanes,
            ..Default::default()
        };

        let err = merge_work(Some(global), None, Some(Path::new("/repo/dir")))
            .expect_err("a global-only lane has no defining repo dir even when one is given");
        assert!(matches!(
            err,
            ConfigError::RelativePathRequiresRepoConfig { .. }
        ));
    }
}
