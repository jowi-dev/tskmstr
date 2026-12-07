//! Keybindings: maps a raw key press to a [`Msg`], independent of terminal
//! I/O so the bindings can be tested without a real terminal.

use crossterm::event::KeyCode;

use crate::tui::app::{Msg, Screen};

/// Which of [`Screen::Retro`]'s two floating overlays (if any) is currently
/// shown, bundled into one parameter rather than two separate booleans
/// (mirroring the mutual exclusivity of the app's `show_retro_severity_picker`
/// and `show_retro_note_entry` fields -- only one is ever set at a time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RetroOverlay {
    /// Neither overlay is shown; ordinary [`Screen::Retro`] bindings apply.
    #[default]
    None,
    /// The defect-severity picker is shown.
    SeverityPicker,
    /// The note-entry overlay is shown.
    NoteEntry,
}

/// Key bindings active on [`Screen::Rank`]. `Enter`/`Space` grab or drop the
/// highlighted ticket; every other binding falls through to the shared
/// bindings below (navigation, `r`, `o`, `?`, `Esc`/`q`).
fn map_rank_key(key: KeyCode) -> Option<Msg> {
    match key {
        KeyCode::Enter | KeyCode::Char(' ') => Some(Msg::RankGrabToggle),
        _ => None,
    }
}

/// Whether `key` must be inert on [`Screen::Rank`] while a ticket is
/// grabbed, rather than falling through to its usual shared binding.
/// Currently just `r`: refreshing mid-grab would replace `rank_tickets` out
/// from under the pending, undropped reorder.
fn is_inert_while_rank_grabbed(key: KeyCode) -> bool {
    matches!(key, KeyCode::Char('r'))
}

/// Map a key press to the [`Msg`] it produces, or `None` if the key is
/// unbound.
///
/// The same bindings apply on every screen; `update` interprets each `Msg`
/// according to `screen` (e.g. `Up`/`Down` scroll on the detail screen but
/// move the selection on the board). `screen` is accepted here so the
/// signature stays stable if a future binding needs to vary by screen, but no
/// current binding depends on it.
///
/// While the help overlay is shown (`show_help`), every key closes it except
/// `q`, which quits the application outright.
///
/// While the assignee filter picker is shown (`show_filter_picker`), only
/// `j`/`k`/arrows (navigate), `Enter` (select), and `Esc`/`q` (close without
/// changing the filter) are bound; every other key is inert, same as board
/// keys are inert while the help overlay is up.
///
/// While the board epic filter picker is shown (`show_epic_picker`), the
/// same `j`/`k`/arrows/`Enter`/`Esc`/`q` shape applies, routed to
/// `EpicPicker*` instead of `FilterPicker*`.
///
/// While the board assign picker is shown (`show_assign_picker`), the same
/// `j`/`k`/arrows/`Enter`/`Esc`/`q` shape applies, routed to `AssignPicker*`
/// instead of `FilterPicker*`.
///
/// While the lane picker is shown (`show_lane_picker`), the same
/// `j`/`k`/arrows/`Enter`/`Esc`/`q` shape applies, routed to `LanePicker*`
/// instead of `FilterPicker*`.
///
/// While the browser picker is shown (`show_browser_picker`), the same
/// `j`/`k`/arrows/`Enter`/`Esc`/`q` shape applies again, routed to
/// `BrowserPicker*` (see [`Msg::OpenBrowserAction`]).
///
/// While a confirmation overlay is shown (`show_confirm`: the merge prompt,
/// see [`Msg::MergePrAction`], or the blocked-launch prompt, see
/// [`Msg::LaneRunAction`]), only `y`/`Y`/`Enter` (confirm) and
/// `n`/`N`/`Esc`/`q` (cancel) are bound; every other key is inert, so
/// nothing irreversible can happen from a stray keystroke while the prompt
/// is up.
///
/// On [`Screen::MergeQueue`] (GitHub issue #247), `Enter`/`Space` grab or
/// drop the highlighted row, `x` removes it and `E` clears the scope's
/// merge epic; navigation, `r` and `Esc`/`q` are the shared bindings. `Q`
/// opens that screen and `+` queues the highlighted ticket, from
/// [`Screen::Board`] and [`Screen::Overview`]. `m` in the epic picker sets
/// the merge epic.
///
/// While a ticket is grabbed on [`Screen::Rank`] (`rank_grabbed`), `r` is
/// inert: refreshing would silently discard the pending, undropped reorder.
/// `rank_grabbed` is ignored on every other screen.
///
/// While the run detail overlay is shown on [`Screen::Runs`],
/// [`Screen::Board`] or [`Screen::Overview`] (`show_run_detail`), only
/// `j`/`k`/arrows (scroll), `Esc`/`q` (close the overlay), and `r` (refresh)
/// are bound; every other key is inert. `show_run_detail` is ignored on
/// every other screen.
///
/// `o` and `O` (shift-`o`) both open a browser, but differ in what: on
/// [`Screen::Board`], lowercase `o` maps to [`Msg::OpenBrowserAction`], which
/// resolves whether the selected ticket has an open GitHub PR before deciding
/// whether to show the browser picker or open Jira directly (see that
/// message's doc comment). On every other screen -- and for uppercase `O` on
/// *every* screen, including [`Screen::Board`] -- both map to the original
/// [`Msg::OpenInBrowser`], which always opens Jira immediately with no PR
/// lookup. `O` is the escape hatch that preserves that always-instant
/// behavior even where `o` no longer does.
///
/// While [`Screen::Retro`]'s severity picker is shown
/// (`retro_overlay == RetroOverlay::SeverityPicker`), the same
/// `j`/`k`/arrows/`Enter`/`Esc`/`q` shape applies again, routed to
/// `RetroSeverityPicker*`. While its note-entry overlay is shown
/// (`retro_overlay == RetroOverlay::NoteEntry`), every printable character
/// is bound to `Msg::RetroNoteChar` (so typing `q` or `?` inserts a
/// character rather than quitting or opening help), `Backspace` deletes the
/// last one, `Enter` submits, and `Esc` cancels -- deliberately not `q`,
/// since `q` needs to be typeable.
///
/// On [`Screen::Board`], `i` and `/` enter search mode
/// ([`Msg::StartSearch`]). While search mode is on (`board_searching`), it
/// takes precedence over every overlay: every printable character is bound
/// to [`Msg::SearchChar`] (so `q`, `?`, `M` and the rest type rather than
/// act), `Backspace` deletes the last one, `Enter` keeps the query and
/// leaves search mode, and `Esc` clears it and leaves. `board_searching` is
/// ignored on every other screen.
///
/// On [`Screen::Board`], `C` opens the broadcast input
/// ([`Msg::StartBroadcast`], GitHub issue #225). While it is open
/// (`board_broadcasting`), keys route the same way as in search mode, to
/// the `Broadcast*` messages: `Enter` sends and `Esc` discards.
///
/// [`Msg::StartBroadcast`]: crate::tui::app::Msg::StartBroadcast
/// [`Msg::StartSearch`]: crate::tui::app::Msg::StartSearch
/// [`Msg::SearchChar`]: crate::tui::app::Msg::SearchChar
/// [`Msg::OpenBrowserAction`]: crate::tui::app::Msg::OpenBrowserAction
/// [`Msg::OpenInBrowser`]: crate::tui::app::Msg::OpenInBrowser
#[allow(clippy::too_many_arguments)]
pub fn map_key(
    screen: &Screen,
    show_help: bool,
    show_filter_picker: bool,
    show_epic_picker: bool,
    show_assign_picker: bool,
    show_lane_picker: bool,
    show_browser_picker: bool,
    rank_grabbed: bool,
    show_run_detail: bool,
    show_confirm: bool,
    retro_overlay: RetroOverlay,
    board_searching: bool,
    board_broadcasting: bool,
    key: KeyCode,
) -> Option<Msg> {
    if *screen == Screen::Board && board_broadcasting {
        return match key {
            KeyCode::Enter => Some(Msg::BroadcastSubmit),
            KeyCode::Esc => Some(Msg::BroadcastCancel),
            KeyCode::Backspace => Some(Msg::BroadcastBackspace),
            KeyCode::Char(c) => Some(Msg::BroadcastChar(c)),
            _ => None,
        };
    }

    if *screen == Screen::Board && board_searching {
        return match key {
            KeyCode::Enter => Some(Msg::SearchSubmit),
            KeyCode::Esc => Some(Msg::SearchCancel),
            KeyCode::Backspace => Some(Msg::SearchBackspace),
            KeyCode::Char(c) => Some(Msg::SearchChar(c)),
            _ => None,
        };
    }

    if show_help {
        return Some(match key {
            KeyCode::Char('q') => Msg::Quit,
            _ => Msg::ToggleHelp,
        });
    }

    if show_filter_picker {
        return match key {
            KeyCode::Char('j') | KeyCode::Down => Some(Msg::FilterPickerDown),
            KeyCode::Char('k') | KeyCode::Up => Some(Msg::FilterPickerUp),
            KeyCode::Enter => Some(Msg::FilterPickerSelect),
            KeyCode::Esc | KeyCode::Char('q') => Some(Msg::FilterPickerClose),
            _ => None,
        };
    }

    if show_epic_picker {
        return match key {
            KeyCode::Char('j') | KeyCode::Down => Some(Msg::EpicPickerDown),
            KeyCode::Char('k') | KeyCode::Up => Some(Msg::EpicPickerUp),
            KeyCode::Enter => Some(Msg::EpicPickerSelect),
            KeyCode::Char('P') => Some(Msg::EpicPickerPrioritize),
            KeyCode::Char('m') => Some(Msg::EpicPickerMergeEpic),
            KeyCode::Esc | KeyCode::Char('q') => Some(Msg::EpicPickerClose),
            _ => None,
        };
    }

    if show_assign_picker {
        return match key {
            KeyCode::Char('j') | KeyCode::Down => Some(Msg::AssignPickerDown),
            KeyCode::Char('k') | KeyCode::Up => Some(Msg::AssignPickerUp),
            KeyCode::Enter => Some(Msg::AssignPickerSelect),
            KeyCode::Esc | KeyCode::Char('q') => Some(Msg::AssignPickerClose),
            _ => None,
        };
    }

    if show_lane_picker {
        return match key {
            KeyCode::Char('j') | KeyCode::Down => Some(Msg::LanePickerDown),
            KeyCode::Char('k') | KeyCode::Up => Some(Msg::LanePickerUp),
            KeyCode::Enter => Some(Msg::LanePickerSelect),
            KeyCode::Esc | KeyCode::Char('q') => Some(Msg::LanePickerClose),
            _ => None,
        };
    }

    if show_browser_picker {
        return match key {
            KeyCode::Char('j') | KeyCode::Down => Some(Msg::BrowserPickerDown),
            KeyCode::Char('k') | KeyCode::Up => Some(Msg::BrowserPickerUp),
            KeyCode::Enter => Some(Msg::BrowserPickerSelect),
            KeyCode::Esc | KeyCode::Char('q') => Some(Msg::BrowserPickerClose),
            _ => None,
        };
    }

    if show_confirm {
        return match key {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Some(Msg::ConfirmAccept),
            KeyCode::Char('o') | KeyCode::Char('O') => Some(Msg::ConfirmAlternate),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                Some(Msg::ConfirmCancel)
            }
            _ => None,
        };
    }

    if retro_overlay == RetroOverlay::SeverityPicker {
        return match key {
            KeyCode::Char('j') | KeyCode::Down => Some(Msg::RetroSeverityPickerDown),
            KeyCode::Char('k') | KeyCode::Up => Some(Msg::RetroSeverityPickerUp),
            KeyCode::Enter => Some(Msg::RetroSeverityPickerSelect),
            KeyCode::Esc | KeyCode::Char('q') => Some(Msg::RetroSeverityPickerClose),
            _ => None,
        };
    }

    if retro_overlay == RetroOverlay::NoteEntry {
        return match key {
            KeyCode::Enter => Some(Msg::RetroNoteSubmit),
            KeyCode::Esc => Some(Msg::RetroNoteCancel),
            KeyCode::Backspace => Some(Msg::RetroNoteBackspace),
            KeyCode::Char(c) => Some(Msg::RetroNoteChar(c)),
            _ => None,
        };
    }

    if matches!(screen, Screen::Runs | Screen::Board | Screen::Overview) && show_run_detail {
        return match key {
            KeyCode::Char('j') | KeyCode::Down => Some(Msg::Down),
            KeyCode::Char('k') | KeyCode::Up => Some(Msg::Up),
            KeyCode::Esc | KeyCode::Char('q') => Some(Msg::Back),
            KeyCode::Char('r') => Some(Msg::Refresh),
            _ => None,
        };
    }

    if *screen == Screen::MergeQueue {
        match key {
            KeyCode::Enter | KeyCode::Char(' ') => return Some(Msg::MergeQueueGrabToggle),
            KeyCode::Char('x') => return Some(Msg::MergeQueueRemove),
            KeyCode::Char('E') => return Some(Msg::MergeQueueClearEpic),
            _ => {}
        }
    }

    if *screen == Screen::Rank {
        if let Some(msg) = map_rank_key(key) {
            return Some(msg);
        }
        if rank_grabbed && is_inert_while_rank_grabbed(key) {
            return None;
        }
    }

    match key {
        KeyCode::Char('j') | KeyCode::Down => Some(Msg::Down),
        KeyCode::Char('k') | KeyCode::Up => Some(Msg::Up),
        KeyCode::Char('h') | KeyCode::Left => Some(Msg::Left),
        KeyCode::Char('l') | KeyCode::Right => Some(Msg::Right),
        KeyCode::Enter => Some(Msg::Enter),
        KeyCode::Esc | KeyCode::Char('q') => Some(Msg::Back),
        KeyCode::Char('r') => Some(Msg::Refresh),
        KeyCode::Char('o') if *screen == Screen::Board => Some(Msg::OpenBrowserAction),
        KeyCode::Char('o') => Some(Msg::OpenInBrowser),
        KeyCode::Char('O') => Some(Msg::OpenInBrowser),
        KeyCode::Char('?') => Some(Msg::ToggleHelp),
        KeyCode::Char('f') if *screen == Screen::Board => Some(Msg::OpenFilterPicker),
        KeyCode::Char('e') if *screen == Screen::Board => Some(Msg::OpenEpicPicker),
        KeyCode::Char('i') | KeyCode::Char('/') if *screen == Screen::Board => {
            Some(Msg::StartSearch)
        }
        KeyCode::Char('f') if *screen == Screen::Runs => Some(Msg::CycleRunKindFilter),
        KeyCode::Char('F') if *screen == Screen::Runs => Some(Msg::CycleRunScopeFilter),
        KeyCode::Char('A') if *screen == Screen::Board => Some(Msg::OpenAssignPicker),
        KeyCode::Char('p') if *screen == Screen::Board => Some(Msg::OpenRank),
        KeyCode::Char('a') if *screen == Screen::Board => Some(Msg::AuditAction),
        KeyCode::Char('s') if *screen == Screen::Board => Some(Msg::SessionAction),
        KeyCode::Char('s') if matches!(screen, Screen::Runs | Screen::Overview) => {
            Some(Msg::RunSessionAction)
        }
        KeyCode::Tab if matches!(screen, Screen::Runs | Screen::Overview) => {
            Some(Msg::ToggleOverview)
        }
        KeyCode::Char('c') if *screen == Screen::Overview => Some(Msg::ToggleOverviewLayout),
        KeyCode::Char('m') if *screen == Screen::Board => Some(Msg::ManualSessionAction),
        KeyCode::Char('w') if *screen == Screen::Board => Some(Msg::LaneRunAction),
        KeyCode::Char('b') if *screen == Screen::Board => Some(Msg::BotsAction),
        KeyCode::Char('v') if matches!(screen, Screen::Board | Screen::Overview) => {
            Some(Msg::ViewRunAction)
        }
        KeyCode::Char('L') if matches!(screen, Screen::Board | Screen::Overview) => {
            Some(Msg::ViewLogsAction)
        }
        KeyCode::Char('B') if *screen == Screen::Overview => Some(Msg::OpenBoardAction),
        KeyCode::Char('P') if matches!(screen, Screen::Board | Screen::Overview) => {
            Some(Msg::ToggleAutopilot)
        }
        KeyCode::Char('V') if matches!(screen, Screen::Board | Screen::Overview) => {
            Some(Msg::ViewDiffAction)
        }
        KeyCode::Char('F') if matches!(screen, Screen::Board | Screen::Overview) => {
            Some(Msg::ReviewFixAction)
        }
        KeyCode::Char('M') if matches!(screen, Screen::Board | Screen::Overview) => {
            Some(Msg::MergePrAction)
        }
        KeyCode::Char(' ') if matches!(screen, Screen::Board | Screen::Overview) => {
            Some(Msg::ToggleMergeQueue)
        }
        KeyCode::Char('c') if *screen == Screen::Board => Some(Msg::CreateAction),
        KeyCode::Char('C') if *screen == Screen::Board => Some(Msg::StartBroadcast),
        KeyCode::Char('W') if *screen == Screen::Board => Some(Msg::WalkthroughAction),
        KeyCode::Char('R') if *screen == Screen::Board => Some(Msg::OpenRetro),
        KeyCode::Char('Y') if *screen == Screen::Board => Some(Msg::MarkAuditedAction),
        KeyCode::Char('E') if *screen == Screen::Board => Some(Msg::ToggleEpicsView),
        KeyCode::Char('Q') if matches!(screen, Screen::Board | Screen::Overview) => {
            Some(Msg::OpenMergeQueue)
        }
        KeyCode::Char('+') if matches!(screen, Screen::Board | Screen::Overview) => {
            Some(Msg::QueueTicketAction)
        }
        KeyCode::Char('d') if *screen == Screen::Retro => Some(Msg::RetroDefectStart),
        KeyCode::Char('c') if *screen == Screen::Retro => Some(Msg::RetroMarkClean),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_keys_map_to_up_and_down() {
        let cases = [
            (KeyCode::Char('j'), Msg::Down),
            (KeyCode::Down, Msg::Down),
            (KeyCode::Char('k'), Msg::Up),
            (KeyCode::Up, Msg::Up),
        ];
        for (key, expected) in cases {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                Some(expected)
            );
        }
    }

    #[test]
    fn navigation_keys_map_to_left_and_right_on_every_screen() {
        let cases = [
            (KeyCode::Char('h'), Msg::Left),
            (KeyCode::Left, Msg::Left),
            (KeyCode::Char('l'), Msg::Right),
            (KeyCode::Right, Msg::Right),
        ];
        for screen in [Screen::Board, Screen::Detail, Screen::TransitionMenu] {
            for (key, ref expected) in cases.clone() {
                assert_eq!(
                    map_key(
                        &screen,
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        RetroOverlay::None,
                        false,
                        false,
                        key
                    ),
                    Some(expected.clone())
                );
            }
        }
    }

    #[test]
    fn enter_maps_to_enter_on_every_screen() {
        for screen in [Screen::Board, Screen::Detail, Screen::TransitionMenu] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Enter
                ),
                Some(Msg::Enter)
            );
        }
    }

    #[test]
    fn esc_and_q_map_to_back_on_every_screen() {
        for screen in [Screen::Board, Screen::Detail, Screen::TransitionMenu] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Esc
                ),
                Some(Msg::Back)
            );
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('q')
                ),
                Some(Msg::Back)
            );
        }
    }

    #[test]
    fn r_maps_to_refresh() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('r')
            ),
            Some(Msg::Refresh)
        );
    }

    #[test]
    fn o_on_board_maps_to_open_browser_action() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('o')
            ),
            Some(Msg::OpenBrowserAction)
        );
    }

    #[test]
    fn o_off_board_maps_to_open_in_browser() {
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('o')
                ),
                Some(Msg::OpenInBrowser),
                "o should still open Jira directly off the board on {screen:?}"
            );
        }
    }

    #[test]
    fn capital_o_maps_to_open_in_browser_on_every_screen() {
        for screen in [
            Screen::Board,
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('O')
                ),
                Some(Msg::OpenInBrowser),
                "O should always open Jira directly on {screen:?}"
            );
        }
    }

    #[test]
    fn browser_picker_navigation_keys_map_to_up_and_down() {
        let cases = [
            (KeyCode::Char('j'), Msg::BrowserPickerDown),
            (KeyCode::Down, Msg::BrowserPickerDown),
            (KeyCode::Char('k'), Msg::BrowserPickerUp),
            (KeyCode::Up, Msg::BrowserPickerUp),
        ];
        for (key, expected) in cases {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                Some(expected)
            );
        }
    }

    #[test]
    fn browser_picker_enter_selects() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Enter
            ),
            Some(Msg::BrowserPickerSelect)
        );
    }

    #[test]
    fn browser_picker_esc_and_q_close_it() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Esc
            ),
            Some(Msg::BrowserPickerClose)
        );
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('q')
            ),
            Some(Msg::BrowserPickerClose)
        );
    }

    #[test]
    fn browser_picker_open_makes_other_board_keys_inert() {
        for key in [
            KeyCode::Char('r'),
            KeyCode::Char('o'),
            KeyCode::Char('O'),
            KeyCode::Char('h'),
            KeyCode::Char('l'),
            KeyCode::Char('?'),
            KeyCode::Char('f'),
            KeyCode::Char('w'),
            KeyCode::Char('z'),
        ] {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                None
            );
        }
    }

    #[test]
    fn question_mark_maps_to_toggle_help() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('?')
            ),
            Some(Msg::ToggleHelp)
        );
    }

    #[test]
    fn unbound_key_maps_to_none() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('z')
            ),
            None
        );
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Tab
            ),
            None
        );
    }

    #[test]
    fn help_overlay_swallows_any_key_and_closes_it() {
        assert_eq!(
            map_key(
                &Screen::Board,
                true,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('z')
            ),
            Some(Msg::ToggleHelp)
        );
        assert_eq!(
            map_key(
                &Screen::Board,
                true,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Enter
            ),
            Some(Msg::ToggleHelp)
        );
        assert_eq!(
            map_key(
                &Screen::Board,
                true,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('r')
            ),
            Some(Msg::ToggleHelp)
        );
    }

    #[test]
    fn help_overlay_q_quits_instead_of_closing() {
        assert_eq!(
            map_key(
                &Screen::Board,
                true,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('q')
            ),
            Some(Msg::Quit)
        );
    }

    #[test]
    fn f_opens_filter_picker_on_board_screen() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('f')
            ),
            Some(Msg::OpenFilterPicker)
        );
    }

    #[test]
    fn f_is_unbound_off_the_board_screen() {
        for screen in [Screen::Detail, Screen::TransitionMenu] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('f')
                ),
                None
            );
        }
    }

    #[test]
    fn filter_picker_navigation_keys_map_to_up_and_down() {
        let cases = [
            (KeyCode::Char('j'), Msg::FilterPickerDown),
            (KeyCode::Down, Msg::FilterPickerDown),
            (KeyCode::Char('k'), Msg::FilterPickerUp),
            (KeyCode::Up, Msg::FilterPickerUp),
        ];
        for (key, expected) in cases {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                Some(expected)
            );
        }
    }

    #[test]
    fn filter_picker_enter_selects() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                true,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Enter
            ),
            Some(Msg::FilterPickerSelect)
        );
    }

    #[test]
    fn filter_picker_esc_and_q_close_it() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                true,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Esc
            ),
            Some(Msg::FilterPickerClose)
        );
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                true,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('q')
            ),
            Some(Msg::FilterPickerClose)
        );
    }

    #[test]
    fn p_opens_rank_screen_on_board() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('p')
            ),
            Some(Msg::OpenRank)
        );
    }

    #[test]
    fn p_is_unbound_off_the_board_screen() {
        for screen in [Screen::Detail, Screen::TransitionMenu, Screen::Rank] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('p')
                ),
                None
            );
        }
    }

    #[test]
    fn a_triggers_audit_action_on_board() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('a')
            ),
            Some(Msg::AuditAction)
        );
    }

    #[test]
    fn a_is_unbound_off_the_board_screen() {
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('a')
                ),
                None
            );
        }
    }

    /// GitHub issue #25: `s` on the watch screen attaches to the highlighted
    /// run card's session, mirroring the board's `s`.
    #[test]
    fn s_triggers_run_session_action_on_runs_screen() {
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('s')
            ),
            Some(Msg::RunSessionAction)
        );
    }

    #[test]
    fn s_is_inert_while_the_run_detail_overlay_is_open() {
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('s')
            ),
            None
        );
    }

    /// GitHub issue #25 view controls: `f` cycles the kind filter and `F`
    /// the scope filter on the watch screen.
    #[test]
    fn f_cycles_the_kind_filter_on_the_runs_screen() {
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('f')
            ),
            Some(Msg::CycleRunKindFilter)
        );
    }

    #[test]
    fn capital_f_cycles_the_scope_filter_on_the_runs_screen() {
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('F')
            ),
            Some(Msg::CycleRunScopeFilter)
        );
    }

    #[test]
    fn m_triggers_manual_session_action_on_board() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('m')
            ),
            Some(Msg::ManualSessionAction)
        );
    }

    #[test]
    fn m_is_unbound_off_the_board_screen() {
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('m')
                ),
                None
            );
        }
    }

    #[test]
    fn s_triggers_session_action_on_board() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('s')
            ),
            Some(Msg::SessionAction)
        );
    }

    /// `s` is bound on [`Screen::Board`] (session attach) and, since GitHub
    /// issue #25, on [`Screen::Runs`] (run-card attach) — nowhere else.
    #[test]
    fn s_is_unbound_off_the_board_and_runs_screens() {
        for screen in [Screen::Detail, Screen::TransitionMenu, Screen::Rank] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('s')
                ),
                None
            );
        }
    }

    #[test]
    fn w_triggers_lane_run_action_on_board() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('w')
            ),
            Some(Msg::LaneRunAction)
        );
    }

    #[test]
    fn w_is_unbound_off_the_board_screen() {
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('w')
                ),
                None
            );
        }
    }

    #[test]
    fn b_triggers_bots_action_on_board() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('b')
            ),
            Some(Msg::BotsAction)
        );
    }

    #[test]
    fn b_is_unbound_off_the_board_screen() {
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('b')
                ),
                None
            );
        }
    }

    #[test]
    fn lane_picker_navigation_keys_map_to_up_and_down() {
        let cases = [
            (KeyCode::Char('j'), Msg::LanePickerDown),
            (KeyCode::Down, Msg::LanePickerDown),
            (KeyCode::Char('k'), Msg::LanePickerUp),
            (KeyCode::Up, Msg::LanePickerUp),
        ];
        for (key, expected) in cases {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                Some(expected)
            );
        }
    }

    #[test]
    fn lane_picker_enter_selects() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                true,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Enter
            ),
            Some(Msg::LanePickerSelect)
        );
    }

    #[test]
    fn lane_picker_esc_and_q_close_it() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                true,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Esc
            ),
            Some(Msg::LanePickerClose)
        );
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                true,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('q')
            ),
            Some(Msg::LanePickerClose)
        );
    }

    #[test]
    fn lane_picker_open_makes_other_board_keys_inert() {
        for key in [
            KeyCode::Char('r'),
            KeyCode::Char('o'),
            KeyCode::Char('h'),
            KeyCode::Char('l'),
            KeyCode::Char('?'),
            KeyCode::Char('f'),
            KeyCode::Char('w'),
            KeyCode::Char('z'),
        ] {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                None
            );
        }
    }

    #[test]
    fn enter_and_space_grab_toggle_on_rank_screen() {
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Enter
            ),
            Some(Msg::RankGrabToggle)
        );
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char(' ')
            ),
            Some(Msg::RankGrabToggle)
        );
    }

    #[test]
    fn space_on_board_toggles_the_merge_queue() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char(' ')
            ),
            Some(Msg::ToggleMergeQueue)
        );
    }

    #[test]
    fn space_is_unbound_off_the_rank_and_board_screens() {
        for screen in [Screen::Detail, Screen::TransitionMenu] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char(' ')
                ),
                None
            );
        }
    }

    #[test]
    fn rank_screen_still_maps_shared_navigation_and_action_keys() {
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('j')
            ),
            Some(Msg::Down)
        );
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('k')
            ),
            Some(Msg::Up)
        );
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Esc
            ),
            Some(Msg::Back)
        );
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('q')
            ),
            Some(Msg::Back)
        );
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('r')
            ),
            Some(Msg::Refresh)
        );
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('o')
            ),
            Some(Msg::OpenInBrowser)
        );
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('?')
            ),
            Some(Msg::ToggleHelp)
        );
    }

    #[test]
    fn r_is_inert_on_rank_screen_while_a_ticket_is_grabbed() {
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('r')
            ),
            None
        );
    }

    #[test]
    fn r_still_refreshes_on_rank_screen_when_nothing_is_grabbed() {
        assert_eq!(
            map_key(
                &Screen::Rank,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('r')
            ),
            Some(Msg::Refresh)
        );
    }

    #[test]
    fn rank_grabbed_does_not_affect_other_keys() {
        // Only `r` is gated while grabbed; everything else on the rank
        // screen behaves the same whether or not a ticket is grabbed.
        for key in [
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Esc,
            KeyCode::Char('q'),
            KeyCode::Char('o'),
            KeyCode::Char('?'),
            KeyCode::Enter,
            KeyCode::Char(' '),
        ] {
            assert_eq!(
                map_key(
                    &Screen::Rank,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                map_key(
                    &Screen::Rank,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                "key {key:?} should behave the same grabbed or not"
            );
        }
    }

    #[test]
    fn rank_grabbed_flag_is_ignored_off_the_rank_screen() {
        for screen in [Screen::Board, Screen::Detail, Screen::TransitionMenu] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('r')
                ),
                Some(Msg::Refresh)
            );
        }
    }

    #[test]
    fn filter_picker_open_makes_other_board_keys_inert() {
        for key in [
            KeyCode::Char('r'),
            KeyCode::Char('o'),
            KeyCode::Char('h'),
            KeyCode::Char('l'),
            KeyCode::Char('?'),
            KeyCode::Char('f'),
            KeyCode::Char('z'),
        ] {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                None
            );
        }
    }

    #[test]
    fn shift_a_opens_assign_picker_on_board_screen() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('A')
            ),
            Some(Msg::OpenAssignPicker)
        );
    }

    #[test]
    fn shift_a_is_unbound_off_the_board_screen() {
        for screen in [Screen::Runs, Screen::Detail] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('A')
                ),
                None
            );
        }
    }

    #[test]
    fn assign_picker_navigation_keys_map_to_up_and_down() {
        let cases = [
            (KeyCode::Char('j'), Msg::AssignPickerDown),
            (KeyCode::Down, Msg::AssignPickerDown),
            (KeyCode::Char('k'), Msg::AssignPickerUp),
            (KeyCode::Up, Msg::AssignPickerUp),
        ];
        for (key, expected) in cases {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                Some(expected)
            );
        }
    }

    #[test]
    fn assign_picker_enter_selects() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                true,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Enter
            ),
            Some(Msg::AssignPickerSelect)
        );
    }

    #[test]
    fn assign_picker_esc_and_q_close_it() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                true,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Esc
            ),
            Some(Msg::AssignPickerClose)
        );
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                true,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('q')
            ),
            Some(Msg::AssignPickerClose)
        );
    }

    #[test]
    fn assign_picker_open_makes_other_board_keys_inert() {
        for key in [
            KeyCode::Char('r'),
            KeyCode::Char('o'),
            KeyCode::Char('h'),
            KeyCode::Char('l'),
            KeyCode::Char('?'),
            KeyCode::Char('f'),
            KeyCode::Char('A'),
            KeyCode::Char('z'),
        ] {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                None
            );
        }
    }

    #[test]
    fn runs_screen_maps_shared_navigation_and_action_keys() {
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('h')
            ),
            Some(Msg::Left)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('l')
            ),
            Some(Msg::Right)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('j')
            ),
            Some(Msg::Down)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('k')
            ),
            Some(Msg::Up)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Enter
            ),
            Some(Msg::Enter)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('r')
            ),
            Some(Msg::Refresh)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Esc
            ),
            Some(Msg::Back)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('q')
            ),
            Some(Msg::Back)
        );
    }

    #[test]
    fn run_detail_open_restricts_to_scroll_close_and_refresh() {
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('j')
            ),
            Some(Msg::Down)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Down
            ),
            Some(Msg::Down)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('k')
            ),
            Some(Msg::Up)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Up
            ),
            Some(Msg::Up)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Esc
            ),
            Some(Msg::Back)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('q')
            ),
            Some(Msg::Back)
        );
        assert_eq!(
            map_key(
                &Screen::Runs,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('r')
            ),
            Some(Msg::Refresh)
        );
    }

    #[test]
    fn run_detail_open_makes_other_keys_inert() {
        for key in [
            KeyCode::Char('h'),
            KeyCode::Char('l'),
            KeyCode::Enter,
            KeyCode::Char('o'),
            KeyCode::Char('?'),
            KeyCode::Char('z'),
        ] {
            assert_eq!(
                map_key(
                    &Screen::Runs,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                None
            );
        }
    }

    #[test]
    fn show_run_detail_flag_is_ignored_off_runs_and_board_screens() {
        for screen in [Screen::Detail, Screen::TransitionMenu, Screen::Rank] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('r')
                ),
                Some(Msg::Refresh)
            );
        }
    }

    #[test]
    fn v_maps_to_view_run_action_on_board_and_overview_only() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('v')
            ),
            Some(Msg::ViewRunAction)
        );
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('v')
                ),
                None
            );
        }
    }

    #[test]
    fn capital_l_maps_to_view_logs_action_on_board_and_overview_only() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('L')
            ),
            Some(Msg::ViewLogsAction)
        );
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('L')
                ),
                None
            );
        }
    }

    #[test]
    fn show_run_detail_gating_branch_is_active_on_board() {
        let cases = [
            (KeyCode::Char('j'), Some(Msg::Down)),
            (KeyCode::Down, Some(Msg::Down)),
            (KeyCode::Char('k'), Some(Msg::Up)),
            (KeyCode::Up, Some(Msg::Up)),
            (KeyCode::Esc, Some(Msg::Back)),
            (KeyCode::Char('q'), Some(Msg::Back)),
            (KeyCode::Char('r'), Some(Msg::Refresh)),
            (KeyCode::Char('v'), None),
            (KeyCode::Char('a'), None),
            (KeyCode::Char('m'), None),
        ];
        for (key, expected) in cases {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                expected
            );
        }
    }

    #[test]
    fn capital_v_maps_to_view_diff_action_on_board_only() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('V')
            ),
            Some(Msg::ViewDiffAction)
        );
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('V')
                ),
                None
            );
        }
    }

    #[test]
    fn capital_f_maps_to_review_fix_action_on_board_only() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('F')
            ),
            Some(Msg::ReviewFixAction)
        );
        // `Screen::Runs` binds `F` too (the scope view filter, issue #25),
        // so it is deliberately absent from this unbound sweep.
        for screen in [Screen::Detail, Screen::TransitionMenu, Screen::Rank] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('F')
                ),
                None
            );
        }
    }

    #[test]
    fn capital_m_maps_to_merge_pr_action_on_board_only() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('M')
            ),
            Some(Msg::MergePrAction)
        );
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('M')
                ),
                None
            );
        }
    }

    #[test]
    fn merge_confirm_overlay_binds_confirm_alternate_cancel_and_nothing_else() {
        let confirm_keys = [KeyCode::Char('y'), KeyCode::Char('Y'), KeyCode::Enter];
        for key in confirm_keys {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                Some(Msg::ConfirmAccept),
                "{key:?} should confirm the merge"
            );
        }
        let cancel_keys = [
            KeyCode::Char('n'),
            KeyCode::Char('N'),
            KeyCode::Esc,
            KeyCode::Char('q'),
        ];
        for key in cancel_keys {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                Some(Msg::ConfirmCancel),
                "{key:?} should cancel the merge"
            );
        }
        // Everything else is inert while the prompt is up -- including the
        // keys that would otherwise merge, navigate, or quit.
        for key in [
            KeyCode::Char('M'),
            KeyCode::Char('j'),
            KeyCode::Char('r'),
            KeyCode::Char('?'),
        ] {
            assert_eq!(
                map_key(
                    &Screen::Board,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    RetroOverlay::None,
                    false,
                    false,
                    key
                ),
                None,
                "{key:?} should be inert while the merge prompt is up"
            );
        }
        // `o` picks the merge confirmation's second choice: this PR only,
        // into its stacked parent's branch (GitHub issue #273).
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('o')
            ),
            Some(Msg::ConfirmAlternate)
        );
    }

    #[test]
    fn capital_y_marks_audited_on_board_only() {
        let press = |screen: &Screen| plain_key(screen, KeyCode::Char('Y'));
        assert_eq!(press(&Screen::Board), Some(Msg::MarkAuditedAction));
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
            Screen::Retro,
            Screen::Overview,
        ] {
            assert_eq!(press(&screen), None, "{screen:?}");
        }
    }

    #[test]
    fn capital_r_opens_retro_board_on_board_only() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('R')
            ),
            Some(Msg::OpenRetro)
        );
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
            Screen::Retro,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('R')
                ),
                None
            );
        }
    }

    #[test]
    fn c_triggers_create_action_on_board() {
        assert_eq!(
            map_key(
                &Screen::Board,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('c')
            ),
            Some(Msg::CreateAction)
        );
    }

    #[test]
    fn c_is_unbound_off_the_board_screen_except_retro() {
        // On Screen::Retro, `c` marks a ticket clean (see the retro test
        // below); everywhere else off the board it stays unbound.
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            assert_eq!(
                map_key(
                    &screen,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::None,
                    false,
                    false,
                    KeyCode::Char('c')
                ),
                None
            );
        }
    }

    #[test]
    fn d_and_c_trigger_retro_actions_on_retro_screen_only() {
        assert_eq!(
            map_key(
                &Screen::Retro,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('d')
            ),
            Some(Msg::RetroDefectStart)
        );
        assert_eq!(
            map_key(
                &Screen::Retro,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('c')
            ),
            Some(Msg::RetroMarkClean)
        );
        for screen in [
            Screen::Board,
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
        ] {
            for key in [KeyCode::Char('d'), KeyCode::Char('c')] {
                // `c` on the board is CreateAction (issue #15), not a stray
                // retro binding -- covered by its own tests above.
                if screen == Screen::Board && key == KeyCode::Char('c') {
                    continue;
                }
                assert_eq!(
                    map_key(
                        &screen,
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        RetroOverlay::None,
                        false,
                        false,
                        key
                    ),
                    None,
                    "{key:?} should be unbound off the retro screen"
                );
            }
        }
    }

    #[test]
    fn retro_screen_still_maps_shared_navigation_and_action_keys() {
        assert_eq!(
            map_key(
                &Screen::Retro,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('j')
            ),
            Some(Msg::Down)
        );
        assert_eq!(
            map_key(
                &Screen::Retro,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Char('r')
            ),
            Some(Msg::Refresh)
        );
        assert_eq!(
            map_key(
                &Screen::Retro,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::None,
                false,
                false,
                KeyCode::Esc
            ),
            Some(Msg::Back)
        );
    }

    #[test]
    fn retro_severity_picker_navigation_keys_map_to_up_and_down() {
        let cases = [
            (KeyCode::Char('j'), Msg::RetroSeverityPickerDown),
            (KeyCode::Down, Msg::RetroSeverityPickerDown),
            (KeyCode::Char('k'), Msg::RetroSeverityPickerUp),
            (KeyCode::Up, Msg::RetroSeverityPickerUp),
        ];
        for (key, expected) in cases {
            assert_eq!(
                map_key(
                    &Screen::Retro,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::SeverityPicker,
                    false,
                    false,
                    key
                ),
                Some(expected)
            );
        }
    }

    #[test]
    fn retro_severity_picker_enter_selects_and_esc_or_q_close_it() {
        assert_eq!(
            map_key(
                &Screen::Retro,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::SeverityPicker,
                false,
                false,
                KeyCode::Enter
            ),
            Some(Msg::RetroSeverityPickerSelect)
        );
        for key in [KeyCode::Esc, KeyCode::Char('q')] {
            assert_eq!(
                map_key(
                    &Screen::Retro,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::SeverityPicker,
                    false,
                    false,
                    key
                ),
                Some(Msg::RetroSeverityPickerClose)
            );
        }
    }

    #[test]
    fn retro_severity_picker_open_makes_other_keys_inert() {
        for key in [
            KeyCode::Char('r'),
            KeyCode::Char('o'),
            KeyCode::Char('d'),
            KeyCode::Char('c'),
            KeyCode::Char('?'),
            KeyCode::Char('z'),
        ] {
            assert_eq!(
                map_key(
                    &Screen::Retro,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::SeverityPicker,
                    false,
                    false,
                    key
                ),
                None
            );
        }
    }

    #[test]
    fn retro_note_entry_types_printable_characters_including_q_and_question_mark() {
        for c in ['a', 'q', '?', ' ', 'Z'] {
            assert_eq!(
                map_key(
                    &Screen::Retro,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    RetroOverlay::NoteEntry,
                    false,
                    false,
                    KeyCode::Char(c)
                ),
                Some(Msg::RetroNoteChar(c)),
                "{c:?} should type into the note, not trigger its usual binding"
            );
        }
    }

    #[test]
    fn retro_note_entry_backspace_enter_and_esc() {
        assert_eq!(
            map_key(
                &Screen::Retro,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::NoteEntry,
                false,
                false,
                KeyCode::Backspace
            ),
            Some(Msg::RetroNoteBackspace)
        );
        assert_eq!(
            map_key(
                &Screen::Retro,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::NoteEntry,
                false,
                false,
                KeyCode::Enter
            ),
            Some(Msg::RetroNoteSubmit)
        );
        assert_eq!(
            map_key(
                &Screen::Retro,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                RetroOverlay::NoteEntry,
                false,
                false,
                KeyCode::Esc
            ),
            Some(Msg::RetroNoteCancel)
        );
    }

    fn plain_key(screen: &Screen, key: KeyCode) -> Option<Msg> {
        map_key(
            screen,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            RetroOverlay::None,
            false,
            false,
            key,
        )
    }

    /// [`map_key`] with only the epic picker shown on [`Screen::Board`].
    fn epic_picker_key(key: KeyCode) -> Option<Msg> {
        map_key(
            &Screen::Board,
            false,
            false,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
            RetroOverlay::None,
            false,
            false,
            key,
        )
    }

    /// GitHub issue #200: `E` toggles the board's epics view, and is unbound
    /// on every other screen.
    #[test]
    fn capital_e_toggles_the_epics_view_only_on_the_board() {
        assert_eq!(
            plain_key(&Screen::Board, KeyCode::Char('E')),
            Some(Msg::ToggleEpicsView)
        );
        for screen in [
            Screen::Detail,
            Screen::TransitionMenu,
            Screen::Rank,
            Screen::Runs,
            Screen::Retro,
            Screen::Overview,
        ] {
            assert_eq!(plain_key(&screen, KeyCode::Char('E')), None, "{screen:?}");
        }
    }

    /// GitHub issue #199: `e` opens the epic filter picker, on the board
    /// only.
    #[test]
    fn e_opens_epic_picker_on_board_screen_only() {
        assert_eq!(
            plain_key(&Screen::Board, KeyCode::Char('e')),
            Some(Msg::OpenEpicPicker)
        );
        for screen in [Screen::Detail, Screen::TransitionMenu, Screen::Runs] {
            assert_eq!(plain_key(&screen, KeyCode::Char('e')), None);
        }
    }

    #[test]
    fn epic_picker_keys_navigate_select_and_close() {
        let cases = [
            (KeyCode::Char('j'), Msg::EpicPickerDown),
            (KeyCode::Down, Msg::EpicPickerDown),
            (KeyCode::Char('k'), Msg::EpicPickerUp),
            (KeyCode::Up, Msg::EpicPickerUp),
            (KeyCode::Enter, Msg::EpicPickerSelect),
            (KeyCode::Esc, Msg::EpicPickerClose),
            (KeyCode::Char('q'), Msg::EpicPickerClose),
            (KeyCode::Char('P'), Msg::EpicPickerPrioritize),
            (KeyCode::Char('m'), Msg::EpicPickerMergeEpic),
        ];
        for (key, msg) in cases {
            assert_eq!(epic_picker_key(key), Some(msg));
        }
    }

    #[test]
    fn epic_picker_open_makes_other_board_keys_inert() {
        for c in ['r', 'f', 'e', '?', '/', 'h', 'l', 'w', 'M'] {
            assert_eq!(epic_picker_key(KeyCode::Char(c)), None);
        }
    }

    /// GitHub issue #247: `Q` opens the merge queue and `+` queues the
    /// highlighted ticket, on the board and the overview only.
    #[test]
    fn q_opens_the_merge_queue_and_plus_queues_a_ticket() {
        for screen in [Screen::Board, Screen::Overview] {
            assert_eq!(
                plain_key(&screen, KeyCode::Char('Q')),
                Some(Msg::OpenMergeQueue)
            );
            assert_eq!(
                plain_key(&screen, KeyCode::Char('+')),
                Some(Msg::QueueTicketAction)
            );
        }
        for screen in [Screen::Runs, Screen::Rank, Screen::Retro] {
            assert_eq!(plain_key(&screen, KeyCode::Char('Q')), None);
            assert_eq!(plain_key(&screen, KeyCode::Char('+')), None);
        }
    }

    #[test]
    fn merge_queue_screen_keys() {
        let screen = Screen::MergeQueue;
        for key in [KeyCode::Enter, KeyCode::Char(' ')] {
            assert_eq!(plain_key(&screen, key), Some(Msg::MergeQueueGrabToggle));
        }
        assert_eq!(
            plain_key(&screen, KeyCode::Char('x')),
            Some(Msg::MergeQueueRemove)
        );
        assert_eq!(
            plain_key(&screen, KeyCode::Char('E')),
            Some(Msg::MergeQueueClearEpic)
        );
        assert_eq!(plain_key(&screen, KeyCode::Char('j')), Some(Msg::Down));
        assert_eq!(plain_key(&screen, KeyCode::Char('r')), Some(Msg::Refresh));
        assert_eq!(plain_key(&screen, KeyCode::Esc), Some(Msg::Back));
        assert_eq!(plain_key(&screen, KeyCode::Char('M')), None);
    }

    /// GitHub issue #83: `Tab` switches between `tm runs watch` and
    /// `tm overview`, both ways, and nowhere else.
    #[test]
    fn tab_toggles_between_watch_and_overview() {
        assert_eq!(
            plain_key(&Screen::Runs, KeyCode::Tab),
            Some(Msg::ToggleOverview)
        );
        assert_eq!(
            plain_key(&Screen::Overview, KeyCode::Tab),
            Some(Msg::ToggleOverview)
        );
        assert_eq!(plain_key(&Screen::Board, KeyCode::Tab), None);
    }

    #[test]
    fn s_on_overview_attaches_like_the_watch_screen() {
        assert_eq!(
            plain_key(&Screen::Overview, KeyCode::Char('s')),
            Some(Msg::RunSessionAction)
        );
    }

    /// The watch screen's view filters don't apply to the overview. `F`
    /// is the overview's fix pass instead (GitHub issue #88).
    #[test]
    fn watch_filter_keys_are_inert_on_overview() {
        assert_eq!(plain_key(&Screen::Overview, KeyCode::Char('f')), None);
        assert_ne!(
            plain_key(&Screen::Overview, KeyCode::Char('F')),
            Some(Msg::CycleRunScopeFilter)
        );
    }

    /// GitHub issue #210: `W` opens a change walkthrough, board only.
    #[test]
    fn w_upper_triggers_walkthrough_action_on_board_only() {
        assert_eq!(
            plain_key(&Screen::Board, KeyCode::Char('W')),
            Some(Msg::WalkthroughAction)
        );
        for screen in [Screen::Detail, Screen::Runs, Screen::Overview, Screen::Rank] {
            assert_eq!(plain_key(&screen, KeyCode::Char('W')), None);
        }
    }

    /// GitHub issue #88: the board's write actions `V`/`F`/`M`/`Space`
    /// work on the overview too, routed by the row's repo.
    #[test]
    fn board_write_action_keys_work_on_overview() {
        let cases = [
            (KeyCode::Char('V'), Msg::ViewDiffAction),
            (KeyCode::Char('F'), Msg::ReviewFixAction),
            (KeyCode::Char('M'), Msg::MergePrAction),
            (KeyCode::Char(' '), Msg::ToggleMergeQueue),
        ];
        for (key, expected) in cases {
            assert_eq!(plain_key(&Screen::Overview, key), Some(expected));
        }
        assert_eq!(plain_key(&Screen::Runs, KeyCode::Char('M')), None);
        assert_eq!(plain_key(&Screen::Runs, KeyCode::Char(' ')), None);
    }

    /// GitHub issue #87: the overview's read actions reuse the board's keys.
    #[test]
    fn read_action_keys_on_overview() {
        assert_eq!(
            plain_key(&Screen::Overview, KeyCode::Char('v')),
            Some(Msg::ViewRunAction)
        );
        assert_eq!(
            plain_key(&Screen::Overview, KeyCode::Char('L')),
            Some(Msg::ViewLogsAction)
        );
        assert_eq!(
            plain_key(&Screen::Overview, KeyCode::Char('B')),
            Some(Msg::OpenBoardAction)
        );
        assert_eq!(plain_key(&Screen::Runs, KeyCode::Char('B')), None);
        assert_eq!(plain_key(&Screen::Board, KeyCode::Char('B')), None);
    }

    #[test]
    fn run_detail_gating_is_active_on_overview() {
        let detail_key = |key| {
            map_key(
                &Screen::Overview,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                true,
                false,
                RetroOverlay::None,
                false,
                false,
                key,
            )
        };
        assert_eq!(detail_key(KeyCode::Char('j')), Some(Msg::Down));
        assert_eq!(detail_key(KeyCode::Char('q')), Some(Msg::Back));
        assert_eq!(detail_key(KeyCode::Tab), None);
        assert_eq!(detail_key(KeyCode::Char('s')), None);
    }

    /// GitHub issue #85: `c` toggles the overview between the attention
    /// queue and lifecycle columns, and only on the overview.
    #[test]
    fn c_toggles_the_overview_layout_only_on_the_overview() {
        assert_eq!(
            plain_key(&Screen::Overview, KeyCode::Char('c')),
            Some(Msg::ToggleOverviewLayout)
        );
        assert_eq!(plain_key(&Screen::Runs, KeyCode::Char('c')), None);
    }

    /// GitHub issue #116: `P` toggles autopilot on the board and the
    /// overview, and nowhere else.
    #[test]
    fn p_toggles_autopilot_on_the_board_and_overview() {
        for screen in [Screen::Board, Screen::Overview] {
            assert_eq!(
                plain_key(&screen, KeyCode::Char('P')),
                Some(Msg::ToggleAutopilot)
            );
        }
        assert_eq!(plain_key(&Screen::Runs, KeyCode::Char('P')), None);
        assert_eq!(
            plain_key(&Screen::Board, KeyCode::Char('p')),
            Some(Msg::OpenRank),
            "lowercase p still opens rank"
        );
    }

    /// `map_key` on `screen` with every overlay closed, in or out of board
    /// search mode.
    fn search_key(screen: Screen, board_searching: bool, key: KeyCode) -> Option<Msg> {
        map_key(
            &screen,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            RetroOverlay::None,
            board_searching,
            false,
            key,
        )
    }

    #[test]
    fn i_and_slash_start_search_on_the_board_only() {
        for key in [KeyCode::Char('i'), KeyCode::Char('/')] {
            assert_eq!(
                search_key(Screen::Board, false, key),
                Some(Msg::StartSearch)
            );
            for screen in [
                Screen::Detail,
                Screen::TransitionMenu,
                Screen::Rank,
                Screen::Runs,
                Screen::Retro,
                Screen::Overview,
            ] {
                assert_eq!(
                    search_key(screen, false, key),
                    None,
                    "{key:?} should be unbound on {screen:?}"
                );
            }
        }
    }

    #[test]
    fn search_mode_routes_every_printable_key_into_the_query() {
        for c in ['q', 'w', 'M', '?', 'f', 'i', '/', 'j', 'k', ' ', 'P'] {
            assert_eq!(
                search_key(Screen::Board, true, KeyCode::Char(c)),
                Some(Msg::SearchChar(c)),
                "`{c}` should be typed into the query in search mode"
            );
        }
    }

    #[test]
    fn search_mode_binds_backspace_enter_and_esc() {
        let cases = [
            (KeyCode::Backspace, Some(Msg::SearchBackspace)),
            (KeyCode::Enter, Some(Msg::SearchSubmit)),
            (KeyCode::Esc, Some(Msg::SearchCancel)),
            (KeyCode::Tab, None),
            (KeyCode::Down, None),
        ];
        for (key, expected) in cases {
            assert_eq!(search_key(Screen::Board, true, key), expected, "{key:?}");
        }
    }

    #[test]
    fn search_mode_takes_precedence_over_overlays() {
        let msg = map_key(
            &Screen::Board,
            true,
            true,
            false,
            true,
            true,
            true,
            false,
            true,
            true,
            RetroOverlay::None,
            true,
            false,
            KeyCode::Char('q'),
        );
        assert_eq!(msg, Some(Msg::SearchChar('q')));
    }

    #[test]
    fn search_mode_is_ignored_off_the_board() {
        assert_eq!(
            search_key(Screen::Runs, true, KeyCode::Char('q')),
            Some(Msg::Back)
        );
    }

    /// `map_key` on `screen` with every overlay closed, with the board's
    /// broadcast input open or closed.
    fn broadcast_key(screen: Screen, board_broadcasting: bool, key: KeyCode) -> Option<Msg> {
        map_key(
            &screen,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            RetroOverlay::None,
            false,
            board_broadcasting,
            key,
        )
    }

    #[test]
    fn capital_c_starts_a_broadcast_on_the_board_only() {
        assert_eq!(
            broadcast_key(Screen::Board, false, KeyCode::Char('C')),
            Some(Msg::StartBroadcast)
        );
        assert_eq!(
            broadcast_key(Screen::Overview, false, KeyCode::Char('C')),
            None
        );
    }

    #[test]
    fn broadcast_input_types_every_printable_key_and_binds_enter_and_esc() {
        for c in ['q', 'C', '?', ' ', 'M'] {
            assert_eq!(
                broadcast_key(Screen::Board, true, KeyCode::Char(c)),
                Some(Msg::BroadcastChar(c))
            );
        }
        let cases = [
            (KeyCode::Backspace, Some(Msg::BroadcastBackspace)),
            (KeyCode::Enter, Some(Msg::BroadcastSubmit)),
            (KeyCode::Esc, Some(Msg::BroadcastCancel)),
            (KeyCode::Down, None),
        ];
        for (key, expected) in cases {
            assert_eq!(broadcast_key(Screen::Board, true, key), expected, "{key:?}");
        }
    }
}
