//! `tm`: thin binary entry point. Parses arguments, wires up real
//! dependencies (config files, the macOS keychain, `gh`/`git`, and the Jira
//! HTTP API), and dispatches to `tskmstr::cli`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;

use tskmstr::agent::AgentRunner;
use tskmstr::cli::work::Dispatch;
use tskmstr::cli::{
    AuthCmd, BackendCmd, Cli, Command, PrCmd, RealPrompter, ReviewCmd, RunsCmd, TicketCmd,
    UsageCmd, WorkCmd,
};
use tskmstr::config::{self, AgentKind, BackendKind, Config, ConfigPaths};
use tskmstr::github::gh_cli::{GhCli, ShellGhCli};
use tskmstr::jira::client::{HttpJiraClient, JiraClientContext};
use tskmstr::keychain::{KeychainStore, MacosKeychain, resolve_token};
use tskmstr::ticketing::github_provider::GithubProvider;
use tskmstr::ticketing::provider::{JiraProvider, TicketProvider};
use tskmstr::ticketing::{CreateTicketContext, TicketingContext};
use tskmstr::tui::event::{NetDeps, NetDepsBuilder, TuiDeps, run};
use tskmstr::work::git::ShellGitOps;
use tskmstr::work::tmux::ShellTmuxOps;

fn main() -> ExitCode {
    // The build-slot `cargo` shim (GitHub issue #65) re-execs `tm
    // __cargo-wrap <args>`. Handled before clap so cargo's own flags reach
    // cargo, and before any config load so a wrapped cargo costs nothing.
    if let Some(args) = tskmstr::work::build_slots::wrapper_args(std::env::args_os()) {
        return tskmstr::work::build_slots::run_wrapper(args);
    }

    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Board);

    // `tm pr watch` is special-cased ahead of `dispatch`/`Command`'s usual
    // `Result<(), _>` plumbing because it alone needs a three-way exit code
    // (0 handled/detached, 1 failed, 2 gave up) rather than the uniform
    // 0/1 every other command produces — see
    // `docs/plans/bugbot-watch.md`'s "CLI surface".
    if let Command::Pr {
        cmd: PrCmd::Watch { key, foreground },
    } = command
    {
        return run_pr_watch(key, foreground);
    }

    // `tm ready <KEY>` is special-cased the same way, ahead of `dispatch`'s
    // uniform `Result<(), _>` plumbing, because it now needs a three-way
    // exit code (0 ready, 3 stackable, 4 not audited, 1 blocked/error) rather than the
    // uniform 0/1 every other command produces — see
    // `READY_EXIT_STACKABLE`'s doc comment. `tm ready` with no
    // key (the list form) never errors and stays on the uniform 0/1 path
    // via `dispatch`/`run_ready`.
    if let Command::Ready { key: Some(key), .. } = command {
        return run_ready_check(key);
    }

    // `tm merge <KEY>` is special-cased the same way: it needs a three-way
    // exit code (0 merged, 2 a conflict-resolution session never resolved,
    // 1 any other error) rather than dispatch's uniform 0/1 — see
    // `MERGE_EXIT_CONFLICTS`'s doc comment.
    if let Command::Merge {
        keys,
        allow_red_base,
        auto_merge_run,
        queue,
        unqueue,
        with_parents,
        no_parents,
    } = command
    {
        if queue || unqueue {
            return run_merge_queue_cmd(&keys, unqueue);
        }
        let parents = if with_parents {
            tskmstr::work::merge::ParentChoice::With
        } else if no_parents || auto_merge_run.is_some() {
            tskmstr::work::merge::ParentChoice::Without
        } else {
            tskmstr::work::merge::ParentChoice::Ask
        };
        return run_merge_cmd(keys, allow_red_base, auto_merge_run, parents);
    }

    // `tm review fix <KEY>` is special-cased the same way: it needs a
    // three-way exit code (0 dispatched, 1 error or a failed `--fg` run, 3
    // no comments captured) rather than dispatch's uniform 0/1 — see
    // `REVIEW_FIX_EXIT_NO_COMMENTS`'s doc comment. `tm review auto` goes
    // through `dispatch` as usual.
    if let Command::Review {
        cmd: ReviewCmd::Fix { key, headless, fg },
    } = command
    {
        return run_review_fix(key, Dispatch::from_flags(headless, fg));
    }

    // `tm check` is special-cased the same way: it needs a three-way exit
    // code (0 up to date, 1 drift found, 2 error) rather than dispatch's
    // uniform 0/1, so a script can branch on "clean" vs. "drifted" vs.
    // "something went wrong" without parsing stdout.
    if let Command::Check { quiet } = command {
        return run_check_cmd(quiet);
    }

    // `tm update` mirrors `tm check`'s special-casing and exit codes: 0 when
    // the repo is up to date after its additive fixes, 1 when drift it
    // cannot fix remains, 2 on error.
    if let Command::Update { yes } = command {
        return run_update_cmd(yes);
    }

    // `tm usage statusline` is special-cased too: its exit code is the
    // passthrough command's, and nothing tm does may fail the statusline,
    // so it never goes through dispatch's error printing.
    if let Command::Usage {
        cmd: Some(UsageCmd::Statusline { command }),
    } = command
    {
        return run_usage_statusline(&command);
    }

    match dispatch(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

/// `tm pr watch <KEY> [--foreground]`: build real dependencies and run
/// [`tskmstr::cli::pr::watch`], mapping its [`tskmstr::cli::pr::WatchOutcome`]
/// to an exit code (`0` detached/handled, `1` failed, `2` gave up).
fn run_pr_watch(key: String, foreground: bool) -> ExitCode {
    let paths = default_config_paths();
    let env_token = std::env::var("JIRA_API_TOKEN").ok();
    let keychain = MacosKeychain::new();

    let (config, jira, gh) = match build_ticketing_deps(&paths, &keychain, env_token) {
        Ok(deps) => deps,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let ctx = TicketingContext {
        jira: jira.as_ref(),
        gh: &gh,
        config: &config,
    };

    let run_db_path = run_db_path_from_config(&config);
    let run_store = match tskmstr::runs::RunStore::open(&run_db_path) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let current_exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let cwd = match std::env::current_dir() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);

    let detach = tskmstr::work::detach::RealDetachSpawner;
    let clock = tskmstr::work::review_watch::SystemClock;
    let sleeper = tskmstr::work::review_watch::RealSleeper;
    let tmux = ShellTmuxOps::new();
    let git = ShellGitOps::new();
    let backend_identity = tskmstr::config::BackendIdentity::from_config(&config);
    let cleanup_admission = owned_admission(Some(&config), agent_runner_for(&config));
    let cleanup_launcher = tskmstr::work::bugbot::RealCleanupLauncher {
        store: &run_store,
        tmux: &tmux,
        cfg: &config.work.review_watch,
        home: &home,
        xdg_data_home: xdg_data_home.as_deref(),
        identity: &backend_identity,
        runner: agent_runner_for(&config),
        model_defaults: tskmstr::work::model::ModelDefaults::from_config(&config),
        admission: cleanup_admission.deps(),
    };
    let deps = tskmstr::cli::pr::PrWatchDeps {
        run_store: &run_store,
        detach: &detach,
        current_exe: &current_exe,
        clock: &clock,
        sleeper: &sleeper,
        cleanup_launcher: &cleanup_launcher,
        home: &home,
        xdg_data_home: xdg_data_home.as_deref(),
        git: &git,
        cwd: &cwd,
    };
    let mut stdout = std::io::stdout();

    match tskmstr::cli::pr::watch(&ctx, &deps, &key, foreground, &mut stdout) {
        Ok(tskmstr::cli::pr::WatchOutcome::Detached | tskmstr::cli::pr::WatchOutcome::Handled) => {
            ExitCode::SUCCESS
        }
        Ok(tskmstr::cli::pr::WatchOutcome::Failed) => ExitCode::FAILURE,
        Ok(tskmstr::cli::pr::WatchOutcome::GaveUp) => ExitCode::from(2),
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

/// Build real dependencies for `command` and run it.
fn dispatch(command: Command) -> Result<(), Box<dyn std::error::Error>> {
    let paths = default_config_paths();
    let env_token = std::env::var("JIRA_API_TOKEN").ok();
    let keychain = MacosKeychain::new();

    match command {
        Command::Auth { cmd } => run_auth(cmd, &paths, &keychain, env_token),
        Command::Ticket { key, cmd } => run_ticket(key, cmd, &paths, &keychain, env_token),
        Command::Pr { cmd } => run_pr(cmd, &paths, &keychain, env_token),
        Command::Ready { key, json } => run_ready(key, json, &paths, &keychain, env_token),
        Command::Graph {
            epic,
            json,
            mermaid,
            html,
        } => run_graph(epic, json, mermaid, html, &paths, &keychain, env_token),
        Command::Board => run_board(&paths, &keychain, env_token),
        Command::Overview { json } => run_overview(json),
        Command::Runs {
            kind,
            by_outcome,
            by_retro,
            cmd,
        } => run_runs(kind, by_outcome, by_retro, cmd),
        Command::Work { cmd } => run_work(cmd, &paths, &keychain, env_token),
        Command::Review { cmd } => run_review(cmd),
        Command::Backend { cmd } => run_backend(cmd, &paths),
        Command::Init { yes } => run_init(yes, &paths, &keychain, env_token),
        // `tm check` needs its own three-way exit code and is fully
        // special-cased in `main()` before `dispatch` is ever called (see
        // the comment there); this arm exists only for `Command`'s match to
        // stay exhaustive.
        Command::Check { .. } => {
            unreachable!("tm check is special-cased in main() before dispatch")
        }
        Command::Update { .. } => {
            unreachable!("tm update is special-cased in main() before dispatch")
        }
        Command::Merge { .. } => {
            unreachable!("tm merge is special-cased in main() before dispatch")
        }
        Command::Drift {
            fix,
            stall_hours,
            keys,
        } => run_drift(fix, stall_hours, &keys, &keychain, env_token),
        Command::Dispatch { cmd } => run_dispatch(cmd, &keychain, env_token),
        Command::Usage { cmd: None } => run_usage_list(),
        Command::Usage { cmd: Some(_) } => {
            unreachable!("tm usage statusline is special-cased in main() before dispatch")
        }
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `tm usage`: list every agent's stored usage snapshots (GitHub issue #130).
fn run_usage_list() -> Result<(), Box<dyn std::error::Error>> {
    let store = tskmstr::runs::RunStore::open(&resolve_run_db_path())?;
    let rows = store.all_usage_snapshots()?;
    tskmstr::cli::usage::list(&rows, unix_now(), &mut std::io::stdout())?;
    Ok(())
}

/// `tm usage statusline [-- <command...>]`: read the statusline payload from
/// stdin, record it, and pass it through (GitHub issue #130). The throttle
/// stamp lives next to the run store. Recording errors go to stderr only
/// when `TM_DEBUG` is set.
fn run_usage_statusline(command: &[String]) -> ExitCode {
    use std::io::Read;

    let mut input = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut input);
    let db_path = resolve_run_db_path();
    let stamp_path = db_path.with_file_name("usage-statusline.stamp");
    let mut debug: Box<dyn Write> = if std::env::var_os("TM_DEBUG").is_some() {
        Box::new(std::io::stderr())
    } else {
        Box::new(std::io::sink())
    };

    let code = tskmstr::cli::usage::statusline(
        command,
        &input,
        unix_now(),
        &stamp_path,
        || tskmstr::runs::RunStore::open(&db_path),
        &mut std::io::stdout(),
        &mut debug,
    );
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// `tm dispatch tick|on|off|status` (GitHub issue #117): host the autopilot
/// dispatcher without a TUI. The current repo (when there is one) is the
/// default scope; `--all` covers every scope in runs.db's `autopilot`
/// table. A tick where some scope failed returns an error, so the exit
/// code is 1; refusals and skips exit 0.
fn run_dispatch(
    cmd: tskmstr::cli::DispatchCmd,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    use tskmstr::cli::DispatchCmd;
    use tskmstr::cli::dispatch::ScopeSelector;

    let run_db_path = resolve_run_db_path();
    let store = tskmstr::runs::RunStore::open(&run_db_path)?;
    let current = dispatch_current_repo();
    let selector =
        |args: tskmstr::cli::DispatchScopeArgs| ScopeSelector::from_flags(args.scope, args.all);
    let mut stdout = std::io::stdout();
    match cmd {
        DispatchCmd::Tick { scope, json } => {
            let targets = tskmstr::cli::dispatch::tick_targets(
                &store.autopilot_scopes()?,
                &store.merge_queue_scopes()?,
                &selector(scope),
                current.as_ref(),
            )?;
            let xdg_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
            let data_dir = run_db_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let lock = tskmstr::work::dispatch::FileScopeLock {
                dir: tskmstr::work::dispatch::default_lock_dir(
                    xdg_runtime_dir.as_deref(),
                    &data_dir,
                ),
            };
            let ticker = RealScopeTicker {
                store: &store,
                lock: &lock,
                keychain,
                env_token,
                home: std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("~")),
                current_exe: std::env::current_exe()?,
            };
            if !tskmstr::cli::dispatch::tick(&targets, &ticker, json, &mut stdout)? {
                return Err("tm dispatch tick: one or more scopes failed to tick".into());
            }
        }
        DispatchCmd::On { scope } => tskmstr::cli::dispatch::set(
            &store,
            &selector(scope),
            true,
            current.as_ref(),
            &mut stdout,
        )?,
        DispatchCmd::Off { scope } => tskmstr::cli::dispatch::set(
            &store,
            &selector(scope),
            false,
            current.as_ref(),
            &mut stdout,
        )?,
        DispatchCmd::Status => tskmstr::cli::dispatch::status(&store, unix_now(), &mut stdout)?,
    }
    Ok(())
}

/// The repo `tm dispatch` runs in, or `None` outside a git repo or when its
/// config doesn't load (a systemd timer runs in `$HOME`).
fn dispatch_current_repo() -> Option<tskmstr::cli::dispatch::CurrentRepo> {
    let repo_dir = git_common_repo_root()?;
    let config = config::load(&default_config_paths()).ok()?;
    Some(tskmstr::cli::dispatch::CurrentRepo {
        scope: tskmstr::config::BackendIdentity::from_config(&config).scope(),
        repo_dir,
    })
}

/// The detached launchers of a finished lane's post-PR tail
/// (`tskmstr::work::run::post_pr_tail`), shared by `tm work __supervise`
/// and `tm work __await-lane`.
struct PostPrLaunchers<'a> {
    /// Starts `tm pr watch` once the run has a PR (GitHub issue #118).
    watch_armer: tskmstr::cli::pr::DetachedWatchArmer<'a>,
    /// Starts `tm review auto` under autopilot (GitHub issue #145); the
    /// tail checks the scope's flag itself.
    review_starter: tskmstr::cli::pr::DetachedAutoReviewStarter<'a>,
}

impl<'a> PostPrLaunchers<'a> {
    fn new(
        detach: &'a tskmstr::work::detach::RealDetachSpawner,
        current_exe: &'a Path,
        home: &'a Path,
    ) -> Self {
        PostPrLaunchers {
            watch_armer: tskmstr::cli::pr::DetachedWatchArmer {
                detach,
                current_exe,
                home,
            },
            review_starter: tskmstr::cli::pr::DetachedAutoReviewStarter {
                detach,
                current_exe,
                home,
            },
        }
    }

    /// The watch armer, only when `[work.review_watch].auto_arm` opts in.
    fn watch_armer(&self, config: Option<&Config>) -> Option<&dyn tskmstr::work::run::WatchArmer> {
        config
            .is_some_and(|cfg| cfg.work.review_watch.auto_arm)
            .then_some(&self.watch_armer as &dyn tskmstr::work::run::WatchArmer)
    }
}

/// [`tskmstr::cli::dispatch::ScopeTicker`] with real dependencies: loads the
/// scope's config from its repo, builds `tm ready`'s candidates and the
/// tick's lanes and runner from it, and launches lanes with `tm work run
/// --unattended` in that repo.
struct RealScopeTicker<'a> {
    store: &'a tskmstr::runs::RunStore,
    lock: &'a tskmstr::work::dispatch::FileScopeLock,
    keychain: &'a dyn KeychainStore,
    env_token: Option<String>,
    home: PathBuf,
    current_exe: PathBuf,
}

impl tskmstr::cli::dispatch::ScopeTicker for RealScopeTicker<'_> {
    fn tick(
        &self,
        scope: &str,
        repo_dir: &Path,
    ) -> Result<tskmstr::work::dispatch::TickReport, String> {
        let config = config::load(&config::default_paths(&self.home, Some(repo_dir)))
            .map_err(|err| format!("{}: {err}", repo_dir.display()))?;
        let actual = tskmstr::config::BackendIdentity::from_config(&config).scope();
        if actual != scope {
            return Err(format!(
                "{} is configured for {actual} now, not {scope}",
                repo_dir.display()
            ));
        }
        let provider = ticket_provider_for(&config, self.keychain, self.env_token.clone())
            .map_err(|err| err.to_string())?;
        let gh = ShellGhCli::new();
        let git = ShellGitOps::new();
        let bases = ready_lane_bases(&config, &git, repo_dir);
        let containment =
            tskmstr::blocker_stacking::BaseContainment::new(&git, repo_dir, bases.clone());
        let audit_store = open_ready_audit_store(&config);
        let candidates = tskmstr::cli::ready::ReadyContext {
            jira: provider.as_ref(),
            gh: &gh,
            review_bots: &config.review_bots,
            in_flight: ready_in_flight(&config),
            in_base: &|sha| containment.contains(sha),
            audit: ready_audit_gate(&config, &audit_store),
            epics: tskmstr::blocker_stacking::ParentEpics::from_provider(
                provider.as_ref(),
                config.inherit_epic_blockers,
            ),
        };
        let resolver = tskmstr::config::FsBackendIdentityResolver {
            home: self.home.clone(),
        };
        let lanes = tskmstr::cli::dispatch::lane_choices(&config, &resolver);
        let runners = tskmstr::cli::dispatch::unattended_runners(&config);
        let spawner = tskmstr::work::runner::StdProcessSpawner;
        let usage_prober = tskmstr::work::admission::SpawnUsageProber {
            runners: unattended_runner_impls(&config),
            models: &config.models,
            spawner: &spawner,
        };
        let launcher = tskmstr::work::dispatch::CommandLauncher {
            program: self.current_exe.clone(),
            cwd: repo_dir.to_path_buf(),
        };
        let ci_launcher = tskmstr::work::dispatch::CommandCiFixLauncher {
            program: self.current_exe.clone(),
            cwd: repo_dir.to_path_buf(),
            log_dir: tskmstr::work::dispatch::ci_fix_log_dir(&self.home),
            spawner: &tskmstr::work::detach::RealDetachSpawner,
        };
        let ci = tskmstr::work::ci_fix::SweepDeps {
            store: self.store,
            gh: &gh,
            repo_dir,
            launcher: &ci_launcher,
        };
        let closed = tskmstr::work::closed_lanes::SweepDeps {
            store: self.store,
            gh: &gh,
            repo_dir,
            stopper: tskmstr::work::closed_lanes::AgentStopper {
                tmux: &tskmstr::work::tmux::ShellTmuxOps,
                kill_pid: &tskmstr::runs::pid::kill_pid,
                pid_alive: &tskmstr::runs::pid::pid_alive,
            },
        };
        let merge_launcher = tskmstr::work::dispatch::CommandAutoMergeLauncher {
            program: self.current_exe.clone(),
            cwd: repo_dir.to_path_buf(),
            log_dir: tskmstr::work::dispatch::auto_merge_log_dir(&self.home),
            spawner: &tskmstr::work::detach::RealDetachSpawner,
        };
        let epic_tickets = |epic: &str| epic_ticket_keys(provider.as_ref(), epic);
        let merge = tskmstr::work::auto_merge::SweepDeps {
            store: self.store,
            gh: &gh,
            repo_dir,
            launcher: &merge_launcher,
            epic_tickets: &epic_tickets,
        };
        let notifier = tskmstr::work::notify::DesktopNotifier::detect();
        let wake = tskmstr::work::chat_wake::WakeDeps {
            tmux: &tskmstr::work::tmux::ShellTmuxOps,
            thatch: &tskmstr::work::thatch_chat::ShellThatchRunner,
        };
        let deps = tskmstr::work::dispatch::TickDeps {
            store: self.store,
            lock: self.lock,
            candidates: &candidates,
            launcher: &launcher,
            memory_pressure: &tskmstr::runs::footprint::memory_pressure,
            usage_prober: &usage_prober,
            now: unix_now(),
            notifier: &notifier,
            ci: Some(&ci),
            base_watch: Some(&tskmstr::work::notify::BaseWatch {
                gh: &gh,
                repo_dir,
                bases: &bases,
            }),
            merge: Some(&merge),
            chat_wake: Some(&wake),
            closed_lanes: Some(&closed),
        };
        let cfg = tskmstr::work::dispatch::TickConfig {
            scope,
            max_lanes: config.dispatch.max_lanes,
            max_launches_per_day: config.dispatch.max_launches_per_day,
            max_fix_rounds: config.dispatch.max_fix_rounds,
            stall_notify_mins: config.dispatch.stall_notify_mins,
            fix_failing_ci: config.dispatch.fix_failing_ci,
            auto_merge: config.dispatch.auto_merge,
            wake_on_chat_mail: config.work.wake_on_chat_mail,
            lanes: &lanes,
            runners: &runners,
            memory: &config.work.memory,
            usage: &config.usage,
        };
        // Before launching: an unattended lane that lost its awaiter would
        // never finish, and keeps its `max_lanes` slot meanwhile.
        match tskmstr::work::lane_await::revive_awaiters(
            self.store,
            scope,
            &tskmstr::work::detach::RealDetachSpawner,
            &self.current_exe,
            &tskmstr::runs::pid::pid_alive,
        ) {
            Ok(revived) => {
                for run_id in revived {
                    eprintln!("{scope}: restarted the lane awaiter of run {run_id}");
                }
            }
            Err(err) => eprintln!("{scope}: could not restart lane awaiters: {err}"),
        }
        tskmstr::work::dispatch::tick(&deps, &cfg).map_err(|err| err.to_string())
    }
}

/// `tm drift [--fix] [--stall-hours N]`: audit every known project for
/// ticket/run status drift (GitHub issue #80).
///
/// "Known projects" are the main repo roots behind every ticket scope the
/// run store has lane runs for (each scope's newest worktree still on
/// disk, see [`tskmstr::cli::drift::project_worktrees`]), plus the current
/// repo, deduplicated by path: lanes are configured per repo, so the run
/// store is the only cross-project registry. Each project is loaded with
/// its own `.tskmstr.toml` layered over the global config, so its own
/// backend and `status_on_*` keys apply; one whose config can't load, or
/// whose ticket provider can't be built, is reported as a warning and
/// skipped.
fn run_drift(
    fix: bool,
    stall_hours: i64,
    keys: &[String],
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let run_store = tskmstr::runs::RunStore::open(&resolve_run_db_path())?;
    let mut dirs: Vec<PathBuf> = tskmstr::cli::drift::project_worktrees(&run_store.all_runs()?)
        .iter()
        .filter_map(|worktrees| {
            worktrees
                .iter()
                .find_map(|worktree| git_common_repo_root_of(Path::new(worktree)))
        })
        .collect();
    dirs.extend(git_common_repo_root());
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|dir| seen.insert(dir.canonicalize().unwrap_or_else(|_| dir.clone())));

    let mut stdout = std::io::stdout();
    let mut loaded = Vec::new();
    for dir in dirs {
        let name = dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir.display().to_string());
        let built = config::load(&config::default_paths(&home, Some(&dir)))
            .map_err(Box::<dyn std::error::Error>::from)
            .and_then(|cfg| {
                let provider = ticket_provider_for(&cfg, keychain, env_token.clone())?;
                Ok((cfg, provider))
            });
        match built {
            Ok((cfg, provider)) => loaded.push((name, dir, cfg, provider)),
            Err(err) => writeln!(stdout, "warning: {name}: skipped: {err}")?,
        }
    }

    let projects: Vec<_> = loaded
        .iter()
        .map(
            |(name, dir, cfg, provider)| tskmstr::cli::drift::DriftProject {
                name: name.clone(),
                repo_dir: dir.clone(),
                config: cfg,
                provider: provider.as_ref(),
            },
        )
        .collect();
    let gh = ShellGhCli::new();
    tskmstr::cli::drift::run(
        &projects,
        &gh,
        &run_store,
        tskmstr::cli::drift::DriftOptions {
            fix,
            stall_hours,
            keys,
        },
        &mut stdout,
    )?;
    Ok(())
}

/// Dispatch `tm backend init-labels` / `tm backend clean-status-labels`.
///
/// Needs no Jira token (or keychain access at all): `gh` handles its own
/// authentication, so this only loads config to learn `backend` and
/// `github_repo`.
fn run_backend(cmd: BackendCmd, paths: &ConfigPaths) -> Result<(), Box<dyn std::error::Error>> {
    let config = config::load(paths)?;
    match cmd {
        BackendCmd::InitLabels => {
            let gh = ShellGhCli::new();
            let repo = config.github_repo.clone().unwrap_or_default();
            let mut stdout = std::io::stdout();
            tskmstr::cli::backend::init_labels(config.backend, &repo, &gh, &mut stdout)?;
        }
        BackendCmd::CleanStatusLabels { dry_run } => {
            let gh = ShellGhCli::new();
            let repo = config.github_repo.clone().unwrap_or_default();
            let mut stdout = std::io::stdout();
            tskmstr::cli::backend::clean_status_labels(
                config.backend,
                &repo,
                dry_run,
                &gh,
                &mut stdout,
            )?;
        }
    }
    Ok(())
}

/// Build a [`TicketProvider`] appropriate for `config.backend`: a real Jira
/// client (resolving a token from the keychain/environment) under
/// [`BackendKind::Jira`], or a [`GithubProvider`] under [`BackendKind::Github`].
///
/// The [`GithubProvider`] case leaks a freshly constructed [`ShellGhCli`] to
/// get a `&'static dyn GhCli` — [`GithubProvider`] borrows its [`GhCli`]
/// rather than owning a boxed one (see that type's doc comment for why:
/// tests need to inspect a `FakeGhCli`'s recorded calls by reference after
/// the fact), but `Box<dyn TicketProvider>` requires `'static`. `tm` is a
/// short-lived CLI process, and `ShellGhCli` is a zero-sized unit struct, so
/// leaking one costs nothing.
///
/// It also opens (and leaks, same rationale) a [`tskmstr::runs::RunStore`]
/// at `config`'s configured run database path, attached via
/// [`GithubProvider::with_rank_store`] — this is the one place production
/// wiring backs `TicketProvider::rank`/the `Ranked`/`ReadyCandidates`
/// queries with the local `ticket_rank` table (phase 6,
/// `docs/plans/github-issues-backend.md`). A `RunStore` (unlike `ShellGhCli`)
/// isn't zero-sized, but it's still a single per-invocation allocation for a
/// short-lived CLI process, the same trade this function already makes for
/// `GhCli`.
fn ticket_provider_for(
    config: &Config,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<Box<dyn TicketProvider>, Box<dyn std::error::Error>> {
    match config.backend {
        BackendKind::Jira => {
            let token = resolve_token(keychain, env_token)?;
            Ok(jira_client_for(config, &token))
        }
        BackendKind::Github => {
            let repo = config
                .github_repo
                .clone()
                .ok_or("github backend selected but no [backend.github].repo is configured")?;
            let gh: &'static dyn GhCli = Box::leak(Box::new(ShellGhCli::new()));
            let run_store: &'static tskmstr::runs::RunStore = Box::leak(Box::new(
                tskmstr::runs::RunStore::open(&run_db_path_from_config(config))?,
            ));
            Ok(Box::new(
                GithubProvider::new(gh, repo).with_rank_store(run_store),
            ))
        }
    }
}

/// Build an [`AgentRunner`] for `config.agent` (see [`AgentKind`]). Delegates
/// to [`tskmstr::agent::routing::runner_for`], the one factory that turns
/// [`AgentKind`] into a live implementation (moved there for GitHub issue
/// #54 so it lives next to the adapters it dispatches to, alongside the
/// fallback-order selection logic `src/work/run.rs`'s lane-run path
/// consults) — kept as a thin wrapper so every existing call site here is
/// unchanged.
fn agent_runner_for(config: &Config) -> &'static dyn AgentRunner {
    tskmstr::agent::routing::runner_for(config.agent)
}

/// Best-effort ticket provider for `tm work run`'s branch-name-slug lookup
/// (see `run_work`'s doc comment): the same provider [`ticket_provider_for`]
/// builds for `config.backend`, or the construction/auth error rendered as a
/// string. Callers treat an error as "no provider" — never a hard error,
/// since `tm work run` has always worked without ticket-backend access — but
/// keep the message so a skipped `status_on_run_start` can warn with it
/// (GitHub issue #93).
fn run_ticket_provider(
    config: &Config,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<Box<dyn TicketProvider>, String> {
    ticket_provider_for(config, keychain, env_token).map_err(|err| err.to_string())
}

/// Dispatch `tm review`. `tm review fix <KEY>` is always special-cased in
/// `main` as [`run_review_fix`] instead (see the comment above that
/// early-return), since it needs a non-uniform exit code; its arm here only
/// keeps the match exhaustive and is never reached.
fn run_review(cmd: ReviewCmd) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        ReviewCmd::Fix { .. } => unreachable!("tm review fix is handled by run_review_fix"),
        ReviewCmd::Auto { key, foreground } => run_review_auto(key, foreground),
        ReviewCmd::Import { key, fix } => run_review_import(key, fix),
        ReviewCmd::CiFix { key, unattended } => run_review_ci_fix(key, unattended),
    }
}

/// Dispatch `tm work new/remove/list/restore/start/run`.
///
/// Loads config leniently (like `tm runs`, unlike every other command):
/// `tm work` should still work with an absent/invalid ticket-backend config,
/// since most of its subcommands don't touch a ticket provider at all. A
/// missing `[work]` section just means no lanes and every default falls back
/// to `tskmstr::cli::work`'s own hardcoded fallbacks (e.g. `~/Worktrees`).
///
/// `WorkCmd::Run` is the one exception that *can* use a ticket provider (for
/// the human-readable branch-name slug — see
/// `tskmstr::work::run::resolve_ticket_slug`), selected by `config.backend`
/// via [`ticket_provider_for`] (the same construction `tm ticket`/`tm board`
/// use), but only opportunistically: it's still built from this same
/// leniently-loaded `full_config`, and a missing/invalid config or a
/// construction/auth failure just means no ticket provider is wired in, not
/// a hard error. See that match arm for the fallback.
fn run_work(
    cmd: WorkCmd,
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let full_config = config::load(paths).ok();
    let work_config = full_config
        .as_ref()
        .map(|cfg| cfg.work.clone())
        .unwrap_or_default();
    let git = ShellGitOps::new();
    let tmux = ShellTmuxOps::new();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let cwd = std::env::current_dir()?;
    let ctx = tskmstr::cli::work::WorkContext {
        git: &git,
        tmux: &tmux,
        config: &work_config,
        home: &home,
    };
    let mut stdout = std::io::stdout();

    match cmd {
        WorkCmd::New { name, branch, from } => {
            tskmstr::cli::work::new(
                &ctx,
                &name,
                branch.as_deref(),
                from.as_deref(),
                &cwd,
                &mut stdout,
            )?;
        }
        WorkCmd::Remove { name } => {
            tskmstr::cli::work::remove(&ctx, &name, &cwd, &mut stdout)?;
        }
        WorkCmd::List => {
            tskmstr::cli::work::list(&ctx, &mut stdout)?;
        }
        WorkCmd::Restore => {
            tskmstr::cli::work::restore(&ctx, &mut stdout)?;
        }
        WorkCmd::Session { key } => {
            let run_store = tskmstr::runs::RunStore::open(&resolve_run_db_path())?;
            let current_exe = std::env::current_exe()?;
            let identity = backend_identity_or_placeholder(full_config.as_ref());
            let runner = agent_runner_or_default(full_config.as_ref());
            let admission = owned_admission(full_config.as_ref(), runner);
            tskmstr::cli::work::session(
                &ctx,
                &run_store,
                &identity,
                &current_exe,
                &tskmstr::runs::session::sessions_dir_from_process_env(),
                &key,
                runner,
                &admission.deps(),
                &mut stdout,
            )?;
        }
        WorkCmd::Clean { key } => {
            let run_store = tskmstr::runs::RunStore::open(&resolve_run_db_path())?;
            let identity = backend_identity_or_placeholder(full_config.as_ref());
            tskmstr::cli::work::clean(&ctx, &run_store, &identity, &key, &mut stdout)?;
        }
        WorkCmd::Sweep {
            keys,
            merged,
            closed,
            yes,
        } => {
            let selection = tskmstr::work::sweep::SweepSelection {
                keys,
                merged,
                closed,
            };
            if selection.is_empty() {
                eprintln!("tm work sweep: name ticket keys, or pass --merged and/or --closed");
                std::process::exit(2);
            }
            let run_store = tskmstr::runs::RunStore::open(&resolve_run_db_path())?;
            let identity = backend_identity_or_placeholder(full_config.as_ref());
            let summary = tskmstr::cli::work::sweep(
                &ctx,
                &run_store,
                &ShellGhCli::new(),
                &identity,
                &selection,
                yes,
                &mut std::io::stdin().lock(),
                &mut stdout,
            )?;
            if !summary.failed.is_empty() {
                std::process::exit(1);
            }
        }
        WorkCmd::Coordinator {
            cmd: tskmstr::cli::CoordinatorCmd::Start { epic },
        } => {
            // Unlike the rest of `tm work`, a coordinator needs the tracker
            // (to check the key is an epic and list its children), so a
            // missing or invalid config is an error here.
            let config = config::load(paths)?;
            let provider = run_ticket_provider(&config, keychain, env_token)?;
            let run_store = tskmstr::runs::RunStore::open(&resolve_run_db_path())?;
            let identity = tskmstr::config::BackendIdentity::from_config(&config);
            let runner = agent_runner_for(&config);
            let repo_dir = tskmstr::work::git::GitOps::repo_root(&git, &cwd)?;
            let admission = owned_admission(Some(&config), runner);
            let deps = tskmstr::work::coordinator::CoordinatorLaunchDeps {
                store: &run_store,
                tmux: &tmux,
                runner,
                model_defaults: tskmstr::work::model::ModelDefaults::from_config(&config),
                admission: admission.deps(),
            };
            let req = tskmstr::cli::work::CoordinatorStartRequest {
                provider: provider.as_ref(),
                cfg: &config.work.coordinator,
                home: &home,
                identity: &identity,
                epic: &epic,
                repo_dir: &repo_dir,
            };
            tskmstr::cli::work::coordinator_start(&deps, &req, &mut stdout)?;
        }
        WorkCmd::Coordinator {
            cmd: tskmstr::cli::CoordinatorCmd::Stop { epic },
        } => {
            let run_store = tskmstr::runs::RunStore::open(&resolve_run_db_path())?;
            let identity = backend_identity_or_placeholder(full_config.as_ref());
            tskmstr::cli::work::coordinator_stop(&run_store, &tmux, &identity, &epic, &mut stdout)?;
        }
        WorkCmd::Start { dir } => {
            let dir_path = dir.map(PathBuf::from);
            tskmstr::cli::work::start(&ctx, dir_path.as_deref(), &cwd, &mut stdout)?;
        }
        WorkCmd::Run {
            lane,
            ticket,
            from,
            model,
            max_turns,
            permission_mode,
            prompt,
            headless,
            fg,
            unattended,
        } => {
            let gh = ShellGhCli::new();
            let spawner = tskmstr::work::runner::StdProcessSpawner;
            let run_db_path = resolve_run_db_path();
            let run_store = tskmstr::runs::RunStore::open(&run_db_path)?;
            let clock = tskmstr::work::run::SystemClock;
            let detach = tskmstr::work::detach::RealDetachSpawner;
            let current_exe = std::env::current_exe()?;
            // Best-effort ticket provider for the branch-name slug: absent
            // config or a construction/auth failure means no provider, never
            // a hard error — see this function's doc comment. A construction
            // failure's message is kept so a skipped `status_on_run_start`
            // warns instead of silently not firing (GitHub issue #93).
            let provider_result = full_config
                .as_ref()
                .map(|cfg| run_ticket_provider(cfg, keychain, env_token.clone()));
            let ticket_provider_error = provider_result
                .as_ref()
                .and_then(|result| result.as_ref().err().cloned());
            let ticket_provider: Option<Box<dyn TicketProvider>> =
                provider_result.and_then(Result::ok);
            // The invoking repo's own backend identity, for the
            // lane/backend-compatibility preflight (GitHub issue #5 phase
            // 2). See `backend_identity_or_placeholder` on why the
            // missing-config placeholder is safe here.
            let current_backend_identity = backend_identity_or_placeholder(full_config.as_ref());
            let backend_identity_resolver =
                tskmstr::config::FsBackendIdentityResolver { home: home.clone() };
            // Usage admission (GitHub issue #114): the configured ceilings,
            // and a prober that can refresh a stale snapshot for the
            // preferred runner.
            let usage = full_config
                .as_ref()
                .map(|cfg| cfg.usage.clone())
                .unwrap_or_default();
            // `--unattended` (GitHub issue #115) routes only to runners an
            // unattended launch may use, enforces usage admission, and
            // launches on the first runner that passes it (GitHub issue
            // #192).
            let (runner, fallback_runners) = if unattended {
                unattended_runners(full_config.as_ref())?
            } else {
                (
                    agent_runner_or_default(full_config.as_ref()),
                    agent_fallback_runners_for(full_config.as_ref()),
                )
            };
            let usage_gate = if unattended {
                tskmstr::work::admission::UsageGateMode::Enforce
            } else {
                tskmstr::work::admission::UsageGateMode::Warn
            };
            let models = full_config
                .as_ref()
                .map(|cfg| cfg.models.clone())
                .unwrap_or_default();
            // An unattended run routes across its fallbacks (GitHub issue
            // #192), so each may need a fresh usage snapshot.
            let usage_prober = tskmstr::work::admission::SpawnUsageProber {
                runners: std::iter::once(runner)
                    .chain(fallback_runners.iter().copied())
                    .collect(),
                models: &models,
                spawner: &spawner,
            };
            // `--unattended` runs the `tm ready <KEY>` decision first and
            // fails closed when it cannot be made (GitHub issue #254).
            let ready_gate = |key: &str| -> Result<(), String> {
                let cfg = full_config
                    .as_ref()
                    .ok_or_else(|| "no tskmstr config loaded".to_string())?;
                let provider = ticket_provider.as_deref().ok_or_else(|| {
                    format!(
                        "no ticket provider: {}",
                        ticket_provider_error.as_deref().unwrap_or("not configured")
                    )
                })?;
                let mut buf = Vec::new();
                with_ready_context(cfg, provider, |ready| {
                    tskmstr::cli::ready::check(ready, key, &mut buf)
                })
                .map_err(|err| err.to_string())?;
                print!("{}", String::from_utf8_lossy(&buf));
                Ok(())
            };
            let run_deps = tskmstr::cli::work::RunDeps {
                gh: &gh,
                spawner: &spawner,
                run_store: &run_store,
                clock: &clock,
                detach: &detach,
                current_exe: &current_exe,
                run_db_path: &run_db_path,
                ticket_provider: ticket_provider.as_deref(),
                current_repo_dir: &cwd,
                current_backend_identity: &current_backend_identity,
                backend_identity_resolver: &backend_identity_resolver,
                runner,
                status_on_run_start: full_config
                    .as_ref()
                    .and_then(|cfg| cfg.status_on_run_start.as_deref()),
                status_on_pr: full_config
                    .as_ref()
                    .and_then(|cfg| cfg.status_on_pr.as_deref()),
                ticket_provider_error: ticket_provider_error.as_deref(),
                fallback_runners,
                models: &models,
                inherit_epic_blockers: full_config
                    .as_ref()
                    .is_none_or(|cfg| cfg.inherit_epic_blockers),
                memory_pressure: &tskmstr::runs::footprint::memory_pressure,
                usage: &usage,
                usage_prober: &usage_prober,
                usage_gate,
                ready_gate: unattended.then_some(&ready_gate),
            };
            let request = tskmstr::work::run::RunLaneRequest {
                ticket,
                from_base: from,
                model,
                max_turns,
                permission_mode,
                prompt_override: prompt,
                // GitHub issue #184: an unattended lane runs interactively
                // like any other, and signals when it is done so a
                // detached awaiter can finish its run row.
                done_signal: unattended,
                // `run` sets `mode` from the resolved dispatch below.
                ..Default::default()
            };
            let succeeded = tskmstr::cli::work::run(
                &ctx,
                &run_deps,
                &lane,
                request,
                Dispatch::from_flags(headless, fg),
                &mut stdout,
            )?;
            if !succeeded {
                return Err("lane run failed".into());
            }
        }
        WorkCmd::Supervise { state_file } => {
            let raw = std::fs::read_to_string(&state_file)?;
            let state: tskmstr::work::detach::SupervisorState = serde_json::from_str(&raw)?;
            let run_store = tskmstr::runs::RunStore::open(&state.run_db_path)?;
            let spawner = tskmstr::work::runner::StdProcessSpawner;
            let gh = ShellGhCli::new();
            // Best-effort, like `tm work run`'s own provider: the supervisor
            // only needs it to apply the run's `status_on_pr` once a PR
            // turns up (GitHub issue #92), never to finish the run itself.
            let ticket_provider: Option<Box<dyn TicketProvider>> = full_config
                .as_ref()
                .and_then(|cfg| run_ticket_provider(cfg, keychain, env_token.clone()).ok());
            let current_exe = std::env::current_exe()?;
            let detach = tskmstr::work::detach::RealDetachSpawner;
            let tail = PostPrLaunchers::new(&detach, &current_exe, &home);
            let succeeded = tskmstr::cli::work::supervise(
                &spawner,
                &gh,
                &run_store,
                ticket_provider.as_deref(),
                &state,
                agent_runner_or_default(full_config.as_ref()),
                tail.watch_armer(full_config.as_ref()),
                Some(&tail.review_starter),
                &mut stdout,
            )?;
            // The state file has served its one-shot handoff purpose; a
            // failed removal isn't worth failing the (already recorded) run
            // over. On a supervisor crash it survives for debugging.
            let _ = std::fs::remove_file(&state_file);
            if !succeeded {
                return Err("lane run failed".into());
            }
        }
        WorkCmd::AgentDriver { runner, args } => {
            match tskmstr::agent::routing::run_server_driver(&runner, &args) {
                Ok(code) => std::process::exit(code),
                Err(message) => {
                    eprintln!("tm: {message}");
                    std::process::exit(2);
                }
            }
        }
        WorkCmd::AwaitLane { state_file } => {
            let raw = std::fs::read_to_string(&state_file)?;
            let state: tskmstr::work::detach::SupervisorState = serde_json::from_str(&raw)?;
            let run_store = tskmstr::runs::RunStore::open(&state.run_db_path)?;
            let gh = ShellGhCli::new();
            // Best-effort, like the supervisor's: only `status_on_pr` needs
            // it, never finishing the run itself.
            let ticket_provider: Option<Box<dyn TicketProvider>> = full_config
                .as_ref()
                .and_then(|cfg| run_ticket_provider(cfg, keychain, env_token.clone()).ok());
            let current_exe = std::env::current_exe()?;
            let detach = tskmstr::work::detach::RealDetachSpawner;
            let tail = PostPrLaunchers::new(&detach, &current_exe, &home);
            let deps = tskmstr::work::lane_await::AwaitLaneDeps {
                run_store: &run_store,
                gh: &gh,
                ticket_provider: ticket_provider.as_deref(),
                tmux: &tmux,
                sleeper: &tskmstr::work::review_watch::RealSleeper,
                clock: &tskmstr::work::run::SystemClock,
                watch_armer: tail.watch_armer(full_config.as_ref()),
                review_starter: Some(&tail.review_starter),
            };
            tskmstr::cli::work::await_lane(&deps, &state, &mut stdout)?;
            // Removed once the awaiter is done with it. On a crash it
            // survives, and the next dispatch tick restarts the awaiter
            // from it (`lane_await::revive_awaiters`).
            let _ = std::fs::remove_file(&state_file);
        }
        WorkCmd::Hooks { cmd } => match cmd {
            tskmstr::cli::HooksCmd::Install { user, dry_run } => {
                if !user {
                    return Err("tm work hooks install currently only supports --user".into());
                }
                let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
                let clock = tskmstr::work::run::SystemClock;
                let (year, month, day, hour, min, sec) =
                    tskmstr::work::run::Clock::now_parts(&clock);
                let backup_suffix =
                    tskmstr::work::naming::format_timestamp(year, month, day, hour, min, sec);
                let runner = agent_runner_or_default(full_config.as_ref());
                match runner.install_user_hooks(
                    &home,
                    xdg_data_home.as_deref(),
                    &backup_suffix,
                    dry_run,
                )? {
                    Some(report) => report.write_summary(&mut stdout)?,
                    None => writeln!(
                        stdout,
                        "{} has no user-level telemetry to install.",
                        runner.name()
                    )?,
                }
            }
        },
    }
    Ok(())
}

/// The interactive terminal board.
///
/// Opens the run-state database leniently (like [`run_ticket_audit`]'s read
/// mode, via [`tskmstr::cli::ticket::AuditStoreStatus`]'s stance): a broken
/// runs DB must never block the Jira board itself, only degrade the audit
/// status badge/launch to unavailable.
fn run_board(
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = config::load(paths)?;
    let runner = agent_runner_for(&config);
    let admission = owned_admission(Some(&config), runner);
    let store = tskmstr::runs::RunStore::open(&run_db_path_from_config(&config)).ok();
    let tmux = ShellTmuxOps::new();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let cwd = std::env::current_dir()?;
    let lanes = config.work.lanes.clone();

    // Backend-compatibility filtering (GitHub issue #5 phase 2): resolved
    // once here, eagerly, rather than per keypress or via a `Cmd` — there
    // are typically only 1-3 lanes, and this is the same I/O `config::load`
    // already does for the process's own cwd. See
    // `docs/plans/issue-5-lane-backend-routing.md`.
    let current_backend_identity = tskmstr::config::BackendIdentity::from_config(&config);
    let backend_identity_resolver =
        tskmstr::config::FsBackendIdentityResolver { home: home.clone() };
    let (lane_names, hidden_lane_count) = tskmstr::config::compatible_lane_names(
        &current_backend_identity,
        &lanes,
        &backend_identity_resolver,
    );
    let audit_lanes: Vec<(String, tskmstr::config::LaneConfig)> = lane_names
        .iter()
        .map(|name| (name.clone(), lanes[name].clone()))
        .collect();
    let worktree_root = tskmstr::work::run::resolve_worktree_root(&config.work, &home);

    // Built before the `config.work.*` moves below, while `config` is still
    // whole enough to borrow.
    let net = net_deps_builder(
        &config,
        keychain,
        env_token,
        NetDepsContext {
            lanes,
            cwd: cwd.clone(),
            backend_identity: current_backend_identity.clone(),
            runner,
        },
    )?;

    // The board ticks its own repo (GitHub issue #116).
    let autopilot = autopilot_deps(
        Some(&config),
        vec![tskmstr::work::autopilot::AutopilotTarget {
            scope: current_backend_identity.scope(),
            repo_root: git_common_repo_root().unwrap_or_else(|| cwd.clone()),
        }],
    );

    // Audit-dir fallback (GitHub issue #5 phase 2): fall back to the
    // current repo, rather than refuse, when the configured audit dir's
    // backend is incompatible -- see `resolve_audit_host_dir`'s doc
    // comment.
    let mut audit = config.work.audit;
    let mut audit_dir_fallback = false;
    if let Some(raw_dir) = audit.dir.clone() {
        let expanded = tskmstr::work::naming::expand_tilde(&raw_dir, &home);
        let (effective_dir, fell_back) = tskmstr::config::resolve_audit_host_dir(
            &expanded,
            &current_backend_identity,
            &cwd,
            &backend_identity_resolver,
        );
        audit.dir = Some(effective_dir.to_string_lossy().into_owned());
        audit_dir_fallback = fell_back;
    }

    // Create-dir fallback (GitHub issue #15): same treatment as the audit
    // dir above, so an in-session `tm ticket create` files against the
    // board's own backend rather than whatever backend the configured dir's
    // repo config selects.
    let mut create = config.work.create;
    let mut create_dir_fallback = false;
    if let Some(raw_dir) = create.dir.clone() {
        let expanded = tskmstr::work::naming::expand_tilde(&raw_dir, &home);
        let (effective_dir, fell_back) = tskmstr::config::resolve_audit_host_dir(
            &expanded,
            &current_backend_identity,
            &cwd,
            &backend_identity_resolver,
        );
        create.dir = Some(effective_dir.to_string_lossy().into_owned());
        create_dir_fallback = fell_back;
    }

    let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    run(
        TuiDeps {
            project_key: config.default_project_key,
            board_column_order: config.board_column_order,
            store,
            tmux: Box::new(tmux),
            audit,
            create,
            manual: config.work.manual,
            review_watch: config.work.review_watch,
            walkthrough: config.work.walkthrough,
            work_default_model: config.work.default_model.clone(),
            models: config.models.clone(),
            agent_env: config.work.agent_env.clone(),
            xdg_data_home,
            idle_hibernate_mins: config.work.idle_hibernate_mins,
            kill_pid: tskmstr::runs::pid::kill_pid,
            home,
            launcher: Box::new(tskmstr::tui::launcher::RealLaneLauncher),
            lane_names,
            hidden_lane_count,
            audit_lanes,
            worktree_root,
            git: Box::new(tskmstr::work::git::ShellGitOps),
            audit_dir_fallback,
            create_dir_fallback,
            backend_identity: current_backend_identity,
            runner,
            status_on_merge: config.status_on_merge,
            autopilot,
            admission,
            thatch: Box::new(tskmstr::work::thatch_chat::CachedThatchRunner::new(
                Box::new(tskmstr::work::thatch_chat::ShellThatchRunner),
                tskmstr::work::thatch_chat::CHAT_CACHE_TTL,
            )),
            thatch_project: tskmstr::work::thatch_chat::detect_project(&cwd),
        },
        net,
    )?;
    Ok(())
}

/// The already-resolved board context [`net_deps_builder`]'s closure
/// captures verbatim into the worker's [`NetDeps`]: plain `Send` data the
/// board's own setup computed anyway, bundled to keep the builder's arity
/// in check.
struct NetDepsContext {
    lanes: std::collections::BTreeMap<String, tskmstr::config::LaneConfig>,
    cwd: PathBuf,
    backend_identity: tskmstr::config::BackendIdentity,
    runner: &'static dyn AgentRunner,
}

/// Build the closure the board's network worker thread runs to construct
/// its [`NetDeps`] in place (see that type's doc comment for why the deps
/// are built on the worker rather than moved across: the GitHub provider
/// borrows leaked non-`Sync` values and can never be `Send`).
///
/// Everything that can fail eagerly still fails here, on the main thread,
/// before the board draws a single frame: keychain token resolution under
/// [`BackendKind::Jira`], and the missing-`[backend.github].repo` check
/// under [`BackendKind::Github`]. The closure itself captures only plain
/// data (config strings, paths, the resolved token) and cannot fail --
/// with one deliberate exception: the GitHub arm's rank-store
/// [`tskmstr::runs::RunStore`] open happens inside the closure (a SQLite
/// connection cannot cross threads), and an open failure there degrades
/// the provider to no rank backing rather than aborting the board,
/// matching [`TuiDeps::store`]'s leniency stance.
fn net_deps_builder(
    config: &Config,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
    ctx: NetDepsContext,
) -> Result<NetDepsBuilder, Box<dyn std::error::Error>> {
    let db_path = run_db_path_from_config(config);
    let inherit_epic_blockers = config.inherit_epic_blockers;
    let require_audit = config.require_audit;
    match config.backend {
        BackendKind::Jira => {
            let token = resolve_token(keychain, env_token)?;
            let client_ctx = JiraClientContext {
                base_url: config.jira_base_url.clone(),
                email: config.jira_email.clone(),
                token,
            };
            let base_url = config.jira_base_url.clone();
            let epic_issue_type = config.epic_issue_type.clone();
            Ok(Box::new(move || NetDeps {
                jira: Box::new(
                    JiraProvider::new(HttpJiraClient::new(client_ctx), base_url)
                        .with_epic_issue_type(epic_issue_type),
                ),
                gh: Box::new(ShellGhCli::new()),
                git: Box::new(ShellGitOps::new()),
                store: tskmstr::runs::RunStore::open(&db_path).map_err(|e| e.to_string()),
                lanes: ctx.lanes,
                cwd: ctx.cwd,
                backend_identity: ctx.backend_identity,
                runner: ctx.runner,
                inherit_epic_blockers,
                require_audit,
            }))
        }
        BackendKind::Github => {
            let repo = config
                .github_repo
                .clone()
                .ok_or("github backend selected but no [backend.github].repo is configured")?;
            Ok(Box::new(move || {
                // Same leak-for-'static trade as `ticket_provider_for`, made
                // on the worker thread because neither leaked value is
                // `Sync` (see this function's doc comment).
                let gh: &'static dyn GhCli = Box::leak(Box::new(ShellGhCli::new()));
                let provider = GithubProvider::new(gh, repo);
                let provider = match tskmstr::runs::RunStore::open(&db_path) {
                    Ok(rank_store) => provider.with_rank_store(Box::leak(Box::new(rank_store))),
                    Err(_) => provider,
                };
                NetDeps {
                    jira: Box::new(provider),
                    gh: Box::new(ShellGhCli::new()),
                    git: Box::new(ShellGitOps::new()),
                    store: tskmstr::runs::RunStore::open(&db_path).map_err(|e| e.to_string()),
                    lanes: ctx.lanes,
                    cwd: ctx.cwd,
                    backend_identity: ctx.backend_identity,
                    runner: ctx.runner,
                    inherit_epic_blockers,
                    require_audit,
                }
            }))
        }
    }
}

/// The invoking repo's own [`tskmstr::config::BackendIdentity`], or a
/// placeholder when no config could be loaded. The placeholder's empty
/// Jira identity matches no real lane/scope: commands that reach it either
/// fail earlier for the missing config (e.g. `prepare_run_lane`'s
/// `UnknownLane` check, since a missing config also means zero lanes) or
/// degrade to unscoped behavior, which is the pre-issue-#10 status quo.
fn backend_identity_or_placeholder(config: Option<&Config>) -> tskmstr::config::BackendIdentity {
    config
        .map(tskmstr::config::BackendIdentity::from_config)
        .unwrap_or(tskmstr::config::BackendIdentity::Jira {
            base_url: String::new(),
            project_key: String::new(),
        })
}

/// [`agent_runner_for`] for an optionally-loaded config, mirroring
/// [`backend_identity_or_placeholder`]: callers that load config leniently
/// (`tm work run`, `tm review fix` — see their doc comments) still need a
/// runner, defaulting to [`AgentKind::Claude`] (the same default an absent
/// `[agent]` table resolves to) when no config loaded at all.
fn agent_runner_or_default(config: Option<&Config>) -> &'static dyn AgentRunner {
    config
        .map(agent_runner_for)
        .unwrap_or_else(|| tskmstr::agent::routing::runner_for(AgentKind::default()))
}

/// `config.agent_fallbacks` resolved to live runners for
/// [`tskmstr::work::run::RunLaneDeps::fallback_runners`] — the rest of a
/// priority-mode `[agent]` order, empty in single-runner mode or when no
/// config loaded. See GitHub issue #54,
/// `docs/plans/gh-54-priority-routing.md`'s "Selection and in-run fallback"
/// section: only the lane-run dispatch below populates this, mirroring
/// [`agent_runner_or_default`]'s leniency for callers with no config.
fn agent_fallback_runners_for(config: Option<&Config>) -> Vec<&'static dyn AgentRunner> {
    config
        .map(|cfg| {
            cfg.agent_fallbacks
                .iter()
                .map(|kind| tskmstr::agent::routing::runner_for(*kind))
                .collect()
        })
        .unwrap_or_default()
}

/// [`tskmstr::cli::dispatch::unattended_runners`] as live runners, for the
/// dispatcher's usage prober: every runner a tick may route to can have its
/// stale usage refreshed (GitHub issue #192).
fn unattended_runner_impls(config: &Config) -> Vec<&'static dyn AgentRunner> {
    tskmstr::agent::routing::configured_unattended_order(
        config.agent,
        &config.agent_fallbacks,
        &config.usage,
        &config.dispatch,
    )
    .into_iter()
    .map(tskmstr::agent::routing::runner_for)
    .collect()
}

/// A preferred runner and its fallbacks.
type RunnerChoice = (&'static dyn AgentRunner, Vec<&'static dyn AgentRunner>);

/// The preferred runner and fallbacks for `tm work run --unattended`
/// (GitHub issue #115): the configured order with every metered runner
/// dropped unless `[dispatch] allow_paid_fallback` is set (see
/// [`tskmstr::agent::routing::configured_unattended_order`]). Errors when
/// no config loaded or no runner survives, since an unattended launch must
/// never guess its way onto a paid runner.
fn unattended_runners(config: Option<&Config>) -> Result<RunnerChoice, Box<dyn std::error::Error>> {
    let cfg = config.ok_or("--unattended needs a loadable config")?;
    let order = tskmstr::agent::routing::configured_unattended_order(
        cfg.agent,
        &cfg.agent_fallbacks,
        &cfg.usage,
        &cfg.dispatch,
    );
    let (first, rest) = order.split_first().ok_or(
        "no runner may launch unattended: every configured runner is metered and [dispatch] allow_paid_fallback is off",
    )?;
    Ok((
        tskmstr::agent::routing::runner_for(*first),
        rest.iter()
            .map(|kind| tskmstr::agent::routing::runner_for(*kind))
            .collect(),
    ))
}

/// The default global/repo config paths for this machine and working
/// directory.
///
/// The repo config (`.tskmstr.toml`) is resolved against the git
/// common-dir root ([`git_common_repo_root`]), so `tm` run from inside a
/// linked worktree (or a subdirectory) reads the main checkout's repo
/// config. Outside a git repo, or when `git` is unavailable, it falls back
/// to the current directory.
fn default_config_paths() -> ConfigPaths {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let repo_root = git_common_repo_root().or_else(|| std::env::current_dir().ok());
    config::default_paths(&home, repo_root.as_deref())
}

/// The main repository root for the current directory, via
/// `git rev-parse --path-format=absolute --git-common-dir` with the
/// trailing `/.git` stripped. Unlike `--show-toplevel`, this returns the
/// main checkout's root even from inside a linked worktree.
///
/// Returns `None` when `git` can't be spawned, the current directory isn't
/// in a git repo, or the output isn't a `.git` directory path (see
/// [`parse_git_common_dir_output`]). This deliberately doesn't go through
/// [`tskmstr::work::git::GitOps`]: config bootstrap runs before any
/// `GitOps` instance exists.
fn git_common_repo_root() -> Option<PathBuf> {
    git_common_repo_root_of(Path::new("."))
}

/// [`git_common_repo_root`] for an arbitrary `dir` rather than the current
/// directory, e.g. a lane worktree recorded in the run store (`tm drift`'s
/// project discovery). `None` when `dir` no longer exists.
fn git_common_repo_root_of(dir: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    parse_git_common_dir_output(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
    )
}

/// Interpret `git rev-parse --git-common-dir` output for
/// [`git_common_repo_root`]: a zero exit whose (trimmed) stdout is a path
/// ending in a `.git` component yields that path's parent. A non-zero or
/// missing exit code, or a path not named `.git` (e.g. a bare repo, which
/// has no checkout to hold `.tskmstr.toml`), yields `None`.
fn parse_git_common_dir_output(exit_code: Option<i32>, stdout: &str) -> Option<PathBuf> {
    if exit_code != Some(0) {
        return None;
    }
    let common_dir = Path::new(stdout.trim());
    if common_dir.file_name()? != ".git" {
        return None;
    }
    common_dir.parent().map(Path::to_path_buf)
}

/// Build a [`TicketProvider`] for the given config and token.
/// Read all of stdin as `tm ticket comment`'s piped-body source, but only
/// when stdin isn't a TTY — an interactive terminal has nothing piped in,
/// and blocking on `read_to_string` there would hang waiting for EOF that
/// never comes. Returns `Ok(None)` for an interactive terminal (so
/// [`tskmstr::cli::ticket::resolve_comment_body`] falls through to
/// `$EDITOR`), `Ok(Some(content))` when something was piped in, regardless
/// of content (an empty pipe is still "stdin was given"; `comment`'s
/// empty-body check catches a truly empty result).
fn read_piped_stdin() -> std::io::Result<Option<String>> {
    use std::io::{IsTerminal, Read};

    if std::io::stdin().is_terminal() {
        return Ok(None);
    }
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(Some(buf))
}

fn jira_client_for(config: &Config, token: &str) -> Box<dyn TicketProvider> {
    Box::new(
        JiraProvider::new(
            HttpJiraClient::new(JiraClientContext {
                base_url: config.jira_base_url.clone(),
                email: config.jira_email.clone(),
                token: token.to_string(),
            }),
            config.jira_base_url.clone(),
        )
        .with_epic_issue_type(config.epic_issue_type.clone()),
    )
}

fn run_auth(
    cmd: AuthCmd,
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Under the GitHub backend there's no Jira token to manage at all --
    // `gh`'s own `gh auth login`/`gh auth status` cover it. `tm auth`'s full
    // GitHub-aware UX (e.g. reporting `gh auth status` here) is deferred to
    // phase 7 of docs/plans/github-issues-backend.md; for now this just
    // avoids running the Jira-specific login/status flow, which would fail
    // outright with no Jira config to bootstrap. A config that fails to load
    // at all (e.g. no config file yet) falls through to the existing flow
    // unchanged, since `tm auth login`'s bootstrap only ever creates a Jira
    // config and that's still the right default for a fresh install.
    if let Ok(config) = config::load(paths)
        && config.backend == BackendKind::Github
    {
        println!(
            "tm auth is not applicable to the github backend; \
             this repo authenticates via `gh auth login`/`gh auth status` instead."
        );
        return Ok(());
    }

    let ctx = tskmstr::cli::auth::AuthContext {
        paths,
        keychain,
        env_token,
        jira_client_factory: &jira_client_for,
    };
    let mut prompter = RealPrompter;
    let mut stdout = std::io::stdout();

    match cmd {
        AuthCmd::Login => tskmstr::cli::auth::login(&ctx, &mut prompter, &mut stdout)?,
        AuthCmd::Status => tskmstr::cli::auth::status(&ctx, &mut stdout)?,
    }
    Ok(())
}

/// Dispatch `tm init`: detect the repo's origin remote, default branch, and
/// hook-install state, then run the onboarding wizard against real deps.
fn run_init(
    yes: bool,
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let repo_dir = paths
        .repo
        .as_deref()
        .and_then(|repo_config| repo_config.parent().map(PathBuf::from));

    let gh = ShellGhCli::new();
    let origin_slug = repo_dir
        .as_deref()
        .and_then(tskmstr::cli::init::detect_origin_slug);
    let origin_default_branch = repo_dir
        .as_deref()
        .and_then(tskmstr::cli::init::detect_origin_default_branch);

    // `tm init` runs before any config necessarily exists, so this probes
    // the default runner ([`AgentKind::Claude`]) rather than one selected by
    // config — mirrors `agent_runner_or_default`'s other no-config callers.
    let init_runner = agent_runner_or_default(None);
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let hooks_installed = init_runner.user_hooks_installed(&home, xdg_data_home.as_deref());
    let hook_installer = |out: &mut dyn std::io::Write| -> Result<(), String> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("~"));
        let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let clock = tskmstr::work::run::SystemClock;
        let (year, month, day, hour, min, sec) = tskmstr::work::run::Clock::now_parts(&clock);
        let backup_suffix =
            tskmstr::work::naming::format_timestamp(year, month, day, hour, min, sec);
        let runner = agent_runner_or_default(None);
        match runner
            .install_user_hooks(&home, xdg_data_home.as_deref(), &backup_suffix, false)
            .map_err(|err| err.to_string())?
        {
            Some(report) => report.write_summary(out).map_err(|err| err.to_string()),
            None => writeln!(
                out,
                "{} has no user-level telemetry to install.",
                runner.name()
            )
            .map_err(|err| err.to_string()),
        }
    };

    let setup_repo_dir = repo_dir.clone();
    let setup_launcher = move |build: &dyn Fn(
        &tskmstr::work::admission::Admitted,
    ) -> tskmstr::agent::AgentInvocation|
          -> Result<(), String> {
        launch_setup_session(build, setup_repo_dir.as_deref(), paths, init_runner)
    };

    let ctx = tskmstr::cli::init::InitContext {
        paths,
        home: &home,
        keychain,
        env_token,
        jira_client_factory: &jira_client_for,
        gh: &gh,
        origin_slug,
        origin_default_branch,
        hooks_installed,
        hook_installer: &hook_installer,
        runner: init_runner,
        setup_launcher: &setup_launcher,
    };
    let mut prompter = RealPrompter;
    let mut stdout = std::io::stdout();
    tskmstr::cli::init::run_init(&ctx, yes, &mut prompter, &mut stdout)?;
    Ok(())
}

/// Admit the setup session, build its invocation with `build`, run it in
/// the foreground from `dir` (when known) and wait for it to exit — the
/// real setup-session launcher behind `tm init`'s and `tm update`'s
/// agent-assisted asset setup. Admission (GitHub issue #149) refuses over
/// the memory budget and warns over a usage ceiling, through
/// [`tskmstr::work::setup_session::admit_setup_session`].
///
/// Records the session as a `setup` run row through
/// [`tskmstr::work::setup_session::run_setup_session`] (GitHub issue #156).
/// The config is loaded here, at launch, rather than by the caller: `tm
/// init` writes it moments before the offer, so it is the freshest source
/// for the row's scope and the run database path. An unloadable config
/// records under scope `""` in the default database, and a database that
/// won't open runs the session untracked.
fn launch_setup_session(
    build: &dyn Fn(&tskmstr::work::admission::Admitted) -> tskmstr::agent::AgentInvocation,
    dir: Option<&Path>,
    paths: &ConfigPaths,
    runner: &'static dyn AgentRunner,
) -> Result<(), String> {
    let config = config::load(paths).ok();
    let scope = config
        .as_ref()
        .map(|cfg| tskmstr::config::BackendIdentity::from_config(cfg).scope())
        .unwrap_or_default();
    let db_path = config
        .as_ref()
        .map(run_db_path_from_config)
        .unwrap_or_else(default_xdg_run_db_path);
    let store = tskmstr::runs::RunStore::open(&db_path).ok();
    let mut session = tskmstr::work::setup_session::SetupSession {
        store: store.as_ref(),
        scope: &scope,
        agent: runner.name(),
        dir,
        program: runner.name(),
    };
    let admitted = with_admission(config.as_ref(), runner, |admission| {
        tskmstr::work::setup_session::admit_setup_session(
            &admission,
            &session,
            &mut std::io::stdout(),
        )
    })?;
    let invocation = build(&admitted);
    session.program = &invocation.program;
    tskmstr::work::setup_session::run_setup_session(&session, &mut || {
        let child = tskmstr::work::setup_session::setup_command(&invocation, dir).spawn()?;
        Ok(Box::new(child))
    })
}

/// `tm update [--yes]`: build real dependencies and run
/// [`tskmstr::cli::update::run_update`], mapping its result to `tm check`'s
/// three-way exit code (`0` up to date after the fixes — advisory findings
/// aside — `1` drift remains, `2` error). Config loads leniently for the
/// same reason as [`run_check_cmd`]'s full path: only the runner resolution
/// needs it.
fn run_update_cmd(yes: bool) -> ExitCode {
    let paths = default_config_paths();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let config = config::load(&paths).ok();
    let runner = agent_runner_or_default(config.as_ref());
    let repo_dir = paths
        .repo
        .as_deref()
        .and_then(|repo_config| repo_config.parent().map(PathBuf::from));
    let setup_paths = paths.clone();
    let setup_launcher = move |build: &dyn Fn(
        &tskmstr::work::admission::Admitted,
    ) -> tskmstr::agent::AgentInvocation|
          -> Result<(), String> {
        launch_setup_session(build, repo_dir.as_deref(), &setup_paths, runner)
    };

    let ctx = tskmstr::cli::update::UpdateContext {
        paths: &paths,
        home: &home,
        runner,
        setup_launcher: &setup_launcher,
    };
    let mut prompter = RealPrompter;
    let mut stdout = std::io::stdout();

    match tskmstr::cli::update::run_update(&ctx, yes, &mut prompter, &mut stdout) {
        Ok(remaining) if !tskmstr::cli::check::has_drift(&remaining) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(2)
        }
    }
}

/// `tm check [--quiet]`: build real dependencies and run
/// [`tskmstr::cli::check::run_check`] (or the stamp-and-required-keys
/// [`tskmstr::cli::check::run_check_quiet`]), mapping the result to a
/// three-way exit code (`0` up to date, `1` drift found, `2` error).
/// Advisory findings (a missing *recommended* config key, GitHub issue #74)
/// are reported but don't count as drift for the exit code.
///
/// The full report loads the global config the same lenient way `tm work
/// run`/`tm review fix` do (`config::load(&paths).ok()`): `tm check` must
/// still run when the global config is absent or invalid, since the
/// repo-local `.tskmstr.toml` alone drives the report — only the runner
/// resolution (for lane/skill path defaults) benefits from a loaded config,
/// and falls back to the default runner when there is none. The quiet path
/// parses only the repo-local `.tskmstr.toml` and the raw global file — it runs on
/// every shell entry under direnv, so it must stay cheap.
fn run_check_cmd(quiet: bool) -> ExitCode {
    let paths = default_config_paths();
    let mut stdout = std::io::stdout();

    let result = if quiet {
        tskmstr::cli::check::run_check_quiet(&paths, &mut stdout)
    } else {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("~"));
        let config = config::load(&paths).ok();
        let runner = agent_runner_or_default(config.as_ref());

        let ctx = tskmstr::cli::check::CheckContext {
            paths: &paths,
            home: &home,
            runner,
            thatch: tskmstr::cli::check::probe_thatch(),
        };
        tskmstr::cli::check::run_check(&ctx, &mut stdout)
    };

    match result {
        Ok(findings) if !tskmstr::cli::check::has_drift(&findings) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(2)
        }
    }
}

/// Load config and build a real ticket provider (Jira or GitHub, per
/// `config.backend` — see [`ticket_provider_for`]) + `gh` wrapper, shared by
/// `tm ticket` and `tm pr`.
type TicketingDeps = (Config, Box<dyn TicketProvider>, ShellGhCli);

fn build_ticketing_deps(
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<TicketingDeps, Box<dyn std::error::Error>> {
    let config = config::load(paths)?;
    let jira = ticket_provider_for(&config, keychain, env_token)?;
    let gh = ShellGhCli::new();
    Ok((config, jira, gh))
}

/// Dispatch `tm ticket <KEY>`, `tm ticket create`, `tm ticket transition`,
/// `tm ticket assign`, `tm ticket rank`, `tm ticket link`, `tm ticket
/// unlink`, `tm ticket update`, `tm ticket comment`, and `tm ticket search`.
///
/// The forms need different dependencies: associating a key needs the full
/// [`TicketingContext`] (Jira + `gh` + config) to find the current branch's
/// PR, while creating a ticket has nothing to do with a PR and only needs
/// Jira + config (see [`CreateTicketContext`]). `tm ticket transition`, `tm
/// ticket assign`, `tm ticket rank`, `tm ticket link`, `tm ticket unlink`,
/// `tm ticket update`, and `tm ticket search` need only a Jira client (and,
/// for `assign`/`search`, config) — no `gh`/`git` at all, since none of them
/// reads or writes anything about a pull request; `assign` additionally
/// needs `config` itself (not just to build the Jira client) for
/// [`Config::default_assignee_account_id`], and `search` needs it for
/// [`Config::default_project_key`]. `tm ticket comment` needs the full
/// [`TicketingContext`] like `tm ticket <KEY>` does (a key can be inferred
/// from the current branch's PR, and `--pr` posts to it too), plus
/// [`read_piped_stdin`] and a [`tskmstr::cli::RealEditorPrompter`] to resolve
/// its body before [`tskmstr::cli::ticket::comment`] ever runs — that
/// resolution is real I/O, kept out of the testable `comment`/`comment_ticket`
/// functions themselves. `key` and `cmd` are both `Option` at the clap layer
/// so `tm ticket create`/`tm ticket transition`/`tm ticket assign`/`tm ticket
/// rank`/`tm ticket link`/`tm ticket unlink`/`tm ticket update`/`tm ticket
/// comment`/`tm ticket search` don't also require a positional key; exactly
/// one of them is expected to be `Some`, which this function enforces since
/// clap itself doesn't.
fn run_ticket(
    key: Option<String>,
    cmd: Option<TicketCmd>,
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    match (key, cmd) {
        (Some(key), None) => {
            let (config, jira, gh) = build_ticketing_deps(paths, keychain, env_token)?;
            let ctx = TicketingContext {
                jira: jira.as_ref(),
                gh: &gh,
                config: &config,
            };
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::run(&ctx, &key, &mut stdout)?;
            Ok(())
        }
        (
            None,
            Some(TicketCmd::Create {
                title,
                body,
                status,
                no_transition,
                audited,
                audit_notes,
                epic,
                parent,
            }),
        ) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let ctx = CreateTicketContext {
                jira: jira.as_ref(),
                config: &config,
            };
            let opts = tskmstr::cli::ticket::CreateOptions {
                title,
                body,
                status,
                no_transition,
                audited,
                audit_notes,
                epic,
                parent,
            };
            let mut prompter = RealPrompter;
            let mut stdout = std::io::stdout();
            // Opened leniently (`.ok()`), unlike `run_ticket_audit`'s hard
            // error on a missing config: a broken/absent runs DB must never
            // block ticket creation, since session registration is pure
            // telemetry (see `docs/plans/session-usage.md`).
            let session_store =
                tskmstr::runs::RunStore::open(&run_db_path_from_config(&config)).ok();
            let runner = agent_runner_for(&config);
            let session_env =
                tskmstr::runs::session::SessionEnv::from_process_env(&runner.session_env_vars());
            let sessions_dir = tskmstr::runs::session::sessions_dir_from_process_env();
            tskmstr::cli::ticket::create(
                &ctx,
                &opts,
                &mut prompter,
                session_store.as_ref(),
                &session_env,
                &sessions_dir,
                &mut stdout,
            )?;
            Ok(())
        }
        (None, Some(TicketCmd::Transition { key, status })) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::transition(jira.as_ref(), &key, status.as_deref(), &mut stdout)?;
            Ok(())
        }
        (None, Some(TicketCmd::Update { key, body })) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::update(jira.as_ref(), &key, &body, &mut stdout)?;
            Ok(())
        }
        (None, Some(TicketCmd::Comment { key, body, pr })) => {
            let (config, jira, gh) = build_ticketing_deps(paths, keychain, env_token)?;
            let ctx = TicketingContext {
                jira: jira.as_ref(),
                gh: &gh,
                config: &config,
            };
            let piped_stdin = read_piped_stdin()?;
            let mut editor = tskmstr::cli::RealEditorPrompter;
            let body_markdown =
                tskmstr::cli::ticket::resolve_comment_body(body, piped_stdin, &mut editor)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::comment(&ctx, key.as_deref(), &body_markdown, pr, &mut stdout)?;
            Ok(())
        }
        (
            None,
            Some(TicketCmd::Assign {
                key,
                name,
                me,
                unassign,
            }),
        ) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::assign(
                jira.as_ref(),
                &config,
                &key,
                name.as_deref(),
                me,
                unassign,
                &mut stdout,
            )?;
            Ok(())
        }
        (None, Some(TicketCmd::Rank { key, above, below })) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::rank(
                jira.as_ref(),
                &key,
                above.as_deref(),
                below.as_deref(),
                &mut stdout,
            )?;
            Ok(())
        }
        (
            None,
            Some(TicketCmd::Link {
                key,
                blocks,
                blocked_by,
            }),
        ) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::link(
                jira.as_ref(),
                &key,
                blocks.as_deref(),
                blocked_by.as_deref(),
                &mut stdout,
            )?;
            Ok(())
        }
        (None, Some(TicketCmd::Unlink { key, other })) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::unlink(jira.as_ref(), &key, &other, &mut stdout)?;
            Ok(())
        }
        (None, Some(TicketCmd::Parent { key, epic, clear })) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::parent(jira.as_ref(), &key, epic.as_deref(), clear, &mut stdout)?;
            Ok(())
        }
        (None, Some(TicketCmd::Children { epic })) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::children(jira.as_ref(), &epic, &mut stdout)?;
            Ok(())
        }
        (None, Some(TicketCmd::Audit { key, record, notes })) => {
            run_ticket_audit(key, record, notes, paths, keychain, env_token)
        }
        (
            None,
            Some(TicketCmd::Retro {
                key,
                clean,
                defect: _,
                severity,
                note,
            }),
        ) => run_ticket_retro(key, clean, severity, note, paths),
        (None, Some(TicketCmd::Search { text })) => {
            let config = config::load(paths)?;
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            let mut stdout = std::io::stdout();
            tskmstr::cli::ticket::search(jira.as_ref(), &config, &text, &mut stdout)?;
            Ok(())
        }
        (None, None) => Err(Box::new(
            tskmstr::cli::ticket::TicketCliError::KeyOrCreateRequired,
        )),
        (Some(_), Some(_)) => {
            unreachable!("clap's args_conflicts_with_subcommands rejects key and cmd together")
        }
    }
}

/// `tm ticket audit <KEY> [--record <VERDICT> [--notes <TEXT>]]`.
///
/// Both modes load config strictly via [`config::load`] (unlike `tm runs`,
/// which loads leniently so it works with no Jira config at all): read mode
/// already needs a full Jira client, and record mode reaching the same
/// `run_db_path` override without a second, differently-lenient config-load
/// path is simpler than branching the loading strategy per mode. The
/// tradeoff is that `tm ticket audit --record` (which itself never touches
/// Jira) still requires valid Jira config to run.
///
/// Read mode degrades a runs-DB open failure to `Last audit: unavailable
/// (...)` rather than failing the command (see
/// [`tskmstr::cli::ticket::AuditStoreStatus`]); record mode propagates the
/// same failure as a hard error, since persisting the verdict is the whole
/// point of that mode.
fn run_ticket_audit(
    key: String,
    record: Option<tskmstr::cli::AuditVerdict>,
    notes: Option<String>,
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = config::load(paths)?;
    let db_path = run_db_path_from_config(&config);
    let scope = tskmstr::config::BackendIdentity::from_config(&config).scope();
    let mut stdout = std::io::stdout();
    let runner = agent_runner_for(&config);
    let session_env =
        tskmstr::runs::session::SessionEnv::from_process_env(&runner.session_env_vars());
    let sessions_dir = tskmstr::runs::session::sessions_dir_from_process_env();

    match record {
        Some(verdict) => {
            let store = tskmstr::runs::RunStore::open(&db_path)?;
            tskmstr::cli::ticket::audit_record(
                &store,
                &scope,
                &key,
                verdict.as_str(),
                notes.as_deref(),
                &session_env,
                &sessions_dir,
                runner,
                &mut stdout,
            )?;
        }
        None => {
            let jira = ticket_provider_for(&config, keychain, env_token)?;
            // `AuditStoreStatus::Open` borrows `store`, so the store itself
            // has to live in this match's success arm rather than being
            // built into a `status` variable up front and dropped early.
            match tskmstr::runs::RunStore::open(&db_path) {
                Ok(store) => {
                    let status = tskmstr::cli::ticket::AuditStoreStatus::Open(&store);
                    tskmstr::cli::ticket::audit_read(
                        jira.as_ref(),
                        &status,
                        &scope,
                        &key,
                        &session_env,
                        &sessions_dir,
                        runner,
                        &mut stdout,
                    )?;
                }
                Err(err) => {
                    let status =
                        tskmstr::cli::ticket::AuditStoreStatus::Unavailable(err.to_string());
                    tskmstr::cli::ticket::audit_read(
                        jira.as_ref(),
                        &status,
                        &scope,
                        &key,
                        &session_env,
                        &sessions_dir,
                        runner,
                        &mut stdout,
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// `tm ticket retro <KEY> (--clean|--defect --severity <SEVERITY>) [--note
/// <TEXT>]`: persist a shipped-ticket retro verdict.
///
/// `clap`'s `retro_verdict` `ArgGroup` on [`TicketCmd::Retro`] guarantees
/// `clean` is `true` xor `--defect` was given, so `clean` alone is enough to
/// pick the verdict here. Loads config strictly via [`config::load`] purely
/// to resolve `run_db_path` (same tradeoff [`run_ticket_audit`] documents:
/// this command never touches Jira, but still needs a valid config file to
/// run), then opens the runs DB and delegates to
/// [`tskmstr::cli::ticket::retro`], which does the actual validation and
/// persistence.
///
/// Once the verdict is recorded, a `--defect` retro goes on to
/// [`tskmstr::cli::ticket::offer_defect_session`] (GitHub issue #227),
/// which offers or starts the session that saves the lesson as a thatch
/// memory per `[work.retro] defect_session`. Its dependencies are built
/// only if it starts, by [`start_defect_retro_session`].
fn run_ticket_retro(
    key: String,
    clean: bool,
    severity: Option<tskmstr::cli::RetroSeverityArg>,
    note: Option<String>,
    paths: &ConfigPaths,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = config::load(paths)?;
    let db_path = run_db_path_from_config(&config);
    let scope = tskmstr::config::BackendIdentity::from_config(&config).scope();
    let store = tskmstr::runs::RunStore::open(&db_path)?;

    let verdict = if clean {
        tskmstr::runs::RetroVerdict::Clean
    } else {
        tskmstr::runs::RetroVerdict::Defect
    };
    let severity = severity.map(tskmstr::runs::RetroSeverity::from);

    let mut stdout = std::io::stdout();
    tskmstr::cli::ticket::retro(
        &store,
        &scope,
        &key,
        verdict,
        severity,
        note.as_deref(),
        &mut stdout,
    )?;

    // `retro` rejects a defect without a severity, so a defect has one here.
    let Some(severity) = severity else {
        return Ok(());
    };
    let key = key.to_uppercase();
    let mut start = |out: &mut dyn Write| {
        let pr_url = tskmstr::work::retro::ticket_pr_url(&store, &scope, &key);
        let retro = tskmstr::work::retro::DefectRetro {
            key: &key,
            severity,
            note: note.as_deref(),
            pr_url: pr_url.as_deref(),
        };
        start_defect_retro_session(&config, &store, &retro, out)
    };
    tskmstr::cli::ticket::offer_defect_session(
        verdict,
        &key,
        config.work.retro.defect_session,
        std::io::IsTerminal::is_terminal(&std::io::stdin()),
        &mut tskmstr::cli::RealPrompter,
        &mut start,
        &mut stdout,
    )?;
    Ok(())
}

/// Builds the real dependencies for, and starts,
/// [`tskmstr::work::retro::start_defect_session`] in the current
/// directory's repo checkout.
fn start_defect_retro_session(
    config: &Config,
    store: &tskmstr::runs::RunStore,
    retro: &tskmstr::work::retro::DefectRetro<'_>,
    out: &mut dyn Write,
) -> Result<(), tskmstr::work::retro::RetroSessionError> {
    use tskmstr::work::git::GitOps;

    let repo_root = ShellGitOps::new().repo_root(&std::env::current_dir()?)?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let state_dir = home.join(".local/state/tskmstr/work");
    let tmux = ShellTmuxOps::new();
    let clock = tskmstr::work::review_watch::SystemClock;
    let identity = tskmstr::config::BackendIdentity::from_config(config);
    let runner = agent_runner_for(config);
    with_admission(Some(config), runner, |admission| {
        let deps = tskmstr::work::retro::RetroSessionDeps {
            tmux: &tmux,
            runner,
            run_store: Some(store),
            identity: &identity,
            admission,
            model_defaults: tskmstr::work::model::ModelDefaults::from_config(config),
            retro_cfg: &config.work.retro,
            clock: &clock,
            state_dir: &state_dir,
            repo_root: &repo_root,
        };
        tskmstr::work::retro::start_defect_session(&deps, retro, out)
    })
}

/// Resolve the run database path from an already-loaded [`Config`]: the
/// configured `run_db_path` if set, otherwise the XDG default. Shares the
/// XDG-fallback logic with [`resolve_run_db_path`], which additionally
/// tolerates a missing/invalid config file.
fn run_db_path_from_config(config: &Config) -> PathBuf {
    match &config.run_db_path {
        Some(path) => PathBuf::from(path),
        None => default_xdg_run_db_path(),
    }
}

/// The XDG-derived default run database path: `$XDG_DATA_HOME/tskmstr/runs.db`
/// when set, otherwise `~/.local/share/tskmstr/runs.db`.
fn default_xdg_run_db_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    tskmstr::runs::default_db_path(&home, xdg_data_home.as_deref())
}

/// Live lane runs in this config's scope, for `tm ready`'s waiting-on-blocker
/// decision. Best-effort: an unreadable run store just means no blocker reads
/// as in flight (it shows as blocked instead), never a failed `tm ready`.
fn ready_in_flight(config: &Config) -> tskmstr::blocker_stacking::InFlight {
    let scope = tskmstr::config::BackendIdentity::from_config(config).scope();
    tskmstr::runs::RunStore::open(&run_db_path_from_config(config))
        .and_then(|store| store.list_runs_filtered(Some(&scope), Some("lane")))
        .map(|runs| tskmstr::blocker_stacking::in_flight_lanes(&runs))
        .unwrap_or_default()
}

/// The base branches `tm ready` checks a closed blocker PR's head against
/// (GitHub issue #168): every configured lane's `base_branch`, or `dir`'s
/// `origin/HEAD` when no lane sets one. Pass to
/// [`tskmstr::blocker_stacking::BaseContainment::new`].
fn ready_lane_bases(
    config: &Config,
    git: &dyn tskmstr::work::git::GitOps,
    dir: &Path,
) -> Vec<String> {
    let bases: Vec<String> = config
        .work
        .lanes
        .values()
        .filter_map(|lane| lane.base_branch.clone())
        .collect();
    if !bases.is_empty() {
        return bases;
    }
    git.default_base(dir).into_iter().collect()
}

/// The runs DB `tm ready`'s audit gate reads, opened only when `[ready]
/// require_audit` is on (`None` when it's off). Pass to [`ready_audit_gate`],
/// which borrows it.
fn open_ready_audit_store(
    config: &Config,
) -> Option<Result<tskmstr::runs::RunStore, tskmstr::runs::RunStoreError>> {
    config
        .require_audit
        .then(|| tskmstr::runs::RunStore::open(&run_db_path_from_config(config)))
}

/// `tm ready`'s audit gate (GitHub issue #112) over the store
/// [`open_ready_audit_store`] opened. A store that failed to open fails the
/// gate closed rather than failing `tm ready` itself.
fn ready_audit_gate<'a>(
    config: &Config,
    store: &'a Option<Result<tskmstr::runs::RunStore, tskmstr::runs::RunStoreError>>,
) -> tskmstr::cli::ready::AuditGate<'a> {
    match store {
        None => tskmstr::cli::ready::AuditGate::Off,
        Some(Ok(store)) => tskmstr::cli::ready::AuditGate::Store {
            store,
            scope: tskmstr::config::BackendIdentity::from_config(config).scope(),
        },
        Some(Err(err)) => tskmstr::cli::ready::AuditGate::Unavailable(err.to_string()),
    }
}

/// Builds the real [`tskmstr::cli::ready::ReadyContext`] (a `gh` client,
/// the lane-base containment check, the audit gate, the in-flight runs and
/// the parent-epic lookup) over `jira` and runs `f` with it. Shared by
/// `tm ready` and `tm work run --unattended`'s ready gate (GitHub issue
/// #254) so both make the same decision.
fn with_ready_context<R>(
    config: &Config,
    jira: &dyn TicketProvider,
    f: impl FnOnce(&tskmstr::cli::ready::ReadyContext<'_>) -> R,
) -> R {
    let gh = ShellGhCli::new();
    let git = ShellGitOps::new();
    let cwd = std::env::current_dir().unwrap_or_default();
    let containment = tskmstr::blocker_stacking::BaseContainment::new(
        &git,
        &cwd,
        ready_lane_bases(config, &git, &cwd),
    );
    let audit_store = open_ready_audit_store(config);
    let ctx = tskmstr::cli::ready::ReadyContext {
        jira,
        gh: &gh,
        review_bots: &config.review_bots,
        in_flight: ready_in_flight(config),
        in_base: &|sha| containment.contains(sha),
        audit: ready_audit_gate(config, &audit_store),
        epics: tskmstr::blocker_stacking::ParentEpics::from_provider(
            jira,
            config.inherit_epic_blockers,
        ),
    };
    f(&ctx)
}

/// `tm ready` (no key): needs a Jira client + config, same as the
/// `TicketCmd::Transition` arm above, plus a `gh` client and the configured
/// `review_bots` for the best-effort bot-findings/stackability annotations
/// both forms now carry (see [`tskmstr::cli::ready::ReadyContext`]). `json`
/// selects [`tskmstr::cli::ready::list_json`] over the text listing. `tm
/// ready <KEY>` is special-cased in `main` as [`run_ready_check`] instead —
/// see its doc comment for why.
fn run_ready(
    key: Option<String>,
    json: bool,
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    debug_assert!(
        key.is_none(),
        "tm ready <KEY> is handled by run_ready_check"
    );
    let config = config::load(paths)?;
    let jira = ticket_provider_for(&config, keychain, env_token)?;
    let mut stdout = std::io::stdout();
    with_ready_context(&config, jira.as_ref(), |ctx| {
        if json {
            tskmstr::cli::ready::list_json(ctx, &mut stdout)
        } else {
            tskmstr::cli::ready::list(ctx, &mut stdout)
        }
    })?;
    Ok(())
}

/// `tm graph [EPIC]`: build the configured backend's provider and run
/// [`tskmstr::cli::graph::run`] against stdout and stderr. `json`,
/// `mermaid`, and `html` pick the output format (clap keeps them
/// exclusive); none means text.
fn run_graph(
    epic: Option<String>,
    json: bool,
    mermaid: bool,
    html: bool,
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = config::load(paths)?;
    let provider = ticket_provider_for(&config, keychain, env_token)?;
    let identity = tskmstr::config::BackendIdentity::from_config(&config);
    let format = if json {
        tskmstr::cli::graph::GraphFormat::Json
    } else if mermaid {
        tskmstr::cli::graph::GraphFormat::Mermaid
    } else if html {
        tskmstr::cli::graph::GraphFormat::Html
    } else {
        tskmstr::cli::graph::GraphFormat::Text
    };
    tskmstr::cli::graph::run(
        provider.as_ref(),
        &identity,
        &config.default_project_key,
        epic.as_deref(),
        format,
        unix_now(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )?;
    Ok(())
}

/// Exit code for `tm ready <KEY>` reporting a ticket **stackable**: exactly
/// one unmerged direct blocker, with an open PR to build on (see
/// [`tskmstr::cli::ready::ReadyOutcome::Stackable`]) — distinct from `0`
/// (ready) and `1` (blocked, or any other error) so an autonomous agent can
/// branch on "safe to proceed by stacking" without parsing stdout. Chosen to
/// avoid `2`, already used by `tm pr watch`'s `GaveUp` outcome, even though
/// exit codes are scoped per-command — picking a different value keeps the
/// two commands' schemes easy to tell apart at a glance. Documented in
/// README.md's `tm ready` section.
const READY_EXIT_STACKABLE: u8 = 3;

/// Exit code for `tm ready <KEY>` reporting a ticket that would be ready or
/// stackable but fails the audit gate (see
/// [`tskmstr::cli::ready::ReadyCliError::NotAudited`], GitHub issue #112) —
/// distinct from `1` (blocked) so an autonomous agent can tell "needs a
/// human to audit it" from "wait for a blocker". Documented in README.md's
/// `tm ready` section.
const READY_EXIT_NOT_AUDITED: u8 = 4;

/// `tm ready <KEY>`: build real dependencies and run
/// [`tskmstr::cli::ready::check`], mapping its
/// [`tskmstr::cli::ready::ReadyOutcome`] to an exit code (`0` ready, `3`
/// stackable, `4` not audited, `1` blocked or any other error) — see
/// [`READY_EXIT_STACKABLE`]'s doc comment for why this needs its own
/// scheme rather than `dispatch`'s uniform 0/1.
fn run_ready_check(key: String) -> ExitCode {
    let paths = default_config_paths();
    let env_token = std::env::var("JIRA_API_TOKEN").ok();
    let keychain = MacosKeychain::new();

    let config = match config::load(&paths) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let jira = match ticket_provider_for(&config, &keychain, env_token) {
        Ok(jira) => jira,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let mut stdout = std::io::stdout();

    let outcome = with_ready_context(&config, jira.as_ref(), |ctx| {
        tskmstr::cli::ready::check(ctx, &key, &mut stdout)
    });
    match outcome {
        Ok(tskmstr::cli::ready::ReadyOutcome::Ready) => ExitCode::SUCCESS,
        Ok(tskmstr::cli::ready::ReadyOutcome::Stackable) => ExitCode::from(READY_EXIT_STACKABLE),
        Err(err @ tskmstr::cli::ready::ReadyCliError::NotAudited { .. }) => {
            eprintln!("{err}");
            ExitCode::from(READY_EXIT_NOT_AUDITED)
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

/// Exit code for `tm merge <KEY>` reporting that a conflict-resolution
/// session never resolved (see
/// [`tskmstr::work::merge::MergeFlowOutcome::ConflictsHandedBack`]): the
/// rebase is left in progress on disk and the caller should attach to
/// finish it by hand. Also used when the PR's checks were still running at
/// the timeout ([`tskmstr::work::merge::MergeFlowOutcome::ChecksPending`]):
/// the ticket is handed back the same way, to rerun later — distinct from `0` (merged) and `1` (any other
/// error) so an autonomous agent can branch on "needs a human" without
/// parsing stdout. Exit codes are scoped per-command: `tm pr watch` and `tm
/// check` also use `2`, for their own distinct meanings unrelated to this
/// one.
const MERGE_EXIT_CONFLICTS: u8 = 2;

/// `tm merge --queue KEY...` / `--unqueue KEY...` (GitHub issue #247):
/// adds the keys to, or removes them from, the current repo's merge queue.
/// Exits 1 outside a tskmstr repo, on a store failure, or when `--unqueue`
/// named a ticket that was not queued.
fn run_merge_queue_cmd(keys: &[String], unqueue: bool) -> ExitCode {
    let Some(repo) = dispatch_current_repo() else {
        eprintln!("not in a tskmstr repo: run `tm merge --queue` inside the repo");
        return ExitCode::FAILURE;
    };
    let result = tskmstr::runs::RunStore::open(&resolve_run_db_path())
        .map_err(tskmstr::cli::dispatch::DispatchCliError::from)
        .and_then(|store| {
            let mut stdout = std::io::stdout();
            if unqueue {
                tskmstr::cli::merge_queue::unqueue(&store, &repo.scope, keys, &mut stdout)
            } else {
                tskmstr::cli::merge_queue::queue(&store, &repo, keys, &mut stdout).map(|()| true)
            }
        });
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

/// The keys of `epic`'s child tickets, for the automerge sweep's merge
/// epic (GitHub issue #247).
fn epic_ticket_keys(
    provider: &dyn tskmstr::ticketing::provider::TicketProvider,
    epic: &str,
) -> Result<Vec<String>, String> {
    provider
        .children(epic)
        .map(|issues| issues.into_iter().map(|issue| issue.key).collect())
        .map_err(|err| err.to_string())
}

/// `tm merge <KEY>`: build real dependencies and run
/// [`tskmstr::work::merge::run_merge`], mapping its
/// [`tskmstr::work::merge::MergeFlowOutcome`] to an exit code (`0` merged,
/// `2` conflicts or pending checks handed back — see [`MERGE_EXIT_CONFLICTS`]'s doc comment
/// — `1` any other error) rather than `dispatch`'s uniform 0/1.
///
/// With `auto_merge_run` (the automerge sweep's detached launch, GitHub
/// issue #243), `keys` must be one key, and the outcome also ends that run
/// row through [`tskmstr::work::auto_merge::finish`].
///
/// With two or more `keys`, runs [`tskmstr::work::merge::run_merge_batch`]
/// instead (or [`tskmstr::work::merge::run_planned_merge_batch`] over the
/// plan the parent offer below already printed) and exits with
/// [`tskmstr::work::merge::BatchMergeReport::exit_code`] (same three
/// codes; a failure outranks a hand-back). A single key always takes the
/// unchanged `run_merge` path.
///
/// Before either path, `parents` decides whether each PR's open stacked
/// parents join the merge (GitHub issue #273, see
/// [`tskmstr::work::merge::resolve_merge_plan`]). Accepted parents can turn
/// one key into a batch.
fn run_merge_cmd(
    keys: Vec<String>,
    allow_red_base: bool,
    auto_merge_run: Option<i64>,
    parents: tskmstr::work::merge::ParentChoice,
) -> ExitCode {
    if auto_merge_run.is_some() && keys.len() != 1 {
        eprintln!("--auto-merge-run takes exactly one ticket key");
        return ExitCode::FAILURE;
    }
    let paths = default_config_paths();
    let env_token = std::env::var("JIRA_API_TOKEN").ok();
    let keychain = MacosKeychain::new();

    let (config, jira, gh) = match build_ticketing_deps(&paths, &keychain, env_token) {
        Ok(deps) => deps,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };

    let run_db_path = run_db_path_from_config(&config);
    let run_store = match tskmstr::runs::RunStore::open(&run_db_path) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let cwd = match std::env::current_dir() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));

    let git = ShellGitOps::new();
    let tmux = ShellTmuxOps::new();
    let clock = tskmstr::work::review_watch::SystemClock;
    let sleeper = tskmstr::work::review_watch::RealSleeper;
    let identity = tskmstr::config::BackendIdentity::from_config(&config);
    let state_dir = home.join(".local/state/tskmstr/work");
    let sessions_dir = tskmstr::runs::session::sessions_dir_from_process_env();

    let runner = agent_runner_for(&config);
    with_admission(Some(&config), runner, |admission| {
        let deps = tskmstr::work::merge::MergeDeps {
            git: &git,
            gh: &gh,
            tmux: &tmux,
            jira: jira.as_ref(),
            runner,
            run_store: Some(&run_store),
            clock: &clock,
            sleeper: &sleeper,
            cwd: &cwd,
            home: &home,
            identity: &identity,
            lanes: &config.work.lanes,
            merge_cfg: &config.work.merge,
            admission,
            model_defaults: tskmstr::work::model::ModelDefaults::from_config(&config),
            status_on_merge: config.status_on_merge.as_deref(),
            state_dir: &state_dir,
            sessions_dir: &sessions_dir,
            kill_pid: &tskmstr::runs::pid::kill_pid,
            allow_red_base,
            run_verify: &tskmstr::work::merge::run_verify_command,
        };
        let mut stdout = std::io::stdout();

        // Offer each PR's open stacked parents first (GitHub issue #273).
        // The automerge sweep's headless run never does: it passes
        // `ParentChoice::Without`, and its merge still switches a PR off
        // an already-merged parent's branch.
        let batch_exit = |result: Result<_, tskmstr::work::merge::MergeError>| match result {
            Ok(report) => {
                ExitCode::from(tskmstr::work::merge::BatchMergeReport::exit_code(&report))
            }
            Err(err) => {
                eprintln!("{err}");
                ExitCode::FAILURE
            }
        };
        let key = if parents == tskmstr::work::merge::ParentChoice::Without {
            match keys.as_slice() {
                [key] => key.clone(),
                _ => {
                    return batch_exit(tskmstr::work::merge::run_merge_batch(
                        &deps,
                        &keys,
                        &mut stdout,
                    ));
                }
            }
        } else {
            let mut ask = ask_merge_parents;
            let ask: Option<&mut tskmstr::work::merge::ParentPrompt<'_>> =
                std::io::IsTerminal::is_terminal(&std::io::stdin()).then_some(&mut ask);
            let steps = match tskmstr::work::merge::resolve_merge_plan(
                &deps,
                &keys,
                parents,
                ask,
                &mut stdout,
            ) {
                Ok(steps) => steps,
                Err(err) => {
                    eprintln!("{err}");
                    return ExitCode::FAILURE;
                }
            };
            // The resolved plan is already printed; the batch reuses it
            // rather than listing PRs and printing it a second time.
            match steps.as_slice() {
                [step] => step.key.clone(),
                _ => {
                    return batch_exit(tskmstr::work::merge::run_planned_merge_batch(
                        &deps,
                        &steps,
                        &mut stdout,
                    ));
                }
            }
        };

        let result = tskmstr::work::merge::run_merge(&deps, &key, &mut stdout);
        if let Some(run_id) = auto_merge_run {
            let reported = result.as_ref().copied().map_err(ToString::to_string);
            if let Err(err) = tskmstr::work::auto_merge::finish(&run_store, run_id, &reported) {
                eprintln!("could not record the automerge outcome on run {run_id}: {err}");
            }
        }
        match result {
            Ok(tskmstr::work::merge::MergeFlowOutcome::Merged) => ExitCode::SUCCESS,
            Ok(tskmstr::work::merge::MergeFlowOutcome::ConflictsHandedBack) => {
                eprintln!(
                    "conflicts handed back for {key}: resolve in the merge tmux window, then rerun `tm merge {key}`"
                );
                ExitCode::from(MERGE_EXIT_CONFLICTS)
            }
            Ok(tskmstr::work::merge::MergeFlowOutcome::ChecksPending) => {
                eprintln!(
                    "checks still running for {key}: not merged; rerun `tm merge {key}` once they finish"
                );
                ExitCode::from(MERGE_EXIT_CONFLICTS)
            }
            Err(err) => {
                eprintln!("{err}");
                ExitCode::FAILURE
            }
        }
    })
}

/// Asks on the terminal whether `tm merge` should also merge `parents`
/// (GitHub issue #273); `y` or `yes` accepts, anything else declines.
fn ask_merge_parents(parents: &[tskmstr::work::stack::StackPr]) -> bool {
    use std::io::Write as _;
    let noun = if parents.len() == 1 { "it" } else { "them" };
    print!("Merge {noun} first, so every PR lands on the default branch? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Exit code for `tm review fix <KEY>` reporting that `vdiff` captured no
/// review comments for the ticket's worktree (see
/// [`tskmstr::cli::review::FixOutcome::NoComments`]) — distinct from `0`
/// (dispatched) and `1` (any error, or a `--fg` run that finished failed) so
/// an autonomous agent can branch on "nothing to fix yet" without parsing
/// stdout. Exit codes are scoped per-command, so reusing
/// [`READY_EXIT_STACKABLE`]'s value here (rather than picking a fresh one)
/// is fine — the two commands share nothing that would make the overlap
/// confusing.
const REVIEW_FIX_EXIT_NO_COMMENTS: u8 = 3;

/// `tm review fix <KEY> [--fg]`: build real dependencies and run
/// [`tskmstr::cli::review::fix`], mapping its
/// [`tskmstr::cli::review::FixOutcome`] to an exit code (`0` dispatched/
/// completed successfully, `3` no comments captured, `1` any other error or
/// a `--fg` run that finished failed) — see
/// [`REVIEW_FIX_EXIT_NO_COMMENTS`]'s doc comment for why this needs its own
/// scheme rather than `dispatch`'s uniform 0/1.
fn run_review_fix(key: String, dispatch: Dispatch) -> ExitCode {
    let result = with_review_deps(|deps, run_paths, _config| {
        let mut stdout = std::io::stdout();
        tskmstr::cli::review::fix(
            deps,
            run_paths,
            &key,
            dispatch,
            tskmstr::work::admission::LaunchOrigin::Human,
            &mut stdout,
        )
    });
    match result {
        Ok(Ok(tskmstr::cli::review::FixOutcome::Dispatched { succeeded: true })) => {
            ExitCode::SUCCESS
        }
        Ok(Ok(tskmstr::cli::review::FixOutcome::Dispatched { succeeded: false })) => {
            ExitCode::FAILURE
        }
        Ok(Ok(tskmstr::cli::review::FixOutcome::NoComments)) => {
            eprintln!("No comments captured for {key}'s worktree — nothing to fix yet.");
            ExitCode::from(REVIEW_FIX_EXIT_NO_COMMENTS)
        }
        Ok(Err(err)) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

/// `tm review auto <KEY> [--foreground]` (GitHub issue #124): build real
/// dependencies and run [`tskmstr::cli::review::auto`] with the invoking
/// repo's `[work.auto_review]` settings (defaults when config can't load).
fn run_review_auto(key: String, foreground: bool) -> Result<(), Box<dyn std::error::Error>> {
    with_review_deps(|deps, run_paths, config| {
        let default_cfg = tskmstr::config::AutoReviewConfig::default();
        let cfg = config.map_or(&default_cfg, |c| &c.work.auto_review);
        let max_fix_rounds = config.map_or(tskmstr::config::DEFAULT_MAX_FIX_ROUNDS, |c| {
            c.dispatch.max_fix_rounds
        });
        let mut stdout = std::io::stdout();
        let review_bots = config.map_or(&[][..], |c| &c.review_bots[..]);
        tskmstr::cli::review::auto(
            deps,
            run_paths,
            cfg,
            max_fix_rounds,
            review_bots,
            &key,
            foreground,
            &mut stdout,
        )
        .map(|_| ())
    })??;
    Ok(())
}

/// `tm review import <KEY> [--fix]` (GitHub issue #120): build real
/// dependencies and run [`tskmstr::cli::review::import`] with the invoking
/// repo's `review_bots`, `[dispatch] max_fix_rounds` and `[review]
/// resolve_imported` (defaults when config can't load).
fn run_review_import(key: String, fix: bool) -> Result<(), Box<dyn std::error::Error>> {
    with_review_deps(|deps, run_paths, config| {
        let default_bots = vec!["cursor[bot]".to_string()];
        let settings = tskmstr::cli::review::ImportSettings {
            review_bots: config.map_or(&default_bots, |c| &c.review_bots),
            max_fix_rounds: config.map_or(tskmstr::config::DEFAULT_MAX_FIX_ROUNDS, |c| {
                c.dispatch.max_fix_rounds
            }),
            resolve_imported: config.is_some_and(|c| c.review.resolve_imported),
        };
        let mut stdout = std::io::stdout();
        tskmstr::cli::review::import(deps, run_paths, &settings, &key, fix, &mut stdout).map(|_| ())
    })??;
    Ok(())
}

/// `tm review ci-fix <KEY> [--unattended]` (GitHub issue #226): build real
/// dependencies and run [`tskmstr::cli::review::ci_fix`].
fn run_review_ci_fix(key: String, unattended: bool) -> Result<(), Box<dyn std::error::Error>> {
    with_review_deps(|deps, run_paths, _config| {
        let mut stdout = std::io::stdout();
        tskmstr::cli::review::ci_fix(deps, run_paths, &key, unattended, &mut stdout).map(|_| ())
    })??;
    Ok(())
}

/// Builds the real [`tskmstr::cli::review::ReviewFixDeps`] every `tm
/// review` subcommand shares, and hands them to `f` with the run paths and
/// the leniently loaded config.
///
/// # Errors
///
/// A rendered error if the run store or the current executable can't be
/// resolved.
fn with_review_deps<T>(
    f: impl FnOnce(
        &tskmstr::cli::review::ReviewFixDeps<'_>,
        &tskmstr::work::run::RunLanePaths,
        Option<&tskmstr::config::Config>,
    ) -> T,
) -> Result<T, String> {
    let run_db_path = resolve_run_db_path();
    let run_store = tskmstr::runs::RunStore::open(&run_db_path).map_err(|e| e.to_string())?;
    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));

    let git = ShellGitOps::new();
    let gh = ShellGhCli::new();
    let spawner = tskmstr::work::runner::StdProcessSpawner;
    let vdiff = tskmstr::work::vdiff::ShellVdiffOps::new();
    let tmux = ShellTmuxOps::new();
    let detach = tskmstr::work::detach::RealDetachSpawner;
    let clock = tskmstr::work::run::SystemClock;

    let run_paths = tskmstr::work::run::RunLanePaths {
        home: home.clone(),
        state_dir: home.join(".local/state/tskmstr/work"),
        hooks_deploy_dir: home.join(".local/share/tskmstr/hooks"),
    };
    // Lenient, like `resolve_run_db_path`: a fix pass must still dispatch on
    // a machine whose ticket config can't load; the placeholder identity
    // just degrades the session name to an unscoped slug.
    let full_config = config::load(&default_config_paths()).ok();
    let backend_identity = backend_identity_or_placeholder(full_config.as_ref());
    let runner = agent_runner_or_default(full_config.as_ref());
    Ok(with_admission(full_config.as_ref(), runner, |admission| {
        let deps = tskmstr::cli::review::ReviewFixDeps {
            git: &git,
            gh: &gh,
            spawner: &spawner,
            run_store: &run_store,
            clock: &clock,
            vdiff: &vdiff,
            detach: &detach,
            current_exe: &current_exe,
            run_db_path: &run_db_path,
            tmux: &tmux,
            backend_identity: &backend_identity,
            runner,
            config: full_config.as_ref(),
            admission,
            sleeper: &tskmstr::work::review_watch::RealSleeper,
        };
        f(&deps, &run_paths, full_config.as_ref())
    }))
}

/// Production memory and usage admission (GitHub issue #149) for launches
/// of `runner`: the loaded config's `[work]` memory and `[agent.<runner>]`
/// usage settings (the defaults with no config), a
/// [`tskmstr::work::admission::SpawnUsageProber`], and the kernel's memory
/// pressure. The configured models the prober resolves its model from are
/// leaked: they live as long as the process does anyway.
fn owned_admission(
    config: Option<&tskmstr::config::Config>,
    runner: &'static dyn tskmstr::agent::AgentRunner,
) -> tskmstr::work::admission::OwnedAdmission {
    let models: &'static tskmstr::config::ModelsConfig = Box::leak(Box::new(
        config.map(|c| c.models.clone()).unwrap_or_default(),
    ));
    tskmstr::work::admission::OwnedAdmission {
        memory: config.map(|c| c.work.memory.clone()).unwrap_or_default(),
        usage: config.map(|c| c.usage.clone()).unwrap_or_default(),
        prober: Box::new(tskmstr::work::admission::SpawnUsageProber {
            runners: vec![runner],
            models,
            spawner: &tskmstr::work::runner::StdProcessSpawner,
        }),
        pressure: tskmstr::runs::footprint::memory_pressure,
    }
}

/// Runs `f` with [`owned_admission`]'s admission for launches of `runner`.
fn with_admission<T>(
    config: Option<&tskmstr::config::Config>,
    runner: &'static dyn tskmstr::agent::AgentRunner,
    f: impl FnOnce(tskmstr::work::admission::AdmissionDeps<'_>) -> T,
) -> T {
    let owned = owned_admission(config, runner);
    f(owned.deps())
}

/// Dispatch `tm runs`, `tm runs start`, and `tm runs finish`.
///
/// Deliberately doesn't go through [`build_ticketing_deps`]/[`config::load`]
/// in the strict (error-if-missing) sense: `tm runs` must work on a machine
/// with no Jira config at all, so config loading here is best-effort (see
/// [`resolve_run_db_path`]).
fn run_runs(
    kind: Option<String>,
    by_outcome: bool,
    by_retro: bool,
    cmd: Option<RunsCmd>,
) -> Result<(), Box<dyn std::error::Error>> {
    let db_path = resolve_run_db_path();
    let store = tskmstr::runs::RunStore::open(&db_path)?;
    let mut stdout = std::io::stdout();
    // Same lenient stance as `resolve_run_db_path`: ticket-keyed lookups
    // scope to the invoking repo when its config loads (GitHub issue #10),
    // and fall back to unscoped — the pre-#10 behavior — when it doesn't,
    // so `tm runs` still works on a machine with no config at all.
    let full_config = config::load(&default_config_paths()).ok();
    let scope = full_config
        .as_ref()
        .map(|cfg| tskmstr::config::BackendIdentity::from_config(cfg).scope());
    let scope = scope.as_deref();

    match cmd {
        None if by_outcome => {
            tskmstr::cli::runs::list_by_outcome(&store, kind.as_deref(), &mut stdout)?
        }
        None if by_retro => {
            tskmstr::cli::runs::list_by_retro(&store, kind.as_deref(), &mut stdout)?
        }
        None => tskmstr::cli::runs::list(
            &store,
            kind.as_deref(),
            &tskmstr::runs::footprint::tree_footprint,
            &mut stdout,
        )?,
        Some(RunsCmd::Start {
            ticket,
            lane,
            worktree,
            branch,
            pid,
            kind,
        }) => {
            // A run row must name its project (GitHub issue #263); with no
            // config there is none to name.
            let scope = scope.ok_or("tm runs start needs a loadable tm config to scope the run")?;
            let params = tskmstr::runs::StartRun {
                ticket,
                scope: scope.to_string(),
                lane,
                worktree,
                branch,
                pid,
                kind,
                log_path: None,
            };
            tskmstr::cli::runs::start(&store, &params, &mut stdout)?;
        }
        Some(RunsCmd::Finish {
            run_id,
            status,
            exit_code,
            session_id,
            cost_usd,
            num_turns,
            blocker,
            pr_url,
            transcript,
            model_usage,
            findings_count,
            force,
            if_running,
            if_kind,
            keep_status,
        }) => {
            let outcome = tskmstr::runs::FinishRun {
                status: status.into(),
                exit_code,
                session_id,
                cost_usd,
                num_turns,
                blocker,
                pr_url,
                transcript,
                model_usage,
                findings_count,
            };
            tskmstr::cli::runs::finish(
                &store,
                run_id,
                &outcome,
                force,
                &tskmstr::cli::runs::FinishGuard {
                    if_running,
                    if_kind,
                    keep_status,
                },
                agent_runner_or_default(full_config.as_ref()),
                &mut stdout,
            )?;
        }
        Some(RunsCmd::Event {
            run_id,
            kind,
            detail,
        }) => {
            tskmstr::cli::runs::event(
                &store,
                run_id,
                &tskmstr::runs::footprint::tree_footprint,
                &kind,
                detail.as_deref(),
                &mut stdout,
            )?;
        }
        Some(RunsCmd::KillSafety { session }) => {
            tskmstr::cli::runs::kill_safety(
                &store,
                &tskmstr::work::tmux::ShellTmuxOps,
                &ShellGhCli::new(),
                &tskmstr::runs::pid::pid_alive,
                &session,
                &mut stdout,
            )?;
        }
        Some(RunsCmd::Reap { stale_after }) => {
            let session_alive =
                tskmstr::work::tmux::session_alive_probe(&tskmstr::work::tmux::ShellTmuxOps);
            tskmstr::cli::runs::reap(
                &store,
                stale_after,
                &tskmstr::runs::pid::pid_alive,
                &session_alive,
                &mut stdout,
            )?;
            // Idle hibernation (GitHub issue #64) rides along with every
            // reap. No loadable config still gets the default threshold.
            let idle_mins = full_config
                .as_ref()
                .map_or(tskmstr::config::DEFAULT_IDLE_HIBERNATE_MINS, |cfg| {
                    cfg.work.idle_hibernate_mins
                });
            tskmstr::cli::runs::hibernate_idle(
                &store,
                &tskmstr::work::tmux::ShellTmuxOps,
                idle_mins,
                &tskmstr::runs::pid::pid_alive,
                &tskmstr::runs::pid::kill_pid,
                &mut stdout,
            )?;
        }
        Some(RunsCmd::Show { ticket, json, kind }) => {
            tskmstr::cli::runs::show(
                &store,
                scope,
                &ticket,
                kind.as_deref(),
                json,
                agent_runner_or_default(full_config.as_ref()),
                &mut stdout,
            )?;
        }
        Some(RunsCmd::Scrollback { ticket, window }) => {
            tskmstr::cli::runs::scrollback(&store, scope, &ticket, window.as_deref(), &mut stdout)?;
        }
        Some(RunsCmd::Resume { ticket }) => {
            let mut stderr = std::io::stderr();
            tskmstr::cli::runs::resume(
                &store,
                scope,
                &ticket,
                agent_runner_or_default(full_config.as_ref()),
                &mut stdout,
                &mut stderr,
            )?;
        }
        Some(RunsCmd::Reopen {
            ticket_or_id,
            kind,
            to,
        }) => {
            tskmstr::cli::runs::reopen(
                &store,
                scope,
                &ticket_or_id,
                kind.as_deref(),
                to.into(),
                &mut stdout,
            )?;
        }
        Some(RunsCmd::Register { kind, key }) => {
            // The env vars to read belong to the runner hosting this
            // session, which a routed lane records on its row; see
            // `hosting_runner`.
            let default_runner = agent_runner_or_default(full_config.as_ref());
            let session_run_id = tskmstr::runs::session::SessionEnv::from_process_env(
                &default_runner.session_env_vars(),
            )
            .session_run_id;
            let runner =
                tskmstr::runs::session::hosting_runner(&store, session_run_id, default_runner);
            let session_env =
                tskmstr::runs::session::SessionEnv::from_process_env(&runner.session_env_vars());
            let sessions_dir = tskmstr::runs::session::sessions_dir_from_process_env();
            tskmstr::cli::runs::register(&store, scope, &sessions_dir, &session_env, &kind, &key);
        }
        Some(RunsCmd::Watch) => {
            tskmstr::tui::event::run_watch(watch_deps(store, db_path, full_config.as_ref()))?;
        }
        Some(RunsCmd::Logs {
            ticket_or_id,
            kind,
            tail,
            follow,
            transcript,
        }) => {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("~"));
            // Read a run's transcript with the agent that recorded it, so a
            // claude run still renders under an opencode config; fall back
            // to the configured agent for rows with no recorded agent.
            let transcripts_for = |agent: Option<&str>| {
                agent
                    .and_then(AgentKind::parse)
                    .map(tskmstr::agent::routing::runner_for)
                    .unwrap_or_else(|| agent_runner_or_default(full_config.as_ref()))
                    .transcripts(&home)
            };
            let sleeper = tskmstr::work::review_watch::RealSleeper;
            tskmstr::cli::runs::logs(
                &store,
                scope,
                &home,
                &transcripts_for,
                &ticket_or_id,
                kind.as_deref(),
                tail,
                follow,
                transcript,
                &sleeper,
                &mut stdout,
            )?;
        }
    }
    Ok(())
}

/// Resolve the run database path: the configured `run_db_path` if config
/// loads and sets it, otherwise the XDG default.
///
/// Lenient by design: `tm runs` needs to work on machines with no Jira
/// config at all, so a missing or invalid config file is silently ignored
/// here rather than surfaced as an error (unlike every other command, which
/// requires config to load via [`config::load`]).
/// The local-only dependencies shared by `tm runs watch` and `tm overview`.
/// `config` is the invoking repo's config when it loads; both views stay
/// usable without one, like the rest of `tm runs`. `db_path` is where
/// `store` lives: the overview's and the runs board's load threads each
/// open their own connection there (GitHub issues #291 and #290).
fn watch_deps(
    store: tskmstr::runs::RunStore,
    db_path: PathBuf,
    config: Option<&Config>,
) -> tskmstr::tui::event::WatchDeps {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    tskmstr::tui::event::WatchDeps {
        store,
        runner: agent_runner_or_default(config),
        tmux: Box::new(tskmstr::work::tmux::ShellTmuxOps::new()),
        session_slug: config
            .map(|cfg| tskmstr::config::BackendIdentity::from_config(cfg).session_slug())
            .unwrap_or_default(),
        idle_hibernate_mins: config.map_or(tskmstr::config::DEFAULT_IDLE_HIBERNATE_MINS, |cfg| {
            cfg.work.idle_hibernate_mins
        }),
        kill_pid: tskmstr::runs::pid::kill_pid,
        launcher: Box::new(tskmstr::tui::launcher::RealLaneLauncher),
        memory: config
            .map(|cfg| cfg.work.memory.clone())
            .unwrap_or_default(),
        build_slots: config.and_then(|cfg| cfg.work.build_slots),
        build_slot_lock_dir: tskmstr::work::build_slots::root_dir(&home).join("locks"),
        agent_env: config
            .map(|cfg| cfg.work.agent_env.clone())
            .unwrap_or_default(),
        cpu_sampler: std::cell::RefCell::new(tskmstr::runs::cpu::CpuSampler::new()),
        home: std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("~")),
        repo_roots: repo_root_cache(),
        autopilot: autopilot_deps(config, Vec::new()),
        admission: owned_admission(config, agent_runner_or_default(config)),
        thatch: chat_reader(),
        runs_loader: Some(tskmstr::tui::runs_loader::RunsLoader::for_store(
            db_path.clone(),
        )),
        overview_loader: Some(tskmstr::tui::overview_loader::OverviewLoader::spawn(
            Box::new(move || {
                Ok(tskmstr::tui::overview_loader::OverviewSource {
                    store: tskmstr::runs::RunStore::open(&db_path)
                        .map_err(|err| err.to_string())?,
                    thatch: chat_reader(),
                    repo_roots: repo_root_cache(),
                })
            }),
        )),
    }
}

/// The watch views' worktree-to-repo-root lookup: `git rev-parse` in the
/// worktree, memoised, or `None` once the worktree is gone.
fn repo_root_cache() -> tskmstr::tui::event::RepoRootCache {
    tskmstr::tui::event::RepoRootCache::new(Box::new(|worktree| {
        use tskmstr::work::git::GitOps;
        worktree
            .is_dir()
            .then(|| {
                tskmstr::work::git::ShellGitOps::new()
                    .repo_root(worktree)
                    .ok()
            })
            .flatten()
    }))
}

/// The watch views' `thatch` runner for reading lane chat, with read
/// results cached for [`tskmstr::work::thatch_chat::CHAT_CACHE_TTL`].
fn chat_reader() -> Box<dyn tskmstr::work::thatch_chat::ThatchRunner> {
    Box::new(tskmstr::work::thatch_chat::CachedThatchRunner::new(
        Box::new(tskmstr::work::thatch_chat::ShellThatchRunner),
        tskmstr::work::thatch_chat::CHAT_CACHE_TTL,
    ))
}

/// The production [`tskmstr::work::autopilot::ScopeTicker`] (GitHub issue
/// #116): one `dispatch::tick` per call, with its dependencies built from
/// the target repo's own config, which is re-read every tick.
///
/// It lives on the host thread for the life of the view. It keeps one
/// ticket provider per repo root because the GitHub provider leaks a
/// run-store connection each time one is built (see
/// [`ticket_provider_for`]); building one per tick would leak a connection
/// a minute.
struct AutopilotTicker {
    env_token: Option<String>,
    home: PathBuf,
    providers: std::cell::RefCell<std::collections::HashMap<PathBuf, Box<dyn TicketProvider>>>,
}

impl tskmstr::work::autopilot::ScopeTicker for AutopilotTicker {
    fn tick(
        &self,
        target: &tskmstr::work::autopilot::AutopilotTarget,
    ) -> Result<tskmstr::work::dispatch::TickReport, String> {
        self.try_tick(target).map_err(|err| err.to_string())
    }
}

impl AutopilotTicker {
    fn try_tick(
        &self,
        target: &tskmstr::work::autopilot::AutopilotTarget,
    ) -> Result<tskmstr::work::dispatch::TickReport, Box<dyn std::error::Error>> {
        use tskmstr::work::dispatch;

        let config = config::load(&config::default_paths(&self.home, Some(&target.repo_root)))?;
        let identity = tskmstr::config::BackendIdentity::from_config(&config);
        let scope = identity.scope();
        if scope != target.scope {
            return Err(format!(
                "{} is configured for {scope}, not {}",
                target.repo_root.display(),
                target.scope
            )
            .into());
        }
        let db_path = run_db_path_from_config(&config);
        let store = tskmstr::runs::RunStore::open(&db_path)?;
        // `tick` reads the flag too, but checking first means a scope with
        // autopilot off never builds a ticket provider or touches the
        // keychain.
        if !store.autopilot_enabled(&scope)? {
            return Ok(dispatch::TickReport {
                skipped: Some(dispatch::Skip::Disabled),
                ..Default::default()
            });
        }

        let mut providers = self.providers.borrow_mut();
        let jira =
            match providers.entry(target.repo_root.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                    ticket_provider_for(&config, &MacosKeychain::new(), self.env_token.clone())?,
                ),
            };
        let gh = ShellGhCli::new();
        let git = ShellGitOps::new();
        let bases = ready_lane_bases(&config, &git, &target.repo_root);
        let containment =
            tskmstr::blocker_stacking::BaseContainment::new(&git, &target.repo_root, bases.clone());
        let audit_store = open_ready_audit_store(&config);
        let candidates = tskmstr::cli::ready::ReadyContext {
            jira: jira.as_ref(),
            gh: &gh,
            review_bots: &config.review_bots,
            in_flight: ready_in_flight(&config),
            in_base: &|sha| containment.contains(sha),
            audit: ready_audit_gate(&config, &audit_store),
            epics: tskmstr::blocker_stacking::ParentEpics::from_provider(
                jira.as_ref(),
                config.inherit_epic_blockers,
            ),
        };

        let (lane_names, _hidden) = tskmstr::config::compatible_lane_names(
            &identity,
            &config.work.lanes,
            &tskmstr::config::FsBackendIdentityResolver {
                home: self.home.clone(),
            },
        );
        let lanes: Vec<dispatch::LaneChoice> = lane_names
            .into_iter()
            .map(|name| dispatch::LaneChoice {
                repo: tskmstr::work::run::lane_repo_key(&name, &config.work.lanes[&name]),
                name,
            })
            .collect();
        let runners = tskmstr::cli::dispatch::unattended_runners(&config);
        let spawner = tskmstr::work::runner::StdProcessSpawner;
        let usage_prober = tskmstr::work::admission::SpawnUsageProber {
            runners: unattended_runner_impls(&config),
            models: &config.models,
            spawner: &spawner,
        };
        let launcher = dispatch::CommandLauncher {
            program: std::env::current_exe()?,
            cwd: target.repo_root.clone(),
        };
        let xdg_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let lock = dispatch::FileScopeLock {
            dir: dispatch::default_lock_dir(
                xdg_runtime_dir.as_deref(),
                db_path.parent().unwrap_or(Path::new(".")),
            ),
        };

        let ci_launcher = dispatch::CommandCiFixLauncher {
            program: launcher.program.clone(),
            cwd: target.repo_root.clone(),
            log_dir: dispatch::ci_fix_log_dir(&self.home),
            spawner: &tskmstr::work::detach::RealDetachSpawner,
        };
        let ci = tskmstr::work::ci_fix::SweepDeps {
            store: &store,
            gh: &gh,
            repo_dir: &target.repo_root,
            launcher: &ci_launcher,
        };
        let closed = tskmstr::work::closed_lanes::SweepDeps {
            store: &store,
            gh: &gh,
            repo_dir: &target.repo_root,
            stopper: tskmstr::work::closed_lanes::AgentStopper {
                tmux: &tskmstr::work::tmux::ShellTmuxOps,
                kill_pid: &tskmstr::runs::pid::kill_pid,
                pid_alive: &tskmstr::runs::pid::pid_alive,
            },
        };
        let merge_launcher = dispatch::CommandAutoMergeLauncher {
            program: launcher.program.clone(),
            cwd: target.repo_root.clone(),
            log_dir: dispatch::auto_merge_log_dir(&self.home),
            spawner: &tskmstr::work::detach::RealDetachSpawner,
        };
        let epic_tickets = |epic: &str| epic_ticket_keys(jira.as_ref(), epic);
        let merge = tskmstr::work::auto_merge::SweepDeps {
            store: &store,
            gh: &gh,
            repo_dir: &target.repo_root,
            launcher: &merge_launcher,
            epic_tickets: &epic_tickets,
        };
        let notifier = tskmstr::work::notify::DesktopNotifier::detect();
        let wake = tskmstr::work::chat_wake::WakeDeps {
            tmux: &tskmstr::work::tmux::ShellTmuxOps,
            thatch: &tskmstr::work::thatch_chat::ShellThatchRunner,
        };
        let deps = dispatch::TickDeps {
            store: &store,
            lock: &lock,
            candidates: &candidates,
            launcher: &launcher,
            memory_pressure: &tskmstr::runs::footprint::memory_pressure,
            usage_prober: &usage_prober,
            now: unix_now(),
            notifier: &notifier,
            ci: Some(&ci),
            base_watch: Some(&tskmstr::work::notify::BaseWatch {
                gh: &gh,
                repo_dir: &target.repo_root,
                bases: &bases,
            }),
            merge: Some(&merge),
            chat_wake: Some(&wake),
            closed_lanes: Some(&closed),
        };
        let cfg = dispatch::TickConfig {
            scope: &scope,
            max_lanes: config.dispatch.max_lanes,
            max_launches_per_day: config.dispatch.max_launches_per_day,
            max_fix_rounds: config.dispatch.max_fix_rounds,
            stall_notify_mins: config.dispatch.stall_notify_mins,
            fix_failing_ci: config.dispatch.fix_failing_ci,
            auto_merge: config.dispatch.auto_merge,
            wake_on_chat_mail: config.work.wake_on_chat_mail,
            lanes: &lanes,
            runners: &runners,
            memory: &config.work.memory,
            usage: &config.usage,
        };
        // As `tm dispatch tick` does; best-effort, with no terminal to
        // report to under the TUI.
        let _ = tskmstr::work::lane_await::revive_awaiters(
            &store,
            &scope,
            &tskmstr::work::detach::RealDetachSpawner,
            &launcher.program,
            &tskmstr::runs::pid::pid_alive,
        );
        Ok(dispatch::tick(&deps, &cfg)?)
    }
}

/// The autopilot host for a board or overview started with `config`
/// (GitHub issue #116): a host thread ticking every `[dispatch] tick_secs`,
/// already pointed at `targets`. No host without a config, since a tick
/// can't route without one.
fn autopilot_deps(
    config: Option<&Config>,
    targets: Vec<tskmstr::work::autopilot::AutopilotTarget>,
) -> tskmstr::tui::event::AutopilotDeps {
    let Some(config) = config else {
        return tskmstr::tui::event::AutopilotDeps::default();
    };
    let env_token = std::env::var("JIRA_API_TOKEN").ok();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let host = tskmstr::work::autopilot::AutopilotHost::spawn(
        move || AutopilotTicker {
            env_token,
            home,
            providers: Default::default(),
        },
        std::time::Duration::from_secs(config.dispatch.tick_secs),
    );
    let repo_root = targets.first().map(|target| target.repo_root.clone());
    if !targets.is_empty() {
        host.set_targets(targets);
    }
    tskmstr::tui::event::AutopilotDeps {
        host: Some(host),
        max_lanes: config.dispatch.max_lanes,
        repo_root,
    }
}

/// `tm overview`: the cross-project attention queue (GitHub issue #83), or
/// with `json` its rows printed once as JSON (GitHub issue #284).
fn run_overview(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let db_path = resolve_run_db_path();
    let store = tskmstr::runs::RunStore::open(&db_path)?;
    if json {
        // Load once on this thread. watch_deps would also spawn the TUI's
        // worker-thread loaders, which a single print never uses.
        let repo_roots = repo_root_cache();
        tskmstr::cli::overview::run(
            &store,
            chat_reader().as_ref(),
            &|worktree| repo_roots.resolve(worktree),
            unix_now(),
            &mut std::io::stdout().lock(),
        )?;
        return Ok(());
    }
    let config = config::load(&default_config_paths()).ok();
    tskmstr::tui::event::run_overview(watch_deps(store, db_path, config.as_ref()))?;
    Ok(())
}

fn resolve_run_db_path() -> PathBuf {
    let paths = default_config_paths();
    let configured = config::load(&paths).ok().and_then(|cfg| cfg.run_db_path);

    match configured {
        Some(path) => PathBuf::from(path),
        None => default_xdg_run_db_path(),
    }
}

fn run_pr(
    cmd: PrCmd,
    paths: &ConfigPaths,
    keychain: &dyn KeychainStore,
    env_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (config, jira, gh) = build_ticketing_deps(paths, keychain, env_token)?;
    let ctx = TicketingContext {
        jira: jira.as_ref(),
        gh: &gh,
        config: &config,
    };
    let mut prompter = RealPrompter;
    let mut stdout = std::io::stdout();

    match cmd {
        PrCmd::Create { title, body, base } => {
            let opts = tskmstr::cli::pr::PrCreateOptions { title, body, base };
            tskmstr::cli::pr::create(&ctx, &opts, &mut prompter, &mut stdout)?;
        }
        PrCmd::Status { auto_ticket } => {
            let opts = tskmstr::cli::pr::PrStatusOptions { auto_ticket };
            tskmstr::cli::pr::status(&ctx, &opts, &mut prompter, &mut stdout)?;
        }
        PrCmd::Watch { .. } => {
            // Handled entirely by `main`'s pre-`dispatch` special case (see
            // its doc comment) so `tm pr watch` can produce its own 0/1/2
            // exit codes instead of `dispatch`'s uniform 0/1. Unreachable in
            // practice; kept only so this match stays exhaustive.
            unreachable!("tm pr watch is dispatched before reaching run_pr");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tskmstr::keychain::InMemoryKeychain;

    fn github_config(repo: &str) -> Config {
        Config {
            backend: BackendKind::Github,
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
            work: tskmstr::config::WorkConfig::default(),
            agent: tskmstr::config::AgentKind::Claude,
            agent_fallbacks: Vec::new(),
            require_audit: true,
            inherit_epic_blockers: true,
            usage: Default::default(),
            models: Default::default(),
            dispatch: Default::default(),
            review: Default::default(),
        }
    }

    fn jira_config() -> Config {
        Config {
            backend: BackendKind::Jira,
            jira_base_url: "https://example.atlassian.net".to_string(),
            jira_email: "dev@example.com".to_string(),
            default_project_key: "PROJ".to_string(),
            epic_issue_type: "Epic".to_string(),
            github_repo: None,
            default_assignee_account_id: None,
            status_on_pr: None,
            status_on_create: None,
            status_on_merge: None,
            status_on_run_start: None,
            run_db_path: None,
            review_bots: Vec::new(),
            board_column_order: Vec::new(),
            work: tskmstr::config::WorkConfig::default(),
            agent: tskmstr::config::AgentKind::Claude,
            agent_fallbacks: Vec::new(),
            require_audit: true,
            inherit_epic_blockers: true,
            usage: Default::default(),
            models: Default::default(),
            dispatch: Default::default(),
            review: Default::default(),
        }
    }

    // `tm work run`'s branch-name-slug provider must be selected by
    // `config.backend` (via `ticket_provider_for`, the same construction
    // `tm ticket`/`tm board` use), not always Jira — see issue #5's root
    // cause 3. A github-backend config with no jira credentials at all
    // must still get a usable provider: `run_ticket_provider` must not
    // fall through to a Jira-token lookup that has nothing to resolve.
    #[test]
    fn agent_runner_for_claude_returns_the_claude_runner() {
        let config = jira_config();

        let runner = agent_runner_for(&config);

        assert_eq!(runner.name(), "claude");
    }

    #[test]
    fn agent_runner_for_opencode_returns_the_opencode_runner() {
        let mut config = jira_config();
        config.agent = AgentKind::Opencode;

        let runner = agent_runner_for(&config);

        assert_eq!(runner.name(), "opencode");
    }

    #[test]
    fn run_ticket_provider_github_backend_does_not_need_a_jira_token() {
        // `ticket_provider_for`'s github arm opens a `RunStore` at
        // `config.run_db_path`, defaulting to `$HOME/.local/share/tskmstr/
        // runs.db` (`run_db_path_from_config`) when unset. Leaving it unset
        // here made this test depend on the real process `$HOME` being
        // writable -- true in an ordinary dev shell, false in `nix build`'s
        // sandboxed `$HOME` (verified: this test fails there with "github
        // backend must not require a Jira token to produce a ticket
        // provider", because `RunStore::open` fails and `run_ticket_provider`
        // turns it into an `Err` that `tm work run` treats as "no
        // provider"). Point it at a temp dir instead, so the test is
        // hermetic regardless of the ambient `$HOME`.
        let tmp = tempfile::tempdir().unwrap();
        let mut config = github_config("jowi-dev/tskmstr");
        config.run_db_path = Some(tmp.path().join("runs.db").to_string_lossy().into_owned());
        let keychain = InMemoryKeychain::empty();

        let provider = run_ticket_provider(&config, &keychain, None);

        assert!(
            provider.is_ok(),
            "github backend must not require a Jira token to produce a ticket provider"
        );
    }

    #[test]
    fn run_ticket_provider_jira_backend_reports_why_without_a_token() {
        let config = jira_config();
        let keychain = InMemoryKeychain::empty();

        let provider = run_ticket_provider(&config, &keychain, None);

        // The construction error is kept (not swallowed) so `tm work run`
        // can warn when `status_on_run_start` can't fire (GitHub issue #93).
        let err = provider.err().expect("no token must mean no provider");
        assert_eq!(
            err,
            tskmstr::keychain::AuthError::NoTokenAvailable.to_string()
        );
    }

    #[test]
    fn run_ticket_provider_jira_backend_is_some_with_env_token() {
        let config = jira_config();
        let keychain = InMemoryKeychain::empty();

        let provider = run_ticket_provider(&config, &keychain, Some("tok".to_string()));

        assert!(provider.is_ok());
    }

    #[test]
    fn git_common_dir_output_strips_trailing_dot_git() {
        assert_eq!(
            parse_git_common_dir_output(Some(0), "/home/jowi/Projects/tskmstr/.git\n"),
            Some(PathBuf::from("/home/jowi/Projects/tskmstr"))
        );
    }

    #[test]
    fn git_common_dir_output_non_zero_exit_is_none() {
        assert_eq!(
            parse_git_common_dir_output(Some(128), "fatal: not a git repository\n"),
            None
        );
        assert_eq!(parse_git_common_dir_output(None, ""), None);
    }

    #[test]
    fn git_common_dir_output_without_dot_git_suffix_is_none() {
        assert_eq!(
            parse_git_common_dir_output(Some(0), "/srv/bare-repo\n"),
            None
        );
        assert_eq!(parse_git_common_dir_output(Some(0), "\n"), None);
    }
}
