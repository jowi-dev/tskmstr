//! `tm check`: a read-only drift report for a repo already onboarded by `tm
//! init` (GitHub issue #38). It answers "is this repo up to date with the
//! tskmstr binary running it?" three ways:
//!
//! - **The schema_version stamp** ([`crate::config::manifest`]): does the
//!   repo's `.tskmstr.toml` carry the revision this binary expects, an older
//!   one, or a newer one?
//! - **The same structural presence checks `tm init` runs and discards**:
//!   does every configured lane have a prompt file where a run would look
//!   for it, does every configured session's `prompt_file` (when set) exist
//!   where its launcher would read it, does every configured session's
//!   leading `/skill` exist somewhere this binary would find it, and does
//!   every skill a lane prompt names (GitHub issue #205) exist?
//! - **Expected config keys** ([`manifest::EXPECTED_CONFIG_KEYS`], GitHub
//!   issue #74): is every key a newer feature registered set in the repo or
//!   global config? A missing key is named with its suggested value; a
//!   missing *recommended* key is advisory and doesn't affect the exit code.
//!
//! It also reports **the model every launch surface resolves** per runner
//! (GitHub issue #143, [`crate::work::model`]), flagging a configured model
//! the runner it would be used with rejects. That check needs the merged
//! config, so it is skipped with a note when the config doesn't load.
//!
//! When a configured prompt names a thatch skill, it also reports **thatch's
//! health** (GitHub issue #207): `thatch` missing from PATH, a `thatch
//! --version` older than [`MIN_THATCH_VERSION`], and a named skill whose
//! `SKILL.md` description limits it to an agent other than the runner. These
//! come from [`run_check`] only, not [`collect_findings`], since `tm update`
//! has no fix for them.
//!
//! The first three are presence-only. `tm check` never diffs a scaffolded
//! asset's *contents* against its template — lane prompts and skills are
//! meant to be edited after `tm init` writes them (GitHub issue #30's
//! agent-assisted setup edits them on purpose), so a content diff would flag
//! normal customization as drift. It reads a lane prompt only to learn which
//! skills it names, then checks those are present.
//! See [`crate::config::manifest::CURRENT_SCHEMA_VERSION`]'s doc comment for
//! the same point made from the stamp's side.
//!
//! This module performs no filesystem writes: it is safe to run at any time,
//! including in CI, without risking the repo-local config or any scaffolded
//! asset.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;
use toml_edit::{DocumentMut, Item};

use crate::agent::AgentRunner;
use crate::config::BackendKind;
use crate::config::ConfigPaths;
use crate::config::manifest::{self, DefaultValue, ExpectedConfigKey, KeySeverity, StampStatus};

use super::init::{existing_lane_prompt_path, resolve_repo_relative, str_at};

/// Errors surfaced by `tm check`. An un-onboarded repo (no `.tskmstr.toml`
/// at all) is one of these, not a drift finding: there is nothing to report
/// drift against.
#[derive(Debug, Error)]
pub enum CheckCliError {
    /// `.tskmstr.toml` doesn't exist. Distinct from
    /// [`CheckCliError::ParseRepoConfig`]: a missing file means the repo was
    /// never onboarded (or the command is running outside one), not that an
    /// existing file has gone bad.
    #[error("no {path} found; this repo hasn't been onboarded — run `tm init` first")]
    MissingRepoConfig { path: PathBuf },
    /// `ctx.paths.repo` itself is `None` (no working directory to resolve a
    /// repo-local config against), mirroring [`super::init::InitCliError::NoRepoDir`].
    #[error("cannot determine where .tskmstr.toml would live (no working directory)")]
    NoRepoDir,
    /// The repo config exists but isn't valid TOML. Mirrors
    /// [`super::init::InitCliError::ParseRepoConfig`]'s shape so the two
    /// commands report the same failure the same way.
    #[error("failed to parse {path}: {source}")]
    ParseRepoConfig {
        path: PathBuf,
        source: toml_edit::TomlError,
    },
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Dependencies for [`run_check`], mirroring `InitContext` but trimmed to
/// what a read-only report needs: no keychain, no ticket provider, no
/// prompter (there is nothing to ask).
pub struct CheckContext<'a> {
    /// Where the repo-local `.tskmstr.toml` lives.
    pub paths: &'a ConfigPaths,
    /// Home directory, for resolving `~/`-rooted paths and user-level
    /// skills, matching `tm init`'s resolution rules.
    pub home: &'a Path,
    /// The AI coding agent this repo is configured to use (or the default,
    /// when unconfigured) — resolves default session prompts and skill
    /// directories the same way `tm init` does.
    pub runner: &'a dyn AgentRunner,
    /// What `thatch --version` reported (GitHub issue #207), probed by the
    /// caller with [`probe_thatch`] so tests don't depend on the host.
    pub thatch: ThatchProbe,
}

/// The thatch install on PATH, as `tm check` sees it from `thatch
/// --version` alone. tm never links against thatch or reads its database
/// or config: the CLI's output and the skill files are the whole contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThatchProbe {
    /// Not probed, so the thatch findings are skipped. `tm update` passes
    /// this: it has no fix for thatch health and leaves it to `tm check`.
    Unchecked,
    /// `thatch` is not on PATH.
    Missing,
    /// `thatch` ran. `version` is its trimmed `--version` output, or `None`
    /// when it failed or printed nothing; an unreadable version is not
    /// reported, since it says nothing about the floor either way.
    Installed { version: Option<String> },
}

/// The oldest thatch whose skills tm's scaffolded prompts are written
/// against (the `thatch-refine` and `thatch-review-response` era). An older
/// install is reported as drift, not refused: the prompts still launch.
pub const MIN_THATCH_VERSION: &str = "0.3.0";

/// Run `thatch --version` to see what is on PATH.
pub fn probe_thatch() -> ThatchProbe {
    match std::process::Command::new("thatch")
        .arg("--version")
        .output()
    {
        Err(err) if err.kind() == io::ErrorKind::NotFound => ThatchProbe::Missing,
        Err(_) => ThatchProbe::Installed { version: None },
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            ThatchProbe::Installed {
                version: (output.status.success() && !text.is_empty()).then_some(text),
            }
        }
    }
}

/// One line of drift between this repo's `.tskmstr.toml` and what the
/// running `tm init` would expect of it today. Each variant renders as
/// exactly one human-readable, actionable line via [`std::fmt::Display`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftFinding {
    /// No `schema_version` key was found (or it wasn't an integer — treated
    /// identically to absent, since a hand-edited non-integer value carries
    /// no usable version information either way; see [`stamp_finding`]'s
    /// doc comment for the reasoning).
    StampMissing,
    /// The stamp is older than [`manifest::CURRENT_SCHEMA_VERSION`]: an
    /// older tskmstr onboarded this repo.
    StampStale { found: i64 },
    /// The stamp is newer than [`manifest::CURRENT_SCHEMA_VERSION`]: a
    /// newer tskmstr onboarded this repo than is running this check.
    StampNewer { found: i64 },
    /// A configured lane's prompt file doesn't exist where a lane run would
    /// look for it — the same check `tm init`'s
    /// `audit_existing_lane_prompts` runs on every re-run, but reported
    /// instead of offered a scaffold.
    MissingLanePrompt { lane: String, path: PathBuf },
    /// A configured session's `prompt_file` doesn't exist where its launcher
    /// would read it — the same missing file `tm work`'s audit/create/
    /// review_watch launchers turn into a launch-time error (GitHub issue
    /// #42, PR #46), reported ahead of the launch instead. `session` names
    /// which `[work.*]` section it came from (e.g. `"work.create"`).
    MissingSessionPrompt { session: String, path: PathBuf },
    /// A lane declares a delegation `subagent` (GitHub issue #52) but the
    /// runner's agent-definition file that name points at doesn't exist —
    /// the delegation section in its prompt names an agent nothing defines.
    /// Structural, like [`DriftFinding::MissingLanePrompt`]: reported only
    /// for a lane that opted into a subagent, never for one that didn't.
    MissingSubagentDef {
        lane: String,
        agent: String,
        path: PathBuf,
    },
    /// A configured lane's prompt names a skill (as "the `name` skill", the
    /// way the starter lane prompt names its thatch skills, GitHub issue
    /// #205) that exists neither in the lane's repo nor at the user level,
    /// e.g. because thatch isn't installed. Only skills the prompt still
    /// names are checked, so removing a step from the prompt clears it.
    /// `tm update` has no fix for it: the skill has to be installed.
    MissingLaneSkill {
        lane: String,
        name: String,
        repo_path: PathBuf,
        home_path: PathBuf,
    },
    /// A configured session's prompt leads with a `/skill` invocation that
    /// exists neither repo-locally nor at the user level. `session` names
    /// which `[work.*]` section it came from (e.g. `"work.audit"`).
    MissingSkill {
        name: String,
        session: String,
        repo_path: PathBuf,
        home_path: PathBuf,
        /// The configured (or default) session prompt whose leading `/skill`
        /// is missing — not rendered, but carried so `tm update` can hand
        /// the skill to the agent-assisted setup session with the context
        /// `tm init`'s `SetupTasks` records for it.
        prompt: String,
    },
    /// A `prompt_file` value is a relative path whose first component is the
    /// legacy top-level `prompts/` directory (GitHub issue #53), rather than
    /// the canonical `.tskmstr/prompts/`. `key` is the full config key path
    /// (e.g. `work.lanes.widget.prompt_file`, `work.audit.prompt_file`).
    /// There is no additive fix: moving the file and rewriting the key is a
    /// content decision, so this is reported as drift `tm update` cannot
    /// clear on its own.
    LegacyPromptDir { key: String, value: String },
    /// A config key registered in [`manifest::EXPECTED_CONFIG_KEYS`] is set
    /// in neither the repo-local nor the global config (GitHub issue #74).
    /// `key` is its dotted path (e.g. `status_on_pr`); `suggested_default`
    /// is the value `tm update` would write for this repo's backend, or
    /// `None` when there is no safe one to assume. A
    /// [`KeySeverity::Recommended`] key is advisory (see
    /// [`DriftFinding::is_advisory`]).
    MissingConfigKey {
        key: String,
        since_schema_version: i64,
        severity: KeySeverity,
        suggested_default: Option<DefaultValue>,
    },
    /// A configured model whose spelling `runner` rejects
    /// ([`AgentRunner::validate_lane_model`]), so every launch on that
    /// runner skips it down the model chain (GitHub issue #143). `source`
    /// is the key it came from. Advisory when `runner` is only a
    /// priority-routing fallback, where skipping a model spelled for the
    /// preferred runner is expected; drift when it is the preferred runner.
    /// `tm update` has no fix for it.
    RejectedModel {
        runner: String,
        source: String,
        model: String,
        reason: String,
        fallback_only: bool,
    },
    /// The repo's `[agent]` table uses the legacy `runner` / `strategy` /
    /// `order` keys (GitHub issue #192), which still load. `default` and
    /// `available` are the equivalent new keys; `available` is `None` for
    /// a lone `runner`. Advisory, since nothing is broken; `tm update`
    /// rewrites the table after confirmation.
    LegacyAgentKeys {
        default: String,
        available: Option<Vec<String>>,
    },
    /// A configured prompt names a thatch skill (`session` is where it
    /// came from, `skill` the first one named) but `thatch` is not on PATH
    /// (GitHub issue #207). Reported once, for the first such prompt.
    ThatchMissing { session: String, skill: String },
    /// `thatch --version` is older than [`MIN_THATCH_VERSION`]. Reported
    /// only when some configured prompt names a thatch skill.
    ThatchOutdated { found: String, minimum: String },
    /// A thatch skill a configured prompt names says in its description
    /// that it only works on `host`, a different agent than `runner`, the
    /// one this repo launches. `path` is the `SKILL.md` it was read from.
    HostLimitedSkill {
        session: String,
        skill: String,
        host: String,
        runner: String,
        path: PathBuf,
    },
    /// A `thatch-*` skill a configured prompt names has no `SKILL.md` in
    /// `runner`'s repo-local or user-level skills dir (for a `thatch:<name>`
    /// command, no `thatch/<name>.md` in its commands dir), though `thatch` is
    /// installed: `thatch setup` was never run for `runner`, or it installs
    /// that skill only for another agent (Claude Code gets no
    /// `thatch-code-review`, which is opencode only).
    ThatchSkillNotInstalled {
        session: String,
        skill: String,
        runner: String,
    },
}

impl DriftFinding {
    /// `true` for a finding that is worth reporting but isn't drift: a
    /// missing [`KeySeverity::Recommended`] config key, for which tskmstr
    /// already assumes a default. Advisory findings never make `tm check` /
    /// `tm update` exit non-zero.
    pub fn is_advisory(&self) -> bool {
        matches!(
            self,
            DriftFinding::MissingConfigKey {
                severity: KeySeverity::Recommended,
                ..
            } | DriftFinding::RejectedModel {
                fallback_only: true,
                ..
            } | DriftFinding::LegacyAgentKeys { .. }
        )
    }
}

/// `true` when `findings` holds real drift — anything but an
/// [advisory](DriftFinding::is_advisory) finding. Drives `tm check`'s and
/// `tm update`'s exit code: advisory-only results still exit `0`.
pub fn has_drift(findings: &[DriftFinding]) -> bool {
    findings.iter().any(|finding| !finding.is_advisory())
}

impl std::fmt::Display for DriftFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriftFinding::StampMissing => write!(
                f,
                "no schema_version stamp (onboarded before stamping existed); run `tm update` to stamp it"
            ),
            DriftFinding::StampStale { found } => write!(
                f,
                "schema_version stamp is {found}, older than this tskmstr's {} \
                 (onboarded by an older tskmstr); run `tm update` to catch it up",
                manifest::CURRENT_SCHEMA_VERSION
            ),
            DriftFinding::StampNewer { found } => write!(
                f,
                "schema_version stamp is {found}, newer than this tskmstr's {} \
                 (onboarded by a newer tskmstr); update tskmstr",
                manifest::CURRENT_SCHEMA_VERSION
            ),
            DriftFinding::MissingLanePrompt { lane, path } => write!(
                f,
                "lane `{lane}` has no prompt file at {} (a lane run fails preflight without it)",
                path.display()
            ),
            DriftFinding::MissingSessionPrompt { session, path } => write!(
                f,
                "[{session}].prompt_file points at {}, which doesn't exist \
                 (the session fails to launch without it)",
                path.display()
            ),
            DriftFinding::MissingSubagentDef { lane, agent, path } => write!(
                f,
                "lane `{lane}` delegates to subagent `{agent}` but has no definition at {} \
                 (delegation resolves to no declared model)",
                path.display()
            ),
            DriftFinding::MissingSkill {
                name,
                session,
                repo_path,
                home_path,
                ..
            } => write!(
                f,
                "[{session}]'s /{name} skill exists neither at {} nor {}",
                repo_path.display(),
                home_path.display()
            ),
            DriftFinding::MissingLaneSkill {
                lane,
                name,
                repo_path,
                home_path,
            } => write!(
                f,
                "lane `{lane}`'s prompt names the `{name}` skill, which exists neither at {} nor {}",
                repo_path.display(),
                home_path.display()
            ),
            DriftFinding::LegacyPromptDir { key, value } => write!(
                f,
                "`{key}` = \"{value}\" points at the legacy top-level prompts/ directory; \
                 move the file under .tskmstr/prompts/ and update the key"
            ),
            DriftFinding::MissingConfigKey {
                key,
                since_schema_version,
                severity,
                suggested_default,
            } => {
                write!(
                    f,
                    "`{key}` is not set ({} since schema_version {since_schema_version}); ",
                    severity.as_str()
                )?;
                match suggested_default {
                    Some(default) => write!(f, "suggested: {key} = {default}"),
                    None => write!(f, "set it in .tskmstr.toml"),
                }
            }
            DriftFinding::RejectedModel {
                runner,
                source,
                model,
                reason,
                fallback_only,
            } => {
                write!(
                    f,
                    "`{source}` = \"{model}\" is skipped on {runner}: {reason}"
                )?;
                if *fallback_only {
                    write!(
                        f,
                        " ({runner} is a fallback runner; expected when the model is spelled for the preferred one)"
                    )?;
                }
                Ok(())
            }
            DriftFinding::LegacyAgentKeys { default, available } => {
                write!(
                    f,
                    "[agent] uses the legacy runner/strategy/order keys; \
                     `tm update` rewrites them to: default = \"{default}\""
                )?;
                if let Some(available) = available {
                    let quoted: Vec<String> =
                        available.iter().map(|name| format!("\"{name}\"")).collect();
                    write!(f, ", available = [{}]", quoted.join(", "))?;
                }
                Ok(())
            }
            DriftFinding::ThatchMissing { session, skill } => write!(
                f,
                "[{session}] uses the thatch skill `{skill}`, but `thatch` is not on PATH; \
                 install thatch and run `thatch setup` for your agent"
            ),
            DriftFinding::ThatchOutdated { found, minimum } => write!(
                f,
                "thatch {found} is older than {minimum}, the oldest tskmstr's prompts \
                 are written against; update thatch"
            ),
            DriftFinding::HostLimitedSkill {
                session,
                skill,
                host,
                runner,
                path,
            } => write!(
                f,
                "[{session}] uses `{skill}`, which {} marks {host} only, \
                 but this repo runs {runner}",
                path.display()
            ),
            DriftFinding::ThatchSkillNotInstalled {
                session,
                skill,
                runner,
            } => write!(
                f,
                "[{session}] uses `{skill}`, which is not installed for {runner}; \
                 run `thatch setup` for {runner}, or point the prompt at a skill \
                 {runner} has"
            ),
        }
    }
}

/// `tm check`: read `.tskmstr.toml` and report every [`DriftFinding`]
/// between it and what the running `tm init` would expect, writing a
/// human-readable report to `out`. Performs no filesystem writes.
///
/// A missing or unparseable `.tskmstr.toml` is a [`CheckCliError`], not
/// drift: this command only makes sense for a repo `tm init` already
/// touched.
pub fn run_check(
    ctx: &CheckContext,
    out: &mut dyn Write,
) -> Result<Vec<DriftFinding>, CheckCliError> {
    let (doc, repo_config_path) = read_repo_doc(ctx.paths)?;
    let repo_dir = repo_config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    let mut findings = collect_findings(ctx, &doc, &repo_dir);
    findings.extend(thatch_findings(ctx, &doc, &repo_dir));
    let config = crate::config::load(ctx.paths).ok();
    let report = config.as_ref().map(model_report);
    if let Some((_, model_findings)) = &report {
        findings.extend(model_findings.iter().cloned());
    }
    render(&findings, out)?;
    render_models(report.as_ref().map(|(lines, _)| lines.as_slice()), out)?;
    Ok(findings)
}

/// One line of `tm check`'s models report: the model `surface` resolves
/// to on `runner`, and the key it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelLine {
    runner: &'static str,
    surface: String,
    model: String,
    source: String,
}

/// Resolves every launch surface's model on every runner it can launch on
/// (GitHub issue #143), and the [`DriftFinding::RejectedModel`]s the
/// resolution skipped. Lanes run on the preferred runner and every
/// priority-routing fallback; every other surface launches on the
/// preferred runner only.
fn model_report(config: &crate::config::Config) -> (Vec<ModelLine>, Vec<DriftFinding>) {
    use crate::work::model::{ModelCandidate, ModelDefaults, resolve_usage_probe_model};

    let defaults = ModelDefaults::from_config(config);
    let work = &config.work;
    let mut lines = Vec::new();
    let mut findings: Vec<DriftFinding> = Vec::new();
    let runners = std::iter::once((config.agent, false))
        .chain(config.agent_fallbacks.iter().map(|kind| (*kind, true)));
    for (kind, fallback_only) in runners {
        let runner = crate::agent::routing::runner_for(kind);
        let lane_sources: Vec<(String, String, Option<&str>)> = work
            .lanes
            .iter()
            .map(|(name, lane)| {
                (
                    format!("lane {name}"),
                    format!("[work.lanes.{name}] model"),
                    lane.model.as_deref(),
                )
            })
            .collect();
        let session_sources: Vec<(String, String, Option<&str>)> = if fallback_only {
            Vec::new()
        } else {
            vec![
                (
                    "merge session".to_string(),
                    "[work.merge] model".to_string(),
                    work.merge.model.as_deref(),
                ),
                (
                    "audit session".to_string(),
                    "[work.audit] model".to_string(),
                    work.audit.model.as_deref(),
                ),
                (
                    "create session".to_string(),
                    "[work.create] model".to_string(),
                    work.create.model.as_deref(),
                ),
                (
                    "review_watch session".to_string(),
                    "[work.review_watch] model".to_string(),
                    work.review_watch.model.as_deref(),
                ),
                ("init setup session".to_string(), String::new(), None),
            ]
        };
        for (surface, source, model) in lane_sources.iter().chain(&session_sources) {
            let resolved = defaults.resolve(
                runner,
                &[ModelCandidate {
                    source,
                    model: *model,
                }],
            );
            for rejected in resolved.rejected {
                let finding = DriftFinding::RejectedModel {
                    runner: runner.name().to_string(),
                    source: rejected.source,
                    model: rejected.model,
                    reason: rejected.reason,
                    fallback_only,
                };
                if !findings.contains(&finding) {
                    findings.push(finding);
                }
            }
            lines.push(ModelLine {
                runner: runner.name(),
                surface: surface.clone(),
                model: resolved.model,
                source: resolved.source,
            });
        }
        if !fallback_only && let Some(probe) = resolve_usage_probe_model(runner, &config.models) {
            let configured = config.models.for_kind(kind).usage_probe_model.as_deref();
            let source = if configured == Some(probe.as_str()) {
                format!("[agent.{}] usage_probe_model", kind.as_str())
            } else {
                crate::work::model::BUILTIN_SOURCE.to_string()
            };
            if let Some(model) = configured.filter(|m| *m != probe)
                && let Err(reason) = runner.validate_lane_model(model)
            {
                findings.push(DriftFinding::RejectedModel {
                    runner: runner.name().to_string(),
                    source: format!("[agent.{}] usage_probe_model", kind.as_str()),
                    model: model.to_string(),
                    reason,
                    fallback_only,
                });
            }
            lines.push(ModelLine {
                runner: runner.name(),
                surface: "usage probe".to_string(),
                model: probe,
                source,
            });
        }
    }
    (lines, findings)
}

/// Renders the models report, or a note that it was skipped when the
/// config didn't load (`lines` is `None`).
fn render_models(lines: Option<&[ModelLine]>, out: &mut dyn Write) -> io::Result<()> {
    writeln!(out)?;
    let Some(lines) = lines else {
        writeln!(
            out,
            "models: skipped (the config doesn't load; any tm command that loads it shows why)"
        )?;
        return Ok(());
    };
    writeln!(out, "models:")?;
    for line in lines {
        writeln!(
            out,
            "  {} {}: {} ({})",
            line.runner, line.surface, line.model, line.source
        )?;
    }
    Ok(())
}

/// `tm check --quiet`: the fast path (GitHub issue #39), meant to run on
/// every shell entry via direnv. Reads `.tskmstr.toml` and compares its
/// `schema_version` stamp against [`manifest::CURRENT_SCHEMA_VERSION`], and
/// flags any missing [`KeySeverity::Required`] config key (GitHub issue
/// #74) — none of the full report's lane and skill scans, no merged config
/// load, no runner resolution. The global config file is only parsed as
/// TOML, so a key set there counts as present. Prints nothing when there's
/// no such drift, and one nudge line per finding when there is.
pub fn run_check_quiet(
    paths: &ConfigPaths,
    out: &mut dyn Write,
) -> Result<Vec<DriftFinding>, CheckCliError> {
    let (doc, _) = read_repo_doc(paths)?;
    let global = read_global_doc(paths);
    let findings = quiet_findings(&doc, global.as_ref(), manifest::EXPECTED_CONFIG_KEYS);
    for finding in &findings {
        writeln!(out, "{}", quiet_nudge(finding))?;
    }
    Ok(findings)
}

/// The quiet path's findings: the stamp, then every missing required key in
/// `keys`. Recommended keys are advisory and stay out of the shell-entry
/// nudge.
fn quiet_findings(
    doc: &DocumentMut,
    global: Option<&DocumentMut>,
    keys: &[ExpectedConfigKey],
) -> Vec<DriftFinding> {
    let mut findings: Vec<DriftFinding> = stamp_finding(doc).into_iter().collect();
    findings.extend(
        config_key_findings(doc, global, keys)
            .into_iter()
            .filter(|finding| !finding.is_advisory()),
    );
    findings
}

/// The one-line nudge `tm check --quiet` prints for a stamp finding: what's
/// off and the command that fixes it (`tm update` for a missing/stale stamp;
/// a newer stamp means the running binary is the stale side, so the remedy
/// is updating tskmstr itself). Non-stamp findings never reach the quiet
/// path; their [`std::fmt::Display`] line is a serviceable fallback.
fn quiet_nudge(finding: &DriftFinding) -> String {
    match finding {
        DriftFinding::StampMissing => {
            "tskmstr assets may be stale (no schema_version stamp); run `tm update`".to_string()
        }
        DriftFinding::StampStale { found } => format!(
            "tskmstr assets may be stale (schema_version {found}, expected {}); run `tm update`",
            manifest::CURRENT_SCHEMA_VERSION
        ),
        DriftFinding::StampNewer { found } => format!(
            "this repo was onboarded by a newer tskmstr (schema_version {found}, expected {}); update tskmstr",
            manifest::CURRENT_SCHEMA_VERSION
        ),
        DriftFinding::MissingConfigKey { key, .. } => {
            format!("tskmstr config is missing required key `{key}`; run `tm check` for details")
        }
        other => other.to_string(),
    }
}

/// Parse the global config file as a raw TOML document, for key-presence
/// checks only. Lenient by design: a missing or unparseable global file is
/// `None` (no keys set there), because `tm check` reports on the repo-local
/// file and must run even when the global one is absent or broken — the
/// commands that actually load config report a bad global file themselves.
pub(crate) fn read_global_doc(paths: &ConfigPaths) -> Option<DocumentMut> {
    std::fs::read_to_string(&paths.global).ok()?.parse().ok()
}

/// `true` when `doc` has any value at `path` (tables descended in order).
fn has_key(doc: &DocumentMut, path: &[&str]) -> bool {
    let Some((last, tables)) = path.split_last() else {
        return false;
    };
    let mut table = doc.as_table() as &dyn toml_edit::TableLike;
    for name in tables {
        match table.get(name).and_then(Item::as_table_like) {
            Some(next) => table = next,
            None => return false,
        }
    }
    table.get(last).is_some()
}

/// The backend this repo selects: `[backend].provider` from the repo config,
/// else the global config, else the [`BackendKind`] default (Jira). An
/// unrecognized provider is `None` — no backend-specific default applies.
fn backend_kind(doc: &DocumentMut, global: Option<&DocumentMut>) -> Option<BackendKind> {
    let provider = str_at(doc, &["backend", "provider"])
        .or_else(|| global.and_then(|g| str_at(g, &["backend", "provider"])));
    match provider {
        Some(provider) => BackendKind::parse(provider),
        None => Some(BackendKind::default()),
    }
}

/// The config-key half of the report (GitHub issue #74): every key in
/// `keys` set in neither `doc` nor `global`, in registry order. A
/// recommended key with no suggested default for this repo's backend is
/// skipped — there is nothing actionable to tell the operator, and a
/// permanent unfixable nag would bury real drift.
fn config_key_findings(
    doc: &DocumentMut,
    global: Option<&DocumentMut>,
    keys: &[ExpectedConfigKey],
) -> Vec<DriftFinding> {
    let backend = backend_kind(doc, global);
    keys.iter()
        .filter(|key| !has_key(doc, key.path) && !global.is_some_and(|g| has_key(g, key.path)))
        .filter_map(|key| {
            let suggested_default = backend.and_then(|backend| (key.suggested_default)(backend));
            if suggested_default.is_none() && key.severity == KeySeverity::Recommended {
                return None;
            }
            Some(DriftFinding::MissingConfigKey {
                key: key.dotted(),
                since_schema_version: key.since_schema_version,
                severity: key.severity,
                suggested_default,
            })
        })
        .collect()
}

/// Read and parse the repo-local `.tskmstr.toml`, shared by the full and
/// quiet paths (and by `tm update`, which applies fixes to the same
/// document). A missing or unparseable file is a [`CheckCliError`], not
/// drift.
pub(crate) fn read_repo_doc(paths: &ConfigPaths) -> Result<(DocumentMut, PathBuf), CheckCliError> {
    let repo_config_path = paths.repo.clone().ok_or(CheckCliError::NoRepoDir)?;
    if !repo_config_path.exists() {
        return Err(CheckCliError::MissingRepoConfig {
            path: repo_config_path,
        });
    }
    let text = std::fs::read_to_string(&repo_config_path)?;
    let doc: DocumentMut = text
        .parse()
        .map_err(|source| CheckCliError::ParseRepoConfig {
            path: repo_config_path.clone(),
            source,
        })?;
    Ok((doc, repo_config_path))
}

/// Every [`DriftFinding`] between `doc` and what the running `tm init`
/// would expect of it today, in report order: stamp, lanes, sessions.
/// Shared with `tm update`, which applies the additive fixes and re-checks.
pub(crate) fn collect_findings(
    ctx: &CheckContext,
    doc: &DocumentMut,
    repo_dir: &Path,
) -> Vec<DriftFinding> {
    let mut findings = Vec::new();
    findings.extend(stamp_finding(doc));
    findings.extend(lane_findings(ctx, doc, repo_dir));
    findings.extend(session_prompt_findings(ctx, doc, repo_dir));
    findings.extend(session_findings(ctx, doc, repo_dir));
    let global = read_global_doc(ctx.paths);
    findings.extend(config_key_findings(
        doc,
        global.as_ref(),
        manifest::EXPECTED_CONFIG_KEYS,
    ));
    findings.extend(legacy_agent_finding(doc));
    findings
}

/// Reports the repo's `[agent]` table when it routes with the legacy keys
/// (GitHub issue #192): a lone `runner`, or `strategy = "priority"` with
/// `order`. A table that doesn't parse into either form is left for
/// config loading to reject.
pub(crate) fn legacy_agent_finding(doc: &DocumentMut) -> Option<DriftFinding> {
    let agent = doc.get("agent")?.as_table_like()?;
    if agent.contains_key("default") || agent.contains_key("available") {
        return None;
    }
    let order: Option<Vec<String>> = agent.get("order").and_then(|item| {
        item.as_array().map(|array| {
            array
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
    });
    match (
        str_at(doc, &["agent", "runner"]),
        str_at(doc, &["agent", "strategy"]),
        order,
    ) {
        (Some(runner), None, None) => Some(DriftFinding::LegacyAgentKeys {
            default: runner.to_string(),
            available: None,
        }),
        (None, Some("priority"), Some(order)) if !order.is_empty() => {
            Some(DriftFinding::LegacyAgentKeys {
                default: order[0].clone(),
                available: Some(order),
            })
        }
        _ => None,
    }
}

/// The stamp half of the report: read the top-level `schema_version` key
/// and compare it against [`manifest::CURRENT_SCHEMA_VERSION`] via
/// [`manifest::stamp_status`].
///
/// A key present but not an integer (e.g. hand-edited to a string) is read
/// as `None` by `Item::as_integer`, which folds it into
/// [`StampStatus::Missing`] the same as a wholly absent key — there is no
/// usable version to compare in either case, and reporting it identically
/// to "never stamped" is the more actionable message (it tells the user to
/// run `tm init`, which fixes both).
fn stamp_finding(doc: &DocumentMut) -> Option<DriftFinding> {
    let found = doc.get("schema_version").and_then(Item::as_integer);
    match manifest::stamp_status(found) {
        StampStatus::Current => None,
        StampStatus::Missing => Some(DriftFinding::StampMissing),
        StampStatus::Stale(found) => Some(DriftFinding::StampStale { found }),
        StampStatus::Newer(found) => Some(DriftFinding::StampNewer { found }),
    }
}

/// `true` when `value` is a `prompt_file` pointing at the legacy top-level
/// `prompts/` directory (GitHub issue #53): a relative path (not `~`-rooted,
/// not absolute) whose first path component is literally `prompts`. This
/// deliberately does not check filesystem existence — a dangling legacy
/// path is still worth nudging toward migration, and `MissingLanePrompt`
/// already covers the "nothing there at all" case separately.
fn is_legacy_prompt_dir(value: &str) -> bool {
    if value.starts_with('~') || Path::new(value).is_absolute() {
        return false;
    }
    Path::new(value)
        .components()
        .next()
        .is_some_and(|first| first.as_os_str() == "prompts")
}

/// The lane half of the report: for every `[work.lanes.<name>]`, resolve its
/// prompt path exactly as `tm init`'s `existing_lane_prompt_path` does and
/// flag any that's missing, plus flag any `prompt_file` still pointing at
/// the legacy top-level `prompts/` directory. Lanes are visited in the
/// document's own order.
fn lane_findings(ctx: &CheckContext, doc: &DocumentMut, repo_dir: &Path) -> Vec<DriftFinding> {
    let Some(lanes) = doc
        .get("work")
        .and_then(Item::as_table_like)
        .and_then(|work| work.get("lanes"))
        .and_then(Item::as_table_like)
    else {
        return Vec::new();
    };

    lanes
        .iter()
        .flat_map(|(lane, _)| {
            let mut findings = Vec::new();
            let resolved = existing_lane_prompt_path(ctx.runner, ctx.home, doc, lane, repo_dir);
            match std::fs::read_to_string(&resolved) {
                Ok(prompt) => {
                    findings.extend(lane_skill_findings(ctx, doc, lane, repo_dir, &prompt))
                }
                Err(_) if !resolved.exists() => findings.push(DriftFinding::MissingLanePrompt {
                    lane: lane.to_string(),
                    path: resolved,
                }),
                // Present but unreadable: the lane run surfaces the error
                // itself; there is no structural drift to report.
                Err(_) => {}
            }
            if let Some(value) = str_at(doc, &["work", "lanes", lane, "prompt_file"])
                && is_legacy_prompt_dir(value)
            {
                findings.push(DriftFinding::LegacyPromptDir {
                    key: format!("work.lanes.{lane}.prompt_file"),
                    value: value.to_string(),
                });
            }
            // A lane that opted into a delegation subagent (GitHub issue #52)
            // must have the runner's agent-definition file the name points at.
            if let Some(agent) = str_at(doc, &["work", "lanes", lane, "subagent"]) {
                let def = ctx.runner.agent_definition_path(repo_dir, agent);
                if !def.exists() {
                    findings.push(DriftFinding::MissingSubagentDef {
                        lane: lane.to_string(),
                        agent: agent.to_string(),
                        path: def,
                    });
                }
            }
            findings
        })
        .collect()
}

/// Flag every skill `prompt` names (see [`named_skills`]) that exists
/// neither in the lane's repo (its `repo` key, resolved like a
/// `prompt_file`, else the onboarded repo) nor at the user level.
fn lane_skill_findings(
    ctx: &CheckContext,
    doc: &DocumentMut,
    lane: &str,
    repo_dir: &Path,
    prompt: &str,
) -> Vec<DriftFinding> {
    let lane_repo = str_at(doc, &["work", "lanes", lane, "repo"])
        .map(|value| resolve_repo_relative(value, repo_dir, ctx.home))
        .unwrap_or_else(|| repo_dir.to_path_buf());
    named_skills(prompt)
        .into_iter()
        .filter_map(|name| {
            let repo_path = ctx.runner.skills_dir(&lane_repo).join(name);
            let home_path = ctx.runner.skills_dir(ctx.home).join(name);
            if repo_path.exists() || home_path.exists() {
                return None;
            }
            Some(DriftFinding::MissingLaneSkill {
                lane: lane.to_string(),
                name: name.to_string(),
                repo_path,
                home_path,
            })
        })
        .collect()
}

/// The skills a lane prompt names, in first-mention order without
/// duplicates: every backticked name followed by the word "skill" (line
/// breaks between them allowed), e.g. "the `thatch-pr-description` skill".
/// This reads which assets a prompt references, not whether its wording
/// matches a template, so customizing the prompt is never drift.
///
/// `pub(crate)`: `tm update`'s tests install the skills the starter lane
/// prompt names with it.
pub(crate) fn named_skills(prompt: &str) -> Vec<&str> {
    static PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"`([A-Za-z0-9][A-Za-z0-9_.:-]*)`\s+skill\b").expect("valid regex")
    });
    let mut names: Vec<&str> = Vec::new();
    for capture in PATTERN.captures_iter(prompt) {
        let name = capture.get(1).expect("group 1").as_str();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// The three `[work.*]` session sections that carry a `prompt_file`: audit,
/// create, and review_watch. PR #46 (GitHub issue #42) made a missing file
/// here a launch-time error for each; `tm check` reports it ahead of that.
const SESSION_PROMPT_TABLES: [&str; 3] = ["audit", "create", "review_watch"];

/// The session-prompt half of the report: for each of `[work.audit]`,
/// `[work.create]`, and `[work.review_watch]` that sets a `prompt_file`,
/// resolve it against the repo the same way merge-time resolution and the
/// lane prompt-file check do ([`resolve_repo_relative`]) and flag a path
/// that doesn't exist. A section without the key resolves nothing and is
/// silent. Sections are visited in `SESSION_PROMPT_TABLES` order.
fn session_prompt_findings(
    ctx: &CheckContext,
    doc: &DocumentMut,
    repo_dir: &Path,
) -> Vec<DriftFinding> {
    SESSION_PROMPT_TABLES
        .iter()
        .filter_map(|table| {
            let raw = str_at(doc, &["work", table, "prompt_file"])?;
            let resolved = resolve_repo_relative(raw, repo_dir, ctx.home);
            if resolved.exists() {
                None
            } else {
                Some(DriftFinding::MissingSessionPrompt {
                    session: format!("work.{table}"),
                    path: resolved,
                })
            }
        })
        .collect()
}

/// One optional `[work.*]` session section this command probes for a
/// missing skill, mirroring `tm init`'s `SessionSection`.
struct Session {
    /// Table name under `[work]`.
    table: &'static str,
    /// The prompt template used when the section sets no `prompt` key.
    default_prompt: &'static str,
}

/// The session half of the report: for `[work.audit]` and
/// `[work.review_watch]`, when present, resolve the configured (or default)
/// session prompt's leading `/skill` and flag it when it exists nowhere
/// this binary would look. Separately (and independently of the skill
/// check), scan `[work.audit]`, `[work.create]`, and `[work.review_watch]`
/// for a `prompt_file` still pointing at the legacy top-level `prompts/`
/// directory.
fn session_findings(ctx: &CheckContext, doc: &DocumentMut, repo_dir: &Path) -> Vec<DriftFinding> {
    let sessions = [
        Session {
            table: "audit",
            default_prompt: ctx.runner.default_audit_prompt_template(),
        },
        Session {
            table: "review_watch",
            default_prompt: ctx.runner.default_cleanup_prompt_template(),
        },
    ];

    let mut findings: Vec<DriftFinding> = sessions
        .iter()
        .filter_map(|section| session_finding(ctx, doc, repo_dir, section))
        .collect();

    findings.extend(
        ["audit", "create", "review_watch"]
            .into_iter()
            .filter_map(|table| session_prompt_file_finding(doc, table)),
    );

    findings
}

/// Flag `[work.<table>].prompt_file` when it's a relative path still
/// pointing at the legacy top-level `prompts/` directory. Deliberately
/// independent of [`session_finding`]'s `/skill` check — a session can have
/// no `prompt` key (and thus never reach the skill scan) while still
/// carrying a legacy `prompt_file`.
fn session_prompt_file_finding(doc: &DocumentMut, table: &str) -> Option<DriftFinding> {
    let value = str_at(doc, &["work", table, "prompt_file"])?;
    if !is_legacy_prompt_dir(value) {
        return None;
    }
    Some(DriftFinding::LegacyPromptDir {
        key: format!("work.{table}.prompt_file"),
        value: value.to_string(),
    })
}

/// Check a single session section, returning `None` when the section is
/// absent, its prompt names no `/skill`, or the skill is found.
fn session_finding(
    ctx: &CheckContext,
    doc: &DocumentMut,
    repo_dir: &Path,
    section: &Session,
) -> Option<DriftFinding> {
    let present = doc
        .get("work")
        .and_then(Item::as_table_like)
        .and_then(|work| work.get(section.table))
        .is_some();
    if !present {
        return None;
    }

    let prompt = str_at(doc, &["work", section.table, "prompt"]).unwrap_or(section.default_prompt);
    let skill = prompt
        .split_whitespace()
        .next()
        .and_then(|first| first.strip_prefix('/'))?;

    // review_watch's `dir` falls back to audit's at load time (mirroring
    // `config::merge`'s resolution); a bare "." is the ultimate fallback
    // when neither section sets one.
    let dir = str_at(doc, &["work", section.table, "dir"])
        .or_else(|| str_at(doc, &["work", "audit", "dir"]))
        .unwrap_or(".");
    let resolved_dir = resolve_repo_relative(dir, repo_dir, ctx.home);

    let repo_path = ctx.runner.skills_dir(&resolved_dir).join(skill);
    let home_path = ctx.runner.skills_dir(ctx.home).join(skill);
    if repo_path.exists() || home_path.exists() {
        return None;
    }

    Some(DriftFinding::MissingSkill {
        name: skill.to_string(),
        session: format!("work.{}", section.table),
        repo_path,
        home_path,
        prompt: prompt.to_string(),
    })
}

/// One configured prompt's text, labelled with the `[work.*]` section it
/// came from, for the thatch scan.
struct PromptText {
    session: String,
    text: String,
}

/// Every prompt a configured surface would launch with, as far as the
/// config alone says: each lane's prompt file, and the `[work.audit]`,
/// `[work.create]`, `[work.review_watch]` and `[work.auto_review]`
/// sections' `prompt_file` contents, `prompt`, or built-in default. An
/// absent section still counts, since those surfaces launch with their
/// built-in defaults without one (`tm review auto` runs with
/// `AutoReviewConfig::default()`); `[work.create]` has no default here, so
/// it counts only when set. An unreadable file is skipped; the
/// missing-file findings already cover it. `[work.auto_review]`'s `{skill}` placeholder
/// is expanded once per round skill, so its built-in skills are scanned too.
fn configured_prompts(ctx: &CheckContext, doc: &DocumentMut, repo_dir: &Path) -> Vec<PromptText> {
    let mut prompts = Vec::new();
    if let Some(lanes) = doc
        .get("work")
        .and_then(Item::as_table_like)
        .and_then(|work| work.get("lanes"))
        .and_then(Item::as_table_like)
    {
        for (lane, _) in lanes.iter() {
            let path = existing_lane_prompt_path(ctx.runner, ctx.home, doc, lane, repo_dir);
            if let Ok(text) = std::fs::read_to_string(path) {
                prompts.push(PromptText {
                    session: format!("work.lanes.{lane}"),
                    text,
                });
            }
        }
    }

    let sessions: [(&str, Option<&str>); 4] = [
        ("audit", Some(ctx.runner.default_audit_prompt_template())),
        ("create", None),
        (
            "review_watch",
            Some(ctx.runner.default_cleanup_prompt_template()),
        ),
        (
            "auto_review",
            Some(crate::work::auto_review::DEFAULT_PROMPT),
        ),
    ];
    for (table, default) in sessions {
        let text = match str_at(doc, &["work", table, "prompt_file"]) {
            Some(raw) => {
                std::fs::read_to_string(resolve_repo_relative(raw, repo_dir, ctx.home)).ok()
            }
            None => str_at(doc, &["work", table, "prompt"])
                .or(default)
                .map(str::to_string),
        };
        let Some(text) = text else { continue };
        let session = format!("work.{table}");
        if table == "auto_review" {
            // Round one uses `first_round_skill` when set, else the runner's
            // own review skill (GitHub issue #203).
            let first = str_at(doc, &["work", "auto_review", "first_round_skill"])
                .unwrap_or(ctx.runner.auto_review_skill());
            for skill in [first, crate::work::auto_review::FOLLOWUP_SKILL] {
                prompts.push(PromptText {
                    session: session.clone(),
                    text: text.replace("{skill}", skill),
                });
            }
        } else {
            prompts.push(PromptText { session, text });
        }
    }
    prompts
}

/// The thatch skills `text` names, in order, without duplicates: every
/// `thatch-<name>` token and every `thatch:<name>` command (neither part
/// of a longer word), a `/thatch:<name>` kept with its leading slash.
/// Plain prose like "thatch memory" names no skill.
fn thatch_skill_refs(text: &str) -> Vec<String> {
    let is_name_char = |c: char| c.is_ascii_alphanumeric() || c == '-';
    let mut refs: Vec<String> = Vec::new();
    for (start, _) in text.match_indices("thatch") {
        let before = text[..start].chars().next_back();
        let rest = &text[start + "thatch".len()..];
        let (prefix, sep) = match before {
            Some('/') if rest.starts_with(':') => (start - 1, ':'),
            Some(c) if c.is_ascii_alphanumeric() || c == '-' || c == '_' => continue,
            _ if rest.starts_with('-') => (start, '-'),
            _ if rest.starts_with(':') => (start, ':'),
            _ => continue,
        };
        let name_len = rest[1..]
            .find(|c: char| !is_name_char(c))
            .unwrap_or(rest.len() - 1);
        let name = rest[1..1 + name_len].trim_end_matches('-');
        if name.is_empty() {
            continue;
        }
        let token = format!("{}{sep}{name}", &text[prefix..start + "thatch".len()]);
        if !refs.contains(&token) {
            refs.push(token);
        }
    }
    refs
}

/// Parse a `thatch --version` line ("0.3.4", "thatch v0.3.4",
/// "0.3.0-beta.1") into major/minor/patch: the last whitespace-separated
/// word, minus a leading `v`, with any pre-release suffix dropped. `None`
/// when that word doesn't start with a number.
fn parse_version(raw: &str) -> Option<[u64; 3]> {
    let word = raw.split_whitespace().next_back()?.trim_start_matches('v');
    let core = word.split(['-', '+']).next()?;
    let mut parts = [0u64; 3];
    for (slot, part) in parts.iter_mut().zip(core.split('.')) {
        *slot = part.parse().ok()?;
    }
    Some(parts)
}

/// The host a skill description limits the skill to, when that host is a
/// known agent other than `runner`: a sentence that opens with "<host>
/// only", where `<host>` is a runner's name or display name, compared
/// without case. Only known hosts count, so "Informational only" is not a
/// limit, and a mid-sentence "is opencode-only" (a note about one part of
/// a skill that runs everywhere) is not either.
fn host_limit(description: &str, runner: &dyn AgentRunner) -> Option<&'static str> {
    let hosts: Vec<&'static dyn AgentRunner> = crate::config::AgentKind::names()
        .iter()
        .filter_map(|name| crate::config::AgentKind::parse(name))
        .map(crate::agent::routing::runner_for)
        .collect();
    description.split('.').find_map(|sentence| {
        let sentence = sentence.trim().to_lowercase();
        hosts.iter().find_map(|host| {
            let named = [host.name(), host.display_name()].into_iter().any(|label| {
                sentence
                    .strip_prefix(&label.to_lowercase())
                    .is_some_and(|rest| rest.trim_start().starts_with("only"))
            });
            (named && host.name() != runner.name()).then(|| host.display_name())
        })
    })
}

/// The `description` value in a `SKILL.md`'s frontmatter, unquoted.
fn skill_description(contents: &str) -> Option<String> {
    let mut lines = contents.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    lines
        .take_while(|line| line.trim() != "---")
        .find_map(|line| line.strip_prefix("description:"))
        .map(|value| value.trim().trim_matches(['"', '\'']).to_string())
}

/// The thatch half of the report (GitHub issue #207), run only when some
/// configured prompt names a thatch skill: `thatch` missing from PATH or
/// older than [`MIN_THATCH_VERSION`], and every named skill whose
/// `SKILL.md` (repo-local first, then user-level, in the runner's skills
/// dir) limits it to another agent. A bare `thatch:<name>` command is
/// looked up as `thatch/<name>.md` in the runner's commands dir instead,
/// where thatch setup installs it (GitHub issue #231); a `/thatch:<name>`
/// reference is not looked up. A skill found in neither place is
/// reported as not installed when `thatch` itself is, since thatch setup
/// leaves a host-limited skill out for the hosts it doesn't support.
fn thatch_findings(ctx: &CheckContext, doc: &DocumentMut, repo_dir: &Path) -> Vec<DriftFinding> {
    if ctx.thatch == ThatchProbe::Unchecked {
        return Vec::new();
    }
    let refs: Vec<(String, String)> = configured_prompts(ctx, doc, repo_dir)
        .into_iter()
        .flat_map(|prompt| {
            thatch_skill_refs(&prompt.text)
                .into_iter()
                .map(move |skill| (prompt.session.clone(), skill))
        })
        .fold(Vec::new(), |mut acc, pair| {
            if !acc.contains(&pair) {
                acc.push(pair);
            }
            acc
        });
    let Some((session, skill)) = refs.first() else {
        return Vec::new();
    };

    let mut findings = Vec::new();
    match &ctx.thatch {
        ThatchProbe::Missing => findings.push(DriftFinding::ThatchMissing {
            session: session.clone(),
            skill: skill.clone(),
        }),
        ThatchProbe::Installed {
            version: Some(found),
        } => {
            let floor = parse_version(MIN_THATCH_VERSION);
            if parse_version(found).is_some_and(|version| Some(version) < floor) {
                findings.push(DriftFinding::ThatchOutdated {
                    found: found.clone(),
                    minimum: MIN_THATCH_VERSION.to_string(),
                });
            }
        }
        ThatchProbe::Installed { version: None } | ThatchProbe::Unchecked => {}
    }

    for (session, skill) in &refs {
        if skill.starts_with('/') {
            continue;
        }
        let candidates = [repo_dir, ctx.home].map(|base| match skill.strip_prefix("thatch:") {
            Some(name) => ctx
                .runner
                .commands_dir(base)
                .join("thatch")
                .join(format!("{name}.md")),
            None => ctx.runner.skills_dir(base).join(skill).join("SKILL.md"),
        });
        let Some((path, contents)) = candidates
            .into_iter()
            .find_map(|path| std::fs::read_to_string(&path).ok().map(|c| (path, c)))
        else {
            if matches!(ctx.thatch, ThatchProbe::Installed { .. }) {
                findings.push(DriftFinding::ThatchSkillNotInstalled {
                    session: session.clone(),
                    skill: skill.clone(),
                    runner: ctx.runner.display_name().to_string(),
                });
            }
            continue;
        };
        if let Some(host) = skill_description(&contents)
            .as_deref()
            .and_then(|description| host_limit(description, ctx.runner))
        {
            findings.push(DriftFinding::HostLimitedSkill {
                session: session.clone(),
                skill: skill.clone(),
                host: host.to_string(),
                runner: ctx.runner.display_name().to_string(),
                path,
            });
        }
    }
    findings
}

/// Render the report: one line per finding, then a blank line and a closing
/// hint when drift exists, or a single "up to date" line when clean.
fn render(findings: &[DriftFinding], out: &mut dyn Write) -> io::Result<()> {
    if findings.is_empty() {
        writeln!(
            out,
            "up to date (schema_version {})",
            manifest::CURRENT_SCHEMA_VERSION
        )?;
        return Ok(());
    }

    for finding in findings {
        writeln!(out, "{finding}")?;
    }
    if findings
        .iter()
        .any(|finding| !matches!(finding, DriftFinding::RejectedModel { .. }))
    {
        writeln!(out)?;
        writeln!(out, "Run `tm update` to apply the additive fixes.")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::claude::ClaudeRunner;
    use crate::config::ConfigPaths;
    use tempfile::{TempDir, tempdir};

    /// A tempdir laid out like a home directory plus a repo checkout, with
    /// `ConfigPaths` pointing at both — mirrors `init`'s test harness.
    struct TestEnv {
        _root: TempDir,
        home: PathBuf,
        repo_dir: PathBuf,
        paths: ConfigPaths,
    }

    fn test_env() -> TestEnv {
        let root = tempdir().expect("tempdir");
        let home = root.path().join("home");
        let repo_dir = root.path().join("repo");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&repo_dir).expect("create repo");
        let paths = ConfigPaths {
            global: home.join(".config/tskmstr/config.toml"),
            repo: Some(repo_dir.join(".tskmstr.toml")),
        };
        TestEnv {
            _root: root,
            home,
            repo_dir,
            paths,
        }
    }

    /// A context that skips the thatch probe: the default auto-review
    /// prompt names thatch skills in every repo, so tests about other
    /// findings would otherwise see thatch findings too.
    fn ctx<'a>(env: &'a TestEnv, runner: &'a dyn AgentRunner) -> CheckContext<'a> {
        ctx_with_thatch(env, runner, ThatchProbe::Unchecked)
    }

    fn ctx_with_thatch<'a>(
        env: &'a TestEnv,
        runner: &'a dyn AgentRunner,
        thatch: ThatchProbe,
    ) -> CheckContext<'a> {
        CheckContext {
            paths: &env.paths,
            home: &env.home,
            runner,
            thatch,
        }
    }

    fn write_repo_config(env: &TestEnv, contents: &str) {
        std::fs::write(env.paths.repo.as_ref().unwrap(), contents).expect("write repo config");
    }

    fn agent_findings(toml: &str) -> Vec<DriftFinding> {
        let doc: DocumentMut = toml.parse().expect("toml");
        legacy_agent_finding(&doc).into_iter().collect()
    }

    #[test]
    fn legacy_runner_key_is_an_advisory_note_with_its_replacement() {
        let findings = agent_findings("[agent]\nrunner = \"opencode\"\n");
        assert_eq!(
            findings,
            vec![DriftFinding::LegacyAgentKeys {
                default: "opencode".to_string(),
                available: None,
            }]
        );
        assert!(findings[0].is_advisory());
        let rendered = findings[0].to_string();
        assert!(rendered.contains("default = \"opencode\""), "{rendered}");
        assert!(rendered.contains("tm update"), "{rendered}");
    }

    #[test]
    fn legacy_priority_keys_map_to_default_and_available() {
        let findings = agent_findings(
            "[agent]\nstrategy = \"priority\"\norder = [\"claude\", \"opencode\"]\n",
        );
        assert_eq!(
            findings,
            vec![DriftFinding::LegacyAgentKeys {
                default: "claude".to_string(),
                available: Some(vec!["claude".to_string(), "opencode".to_string()]),
            }]
        );
        assert!(
            findings[0]
                .to_string()
                .contains("available = [\"claude\", \"opencode\"]")
        );
    }

    #[test]
    fn default_and_available_keys_are_not_reported() {
        assert!(agent_findings("[agent]\ndefault = \"claude\"\n").is_empty());
        assert!(agent_findings("[agent.opencode]\nmode = \"server\"\n").is_empty());
        assert!(agent_findings("").is_empty());
    }

    #[test]
    fn clean_repo_reports_no_findings() {
        let env = test_env();
        let lane_prompt = env.repo_dir.join(".tskmstr/prompts/widget-lane.md");
        std::fs::create_dir_all(lane_prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(&lane_prompt, "lane prompt").expect("write lane prompt");
        let skill_dir = env.repo_dir.join(".claude/skills/ticket-audit");
        std::fs::create_dir_all(&skill_dir).expect("mkdir skill");

        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             prompt_file = \".tskmstr/prompts/widget-lane.md\"\n\
             [work.audit]\n\
             dir = \".\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(findings.is_empty(), "expected no findings: {findings:?}");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("up to date (schema_version 2)"),
            "clean report in: {rendered}"
        );
    }

    #[test]
    fn named_skills_finds_backticked_skill_references_in_order() {
        let text = "Use the `thatch-code-archaeology` skill, then the\n\
                    `thatch-coding-workflow`\n   skill. Run `tm ready` first.\n\
                    Again the `thatch-code-archaeology` skill; `cargo` skills.";
        assert_eq!(
            named_skills(text),
            vec!["thatch-code-archaeology", "thatch-coding-workflow"]
        );
        assert!(named_skills("no skills here, just `tm pr create`").is_empty());
    }

    fn write_lane_prompt(env: &TestEnv, body: &str) {
        let lane_prompt = env.repo_dir.join(".tskmstr/prompts/widget-lane.md");
        std::fs::create_dir_all(lane_prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(&lane_prompt, body).expect("write lane prompt");
        write_repo_config(
            env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             repo = \".\"\n\
             prompt_file = \".tskmstr/prompts/widget-lane.md\"\n",
        );
    }

    #[test]
    fn lane_prompt_naming_an_uninstalled_skill_is_reported() {
        let env = test_env();
        write_lane_prompt(
            &env,
            "Draft the body with the `thatch-pr-description` skill.\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert_eq!(
            findings,
            vec![DriftFinding::MissingLaneSkill {
                lane: "widget".to_string(),
                name: "thatch-pr-description".to_string(),
                repo_path: env.repo_dir.join(".claude/skills/thatch-pr-description"),
                home_path: env.home.join(".claude/skills/thatch-pr-description"),
            }]
        );
        assert!(has_drift(&findings), "a missing lane skill is drift");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("lane `widget`") && rendered.contains("thatch-pr-description"),
            "finding rendered: {rendered}"
        );
    }

    #[test]
    fn lane_prompt_skill_installed_at_home_or_in_repo_is_clean() {
        let env = test_env();
        write_lane_prompt(
            &env,
            "Use the `thatch-code-archaeology` skill and the `local-gates` skill.\n",
        );
        std::fs::create_dir_all(env.home.join(".claude/skills/thatch-code-archaeology"))
            .expect("mkdir home skill");
        std::fs::create_dir_all(env.repo_dir.join(".claude/skills/local-gates"))
            .expect("mkdir repo skill");

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let findings = run_check(&ctx, &mut Vec::new()).expect("check should succeed");

        assert!(findings.is_empty(), "expected no findings: {findings:?}");
    }

    #[test]
    fn missing_stamp_is_reported() {
        let env = test_env();
        write_repo_config(&env, "");

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert_eq!(findings, vec![DriftFinding::StampMissing]);
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("no schema_version stamp"),
            "missing-stamp line in: {rendered}"
        );
        assert!(
            rendered.contains("tm update"),
            "closing hint in: {rendered}"
        );
    }

    #[test]
    fn non_integer_stamp_is_treated_as_missing() {
        let env = test_env();
        write_repo_config(&env, "schema_version = \"one\"\n");

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert_eq!(findings, vec![DriftFinding::StampMissing]);
    }

    #[test]
    fn stale_stamp_is_reported() {
        let env = test_env();
        write_repo_config(&env, "schema_version = 0\n");

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert_eq!(findings, vec![DriftFinding::StampStale { found: 0 }]);
    }

    #[test]
    fn newer_stamp_is_reported() {
        let env = test_env();
        write_repo_config(&env, "schema_version = 999\n");

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert_eq!(findings, vec![DriftFinding::StampNewer { found: 999 }]);
    }

    #[test]
    fn lane_with_missing_prompt_file_is_reported() {
        let env = test_env();
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             prompt_file = \".tskmstr/prompts/widget-lane.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        let expected_path = env.repo_dir.join(".tskmstr/prompts/widget-lane.md");
        assert_eq!(
            findings,
            vec![DriftFinding::MissingLanePrompt {
                lane: "widget".to_string(),
                path: expected_path.clone(),
            }]
        );
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("widget") && rendered.contains(&expected_path.display().to_string()),
            "lane finding in: {rendered}"
        );
    }

    #[test]
    fn lane_without_prompt_file_key_resolves_to_runner_default() {
        let env = test_env();
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             repo = \".\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        let expected_path = env.home.join(".claude/prompts/widget.md");
        assert_eq!(
            findings,
            vec![DriftFinding::MissingLanePrompt {
                lane: "widget".to_string(),
                path: expected_path,
            }]
        );
    }

    #[test]
    fn lane_with_subagent_key_but_missing_definition_is_reported() {
        let env = test_env();
        // The lane's prompt file exists, so the only drift is the missing
        // subagent definition the `subagent` key points at.
        let lane_prompt = env.repo_dir.join(".tskmstr/prompts/widget-lane.md");
        std::fs::create_dir_all(lane_prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(&lane_prompt, "lane prompt").expect("write lane prompt");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             prompt_file = \".tskmstr/prompts/widget-lane.md\"\n\
             subagent = \"impl\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        let expected_path = env.repo_dir.join(".claude/agents/impl.md");
        assert_eq!(
            findings,
            vec![DriftFinding::MissingSubagentDef {
                lane: "widget".to_string(),
                agent: "impl".to_string(),
                path: expected_path.clone(),
            }]
        );
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("impl") && rendered.contains(&expected_path.display().to_string()),
            "subagent finding in: {rendered}"
        );
    }

    #[test]
    fn lane_with_subagent_key_and_present_definition_is_clean() {
        let env = test_env();
        let lane_prompt = env.repo_dir.join(".tskmstr/prompts/widget-lane.md");
        std::fs::create_dir_all(lane_prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(&lane_prompt, "lane prompt").expect("write lane prompt");
        let def = env.repo_dir.join(".claude/agents/impl.md");
        std::fs::create_dir_all(def.parent().unwrap()).expect("mkdir agents");
        std::fs::write(&def, "---\nname: impl\n---\n").expect("write def");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             prompt_file = \".tskmstr/prompts/widget-lane.md\"\n\
             subagent = \"impl\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(
            findings.is_empty(),
            "definition present, no drift: {findings:?}"
        );
    }

    #[test]
    fn audit_session_with_default_prompt_and_no_skill_anywhere_is_reported() {
        let env = test_env();
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.audit]\n\
             dir = \".\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert_eq!(
            findings,
            vec![DriftFinding::MissingSkill {
                name: "ticket-audit".to_string(),
                session: "work.audit".to_string(),
                repo_path: env.repo_dir.join(".claude/skills/ticket-audit"),
                home_path: env.home.join(".claude/skills/ticket-audit"),
                prompt: ClaudeRunner.default_audit_prompt_template().to_string(),
            }]
        );
    }

    #[test]
    fn audit_session_with_skill_present_under_home_is_clean() {
        let env = test_env();
        std::fs::create_dir_all(env.home.join(".claude/skills/ticket-audit"))
            .expect("mkdir home skill");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.audit]\n\
             dir = \".\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(findings.is_empty(), "expected no findings: {findings:?}");
    }

    #[test]
    fn review_watch_dir_falls_back_to_audit_dir() {
        let env = test_env();
        let sub_repo = env.repo_dir.join("sub");
        std::fs::create_dir_all(sub_repo.join(".claude/skills/bugbot-triage"))
            .expect("mkdir sub skill");
        std::fs::create_dir_all(sub_repo.join(".claude/skills/ticket-audit"))
            .expect("mkdir sub audit skill");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.audit]\n\
             dir = \"sub\"\n\
             [work.review_watch]\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(
            findings.is_empty(),
            "review_watch should resolve its skill under audit's dir: {findings:?}"
        );
    }

    #[test]
    fn create_session_with_missing_prompt_file_is_reported() {
        let env = test_env();
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.create]\n\
             prompt_file = \".tskmstr/prompts/create.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        let expected_path = env.repo_dir.join(".tskmstr/prompts/create.md");
        assert_eq!(findings.len(), 1, "expected one finding: {findings:?}");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("[work.create].prompt_file")
                && rendered.contains(&expected_path.display().to_string()),
            "session prompt finding naming key and path in: {rendered}"
        );
    }

    #[test]
    fn audit_session_with_missing_prompt_file_is_reported() {
        let env = test_env();
        // Present the audit skill so only the missing prompt_file is drift.
        std::fs::create_dir_all(env.home.join(".claude/skills/ticket-audit"))
            .expect("mkdir home skill");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.audit]\n\
             dir = \".\"\n\
             prompt_file = \".tskmstr/prompts/audit.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        let expected_path = env.repo_dir.join(".tskmstr/prompts/audit.md");
        assert_eq!(findings.len(), 1, "expected one finding: {findings:?}");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("[work.audit].prompt_file")
                && rendered.contains(&expected_path.display().to_string()),
            "session prompt finding naming key and path in: {rendered}"
        );
    }

    #[test]
    fn review_watch_session_with_missing_prompt_file_is_reported() {
        let env = test_env();
        // Present the cleanup skill so only the missing prompt_file is drift.
        std::fs::create_dir_all(env.home.join(".claude/skills/bugbot-triage"))
            .expect("mkdir home skill");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.review_watch]\n\
             prompt_file = \".tskmstr/prompts/review-watch.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        let expected_path = env.repo_dir.join(".tskmstr/prompts/review-watch.md");
        assert_eq!(findings.len(), 1, "expected one finding: {findings:?}");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("[work.review_watch].prompt_file")
                && rendered.contains(&expected_path.display().to_string()),
            "session prompt finding naming key and path in: {rendered}"
        );
    }

    #[test]
    fn session_without_prompt_file_key_is_silent() {
        let env = test_env();
        // A create section carrying no prompt_file has nothing to resolve and
        // no skill to probe: it must produce no finding at all.
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.create]\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(findings.is_empty(), "expected no findings: {findings:?}");
    }

    #[test]
    fn session_with_present_prompt_file_is_clean() {
        let env = test_env();
        let prompt = env.repo_dir.join(".tskmstr/prompts/create.md");
        std::fs::create_dir_all(prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(&prompt, "/create-something").expect("write prompt");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.create]\n\
             prompt_file = \".tskmstr/prompts/create.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(findings.is_empty(), "expected no findings: {findings:?}");
    }

    #[test]
    fn no_work_table_and_current_stamp_is_clean() {
        let env = test_env();
        write_repo_config(&env, "schema_version = 2\n");

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(findings.is_empty());
    }

    #[test]
    fn lane_with_legacy_prompts_dir_is_reported() {
        let env = test_env();
        let lane_prompt = env.repo_dir.join("prompts/widget-lane.md");
        std::fs::create_dir_all(lane_prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(&lane_prompt, "lane prompt").expect("write lane prompt");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             prompt_file = \"prompts/widget-lane.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert_eq!(
            findings,
            vec![DriftFinding::LegacyPromptDir {
                key: "work.lanes.widget.prompt_file".to_string(),
                value: "prompts/widget-lane.md".to_string(),
            }]
        );
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("work.lanes.widget.prompt_file")
                && rendered.contains("legacy top-level prompts/"),
            "legacy prompt dir finding in: {rendered}"
        );
    }

    #[test]
    fn work_create_with_legacy_prompts_dir_is_reported() {
        let env = test_env();
        let prompt = env.repo_dir.join("prompts/create.md");
        std::fs::create_dir_all(prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(&prompt, "create prompt").expect("write create prompt");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.create]\n\
             prompt_file = \"prompts/create.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert_eq!(
            findings,
            vec![DriftFinding::LegacyPromptDir {
                key: "work.create.prompt_file".to_string(),
                value: "prompts/create.md".to_string(),
            }]
        );
    }

    #[test]
    fn lane_with_canonical_dot_tskmstr_prompts_dir_is_not_flagged() {
        let env = test_env();
        let lane_prompt = env.repo_dir.join(".tskmstr/prompts/widget-lane.md");
        std::fs::create_dir_all(lane_prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(&lane_prompt, "lane prompt").expect("write lane prompt");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             prompt_file = \".tskmstr/prompts/widget-lane.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(findings.is_empty(), "expected no findings: {findings:?}");
    }

    #[test]
    fn home_rooted_and_absolute_prompt_file_paths_are_not_flagged() {
        let env = test_env();
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.audit]\n\
             prompt_file = \"~/.claude/prompts/x.md\"\n\
             [work.create]\n\
             prompt_file = \"/tmp/somewhere/prompts/x.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, DriftFinding::LegacyPromptDir { .. })),
            "home-rooted and absolute paths must never be flagged: {findings:?}"
        );
    }

    #[test]
    fn docs_prompts_subdir_is_not_flagged_as_legacy() {
        let env = test_env();
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.create]\n\
             prompt_file = \"docs/prompts/create.md\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, DriftFinding::LegacyPromptDir { .. })),
            "only a leading prompts/ component should fire: {findings:?}"
        );
    }

    #[test]
    fn missing_repo_config_is_an_error() {
        let env = test_env();
        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();

        let err = run_check(&ctx, &mut out).expect_err("missing config should error");
        assert!(matches!(err, CheckCliError::MissingRepoConfig { .. }));
    }

    #[test]
    fn unparseable_repo_config_is_an_error() {
        let env = test_env();
        write_repo_config(&env, "this is not [ valid toml");

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();

        let err = run_check(&ctx, &mut out).expect_err("bad toml should error");
        assert!(matches!(err, CheckCliError::ParseRepoConfig { .. }));
    }

    #[test]
    fn quiet_check_is_silent_when_stamp_is_current_even_with_structural_drift() {
        let env = test_env();
        // A lane whose prompt file is missing is real drift for the full
        // report, but the quiet path reads only the stamp — it must neither
        // scan for it nor mention it.
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             prompt_file = \".tskmstr/prompts/widget-lane.md\"\n",
        );

        let mut out = Vec::new();
        let findings = run_check_quiet(&env.paths, &mut out).expect("quiet check should succeed");

        assert!(findings.is_empty(), "stamp is current: {findings:?}");
        assert!(
            out.is_empty(),
            "quiet prints nothing when current: {}",
            String::from_utf8_lossy(&out)
        );
    }

    #[test]
    fn quiet_check_nudges_once_when_stamp_is_missing() {
        let env = test_env();
        write_repo_config(&env, "");

        let mut out = Vec::new();
        let findings = run_check_quiet(&env.paths, &mut out).expect("quiet check should succeed");

        assert_eq!(findings, vec![DriftFinding::StampMissing]);
        let rendered = String::from_utf8(out).expect("utf8");
        assert_eq!(rendered.lines().count(), 1, "exactly one line: {rendered}");
        assert!(rendered.contains("tm update"), "nudge in: {rendered}");
    }

    #[test]
    fn quiet_check_nudges_once_when_stamp_is_stale() {
        let env = test_env();
        write_repo_config(&env, "schema_version = 0\n");

        let mut out = Vec::new();
        let findings = run_check_quiet(&env.paths, &mut out).expect("quiet check should succeed");

        assert_eq!(findings, vec![DriftFinding::StampStale { found: 0 }]);
        let rendered = String::from_utf8(out).expect("utf8");
        assert_eq!(rendered.lines().count(), 1, "exactly one line: {rendered}");
        assert!(rendered.contains("tm update"), "nudge in: {rendered}");
        assert!(rendered.contains('0'), "found stamp named in: {rendered}");
    }

    #[test]
    fn quiet_check_says_update_tskmstr_when_stamp_is_newer() {
        let env = test_env();
        write_repo_config(&env, "schema_version = 999\n");

        let mut out = Vec::new();
        let findings = run_check_quiet(&env.paths, &mut out).expect("quiet check should succeed");

        assert_eq!(findings, vec![DriftFinding::StampNewer { found: 999 }]);
        let rendered = String::from_utf8(out).expect("utf8");
        assert_eq!(rendered.lines().count(), 1, "exactly one line: {rendered}");
        assert!(
            rendered.contains("update tskmstr"),
            "binary-is-old remedy in: {rendered}"
        );
        assert!(
            !rendered.contains("tm update"),
            "`tm update` cannot fix a newer stamp: {rendered}"
        );
    }

    fn parse(text: &str) -> DocumentMut {
        text.parse().expect("valid toml")
    }

    /// A key registry for exercising the severity/default branches the
    /// shipped [`manifest::EXPECTED_CONFIG_KEYS`] doesn't (yet) use.
    const TEST_KEYS: &[ExpectedConfigKey] = &[
        ExpectedConfigKey {
            path: &["work", "merge", "model"],
            since_schema_version: 2,
            severity: KeySeverity::Required,
            suggested_default: |_| None,
        },
        ExpectedConfigKey {
            path: &["status_on_pr"],
            since_schema_version: 1,
            severity: KeySeverity::Recommended,
            suggested_default: |backend| match backend {
                BackendKind::Github => Some(DefaultValue::Str("In Review")),
                BackendKind::Jira => None,
            },
        },
    ];

    #[test]
    fn github_repo_missing_status_keys_names_each_with_its_suggested_value() {
        let env = test_env();
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [backend]\n\
             provider = \"github\"\n",
        );

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");

        assert_eq!(
            findings,
            vec![
                DriftFinding::MissingConfigKey {
                    key: "status_on_pr".to_string(),
                    since_schema_version: 2,
                    severity: KeySeverity::Recommended,
                    suggested_default: Some(DefaultValue::Str("In Review")),
                },
                DriftFinding::MissingConfigKey {
                    key: "status_on_run_start".to_string(),
                    since_schema_version: 2,
                    severity: KeySeverity::Recommended,
                    suggested_default: Some(DefaultValue::Str("In Progress")),
                },
                DriftFinding::MissingConfigKey {
                    key: "status_on_create".to_string(),
                    since_schema_version: 2,
                    severity: KeySeverity::Recommended,
                    suggested_default: Some(DefaultValue::Str("To Do")),
                },
                DriftFinding::MissingConfigKey {
                    key: "status_on_merge".to_string(),
                    since_schema_version: 2,
                    severity: KeySeverity::Recommended,
                    suggested_default: Some(DefaultValue::Str("Done")),
                },
                DriftFinding::MissingConfigKey {
                    key: "ready.require_audit".to_string(),
                    since_schema_version: 2,
                    severity: KeySeverity::Recommended,
                    suggested_default: Some(DefaultValue::Bool(true)),
                },
            ]
        );
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("`status_on_pr` is not set")
                && rendered.contains("status_on_pr = \"In Review\""),
            "key and suggested value named in: {rendered}"
        );
        assert!(
            rendered.contains("recommended since schema_version 2"),
            "severity and version named in: {rendered}"
        );
        assert!(
            rendered.contains("suggested: ready.require_audit = true"),
            "a bool default renders unquoted: {rendered}"
        );
    }

    #[test]
    fn config_key_set_in_repo_is_not_reported() {
        let doc = parse(
            "status_on_pr = \"Review\"\n\
             [backend]\n\
             provider = \"github\"\n",
        );
        assert_eq!(config_key_findings(&doc, None, TEST_KEYS).len(), 1);
        assert!(config_key_findings(&doc, None, TEST_KEYS).iter().all(
            |f| !matches!(f, DriftFinding::MissingConfigKey { key, .. } if key == "status_on_pr")
        ));
    }

    #[test]
    fn config_key_set_in_global_config_is_not_reported() {
        let doc = parse("[backend]\nprovider = \"github\"\n");
        let global = parse("status_on_pr = \"Review\"\n[work.merge]\nmodel = \"opus\"\n");
        assert_eq!(config_key_findings(&doc, Some(&global), TEST_KEYS), vec![]);
    }

    #[test]
    fn backend_selected_in_global_config_picks_the_suggested_default() {
        let doc = parse("[work.merge]\nmodel = \"opus\"\n");
        let global = parse("[backend]\nprovider = \"github\"\n");
        assert_eq!(
            config_key_findings(&doc, Some(&global), TEST_KEYS),
            vec![DriftFinding::MissingConfigKey {
                key: "status_on_pr".to_string(),
                since_schema_version: 1,
                severity: KeySeverity::Recommended,
                suggested_default: Some(DefaultValue::Str("In Review")),
            }]
        );
    }

    #[test]
    fn recommended_key_without_a_default_for_the_backend_is_not_reported() {
        // No `[backend]`: Jira, for which status_on_pr has no safe default.
        let doc = parse("[work.merge]\nmodel = \"opus\"\n");
        assert_eq!(config_key_findings(&doc, None, TEST_KEYS), vec![]);
    }

    #[test]
    fn required_key_without_a_default_is_still_reported() {
        let doc = parse("");
        assert_eq!(
            config_key_findings(&doc, None, TEST_KEYS),
            vec![DriftFinding::MissingConfigKey {
                key: "work.merge.model".to_string(),
                since_schema_version: 2,
                severity: KeySeverity::Required,
                suggested_default: None,
            }]
        );
    }

    #[test]
    fn only_recommended_config_keys_are_advisory() {
        let finding = |severity| DriftFinding::MissingConfigKey {
            key: "k".to_string(),
            since_schema_version: 2,
            severity,
            suggested_default: None,
        };
        assert!(finding(KeySeverity::Recommended).is_advisory());
        assert!(!finding(KeySeverity::Required).is_advisory());
        assert!(!DriftFinding::StampMissing.is_advisory());
    }

    #[test]
    fn has_drift_ignores_advisory_findings() {
        let recommended = DriftFinding::MissingConfigKey {
            key: "status_on_pr".to_string(),
            since_schema_version: 2,
            severity: KeySeverity::Recommended,
            suggested_default: Some(DefaultValue::Str("In Review")),
        };
        assert!(!has_drift(&[]));
        assert!(!has_drift(std::slice::from_ref(&recommended)));
        assert!(has_drift(&[recommended, DriftFinding::StampMissing]));
    }

    #[test]
    fn quiet_findings_surface_missing_required_keys_but_not_recommended_ones() {
        let doc = parse("schema_version = 2\n[backend]\nprovider = \"github\"\n");
        let findings = quiet_findings(&doc, None, TEST_KEYS);
        assert_eq!(
            findings,
            vec![DriftFinding::MissingConfigKey {
                key: "work.merge.model".to_string(),
                since_schema_version: 2,
                severity: KeySeverity::Required,
                suggested_default: None,
            }]
        );
        let nudge = quiet_nudge(&findings[0]);
        assert!(
            nudge.contains("work.merge.model") && nudge.contains("tm check"),
            "names the key and where to look: {nudge}"
        );
    }

    #[test]
    fn quiet_check_missing_repo_config_is_an_error() {
        let env = test_env();
        let mut out = Vec::new();

        let err = run_check_quiet(&env.paths, &mut out).expect_err("missing config should error");
        assert!(matches!(err, CheckCliError::MissingRepoConfig { .. }));
    }

    #[test]
    fn run_check_writes_no_files() {
        let env = test_env();
        write_repo_config(&env, "");

        let snapshot = |dir: &Path| -> Vec<PathBuf> {
            let mut entries: Vec<PathBuf> = walk(dir);
            entries.sort();
            entries
        };
        fn walk(dir: &Path) -> Vec<PathBuf> {
            let mut out = Vec::new();
            let Ok(read) = std::fs::read_dir(dir) else {
                return out;
            };
            for entry in read.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    out.extend(walk(&path));
                } else {
                    out.push(path);
                }
            }
            out
        }

        let before = snapshot(env.repo_dir.parent().unwrap());

        let runner = ClaudeRunner;
        let ctx = ctx(&env, &runner);
        let mut out = Vec::new();
        run_check(&ctx, &mut out).expect("check should succeed");

        let after = snapshot(env.repo_dir.parent().unwrap());
        assert_eq!(before, after, "run_check must write no files");
    }

    // --- resolved models (GitHub issue #143) ---

    /// A global config `config::load` accepts, plus `extra`.
    fn write_global_config(env: &TestEnv, extra: &str) {
        std::fs::create_dir_all(env.paths.global.parent().unwrap()).unwrap();
        std::fs::write(
            &env.paths.global,
            format!(
                "jira_base_url = \"https://x.atlassian.net\"\n\
                 jira_email = \"x@example.com\"\n\
                 default_project_key = \"PROJ\"\n{extra}"
            ),
        )
        .unwrap();
    }

    fn rendered_check(env: &TestEnv) -> (Vec<DriftFinding>, String) {
        let runner = ClaudeRunner;
        let mut out = Vec::new();
        let findings = run_check(&ctx(env, &runner), &mut out).expect("check should succeed");
        (findings, String::from_utf8(out).unwrap())
    }

    #[test]
    fn check_reports_the_resolved_model_per_runner_and_surface() {
        let env = test_env();
        write_global_config(&env, "[work]\ndefault_model = \"sonnet\"\n");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             repo = \".\"\n\
             model = \"fable\"\n\
             [work.merge]\n",
        );

        let (_, rendered) = rendered_check(&env);

        assert!(rendered.contains("models:"), "{rendered}");
        assert!(
            rendered.contains("claude lane widget: fable ([work.lanes.widget] model)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("claude merge session: sonnet ([work] default_model)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("claude usage probe: haiku (built-in default)"),
            "{rendered}"
        );
    }

    #[test]
    fn check_flags_a_model_the_preferred_runner_rejects_as_drift() {
        let env = test_env();
        write_global_config(&env, "");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             repo = \".\"\n\
             model = \"venice/glm\"\n",
        );

        let (findings, rendered) = rendered_check(&env);

        let rejected: Vec<_> = findings
            .iter()
            .filter(|f| matches!(f, DriftFinding::RejectedModel { .. }))
            .collect();
        assert_eq!(rejected.len(), 1, "{findings:?}");
        assert!(!rejected[0].is_advisory());
        assert!(has_drift(&findings));
        assert!(
            rendered.contains("`[work.lanes.widget] model` = \"venice/glm\" is skipped on claude"),
            "{rendered}"
        );
    }

    #[test]
    fn check_flags_a_model_only_a_fallback_runner_rejects_as_advisory() {
        let env = test_env();
        write_global_config(
            &env,
            "[agent]\nstrategy = \"priority\"\norder = [\"claude\", \"opencode\"]\n",
        );
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             repo = \".\"\n\
             model = \"opus\"\n",
        );

        let (findings, rendered) = rendered_check(&env);

        let rejected: Vec<_> = findings
            .iter()
            .filter(|f| matches!(f, DriftFinding::RejectedModel { .. }))
            .collect();
        assert_eq!(rejected.len(), 1, "{findings:?}");
        assert!(rejected[0].is_advisory(), "{findings:?}");
        assert!(
            rendered.contains("opencode lane widget: venice/z-ai-glm-5-3-flash (built-in default)"),
            "{rendered}"
        );
    }

    /// A repo whose one lane prompt names the `thatch-coding-workflow` skill,
    /// with that skill and the default auto-review skills installed at the
    /// user level.
    fn thatch_lane_repo(env: &TestEnv) {
        for skill in [
            "thatch-coding-workflow",
            crate::work::auto_review::FOLLOWUP_SKILL,
        ] {
            write_home_skill(env, skill, "A thatch skill.");
        }
        write_home_thatch_command(env, "peer-review", "A thatch command.");
        let lane_prompt = env.repo_dir.join(".tskmstr/prompts/widget-lane.md");
        std::fs::create_dir_all(lane_prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(
            &lane_prompt,
            "Plan the change with the `thatch-coding-workflow` skill.\n",
        )
        .expect("write lane prompt");
        write_repo_config(
            env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             prompt_file = \".tskmstr/prompts/widget-lane.md\"\n",
        );
    }

    fn check_with(env: &TestEnv, thatch: ThatchProbe) -> (Vec<DriftFinding>, String) {
        let runner = ClaudeRunner;
        let ctx = ctx_with_thatch(env, &runner, thatch);
        let mut out = Vec::new();
        let findings = run_check(&ctx, &mut out).expect("check should succeed");
        (findings, String::from_utf8(out).expect("utf8"))
    }

    #[test]
    fn thatch_missing_from_path_is_reported_when_a_prompt_names_a_thatch_skill() {
        let env = test_env();
        thatch_lane_repo(&env);

        let (findings, rendered) = check_with(&env, ThatchProbe::Missing);

        let expected = DriftFinding::ThatchMissing {
            session: "work.lanes.widget".to_string(),
            skill: "thatch-coding-workflow".to_string(),
        };
        assert_eq!(findings, vec![expected.clone()]);
        assert!(!expected.is_advisory());
        assert!(
            rendered.contains("`thatch` is not on PATH")
                && rendered.contains("thatch-coding-workflow")
                && rendered.contains("thatch setup"),
            "{rendered}"
        );
    }

    #[test]
    fn default_auto_review_prompt_is_scanned_without_its_table() {
        let env = test_env();
        write_repo_config(&env, "schema_version = 2\n");

        let (findings, _) = check_with(&env, ThatchProbe::Missing);

        assert_eq!(
            findings,
            vec![DriftFinding::ThatchMissing {
                session: "work.auto_review".to_string(),
                skill: ClaudeRunner.auto_review_skill().to_string(),
            }]
        );
    }

    #[test]
    fn thatch_missing_is_silent_when_no_prompt_names_a_thatch_skill() {
        let env = test_env();
        let lane_prompt = env.repo_dir.join(".tskmstr/prompts/widget-lane.md");
        std::fs::create_dir_all(lane_prompt.parent().unwrap()).expect("mkdir");
        std::fs::write(&lane_prompt, "Recall thatch memory, then work.\n").expect("write");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.lanes.widget]\n\
             prompt_file = \".tskmstr/prompts/widget-lane.md\"\n\
             [work.auto_review]\n\
             prompt = \"Review {key} with /review.\"\n",
        );

        let (findings, _) = check_with(&env, ThatchProbe::Missing);

        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn unchecked_thatch_probe_reports_nothing() {
        let env = test_env();
        thatch_lane_repo(&env);

        let (findings, _) = check_with(&env, ThatchProbe::Unchecked);

        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn thatch_older_than_the_floor_is_drift() {
        let env = test_env();
        thatch_lane_repo(&env);

        let (findings, rendered) = check_with(
            &env,
            ThatchProbe::Installed {
                version: Some("0.2.9".to_string()),
            },
        );

        let expected = DriftFinding::ThatchOutdated {
            found: "0.2.9".to_string(),
            minimum: MIN_THATCH_VERSION.to_string(),
        };
        assert_eq!(findings, vec![expected.clone()]);
        assert!(!expected.is_advisory());
        assert!(
            rendered.contains("0.2.9") && rendered.contains(MIN_THATCH_VERSION),
            "{rendered}"
        );
    }

    #[test]
    fn thatch_at_or_above_the_floor_is_clean_whatever_the_prefix() {
        let env = test_env();
        thatch_lane_repo(&env);

        for version in ["thatch v0.3.4", "1.0.0", "0.3.0-beta.1"] {
            let (findings, _) = check_with(
                &env,
                ThatchProbe::Installed {
                    version: Some(version.to_string()),
                },
            );
            assert!(findings.is_empty(), "{version}: {findings:?}");
        }
    }

    #[test]
    fn unreadable_thatch_version_is_not_reported() {
        let env = test_env();
        thatch_lane_repo(&env);

        let (findings, _) = check_with(&env, ThatchProbe::Installed { version: None });

        assert!(findings.is_empty(), "{findings:?}");
    }

    /// Writes a `SKILL.md` under the user-level Claude Code skills dir with
    /// `description` as its frontmatter description.
    fn write_home_skill(env: &TestEnv, name: &str, description: &str) {
        let dir = env.home.join(".claude/skills").join(name);
        std::fs::create_dir_all(&dir).expect("mkdir skill");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\nBody.\n"),
        )
        .expect("write skill");
    }

    /// Writes `<name>.md` under the user-level Claude Code `thatch`
    /// command namespace, where thatch installs its `thatch:<name>`
    /// commands, with `description` as its frontmatter description.
    fn write_home_thatch_command(env: &TestEnv, name: &str, description: &str) {
        let dir = env.home.join(".claude/commands/thatch");
        std::fs::create_dir_all(&dir).expect("mkdir commands");
        std::fs::write(
            dir.join(format!("{name}.md")),
            format!("---\ndescription: {description}\n---\n\nBody.\n"),
        )
        .expect("write command");
    }

    #[test]
    fn default_claude_auto_review_command_missing_is_reported() {
        let env = test_env();
        write_home_skill(&env, "thatch-review-followup", "Follow-up review rounds.");
        write_repo_config(&env, "schema_version = 2\n");

        let (findings, rendered) = check_with(
            &env,
            ThatchProbe::Installed {
                version: Some(MIN_THATCH_VERSION.to_string()),
            },
        );

        assert_eq!(
            findings,
            vec![DriftFinding::ThatchSkillNotInstalled {
                session: "work.auto_review".to_string(),
                skill: "thatch:peer-review".to_string(),
                runner: "Claude Code".to_string(),
            }]
        );
        assert!(rendered.contains("thatch:peer-review"), "{rendered}");
    }

    #[test]
    fn default_claude_auto_review_command_installed_is_clean() {
        let env = test_env();
        write_home_skill(&env, "thatch-review-followup", "Follow-up review rounds.");
        write_home_thatch_command(&env, "peer-review", "Review another author's change.");
        write_repo_config(&env, "schema_version = 2\n");

        let (findings, _) = check_with(
            &env,
            ThatchProbe::Installed {
                version: Some(MIN_THATCH_VERSION.to_string()),
            },
        );

        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn repo_local_thatch_command_counts_as_installed() {
        let env = test_env();
        write_home_skill(&env, "thatch-review-followup", "Follow-up review rounds.");
        let dir = env.repo_dir.join(".claude/commands/thatch");
        std::fs::create_dir_all(&dir).expect("mkdir commands");
        std::fs::write(dir.join("peer-review.md"), "Review.\n").expect("write command");
        write_repo_config(&env, "schema_version = 2\n");

        let (findings, _) = check_with(
            &env,
            ThatchProbe::Installed {
                version: Some(MIN_THATCH_VERSION.to_string()),
            },
        );

        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn host_limited_skill_is_reported_with_session_skill_and_runner() {
        let env = test_env();
        write_home_skill(
            &env,
            "thatch-code-review",
            "Multi-agent code review coordinator. opencode only (requires sub-agent support).",
        );
        write_home_skill(&env, "thatch-review-followup", "Follow-up review rounds.");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.auto_review]\n\
             fix_threshold = \"medium\"\n\
             first_round_skill = \"thatch-code-review\"\n",
        );

        let (findings, rendered) = check_with(
            &env,
            ThatchProbe::Installed {
                version: Some(MIN_THATCH_VERSION.to_string()),
            },
        );

        let expected = DriftFinding::HostLimitedSkill {
            session: "work.auto_review".to_string(),
            skill: "thatch-code-review".to_string(),
            host: "opencode".to_string(),
            runner: "Claude Code".to_string(),
            path: env.home.join(".claude/skills/thatch-code-review/SKILL.md"),
        };
        assert_eq!(findings, vec![expected.clone()]);
        assert!(!expected.is_advisory());
        assert!(
            rendered.contains("[work.auto_review]")
                && rendered.contains("thatch-code-review")
                && rendered.contains("opencode only")
                && rendered.contains("Claude Code"),
            "{rendered}"
        );
    }

    #[test]
    fn named_skill_absent_from_the_runners_skills_dirs_is_reported() {
        let env = test_env();
        write_home_skill(&env, "thatch-review-followup", "Follow-up review rounds.");
        write_repo_config(
            &env,
            "schema_version = 2\n\
             [work.auto_review]\n\
             first_round_skill = \"thatch-code-review\"\n",
        );

        let (findings, rendered) = check_with(
            &env,
            ThatchProbe::Installed {
                version: Some(MIN_THATCH_VERSION.to_string()),
            },
        );

        let expected = DriftFinding::ThatchSkillNotInstalled {
            session: "work.auto_review".to_string(),
            skill: "thatch-code-review".to_string(),
            runner: "Claude Code".to_string(),
        };
        assert_eq!(findings, vec![expected.clone()]);
        assert!(!expected.is_advisory());
        assert!(
            rendered.contains("[work.auto_review]")
                && rendered.contains("thatch-code-review")
                && rendered.contains("Claude Code")
                && rendered.contains("thatch setup"),
            "{rendered}"
        );
    }

    #[test]
    fn skill_limited_to_the_running_host_is_clean() {
        let env = test_env();
        thatch_lane_repo(&env);
        write_home_skill(
            &env,
            "thatch-coding-workflow",
            "Workflow. Claude Code only.",
        );

        let (findings, _) = check_with(
            &env,
            ThatchProbe::Installed {
                version: Some(MIN_THATCH_VERSION.to_string()),
            },
        );

        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn only_in_other_phrasings_is_not_a_host_limit() {
        for description in [
            "Teaching notes. Informational only, never blocking.",
            "The lens fan-out is opencode-only; on Claude Code the lenses run inline.",
            "Runs everywhere, not opencode only.",
        ] {
            assert_eq!(
                host_limit(description, &ClaudeRunner),
                None,
                "{description}"
            );
        }
        assert_eq!(
            host_limit(
                "Coordinator. opencode only (needs sub-agents).",
                &ClaudeRunner
            ),
            Some("opencode")
        );
    }

    #[test]
    fn thatch_skill_refs_finds_skill_names_and_plugin_commands() {
        let text = "Use `thatch-review-pedantic`, thatch-review-economy, \
                    /thatch:refine, and `thatch:peer-review`. Recall thatch \
                    memory. Not mythatch-x or my-thatch:y. Ratio thatch: 3.";
        assert_eq!(
            thatch_skill_refs(text),
            vec![
                "thatch-review-pedantic".to_string(),
                "thatch-review-economy".to_string(),
                "/thatch:refine".to_string(),
                "thatch:peer-review".to_string(),
            ]
        );
    }
}
