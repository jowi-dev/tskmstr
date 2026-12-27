//! `tm work`: port of devtools' `j work` lane runner (see
//! `docs/plans/runner-port.md`). `new`/`remove`/`list`/`restore`/`start`
//! and both the foreground (`--fg`) and detached (default) `run` paths are
//! wired into the CLI (`src/cli/work.rs`, steps 5, 9, and 10). See
//! [`detach`] for the detached path's design.

pub mod admission;
pub mod agent_env;
pub mod audit;
pub mod auto_merge;
pub mod auto_review;
pub mod autopilot;
pub mod bugbot;
pub mod build_slots;
pub mod chat_wake;
pub mod ci_fix;
pub mod closed_lanes;
pub mod comment_store;
pub mod coordinator;
pub mod copy_dirs;
pub mod create;
pub mod detach;
pub mod dispatch;
pub mod fix_cap;
pub mod git;
pub mod hibernate;
pub mod interactive;
pub mod kill_safety;
pub mod lane_await;
pub mod manual;
pub mod merge;
pub mod model;
pub mod naming;
pub mod notify;
pub mod prompt;
pub mod retro;
pub mod review_import;
pub mod review_watch;
pub mod run;
pub mod runner;
pub mod session;
pub mod session_gc;
pub mod setup_session;
pub mod signal;
pub mod stack;
pub mod sweep;
pub mod thatch_chat;
pub mod tmux;
pub mod vdiff;
pub mod viewer;
pub mod walkthrough;
pub mod worktree_env;
