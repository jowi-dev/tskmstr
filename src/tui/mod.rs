//! Interactive terminal board: an Elm-style TUI (state, messages, a pure
//! reducer, rendering, and keybindings) built so that all logic except the
//! final terminal wiring is testable without a real terminal.

pub mod app;
pub mod autopilot;
pub mod event;
pub mod keymap;
pub mod launcher;
pub mod merge_queue;
pub mod overview_actions;
pub mod overview_loader;
pub mod runs_loader;
pub mod theme;
pub mod ui;
