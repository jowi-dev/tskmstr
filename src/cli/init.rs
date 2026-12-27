//! `tm init`: interactive wizard that onboards the current repo — backend
//! choice, repo-local `.tskmstr.toml`, work-lane scaffolding, status labels,
//! and session assets — so `tm board` works immediately after (GitHub
//! issue #8). Scaffolded assets default into the committed `.tskmstr/`
//! directory (`docs/decisions/0006-repo-local-assets.md`), and the wizard
//! can finish by launching an agent-assisted setup session that fills them
//! out with the repo's real gates (GitHub issue #30).
//!
//! The repo-local file is edited with `toml_edit` rather than re-serialized
//! from a struct so a re-run preserves the user's comments and formatting;
//! values the wizard leaves unchanged are never rewritten.
//!
//! Every run also stamps the top-level `schema_version` key with
//! [`config::manifest::CURRENT_SCHEMA_VERSION`] (GitHub issue #38), so a
//! later `tm check` can tell whether a repo was onboarded by a tskmstr new
//! enough to have written today's expected assets.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;
use toml_edit::{DocumentMut, Item, Table, value};

use crate::agent::{AgentInvocation, AgentRunner, InvocationInputs, RunMode};
use crate::config::{
    self, AgentKind, BackendKind, Config, ConfigError, ConfigPaths, GlobalConfigSeed,
    manifest::{self, DefaultValue},
};
use crate::github::gh_cli::GhCli;
use crate::keychain::{KeychainError, KeychainStore};
use crate::ticketing::provider::TicketProvider;

use super::Prompter;

/// Errors surfaced by `tm init`.
#[derive(Debug, Error)]
pub enum InitCliError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Auth(#[from] super::auth::AuthCliError),
    #[error(transparent)]
    Keychain(#[from] KeychainError),
    #[error("failed to parse {path}: {source}")]
    ParseRepoConfig {
        path: PathBuf,
        source: toml_edit::TomlError,
    },
    #[error("`{key}` in {path} is not a table; fix it by hand and re-run `tm init`")]
    NotATable { key: String, path: PathBuf },
    #[error("cannot determine where .tskmstr.toml would live (no working directory)")]
    NoRepoDir,
    #[error("--yes could not resolve a default for {field}; run `tm init` without --yes")]
    MissingDefault { field: &'static str },
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Dependencies for [`run_init`], injected so the wizard is testable with
/// canned prompt answers and fake clients (mirrors
/// [`super::auth::AuthContext`]).
pub struct InitContext<'a> {
    /// Where the global config and the repo-local `.tskmstr.toml` live.
    pub paths: &'a ConfigPaths,
    /// Home directory, for locating user-level skills and prompt files.
    pub home: &'a Path,
    /// Keychain a Jira token may already be stored in.
    pub keychain: &'a dyn KeychainStore,
    /// The `JIRA_API_TOKEN` environment variable, if set.
    pub env_token: Option<String>,
    /// Builds a [`TicketProvider`] for the Jira token handoff.
    pub jira_client_factory: &'a dyn Fn(&Config, &str) -> Box<dyn TicketProvider>,
    /// GitHub CLI, for creating the `tm:status/*` labels.
    pub gh: &'a dyn GhCli,
    /// `owner/name` detected from the `origin` remote, if any.
    pub origin_slug: Option<String>,
    /// Default branch detected from `origin/HEAD`, if any.
    pub origin_default_branch: Option<String>,
    /// Whether the user-level session hooks are already installed.
    pub hooks_installed: bool,
    /// Performs `tm work hooks install --user`; `Err` is a display message.
    pub hook_installer: &'a dyn Fn(&mut dyn Write) -> Result<(), String>,
    /// The AI coding agent this wizard onboards session assets for (`tm
    /// init` runs before any config necessarily exists, so this is the
    /// default runner — see `main.rs`'s `run_init`, which mirrors
    /// `agent_runner_or_default`'s other no-config callers).
    pub runner: &'a dyn AgentRunner,
    /// Launches the agent-assisted setup session in the foreground (from the
    /// repo root) and waits for it to exit; `Err` is a display message.
    /// Injected so the wizard is testable without spawning a real agent.
    /// The real launcher admits the session (GitHub issue #149), then
    /// builds its invocation through the closure it is handed and records
    /// it as a `setup` run row (see [`crate::work::setup_session`]).
    pub setup_launcher: &'a SetupLauncher<'a>,
}

/// The setup-session launcher seam: given a builder that turns an
/// [`crate::work::admission::Admitted`] into the session's invocation, it
/// admits, builds, launches and waits. `Err` is a display message.
pub type SetupLauncher<'a> = dyn Fn(&dyn Fn(&crate::work::admission::Admitted) -> AgentInvocation) -> Result<(), String>
    + 'a;

/// `tm init`: inspect the repo, ask the questions the config files would
/// otherwise force the user to remember, and write everything `tm board`
/// needs. With `yes`, accept the default answer for every question.
pub fn run_init(
    ctx: &InitContext,
    yes: bool,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
) -> Result<(), InitCliError> {
    let repo_config_path = ctx.paths.repo.clone().ok_or(InitCliError::NoRepoDir)?;
    let file_existed = repo_config_path.exists();
    let original = if file_existed {
        std::fs::read_to_string(&repo_config_path)?
    } else {
        String::new()
    };
    let mut doc: DocumentMut =
        original
            .parse()
            .map_err(|source| InitCliError::ParseRepoConfig {
                path: repo_config_path.clone(),
                source,
            })?;

    // --- Questions ---
    let backend = ask_backend(ctx, yes, &doc, prompter, out)?;
    let mut create_labels_in: Option<String> = None;
    let mut global_seed: Option<GlobalConfigSeed> = None;
    let mut needs_login = false;

    match backend {
        BackendKind::Github => {
            let default = str_at(&doc, &["backend", "github", "repo"])
                .map(str::to_string)
                .or_else(|| ctx.origin_slug.clone())
                .unwrap_or_default();
            let slug = ask_required(
                yes,
                prompter,
                out,
                "GitHub repo (owner/name)",
                &default,
                "the GitHub repo slug",
            )?;
            set_str(
                &mut doc,
                &["backend"],
                "provider",
                "github",
                &repo_config_path,
            )?;
            set_str(
                &mut doc,
                &["backend", "github"],
                "repo",
                &slug,
                &repo_config_path,
            )?;
            if ask_confirm(
                yes,
                prompter,
                &format!("Create the tm:status/* labels in {slug} now?"),
                true,
            )? {
                create_labels_in = Some(slug);
            }
        }
        BackendKind::Jira => {
            let global_doc = read_global_doc(ctx);
            let global_field = |key: &str| -> Option<String> {
                global_doc
                    .as_ref()
                    .and_then(|d| jira_field(d, key))
                    .map(str::to_string)
            };
            // Defaults prefer a repo-local override, then the global config —
            // the same precedence `config::merge` resolves at load time.
            let default_for = |key: &str| -> String {
                jira_field(&doc, key)
                    .map(str::to_string)
                    .or_else(|| global_field(key))
                    .unwrap_or_default()
            };

            let base_url = ask_required(
                yes,
                prompter,
                out,
                "Jira base URL (e.g. https://your-site.atlassian.net)",
                &default_for("jira_base_url"),
                "the Jira base URL",
            )?;
            let email = ask_required(
                yes,
                prompter,
                out,
                "Jira email",
                &default_for("jira_email"),
                "the Jira email",
            )?;
            let project_key = ask_required(
                yes,
                prompter,
                out,
                "Default Jira project key",
                &default_for("default_project_key"),
                "the default Jira project key",
            )?
            .to_uppercase();

            set_str(
                &mut doc,
                &["backend"],
                "provider",
                "jira",
                &repo_config_path,
            )?;
            if ctx.paths.global.exists() {
                // The global config stays authoritative (restructuring it is
                // out of scope); only answers that differ from it land as
                // repo-local `[backend.jira]` overrides.
                for (key, answer) in [
                    ("jira_base_url", &base_url),
                    ("jira_email", &email),
                    ("default_project_key", &project_key),
                ] {
                    if global_field(key).as_deref() != Some(answer.as_str()) {
                        set_str(
                            &mut doc,
                            &["backend", "jira"],
                            key,
                            answer,
                            &repo_config_path,
                        )?;
                    }
                }
            } else {
                global_seed = Some(GlobalConfigSeed {
                    jira_base_url: base_url,
                    jira_email: email,
                    default_project_key: project_key,
                });
            }

            let token = match &ctx.env_token {
                Some(token) => Some(token.clone()),
                None => ctx.keychain.get_token()?,
            };
            needs_login = token.is_none();
        }
    }

    let fresh = !file_existed;
    let mut lane_scaffolds = lane_step(ctx, yes, &mut doc, &repo_config_path, prompter, out)?;
    let lane_prompt_paths: Vec<PathBuf> = lane_scaffolds
        .prompts
        .iter()
        .map(|(path, _)| path.clone())
        .collect();
    let subagent_def_paths: Vec<PathBuf> = lane_scaffolds
        .subagent_defs
        .iter()
        .map(|(path, _)| path.clone())
        .collect();

    status_transitions_step(backend, yes, fresh, &mut doc, &repo_config_path, prompter)?;
    merge_model_step(
        ctx.runner,
        yes,
        fresh,
        &mut doc,
        &repo_config_path,
        prompter,
        out,
    )?;
    fill_registered_defaults(backend, fresh, &mut doc);

    let sections = [
        SessionSection {
            table: "create",
            question: "Configure ticket create sessions ([work.create], the board's `c` key)?",
            default_prompt: ctx.runner.default_create_prompt(),
            prompt_file_name: "create",
            thatch_template: CREATE_THATCH_TEMPLATE,
            dir_fallback_to_audit: false,
        },
        SessionSection {
            table: "review_watch",
            question: "Configure review-watch sessions ([work.review_watch])?",
            default_prompt: ctx.runner.default_cleanup_prompt_template(),
            prompt_file_name: "review",
            thatch_template: REVIEW_THATCH_TEMPLATE,
            dir_fallback_to_audit: true,
        },
        SessionSection {
            table: "audit",
            question: "Configure ticket audit sessions ([work.audit], the board's `a` key)?",
            default_prompt: ctx.runner.default_audit_prompt_template(),
            prompt_file_name: "audit",
            thatch_template: AUDIT_THATCH_TEMPLATE,
            dir_fallback_to_audit: false,
        },
    ];
    let mut session_prompt_paths = Vec::new();
    let mut session_missing_skills = Vec::new();
    for section in &sections {
        let outcome = session_step(
            ctx,
            yes,
            &mut doc,
            &repo_config_path,
            prompter,
            out,
            section,
            fresh,
        )?;
        let scaffolded_review = section.table == "review_watch" && outcome.scaffold.is_some();
        if let Some((path, contents)) = outcome.scaffold {
            session_prompt_paths.push(path.clone());
            lane_scaffolds.prompts.push((path, contents));
        }
        // GitHub issue #124: accepting the thatch review prompt also wires
        // the auto-review round prompt, with no extra question; `tm review
        // auto` stays opt-in through `[work.auto_review].auto`.
        if scaffolded_review
            && let Some((path, contents)) = auto_review_scaffold(ctx, &mut doc, &repo_config_path)?
        {
            session_prompt_paths.push(path.clone());
            lane_scaffolds.prompts.push((path, contents));
        }
        if let Some(missing) = outcome.missing_skill {
            session_missing_skills.push(missing);
        }
    }
    ask_runner(yes, &mut doc, &repo_config_path, prompter, out)?;
    stamp_schema_version(&mut doc);
    let install_hooks = !ctx.hooks_installed
        && ask_confirm(
            yes,
            prompter,
            &format!(
                "Install the {} session hooks (tm work hooks install --user)?",
                ctx.runner.display_name()
            ),
            false,
        )?;

    let tasks = SetupTasks {
        lane_prompts: lane_prompt_paths,
        session_prompts: session_prompt_paths,
        missing_skills: session_missing_skills,
        subagent_defs: subagent_def_paths,
    };

    // --- Writes ---
    ensure_global_exists(ctx, global_seed.as_ref(), out)?;
    if !write_repo_file(
        yes,
        prompter,
        out,
        &repo_config_path,
        file_existed,
        &original,
        &doc,
    )? {
        writeln!(out, "Nothing else to do.")?;
        return Ok(());
    }

    for (path, contents) in lane_scaffolds
        .prompts
        .into_iter()
        .chain(lane_scaffolds.subagent_defs)
    {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, contents)?;
        writeln!(out, "Wrote {}", path.display())?;
    }

    // Prove the board can start from what was written.
    config::load(ctx.paths)?;

    // --- Side effects ---
    if needs_login {
        if yes {
            writeln!(
                out,
                "No Jira API token found. Run `tm auth login` to store one."
            )?;
        } else {
            writeln!(out, "No Jira API token found; starting `tm auth login`.")?;
            let auth_ctx = super::auth::AuthContext {
                paths: ctx.paths,
                keychain: ctx.keychain,
                env_token: ctx.env_token.clone(),
                jira_client_factory: ctx.jira_client_factory,
            };
            super::auth::login(&auth_ctx, prompter, out)?;
        }
    }

    if let Some(slug) = create_labels_in
        && let Err(err) = super::backend::init_labels(BackendKind::Github, &slug, ctx.gh, out)
    {
        writeln!(
            out,
            "warning: creating labels failed: {err}. Run `tm backend init-labels` once resolved."
        )?;
    }

    if install_hooks {
        if let Err(message) = (ctx.hook_installer)(out) {
            writeln!(out, "warning: hook install failed: {message}")?;
        }
    } else if !ctx.hooks_installed {
        writeln!(
            out,
            "hint: run `tm work hooks install --user` to enable session telemetry."
        )?;
    }

    offer_agent_setup(
        ctx.runner,
        ctx.setup_launcher,
        ctx.paths,
        "tm init",
        yes,
        &tasks,
        prompter,
        out,
    )?;

    writeln!(out)?;
    writeln!(out, "Done. Run `tm board` to open the board.")?;
    Ok(())
}

/// Offer to launch an agent session that fills out this run's scaffolded
/// assets (GitHub issue #30). Skipped under `yes` (scripted setup keeps
/// the static skeleton) and when there is nothing to set up. Declining
/// keeps the static skeleton, naming `rerun_hint` (the calling command) as
/// the way to get the offer again. A launch failure warns but never fails
/// the caller.
///
/// Takes `runner`/`setup_launcher` rather than a whole [`InitContext`]:
/// `tm update` (`src/cli/update.rs`) makes the same offer for the assets
/// *it* scaffolds, so the two commands share one setup-session flow.
#[allow(clippy::too_many_arguments)]
pub(crate) fn offer_agent_setup(
    runner: &dyn AgentRunner,
    setup_launcher: &SetupLauncher<'_>,
    paths: &ConfigPaths,
    rerun_hint: &str,
    yes: bool,
    tasks: &SetupTasks,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
) -> io::Result<()> {
    if yes
        || (tasks.lane_prompts.is_empty()
            && tasks.session_prompts.is_empty()
            && tasks.missing_skills.is_empty()
            && tasks.subagent_defs.is_empty())
    {
        return Ok(());
    }

    let question = format!(
        "Launch a {} session now to fill out the scaffolded assets with this repo's real gates?",
        runner.display_name()
    );
    if !ask_confirm(false, prompter, &question, true)? {
        writeln!(
            out,
            "Keeping the static starter assets; re-run `{rerun_hint}` to fill them out with an agent later."
        )?;
        return Ok(());
    }

    // The launcher admits the session (GitHub issue #149) before it builds
    // the invocation through this closure.
    let build = |admitted: &crate::work::admission::Admitted| {
        runner.build_invocation(
            admitted,
            InvocationInputs {
                prompt: setup_session_prompt(tasks),
                model: setup_session_model(runner, paths),
                max_turns: None,
                permission_mode: None,
                settings_path: None,
                // No run id in the session's env: the launcher finishes the
                // setup row from the child's exit status itself, so no hook
                // must.
                run_id: None,
                mode: RunMode::Interactive,
                tool_scope: crate::agent::ToolScope::Full,
            },
        )
    };
    if let Err(message) = setup_launcher(&build) {
        writeln!(
            out,
            "warning: launching the setup session failed: {message}"
        )?;
    }
    Ok(())
}

/// The setup session's model (GitHub issue #143). The session has no
/// `model` key of its own, so it resolves `[work] default_model`, then
/// `[agent.<runner>] default_model`, then the built-in default, from the
/// config as just written. A config that doesn't load yet (no backend
/// credentials, say) leaves only the built-in default.
fn setup_session_model(runner: &dyn AgentRunner, paths: &ConfigPaths) -> String {
    let config = crate::config::load(paths).ok();
    crate::work::model::ModelDefaults::from_optional(config.as_ref())
        .resolve(runner, &[])
        .model
}

/// The tm-shipped "create work lane" setup prompt (GitHub issue #30):
/// composed at launch time from this run's scaffolded lane prompts and
/// missing session skills, so the session that reads it knows exactly what
/// to fill in and where.
fn setup_session_prompt(tasks: &SetupTasks) -> String {
    let mut prompt = String::new();
    prompt.push_str("# tm repo setup\n\n");
    prompt.push_str(
        "You are setting up autonomous work-lane assets for the repository at the \
         current working directory. Explore the repo first and ground every \
         instruction you write in what is actually here — never invent a command \
         or convention this repo doesn't have.\n\n",
    );
    prompt.push_str(
        "- Find the real quality gates: the build, test, lint, and format commands \
         that exist in this repo. Verify each command exists (locate its config or \
         run it) before naming it; never write a placeholder.\n\
         - Note branch and PR conventions (default branch, branch naming, how PRs \
         open) and hazards an autonomous agent must not touch.\n\
         - Ask the operator about anything the repo cannot answer (deploy rules, \
         forbidden paths, review conventions) before writing it down.\n\
         - Keep every generated asset inside the repository so a fresh clone gets \
         a working lane.\n",
    );

    if !tasks.lane_prompts.is_empty() {
        prompt.push_str("\n## Lane prompts\n\n");
        for path in &tasks.lane_prompts {
            prompt.push_str(&format!("- Fill out {} in place.\n", path.display()));
        }
        prompt.push_str(
            "\nKeep the skeleton's shape — single-ticket scope, run `tm ready <KEY>` \
             first and stop when blocked, the thatch recall, archaeology, \
             PR-description and reflection steps, test-driven changes, small \
             imperative-mood commits — and replace the placeholder \"Before finishing\" comment with \
             the verified gate commands in the order a run must leave them green.\n",
        );
    }

    if !tasks.session_prompts.is_empty() {
        prompt.push_str("\n## Session prompts\n\n");
        for path in &tasks.session_prompts {
            prompt.push_str(&format!("- Fill out {} in place.\n", path.display()));
        }
        prompt.push_str(
            "\nEach is a thatch session prompt: keep its shape — recall thatch memory \
             before acting, invoke the named thatch skill(s), and write the detailed \
             plan or review material back to thatch memory — and replace the \
             \"Repo-specific context\" placeholder with this repo's real conventions.\n",
        );
    }

    if !tasks.missing_skills.is_empty() {
        prompt.push_str("\n## Session skills\n\n");
        for skill in &tasks.missing_skills {
            prompt.push_str(&format!(
                "- Author the /{} skill at {} (invoked by the configured session prompt `{}`).\n",
                skill.name,
                skill.path.display(),
                skill.session_prompt
            ));
        }
        prompt.push_str(
            "\nEach skill is a directory containing a SKILL.md describing what the \
             session should do; ask the operator what the skill should cover where \
             the repo cannot answer.\n",
        );
    }

    if !tasks.subagent_defs.is_empty() {
        prompt.push_str("\n## Subagent definitions\n\n");
        for path in &tasks.subagent_defs {
            prompt.push_str(&format!(
                "- Confirm/fill out {} in place.\n",
                path.display()
            ));
        }
        prompt.push_str(
            "\nSet the `model` frontmatter to the model delegated work should run as \
             (replace any placeholder), keep the house delegation constraints (no \
             further sub-agents, no commits), and make sure the lane prompt delegates \
             to this agent by name.\n",
        );
    }

    prompt.push_str(
        "\nWhen done, summarize what was written and remind the operator to review \
         and commit the generated files.\n",
    );
    prompt
}

/// Detect the GitHub `owner/name` slug from `dir`'s `origin` remote, for
/// offering as the wizard's default. `None` on any failure.
pub fn detect_origin_slug(dir: &Path) -> Option<String> {
    config::detect_origin_repo(dir)
}

/// Detect the default branch from `dir`'s `origin/HEAD` symbolic ref, for
/// offering as the lane `base_branch` default. `None` on any failure —
/// notably on clones where `git remote set-head` never ran, which is exactly
/// why the wizard writes the answer explicitly.
pub fn detect_origin_default_branch(dir: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let symref = String::from_utf8_lossy(&output.stdout);
    parse_origin_head(symref.trim()).map(str::to_string)
}

/// `origin/main` -> `main`.
fn parse_origin_head(symref: &str) -> Option<&str> {
    symref
        .strip_prefix("origin/")
        .filter(|branch| !branch.is_empty())
}

/// Repo-local assets the agent-assisted setup session should author (GitHub
/// issue #30): lane prompts scaffolded as static skeletons this run, and
/// session skills the config references but that exist nowhere on disk.
///
/// `pub(crate)`: `tm update` (`src/cli/update.rs`) builds the same task list
/// from the drift findings it fixes and feeds it to [`offer_agent_setup`].
#[derive(Default)]
pub(crate) struct SetupTasks {
    /// Resolved paths of lane-prompt files written as skeletons this run.
    pub(crate) lane_prompts: Vec<PathBuf>,
    /// Resolved paths of thatch session-prompt files (create/review/audit)
    /// scaffolded this run, for the setup session to tailor per repo.
    pub(crate) session_prompts: Vec<PathBuf>,
    /// Session skills to author.
    pub(crate) missing_skills: Vec<MissingSkill>,
    /// Resolved paths of subagent definition files scaffolded this run
    /// (GitHub issue #52) — the setup session confirms/fills their `model`
    /// frontmatter and delegation body against the repo's real conventions.
    pub(crate) subagent_defs: Vec<PathBuf>,
}

/// One missing session skill: the `/name` token a session prompt leads with,
/// nowhere on disk (neither repo-local nor user-level).
pub(crate) struct MissingSkill {
    /// The skill name (no leading slash).
    pub(crate) name: String,
    /// Repo-local directory the skill should be authored at (the session
    /// dir's skills dir — where the session that invokes it will look).
    pub(crate) path: PathBuf,
    /// The configured session prompt that invokes it, for context.
    pub(crate) session_prompt: String,
}

/// Thatch scaffold for `[work.create]`: recall memory, draft with the
/// `thatch-ticket-description` skill, write the plan back, leave repo context.
const CREATE_THATCH_TEMPLATE: &str = "\
# Create a ticket

Draft a new ticket for this repository. Keep the ticket body human-readable;
put the detailed plan in thatch memory, not the ticket.

## Recall thatch memory first

Before drafting, search thatch memory for context relevant to this repo and the
work you are about to describe — prior plans, conventions, and decisions — so
the ticket agrees with what the project already knows.

## Draft with the thatch skill

Use the `thatch-ticket-description` skill to draft the ticket: clear sections,
bold/italic emphasis for scanning, and no invented requirements.

## Write the plan back to thatch memory

Record the detailed plan and background you gathered in thatch memory so a later
session can recall it. Keep the ticket body itself concise and readable.

## File it, audited only on sign-off

`tm ready` only offers a ticket with a passing audit. Pass `--audited` to
`tm ticket create` only when the human confirms the draft is well-defined; never
certify a ticket you drafted on your own. Without that confirmation, file it
without `--audited` and it waits for `tm ticket audit`.

## Repo-specific context

<!-- TODO: fill in this repo's ticket conventions, labels, templates, and any
     project-specific detail the create session should know. -->
";

/// Thatch scaffold for `[work.audit]`: recall memory for `{key}`, run
/// `/thatch:refine` on the ticket's PROPOSED APPROACH, check what refine does
/// not (links, blockers, lane size), write refine's revisions back to the
/// ticket body, then record the verdict (GitHub issue #206). `{key}` is
/// substituted at launch.
const AUDIT_THATCH_TEMPLATE: &str = "\
# Audit ticket {key}

Audit ticket {key}: check that its description still matches reality, that
its proposed approach holds up against the code, and that a headless lane run
can carry it out without a human. Keep the ticket body human-readable; keep
detailed findings in thatch memory.

Start with `tm ticket audit {key}` to read the ticket, its links, and its last
audit.

## Recall thatch memory first

Search thatch memory for context on {key} and this repo before auditing — prior
plans, decisions, and related tickets — so the audit is grounded in what the
project already knows. The `thatch-code-archaeology` skill helps when the ticket
touches unfamiliar code.

## Refine the proposed approach

Run `/thatch:refine` on the ticket's PROPOSED APPROACH section as the plan to
refine. Use refine as it is; do not change how it works. It checks the plan's
premises against the code and revises the plan until its reviewer agrees.

## Check what refine does not

Refine does not check links, blockers, or lane size, and the verdict depends on
them. Confirm the ticket's links and blockers are right, and that one lane run
can finish it. Ask the user about any gap you cannot close from the code.

## Write the ticket back

Use the `thatch-ticket-description` skill to write refine's revisions back to
the ticket body, along with anything else that has drifted, without inventing
requirements. Do this before recording a verdict: a `ready` verdict needs the
revised body on the ticket.

## Record the verdict

Record the verdict with `tm ticket audit {key} --record ready` or
`tm ticket audit {key} --record needs-work --notes \"<why>\"`.

## Write findings back to thatch memory

Record the detailed audit notes and any re-plan in thatch memory. Keep the
ticket body concise.

## Repo-specific context

<!-- TODO: fill in this repo's audit conventions and the signals that mean a
     ticket needs rework. -->
";

/// Thatch scaffold for `[work.review_watch]`: recall memory for `{key}`, apply
/// the thatch review specialists to the `{findings_file}`, write the outcome
/// back, leave repo context. `{key}` and `{findings_file}` are substituted at
/// launch.
const REVIEW_THATCH_TEMPLATE: &str = "\
# Respond to review on {key}

Work through the review findings in {findings_file} for ticket {key}. Keep the
PR conversation human-readable; keep detailed analysis in thatch memory.

## Recall thatch memory first

Search thatch memory for context on {key} and this repo before responding, so
your fixes agree with prior decisions and plans.

## Review with the thatch specialist skills

Apply the thatch review specialists as they fit the findings —
`thatch-review-pedantic`, `thatch-review-acceptance`, `thatch-review-state-flow`,
and `thatch-review-economy` — and use `thatch-review-synthesizer` to reconcile
them into one deduplicated pass before you act.

## Write the review outcome back to thatch memory

Record the detailed review reasoning and any follow-up plan in thatch memory.

## Repo-specific context

<!-- TODO: fill in this repo's review conventions and any checks the review
     session must always run. -->
";

/// Thatch scaffold for `[work.auto_review]` (GitHub issue #124): one review
/// round of `tm review auto`. `{key}`, `{round}`, `{skill}` and `{prior}`
/// are substituted per round, and the completion section naming the
/// findings file is appended (see `crate::work::auto_review::render_prompt`).
const AUTO_REVIEW_THATCH_TEMPLATE: &str = "\
# Auto-review {key}, round {round}

Review the changes on this branch for ticket {key} with the `{skill}` skill.
Do not post anything to GitHub and do not change any code.

## Recall thatch memory first

Search thatch memory for context on {key} and this repo before reviewing, so
findings agree with prior decisions and deferred work.

## Review

{prior}Run `{skill}` against this branch.

## Write the review outcome back to thatch memory

Record the detailed review reasoning in thatch memory.

## Findings

Report every CONFIRMED finding as one object in a JSON array:

    {\"path\": \"src/lib.rs\", \"start_line\": 10, \"end_line\": 12,
     \"severity\": \"MEDIUM\", \"specialist\": \"state-flow\",
     \"body\": \"What is wrong, why, and what to change.\"}

`path` is repo-relative; lines are 1-based and inclusive, anchored to the head
SHA. `severity` is one of LOW, MEDIUM, HIGH, BLOCKING. tm appends a completion
signal section after this prompt saying where and how to write the array;
writing it is the last step.

## Repo-specific context

<!-- TODO: fill in this repo's review conventions. -->
";

/// Wires `[work.auto_review].prompt_file` to `.tskmstr/prompts/auto-review.md`
/// and returns the file to scaffold, when the section has no prompt source
/// of its own. An existing file is wired but not rewritten.
fn auto_review_scaffold(
    ctx: &InitContext,
    doc: &mut DocumentMut,
    repo_config_path: &Path,
) -> Result<Option<(PathBuf, String)>, InitCliError> {
    let keys = ["work", "auto_review"];
    if str_at(doc, &["work", "auto_review", "prompt"]).is_some()
        || str_at(doc, &["work", "auto_review", "prompt_file"]).is_some()
    {
        return Ok(None);
    }
    let repo_dir = repo_config_path.parent().unwrap_or_else(|| Path::new("."));
    let rel = ".tskmstr/prompts/auto-review.md";
    let resolved = resolve_repo_relative(rel, repo_dir, ctx.home);
    set_str(doc, &keys, "prompt_file", rel, repo_config_path)?;
    if resolved.exists() {
        return Ok(None);
    }
    Ok(Some((resolved, AUTO_REVIEW_THATCH_TEMPLATE.to_string())))
}

/// One of the optional `[work.create]` / `[work.review_watch]` /
/// `[work.audit]` sections the wizard can fill in.
struct SessionSection {
    /// Table name under `[work]`.
    table: &'static str,
    /// The confirm question enabling the section.
    question: &'static str,
    /// The prompt the section runs when none is configured, whose leading
    /// `/skill` is checked for existence. It is the agent runner's default,
    /// so it matches what a launch actually uses.
    default_prompt: &'static str,
    /// Stem of the thatch prompt file scaffolded under `.tskmstr/prompts/`
    /// (e.g. `"create"`, `"review"`, `"audit"`).
    prompt_file_name: &'static str,
    /// Full body of the thatch prompt scaffolded when the section has neither
    /// a `prompt` nor a `prompt_file` of its own.
    thatch_template: &'static str,
    /// Whether an unset `dir` should default to `[work.audit]`'s — true only
    /// for `review_watch`, which falls back to audit's dir at load time.
    dir_fallback_to_audit: bool,
}

/// What a [`session_step`] produced: an optional thatch prompt file to write
/// (and wire via `prompt_file`) and/or a missing user-supplied skill to warn
/// about. Both empty means the section was declined or left untouched.
#[derive(Default)]
struct SessionOutcome {
    /// `(path, contents)` of a thatch prompt file to scaffold this run.
    scaffold: Option<(PathBuf, String)>,
    /// A skill the section's string prompt invokes but that exists nowhere.
    missing_skill: Option<MissingSkill>,
}

/// Ask about an optional session section, write its `dir`, and — when the
/// section has neither its own `prompt` nor `prompt_file` — offer to scaffold
/// a thatch prompt file and wire it via `prompt_file` (GitHub issue #47). A
/// section that already sets `prompt` or `prompt_file` is left untouched, so a
/// repo that hand-configured one keeps it (no conflicting double-set). When
/// the thatch scaffold is declined the section falls back to its string
/// `default_prompt`, whose user-supplied `/skill` is warned about if missing.
///
/// `fresh` (a first-ever onboarding of this repo) flips the enable default to
/// yes so a plain `tm init` leans on the thatch workflow; a re-run keeps the
/// old presence-based default so it stays a no-op.
#[allow(clippy::too_many_arguments)]
fn session_step(
    ctx: &InitContext,
    yes: bool,
    doc: &mut DocumentMut,
    repo_config_path: &Path,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
    section: &SessionSection,
    fresh: bool,
) -> Result<SessionOutcome, InitCliError> {
    let repo_dir = repo_config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let present = doc
        .get("work")
        .and_then(Item::as_table_like)
        .and_then(|work| work.get(section.table))
        .is_some();
    if !ask_confirm(yes, prompter, section.question, present || fresh)? {
        return Ok(SessionOutcome::default());
    }

    let dir_default = str_at(doc, &["work", section.table, "dir"])
        .or_else(|| {
            section
                .dir_fallback_to_audit
                .then(|| str_at(doc, &["work", "audit", "dir"]))
                .flatten()
        })
        .unwrap_or(".")
        .to_string();
    let dir = ask_required(
        yes,
        prompter,
        out,
        &format!(
            "Session directory for [work.{}] (\".\" = this repo)",
            section.table
        ),
        &dir_default,
        "the session directory",
    )?;
    set_str(doc, &["work", section.table], "dir", &dir, repo_config_path)?;

    // A section that already carries its own prompt source is left alone:
    // scaffolding a `prompt_file` next to an existing `prompt` would be a
    // config-rejecting double-set, and an existing `prompt_file` is the
    // owner's deliberate choice (GitHub issue #47).
    let has_prompt = str_at(doc, &["work", section.table, "prompt"]).is_some();
    let has_prompt_file = str_at(doc, &["work", section.table, "prompt_file"]).is_some();
    let resolved_dir = resolve_repo_relative(&dir, &repo_dir, ctx.home);
    if has_prompt {
        let prompt = str_at(doc, &["work", section.table, "prompt"])
            .unwrap_or(section.default_prompt)
            .to_string();
        return Ok(SessionOutcome {
            scaffold: None,
            missing_skill: warn_if_skill_missing(ctx, out, &prompt, &resolved_dir)?,
        });
    }
    if has_prompt_file {
        return Ok(SessionOutcome::default());
    }

    // Neither set: wire a thatch prompt file, scaffolding it if absent.
    let rel = format!(".tskmstr/prompts/{}.md", section.prompt_file_name);
    let resolved = resolve_repo_relative(&rel, &repo_dir, ctx.home);
    if resolved.exists() {
        set_str(
            doc,
            &["work", section.table],
            "prompt_file",
            &rel,
            repo_config_path,
        )?;
        return Ok(SessionOutcome::default());
    }
    if ask_confirm(
        yes,
        prompter,
        &format!("Scaffold a thatch prompt at {}?", resolved.display()),
        true,
    )? {
        set_str(
            doc,
            &["work", section.table],
            "prompt_file",
            &rel,
            repo_config_path,
        )?;
        return Ok(SessionOutcome {
            scaffold: Some((resolved, section.thatch_template.to_string())),
            missing_skill: None,
        });
    }

    // Declined the scaffold: the section keeps its string default, so warn
    // about that prompt's skill the way it always has.
    Ok(SessionOutcome {
        scaffold: None,
        missing_skill: warn_if_skill_missing(ctx, out, section.default_prompt, &resolved_dir)?,
    })
}

/// Warn when the skill a session prompt invokes (its leading `/name` token)
/// exists neither in the session directory's repo-local skills nor in the
/// user-level ones. Returns the missing skill (for [`SetupTasks`]) when one
/// was warned about.
fn warn_if_skill_missing(
    ctx: &InitContext,
    out: &mut dyn Write,
    prompt: &str,
    dir: &Path,
) -> io::Result<Option<MissingSkill>> {
    let Some(skill) = prompt
        .split_whitespace()
        .next()
        .and_then(|first| first.strip_prefix('/'))
    else {
        return Ok(None);
    };
    let repo_skill = ctx.runner.skills_dir(dir).join(skill);
    let home_skill = ctx.runner.skills_dir(ctx.home).join(skill);
    if repo_skill.exists() || home_skill.exists() {
        return Ok(None);
    }
    writeln!(
        out,
        "warning: the /{skill} skill is user-supplied (tm does not ship it); expected at {} or {}.",
        repo_skill.display(),
        home_skill.display()
    )?;
    Ok(Some(MissingSkill {
        name: skill.to_string(),
        path: repo_skill,
        session_prompt: prompt.to_string(),
    }))
}

/// Ask which ticket backend the repo uses, re-prompting until the answer
/// parses. Defaults to the configured provider, else `github` when an origin
/// remote was detected, else `jira`.
fn ask_backend(
    ctx: &InitContext,
    yes: bool,
    doc: &DocumentMut,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
) -> Result<BackendKind, InitCliError> {
    let default = str_at(doc, &["backend", "provider"])
        .map(str::to_string)
        .unwrap_or_else(|| {
            if ctx.origin_slug.is_some() {
                "github"
            } else {
                "jira"
            }
            .to_string()
        });
    if yes {
        return BackendKind::parse(&default)
            .ok_or(ConfigError::InvalidProvider { value: default }.into());
    }
    loop {
        let answer = prompter.prompt_line("Ticket backend (jira or github)", &default)?;
        match BackendKind::parse(answer.trim()) {
            Some(kind) => return Ok(kind),
            None => writeln!(out, "expected \"jira\" or \"github\"")?,
        }
    }
}

/// Ask which AI coding agent runner `tm` launches (`[agent] default`),
/// re-prompting until the answer names a runner [`AgentKind::parse`]
/// recognizes. A table that already lists `available` runners, or uses the
/// legacy `strategy`/`order` keys (which `tm update` rewrites), already
/// declares its routing and is left alone. A legacy `runner` key is read as
/// the current value and replaced by `default` (GitHub issue #192). The
/// default-named runner stays implicit: the key is written
/// only when it is already present (so an answer can fix an invalid value in
/// place) or the answer differs from the built-in default, keeping a
/// default-accepting run free of an `[agent]` table. With `yes`, the current
/// value is kept — unless it doesn't parse, which errors rather than
/// silently persisting a runner no `tm` command would accept.
///
/// The answer takes effect on the next `tm` invocation: this wizard's own
/// session-asset probes keep using the [`InitContext::runner`] resolved at
/// startup.
fn ask_runner(
    yes: bool,
    doc: &mut DocumentMut,
    repo_config_path: &Path,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
) -> Result<(), InitCliError> {
    let names = AgentKind::names().join(", ");
    if ["available", "strategy", "order"]
        .iter()
        .any(|key| agent_sets(doc, key))
    {
        return Ok(());
    }
    let current = str_at(doc, &["agent", "default"])
        .or_else(|| str_at(doc, &["agent", "runner"]))
        .map(str::to_string);
    let default = current
        .clone()
        .unwrap_or_else(|| AgentKind::default().as_str().to_string());
    let answer = if yes {
        AgentKind::parse(&default)
            .ok_or(ConfigError::InvalidRunner { value: default })?
            .as_str()
            .to_string()
    } else {
        loop {
            let answer = prompter.prompt_line(&format!("AI agent runner ({names})"), &default)?;
            match AgentKind::parse(answer.trim()) {
                Some(kind) => break kind.as_str().to_string(),
                None => writeln!(out, "expected one of: {names}")?,
            }
        }
    };
    if current.is_some() || answer != AgentKind::default().as_str() {
        if let Some(agent) = doc.get_mut("agent").and_then(Item::as_table_like_mut) {
            agent.remove("runner");
        }
        set_str(doc, &["agent"], "default", &answer, repo_config_path)?;
    }
    Ok(())
}

/// Whether the repo's `[agent]` table sets `key` at all.
fn agent_sets(doc: &DocumentMut, key: &str) -> bool {
    doc.get("agent")
        .and_then(Item::as_table_like)
        .is_some_and(|agent| agent.contains_key(key))
}

/// The four `status_on_*` keys, in the order a ticket meets them, each with
/// the question its prompt asks.
const STATUS_TRANSITIONS: [(&str, &str); 4] = [
    (
        "status_on_create",
        "Status to move a ticket to when `tm ticket create` makes it",
    ),
    (
        "status_on_run_start",
        "Status to move a ticket to when a run starts on it",
    ),
    (
        "status_on_pr",
        "Status to move a ticket to when its PR opens",
    ),
    (
        "status_on_merge",
        "Status to move a ticket to when its PR merges",
    ),
];

/// The status name the registry suggests for `key` on `backend`
/// ([`manifest::EXPECTED_CONFIG_KEYS`]), or `None` when the backend's status
/// names are its own (Jira). Reading the registry keeps `tm init`, `tm check`
/// and `tm update` on one set of defaults.
fn registered_status_default(backend: BackendKind, key: &str) -> Option<&'static str> {
    manifest::EXPECTED_CONFIG_KEYS
        .iter()
        .find(|expected| expected.path == [key])
        .and_then(|expected| (expected.suggested_default)(backend))
        .and_then(|default| match default {
            DefaultValue::Str(status) => Some(status),
            DefaultValue::Bool(_) => None,
        })
}

/// Ask whether to wire the four `status_on_*` transitions (GitHub issues #50
/// and #286): the workflow statuses a ticket moves to when `tm ticket create`
/// makes it, when a run starts on it, when `tm pr create` opens its PR, and
/// when its PR merges. Without them a freshly onboarded repo creates, starts
/// and merges tickets that never move on the board, because each
/// [`config::Config`] `status_on_*` field defaults to "leave the ticket
/// alone".
///
/// One confirmation covers all four, then each key gets its own prompt; a
/// blank answer leaves that key unset. On a `fresh` onboarding, GitHub offers
/// the registry's status names (To Do, In Progress, In Review, Done: the
/// labels `tm init` creates) as defaults; Jira offers none, because its
/// workflow names are the board's own. On a re-run an absent key defaults to
/// blank and the confirmation defaults to "no" unless some key is already
/// set, so a review pass never injects a key without explicit input. Under
/// `--yes`, a fresh GitHub onboarding writes every default
/// non-interactively; Jira and every re-run are skipped. An already-set
/// value is offered as the default and never silently overwritten.
fn status_transitions_step(
    backend: BackendKind,
    yes: bool,
    fresh: bool,
    doc: &mut DocumentMut,
    repo_config_path: &Path,
    prompter: &mut dyn Prompter,
) -> Result<(), InitCliError> {
    let existing: Vec<Option<String>> = STATUS_TRANSITIONS
        .iter()
        .map(|(key, _)| str_at(doc, &[key]).map(str::to_string))
        .collect();
    // A default is offered only on a fresh onboarding; see the doc comment.
    let fresh_default = |key: &str| {
        if fresh {
            registered_status_default(backend, key)
        } else {
            None
        }
    };

    if yes {
        for ((key, _), current) in STATUS_TRANSITIONS.iter().zip(&existing) {
            if current.is_none()
                && let Some(status) = fresh_default(key)
            {
                set_str(doc, &[], key, status, repo_config_path)?;
            }
        }
        return Ok(());
    }

    let default_confirm = existing.iter().any(Option::is_some)
        || (fresh && registered_status_default(backend, "status_on_pr").is_some());
    if !ask_confirm(
        false,
        prompter,
        "Wire ticket status transitions (status_on_create, status_on_run_start, \
         status_on_pr, status_on_merge), so tickets move as their work progresses?",
        default_confirm,
    )? {
        return Ok(());
    }

    for ((key, question), current) in STATUS_TRANSITIONS.iter().zip(existing) {
        let default = current
            .clone()
            .or_else(|| fresh_default(key).map(str::to_string))
            .unwrap_or_default();
        let answer = prompter.prompt_line(
            &format!("{question} ({key}); blank to leave unset"),
            &default,
        )?;
        let status = answer.trim();
        if !status.is_empty() && current.as_deref() != Some(status) {
            set_str(doc, &[], key, status, repo_config_path)?;
        }
    }
    Ok(())
}

/// Fill every other registered key ([`manifest::EXPECTED_CONFIG_KEYS`]) that
/// has a suggested default for `backend` and is still absent, on a fresh
/// onboarding only (GitHub issue #286). This is what keeps `tm init --yes`
/// in step with `tm check`: a key registered later is written here with no
/// new question. The `status_on_*` keys are skipped, because
/// [`status_transitions_step`] asks about them and a declined answer must
/// stay declined.
fn fill_registered_defaults(backend: BackendKind, fresh: bool, doc: &mut DocumentMut) {
    if !fresh {
        return;
    }
    for key in manifest::EXPECTED_CONFIG_KEYS {
        if STATUS_TRANSITIONS
            .iter()
            .any(|(status_key, _)| key.path == [*status_key])
        {
            continue;
        }
        if let Some(default) = (key.suggested_default)(backend) {
            super::update::set_missing_key(doc, key.path, default);
        }
    }
}

/// Ask for `[work.merge] model`, the model a rebase conflict session uses
/// (GitHub issue #286). A fresh onboarding offers the runner's built-in
/// default, and `--yes` writes it; a re-run offers the existing value, or
/// blank when there is none, and `--yes` on a re-run writes nothing. A blank
/// answer leaves the key unset.
fn merge_model_step(
    runner: &dyn AgentRunner,
    yes: bool,
    fresh: bool,
    doc: &mut DocumentMut,
    repo_config_path: &Path,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
) -> Result<(), InitCliError> {
    let existing = str_at(doc, &["work", "merge", "model"]).map(str::to_string);
    if yes && !fresh {
        return Ok(());
    }
    let prompt = ModelPrompt {
        label: "Merge conflict session model",
        section: "[work.merge]",
        offer_builtin: fresh,
    };
    if let Some(model) = ask_model(runner, yes, prompter, out, existing.as_deref(), &prompt)?
        && existing.as_deref() != Some(model.as_str())
    {
        set_str(doc, &["work", "merge"], "model", &model, repo_config_path)?;
    }
    Ok(())
}

/// Prompt for a required value, re-prompting while the answer is empty. With
/// `yes`, take `default` — or fail if there is no default to take.
fn ask_required(
    yes: bool,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
    message: &str,
    default: &str,
    field: &'static str,
) -> Result<String, InitCliError> {
    if yes {
        if default.is_empty() {
            return Err(InitCliError::MissingDefault { field });
        }
        return Ok(default.to_string());
    }
    loop {
        let answer = prompter.prompt_line(message, default)?;
        let trimmed = answer.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
        writeln!(out, "This field is required.")?;
    }
}

/// What [`ask_model`] asks about: the prompt's label, the config section
/// named when the key is left unset, and whether an absent key offers the
/// runner's built-in default (otherwise blank).
struct ModelPrompt {
    label: &'static str,
    section: &'static str,
    offer_builtin: bool,
}

/// Ask for a section's `model`, runner-aware (GitHub issue #51). Returns the
/// value to write, or `None` to leave `model` unset. The spelling help comes
/// from the runner's [`AgentRunner::lane_model_prompt`]; the offered default
/// is the existing value, else (with `offer_builtin`) the runner's built-in
/// default (`crate::config::AgentKind::builtin_models`, GitHub issue #143).
/// With `yes`, takes that default. An empty interactive answer leaves the
/// key unset, with a printed note on what runs will use instead.
fn ask_model(
    runner: &dyn AgentRunner,
    yes: bool,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
    existing: Option<&str>,
    prompt: &ModelPrompt,
) -> Result<Option<String>, InitCliError> {
    let guidance = runner.lane_model_prompt();
    let builtin = crate::work::model::builtin_default_model(runner);
    let default = existing
        .or(prompt.offer_builtin.then_some(builtin))
        .unwrap_or_default()
        .to_string();
    if yes {
        return Ok((!default.is_empty()).then_some(default));
    }
    loop {
        let answer = prompter.prompt_line(
            &format!("{} ({}); blank to leave unset", prompt.label, guidance.help),
            &default,
        )?;
        let trimmed = answer.trim();
        if trimmed.is_empty() {
            print_model_unset_consequence(runner, prompt.section, out)?;
            return Ok(None);
        }
        match runner.validate_lane_model(trimmed) {
            Ok(()) => return Ok(Some(trimmed.to_string())),
            Err(reason) => writeln!(out, "{reason}")?,
        }
    }
}

/// Print the consequence of leaving `section`'s `model` unset (GitHub issue
/// #51): the launch resolves its model through the rest of the chain (GitHub
/// issue #143, [`crate::work::model`]).
fn print_model_unset_consequence(
    runner: &dyn AgentRunner,
    section: &str,
    out: &mut dyn Write,
) -> io::Result<()> {
    writeln!(
        out,
        "Leaving {section} `model` unset; runs will use [work] default_model, \
         else [agent.{}] default_model, else `{}`.",
        runner.name(),
        crate::work::model::builtin_default_model(runner)
    )
}
/// The starter assets a [`lane_step`] run produces: lane-prompt skeletons
/// (a newly configured lane's, plus any already-configured lane whose prompt
/// file is missing — see [`audit_existing_lane_prompts`]) and subagent
/// definition files (GitHub issue #52). Each is a `(path, contents)` pair
/// [`run_init`] writes after the config is committed.
#[derive(Default)]
struct LaneScaffolds {
    prompts: Vec<(PathBuf, String)>,
    subagent_defs: Vec<(PathBuf, String)>,
}

/// Ask about a work lane and write it into `doc`: `repo = "."` by default,
/// an explicit `base_branch` (the `origin/HEAD` fallback fails on clones
/// where that ref was never set), a `prompt_file`, and an optional
/// delegation `subagent` (GitHub issue #52). Returns the starter assets to
/// scaffold — see [`LaneScaffolds`].
fn lane_step(
    ctx: &InitContext,
    yes: bool,
    doc: &mut DocumentMut,
    repo_config_path: &Path,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
) -> Result<LaneScaffolds, InitCliError> {
    let repo_dir = repo_config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let existing_lanes: Vec<String> = doc
        .get("work")
        .and_then(Item::as_table_like)
        .and_then(|work| work.get("lanes"))
        .and_then(Item::as_table_like)
        .map(|lanes| lanes.iter().map(|(name, _)| name.to_string()).collect())
        .unwrap_or_default();

    let mut scaffolds = LaneScaffolds::default();
    let wanted = if existing_lanes.is_empty() {
        ask_confirm(
            yes,
            prompter,
            "Configure a work lane for this repo (used by the board's `w` key)?",
            true,
        )?
    } else {
        writeln!(out, "Existing lanes: {}", existing_lanes.join(", "))?;
        // Before the add/update question, since declining it is the common
        // re-run answer and must not skip the check.
        scaffolds.prompts.extend(audit_existing_lane_prompts(
            ctx,
            yes,
            doc,
            &existing_lanes,
            &repo_dir,
            prompter,
            out,
        )?);
        ask_confirm(yes, prompter, "Add or update a lane?", false)?
    };
    if !wanted {
        return Ok(scaffolds);
    }

    let name_default = repo_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = ask_required(
        yes,
        prompter,
        out,
        "Lane name",
        &name_default,
        "the lane name",
    )?;

    let existing = |field: &str| -> Option<String> {
        str_at(doc, &["work", "lanes", name.as_str(), field]).map(str::to_string)
    };
    let repo = ask_required(
        yes,
        prompter,
        out,
        "Lane repo (\".\" = this repo)",
        &existing("repo").unwrap_or_else(|| ".".to_string()),
        "the lane repo",
    )?;
    let base_branch = ask_required(
        yes,
        prompter,
        out,
        "Lane base branch",
        &existing("base_branch")
            .or_else(|| ctx.origin_default_branch.clone())
            .unwrap_or_else(|| "main".to_string()),
        "the lane base branch",
    )?;
    let prompt_file = ask_required(
        yes,
        prompter,
        out,
        "Lane prompt file",
        &existing("prompt_file").unwrap_or_else(|| format!(".tskmstr/prompts/{name}-lane.md")),
        "the lane prompt file",
    )?;

    // Read the existing model before the mutable `set_str` calls below, so
    // the immutable `existing` borrow is released first.
    let existing_model = existing("model");
    let lane_path = ["work", "lanes", name.as_str()];
    set_str(doc, &lane_path, "repo", &repo, repo_config_path)?;
    set_str(
        doc,
        &lane_path,
        "base_branch",
        &base_branch,
        repo_config_path,
    )?;
    set_str(
        doc,
        &lane_path,
        "prompt_file",
        &prompt_file,
        repo_config_path,
    )?;

    let lane_model = ModelPrompt {
        label: "Lane model",
        section: "[work.lanes]",
        offer_builtin: true,
    };
    if let Some(model) = ask_model(
        ctx.runner,
        yes,
        prompter,
        out,
        existing_model.as_deref(),
        &lane_model,
    )? {
        set_str(doc, &lane_path, "model", &model, repo_config_path)?;
    }

    let resolved = resolve_repo_relative(&prompt_file, &repo_dir, ctx.home);
    let mut new_prompt = if !resolved.exists() {
        offer_lane_prompt(yes, prompter, out, &name, &resolved, false)?
    } else {
        None
    };

    // Delegation subagent (GitHub issue #52). When configured, the model
    // lives in the scaffolded definition's frontmatter (an owned asset), the
    // lane records only the agent's name, and the freshly scaffolded lane
    // prompt gains a delegation section pointing at it by name.
    if let Some(choice) = offer_subagent(
        ctx,
        yes,
        doc,
        &repo_dir,
        &name,
        repo_config_path,
        prompter,
        out,
    )? {
        if let Some((_, contents)) = new_prompt.as_mut() {
            contents.push_str(&lane_delegation_section(&choice.agent_name));
        }
        if let Some(def) = choice.scaffold {
            scaffolds.subagent_defs.push(def);
        }
    }

    scaffolds.prompts.extend(new_prompt);
    Ok(scaffolds)
}

/// The outcome of [`offer_subagent`] when the operator opts into a delegation
/// subagent for a lane.
struct SubagentChoice {
    /// The agent's name (e.g. `impl`), for the lane prompt's delegation
    /// section. Recorded in the lane's `subagent` config key.
    agent_name: String,
    /// The `(path, contents)` definition to scaffold, or `None` when a
    /// definition already exists at that path (never overwritten).
    scaffold: Option<(PathBuf, String)>,
}

/// Offer to configure a delegation subagent for the just-configured lane
/// (GitHub issue #52): ask for the agent name and its model, record the
/// name in the lane's `subagent` key, and scaffold the runner's subagent
/// definition (opencode's `.opencode/agent/<name>.md` or claude's
/// `.claude/agents/<name>.md`) with the declared model in its `model`
/// frontmatter.
///
/// Skipped under `yes`: a scripted run has no way to declare a model. The
/// model is optional interactively too — a blank answer scaffolds the
/// [`crate::agent::SUBAGENT_MODEL_PLACEHOLDER`] for the setup session to
/// fill in later, matching `tm update`'s catch-up scaffold. An existing
/// definition file is never overwritten — the name is still recorded, but
/// no scaffold is returned.
#[allow(clippy::too_many_arguments)]
fn offer_subagent(
    ctx: &InitContext,
    yes: bool,
    doc: &mut DocumentMut,
    repo_dir: &Path,
    lane: &str,
    repo_config_path: &Path,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
) -> Result<Option<SubagentChoice>, InitCliError> {
    if yes {
        return Ok(None);
    }
    let existing = str_at(doc, &["work", "lanes", lane, "subagent"]).map(str::to_string);
    if !ask_confirm(
        yes,
        prompter,
        "Configure a delegation subagent for this lane (scaffolds an agent definition)?",
        existing.is_some(),
    )? {
        return Ok(None);
    }

    let agent_name = ask_required(
        yes,
        prompter,
        out,
        "Subagent name",
        &existing.unwrap_or_else(|| "impl".to_string()),
        "the subagent name",
    )?;
    // The subagent's model. Unlike the lane's own required fields this is
    // *optional*: a blank answer scaffolds the placeholder for the setup
    // session (or operator) to fill in later, exactly as `tm update`'s
    // catch-up scaffold does (see `SUBAGENT_MODEL_PLACEHOLDER`). Prompting
    // for it with an empty-default `ask_required` would instead re-prompt
    // forever on a blank line — an unsatisfiable loop with no escape but
    // Ctrl-C, and an OOM under a test's exhausted `FakePrompter`.
    let model = {
        let answer = prompter.prompt_line(
            &format!(
                "Subagent model (the model {} runs delegated work as); blank to fill in later",
                ctx.runner.display_name()
            ),
            "",
        )?;
        let trimmed = answer.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };

    set_str(
        doc,
        &["work", "lanes", lane],
        "subagent",
        &agent_name,
        repo_config_path,
    )?;

    let def_path = ctx.runner.agent_definition_path(repo_dir, &agent_name);
    let scaffold = if def_path.exists() {
        writeln!(
            out,
            "subagent definition already exists at {}; left unchanged.",
            def_path.display()
        )?;
        None
    } else {
        Some((
            def_path,
            ctx.runner
                .agent_definition_template(&agent_name, model.as_deref()),
        ))
    };
    Ok(Some(SubagentChoice {
        agent_name,
        scaffold,
    }))
}

/// The delegation section appended to a scaffolded lane prompt when a
/// subagent is configured (GitHub issue #52): delegates the mechanical work
/// to the named agent, keeping the model and policy together in the owned
/// definition rather than naming a model string in prose.
///
/// `pub(crate)`: shared with `tm update` (`src/cli/update.rs`), which appends
/// the same section when it scaffolds a missing lane prompt for a lane that
/// already declares a subagent.
pub(crate) fn lane_delegation_section(agent: &str) -> String {
    format!(
        "\n## Delegation\n\
         \n\
         Delegate implementation, test-writing, and mechanical edits to the `{agent}`\n\
         subagent (defined in this repo's agent directory, with its own `model`). Keep\n\
         planning, review, and commits in this session; the subagent must not commit or\n\
         spawn further agents.\n"
    )
}

/// Check every already-configured lane for a missing prompt file and offer to
/// scaffold each one.
///
/// A lane run resolves its prompt before doing anything else and fails
/// preflight when the file is absent (`RunLaneError::PromptFileMissing`), and
/// a lane can acquire that state without ever passing through this wizard —
/// hand-written config, or a `prompt_file` left unset so the run falls back
/// to `~/.claude/prompts/<lane>.md`. Since a re-run's "Add or update a lane?"
/// defaults to no, the check has to be independent of that answer, or a
/// re-run walks straight past the one thing that would break the lane.
fn audit_existing_lane_prompts(
    ctx: &InitContext,
    yes: bool,
    doc: &DocumentMut,
    lanes: &[String],
    repo_dir: &Path,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
) -> Result<Vec<(PathBuf, String)>, InitCliError> {
    let mut scaffolds = Vec::new();
    for lane in lanes {
        let resolved = existing_lane_prompt_path(ctx.runner, ctx.home, doc, lane, repo_dir);
        if resolved.exists() {
            continue;
        }
        writeln!(
            out,
            "lane `{lane}` has no prompt file at {}.",
            resolved.display()
        )?;
        scaffolds.extend(offer_lane_prompt(
            yes, prompter, out, lane, &resolved, true,
        )?);
    }
    Ok(scaffolds)
}

/// Where an already-configured lane's prompt file resolves to, mirroring
/// `resolve_prompt_path` in `src/work/run.rs`: the lane's `prompt_file`
/// (relative to the repo root), else the runner's own default lane-prompt
/// path (`~/.claude/prompts/<lane>.md` for `claude`) the run would use.
///
/// Takes `runner`/`home` rather than a whole [`InitContext`] so `tm check`
/// (`src/cli/check.rs`) can resolve the same path without depending on
/// init's wizard-specific dependencies — the two commands share this
/// resolution logic so they cannot drift apart on what "the lane's prompt
/// file" means.
pub(crate) fn existing_lane_prompt_path(
    runner: &dyn AgentRunner,
    home: &Path,
    doc: &DocumentMut,
    lane: &str,
    repo_dir: &Path,
) -> PathBuf {
    match str_at(doc, &["work", "lanes", lane, "prompt_file"]) {
        Some(value) => resolve_repo_relative(value, repo_dir, home),
        None => runner.default_lane_prompt_path(home, lane),
    }
}

/// Offer to scaffold a starter prompt at `resolved` for `lane`, warning with
/// the preflight consequence when declined. `existing` distinguishes an
/// already-configured lane (whose prompt the wizard is only auditing) from
/// one just configured in this run, for the "why nothing was written"
/// wording.
fn offer_lane_prompt(
    yes: bool,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
    lane: &str,
    resolved: &Path,
    existing: bool,
) -> Result<Option<(PathBuf, String)>, InitCliError> {
    if ask_confirm(
        yes,
        prompter,
        &format!("Scaffold a starter lane prompt at {}?", resolved.display()),
        true,
    )? {
        return Ok(Some((resolved.to_path_buf(), lane_prompt_template(lane))));
    }
    let lead = if existing { "left" } else { "warning:" };
    writeln!(
        out,
        "{lead} no prompt file at {}; `tm work run {lane} <KEY>` will fail preflight until it exists.",
        resolved.display()
    )?;
    Ok(None)
}

/// Where a config path value (lane `prompt_file`, session `dir`) points on
/// disk. Relative paths resolve against the repo root, matching how
/// `resolve_prompt_path` (`src/work/run.rs`) resolves a lane `prompt_file`
/// at run time.
///
/// `pub(crate)`: shared with `tm check` (`src/cli/check.rs`), which resolves
/// the same lane/session path values for its presence checks.
pub(crate) fn resolve_repo_relative(value: &str, repo_dir: &Path, home: &Path) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/") {
        return home.join(rest);
    }
    let path = Path::new(value);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo_dir.join(path)
    }
}

/// Starter contents for a scaffolded lane prompt file.
///
/// `pub(crate)`: shared with `tm update` (`src/cli/update.rs`), which
/// scaffolds the same skeleton for a configured lane whose prompt file is
/// missing.
pub(crate) fn lane_prompt_template(lane: &str) -> String {
    format!(
        r#"# {lane} work lane

Autonomous work session for a single ticket in this repository. Do
not scope-creep beyond the named ticket.

## Start

1. Run `tm ready <KEY>` and stop if it reports the ticket blocked.
2. Work only `<KEY>`. Note unrelated bugs or cleanup as follow-ups
   instead of fixing them here.
3. Before reading code, run thatch `memory_recall` for `<KEY>`, for the
   area it touches, and for this lane's branch name. Prior sessions may
   already have investigated it.

## Workflow

- Investigate with the `thatch-code-archaeology` skill, then plan and
  keep a checklist with the `thatch-coding-workflow` skill.
- Write work-in-progress notes (decisions, gotchas, status) as thatch
  memories scoped to this lane's branch.
- Write a failing test before the implementation that makes it pass.
- Keep commits small and focused, one logical change per commit.

## Before finishing

<!-- List the checks a run must leave green, e.g. your formatter,
     linter, and test suite. -->

## Open the pull request

Draft the `tm pr create` body with the `thatch-pr-description` skill.

## Wrap up

Before the final message, record what this session learned with the
`thatch-session-reflection` skill.
"#
    )
}

/// Confirm a yes/no question; with `yes`, take `default` silently.
fn ask_confirm(
    yes: bool,
    prompter: &mut dyn Prompter,
    message: &str,
    default: bool,
) -> io::Result<bool> {
    if yes {
        return Ok(default);
    }
    prompter.confirm_with_default(message, default)
}

/// Read the string at a dotted `path` in `doc`, if present.
///
/// `pub(crate)`: `tm check` (`src/cli/check.rs`) reads the same repo-local
/// document shape and reuses this rather than re-implementing dotted-path
/// lookup.
pub(crate) fn str_at<'a>(doc: &'a DocumentMut, path: &[&str]) -> Option<&'a str> {
    let (first, rest) = path.split_first()?;
    let mut item: &Item = doc.get(first)?;
    for key in rest {
        item = item.as_table_like()?.get(key)?;
    }
    item.as_str()
}

/// Set `key = val` in the table at `path`, creating intermediate tables as
/// needed. Leaves the document untouched when the value is already `val`, so
/// unchanged keys keep their comments and a no-op wizard run writes nothing.
fn set_str(
    doc: &mut DocumentMut,
    path: &[&str],
    key: &str,
    val: &str,
    file: &Path,
) -> Result<(), InitCliError> {
    let table = table_at(doc, path, file)?;
    if table.get(key).and_then(Item::as_str) != Some(val) {
        table.insert(key, value(val));
    }
    Ok(())
}

/// Stamp the top-level `schema_version` key with
/// [`config::manifest::CURRENT_SCHEMA_VERSION`]. Leaves the document
/// untouched when the stamp is already current, mirroring [`set_str`] — a
/// re-run of an already-stamped file writes nothing, preserving comments
/// and formatting.
///
/// `pub(crate)`: shared with `tm update` (`src/cli/update.rs`), which bumps
/// the same stamp when catching a repo up, so the two commands cannot drift
/// on what "stamped" means.
pub(crate) fn stamp_schema_version(doc: &mut DocumentMut) {
    let current = config::manifest::CURRENT_SCHEMA_VERSION;
    let root = doc.as_table_mut();
    if root.get("schema_version").and_then(Item::as_integer) == Some(current) {
        return;
    }
    match root.get_mut("schema_version").and_then(Item::as_value_mut) {
        // Replace the value in place: a plain `insert` would also replace
        // the key, dropping any comment the user attached to the old stamp.
        Some(existing) => {
            let decor = existing.decor().clone();
            *existing = toml_edit::Value::from(current);
            *existing.decor_mut() = decor;
        }
        None => {
            root.insert("schema_version", value(current));
        }
    }
}

/// Descend to (creating as needed) the table at `path`. Created intermediate
/// tables stay implicit so `[work.lanes.name]`-style headers render without a
/// bare `[work]` above them; the final table gets an explicit header.
fn table_at<'a>(
    doc: &'a mut DocumentMut,
    path: &[&str],
    file: &Path,
) -> Result<&'a mut Table, InitCliError> {
    let mut table = doc.as_table_mut();
    for (i, key) in path.iter().enumerate() {
        let item = table.entry(key).or_insert_with(|| {
            let mut created = Table::new();
            created.set_implicit(true);
            Item::Table(created)
        });
        table = item.as_table_mut().ok_or_else(|| InitCliError::NotATable {
            key: path[..=i].join("."),
            path: file.to_path_buf(),
        })?;
    }
    table.set_implicit(false);
    Ok(table)
}

/// Create the global config file when missing: `config::load` hard-errors
/// without one, so `tm init` must be reachable before it exists. The Jira
/// path seeds it with the answered fields; the GitHub backend needs no
/// global fields, so a placeholder is enough.
fn ensure_global_exists(
    ctx: &InitContext,
    seed: Option<&GlobalConfigSeed>,
    out: &mut dyn Write,
) -> Result<(), InitCliError> {
    if ctx.paths.global.exists() {
        return Ok(());
    }
    match seed {
        Some(seed) => config::write_global(&ctx.paths.global, seed)?,
        None => {
            if let Some(parent) = ctx.paths.global.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(
                &ctx.paths.global,
                "# tskmstr global config (created by `tm init`)\n",
            )?;
        }
    }
    writeln!(out, "Wrote {}", ctx.paths.global.display())?;
    Ok(())
}

/// Parse the global config for offering its values as defaults; `None` when
/// it is missing or unparseable (`config::load` reports the latter later).
fn read_global_doc(ctx: &InitContext) -> Option<DocumentMut> {
    let text = std::fs::read_to_string(&ctx.paths.global).ok()?;
    text.parse().ok()
}

/// Read a Jira config field the way `config::merge` resolves it within one
/// file: the `[backend.jira]` table wins over the legacy flat key.
fn jira_field<'a>(doc: &'a DocumentMut, key: &str) -> Option<&'a str> {
    str_at(doc, &["backend", "jira", key]).or_else(|| str_at(doc, &[key]))
}

/// Write the repo-local `.tskmstr.toml`. An existing file is shown as it
/// would become and only overwritten on confirmation; returns whether the
/// on-disk file matches `doc` afterwards.
fn write_repo_file(
    yes: bool,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
    path: &Path,
    file_existed: bool,
    original: &str,
    doc: &DocumentMut,
) -> Result<bool, InitCliError> {
    let new_text = doc.to_string();
    if file_existed && new_text == original {
        writeln!(out, "{} is already up to date.", path.display())?;
        return Ok(true);
    }
    if file_existed {
        writeln!(out)?;
        writeln!(out, "{} will become:", path.display())?;
        writeln!(out)?;
        write!(out, "{new_text}")?;
        writeln!(out)?;
        if !ask_confirm(yes, prompter, &format!("Write {}?", path.display()), true)? {
            writeln!(out, "Left {} unchanged.", path.display())?;
            return Ok(false);
        }
    }
    std::fs::write(path, new_text)?;
    writeln!(out, "Wrote {}", path.display())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::claude::ClaudeRunner;
    use crate::agent::opencode::OpencodeRunner;
    use crate::cli::FakePrompter;
    use crate::github::gh_cli::{FakeGhCli, GhError};
    use crate::keychain::InMemoryKeychain;
    use tempfile::{TempDir, tempdir};

    /// A tempdir laid out like a home directory plus a repo checkout, with
    /// `ConfigPaths` pointing at both.
    struct TestEnv {
        _root: TempDir,
        home: PathBuf,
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
            paths,
        }
    }

    fn no_jira_factory(_cfg: &Config, _token: &str) -> Box<dyn TicketProvider> {
        panic!("jira client factory should not be called in this test");
    }

    fn no_hook_installer(_out: &mut dyn Write) -> Result<(), String> {
        panic!("hook installer should not be called in this test");
    }

    fn noop_setup_launcher(
        _build: &dyn Fn(&crate::work::admission::Admitted) -> AgentInvocation,
    ) -> Result<(), String> {
        Ok(())
    }

    fn panicking_setup_launcher(
        _build: &dyn Fn(&crate::work::admission::Admitted) -> AgentInvocation,
    ) -> Result<(), String> {
        panic!("setup launcher should not be called in this test");
    }

    /// An `InitContext` for a GitHub-backed repo with an origin remote
    /// detected; hooks report installed so the hooks step stays quiet.
    fn github_ctx<'a>(
        env: &'a TestEnv,
        gh: &'a FakeGhCli,
        keychain: &'a InMemoryKeychain,
    ) -> InitContext<'a> {
        InitContext {
            paths: &env.paths,
            home: &env.home,
            keychain,
            env_token: None,
            jira_client_factory: &no_jira_factory,
            gh,
            origin_slug: Some("jowi-dev/widget".to_string()),
            origin_default_branch: Some("main".to_string()),
            hooks_installed: true,
            hook_installer: &no_hook_installer,
            runner: &ClaudeRunner,
            setup_launcher: &noop_setup_launcher,
        }
    }

    #[test]
    fn github_flow_with_defaults_writes_config_and_creates_labels() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // No queued answers: every question takes its default.
        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.backend, BackendKind::Github);
        assert_eq!(config.github_repo.as_deref(), Some("jowi-dev/widget"));

        let labels = gh.label_create_calls();
        assert_eq!(labels.len(), 5, "the four tm:status/* labels and tm:epic");
        assert!(labels.iter().all(|(repo, ..)| repo == "jowi-dev/widget"));

        assert!(env.paths.global.exists(), "placeholder global config");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(rendered.contains("tm board"), "board hint in: {rendered}");
    }

    #[test]
    fn github_flow_configures_subagent_and_scaffolds_definition() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);
        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();

        let mut prompter = FakePrompter::new()
            .with_line("github") // backend
            .with_line("jowi-dev/widget") // slug
            .with_line("widget") // lane name
            .with_line(".") // lane repo
            .with_line("main") // base branch
            .with_line(".tskmstr/prompts/widget-lane.md") // prompt_file
            .with_line("") // lane model — leave unset (asked before the subagent)
            .with_line("impl") // subagent name
            .with_line("claude-haiku-4-5") // subagent model
            .with_confirm(true) // create labels
            .with_confirm(true) // configure work lane
            .with_confirm(true) // scaffold lane prompt
            .with_confirm(true) // configure subagent
            .with_confirm(false) // audit
            .with_confirm(false) // review_watch
            .with_confirm(false); // decline agent setup session
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let def = repo_dir.join(".claude/agents/impl.md");
        let contents = std::fs::read_to_string(&def).expect("subagent def written");
        assert!(
            contents.contains("model: claude-haiku-4-5"),
            "declared model in frontmatter: {contents}"
        );
        assert!(
            contents.contains("name: impl"),
            "name frontmatter: {contents}"
        );

        let prompt = std::fs::read_to_string(repo_dir.join(".tskmstr/prompts/widget-lane.md"))
            .expect("lane prompt scaffolded");
        assert!(
            prompt.contains("Delegation") && prompt.contains("`impl`"),
            "delegation section names the agent: {prompt}"
        );

        let cfg = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("config");
        assert!(
            cfg.contains("subagent = \"impl\""),
            "lane records the subagent reference: {cfg}"
        );
    }

    #[test]
    fn github_flow_yes_scaffolds_no_subagent() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);
        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        assert!(
            !repo_dir.join(".claude/agents/impl.md").exists(),
            "--yes declares no model, so no subagent is scaffolded"
        );
        let cfg = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("config");
        assert!(
            !cfg.contains("subagent"),
            "--yes writes no subagent key: {cfg}"
        );
    }

    #[test]
    fn github_flow_reprompts_on_invalid_backend_answer() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new().with_line("gitlab").with_line("github");
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("expected \"jira\" or \"github\""),
            "re-prompt notice in: {rendered}"
        );
        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.backend, BackendKind::Github);
    }

    #[test]
    fn github_flow_yes_accepts_all_defaults_without_prompting() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        assert!(prompter.messages.is_empty(), "no prompts under --yes");
        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.github_repo.as_deref(), Some("jowi-dev/widget"));
        assert_eq!(gh.label_create_calls().len(), 5);
    }

    #[test]
    fn github_flow_yes_without_detected_origin_errors() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.origin_slug = None;

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        // Backend defaults to jira when no origin is detected, so pin github
        // via an existing repo file to hit the slug question.
        std::fs::write(
            env.paths.repo.as_ref().unwrap(),
            "[backend]\nprovider = \"github\"\n",
        )
        .expect("write repo config");
        let err = run_init(&ctx, true, &mut prompter, &mut out)
            .expect_err("--yes with no detectable slug should fail");
        assert!(matches!(err, InitCliError::MissingDefault { .. }));
    }

    #[test]
    fn github_flow_declining_labels_skips_label_creation() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new().with_confirm(false);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        assert!(gh.label_create_calls().is_empty());
        config::load(&env.paths).expect("config still written and loadable");
    }

    #[test]
    fn github_flow_label_failure_warns_but_completes() {
        let env = test_env();
        let gh = FakeGhCli::new().with_label_create_result(Err(GhError::Command {
            command: "gh label create".to_string(),
            exit_code: Some(1),
            stderr: "boom".to_string(),
        }));
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should still succeed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("warning") && rendered.contains("tm backend init-labels"),
            "label warning in: {rendered}"
        );
        config::load(&env.paths).expect("config written despite label failure");
    }

    #[test]
    fn github_flow_wires_status_on_pr_in_review_by_default() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // No queued answers: the status_on_pr question takes its GitHub
        // default of "In Review" (the label init just created).
        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.status_on_pr.as_deref(), Some("In Review"));
    }

    #[test]
    fn github_flow_yes_wires_status_on_pr_in_review() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        assert!(prompter.messages.is_empty(), "no prompts under --yes");
        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.status_on_pr.as_deref(), Some("In Review"));
    }

    /// Parity with `tm check` (GitHub issue #286): every recommended key the
    /// registry has a GitHub default for is one a fresh `tm init --yes`
    /// writes, with that default. A key registered later without teaching
    /// init about it fails here.
    #[test]
    fn github_flow_yes_writes_every_registered_key_with_a_github_default() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut out = Vec::new();
        run_init(&ctx, true, &mut FakePrompter::new(), &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        let doc: DocumentMut = repo_text.parse().expect("written config parses");
        for key in crate::config::manifest::EXPECTED_CONFIG_KEYS {
            let Some(default) = (key.suggested_default)(BackendKind::Github) else {
                continue;
            };
            let written = key
                .path
                .iter()
                .try_fold(doc.as_item(), |item, name| item.get(name))
                .and_then(Item::as_value)
                .map(|value| value.to_string());
            assert_eq!(
                written.as_deref().map(str::trim),
                Some(default.to_string().as_str()),
                "{} missing or different in: {repo_text}",
                key.dotted()
            );
        }
    }

    #[test]
    fn github_flow_yes_writes_all_four_status_keys() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut out = Vec::new();
        run_init(&ctx, true, &mut FakePrompter::new(), &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.status_on_create.as_deref(), Some("To Do"));
        assert_eq!(config.status_on_run_start.as_deref(), Some("In Progress"));
        assert_eq!(config.status_on_pr.as_deref(), Some("In Review"));
        assert_eq!(config.status_on_merge.as_deref(), Some("Done"));
    }

    #[test]
    fn github_flow_yes_writes_work_merge_model_with_the_runner_default() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut out = Vec::new();
        run_init(&ctx, true, &mut FakePrompter::new(), &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        let doc: DocumentMut = repo_text.parse().expect("written config parses");
        assert_eq!(
            str_at(&doc, &["work", "merge", "model"]),
            Some(crate::work::model::builtin_default_model(&ClaudeRunner)),
            "merge model in: {repo_text}"
        );
    }

    #[test]
    fn rerun_never_overwrites_existing_status_or_merge_model_keys() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);
        let original = "schema_version = 2\n\
                        status_on_create = \"Backlog\"\n\
                        status_on_merge = \"Shipped\"\n\n\
                        [backend]\nprovider = \"github\"\n\n\
                        [backend.github]\nrepo = \"jowi-dev/widget\"\n\n\
                        [work.merge]\nmodel = \"sonnet\"\n";
        std::fs::write(env.paths.repo.as_ref().unwrap(), original).expect("seed");

        // Interactive: accept every default, so existing values are offered
        // back and kept.
        let mut out = Vec::new();
        run_init(&ctx, false, &mut FakePrompter::new(), &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.status_on_create.as_deref(), Some("Backlog"));
        assert_eq!(config.status_on_merge.as_deref(), Some("Shipped"));
        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            repo_text.contains("model = \"sonnet\""),
            "merge model kept: {repo_text}"
        );
    }

    #[test]
    fn github_flow_custom_status_on_pr_is_written() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Decline the lane so the prompt_line queue is just backend, slug, and
        // the four status_on_* statuses in order (create, run start, PR,
        // merge).
        let mut prompter = FakePrompter::new()
            .with_line("github")
            .with_line("jowi-dev/widget")
            .with_line("Backlog")
            .with_line("Doing")
            .with_line("Ready for Review")
            .with_line("Shipped")
            .with_confirm(true) // create labels
            .with_confirm(false) // configure a work lane
            .with_confirm(true); // wire the status transitions
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.status_on_create.as_deref(), Some("Backlog"));
        assert_eq!(config.status_on_run_start.as_deref(), Some("Doing"));
        assert_eq!(config.status_on_pr.as_deref(), Some("Ready for Review"));
        assert_eq!(config.status_on_merge.as_deref(), Some("Shipped"));
    }

    #[test]
    fn github_flow_declining_status_on_pr_leaves_it_unset() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new()
            .with_confirm(true) // create labels
            .with_confirm(false) // configure a work lane
            .with_confirm(false); // decline wiring status_on_pr
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.status_on_pr, None);
        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            !repo_text.contains("status_on_pr"),
            "declined key stays unset: {repo_text}"
        );
    }

    #[test]
    fn jira_flow_yes_skips_status_on_pr() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = jira_ctx(&env, &gh, &keychain);
        write_jira_global(&env.paths.global);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            !repo_text.contains("status_on_pr"),
            "no scriptable default for Jira under --yes: {repo_text}"
        );
    }

    #[test]
    fn jira_flow_free_text_status_on_pr_is_written() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::with_token("existing-token");
        let ctx = jira_ctx(&env, &gh, &keychain);
        write_jira_global(&env.paths.global);

        // Decline the lane so the prompt_lines after the Jira fields are the
        // four free-text statuses (create, run start, PR, merge). Jira offers
        // no defaults, and a blank answer leaves its key unset.
        let mut prompter = FakePrompter::new()
            .with_line("jira")
            .with_line("https://example.atlassian.net")
            .with_line("dev@example.com")
            .with_line("PROJ")
            .with_line("")
            .with_line("")
            .with_line("Code Review")
            .with_line("")
            .with_confirm(false) // configure a work lane
            .with_confirm(true); // wire the status transitions
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.status_on_pr.as_deref(), Some("Code Review"));
        assert_eq!(config.status_on_create, None, "blank answer stays unset");
        assert_eq!(config.status_on_run_start, None);
        assert_eq!(config.status_on_merge, None);
    }

    fn ok_jira_factory(_cfg: &Config, _token: &str) -> Box<dyn TicketProvider> {
        Box::new(crate::ticketing::provider::JiraProvider::new(
            crate::jira::fake::FakeJiraClient::new().with_myself(crate::ticketing::types::Myself {
                account_id: "acct-1".to_string(),
                display_name: "Jane Doe".to_string(),
                email_address: None,
            }),
            "https://example.atlassian.net",
        ))
    }

    /// An `InitContext` with no origin remote, so the backend defaults to
    /// Jira.
    fn jira_ctx<'a>(
        env: &'a TestEnv,
        gh: &'a FakeGhCli,
        keychain: &'a InMemoryKeychain,
    ) -> InitContext<'a> {
        InitContext {
            paths: &env.paths,
            home: &env.home,
            keychain,
            env_token: None,
            jira_client_factory: &ok_jira_factory,
            gh,
            origin_slug: None,
            origin_default_branch: None,
            hooks_installed: true,
            hook_installer: &no_hook_installer,
            runner: &ClaudeRunner,
            setup_launcher: &noop_setup_launcher,
        }
    }

    fn write_jira_global(path: &Path) {
        config::write_global(
            path,
            &config::GlobalConfigSeed {
                jira_base_url: "https://example.atlassian.net".to_string(),
                jira_email: "dev@example.com".to_string(),
                default_project_key: "PROJ".to_string(),
            },
        )
        .expect("write global config");
    }

    #[test]
    fn jira_flow_fresh_writes_global_and_hands_off_to_auth_login() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = jira_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new()
            .with_line("jira")
            .with_line("https://example.atlassian.net")
            .with_line("dev@example.com")
            .with_line("proj")
            .with_password("super-secret-token");
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.backend, BackendKind::Jira);
        assert_eq!(config.jira_base_url, "https://example.atlassian.net");
        assert_eq!(config.default_project_key, "PROJ", "project key uppercased");

        assert_eq!(
            keychain.get_token().expect("keychain readable").as_deref(),
            Some("super-secret-token"),
            "login handoff stored the validated token"
        );
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("Authenticated as Jane Doe"),
            "login output in: {rendered}"
        );
    }

    #[test]
    fn jira_flow_existing_global_keeps_defaults_out_of_repo_config() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::with_token("existing-token");
        let ctx = jira_ctx(&env, &gh, &keychain);
        write_jira_global(&env.paths.global);

        // Only the backend question is answered; the three Jira fields take
        // the defaults offered from the existing global config.
        let mut prompter = FakePrompter::new().with_line("jira");
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            !repo_text.contains("jira_base_url"),
            "unchanged values stay in the global config: {repo_text}"
        );
        let config = config::load(&env.paths).expect("config should load");
        assert_eq!(config.default_project_key, "PROJ");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            !rendered.contains("Authenticated"),
            "no login handoff when a token already resolves: {rendered}"
        );
    }

    #[test]
    fn jira_flow_differing_answer_lands_as_repo_local_override() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::with_token("existing-token");
        let ctx = jira_ctx(&env, &gh, &keychain);
        write_jira_global(&env.paths.global);

        // FakePrompter returns queued answers verbatim (no empty-line ->
        // default mapping), so "keeping" a value means answering with it.
        let mut prompter = FakePrompter::new()
            .with_line("jira")
            .with_line("https://example.atlassian.net")
            .with_line("dev@example.com")
            .with_line("other");
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            repo_text.contains("default_project_key = \"OTHER\""),
            "override in repo config: {repo_text}"
        );
        assert!(
            !repo_text.contains("jira_base_url"),
            "unchanged fields stay global: {repo_text}"
        );
        let config = config::load(&env.paths).expect("config should load");
        assert_eq!(config.default_project_key, "OTHER");
        assert_eq!(config.jira_base_url, "https://example.atlassian.net");
    }

    #[test]
    fn jira_flow_yes_with_existing_global_prints_login_hint() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = jira_ctx(&env, &gh, &keychain);
        ctx.jira_client_factory = &no_jira_factory;
        write_jira_global(&env.paths.global);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        assert!(prompter.messages.is_empty(), "no prompts under --yes");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("tm auth login"),
            "login hint in: {rendered}"
        );
    }

    #[test]
    fn jira_flow_yes_without_global_defaults_errors() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = jira_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        let err = run_init(&ctx, true, &mut prompter, &mut out)
            .expect_err("--yes with nothing to default from should fail");
        assert!(matches!(err, InitCliError::MissingDefault { .. }));
    }

    #[test]
    fn lane_step_scaffolds_lane_and_prompt_by_default() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        // The lane name defaults to the repo directory name ("repo" in the
        // test env); base_branch comes from the detected origin/HEAD.
        let lane = config
            .work
            .lanes
            .get("repo")
            .expect("lane scaffolded under the repo dir name");
        assert_eq!(lane.base_branch.as_deref(), Some("main"));
        assert_eq!(
            lane.prompt_file.as_deref(),
            Some(".tskmstr/prompts/repo-lane.md"),
            "tm assets default into the committed .tskmstr/ directory"
        );

        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();
        let prompt_path = repo_dir.join(".tskmstr/prompts/repo-lane.md");
        let template = std::fs::read_to_string(&prompt_path).expect("starter prompt scaffolded");
        assert!(template.contains("work lane"), "template body: {template}");
        assert_thatch_steps(&template);
    }

    /// The five thatch steps GitHub issue #205 adds to the starter lane
    /// prompt: recall, archaeology + plan, branch-scoped notes, PR
    /// description, reflect.
    fn assert_thatch_steps(template: &str) {
        for step in [
            "memory_recall",
            "`thatch-code-archaeology` skill",
            "`thatch-coding-workflow` skill",
            "scoped to this lane's branch",
            "`thatch-pr-description` skill",
            "`thatch-session-reflection` skill",
        ] {
            assert!(template.contains(step), "missing `{step}` in: {template}");
        }
    }

    #[test]
    fn lane_prompt_template_names_the_thatch_steps_in_order() {
        let template = lane_prompt_template("widget");
        assert_thatch_steps(&template);
        let position = |needle: &str| template.find(needle).expect(needle);
        assert!(position("memory_recall") < position("thatch-code-archaeology"));
        assert!(position("thatch-coding-workflow") < position("thatch-pr-description"));
        assert!(position("thatch-pr-description") < position("thatch-session-reflection"));
        assert!(
            !template.contains("self-review"),
            "self-review is interactive and stays out of lanes: {template}"
        );
    }

    #[test]
    fn every_skill_the_lane_template_names_is_one_tm_check_resolves() {
        // `tm check` flags a lane prompt's named skills that aren't
        // installed; a skill phrased any other way would slip past it.
        assert_eq!(
            crate::cli::check::named_skills(&lane_prompt_template("widget")),
            vec![
                "thatch-code-archaeology",
                "thatch-coding-workflow",
                "thatch-pr-description",
                "thatch-session-reflection",
            ]
        );
    }

    #[test]
    fn lane_step_declined_writes_no_work_section() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Confirms pop in order: labels yes, lane no, status transitions no,
        // then each session (create/review_watch/audit) declined — a fresh
        // repo defaults them on, so writing no work section means declining
        // all. Lines: backend, slug, then a blank [work.merge] model, which a
        // fresh repo would otherwise fill with the runner's default.
        let mut prompter = FakePrompter::new()
            .with_line("github")
            .with_line("jowi-dev/widget")
            .with_line("")
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(!repo_text.contains("[work"), "no work section: {repo_text}");
        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();
        assert!(!repo_dir.join(".tskmstr").exists(), "no prompt scaffolded");
    }

    #[test]
    fn lane_step_rerun_with_existing_lane_changes_nothing_by_default() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let original = "schema_version = 2\n\n[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n# keep me\n[work.lanes.mylane]\nrepo = \".\"\nbase_branch = \"develop\"\nprompt_file = \".tskmstr/prompts/custom.md\"\n";
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(repo_config, original).expect("write repo config");
        let repo_dir = repo_config.parent().unwrap();
        std::fs::create_dir_all(repo_dir.join(".tskmstr/prompts")).expect("mkdir");
        std::fs::write(repo_dir.join(".tskmstr/prompts/custom.md"), "# custom\n")
            .expect("write prompt");

        // Accept every default: existing lanes mean the lane question
        // defaults to "no", so a plain re-run must change nothing — the
        // schema_version stamp is already current, too.
        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let after = std::fs::read_to_string(repo_config).expect("read");
        assert_eq!(after, original, "re-run must not rewrite the file");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("already up to date"),
            "no-op notice in: {rendered}"
        );
    }

    #[test]
    fn lane_step_scaffolds_an_existing_lanes_missing_prompt_without_updating_the_lane() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Same as the no-op re-run above, except the configured prompt file
        // was never written — the case a plain re-run used to walk past.
        let original = "schema_version = 2\n\n[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n[work.lanes.mylane]\nrepo = \".\"\nprompt_file = \".tskmstr/prompts/custom.md\"\n";
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(repo_config, original).expect("write repo config");

        // Every confirm takes its default: don't update the lane, but do
        // scaffold the missing prompt.
        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_dir = repo_config.parent().unwrap();
        let template = std::fs::read_to_string(repo_dir.join(".tskmstr/prompts/custom.md"))
            .expect("missing prompt scaffolded");
        assert!(template.contains("mylane work lane"), "body: {template}");
        assert_eq!(
            std::fs::read_to_string(repo_config).expect("read"),
            original,
            "scaffolding a prompt must not rewrite the config"
        );
    }

    #[test]
    fn lane_step_declining_an_existing_lanes_missing_prompt_warns_with_the_fallback_path() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // No `prompt_file` at all: the run-time fallback is
        // `~/.claude/prompts/<lane>.md`, and the warning must name it.
        let original = "[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n[work.lanes.mylane]\nrepo = \".\"\n";
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(repo_config, original).expect("write repo config");

        // Confirms pop in order: labels yes, scaffold the missing prompt no.
        let mut prompter = FakePrompter::new().with_confirm(true).with_confirm(false);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let fallback = env.home.join(".claude/prompts/mylane.md");
        assert!(!fallback.exists(), "declined scaffold writes nothing");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains(&fallback.display().to_string()),
            "warning should name the fallback path, got: {rendered}"
        );
    }

    #[test]
    fn lane_step_updating_existing_lane_offers_current_values_as_defaults() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let original = "schema_version = 2\n\n[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n# keep me\n[work.lanes.mylane]\nrepo = \".\"\nbase_branch = \"develop\"\nprompt_file = \".tskmstr/prompts/custom.md\"\n";
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(repo_config, original).expect("write repo config");
        let repo_dir = repo_config.parent().unwrap();
        std::fs::create_dir_all(repo_dir.join(".tskmstr/prompts")).expect("mkdir");
        std::fs::write(repo_dir.join(".tskmstr/prompts/custom.md"), "# custom\n")
            .expect("write prompt");

        // Update the lane but keep every value: lines pop in question order
        // (backend, slug, lane name, repo, base_branch, prompt_file, model).
        // Feed the current values back verbatim — including a blank model, so
        // the lane's absent `model` stays absent — so keeping them rewrites
        // nothing.
        let mut prompter = FakePrompter::new()
            .with_line("github")
            .with_line("jowi-dev/widget")
            .with_line("mylane")
            .with_line(".")
            .with_line("develop")
            .with_line(".tskmstr/prompts/custom.md")
            .with_line("") // leave model unset — keeps the file byte-identical
            .with_confirm(true) // labels
            .with_confirm(true); // update lane
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let after = std::fs::read_to_string(repo_config).expect("read");
        assert_eq!(
            after, original,
            "keeping the current values must not rewrite the file"
        );
        let config = config::load(&env.paths).expect("config should load");
        assert_eq!(
            config
                .work
                .lanes
                .get("mylane")
                .unwrap()
                .base_branch
                .as_deref(),
            Some("develop")
        );
    }

    #[test]
    fn lane_step_declining_prompt_scaffold_warns_with_expected_path() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Confirms pop in order: labels yes, lane yes, scaffold no.
        let mut prompter = FakePrompter::new()
            .with_confirm(true)
            .with_confirm(true)
            .with_confirm(false);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();
        assert!(!repo_dir.join(".tskmstr/prompts/repo-lane.md").exists());
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("warning") && rendered.contains(".tskmstr/prompts/repo-lane.md"),
            "missing-prompt warning in: {rendered}"
        );
        let config = config::load(&env.paths).expect("config should load");
        assert!(config.work.lanes.contains_key("repo"), "lane still written");
    }

    #[test]
    fn runner_question_default_answer_writes_no_agent_table() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        assert!(
            prompter.messages.iter().any(|m| m.contains("agent runner")),
            "runner question asked: {:?}",
            prompter.messages
        );
        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            !repo_text.contains("[agent]"),
            "the default runner stays implicit: {repo_text}"
        );
    }

    #[test]
    fn runner_question_reprompts_on_unrecognized_runner() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Lines pop in question order: backend, slug, lane name/repo/branch/
        // prompt file/model, the four status_on_* statuses (defaulted on for
        // a fresh GitHub repo), the [work.merge] model, the three session
        // dirs (create/review_watch/audit, defaulted on for a fresh repo),
        // then the runner question twice (invalid, then valid).
        let mut prompter = FakePrompter::new()
            .with_line("github")
            .with_line("jowi-dev/widget")
            .with_line("repo")
            .with_line(".")
            .with_line("main")
            .with_line(".tskmstr/prompts/repo-lane.md")
            .with_line("fable") // lane model
            .with_line("To Do") // status_on_create
            .with_line("In Progress") // status_on_run_start
            .with_line("In Review") // status_on_pr
            .with_line("Done") // status_on_merge
            .with_line("fable") // [work.merge] model
            .with_line(".")
            .with_line(".")
            .with_line(".")
            .with_line("gpt-agent")
            .with_line("claude");
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("expected one of: claude"),
            "re-prompt notice in: {rendered}"
        );
        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.agent, crate::config::AgentKind::Claude);
    }

    #[test]
    fn runner_question_rewrites_an_existing_agent_key() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // An [agent] table already naming an unrecognized runner: the answer
        // must land in the file, fixing it.
        let original = "[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n[agent]\nrunner = \"gpt\"\n";
        std::fs::write(env.paths.repo.as_ref().unwrap(), original).expect("write repo config");

        let mut prompter = FakePrompter::new()
            .with_line("github")
            .with_line("jowi-dev/widget")
            .with_line("repo")
            .with_line(".")
            .with_line("main")
            .with_line(".tskmstr/prompts/repo-lane.md")
            .with_line("fable") // lane model
            // A re-run with no status keys set defaults the transitions
            // confirmation to no, so no status lines are asked for. The
            // absent [work.merge] model is offered blank on a re-run.
            .with_line("") // [work.merge] model
            .with_line("claude");
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            repo_text.contains("default = \"claude\""),
            "answer written as [agent] default: {repo_text}"
        );
        assert!(
            !repo_text.contains("runner ="),
            "legacy runner key replaced: {repo_text}"
        );
    }

    #[test]
    fn runner_question_leaves_a_declared_available_list_alone() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let original = "[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n[agent]\ndefault = \"claude\"\navailable = [\"claude\", \"opencode\"]\n";
        std::fs::write(env.paths.repo.as_ref().unwrap(), original).expect("write repo config");

        let mut out = Vec::new();
        run_init(&ctx, true, &mut FakePrompter::new(), &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.agent, crate::config::AgentKind::Claude);
        assert_eq!(
            config.agent_fallbacks,
            vec![crate::config::AgentKind::Opencode]
        );
    }

    #[test]
    fn runner_question_yes_with_invalid_existing_runner_errors() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let original = "[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n[agent]\nrunner = \"gpt\"\n";
        std::fs::write(env.paths.repo.as_ref().unwrap(), original).expect("write repo config");

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        let err = run_init(&ctx, true, &mut prompter, &mut out)
            .expect_err("--yes cannot silently keep an unrecognized runner");
        assert!(matches!(
            err,
            InitCliError::Config(ConfigError::InvalidRunner { .. })
        ));
    }

    #[test]
    fn audit_step_configures_dir_and_warns_about_missing_skill() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Confirms pop in order: labels yes, lane no, status transitions no, create
        // no, review no, audit yes, audit thatch-scaffold no. Declining the
        // thatch scaffold makes audit fall back to its string `/ticket-audit`
        // prompt, whose missing skill is what this test asserts a warning about.
        let mut prompter = FakePrompter::new()
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(true)
            .with_confirm(false);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(repo_text.contains("[work.audit]"), "audit in: {repo_text}");
        let config = config::load(&env.paths).expect("config should load");
        assert!(config.work.audit.dir.is_some(), "audit dir parsed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("warning")
                && rendered.contains("ticket-audit")
                && rendered.contains(".claude/skills/ticket-audit"),
            "user-supplied skill warning with expected path in: {rendered}"
        );
    }

    #[test]
    fn audit_step_present_skill_produces_no_warning() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);
        std::fs::create_dir_all(env.home.join(".claude/skills/ticket-audit"))
            .expect("create skill dir");

        let mut prompter = FakePrompter::new()
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(true);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            !rendered.contains("ticket-audit skill"),
            "no warning when the skill exists: {rendered}"
        );
    }

    #[test]
    fn review_watch_step_configures_dir_and_warns_about_bugbot_skill() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Confirms: labels yes, lane no, status transitions no, create no,
        // review-watch yes, review-watch thatch-scaffold no, audit no.
        // Declining the scaffold makes review-watch fall back to its
        // `/bugbot-triage` prompt, whose missing skill this test asserts on.
        let mut prompter = FakePrompter::new()
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(false);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            repo_text.contains("[work.review_watch]"),
            "review_watch in: {repo_text}"
        );
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("bugbot-triage"),
            "bugbot skill warning in: {rendered}"
        );
    }

    #[test]
    fn hooks_offer_runs_installer_on_confirm() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.hooks_installed = false;
        let installer = |out: &mut dyn Write| -> Result<(), String> {
            writeln!(out, "installer ran").map_err(|err| err.to_string())
        };
        ctx.hook_installer = &installer;

        // Confirms: labels yes, lane no, status transitions no, create no,
        // review-watch no, audit no, hooks yes.
        let mut prompter = FakePrompter::new()
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(true);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(rendered.contains("installer ran"), "in: {rendered}");
    }

    #[test]
    fn hooks_offer_declined_prints_install_hint() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.hooks_installed = false;

        // All confirm defaults: the hooks question defaults to "no".
        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("tm work hooks install --user"),
            "hint in: {rendered}"
        );
    }

    #[test]
    fn hooks_installer_failure_warns_but_completes() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.hooks_installed = false;
        let installer = |_out: &mut dyn Write| -> Result<(), String> { Err("boom".to_string()) };
        ctx.hook_installer = &installer;

        // labels yes, lane no, status transitions no, create no, review-watch no,
        // audit no, hooks yes.
        let mut prompter = FakePrompter::new()
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(true);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should still succeed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("warning") && rendered.contains("boom"),
            "install failure warning in: {rendered}"
        );
    }

    #[test]
    fn rerun_declining_the_write_leaves_the_file_untouched() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let original =
            "[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n";
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(repo_config, original).expect("write repo config");

        // Change the slug, then decline the write. This is a re-run of an
        // existing file, so the status transitions and each absent session section are
        // offered (enable default off on a re-run) and declined. Confirms pop
        // in order: labels yes, lane no, status transitions no, create no,
        // review-watch no, audit no, write no.
        let mut prompter = FakePrompter::new()
            .with_line("github")
            .with_line("someone-else/other")
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let after = std::fs::read_to_string(repo_config).expect("read");
        assert_eq!(after, original, "declined write must change nothing");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("will become:") && rendered.contains("someone-else/other"),
            "preview shown before asking in: {rendered}"
        );
        assert!(
            rendered.contains("unchanged"),
            "decline notice in: {rendered}"
        );
    }

    #[test]
    fn rerun_yes_writes_additions_without_prompting() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Backend configured, but no lane yet: --yes scaffolds the lane and
        // overwrites without asking.
        let original = "# my notes\n[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n";
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(repo_config, original).expect("write repo config");

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        assert!(prompter.messages.is_empty(), "no prompts under --yes");
        let after = std::fs::read_to_string(repo_config).expect("read");
        assert!(
            after.contains("[work.lanes.repo]"),
            "lane added under --yes: {after}"
        );
        assert!(
            after.contains("# my notes"),
            "existing comments preserved: {after}"
        );
    }

    #[test]
    fn fresh_run_stamps_the_current_schema_version() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        let repo_config = env.paths.repo.as_ref().unwrap();
        let contents = std::fs::read_to_string(repo_config).expect("read");
        assert!(
            contents.contains("schema_version = 2"),
            "stamp written in: {contents}"
        );

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.github_repo.as_deref(), Some("jowi-dev/widget"));
    }

    #[test]
    fn schema_version_stamp_renders_before_subtables_and_reparses() {
        // `set_i64`'s empty-path write inserts a top-level scalar into a doc
        // that already has [backend]/[work.*] tables from earlier steps in
        // the same run; toml_edit must still render it as a root key-value,
        // ahead of any table header, or the file wouldn't parse back at all.
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        let repo_config = env.paths.repo.as_ref().unwrap();
        let contents = std::fs::read_to_string(repo_config).expect("read");
        assert!(
            contents.contains("[work.lanes."),
            "sanity: doc has a subtable by the time the stamp is set: {contents}"
        );
        let schema_line = contents
            .lines()
            .position(|l| l == "schema_version = 2")
            .expect("schema_version present");
        let backend_line = contents
            .lines()
            .position(|l| l == "[backend]")
            .expect("[backend] present");
        assert!(
            schema_line < backend_line,
            "schema_version must render before [backend]: {contents}"
        );

        let parsed: toml_edit::DocumentMut = contents.parse().expect("written file must reparse");
        assert_eq!(
            parsed["schema_version"].as_integer(),
            Some(2),
            "schema_version reads back as 2: {contents}"
        );
    }

    #[test]
    fn rerun_adds_only_the_missing_stamp_to_an_unstamped_config() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Fully onboarded already, just predates schema_version stamping.
        let original = "# keep me\n[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n";
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(repo_config, original).expect("write repo config");

        // Confirms pop in order: labels yes (its default), lane no (decline
        // the default-true lane scaffold so the only diff is the stamp).
        // Every other question, including write_repo_file's preview/confirm,
        // takes its default.
        let mut prompter = FakePrompter::new().with_confirm(true).with_confirm(false);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let after = std::fs::read_to_string(repo_config).expect("read");
        assert_eq!(
            after,
            format!("schema_version = 2\n{original}"),
            "only the stamp is added: {after}"
        );
        assert!(after.contains("# keep me"), "comment survives: {after}");
    }

    #[test]
    fn parse_origin_head_strips_the_remote_prefix() {
        assert_eq!(parse_origin_head("origin/main"), Some("main"));
        assert_eq!(
            parse_origin_head("origin/feature/nested"),
            Some("feature/nested")
        );
        assert_eq!(parse_origin_head("origin/"), None);
        assert_eq!(parse_origin_head("main"), None);
    }

    #[test]
    fn github_flow_answered_slug_overrides_detected_default() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new()
            .with_line("github")
            .with_line("someone-else/other");
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let config = config::load(&env.paths).expect("written config should load");
        assert_eq!(config.github_repo.as_deref(), Some("someone-else/other"));
    }

    #[test]
    fn setup_offer_accepted_launches_an_interactive_session_naming_the_scaffolded_prompt() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);

        let recorded: std::cell::RefCell<Vec<AgentInvocation>> =
            std::cell::RefCell::new(Vec::new());
        let repo_dir = env
            .paths
            .repo
            .as_ref()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let launcher = |build: &dyn Fn(&crate::work::admission::Admitted) -> AgentInvocation| -> Result<(), String> {
            let invocation = &build(&crate::work::admission::Admitted::for_test());
            let scaffolded = repo_dir.join(".tskmstr/prompts/repo-lane.md");
            assert!(
                scaffolded.exists(),
                "the scaffolded prompt must already be on disk when the setup session launches"
            );
            recorded.borrow_mut().push(invocation.clone());
            Ok(())
        };
        ctx.setup_launcher = &launcher;

        // All defaults: labels yes, lane yes, scaffold yes, audit no,
        // review-watch no, hooks no, setup yes (default).
        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let invocations = recorded.borrow();
        assert_eq!(invocations.len(), 1, "exactly one invocation recorded");
        let invocation = &invocations[0];
        assert!(
            invocation.args[0].contains(
                &repo_dir
                    .join(".tskmstr/prompts/repo-lane.md")
                    .display()
                    .to_string()
            ),
            "prompt should name the scaffolded path: {}",
            invocation.args[0]
        );
        assert!(
            invocation.args[0].contains("tm ready"),
            "prompt should mention `tm ready`: {}",
            invocation.args[0]
        );
        assert!(
            !invocation.args.iter().any(|a| a == "-p"),
            "interactive invocation must not carry -p: {:?}",
            invocation.args
        );
        assert!(
            !invocation.args.iter().any(|a| a == "--max-turns"),
            "interactive invocation must not carry --max-turns: {:?}",
            invocation.args
        );
        assert!(
            invocation.env_set.is_empty(),
            "untracked session carries no run id: {:?}",
            invocation.env_set
        );
    }

    #[test]
    fn setup_offer_declined_keeps_the_static_skeleton() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.setup_launcher = &panicking_setup_launcher;

        // Confirms pop in order: labels true, lane true, lane scaffold-prompt
        // true, subagent false, status_on_pr false, create false, review-watch
        // false, audit false, setup false. Only the lane is scaffolded, so the
        // setup offer still fires — and is declined here.
        let mut prompter = FakePrompter::new()
            .with_confirm(true)
            .with_confirm(true)
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();
        let template = std::fs::read_to_string(repo_dir.join(".tskmstr/prompts/repo-lane.md"))
            .expect("skeleton scaffolded");
        assert!(
            template.contains("List the checks"),
            "static skeleton unchanged: {template}"
        );
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("Keeping the static starter assets"),
            "decline notice in: {rendered}"
        );
    }

    #[test]
    fn setup_offer_is_skipped_under_yes() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.setup_launcher = &panicking_setup_launcher;

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        assert!(prompter.messages.is_empty(), "no prompts under --yes");
        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();
        assert!(
            repo_dir.join(".tskmstr/prompts/repo-lane.md").exists(),
            "static skeleton still scaffolded under --yes"
        );
    }

    #[test]
    fn setup_offer_not_made_when_nothing_was_scaffolded() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.setup_launcher = &panicking_setup_launcher;

        // An already-configured lane whose prompt file already exists: the
        // lane question defaults to "no update", and there is nothing to
        // scaffold.
        let original = "[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n[work.lanes.mylane]\nrepo = \".\"\nbase_branch = \"develop\"\nprompt_file = \".tskmstr/prompts/custom.md\"\n";
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(repo_config, original).expect("write repo config");
        let repo_dir = repo_config.parent().unwrap();
        std::fs::create_dir_all(repo_dir.join(".tskmstr/prompts")).expect("mkdir");
        std::fs::write(repo_dir.join(".tskmstr/prompts/custom.md"), "# custom\n")
            .expect("write prompt");

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        assert!(
            !prompter.messages.iter().any(|m| m.contains("session now")),
            "no setup offer when nothing was scaffolded: {:?}",
            prompter.messages
        );
    }

    #[test]
    fn setup_prompt_lists_missing_session_skills() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);

        let recorded: std::cell::RefCell<Vec<AgentInvocation>> =
            std::cell::RefCell::new(Vec::new());
        let launcher = |build: &dyn Fn(&crate::work::admission::Admitted) -> AgentInvocation| -> Result<(), String> {
            let invocation = &build(&crate::work::admission::Admitted::for_test());
            recorded.borrow_mut().push(invocation.clone());
            Ok(())
        };
        ctx.setup_launcher = &launcher;

        // Confirms: labels true, lane true (scaffold default true), subagent
        // false, status_on_pr false, create false, review-watch false, audit
        // true, audit thatch-scaffold false, setup true. Declining audit's
        // thatch scaffold makes it fall back to its `/ticket-audit` string
        // prompt, whose missing skill is what the setup prompt must list.
        let mut prompter = FakePrompter::new()
            .with_confirm(true)
            .with_confirm(true)
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(false)
            .with_confirm(true)
            .with_confirm(false)
            .with_confirm(true);
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let invocations = recorded.borrow();
        assert_eq!(invocations.len(), 1);
        let prompt = &invocations[0].args[0];
        assert!(prompt.contains("/ticket-audit"), "in: {prompt}");
        assert!(
            prompt.contains(".claude/skills/ticket-audit"),
            "in: {prompt}"
        );
        assert!(prompt.contains("/ticket-audit {key}"), "in: {prompt}");
    }

    #[test]
    fn setup_launch_failure_warns_but_init_completes() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        let launcher =
            |_build: &dyn Fn(&crate::work::admission::Admitted) -> AgentInvocation| -> Result<(), String> { Err("boom".to_string()) };
        ctx.setup_launcher = &launcher;

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should still succeed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("warning") && rendered.contains("boom"),
            "launch-failure warning in: {rendered}"
        );
    }

    // --- GH-47: thatch session prompt scaffolding ---

    #[test]
    fn fresh_yes_init_scaffolds_all_three_thatch_prompts_and_wires_prompt_file() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();

        // All three files must exist on disk.
        for name in ["create", "review", "audit"] {
            let path = repo_dir.join(format!(".tskmstr/prompts/{name}.md"));
            assert!(
                path.exists(),
                ".tskmstr/prompts/{name}.md must be scaffolded, out: {}",
                String::from_utf8_lossy(&out)
            );
        }

        // Config must wire prompt_file for all three sections.
        let config = config::load(&env.paths).expect("written config should load");
        assert!(
            config.work.create.prompt_file.is_some(),
            "[work.create].prompt_file must be set"
        );
        assert!(
            config.work.audit.prompt_file.is_some(),
            "[work.audit].prompt_file must be set"
        );
        assert!(
            config.work.review_watch.prompt_file.is_some(),
            "[work.review_watch].prompt_file must be set"
        );

        // Verify the prompt_file values reference the correct relative paths.
        assert!(
            config
                .work
                .create
                .prompt_file
                .as_deref()
                .unwrap()
                .contains("create"),
            "create prompt_file should reference create.md"
        );
        assert!(
            config
                .work
                .review_watch
                .prompt_file
                .as_deref()
                .unwrap()
                .contains("review"),
            "review_watch prompt_file should reference review.md"
        );
        assert!(
            config
                .work
                .audit
                .prompt_file
                .as_deref()
                .unwrap()
                .contains("audit"),
            "audit prompt_file should reference audit.md"
        );
    }

    #[test]
    fn fresh_yes_init_scaffolds_the_auto_review_prompt_alongside_review() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();
        let path = repo_dir.join(".tskmstr/prompts/auto-review.md");
        let body = std::fs::read_to_string(&path).expect("auto-review.md is scaffolded");
        for placeholder in ["{key}", "{round}", "{skill}", "{prior}"] {
            assert!(body.contains(placeholder), "{placeholder} missing: {body}");
        }
        assert!(body.contains("thatch memory"), "{body}");
        // The appended completion section owns the findings file and how
        // to write it; the window is the user's to steer.
        assert!(!body.contains("{findings_file}"), "{body}");
        assert!(!body.contains("unattended"), "{body}");

        let config = config::load(&env.paths).expect("written config should load");
        assert!(
            config
                .work
                .auto_review
                .prompt_file
                .as_deref()
                .is_some_and(|p| p.ends_with("auto-review.md")),
            "[work.auto_review].prompt_file must be wired"
        );
        assert!(!config.work.auto_review.auto, "chaining stays opt-in");
    }

    #[test]
    fn scaffolded_thatch_files_contain_expected_content() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        let repo_dir = env.paths.repo.as_ref().unwrap().parent().unwrap();

        // create.md: thatch memory recall + write-back + thatch-ticket-description skill
        let create = std::fs::read_to_string(repo_dir.join(".tskmstr/prompts/create.md"))
            .expect("create.md scaffolded");
        assert!(
            create.contains("thatch memory"),
            "create.md must mention thatch memory: {create}"
        );
        assert!(
            create.contains("thatch-ticket-description"),
            "create.md must name the skill: {create}"
        );
        assert!(
            create.contains("## Repo-specific context"),
            "create.md must have the context marker: {create}"
        );
        assert!(
            create.contains("--audited") && create.contains("confirms"),
            "create.md must gate --audited on human confirmation: {create}"
        );

        // audit.md: thatch memory recall + write-back + thatch-ticket-description skill
        let audit = std::fs::read_to_string(repo_dir.join(".tskmstr/prompts/audit.md"))
            .expect("audit.md scaffolded");
        assert!(
            audit.contains("thatch memory"),
            "audit.md must mention thatch memory: {audit}"
        );
        assert!(
            audit.contains("thatch-ticket-description"),
            "audit.md must name the skill: {audit}"
        );
        assert!(
            audit.contains("## Repo-specific context"),
            "audit.md must have the context marker: {audit}"
        );
        // GitHub issue #206: refine runs on the ticket's approach, and its
        // revisions reach the ticket body before the verdict is recorded.
        let refine = audit
            .find("/thatch:refine")
            .unwrap_or_else(|| panic!("audit.md must run /thatch:refine: {audit}"));
        assert!(
            audit.contains("PROPOSED APPROACH"),
            "audit.md must aim refine at the ticket's approach: {audit}"
        );
        let write_back = audit
            .find("write refine's revisions back")
            .unwrap_or_else(|| panic!("audit.md must write refine's revisions back: {audit}"));
        let verdict = audit
            .find("tm ticket audit {key} --record")
            .unwrap_or_else(|| panic!("audit.md must record the verdict: {audit}"));
        assert!(
            refine < write_back && write_back < verdict,
            "refine, then write-back, then verdict: {audit}"
        );

        // review.md: thatch memory recall + write-back + thatch-review-* skills
        let review = std::fs::read_to_string(repo_dir.join(".tskmstr/prompts/review.md"))
            .expect("review.md scaffolded");
        assert!(
            review.contains("thatch memory"),
            "review.md must mention thatch memory: {review}"
        );
        assert!(
            review.contains("thatch-review-"),
            "review.md must name a thatch-review-* skill: {review}"
        );
        assert!(
            review.contains("## Repo-specific context"),
            "review.md must have the context marker: {review}"
        );
    }

    #[test]
    fn existing_audit_prompt_is_left_alone_no_prompt_file_written() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Pre-write a config with [work.audit].prompt already set.
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(
            repo_config,
            "[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n[work.lanes.repo]\nrepo = \".\"\nbase_branch = \"main\"\nprompt_file = \".tskmstr/prompts/repo-lane.md\"\n\n[work.audit]\ndir = \".\"\nprompt = \"/custom-audit\"\n",
        )
        .expect("write repo config");
        let repo_dir = repo_config.parent().unwrap();
        // Also write the lane prompt so the config is loadable.
        std::fs::create_dir_all(repo_dir.join(".tskmstr/prompts")).expect("mkdir");
        std::fs::write(repo_dir.join(".tskmstr/prompts/repo-lane.md"), "# lane\n")
            .expect("write lane prompt");

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        // [work.audit] must NOT have prompt_file added (no double-set).
        let config = config::load(&env.paths).expect("config should load");
        assert!(
            config.work.audit.prompt_file.is_none(),
            "[work.audit].prompt_file must not be set when prompt is already configured"
        );

        // The thatch audit prompt file must NOT be written.
        let thatch_audit = repo_dir.join(".tskmstr/prompts/audit.md");
        assert!(
            !thatch_audit.exists(),
            ".tskmstr/prompts/audit.md must not be scaffolded when prompt is already set"
        );
    }

    #[test]
    fn existing_review_watch_prompt_file_is_preserved_unchanged() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain);

        // Pre-write a config with [work.review_watch].prompt_file already set.
        let repo_config = env.paths.repo.as_ref().unwrap();
        std::fs::write(
            repo_config,
            "[backend]\nprovider = \"github\"\n\n[backend.github]\nrepo = \"jowi-dev/widget\"\n\n[work.lanes.repo]\nrepo = \".\"\nbase_branch = \"main\"\nprompt_file = \".tskmstr/prompts/repo-lane.md\"\n\n[work.review_watch]\ndir = \".\"\nprompt_file = \"custom-review.md\"\n",
        )
        .expect("write repo config");
        let repo_dir = repo_config.parent().unwrap();
        std::fs::create_dir_all(repo_dir.join(".tskmstr/prompts")).expect("mkdir");
        std::fs::write(repo_dir.join(".tskmstr/prompts/repo-lane.md"), "# lane\n")
            .expect("write lane prompt");
        // Write the custom review prompt file so config::load succeeds.
        std::fs::write(repo_dir.join("custom-review.md"), "# custom review\n")
            .expect("write custom review");

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        // The existing prompt_file value must be preserved.
        let config = config::load(&env.paths).expect("config should load");
        assert_eq!(
            config
                .work
                .review_watch
                .prompt_file
                .as_deref()
                .unwrap_or("")
                .to_string(),
            repo_dir
                .join("custom-review.md")
                .to_string_lossy()
                .to_string(),
            "[work.review_watch].prompt_file must not be overwritten"
        );

        // The thatch review prompt file must NOT be written.
        let thatch_review = repo_dir.join(".tskmstr/prompts/review.md");
        assert!(
            !thatch_review.exists(),
            ".tskmstr/prompts/review.md must not be scaffolded when prompt_file is already set"
        );
    }

    // --- lane model question (GitHub issue #51) ---

    #[test]
    fn setup_session_passes_the_work_default_model() {
        let env = test_env();
        std::fs::create_dir_all(env.paths.global.parent().unwrap()).unwrap();
        std::fs::write(&env.paths.global, "[work]\ndefault_model = \"sonnet\"\n").unwrap();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        let recorded: std::cell::RefCell<Vec<AgentInvocation>> =
            std::cell::RefCell::new(Vec::new());
        let launcher = |build: &dyn Fn(&crate::work::admission::Admitted) -> AgentInvocation| -> Result<(), String> {
            let invocation = &build(&crate::work::admission::Admitted::for_test());
            recorded.borrow_mut().push(invocation.clone());
            Ok(())
        };
        ctx.setup_launcher = &launcher;

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let invocations = recorded.borrow();
        let args = &invocations[0].args;
        let at = args
            .iter()
            .position(|a| a == "--model")
            .expect("--model passed");
        assert_eq!(args[at + 1], "sonnet", "{args:?}");
    }

    #[test]
    fn setup_session_without_config_models_passes_the_builtin_default() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        let recorded: std::cell::RefCell<Vec<AgentInvocation>> =
            std::cell::RefCell::new(Vec::new());
        let launcher = |build: &dyn Fn(&crate::work::admission::Admitted) -> AgentInvocation| -> Result<(), String> {
            let invocation = &build(&crate::work::admission::Admitted::for_test());
            recorded.borrow_mut().push(invocation.clone());
            Ok(())
        };
        ctx.setup_launcher = &launcher;

        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let invocations = recorded.borrow();
        let args = &invocations[0].args;
        let at = args
            .iter()
            .position(|a| a == "--model")
            .expect("--model passed");
        assert_eq!(args[at + 1], "opus", "{args:?}");
    }

    #[test]
    fn lane_model_question_writes_the_claude_default_under_yes() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let ctx = github_ctx(&env, &gh, &keychain); // ClaudeRunner
        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            repo_text.contains("model = \"opus\""),
            "claude --yes writes the built-in default: {repo_text}"
        );
    }

    #[test]
    fn lane_model_question_opencode_yes_writes_the_builtin_default() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.runner = &OpencodeRunner;
        let mut prompter = FakePrompter::new();
        let mut out = Vec::new();
        run_init(&ctx, true, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            repo_text.contains("model = \"venice/z-ai-glm-5-3-flash\""),
            "opencode --yes writes the built-in default: {repo_text}"
        );
    }

    #[test]
    fn lane_model_question_opencode_writes_the_entered_glm_model() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.runner = &OpencodeRunner;
        // Interactive line order: backend, slug, lane name, repo, base,
        // prompt_file, model. Confirms take their defaults.
        let mut prompter = FakePrompter::new()
            .with_line("github")
            .with_line("jowi-dev/widget")
            .with_line("repo")
            .with_line(".")
            .with_line("main")
            .with_line(".tskmstr/prompts/repo-lane.md")
            .with_line("venice/z-ai-glm-5-3");
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            repo_text.contains("model = \"venice/z-ai-glm-5-3\""),
            "the entered glm model is written so a run resolves it: {repo_text}"
        );
    }

    #[test]
    fn lane_model_question_reprompts_on_a_mis_spelled_model() {
        let env = test_env();
        let gh = FakeGhCli::new();
        let keychain = InMemoryKeychain::empty();
        let mut ctx = github_ctx(&env, &gh, &keychain);
        ctx.runner = &OpencodeRunner;
        // A bare name is not opencode's provider/model spelling; the wizard
        // re-prompts, then accepts the corrected answer.
        let mut prompter = FakePrompter::new()
            .with_line("github")
            .with_line("jowi-dev/widget")
            .with_line("repo")
            .with_line(".")
            .with_line("main")
            .with_line(".tskmstr/prompts/repo-lane.md")
            .with_line("fable")
            .with_line("venice/z-ai-glm-5-3");
        let mut out = Vec::new();
        run_init(&ctx, false, &mut prompter, &mut out).expect("init should succeed");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains("provider/model"),
            "mis-spelled model re-prompt in: {rendered}"
        );
        let repo_text = std::fs::read_to_string(env.paths.repo.as_ref().unwrap()).expect("read");
        assert!(
            repo_text.contains("model = \"venice/z-ai-glm-5-3\""),
            "corrected model written: {repo_text}"
        );
    }
}
