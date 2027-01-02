use crate::command_input::{CommandInput, Move};
use crate::history::History;

use crate::fixed_length_grapheme_string::FixedLengthGraphemeString;
use crate::history::Command;
use crate::history_cleaner;
use crate::settings::{InterfaceView, KeyBinding, KeyScheme, ResultFilter};
use crate::settings::{ResultSort, Settings};
use chrono::{Duration, TimeZone, Utc};
use crossterm::event::KeyCode::Char;
#[cfg(all(unix, not(target_os = "macos")))]
use crossterm::event::poll;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, read};
use crossterm::style::{Color, Print, SetBackgroundColor, SetForegroundColor};
use crossterm::terminal::{self, LeaveAlternateScreen};
use crossterm::terminal::{Clear, ClearType, EnterAlternateScreen};
use crossterm::{cursor, execute, queue};
use humantime::format_duration;
use std::io::{Write, stdout};
use std::string::String;
#[cfg(all(unix, not(target_os = "macos")))]
use std::{fs::File, os::fd::AsRawFd, time::Duration as StdDuration};

pub struct Interface<'a> {
    history: &'a History,
    settings: &'a Settings,
    input: CommandInput,
    selection: usize,
    matches: Vec<Command>,
    debug: bool,
    run: bool,
    delete_requests: Vec<String>,
    menu_mode: MenuMode,
    in_vim_insert_mode: bool,
    result_sort: ResultSort,
    result_filter: ResultFilter,
}

pub struct SelectionResult {
    /// Whether the user requested to run the resulting command immediately.
    pub run: bool,
    /// The command string the user selected, if any.
    pub selection: Option<String>,
    /// Commands the user has requested be deleted from shell history.
    pub delete_requests: Vec<String>,
}

pub enum MoveSelection {
    Up,
    Down,
}

#[derive(PartialEq, Eq)]
pub enum MenuMode {
    Normal,
    ConfirmDelete,
}

impl MenuMode {
    fn text(&self, interface: &Interface, width: usize) -> String {
        if *self == MenuMode::ConfirmDelete {
            return String::from("Delete selected command from the history? (Y/N)");
        }

        let (title, esc) = match interface.settings.key_scheme {
            KeyScheme::Emacs => ("McFly", "Exit"),
            KeyScheme::Vim if interface.in_vim_insert_mode => ("McFly (Ins)", "Cmd"),
            KeyScheme::Vim => ("McFly (Cmd)", "Exit"),
        };
        let edit_key = interface.settings.edit_key;
        let delete_key = interface.settings.delete_key;
        let (action, short_action) = match (
            interface.settings.tab_cycles,
            interface.settings.disable_run_command,
            edit_key == KeyBinding::default_edit(),
        ) {
            (true, true, true) => (
                String::from("⏎ - Edit | TAB - Next"),
                String::from("⏎ Edit | TAB Next"),
            ),
            (true, false, true) => (
                String::from("⏎ - Run | TAB - Next"),
                String::from("⏎ Run | TAB Next"),
            ),
            (true, true, false) => (
                format!("⏎, {edit_key} - Edit | TAB - Next"),
                format!("⏎, {edit_key} Edit | TAB Next"),
            ),
            (true, false, false) => (
                format!("⏎ - Run | {edit_key} - Edit | TAB - Next"),
                format!("⏎ Run | {edit_key} Edit | TAB Next"),
            ),
            (false, true, _) => (
                format!("⏎, {edit_key} - Edit"),
                format!("⏎, {edit_key} Edit"),
            ),
            (false, false, _) => (
                format!("⏎ - Run | {edit_key} - Edit"),
                format!("⏎ Run | {edit_key} Edit"),
            ),
        };
        let sort = match interface.result_sort {
            ResultSort::Rank => "Rank",
            ResultSort::LastRun => "Time",
        };
        let (filter, short_filter) = match interface.result_filter {
            ResultFilter::Global => ("All Directories", "All Dirs"),
            ResultFilter::CurrentDirectory => ("This Directory", "This Dir"),
        };

        let full = format!(
            "{title} | ESC - {esc} | {action} | F1 - {sort} Sort | {delete_key} - Delete | F3 - {filter}"
        );
        if full.chars().count() <= width {
            full
        } else {
            let mut compact = format!(
                "{title} | ESC {esc} | {short_action} | F1 {sort} | {delete_key} Delete | F3 {short_filter}"
            );
            if let Some((end, _)) = compact.char_indices().nth(width) {
                compact.truncate(end);
            }
            compact
        }
    }

    fn bg(&self, normal: Color) -> Color {
        match *self {
            MenuMode::Normal => normal,
            MenuMode::ConfirmDelete => Color::Red,
        }
    }
}

const PROMPT_LINE_INDEX: u16 = 3;
const INFO_LINE_INDEX: u16 = 1;
const RESULTS_TOP_INDEX: u16 = 5;

impl<'a> Interface<'a> {
    pub fn new(settings: &'a Settings, history: &'a History) -> Interface<'a> {
        Interface {
            history,
            settings,
            input: CommandInput::from(settings.command.clone()),
            selection: 0,
            matches: Vec::new(),
            debug: settings.debug,
            run: false,
            delete_requests: Vec::new(),
            menu_mode: MenuMode::Normal,
            in_vim_insert_mode: true,
            result_sort: settings.result_sort.clone(),
            result_filter: settings.result_filter.clone(),
        }
    }

    pub fn display(&mut self) -> SelectionResult {
        self.build_cache_table();
        self.select();

        let command = self.input.command.clone();

        if command.chars().any(|c| !c.is_whitespace()) {
            self.history.record_selected_from_ui(
                &command,
                &self.settings.session_id,
                &self.settings.dir,
            );
            SelectionResult {
                run: self.run,
                selection: Some(command),
                // Remove delete_requests from the Interface, in case it's used to display() again.
                delete_requests: self.delete_requests.split_off(0),
            }
        } else {
            SelectionResult {
                run: self.run,
                selection: None,
                delete_requests: self.delete_requests.split_off(0),
            }
        }
    }

    fn build_cache_table(&self) {
        self.history.build_cache_table(
            &self.settings.dir.clone(),
            &self.result_filter,
            &Some(self.settings.session_id.clone()),
            None,
            None,
            None,
            self.settings.limit,
        );
    }

    fn menubar<W: Write>(&self, screen: &mut W) {
        if !self.settings.disable_menu {
            let width = usize::from(terminal::size().unwrap().0.saturating_sub(1));

            queue!(
                screen,
                cursor::Hide,
                cursor::MoveTo(0, self.info_line_index()),
                Clear(ClearType::CurrentLine),
                SetBackgroundColor(self.menu_mode.bg(self.settings.colors.menubar_bg)),
                SetForegroundColor(self.settings.colors.menubar_fg),
                cursor::MoveTo(1, self.info_line_index()),
                Print(format!(
                    "{text:width$}",
                    text = self.menu_mode.text(self, width)
                )),
                SetBackgroundColor(Color::Reset)
            )
            .unwrap();
        }
    }

    fn prompt<W: Write>(&self, screen: &mut W) {
        let prompt_line_index = self.prompt_line_index();
        let fg = if self.settings.lightmode {
            self.settings.colors.lightmode_colors.prompt
        } else {
            self.settings.colors.darkmode_colors.prompt
        };
        queue!(
            screen,
            cursor::MoveTo(1, prompt_line_index),
            SetForegroundColor(fg),
            Clear(ClearType::CurrentLine),
            Print(format!("{} {}", self.settings.prompt, self.input)),
            cursor::MoveTo(self.input.cursor as u16 + 3, prompt_line_index),
            cursor::Show
        )
        .unwrap();
    }

    fn debug_cursor<W: Write>(&self, screen: &mut W) {
        let result_top_index = self.result_top_index();
        queue!(
            screen,
            cursor::Hide,
            cursor::MoveTo(0, result_top_index + self.settings.results + 1)
        )
        .unwrap();
    }

    fn results<W: Write>(&mut self, screen: &mut W) {
        let result_top_index = self.result_top_index();
        queue!(screen, cursor::Hide, cursor::MoveTo(1, result_top_index)).unwrap();

        let (width, height): (u16, u16) = terminal::size().unwrap();
        let result_height = (height - RESULTS_TOP_INDEX) as usize
            + if self.is_screen_view_bottom() { 1 } else { 0 };

        if !self.matches.is_empty() && self.selection > self.matches.len() - 1 {
            self.selection = self.matches.len() - 1;
        }

        let mut index = 0;
        let in_page = self.selection < result_height;

        let view_range = if in_page {
            let len = result_height.min(self.matches.len());
            &self.matches[..len]
        } else {
            let offset = self.selection - result_height + 1;
            let len = (offset + result_height).min(self.matches.len());
            &self.matches[offset..len]
        };

        for command in view_range {
            let mut fg = if self.settings.lightmode {
                self.settings.colors.lightmode_colors.results_fg
            } else {
                self.settings.colors.darkmode_colors.results_fg
            };

            let mut highlight = if self.settings.lightmode {
                self.settings.colors.lightmode_colors.results_hl
            } else {
                self.settings.colors.darkmode_colors.results_hl
            };

            let mut bg = Color::Reset;

            if index == self.selection.min(result_height - 1) {
                if self.settings.lightmode {
                    fg = self.settings.colors.lightmode_colors.results_selection_fg;
                    bg = self.settings.colors.lightmode_colors.results_selection_bg;
                    highlight = self.settings.colors.lightmode_colors.results_selection_hl;
                } else {
                    fg = self.settings.colors.darkmode_colors.results_selection_fg;
                    bg = self.settings.colors.darkmode_colors.results_selection_bg;
                    highlight = self.settings.colors.darkmode_colors.results_selection_hl;
                }
            }

            let command_line_index = self.command_line_index(index as i16);
            queue!(
                screen,
                cursor::MoveTo(1, (command_line_index + result_top_index as i16) as u16),
                Clear(ClearType::CurrentLine),
                SetBackgroundColor(bg),
                SetForegroundColor(fg),
                Print(Interface::truncate_for_display(
                    command, width, highlight, fg, self.debug
                ))
            )
            .unwrap();

            if let Some(last_run) = command.last_run {
                queue!(
                    screen,
                    cursor::MoveTo(
                        width - 9,
                        (command_line_index + result_top_index as i16) as u16
                    )
                )
                .unwrap();

                let duration = &format_duration(
                    Duration::minutes(
                        Utc::now()
                            .signed_duration_since(Utc.timestamp_opt(last_run, 0).unwrap())
                            .num_minutes(),
                    )
                    .to_std()
                    .unwrap(),
                )
                .to_string()
                .split(' ')
                .take(2)
                .map(|s| {
                    s.replace("years", "y")
                        .replace("year", "y")
                        .replace("months", "mo")
                        .replace("month", "mo")
                        .replace("days", "d")
                        .replace("day", "d")
                        .replace("hours", "h")
                        .replace("hour", "h")
                        .replace("minutes", "m")
                        .replace("minute", "m")
                        .replace("0s", "< 1m")
                })
                .collect::<Vec<String>>()
                .join(" ");

                let timing_color = if self.settings.lightmode {
                    self.settings.colors.lightmode_colors.timing
                } else {
                    self.settings.colors.darkmode_colors.timing
                };
                queue!(
                    screen,
                    cursor::MoveTo(
                        width - 9,
                        (command_line_index + self.result_top_index() as i16) as u16
                    ),
                    SetForegroundColor(timing_color),
                    Print(format!("{duration:>9}")),
                    SetForegroundColor(Color::Reset),
                    SetBackgroundColor(Color::Reset)
                )
                .unwrap();
            }
            index += 1;
        }

        // Since we only clear by line instead of clearing the screen each update,
        //  we need to clear all the lines that may have previously had a command
        for i in index..result_height {
            let command_line_index = self.command_line_index(i as i16);
            queue!(
                screen,
                cursor::MoveTo(1, (command_line_index + result_top_index as i16) as u16),
                Clear(ClearType::CurrentLine)
            )
            .unwrap();
        }
    }

    #[allow(unused)]
    fn debug<W: Write, S: Into<String>>(&self, screen: &mut W, s: S) {
        queue!(
            screen,
            cursor::MoveTo(0, 0),
            Clear(ClearType::CurrentLine),
            Print(s.into())
        )
        .unwrap();

        screen.flush().unwrap();
    }

    fn move_selection(&mut self, direction: MoveSelection) {
        if self.is_screen_view_bottom() {
            match direction {
                MoveSelection::Up => {
                    self.selection += 1;
                }
                MoveSelection::Down => {
                    if self.selection > 0 {
                        self.selection -= 1;
                    }
                }
            }
        } else {
            match direction {
                MoveSelection::Up => {
                    if self.selection > 0 {
                        self.selection -= 1;
                    }
                }
                MoveSelection::Down => {
                    self.selection += 1;
                }
            }
        }
    }

    fn accept_selection(&mut self) {
        if !self.matches.is_empty() {
            self.input.set(&self.matches[self.selection].cmd);
        }
    }

    fn confirm(&mut self, confirmation: bool) {
        if confirmation && let MenuMode::ConfirmDelete = self.menu_mode {
            self.delete_selection();
        }
        self.menu_mode = MenuMode::Normal;
    }

    fn request_delete(&mut self) {
        if self.matches.is_empty() {
            return;
        }
        if self.settings.delete_without_confirm {
            self.delete_selection();
        } else {
            self.menu_mode = MenuMode::ConfirmDelete;
        }
    }

    fn delete_selection(&mut self) {
        if !self.matches.is_empty() {
            {
                let command = &self.matches[self.selection];
                history_cleaner::clean(self.settings, self.history, &command.cmd);
                self.delete_requests.push(command.cmd.clone());
            }
            self.build_cache_table();
            self.refresh_matches(false);
        }
    }

    fn refresh_matches(&mut self, reset_selection: bool) {
        if reset_selection {
            self.selection = 0;
        }
        self.matches = self.history.find_matches(
            &self.input.command,
            self.settings.results as i16,
            self.settings.fuzzy,
            &self.result_sort,
        );
    }

    fn switch_result_sort(&mut self) {
        match self.result_sort {
            ResultSort::Rank => self.result_sort = ResultSort::LastRun,
            ResultSort::LastRun => self.result_sort = ResultSort::Rank,
        }
    }

    fn switch_result_filter(&mut self) {
        self.result_filter = match self.result_filter {
            ResultFilter::Global => ResultFilter::CurrentDirectory,
            ResultFilter::CurrentDirectory => ResultFilter::Global,
        };
        self.build_cache_table();
    }

    fn select(&mut self) {
        // Watch the same descriptor crossterm reads from: stdin if it is a terminal,
        // otherwise /dev/tty (crossterm cannot read input if neither is a terminal).
        #[cfg(all(unix, not(target_os = "macos")))]
        let dev_tty = if unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
            None
        } else {
            File::open("/dev/tty").ok()
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        let tty_fd = dev_tty
            .as_ref()
            .map_or(libc::STDIN_FILENO, |tty| tty.as_raw_fd());

        let mut screen = stdout();
        terminal::enable_raw_mode().unwrap();
        queue!(screen, EnterAlternateScreen, Clear(ClearType::All)).unwrap();

        self.refresh_matches(true);
        self.results(&mut screen);
        self.menubar(&mut screen);
        self.prompt(&mut screen);

        screen.flush().unwrap();

        loop {
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                // Crossterm can spin indefinitely on EOF after a tty hangup.
                // A bounded poll lets us inspect the tty before calling read().
                // Not on macOS: its poll(2) does not work on terminal devices
                // (crossterm's own poll layer uses select() there for this reason).
                let ready = poll(StdDuration::from_millis(250));
                let mut fd = libc::pollfd {
                    fd: tty_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let result = unsafe { libc::poll(&mut fd, 1, 0) };
                if result > 0 && fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                {
                    std::process::exit(128 + libc::SIGHUP);
                }
                if result < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::Interrupted {
                        panic!("McFly error: failed to poll terminal: {error}");
                    }
                }
                if !ready.unwrap_or_else(|e| panic!("McFly error: failed to poll input: {e}")) {
                    continue;
                }
            }

            let event =
                read().unwrap_or_else(|e| panic!("McFly error: failed to read input {:?}", e));
            self.debug_cursor(&mut screen);

            match self.menu_mode {
                MenuMode::Normal => {
                    if self.handle_event(event) {
                        break;
                    }
                }
                MenuMode::ConfirmDelete => {
                    if let Event::Key(key_event) = event {
                        match key_event {
                            KeyEvent {
                                modifiers: KeyModifiers::CONTROL,
                                code: Char('c' | 'd' | 'g' | 'z' | 'r'),
                                ..
                            } => {
                                self.run = false;
                                self.input.clear();
                                break;
                            }
                            KeyEvent {
                                code: Char('y' | 'Y'),
                                ..
                            } => {
                                self.confirm(true);
                            }
                            KeyEvent {
                                code: Char('n' | 'N') | KeyCode::Esc,
                                ..
                            } => {
                                self.confirm(false);
                            }
                            _ => {}
                        }
                    }
                }
            }

            self.results(&mut screen);
            self.menubar(&mut screen);
            self.prompt(&mut screen);
            screen.flush().unwrap();
        }

        queue!(
            screen,
            Clear(ClearType::All),
            cursor::Show,
            LeaveAlternateScreen
        )
        .unwrap();
        terminal::disable_raw_mode().unwrap();
    }

    fn handle_event(&mut self, event: Event) -> bool {
        let key = match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => key,
            Event::Paste(s) if matches!(self.settings.key_scheme, KeyScheme::Emacs) => {
                for i in s.chars() {
                    self.input.insert(i);
                }
                self.refresh_matches(true);
                return false;
            }
            _ => return false,
        };

        let tab_cycles_key =
            self.settings.tab_cycles && matches!(key.code, KeyCode::Tab | KeyCode::BackTab);

        if tab_cycles_key && self.settings.edit_key == KeyBinding::default_edit() {
            let backwards =
                key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
            self.cycle_selection(backwards);
            return false;
        }

        if self.settings.edit_key.matches(key) {
            self.run = false;
            self.accept_selection();
            return true;
        }

        if self.settings.delete_key.matches(key) {
            self.request_delete();
            return false;
        }

        if tab_cycles_key {
            let backwards =
                key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
            self.cycle_selection(backwards);
            return false;
        }

        match self.settings.key_scheme {
            KeyScheme::Emacs => self.handle_emacs_keyevent(key),
            KeyScheme::Vim => self.select_with_vim_key_scheme(key),
        }
    }

    // Follow result order regardless of which end of the screen holds the prompt.
    fn cycle_selection(&mut self, backwards: bool) {
        let count = self.matches.len();
        if count == 0 {
            return;
        }
        self.selection = if backwards {
            self.selection.checked_sub(1).unwrap_or(count - 1)
        } else {
            (self.selection + 1) % count
        };
    }

    fn handle_emacs_keyevent(&mut self, event: KeyEvent) -> bool {
        match event {
            KeyEvent {
                code: KeyCode::Enter | Char('\r' | '\n'),
                ..
            }
            | KeyEvent {
                modifiers: KeyModifiers::CONTROL,
                code: Char('j'),
                ..
            } => {
                self.run = !self.settings.disable_run_command;
                self.accept_selection();
                return true;
            }

            KeyEvent {
                modifiers: KeyModifiers::CONTROL,
                code: Char('c' | 'g' | 'z' | 'r'),
                ..
            }
            | KeyEvent {
                code: KeyCode::Esc, ..
            } => {
                self.run = false;
                self.input.clear();
                return true;
            }

            KeyEvent {
                modifiers: KeyModifiers::CONTROL,
                code,
                ..
            } => match code {
                Char('b') => self.input.move_cursor(Move::Backward),
                Char('f') => self.input.move_cursor(Move::Forward),
                Char('a') => self.input.move_cursor(Move::BOL),
                Char('e') => self.input.move_cursor(Move::EOL),
                Char('v') => self.debug = !self.debug,
                Char('k') => {
                    self.input.delete(Move::EOL);
                    self.refresh_matches(true);
                }
                Char('u') => {
                    self.input.delete(Move::BOL);
                    self.refresh_matches(true);
                }
                Char('w') => {
                    self.input.delete(Move::BackwardWord);
                    self.refresh_matches(true);
                }
                Char('p') => self.move_selection(MoveSelection::Up),
                Char('n') => self.move_selection(MoveSelection::Down),
                Char('h') => {
                    self.input.delete(Move::Backward);
                    self.refresh_matches(true);
                }
                Char('d') => {
                    self.input.delete(Move::Forward);
                    self.refresh_matches(true);
                }
                _ => {}
            },

            KeyEvent {
                modifiers: KeyModifiers::ALT,
                code: Char('\x08' | '\x7f'),
                ..
            } => {
                self.input.delete(Move::BackwardWord);
                self.refresh_matches(true);
            }

            KeyEvent {
                modifiers: KeyModifiers::ALT,
                code,
                ..
            } => match code {
                Char('b') => self.input.move_cursor(Move::BackwardWord),
                Char('f') => self.input.move_cursor(Move::ForwardWord),
                Char('d') => {
                    self.input.delete(Move::ForwardWord);
                    self.refresh_matches(true);
                }
                _ => {}
            },

            KeyEvent {
                code: KeyCode::Left,
                ..
            } => self.input.move_cursor(Move::Backward),

            KeyEvent {
                code: KeyCode::Right,
                ..
            } => self.input.move_cursor(Move::Forward),

            KeyEvent {
                code: KeyCode::Up | KeyCode::PageUp,
                ..
            } => self.move_selection(MoveSelection::Up),

            KeyEvent {
                code: KeyCode::Down | KeyCode::PageDown,
                ..
            } => self.move_selection(MoveSelection::Down),

            KeyEvent {
                code: KeyCode::Backspace,
                ..
            } => {
                self.input.delete(Move::Backward);
                self.refresh_matches(true);
            }

            KeyEvent {
                code: KeyCode::Delete,
                ..
            } => {
                self.input.delete(Move::Forward);
                self.refresh_matches(true);
            }

            KeyEvent {
                code: KeyCode::Home,
                ..
            } => self.input.move_cursor(Move::BOL),

            KeyEvent {
                code: KeyCode::End, ..
            } => self.input.move_cursor(Move::EOL),

            KeyEvent { code: Char(c), .. } => {
                self.input.insert(c);
                self.refresh_matches(true);
            }

            KeyEvent {
                code: KeyCode::F(1),
                ..
            } => {
                self.switch_result_sort();
                self.refresh_matches(true);
            }

            KeyEvent {
                code: KeyCode::F(3),
                ..
            } => {
                self.switch_result_filter();
                self.refresh_matches(true);
            }
            _ => {}
        }

        false
    }

    fn select_with_vim_key_scheme(&mut self, event: KeyEvent) -> bool {
        if self.in_vim_insert_mode {
            match event {
                KeyEvent {
                    code: KeyCode::Enter,
                    ..
                }
                | KeyEvent {
                    modifiers: KeyModifiers::CONTROL,
                    code: Char('j'),
                    ..
                } => {
                    self.run = !self.settings.disable_run_command;
                    self.accept_selection();
                    return true;
                }

                KeyEvent {
                    modifiers: KeyModifiers::CONTROL,
                    code: Char('c' | 'g' | 'z' | 'r'),
                    ..
                } => {
                    self.run = false;
                    self.input.clear();
                    return true;
                }

                KeyEvent {
                    code: KeyCode::Left,
                    ..
                } => self.input.move_cursor(Move::Backward),
                KeyEvent {
                    code: KeyCode::Right,
                    ..
                } => self.input.move_cursor(Move::Forward),

                KeyEvent {
                    code: KeyCode::Up | KeyCode::PageUp,
                    ..
                }
                | KeyEvent {
                    modifiers: KeyModifiers::CONTROL,
                    code: Char('u' | 'p'),
                    ..
                } => self.move_selection(MoveSelection::Up),

                KeyEvent {
                    code: KeyCode::Down | KeyCode::PageDown,
                    ..
                }
                | KeyEvent {
                    modifiers: KeyModifiers::CONTROL,
                    code: Char('d' | 'n'),
                    ..
                } => self.move_selection(MoveSelection::Down),

                KeyEvent {
                    code: KeyCode::Esc, ..
                } => self.in_vim_insert_mode = false,
                KeyEvent {
                    code: KeyCode::Backspace,
                    ..
                } => {
                    self.input.delete(Move::Backward);
                    self.refresh_matches(true);
                }
                KeyEvent {
                    code: KeyCode::Delete,
                    ..
                } => {
                    self.input.delete(Move::Forward);
                    self.refresh_matches(true);
                }
                KeyEvent {
                    code: KeyCode::Home,
                    ..
                } => self.input.move_cursor(Move::BOL),
                KeyEvent {
                    code: KeyCode::End, ..
                } => self.input.move_cursor(Move::EOL),
                KeyEvent { code: Char(c), .. } => {
                    self.input.insert(c);
                    self.refresh_matches(true);
                }
                KeyEvent {
                    code: KeyCode::F(1),
                    ..
                } => {
                    self.switch_result_sort();
                    self.refresh_matches(true);
                }
                KeyEvent {
                    code: KeyCode::F(3),
                    ..
                } => {
                    self.switch_result_filter();
                    self.refresh_matches(true);
                }
                _ => {}
            }
        } else {
            match event {
                KeyEvent {
                    code: KeyCode::Enter,
                    ..
                }
                | KeyEvent {
                    modifiers: KeyModifiers::CONTROL,
                    code: Char('j'),
                    ..
                } => {
                    self.run = !self.settings.disable_run_command;
                    self.accept_selection();
                    return true;
                }

                KeyEvent {
                    modifiers: KeyModifiers::CONTROL,
                    code: Char('c' | 'g' | 'z' | 'r'),
                    ..
                }
                | KeyEvent {
                    code: KeyCode::Esc, ..
                } => {
                    self.run = false;
                    self.input.clear();
                    return true;
                }

                KeyEvent {
                    code: KeyCode::Left | Char('h'),
                    ..
                } => self.input.move_cursor(Move::Backward),
                KeyEvent {
                    code: KeyCode::Right | Char('l'),
                    ..
                } => self.input.move_cursor(Move::Forward),

                KeyEvent {
                    code: KeyCode::Up | KeyCode::PageUp | Char('k'),
                    ..
                }
                | KeyEvent {
                    modifiers: KeyModifiers::CONTROL,
                    code: Char('u'),
                    ..
                } => self.move_selection(MoveSelection::Up),

                KeyEvent {
                    code: KeyCode::Down | KeyCode::PageDown | Char('j'),
                    ..
                }
                | KeyEvent {
                    modifiers: KeyModifiers::CONTROL,
                    code: Char('d'),
                    ..
                } => self.move_selection(MoveSelection::Down),

                KeyEvent {
                    code: Char('b' | 'e'),
                    ..
                } => self.input.move_cursor(Move::BackwardWord),
                KeyEvent {
                    code: Char('w'), ..
                } => self.input.move_cursor(Move::ForwardWord),
                KeyEvent {
                    code: Char('0' | '^'),
                    ..
                } => self.input.move_cursor(Move::BOL),
                KeyEvent {
                    code: Char('$'), ..
                } => self.input.move_cursor(Move::EOL),

                KeyEvent {
                    code: Char('i' | 'a'),
                    ..
                } => self.in_vim_insert_mode = true,

                KeyEvent {
                    code: KeyCode::Backspace,
                    ..
                } => {
                    self.input.delete(Move::Backward);
                    self.refresh_matches(true);
                }
                KeyEvent {
                    code: KeyCode::Delete | Char('x'),
                    ..
                } => {
                    self.input.delete(Move::Forward);
                    self.refresh_matches(true);
                }
                KeyEvent {
                    code: KeyCode::Home,
                    ..
                } => self.input.move_cursor(Move::BOL),
                KeyEvent {
                    code: KeyCode::End, ..
                } => self.input.move_cursor(Move::EOL),

                KeyEvent {
                    code: KeyCode::F(1),
                    ..
                } => {
                    self.switch_result_sort();
                    self.refresh_matches(true);
                }
                KeyEvent {
                    code: KeyCode::F(3),
                    ..
                } => {
                    self.switch_result_filter();
                    self.refresh_matches(true);
                }
                _ => {}
            }
        }

        false
    }

    fn truncate_for_display(
        command: &Command,
        width: u16,
        highlight_color: Color,
        base_color: Color,
        debug: bool,
    ) -> String {
        let debug_space = if debug { 90 } else { 0 };
        let max_grapheme_length = if width > debug_space {
            width - debug_space - 9
        } else {
            11
        };
        let mut out = FixedLengthGraphemeString::empty(max_grapheme_length);

        let mut match_indices = command.match_indices.iter().peekable();

        for (i, c) in command.cmd.char_indices() {
            match match_indices.peek() {
                Some(&&j) if i == j => {
                    let _ = match_indices.next();
                    execute!(out, SetForegroundColor(highlight_color)).unwrap();
                    out.push_grapheme_str(c);
                }
                _ => {
                    execute!(out, SetForegroundColor(base_color)).unwrap();
                    out.push_grapheme_str(c);
                }
            }
        }

        if debug {
            out.max_grapheme_length += debug_space;
            out.push_grapheme_str("  ");
            execute!(out, SetForegroundColor(Color::Blue)).unwrap();
            out.push_grapheme_str(format!("rnk: {:.*} ", 2, command.rank));
            out.push_grapheme_str(format!("age: {:.*} ", 2, command.features.age_factor));
            out.push_grapheme_str(format!("lng: {:.*} ", 2, command.features.length_factor));
            out.push_grapheme_str(format!("ext: {:.*} ", 0, command.features.exit_factor));
            out.push_grapheme_str(format!(
                "r_ext: {:.*} ",
                0, command.features.recent_failure_factor
            ));
            out.push_grapheme_str(format!("dir: {:.*} ", 3, command.features.dir_factor));
            out.push_grapheme_str(format!(
                "s_dir: {:.*} ",
                3, command.features.selected_dir_factor
            ));
            out.push_grapheme_str(format!("ovlp: {:.*} ", 3, command.features.overlap_factor));
            out.push_grapheme_str(format!(
                "i_ovlp: {:.*} ",
                3, command.features.immediate_overlap_factor
            ));
            out.push_grapheme_str(format!(
                "occ: {:.*}",
                2, command.features.occurrences_factor
            ));
            out.push_grapheme_str(format!(
                "s_occ: {:.*} ",
                2, command.features.selected_occurrences_factor
            ));
            execute!(out, SetForegroundColor(base_color)).unwrap();
        }

        out.string
    }

    fn result_top_index(&self) -> u16 {
        let (_width, height): (u16, u16) = terminal::size().unwrap();

        if self.is_screen_view_bottom() {
            return height - RESULTS_TOP_INDEX;
        }
        RESULTS_TOP_INDEX
    }

    fn prompt_line_index(&self) -> u16 {
        let (_width, height): (u16, u16) = terminal::size().unwrap();
        if self.is_screen_view_bottom() {
            return height - PROMPT_LINE_INDEX;
        }
        PROMPT_LINE_INDEX
    }

    fn info_line_index(&self) -> u16 {
        let (_width, height): (u16, u16) = terminal::size().unwrap();
        if self.is_screen_view_bottom() {
            return height;
        }
        INFO_LINE_INDEX
    }

    fn command_line_index(&self, index: i16) -> i16 {
        if self.is_screen_view_bottom() {
            return -index;
        }
        index
    }

    fn is_screen_view_bottom(&self) -> bool {
        self.settings.interface_view == InterfaceView::Bottom
    }
}

// TODO:
// Ctrl('X') + Ctrl('U') => undo
// Ctrl('X') + Ctrl('G') => abort
// Meta('c') => capitalize word
// Meta('l') => downcase word
// Meta('t') => transpose words
// Meta('u') => upcase word
// Meta('y') => yank pop
// Ctrl('r') => reverse history search
// Ctrl('s') => forward history search
// Ctrl('t') => transpose characters
// Ctrl('q') | Ctrl('v') => quoted insert
// Ctrl('y') => yank
// Ctrl('_') => undo

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> History {
        History {
            connection: rusqlite::Connection::open_in_memory().unwrap(),
            network: Default::default(),
        }
    }

    fn press(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn tab_cycles_without_replacing_the_query() {
        let history = history();
        for (key_scheme, insert) in [
            (KeyScheme::Emacs, false),
            (KeyScheme::Vim, true),
            (KeyScheme::Vim, false),
        ] {
            let settings = Settings {
                key_scheme,
                tab_cycles: true,
                disable_run_command: true,
                command: "git".into(),
                ..Settings::default()
            };
            let mut ui = Interface::new(&settings, &history);
            ui.in_vim_insert_mode = insert;
            ui.matches = ["git log", "git diff", "git status"]
                .map(|cmd| Command {
                    cmd: cmd.into(),
                    ..Command::default()
                })
                .into();

            for (code, expected) in [(KeyCode::BackTab, 2), (KeyCode::Tab, 0), (KeyCode::Tab, 1)] {
                assert!(!ui.handle_event(press(code)));
                assert_eq!(ui.selection, expected);
                assert_eq!(ui.input.command, "git");
            }
            // Some terminals report Shift+Tab as a modified Tab.
            let mut shifted = KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT);
            assert!(!ui.handle_event(Event::Key(shifted)));
            assert_eq!(ui.selection, 0);
            shifted.kind = KeyEventKind::Release;
            assert!(!ui.handle_event(Event::Key(shifted)));
            assert_eq!(ui.selection, 0);
            assert!(!ui.handle_event(press(KeyCode::Tab)));

            let menu = MenuMode::Normal.text(&ui, 79);
            assert!(menu.contains("TAB Next"));
            assert!(menu.ends_with("F3 All Dirs"));
            assert!(!ui.handle_event(press(KeyCode::F(2))));
            assert!(ui.menu_mode == MenuMode::ConfirmDelete);
            ui.confirm(false);
            assert!(ui.handle_event(press(KeyCode::Enter)));
            assert_eq!(ui.input.command, "git diff");
            assert!(!ui.run);
        }
    }

    #[test]
    fn tab_cycling_keeps_empty_and_single_result_searches_open() {
        let history = history();
        let settings = Settings {
            tab_cycles: true,
            ..Settings::default()
        };
        let mut ui = Interface::new(&settings, &history);
        assert!(!ui.handle_event(press(KeyCode::F(2))));
        assert!(ui.menu_mode == MenuMode::Normal);
        for count in 0..=1 {
            ui.matches.resize(count, Command::default());
            for code in [KeyCode::Tab, KeyCode::BackTab] {
                assert!(!ui.handle_event(press(code)));
                assert_eq!(ui.selection, 0);
            }
        }
        assert!(ui.handle_event(press(KeyCode::Enter)));
        assert!(ui.run);
    }

    #[test]
    fn tab_still_edits_by_default() {
        let history = history();
        let settings = Settings::default();
        let mut ui = Interface::new(&settings, &history);
        ui.matches.push(Command {
            cmd: "git diff".into(),
            ..Command::default()
        });
        assert!(!ui.handle_event(press(KeyCode::BackTab)));
        assert!(ui.handle_event(press(KeyCode::Tab)));
        assert_eq!(ui.input.command, "git diff");
        assert!(!ui.run);
    }

    #[test]
    fn menu_fits_an_80_column_terminal() {
        let history = history();
        for key_scheme in [KeyScheme::Emacs, KeyScheme::Vim] {
            let settings = Settings {
                key_scheme,
                ..Settings::default()
            };
            let mut ui = Interface::new(&settings, &history);
            for insert in [true, false] {
                ui.in_vim_insert_mode = insert;
                for (filter, label) in [
                    (ResultFilter::Global, "F3 All Dirs"),
                    (ResultFilter::CurrentDirectory, "F3 This Dir"),
                ] {
                    ui.result_filter = filter;
                    let bar = MenuMode::Normal.text(&ui, 79);
                    assert!(bar.chars().count() <= 79, "{bar}");
                    assert!(bar.ends_with(label), "{bar}");
                    assert!(MenuMode::Normal.text(&ui, 120).contains("F1 - Rank Sort"));
                    assert_eq!(MenuMode::Normal.text(&ui, 40).chars().count(), 40);
                }
            }
        }
    }

    #[test]
    fn custom_delete_and_edit_keys_work_in_all_modes() {
        let history = history();
        for (key_scheme, insert) in [
            (KeyScheme::Emacs, false),
            (KeyScheme::Vim, true),
            (KeyScheme::Vim, false),
        ] {
            let settings = Settings {
                key_scheme,
                delete_key: "ctrl-d".parse().unwrap(),
                edit_key: "f4".parse().unwrap(),
                ..Settings::default()
            };
            let mut ui = Interface::new(&settings, &history);
            ui.in_vim_insert_mode = insert;
            ui.matches.push(Command {
                cmd: "echo hi".into(),
                ..Command::default()
            });

            // Default keys no longer trigger delete or edit.
            assert!(!ui.handle_event(press(KeyCode::F(2))));
            assert!(ui.menu_mode == MenuMode::Normal);
            assert!(!ui.handle_event(press(KeyCode::Tab)));
            assert_eq!(ui.input.command, "");

            // Custom delete key works in every scheme and mode.
            assert!(!ui.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char('d'),
                KeyModifiers::CONTROL,
            ))));
            assert!(ui.menu_mode == MenuMode::ConfirmDelete);
            ui.confirm(false);

            // Menu reflects custom bindings.
            let menu = MenuMode::Normal.text(&ui, 120);
            assert!(menu.contains("F4 - Edit"), "{menu}");
            assert!(menu.contains("Ctrl-D - Delete"), "{menu}");

            // Custom edit key accepts without running.
            assert!(ui.handle_event(press(KeyCode::F(4))));
            assert_eq!(ui.input.command, "echo hi");
            assert!(!ui.run);
        }
    }

    #[test]
    fn custom_edit_key_works_alongside_tab_cycles() {
        let history = history();
        let settings = Settings {
            tab_cycles: true,
            edit_key: "alt-e".parse().unwrap(),
            ..Settings::default()
        };
        let mut ui = Interface::new(&settings, &history);
        ui.matches = ["first", "second"]
            .map(|cmd| Command {
                cmd: cmd.into(),
                ..Command::default()
            })
            .into();

        assert!(!ui.handle_event(press(KeyCode::Tab)));
        assert_eq!(ui.selection, 1);

        let menu = MenuMode::Normal.text(&ui, 120);
        assert!(menu.contains("Alt-E - Edit | TAB - Next"), "{menu}");

        assert!(ui.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('e'),
            KeyModifiers::ALT,
        ))));
        assert_eq!(ui.input.command, "second");
        assert!(!ui.run);
    }
}
