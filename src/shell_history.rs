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

// Zsh uses a meta char (0x83) to signify that the following character should be ^ 32.
fn unmetafy(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(bytes.len());
    let mut iter = bytes.iter();
    while let Some(&byte) = iter.next() {
        if byte == 0x83 {
            // Like zsh, keep a meta char that has nothing after it.
            result.push(iter.next().map_or(byte, |next| next ^ 32));
        } else {
            result.push(byte);
        }
    }
    result
}

fn read_and_unmetafy(path: &Path) -> String {
    let mut f =
        File::open(path).unwrap_or_else(|_| panic!("McFly error: {:?} file not found", path));
    let mut buffer = Vec::new();
    f.read_to_end(&mut buffer)
        .unwrap_or_else(|_| panic!("McFly error: Unable to read from {:?}", path));
    String::from_utf8_lossy(&unmetafy(&buffer)).to_string()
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

fn select_histfile_path(
    mcfly_histfile: Option<String>,
    histfile: Option<String>,
) -> Option<PathBuf> {
    // MCFLY_HISTFILE is set by the shell integration for the current shell, so
    // it takes precedence over HISTFILE, which may have been exported by (and
    // point at the history of) a different shell. HISTFILE remains a fallback
    // for setups that do not go through the shell integration.
    mcfly_histfile
        .filter(|path| !path.is_empty())
        .or_else(|| histfile.filter(|path| !path.is_empty()))
        .map(PathBuf::from)
}

#[must_use]
pub fn history_file_path() -> PathBuf {
    let path = select_histfile_path(env::var("MCFLY_HISTFILE").ok(), env::var("HISTFILE").ok())
        .unwrap_or_else(|| {
            panic!("McFly error: Please ensure MCFLY_HISTFILE or HISTFILE is set for your shell")
        });
    fs::canonicalize(path).unwrap_or_else(|err| {
        panic!("McFly error: The contents of $MCFLY_HISTFILE/$HISTFILE appears invalid ({err})")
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
                if extended_history {
                    write!(f, ": {}:0;{}", self.when, self.command)
                } else {
                    write!(f, "{}", self.command)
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
            let when = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_else(|err| panic!("McFly error: Time went backwards ({err})"))
                .as_secs() as i64;
            history_contents
                .split('\n')
                .filter(|line| !has_leading_timestamp(line) && !line.is_empty())
                .map(|line| zsh_timestamp_and_duration_regex.replace(line, ""))
                .map(|line| HistoryCommand::new(line, when, history_format))
                .collect()
        }
        HistoryFormat::Zsh { .. } => {
            let history_contents = read_and_unmetafy(path);
            let zsh_timestamp_and_duration_regex = Regex::new(r"^: [0-9]+:[0-9]+;").unwrap();
            let when = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_else(|err| panic!("McFly error: Time went backwards ({err})"))
                .as_secs() as i64;
            history_contents
                .split('\n')
                .filter(|line| !has_leading_timestamp(line) && !line.is_empty())
                .map(|line| zsh_timestamp_and_duration_regex.replace(line, ""))
                .map(|line| HistoryCommand::new(line, when, history_format))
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
    full_history(path, history_format)
        .last()
        .map(|s| s.command.trim().to_string())
}

pub fn delete_last_history_entry_if_search(
    path: &Path,
    history_format: HistoryFormat,
    debug: bool,
) {
    let mut commands = full_history(path, history_format);

    if !commands.is_empty() && commands[commands.len() - 1].command.is_empty() {
        commands.pop();
    }

    let starts_with_mcfly = Regex::new(r"^(: [0-9]+:[0-9]+;)?#mcfly:").unwrap();

    if commands.is_empty() || !starts_with_mcfly.is_match(&commands[commands.len() - 1].command) {
        return; // Abort if empty or the last line isn't a comment.
    }

    if debug {
        println!(
            "McFly: Removed from file '{}': {:?}",
            path.display(),
            commands.pop()
        );
    } else {
        commands.pop();
    }

    if !commands.is_empty() && has_leading_timestamp(&commands[commands.len() - 1].command) {
        commands.pop();
    }

    let lines = commands
        .into_iter()
        .map(|cmd| cmd.to_string())
        // Newline at end of file.
        .chain(Some(String::new()))
        .collect::<Vec<String>>();

    fs::write(path, lines.join("\n"))
        .unwrap_or_else(|_| panic!("McFly error: Unable to update {:?}", path));
}

pub fn delete_lines(path: &Path, history_format: HistoryFormat, command: &str) {
    if let HistoryFormat::Zsh { .. } = history_format {
        delete_zsh_lines(path, command);
        return;
    }

    let commands = full_history(path, history_format);

    let zsh_timestamp_and_duration_regex = Regex::new(r"^: [0-9]+:[0-9]+;").unwrap();

    let lines = commands
        .into_iter()
        .filter(|cmd| !command.eq(&zsh_timestamp_and_duration_regex.replace(&cmd.command, "")))
        .map(|cmd| cmd.to_string())
        // Newline at end of file.
        .chain(Some(String::new()))
        .collect::<Vec<String>>();

    fs::write(path, lines.join("\n"))
        .unwrap_or_else(|_| panic!("McFly error: Unable to update {:?}", path));
}

// Decode lines only to compare them, so that all other lines stay exactly as zsh wrote them.
fn delete_zsh_lines(path: &Path, command: &str) {
    let contents =
        fs::read(path).unwrap_or_else(|_| panic!("McFly error: Unable to read from {:?}", path));

    let zsh_timestamp_and_duration_regex = Regex::new(r"^: [0-9]+:[0-9]+;").unwrap();

    let lines = contents
        .split(|&byte| byte == b'\n')
        .filter(|line| {
            let line = String::from_utf8_lossy(&unmetafy(line)).to_string();
            !command.eq(&zsh_timestamp_and_duration_regex.replace(&line, ""))
        })
        .collect::<Vec<&[u8]>>();

    let mut output = lines.join(&b'\n');
    if !output.is_empty() && !output.ends_with(b"\n") {
        output.push(b'\n');
    }

    fs::write(path, output).unwrap_or_else(|_| panic!("McFly error: Unable to update {:?}", path));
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
    use super::{delete_lines, has_leading_timestamp, select_histfile_path, unmetafy};
    use crate::settings::HistoryFormat;
    use std::env;
    use std::fs;
    use std::path::PathBuf;

    fn delete_from_zsh_history(contents: &[u8], extended_history: bool, command: &str) -> Vec<u8> {
        let path = env::temp_dir().join(format!("mcfly-history-{:016x}", rand::random::<u64>()));
        fs::write(&path, contents).unwrap();
        delete_lines(&path, HistoryFormat::Zsh { extended_history }, command);
        let result = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        result
    }

    #[test]
    fn select_histfile_path_prefers_mcfly_histfile() {
        assert_eq!(
            select_histfile_path(
                Some("/home/user/.bash_history".to_string()),
                Some("/home/user/.zsh_history".to_string()),
            ),
            Some(PathBuf::from("/home/user/.bash_history"))
        );
    }

    #[test]
    fn select_histfile_path_falls_back_to_histfile() {
        assert_eq!(
            select_histfile_path(None, Some("/home/user/.bash_history".to_string())),
            Some(PathBuf::from("/home/user/.bash_history"))
        );
        assert_eq!(
            select_histfile_path(
                Some(String::new()),
                Some("/home/user/.bash_history".to_string()),
            ),
            Some(PathBuf::from("/home/user/.bash_history"))
        );
        assert_eq!(select_histfile_path(None, None), None);
        assert_eq!(
            select_histfile_path(Some(String::new()), Some(String::new())),
            None
        );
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

    #[test]
    fn unmetafy_leaves_other_bytes_alone() {
        let command = "echo caf\u{e9}".as_bytes();
        assert_eq!(unmetafy(command), command);
    }

    #[test]
    fn unmetafy_decodes_escaped_bytes() {
        // U+4F60 is e4 bd a0 in UTF-8, and zsh writes the a0 as 83 80.
        assert_eq!(
            unmetafy(b"echo \xe4\xbd\x83\x80!"),
            "echo \u{4f60}!".as_bytes()
        );

        // Zsh escapes NUL and everything from 0x83 to 0xa2.
        let every_byte: Vec<u8> = (0..=255).collect();
        let metafied: Vec<u8> = every_byte
            .iter()
            .flat_map(|&byte| match byte {
                0 | 0x83..=0xa2 => vec![0x83, byte ^ 32],
                _ => vec![byte],
            })
            .collect();
        assert_eq!(unmetafy(&metafied), every_byte);
    }

    #[test]
    fn unmetafy_keeps_a_trailing_meta_char() {
        assert_eq!(unmetafy(b"echo \x83"), b"echo \x83");
    }

    #[test]
    fn delete_lines_keeps_other_zsh_entries_unchanged() {
        // U+0443 is d1 83 in UTF-8, and zsh writes the 83 as 83 a3.
        assert_eq!(
            delete_from_zsh_history(b"echo \xd1\x83\xa3\nls\npwd\n", false, "ls"),
            b"echo \xd1\x83\xa3\npwd\n"
        );
        assert_eq!(
            delete_from_zsh_history(
                b": 1700000000:3;echo \xd1\x83\xa3\n: 1700000005:0;ls\n",
                true,
                "ls"
            ),
            b": 1700000000:3;echo \xd1\x83\xa3\n"
        );
    }

    #[test]
    fn delete_lines_finds_encoded_zsh_command() {
        assert_eq!(
            delete_from_zsh_history(b"echo \xd1\x83\xa3\nls\n", false, "echo \u{443}"),
            b"ls\n"
        );
    }

    #[test]
    fn delete_lines_zsh_without_trailing_newline() {
        assert_eq!(delete_from_zsh_history(b"pwd\nls", false, "ls"), b"pwd\n");
        assert_eq!(
            delete_from_zsh_history(b": 1:0;pwd\n: 2:0;ls", true, "ls"),
            b": 1:0;pwd\n"
        );
        assert_eq!(delete_from_zsh_history(b"pwd\nls", false, "pwd"), b"ls\n");
    }
}
