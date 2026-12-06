use crate::settings::HistoryFormat;
use regex::Regex;
use std::env;
use std::fmt;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

fn read_ignoring_utf_errors(path: &Path) -> String {
    let mut f =
        File::open(path).unwrap_or_else(|_| panic!("McFly error: {:?} file not found", path));
    let mut buffer = Vec::new();
    f.read_to_end(&mut buffer)
        .unwrap_or_else(|_| panic!("McFly error: Unable to read from {:?}", path));
    String::from_utf8_lossy(&buffer).to_string()
}

fn read_bytes(path: &Path) -> Vec<u8> {
    let mut f =
        File::open(path).unwrap_or_else(|_| panic!("McFly error: {:?} file not found", path));
    let mut buffer = Vec::new();
    f.read_to_end(&mut buffer)
        .unwrap_or_else(|_| panic!("McFly error: Unable to read from {:?}", path));
    buffer
}

// Zsh uses a meta char (0x83) to signify that the next character should be ^ 32.
fn unmetafy(mut buffer: Vec<u8>) -> String {
    for index in (0..buffer.len()).rev() {
        if buffer[index] == 0x83 && index + 1 < buffer.len() {
            buffer.remove(index);
            buffer[index] ^= 32;
        }
    }
    String::from_utf8_lossy(&buffer).to_string()
}

/// Splits file contents into physical lines, dropping the empty piece after a final newline.
fn physical_lines(contents: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = contents.split(|b| *b == b'\n').collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

/// Writes the lines that survived an edit back out, byte for byte, with a trailing newline.
fn write_lines(path: &Path, lines: &[&[u8]]) {
    let mut out = Vec::new();
    for line in lines {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    fs::write(path, out).unwrap_or_else(|_| panic!("McFly error: Unable to update {:?}", path));
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|err| panic!("McFly error: Time went backwards ({err})"))
        .as_secs() as i64
}

/// Whether `line` ends in a backslash followed by zero or more spaces. zsh adds a space to
/// the end of such a command when it writes it, and removes one when it reads it back.
fn ends_with_backslash_and_spaces(line: &[u8]) -> bool {
    let without_spaces = line.len() - line.iter().rev().take_while(|b| **b == b' ').count();
    without_spaces > 0 && line[without_spaces - 1] == b'\\'
}

/// One entry of a zsh history file, and the physical lines it was read from.
struct ZshEntry {
    /// The first physical line of the entry.
    start: usize,
    /// One past the last physical line of the entry.
    end: usize,
    command: String,
    /// The timestamp from the extended history prefix, if there was one.
    when: Option<i64>,
}

/// Parses zsh history the way zsh reads it back in: a line ending in a backslash continues
/// onto the next line (zsh writes embedded newlines as backslash-newline), and a final
/// backslash followed by spaces has one space removed (zsh adds that space so that a command
/// ending in a backslash is not read as a continuation). This holds for both plain and extended history.
fn zsh_entries(lines: &[&[u8]]) -> Vec<ZshEntry> {
    let prefix_regex = Regex::new(r"^: ([0-9]+):[0-9]+;").unwrap();
    let mut entries = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].is_empty() {
            i += 1;
            continue;
        }
        let start = i;
        let mut buffer = lines[i].to_vec();
        while buffer.last() == Some(&b'\\') && i + 1 < lines.len() {
            buffer.pop();
            buffer.push(b'\n');
            i += 1;
            buffer.extend_from_slice(lines[i]);
        }
        if ends_with_backslash_and_spaces(&buffer) && buffer.last() == Some(&b' ') {
            buffer.pop();
        }
        i += 1;

        let text = unmetafy(buffer);
        let (when, command) = match prefix_regex.captures(&text) {
            Some(captures) => (
                captures[1].parse::<i64>().ok(),
                text[captures[0].len()..].to_string(),
            ),
            None => (None, text),
        };
        entries.push(ZshEntry {
            start,
            end: i,
            command,
            when,
        });
    }
    entries
}

/// Groups the lines of McFly's per-session bash history file into commands.
///
/// With `HISTTIMEFORMAT` set, bash writes a `#<epoch>` line before each command, which is
/// what lets a multi-line command (`shopt -s lithist`) be told apart from several commands.
/// Lines before the first timestamp are single commands, as are `#mcfly:` search markers.
///
/// This is only used on `$MCFLY_HISTORY`. `$HISTFILE` also has commands that McFly appended
/// without a timestamp, so grouping there would merge unrelated commands.
fn bash_session_commands(contents: &str) -> Vec<String> {
    let zsh_timestamp_and_duration_regex = Regex::new(r"^: [0-9]+:[0-9]+;").unwrap();
    let mut commands = Vec::new();
    let mut group: Option<Vec<&str>> = None;

    fn flush(group: &mut Option<Vec<&str>>, commands: &mut Vec<String>) {
        if let Some(mut lines) = group.take() {
            while lines.last().is_some_and(|line| line.is_empty()) {
                lines.pop();
            }
            // A timestamp with nothing after it still counts, as an empty command, so that the
            // last command is not taken from before it.
            commands.push(lines.join("\n"));
        }
    }

    for line in contents.split('\n') {
        if has_leading_timestamp(line) {
            flush(&mut group, &mut commands);
            group = Some(Vec::new());
        } else if line.starts_with("#mcfly:") {
            flush(&mut group, &mut commands);
            commands.push(line.to_string());
        } else if let Some(lines) = group.as_mut() {
            lines.push(line);
        } else if !line.is_empty() {
            commands.push(
                zsh_timestamp_and_duration_regex
                    .replace(line, "")
                    .into_owned(),
            );
        }
    }
    flush(&mut group, &mut commands);
    commands
}

#[allow(clippy::if_same_then_else)]
fn has_leading_timestamp(line: &str) -> bool {
    let mut matched_chars = 0;

    for (index, c) in line.chars().enumerate() {
        if index == 0 && c == '#' {
            matched_chars += 1;
        } else if index > 0 && index < 11 && (c.is_ascii_digit()) {
            matched_chars += 1;
        } else if index > 11 {
            break;
        }
    }

    matched_chars == 11
}

#[must_use]
pub fn history_file_path() -> PathBuf {
    let path = PathBuf::from(
        env::var("HISTFILE")
            .or_else(|_| env::var("MCFLY_HISTFILE"))
            .unwrap_or_else(|err| {
                panic!(
            "McFly error: Please ensure HISTFILE or MCFLY_HISTFILE is set for your shell ({err})"
        )
            }),
    );
    fs::canonicalize(path).unwrap_or_else(|err| {
        panic!("McFly error: The contents of $HISTFILE/$MCFLY_HISTFILE appears invalid ({err})")
    })
}

/// Represents each entry in a history file.
#[derive(Debug)]
pub struct HistoryCommand {
    /// The user's command.
    pub command: String,
    /// When the command was run, in seconds since Unix epoch.
    pub when: i64,
    /// The format of the file, so we can write the record back out.
    pub format: HistoryFormat,
}

impl HistoryCommand {
    pub fn new<S>(command: S, when: i64, format: HistoryFormat) -> Self
    where
        S: Into<String>,
    {
        Self {
            command: command.into(),
            when,
            format,
        }
    }
}

impl fmt::Display for HistoryCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.format {
            HistoryFormat::Bash => write!(f, "{}", self.command),
            HistoryFormat::Zsh { extended_history } => {
                // Write the command the way zsh does, so that it reads back the same.
                let mut command = self.command.replace('\n', "\\\n");
                if ends_with_backslash_and_spaces(command.as_bytes()) {
                    command.push(' ');
                }
                if extended_history {
                    write!(f, ": {}:0;{}", self.when, command)
                } else {
                    write!(f, "{}", command)
                }
            }
            HistoryFormat::Fish => writeln!(f, "- cmd: {}\n  when: {}", self.command, self.when),
        }
    }
}

#[must_use]
pub fn full_history(path: &Path, history_format: HistoryFormat) -> Vec<HistoryCommand> {
    match history_format {
        HistoryFormat::Bash => {
            let history_contents = read_ignoring_utf_errors(path);
            let zsh_timestamp_and_duration_regex = Regex::new(r"^: [0-9]+:[0-9]+;").unwrap();
            let when = now();
            history_contents
                .split('\n')
                .filter(|line| !has_leading_timestamp(line) && !line.is_empty())
                .map(|line| zsh_timestamp_and_duration_regex.replace(line, ""))
                .map(|line| HistoryCommand::new(line, when, history_format))
                .collect()
        }
        HistoryFormat::Zsh { .. } => {
            let contents = read_bytes(path);
            let default_when = now();
            zsh_entries(&physical_lines(&contents))
                .into_iter()
                .map(|entry| {
                    HistoryCommand::new(
                        entry.command,
                        entry.when.unwrap_or(default_when),
                        history_format,
                    )
                })
                .collect()
        }
        HistoryFormat::Fish => {
            // Fish history format is not technically YAML.  This is a naive parser of the format,
            // only caring about command strings (which are always on one line, with embedded
            // newlines) and timestamps, ignoring the 'paths' field.
            let mut commands = Vec::new();

            let history_contents = read_ignoring_utf_errors(path);

            // Store command strings, and add them as HistoryCommand when we see the timestamp.
            let mut command = None;
            for line in history_contents.split('\n') {
                if line.starts_with("- cmd: ") {
                    command = Some(line.split_at(7).1);
                } else if line.starts_with("  when: ") {
                    let when_str = line.split_at(8).1;
                    let when =
                        i64::from_str(when_str).unwrap_or_else(|e| panic!("McFly error: fish history '{}' has 'when' that's not a valid i64 ({}) - {}", path.display(), when_str, e));
                    // Remove (take) the command string, restarting our state machine.
                    commands.push(HistoryCommand::new(
                        command.take().unwrap_or_else(|| panic!("McFly error: invalid fish history file '{}', found 'when' without 'cmd' ({})", path.display(), when)),
                        when,
                        history_format,
                    ));
                } // ignore other lines, like 'paths' lists
            }

            commands
        }
    }
}

#[must_use]
pub fn last_history_line(path: &Path, history_format: HistoryFormat) -> Option<String> {
    // Could switch to https://github.com/mikeycgto/rev_lines
    let last = match history_format {
        HistoryFormat::Bash => bash_session_commands(&read_ignoring_utf_errors(path)).pop(),
        _ => full_history(path, history_format)
            .pop()
            .map(|command| command.command),
    };
    last.map(|command| command.trim().to_string())
}

/// Removes the `#mcfly:` comment that the shell integration adds before a search, if it is
/// the last entry. All other lines are left exactly as they were.
pub fn delete_last_history_entry_if_search(
    path: &Path,
    history_format: HistoryFormat,
    debug: bool,
) {
    let contents = read_bytes(path);
    let mut lines = physical_lines(&contents);

    let removed = match history_format {
        HistoryFormat::Zsh { .. } => {
            let starts_with_mcfly = Regex::new(r"^#mcfly:").unwrap();
            match zsh_entries(&lines).pop() {
                Some(entry) if starts_with_mcfly.is_match(&entry.command) => {
                    lines.truncate(entry.start);
                    Some(entry.command)
                }
                _ => None,
            }
        }
        _ => {
            while lines.last().is_some_and(|line| line.is_empty()) {
                lines.pop();
            }
            match lines.last() {
                Some(line) if line.starts_with(b"#mcfly:") => {
                    let line = String::from_utf8_lossy(line).into_owned();
                    lines.pop();
                    Some(line)
                }
                _ => None,
            }
        }
    };

    if let Some(removed) = removed {
        if debug {
            println!(
                "McFly: Removed from file '{}': {:?}",
                path.display(),
                removed
            );
        }
        write_lines(path, &lines);
    }
}

/// Removes every entry matching `command` from a bash or zsh history file, leaving all other
/// lines exactly as they were.
pub fn delete_lines(path: &Path, history_format: HistoryFormat, command: &str) {
    if command.is_empty() {
        return;
    }
    let contents = read_bytes(path);
    let lines = physical_lines(&contents);
    let mut keep = vec![true; lines.len()];

    match history_format {
        HistoryFormat::Zsh { .. } => {
            for entry in zsh_entries(&lines) {
                if entry.command == command {
                    keep[entry.start..entry.end].fill(false);
                }
            }
        }
        _ => {
            // Bash history has no reliable entry boundaries (McFly appends commands without
            // timestamps), so match the command's lines as a consecutive run of lines.
            let zsh_timestamp_and_duration_regex = Regex::new(r"^: [0-9]+:[0-9]+;").unwrap();
            let text: Vec<String> = lines
                .iter()
                .map(|line| String::from_utf8_lossy(line).into_owned())
                .collect();
            let target: Vec<&str> = command.split('\n').collect();
            let matches = |index: usize, wanted: &str| {
                let line = text[index].as_str();
                !has_leading_timestamp(line)
                    && (line == wanted
                        || zsh_timestamp_and_duration_regex.replace(line, "") == wanted)
            };

            let mut i = 0;
            while i + target.len() <= lines.len() {
                if !target
                    .iter()
                    .enumerate()
                    .all(|(offset, wanted)| matches(i + offset, wanted))
                {
                    i += 1;
                    continue;
                }
                let next = i + target.len();
                keep[i..next].fill(false);
                // Drop the timestamp too, if this was the whole entry.
                if i > 0
                    && keep[i - 1]
                    && has_leading_timestamp(&text[i - 1])
                    && (next == lines.len() || has_leading_timestamp(&text[next]))
                {
                    keep[i - 1] = false;
                }
                i = next;
            }
        }
    }

    if keep.iter().all(|kept| *kept) {
        return;
    }
    let remaining: Vec<&[u8]> = lines
        .iter()
        .zip(keep)
        .filter_map(|(line, kept)| kept.then_some(*line))
        .collect();
    write_lines(path, &remaining);
}

pub fn append_history_entry(command: &HistoryCommand, path: &Path, debug: bool) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap_or_else(|err| {
            panic!(
                "McFly error: please make sure the specified --append-to-histfile file ({path:?}) exists ({err})"
            )
        });

    if debug {
        println!("McFly: Appended to file '{:?}': {}", path, command);
    }

    if let Err(e) = writeln!(file, "{command}") {
        eprintln!("Couldn't append to file '{}': {}", path.display(), e);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HistoryCommand, delete_last_history_entry_if_search, delete_lines, full_history,
        has_leading_timestamp, last_history_line,
    };
    use crate::settings::HistoryFormat;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const ZSH: HistoryFormat = HistoryFormat::Zsh {
        extended_history: false,
    };
    const ZSH_EXTENDED: HistoryFormat = HistoryFormat::Zsh {
        extended_history: true,
    };

    /// A history file in the temp directory, removed when dropped.
    struct TempHistory(PathBuf);

    impl TempHistory {
        fn new(contents: &[u8]) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "mcfly_test_history_{}_{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            fs::write(&path, contents).unwrap();
            Self(path)
        }

        fn contents(&self) -> String {
            String::from_utf8(fs::read(&self.0).unwrap()).unwrap()
        }
    }

    impl Drop for TempHistory {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn commands(file: &TempHistory, format: HistoryFormat) -> Vec<String> {
        full_history(&file.0, format)
            .into_iter()
            .map(|command| command.command)
            .collect()
    }

    #[test]
    fn zsh_multiline_commands() {
        let file =
            TempHistory::new(b"echo one\nfor i in 1 2; do\\\n  echo $i\\\n\\\ndone\necho two\n");
        assert_eq!(
            commands(&file, ZSH),
            vec![
                "echo one",
                "for i in 1 2; do\n  echo $i\n\ndone",
                "echo two"
            ]
        );
    }

    #[test]
    fn zsh_extended_multiline_commands_keep_timestamps() {
        let file = TempHistory::new(
            b": 1700000001:0;echo one\n: 1700000002:3;cat <<EOF\\\n: 5:0;not a new entry\\\nEOF\n: 1700000003:0;echo two\n",
        );
        let history = full_history(&file.0, ZSH_EXTENDED);
        let parsed: Vec<(&str, i64)> = history
            .iter()
            .map(|command| (command.command.as_str(), command.when))
            .collect();
        assert_eq!(
            parsed,
            vec![
                ("echo one", 1700000001),
                ("cat <<EOF\n: 5:0;not a new entry\nEOF", 1700000002),
                ("echo two", 1700000003),
            ]
        );
    }

    #[test]
    fn zsh_trailing_backslashes_match_zsh() {
        // zsh treats any trailing backslash as a continuation, and writes a command that ends
        // in a backslash with an extra space so that it isn't one.
        let file = TempHistory::new(b"echo a\\\\\nnext\necho end\\ \necho x\\  \necho y \n");
        assert_eq!(
            commands(&file, ZSH),
            vec!["echo a\\\nnext", "echo end\\", "echo x\\ ", "echo y "]
        );
    }

    #[test]
    fn zsh_unmetafies_entries() {
        // "é" is 0xC3 0xA9; zsh writes 0xA9 as 0x83 0x89.
        let file = TempHistory::new(b"echo caf\xc3\x83\x89\necho two\n");
        assert_eq!(commands(&file, ZSH), vec!["echo café", "echo two"]);
    }

    #[test]
    fn zsh_display_writes_what_zsh_reads() {
        for command in [
            "a\nb",
            "a\\\nb",
            "ends in \\",
            "ends in \\ ",
            "ends in \\  ",
            "ends in space ",
            "a\n\nb",
        ] {
            let entry = HistoryCommand::new(command, 1700000000, ZSH_EXTENDED);
            let file = TempHistory::new(format!("{entry}\n").as_bytes());
            assert_eq!(commands(&file, ZSH_EXTENDED), vec![command]);
        }
    }

    #[test]
    fn zsh_delete_lines_keeps_other_entries_byte_for_byte() {
        let original: &[u8] =
            b": 1700000001:7;echo caf\xc3\x83\x89\n: 1700000002:0;for x; do\\\n  rm $x\\\ndone\n: 1700000003:2;make\n";
        let file = TempHistory::new(original);
        delete_lines(&file.0, ZSH_EXTENDED, "for x; do\n  rm $x\ndone");
        assert_eq!(
            fs::read(&file.0).unwrap(),
            b": 1700000001:7;echo caf\xc3\x83\x89\n: 1700000003:2;make\n"
        );
    }

    #[test]
    fn bash_import_stays_line_based() {
        // McFly appends to HISTFILE without timestamps, so the lines after a timestamp may be
        // separate commands.
        let file = TempHistory::new(b"#1700000000\nold_ls\necho a\necho b\n");
        assert_eq!(
            commands(&file, HistoryFormat::Bash),
            vec!["old_ls", "echo a", "echo b"]
        );
    }

    #[test]
    fn bash_session_last_command_is_grouped() {
        let file = TempHistory::new(
            b"seeded\n#1700000000\nmake\n#1700000001\necho 'a\n\n  b'\nfor i in 1 2; do\n  echo $i\ndone\n",
        );
        assert_eq!(
            last_history_line(&file.0, HistoryFormat::Bash).unwrap(),
            "echo 'a\n\n  b'\nfor i in 1 2; do\n  echo $i\ndone"
        );
    }

    #[test]
    fn bash_session_last_command_without_timestamps() {
        let file = TempHistory::new(b"make\nfor i in 1 2; do\n  echo $i\ndone\n");
        assert_eq!(
            last_history_line(&file.0, HistoryFormat::Bash).unwrap(),
            "done"
        );
    }

    #[test]
    fn bash_session_ignores_copied_history_before_trailing_timestamp() {
        let file = TempHistory::new(b"#1700000000\nexit\nappended by mcfly\n#1700000100\n");
        assert_eq!(last_history_line(&file.0, HistoryFormat::Bash).unwrap(), "");
    }

    #[test]
    fn bash_session_search_marker() {
        let original = "#1700000000\nfor i in 1 2; do\n\n  echo $i\ndone\n#mcfly: for\n";
        let file = TempHistory::new(original.as_bytes());
        assert_eq!(
            last_history_line(&file.0, HistoryFormat::Bash).unwrap(),
            "#mcfly: for"
        );
        delete_last_history_entry_if_search(&file.0, HistoryFormat::Bash, false);
        assert_eq!(
            file.contents(),
            "#1700000000\nfor i in 1 2; do\n\n  echo $i\ndone\n"
        );
        // Nothing to remove the second time.
        delete_last_history_entry_if_search(&file.0, HistoryFormat::Bash, false);
        assert_eq!(
            file.contents(),
            "#1700000000\nfor i in 1 2; do\n\n  echo $i\ndone\n"
        );
    }

    #[test]
    fn bash_delete_lines_removes_one_line_of_a_run() {
        let file = TempHistory::new(b"#1700000000\nmake old\nmake alpha\nmake beta\n");
        delete_lines(&file.0, HistoryFormat::Bash, "make alpha");
        assert_eq!(file.contents(), "#1700000000\nmake old\nmake beta\n");
    }

    #[test]
    fn bash_delete_lines_removes_entry_with_its_timestamp() {
        let file = TempHistory::new(
            b"#1700000000\nmake\n#1700000001\nfor i in 1 2; do\n  echo $i\ndone\n#1700000002\nmake\n",
        );
        delete_lines(
            &file.0,
            HistoryFormat::Bash,
            "for i in 1 2; do\n  echo $i\ndone",
        );
        assert_eq!(file.contents(), "#1700000000\nmake\n#1700000002\nmake\n");
        delete_lines(&file.0, HistoryFormat::Bash, "make");
        assert_eq!(file.contents(), "");
    }

    #[test]
    fn has_leading_timestamp_works() {
        assert!(!has_leading_timestamp("abc"));
        assert!(!has_leading_timestamp("#abc"));
        assert!(!has_leading_timestamp("#123456"));
        assert!(has_leading_timestamp("#1234567890"));
        assert!(!has_leading_timestamp("#123456789"));
        assert!(!has_leading_timestamp("# 1234567890"));
        assert!(!has_leading_timestamp("1234567890"));
        assert!(!has_leading_timestamp("hello 1234567890"));
    }
}
